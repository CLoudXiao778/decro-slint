//! Pre-decoded audio buffer for the real-time output thread.
//!
//! rodio decodes samples on the cpal output callback by default. A short CPU
//! spike in that thread is directly audible as a dropout. `PrefetchSource`
//! decodes ahead on a background thread into a fixed-size queue (15 seconds)
//! and the output callback only copies already-decoded samples.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use rodio::source::SeekError;
use rodio::{Decoder, Source};

/// How much audio to keep decoded ahead of playback.
pub const PREFETCH_SECONDS: usize = 15;
/// Amount decoded after a seek before the callback is allowed to continue.
const SEEK_PREFILL_SECONDS: f32 = 0.5;
/// Decode/publish in chunks instead of one sample at a time. Keeps lock
/// contention low while still allowing a seek to take effect quickly.
const CHUNK_SAMPLES: usize = 8192;
const BACKPRESSURE_SLEEP: Duration = Duration::from_millis(5);
const IDLE_SLEEP: Duration = Duration::from_millis(20);
const PREFILL_TIMEOUT: Duration = Duration::from_secs(3);
const SEEK_TIMEOUT: Duration = Duration::from_secs(3);

/// Why the decoded stream stopped. `Eof` means the decoder reached the end
/// that the container advertises; `DecodeFailed` means it stopped early
/// (truncated file / decode error folded into EOF by rodio).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    Eof,
    DecodeFailed,
}

/// Treat the end as natural unless the decoder reached EOF clearly before the
/// advertised duration. Rodio 0.20 turns mid-file decode errors into `None`,
/// so comparing the produced position with the known duration is the only
/// reliable signal available at this layer.
pub fn natural_end(position: f32, duration: Option<f32>) -> bool {
    match duration {
        Some(duration) if duration.is_finite() && duration > 0.5 => {
            // 2s for long tracks, tighter for very short clips so a 1s
            // truncated fragment of a 3s file is still detected.
            let tolerance = (duration * 0.02).clamp(0.25, 2.0);
            position.is_finite() && position + tolerance >= duration
        }
        _ => true,
    }
}

/// Sub-second remainder of rodio's saturated `(1f64 / frac) as u32` value.
///
/// `u32::MAX` nanoseconds is 4.294967295 s; `Duration::new` carries the whole
/// seconds into its seconds field and keeps `u32::MAX % 1_000_000_000`
/// (294_967_295) as the sub-second part. `Duration::subsec_nanos()` therefore
/// never returns `u32::MAX` itself.
const RODIO_SATURATED_SUBSEC_NANOS: u32 = 294_967_295;

/// Undo rodio 0.20.1's symphonia `total_duration` overflow for gapless tracks.
///
/// rodio 0.20.1 (`src/decoder/symphonia.rs:172-175`) converts symphonia's
/// `Time { seconds, frac }` with `Duration::new(seconds, (1f64 / frac) as u32)`.
/// When a gapless MP3's computed duration lands exactly on a whole second
/// (e.g. 11,616,000 frames at 48 kHz = 242.000 s), `frac` is `0.0`, so
/// `1.0 / frac` is `inf` and `inf as u32` saturates to `u32::MAX` nanoseconds
/// (4.294967295 s): a 242 s track is reported as 246.294967295 s.
///
/// Recover the whole-second duration by subtracting the saturated nanosecond
/// value, which matches the post-carry sub-second remainder. Other values are
/// returned unchanged: rodio truncates non-zero fractions to whole seconds,
/// which is conservative and never exceeds the real duration.
pub fn normalize_symphonia_duration(duration: std::time::Duration) -> std::time::Duration {
    if duration.subsec_nanos() == RODIO_SATURATED_SUBSEC_NANOS {
        duration.saturating_sub(std::time::Duration::from_nanos(u64::from(u32::MAX)))
    } else {
        duration
    }
}

