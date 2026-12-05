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

struct State {
    samples: VecDeque<i16>,
    finished: bool,
    error: Option<String>,
    stop: bool,
    seek: Option<Duration>,
    seek_seq: u64,
    seek_done_seq: u64,
    seek_result: Option<Result<(), String>>,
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
}

impl PrefetchSource {
    pub fn new_with_prefill(mut decoder: Decoder<BufReader<File>>, prefill_seconds: f32) -> Self {
        let channels = decoder.channels();
        let sample_rate = decoder.sample_rate();
        let total_duration = decoder.total_duration();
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
        let reason = if natural_end(
            self.position_estimate() as f32,
            self.total_duration.map(|duration| duration.as_secs_f32()),
        ) {
            EndReason::Eof
        } else {
            EndReason::DecodeFailed
        };
        if let Ok(mut slot) = self.end_state.lock() {
            if slot.is_none() {
                *slot = Some(reason);
            }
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

        let locked = self.shared.state.try_lock();
        let mut state = match locked {
            Ok(state) => state,
            // Never block the real-time output thread on the decoder thread.
            Err(TryLockError::WouldBlock) => {
                return Some(take_silence(silence_left, self.channels))
            }
            Err(TryLockError::Poisoned(_)) => return None,
        };
        if state.samples.is_empty() {
            // `finished` covers EOF and a decoder thread that could not be
            // started. Rodio folds mid-file decode errors into EOF, so the
            // end reason is derived from the produced position vs. duration.
            if state.finished && state.error.is_none() {
                drop(state);
                self.record_end();
                return None;
            }
            let seeking = self.seeking;
            drop(state);
            if !seeking && !self.underrun_logged {
                self.underrun_logged = true;
                crate::logger::log("warn", "audio", "prefetch underrun: buffer empty");
            }
            return Some(take_silence(silence_left, self.channels));
        }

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
        self.chunk.clear();
        self.chunk_pos = 0;
        self.silence_left = 0;
        self.seeking = true;
        if let Ok(mut slot) = self.end_state.lock() {
            *slot = None;
        }

        let mut state = match self.shared.state.lock() {
            Ok(state) => state,
            Err(_) => {
                return Err(SeekError::NotSupported {
                    underlying_source: "PrefetchSource",
                })
            }
        };
        state.seek_seq = state.seek_seq.wrapping_add(1);
        let seq = state.seek_seq;
        state.seek = Some(pos);
        state.samples.clear();
        state.finished = false;
        state.error = None;
        state.seek_result = None;
        self.shared.wake.notify_all();

        let deadline = Instant::now() + SEEK_TIMEOUT;
        while state.seek_done_seq != seq && !state.stop {
            let (guard, timeout) = match self.shared.wake.wait_timeout(state, SEEK_TIMEOUT) {
                Ok(result) => result,
                Err(_) => {
                    return Err(SeekError::NotSupported {
                        underlying_source: "PrefetchSource",
                    })
                }
            };
            state = guard;
            if timeout.timed_out() && Instant::now() >= deadline {
                crate::logger::log("warn", "audio", "prefetch seek timed out");
                return Err(SeekError::NotSupported {
                    underlying_source: "PrefetchSource",
                });
            }
        }
        let result = state.seek_result.take();
        let stopped = state.stop;
        drop(state);
        if stopped {
            return Err(SeekError::NotSupported {
                underlying_source: "PrefetchSource",
            });
        }
        match result {
            Some(Ok(())) => {
                self.base_position = pos.as_secs_f64();
                self.emitted_samples = 0;
                Ok(())
            }
            Some(Err(error)) => {
                crate::logger::log("warn", "audio", &format!("prefetch seek failed: {error}"));
                Err(SeekError::NotSupported {
                    underlying_source: "PrefetchSource",
                })
            }
            None => Err(SeekError::NotSupported {
                underlying_source: "PrefetchSource",
            }),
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
                    state.samples.clear();
                    state.finished = false;
                    state.error = None;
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
                    // Refill before releasing the audio callback so rodio's
                    // position is not inflated by silence frames.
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
                    state.seek_result = Some(result);
                    state.seek_done_seq = seq;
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
    use super::natural_end;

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
}