/// Decide what an empty prefetch buffer means once the decoder reports
/// `finished`. `natural` is computed from the produced position vs. duration;
/// a decoder error (spawn failure / abnormal exit) always counts as a decode
/// failure, never as an endless silence stream or a natural EOF.
fn end_reason_for_empty_buffer(
    finished: bool,
    has_error: bool,
    natural: bool,
) -> Option<EndReason> {
    if !finished {
        None
    } else if has_error || !natural {
        Some(EndReason::DecodeFailed)
    } else {
        Some(EndReason::Eof)
    }
}

/// Return the pending applied seek if its sequence has not been consumed by
/// the source yet. Sequences are monotonic, so `<=` means already applied.
fn pending_applied_seek(applied: Option<(u64, f64)>, last_applied_seq: u64) -> Option<(u64, f64)> {
    match applied {
        Some((seq, target)) if seq > last_applied_seq => Some((seq, target)),
        _ => None,
    }
}

/// Target position (seconds) the source must reset to after a successful
/// `try_seek`. `None` means the real-time callback already reconciled this
/// seek through `applied_seek` while the caller was waiting, so resetting
/// again would discard buffered samples and break position accounting.
fn seek_reset_target(
    seq: u64,
    last_applied_seq: u64,
    applied: Option<(u64, f64)>,
    requested_secs: f64,
) -> Option<f64> {
    if seq <= last_applied_seq {
        return None;
    }
    match pending_applied_seek(applied, last_applied_seq) {
        Some((applied_seq, target)) if applied_seq == seq => Some(target),
        _ => Some(requested_secs),
    }
}

struct State {
    samples: VecDeque<i16>,
    finished: bool,
    error: Option<String>,
    stop: bool,
    seek: Option<Duration>,
    seek_seq: u64,
    seek_done_seq: u64,
    seek_result: Option<Result<(), String>>,
    /// True once the decoder thread has exited (normally, via panic, or
    /// because it failed to spawn). No seek can be serviced after this.
    exited: bool,
    /// Sequence of a seek whose caller gave up after `SEEK_TIMEOUT`; the
    /// decoder thread does not publish a wait result for it and the source
    /// reconciles a late success through `applied_seek` instead.
    abandoned_seek_seq: Option<u64>,
    /// Sequence and target seconds of the most recent seek the decoder
    /// actually committed to the stream. A caller that timed out consumes
    /// this on the next buffer refill to realign its position estimate.
    applied_seek: Option<(u64, f64)>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    capacity_samples: usize,
    seek_prefill: usize,
}

/// A rodio source backed by a background decoder thread.
///
/// `try_seek` blocks the audio callback until the decoder has actually seeked
/// and refilled a small buffer. This keeps rodio's position tracking in sync
/// with what is audible and makes seek failures explicit instead of turning
/// them into a bogus "track ended" event.
pub struct PrefetchSource {
    shared: Arc<Shared>,
    chunk: Vec<i16>,
    chunk_pos: usize,
    channels: u16,
    sample_rate: u32,
    total_duration: Option<Duration>,
    underrun_logged: bool,
    seeking: bool,
    silence_left: usize,
    /// Set once when the decoder reaches EOF, after comparing the playback
    /// position with the advertised duration so callers can distinguish a
    /// natural end from a truncated/corrupt file.
    end_state: Arc<Mutex<Option<EndReason>>>,
    /// Position of the last successful seek; emitted samples are counted on
    /// top of it to estimate the current position without trusting rodio's
    /// post-EOF position tracking.
    base_position: f64,
    emitted_samples: u64,
    /// Highest seek sequence whose local reset/position accounting has already
    /// been applied on this source (either by `try_seek` or by the callback).
    last_applied_seek_seq: u64,
}

impl PrefetchSource {
    pub fn new_with_prefill(mut decoder: Decoder<BufReader<File>>, prefill_seconds: f32) -> Self {
        let channels = decoder.channels();
        let sample_rate = decoder.sample_rate();
        let total_duration = decoder.total_duration().map(normalize_symphonia_duration);
        let frames_per_second = (sample_rate as usize).saturating_mul(channels as usize);
        let capacity_samples = frames_per_second
            .saturating_mul(PREFETCH_SECONDS)
            .max(CHUNK_SAMPLES * 2);
        let prefill_samples = ((frames_per_second as f32) * prefill_seconds.max(0.0)) as usize;
        let prefill_samples = prefill_samples.min(capacity_samples);
        let seek_prefill = ((frames_per_second as f32) * SEEK_PREFILL_SECONDS) as usize;
        let seek_prefill = seek_prefill.max(CHUNK_SAMPLES);

        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                samples: VecDeque::with_capacity(capacity_samples.min(1 << 20)),
                finished: false,
                error: None,
                stop: false,
                seek: None,
                seek_seq: 0,
                seek_done_seq: 0,
                seek_result: None,
                exited: false,
                abandoned_seek_seq: None,
                applied_seek: None,
            }),
            wake: Condvar::new(),
            capacity_samples,
            seek_prefill,
        });

        let thread_shared = shared.clone();
        let spawned = thread::Builder::new()
            .name("decro-audio-prefetch".into())
            .spawn(move || decode_ahead(&mut decoder, &thread_shared));
        if let Err(error) = spawned {
            if let Ok(mut state) = shared.state.lock() {
                state.error = Some(format!("解码缓冲线程启动失败: {error}"));
                state.finished = true;
                state.exited = true;
            }
            crate::logger::log(
                "error",
                "audio",
                &format!("prefetch thread failed: {error}"),
            );
        }

        // Block the audio control thread (not the output callback) until a
        // little audio is ready. Decoding one second is normally a few ms.
        let started = Instant::now();
        loop {
            let ready = shared
                .state
                .lock()
                .map(|state| {
                    state.samples.len() >= prefill_samples
                        || state.finished
                        || state.error.is_some()
                })
                .unwrap_or(true);
            if ready {
                break;
            }
            if started.elapsed() >= PREFILL_TIMEOUT {
                crate::logger::log("warn", "audio", "prefetch prefill timed out");
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        Self {
            shared,
            chunk: Vec::with_capacity(CHUNK_SAMPLES),
            chunk_pos: 0,
            channels,
            sample_rate,
            total_duration,
            underrun_logged: false,
            seeking: false,
            silence_left: 0,
            end_state: Arc::new(Mutex::new(None)),
            base_position: 0.0,
            emitted_samples: 0,
            last_applied_seek_seq: 0,
        }
    }

    /// Shared end-reason slot, read by the audio control thread after the sink
    /// reports `empty()`.
    pub fn end_state(&self) -> Arc<Mutex<Option<EndReason>>> {
        self.end_state.clone()
    }

    fn position_estimate(&self) -> f64 {
        let frames_per_second = (self.sample_rate as u64).saturating_mul(self.channels as u64);
        if frames_per_second == 0 {
            return self.base_position;
        }
        self.base_position + self.emitted_samples as f64 / frames_per_second as f64
    }

    fn record_end(&self) {
        let natural = natural_end(
            self.position_estimate() as f32,
            self.total_duration.map(|duration| duration.as_secs_f32()),
        );
        if let Some(reason) = end_reason_for_empty_buffer(true, false, natural) {
            self.set_end_reason(reason);
        }
    }

    fn record_decode_failure(&self) {
        if let Some(reason) = end_reason_for_empty_buffer(true, true, false) {
            self.set_end_reason(reason);
        }
    }

    fn set_end_reason(&self, reason: EndReason) {
        if let Ok(mut slot) = self.end_state.lock() {
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
    }

    /// Reset local playback state after a seek is known to have been applied
    /// by the decoder. Must not be called while holding `shared.state`'s lock
    /// (this locks `end_state`, and the callback/decoder paths keep the two
    /// locks independent).
    fn apply_local_seek(&mut self, target_seconds: f64) {
        self.chunk.clear();
        self.chunk_pos = 0;
        self.silence_left = 0;
        self.seeking = true;
        self.underrun_logged = false;
        self.base_position = target_seconds;
        self.emitted_samples = 0;
        if let Ok(mut slot) = self.end_state.lock() {
            *slot = None;
        }
    }
}

/// Emit one full frame of silence. Partial frames would shift the
/// interleaved L/R sample stream and permanently swap channels.
fn take_silence(silence_left: &mut usize, channels: u16) -> i16 {
    if *silence_left == 0 {
        *silence_left = channels.max(1) as usize;
    }
    *silence_left -= 1;
    0
}

impl Iterator for PrefetchSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        let mut silence_left = self.silence_left;
        let result = self.next_with_silence(&mut silence_left);
        self.silence_left = silence_left;
        result
    }
}

impl PrefetchSource {
    fn next_with_silence(&mut self, silence_left: &mut usize) -> Option<i16> {
        if *silence_left > 0 {
            *silence_left -= 1;
            return Some(0);
        }
        if self.chunk_pos < self.chunk.len() {
            let sample = self.chunk[self.chunk_pos];
            self.chunk_pos += 1;
            self.emitted_samples = self.emitted_samples.saturating_add(1);
            return Some(sample);
        }

        enum Finish {
            None,
            Natural,
            Failed,
        }

        let mut finish = Finish::None;
        let mut reconciled_seek = false;
        let mut log_underrun = false;

        let result: Option<i16> = {
            let mut state = match self.shared.state.try_lock() {
                Ok(state) => state,
                // Never block the real-time output thread on the decoder thread.
                Err(TryLockError::WouldBlock) => {
                    return Some(take_silence(silence_left, self.channels))
                }
                Err(TryLockError::Poisoned(_)) => return None,
            };

            // A seek that completed after its caller timed out is reconciled
            // here on the next buffer refill: adopt the seek target as the
            // new position and reset the local chunk before consuming the new
            // samples. `last_applied_seek_seq` prevents double-applying.
            if let Some((seq, target)) =
                pending_applied_seek(state.applied_seek, self.last_applied_seek_seq)
            {
                state.applied_seek = None;
                self.last_applied_seek_seq = seq;
                self.chunk.clear();
                self.chunk_pos = 0;
                self.silence_left = 0;
                *silence_left = 0;
                self.seeking = true;
                self.underrun_logged = false;
                self.base_position = target;
                self.emitted_samples = 0;
                reconciled_seek = true;
            }

            if state.samples.is_empty() {
                if state.finished {
                    // `finished` covers EOF, spawn failure and decoder thread
                    // exit. Rodio folds mid-file decode errors into EOF, so
                    // without an explicit decoder error the end reason comes
                    // from the produced position vs. duration. Never emit
                    // silence forever once the decoder thread is gone.
                    if state.error.is_some() {
                        finish = Finish::Failed;
                    } else {
                        finish = Finish::Natural;
                    }
                    None
                } else {
                    if !self.seeking && !self.underrun_logged {
                        self.underrun_logged = true;
                        log_underrun = true;
                    }
                    Some(take_silence(silence_left, self.channels))
                }
            } else {
                let take = state.samples.len().min(CHUNK_SAMPLES);
                self.chunk.clear();
                self.chunk.extend(state.samples.drain(..take));
                self.chunk_pos = 1;
                *silence_left = 0;
                self.seeking = false;
                self.underrun_logged = false;
                self.emitted_samples = self.emitted_samples.saturating_add(1);
                self.chunk.first().copied()
            }
        };

        // `state` is released before touching `end_state` (lock order: never
        // hold both locks at once).
        if reconciled_seek {
            if let Ok(mut slot) = self.end_state.lock() {
                *slot = None;
            }
        }
        if log_underrun {
            crate::logger::log("warn", "audio", "prefetch underrun: buffer empty");
        }
        match finish {
            Finish::None => {}
            Finish::Natural => self.record_end(),
            Finish::Failed => self.record_decode_failure(),
        }
        result
    }
}

impl Source for PrefetchSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let mut state = match self.shared.state.lock() {
            Ok(state) => state,
            Err(_) => {
                self.seeking = false;
                return Err(SeekError::NotSupported {
                    underlying_source: "PrefetchSource",
                });
            }
        };
        // A decoder thread that has exited (spawn failure, panic or shutdown)
        // or reported an error can never service a seek. Reject without
        // touching finished/error/buffers: clearing `error` here used to turn
        // a dead decoder into a three-second wait followed by endless silence.
        if state.exited || state.error.is_some() {
            self.seeking = false;
            return Err(SeekError::NotSupported {
                underlying_source: "PrefetchSource",
            });
        }

        // Do not clear local/state buffers, finished/error or end_state yet.
        // If decoder.try_seek fails the old stream stays exactly where it was
        // (buffered samples remain continuous with the decoder cursor).
        state.seek_seq = state.seek_seq.wrapping_add(1);
        let seq = state.seek_seq;
        state.seek = Some(pos);
        state.seek_result = None;
        self.shared.wake.notify_all();

        let deadline = Instant::now() + SEEK_TIMEOUT;
        let mut timed_out = false;
        while state.seek_done_seq != seq && !state.stop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break;
            }
            let (guard, timeout) = match self.shared.wake.wait_timeout(state, remaining) {
                Ok(result) => result,
                Err(_) => {
                    self.seeking = false;
                    return Err(SeekError::NotSupported {
                        underlying_source: "PrefetchSource",
                    });
                }
            };
            state = guard;
            if timeout.timed_out() {
                timed_out = true;
                break;
            }
        }
        if timed_out && state.seek_done_seq != seq && !state.stop {
            // The decoder cannot be cancelled while blocked in try_seek. Mark
            // this sequence abandoned (it will not publish a wait result) and
            // leave the old stream/position intact; if its seek succeeds
            // later, the next buffer refill reconciles `applied_seek`.
            state.abandoned_seek_seq = Some(seq);
            drop(state);
            self.seeking = false;
            crate::logger::log("warn", "audio", "prefetch seek timed out");
            return Err(SeekError::NotSupported {
                underlying_source: "PrefetchSource",
            });
        }

        let result = state.seek_result.take();
        let stopped = state.stop;
        let mut reset_target: Option<f64> = None;
        if !stopped && matches!(&result, Some(Ok(()))) {
            let applied = state.applied_seek;
            if matches!(applied, Some((applied_seq, _)) if applied_seq == seq) {
                state.applied_seek = None;
            }
            reset_target =
                seek_reset_target(seq, self.last_applied_seek_seq, applied, pos.as_secs_f64());
        }
        if state.abandoned_seek_seq == Some(seq) {
            state.abandoned_seek_seq = None;
        }
        drop(state);

        if stopped {
            self.seeking = false;
            return Err(SeekError::NotSupported {
                underlying_source: "PrefetchSource",
            });
        }
        match result {
            Some(Ok(())) => {
                // If the callback already reconciled this seek while we were
                // waiting, skip the reset so we do not discard fresh samples
                // or rewind emitted_samples.
                if let Some(target) = reset_target {
                    self.last_applied_seek_seq = seq;
                    self.apply_local_seek(target);
                }
                Ok(())
            }
            Some(Err(error)) => {
                self.seeking = false;
                crate::logger::log("warn", "audio", &format!("prefetch seek failed: {error}"));
                Err(SeekError::NotSupported {
                    underlying_source: "PrefetchSource",
                })
            }
            None => {
                self.seeking = false;
                Err(SeekError::NotSupported {
                    underlying_source: "PrefetchSource",
                })
            }
        }
    }
}

impl Drop for PrefetchSource {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.stop = true;
            state.samples.clear();
        }
        self.shared.wake.notify_all();
    }
}

struct FinishedGuard<'a>(&'a Shared);

impl Drop for FinishedGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.finished = true;
            state.exited = true;
            if std::thread::panicking() && state.error.is_none() {
                state.error = Some("解码缓冲线程异常退出".into());
            }
        }
        self.0.wake.notify_all();
    }
}

/// Decode one chunk and publish it. Returns false when the caller must stop
/// (shutdown or a newer seek arrived while decoding).
fn decode_chunk(
    decoder: &mut Decoder<BufReader<File>>,
    chunk: &mut [i16],
    shared: &Shared,
) -> bool {
    let mut count = 0;
    while count < chunk.len() {
        match decoder.next() {
            Some(sample) => {
                chunk[count] = sample;
                count += 1;
            }
            None => break,
        }
    }
    let mut state = match shared.state.lock() {
        Ok(state) => state,
        Err(_) => return false,
    };
    if state.stop || state.seek.is_some() {
        return false;
    }
    if count == 0 {
        state.finished = true;
    } else {
        state.samples.extend(chunk[..count].iter().copied());
        if count < chunk.len() {
            state.finished = true;
        }
    }
    true
}

fn decode_ahead(decoder: &mut Decoder<BufReader<File>>, shared: &Shared) {
    // If the thread exits for any reason, let the source drain what it has
    // and then end instead of emitting silence forever.
    let _finished = FinishedGuard(shared);
    let mut chunk = vec![0i16; CHUNK_SAMPLES];
    loop {
        enum Action {
            Stop,
            Seek { target: Duration, seq: u64 },
            Idle,
            Full,
            Decode,
        }

        let action = match shared.state.lock() {
            Ok(mut state) => {
                if state.stop {
                    Action::Stop
                } else if let Some(target) = state.seek.take() {
                    // Do not clear samples/finished/error yet: only a decoder
                    // seek that actually succeeds may discard the old stream.
                    Action::Seek {
                        target,
                        seq: state.seek_seq,
                    }
                } else if state.finished || state.error.is_some() {
                    Action::Idle
                } else if state.samples.len() >= shared.capacity_samples {
                    Action::Full
                } else {
                    Action::Decode
                }
            }
            Err(_) => Action::Stop,
        };

        match action {
            Action::Stop => return,
            Action::Seek { target, seq } => {
                let result = decoder
                    .try_seek(target)
                    .map_err(|error| format!("{error:?}"));
                if result.is_ok() {
                    // Commit the successful seek only now, under the lock:
                    // discard the old buffered stream and record the applied
                    // seek so a waiting or timed-out caller can realign its
                    // position. On failure the old buffer stays valid.
                    let committed = match shared.state.lock() {
                        Ok(mut state) => {
                            if state.stop {
                                false
                            } else {
                                state.samples.clear();
                                state.finished = false;
                                state.error = None;
                                state.applied_seek = Some((seq, target.as_secs_f64()));
                                true
                            }
                        }
                        Err(_) => false,
                    };
                    if committed {
                        // Refill before releasing the audio callback so
                        // rodio's position is not inflated by silence frames.
                        loop {
                            let (len, done) = shared
                                .state
                                .lock()
                                .map(|state| {
                                    (
                                        state.samples.len(),
                                        state.finished || state.stop || state.seek.is_some(),
                                    )
                                })
                                .unwrap_or((0, true));
                            // Stop at EOF too: decode_chunk returns true after a
                            // zero-sample read, which used to spin here forever.
                            if len >= shared.seek_prefill || done {
                                break;
                            }
                            if !decode_chunk(decoder, &mut chunk, shared) {
                                break;
                            }
                        }
                    }
                } else {
                    // The decoder cannot seek here, but this must not end the
                    // stream: the player keeps the current track and the
                    // control thread surfaces the seek error to the user.
                    crate::logger::log(
                        "warn",
                        "audio",
                        &format!("decoder seek failed for {target:?}: {result:?}"),
                    );
                }
                if let Ok(mut state) = shared.state.lock() {
                    if state.abandoned_seek_seq != Some(seq) {
                        state.seek_result = Some(result);
                        state.seek_done_seq = seq;
                    }
                }
                shared.wake.notify_all();
            }
            Action::Idle => thread::sleep(IDLE_SLEEP),
            Action::Full => thread::sleep(BACKPRESSURE_SLEEP),
            Action::Decode => {
                decode_chunk(decoder, &mut chunk, shared);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        end_reason_for_empty_buffer, natural_end, normalize_symphonia_duration,
        pending_applied_seek, seek_reset_target, EndReason,
    };
    use std::time::Duration;

    #[test]
    fn natural_end_accepts_position_at_or_past_duration() {
        assert!(natural_end(180.0, Some(180.0)));
        assert!(natural_end(179.0, Some(180.0)));
        assert!(natural_end(181.0, Some(180.0)));
    }

    #[test]
    fn natural_end_rejects_early_eof() {
        assert!(!natural_end(30.0, Some(240.0)));
        assert!(!natural_end(0.0, Some(3.0)));
        assert!(!natural_end(1.0, Some(3.0)));
    }

    #[test]
    fn natural_end_accepts_unknown_or_invalid_duration() {
        assert!(natural_end(10.0, None));
        assert!(natural_end(10.0, Some(0.0)));
        assert!(natural_end(10.0, Some(f32::NAN)));
    }

    #[test]
    fn normalize_symphonia_duration_repairs_saturated_whole_second() {
        // rodio builds Duration::new(242, u32::MAX) for a 242 s gapless MP3;
        // Duration::new carries the saturated nanos into 246.294967295 s.
        let buggy = Duration::new(242, u32::MAX);
        assert_eq!(buggy, Duration::new(246, 294_967_295));
        assert_eq!(
            normalize_symphonia_duration(buggy),
            Duration::from_secs(242)
        );
        assert_eq!(
            normalize_symphonia_duration(Duration::new(3, u32::MAX)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn normalize_symphonia_duration_leaves_other_values_unchanged() {
        for &duration in &[
            Duration::from_secs(242),
            Duration::new(242, 25),
            Duration::new(0, 1),
            Duration::new(179, 500_000_000),
        ] {
            assert_eq!(normalize_symphonia_duration(duration), duration);
        }
    }

    #[test]
    fn natural_end_accepts_gapless_track_after_duration_normalization() {
        let buggy = Duration::new(242, u32::MAX);
        assert!(!natural_end(242.04, Some(buggy.as_secs_f32())));
        let fixed = normalize_symphonia_duration(buggy);
        assert!(natural_end(242.04, Some(fixed.as_secs_f32())));
        assert!(natural_end(242.0, Some(242.0)));
    }

    #[test]
    fn empty_buffer_end_reason_prefers_decode_failure_on_error() {
        assert_eq!(
            end_reason_for_empty_buffer(true, true, false),
            Some(EndReason::DecodeFailed)
        );
        assert_eq!(
            end_reason_for_empty_buffer(true, true, true),
            Some(EndReason::DecodeFailed)
        );
    }

    #[test]
    fn empty_buffer_end_reason_uses_natural_end_without_error() {
        assert_eq!(
            end_reason_for_empty_buffer(true, false, true),
            Some(EndReason::Eof)
        );
        assert_eq!(
            end_reason_for_empty_buffer(true, false, false),
            Some(EndReason::DecodeFailed)
        );
    }

    #[test]
    fn empty_buffer_does_not_finish_while_decoder_active() {
        assert_eq!(end_reason_for_empty_buffer(false, false, true), None);
        assert_eq!(end_reason_for_empty_buffer(false, true, false), None);
    }

    #[test]
    fn pending_applied_seek_only_returns_newer_sequence() {
        assert_eq!(pending_applied_seek(None, 0), None);
        assert_eq!(pending_applied_seek(Some((1, 12.5)), 0), Some((1, 12.5)));
        assert_eq!(pending_applied_seek(Some((1, 12.5)), 1), None);
        assert_eq!(pending_applied_seek(Some((1, 12.5)), 2), None);
        assert_eq!(pending_applied_seek(Some((2, 30.0)), 1), Some((2, 30.0)));
    }

    #[test]
    fn seek_reset_target_defers_to_callback_reconciliation() {
        // The callback already applied this sequence: do not reset again.
        assert_eq!(seek_reset_target(1, 1, None, 10.0), None);
        assert_eq!(seek_reset_target(1, 2, Some((1, 10.0)), 10.0), None);
        // The caller observes the applied seek first: use the decoder target.
        assert_eq!(seek_reset_target(2, 1, Some((2, 33.0)), 33.0), Some(33.0));
        // Defensive fallback when no matching applied record is available.
        assert_eq!(seek_reset_target(3, 1, None, 45.0), Some(45.0));
        assert_eq!(seek_reset_target(4, 1, Some((2, 33.0)), 50.0), Some(50.0));
    }
}
