#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio_buffer;
mod auth;
mod cookie_policy;
mod cover_cache;
mod home_cache;
mod libnetease;
mod library_cache;
mod logger;
mod media;
mod memory;
mod netease;
mod paths;
mod secure_store;
mod state;
mod window_chrome;

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use std::rc::Rc;

use serde::{Deserialize, Serialize};
use slint::{
    Color, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel, Weak,
};
use state::AppState;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use rand::seq::SliceRandom;

slint::include_modules!();

/// Cover pixels preloaded from the disk cache for the rows of one page.
type CoverImages = HashMap<String, SharedPixelBuffer<Rgba8Pixel>>;
/// Keep the synchronous first-frame decode bounded. Slower covers are left to
/// the existing background loader instead of delaying the UI.
const COVER_PRELOAD_BUDGET_MS: u128 = 120;

/// Shown in the settings footer, e.g. `0.4.2+18df9b6`. The base version only
/// changes when a release is actually prepared; iteration builds stay
/// distinguishable through the short git hash.
const BUILD_LABEL: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("DECRO_GIT_HASH"));

#[derive(Default, Clone)]
struct Catalog {
    recent: Vec<netease::TrackDto>,
    daily: Vec<netease::TrackDto>,
    new_songs: Vec<netease::TrackDto>,
    playlists: Vec<netease::PlaylistDto>,
    library_recent: Vec<netease::TrackDto>,
    library_playlists: Vec<netease::PlaylistDto>,
    search_songs: Vec<netease::TrackDto>,
    search_playlists: Vec<netease::PlaylistDto>,
    search_lyric_tracks: Vec<netease::TrackDto>,
    detail: Vec<netease::TrackDto>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum PlayMode {
    #[default]
    Sequential,
    Loop,
    Single,
    Shuffle,
}

impl PlayMode {
    fn next(self) -> Self {
        match self {
            Self::Sequential => Self::Loop,
            Self::Loop => Self::Single,
            Self::Single => Self::Shuffle,
            Self::Shuffle => Self::Sequential,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Sequential => "顺序",
            Self::Loop => "列表循环",
            Self::Single => "单曲循环",
            Self::Shuffle => "随机",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayQueueSource {
    kind: String,
    id: String,
}

#[derive(Clone)]
struct PlayReport {
    token: u64,
    instance: u64,
    track_id: String,
    source_id: String,
}

fn take_pending_report(player: &mut Player, token: u64) -> Option<PlayReport> {
    if player
        .pending_report
        .as_ref()
        .is_some_and(|pending| pending.token != token)
    {
        return None;
    }
    let pending = player.pending_report.take()?;
    if pending.instance == player.reported_instance {
        return None;
    }
    player.reported_instance = pending.instance;
    Some(pending)
}

/// A retried play report is only valid for the same, non-expired session.
fn report_target_matches(
    expected_epoch: u64,
    current_epoch: u64,
    expected_account: Option<&str>,
    current_account: Option<&str>,
    expired: bool,
) -> bool {
    expected_epoch == current_epoch && expected_account == current_account && !expired
}

#[derive(Default)]
struct Player {
    queue: Vec<netease::TrackDto>,
    /// Original queue order, kept while shuffle mode is active so turning
    /// shuffle off can restore the playlist order and the current track.
    original_queue: Vec<netease::TrackDto>,
    index: usize,
    current: Option<netease::TrackDto>,
    resume_position: f32,
    mode: PlayMode,
    queue_source: PlayQueueSource,
    instance: u64,
    reported_instance: u64,
    pending_report: Option<PlayReport>,
}

#[derive(Clone, Debug)]
struct DetailEntry {
    kind: String,
    id: String,
    origin: String,
    scroll: f32,
}

/// Page that opened the search page, plus enough detail identity and state to
/// restore a detail page when search was entered from it.
#[derive(Clone, Debug, Default, PartialEq)]
struct SearchOrigin {
    page: String,
    detail_kind: String,
    detail_id: String,
    /// Where the restored detail page should go back to.
    detail_origin: String,
    /// Scroll position of the restored detail page.
    detail_scroll: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchEntryAction {
    Open,
    ClosePlayer,
    FocusOnly,
}

/// Even when the search page is already underneath the player overlay, the
/// titlebar search box must close the overlay. A bare search page only focuses
/// the field so it never cancels an in-flight request.
fn search_entry_action(page: &str, player_visible: bool) -> SearchEntryAction {
    if page == "search" && player_visible {
        SearchEntryAction::ClosePlayer
    } else if page == "search" {
        SearchEntryAction::FocusOnly
    } else {
        SearchEntryAction::Open
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchBackAction {
    Page(String),
    Detail { kind: String, id: String },
    Home,
}

fn search_origin_from_page(
    page: &str,
    detail_kind: &str,
    detail_id: &str,
    detail_origin: &str,
    detail_scroll: f32,
) -> Option<SearchOrigin> {
    if page.is_empty() || page == "search" {
        None
    } else {
        Some(SearchOrigin {
            page: page.to_string(),
            detail_kind: detail_kind.to_string(),
            detail_id: detail_id.to_string(),
            detail_origin: detail_origin.to_string(),
            detail_scroll,
        })
    }
}

fn push_search_origin(stack: &mut Vec<SearchOrigin>, origin: Option<SearchOrigin>) {
    match origin {
        Some(origin) => stack.push(origin),
        None => stack.clear(),
    }
}

fn take_search_origin(stack: &mut Vec<SearchOrigin>) -> Option<SearchOrigin> {
    stack.pop()
}

fn clear_search_origin(stack: &mut Vec<SearchOrigin>) {
    stack.clear();
}

fn search_origin_detail_entry(origin: &SearchOrigin) -> Option<DetailEntry> {
    if origin.page == "detail"
        && !origin.detail_kind.is_empty()
        && !origin.detail_id.is_empty()
        && origin.detail_kind != "daily"
    {
        Some(DetailEntry {
            kind: origin.detail_kind.clone(),
            id: origin.detail_id.clone(),
            origin: origin.detail_origin.clone(),
            scroll: origin.detail_scroll,
        })
    } else {
        None
    }
}

fn search_back_action(origin: Option<&SearchOrigin>) -> SearchBackAction {
    let Some(origin) = origin else {
        return SearchBackAction::Home;
    };
    if origin.page == "detail"
        && !origin.detail_kind.is_empty()
        && !origin.detail_id.is_empty()
        && origin.detail_kind != "daily"
    {
        return SearchBackAction::Detail {
            kind: origin.detail_kind.clone(),
            id: origin.detail_id.clone(),
        };
    }
    if origin.page.is_empty() || origin.page == "search" || origin.page == "detail" {
        SearchBackAction::Home
    } else {
        SearchBackAction::Page(origin.page.clone())
    }
}

#[derive(Clone)]
struct DetailHeaderEntry {
    kind: String,
    id: String,
    title: String,
    meta: String,
    description: String,
    first_id: String,
    cover_url: String,
    subscribed: bool,
    tracks: Vec<netease::TrackDto>,
    albums: Vec<netease::AlbumInfo>,
}

#[derive(Default, Clone)]
struct AudioSnapshot {
    position: f32,
    /// Duration reported by the decoder (0 = unknown). The UI keeps using the
    /// metadata duration until this becomes available.
    duration: f32,
    playing: bool,
    loaded: bool,
    ended: bool,
    error: Option<String>,
    /// A user seek failed. This is transient: it must not stop the current
    /// track or be treated as end-of-file.
    seek_error: Option<String>,
    /// Why the decoder stopped when `ended` is set. `None` while playing.
    end_reason: Option<audio_buffer::EndReason>,
    /// Generation of the `start_track` request this snapshot belongs to.
    /// `0` means no track is loaded / stopped.
    token: u64,
}

#[derive(Serialize, Deserialize)]
struct SavedPlayer {
    queue: Vec<netease::TrackDto>,
    index: usize,
    #[serde(default)]
    position: f32,
    #[serde(default)]
    actual_quality: String,
    #[serde(default)]
    requested_quality: String,
    #[serde(default)]
    mode: PlayMode,
    /// Original-order window used to leave shuffle mode after a restart.
    #[serde(default)]
    original_queue: Vec<netease::TrackDto>,
    #[serde(default)]
    queue_source: PlayQueueSource,
}

enum AudioCmd {
    Load {
        path: PathBuf,
        resume_at: f32,
        token: u64,
        autoplay: bool,
    },
    /// Replay the already downloaded current track from the beginning without
    /// deleting or re-fetching its cache file (single-track repeat).
    Replay {
        token: u64,
        autoplay: bool,
    },
    PlayPause,
    Volume(f32),
    Seek {
        value: f32,
        token: u64,
    },
    Stop {
        token: u64,
    },
}

#[derive(Clone)]
struct AudioHandle {
    tx: mpsc::Sender<AudioCmd>,
    snapshot: Arc<Mutex<AudioSnapshot>>,
}

/// A decoder always reports at least a few seconds; cap the download so a
/// broken CDN response cannot fill the disk.
const MAX_AUDIO_BYTES: u64 = 256 * 1024 * 1024;
const AUDIO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Startup retry interval when no audio output device is available yet.
const OUTPUT_RETRY_INTERVAL: Duration = Duration::from_secs(5);

#[allow(dead_code)]
enum AudioOutput {
    Custom(
        rodio::cpal::Stream,
        Arc<rodio::dynamic_mixer::DynamicMixerController<f32>>,
    ),
    Rodio(rodio::OutputStream),
}

/// A live output stream together with the description of how it was opened.
/// The stream must stay alive for as long as its sink is used.
struct AudioStream {
    #[allow(dead_code)]
    stream: AudioOutput,
    description: String,
    /// Endpoint the stream was opened on. Windows keeps an existing WASAPI
    /// stream on its original device when the system default changes, so the
    /// audio thread compares this with the current default.
    #[cfg(windows)]
    device_id: Option<String>,
}

/// ID of the current default playback endpoint. Polled instead of listening
/// for `IMMNotificationClient` events: cpal already owns its COM setup and a
/// once-per-second query is enough to follow the Windows device switcher.
#[cfg(windows)]
fn default_output_device_id() -> Option<String> {
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };

    thread_local! {
        static ENUMERATOR: Option<IMMDeviceEnumerator> = unsafe {
            // cpal may already have initialized COM on this thread; a second
            // apartment-threaded call returns S_FALSE and is harmless.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()
        };
    }

    ENUMERATOR.with(|enumerator| unsafe {
        let device = enumerator
            .as_ref()?
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()?;
        let id = device.GetId().ok()?;
        let value = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const core::ffi::c_void));
        value
    })
}

#[cfg(windows)]
struct MmcssGuard(isize);

#[cfg(windows)]
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                windows_sys::Win32::System::Threading::AvRevertMmThreadCharacteristics(
                    self.0 as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
    }
}

/// Build a cpal output stream from the rodio mixer for any common sample
/// format. The callback converts f32 mixer samples to the device format.
fn build_output_stream<T>(
    device: &rodio::cpal::Device,
    config: &rodio::cpal::StreamConfig,
    mut mixer_rx: rodio::dynamic_mixer::DynamicMixer<f32>,
) -> Result<rodio::cpal::Stream, rodio::cpal::BuildStreamError>
where
    T: rodio::cpal::SizedSample + rodio::cpal::FromSample<f32> + Send + 'static,
{
    use rodio::cpal::traits::DeviceTrait;

    #[cfg(windows)]
    let mut mmcss: Option<MmcssGuard> = None;
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| {
            #[cfg(windows)]
            if mmcss.is_none() {
                let mut index = 0u32;
                let handle = unsafe {
                    windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW(
                        windows_sys::w!("Audio"),
                        &mut index,
                    )
                };
                if !handle.is_null() {
                    unsafe {
                        windows_sys::Win32::System::Threading::AvSetMmThreadPriority(
                            handle,
                            windows_sys::Win32::System::Threading::AVRT_PRIORITY_CRITICAL,
                        );
                    }
                    mmcss = Some(MmcssGuard(handle as isize));
                    crate::logger::log(
                        "info",
                        "audio",
                        "output thread registered with MMCSS Audio (critical)",
                    );
                }
            }
            for sample in data.iter_mut() {
                *sample = T::from_sample(mixer_rx.next().unwrap_or(0.0));
            }
        },
        |error| crate::logger::log("warn", "audio", &format!("output stream error: {error}")),
        None,
    )
}

/// Open a cpal stream with a larger fixed buffer than rodio's default and
/// register the callback thread with MMCSS. A 100+ ms output buffer absorbs
/// scheduler delays when the system is busy (opening a browser/app), which a
/// decode-side prefetch buffer cannot cover.
fn open_audio_output() -> Result<(rodio::Sink, AudioStream), String> {
    use rodio::cpal;
    use rodio::cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "没有默认音频输出设备".to_string())?;
    let name = device.name().unwrap_or_else(|_| "unknown".to_string());
    let supported = device
        .default_output_config()
        .map_err(|error| format!("读取音频输出配置失败: {error}"))?;
    let sample_format = supported.sample_format();
    let channels = supported.channels();
    let sample_rate = supported.sample_rate().0;
    let target_frames = ((sample_rate as f32 * 0.12) as u32).max(256);
    let buffer_size = match *supported.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => {
            cpal::BufferSize::Fixed(target_frames.clamp(min, max))
        }
        cpal::SupportedBufferSize::Unknown => cpal::BufferSize::Fixed(target_frames),
    };
    crate::logger::log(
        "info",
        "audio",
        &format!(
            "output device={name} channels={channels} rate={sample_rate} format={sample_format:?} buffer={buffer_size:?}"
        ),
    );
    let config = cpal::StreamConfig {
        channels,
        sample_rate: cpal::SampleRate(sample_rate),
        buffer_size,
    };
    let (sink, queue_rx) = rodio::Sink::new_idle();
    let (mixer, mixer_rx) = rodio::dynamic_mixer::mixer::<f32>(channels, sample_rate);
    mixer.add(queue_rx);
    let stream = match sample_format {
        cpal::SampleFormat::F32 => build_output_stream::<f32>(&device, &config, mixer_rx),
        cpal::SampleFormat::I16 => build_output_stream::<i16>(&device, &config, mixer_rx),
        cpal::SampleFormat::U16 => build_output_stream::<u16>(&device, &config, mixer_rx),
        cpal::SampleFormat::I32 => build_output_stream::<i32>(&device, &config, mixer_rx),
        cpal::SampleFormat::F64 => build_output_stream::<f64>(&device, &config, mixer_rx),
        other => return Err(format!("默认输出格式 {other:?} 暂不支持")),
    }
    .map_err(|error| format!("创建音频输出流失败: {error}"))?;
    stream
        .play()
        .map_err(|error| format!("启动音频输出流失败: {error}"))?;
    #[cfg(windows)]
    let device_id = default_output_device_id();
    Ok((
        sink,
        AudioStream {
            stream: AudioOutput::Custom(stream, mixer),
            description: format!("custom buffer={buffer_size:?} rate={sample_rate}"),
            #[cfg(windows)]
            device_id,
        },
    ))
}

/// Open the custom buffered output, falling back to rodio's default stream
/// when the device rejects the explicit configuration.
fn open_output_with_fallback() -> Result<(rodio::Sink, AudioStream), String> {
    match open_audio_output() {
        Ok(output) => Ok(output),
        Err(error) => {
            crate::logger::log(
                "warn",
                "audio",
                &format!("custom output failed: {error}; falling back to rodio default"),
            );
            let (stream, handle) = rodio::OutputStream::try_default()
                .map_err(|_| "无法打开系统音频输出".to_string())?;
            let sink =
                rodio::Sink::try_new(&handle).map_err(|_| "无法初始化音频播放器".to_string())?;
            #[cfg(windows)]
            let device_id = default_output_device_id();
            Ok((
                sink,
                AudioStream {
                    stream: AudioOutput::Rodio(stream),
                    description: "rodio default".to_string(),
                    #[cfg(windows)]
                    device_id,
                },
            ))
        }
    }
}

/// Result of feeding a decoded file into a sink.
struct SourceLoad {
    /// Position playback actually starts at, after clamping the resume point.
    position: f32,
    /// Duration reported by the decoder, when the container knows it.
    duration: Option<f32>,
    /// Set by the prefetch source when decoding stops, so the control thread
    /// can distinguish natural EOF from a truncated/corrupt file.
    end_state: Arc<Mutex<Option<audio_buffer::EndReason>>>,
}

/// Decode `path` into `sink`, seeking to `resume_at` when the decoded stream is
/// long enough. The sink is left paused; the caller decides whether to play.
/// `allow_near_end` keeps an output-device switch seamless in the last seconds
/// of a track, where the regular restore path prefers replaying from the start.
fn load_into_sink(
    sink: &rodio::Sink,
    path: &std::path::Path,
    resume_at: f32,
    allow_near_end: bool,
) -> Result<SourceLoad, String> {
    let file = std::fs::File::open(path).map_err(|error| format!("音频文件打开失败: {error}"))?;
    let decoder = rodio::Decoder::new(std::io::BufReader::new(file))
        .map_err(|error| format!("音频解码失败: {error}"))?;
    // The metadata duration can describe the full song even when the CDN
    // returns a 30 s VIP/copyright preview. Seeking past the decoded stream
    // makes the sink end at once, and the auto-next timer then starts a
    // different song. Clamp against the real decoded duration.
    let duration = rodio::Source::total_duration(&decoder)
        .map(audio_buffer::normalize_symphonia_duration)
        .map(|value| value.as_secs_f32());
    // With an unknown decoded length, do not seek: the stream may be a short
    // preview and would auto-next. An explicit user seek near the end is
    // allowed to land in the last seconds, but is clamped inside the file
    // instead of being reset to zero.
    let resume_from = if resume_at > 0.5 {
        match duration {
            Some(duration) if allow_near_end => resume_at.min((duration - 0.05).max(0.0)),
            Some(duration) if resume_at + 3.0 < duration => resume_at,
            _ => 0.0,
        }
    } else {
        0.0
    };
    if resume_at > 0.5 && resume_from == 0.0 {
        logger::log(
            "info",
            "audio",
            &format!(
                "resume clamped requested={resume_at:.1}s decoded={:.1}s",
                duration.unwrap_or(0.0)
            ),
        );
    }
    let want_resume = resume_from > 0.5;
    // Avoid decoding a full second at 0.0s when we are about to resume at a
    // later position.
    let prefill = if want_resume { 0.1 } else { 1.0 };
    let source = audio_buffer::PrefetchSource::new_with_prefill(decoder, prefill);
    let end_state = source.end_state();
    sink.append(source);
    // Keep the callback from consuming 0.0s samples before the seek applies.
    sink.pause();
    let position = if want_resume {
        match sink.try_seek(Duration::from_secs_f32(resume_from)) {
            Ok(()) => resume_from,
            Err(error) => {
                logger::log("warn", "audio", &format!("resume seek failed: {error:?}"));
                0.0
            }
        }
    } else {
        0.0
    };
    Ok(SourceLoad {
        position,
        duration,
        end_state,
    })
}

fn spawn_audio() -> AudioHandle {
    let (tx, rx) = mpsc::channel::<AudioCmd>();
    let snapshot = Arc::new(Mutex::new(AudioSnapshot::default()));
    let snap = snapshot.clone();
    std::thread::spawn(move || {
        let fail = |message: &str| {
            memory::set_audio_active(false);
            if let Ok(mut state) = snap.lock() {
                state.error = Some(message.to_string());
                // A permanent output failure is not tied to a track request;
                // use the sentinel token so the UI still surfaces it.
                state.token = u64::MAX;
                state.loaded = false;
                state.playing = false;
            }
        };
        let mut retry_error: Option<String> = None;
        let (sink, output) = loop {
            match open_output_with_fallback() {
                Ok(output) => break output,
                Err(message) => {
                    fail(&message);
                    if retry_error.as_deref() != Some(message.as_str()) {
                        crate::logger::log(
                            "warn",
                            "audio",
                            &format!("音频输出不可用，5 秒后重试: {message}"),
                        );
                        retry_error = Some(message);
                    }
                    std::thread::sleep(OUTPUT_RETRY_INTERVAL);
                }
            }
        };
        if retry_error.is_some() {
            crate::logger::log("info", "audio", "音频输出已恢复");
        }
        // Clear the permanent output-error snapshot once a device opens so the
        // queued commands (and the status timer) can proceed normally.
        if let Ok(mut state) = snap.lock() {
            if state.token == u64::MAX {
                state.position = 0.0;
                state.duration = 0.0;
                state.playing = false;
                state.loaded = false;
                state.ended = false;
                state.error = None;
                state.seek_error = None;
                state.end_reason = None;
                state.token = 0;
            }
        }
        // Only the Windows device watcher replaces the output at runtime.
        #[cfg(windows)]
        let (mut sink, mut output) = (sink, output);
        crate::logger::log("info", "audio", &format!("output {}", output.description));
        sink.set_volume(0.7);
        logger::log(
            "info",
            "audio",
            &format!(
                "decode buffer: {}s ahead, 1s prefill",
                audio_buffer::PREFETCH_SECONDS
            ),
        );
        let mut loaded = false;
        let mut current_token: u64 = 0;
        let mut last_token: u64 = 0;
        let mut decoded_duration: Option<f32> = None;
        let mut current_path: Option<PathBuf> = None;
        // The decoder thread may still hold the old cache file open for a few
        // ms after the sink is stopped, so retry deletion instead of leaking
        // one file per track transition on Windows.
        let mut pending_delete: Vec<PathBuf> = Vec::new();
        let mut pending_seek: Option<(u64, f32)> = None;
        // Commands drained while coalescing seek storms are replayed here so
        // PlayPause/Stop keep their order.
        let mut deferred: VecDeque<AudioCmd> = VecDeque::new();
        let mut current_end_state: Option<Arc<Mutex<Option<audio_buffer::EndReason>>>> = None;
        // Baseline for detecting audio dropouts: wall-clock time and sink
        // position. A 0.2 s underrun shows up as the position advancing less
        // than the elapsed wall time.
        let mut probe: Option<(Instant, f32)> = None;
        // Windows default endpoint is polled rather than subscribed to; this
        // keeps a device switch responsive without waking up too often.
        #[cfg(windows)]
        let mut next_output_check = Instant::now();
        loop {
            let command: Result<AudioCmd, mpsc::RecvTimeoutError> = match deferred.pop_front() {
                Some(command) => Ok(command),
                None => rx.recv_timeout(Duration::from_millis(120)),
            };
            match command {
                Ok(AudioCmd::Load {
                    path,
                    mut resume_at,
                    token,
                    autoplay,
                }) => {
                    if token < last_token {
                        pending_delete.push(path);
                        continue;
                    }
                    last_token = token;
                    sink.stop();
                    loaded = false;
                    decoded_duration = None;
                    probe = None;
                    current_end_state = None;
                    if let Some(old) = current_path.take() {
                        pending_delete.push(old);
                    }
                    let mut allow_near_end = false;
                    if let Some((pending_token, value)) = pending_seek.take() {
                        if pending_token == token {
                            resume_at = value;
                            allow_near_end = true;
                        }
                    }
                    match load_into_sink(&sink, &path, resume_at, allow_near_end) {
                        Ok(source) => {
                            if autoplay {
                                sink.play();
                            } else {
                                sink.pause();
                            }
                            loaded = true;
                            current_token = token;
                            decoded_duration = source.duration;
                            current_end_state = Some(source.end_state);
                            current_path = Some(path);
                            if let Ok(mut state) = snap.lock() {
                                state.position = source.position;
                                state.duration = source.duration.unwrap_or(0.0);
                                state.loaded = true;
                                state.playing = autoplay;
                                state.ended = false;
                                state.error = None;
                                state.seek_error = None;
                                state.end_reason = None;
                                state.token = token;
                            }
                        }
                        Err(error) => {
                            if let Ok(mut state) = snap.lock() {
                                state.position = 0.0;
                                state.duration = 0.0;
                                state.error = Some(error);
                                state.ended = false;
                                state.playing = false;
                                state.loaded = false;
                                state.seek_error = None;
                                state.end_reason = None;
                                state.token = token;
                            }
                            current_token = token;
                            pending_delete.push(path);
                        }
                    }
                }
                Ok(AudioCmd::Replay { token, autoplay }) => {
                    if token < last_token {
                        continue;
                    }
                    last_token = token;
                    sink.stop();
                    loaded = false;
                    decoded_duration = None;
                    current_end_state = None;
                    pending_seek = None;
                    probe = None;
                    if let Some(path) = current_path.clone() {
                        match load_into_sink(&sink, &path, 0.0, false) {
                            Ok(source) => {
                                if autoplay {
                                    sink.play();
                                } else {
                                    sink.pause();
                                }
                                loaded = true;
                                current_token = token;
                                decoded_duration = source.duration;
                                current_end_state = Some(source.end_state);
                                if let Ok(mut state) = snap.lock() {
                                    state.position = source.position;
                                    state.duration = source.duration.unwrap_or(0.0);
                                    state.loaded = true;
                                    state.playing = autoplay;
                                    state.ended = false;
                                    state.error = None;
                                    state.seek_error = None;
                                    state.end_reason = None;
                                    state.token = token;
                                }
                            }
                            Err(error) => {
                                current_token = token;
                                if let Some(old) = current_path.take() {
                                    pending_delete.push(old);
                                }
                                if let Ok(mut state) = snap.lock() {
                                    state.position = 0.0;
                                    state.duration = 0.0;
                                    state.error = Some(error);
                                    state.ended = false;
                                    state.playing = false;
                                    state.loaded = false;
                                    state.seek_error = None;
                                    state.end_reason = None;
                                    state.token = token;
                                }
                            }
                        }
                    } else {
                        current_token = token;
                        if let Ok(mut state) = snap.lock() {
                            state.position = 0.0;
                            state.duration = 0.0;
                            state.error = Some("无法重播：音频缓存不存在".to_string());
                            state.ended = false;
                            state.playing = false;
                            state.loaded = false;
                            state.seek_error = None;
                            state.end_reason = None;
                            state.token = token;
                        }
                    }
                }
                Ok(AudioCmd::PlayPause) => {
                    if loaded {
                        if sink.is_paused() {
                            sink.play();
                        } else {
                            sink.pause();
                        }
                        probe = None;
                    }
                }
                Ok(AudioCmd::Volume(value)) => sink.set_volume(value),
                Ok(AudioCmd::Seek { value, token }) => {
                    // Duration::from_secs_f32 panics on NaN/inf, and a
                    // malformed LRC timestamp can reach this path.
                    if !value.is_finite() {
                        logger::log("warn", "audio", "ignored non-finite seek");
                        continue;
                    }
                    if token == current_token && loaded {
                        let ceiling = decoded_duration
                            .map(|duration| (duration - 0.25).max(0.0))
                            .unwrap_or(86_400.0);
                        let mut target = value.clamp(0.0, ceiling);
                        // A drag or repeated click can queue several seeks
                        // while the control thread is busy. Keep only the
                        // newest one for this track; non-seek commands are
                        // replayed in order.
                        loop {
                            match rx.try_recv() {
                                Ok(AudioCmd::Seek {
                                    value: next,
                                    token: next_token,
                                }) => {
                                    if next_token == current_token {
                                        if next.is_finite() {
                                            target = next.clamp(0.0, ceiling);
                                        }
                                    } else {
                                        if next_token >= last_token {
                                            deferred.push_back(AudioCmd::Seek {
                                                value: next,
                                                token: next_token,
                                            });
                                        }
                                        break;
                                    }
                                }
                                Ok(other) => {
                                    deferred.push_back(other);
                                    break;
                                }
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => break,
                            }
                        }
                        let result = sink.try_seek(Duration::from_secs_f32(target));
                        if let Ok(mut state) = snap.lock() {
                            if result.is_err() {
                                state.seek_error = Some("定位失败，当前位置保持不变".to_string());
                            } else {
                                state.seek_error = None;
                            }
                        }
                        if let Err(error) = result {
                            logger::log("warn", "audio", &format!("seek failed: {error:?}"));
                        }
                        pending_seek = None;
                        probe = None;
                    } else if token >= last_token {
                        // The new track is still being resolved/downloaded;
                        // apply the seek as soon as its Load arrives.
                        pending_seek = Some((token, value));
                    }
                }
                Ok(AudioCmd::Stop { token }) => {
                    if token < last_token {
                        continue;
                    }
                    last_token = token;
                    sink.stop();
                    loaded = false;
                    current_token = 0;
                    decoded_duration = None;
                    pending_seek = None;
                    current_end_state = None;
                    probe = None;
                    if let Some(path) = current_path.take() {
                        pending_delete.push(path);
                    }
                    if let Ok(mut state) = snap.lock() {
                        state.position = 0.0;
                        state.duration = 0.0;
                        state.playing = false;
                        state.loaded = false;
                        state.ended = false;
                        state.error = None;
                        state.seek_error = None;
                        state.end_reason = None;
                        state.token = 0;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(path) = current_path.take() {
                        pending_delete.push(path);
                    }
                    memory::set_audio_active(false);
                    break;
                }
            }
            let now = Instant::now();
            // Windows keeps an existing WASAPI stream on its original endpoint
            // when the system default changes. Follow the new default by
            // rebuilding the output and resuming the current track there.
            #[cfg(windows)]
            if now >= next_output_check {
                next_output_check = now + Duration::from_millis(750);
                if let Some(device_id) = default_output_device_id() {
                    if output.device_id.as_deref() != Some(device_id.as_str()) {
                        let position = sink.get_pos().as_secs_f32();
                        let volume = sink.volume();
                        let was_playing = loaded && !sink.is_paused() && !sink.empty();
                        let reload_path = if loaded { current_path.clone() } else { None };
                        match open_output_with_fallback() {
                            Ok((new_sink, new_output)) => {
                                logger::log(
                                    "info",
                                    "audio",
                                    &format!(
                                        "default output changed; reopened {}",
                                        new_output.description
                                    ),
                                );
                                new_sink.set_volume(volume);
                                if let Some(path) = reload_path {
                                    match load_into_sink(&new_sink, &path, position, true) {
                                        Ok(source) => {
                                            if was_playing {
                                                new_sink.play();
                                            } else {
                                                new_sink.pause();
                                            }
                                            decoded_duration = source.duration;
                                            current_end_state = Some(source.end_state);
                                            if let Ok(mut state) = snap.lock() {
                                                state.position = source.position;
                                                state.duration = source.duration.unwrap_or(0.0);
                                                state.playing = was_playing;
                                                state.error = None;
                                                state.seek_error = None;
                                                state.end_reason = None;
                                            }
                                        }
                                        Err(error) => {
                                            logger::log(
                                                "warn",
                                                "audio",
                                                &format!("resuming on new output failed: {error}"),
                                            );
                                            loaded = false;
                                            if let Ok(mut state) = snap.lock() {
                                                state.loaded = false;
                                                state.playing = false;
                                                state.error = Some(error);
                                            }
                                        }
                                    }
                                }
                                sink = new_sink;
                                output = new_output;
                                probe = None;
                            }
                            Err(error) => {
                                logger::log(
                                    "warn",
                                    "audio",
                                    &format!(
                                        "reopening output after default change failed: {error}"
                                    ),
                                );
                                // Do not retry every poll while no usable
                                // device exists; the backoff picks it up once
                                // the device or default is available again.
                                next_output_check = now + Duration::from_secs(5);
                            }
                        }
                    }
                }
            }
            let position = sink.get_pos().as_secs_f32();
            let playing = loaded && !sink.empty() && !sink.is_paused();
            let ended = loaded && sink.empty();
            memory::set_audio_active(playing);
            if playing {
                match probe {
                    Some((at, at_position)) if now.duration_since(at) >= Duration::from_secs(2) => {
                        let wall = now.duration_since(at).as_secs_f32();
                        let advance = position - at_position;
                        if advance + 0.25 < wall {
                            logger::log(
                                "warn",
                                "audio",
                                &format!(
                                    "playback gap {:.0}ms: advanced {:.2}s over {:.2}s wall, position {:.2}s",
                                    (wall - advance).max(0.0) * 1000.0,
                                    advance.max(0.0),
                                    wall,
                                    position
                                ),
                            );
                        }
                        probe = Some((now, position));
                    }
                    None => probe = Some((now, position)),
                    _ => {}
                }
            } else {
                probe = None;
            }
            if ended {
                loaded = false;
            }
            if let Ok(mut state) = snap.lock() {
                state.position = position;
                state.playing = playing;
                state.loaded = loaded;
                state.duration = decoded_duration.unwrap_or(0.0);
                state.token = current_token;
                if ended {
                    let reason = current_end_state
                        .as_ref()
                        .and_then(|slot| slot.lock().ok().and_then(|reason| *reason))
                        .unwrap_or(audio_buffer::EndReason::Eof);
                    // A trial is intentionally short; the UI handles its end
                    // separately. Any other early EOF is a decode/truncation
                    // failure and must not auto-advance.
                    let natural = CURRENT_TRIAL.load(Ordering::Relaxed)
                        || (reason == audio_buffer::EndReason::Eof
                            && audio_buffer::natural_end(position, decoded_duration));
                    if natural {
                        state.ended = true;
                        state.end_reason = Some(audio_buffer::EndReason::Eof);
                    } else {
                        state.ended = false;
                        state.loaded = false;
                        state.playing = false;
                        state.end_reason = Some(audio_buffer::EndReason::DecodeFailed);
                        state.error =
                            Some("音频数据不完整或解码失败，已停止自动切换下一首".to_string());
                    }
                }
            }
            pending_delete.retain(|path| match fs::remove_file(path) {
                Ok(()) => false,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
            });
        }
    });
    AudioHandle { tx, snapshot }
}

fn ambient_background() -> Image {
    // Pre-composite the two Tauri-style ambient glows over the black shell.
    // Drawing one opaque image is much cheaper for the software renderer than
    // evaluating two full-window radial gradients on every scrolled frame.
    let width = 1200u32;
    let height = 760u32;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let pixels = buffer.make_mut_bytes();
    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - 240.0;
            let dy = y as f32 - 200.0;
            let red = (1.0 - (dx * dx + dy * dy).sqrt() / 560.0).max(0.0);
            let dx = x as f32 - 890.0;
            let dy = y as f32 - 450.0;
            let purple = (1.0 - (dx * dx + dy * dy).sqrt() / 520.0).max(0.0);
            let r = 201.0 * 0.086 * red + 107.0 * 0.070 * purple;
            let g = 32.0 * 0.086 * red + 63.0 * 0.070 * purple;
            let b = 39.0 * 0.086 * red + 160.0 * 0.070 * purple;
            let index = ((y * width + x) * 4) as usize;
            pixels[index] = r.min(255.0) as u8;
            pixels[index + 1] = g.min(255.0) as u8;
            pixels[index + 2] = b.min(255.0) as u8;
            pixels[index + 3] = 255;
        }
    }
    Image::from_rgba8(buffer)
}

/// Public web URL for the currently open detail page. IDs come from the
/// NetEase API and are numeric; anything else is rejected to keep the URL safe.
fn detail_share_url(kind: &str, id: &str) -> Option<String> {
    if kind == "daily" {
        return Some("https://music.163.com/#/discover/recommend".to_string());
    }
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    match kind {
        "playlist" => Some(format!("https://music.163.com/#/playlist?id={id}")),
        "artist" => Some(format!("https://music.163.com/#/artist?id={id}")),
        "album" => Some(format!("https://music.163.com/#/album?id={id}")),
        _ => None,
    }
}

fn open_external_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" || parsed.host_str() != Some("music.163.com") {
        return false;
    }
    #[cfg(windows)]
    {
        // `start` is a cmd builtin; the empty title argument protects URLs
        // containing `&` from being parsed as a second command.
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .is_ok()
    }
}

fn color_for(id: &str) -> Color {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    let value = hasher.finish();
    Color::from_rgb_u8(
        (40 + (value & 0x7f)) as u8,
        (40 + ((value >> 8) & 0x7f)) as u8,
        (50 + ((value >> 16) & 0x7f)) as u8,
    )
}

fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn format_clock(seconds: f32) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

fn initial_for(name: &str) -> String {
    name.chars()
        .next()
        .map(|character| character.to_uppercase().to_string())
        .unwrap_or_else(|| "D".to_string())
}

fn track_item(track: &netease::TrackDto, cover: Option<Image>) -> TrackItem {
    TrackItem {
        id: track.id.clone().into(),
        title: track.name.clone().into(),
        artist: track.artist.clone().into(),
        meta: track.album.clone().into(),
        duration: format_duration(track.duration_ms).into(),
        quality: track.quality.clone().into(),
        cover: cover.unwrap_or_default(),
        tint: color_for(&track.id),
        unavailable: is_track_unavailable(&track.id),
    }
}

fn playlist_items_for_ui(items: &[netease::PlaylistDto]) -> Vec<PlaylistItem> {
    items
        .iter()
        .map(|playlist| PlaylistItem {
            id: playlist.id.clone().into(),
            title: playlist.name.clone().into(),
            meta: format!("{} · {} 首", playlist.creator, playlist.track_count).into(),
            cover: Image::default(),
            tint: color_for(&playlist.id),
            pinned: false,
        })
        .collect()
}

fn playlist_items_with_covers(
    items: &[netease::PlaylistDto],
    target: PlaylistTarget,
    covers: &CoverImages,
) -> Vec<PlaylistItem> {
    let size = playlist_cover_size(target);
    items
        .iter()
        .map(|playlist| {
            let endpoint = cover_url(&playlist.cover_url, size);
            PlaylistItem {
                id: playlist.id.clone().into(),
                title: playlist.name.clone().into(),
                meta: format!("{} · {} 首", playlist.creator, playlist.track_count).into(),
                cover: covers
                    .get(&endpoint)
                    .map(|buffer| Image::from_rgba8(buffer.clone()))
                    .unwrap_or_default(),
                tint: color_for(&playlist.id),
                pinned: false,
            }
        })
        .collect()
}

fn artist_items_for_ui(items: &[netease::ArtistInfo]) -> Vec<PlaylistItem> {
    items
        .iter()
        .map(|artist| {
            let meta = if artist.aliases.is_empty() {
                format!("歌手 · {} 首歌曲", artist.song_count)
            } else {
                format!("歌手 · {}", artist.aliases.join(" / "))
            };
            PlaylistItem {
                id: artist.id.clone().into(),
                title: artist.name.clone().into(),
                meta: meta.into(),
                cover: Image::default(),
                tint: color_for(&artist.id),
                pinned: false,
            }
        })
        .collect()
}

fn album_items_for_ui(items: &[netease::AlbumInfo]) -> Vec<PlaylistItem> {
    items
        .iter()
        .map(|album| PlaylistItem {
            id: album.id.clone().into(),
            title: album.name.clone().into(),
            meta: if album.artist.is_empty() {
                "专辑".to_string()
            } else {
                format!("专辑 · {}", album.artist)
            }
            .into(),
            cover: Image::default(),
            tint: color_for(&album.id),
            pinned: false,
        })
        .collect()
}

#[derive(Clone, Copy)]
enum PlaylistTarget {
    Home,
    RecommendAll,
    Library,
    Search,
    SearchArtists,
    SearchAlbums,
    DetailAlbums,
}

fn playlist_cover_size(target: PlaylistTarget) -> u32 {
    match target {
        PlaylistTarget::Home | PlaylistTarget::RecommendAll | PlaylistTarget::Search => 256,
        PlaylistTarget::Library
        | PlaylistTarget::SearchArtists
        | PlaylistTarget::SearchAlbums
        | PlaylistTarget::DetailAlbums => 120,
    }
}

fn playlist_model_for(ui: &AppWindow, target: PlaylistTarget) -> ModelRc<PlaylistItem> {
    match target {
        PlaylistTarget::Home => ui.get_playlists(),
        PlaylistTarget::RecommendAll => ui.get_recommend_all(),
        PlaylistTarget::Library => ui.get_library_playlists(),
        PlaylistTarget::Search => ui.get_search_playlists(),
        PlaylistTarget::SearchArtists => ui.get_search_artists(),
        PlaylistTarget::SearchAlbums => ui.get_search_albums(),
        PlaylistTarget::DetailAlbums => ui.get_detail_albums(),
    }
}

async fn load_playlist_covers(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    target: PlaylistTarget,
    playlists: Vec<netease::PlaylistDto>,
    limit: usize,
    guard: CoverGuard,
) {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    let size = playlist_cover_size(target);
    for (index, playlist) in playlists.into_iter().take(limit).enumerate() {
        let endpoint = cover_url(&playlist.cover_url, size);
        if endpoint.is_empty() {
            continue;
        }
        let state = state.clone();
        let semaphore = semaphore.clone();
        let playlist_id = playlist.id.clone();
        tasks.spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return None;
            };
            tokio::time::timeout(Duration::from_secs(8), fetch_cover(&state, endpoint))
                .await
                .ok()
                .flatten()
                .map(|path| (index, playlist_id, path))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        let Ok(Some((index, playlist_id, path))) = joined else {
            continue;
        };
        if !guard.valid(state.as_ref()) {
            return;
        }
        let decode_path = path.clone();
        let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
            .await
            .ok()
            .flatten();
        let Some(image) = image else {
            cover_cache::forget_path(&path);
            continue;
        };
        if !guard.valid(state.as_ref()) {
            return;
        }
        let ui_state = state.clone();
        update_ui(&ui, move |ui| {
            if !guard.valid(ui_state.as_ref()) {
                return;
            }
            let model = playlist_model_for(ui, target);
            let cover = Image::from_rgba8(image);
            set_playlist_cover_by_id(&model, index, &playlist_id, cover);
        });
    }
}

async fn load_cover_refs(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    target: PlaylistTarget,
    items: Vec<(String, String)>,
    size: u32,
    limit: usize,
) {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    for (index, (id, url)) in items.into_iter().take(limit).enumerate() {
        let endpoint = cover_url(&url, size);
        if endpoint.is_empty() {
            continue;
        }
        let state = state.clone();
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return None;
            };
            tokio::time::timeout(Duration::from_secs(8), fetch_cover(&state, endpoint))
                .await
                .ok()
                .flatten()
                .map(|path| (index, id, path))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        let Ok(Some((index, id, path))) = joined else {
            continue;
        };
        let decode_path = path.clone();
        let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
            .await
            .ok()
            .flatten();
        let Some(image) = image else {
            cover_cache::forget_path(&path);
            continue;
        };
        update_ui(&ui, move |ui| {
            let model = playlist_model_for(ui, target);
            let Some(mut item) = model.row_data(index) else {
                return;
            };
            if item.id.as_str() != id.as_str() {
                return;
            }
            item.cover = Image::from_rgba8(image);
            model.set_row_data(index, item);
        });
    }
}

/// Must run on the UI thread: it decodes cached covers into Slint images.
fn track_items_for_ui(items: &[netease::TrackDto]) -> Vec<TrackItem> {
    items.iter().map(|track| track_item(track, None)).collect()
}

fn lyric_result_items_for_ui(items: &[netease::LyricSearchDto]) -> Vec<LyricResultItem> {
    items
        .iter()
        .map(|item| LyricResultItem {
            track: track_item(&item.track, None),
            lines: item.lines.join(" / ").into(),
        })
        .collect()
}

fn lyric_cover_endpoint(item: &netease::LyricSearchDto, index: usize) -> String {
    cover_url(
        &item.track.cover_url,
        track_cover_size(TrackTarget::Search, index),
    )
}

#[derive(Clone, Copy)]
enum TrackTarget {
    Recent,
    Daily,
    New,
    LibraryRecent,
    Search,
    Detail,
    Queue,
}

fn track_cover_size(target: TrackTarget, index: usize) -> u32 {
    match target {
        TrackTarget::Recent | TrackTarget::Daily | TrackTarget::New => {
            if index < 40 {
                256
            } else {
                120
            }
        }
        TrackTarget::LibraryRecent | TrackTarget::Search | TrackTarget::Queue => 120,
        TrackTarget::Detail => 80,
    }
}

fn track_items_with_covers(
    items: &[netease::TrackDto],
    target: TrackTarget,
    covers: &CoverImages,
) -> Vec<TrackItem> {
    items
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let endpoint = cover_url(&track.cover_url, track_cover_size(target, index));
            track_item(
                track,
                covers
                    .get(&endpoint)
                    .map(|buffer| Image::from_rgba8(buffer.clone())),
            )
        })
        .collect()
}

fn track_model_for(ui: &AppWindow, target: TrackTarget) -> ModelRc<TrackItem> {
    match target {
        TrackTarget::Recent => ui.get_recent_tracks(),
        TrackTarget::Daily => ui.get_daily_tracks(),
        TrackTarget::New => ui.get_new_tracks(),
        TrackTarget::LibraryRecent => ui.get_library_tracks(),
        TrackTarget::Search => ui.get_search_tracks(),
        TrackTarget::Detail => ui.get_detail_tracks(),
        TrackTarget::Queue => ui.get_queue_tracks(),
    }
}

fn set_playlist_cover_by_id(
    model: &ModelRc<PlaylistItem>,
    preferred_index: usize,
    id: &str,
    cover: Image,
) {
    if model
        .row_data(preferred_index)
        .is_some_and(|item| item.id.as_str() == id)
    {
        if let Some(mut item) = model.row_data(preferred_index) {
            item.cover = cover;
            model.set_row_data(preferred_index, item);
        }
        return;
    }
    for index in 0..model.row_count() {
        let Some(mut item) = model.row_data(index) else {
            continue;
        };
        if item.id.as_str() == id {
            item.cover = cover;
            model.set_row_data(index, item);
            return;
        }
    }
}

fn set_track_cover_by_id(
    model: &ModelRc<TrackItem>,
    preferred_index: usize,
    id: &str,
    cover: Image,
) {
    if model
        .row_data(preferred_index)
        .is_some_and(|item| item.id.as_str() == id)
    {
        if let Some(mut item) = model.row_data(preferred_index) {
            item.cover = cover;
            model.set_row_data(preferred_index, item);
        }
        return;
    }
    for index in 0..model.row_count() {
        let Some(mut item) = model.row_data(index) else {
            continue;
        };
        if item.id.as_str() == id {
            item.cover = cover;
            model.set_row_data(index, item);
            return;
        }
    }
}

fn grey_out_track_in_model(model: &ModelRc<TrackItem>, id: &str) {
    for index in 0..model.row_count() {
        let Some(mut item) = model.row_data(index) else {
            continue;
        };
        if item.id.as_str() == id && !item.unavailable {
            item.unavailable = true;
            model.set_row_data(index, item);
        }
    }
}

/// Must run on the UI thread: mutates the Slint row models in place.
fn apply_track_unavailable_to_ui(ui: &AppWindow, id: &str) {
    for model in [
        ui.get_recent_tracks(),
        ui.get_daily_tracks(),
        ui.get_new_tracks(),
        ui.get_library_tracks(),
        ui.get_search_tracks(),
        ui.get_detail_tracks(),
        ui.get_queue_tracks(),
    ] {
        grey_out_track_in_model(&model, id);
    }
    let lyrics = ui.get_search_lyrics();
    for index in 0..lyrics.row_count() {
        let Some(mut item) = lyrics.row_data(index) else {
            continue;
        };
        if item.track.id.as_str() == id && !item.track.unavailable {
            item.track.unavailable = true;
            lyrics.set_row_data(index, item);
        }
    }
}

async fn load_track_covers(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    target: TrackTarget,
    tracks: Vec<netease::TrackDto>,
    limit: usize,
    guard: CoverGuard,
) {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    for (index, track) in tracks.into_iter().take(limit).enumerate() {
        let size = track_cover_size(target, index);
        let endpoint = cover_url(&track.cover_url, size);
        if endpoint.is_empty() {
            continue;
        }
        let state = state.clone();
        let semaphore = semaphore.clone();
        let track_id = track.id.clone();
        tasks.spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return None;
            };
            tokio::time::timeout(Duration::from_secs(8), fetch_cover(&state, endpoint))
                .await
                .ok()
                .flatten()
                .map(|path| (index, track_id, path))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        let Ok(Some((index, track_id, path))) = joined else {
            continue;
        };
        if !guard.valid(state.as_ref()) {
            return;
        }
        let decode_path = path.clone();
        let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
            .await
            .ok()
            .flatten();
        let Some(image) = image else {
            cover_cache::forget_path(&path);
            continue;
        };
        if !guard.valid(state.as_ref()) {
            return;
        }
        let ui_state = state.clone();
        update_ui(&ui, move |ui| {
            if !guard.valid(ui_state.as_ref()) {
                return;
            }
            let model = track_model_for(ui, target);
            let cover = Image::from_rgba8(image);
            set_track_cover_by_id(&model, index, &track_id, cover);
        });
    }
}

async fn load_lyric_covers(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    lyrics: Vec<netease::LyricSearchDto>,
    limit: usize,
) {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    for (index, item) in lyrics.into_iter().take(limit).enumerate() {
        let endpoint = lyric_cover_endpoint(&item, index);
        if endpoint.is_empty() {
            continue;
        }
        let state = state.clone();
        let semaphore = semaphore.clone();
        let track_id = item.track.id.clone();
        tasks.spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return None;
            };
            if let Some(path) = cover_endpoint_variants(&endpoint)
                .into_iter()
                .find_map(|candidate| cover_cache::cached_path(&candidate))
            {
                return Some((index, track_id, path));
            }
            tokio::time::timeout(Duration::from_secs(8), fetch_cover(&state, endpoint))
                .await
                .ok()
                .flatten()
                .map(|path| (index, track_id, path))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        let Ok(Some((index, track_id, path))) = joined else {
            continue;
        };
        let decode_path = path.clone();
        let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
            .await
            .ok()
            .flatten();
        let Some(image) = image else {
            cover_cache::forget_path(&path);
            continue;
        };
        update_ui(&ui, move |ui| {
            let model = ui.get_search_lyrics();
            let Some(mut item) = model.row_data(index) else {
                return;
            };
            if item.track.id.as_str() != track_id.as_str() {
                return;
            }
            item.track.cover = Image::from_rgba8(image);
            model.set_row_data(index, item);
        });
    }
}

fn update_ui<F: FnOnce(&AppWindow) + Send + 'static>(ui: &Weak<AppWindow>, f: F) {
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            f(&ui);
        }
    });
}

fn blurred_backdrop_buffer(path: &std::path::Path) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let source = image::open(path).ok()?;
    // Generate the blur at a size that still looks smooth when stretched to
    // the window. A 24/180px source is what made the old backdrop look blocky.
    let small = source.resize_to_fill(640, 400, image::imageops::FilterType::Triangle);
    let blurred = small.fast_blur(24.0);
    let rgba = blurred.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(rgba.as_raw());
    Some(buffer)
}

/// Drop the current and previous artwork together so a track without a cover
/// shows the placeholder instead of the previous track's image.
fn reset_current_art(ui: &AppWindow) {
    ui.set_current_cover_image(Image::default());
    ui.set_previous_cover_image(Image::default());
    ui.set_current_backdrop(Image::default());
    ui.set_previous_backdrop(Image::default());
    ui.set_cover_fade(1.0);
    ui.set_backdrop_fade(1.0);
}

/// Install new cover/backdrop images with a short cross-fade. The old image
/// stays underneath until the new one has been decoded and the UI has had a
/// chance to start the fade; rapid track switches never clear the previous
/// image first.
fn apply_current_art(
    ui: &AppWindow,
    track_id: &str,
    image: Option<SharedPixelBuffer<Rgba8Pixel>>,
    backdrop: Option<SharedPixelBuffer<Rgba8Pixel>>,
) {
    if let Some(image) = image {
        let old = ui.get_current_cover_image();
        ui.set_previous_cover_image(old);
        ui.set_cover_fade(0.0);
        ui.set_current_cover_image(Image::from_rgba8(image));
        let handle = ui.as_weak();
        let id = track_id.to_string();
        Timer::single_shot(Duration::from_millis(20), move || {
            if let Some(ui) = handle.upgrade() {
                if ui.get_current_id().as_str() == id {
                    ui.set_cover_fade(1.0);
                }
            }
        });
    }
    if let Some(backdrop) = backdrop {
        let old = ui.get_current_backdrop();
        ui.set_previous_backdrop(old);
        ui.set_backdrop_fade(0.0);
        ui.set_current_backdrop(Image::from_rgba8(backdrop));
        let handle = ui.as_weak();
        let id = track_id.to_string();
        Timer::single_shot(Duration::from_millis(20), move || {
            if let Some(ui) = handle.upgrade() {
                if ui.get_current_id().as_str() == id {
                    ui.set_backdrop_fade(1.0);
                }
            }
        });
    }
}

/// Regenerate the blurred cover backdrop for the current track after a
/// display pref changes. Decoding stays off the UI thread.
fn refresh_current_backdrop(
    runtime: &Arc<tokio::runtime::Runtime>,
    ui: Weak<AppWindow>,
    prefs: &Arc<Mutex<Prefs>>,
) {
    let snapshot = prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
    if snapshot.low_power || !snapshot.cover_accent {
        return;
    }
    let Some((id, path)) = current_art().lock().ok().and_then(|slot| slot.clone()) else {
        return;
    };
    runtime.spawn(async move {
        let buffer = tokio::task::spawn_blocking(move || blurred_backdrop_buffer(&path))
            .await
            .ok()
            .flatten();
        let Some(buffer) = buffer else { return };
        update_ui(&ui, move |ui| {
            if ui.get_current_id().as_str() == id.as_str() {
                apply_current_art(ui, &id, None, Some(buffer));
            }
        });
    });
}

fn cover_buffer(path: &std::path::Path) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let rgba = image::open(path).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(rgba.as_raw());
    Some(buffer)
}

static STATUS_GENERATION: AtomicU64 = AtomicU64::new(0);
static HOME_GENERATION: AtomicU64 = AtomicU64::new(0);
static LIBRARY_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Account that populated the in-memory catalog, so a section failure after an
/// account switch never falls back to the previous user's rows.
static HOME_ACCOUNT: OnceLock<Arc<Mutex<String>>> = OnceLock::new();
static LIBRARY_ACCOUNT: OnceLock<Arc<Mutex<String>>> = OnceLock::new();

fn catalog_owner(slot: &'static OnceLock<Arc<Mutex<String>>>) -> String {
    slot.get()
        .and_then(|owner| owner.lock().ok().map(|owner| owner.clone()))
        .unwrap_or_default()
}

fn set_catalog_owner(slot: &'static OnceLock<Arc<Mutex<String>>>, account_id: &str) {
    let owner = slot.get_or_init(|| Arc::new(Mutex::new(String::new())));
    if let Ok(mut owner) = owner.lock() {
        *owner = account_id.to_string();
    }
}

fn home_generation_valid(state: &AppState, epoch: u64, generation: u64) -> bool {
    state.session_epoch() == epoch
        && HOME_GENERATION.load(Ordering::Relaxed) == generation
        && !auth::session_expired()
}

fn library_generation_valid(state: &AppState, epoch: u64, generation: u64) -> bool {
    state.session_epoch() == epoch
        && LIBRARY_GENERATION.load(Ordering::Relaxed) == generation
        && !auth::session_expired()
}

/// Background cover work must not write into a page populated by another
/// session or another refresh generation.
#[derive(Clone, Copy)]
enum CoverGuard {
    Epoch(u64),
    Home { epoch: u64, generation: u64 },
    Library { epoch: u64, generation: u64 },
}

impl CoverGuard {
    fn valid(self, state: &AppState) -> bool {
        match self {
            Self::Epoch(epoch) => state.session_epoch() == epoch && !auth::session_expired(),
            Self::Home { epoch, generation } => home_generation_valid(state, epoch, generation),
            Self::Library { epoch, generation } => {
                library_generation_valid(state, epoch, generation)
            }
        }
    }
}
static WINDOW_RESTORED: AtomicBool = AtomicBool::new(false);
static WINDOW_MINIMIZED: AtomicBool = AtomicBool::new(false);
static WINDOW_BACKGROUNDED: AtomicBool = AtomicBool::new(false);
/// Last value sent to SMTC. Kept in one place so a direct update from
/// `start_track`/errors and the 400 ms UI timer cannot diverge.
static MEDIA_PLAYING: AtomicBool = AtomicBool::new(false);
/// True while the currently resolved track was served as a 30s trial. The
/// player must not silently auto-advance at the trial boundary.
static CURRENT_TRIAL: AtomicBool = AtomicBool::new(false);
/// Consecutive automatic skips of unavailable tracks. Reset by explicit user
/// playback actions and on any successful resolution.
static AUTO_SKIP_STREAK: AtomicU32 = AtomicU32::new(0);
const MAX_AUTO_SKIP_TRACKS: u32 = 8;

/// Per-session availability knowledge for lazily checked tracks. Lock order:
/// any other lock (player, UI model access is on the UI thread) may be held
/// before this registry; it never takes another lock while held.
#[derive(Default)]
struct TrackAvailability {
    unavailable: HashSet<String>,
    checked: HashSet<String>,
    checking: HashSet<String>,
}

impl TrackAvailability {
    fn is_unavailable(&self, id: &str) -> bool {
        self.unavailable.contains(id)
    }

    fn mark_unavailable(&mut self, id: &str) -> bool {
        self.checking.remove(id);
        self.unavailable.insert(id.to_string())
    }

    fn mark_available(&mut self, id: &str) {
        self.checked.insert(id.to_string());
        self.checking.remove(id);
    }

    fn begin_check(&mut self, id: &str) -> bool {
        if self.unavailable.contains(id) || self.checked.contains(id) || self.checking.contains(id)
        {
            return false;
        }
        self.checking.insert(id.to_string());
        true
    }

    fn finish_check_unknown(&mut self, id: &str) {
        self.checking.remove(id);
    }
}

static TRACK_AVAILABILITY: OnceLock<Mutex<TrackAvailability>> = OnceLock::new();

fn track_availability() -> &'static Mutex<TrackAvailability> {
    TRACK_AVAILABILITY.get_or_init(|| Mutex::new(TrackAvailability::default()))
}

fn is_track_unavailable(id: &str) -> bool {
    track_availability()
        .lock()
        .map(|tracks| tracks.is_unavailable(id))
        .unwrap_or(false)
}

fn mark_track_unavailable(id: &str) -> bool {
    let newly = track_availability()
        .lock()
        .map(|mut tracks| tracks.mark_unavailable(id))
        .unwrap_or(false);
    if newly {
        logger::log("info", "track", &format!("track unavailable id={id}"));
    }
    newly
}

fn mark_track_available(id: &str) {
    if let Ok(mut tracks) = track_availability().lock() {
        tracks.mark_available(id);
    }
}

fn begin_track_check(id: &str) -> bool {
    track_availability()
        .lock()
        .map(|mut tracks| tracks.begin_check(id))
        .unwrap_or(false)
}

fn finish_track_check_unknown(id: &str) {
    if let Ok(mut tracks) = track_availability().lock() {
        tracks.finish_check_unknown(id);
    }
}

/// Serializes playback persistence with logout clearing the queue and removing
/// `last-playback.json`. Lock order: `PLAYBACK_SAVE_LOCK` -> `player.lock()`.
static PLAYBACK_SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Last quality request/result, persisted with the saved player so a restart
/// can show the level that was actually granted instead of the settings tier.
#[derive(Clone, Default)]
struct PlayerQuality {
    actual: String,
    requested: String,
}

static CURRENT_QUALITY: OnceLock<Arc<Mutex<PlayerQuality>>> = OnceLock::new();

fn current_quality_slot() -> &'static Arc<Mutex<PlayerQuality>> {
    CURRENT_QUALITY.get_or_init(|| Arc::new(Mutex::new(PlayerQuality::default())))
}

fn detail_cache(
) -> &'static Arc<Mutex<std::collections::HashMap<(String, String), DetailHeaderEntry>>> {
    static CACHE: OnceLock<
        Arc<Mutex<std::collections::HashMap<(String, String), DetailHeaderEntry>>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
}

fn cached_detail(kind: &str, id: &str) -> Option<DetailHeaderEntry> {
    detail_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&(kind.to_string(), id.to_string())).cloned())
}

fn sync_catalog_detail(catalog: &Arc<Mutex<Catalog>>, tracks: &[netease::TrackDto]) {
    if let Ok(mut catalog) = catalog.lock() {
        catalog.detail = tracks.to_vec();
    }
}

fn cache_detail(entry: &DetailHeaderEntry) {
    if let Ok(mut cache) = detail_cache().lock() {
        cache.insert((entry.kind.clone(), entry.id.clone()), entry.clone());
    }
}

fn update_cached_subscription(kind: &str, id: &str, subscribed: bool) {
    if let Ok(mut cache) = detail_cache().lock() {
        if let Some(entry) = cache.get_mut(&(kind.to_string(), id.to_string())) {
            entry.subscribed = subscribed;
        }
    }
}

fn clear_detail_cache() {
    if let Ok(mut cache) = detail_cache().lock() {
        cache.clear();
    }
}

/// Returns whether the page already displays this exact detail entry and the
/// scroll position that should remain on screen. Refresh/retry responses for
/// the same detail must not reset a scroll position the user has moved.
fn detail_header_presentation(
    page: &str,
    current_kind: &str,
    current_id: &str,
    entry_kind: &str,
    entry_id: &str,
    current_scroll: f32,
    requested_scroll: f32,
) -> (bool, f32) {
    let same_detail = page == "detail" && current_kind == entry_kind && current_id == entry_id;
    let scroll = if same_detail {
        current_scroll
    } else {
        requested_scroll
    };
    (same_detail, scroll)
}

fn apply_detail_header(ui: &AppWindow, entry: &DetailHeaderEntry, scroll: f32) {
    let page = ui.get_page();
    let current_kind = ui.get_detail_kind();
    let current_id = ui.get_detail_id();
    let (same_detail, applied_scroll) = detail_header_presentation(
        page.as_str(),
        current_kind.as_str(),
        current_id.as_str(),
        entry.kind.as_str(),
        entry.id.as_str(),
        ui.get_detail_scroll_y(),
        scroll,
    );
    if page.as_str() != "detail" {
        switch_page(ui, "detail");
    }
    ui.set_detail_kind(entry.kind.clone().into());
    ui.set_detail_id(entry.id.clone().into());
    ui.set_detail_title(entry.title.clone().into());
    ui.set_detail_meta(entry.meta.clone().into());
    ui.set_detail_description(entry.description.clone().into());
    ui.set_detail_first_id(entry.first_id.clone().into());
    ui.set_detail_cover_tint(color_for(&entry.id));
    if !same_detail {
        ui.set_detail_backdrop(Image::default());
    }
    ui.set_detail_subscribed(entry.subscribed);
    ui.set_detail_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
        &entry.tracks,
    )))));
    let albums = album_items_for_ui(&entry.albums);
    ui.set_detail_albums(ModelRc::from(Rc::new(VecModel::from(albums))));
    ui.set_detail_load_failed(false);
    ui.set_detail_scroll_y(applied_scroll);
}

fn sync_search_origin_for_page(
    ui: &AppWindow,
    search_origin: &Arc<Mutex<Vec<SearchOrigin>>>,
    target_page: &str,
) {
    if target_page == "search" {
        let has_origin = search_origin
            .lock()
            .map(|stack| !stack.is_empty())
            .unwrap_or(false);
        ui.set_search_has_origin(has_origin);
    } else {
        if let Ok(mut stack) = search_origin.lock() {
            clear_search_origin(&mut stack);
        }
        ui.set_search_has_origin(false);
    }
}

fn capture_detail_entry(ui: &AppWindow) -> Option<DetailEntry> {
    if ui.get_page().as_str() != "detail" {
        return None;
    }
    let kind = ui.get_detail_kind().to_string();
    let id = ui.get_detail_id().to_string();
    if kind.is_empty() || id.is_empty() || kind == "daily" {
        return None;
    }
    Some(DetailEntry {
        kind,
        id,
        origin: ui.get_detail_origin().to_string(),
        scroll: ui.get_detail_scroll_y(),
    })
}

/// Refreshing/retrying the detail page that is already on screen must not
/// push a duplicate entry onto the back stack.
fn detail_entry_for_history(
    current: Option<DetailEntry>,
    target_kind: &str,
    target_id: &str,
) -> Option<DetailEntry> {
    current.filter(|entry| entry.kind != target_kind || entry.id != target_id)
}

/// A detail response may only touch the UI when it is still the latest request
/// and the page still shows either the requested detail, the detail that was
/// on screen when this open started, or the non-detail page that started it.
fn detail_response_allowed(
    current_generation: u64,
    request: u64,
    page: &str,
    detail_kind: &str,
    detail_id: &str,
    target_kind: &str,
    target_id: &str,
    previous: Option<&DetailEntry>,
    initial_page: &str,
) -> bool {
    if current_generation != request {
        return false;
    }
    if page != "detail" {
        return page == initial_page;
    }
    if detail_kind == target_kind && detail_id == target_id {
        return true;
    }
    previous.is_some_and(|entry| entry.kind == detail_kind && entry.id == detail_id)
}

fn take_back_target(
    slot: &Arc<Mutex<Option<DetailEntry>>>,
    kind: &str,
    id: &str,
) -> Option<DetailEntry> {
    let mut slot = slot.lock().ok()?;
    let matches = slot
        .as_ref()
        .is_some_and(|entry| entry.kind == kind && entry.id == id);
    if matches {
        slot.take()
    } else {
        None
    }
}

fn commit_detail_navigation(
    history: &Arc<Mutex<Vec<DetailEntry>>>,
    current: Option<DetailEntry>,
    back: Option<&DetailEntry>,
) {
    if let Ok(mut history) = history.lock() {
        if let Some(back) = back {
            if history
                .last()
                .is_some_and(|entry| entry.kind == back.kind && entry.id == back.id)
            {
                history.pop();
            }
        } else if let Some(current) = current {
            history.push(current);
        }
    }
}

fn set_media_playing(playing: bool) {
    if MEDIA_PLAYING.swap(playing, Ordering::Relaxed) != playing {
        media::update_playback(playing);
    }
}

fn current_position(
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    generation: &Arc<AtomicU64>,
) -> f32 {
    let token = generation.load(Ordering::Relaxed);
    if let Ok(snapshot) = audio.snapshot.lock() {
        if snapshot.token == token && snapshot.loaded && snapshot.position.is_finite() {
            return snapshot.position.max(0.0);
        }
    }
    player
        .lock()
        .ok()
        .map(|player| {
            if player.resume_position.is_finite() {
                player.resume_position.max(0.0)
            } else {
                0.0
            }
        })
        .unwrap_or(0.0)
}

type SeekPreviewSlot = Arc<Mutex<Option<(f32, Instant, u64, Instant)>>>;

fn preview_seek(slot: &SeekPreviewSlot, value: f32, token: u64) {
    if !value.is_finite() {
        return;
    }
    if let Ok(mut preview) = slot.lock() {
        // While the pointer is held down the poll timer also checks
        // `ui.seeking`; the short deadline handles a cancelled drag.
        *preview = Some((
            value.max(0.0),
            Instant::now() + Duration::from_millis(300),
            token,
            Instant::now(),
        ));
    }
}

/// Send one seek after a drag/click. `player.resume_position` is kept for a
/// track that is still downloading so the Load applies it once.
fn commit_seek(
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    generation: &Arc<AtomicU64>,
    slot: &SeekPreviewSlot,
    value: f32,
) {
    if !value.is_finite() {
        return;
    }
    let value = value.max(0.0);
    let token = generation.load(Ordering::Relaxed);
    let loaded = audio
        .snapshot
        .lock()
        .map(|snapshot| snapshot.loaded && snapshot.token == token)
        .unwrap_or(false);
    if !loaded {
        if let Ok(mut player) = player.lock() {
            player.resume_position = value;
        }
    }
    let _ = audio.tx.send(AudioCmd::Seek { value, token });
    if let Ok(mut preview) = slot.lock() {
        // Keep the preview target visible until the next snapshot confirms it
        // (or the timeout expires), so the progress bar does not jump back.
        // The decoder seek itself can take up to the 3 s prefetch timeout; a
        // short minimum hold also covers seeks shorter than the confirmation
        // tolerance.
        let now = Instant::now();
        *preview = Some((
            value,
            now + Duration::from_millis(5000),
            token,
            now + Duration::from_millis(1200),
        ));
    }
}

fn save_before_exit(player: &Arc<Mutex<Player>>, audio: &AudioHandle, generation: &Arc<AtomicU64>) {
    let position = current_position(audio, player, generation);
    save_player(player, position);
    cover_cache::save_index();
    crate::auth::persist_live_cookies();
}

#[cfg(windows)]
fn watch_window_restore() {
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    };

    let _ = std::thread::Builder::new()
        .name("decro-window-watch".into())
        .spawn(|| {
            let hwnd = loop {
                if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR::null(), w!("Decro")) } {
                    let mut pid = 0u32;
                    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
                    if pid == std::process::id() {
                        break hwnd;
                    }
                }
                std::thread::sleep(Duration::from_millis(120));
            };
            let mut was_minimized = false;
            let mut was_foreground = unsafe { GetForegroundWindow() } == hwnd;
            loop {
                let minimized = unsafe { IsIconic(hwnd) }.as_bool();
                let foreground = unsafe { GetForegroundWindow() } == hwnd;
                if !was_minimized && minimized {
                    WINDOW_MINIMIZED.store(true, Ordering::Relaxed);
                }
                if was_foreground && !foreground {
                    WINDOW_BACKGROUNDED.store(true, Ordering::Relaxed);
                }
                if (was_minimized && !minimized) || (!was_foreground && foreground && !minimized) {
                    WINDOW_RESTORED.store(true, Ordering::Relaxed);
                }
                was_minimized = minimized;
                was_foreground = foreground;
                std::thread::sleep(Duration::from_millis(40));
            }
        });
}

#[cfg(not(windows))]
fn watch_window_restore() {}

fn schedule_forced_exit() {
    // Safety net for the portable exe: if the event loop does not end the
    // process, exit anyway so a hidden instance cannot keep locking data/.
    // The normal path reaches process::exit(0) well before this fires.
    let _ = std::thread::Builder::new()
        .name("decro-exit".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_secs(5));
            std::process::exit(0);
        });
}

fn set_status_temp(ui: &AppWindow, message: String, duration: Duration) {
    ui.set_status_text(message.clone().into());
    let request = STATUS_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let handle = ui.as_weak();
    let expected = message;
    slint::Timer::single_shot(duration, move || {
        if STATUS_GENERATION.load(Ordering::Relaxed) == request {
            if let Some(ui) = handle.upgrade() {
                if ui.get_status_text().as_str() == expected.as_str() {
                    ui.set_status_text("".into());
                }
            }
        }
    });
}

/// A trial clip is not a normal track end. Clear the ended latch and explain
/// why playback stopped; do not auto-advance to the next song.
fn handle_trial_end(ui: &AppWindow, audio: &AudioHandle) {
    CURRENT_TRIAL.store(false, Ordering::Relaxed);
    if let Ok(mut snap) = audio.snapshot.lock() {
        snap.ended = false;
        snap.playing = false;
    }
    ui.set_loading(false);
    ui.set_playing(false);
    set_status_temp(
        ui,
        "试听结束；播放完整版需要 VIP 或购买该曲".to_string(),
        Duration::from_millis(4200),
    );
}

/// Defensive UI-side check before auto-advancing: a normal ended state must be
/// at (or within two seconds of) the decoded duration.
fn ended_is_natural(snapshot: &AudioSnapshot) -> bool {
    let duration = if snapshot.duration > 0.5 {
        Some(snapshot.duration)
    } else {
        None
    };
    audio_buffer::natural_end(snapshot.position, duration)
}

const LYRIC_LONG_COLUMNS: usize = 44;

/// Approximate display width in character cells. CJK glyphs take about twice
/// the width of ASCII glyphs at the same font size.
fn lyric_display_columns(text: &str) -> usize {
    text.chars()
        .map(|character| if character.is_ascii() { 1 } else { 2 })
        .sum()
}

/// A line is "long" only when it would not comfortably fit the lyric stage at
/// the current 38px size. The old 24-character count marked ordinary English
/// sentences long, which also hid their translation on the current row.
fn lyric_is_long(text: &str) -> bool {
    lyric_display_columns(text) > LYRIC_LONG_COLUMNS
}

fn lyric_item_for_ui(line: &netease::LyricLine) -> LyricItem {
    LyricItem {
        time: line.time as f32,
        text: line.text.clone().into(),
        translation: line.translation.clone().unwrap_or_default().into(),
        long: lyric_is_long(&line.text),
    }
}

/// Index of the lyric line that should be highlighted at `position`.
/// Returns `None` before the first line (so the intro does not highlight the
/// first credit/lyric) and picks the last line for duplicate timestamps.
fn lyric_index_at(lines: &[netease::LyricLine], position: f32) -> Option<usize> {
    if !position.is_finite() {
        return None;
    }
    let mut found = None;
    for (index, line) in lines.iter().enumerate() {
        if line.time as f32 <= position {
            found = Some(index);
        }
    }
    found
}

fn switch_page(ui: &AppWindow, page: &str) {
    ui.set_page_opacity(0.0);
    ui.set_page(page.into());
    let handle = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(16), move || {
        if let Some(ui) = handle.upgrade() {
            ui.set_page_opacity(1.0);
        }
    });
}

fn qr_poll_should_continue(code: i32) -> bool {
    matches!(code, 801 | 802 | 803)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QrPollDecision {
    /// The backend has already committed a login: apply it even if a newer
    /// refresh superseded this polling loop.
    ApplyLogin,
    /// Ignore the stale result without touching QR status.
    Ignore,
    /// Generation still matches; show the backend message and keep polling.
    UpdateContinue,
    /// Generation still matches; show the message and stop polling.
    UpdateStop,
}

fn qr_poll_decision(has_account: bool, generation_matches: bool, code: i32) -> QrPollDecision {
    if has_account {
        QrPollDecision::ApplyLogin
    } else if !generation_matches {
        QrPollDecision::Ignore
    } else if qr_poll_should_continue(code) {
        QrPollDecision::UpdateContinue
    } else {
        QrPollDecision::UpdateStop
    }
}

fn qr_retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(attempt.clamp(1, 3) as u64)
}

fn qr_countdown_text(remaining_secs: u64) -> String {
    format!("打开网易云音乐 App 扫码 · 剩余 {remaining_secs} 秒")
}

fn qr_image(url: &str) -> Option<Image> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    let modules = code.width();
    let quiet = 4usize;
    let scale = 6usize;
    let size = (modules + quiet * 2) * scale;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(size as u32, size as u32);
    let pixels = buffer.make_mut_bytes();
    pixels.fill(255);
    let colors = code.to_colors();
    for y in 0..modules {
        for x in 0..modules {
            if colors[y * modules + x] == qrcode::Color::Dark {
                let px = (x + quiet) * scale;
                let py = (y + quiet) * scale;
                for yy in py..py + scale {
                    for xx in px..px + scale {
                        let index = (yy * size + xx) * 4;
                        pixels[index] = 15;
                        pixels[index + 1] = 15;
                        pixels[index + 2] = 17;
                        pixels[index + 3] = 255;
                    }
                }
            }
        }
    }
    Some(Image::from_rgba8(buffer))
}

#[derive(Clone)]
struct Prefs {
    volume: f32,
    quality: String,
    low_power: bool,
    show_translation: bool,
    cover_accent: bool,
    cover_cache_limit_mb: u32,
    theme: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            volume: 0.7,
            quality: "exhigh".to_string(),
            low_power: false,
            show_translation: true,
            cover_accent: true,
            cover_cache_limit_mb: cover_cache::DEFAULT_LIMIT_MB as u32,
            theme: "dark".to_string(),
        }
    }
}

fn normalize_quality(value: &str) -> &'static str {
    match value {
        "auto" => "auto",
        "standard" => "standard",
        "higher" => "higher",
        "exhigh" => "exhigh",
        "lossless" => "lossless",
        "hires" => "hires",
        _ => "exhigh",
    }
}

/// Map a track's advertised tier to the best request level for the "auto"
/// setting. The caller still falls back to exhigh/standard on failure.
fn auto_quality(quality: &str) -> &'static str {
    let quality = quality.to_ascii_lowercase();
    if quality.contains("hi-res") || quality.contains("hi res") || quality.contains("hr") {
        "hires"
    } else if quality.contains("sq") || quality.contains("无损") {
        "lossless"
    } else if quality.contains("hq") || quality.contains("极高") {
        "exhigh"
    } else if quality.contains("较高") || quality.contains("higher") {
        "higher"
    } else {
        "standard"
    }
}

fn quality_label(value: &str) -> &'static str {
    match value {
        "auto" => "自动",
        "standard" => "标准",
        "higher" => "较高",
        "exhigh" => "极高",
        "lossless" => "无损",
        "hires" => "Hi-Res",
        _ => "未知",
    }
}

fn load_prefs() -> Prefs {
    let value = fs::read_to_string(paths::data_dir().join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .unwrap_or(serde_json::Value::Null);
    Prefs {
        volume: value
            .get("volume")
            .and_then(|v| v.as_f64())
            .map(|v| (v as f32).clamp(0.0, 1.0))
            .unwrap_or(0.7),
        quality: normalize_quality(
            value
                .get("quality")
                .and_then(|v| v.as_str())
                .unwrap_or("exhigh"),
        )
        .to_string(),
        low_power: value
            .get("lowPower")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        show_translation: value
            .get("showTranslation")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        cover_accent: value
            .get("coverAccent")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        cover_cache_limit_mb: cover_cache::limit_from_setting(
            value.get("coverCacheLimitMb").and_then(|v| v.as_u64()),
        ) as u32,
        theme: match value.get("theme").and_then(|v| v.as_str()) {
            Some("light") => "light".to_string(),
            _ => "dark".to_string(),
        },
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct PlaylistState {
    #[serde(default)]
    pinned: Vec<String>,
    #[serde(default)]
    usage: std::collections::HashMap<String, u64>,
}

static PLAYLIST_STATE: OnceLock<Arc<Mutex<PlaylistState>>> = OnceLock::new();

fn playlist_state() -> &'static Arc<Mutex<PlaylistState>> {
    PLAYLIST_STATE.get_or_init(|| {
        let state = fs::read_to_string(paths::data_dir().join("playlist-state.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<PlaylistState>(&text).ok())
            .unwrap_or_default();
        Arc::new(Mutex::new(state))
    })
}

fn save_playlist_state(state: &PlaylistState) {
    if let Ok(text) = serde_json::to_string(state) {
        let _ = write_atomic(
            &paths::data_dir().join("playlist-state.json"),
            text.as_bytes(),
        );
    }
}

fn playlist_is_pinned(state: &PlaylistState, id: &str) -> bool {
    state.pinned.iter().any(|item| item == id)
}

static TRACK_QUALITY: OnceLock<Arc<Mutex<std::collections::HashMap<String, String>>>> =
    OnceLock::new();

fn track_quality_map() -> &'static Arc<Mutex<std::collections::HashMap<String, String>>> {
    TRACK_QUALITY.get_or_init(|| {
        let map = fs::read_to_string(paths::data_dir().join("track-quality.json"))
            .ok()
            .and_then(|text| {
                serde_json::from_str::<std::collections::HashMap<String, String>>(&text).ok()
            })
            .unwrap_or_default();
        Arc::new(Mutex::new(map))
    })
}

fn save_track_quality(map: &std::collections::HashMap<String, String>) {
    if let Ok(text) = serde_json::to_string(map) {
        let _ = write_atomic(
            &paths::data_dir().join("track-quality.json"),
            text.as_bytes(),
        );
    }
}

/// Pinned first, then most-opened, then NetEase play count and update time.
fn ordered_library_playlists(items: &[netease::PlaylistDto]) -> Vec<netease::PlaylistDto> {
    let state = playlist_state()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default();
    let mut list = items.to_vec();
    // The liked playlist has its own card; do not duplicate it in the grid.
    list.retain(|playlist| playlist.special_type != 5);
    list.sort_by(|a, b| {
        let a_pinned = playlist_is_pinned(&state, &a.id);
        let b_pinned = playlist_is_pinned(&state, &b.id);
        let a_usage = state.usage.get(&a.id).copied().unwrap_or(0);
        let b_usage = state.usage.get(&b.id).copied().unwrap_or(0);
        b_pinned
            .cmp(&a_pinned)
            .then_with(|| b_usage.cmp(&a_usage))
            .then_with(|| b.play_count.cmp(&a.play_count))
            .then_with(|| b.update_time.cmp(&a.update_time))
    });
    list
}

fn empty_library_liked_item() -> PlaylistItem {
    PlaylistItem {
        id: "".into(),
        title: "".into(),
        meta: "".into(),
        cover: Image::default(),
        tint: Color::from_rgb_u8(0, 0, 0),
        pinned: false,
    }
}

fn clear_library_liked(ui: &AppWindow) {
    ui.set_library_liked(empty_library_liked_item());
    ui.set_library_liked_ready(false);
}

fn library_liked_item_with_covers(
    header: &netease::PlaylistDto,
    covers: &CoverImages,
) -> PlaylistItem {
    let endpoint = cover_url(&header.cover_url, 500);
    PlaylistItem {
        id: header.id.clone().into(),
        title: "我喜欢的音乐".into(),
        meta: format!("{} 首 · {}", header.track_count, header.creator).into(),
        cover: covers
            .get(&endpoint)
            .map(|buffer| Image::from_rgba8(buffer.clone()))
            .unwrap_or_default(),
        tint: color_for(&header.id),
        pinned: false,
    }
}

/// The reference client keeps at least eight common playlists, plus all
/// pinned entries when the user pinned more than eight.
fn playlist_common_count(items: &[netease::PlaylistDto]) -> i32 {
    let state = playlist_state()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default();
    let pinned = items
        .iter()
        .filter(|item| playlist_is_pinned(&state, &item.id))
        .count();
    pinned.max(8) as i32
}

#[derive(Debug, Clone)]
struct LibraryViewModel {
    search_active: bool,
    playlists: Vec<netease::PlaylistDto>,
    tracks: Vec<netease::TrackDto>,
    common_count: i32,
    total: i32,
    search_empty: bool,
}

/// Single source of truth for what the library page shows. Local search
/// filters the same raw lists; without a query the pinned/usage ordering and
/// the collapsed row limit apply. Background refreshes and pin/expand/search
/// callbacks all go through this logic so none of them drops the active search.
fn build_library_view(
    raw_playlists: &[netease::PlaylistDto],
    raw_recent: &[netease::TrackDto],
    query: &str,
    expanded: bool,
) -> LibraryViewModel {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        let ordered = ordered_library_playlists(raw_playlists);
        let common_count = playlist_common_count(&ordered);
        let total = ordered.len() as i32;
        let visible = if expanded {
            ordered.len()
        } else {
            ordered.len().min(common_count.max(0) as usize)
        };
        LibraryViewModel {
            search_active: false,
            playlists: ordered[..visible].to_vec(),
            tracks: raw_recent.to_vec(),
            common_count,
            total,
            search_empty: false,
        }
    } else {
        let playlists = filter_library_playlists(raw_playlists, trimmed);
        let tracks = filter_library_tracks(raw_recent, trimmed);
        let count = playlists.len() as i32;
        LibraryViewModel {
            search_active: true,
            search_empty: playlists.is_empty() && tracks.is_empty(),
            total: count,
            common_count: count,
            playlists,
            tracks,
        }
    }
}

fn current_library_playlist_covers(ui: &AppWindow) -> HashMap<String, Image> {
    let model = ui.get_library_playlists();
    let mut covers = HashMap::new();
    for index in 0..model.row_count() {
        if let Some(item) = model.row_data(index) {
            if !item.id.as_str().is_empty() {
                covers.insert(item.id.to_string(), item.cover.clone());
            }
        }
    }
    covers
}

fn current_library_track_covers(ui: &AppWindow) -> HashMap<String, Image> {
    let model = ui.get_library_tracks();
    let mut covers = HashMap::new();
    for index in 0..model.row_count() {
        if let Some(item) = model.row_data(index) {
            if !item.id.as_str().is_empty() {
                covers.insert(item.id.to_string(), item.cover.clone());
            }
        }
    }
    covers
}

fn library_playlist_items_rendered(
    items: &[netease::PlaylistDto],
    covers: &CoverImages,
    existing: &HashMap<String, Image>,
) -> Vec<PlaylistItem> {
    let state = playlist_state()
        .lock()
        .map(|state| state.clone())
        .unwrap_or_default();
    let size = playlist_cover_size(PlaylistTarget::Library);
    items
        .iter()
        .map(|playlist| {
            let endpoint = cover_url(&playlist.cover_url, size);
            let cover = covers
                .get(&endpoint)
                .map(|buffer| Image::from_rgba8(buffer.clone()))
                .or_else(|| existing.get(&playlist.id).cloned())
                .unwrap_or_default();
            PlaylistItem {
                id: playlist.id.clone().into(),
                title: playlist.name.clone().into(),
                meta: format!("{} · {} 首", playlist.creator, playlist.track_count).into(),
                cover,
                tint: color_for(&playlist.id),
                pinned: playlist_is_pinned(&state, &playlist.id),
            }
        })
        .collect()
}

fn library_track_items_rendered(
    items: &[netease::TrackDto],
    covers: &CoverImages,
    existing: &HashMap<String, Image>,
) -> Vec<TrackItem> {
    items
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let endpoint = cover_url(
                &track.cover_url,
                track_cover_size(TrackTarget::LibraryRecent, index),
            );
            let cover = covers
                .get(&endpoint)
                .map(|buffer| Image::from_rgba8(buffer.clone()))
                .or_else(|| existing.get(&track.id).cloned());
            track_item(track, cover)
        })
        .collect()
}

fn render_library_models(
    ui: &AppWindow,
    raw_playlists: &[netease::PlaylistDto],
    raw_recent: &[netease::TrackDto],
    liked_header: Option<&netease::PlaylistDto>,
    covers: &CoverImages,
    update_liked: bool,
) {
    let query = ui.get_library_search_text();
    let expanded = ui.get_library_playlists_expanded();
    let view = build_library_view(raw_playlists, raw_recent, query.as_str(), expanded);
    let existing_playlist_covers = current_library_playlist_covers(ui);
    let existing_track_covers = current_library_track_covers(ui);
    let playlists =
        library_playlist_items_rendered(&view.playlists, covers, &existing_playlist_covers);
    let tracks = library_track_items_rendered(&view.tracks, covers, &existing_track_covers);
    ui.set_library_playlists(ModelRc::from(Rc::new(VecModel::from(playlists))));
    ui.set_library_common_count(view.common_count);
    ui.set_library_playlists_total(view.total);
    ui.set_library_tracks(ModelRc::from(Rc::new(VecModel::from(tracks))));
    ui.set_library_search_empty(view.search_empty);
    // A search leaves the liked card untouched, matching the original search
    // callback. Full/cache refreshes update it only when no search is active.
    if update_liked && !view.search_active {
        if let Some(header) = liked_header {
            ui.set_library_liked(library_liked_item_with_covers(header, covers));
            ui.set_library_liked_ready(true);
        } else {
            ui.set_library_liked_ready(false);
        }
    }
}

fn library_cover_endpoints(
    playlists: &[netease::PlaylistDto],
    recent: &[netease::TrackDto],
    liked: Option<&netease::PlaylistDto>,
) -> Vec<String> {
    let mut endpoints = Vec::new();
    for playlist in playlists.iter().take(200) {
        endpoints.push(cover_url(
            &playlist.cover_url,
            playlist_cover_size(PlaylistTarget::Library),
        ));
    }
    for (index, track) in recent.iter().take(80).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::LibraryRecent, index),
        ));
    }
    if let Some(liked) = liked {
        endpoints.push(cover_url(&liked.cover_url, 500));
    }
    endpoints
}

async fn preload_library_covers(
    playlists: &[netease::PlaylistDto],
    recent: &[netease::TrackDto],
    liked: Option<&netease::PlaylistDto>,
) -> CoverImages {
    let protected = library_cover_endpoints(playlists, recent, liked);
    cover_cache::protect_page(protected.into_iter().filter(|url| !url.is_empty()));
    let mut endpoints = Vec::new();
    for playlist in playlists.iter().take(12) {
        endpoints.push(cover_url(
            &playlist.cover_url,
            playlist_cover_size(PlaylistTarget::Library),
        ));
    }
    for (index, track) in recent.iter().take(12).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::LibraryRecent, index),
        ));
    }
    if let Some(liked) = liked {
        endpoints.push(cover_url(&liked.cover_url, 500));
    }
    preload_covers(endpoints).await
}

fn spawn_liked_cover(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    header: netease::PlaylistDto,
    epoch: u64,
    generation: u64,
) {
    let endpoint = cover_url(&header.cover_url, 500);
    if endpoint.is_empty() {
        return;
    }
    let id = header.id.clone();
    let guard = CoverGuard::Library { epoch, generation };
    tokio::spawn(async move {
        let Some(path) =
            tokio::time::timeout(Duration::from_secs(8), fetch_cover(&state, endpoint))
                .await
                .ok()
                .flatten()
        else {
            return;
        };
        if !guard.valid(state.as_ref()) {
            return;
        }
        let decode_path = path.clone();
        let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
            .await
            .ok()
            .flatten();
        let Some(image) = image else {
            cover_cache::forget_path(&path);
            return;
        };
        if !guard.valid(state.as_ref()) {
            return;
        }
        let ui_state = state.clone();
        update_ui(&ui, move |ui| {
            if !guard.valid(ui_state.as_ref()) {
                return;
            }
            let mut item = ui.get_library_liked();
            if item.id.as_str() != id.as_str() {
                return;
            }
            item.cover = Image::from_rgba8(image);
            ui.set_library_liked(item);
        });
    });
}

fn spawn_library_covers(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    playlists: Vec<netease::PlaylistDto>,
    recent: Vec<netease::TrackDto>,
    liked: Option<netease::PlaylistDto>,
    epoch: u64,
    generation: u64,
) {
    let endpoints = library_cover_endpoints(&playlists, &recent, liked.as_ref());
    cover_cache::protect_page(endpoints.into_iter().filter(|url| !url.is_empty()));
    let guard = CoverGuard::Library { epoch, generation };
    tokio::spawn(load_track_covers(
        state.clone(),
        ui.clone(),
        TrackTarget::LibraryRecent,
        recent,
        80,
        guard,
    ));
    tokio::spawn(load_playlist_covers(
        state.clone(),
        ui.clone(),
        PlaylistTarget::Library,
        playlists,
        200,
        guard,
    ));
    if let Some(header) = liked {
        spawn_liked_cover(state, ui, header, epoch, generation);
    }
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let _ = fs::create_dir_all(parent);
    let temporary = path.with_extension(format!("tmp.{}", rand::random::<u64>()));
    if let Err(error) = fs::write(&temporary, bytes) {
        logger::log(
            "warn",
            "state",
            &format!("write {} failed: {error}", path.display()),
        );
        let _ = fs::remove_file(&temporary);
        return false;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        logger::log(
            "warn",
            "state",
            &format!("replace {} failed: {error}", path.display()),
        );
        let _ = fs::remove_file(&temporary);
        return false;
    }
    true
}

fn save_prefs(prefs: &Prefs) {
    let path = paths::data_dir().join("settings.json");
    let payload = serde_json::json!({
        "volume": prefs.volume.clamp(0.0, 1.0),
        "quality": prefs.quality,
        "lowPower": prefs.low_power,
        "showTranslation": prefs.show_translation,
        "coverAccent": prefs.cover_accent,
        "coverCacheLimitMb": prefs.cover_cache_limit_mb,
        "theme": prefs.theme,
    });
    let _ = write_atomic(&path, payload.to_string().as_bytes());
}

fn cover_url(url: &str, size: u32) -> String {
    if url.is_empty() {
        return String::new();
    }
    let base = url.split('?').next().unwrap_or(url);
    format!("{base}?param={size}y{size}")
}

/// A cached cover may have been written at another requested size (for
/// example 500px before a layout change). The render key stays exact; the
/// preloader may decode a larger/smaller variant if that is what is on disk.
fn cover_endpoint_variants(endpoint: &str) -> Vec<String> {
    if endpoint.is_empty() {
        return Vec::new();
    }
    let base = endpoint.split('?').next().unwrap_or(endpoint);
    let mut variants = vec![endpoint.to_string()];
    for size in [500u32, 256, 120, 80] {
        let candidate = format!("{base}?param={size}y{size}");
        if !variants.contains(&candidate) {
            variants.push(candidate);
        }
    }
    variants
}

async fn fetch_cover(state: &AppState, url: String) -> Option<PathBuf> {
    if url.is_empty() {
        return None;
    }
    if let Some(path) = cover_cache::cached_path(&url) {
        return Some(path);
    }
    // Validate before the request goes out; the post-redirect check below
    // alone would still let a server-chosen URL probe localhost/intranet.
    let parsed = reqwest::Url::parse(&url).ok()?;
    if parsed.scheme() != "https" || !parsed.host_str().is_some_and(state::is_allowed_audio_host) {
        return None;
    }
    let response = state.api.get(&url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let final_url = response.url();
    if final_url.scheme() != "https" {
        return None;
    }
    if !final_url
        .host_str()
        .is_some_and(state::is_allowed_audio_host)
    {
        return None;
    }
    let bytes = crate::libnetease::read_response_limited(response, 4_000_000)
        .await
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let extension = if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else {
        return None;
    };
    let file = cover_cache::file_name(&url, extension);
    let path = paths::cover_dir().join(&file);
    if cover_cache::file_is_valid(&path) {
        // Another list downloaded the same URL while this request was in
        // flight. Reuse that file instead of failing the row.
        cover_cache::remember(&url, &file, bytes.len() as u64);
        return Some(path);
    }
    // Multiple lists can request the same cover at once. Write atomically so a
    // reader never sees a partially written cache file.
    let temporary = paths::cover_dir().join(format!("{file}.{}.tmp", rand::random::<u64>()));
    if fs::write(&temporary, &bytes).is_err() {
        let _ = fs::remove_file(&temporary);
        return None;
    }
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        if cover_cache::file_is_valid(&path) {
            cover_cache::remember(&url, &file, bytes.len() as u64);
            return Some(path);
        }
        return None;
    }
    cover_cache::remember(&url, &file, bytes.len() as u64);
    Some(path)
}

static LOCAL_RECENT: OnceLock<Arc<Mutex<Vec<netease::TrackDto>>>> = OnceLock::new();
static LIKED_IDS: OnceLock<Arc<Mutex<std::collections::HashSet<String>>>> = OnceLock::new();
static CURRENT_ART: OnceLock<Arc<Mutex<Option<(String, PathBuf)>>>> = OnceLock::new();
static LIKE_INFLIGHT: OnceLock<Arc<Mutex<std::collections::HashSet<String>>>> = OnceLock::new();
static SUBSCRIBE_INFLIGHT: OnceLock<Arc<Mutex<std::collections::HashSet<String>>>> =
    OnceLock::new();

fn liked_ids() -> &'static Arc<Mutex<std::collections::HashSet<String>>> {
    LIKED_IDS.get_or_init(|| Arc::new(Mutex::new(std::collections::HashSet::new())))
}

fn current_art() -> &'static Arc<Mutex<Option<(String, PathBuf)>>> {
    CURRENT_ART.get_or_init(|| Arc::new(Mutex::new(None)))
}

fn like_inflight() -> &'static Arc<Mutex<std::collections::HashSet<String>>> {
    LIKE_INFLIGHT.get_or_init(|| Arc::new(Mutex::new(std::collections::HashSet::new())))
}

fn subscribe_inflight() -> &'static Arc<Mutex<std::collections::HashSet<String>>> {
    SUBSCRIBE_INFLIGHT.get_or_init(|| Arc::new(Mutex::new(std::collections::HashSet::new())))
}

fn load_local_recent() -> Vec<netease::TrackDto> {
    fs::read_to_string(paths::data_dir().join("recent-played.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn local_recent() -> &'static Arc<Mutex<Vec<netease::TrackDto>>> {
    LOCAL_RECENT.get_or_init(|| Arc::new(Mutex::new(load_local_recent())))
}

/// Fresh local history for merges that happen after an await. Never reuse a
/// snapshot taken before a network/preload round trip: a track played while
/// the request is in flight must stay at the top of "最近播放".
fn local_recent_snapshot() -> Vec<netease::TrackDto> {
    local_recent()
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default()
}

fn persist_local_recent(list: &[netease::TrackDto]) {
    if let Ok(text) = serde_json::to_string(list) {
        let _ = write_atomic(
            &paths::data_dir().join("recent-played.json"),
            text.as_bytes(),
        );
    }
}

fn remember_local_recent(track: &netease::TrackDto) -> bool {
    let Ok(mut list) = local_recent().lock() else {
        return false;
    };
    if list.first().is_some_and(|first| first.id == track.id) {
        return false;
    }
    list.retain(|item| item.id != track.id);
    list.insert(0, track.clone());
    list.truncate(200);
    persist_local_recent(&list);
    true
}

fn merge_recent(
    local: &[netease::TrackDto],
    remote: &[netease::TrackDto],
) -> Vec<netease::TrackDto> {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    for track in local.iter().chain(remote.iter()) {
        if seen.insert(track.id.clone()) {
            merged.push(track.clone());
        }
    }
    merged
}

fn normalized_search_text(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for character in text.chars().flat_map(char::to_lowercase) {
        if character.is_alphanumeric() {
            out.push(character);
            space = false;
        } else if character.is_whitespace() && !space {
            out.push(' ');
            space = true;
        }
    }
    out.trim().to_string()
}

fn search_terms(query: &str) -> Vec<String> {
    normalized_search_text(query)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn search_fields_match(fields: &[&str], terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let haystack = normalized_search_text(&fields.join(" "));
    terms.iter().all(|term| haystack.contains(term))
}

fn filter_library_playlists(
    items: &[netease::PlaylistDto],
    query: &str,
) -> Vec<netease::PlaylistDto> {
    let terms = search_terms(query);
    items
        .iter()
        .filter(|playlist| {
            search_fields_match(
                &[
                    playlist.name.as_str(),
                    playlist.creator.as_str(),
                    playlist.description.as_str(),
                ],
                &terms,
            )
        })
        .cloned()
        .collect()
}

fn filter_library_tracks(items: &[netease::TrackDto], query: &str) -> Vec<netease::TrackDto> {
    let terms = search_terms(query);
    items
        .iter()
        .filter(|track| {
            search_fields_match(
                &[
                    track.name.as_str(),
                    track.artist.as_str(),
                    track.album.as_str(),
                ],
                &terms,
            )
        })
        .cloned()
        .collect()
}

fn short_description(text: &str) -> String {
    let text = text.trim().replace(['\r', '\n'], " ");
    let mut chars = text.chars();
    let short: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn load_saved_player() -> Option<SavedPlayer> {
    let text = fs::read_to_string(paths::data_dir().join("last-playback.json")).ok()?;
    let saved: SavedPlayer = serde_json::from_str(&text).ok()?;
    if saved.queue.is_empty() || saved.index >= saved.queue.len() {
        return None;
    }
    Some(saved)
}

fn player_window(tracks: &[netease::TrackDto], index: usize) -> (Vec<netease::TrackDto>, usize) {
    let index = index.min(tracks.len().saturating_sub(1));
    // Keep a generous context window (Tauri keeps up to 500). Near the queue
    // end the window is shifted so `prev` can still reach earlier tracks
    // instead of collapsing to ~50 entries.
    let start = index
        .saturating_sub(250)
        .min(tracks.len().saturating_sub(500));
    let end = (start + 500).min(tracks.len());
    (tracks[start..end].to_vec(), index - start)
}

fn save_player(player: &Arc<Mutex<Player>>, position: f32) {
    let _save_guard = PLAYBACK_SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (queue, index, position, mode, original_queue, queue_source) = match player.lock() {
        Ok(player) => {
            if player.queue.is_empty() {
                return;
            }
            let index = player.index.min(player.queue.len() - 1);
            let (queue, window_index) = player_window(&player.queue, index);
            let original_queue =
                if player.mode == PlayMode::Shuffle && !player.original_queue.is_empty() {
                    let original_index = player
                        .current
                        .as_ref()
                        .and_then(|current| {
                            player
                                .original_queue
                                .iter()
                                .position(|track| track.id == current.id)
                        })
                        .unwrap_or(index);
                    let (window, _) = player_window(&player.original_queue, original_index);
                    window
                } else {
                    Vec::new()
                };
            (
                queue,
                window_index,
                if position.is_finite() && position > 0.0 {
                    position
                } else {
                    0.0
                },
                player.mode,
                original_queue,
                player.queue_source.clone(),
            )
        }
        Err(_) => return,
    };
    let quality = current_quality_slot()
        .lock()
        .map(|quality| quality.clone())
        .unwrap_or_default();
    if let Ok(text) = serde_json::to_string(&SavedPlayer {
        queue,
        index,
        position,
        actual_quality: quality.actual,
        requested_quality: quality.requested,
        mode,
        original_queue,
        queue_source,
    }) {
        let _ = write_atomic(
            &paths::data_dir().join("last-playback.json"),
            text.as_bytes(),
        );
    }
}

fn playlist_id_from_input(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|character| character.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }
    for marker in ["id=", "playlist/"] {
        if let Some(position) = trimmed.find(marker) {
            let rest = &trimmed[position + marker.len()..];
            let id = rest
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn find_track(catalog: &Catalog, id: &str) -> Option<(netease::TrackDto, Vec<netease::TrackDto>)> {
    for list in [
        &catalog.detail,
        &catalog.daily,
        &catalog.library_recent,
        &catalog.recent,
        &catalog.new_songs,
        &catalog.search_songs,
    ] {
        if let Some(track) = list.iter().find(|track| track.id == id) {
            return Some((track.clone(), list.clone()));
        }
    }
    None
}

/// Resolve a click to the list it actually came from, rather than guessing by
/// priority. Without this a song that also exists in a previously opened
/// detail page would hijack the queue and make `next`/`prev` useless.
fn find_track_in_context(
    catalog: &Catalog,
    context: &str,
    id: &str,
) -> Option<(netease::TrackDto, Vec<netease::TrackDto>)> {
    let list = match context {
        "new" => &catalog.new_songs,
        "daily" => &catalog.daily,
        "library-recent" => &catalog.library_recent,
        "search" => &catalog.search_songs,
        "search-lyric" => &catalog.search_lyric_tracks,
        "recent" => &catalog.recent,
        _ => return None,
    };
    list.iter()
        .find(|track| track.id == id)
        .map(|track| (track.clone(), list.clone()))
}

fn report_play_error(
    ui: &Weak<AppWindow>,
    generation: &Arc<AtomicU64>,
    request: u64,
    message: String,
) {
    if generation.load(Ordering::Relaxed) != request {
        return;
    }
    update_ui(ui, move |ui| {
        ui.set_status_text(message.into());
        ui.set_loading(false);
        ui.set_playing(false);
    });
    set_media_playing(false);
}

/// Download the (fully resolved) audio URL to the per-play cache file. Using a
/// file instead of `Response::bytes()` keeps memory bounded for Hi-Res tracks
/// and lets rodio seek without holding the whole song in RAM.
async fn download_audio(
    state: &AppState,
    url: &str,
    path: std::path::PathBuf,
) -> Result<std::path::PathBuf, String> {
    use tokio::io::AsyncWriteExt;

    let mut response = state
        .stream
        .get(url)
        .header(reqwest::header::REFERER, "https://music.163.com/")
        .header(reqwest::header::ACCEPT, "*/*")
        .send()
        .await
        .map_err(|error| format!("下载音源失败: {error}"))?;
    let final_url = response.url();
    if final_url.scheme() != "https" {
        return Err("音源地址异常".to_string());
    }
    if !final_url
        .host_str()
        .is_some_and(state::is_allowed_audio_host)
    {
        return Err("音源域名异常".to_string());
    }
    if !response.status().is_success() {
        return Err(format!("音源返回 HTTP {}", response.status()));
    }
    let mut file = tokio::fs::File::create(&path)
        .await
        .map_err(|error| format!("创建音频缓存失败: {error}"))?;
    let mut total: u64 = 0;
    let result: Result<(), String> = async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("读取音源失败: {error}"))?
        {
            total += chunk.len() as u64;
            if total > MAX_AUDIO_BYTES {
                return Err("音源文件过大，已停止下载".to_string());
            }
            file.write_all(&chunk)
                .await
                .map_err(|error| format!("写入音频缓存失败: {error}"))?;
        }
        file.flush()
            .await
            .map_err(|error| format!("写入音频缓存失败: {error}"))?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        drop(file);
        let _ = tokio::fs::remove_file(&path).await;
        return Err(error);
    }
    Ok(path)
}

/// Send a finished download to the audio thread. When the audio thread is gone
/// the `SendError` still owns the cache path, so remove it instead of leaking
/// up to 256 MiB per play attempt.
async fn send_audio_load(
    tx: mpsc::Sender<AudioCmd>,
    path: PathBuf,
    resume_at: f32,
    token: u64,
    autoplay: bool,
) -> Result<(), String> {
    match tx.send(AudioCmd::Load {
        path,
        resume_at,
        token,
        autoplay,
    }) {
        Ok(()) => Ok(()),
        Err(error) => {
            if let AudioCmd::Load { path, .. } = error.0 {
                let _ = tokio::fs::remove_file(&path).await;
            }
            Err("音频播放器未启动".to_string())
        }
    }
}

/// Build `(id, name)` pairs for the artist links shown under the current
/// track, dropping artists without a name and falling back to the legacy
/// single-artist fields when the structured list is empty.
fn artist_link_pairs(track: &netease::TrackDto) -> Vec<(String, String)> {
    if track.artists.is_empty() {
        if track.artist.is_empty() {
            Vec::new()
        } else {
            vec![(track.artist_id.clone(), track.artist.clone())]
        }
    } else {
        track
            .artists
            .iter()
            .filter(|artist| !artist.name.is_empty())
            .map(|artist| (artist.id.clone(), artist.name.clone()))
            .collect()
    }
}

fn start_track(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    audio: AudioHandle,
    _player: Arc<Mutex<Player>>,
    lyrics: Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: Arc<AtomicU64>,
    prefs: Arc<Mutex<Prefs>>,
    track: netease::TrackDto,
    autoplay: bool,
    new_instance: bool,
) {
    let request = generation.fetch_add(1, Ordering::Relaxed) + 1;
    CURRENT_TRIAL.store(false, Ordering::Relaxed);
    // Invalidate any in-flight load and stop the previous sink immediately.
    // The old request's Load (if it reaches the audio thread later) is rejected
    // by the token check, so a failed new track can never leave the previous
    // song playing under the new title.
    let _ = audio.tx.send(AudioCmd::Stop { token: request });
    set_media_playing(false);
    if let Ok(mut slot) = current_art().lock() {
        *slot = None;
    }
    let duration = track.duration_ms as f32 / 1000.0;
    let (resume_at, queue_tracks, queue_index) = {
        let mut player = match _player.lock() {
            Ok(player) => player,
            Err(_) => return,
        };
        let same_track = player
            .current
            .as_ref()
            .is_some_and(|current| current.id == track.id);
        if new_instance {
            player.instance = player.instance.saturating_add(1);
        } else if player.instance == 0 {
            // A restored/first resumed track still gets one report instance.
            player.instance = 1;
        }
        let instance = player.instance;
        if player.reported_instance != instance {
            player.pending_report = Some(PlayReport {
                token: request,
                instance,
                track_id: track.id.clone(),
                source_id: if player.queue_source.id.is_empty() {
                    "0".to_string()
                } else {
                    player.queue_source.id.clone()
                },
            });
        }
        let position = if same_track {
            player.resume_position
        } else {
            0.0
        };
        let resume_at = if position > 0.5 && position + 3.0 < duration {
            position
        } else {
            0.0
        };
        // Consume the saved/restored resume point once; keeping it around
        // makes a finished track restart from the old position or makes the
        // previous button seek instead of switching tracks.
        player.resume_position = 0.0;
        (resume_at, player.queue.clone(), player.index as i32)
    };
    logger::log(
        "info",
        "play",
        &format!(
            "start id={} title={} index={} resume={resume_at:.1}s",
            track.id, track.name, queue_index
        ),
    );
    media::update_track(&track.name, &track.artist, &track.album, None);
    if remember_local_recent(&track) {
        let local = local_recent()
            .lock()
            .map(|list| list.clone())
            .unwrap_or_default();
        if !local.is_empty() {
            let new_track = track.clone();
            let recent_ui = ui.clone();
            update_ui(&recent_ui, move |ui| {
                // Preserve already-decoded covers instead of clearing the
                // whole shelf and re-decoding up to 80 images on every track.
                let model = ui.get_recent_tracks();
                let mut covers = std::collections::HashMap::new();
                for index in 0..model.row_count() {
                    if let Some(item) = model.row_data(index) {
                        covers.insert(item.id.to_string(), item.cover);
                    }
                }
                let mut items = track_items_for_ui(&local);
                for item in &mut items {
                    if let Some(cover) = covers.get(item.id.as_str()) {
                        item.cover = cover.clone();
                    }
                }
                ui.set_recent_tracks(ModelRc::from(Rc::new(VecModel::from(items))));
            });
            runtime.spawn(load_track_covers(
                state.clone(),
                recent_ui,
                TrackTarget::Recent,
                vec![new_track],
                1,
                CoverGuard::Epoch(state.session_epoch()),
            ));
        }
    }
    let title = track.name.clone();
    let artist = track.artist.clone();
    let album = track.album.clone();
    let artist_links = artist_link_pairs(&track)
        .into_iter()
        .map(|(id, name)| ArtistLinkItem {
            id: id.into(),
            name: name.into(),
        })
        .collect::<Vec<ArtistLinkItem>>();
    let media_title = title.clone();
    let media_artist = artist.clone();
    let media_album = album.clone();
    let prefs_snapshot = prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
    let quality_override = track_quality_map()
        .lock()
        .ok()
        .and_then(|map| map.get(&track.id).cloned());
    let selected_quality = quality_override
        .clone()
        .unwrap_or_else(|| prefs_snapshot.quality.clone());
    let requested_quality = if selected_quality == "auto" {
        auto_quality(&track.quality).to_string()
    } else {
        selected_quality.clone()
    };
    let stored_requested_quality = selected_quality.clone();
    if let Ok(mut quality) = current_quality_slot().lock() {
        quality.actual.clear();
        quality.requested = stored_requested_quality.clone();
    }
    let requested_quality_for_resolve = requested_quality.clone();
    let quality_text = if selected_quality == "auto" {
        "自动".to_string()
    } else {
        quality_label(&requested_quality).to_string()
    };
    let cover = color_for(&track.id);
    let track_id = track.id.clone();
    let lyric_track_id = track.id.clone();
    let cover_track_id = track.id.clone();
    let audio_track_id = track.id.clone();
    let artist_id = track.artist_id.clone();
    let album_id = track.album_id.clone();
    let quality_override_text = quality_override.unwrap_or_default();
    let cover_endpoint = cover_url(&track.cover_url, 500);
    cover_cache::protect_current(if cover_endpoint.is_empty() {
        None
    } else {
        Some(cover_endpoint.clone())
    });
    let liked = liked_ids()
        .lock()
        .map(|set| set.contains(&track.id))
        .unwrap_or(false);
    update_ui(&ui, move |ui| {
        // Compare against the UI's displayed track rather than player.current:
        // next/previous update player.current before start_track runs, so only
        // the UI value tells whether the old artwork belongs to another song.
        let changed = ui.get_current_id().as_str() != track_id.as_str();
        ui.set_current_id(track_id.clone().into());
        ui.set_current_liked(liked);
        ui.set_current_title(title.into());
        ui.set_current_artist(artist.into());
        ui.set_current_album(album.into());
        ui.set_current_artist_id(artist_id.into());
        ui.set_current_album_id(album_id.into());
        ui.set_current_artists(ModelRc::from(Rc::new(VecModel::from(artist_links))));
        ui.set_current_quality(quality_text.into());
        ui.set_current_track_quality(quality_override_text.into());
        ui.set_player_menu_open(false);
        ui.set_detail_more_open(false);
        ui.set_detail_track_menu_id("".into());
        ui.set_position_text(format_clock(resume_at).into());
        ui.set_duration_text(format_clock(duration).into());
        ui.set_current_cover(cover);
        if changed {
            reset_current_art(ui);
        }
        ui.set_duration(duration);
        // SeekBar and the dock divide progress by duration, so progress is
        // in seconds, not a 0..1 ratio.
        ui.set_progress(resume_at);
        ui.set_seeking(false);
        ui.set_playing(autoplay);
        ui.set_loading(true);
        ui.set_lyrics(ModelRc::from(Rc::new(VecModel::from(
            Vec::<LyricItem>::new(),
        ))));
        ui.set_lyric_index(-1);
        ui.set_lyric_follow(true);
        ui.set_lyric_scroll_y(0.0);
        ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
            &queue_tracks,
        )))));
        ui.set_queue_index(queue_index);
        ui.set_status_text("正在加载音源…".into());
    });
    // Lyrics are fetched independently from the audio download so a slow CDN
    // does not keep the previous song's lyrics on screen.
    {
        let ui = ui.clone();
        let state = state.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let track_id = lyric_track_id;
        let lyric_title = track.name.clone();
        let lyric_artist = track.artist.clone();
        runtime.spawn(async move {
            let result = netease::lyric(&state, track_id.clone(), lyric_title, lyric_artist).await;
            if generation.load(Ordering::Relaxed) != request {
                return;
            }
            let lines = match result {
                Ok(data) => data.lines,
                Err(error) => {
                    logger::log("warn", "lyric", &format!("id={track_id} failed: {error}"));
                    Vec::new()
                }
            };
            if let Ok(mut current) = lyrics.lock() {
                *current = lines.clone();
            }
            update_ui(&ui, move |ui| {
                if ui.get_current_id().as_str() != track_id.as_str() {
                    return;
                }
                let items = if lines.is_empty() {
                    vec![LyricItem {
                        time: 0.0,
                        text: "暂无歌词".into(),
                        translation: "".into(),
                        long: false,
                    }]
                } else {
                    lines.iter().map(lyric_item_for_ui).collect()
                };
                let initial_index = lyric_index_at(&lines, ui.get_progress())
                    .map(|index| index as i32)
                    .unwrap_or(-1);
                ui.set_lyrics(ModelRc::from(Rc::new(VecModel::from(items))));
                ui.set_lyric_index(initial_index);
                ui.set_lyric_follow(true);
                ui.set_lyric_scroll_y(ui.get_lyric_target_y());
            });
        });
    }

    // Cover and blurred backdrop are also independent of the audio download.
    if !cover_endpoint.is_empty() {
        let ui = ui.clone();
        let state = state.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        let track_id = cover_track_id;
        runtime.spawn(async move {
            let path =
                tokio::time::timeout(Duration::from_secs(6), fetch_cover(&state, cover_endpoint))
                    .await
                    .ok()
                    .flatten();
            if generation.load(Ordering::Relaxed) != request {
                return;
            }
            let Some(path) = path else { return };
            let image_path = path.clone();
            let image = tokio::task::spawn_blocking(move || cover_buffer(&image_path))
                .await
                .ok()
                .flatten();
            let prefs_snapshot = prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
            let backdrop = if !prefs_snapshot.low_power && prefs_snapshot.cover_accent {
                let backdrop_path = path.clone();
                tokio::task::spawn_blocking(move || blurred_backdrop_buffer(&backdrop_path))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            if generation.load(Ordering::Relaxed) != request {
                return;
            }
            if let Ok(mut slot) = current_art().lock() {
                *slot = Some((track_id.clone(), path.clone()));
            }
            media::update_track(&media_title, &media_artist, &media_album, Some(&path));
            update_ui(&ui, move |ui| {
                if ui.get_current_id().as_str() != track_id.as_str() {
                    return;
                }
                apply_current_art(ui, &track_id, image, backdrop);
            });
        });
    }

    // Audio is streamed to a per-play cache file and only then handed to the
    // decoder; memory stays bounded and a stalled response cannot hang the
    // player forever.
    {
        let ui = ui.clone();
        let state = state.clone();
        let generation = generation.clone();
        let audio = audio.clone();
        let audio_track_title = track.name.clone();
        let runtime = runtime.clone();
        let player = _player.clone();
        let lyrics = lyrics.clone();
        let prefs = prefs.clone();
        let spawn_runtime = runtime.clone();
        spawn_runtime.spawn(async move {
            let resolved = match netease::resolve_song_url(
                &state,
                &audio_track_id,
                Some(requested_quality_for_resolve.as_str()),
            )
            .await
            {
                Ok(song) => {
                    mark_track_available(&audio_track_id);
                    song
                }
                Err(error) => {
                    if generation.load(Ordering::Relaxed) != request {
                        return;
                    }
                    if error.unavailable {
                        handle_unavailable_track(
                            &runtime,
                            &state,
                            &ui,
                            &audio,
                            &player,
                            &lyrics,
                            &generation,
                            &prefs,
                            &audio_track_id,
                            &audio_track_title,
                            request,
                        );
                        return;
                    }
                    report_play_error(&ui, &generation, request, error.message);
                    return;
                }
            };
            let quality_track_id = audio_track_id.clone();
            // The badge shows what is actually being streamed. The server's
            // `level` may be lower than the requested tier.
            let actual_quality = if resolved.trial {
                format!("{} · 试听", quality_label(&resolved.actual_level))
            } else {
                quality_label(&resolved.actual_level).to_string()
            };
            // A newer play request may have superseded this one (e.g. rapid
            // quality switches); do not let the old badge win.
            if generation.load(Ordering::Relaxed) != request {
                return;
            }
            AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
            if let Ok(mut quality) = current_quality_slot().lock() {
                quality.actual = resolved.actual_level.clone();
                quality.requested = stored_requested_quality.clone();
            }
            CURRENT_TRIAL.store(resolved.trial, Ordering::Relaxed);
            update_ui(&ui, move |ui| {
                if ui.get_current_id().as_str() == quality_track_id.as_str() {
                    ui.set_current_quality(actual_quality.into());
                }
            });
            let path =
                paths::audio_cache_dir().join(format!("{}-{}.audio", audio_track_id, request));
            let downloaded = match tokio::time::timeout(
                AUDIO_DOWNLOAD_TIMEOUT,
                download_audio(&state, &resolved.url, path.clone()),
            )
            .await
            {
                Ok(Ok(path)) => path,
                Ok(Err(error)) => {
                    report_play_error(&ui, &generation, request, error);
                    return;
                }
                Err(_) => {
                    let _ = tokio::fs::remove_file(&path).await;
                    report_play_error(
                        &ui,
                        &generation,
                        request,
                        "音源下载超时，请检查网络".to_string(),
                    );
                    return;
                }
            };
            if generation.load(Ordering::Relaxed) != request {
                let _ = tokio::fs::remove_file(&downloaded).await;
                return;
            }
            match send_audio_load(audio.tx.clone(), downloaded, resume_at, request, autoplay).await
            {
                Ok(()) => {
                    if generation.load(Ordering::Relaxed) == request {
                        spawn_next_track_check(
                            runtime.clone(),
                            state.clone(),
                            ui.clone(),
                            player.clone(),
                            prefs.clone(),
                        );
                    }
                }
                Err(message) => {
                    report_play_error(&ui, &generation, request, message);
                }
            }
        });
    }
}

fn toggle_playback(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: &Arc<AppState>,
    weak: &Weak<AppWindow>,
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    lyrics: &Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: &Arc<AtomicU64>,
    prefs: &Arc<Mutex<Prefs>>,
) {
    AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
    let loaded = audio
        .snapshot
        .lock()
        .map(|snapshot| snapshot.loaded && snapshot.token == generation.load(Ordering::Relaxed))
        .unwrap_or(false);
    // Check the real audio snapshot first: the UI loading flag can stay true
    // for a while when the window is minimized, which used to make SMTC
    // play/pause silently ignore the button after next/previous.
    if loaded {
        let _ = audio.tx.send(AudioCmd::PlayPause);
        return;
    }
    if let Some(ui) = weak.upgrade() {
        if ui.get_loading() {
            set_status_temp(
                &ui,
                "歌曲还在加载，请稍候".to_string(),
                Duration::from_millis(1600),
            );
            return;
        }
    }
    let track = player.lock().ok().and_then(|player| player.current.clone());
    if let Some(track) = track {
        start_track(
            runtime,
            state.clone(),
            weak.clone(),
            audio.clone(),
            player.clone(),
            lyrics.clone(),
            generation.clone(),
            prefs.clone(),
            track,
            true,
            false,
        );
    }
}

fn natural_next_index(index: usize, len: usize, mode: PlayMode) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let index = index.min(len - 1);
    match mode {
        PlayMode::Single => Some(index),
        PlayMode::Sequential if index + 1 >= len => None,
        PlayMode::Sequential => Some(index + 1),
        PlayMode::Loop | PlayMode::Shuffle => Some((index + 1) % len),
    }
}

/// Whether a natural track end advances to the same queue entry, meaning the
/// existing local cache can be replayed instead of a full resolve/download.
fn natural_next_is_local_replay(index: usize, len: usize, mode: PlayMode) -> bool {
    if len == 0 {
        return false;
    }
    let index = index.min(len - 1);
    natural_next_index(index, len, mode).is_some_and(|next| next == index)
}

/// Previous/restart decision for the previous button: restart the current
/// track only when the loaded audio is past three seconds.
fn prev_should_restart(current_loaded_position: Option<f32>) -> bool {
    current_loaded_position.is_some_and(|position| position.is_finite() && position > 3.0)
}

fn manual_next_index(index: usize, len: usize, mode: PlayMode) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let index = index.min(len - 1);
    if index + 1 < len {
        Some(index + 1)
    } else if matches!(mode, PlayMode::Loop | PlayMode::Shuffle) {
        Some(0)
    } else {
        None
    }
}

fn manual_prev_index(index: usize, len: usize, mode: PlayMode) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let index = index.min(len - 1);
    if index > 0 {
        Some(index - 1)
    } else if matches!(mode, PlayMode::Loop | PlayMode::Shuffle) {
        Some(len - 1)
    } else {
        None
    }
}

/// Remove an unplayable failed track from both queues and pick the next playable
/// candidate using the same wrap rules as natural playback. Returns `None` when
/// playback cannot continue (or when the failed track was not the current one).
fn remove_failed_track_and_pick_next(
    queue: &mut Vec<netease::TrackDto>,
    original_queue: &mut Vec<netease::TrackDto>,
    index: usize,
    mode: PlayMode,
    failed_id: &str,
) -> Option<(usize, netease::TrackDto)> {
    let was_current = queue
        .get(index)
        .is_some_and(|track| track.id.as_str() == failed_id);
    original_queue.retain(|track| track.id.as_str() != failed_id);
    let removed_before = queue
        .iter()
        .take(index)
        .filter(|track| track.id.as_str() == failed_id)
        .count();
    queue.retain(|track| track.id.as_str() != failed_id);
    if !was_current {
        return None;
    }
    let base = index.saturating_sub(removed_before);
    if queue.is_empty() {
        return None;
    }
    if base < queue.len() {
        return Some((base, queue[base].clone()));
    }
    match mode {
        PlayMode::Sequential => None,
        PlayMode::Loop | PlayMode::Shuffle | PlayMode::Single => Some((0, queue[0].clone())),
    }
}

/// Remove a lazily-detected unplayable track from the queues without ever
/// touching the currently playing entry. Keeps `index` pointing at the same
/// track when an earlier entry is removed.
fn remove_queued_track_by_id(
    queue: &mut Vec<netease::TrackDto>,
    original_queue: &mut Vec<netease::TrackDto>,
    index: &mut usize,
    current_id: Option<&str>,
    track_id: &str,
) -> bool {
    if current_id == Some(track_id)
        || queue
            .get(*index)
            .is_some_and(|track| track.id.as_str() == track_id)
    {
        return false;
    }
    let removed_before = queue
        .iter()
        .take(*index)
        .filter(|track| track.id.as_str() == track_id)
        .count();
    let removed_queue = queue.iter().any(|track| track.id.as_str() == track_id);
    let removed_original = original_queue
        .iter()
        .any(|track| track.id.as_str() == track_id);
    queue.retain(|track| track.id.as_str() != track_id);
    original_queue.retain(|track| track.id.as_str() != track_id);
    *index = (*index).saturating_sub(removed_before);
    if queue.is_empty() {
        *index = 0;
    } else if *index >= queue.len() {
        *index = queue.len() - 1;
    }
    removed_queue || removed_original
}

fn shuffle_keep_current(player: &mut Player) {
    if player.queue.len() < 2 {
        return;
    }
    let current_id = player
        .current
        .as_ref()
        .map(|track| track.id.clone())
        .or_else(|| player.queue.get(player.index).map(|track| track.id.clone()));
    player.queue.shuffle(&mut rand::thread_rng());
    if let Some(current_id) = current_id {
        if let Some(index) = player.queue.iter().position(|track| track.id == current_id) {
            player.index = index;
        }
    }
}

/// Replace the queue and keep `original_queue` in sync. Known unplayable
/// tracks are filtered out first; the requested track must survive. While
/// shuffle mode is active the new queue is shuffled around the selected track.
fn set_player_queue(
    player: &Arc<Mutex<Player>>,
    tracks: Vec<netease::TrackDto>,
    index: usize,
) -> Option<netease::TrackDto> {
    let target_id = tracks.get(index)?.id.clone();
    let tracks: Vec<netease::TrackDto> = tracks
        .into_iter()
        .filter(|track| !is_track_unavailable(&track.id))
        .collect();
    let index = tracks.iter().position(|track| track.id == target_id)?;
    let mut player = player.lock().ok()?;
    player.queue = tracks;
    player.original_queue = player.queue.clone();
    player.index = index.min(player.queue.len() - 1);
    player.current = Some(player.queue[player.index].clone());
    player.resume_position = 0.0;
    if player.mode == PlayMode::Shuffle {
        shuffle_keep_current(&mut player);
    }
    player.current.clone()
}

fn set_queue_source(player: &Arc<Mutex<Player>>, kind: &str, id: &str) {
    if let Ok(mut player) = player.lock() {
        player.queue_source = PlayQueueSource {
            kind: kind.to_string(),
            id: if !id.is_empty() && id.chars().all(|character| character.is_ascii_digit()) {
                id.to_string()
            } else {
                "0".to_string()
            },
        };
    }
}

fn set_play_mode(player: &Arc<Mutex<Player>>, mode: PlayMode) -> Option<PlayMode> {
    let mut player = player.lock().ok()?;
    if player.mode == mode {
        return None;
    }
    let current_id = player.current.as_ref().map(|track| track.id.clone());
    match mode {
        PlayMode::Shuffle => {
            player.original_queue = player.queue.clone();
            shuffle_keep_current(&mut player);
        }
        _ if player.mode == PlayMode::Shuffle => {
            if !player.original_queue.is_empty() {
                player.queue = player.original_queue.clone();
                let restored_index =
                    current_id.and_then(|id| player.queue.iter().position(|track| track.id == id));
                player.index = restored_index
                    .unwrap_or_else(|| player.index.min(player.queue.len().saturating_sub(1)));
            }
        }
        _ => {}
    }
    player.mode = mode;
    Some(mode)
}

fn refresh_queue_ui(ui: &AppWindow, player: &Arc<Mutex<Player>>) {
    if let Ok(player) = player.lock() {
        ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
            &player.queue,
        )))));
        ui.set_queue_index(player.index as i32);
    }
}

fn play_queued_track(
    track: netease::TrackDto,
    runtime: &Arc<tokio::runtime::Runtime>,
    state: &Arc<AppState>,
    ui: &Weak<AppWindow>,
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    lyrics: &Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: &Arc<AtomicU64>,
    prefs: &Arc<Mutex<Prefs>>,
) {
    start_track(
        runtime,
        state.clone(),
        ui.clone(),
        audio.clone(),
        player.clone(),
        lyrics.clone(),
        generation.clone(),
        prefs.clone(),
        track,
        true,
        true,
    );
}

/// Called after audio resolution has definitively failed with a 404 for the
/// current request. Marks the track unavailable everywhere, removes it from the
/// queue and automatically advances to the next playable entry with a bounded
/// skip streak.
fn handle_unavailable_track(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: &Arc<AppState>,
    ui: &Weak<AppWindow>,
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    lyrics: &Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: &Arc<AtomicU64>,
    prefs: &Arc<Mutex<Prefs>>,
    failed_id: &str,
    failed_title: &str,
    request: u64,
) {
    mark_track_unavailable(failed_id);
    logger::log(
        "warn",
        "play",
        &format!("skip unavailable id={failed_id} title={failed_title} request={request}"),
    );
    let grey_id = failed_id.to_string();
    update_ui(ui, move |ui| apply_track_unavailable_to_ui(ui, &grey_id));

    let streak = AUTO_SKIP_STREAK
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);

    let (next, queue_snapshot, new_index) = {
        let mut locked = match player.lock() {
            Ok(locked) => locked,
            Err(_) => {
                report_play_error(
                    ui,
                    generation,
                    request,
                    "该歌曲暂无版权或已下架".to_string(),
                );
                return;
            }
        };
        let p = &mut *locked;
        if let Some((idx, track)) = remove_failed_track_and_pick_next(
            &mut p.queue,
            &mut p.original_queue,
            p.index,
            p.mode,
            failed_id,
        ) {
            p.index = idx;
            p.current = Some(track.clone());
            p.resume_position = 0.0;
            (Some(track), p.queue.clone(), p.index)
        } else {
            (None, p.queue.clone(), p.index)
        }
    };

    update_ui(ui, move |ui| {
        ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
            &queue_snapshot,
        )))));
        ui.set_queue_index(new_index as i32);
    });

    if streak > MAX_AUTO_SKIP_TRACKS {
        AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
        report_play_error(
            ui,
            generation,
            request,
            "连续多首歌曲无法播放，已停止自动跳过".to_string(),
        );
        return;
    }

    if let Some(next_track) = next {
        play_queued_track(
            next_track, runtime, state, ui, audio, player, lyrics, generation, prefs,
        );
        let message = format!("已跳过不可播放歌曲：{failed_title}");
        update_ui(ui, move |ui| {
            set_status_temp(ui, message, Duration::from_millis(2400));
        });
    } else {
        report_play_error(
            ui,
            generation,
            request,
            format!("《{failed_title}》暂无版权或已下架，已无下一首可播放"),
        );
    }
}

fn spawn_next_track_check(
    runtime: Arc<tokio::runtime::Runtime>,
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    player: Arc<Mutex<Player>>,
    prefs: Arc<Mutex<Prefs>>,
) {
    runtime.spawn(async move {
        check_next_track(state, ui, player, prefs).await;
    });
}

/// Lazily probe the next queued track while the current one plays. Known
/// unplayable entries are removed immediately; an unchecked next track triggers
/// one resolve request so a 404 removes and greys it out before it is reached.
async fn check_next_track(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    player: Arc<Mutex<Player>>,
    prefs: Arc<Mutex<Prefs>>,
) {
    let mut target: Option<netease::TrackDto> = None;
    let mut removed_names: Vec<String> = Vec::new();
    let mut queue_snapshot: Vec<netease::TrackDto> = Vec::new();
    let mut removed_index = 0usize;

    {
        let Ok(mut locked) = player.lock() else {
            return;
        };
        let p = &mut *locked;
        loop {
            let Some(next_index) = natural_next_index(p.index, p.queue.len(), p.mode) else {
                break;
            };
            if next_index == p.index {
                break;
            }
            let Some(next_track) = p.queue.get(next_index).cloned() else {
                break;
            };
            if is_track_unavailable(&next_track.id) {
                let current_id = p.current.as_ref().map(|track| track.id.clone());
                if remove_queued_track_by_id(
                    &mut p.queue,
                    &mut p.original_queue,
                    &mut p.index,
                    current_id.as_deref(),
                    &next_track.id,
                ) {
                    removed_names.push(next_track.name);
                    continue;
                }
                break;
            }
            if begin_track_check(&next_track.id) {
                target = Some(next_track);
            }
            break;
        }
        if !removed_names.is_empty() {
            queue_snapshot = p.queue.clone();
            removed_index = p.index;
        }
    }

    if !removed_names.is_empty() {
        let names = removed_names.join("、");
        let index = removed_index;
        update_ui(&ui, move |ui| {
            ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
                &queue_snapshot,
            )))));
            ui.set_queue_index(index as i32);
            set_status_temp(
                ui,
                format!("已移出不可播放歌曲：{names}"),
                Duration::from_millis(2400),
            );
        });
    }

    let Some(track) = target else {
        return;
    };
    let prefs_snapshot = prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
    let selected = track_quality_map()
        .lock()
        .ok()
        .and_then(|map| map.get(&track.id).cloned())
        .unwrap_or_else(|| prefs_snapshot.quality.clone());
    let requested = if selected == "auto" {
        auto_quality(&track.quality).to_string()
    } else {
        selected
    };
    let result = netease::resolve_song_url(&state, &track.id, Some(requested.as_str())).await;
    match result {
        Ok(_) => {
            mark_track_available(&track.id);
        }
        Err(error) if error.unavailable => {
            let newly = mark_track_unavailable(&track.id);
            logger::log(
                "info",
                "check",
                &format!("next track unavailable id={} newly={newly}", track.id),
            );
            let grey_id = track.id.clone();
            update_ui(&ui, move |ui| apply_track_unavailable_to_ui(ui, &grey_id));

            let removal = match player.lock() {
                Ok(mut locked) => {
                    let p = &mut *locked;
                    let current_id = p.current.as_ref().map(|current| current.id.clone());
                    if remove_queued_track_by_id(
                        &mut p.queue,
                        &mut p.original_queue,
                        &mut p.index,
                        current_id.as_deref(),
                        &track.id,
                    ) {
                        Some((p.queue.clone(), p.index))
                    } else {
                        None
                    }
                }
                Err(_) => None,
            };
            if let Some((queue_snapshot, index)) = removal {
                let message = format!("已移出不可播放歌曲：{}", track.name);
                update_ui(&ui, move |ui| {
                    ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(
                        track_items_for_ui(&queue_snapshot),
                    ))));
                    ui.set_queue_index(index as i32);
                    set_status_temp(ui, message, Duration::from_millis(2400));
                });
            }
        }
        Err(_) => finish_track_check_unknown(&track.id),
    }
}

fn play_next_manual(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: &Arc<AppState>,
    ui: &Weak<AppWindow>,
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    lyrics: &Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: &Arc<AtomicU64>,
    prefs: &Arc<Mutex<Prefs>>,
) {
    AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
    let track = {
        let mut player = match player.lock() {
            Ok(player) => player,
            Err(_) => return,
        };
        let Some(next) = manual_next_index(player.index, player.queue.len(), player.mode) else {
            if let Some(ui) = ui.upgrade() {
                set_status_temp(
                    &ui,
                    "已到播放队列末尾".to_string(),
                    Duration::from_millis(1800),
                );
            }
            return;
        };
        player.index = next;
        let track = player.queue[next].clone();
        player.current = Some(track.clone());
        player.resume_position = 0.0;
        track
    };
    play_queued_track(
        track, runtime, state, ui, audio, player, lyrics, generation, prefs,
    );
}

fn play_prev_manual(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: &Arc<AppState>,
    ui: &Weak<AppWindow>,
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    lyrics: &Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: &Arc<AtomicU64>,
    prefs: &Arc<Mutex<Prefs>>,
) {
    AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
    let token = generation.load(Ordering::Relaxed);
    let loaded_position = audio.snapshot.lock().ok().and_then(|snapshot| {
        if snapshot.token == token && snapshot.loaded && snapshot.position.is_finite() {
            Some(snapshot.position.max(0.0))
        } else {
            None
        }
    });
    if prev_should_restart(loaded_position) {
        if let Ok(mut player) = player.lock() {
            player.resume_position = 0.0;
        }
        let _ = audio.tx.send(AudioCmd::Seek { value: 0.0, token });
        if let Some(ui) = ui.upgrade() {
            ui.set_progress(0.0);
            ui.set_position_text("00:00".into());
            ui.set_lyric_follow(true);
        }
        return;
    }
    let track = {
        let mut player = match player.lock() {
            Ok(player) => player,
            Err(_) => return,
        };
        let Some(previous) = manual_prev_index(player.index, player.queue.len(), player.mode)
        else {
            return;
        };
        player.index = previous;
        let track = player.queue[previous].clone();
        player.current = Some(track.clone());
        player.resume_position = 0.0;
        track
    };
    play_queued_track(
        track, runtime, state, ui, audio, player, lyrics, generation, prefs,
    );
}

fn play_next_natural(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: &Arc<AppState>,
    ui: &Weak<AppWindow>,
    audio: &AudioHandle,
    player: &Arc<Mutex<Player>>,
    lyrics: &Arc<Mutex<Vec<netease::LyricLine>>>,
    generation: &Arc<AtomicU64>,
    prefs: &Arc<Mutex<Prefs>>,
) {
    let (track, replay_request) = {
        let mut player = match player.lock() {
            Ok(player) => player,
            Err(_) => return,
        };
        let Some(next) = natural_next_index(player.index, player.queue.len(), player.mode) else {
            if let Some(ui) = ui.upgrade() {
                ui.set_playing(false);
                ui.set_loading(false);
                set_status_temp(
                    &ui,
                    "已播放到队列末尾".to_string(),
                    Duration::from_millis(2400),
                );
            }
            set_media_playing(false);
            return;
        };
        let repeat_local =
            natural_next_is_local_replay(player.index, player.queue.len(), player.mode);
        let request = if repeat_local {
            Some(generation.fetch_add(1, Ordering::Relaxed) + 1)
        } else {
            None
        };
        player.index = next;
        let track = player.queue[next].clone();
        player.current = Some(track.clone());
        player.resume_position = 0.0;
        if let Some(request) = request {
            player.instance = player.instance.saturating_add(1);
            let instance = player.instance;
            if player.reported_instance != instance {
                player.pending_report = Some(PlayReport {
                    token: request,
                    instance,
                    track_id: track.id.clone(),
                    source_id: if player.queue_source.id.is_empty() {
                        "0".to_string()
                    } else {
                        player.queue_source.id.clone()
                    },
                });
            }
        }
        (track, request)
    };
    if let Some(request) = replay_request {
        // Single-track repeat (or a one-song Loop/Shuffle queue): replay the
        // cached file in place without re-resolving/downloading it. The cover,
        // album and lyric text stay on screen for the same track.
        CURRENT_TRIAL.store(false, Ordering::Relaxed);
        set_media_playing(false);
        if audio
            .tx
            .send(AudioCmd::Replay {
                token: request,
                autoplay: true,
            })
            .is_err()
        {
            report_play_error(ui, generation, request, "音频播放器未启动".to_string());
            return;
        }
        let duration = track.duration_ms as f32 / 1000.0;
        update_ui(ui, move |ui| {
            ui.set_progress(0.0);
            ui.set_position_text("00:00".into());
            ui.set_duration_text(format_clock(duration).into());
            ui.set_duration(duration);
            ui.set_lyric_index(-1);
            ui.set_lyric_follow(true);
            ui.set_lyric_scroll_y(0.0);
            ui.set_loading(true);
            ui.set_playing(true);
            ui.set_seeking(false);
            ui.set_status_text("正在加载音源…".into());
        });
        return;
    }
    play_queued_track(
        track, runtime, state, ui, audio, player, lyrics, generation, prefs,
    );
}

#[derive(Clone, Default)]
struct HomeParts {
    feature: Option<netease::PlaylistDto>,
    shelf: Vec<netease::PlaylistDto>,
    recommend_all: Vec<netease::PlaylistDto>,
}

fn home_parts(home: &netease::HomeFeed) -> HomeParts {
    // The right hero card comes from the official daily resource only.
    // Never fall back to an arbitrary search result named "私人雷达".
    let feature = home.feature.clone();
    let mut recommend_all = home.recommended.clone();
    if let Some(feature) = &feature {
        let feature_name = feature.name.trim().to_string();
        recommend_all
            .retain(|playlist| playlist.id != feature.id && playlist.name.trim() != feature_name);
    }
    recommend_all.retain(|playlist| playlist.name.trim() != "私人雷达");
    let shelf = recommend_all.iter().take(10).cloned().collect();
    HomeParts {
        feature,
        shelf,
        recommend_all,
    }
}

fn home_cover_endpoints(home: &netease::HomeFeed) -> Vec<String> {
    let parts = home_parts(home);
    let mut endpoints = Vec::new();
    if let Some(track) = home.daily.first() {
        endpoints.push(cover_url(&track.cover_url, 500));
    }
    if let Some(playlist) = &parts.feature {
        endpoints.push(cover_url(&playlist.cover_url, 500));
    }
    for playlist in parts.shelf.iter().take(10) {
        endpoints.push(cover_url(
            &playlist.cover_url,
            playlist_cover_size(PlaylistTarget::Home),
        ));
    }
    for playlist in parts.recommend_all.iter().take(30) {
        endpoints.push(cover_url(
            &playlist.cover_url,
            playlist_cover_size(PlaylistTarget::RecommendAll),
        ));
    }
    for (index, track) in home.recent.iter().take(80).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::Recent, index),
        ));
    }
    for (index, track) in home.daily.iter().take(80).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::Daily, index),
        ));
    }
    for (index, track) in home.new_songs.iter().take(40).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::New, index),
        ));
    }
    endpoints
}

/// Keep the synchronous preload to the home first screen only. The 30 covers
/// behind "更多" and off-screen tracks are warmed by `spawn_home_covers` after
/// the first frame instead of blocking it.
fn home_preload_endpoints(home: &netease::HomeFeed) -> Vec<String> {
    let parts = home_parts(home);
    let mut endpoints = Vec::new();
    if let Some(track) = home.daily.first() {
        endpoints.push(cover_url(&track.cover_url, 500));
    }
    if let Some(playlist) = &parts.feature {
        endpoints.push(cover_url(&playlist.cover_url, 500));
    }
    for playlist in parts.shelf.iter().take(8) {
        endpoints.push(cover_url(
            &playlist.cover_url,
            playlist_cover_size(PlaylistTarget::Home),
        ));
    }
    for (index, track) in home.recent.iter().take(8).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::Recent, index),
        ));
    }
    for (index, track) in home.daily.iter().take(8).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::Daily, index),
        ));
    }
    for (index, track) in home.new_songs.iter().take(8).enumerate() {
        endpoints.push(cover_url(
            &track.cover_url,
            track_cover_size(TrackTarget::New, index),
        ));
    }
    endpoints
}

/// Decode covers that already exist on disk before the models are built. This
/// is what makes the cached first frame show artwork without waiting for the
/// network refresh.
async fn preload_covers(endpoints: Vec<String>) -> CoverImages {
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let total = endpoints.len();
        let mut covers = CoverImages::new();
        let mut seen = std::collections::HashSet::new();
        let mut hits = 0usize;
        let mut misses = 0usize;
        let mut skipped = 0usize;
        let mut budget_hit = false;
        for endpoint in endpoints {
            if !budget_hit && started.elapsed().as_millis() >= COVER_PRELOAD_BUDGET_MS {
                budget_hit = true;
            }
            if budget_hit {
                skipped += 1;
                continue;
            }
            if endpoint.is_empty() || !seen.insert(endpoint.clone()) {
                continue;
            }
            let mut decoded = None;
            for candidate in cover_endpoint_variants(&endpoint) {
                if let Some(path) = cover_cache::cached_path(&candidate) {
                    if let Some(buffer) = cover_buffer(&path) {
                        decoded = Some(buffer);
                        break;
                    }
                    cover_cache::forget_path(&path);
                }
            }
            if let Some(buffer) = decoded {
                covers.insert(endpoint, buffer);
                hits += 1;
            } else {
                misses += 1;
            }
        }
        let elapsed = started.elapsed().as_millis();
        crate::logger::log(
            "info",
            "cover",
            &format!(
                "preload endpoints={total} unique={} hits={hits} misses={misses} skipped={skipped} budget_ms={COVER_PRELOAD_BUDGET_MS} budget_hit={budget_hit} elapsed_ms={elapsed}",
                seen.len()
            ),
        );
        if budget_hit {
            crate::logger::log(
                "warn",
                "cover",
                &format!(
                    "preload exceeded budget: elapsed_ms={elapsed} skipped={skipped}; remaining covers stay on the background loader"
                ),
            );
        }
        covers
    })
    .await
    .unwrap_or_default()
}

/// Render the home feed models. Shared by the first-frame cache snapshot and
/// the refreshed result. Cached artwork is decoded from disk first; misses are
/// left as gradients for the caller's background cover requests.
async fn render_home_models(
    state: &Arc<AppState>,
    ui: &Weak<AppWindow>,
    home: &netease::HomeFeed,
    epoch: u64,
    generation: u64,
) {
    if !home_generation_valid(state.as_ref(), epoch, generation) {
        return;
    }
    // Slint's TrackItem/PlaylistItem contain non-Send image handles, so the
    // conversion must happen inside the event-loop closure. HomeFeed itself
    // is plain data and can cross threads.
    let home = netease::HomeFeed::clone(home);
    let protected = home_cover_endpoints(&home);
    cover_cache::protect_page(protected.into_iter().filter(|url| !url.is_empty()));
    let parts_for_log = home_parts(&home);
    let preload = home_preload_endpoints(&home);
    crate::logger::log(
        "info",
        "cover",
        &format!(
            "preload plan shelf={} recommend_bg={} endpoints={} budget_ms={COVER_PRELOAD_BUDGET_MS}",
            parts_for_log.shelf.len(),
            parts_for_log.recommend_all.len(),
            preload.len()
        ),
    );
    let covers = preload_covers(preload).await;
    if !home_generation_valid(state.as_ref(), epoch, generation) {
        return;
    }
    let ui_state = state.clone();
    update_ui(ui, move |ui| {
        if !home_generation_valid(ui_state.as_ref(), epoch, generation) {
            return;
        }
        let parts = home_parts(&home);
        let daily_first = home.daily.first().cloned();
        let daily_count = home.daily.len();
        let feature = parts.feature;
        ui.set_recent_tracks(ModelRc::from(Rc::new(VecModel::from(
            track_items_with_covers(&home.recent, TrackTarget::Recent, &covers),
        ))));
        ui.set_daily_tracks(ModelRc::from(Rc::new(VecModel::from(
            track_items_with_covers(&home.daily, TrackTarget::Daily, &covers),
        ))));
        ui.set_new_tracks(ModelRc::from(Rc::new(VecModel::from(
            track_items_with_covers(&home.new_songs, TrackTarget::New, &covers),
        ))));
        ui.set_playlists(ModelRc::from(Rc::new(VecModel::from(
            playlist_items_with_covers(&parts.shelf, PlaylistTarget::Home, &covers),
        ))));
        ui.set_recommend_all(ModelRc::from(Rc::new(VecModel::from(
            playlist_items_with_covers(&parts.recommend_all, PlaylistTarget::RecommendAll, &covers),
        ))));

        let daily_tint = daily_first
            .as_ref()
            .map(|track| color_for(&track.id))
            .unwrap_or_else(|| Color::from_rgb_u8(201, 32, 39));
        let daily_cover = daily_first
            .as_ref()
            .map(|track| cover_url(&track.cover_url, 500))
            .and_then(|endpoint| covers.get(&endpoint))
            .map(|buffer| Image::from_rgba8(buffer.clone()))
            .unwrap_or_default();
        ui.set_daily_feature(PlaylistItem {
            id: "daily".into(),
            title: "每日推荐".into(),
            meta: if daily_count > 0 {
                format!("每天 6:00 更新 · {daily_count} 首").into()
            } else {
                "登录后同步每日推荐".into()
            },
            cover: daily_cover,
            tint: daily_tint,
            pinned: false,
        });
        if let Some(playlist) = &feature {
            let endpoint = cover_url(&playlist.cover_url, 500);
            ui.set_feature_playlist(PlaylistItem {
                id: playlist.id.clone().into(),
                title: playlist.name.clone().into(),
                meta: format!("{} · {} 首", playlist.creator, playlist.track_count).into(),
                cover: covers
                    .get(&endpoint)
                    .map(|buffer| Image::from_rgba8(buffer.clone()))
                    .unwrap_or_default(),
                tint: color_for(&playlist.id),
                pinned: false,
            });
        } else {
            ui.set_feature_playlist(PlaylistItem {
                id: "".into(),
                title: "发现音乐".into(),
                meta: "登录后获取推荐歌单".into(),
                cover: Image::default(),
                tint: Color::from_rgb_u8(60, 40, 80),
                pinned: false,
            });
        }
    });
}

/// Start background cover requests for a rendered home page. This runs for the
/// cached snapshot as well as the refreshed feed, so an offline first frame
/// still fills in whatever the disk cache has and retries the rest.
fn spawn_home_covers(
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    home: &netease::HomeFeed,
    epoch: u64,
    generation: u64,
) {
    let guard = CoverGuard::Home { epoch, generation };
    let parts = home_parts(home);
    let endpoints = home_cover_endpoints(home);
    cover_cache::protect_page(endpoints.into_iter().filter(|url| !url.is_empty()));
    let recent_covers = home.recent.clone();
    let daily_covers = home.daily.clone();
    let new_covers = home.new_songs.clone();
    let daily_first_cover = home.daily.first().cloned();
    let feature_cover = parts.feature.clone();
    if let Some(track) = daily_first_cover {
        let endpoint = cover_url(&track.cover_url, 500);
        let daily_track_id = track.id.clone();
        if !endpoint.is_empty() {
            let cover_state = state.clone();
            let cover_ui = ui.clone();
            tokio::spawn(async move {
                if let Some(path) = tokio::time::timeout(
                    Duration::from_secs(8),
                    fetch_cover(&cover_state, endpoint),
                )
                .await
                .ok()
                .flatten()
                {
                    if !guard.valid(cover_state.as_ref()) {
                        return;
                    }
                    let decode_path = path.clone();
                    let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
                        .await
                        .ok()
                        .flatten();
                    let Some(image) = image else {
                        cover_cache::forget_path(&path);
                        return;
                    };
                    if !guard.valid(cover_state.as_ref()) {
                        return;
                    }
                    let ui_state = cover_state.clone();
                    update_ui(&cover_ui, move |ui| {
                        if !guard.valid(ui_state.as_ref()) {
                            return;
                        }
                        let same_track = ui
                            .get_daily_tracks()
                            .row_data(0)
                            .is_some_and(|item| item.id.as_str() == daily_track_id.as_str());
                        if !same_track {
                            return;
                        }
                        let mut item = ui.get_daily_feature();
                        if item.id.as_str() != "daily" {
                            return;
                        }
                        item.cover = Image::from_rgba8(image);
                        ui.set_daily_feature(item);
                    });
                }
            });
        }
    }
    if let Some(playlist) = feature_cover {
        let endpoint = cover_url(&playlist.cover_url, 500);
        let feature_id = playlist.id.clone();
        if !endpoint.is_empty() {
            let cover_state = state.clone();
            let cover_ui = ui.clone();
            tokio::spawn(async move {
                if let Some(path) = tokio::time::timeout(
                    Duration::from_secs(8),
                    fetch_cover(&cover_state, endpoint),
                )
                .await
                .ok()
                .flatten()
                {
                    if !guard.valid(cover_state.as_ref()) {
                        return;
                    }
                    let decode_path = path.clone();
                    let image = tokio::task::spawn_blocking(move || cover_buffer(&decode_path))
                        .await
                        .ok()
                        .flatten();
                    let Some(image) = image else {
                        cover_cache::forget_path(&path);
                        return;
                    };
                    if !guard.valid(cover_state.as_ref()) {
                        return;
                    }
                    let ui_state = cover_state.clone();
                    update_ui(&cover_ui, move |ui| {
                        if !guard.valid(ui_state.as_ref()) {
                            return;
                        }
                        let mut item = ui.get_feature_playlist();
                        if item.id.as_str() != feature_id.as_str() {
                            return;
                        }
                        item.cover = Image::from_rgba8(image);
                        ui.set_feature_playlist(item);
                    });
                }
            });
        }
    }
    for (target, tracks, limit) in [
        (TrackTarget::Recent, recent_covers, 80usize),
        (TrackTarget::Daily, daily_covers, 80),
        (TrackTarget::New, new_covers, 40),
    ] {
        tokio::spawn(load_track_covers(
            state.clone(),
            ui.clone(),
            target,
            tracks,
            limit,
            guard,
        ));
    }
    tokio::spawn(load_playlist_covers(
        state.clone(),
        ui.clone(),
        PlaylistTarget::Home,
        parts.shelf,
        10,
        guard,
    ));
    tokio::spawn(load_playlist_covers(
        state.clone(),
        ui.clone(),
        PlaylistTarget::RecommendAll,
        parts.recommend_all,
        30,
        guard,
    ));
}

fn load_home(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    catalog: Arc<Mutex<Catalog>>,
) {
    let generation = HOME_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    runtime.spawn(async move {
        let epoch = state.session_epoch();
        let account_id = state
            .account()
            .map(|account| account.user_id)
            .unwrap_or_default();
        let logged_in = !account_id.is_empty();
        let same_account = catalog_owner(&HOME_ACCOUNT) == account_id;
        let cached = home_cache::load().filter(|cache| cache.matches(&account_id));
        if let Some(cache) = &cached {
            crate::logger::log(
                "info",
                "home",
                &format!(
                    "cache snapshot date={} recommended={}",
                    cache.date,
                    cache.recommended.len()
                ),
            );
        }
        let in_memory_home = {
            if !same_account {
                None
            } else {
                let catalog = catalog.lock().ok();
                catalog.and_then(|catalog| {
                    if catalog.playlists.is_empty()
                        && catalog.daily.is_empty()
                        && catalog.new_songs.is_empty()
                    {
                        None
                    } else {
                        Some(netease::HomeFeed {
                            recommended: catalog.playlists.clone(),
                            feature: None,
                            new_songs: catalog.new_songs.clone(),
                            daily: catalog.daily.clone(),
                            recent: catalog.recent.clone(),
                            error: None,
                        })
                    }
                })
            }
        };
        let previous_home = cached
            .as_ref()
            .map(|cache| cache.to_home_feed())
            .or(in_memory_home);
        if let Some(cache) = &cached {
            if !home_generation_valid(state.as_ref(), epoch, generation) {
                return;
            }
            let mut snapshot = cache.to_home_feed();
            snapshot.recent = merge_recent(&local_recent_snapshot(), &snapshot.recent);
            render_home_models(&state, &ui, &snapshot, epoch, generation).await;
            if !home_generation_valid(state.as_ref(), epoch, generation) {
                return;
            }
            spawn_home_covers(state.clone(), ui.clone(), &snapshot, epoch, generation);
            set_catalog_owner(&HOME_ACCOUNT, &account_id);
        }

        let fresh = match netease::home_feed(&state).await {
            Ok(home) => home,
            Err(error) => {
                if !home_generation_valid(state.as_ref(), epoch, generation) {
                    return;
                }
                if let Some(cache) = &cached {
                    crate::logger::log(
                        "warn",
                        "home",
                        &format!("refresh failed, using cache date={}: {error}", cache.date),
                    );
                    let mut fallback = cache.to_home_feed();
                    fallback.recent = merge_recent(&local_recent_snapshot(), &fallback.recent);
                    fallback.error = Some(format!("使用缓存：{error}"));
                    let message = fallback.error.clone().unwrap_or_default();
                    render_home_models(&state, &ui, &fallback, epoch, generation).await;
                    if !home_generation_valid(state.as_ref(), epoch, generation) {
                        return;
                    }
                    spawn_home_covers(state.clone(), ui.clone(), &fallback, epoch, generation);
                    let status_state = state.clone();
                    update_ui(&ui, move |ui| {
                        if home_generation_valid(status_state.as_ref(), epoch, generation) {
                            ui.set_status_text(message.into());
                        }
                    });
                } else if let Some(previous) = &previous_home {
                    let mut fallback = netease::HomeFeed::clone(previous);
                    fallback.recent = merge_recent(&local_recent_snapshot(), &fallback.recent);
                    fallback.error = Some(format!("刷新失败，保留上次内容：{error}"));
                    let message = fallback.error.clone().unwrap_or_default();
                    render_home_models(&state, &ui, &fallback, epoch, generation).await;
                    if !home_generation_valid(state.as_ref(), epoch, generation) {
                        return;
                    }
                    spawn_home_covers(state.clone(), ui.clone(), &fallback, epoch, generation);
                    let status_state = state.clone();
                    update_ui(&ui, move |ui| {
                        if home_generation_valid(status_state.as_ref(), epoch, generation) {
                            ui.set_status_text(message.into());
                        }
                    });
                } else {
                    let status_state = state.clone();
                    update_ui(&ui, move |ui| {
                        if home_generation_valid(status_state.as_ref(), epoch, generation) {
                            ui.set_status_text(error.into());
                        }
                    });
                }
                return;
            }
        };
        if !home_generation_valid(state.as_ref(), epoch, generation) {
            return;
        }
        let mut home = if let Some(previous) = &previous_home {
            home_cache::merge_home(previous, fresh)
        } else {
            fresh
        };
        if home_cache::is_cacheable(&home, logged_in) {
            home_cache::save(&home_cache::CachedHome::from_home(&account_id, &home));
        } else {
            crate::logger::log(
                "info",
                "home",
                "home feed incomplete, not caching for today",
            );
        }
        home.recent = merge_recent(&local_recent_snapshot(), &home.recent);
        let home_error = home.error.clone();
        if let Ok(mut catalog) = catalog.lock() {
            catalog.recent = home.recent.clone();
            catalog.daily = home.daily.clone();
            catalog.new_songs = home.new_songs.clone();
            catalog.playlists = home.recommended.clone();
        }
        render_home_models(&state, &ui, &home, epoch, generation).await;
        if !home_generation_valid(state.as_ref(), epoch, generation) {
            return;
        }
        set_catalog_owner(&HOME_ACCOUNT, &account_id);
        let status_state = state.clone();
        update_ui(&ui, move |ui| {
            if !home_generation_valid(status_state.as_ref(), epoch, generation) {
                return;
            }
            if let Some(error) = home_error {
                ui.set_status_text(error.into());
            } else if !ui.get_login_open() {
                ui.set_status_text("".into());
            }
        });

        spawn_home_covers(state.clone(), ui.clone(), &home, epoch, generation);
    });
}

fn load_library(
    runtime: &Arc<tokio::runtime::Runtime>,
    state: Arc<AppState>,
    ui: Weak<AppWindow>,
    catalog: Arc<Mutex<Catalog>>,
) {
    let generation = LIBRARY_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    runtime.spawn(async move {
        let epoch = state.session_epoch();
        let account_id = state
            .account()
            .map(|account| account.user_id)
            .unwrap_or_default();
        let same_account = catalog_owner(&LIBRARY_ACCOUNT) == account_id;
        let cached = library_cache::load().filter(|cache| cache.matches(&account_id));
        if let Some(cache) = &cached {
            if !library_generation_valid(state.as_ref(), epoch, generation) {
                return;
            }
            let ordered = ordered_library_playlists(&cache.playlists);
            let liked_header = cache.liked_header.clone();
            let cached_remote_recent = cache.recent.clone();
            let cached_liked_ids = cache.liked_ids.clone();
            let preload_recent = merge_recent(&local_recent_snapshot(), &cached_remote_recent);
            let covers =
                preload_library_covers(&ordered, &preload_recent, liked_header.as_ref()).await;
            if !library_generation_valid(state.as_ref(), epoch, generation) {
                return;
            }
            // Recompute after the preload await so songs played while it was
            // in flight stay at the top of the recent list.
            let recent_tracks = merge_recent(&local_recent_snapshot(), &cached_remote_recent);
            set_catalog_owner(&LIBRARY_ACCOUNT, &account_id);
            if let Ok(mut set) = liked_ids().lock() {
                if set.is_empty() {
                    *set = cached_liked_ids.iter().cloned().collect();
                }
            }
            if let Ok(mut catalog) = catalog.lock() {
                catalog.library_playlists = ordered.clone();
                catalog.library_recent = recent_tracks.clone();
            }
            let ui_state = state.clone();
            let ui_ordered = ordered.clone();
            let ui_recent = recent_tracks.clone();
            let ui_liked = liked_header.clone();
            update_ui(&ui, move |ui| {
                if !library_generation_valid(ui_state.as_ref(), epoch, generation) {
                    return;
                }
                render_library_models(
                    ui,
                    &ui_ordered,
                    &ui_recent,
                    ui_liked.as_ref(),
                    &covers,
                    true,
                );
            });
            spawn_library_covers(
                state.clone(),
                ui.clone(),
                ordered,
                recent_tracks,
                liked_header,
                epoch,
                generation,
            );
        }

        // Keep the current model as the fallback for section failures even
        // when there is no disk snapshot yet.
        let in_memory = {
            if !same_account {
                None
            } else {
                let catalog = catalog.lock().ok();
                catalog.and_then(|catalog| {
                    if catalog.library_playlists.is_empty() && catalog.library_recent.is_empty() {
                        None
                    } else {
                        let ids = liked_ids()
                            .lock()
                            .map(|set| set.iter().cloned().collect())
                            .unwrap_or_default();
                        Some(library_cache::CachedLibrary::from_parts(
                            account_id.clone(),
                            catalog.library_playlists.clone(),
                            catalog.library_recent.clone(),
                            None,
                            ids,
                        ))
                    }
                })
            }
        };
        let previous = cached.clone().or(in_memory);

        match netease::library_data(&state).await {
            Ok(data) => {
                if !library_generation_valid(state.as_ref(), epoch, generation) {
                    return;
                }
                let Some(merged) = library_cache::merge(previous.as_ref(), &data, &account_id)
                else {
                    return;
                };
                library_cache::save(&merged);
                let ordered_playlists = ordered_library_playlists(&merged.playlists);
                let liked_header = merged.liked_header.clone();
                let merged_recent = merged.recent.clone();
                let merged_liked_ids = merged.liked_ids.clone();
                let preload_recent = merge_recent(&local_recent_snapshot(), &merged_recent);
                let library_error = data.error.clone();
                let liked_ok = data.liked_ok;
                let covers = preload_library_covers(
                    &ordered_playlists,
                    &preload_recent,
                    liked_header.as_ref(),
                )
                .await;
                if !library_generation_valid(state.as_ref(), epoch, generation) {
                    return;
                }
                let recent_tracks = merge_recent(&local_recent_snapshot(), &merged_recent);
                set_catalog_owner(&LIBRARY_ACCOUNT, &account_id);
                if let Ok(mut catalog) = catalog.lock() {
                    catalog.library_playlists = ordered_playlists.clone();
                    catalog.library_recent = recent_tracks.clone();
                }
                let likes_pending = like_inflight()
                    .lock()
                    .map(|set| !set.is_empty())
                    .unwrap_or(false);
                if !likes_pending {
                    let should_restore = if liked_ok {
                        true
                    } else {
                        liked_ids()
                            .lock()
                            .map(|set| set.is_empty())
                            .unwrap_or(false)
                    };
                    if should_restore {
                        if let Ok(mut set) = liked_ids().lock() {
                            *set = merged_liked_ids.iter().cloned().collect();
                        }
                    }
                }
                let ui_state = state.clone();
                let ui_ordered = ordered_playlists.clone();
                let ui_recent = recent_tracks.clone();
                let ui_liked = liked_header.clone();
                update_ui(&ui, move |ui| {
                    if !library_generation_valid(ui_state.as_ref(), epoch, generation) {
                        return;
                    }
                    render_library_models(
                        ui,
                        &ui_ordered,
                        &ui_recent,
                        ui_liked.as_ref(),
                        &covers,
                        true,
                    );
                    let current_id = ui.get_current_id().to_string();
                    let liked = liked_ids()
                        .lock()
                        .map(|set| set.contains(&current_id))
                        .unwrap_or(false);
                    ui.set_current_liked(liked);
                    if let Some(error) = library_error {
                        ui.set_status_text(error.into());
                    } else if !ui.get_login_open() {
                        ui.set_status_text("".into());
                    }
                });
                if !library_generation_valid(state.as_ref(), epoch, generation) {
                    return;
                }
                spawn_library_covers(
                    state.clone(),
                    ui.clone(),
                    ordered_playlists,
                    recent_tracks,
                    liked_header,
                    epoch,
                    generation,
                );
            }
            Err(error) => {
                if library_generation_valid(state.as_ref(), epoch, generation) {
                    let status_state = state.clone();
                    update_ui(&ui, move |ui| {
                        if library_generation_valid(status_state.as_ref(), epoch, generation) {
                            ui.set_status_text(error.into());
                        }
                    });
                }
            }
        }
    });
}

fn log_startup_phase(origin: Instant, phase: &str) {
    logger::log(
        "info",
        "startup",
        &format!(
            "startup phase={phase} elapsed_ms={}",
            origin.elapsed().as_millis()
        ),
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let startup_origin = Instant::now();
    libnetease::init();
    logger::init(paths::log_dir());
    logger::log(
        "info",
        "app",
        &format!(
            "build={BUILD_LABEL} os={} arch={} cpus={}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::thread::available_parallelism()
                .map(|count| count.get())
                .unwrap_or(0)
        ),
    );
    log_startup_phase(startup_origin, "logger_init");
    let audio_cache_cutoff = std::time::SystemTime::now();
    let audio_cleanup_origin = Instant::now();
    if let Err(error) = std::thread::Builder::new()
        .name("decro-audio-cleanup".into())
        .spawn(move || {
            paths::clean_audio_cache_older_than(audio_cache_cutoff);
            logger::log(
                "debug",
                "startup",
                &format!(
                    "audio cache cleanup completed elapsed_ms={}",
                    audio_cleanup_origin.elapsed().as_millis()
                ),
            );
        })
    {
        logger::log(
            "warn",
            "startup",
            &format!("audio cache cleanup thread failed: {error}"),
        );
    }

    let state = Arc::new(AppState::new());
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );

    let ui = AppWindow::new()?;
    log_startup_phase(startup_origin, "app_window");
    ui.set_build_label(BUILD_LABEL.into());
    watch_window_restore();
    media::start();
    let weak = ui.as_weak();
    // A couple of full-window repaints after startup also cover the first-map
    // partial-frame variants of the same software-renderer bug.
    for delay in [500u64, 1400u64] {
        let handle = ui.as_weak();
        Timer::single_shot(Duration::from_millis(delay), move || {
            if let Some(ui) = handle.upgrade() {
                ui.set_repaint_nudge(!ui.get_repaint_nudge());
            }
        });
    }
    let catalog = Arc::new(Mutex::new(Catalog::default()));
    let player = Arc::new(Mutex::new(Player::default()));
    let lyrics = Arc::new(Mutex::new(Vec::<netease::LyricLine>::new()));
    let generation = Arc::new(AtomicU64::new(0));
    let qr_generation = Arc::new(AtomicU64::new(0));
    let search_generation = Arc::new(AtomicU64::new(0));
    let detail_generation = Arc::new(AtomicU64::new(0));
    let player_anim = Arc::new(AtomicU64::new(0));
    let detail_history = Arc::new(Mutex::new(Vec::<DetailEntry>::new()));
    let detail_back_target = Arc::new(Mutex::new(None::<DetailEntry>));
    let last_detail_target = Arc::new(Mutex::new(None::<(String, String)>));
    let search_origin = Arc::new(Mutex::new(Vec::<SearchOrigin>::new()));
    let prefs = Arc::new(Mutex::new(load_prefs()));
    let snapshot = prefs
        .lock()
        .ok()
        .map(|prefs| prefs.clone())
        .unwrap_or_default();
    log_startup_phase(startup_origin, "prefs");
    cover_cache::init(snapshot.cover_cache_limit_mb as u64);
    log_startup_phase(startup_origin, "cover_init");
    let audio = spawn_audio();
    let seek_preview: SeekPreviewSlot = Arc::new(Mutex::new(None));
    {
        // Persist synchronously before quitting, and only then let the 5s
        // force-exit fallback proceed.
        let player_close = player.clone();
        let audio_close = audio.clone();
        let generation_close = generation.clone();
        ui.window().on_close_requested(move || {
            save_before_exit(&player_close, &audio_close, &generation_close);
            schedule_forced_exit();
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
        let player_quit = player.clone();
        let audio_quit = audio.clone();
        let generation_quit = generation.clone();
        ui.on_quit_app(move || {
            save_before_exit(&player_quit, &audio_quit, &generation_quit);
            schedule_forced_exit();
            let _ = slint::quit_event_loop();
        });
    }
    {
        // Periodic checkpoint, matching Tauri's 5s persistence. This also
        // covers a crash/force-kill without writing position 0 on every
        // track switch.
        let player = player.clone();
        let audio = audio.clone();
        let generation = generation.clone();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(5), move || {
            let has_queue = player
                .lock()
                .map(|player| !player.queue.is_empty())
                .unwrap_or(false);
            if has_queue {
                let position = current_position(&audio, &player, &generation);
                save_player(&player, position);
            }
        });
        std::mem::forget(timer);
    }
    {
        // Keep the Windows media flyout's timeline in sync without flooding
        // the SMTC worker: once per second is enough for its progress bar.
        let weak = weak.clone();
        let audio = audio.clone();
        let generation = generation.clone();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else { return };
            let token = generation.load(Ordering::Relaxed);
            if let Ok(snapshot) = audio.snapshot.lock() {
                if snapshot.token == token && (snapshot.loaded || snapshot.ended) {
                    let duration = if snapshot.duration > 0.5 {
                        snapshot.duration
                    } else {
                        ui.get_duration()
                    };
                    if duration > 0.5 {
                        media::update_position(snapshot.position, duration);
                    }
                }
            }
        });
        std::mem::forget(timer);
    }
    // Keep the Rust cookie jar / DPAPI file in sync with Set-Cookie updates
    // observed by the C transport (weapi calls).
    {
        let state = state.clone();
        let cookie_timer = Timer::default();
        cookie_timer.start(TimerMode::Repeated, Duration::from_secs(15), move || {
            let epoch = crate::state::cookie_epoch();
            if let Some(raw) = crate::libnetease::take_pending_set_cookies(epoch) {
                if state.merge_set_cookie(&raw, "timer", epoch) {
                    crate::auth::persist_state_cookies(&state);
                }
            }
        });
        std::mem::forget(cookie_timer);
    }
    // Login heartbeat: a light account check every 15 minutes, plus a token
    // refresh at most once per 6h.
    {
        let state = state.clone();
        let runtime = runtime.clone();
        let session_timer = Timer::default();
        session_timer.start(
            TimerMode::Repeated,
            Duration::from_secs(15 * 60),
            move || {
                let state = state.clone();
                runtime.spawn(async move {
                    auth::maintain_session(&state).await;
                });
            },
        );
        std::mem::forget(session_timer);
    }
    // Auth clears credentials only after a confirmed 301 plus an independent
    // account check. This timer only drops the stale personal UI and opens the
    // QR dialog; it must never clear credentials itself.
    {
        let weak = weak.clone();
        let state = state.clone();
        let runtime = runtime.clone();
        let catalog = catalog.clone();
        let search_generation = search_generation.clone();
        let detail_generation = detail_generation.clone();
        let detail_history = detail_history.clone();
        let detail_back_target = detail_back_target.clone();
        let search_origin = search_origin.clone();
        let mut handled = false;
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            // A heartbeat may recover an account after the startup restore
            // returned Unknown. Re-apply that account instead of leaving the
            // UI on the "login" screen while every request is authenticated.
            if auth::take_session_revived() {
                if let Some(account) = auth::logged_in_account(&state) {
                    let was_logged_in = weak.upgrade().is_some_and(|ui| ui.get_logged_in());
                    update_ui(&weak, move |ui| {
                        ui.set_logged_in(true);
                        ui.set_login_open(false);
                        if !was_logged_in {
                            clear_library_liked(ui);
                        }
                        let initial = initial_for(&account.nickname);
                        ui.set_account_name(account.nickname.into());
                        ui.set_account_id(account.user_id.into());
                        ui.set_account_initial(initial.into());
                        ui.set_status_text("登录状态已恢复".into());
                    });
                    if !was_logged_in {
                        load_home(&runtime, state.clone(), weak.clone(), catalog.clone());
                        load_library(&runtime, state.clone(), weak.clone(), catalog.clone());
                    }
                }
            }
            if !auth::session_expired() {
                handled = false;
                return;
            }
            if handled {
                return;
            }
            handled = true;
            home_cache::clear();
            library_cache::clear();
            clear_detail_cache();
            search_generation.fetch_add(1, Ordering::Relaxed);
            detail_generation.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut target) = detail_back_target.lock() {
                *target = None;
            }
            if let Ok(mut history) = detail_history.lock() {
                history.clear();
            }
            if let Ok(mut stack) = search_origin.lock() {
                clear_search_origin(&mut stack);
            }
            if let Ok(mut catalog) = catalog.lock() {
                catalog.detail.clear();
                catalog.search_songs.clear();
                catalog.search_playlists.clear();
                catalog.search_lyric_tracks.clear();
                catalog.library_playlists.clear();
                catalog.library_recent.clear();
                catalog.recent.clear();
                catalog.daily.clear();
                catalog.new_songs.clear();
                catalog.playlists.clear();
            }
            if let Ok(mut set) = liked_ids().lock() {
                set.clear();
            }
            if let Ok(mut list) = local_recent().lock() {
                list.clear();
            }
            let _ = fs::remove_file(paths::data_dir().join("recent-played.json"));
            if let Some(ui) = weak.upgrade() {
                let was_open = ui.get_login_open();
                ui.set_logged_in(false);
                ui.set_account_name("".into());
                ui.set_account_id("".into());
                ui.set_account_initial("D".into());
                ui.set_current_liked(false);
                clear_library_liked(&ui);
                ui.set_library_search_text("".into());
                ui.set_library_search_empty(false);
                ui.set_library_playlists(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<PlaylistItem>::new(),
                ))));
                ui.set_library_tracks(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<TrackItem>::new(),
                ))));
                ui.set_library_playlists_expanded(false);
                ui.set_library_common_count(8);
                ui.set_library_playlists_total(0);
                ui.set_recent_tracks(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<TrackItem>::new(),
                ))));
                ui.set_daily_tracks(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<TrackItem>::new(),
                ))));
                ui.set_new_tracks(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<TrackItem>::new(),
                ))));
                ui.set_playlists(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<PlaylistItem>::new(),
                ))));
                ui.set_recommend_all(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<PlaylistItem>::new(),
                ))));
                ui.set_detail_kind("".into());
                ui.set_detail_id("".into());
                ui.set_detail_title("".into());
                ui.set_detail_meta("".into());
                ui.set_detail_description("".into());
                ui.set_detail_first_id("".into());
                ui.set_detail_tracks(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<TrackItem>::new(),
                ))));
                ui.set_detail_albums(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<PlaylistItem>::new(),
                ))));
                ui.set_daily_feature(PlaylistItem {
                    id: "daily".into(),
                    title: "每日推荐".into(),
                    meta: "登录后同步每日推荐".into(),
                    cover: Image::default(),
                    tint: Color::from_rgb_u8(201, 32, 39),
                    pinned: false,
                });
                ui.set_feature_playlist(PlaylistItem {
                    id: "".into(),
                    title: "发现音乐".into(),
                    meta: "登录后获取推荐歌单".into(),
                    cover: Image::default(),
                    tint: Color::from_rgb_u8(60, 40, 80),
                    pinned: false,
                });
                ui.set_player_menu_open(false);
                ui.set_detail_more_open(false);
                ui.set_detail_track_menu_id("".into());
                ui.set_player_open(false);
                ui.set_player_visible(false);
                ui.set_cover_flying(false);
                ui.set_workspace_hidden(false);
                ui.set_controls_ready(true);
                ui.set_queue_open(false);
                ui.set_login_open(true);
                ui.set_status_text("登录已过期，请重新扫码；VIP 歌曲将只能试听".into());
                ui.set_search_has_origin(false);
                switch_page(&ui, "home");
                if !was_open {
                    ui.invoke_refresh_qr();
                }
            }
            // Put public recommendations back behind the login dialog.
            load_home(&runtime, state.clone(), weak.clone(), catalog.clone());
        });
        std::mem::forget(timer);
    }

    ui.set_volume(snapshot.volume);
    ui.set_quality(snapshot.quality.clone().into());
    ui.set_low_power(snapshot.low_power);
    ui.set_show_translation(snapshot.show_translation);
    ui.set_cover_accent(snapshot.cover_accent);
    ui.set_cover_cache_limit_mb(snapshot.cover_cache_limit_mb as i32);
    ui.set_cover_cache_status(cover_cache::status_text().into());
    ui.set_dark_mode(snapshot.theme != "light");
    let _ = audio.tx.send(AudioCmd::Volume(snapshot.volume));
    ui.set_data_dir(paths::data_dir().display().to_string().into());
    ui.set_ambient_background(ambient_background());
    ui.set_daily_feature(PlaylistItem {
        id: "daily".into(),
        title: "每日推荐".into(),
        meta: "登录后同步每日推荐".into(),
        cover: Image::default(),
        tint: Color::from_rgb_u8(201, 32, 39),
        pinned: false,
    });
    ui.set_feature_playlist(PlaylistItem {
        id: "".into(),
        title: "发现音乐".into(),
        meta: "登录后获取推荐歌单".into(),
        cover: Image::default(),
        tint: Color::from_rgb_u8(60, 40, 80),
        pinned: false,
    });
    let log_level = fs::read_to_string(paths::data_dir().join("log-level"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let log_level = match log_level.as_str() {
        "" => "info".to_string(),
        "warning" => "warn".to_string(),
        other => other.to_string(),
    };
    let _ = logger::set_level(&log_level);
    ui.set_log_level(log_level.into());
    {
        let weak = weak.clone();
        let state = state.clone();
        let runtime = runtime.clone();
        let restore_timer = Timer::default();
        restore_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let ui = weak.upgrade();
            if WINDOW_MINIMIZED.swap(false, Ordering::Relaxed) {
                if let Some(ui) = &ui {
                    ui.set_window_minimized(true);
                }
                memory::trim_working_set("minimize", "info");
            }
            if WINDOW_BACKGROUNDED.swap(false, Ordering::Relaxed) {
                if ui.as_ref().is_some_and(|ui| !ui.get_playing()) {
                    memory::trim_working_set("background", "debug");
                }
            }
            if WINDOW_RESTORED.swap(false, Ordering::Relaxed) {
                if let Some(ui) = &ui {
                    ui.set_window_minimized(false);
                    // Slint's software renderer can keep a stale partial frame after
                    // restoring a minimized window on Windows. Changing a full-window
                    // overlay forces it to repaint every pixel.
                    ui.set_repaint_nudge(!ui.get_repaint_nudge());
                }
                memory::log_stats("restored", "info");
                // A laptop may wake up with an expired token; check once on
                // restore instead of waiting for the 15-minute heartbeat.
                let state = state.clone();
                runtime.spawn(async move {
                    auth::maintain_session(&state).await;
                });
            }
        });
        std::mem::forget(restore_timer);
    }

    // Memory diagnostics and one idle trim, matching the Tauri build's logs.
    {
        let weak = weak.clone();
        let stats_timer = Timer::default();
        stats_timer.start(TimerMode::Repeated, Duration::from_secs(300), move || {
            memory::log_stats("periodic", "debug");
        });
        std::mem::forget(stats_timer);

        let handle = weak.clone();
        Timer::single_shot(Duration::from_millis(2500), move || {
            memory::log_stats("startup", "info");
            if let Some(ui) = handle.upgrade() {
                if !ui.get_playing() {
                    memory::trim_working_set("idle", "debug");
                }
            }
        });
    }

    ui.set_status_text("正在检查登录状态…".into());
    // Do not show the QR dialog until the account check actually says the
    // user is logged out. A network failure keeps it closed and shows an
    // offline message instead.
    ui.set_login_open(false);

    let initial_local = local_recent()
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default();
    if !initial_local.is_empty() {
        if let Ok(mut catalog) = catalog.lock() {
            catalog.recent = initial_local.clone();
        }
        ui.set_recent_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
            &initial_local,
        )))));
        let cover_tracks = initial_local.clone();
        runtime.spawn(load_track_covers(
            state.clone(),
            weak.clone(),
            TrackTarget::Recent,
            cover_tracks,
            80,
            CoverGuard::Epoch(state.session_epoch()),
        ));
    }

    if let Some(saved) = load_saved_player() {
        let track = saved.queue[saved.index].clone();
        let saved_actual_quality = saved.actual_quality.clone();
        let saved_requested_quality = saved.requested_quality.clone();
        let saved_mode = saved.mode;
        let saved_original_queue = saved.original_queue.clone();
        let saved_queue_source = saved.queue_source.clone();
        let resume_position = if saved.position.is_finite() {
            saved.position.max(0.0)
        } else {
            0.0
        };
        logger::log(
            "info",
            "restore",
            &format!(
                "id={} title={} index={} position={resume_position:.1}s quality={} requested={} mode={:?}",
                track.id,
                track.name,
                saved.index,
                if saved_actual_quality.is_empty() {
                    "-"
                } else {
                    saved_actual_quality.as_str()
                },
                if saved_requested_quality.is_empty() {
                    "-"
                } else {
                    saved_requested_quality.as_str()
                },
                saved_mode
            ),
        );
        if let Ok(mut quality) = current_quality_slot().lock() {
            quality.actual = saved_actual_quality.clone();
            quality.requested = saved_requested_quality.clone();
        }
        if let Ok(mut player) = player.lock() {
            player.queue = saved.queue;
            player.original_queue = if saved_original_queue.is_empty() {
                player.queue.clone()
            } else {
                saved_original_queue
            };
            player.index = saved.index;
            player.current = Some(track.clone());
            player.resume_position = resume_position;
            player.mode = saved_mode;
            player.queue_source = saved_queue_source;
        }
        ui.set_play_mode_label(saved_mode.label().into());
        let restored_quality = if !saved_actual_quality.is_empty() {
            saved_actual_quality
        } else if !saved_requested_quality.is_empty() {
            saved_requested_quality
        } else {
            track_quality_map()
                .lock()
                .ok()
                .and_then(|map| map.get(&track.id).cloned())
                .unwrap_or_else(|| snapshot.quality.clone())
        };
        let quality_text = quality_label(&restored_quality).to_string();
        let restored_artist_links = artist_link_pairs(&track)
            .into_iter()
            .map(|(id, name)| ArtistLinkItem {
                id: id.into(),
                name: name.into(),
            })
            .collect::<Vec<ArtistLinkItem>>();
        let restored_track_quality = track_quality_map()
            .lock()
            .ok()
            .and_then(|map| map.get(&track.id).cloned())
            .unwrap_or_default();
        let restored_liked = liked_ids()
            .lock()
            .map(|set| set.contains(&track.id))
            .unwrap_or(false);
        ui.set_current_id(track.id.clone().into());
        ui.set_current_liked(restored_liked);
        ui.set_current_title(track.name.clone().into());
        ui.set_current_artist(track.artist.clone().into());
        ui.set_current_album(track.album.clone().into());
        ui.set_current_artist_id(track.artist_id.clone().into());
        ui.set_current_album_id(track.album_id.clone().into());
        ui.set_current_artists(ModelRc::from(Rc::new(VecModel::from(
            restored_artist_links,
        ))));
        ui.set_current_quality(quality_text.into());
        ui.set_current_track_quality(restored_track_quality.into());
        ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
            &player
                .lock()
                .map(|player| player.queue.clone())
                .unwrap_or_default(),
        )))));
        ui.set_queue_index(saved.index as i32);
        ui.set_position_text(format_clock(resume_position).into());
        ui.set_duration_text(format_duration(track.duration_ms).into());
        ui.set_current_cover(color_for(&track.id));
        let saved_duration = track.duration_ms as f32 / 1000.0;
        ui.set_duration(saved_duration);
        ui.set_progress(resume_position);
        ui.set_playing(false);
        media::update_track(&track.name, &track.artist, &track.album, None);
        set_media_playing(false);
        let cover_endpoint = cover_url(&track.cover_url, 500);
        if !cover_endpoint.is_empty() {
            let cover_state = state.clone();
            let cover_ui = weak.clone();
            let media_title = track.name.clone();
            let media_artist = track.artist.clone();
            let media_album = track.album.clone();
            let restored_id = track.id.clone();
            let prefs = prefs.clone();
            let restore_generation = generation.clone();
            let restore_request = generation.load(Ordering::Relaxed);
            runtime.spawn(async move {
                if let Some(path) = fetch_cover(&cover_state, cover_endpoint).await {
                    if restore_generation.load(Ordering::Relaxed) != restore_request {
                        return;
                    }
                    if let Ok(mut slot) = current_art().lock() {
                        *slot = Some((restored_id.clone(), path.clone()));
                    }
                    media::update_track(&media_title, &media_artist, &media_album, Some(&path));
                    let prefs_snapshot =
                        prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
                    let image_path = path.clone();
                    let image = tokio::task::spawn_blocking(move || cover_buffer(&image_path))
                        .await
                        .ok()
                        .flatten();
                    let backdrop = if !prefs_snapshot.low_power && prefs_snapshot.cover_accent {
                        let backdrop_path = path;
                        tokio::task::spawn_blocking(move || blurred_backdrop_buffer(&backdrop_path))
                            .await
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                    update_ui(&cover_ui, move |ui| {
                        if ui.get_current_id().as_str() != restored_id.as_str() {
                            return;
                        }
                        apply_current_art(ui, &restored_id, image, backdrop);
                    });
                }
            });
        }
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let qr_generation = qr_generation.clone();
        ui.on_refresh_qr(move || {
            let runtime = runtime.clone();
            let task_runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let qr_generation = qr_generation.clone();
            // Clicking "登录" while the network layer already has a valid
            // session must not hit the QR endpoint (which can answer -462 and
            // leave the user stuck on the login screen).
            if let Some(account) = auth::logged_in_account(&state) {
                qr_generation.fetch_add(1, Ordering::Relaxed);
                update_ui(&weak, move |ui| {
                    ui.set_logged_in(true);
                    ui.set_login_open(false);
                    clear_library_liked(ui);
                    let initial = initial_for(&account.nickname);
                    ui.set_account_name(account.nickname.into());
                    ui.set_account_id(account.user_id.into());
                    ui.set_account_initial(initial.into());
                    ui.set_status_text("当前已是登录状态".into());
                });
                load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                load_library(&task_runtime, state.clone(), weak.clone(), catalog);
                return;
            }
            let request = qr_generation.fetch_add(1, Ordering::Relaxed) + 1;
            runtime.spawn(async move {
                match auth::qr_login_start(&state).await {
                    Ok(start) => {
                        let qr_url = start.qr_url.clone();
                        let qr_generation_ui = qr_generation.clone();
                        update_ui(&weak, move |ui| {
                            if qr_generation_ui.load(Ordering::Relaxed) != request {
                                return;
                            }
                            ui.set_status_text("打开网易云 App 扫码".into());
                            if let Some(image) = qr_image(&qr_url) {
                                ui.set_qr_image(image);
                            }
                        });
                        let key = start.unikey;
                        let deadline = Instant::now() + Duration::from_secs(180);
                        let mut attempt = 0u32;
                        loop {
                            if qr_generation.load(Ordering::Relaxed) != request {
                                break;
                            }
                            let now = Instant::now();
                            if now >= deadline {
                                if qr_generation.load(Ordering::Relaxed) == request {
                                    let qr_generation_ui = qr_generation.clone();
                                    update_ui(&weak, move |ui| {
                                        if qr_generation_ui.load(Ordering::Relaxed) == request {
                                            ui.set_status_text("二维码已过期，请刷新".into());
                                        }
                                    });
                                }
                                break;
                            }
                            let remaining = (deadline - now).as_secs() + 1;
                            let qr_generation_ui = qr_generation.clone();
                            update_ui(&weak, move |ui| {
                                if qr_generation_ui.load(Ordering::Relaxed) == request {
                                    ui.set_status_text(qr_countdown_text(remaining).into());
                                }
                            });
                            tokio::time::sleep(Duration::from_millis(1800)).await;
                            if qr_generation.load(Ordering::Relaxed) != request {
                                break;
                            }
                            match auth::qr_login_poll(&state, key.clone()).await {
                                Ok(poll) => {
                                    attempt = 0;
                                    let generation_matches =
                                        qr_generation.load(Ordering::Relaxed) == request;
                                    let decision = qr_poll_decision(
                                        poll.account.is_some(),
                                        generation_matches,
                                        poll.code,
                                    );
                                    match decision {
                                        QrPollDecision::ApplyLogin => {
                                            // The backend already committed the login;
                                            // cancel any competing QR loop and apply it.
                                            qr_generation.fetch_add(1, Ordering::Relaxed);
                                            let Some(account) = poll.account.clone() else {
                                                break;
                                            };
                                            let needs_profile = account.user_id.is_empty();
                                            update_ui(&weak, move |ui| {
                                                ui.set_logged_in(true);
                                                ui.set_login_open(false);
                                                clear_library_liked(ui);
                                                let initial = initial_for(&account.nickname);
                                                ui.set_account_name(account.nickname.into());
                                                ui.set_account_id(account.user_id.into());
                                                ui.set_account_initial(initial.into());
                                                ui.set_cookie_text("".into());
                                                ui.set_status_text(
                                                    "登录成功，正在同步音乐库…".into(),
                                                );
                                            });
                                            load_home(
                                                &task_runtime,
                                                state.clone(),
                                                weak.clone(),
                                                catalog.clone(),
                                            );
                                            load_library(
                                                &task_runtime,
                                                state.clone(),
                                                weak.clone(),
                                                catalog.clone(),
                                            );
                                            if needs_profile {
                                                let recovery_state = state.clone();
                                                let recovery_weak = weak.clone();
                                                let recovery_catalog = catalog.clone();
                                                let recovery_runtime = task_runtime.clone();
                                                task_runtime.spawn(async move {
                                                    for delay in [2u64, 5, 15] {
                                                        tokio::time::sleep(Duration::from_secs(
                                                            delay,
                                                        ))
                                                        .await;
                                                        let Some(account) =
                                                            auth::recover_account(&recovery_state)
                                                                .await
                                                        else {
                                                            continue;
                                                        };
                                                        update_ui(&recovery_weak, move |ui| {
                                                            ui.set_logged_in(true);
                                                            clear_library_liked(ui);
                                                            let initial =
                                                                initial_for(&account.nickname);
                                                            ui.set_account_name(
                                                                account.nickname.into(),
                                                            );
                                                            ui.set_account_id(
                                                                account.user_id.into(),
                                                            );
                                                            ui.set_account_initial(initial.into());
                                                        });
                                                        load_home(
                                                            &recovery_runtime,
                                                            recovery_state.clone(),
                                                            recovery_weak.clone(),
                                                            recovery_catalog.clone(),
                                                        );
                                                        load_library(
                                                            &recovery_runtime,
                                                            recovery_state.clone(),
                                                            recovery_weak.clone(),
                                                            recovery_catalog.clone(),
                                                        );
                                                        break;
                                                    }
                                                });
                                            }
                                            break;
                                        }
                                        QrPollDecision::Ignore => break,
                                        QrPollDecision::UpdateContinue
                                        | QrPollDecision::UpdateStop => {
                                            let message = poll.message.clone();
                                            let qr_generation_ui = qr_generation.clone();
                                            update_ui(&weak, move |ui| {
                                                if qr_generation_ui.load(Ordering::Relaxed)
                                                    == request
                                                {
                                                    ui.set_status_text(message.into());
                                                }
                                            });
                                            if decision == QrPollDecision::UpdateStop {
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(error) => {
                                    if qr_generation.load(Ordering::Relaxed) != request {
                                        break;
                                    }
                                    attempt = attempt.saturating_add(1);
                                    let delay = qr_retry_delay(attempt);
                                    let qr_generation_ui = qr_generation.clone();
                                    update_ui(&weak, move |ui| {
                                        if qr_generation_ui.load(Ordering::Relaxed) == request {
                                            ui.set_status_text(
                                                format!(
                                                    "网络波动，正在重试（{}）：{error}",
                                                    attempt
                                                )
                                                .into(),
                                            );
                                        }
                                    });
                                    tokio::time::sleep(delay).await;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        // -462 can mean "already logged in" as well as a
                        // risk-control challenge. If the live session is
                        // valid, close the dialog and refresh instead of
                        // leaving the user on an unusable login screen.
                        if let Some(account) = auth::logged_in_account(&state) {
                            qr_generation.fetch_add(1, Ordering::Relaxed);
                            update_ui(&weak, move |ui| {
                                ui.set_logged_in(true);
                                ui.set_login_open(false);
                                clear_library_liked(ui);
                                let initial = initial_for(&account.nickname);
                                ui.set_account_name(account.nickname.into());
                                ui.set_account_id(account.user_id.into());
                                ui.set_account_initial(initial.into());
                                ui.set_status_text("当前已是登录状态".into());
                            });
                            load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                            load_library(&task_runtime, state.clone(), weak.clone(), catalog);
                        } else if qr_generation.load(Ordering::Relaxed) == request {
                            let qr_generation_ui = qr_generation.clone();
                            update_ui(&weak, move |ui| {
                                if qr_generation_ui.load(Ordering::Relaxed) == request {
                                    ui.set_status_text(error.into());
                                }
                            });
                        }
                    }
                }
            });
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let qr_generation = qr_generation.clone();
        ui.on_import_cookie(move |cookie| {
            let runtime = runtime.clone();
            let task_runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let qr_generation = qr_generation.clone();
            qr_generation.fetch_add(1, Ordering::Relaxed);
            runtime.spawn(async move {
                match auth::import_cookie(&state, cookie.to_string()).await {
                    Ok(account) => {
                        update_ui(&weak, move |ui| {
                            ui.set_logged_in(true);
                            ui.set_login_open(false);
                            clear_library_liked(ui);
                            let initial = initial_for(&account.nickname);
                            ui.set_account_name(account.nickname.into());
                            ui.set_account_id(account.user_id.into());
                            ui.set_account_initial(initial.into());
                            ui.set_cookie_text("".into());
                            ui.set_status_text("Cookie 导入成功".into());
                        });
                        load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                        load_library(&task_runtime, state.clone(), weak.clone(), catalog);
                    }
                    Err(error) => update_ui(&weak, move |ui| ui.set_status_text(error.into())),
                }
            });
        });
    }

    {
        let weak = weak.clone();
        let qr_generation = qr_generation.clone();
        ui.on_close_login(move || {
            // Stop the in-flight QR poll loop; otherwise it keeps running
            // behind the closed dialog and can log the user in unexpectedly.
            qr_generation.fetch_add(1, Ordering::Relaxed);
            if let Some(ui) = weak.upgrade() {
                ui.set_login_open(false);
                ui.set_cookie_text("".into());
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let audio = audio.clone();
        let player = player.clone();
        let generation = generation.clone();
        let search_generation = search_generation.clone();
        let detail_generation = detail_generation.clone();
        let detail_history = detail_history.clone();
        let detail_back_target = detail_back_target.clone();
        let search_origin = search_origin.clone();
        let player_anim = player_anim.clone();
        ui.on_logout(move || {
            let runtime = runtime.clone();
            let task_runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let audio = audio.clone();
            let player = player.clone();
            let generation = generation.clone();
            let search_generation = search_generation.clone();
            let detail_generation = detail_generation.clone();
            let detail_history = detail_history.clone();
            let detail_back_target = detail_back_target.clone();
            let search_origin = search_origin.clone();
            let player_anim = player_anim.clone();
            runtime.spawn(async move {
                player_anim.fetch_add(1, Ordering::Relaxed);
                let logout_result = auth::logout(&state).await;
                home_cache::clear();
                library_cache::clear();
                clear_detail_cache();
                let request = generation.fetch_add(1, Ordering::Relaxed) + 1;
                search_generation.fetch_add(1, Ordering::Relaxed);
                detail_generation.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut target) = detail_back_target.lock() {
                    *target = None;
                }
                let _ = audio.tx.send(AudioCmd::Stop { token: request });
                {
                    // Keep logout's queue clear + file removal ordered with the
                    // 5s saver. No await while holding this guard.
                    let _save_guard = PLAYBACK_SAVE_LOCK
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Ok(mut player) = player.lock() {
                        player.queue.clear();
                        player.original_queue.clear();
                        player.index = 0;
                        player.current = None;
                        player.resume_position = 0.0;
                    }
                    let _ = fs::remove_file(paths::data_dir().join("last-playback.json"));
                }
                if let Ok(mut slot) = current_art().lock() {
                    *slot = None;
                }
                if let Ok(mut catalog) = catalog.lock() {
                    catalog.detail.clear();
                    catalog.search_songs.clear();
                    catalog.search_playlists.clear();
                    catalog.search_lyric_tracks.clear();
                    catalog.library_playlists.clear();
                    catalog.library_recent.clear();
                    catalog.recent.clear();
                    catalog.daily.clear();
                    catalog.new_songs.clear();
                    catalog.playlists.clear();
                }
                if let Ok(mut list) = local_recent().lock() {
                    list.clear();
                }
                let _ = fs::remove_file(paths::data_dir().join("recent-played.json"));
                let history_clear = detail_history.clone();
                if let Ok(mut history) = history_clear.lock() {
                    history.clear();
                }
                if let Ok(mut stack) = search_origin.lock() {
                    clear_search_origin(&mut stack);
                }
                set_media_playing(false);
                media::clear();
                update_ui(&weak, move |ui| {
                    ui.set_logged_in(false);
                    ui.set_login_open(true);
                    ui.set_account_name("".into());
                    ui.set_account_id("".into());
                    ui.set_account_initial("D".into());
                    if let Ok(mut set) = liked_ids().lock() {
                        set.clear();
                    }
                    ui.set_current_liked(false);
                    ui.set_current_id("".into());
                    ui.set_current_title("".into());
                    ui.set_current_artist("".into());
                    ui.set_current_album("".into());
                    ui.set_current_quality("".into());
                    ui.set_current_artists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        ArtistLinkItem,
                    >::new(
                    )))));
                    reset_current_art(ui);
                    ui.set_lyrics(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<LyricItem>::new(),
                    ))));
                    ui.set_lyric_index(-1);
                    ui.set_playing(false);
                    ui.set_loading(false);
                    ui.set_progress(0.0);
                    ui.set_duration(0.0);
                    ui.set_position_text("00:00".into());
                    ui.set_duration_text("00:00".into());
                    ui.set_queue_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_queue_index(0);
                    ui.set_queue_open(false);
                    ui.set_player_open(false);
                    ui.set_player_visible(false);
                    ui.set_cover_flying(false);
                    ui.set_workspace_hidden(false);
                    ui.set_controls_ready(true);
                    ui.set_detail_kind("".into());
                    ui.set_detail_id("".into());
                    ui.set_detail_title("".into());
                    ui.set_detail_meta("".into());
                    ui.set_detail_description("".into());
                    ui.set_detail_first_id("".into());
                    ui.set_detail_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_detail_albums(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<PlaylistItem>::new(),
                    ))));
                    ui.set_library_playlists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        PlaylistItem,
                    >::new(
                    )))));
                    ui.set_library_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_library_playlists_expanded(false);
                    ui.set_library_common_count(8);
                    ui.set_library_playlists_total(0);
                    clear_library_liked(ui);
                    ui.set_library_search_text("".into());
                    ui.set_library_search_empty(false);
                    ui.set_search_text("".into());
                    ui.set_search_query("".into());
                    ui.set_search_lyric_query("".into());
                    ui.set_search_loading(false);
                    ui.set_search_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_search_playlists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        PlaylistItem,
                    >::new(
                    )))));
                    ui.set_search_artists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        PlaylistItem,
                    >::new(
                    )))));
                    ui.set_search_albums(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<PlaylistItem>::new(),
                    ))));
                    ui.set_search_lyrics(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        LyricResultItem,
                    >::new(
                    )))));
                    ui.set_recent_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_recommend_all(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<PlaylistItem>::new(),
                    ))));
                    ui.set_daily_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_new_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_playlists(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<PlaylistItem>::new(),
                    ))));
                    ui.set_daily_feature(PlaylistItem {
                        id: "daily".into(),
                        title: "每日推荐".into(),
                        meta: "登录后同步每日推荐".into(),
                        cover: Image::default(),
                        tint: Color::from_rgb_u8(201, 32, 39),
                        pinned: false,
                    });
                    ui.set_feature_playlist(PlaylistItem {
                        id: "".into(),
                        title: "发现音乐".into(),
                        meta: "登录后获取推荐歌单".into(),
                        cover: Image::default(),
                        tint: Color::from_rgb_u8(60, 40, 80),
                        pinned: false,
                    });
                    ui.set_search_has_origin(false);
                    switch_page(ui, "home");
                    ui.set_status_text(
                        if logout_result.is_ok() {
                            "已退出登录"
                        } else {
                            "已退出登录（本地凭证清理失败）"
                        }
                        .into(),
                    );
                    ui.invoke_refresh_qr();
                });
                // Rebuild the home page from public data; no previous-account
                // personal playlists/history remain in the UI.
                load_home(&task_runtime, state, weak, catalog);
            });
        });
    }

    {
        let weak = weak.clone();
        let runtime = runtime.clone();
        let state = state.clone();
        let catalog = catalog.clone();
        let detail_history = detail_history.clone();
        let detail_back_target = detail_back_target.clone();
        let search_origin = search_origin.clone();
        let search_generation = search_generation.clone();
        let detail_generation = detail_generation.clone();
        ui.on_nav(move |page| {
            let page = page.to_string();
            // Navigating away cancels any in-flight search/detail response so
            // it cannot force the old page back.
            search_generation.fetch_add(1, Ordering::Relaxed);
            detail_generation.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut target) = detail_back_target.lock() {
                *target = None;
            }
            let logged_in = weak.upgrade().map(|ui| ui.get_logged_in()).unwrap_or(false);
            if let Some(ui) = weak.upgrade() {
                let current_page = ui.get_page().to_string();
                // Keep the detail back stack while search is temporarily
                // opened above a detail page so returning to that detail can
                // still walk back through the earlier levels.
                if !(page == "search" && current_page == "detail") {
                    if let Some(mut history) = detail_history.lock().ok() {
                        history.clear();
                    }
                }
                if page == "search" && current_page != "search" {
                    let on_detail = current_page == "detail";
                    let detail_kind = if on_detail {
                        ui.get_detail_kind().to_string()
                    } else {
                        String::new()
                    };
                    let detail_id = if on_detail {
                        ui.get_detail_id().to_string()
                    } else {
                        String::new()
                    };
                    let detail_origin = if on_detail {
                        ui.get_detail_origin().to_string()
                    } else {
                        String::new()
                    };
                    let detail_scroll = if on_detail {
                        ui.get_detail_scroll_y()
                    } else {
                        0.0
                    };
                    let origin = search_origin_from_page(
                        &current_page,
                        &detail_kind,
                        &detail_id,
                        &detail_origin,
                        detail_scroll,
                    );
                    let has_origin = if let Ok(mut stack) = search_origin.lock() {
                        push_search_origin(&mut stack, origin);
                        !stack.is_empty()
                    } else {
                        false
                    };
                    ui.set_search_has_origin(has_origin);
                } else if page != "search" {
                    if let Ok(mut stack) = search_origin.lock() {
                        clear_search_origin(&mut stack);
                    }
                    ui.set_search_has_origin(false);
                } else {
                    let has_origin = search_origin
                        .lock()
                        .map(|stack| !stack.is_empty())
                        .unwrap_or(false);
                    ui.set_search_has_origin(has_origin);
                }
                // The full player sits above the page area, so a nav action
                // from the titlebar (search/settings/explore/home) would
                // otherwise switch the page underneath it and leave the user
                // staring at the still-open player. Run the normal close
                // animation so the destination is immediately visible.
                if ui.get_player_visible() {
                    ui.invoke_close_player();
                }
                // A nav cancels the in-flight search (generation bump above);
                // clear its loading state so the page cannot stay on "正在搜索…".
                if ui.get_search_loading() {
                    ui.set_search_loading(false);
                }
                switch_page(&ui, &page);
            }
            if page == "library" {
                if let Some(ui) = weak.upgrade() {
                    ui.set_library_search_text("".into());
                    ui.set_library_search_empty(false);
                }
                if logged_in {
                    load_library(&runtime, state.clone(), weak.clone(), catalog.clone());
                }
            }
            if page == "home" {
                load_home(&runtime, state.clone(), weak.clone(), catalog.clone());
            }
            if page == "settings" {
                if let Some(ui) = weak.upgrade() {
                    ui.set_cover_cache_limit_mb(cover_cache::limit_mb() as i32);
                    ui.set_cover_cache_status(cover_cache::status_text().into());
                }
            }
        });
    }

    {
        let weak = weak.clone();
        ui.on_open_search(move || {
            if let Some(ui) = weak.upgrade() {
                match search_entry_action(ui.get_page().as_str(), ui.get_player_visible()) {
                    SearchEntryAction::Open => ui.invoke_nav("search".into()),
                    SearchEntryAction::ClosePlayer => ui.invoke_close_player(),
                    SearchEntryAction::FocusOnly => {}
                }
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let search_generation = search_generation.clone();
        let detail_generation = detail_generation.clone();
        let detail_back_target = detail_back_target.clone();
        ui.on_search(move |keyword, kind| {
            let runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let search_generation = search_generation.clone();
            let detail_generation = detail_generation.clone();
            let detail_back_target = detail_back_target.clone();
            detail_generation.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut target) = detail_back_target.lock() {
                *target = None;
            }
            let request = search_generation.fetch_add(1, Ordering::Relaxed) + 1;
            let keyword = keyword.to_string();
            let kind = kind.to_string();
            let lyric_search = kind == "lyric";
            if keyword.trim().is_empty() {
                update_ui(&weak, move |ui| {
                    switch_page(ui, "search");
                    ui.set_search_query("".into());
                    ui.set_search_lyric_query("".into());
                    ui.set_search_loading(false);
                    ui.set_search_tracks(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<TrackItem>::new(),
                    ))));
                    ui.set_search_playlists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        PlaylistItem,
                    >::new(
                    )))));
                    ui.set_search_artists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        PlaylistItem,
                    >::new(
                    )))));
                    ui.set_search_albums(ModelRc::from(Rc::new(VecModel::from(
                        Vec::<PlaylistItem>::new(),
                    ))));
                    ui.set_search_lyrics(ModelRc::from(Rc::new(VecModel::from(Vec::<
                        LyricResultItem,
                    >::new(
                    )))));
                    ui.set_status_text("".into());
                });
                return;
            }
            // Keep the previous result models untouched while loading: a nav
            // can cancel this request, and stale results are less confusing
            // than a cleared page. Query markers are set when a result lands.
            let request_keyword = keyword.clone();
            runtime.spawn(async move {
                update_ui(&weak, move |ui| {
                    switch_page(ui, "search");
                    ui.set_search_loading(true);
                    ui.set_status_text("正在搜索…".into());
                });
                // Lyric search is a separate endpoint; do not pay for the four
                // generic keyword requests when the user selected "歌词".
                if lyric_search {
                    let result = netease::search_kind(&state, "lyric".to_string(), keyword).await;
                    if search_generation.load(Ordering::Relaxed) != request {
                        return;
                    }
                    match result {
                        Ok(data) => {
                            let tracks = data
                                .lyrics
                                .iter()
                                .map(|item| item.track.clone())
                                .collect::<Vec<_>>();
                            if let Ok(mut catalog) = catalog.lock() {
                                catalog.search_lyric_tracks = tracks;
                            }
                            let lyric_covers = data.lyrics.clone();
                            update_ui(&weak, move |ui| {
                                ui.set_search_lyric_query(request_keyword.into());
                                ui.set_search_lyrics(ModelRc::from(Rc::new(VecModel::from(
                                    lyric_result_items_for_ui(&data.lyrics),
                                ))));
                                ui.set_search_loading(false);
                                ui.set_status_text("".into());
                            });
                            tokio::spawn(load_lyric_covers(
                                state.clone(),
                                weak.clone(),
                                lyric_covers,
                                18,
                            ));
                        }
                        Err(error) => update_ui(&weak, move |ui| {
                            ui.set_search_lyric_query(request_keyword.into());
                            ui.set_search_loading(false);
                            ui.set_search_lyrics(ModelRc::from(Rc::new(VecModel::from(Vec::<
                                LyricResultItem,
                            >::new(
                            )))));
                            ui.set_status_text(error.into());
                        }),
                    }
                    return;
                }
                match netease::search_music(&state, keyword).await {
                    Ok(data) => {
                        if search_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        if let Ok(mut catalog) = catalog.lock() {
                            catalog.search_songs = data.songs.clone();
                            catalog.search_playlists = data.playlists.clone();
                        }
                        let cover_items = data.playlists.clone();
                        let artist_covers = data
                            .artists
                            .iter()
                            .map(|artist| (artist.id.clone(), artist.avatar_url.clone()))
                            .collect::<Vec<_>>();
                        let album_covers = data
                            .albums
                            .iter()
                            .map(|album| (album.id.clone(), album.cover_url.clone()))
                            .collect::<Vec<_>>();
                        let song_covers = data.songs.clone();
                        let search_error = data.error.clone();
                        update_ui(&weak, move |ui| {
                            ui.set_search_query(request_keyword.into());
                            ui.set_search_tracks(ModelRc::from(Rc::new(VecModel::from(
                                track_items_for_ui(&data.songs),
                            ))));
                            ui.set_search_playlists(ModelRc::from(Rc::new(VecModel::from(
                                playlist_items_for_ui(&data.playlists),
                            ))));
                            ui.set_search_artists(ModelRc::from(Rc::new(VecModel::from(
                                artist_items_for_ui(&data.artists),
                            ))));
                            ui.set_search_albums(ModelRc::from(Rc::new(VecModel::from(
                                album_items_for_ui(&data.albums),
                            ))));
                            ui.set_search_loading(false);
                            if let Some(error) = search_error {
                                ui.set_status_text(error.into());
                            } else {
                                ui.set_status_text("".into());
                            }
                        });
                        let guard = CoverGuard::Epoch(state.session_epoch());
                        tokio::spawn(load_track_covers(
                            state.clone(),
                            weak.clone(),
                            TrackTarget::Search,
                            song_covers,
                            40,
                            guard,
                        ));
                        tokio::spawn(load_playlist_covers(
                            state.clone(),
                            weak.clone(),
                            PlaylistTarget::Search,
                            cover_items,
                            24,
                            guard,
                        ));
                        tokio::spawn(load_cover_refs(
                            state.clone(),
                            weak.clone(),
                            PlaylistTarget::SearchArtists,
                            artist_covers,
                            120,
                            18,
                        ));
                        tokio::spawn(load_cover_refs(
                            state.clone(),
                            weak.clone(),
                            PlaylistTarget::SearchAlbums,
                            album_covers,
                            120,
                            24,
                        ));
                    }
                    Err(error) => {
                        if search_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        update_ui(&weak, move |ui| {
                            ui.set_search_query(request_keyword.into());
                            ui.set_search_loading(false);
                            ui.set_search_tracks(ModelRc::from(Rc::new(VecModel::from(Vec::<
                                TrackItem,
                            >::new(
                            )))));
                            ui.set_search_playlists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                                PlaylistItem,
                            >::new(
                            )))));
                            ui.set_search_artists(ModelRc::from(Rc::new(VecModel::from(Vec::<
                                PlaylistItem,
                            >::new(
                            )))));
                            ui.set_search_albums(ModelRc::from(Rc::new(VecModel::from(Vec::<
                                PlaylistItem,
                            >::new(
                            )))));
                            ui.set_status_text(error.into());
                        });
                    }
                }
            });
        });
    }

    {
        let weak = weak.clone();
        let catalog = catalog.clone();
        ui.on_toggle_playlist_pin(move |id| {
            let id = id.to_string();
            let mut pinned_now = false;
            if let Ok(mut state) = playlist_state().lock() {
                if let Some(position) = state.pinned.iter().position(|item| item == &id) {
                    state.pinned.remove(position);
                } else {
                    state.pinned.push(id.clone());
                    pinned_now = true;
                }
                save_playlist_state(&state);
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let (playlists, recent) = catalog
                .lock()
                .map(|catalog| {
                    (
                        catalog.library_playlists.clone(),
                        catalog.library_recent.clone(),
                    )
                })
                .unwrap_or_default();
            let ordered = ordered_library_playlists(&playlists);
            if let Ok(mut catalog) = catalog.lock() {
                catalog.library_playlists = ordered.clone();
            }
            let covers = CoverImages::new();
            render_library_models(&ui, &ordered, &recent, None, &covers, false);
            set_status_temp(
                &ui,
                if pinned_now {
                    "已置顶歌单".to_string()
                } else {
                    "已取消置顶".to_string()
                },
                Duration::from_millis(2000),
            );
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        ui.on_library_search(move |query| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let query = query.to_string();
            if ui.get_library_search_text().as_str() != query.as_str() {
                ui.set_library_search_text(query.clone().into());
            }
            let (playlists, tracks) = catalog
                .lock()
                .map(|catalog| {
                    (
                        catalog.library_playlists.clone(),
                        catalog.library_recent.clone(),
                    )
                })
                .unwrap_or_default();
            let covers = CoverImages::new();
            render_library_models(&ui, &playlists, &tracks, None, &covers, false);
            let guard = CoverGuard::Library {
                epoch: state.session_epoch(),
                generation: LIBRARY_GENERATION.load(Ordering::Relaxed),
            };
            if query.trim().is_empty() {
                let ordered = ordered_library_playlists(&playlists);
                runtime.spawn(load_playlist_covers(
                    state.clone(),
                    weak.clone(),
                    PlaylistTarget::Library,
                    ordered,
                    200,
                    guard,
                ));
                runtime.spawn(load_track_covers(
                    state.clone(),
                    weak.clone(),
                    TrackTarget::LibraryRecent,
                    tracks,
                    80,
                    guard,
                ));
                return;
            }
            let filtered_playlists = filter_library_playlists(&playlists, &query);
            let filtered_tracks = filter_library_tracks(&tracks, &query);
            runtime.spawn(load_playlist_covers(
                state.clone(),
                weak.clone(),
                PlaylistTarget::Library,
                filtered_playlists,
                200,
                guard,
            ));
            runtime.spawn(load_track_covers(
                state.clone(),
                weak.clone(),
                TrackTarget::LibraryRecent,
                filtered_tracks,
                80,
                guard,
            ));
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        ui.on_toggle_library_playlists(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let expanded = !ui.get_library_playlists_expanded();
            ui.set_library_playlists_expanded(expanded);
            let (playlists, recent) = catalog
                .lock()
                .map(|catalog| {
                    (
                        catalog.library_playlists.clone(),
                        catalog.library_recent.clone(),
                    )
                })
                .unwrap_or_default();
            let ordered = ordered_library_playlists(&playlists);
            let covers = CoverImages::new();
            render_library_models(&ui, &ordered, &recent, None, &covers, false);
            if expanded {
                let guard = CoverGuard::Library {
                    epoch: state.session_epoch(),
                    generation: LIBRARY_GENERATION.load(Ordering::Relaxed),
                };
                runtime.spawn(load_playlist_covers(
                    state.clone(),
                    weak.clone(),
                    PlaylistTarget::Library,
                    ordered,
                    200,
                    guard,
                ));
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let prefs = prefs.clone();
        let detail_history = detail_history.clone();
        let detail_generation = detail_generation.clone();
        let detail_back_target = detail_back_target.clone();
        let last_detail_target = last_detail_target.clone();
        ui.on_open_playlist(move |id| {
            let runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let prefs = prefs.clone();
            let detail_history = detail_history.clone();
            let detail_generation = detail_generation.clone();
            let detail_back_target = detail_back_target.clone();
            let last_detail_target = last_detail_target.clone();
            let id = id.to_string();
            if let Ok(mut usage) = playlist_state().lock() {
                *usage.usage.entry(id.clone()).or_insert(0) += 1;
                save_playlist_state(&usage);
            }
            let target_kind = "playlist".to_string();
            let initial_page = weak
                .upgrade()
                .map(|ui| ui.get_page().to_string())
                .unwrap_or_default();
            let current = weak.upgrade().and_then(|ui| capture_detail_entry(&ui));
            let current = detail_entry_for_history(current, &target_kind, &id);
            let back = weak.upgrade().and_then(|ui| {
                let back = take_back_target(&detail_back_target, &target_kind, &id);
                if let Some(back) = &back {
                    ui.set_detail_origin(back.origin.clone().into());
                }
                back
            });
            let origin = weak
                .upgrade()
                .map(|ui| {
                    if let Some(back) = &back {
                        back.origin.clone()
                    } else if let Some(current) = &current {
                        current.origin.clone()
                    } else {
                        let page = ui.get_page().to_string();
                        if page == "detail" {
                            let existing = ui.get_detail_origin().to_string();
                            if existing.is_empty() {
                                "home".to_string()
                            } else {
                                existing
                            }
                        } else {
                            page
                        }
                    }
                })
                .unwrap_or_else(|| "home".to_string());
            if back.is_none()
                && weak
                    .upgrade()
                    .is_some_and(|ui| ui.get_page().as_str() != "detail")
            {
                if let Ok(mut history) = detail_history.lock() {
                    history.clear();
                }
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_detail_origin(origin.clone().into());
            }
            if let Ok(mut target) = last_detail_target.lock() {
                *target = Some((target_kind.clone(), id.clone()));
            }
            let cached = cached_detail(&target_kind, &id);
            let committed = cached.is_some();
            if let (Some(ui), Some(entry)) = (weak.upgrade(), cached.as_ref()) {
                sync_catalog_detail(&catalog, &entry.tracks);
                apply_detail_header(
                    &ui,
                    entry,
                    back.as_ref().map(|entry| entry.scroll).unwrap_or(0.0),
                );
                ui.set_detail_origin(origin.clone().into());
                commit_detail_navigation(&detail_history, current.clone(), back.as_ref());
            }
            let request_kind = target_kind.clone();
            let request_id = id.clone();
            let request = detail_generation.fetch_add(1, Ordering::Relaxed) + 1;
            runtime.spawn(async move {
                match netease::playlist_detail(&state, id.clone()).await {
                    Ok(playlist) => {
                        if detail_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        let catalog_for_ui = catalog.clone();
                        let track_covers = playlist.tracks.clone();
                        let title = playlist.name.clone();
                        let meta = format!("{} · {} 首", playlist.creator, playlist.track_count);
                        let description = short_description(&playlist.description);
                        let cover_endpoint = cover_url(&playlist.cover_url, 500);
                        let first_id = playlist
                            .tracks
                            .first()
                            .map(|track| track.id.clone())
                            .unwrap_or_default();
                        let entry = DetailHeaderEntry {
                            kind: target_kind.clone(),
                            id: playlist.id.clone(),
                            title,
                            meta,
                            description,
                            first_id,
                            cover_url: playlist.cover_url.clone(),
                            subscribed: playlist.subscribed,
                            tracks: playlist.tracks.clone(),
                            albums: Vec::new(),
                        };
                        cache_detail(&entry);
                        let restore_scroll = back.as_ref().map(|entry| entry.scroll).unwrap_or(0.0);
                        let origin_for_ui = origin.clone();
                        let generation_for_ui = detail_generation.clone();
                        let kind_for_ui = request_kind.clone();
                        let id_for_ui = request_id.clone();
                        let initial_page_for_ui = initial_page.clone();
                        update_ui(&weak, move |ui| {
                            if !detail_response_allowed(
                                generation_for_ui.load(Ordering::Relaxed),
                                request,
                                ui.get_page().as_str(),
                                ui.get_detail_kind().as_str(),
                                ui.get_detail_id().as_str(),
                                &kind_for_ui,
                                &id_for_ui,
                                current.as_ref(),
                                &initial_page_for_ui,
                            ) {
                                return;
                            }
                            sync_catalog_detail(&catalog_for_ui, &entry.tracks);
                            if !committed {
                                commit_detail_navigation(
                                    &detail_history,
                                    current.clone(),
                                    back.as_ref(),
                                );
                            }
                            apply_detail_header(ui, &entry, restore_scroll);
                            ui.set_detail_origin(origin_for_ui.into());
                        });
                        tokio::spawn(load_track_covers(
                            state.clone(),
                            weak.clone(),
                            TrackTarget::Detail,
                            track_covers,
                            200,
                            CoverGuard::Epoch(state.session_epoch()),
                        ));
                        if !cover_endpoint.is_empty() {
                            let cover_state = state.clone();
                            let cover_ui = weak.clone();
                            let cover_id = playlist.id.clone();
                            let cover_generation = detail_generation.clone();
                            tokio::spawn(async move {
                                if let Some(path) = tokio::time::timeout(
                                    Duration::from_secs(8),
                                    fetch_cover(&cover_state, cover_endpoint),
                                )
                                .await
                                .ok()
                                .flatten()
                                {
                                    if cover_generation.load(Ordering::Relaxed) != request {
                                        return;
                                    }
                                    let prefs_snapshot =
                                        prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
                                    let backdrop = if !prefs_snapshot.low_power
                                        && prefs_snapshot.cover_accent
                                    {
                                        let backdrop_path = path;
                                        tokio::task::spawn_blocking(move || {
                                            blurred_backdrop_buffer(&backdrop_path)
                                        })
                                        .await
                                        .ok()
                                        .flatten()
                                    } else {
                                        None
                                    };
                                    let Some(backdrop) = backdrop else {
                                        return;
                                    };
                                    update_ui(&cover_ui, move |ui| {
                                        if ui.get_detail_kind().as_str() != "playlist"
                                            || ui.get_detail_id().as_str() != cover_id.as_str()
                                        {
                                            return;
                                        }
                                        ui.set_detail_backdrop(Image::from_rgba8(backdrop));
                                    });
                                }
                            });
                        }
                    }
                    Err(error) => {
                        if detail_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        let generation_for_ui = detail_generation.clone();
                        let kind_for_ui = request_kind.clone();
                        let id_for_ui = request_id.clone();
                        let current_for_ui = current.clone();
                        let initial_page_for_ui = initial_page.clone();
                        update_ui(&weak, move |ui| {
                            if !detail_response_allowed(
                                generation_for_ui.load(Ordering::Relaxed),
                                request,
                                ui.get_page().as_str(),
                                ui.get_detail_kind().as_str(),
                                ui.get_detail_id().as_str(),
                                &kind_for_ui,
                                &id_for_ui,
                                current_for_ui.as_ref(),
                                &initial_page_for_ui,
                            ) {
                                return;
                            }
                            if ui.get_page().as_str() == "detail"
                                && ui.get_detail_kind().as_str() == kind_for_ui.as_str()
                                && ui.get_detail_id().as_str() == id_for_ui.as_str()
                            {
                                ui.set_detail_load_failed(true);
                            }
                            ui.set_status_text(error.into());
                        });
                    }
                }
            });
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let prefs = prefs.clone();
        let detail_history = detail_history.clone();
        let detail_generation = detail_generation.clone();
        let detail_back_target = detail_back_target.clone();
        let last_detail_target = last_detail_target.clone();
        ui.on_open_artist(move |id| {
            let runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let prefs = prefs.clone();
            let detail_history = detail_history.clone();
            let detail_generation = detail_generation.clone();
            let detail_back_target = detail_back_target.clone();
            let last_detail_target = last_detail_target.clone();
            let id = id.to_string();
            let target_kind = "artist".to_string();
            let initial_page = weak
                .upgrade()
                .map(|ui| ui.get_page().to_string())
                .unwrap_or_default();
            let current = weak.upgrade().and_then(|ui| capture_detail_entry(&ui));
            let current = detail_entry_for_history(current, &target_kind, &id);
            let back = weak.upgrade().and_then(|ui| {
                let back = take_back_target(&detail_back_target, &target_kind, &id);
                if let Some(back) = &back {
                    ui.set_detail_origin(back.origin.clone().into());
                }
                back
            });
            let origin = weak
                .upgrade()
                .map(|ui| {
                    if let Some(back) = &back {
                        back.origin.clone()
                    } else if let Some(current) = &current {
                        current.origin.clone()
                    } else {
                        let page = ui.get_page().to_string();
                        if page == "detail" {
                            let existing = ui.get_detail_origin().to_string();
                            if existing.is_empty() {
                                "home".to_string()
                            } else {
                                existing
                            }
                        } else {
                            page
                        }
                    }
                })
                .unwrap_or_else(|| "home".to_string());
            if back.is_none()
                && weak
                    .upgrade()
                    .is_some_and(|ui| ui.get_page().as_str() != "detail")
            {
                if let Ok(mut history) = detail_history.lock() {
                    history.clear();
                }
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_detail_origin(origin.clone().into());
            }
            if let Ok(mut target) = last_detail_target.lock() {
                *target = Some((target_kind.clone(), id.clone()));
            }
            let cached = cached_detail(&target_kind, &id);
            let committed = cached.is_some();
            if let (Some(ui), Some(entry)) = (weak.upgrade(), cached.as_ref()) {
                sync_catalog_detail(&catalog, &entry.tracks);
                apply_detail_header(
                    &ui,
                    entry,
                    back.as_ref().map(|entry| entry.scroll).unwrap_or(0.0),
                );
                ui.set_detail_origin(origin.clone().into());
                commit_detail_navigation(&detail_history, current.clone(), back.as_ref());
            }
            let request_kind = target_kind.clone();
            let request_id = id.clone();
            let request = detail_generation.fetch_add(1, Ordering::Relaxed) + 1;
            runtime.spawn(async move {
                match netease::artist_page(&state, id.clone()).await {
                    Ok(data) => {
                        if detail_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        let catalog_for_ui = catalog.clone();
                        let album_error = data.album_error.clone();
                        let songs = data.songs.clone();
                        let albums = data.albums.clone();
                        let artist = data.artist.clone();
                        let title = artist.name.clone();
                        let meta = format!(
                            "歌手 · {} 首歌曲 · {} 张专辑",
                            artist.song_count, artist.album_count
                        );
                        let description = if artist.brief_desc.trim().is_empty() {
                            if artist.aliases.is_empty() {
                                "网易云音乐歌手".to_string()
                            } else {
                                artist.aliases.join(" / ")
                            }
                        } else {
                            short_description(&artist.brief_desc)
                        };
                        let first_id = songs
                            .first()
                            .map(|track| track.id.clone())
                            .unwrap_or_default();
                        let songs_for_ui = songs.clone();
                        let cover_endpoint = cover_url(&artist.avatar_url, 500);
                        let album_covers = albums
                            .iter()
                            .map(|album| (album.id.clone(), album.cover_url.clone()))
                            .collect::<Vec<_>>();
                        let entry = DetailHeaderEntry {
                            kind: target_kind.clone(),
                            id: artist.id.clone(),
                            title,
                            meta,
                            description,
                            first_id,
                            cover_url: artist.avatar_url.clone(),
                            subscribed: false,
                            tracks: songs.clone(),
                            albums: albums.clone(),
                        };
                        cache_detail(&entry);
                        let restore_scroll = back.as_ref().map(|entry| entry.scroll).unwrap_or(0.0);
                        let origin_for_ui = origin.clone();
                        let generation_for_ui = detail_generation.clone();
                        let kind_for_ui = request_kind.clone();
                        let id_for_ui = request_id.clone();
                        let initial_page_for_ui = initial_page.clone();
                        update_ui(&weak, move |ui| {
                            if !detail_response_allowed(
                                generation_for_ui.load(Ordering::Relaxed),
                                request,
                                ui.get_page().as_str(),
                                ui.get_detail_kind().as_str(),
                                ui.get_detail_id().as_str(),
                                &kind_for_ui,
                                &id_for_ui,
                                current.as_ref(),
                                &initial_page_for_ui,
                            ) {
                                return;
                            }
                            sync_catalog_detail(&catalog_for_ui, &entry.tracks);
                            if !committed {
                                commit_detail_navigation(
                                    &detail_history,
                                    current.clone(),
                                    back.as_ref(),
                                );
                            }
                            apply_detail_header(ui, &entry, restore_scroll);
                            ui.set_detail_origin(origin_for_ui.into());
                            if let Some(error) = album_error {
                                set_status_temp(
                                    ui,
                                    format!("专辑加载失败：{error}"),
                                    Duration::from_millis(3200),
                                );
                            }
                        });
                        tokio::spawn(load_track_covers(
                            state.clone(),
                            weak.clone(),
                            TrackTarget::Detail,
                            songs_for_ui,
                            200,
                            CoverGuard::Epoch(state.session_epoch()),
                        ));
                        tokio::spawn(load_cover_refs(
                            state.clone(),
                            weak.clone(),
                            PlaylistTarget::DetailAlbums,
                            album_covers,
                            256,
                            100,
                        ));
                        if !cover_endpoint.is_empty() {
                            let cover_state = state.clone();
                            let cover_ui = weak.clone();
                            let cover_generation = detail_generation.clone();
                            let expected_id = artist.id.clone();
                            tokio::spawn(async move {
                                if let Some(path) = tokio::time::timeout(
                                    Duration::from_secs(8),
                                    fetch_cover(&cover_state, cover_endpoint),
                                )
                                .await
                                .ok()
                                .flatten()
                                {
                                    if cover_generation.load(Ordering::Relaxed) != request {
                                        return;
                                    }
                                    let prefs_snapshot =
                                        prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
                                    let backdrop = if !prefs_snapshot.low_power
                                        && prefs_snapshot.cover_accent
                                    {
                                        let backdrop_path = path;
                                        tokio::task::spawn_blocking(move || {
                                            blurred_backdrop_buffer(&backdrop_path)
                                        })
                                        .await
                                        .ok()
                                        .flatten()
                                    } else {
                                        None
                                    };
                                    let Some(backdrop) = backdrop else {
                                        return;
                                    };
                                    update_ui(&cover_ui, move |ui| {
                                        if ui.get_detail_kind().as_str() != "artist"
                                            || ui.get_detail_id().as_str() != expected_id.as_str()
                                        {
                                            return;
                                        }
                                        ui.set_detail_backdrop(Image::from_rgba8(backdrop));
                                    });
                                }
                            });
                        }
                    }
                    Err(error) => {
                        if detail_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        let generation_for_ui = detail_generation.clone();
                        let kind_for_ui = request_kind.clone();
                        let id_for_ui = request_id.clone();
                        let current_for_ui = current.clone();
                        let initial_page_for_ui = initial_page.clone();
                        update_ui(&weak, move |ui| {
                            if !detail_response_allowed(
                                generation_for_ui.load(Ordering::Relaxed),
                                request,
                                ui.get_page().as_str(),
                                ui.get_detail_kind().as_str(),
                                ui.get_detail_id().as_str(),
                                &kind_for_ui,
                                &id_for_ui,
                                current_for_ui.as_ref(),
                                &initial_page_for_ui,
                            ) {
                                return;
                            }
                            if ui.get_page().as_str() == "detail"
                                && ui.get_detail_kind().as_str() == kind_for_ui.as_str()
                                && ui.get_detail_id().as_str() == id_for_ui.as_str()
                            {
                                ui.set_detail_load_failed(true);
                            }
                            ui.set_status_text(error.into());
                        });
                    }
                }
            });
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let prefs = prefs.clone();
        let detail_history = detail_history.clone();
        let detail_generation = detail_generation.clone();
        let detail_back_target = detail_back_target.clone();
        let last_detail_target = last_detail_target.clone();
        ui.on_open_album(move |id| {
            let runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let prefs = prefs.clone();
            let detail_history = detail_history.clone();
            let detail_generation = detail_generation.clone();
            let detail_back_target = detail_back_target.clone();
            let last_detail_target = last_detail_target.clone();
            let id = id.to_string();
            let target_kind = "album".to_string();
            let initial_page = weak
                .upgrade()
                .map(|ui| ui.get_page().to_string())
                .unwrap_or_default();
            let current = weak.upgrade().and_then(|ui| capture_detail_entry(&ui));
            let current = detail_entry_for_history(current, &target_kind, &id);
            let back = weak.upgrade().and_then(|ui| {
                let back = take_back_target(&detail_back_target, &target_kind, &id);
                if let Some(back) = &back {
                    ui.set_detail_origin(back.origin.clone().into());
                }
                back
            });
            let origin = weak
                .upgrade()
                .map(|ui| {
                    if let Some(back) = &back {
                        back.origin.clone()
                    } else if let Some(current) = &current {
                        current.origin.clone()
                    } else {
                        let page = ui.get_page().to_string();
                        if page == "detail" {
                            let existing = ui.get_detail_origin().to_string();
                            if existing.is_empty() {
                                "home".to_string()
                            } else {
                                existing
                            }
                        } else {
                            page
                        }
                    }
                })
                .unwrap_or_else(|| "home".to_string());
            if back.is_none()
                && weak
                    .upgrade()
                    .is_some_and(|ui| ui.get_page().as_str() != "detail")
            {
                if let Ok(mut history) = detail_history.lock() {
                    history.clear();
                }
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_detail_origin(origin.clone().into());
            }
            if let Ok(mut target) = last_detail_target.lock() {
                *target = Some((target_kind.clone(), id.clone()));
            }
            let cached = cached_detail(&target_kind, &id);
            let committed = cached.is_some();
            if let (Some(ui), Some(entry)) = (weak.upgrade(), cached.as_ref()) {
                sync_catalog_detail(&catalog, &entry.tracks);
                apply_detail_header(
                    &ui,
                    entry,
                    back.as_ref().map(|entry| entry.scroll).unwrap_or(0.0),
                );
                ui.set_detail_origin(origin.clone().into());
                commit_detail_navigation(&detail_history, current.clone(), back.as_ref());
            }
            let request_kind = target_kind.clone();
            let request_id = id.clone();
            let request = detail_generation.fetch_add(1, Ordering::Relaxed) + 1;
            runtime.spawn(async move {
                match netease::album_page(id.clone()).await {
                    Ok(data) => {
                        if detail_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        let catalog_for_ui = catalog.clone();
                        let songs = data.songs.clone();
                        let album = data.album.clone();
                        let title = album.name.clone();
                        let meta = if album.artist.is_empty() {
                            format!("专辑 · {} 首", songs.len())
                        } else {
                            format!("专辑 · {} · {} 首", album.artist, songs.len())
                        };
                        let description = if data.description.trim().is_empty() {
                            if album.company.is_empty() {
                                "网易云音乐专辑".to_string()
                            } else {
                                album.company.clone()
                            }
                        } else {
                            short_description(&data.description)
                        };
                        let first_id = songs
                            .first()
                            .map(|track| track.id.clone())
                            .unwrap_or_default();
                        let songs_for_ui = songs.clone();
                        let cover_endpoint = cover_url(&album.cover_url, 500);
                        let entry = DetailHeaderEntry {
                            kind: target_kind.clone(),
                            id: album.id.clone(),
                            title,
                            meta,
                            description,
                            first_id,
                            cover_url: album.cover_url.clone(),
                            subscribed: false,
                            tracks: songs.clone(),
                            albums: Vec::new(),
                        };
                        cache_detail(&entry);
                        let restore_scroll = back.as_ref().map(|entry| entry.scroll).unwrap_or(0.0);
                        let origin_for_ui = origin.clone();
                        let generation_for_ui = detail_generation.clone();
                        let kind_for_ui = request_kind.clone();
                        let id_for_ui = request_id.clone();
                        let initial_page_for_ui = initial_page.clone();
                        update_ui(&weak, move |ui| {
                            if !detail_response_allowed(
                                generation_for_ui.load(Ordering::Relaxed),
                                request,
                                ui.get_page().as_str(),
                                ui.get_detail_kind().as_str(),
                                ui.get_detail_id().as_str(),
                                &kind_for_ui,
                                &id_for_ui,
                                current.as_ref(),
                                &initial_page_for_ui,
                            ) {
                                return;
                            }
                            sync_catalog_detail(&catalog_for_ui, &entry.tracks);
                            if !committed {
                                commit_detail_navigation(
                                    &detail_history,
                                    current.clone(),
                                    back.as_ref(),
                                );
                            }
                            apply_detail_header(ui, &entry, restore_scroll);
                            ui.set_detail_origin(origin_for_ui.into());
                        });
                        tokio::spawn(load_track_covers(
                            state.clone(),
                            weak.clone(),
                            TrackTarget::Detail,
                            songs_for_ui,
                            200,
                            CoverGuard::Epoch(state.session_epoch()),
                        ));
                        if !cover_endpoint.is_empty() {
                            let cover_state = state.clone();
                            let cover_ui = weak.clone();
                            let cover_generation = detail_generation.clone();
                            let expected_id = album.id.clone();
                            tokio::spawn(async move {
                                if let Some(path) = tokio::time::timeout(
                                    Duration::from_secs(8),
                                    fetch_cover(&cover_state, cover_endpoint),
                                )
                                .await
                                .ok()
                                .flatten()
                                {
                                    if cover_generation.load(Ordering::Relaxed) != request {
                                        return;
                                    }
                                    let prefs_snapshot =
                                        prefs.lock().map(|prefs| prefs.clone()).unwrap_or_default();
                                    let backdrop = if !prefs_snapshot.low_power
                                        && prefs_snapshot.cover_accent
                                    {
                                        let backdrop_path = path;
                                        tokio::task::spawn_blocking(move || {
                                            blurred_backdrop_buffer(&backdrop_path)
                                        })
                                        .await
                                        .ok()
                                        .flatten()
                                    } else {
                                        None
                                    };
                                    let Some(backdrop) = backdrop else {
                                        return;
                                    };
                                    update_ui(&cover_ui, move |ui| {
                                        if ui.get_detail_kind().as_str() != "album"
                                            || ui.get_detail_id().as_str() != expected_id.as_str()
                                        {
                                            return;
                                        }
                                        ui.set_detail_backdrop(Image::from_rgba8(backdrop));
                                    });
                                }
                            });
                        }
                    }
                    Err(error) => {
                        if detail_generation.load(Ordering::Relaxed) != request {
                            return;
                        }
                        let generation_for_ui = detail_generation.clone();
                        let kind_for_ui = request_kind.clone();
                        let id_for_ui = request_id.clone();
                        let current_for_ui = current.clone();
                        let initial_page_for_ui = initial_page.clone();
                        update_ui(&weak, move |ui| {
                            if !detail_response_allowed(
                                generation_for_ui.load(Ordering::Relaxed),
                                request,
                                ui.get_page().as_str(),
                                ui.get_detail_kind().as_str(),
                                ui.get_detail_id().as_str(),
                                &kind_for_ui,
                                &id_for_ui,
                                current_for_ui.as_ref(),
                                &initial_page_for_ui,
                            ) {
                                return;
                            }
                            if ui.get_page().as_str() == "detail"
                                && ui.get_detail_kind().as_str() == kind_for_ui.as_str()
                                && ui.get_detail_id().as_str() == id_for_ui.as_str()
                            {
                                ui.set_detail_load_failed(true);
                            }
                            ui.set_status_text(error.into());
                        });
                    }
                }
            });
        });
    }

    {
        let weak = weak.clone();
        let detail_back_target = detail_back_target.clone();
        let search_origin = search_origin.clone();
        ui.on_back_search(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let origin = search_origin
                .lock()
                .ok()
                .and_then(|mut stack| take_search_origin(&mut stack));
            match search_back_action(origin.as_ref()) {
                SearchBackAction::Detail { kind, id } => {
                    if !matches!(kind.as_str(), "playlist" | "artist" | "album") {
                        if let Ok(mut stack) = search_origin.lock() {
                            clear_search_origin(&mut stack);
                        }
                        if let Ok(mut target) = detail_back_target.lock() {
                            *target = None;
                        }
                        ui.set_search_has_origin(false);
                        ui.invoke_nav("home".into());
                        return;
                    }
                    let Some(entry) = origin.as_ref().and_then(search_origin_detail_entry) else {
                        if let Ok(mut stack) = search_origin.lock() {
                            clear_search_origin(&mut stack);
                        }
                        if let Ok(mut target) = detail_back_target.lock() {
                            *target = None;
                        }
                        ui.set_search_has_origin(false);
                        ui.invoke_nav("home".into());
                        return;
                    };
                    // Restore the saved detail as a back target so the open
                    // handler uses its original origin and scroll instead of
                    // treating the search page as the detail origin.
                    if let Ok(mut target) = detail_back_target.lock() {
                        *target = Some(entry);
                    }
                    let has_origin = search_origin
                        .lock()
                        .map(|stack| !stack.is_empty())
                        .unwrap_or(false);
                    ui.set_search_has_origin(has_origin);
                    match kind.as_str() {
                        "playlist" => ui.invoke_open_playlist(id.into()),
                        "artist" => ui.invoke_open_artist(id.into()),
                        "album" => ui.invoke_open_album(id.into()),
                        _ => {}
                    }
                }
                SearchBackAction::Page(page) => {
                    if let Ok(mut stack) = search_origin.lock() {
                        clear_search_origin(&mut stack);
                    }
                    ui.set_search_has_origin(false);
                    ui.invoke_nav(page.into());
                }
                SearchBackAction::Home => {
                    if let Ok(mut stack) = search_origin.lock() {
                        clear_search_origin(&mut stack);
                    }
                    ui.set_search_has_origin(false);
                    ui.invoke_nav("home".into());
                }
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let detail_history = detail_history.clone();
        let detail_generation = detail_generation.clone();
        let detail_back_target = detail_back_target.clone();
        let last_detail_target = last_detail_target.clone();
        let search_origin = search_origin.clone();
        let mut last_back = Instant::now() - Duration::from_secs(1);
        ui.on_back_detail(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // Ignore a second back while the previous level is still loading;
            // otherwise it pops another history entry and skips a level.
            let now = Instant::now();
            if now.duration_since(last_back) < Duration::from_millis(400) {
                return;
            }
            last_back = now;
            let kind = ui.get_detail_kind().to_string();
            let previous = detail_history
                .lock()
                .ok()
                .and_then(|history| history.last().cloned());
            if let Some(previous) = previous {
                if let Ok(mut target) = detail_back_target.lock() {
                    *target = Some(previous.clone());
                }
                ui.set_detail_load_failed(false);
                let DetailEntry {
                    kind: previous_kind,
                    id: previous_id,
                    ..
                } = previous;
                match previous_kind.as_str() {
                    "artist" => ui.invoke_open_artist(previous_id.clone().into()),
                    "album" => ui.invoke_open_album(previous_id.clone().into()),
                    "playlist" => ui.invoke_open_playlist(previous_id.into()),
                    _ => {}
                }
                return;
            }
            // Leaving the detail page cancels any in-flight refresh/failure
            // response so it can no longer switch the page back to detail.
            detail_generation.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut target) = detail_back_target.lock() {
                *target = None;
            }
            if let Ok(mut target) = last_detail_target.lock() {
                *target = None;
            }
            if kind == "artist" || kind == "album" {
                let origin = ui.get_detail_origin().to_string();
                ui.set_detail_kind("".into());
                let target_page = if origin.is_empty() {
                    "search"
                } else {
                    origin.as_str()
                };
                sync_search_origin_for_page(&ui, &search_origin, target_page);
                switch_page(&ui, target_page);
            } else if kind == "playlist" {
                let origin = ui.get_detail_origin().to_string();
                ui.set_detail_kind("".into());
                let target_page = if origin.is_empty() {
                    "home"
                } else {
                    origin.as_str()
                };
                sync_search_origin_for_page(&ui, &search_origin, target_page);
                switch_page(&ui, target_page);
                if target_page == "library" {
                    load_library(&runtime, state.clone(), weak.clone(), catalog.clone());
                }
            } else {
                ui.set_detail_kind("".into());
                sync_search_origin_for_page(&ui, &search_origin, "home");
                switch_page(&ui, "home");
            }
        });
    }

    {
        let weak = weak.clone();
        let last_detail_target = last_detail_target.clone();
        let detail_back_target = detail_back_target.clone();
        ui.on_retry_detail(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Some((kind, id)) = last_detail_target
                .lock()
                .ok()
                .and_then(|target| target.clone())
            else {
                return;
            };
            // Retrying refreshes the current detail; it must not pop or push a
            // synthetic history level. The open handler keeps the existing
            // history because the captured current entry matches the target.
            if let Ok(mut target) = detail_back_target.lock() {
                *target = None;
            }
            ui.set_detail_load_failed(false);
            match kind.as_str() {
                "artist" => ui.invoke_open_artist(id.clone().into()),
                "album" => ui.invoke_open_album(id.clone().into()),
                "playlist" => ui.invoke_open_playlist(id.into()),
                _ => {}
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let prefs = prefs.clone();
        let detail_history = detail_history.clone();
        let detail_generation = detail_generation.clone();
        let detail_back_target = detail_back_target.clone();
        ui.on_open_daily(move || {
            let request = detail_generation.fetch_add(1, Ordering::Relaxed) + 1;
            if let Ok(mut target) = detail_back_target.lock() {
                *target = None;
            }
            if let Ok(mut history) = detail_history.lock() {
                history.clear();
            }
            let daily = catalog
                .lock()
                .ok()
                .map(|catalog| catalog.daily.clone())
                .unwrap_or_default();
            if daily.is_empty() {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_text("请先登录同步每日推荐".into());
                    if !ui.get_logged_in() {
                        ui.set_login_open(true);
                        ui.invoke_refresh_qr();
                    }
                }
                return;
            }
            if let Ok(mut catalog) = catalog.lock() {
                catalog.detail = daily.clone();
            }
            let tracks = daily.clone();
            let first = daily.first().cloned();
            let first_id = first
                .as_ref()
                .map(|track| track.id.clone())
                .unwrap_or_default();
            let tint = first
                .as_ref()
                .map(|track| color_for(&track.id))
                .unwrap_or_else(|| Color::from_rgb_u8(201, 32, 39));
            let count = daily.len();
            let detail_tracks = daily.clone();
            update_ui(&weak, move |ui| {
                switch_page(ui, "detail");
                ui.set_detail_kind("daily".into());
                ui.set_detail_id("daily".into());
                ui.set_detail_subscribed(false);
                ui.set_detail_origin("home".into());
                ui.set_detail_title("每日推荐".into());
                ui.set_detail_meta(format!("每天 6:00 更新 · {count} 首").into());
                ui.set_detail_description("根据你的音乐口味每日更新".into());
                ui.set_detail_first_id(first_id.into());
                ui.set_detail_cover_tint(tint);
                ui.set_detail_backdrop(Image::default());
                ui.set_detail_load_failed(false);
                ui.set_detail_scroll_y(0.0);
                ui.set_detail_albums(ModelRc::from(Rc::new(VecModel::from(
                    Vec::<PlaylistItem>::new(),
                ))));
                ui.set_detail_tracks(ModelRc::from(Rc::new(VecModel::from(track_items_for_ui(
                    &detail_tracks,
                )))));
            });
            runtime.spawn(load_track_covers(
                state.clone(),
                weak.clone(),
                TrackTarget::Detail,
                tracks,
                200,
                CoverGuard::Epoch(state.session_epoch()),
            ));
            if let Some(track) = first {
                let cover_endpoint = cover_url(&track.cover_url, 500);
                if !cover_endpoint.is_empty() {
                    let cover_state = state.clone();
                    let cover_ui = weak.clone();
                    let cover_prefs = prefs.clone();
                    let cover_generation = detail_generation.clone();
                    runtime.spawn(async move {
                        if let Some(path) = tokio::time::timeout(
                            Duration::from_secs(8),
                            fetch_cover(&cover_state, cover_endpoint),
                        )
                        .await
                        .ok()
                        .flatten()
                        {
                            if cover_generation.load(Ordering::Relaxed) != request {
                                return;
                            }
                            let prefs_snapshot = cover_prefs
                                .lock()
                                .map(|prefs| prefs.clone())
                                .unwrap_or_default();
                            let backdrop =
                                if !prefs_snapshot.low_power && prefs_snapshot.cover_accent {
                                    let backdrop_path = path;
                                    tokio::task::spawn_blocking(move || {
                                        blurred_backdrop_buffer(&backdrop_path)
                                    })
                                    .await
                                    .ok()
                                    .flatten()
                                } else {
                                    None
                                };
                            let Some(backdrop) = backdrop else {
                                return;
                            };
                            update_ui(&cover_ui, move |ui| {
                                if ui.get_page().as_str() != "detail"
                                    || ui.get_detail_kind().as_str() != "daily"
                                {
                                    return;
                                }
                                ui.set_detail_backdrop(Image::from_rgba8(backdrop));
                            });
                        }
                    });
                }
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let audio = audio.clone();
        let prefs = prefs.clone();
        ui.on_play_track(move |id, context| {
            let id = id.to_string();
            if is_track_unavailable(&id) {
                if let Some(ui) = weak.upgrade() {
                    set_status_temp(
                        &ui,
                        "该歌曲暂无版权或已下架".to_string(),
                        Duration::from_millis(2400),
                    );
                }
                return;
            }
            AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
            let context_kind = context.to_string();
            let context = context_kind.clone();
            let resolved = catalog
                .lock()
                .ok()
                .and_then(|catalog| find_track_in_context(&catalog, &context, &id))
                .or_else(|| {
                    let local = local_recent().lock().ok()?.clone();
                    local
                        .iter()
                        .find(|track| track.id == id)
                        .cloned()
                        .map(|track| (track, local))
                })
                .or_else(|| {
                    catalog
                        .lock()
                        .ok()
                        .and_then(|catalog| find_track(&catalog, &id))
                });
            let Some((track, context)) = resolved else {
                return;
            };
            let index = context
                .iter()
                .position(|item| item.id == track.id)
                .unwrap_or(0);
            let Some(track) = set_player_queue(&player, context.clone(), index) else {
                return;
            };
            set_queue_source(&player, &context_kind, "0");
            start_track(
                &runtime,
                state.clone(),
                weak.clone(),
                audio.clone(),
                player.clone(),
                lyrics.clone(),
                generation.clone(),
                prefs.clone(),
                track,
                true,
                true,
            );
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let audio = audio.clone();
        let prefs = prefs.clone();
        ui.on_play_detail(move |id| {
            let id = id.to_string();
            let context = catalog
                .lock()
                .map(|catalog| catalog.detail.clone())
                .unwrap_or_default();
            let track = if is_track_unavailable(&id) {
                let start = context
                    .iter()
                    .position(|track| track.id == id.as_str())
                    .unwrap_or(0);
                let next_playable = context
                    .iter()
                    .skip(start)
                    .find(|track| !is_track_unavailable(&track.id))
                    .cloned();
                match next_playable {
                    Some(track) => track,
                    None => {
                        if let Some(ui) = weak.upgrade() {
                            set_status_temp(
                                &ui,
                                "当前列表没有可播放的歌曲".to_string(),
                                Duration::from_millis(2200),
                            );
                        }
                        return;
                    }
                }
            } else {
                match context
                    .iter()
                    .find(|track| track.id == id.as_str())
                    .cloned()
                {
                    Some(track) => track,
                    None => return,
                }
            };
            let index = context
                .iter()
                .position(|item| item.id == track.id)
                .unwrap_or(0);
            let Some(track) = set_player_queue(&player, context, index) else {
                return;
            };
            AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
            let (source_kind, source_id) = weak
                .upgrade()
                .map(|ui| {
                    (
                        ui.get_detail_kind().to_string(),
                        ui.get_detail_id().to_string(),
                    )
                })
                .unwrap_or_default();
            set_queue_source(&player, &source_kind, &source_id);
            start_track(
                &runtime,
                state.clone(),
                weak.clone(),
                audio.clone(),
                player.clone(),
                lyrics.clone(),
                generation.clone(),
                prefs.clone(),
                track,
                true,
                true,
            );
        });
    }

    {
        let runtime = runtime.clone();
        let weak = weak.clone();
        let prefs = prefs.clone();
        ui.on_set_low_power(move |value| {
            if let Ok(mut locked) = prefs.lock() {
                locked.low_power = value;
                save_prefs(&locked);
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_low_power(value);
            // Do not clear the already generated backdrop: if the user
            // turns performance mode off again, the current track must
            // regain its ambience without waiting for the next track.
            set_status_temp(
                &ui,
                if value {
                    "已开启性能模式：暂停生成封面模糊".to_string()
                } else {
                    "已关闭性能模式".to_string()
                },
                Duration::from_millis(2400),
            );
            if value {
                return;
            }
            refresh_current_backdrop(&runtime, ui.as_weak(), &prefs);
        });
    }

    {
        let weak = weak.clone();
        let prefs = prefs.clone();
        let runtime = runtime.clone();
        ui.on_set_cover_accent(move |value| {
            if let Ok(mut locked) = prefs.lock() {
                locked.cover_accent = value;
                save_prefs(&locked);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_cover_accent(value);
                if value {
                    refresh_current_backdrop(&runtime, ui.as_weak(), &prefs);
                }
                set_status_temp(
                    &ui,
                    if value {
                        "已显示封面氛围背景".to_string()
                    } else {
                        "已隐藏封面氛围背景".to_string()
                    },
                    Duration::from_millis(2400),
                );
            }
        });
    }

    {
        let weak = weak.clone();
        let prefs = prefs.clone();
        ui.on_set_show_translation(move |value| {
            if let Ok(mut locked) = prefs.lock() {
                locked.show_translation = value;
                save_prefs(&locked);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_show_translation(value);
                set_status_temp(
                    &ui,
                    if value {
                        "已显示歌词翻译".to_string()
                    } else {
                        "已隐藏歌词翻译".to_string()
                    },
                    Duration::from_millis(2400),
                );
            }
        });
    }

    {
        let weak = weak.clone();
        let prefs = prefs.clone();
        let runtime = runtime.clone();
        ui.on_set_cover_cache_limit(move |value| {
            let mb = cover_cache::normalize_limit_mb(value.max(0) as u64);
            if let Ok(mut locked) = prefs.lock() {
                locked.cover_cache_limit_mb = mb as u32;
                save_prefs(&locked);
            }
            let ui_handle = weak.clone();
            runtime.spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    cover_cache::set_limit_mb(mb);
                    cover_cache::evict_now();
                })
                .await;
                let status = cover_cache::status_text();
                update_ui(&ui_handle, move |ui| {
                    ui.set_cover_cache_limit_mb(mb as i32);
                    ui.set_cover_cache_status(status.into());
                });
            });
        });
    }

    {
        let weak = weak.clone();
        let runtime = runtime.clone();
        ui.on_clear_cover_cache(move || {
            let ui_handle = weak.clone();
            runtime.spawn(async move {
                let freed = tokio::task::spawn_blocking(cover_cache::clear)
                    .await
                    .unwrap_or(0);
                let message = format!("已清空封面缓存（{}）", cover_cache::format_size(freed));
                let status = cover_cache::status_text();
                update_ui(&ui_handle, move |ui| {
                    ui.set_cover_cache_status(status.into());
                    set_status_temp(ui, message, Duration::from_millis(2400));
                });
            });
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let player = player.clone();
        ui.on_toggle_queue(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let open = !ui.get_queue_open();
            ui.set_queue_open(open);
            if open {
                let tracks = player
                    .lock()
                    .map(|player| player.queue.clone())
                    .unwrap_or_default();
                runtime.spawn(load_track_covers(
                    state.clone(),
                    weak.clone(),
                    TrackTarget::Queue,
                    tracks,
                    40,
                    CoverGuard::Epoch(state.session_epoch()),
                ));
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        ui.on_play_queue(move |index| {
            let track = {
                let mut player = match player.lock() {
                    Ok(player) => player,
                    Err(_) => return,
                };
                let index = index.max(0) as usize;
                if index >= player.queue.len() {
                    return;
                }
                if is_track_unavailable(&player.queue[index].id) {
                    return;
                }
                player.index = index;
                let track = player.queue[index].clone();
                player.current = Some(track.clone());
                player.resume_position = 0.0;
                track
            };
            AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
            if let Some(ui) = weak.upgrade() {
                ui.set_queue_open(false);
            }
            start_track(
                &runtime,
                state.clone(),
                weak.clone(),
                audio.clone(),
                player.clone(),
                lyrics.clone(),
                generation.clone(),
                prefs.clone(),
                track,
                true,
                true,
            );
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        ui.on_toggle_play(move || {
            toggle_playback(
                &runtime,
                &state,
                &weak,
                &audio,
                &player,
                &lyrics,
                &generation,
                &prefs,
            );
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        ui.on_toggle_like(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !ui.get_logged_in() {
                set_status_temp(
                    &ui,
                    "登录后才能喜欢歌曲".to_string(),
                    Duration::from_millis(2400),
                );
                return;
            }
            let id = ui.get_current_id().to_string();
            if id.is_empty() {
                return;
            }
            let already_pending = like_inflight()
                .lock()
                .map(|mut set| !set.insert(id.clone()))
                .unwrap_or(false);
            if already_pending {
                return;
            }
            let liked = ui.get_current_liked();
            let wanted = !liked;
            ui.set_current_liked(wanted);
            if let Ok(mut set) = liked_ids().lock() {
                if wanted {
                    set.insert(id.clone());
                } else {
                    set.remove(&id);
                }
            }
            let runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let epoch = state.session_epoch();
            runtime.spawn(async move {
                let result = netease::like_song(&state, id.clone(), wanted).await;
                if let Ok(mut set) = like_inflight().lock() {
                    set.remove(&id);
                }
                if state.session_epoch() != epoch {
                    return;
                }
                match result {
                    Ok(result) => {
                        if let Ok(mut set) = liked_ids().lock() {
                            if result.liked {
                                set.insert(id.clone());
                            } else {
                                set.remove(&id);
                            }
                        }
                        update_ui(&weak, move |ui| {
                            // A slow response must not overwrite the state of a
                            // song the user has switched to in the meantime.
                            if ui.get_current_id().as_str() == id.as_str() {
                                ui.set_current_liked(result.liked);
                                set_status_temp(
                                    &ui,
                                    if result.liked {
                                        "已添加到我喜欢的音乐".to_string()
                                    } else {
                                        "已取消喜欢".to_string()
                                    },
                                    Duration::from_millis(2400),
                                );
                            }
                        });
                    }
                    Err(error) => {
                        if let Ok(mut set) = liked_ids().lock() {
                            if liked {
                                set.insert(id.clone());
                            } else {
                                set.remove(&id);
                            }
                        }
                        update_ui(&weak, move |ui| {
                            if ui.get_current_id().as_str() == id.as_str() {
                                ui.set_current_liked(liked);
                            }
                            set_status_temp(&ui, error, Duration::from_millis(3200));
                        });
                    }
                }
            });
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        ui.on_toggle_subscribe(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !ui.get_logged_in() {
                set_status_temp(
                    &ui,
                    "登录后才能收藏歌单".to_string(),
                    Duration::from_millis(2400),
                );
                return;
            }
            let id = ui.get_detail_id().to_string();
            if id.is_empty() {
                return;
            }
            let already_pending = subscribe_inflight()
                .lock()
                .map(|mut set| !set.insert(id.clone()))
                .unwrap_or(false);
            if already_pending {
                return;
            }
            let subscribed = ui.get_detail_subscribed();
            let detail_kind = ui.get_detail_kind().to_string();
            let next_subscribed = !subscribed;
            ui.set_detail_subscribed(next_subscribed);
            update_cached_subscription(&detail_kind, &id, next_subscribed);
            let runtime = runtime.clone();
            let task_runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            let epoch = state.session_epoch();
            runtime.spawn(async move {
                let result = netease::subscribe_playlist(id.clone(), !subscribed).await;
                if let Ok(mut set) = subscribe_inflight().lock() {
                    set.remove(&id);
                }
                if state.session_epoch() != epoch {
                    return;
                }
                match result {
                    Ok(()) => {
                        update_ui(&weak, move |ui| {
                            if ui.get_detail_id().as_str() == id.as_str() {
                                ui.set_detail_subscribed(!subscribed);
                                set_status_temp(
                                    &ui,
                                    if subscribed {
                                        "已取消收藏歌单".to_string()
                                    } else {
                                        "已收藏歌单".to_string()
                                    },
                                    Duration::from_millis(2400),
                                );
                            }
                        });
                        load_library(&task_runtime, state, weak, catalog);
                    }
                    Err(error) => {
                        update_cached_subscription(&detail_kind, &id, subscribed);
                        update_ui(&weak, move |ui| {
                            if ui.get_detail_id().as_str() == id.as_str() {
                                ui.set_detail_subscribed(subscribed);
                            }
                            set_status_temp(&ui, error, Duration::from_millis(3200));
                        });
                    }
                }
            });
        });
    }

    {
        let weak = weak.clone();
        ui.on_open_playlist_dialog(move |mode| {
            if let Some(ui) = weak.upgrade() {
                ui.set_playlist_dialog_mode(mode);
                ui.set_playlist_dialog_text("".into());
                ui.set_playlist_dialog_open(true);
            }
        });
    }

    {
        let weak = weak.clone();
        ui.on_close_playlist_dialog(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_playlist_dialog_open(false);
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        ui.on_submit_playlist_dialog(move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !ui.get_logged_in() {
                set_status_temp(
                    &ui,
                    "登录后才能管理歌单".to_string(),
                    Duration::from_millis(2400),
                );
                return;
            }
            let mode = ui.get_playlist_dialog_mode().to_string();
            let input = text.trim().to_string();
            if input.is_empty() {
                set_status_temp(&ui, "请输入内容".to_string(), Duration::from_millis(2400));
                return;
            }
            let runtime = runtime.clone();
            let task_runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let catalog = catalog.clone();
            runtime.spawn(async move {
                if mode == "create" {
                    match netease::create_playlist(input.clone()).await {
                        Ok(_) => {
                            update_ui(&weak, move |ui| {
                                ui.set_playlist_dialog_open(false);
                                ui.set_playlist_dialog_text("".into());
                                set_status_temp(
                                    &ui,
                                    format!("已创建歌单「{input}」"),
                                    Duration::from_millis(2600),
                                );
                            });
                            load_library(&task_runtime, state, weak, catalog);
                        }
                        Err(error) => update_ui(&weak, move |ui| {
                            set_status_temp(&ui, error, Duration::from_millis(3200))
                        }),
                    }
                } else {
                    let Some(id) = playlist_id_from_input(&input) else {
                        update_ui(&weak, move |ui| {
                            set_status_temp(
                                &ui,
                                "请输入有效的歌单 ID 或链接".to_string(),
                                Duration::from_millis(3000),
                            )
                        });
                        return;
                    };
                    match netease::subscribe_playlist(id, true).await {
                        Ok(()) => {
                            update_ui(&weak, move |ui| {
                                ui.set_playlist_dialog_open(false);
                                ui.set_playlist_dialog_text("".into());
                                set_status_temp(
                                    &ui,
                                    "已添加歌单到资料库".to_string(),
                                    Duration::from_millis(2600),
                                );
                            });
                            load_library(&task_runtime, state, weak, catalog);
                        }
                        Err(error) => update_ui(&weak, move |ui| {
                            set_status_temp(&ui, error, Duration::from_millis(3200))
                        }),
                    }
                }
            });
        });
    }

    {
        let weak = weak.clone();
        let generation = generation.clone();
        let seek_preview = seek_preview.clone();
        ui.on_seek_preview(move |value| {
            if !value.is_finite() {
                return;
            }
            let token = generation.load(Ordering::Relaxed);
            preview_seek(&seek_preview, value, token);
            if let Some(ui) = weak.upgrade() {
                ui.set_progress(value.max(0.0));
                ui.set_position_text(format_clock(value.max(0.0)).into());
            }
        });
    }

    {
        let audio = audio.clone();
        let weak = weak.clone();
        let player = player.clone();
        let generation = generation.clone();
        let seek_preview = seek_preview.clone();
        ui.on_seek_commit(move |value| {
            if !value.is_finite() {
                return;
            }
            commit_seek(&audio, &player, &generation, &seek_preview, value);
            if let Some(ui) = weak.upgrade() {
                ui.set_progress(value.max(0.0));
                ui.set_position_text(format_clock(value.max(0.0)).into());
            }
        });
    }

    {
        // Older UI paths / accessibility may still emit the single seek
        // callback; treat it as one committed seek.
        let audio = audio.clone();
        let weak = weak.clone();
        let player = player.clone();
        let generation = generation.clone();
        let seek_preview = seek_preview.clone();
        ui.on_seek(move |value| {
            if !value.is_finite() {
                return;
            }
            commit_seek(&audio, &player, &generation, &seek_preview, value);
            if let Some(ui) = weak.upgrade() {
                ui.set_progress(value.max(0.0));
                ui.set_position_text(format_clock(value.max(0.0)).into());
            }
        });
    }

    {
        let audio = audio.clone();
        let weak = weak.clone();
        let player = player.clone();
        let generation = generation.clone();
        let seek_preview = seek_preview.clone();
        ui.on_seek_lyric(move |time| {
            if !time.is_finite() {
                return;
            }
            commit_seek(&audio, &player, &generation, &seek_preview, time);
            if let Some(ui) = weak.upgrade() {
                ui.set_progress(time.max(0.0));
                ui.set_position_text(format_clock(time.max(0.0)).into());
                ui.set_lyric_follow(true);
            }
        });
    }

    {
        let audio = audio.clone();
        let prefs = prefs.clone();
        ui.on_volume_changed(move |value| {
            let _ = audio.tx.send(AudioCmd::Volume(value));
            if let Ok(mut prefs) = prefs.lock() {
                prefs.volume = value;
            }
        });
    }

    {
        let prefs = prefs.clone();
        ui.on_volume_released(move |value| {
            if let Ok(mut prefs) = prefs.lock() {
                prefs.volume = value;
                save_prefs(&prefs);
            }
        });
    }

    {
        let weak = weak.clone();
        let prefs = prefs.clone();
        ui.on_set_theme(move |value| {
            let theme = if value.as_str() == "light" {
                "light"
            } else {
                "dark"
            };
            if let Ok(mut prefs) = prefs.lock() {
                prefs.theme = theme.to_string();
                save_prefs(&prefs);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_dark_mode(theme == "dark");
            }
        });
    }

    {
        let weak = weak.clone();
        ui.on_copy_song_info(move |text| {
            if let Some(ui) = weak.upgrade() {
                let copied = media::copy_text(text.as_str());
                set_status_temp(
                    &ui,
                    if copied {
                        "已复制歌曲信息".to_string()
                    } else {
                        "复制失败，请检查剪贴板".to_string()
                    },
                    Duration::from_millis(2200),
                );
            }
        });
    }

    {
        let weak = weak.clone();
        ui.on_copy_detail_link(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let kind = ui.get_detail_kind().to_string();
            let id = ui.get_detail_id().to_string();
            let Some(url) = detail_share_url(&kind, &id) else {
                set_status_temp(
                    &ui,
                    "当前页面没有可分享的链接".to_string(),
                    Duration::from_millis(2200),
                );
                return;
            };
            let copied = media::copy_text(&url);
            set_status_temp(
                &ui,
                if copied {
                    "已复制链接".to_string()
                } else {
                    "复制失败，请检查剪贴板".to_string()
                },
                Duration::from_millis(2200),
            );
        });
    }

    {
        let weak = weak.clone();
        ui.on_open_detail_link(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let kind = ui.get_detail_kind().to_string();
            let id = ui.get_detail_id().to_string();
            let Some(url) = detail_share_url(&kind, &id) else {
                set_status_temp(
                    &ui,
                    "当前页面没有可打开的链接".to_string(),
                    Duration::from_millis(2200),
                );
                return;
            };
            if !open_external_url(&url) {
                set_status_temp(
                    &ui,
                    "无法打开浏览器".to_string(),
                    Duration::from_millis(2200),
                );
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        ui.on_toggle_track_like(move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !ui.get_logged_in() {
                set_status_temp(
                    &ui,
                    "登录后才能喜欢歌曲".to_string(),
                    Duration::from_millis(2200),
                );
                return;
            }
            let id = id.to_string();
            if id.is_empty() {
                return;
            }
            let already_pending = like_inflight()
                .lock()
                .map(|mut set| !set.insert(id.clone()))
                .unwrap_or(false);
            if already_pending {
                return;
            }
            let liked = liked_ids()
                .lock()
                .map(|set| set.contains(&id))
                .unwrap_or(false);
            let wanted = !liked;
            if let Ok(mut set) = liked_ids().lock() {
                if wanted {
                    set.insert(id.clone());
                } else {
                    set.remove(&id);
                }
            }
            if ui.get_current_id().as_str() == id.as_str() {
                ui.set_current_liked(wanted);
            }
            let runtime = runtime.clone();
            let state = state.clone();
            let weak = weak.clone();
            let epoch = state.session_epoch();
            runtime.spawn(async move {
                let result = netease::like_song(&state, id.clone(), wanted).await;
                if let Ok(mut set) = like_inflight().lock() {
                    set.remove(&id);
                }
                if state.session_epoch() != epoch {
                    return;
                }
                match result {
                    Ok(result) => {
                        if let Ok(mut set) = liked_ids().lock() {
                            if result.liked {
                                set.insert(id.clone());
                            } else {
                                set.remove(&id);
                            }
                        }
                        update_ui(&weak, move |ui| {
                            if ui.get_current_id().as_str() == id.as_str() {
                                ui.set_current_liked(result.liked);
                            }
                            set_status_temp(
                                &ui,
                                if result.liked {
                                    "已添加到我喜欢的音乐".to_string()
                                } else {
                                    "已取消喜欢".to_string()
                                },
                                Duration::from_millis(2200),
                            );
                        });
                    }
                    Err(error) => {
                        if let Ok(mut set) = liked_ids().lock() {
                            if liked {
                                set.insert(id.clone());
                            } else {
                                set.remove(&id);
                            }
                        }
                        update_ui(&weak, move |ui| {
                            if ui.get_current_id().as_str() == id.as_str() {
                                ui.set_current_liked(liked);
                            }
                            set_status_temp(&ui, error, Duration::from_millis(3200));
                        });
                    }
                }
            });
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let prefs = prefs.clone();
        let weak = weak.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        ui.on_set_track_quality(move |value| {
            let value = value.to_string();
            let level = if value.is_empty() {
                String::new()
            } else {
                normalize_quality(&value).to_string()
            };
            let current_track_id = player
                .lock()
                .ok()
                .and_then(|player| player.current.as_ref().map(|track| track.id.clone()));
            if let (Some(track_id), Ok(mut map)) = (current_track_id, track_quality_map().lock()) {
                if level.is_empty() {
                    map.remove(&track_id);
                } else {
                    map.insert(track_id, level.clone());
                }
                save_track_quality(&map);
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_current_track_quality(level.clone().into());
            set_status_temp(
                &ui,
                if level.is_empty() {
                    "本曲音质已跟随全局设置".to_string()
                } else {
                    format!("本曲音质：{}", quality_label(&level))
                },
                Duration::from_millis(2200),
            );
            let Some(track) = player.lock().ok().and_then(|player| player.current.clone()) else {
                return;
            };
            let position = current_position(&audio, &player, &generation);
            if let Ok(mut player) = player.lock() {
                player.resume_position = position.max(0.0);
            }
            start_track(
                &runtime,
                state.clone(),
                weak.clone(),
                audio.clone(),
                player.clone(),
                lyrics.clone(),
                generation.clone(),
                prefs.clone(),
                track,
                ui.get_playing(),
                false,
            );
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        ui.on_play_detail_shuffle(move || {
            let mut tracks = catalog
                .lock()
                .map(|catalog| catalog.detail.clone())
                .unwrap_or_default();
            tracks.retain(|track| !is_track_unavailable(&track.id));
            if tracks.is_empty() {
                if let Some(ui) = weak.upgrade() {
                    set_status_temp(
                        &ui,
                        "当前列表没有可播放的歌曲".to_string(),
                        Duration::from_millis(2200),
                    );
                }
                return;
            }
            AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
            let original = tracks.clone();
            tracks.shuffle(&mut rand::thread_rng());
            let first = tracks[0].clone();
            {
                let Ok(mut player) = player.lock() else {
                    return;
                };
                player.queue = tracks;
                player.original_queue = original;
                player.index = 0;
                player.current = Some(first.clone());
                player.resume_position = 0.0;
            }
            let (source_kind, source_id) = weak
                .upgrade()
                .map(|ui| {
                    (
                        ui.get_detail_kind().to_string(),
                        ui.get_detail_id().to_string(),
                    )
                })
                .unwrap_or_default();
            set_queue_source(&player, &source_kind, &source_id);
            start_track(
                &runtime,
                state.clone(),
                weak.clone(),
                audio.clone(),
                player.clone(),
                lyrics.clone(),
                generation.clone(),
                prefs.clone(),
                first,
                true,
                true,
            );
            if let Some(ui) = weak.upgrade() {
                set_status_temp(&ui, "随机播放".to_string(), Duration::from_millis(1600));
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let prefs = prefs.clone();
        let weak = weak.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        ui.on_set_quality(move |value| {
            AUTO_SKIP_STREAK.store(0, Ordering::Relaxed);
            let quality = normalize_quality(value.as_str()).to_string();
            if let Ok(mut prefs) = prefs.lock() {
                prefs.quality = quality.clone();
                save_prefs(&prefs);
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_quality(quality.clone().into());
            set_status_temp(
                &ui,
                format!("播放音质：{}", quality_label(&quality)),
                Duration::from_millis(2400),
            );
            // Apply the new quality to the current track immediately. Keep
            // the current position and whether the user was playing.
            let Some(track) = player.lock().ok().and_then(|player| player.current.clone()) else {
                return;
            };
            let token = generation.load(Ordering::Relaxed);
            let position = audio
                .snapshot
                .lock()
                .ok()
                .and_then(|snapshot| {
                    if snapshot.loaded && snapshot.token == token {
                        Some(snapshot.position)
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| {
                    player
                        .lock()
                        .map(|player| player.resume_position)
                        .unwrap_or(0.0)
                });
            if let Ok(mut player) = player.lock() {
                player.resume_position = position.max(0.0);
            }
            start_track(
                &runtime,
                state.clone(),
                weak.clone(),
                audio.clone(),
                player.clone(),
                lyrics.clone(),
                generation.clone(),
                prefs.clone(),
                track,
                ui.get_playing(),
                false,
            );
        });
    }

    {
        let weak = weak.clone();
        ui.on_set_log_level(move |value| {
            let level = value.to_string();
            match logger::set_level(&level) {
                Ok(()) => {
                    let _ = fs::write(paths::data_dir().join("log-level"), &level);
                    if let Some(ui) = weak.upgrade() {
                        ui.set_log_level(level.clone().into());
                        set_status_temp(
                            &ui,
                            format!("日志级别：{level}"),
                            Duration::from_millis(2400),
                        );
                    }
                }
                Err(error) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_status_text(error.into());
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        ui.on_open_log_folder(move || {
            if let Err(error) = logger::open_folder() {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_text(error.into());
                }
            }
        });
    }

    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_copy_login_diagnostics(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let copied = media::copy_text(&auth::diagnostic_text(&state));
            set_status_temp(
                &ui,
                if copied {
                    "登录诊断已复制".to_string()
                } else {
                    "复制失败，请检查剪贴板".to_string()
                },
                Duration::from_millis(2200),
            );
        });
    }

    {
        let weak = weak.clone();
        let player = player.clone();
        ui.on_cycle_play_mode(move || {
            let next = player
                .lock()
                .map(|player| player.mode.next())
                .unwrap_or_default();
            if let Some(mode) = set_play_mode(&player, next) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_play_mode_label(mode.label().into());
                    refresh_queue_ui(&ui, &player);
                    set_status_temp(
                        &ui,
                        format!("播放模式：{}", mode.label()),
                        Duration::from_millis(1600),
                    );
                }
            }
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        ui.on_next(move || {
            play_next_manual(
                &runtime,
                &state,
                &weak,
                &audio,
                &player,
                &lyrics,
                &generation,
                &prefs,
            );
        });
    }

    {
        let runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let audio = audio.clone();
        let player = player.clone();
        let lyrics = lyrics.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        ui.on_prev(move || {
            play_prev_manual(
                &runtime,
                &state,
                &weak,
                &audio,
                &player,
                &lyrics,
                &generation,
                &prefs,
            );
        });
    }

    {
        let weak = weak.clone();
        let lyrics_transition = Arc::new(AtomicU64::new(0));
        ui.on_set_lyrics_mode(move |enabled| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let request = lyrics_transition.fetch_add(1, Ordering::Relaxed) + 1;
            if enabled {
                ui.set_lyrics_mode(true);
                ui.set_lyrics_panel_opacity(0.0);
                let handle = ui.as_weak();
                let transition = lyrics_transition.clone();
                Timer::single_shot(Duration::from_millis(16), move || {
                    if transition.load(Ordering::Relaxed) == request {
                        if let Some(ui) = handle.upgrade() {
                            ui.set_lyrics_panel_opacity(1.0);
                        }
                    }
                });
            } else {
                ui.set_lyrics_panel_opacity(0.0);
                let handle = ui.as_weak();
                let transition = lyrics_transition.clone();
                Timer::single_shot(Duration::from_millis(160), move || {
                    if transition.load(Ordering::Relaxed) == request {
                        if let Some(ui) = handle.upgrade() {
                            ui.set_lyrics_mode(false);
                            ui.set_lyrics_panel_opacity(1.0);
                        }
                    }
                });
            }
        });
    }

    {
        let weak = weak.clone();
        let player_anim = player_anim.clone();
        ui.on_open_player(move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_current_title().is_empty() {
                    set_status_temp(
                        &ui,
                        "还没有正在播放的歌曲".to_string(),
                        Duration::from_millis(2400),
                    );
                    return;
                }
                let request = player_anim.fetch_add(1, Ordering::Relaxed) + 1;
                ui.set_queue_open(false);
                ui.set_controls_ready(false);
                ui.set_lyrics_mode(false);
                ui.set_workspace_hidden(false);
                // Let the player layout settle before the clone reads the real
                // cover/control geometry; this keeps the landing pixel-exact.
                ui.set_player_visible(true);
                let fly = ui.as_weak();
                let fly_anim = player_anim.clone();
                Timer::single_shot(Duration::from_millis(32), move || {
                    if fly_anim.load(Ordering::Relaxed) == request {
                        if let Some(ui) = fly.upgrade() {
                            ui.set_cover_flying(true);
                        }
                    }
                });
                let handle = ui.as_weak();
                let anim = player_anim.clone();
                Timer::single_shot(Duration::from_millis(48), move || {
                    if anim.load(Ordering::Relaxed) == request {
                        if let Some(ui) = handle.upgrade() {
                            ui.set_player_open(true);
                        }
                    }
                });
                let settle = ui.as_weak();
                let settle_anim = player_anim.clone();
                Timer::single_shot(Duration::from_millis(450), move || {
                    if settle_anim.load(Ordering::Relaxed) == request {
                        if let Some(ui) = settle.upgrade() {
                            ui.set_cover_flying(false);
                            ui.set_controls_ready(true);
                            ui.set_repaint_nudge(!ui.get_repaint_nudge());
                        }
                    }
                });
                // Once the player is fully opaque, stop laying out/painting the
                // page behind it. This is a large win for software rendering.
                let hide = ui.as_weak();
                let hide_anim = player_anim.clone();
                Timer::single_shot(Duration::from_millis(340), move || {
                    if hide_anim.load(Ordering::Relaxed) == request {
                        if let Some(ui) = hide.upgrade() {
                            if ui.get_player_open() {
                                ui.set_workspace_hidden(true);
                            }
                        }
                    }
                });
                if ui.get_lyric_follow() {
                    ui.set_lyric_scroll_y(ui.get_lyric_target_y());
                }
            }
        });
    }

    {
        let weak = weak.clone();
        let player_anim = player_anim.clone();
        ui.on_close_player(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_seeking(false);
                ui.set_queue_open(false);
                ui.set_workspace_hidden(false);
                let request = player_anim.fetch_add(1, Ordering::Relaxed) + 1;
                if ui.get_lyrics_mode() {
                    ui.set_player_open(false);
                    // This path bumps player_anim and thereby cancels the
                    // open-player settle timer; clear the flying cover layer
                    // here or it stays stacked on the dock forever.
                    ui.set_cover_flying(false);
                    let handle = ui.as_weak();
                    let anim = player_anim.clone();
                    Timer::single_shot(Duration::from_millis(240), move || {
                        if anim.load(Ordering::Relaxed) == request {
                            if let Some(ui) = handle.upgrade() {
                                ui.set_player_visible(false);
                                ui.set_lyrics_mode(false);
                                ui.set_controls_ready(true);
                            }
                        }
                    });
                } else {
                    ui.set_controls_ready(false);
                    ui.set_cover_flying(true);
                    let handle = ui.as_weak();
                    let anim = player_anim.clone();
                    Timer::single_shot(Duration::from_millis(16), move || {
                        if anim.load(Ordering::Relaxed) == request {
                            if let Some(ui) = handle.upgrade() {
                                ui.set_player_open(false);
                            }
                        }
                    });
                    let hide = ui.as_weak();
                    let hide_anim = player_anim.clone();
                    Timer::single_shot(Duration::from_millis(240), move || {
                        if hide_anim.load(Ordering::Relaxed) == request {
                            if let Some(ui) = hide.upgrade() {
                                // The cross-fade is 220ms; removing the panel
                                // now prevents transparent controls from
                                // intercepting clicks after the fade.
                                ui.set_player_visible(false);
                            }
                        }
                    });
                    let settle = ui.as_weak();
                    let settle_anim = player_anim.clone();
                    Timer::single_shot(Duration::from_millis(450), move || {
                        if settle_anim.load(Ordering::Relaxed) == request {
                            if let Some(ui) = settle.upgrade() {
                                ui.set_player_visible(false);
                                ui.set_cover_flying(false);
                                ui.set_lyrics_mode(false);
                                ui.set_controls_ready(true);
                                ui.set_repaint_nudge(!ui.get_repaint_nudge());
                            }
                        }
                    });
                }
            }
        });
    }

    // Player progress + lyric highlight timer.
    {
        let weak = weak.clone();
        let audio = audio.clone();
        let lyrics = lyrics.clone();
        let runtime = runtime.clone();
        let state = state.clone();
        let player = player.clone();
        let generation = generation.clone();
        let prefs = prefs.clone();
        let seek_preview = seek_preview.clone();
        let mut last_audio_error: Option<String> = None;
        let mut hidden_ticks: u32 = 0;
        let mut cover_cache_status_revision = cover_cache::status_revision();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
            let Some(ui) = weak.upgrade() else { return };
            let cover_revision = cover_cache::status_revision();
            if cover_revision != cover_cache_status_revision {
                cover_cache_status_revision = cover_revision;
                let status = cover_cache::status_text();
                if ui.get_cover_cache_status().as_str() != status.as_str() {
                    ui.set_cover_cache_status(status.into());
                }
            }

            match media::take_command() {
                Some(media::MediaCommand::Toggle) => toggle_playback(
                    &runtime,
                    &state,
                    &weak,
                    &audio,
                    &player,
                    &lyrics,
                    &generation,
                    &prefs,
                ),
                Some(media::MediaCommand::Next) => play_next_manual(
                    &runtime,
                    &state,
                    &weak,
                    &audio,
                    &player,
                    &lyrics,
                    &generation,
                    &prefs,
                ),
                Some(media::MediaCommand::Previous) => play_prev_manual(
                    &runtime,
                    &state,
                    &weak,
                    &audio,
                    &player,
                    &lyrics,
                    &generation,
                    &prefs,
                ),
                Some(media::MediaCommand::Seek(value)) => {
                    let value = value.clamp(0.0, ui.get_duration().max(0.01));
                    commit_seek(&audio, &player, &generation, &seek_preview, value);
                    ui.set_progress(value);
                    ui.set_position_text(format_clock(value).into());
                    ui.set_lyric_follow(true);
                }
                None => {}
            }

            let current_token = generation.load(Ordering::Relaxed);
            let snapshot = audio
                .snapshot
                .lock()
                .ok()
                .map(|state| state.clone())
                .unwrap_or_default();
            // A snapshot from a previous generation must never drive the new
            // track's UI. `u64::MAX` is the permanent audio-output error.
            if snapshot.token != current_token && snapshot.token != u64::MAX {
                // Recovery after a startup output failure resets the snapshot
                // to token 0 / error None; clear its message even if a newer
                // request already claimed the current generation.
                if snapshot.token == 0 && snapshot.error.is_none() {
                    if let Some(previous_error) = last_audio_error.take() {
                        if ui.get_status_text().as_str() == previous_error.as_str() {
                            ui.set_status_text("".into());
                        }
                    }
                } else {
                    // A new request is loading; forget the previous error so
                    // an identical error on the new track is shown again.
                    last_audio_error = None;
                }
                return;
            }
            if snapshot.loaded && snapshot.token == current_token {
                // A seek/resume point saved while the track was still loading
                // has now been applied; clear it so a later replay or quality
                // switch cannot reuse the stale value.
                if let Ok(mut player) = player.lock() {
                    player.resume_position = 0.0;
                }
            }
            let seeking = ui.get_seeking();
            let now = Instant::now();
            let mut active_preview: Option<f32> = None;
            if let Ok(mut slot) = seek_preview.lock() {
                if let Some((target, deadline, preview_token, confirm_after)) = *slot {
                    if preview_token != current_token {
                        *slot = None;
                    } else if seeking {
                        active_preview = Some(target);
                    } else if now >= confirm_after
                        && snapshot.loaded
                        && (snapshot.position - target).abs() <= 1.5
                    {
                        *slot = None;
                    } else if now < deadline {
                        active_preview = Some(target);
                    } else {
                        *slot = None;
                    }
                }
            }
            let display_position = active_preview.unwrap_or(snapshot.position);
            let hold_position = seeking || active_preview.is_some();
            set_media_playing(snapshot.playing);
            if snapshot.loaded
                && snapshot.playing
                && snapshot.token == current_token
                && state.account().is_some()
            {
                let report = player
                    .lock()
                    .ok()
                    .and_then(|mut player| take_pending_report(&mut *player, current_token));
                if let Some(report) = report {
                    let report_epoch = state.session_epoch();
                    let report_account = state.account().map(|account| account.user_id);
                    let report_cookies = crate::libnetease::cookie_header();
                    if report_cookies.trim().is_empty()
                        || !cookie_policy::has_auth_cookie(&report_cookies)
                    {
                        logger::log(
                            "debug",
                            "play",
                            &format!(
                                "skip report without auth cookies id={} source={} instance={}",
                                report.track_id, report.source_id, report.instance
                            ),
                        );
                    } else {
                        let report_state = state.clone();
                        runtime.spawn(async move {
                            let mut last_error = String::new();
                            for delay in [0u64, 1_000, 5_000, 30_000] {
                                if delay > 0 {
                                    tokio::time::sleep(Duration::from_millis(delay)).await;
                                }
                                let current_epoch = report_state.session_epoch();
                                let current_account = report_state.account();
                                let expired = auth::session_expired();
                                let target_matches = report_target_matches(
                                    report_epoch,
                                    current_epoch,
                                    report_account.as_deref(),
                                    current_account.as_ref().map(|a| a.user_id.as_str()),
                                    expired,
                                );
                                if !target_matches {
                                    let reason = if expired {
                                        "session expired"
                                    } else if current_epoch != report_epoch {
                                        "session epoch changed"
                                    } else {
                                        "account changed"
                                    };
                                    logger::log(
                                        "info",
                                        "play",
                                        &format!(
                                            "report abandoned id={} source={} instance={} reason={reason}",
                                            report.track_id, report.source_id, report.instance
                                        ),
                                    );
                                    return;
                                }
                                match netease::report_play_start_with_cookies(
                                    &report_state,
                                    &report_cookies,
                                    report.track_id.clone(),
                                    report.source_id.clone(),
                                )
                                .await
                                {
                                    Ok(()) => {
                                        logger::log(
                                            "debug",
                                            "play",
                                            &format!(
                                                "reported id={} source={} instance={}",
                                                report.track_id, report.source_id, report.instance
                                            ),
                                        );
                                        return;
                                    }
                                    Err(error) => {
                                        last_error = error;
                                        logger::log(
                                            "warn",
                                            "play",
                                            &format!(
                                                "report failed id={} attempt: {}",
                                                report.track_id, last_error
                                            ),
                                        );
                                    }
                                }
                            }
                            logger::log(
                                "error",
                                "play",
                                &format!(
                                    "report gave up id={} source={} instance={}: {}",
                                    report.track_id, report.source_id, report.instance, last_error
                                ),
                            );
                        });
                    }
                }
            }
            if ui.get_window_minimized() {
                // Keep media keys and auto-advance working while the window is
                // minimized, but skip the UI/label/lyrics writes that would
                // fault pages back into the working set.
                if snapshot.loaded || snapshot.ended || snapshot.error.is_some() {
                    // Clear the stale loading flag so SMTC play/pause keeps
                    // working after a next/previous while minimized.
                    if ui.get_loading() {
                        ui.set_loading(false);
                    }
                }
                if snapshot.ended {
                    if CURRENT_TRIAL.load(Ordering::Relaxed) {
                        handle_trial_end(&ui, &audio);
                        return;
                    }
                    if !ended_is_natural(&snapshot) {
                        if let Ok(mut snap) = audio.snapshot.lock() {
                            snap.ended = false;
                            snap.loaded = false;
                            snap.playing = false;
                            snap.error =
                                Some("音频数据不完整或解码失败，已停止自动切换下一首".to_string());
                        }
                        return;
                    }
                    if let Ok(mut snap) = audio.snapshot.lock() {
                        snap.ended = false;
                    }
                    play_next_natural(
                        &runtime,
                        &state,
                        &weak,
                        &audio,
                        &player,
                        &lyrics,
                        &generation,
                        &prefs,
                    );
                }
                return;
            }
            if let Some(error) = snapshot.error.clone() {
                if last_audio_error.as_deref() != Some(error.as_str()) {
                    last_audio_error = Some(error.clone());
                    ui.set_status_text(error.into());
                }
                if let Ok(mut slot) = seek_preview.lock() {
                    *slot = None;
                }
                set_media_playing(false);
                ui.set_loading(false);
                ui.set_playing(false);
                return;
            }
            if let Some(previous_error) = last_audio_error.take() {
                if ui.get_status_text().as_str() == previous_error.as_str() {
                    ui.set_status_text("".into());
                }
            }
            let seek_error = audio
                .snapshot
                .lock()
                .ok()
                .and_then(|mut state| state.seek_error.take());
            if let Some(error) = seek_error {
                if let Ok(mut slot) = seek_preview.lock() {
                    *slot = None;
                }
                set_status_temp(&ui, error, Duration::from_millis(3200));
            }
            let player_surface = ui.get_player_open() || ui.get_lyrics_mode();
            if player_surface {
                hidden_ticks = 0;
            } else {
                hidden_ticks = hidden_ticks.wrapping_add(1);
            }
            let live = player_surface || hidden_ticks % 4 == 0;
            if live {
                if snapshot.duration > 0.5 {
                    let current = ui.get_duration();
                    if (current - snapshot.duration).abs() > 0.5 {
                        ui.set_duration(snapshot.duration);
                        ui.set_duration_text(format_clock(snapshot.duration).into());
                    }
                }
                if (snapshot.loaded || snapshot.ended) && !hold_position {
                    let duration = ui.get_duration().max(0.01);
                    ui.set_progress(display_position.min(duration));
                    ui.set_position_text(format_clock(display_position).into());
                }
                if snapshot.loaded {
                    if ui.get_status_text().as_str() == "正在加载音源…" {
                        ui.set_status_text("".into());
                    }
                    ui.set_loading(false);
                } else if snapshot.ended {
                    ui.set_loading(false);
                }
                ui.set_playing(snapshot.playing);
                if snapshot.loaded || snapshot.ended {
                    let index = lyrics
                        .lock()
                        .ok()
                        .and_then(|lines| lyric_index_at(&lines, display_position))
                        .map(|index| index as i32)
                        .unwrap_or(-1);
                    let previous = ui.get_lyric_index();
                    ui.set_lyric_index(index);
                    if index != previous && ui.get_lyric_follow() {
                        ui.set_lyric_scroll_y(ui.get_lyric_target_y());
                    }
                }
            }
            if snapshot.ended {
                if CURRENT_TRIAL.load(Ordering::Relaxed) {
                    handle_trial_end(&ui, &audio);
                    return;
                }
                if !ended_is_natural(&snapshot) {
                    if let Ok(mut snap) = audio.snapshot.lock() {
                        snap.ended = false;
                        snap.loaded = false;
                        snap.playing = false;
                        snap.error =
                            Some("音频数据不完整或解码失败，已停止自动切换下一首".to_string());
                    }
                    set_media_playing(false);
                    ui.set_loading(false);
                    ui.set_playing(false);
                    ui.set_status_text("音频数据不完整或解码失败，已停止自动切换下一首".into());
                    return;
                }
                if let Ok(mut snap) = audio.snapshot.lock() {
                    snap.ended = false;
                }
                play_next_natural(
                    &runtime,
                    &state,
                    &weak,
                    &audio,
                    &player,
                    &lyrics,
                    &generation,
                    &prefs,
                );
            }
        });
        std::mem::forget(timer);
    }

    // Restore session at startup.
    {
        let runtime = runtime.clone();
        let task_runtime = runtime.clone();
        let state = state.clone();
        let weak = weak.clone();
        let catalog = catalog.clone();
        runtime.spawn(async move {
            match auth::auth_status(&state).await {
                auth::SessionStatus::LoggedIn(account) => {
                    update_ui(&weak, move |ui| {
                        ui.set_logged_in(true);
                        ui.set_login_open(false);
                        let initial = initial_for(&account.nickname);
                        ui.set_account_name(account.nickname.into());
                        ui.set_account_id(account.user_id.into());
                        ui.set_account_initial(initial.into());
                    });
                    // Extend MUSIC_U before the first authenticated page
                    // loads, but at most once per 6h so repeated launches do
                    // not hammer the refresh endpoint.
                    let _ = auth::refresh_if_due(&state).await;
                    load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                    load_library(&task_runtime, state.clone(), weak.clone(), catalog);
                }
                auth::SessionStatus::Offline(cached_account) => {
                    let has_cached_account = cached_account.is_some();
                    update_ui(&weak, move |ui| {
                        if let Some(account) = cached_account {
                            ui.set_logged_in(true);
                            let initial = initial_for(&account.nickname);
                            ui.set_account_name(account.nickname.into());
                            ui.set_account_id(account.user_id.into());
                            ui.set_account_initial(initial.into());
                        } else {
                            ui.set_logged_in(false);
                        }
                        ui.set_login_open(false);
                        ui.set_status_text(
                            "网络不可用，正在显示缓存内容；恢复网络后会自动重试".into(),
                        );
                    });
                    load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                    if has_cached_account {
                        load_library(&task_runtime, state.clone(), weak.clone(), catalog);
                    }
                }
                auth::SessionStatus::LoggedOut => {
                    update_ui(&weak, move |ui| {
                        ui.set_login_open(true);
                        ui.set_status_text("请扫码登录，或导入网页版 Cookie".into());
                        ui.invoke_refresh_qr();
                    });
                    // Public recommendations are available without login.
                    load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                }
                auth::SessionStatus::Unknown => {
                    // An epoch change is not a logout. Re-read the in-memory
                    // session first; a heartbeat may already have installed
                    // the account while the restore was finishing.
                    match auth::current_session_status(&state) {
                        auth::SessionStatus::LoggedIn(account) => {
                            update_ui(&weak, move |ui| {
                                ui.set_logged_in(true);
                                ui.set_login_open(false);
                                let initial = initial_for(&account.nickname);
                                ui.set_account_name(account.nickname.into());
                                ui.set_account_id(account.user_id.into());
                                ui.set_account_initial(initial.into());
                                ui.set_status_text("登录状态已恢复".into());
                            });
                            load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                            load_library(&task_runtime, state.clone(), weak.clone(), catalog);
                        }
                        auth::SessionStatus::LoggedOut => {
                            update_ui(&weak, move |ui| {
                                ui.set_login_open(true);
                                ui.set_status_text("登录已过期，请重新扫码".into());
                                ui.invoke_refresh_qr();
                            });
                            load_home(&task_runtime, state.clone(), weak.clone(), catalog.clone());
                        }
                        _ => {
                            update_ui(&weak, move |ui| {
                                ui.set_login_open(false);
                                ui.set_status_text("正在重新检查登录状态…".into());
                            });
                            let state = state.clone();
                            task_runtime.spawn(async move {
                                auth::maintain_session(&state).await;
                            });
                        }
                    }
                }
            }
        });
    }

    ui.on_start_window_drag(|| window_chrome::begin_window_drag());
    window_chrome::install_window_hook();
    media::install_window_hook();
    Timer::single_shot(Duration::from_millis(0), move || {
        log_startup_phase(startup_origin, "event_loop");
    });
    Timer::single_shot(Duration::from_millis(250), move || {
        let started = cover_cache::start_background_reconcile();
        logger::log(
            "info",
            "cover",
            &format!("background reconcile requested started={started}"),
        );
    });
    log_startup_phase(startup_origin, "ui_run");
    let result = ui.run();
    let position = current_position(&audio, &player, &generation);
    save_player(&player, position);
    cover_cache::save_index();
    // Unified exit path: flush any cookie rotation that arrived after the last
    // timer tick. Logout/expiry already cleared persistence_allowed and
    // invalidated the cookie epoch, so this can never write stale cookies back.
    crate::auth::persist_live_cookies();
    if let Err(error) = result {
        logger::log(
            "error",
            "app",
            &format!("UI event loop ended with error: {error}"),
        );
    }
    // The audio, SMTC and window watcher threads are intentionally detached.
    // Exit explicitly so they can never keep the portable exe locked.
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::{
        build_library_view, clear_search_origin, commit_detail_navigation, cover_endpoint_variants,
        cover_url, detail_entry_for_history, detail_header_presentation, detail_response_allowed,
        detail_share_url, empty_library_liked_item, filter_library_playlists,
        filter_library_tracks, home_cover_endpoints, home_preload_endpoints, lyric_cover_endpoint,
        lyric_index_at, lyric_is_long, lyric_item_for_ui, lyric_result_items_for_ui,
        manual_next_index, manual_prev_index, merge_recent, natural_next_index,
        natural_next_is_local_replay, playlist_cover_size, playlist_id_from_input,
        playlist_items_for_ui, playlist_items_with_covers, prev_should_restart, push_search_origin,
        qr_countdown_text, qr_poll_decision, qr_poll_should_continue, qr_retry_delay,
        quality_label, remove_failed_track_and_pick_next, remove_queued_track_by_id,
        report_target_matches, search_back_action, search_entry_action, search_origin_detail_entry,
        search_origin_from_page, send_audio_load, set_queue_source, sync_catalog_detail,
        take_back_target, take_pending_report, take_search_origin, AudioCmd, Catalog, CoverImages,
        DetailEntry, PlayMode, PlayReport, Player, PlaylistTarget, QrPollDecision,
        SearchBackAction, SearchEntryAction, SearchOrigin, TrackAvailability,
    };
    use crate::netease::{ArtistRef, HomeFeed, LyricLine, LyricSearchDto, PlaylistDto, TrackDto};
    use slint::{Rgba8Pixel, SharedPixelBuffer};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    fn lyric(time: f64, text: &str) -> LyricLine {
        LyricLine {
            time,
            text: text.to_string(),
            translation: None,
        }
    }

    #[test]
    fn cover_urls_are_sized_and_distinct_in_the_disk_cache() {
        let source = "https://p1.music.126.net/a.jpg?param=500y500";
        assert_eq!(
            cover_url(source, 256),
            "https://p1.music.126.net/a.jpg?param=256y256"
        );
        assert_eq!(cover_url("", 256), "");
        assert_ne!(
            crate::cover_cache::file_name(&cover_url(source, 256), "png"),
            crate::cover_cache::file_name(&cover_url(source, 500), "png")
        );
        assert_eq!(
            crate::cover_cache::file_name(&cover_url(source, 256), "png"),
            crate::cover_cache::file_name(&cover_url(source, 256), "png")
        );
    }

    #[test]
    fn cover_preload_tries_other_cached_sizes_for_the_same_base() {
        let source = "https://p1.music.126.net/a.jpg";
        let requested = cover_url(source, 256);
        let variants = cover_endpoint_variants(&requested);
        assert_eq!(variants[0], requested);
        assert!(variants.iter().any(|url| url.ends_with("param=500y500")));
        assert!(variants.iter().any(|url| url.ends_with("param=120y120")));
        assert_eq!(cover_endpoint_variants(""), Vec::<String>::new());
    }

    #[test]
    fn home_preload_keeps_the_first_screen_and_defers_recommendations() {
        let recommended = (0..30)
            .map(|index| {
                let mut playlist = test_playlist(&index.to_string(), "p", "c");
                playlist.cover_url = format!("https://p1.music.126.net/{index}.jpg");
                playlist
            })
            .collect::<Vec<_>>();
        let recent = (0..20)
            .map(|index| {
                let mut track = test_track(&index.to_string(), "t", "a");
                track.cover_url = format!("https://p1.music.126.net/r{index}.jpg");
                track
            })
            .collect::<Vec<_>>();
        let feed = HomeFeed {
            recommended,
            feature: None,
            new_songs: Vec::new(),
            daily: Vec::new(),
            recent,
            error: None,
        };
        let sync = home_preload_endpoints(&feed);
        let background = home_cover_endpoints(&feed);
        assert!(
            sync.len() <= 34,
            "first-screen preload grew again: {}",
            sync.len()
        );
        assert!(sync.contains(&cover_url(&feed.recent[7].cover_url, 256)));
        assert!(!sync.contains(&cover_url(&feed.recent[8].cover_url, 256)));
        // Recommendation "更多" covers must not block the home first frame.
        assert!(!sync.contains(&cover_url(&feed.recommended[29].cover_url, 256)));
        assert!(background.contains(&cover_url(&feed.recommended[29].cover_url, 256)));
    }

    #[test]
    fn playlist_search_rows_use_the_shared_list_model() {
        let mut playlist = test_playlist("42", "Road Trip", "Alice");
        playlist.track_count = 17;
        playlist.cover_url = "https://p1.music.126.net/road.jpg".to_string();
        let rows = playlist_items_for_ui(std::slice::from_ref(&playlist));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id.as_str(), "42");
        assert_eq!(rows[0].title.as_str(), "Road Trip");
        assert_eq!(rows[0].meta.as_str(), "Alice · 17 首");

        let endpoint = cover_url(
            &playlist.cover_url,
            playlist_cover_size(PlaylistTarget::Search),
        );
        let mut covers = CoverImages::new();
        covers.insert(endpoint, SharedPixelBuffer::<Rgba8Pixel>::new(1, 1));
        let with_cover = playlist_items_with_covers(&[playlist], PlaylistTarget::Search, &covers);
        assert!(with_cover[0].cover.to_rgba8().is_some());
    }

    #[test]
    fn lyric_search_row_uses_the_album_cover_endpoint() {
        let mut track = test_track("7", "晴天", "周杰伦");
        track.cover_url = "https://p1.music.126.net/cover.jpg".to_string();
        let item = LyricSearchDto {
            track,
            lines: vec!["故事的小黄花".to_string()],
        };
        assert_eq!(
            lyric_cover_endpoint(&item, 0),
            "https://p1.music.126.net/cover.jpg?param=120y120"
        );
        let rows = lyric_result_items_for_ui(&[item]);
        assert_eq!(rows[0].track.id.as_str(), "7");
        assert_eq!(rows[0].lines.as_str(), "故事的小黄花");
    }

    #[test]
    fn search_entry_opens_from_every_page_and_refocuses_on_search() {
        for page in [
            "home",
            "library",
            "detail",
            "recent",
            "recommend",
            "explore",
            "settings",
            "",
        ] {
            assert_eq!(
                search_entry_action(page, false),
                SearchEntryAction::Open,
                "page={page}"
            );
            assert_eq!(
                search_entry_action(page, true),
                SearchEntryAction::Open,
                "page={page}"
            );
        }
        assert_eq!(
            search_entry_action("search", false),
            SearchEntryAction::FocusOnly
        );
        assert_eq!(
            search_entry_action("search", true),
            SearchEntryAction::ClosePlayer
        );
    }

    #[test]
    fn search_back_returns_to_the_page_that_opened_it() {
        for page in [
            "home",
            "library",
            "recent",
            "recommend",
            "explore",
            "settings",
        ] {
            let origin = search_origin_from_page(page, "", "", "", 0.0).unwrap();
            assert_eq!(origin.page, page);
            assert_eq!(
                search_back_action(Some(&origin)),
                SearchBackAction::Page(page.to_string())
            );
        }
        assert_eq!(search_origin_from_page("search", "", "", "", 0.0), None);
        assert_eq!(search_back_action(None), SearchBackAction::Home);
    }

    #[test]
    fn search_back_restores_detail_and_falls_back_for_daily() {
        let playlist = SearchOrigin {
            page: "detail".into(),
            detail_kind: "playlist".into(),
            detail_id: "42".into(),
            detail_origin: "library".into(),
            detail_scroll: 96.0,
        };
        assert_eq!(
            search_back_action(Some(&playlist)),
            SearchBackAction::Detail {
                kind: "playlist".to_string(),
                id: "42".to_string(),
            }
        );
        let restored = search_origin_detail_entry(&playlist).unwrap();
        assert_eq!(restored.origin, "library");
        assert_eq!(restored.scroll, 96.0);
        let daily = SearchOrigin {
            page: "detail".into(),
            detail_kind: "daily".into(),
            detail_id: "daily".into(),
            detail_origin: "home".into(),
            detail_scroll: 0.0,
        };
        assert_eq!(search_back_action(Some(&daily)), SearchBackAction::Home);
        assert!(search_origin_detail_entry(&daily).is_none());
    }

    #[test]
    fn search_origin_stack_restores_nested_details_in_order() {
        let mut stack = Vec::new();
        let outer = search_origin_from_page("detail", "playlist", "10", "library", 320.0).unwrap();
        assert_eq!(outer.detail_origin, "library");
        assert_eq!(outer.detail_scroll, 320.0);
        push_search_origin(&mut stack, Some(outer));

        let inner = search_origin_from_page("detail", "artist", "20", "search", 88.5).unwrap();
        push_search_origin(&mut stack, Some(inner));
        assert_eq!(stack.len(), 2);

        let top = take_search_origin(&mut stack).unwrap();
        assert_eq!(
            search_back_action(Some(&top)),
            SearchBackAction::Detail {
                kind: "artist".to_string(),
                id: "20".to_string(),
            }
        );
        let restored = search_origin_detail_entry(&top).unwrap();
        assert_eq!(restored.kind, "artist");
        assert_eq!(restored.id, "20");
        assert_eq!(restored.origin, "search");
        assert_eq!(restored.scroll, 88.5);

        let below = take_search_origin(&mut stack).unwrap();
        assert_eq!(
            search_back_action(Some(&below)),
            SearchBackAction::Detail {
                kind: "playlist".to_string(),
                id: "10".to_string(),
            }
        );
        let restored = search_origin_detail_entry(&below).unwrap();
        assert_eq!(restored.kind, "playlist");
        assert_eq!(restored.id, "10");
        assert_eq!(restored.origin, "library");
        assert_eq!(restored.scroll, 320.0);
        assert!(take_search_origin(&mut stack).is_none());
        assert_eq!(search_back_action(None), SearchBackAction::Home);
    }

    #[test]
    fn search_origin_page_and_home_paths_clear_the_stack() {
        let mut stack = Vec::new();
        push_search_origin(&mut stack, search_origin_from_page("home", "", "", "", 0.0));
        assert_eq!(stack.len(), 1);
        clear_search_origin(&mut stack);
        assert!(stack.is_empty());
        assert_eq!(search_back_action(stack.last()), SearchBackAction::Home);

        push_search_origin(
            &mut stack,
            search_origin_from_page("library", "", "", "", 0.0),
        );
        push_search_origin(&mut stack, None);
        assert!(stack.is_empty());
    }

    #[test]
    fn queue_modes_advance_and_stop_at_the_right_boundaries() {
        assert_eq!(natural_next_index(3, 5, PlayMode::Sequential), Some(4));
        assert_eq!(natural_next_index(4, 5, PlayMode::Sequential), None);
        assert_eq!(natural_next_index(4, 5, PlayMode::Loop), Some(0));
        assert_eq!(natural_next_index(4, 5, PlayMode::Single), Some(4));
        assert_eq!(natural_next_index(4, 5, PlayMode::Shuffle), Some(0));
        assert_eq!(natural_next_index(4, 1, PlayMode::Sequential), None);
        assert_eq!(natural_next_index(4, 1, PlayMode::Loop), Some(0));
        assert_eq!(natural_next_index(4, 0, PlayMode::Single), None);
    }

    #[test]
    fn natural_single_track_repeat_uses_the_local_cache() {
        assert!(natural_next_is_local_replay(4, 5, PlayMode::Single));
        assert!(natural_next_is_local_replay(0, 1, PlayMode::Loop));
        assert!(natural_next_is_local_replay(0, 1, PlayMode::Shuffle));
        assert!(!natural_next_is_local_replay(4, 5, PlayMode::Loop));
        assert!(!natural_next_is_local_replay(4, 5, PlayMode::Shuffle));
        assert!(!natural_next_is_local_replay(3, 5, PlayMode::Sequential));
        assert!(!natural_next_is_local_replay(4, 5, PlayMode::Sequential));
        assert!(!natural_next_is_local_replay(0, 0, PlayMode::Single));
    }

    #[test]
    fn previous_button_restarts_only_past_three_loaded_seconds() {
        assert!(!prev_should_restart(None));
        assert!(!prev_should_restart(Some(0.0)));
        assert!(!prev_should_restart(Some(3.0)));
        assert!(prev_should_restart(Some(3.1)));
        assert!(prev_should_restart(Some(120.0)));
        assert!(!prev_should_restart(Some(f32::NAN)));
        assert!(!prev_should_restart(Some(f32::INFINITY)));
    }

    #[tokio::test]
    async fn failed_audio_load_send_removes_the_downloaded_cache_file() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "decro-audio-load-send-failure-{}-{unique}.audio",
            std::process::id()
        ));
        std::fs::write(&path, b"decro test audio").expect("create temp audio file");
        let (tx, rx) = std::sync::mpsc::channel::<AudioCmd>();
        drop(rx);
        let result = send_audio_load(tx, path.clone(), 0.0, 1, true).await;
        assert_eq!(result, Err("音频播放器未启动".to_string()));
        assert!(!path.exists(), "failed Load send must remove cached audio");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn manual_next_ignores_single_repeat() {
        assert_eq!(manual_next_index(4, 5, PlayMode::Single), None);
        assert_eq!(manual_next_index(4, 5, PlayMode::Loop), Some(0));
        assert_eq!(manual_next_index(4, 5, PlayMode::Sequential), None);
        assert_eq!(manual_next_index(5, 5, PlayMode::Shuffle), Some(0));
    }

    #[test]
    fn manual_previous_stops_on_first_track_in_sequential_mode() {
        assert_eq!(manual_prev_index(0, 5, PlayMode::Sequential), None);
        assert_eq!(manual_prev_index(0, 5, PlayMode::Single), None);
        assert_eq!(manual_prev_index(0, 5, PlayMode::Loop), Some(4));
        assert_eq!(manual_prev_index(0, 5, PlayMode::Shuffle), Some(4));
        assert_eq!(manual_prev_index(3, 5, PlayMode::Sequential), Some(2));
    }

    #[test]
    fn play_mode_cycles_four_states() {
        let mut mode = PlayMode::Sequential;
        let mut labels = Vec::new();
        for _ in 0..4 {
            labels.push(mode.label());
            mode = mode.next();
        }
        assert_eq!(labels, vec!["顺序", "列表循环", "单曲循环", "随机"]);
        assert_eq!(mode, PlayMode::Sequential);
    }

    #[test]
    fn long_lyrics_keep_their_translation() {
        let screenshot_line = LyricLine {
            time: 1.0,
            text: "It's only gonna hurt too much".to_string(),
            translation: Some("只会伤得太深".to_string()),
        };
        assert!(!lyric_is_long(&screenshot_line.text));
        let item = lyric_item_for_ui(&screenshot_line);
        assert!(!item.long);
        assert_eq!(item.translation.as_str(), "只会伤得太深");

        let long_text = "a".repeat(45);
        assert!(lyric_is_long(&long_text));
        let long_line = LyricLine {
            time: 2.0,
            text: long_text,
            translation: Some("长句译文".to_string()),
        };
        let item = lyric_item_for_ui(&long_line);
        assert!(item.long);
        assert_eq!(item.translation.as_str(), "长句译文");

        assert!(!lyric_is_long(&"好".repeat(22)));
        assert!(lyric_is_long(&"好".repeat(23)));
    }

    #[test]
    fn lyric_index_is_none_before_the_first_line() {
        let lines = vec![lyric(20.0, "first"), lyric(40.0, "second")];
        assert_eq!(lyric_index_at(&lines, 0.0), None);
        assert_eq!(lyric_index_at(&lines, 19.9), None);
        assert_eq!(lyric_index_at(&lines, 20.0), Some(0));
        assert_eq!(lyric_index_at(&lines, 39.0), Some(0));
        assert_eq!(lyric_index_at(&lines, 40.0), Some(1));
        assert_eq!(lyric_index_at(&lines, 99.0), Some(1));
        assert_eq!(lyric_index_at(&[], 1.0), None);
    }

    #[test]
    fn lyric_index_uses_the_last_duplicate_timestamp_and_recomputes_backwards() {
        let lines = vec![
            lyric(10.0, "first"),
            lyric(20.0, "duplicate-a"),
            lyric(20.0, "duplicate-b"),
            lyric(30.0, "last"),
        ];
        assert_eq!(lyric_index_at(&lines, 20.0), Some(2));
        assert_eq!(lyric_index_at(&lines, 25.0), Some(2));
        assert_eq!(lyric_index_at(&lines, 12.0), Some(0));
    }

    #[test]
    fn quality_label_does_not_claim_extreme_for_unknown_levels() {
        assert_eq!(quality_label("hires"), "Hi-Res");
        assert_eq!(quality_label("lossless"), "无损");
        assert_eq!(quality_label("standard"), "标准");
        assert_eq!(quality_label("jymaster"), "未知");
        assert_eq!(quality_label(""), "未知");
    }

    #[test]
    fn playlist_id_accepts_plain_numbers() {
        assert_eq!(playlist_id_from_input("123456").as_deref(), Some("123456"));
    }

    #[test]
    fn playlist_id_accepts_links() {
        assert_eq!(
            playlist_id_from_input("https://music.163.com/#/playlist?id=98765&userid=1").as_deref(),
            Some("98765")
        );
        assert_eq!(
            playlist_id_from_input("https://music.163.com/playlist/45678/").as_deref(),
            Some("45678")
        );
    }

    #[test]
    fn playlist_id_rejects_invalid_text() {
        assert_eq!(playlist_id_from_input("not a playlist"), None);
        assert_eq!(playlist_id_from_input(""), None);
    }

    #[test]
    fn detail_links_are_restricted_to_numeric_ids() {
        assert_eq!(
            detail_share_url("playlist", "123").as_deref(),
            Some("https://music.163.com/#/playlist?id=123")
        );
        assert_eq!(
            detail_share_url("artist", "456").as_deref(),
            Some("https://music.163.com/#/artist?id=456")
        );
        assert_eq!(
            detail_share_url("album", "789").as_deref(),
            Some("https://music.163.com/#/album?id=789")
        );
        assert_eq!(detail_share_url("playlist", ""), None);
        assert_eq!(detail_share_url("playlist", "../evil"), None);
        assert_eq!(
            detail_share_url("daily", "daily").as_deref(),
            Some("https://music.163.com/#/discover/recommend")
        );
    }
    fn test_track(id: &str, name: &str, artist: &str) -> TrackDto {
        TrackDto {
            id: id.to_string(),
            name: name.to_string(),
            artist: artist.to_string(),
            artist_id: "1".to_string(),
            artists: Vec::new(),
            album: String::new(),
            album_id: "2".to_string(),
            duration_ms: 1000,
            cover_url: String::new(),
            fee: 0,
            quality: String::new(),
        }
    }

    fn test_playlist(id: &str, name: &str, creator: &str) -> PlaylistDto {
        PlaylistDto {
            id: id.to_string(),
            name: name.to_string(),
            cover_url: String::new(),
            track_count: 1,
            play_count: 0,
            description: String::new(),
            creator: creator.to_string(),
            special_type: 0,
            update_time: 0,
            subscribed: false,
            tracks: Vec::new(),
        }
    }

    #[test]
    fn library_search_is_case_insensitive_and_supports_multiple_terms() {
        let playlists = vec![
            test_playlist("1", "Road Trip", "Alice"),
            test_playlist("2", "Night Drive", "Bob"),
        ];
        let matched = filter_library_playlists(&playlists, "road alice");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, "1");
        assert!(filter_library_playlists(&playlists, "missing").is_empty());
    }

    #[test]
    fn library_search_matches_track_artist_and_album() {
        let tracks = vec![
            test_track("1", "晴天", "周杰伦"),
            test_track("2", "Yellow", "Coldplay"),
        ];
        let by_artist = filter_library_tracks(&tracks, "周杰伦");
        assert_eq!(by_artist[0].id, "1");
        let by_case = filter_library_tracks(&tracks, "COLDPLAY");
        assert_eq!(by_case[0].id, "2");
        assert!(filter_library_tracks(&tracks, "不存在").is_empty());
    }

    #[test]
    fn library_view_blank_query_shows_full_browse_model() {
        let playlists = vec![
            test_playlist("test-view-1", "Road Trip", "Alice"),
            test_playlist("test-view-2", "Night Drive", "Bob"),
        ];
        let tracks = vec![test_track("test-view-track-1", "晴天", "周杰伦")];
        let view = build_library_view(&playlists, &tracks, "   ", true);
        assert!(!view.search_active);
        assert!(!view.search_empty);
        assert_eq!(view.total, 2);
        assert_eq!(view.common_count, 8);
        assert_eq!(view.playlists.len(), 2);
        assert_eq!(view.tracks.len(), 1);
        assert_eq!(view.tracks[0].id, "test-view-track-1");
    }

    #[test]
    fn library_view_search_filters_sections_and_reports_empty() {
        let playlists = vec![
            test_playlist("test-filter-1", "Road Trip", "Alice"),
            test_playlist("test-filter-2", "Night Drive", "Bob"),
        ];
        let tracks = vec![
            test_track("test-filter-track-1", "晴天", "周杰伦"),
            test_track("test-filter-track-2", "Yellow", "Coldplay"),
        ];
        let by_playlist = build_library_view(&playlists, &tracks, "road", false);
        assert!(by_playlist.search_active);
        assert!(!by_playlist.search_empty);
        assert_eq!(by_playlist.total, 1);
        assert_eq!(by_playlist.common_count, 1);
        assert_eq!(by_playlist.playlists.len(), 1);
        assert_eq!(by_playlist.playlists[0].id, "test-filter-1");
        assert!(by_playlist.tracks.is_empty());

        let by_track = build_library_view(&playlists, &tracks, "coldplay", false);
        assert!(by_track.search_active);
        assert!(!by_track.search_empty);
        assert_eq!(by_track.total, 0);
        assert_eq!(by_track.common_count, 0);
        assert!(by_track.playlists.is_empty());
        assert_eq!(by_track.tracks.len(), 1);
        assert_eq!(by_track.tracks[0].id, "test-filter-track-2");

        let missing = build_library_view(&playlists, &tracks, "missing", false);
        assert!(missing.search_active);
        assert!(missing.search_empty);
        assert_eq!(missing.total, 0);
        assert!(missing.playlists.is_empty());
        assert!(missing.tracks.is_empty());
    }

    #[test]
    fn merge_recent_prefers_latest_local_tracks_in_order() {
        let local = vec![
            test_track("new", "New", "Artist"),
            test_track("old", "Old", "Artist"),
        ];
        let remote = vec![
            test_track("old", "Old", "Artist"),
            test_track("remote", "Remote", "Artist"),
        ];
        let merged = merge_recent(&local, &remote);
        let ids = merged
            .iter()
            .map(|track| track.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["new", "old", "remote"]);
    }

    #[test]
    fn detail_navigation_pushes_current_and_pops_on_back() {
        let history = Arc::new(Mutex::new(Vec::<DetailEntry>::new()));
        let current = DetailEntry {
            kind: "playlist".to_string(),
            id: "1".to_string(),
            origin: "library".to_string(),
            scroll: 42.0,
        };
        commit_detail_navigation(&history, Some(current.clone()), None);
        assert_eq!(history.lock().unwrap().len(), 1);
        commit_detail_navigation(&history, None, Some(&current));
        assert!(history.lock().unwrap().is_empty());
    }

    #[test]
    fn detail_navigation_skips_duplicate_current_target() {
        let history = Arc::new(Mutex::new(Vec::<DetailEntry>::new()));
        let first = DetailEntry {
            kind: "playlist".to_string(),
            id: "1".to_string(),
            origin: "library".to_string(),
            scroll: 12.0,
        };
        commit_detail_navigation(&history, Some(first), None);

        // Retrying/refreshing the detail already on screen must not push a
        // duplicate history level.
        let displayed = DetailEntry {
            kind: "playlist".to_string(),
            id: "2".to_string(),
            origin: "library".to_string(),
            scroll: 40.0,
        };
        let same = detail_entry_for_history(Some(displayed.clone()), "playlist", "2");
        assert!(same.is_none());
        commit_detail_navigation(&history, same, None);
        assert_eq!(history.lock().unwrap().len(), 1);
        assert_eq!(history.lock().unwrap()[0].id, "1");

        // Opening a different detail keeps the existing push behaviour.
        let different = detail_entry_for_history(Some(displayed), "playlist", "3");
        assert_eq!(different.as_ref().unwrap().id, "2");
        commit_detail_navigation(&history, different, None);
        let ids = history
            .lock()
            .unwrap()
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["1", "2"]);
    }

    #[test]
    fn detail_response_requires_latest_generation_and_matching_detail() {
        let generation = AtomicU64::new(0);
        let request = generation.fetch_add(1, Ordering::Relaxed) + 1;
        let current = generation.load(Ordering::Relaxed);
        let previous = DetailEntry {
            kind: "artist".to_string(),
            id: "1".to_string(),
            origin: "home".to_string(),
            scroll: 0.0,
        };
        // First open from a non-detail page is allowed to switch to detail.
        assert!(detail_response_allowed(
            current, request, "home", "", "", "playlist", "42", None, "home"
        ));
        // Refreshing the displayed target is allowed.
        assert!(detail_response_allowed(
            current, request, "detail", "playlist", "42", "playlist", "42", None, "detail"
        ));
        // Opening another detail while the previous one is still visible is
        // allowed because it is the page that started this request.
        assert!(detail_response_allowed(
            current,
            request,
            "detail",
            "artist",
            "1",
            "playlist",
            "42",
            Some(&previous),
            "detail"
        ));
        // Responses for another detail or another page are rejected.
        assert!(!detail_response_allowed(
            current,
            request,
            "detail",
            "artist",
            "42",
            "playlist",
            "42",
            Some(&previous),
            "detail"
        ));
        assert!(!detail_response_allowed(
            current, request, "detail", "playlist", "7", "playlist", "42", None, "detail"
        ));
        assert!(!detail_response_allowed(
            current, request, "library", "", "", "playlist", "42", None, "home"
        ));
        generation.fetch_add(1, Ordering::Relaxed);
        assert!(!detail_response_allowed(
            generation.load(Ordering::Relaxed),
            request,
            "home",
            "playlist",
            "42",
            "playlist",
            "42",
            None,
            "home"
        ));
    }

    #[test]
    fn detail_header_refresh_preserves_scroll_only_for_same_detail() {
        assert_eq!(
            detail_header_presentation("detail", "playlist", "42", "playlist", "42", 180.0, 0.0),
            (true, 180.0)
        );
        assert_eq!(
            detail_header_presentation("detail", "playlist", "41", "playlist", "42", 180.0, 64.0),
            (false, 64.0)
        );
        assert_eq!(
            detail_header_presentation("search", "playlist", "42", "playlist", "42", 180.0, 64.0),
            (false, 64.0)
        );
        assert_eq!(
            detail_header_presentation("detail", "artist", "42", "playlist", "42", 180.0, 64.0),
            (false, 64.0)
        );
    }

    #[test]
    fn cached_detail_hit_synchronizes_catalog_detail() {
        let catalog = Arc::new(Mutex::new(Catalog::default()));
        let tracks = vec![
            test_track("1", "first", "artist"),
            test_track("2", "second", "artist"),
        ];
        sync_catalog_detail(&catalog, &tracks);
        let ids = catalog
            .lock()
            .unwrap()
            .detail
            .iter()
            .map(|track| track.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["1", "2"]);

        sync_catalog_detail(&catalog, &[]);
        assert!(catalog.lock().unwrap().detail.is_empty());
    }

    #[test]
    fn back_target_is_only_consumed_for_the_requested_level() {
        let slot = Arc::new(Mutex::new(Some(DetailEntry {
            kind: "album".to_string(),
            id: "9".to_string(),
            origin: "search".to_string(),
            scroll: 7.0,
        })));
        assert!(take_back_target(&slot, "playlist", "9").is_none());
        assert!(slot.lock().unwrap().is_some());
        assert!(take_back_target(&slot, "album", "9").is_some());
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn qr_state_machine_helpers_are_stable() {
        assert!(qr_poll_should_continue(801));
        assert!(qr_poll_should_continue(802));
        assert!(qr_poll_should_continue(803));
        assert!(!qr_poll_should_continue(800));
        assert_eq!(qr_retry_delay(1).as_secs(), 1);
        assert_eq!(qr_retry_delay(9).as_secs(), 3);
        assert!(qr_countdown_text(42).contains("42"));
    }

    #[test]
    fn qr_poll_committed_login_wins_over_stale_generation() {
        assert_eq!(
            qr_poll_decision(true, false, 800),
            QrPollDecision::ApplyLogin
        );
        assert_eq!(
            qr_poll_decision(true, true, 803),
            QrPollDecision::ApplyLogin
        );
        assert_eq!(qr_poll_decision(false, false, 801), QrPollDecision::Ignore);
        assert_eq!(
            qr_poll_decision(false, true, 801),
            QrPollDecision::UpdateContinue
        );
        assert_eq!(
            qr_poll_decision(false, true, 800),
            QrPollDecision::UpdateStop
        );
    }

    #[test]
    fn empty_library_liked_placeholder_clears_card_identity() {
        let item = empty_library_liked_item();
        assert!(item.id.as_str().is_empty());
        assert!(item.title.as_str().is_empty());
        assert!(item.meta.as_str().is_empty());
        assert!(!item.pinned);
    }

    #[test]
    fn play_report_is_deduplicated_per_instance_and_token() {
        let mut player = Player::default();
        player.pending_report = Some(PlayReport {
            token: 7,
            instance: 1,
            track_id: "100".to_string(),
            source_id: "55".to_string(),
        });
        assert!(take_pending_report(&mut player, 6).is_none());
        assert!(take_pending_report(&mut player, 7).is_some());
        assert!(take_pending_report(&mut player, 7).is_none());
        player.pending_report = Some(PlayReport {
            token: 8,
            instance: 1,
            track_id: "100".to_string(),
            source_id: "55".to_string(),
        });
        assert!(take_pending_report(&mut player, 8).is_none());
    }

    #[test]
    fn play_report_target_must_match_session_epoch_account_and_expiry() {
        assert!(report_target_matches(3, 3, Some("a"), Some("a"), false));
        assert!(report_target_matches(0, 0, None, None, false));
        assert!(!report_target_matches(3, 4, Some("a"), Some("a"), false));
        assert!(!report_target_matches(3, 3, Some("a"), Some("b"), false));
        assert!(!report_target_matches(3, 3, Some("a"), None, false));
        assert!(!report_target_matches(3, 3, None, Some("a"), false));
        assert!(!report_target_matches(3, 3, Some("a"), Some("a"), true));
        assert!(!report_target_matches(0, 0, None, None, true));
    }

    #[test]
    fn artist_links_filter_empty_names_and_fall_back_to_legacy_artist() {
        let mut track = test_track("1", "Song", "Legacy Artist");
        track.artist_id = "legacy-id".to_string();
        track.artists = vec![
            ArtistRef {
                id: "10".to_string(),
                name: "Alice".to_string(),
            },
            ArtistRef {
                id: "11".to_string(),
                name: String::new(),
            },
            ArtistRef {
                id: "12".to_string(),
                name: "Bob".to_string(),
            },
        ];
        assert_eq!(
            super::artist_link_pairs(&track),
            vec![
                ("10".to_string(), "Alice".to_string()),
                ("12".to_string(), "Bob".to_string()),
            ]
        );

        let fallback = test_track("2", "Song", "Legacy Artist");
        assert_eq!(
            super::artist_link_pairs(&fallback),
            vec![("1".to_string(), "Legacy Artist".to_string())]
        );

        let empty = test_track("3", "Song", "");
        assert!(super::artist_link_pairs(&empty).is_empty());
    }

    #[test]
    fn queue_source_uses_real_collection_id_and_sanitizes_non_numeric() {
        let player = Arc::new(Mutex::new(Player::default()));
        set_queue_source(&player, "playlist", "123456");
        assert_eq!(player.lock().unwrap().queue_source.id, "123456");
        set_queue_source(&player, "daily", "daily");
        assert_eq!(player.lock().unwrap().queue_source.id, "0");
    }

    fn queue_ids(tracks: &[TrackDto]) -> Vec<&str> {
        tracks.iter().map(|track| track.id.as_str()).collect()
    }

    #[test]
    fn failed_track_middle_of_sequential_advances_to_next() {
        let mut queue = vec![
            test_track("1", "One", "A"),
            test_track("2", "Two", "A"),
            test_track("3", "Three", "A"),
        ];
        let mut original = queue.clone();
        let picked = remove_failed_track_and_pick_next(
            &mut queue,
            &mut original,
            1,
            PlayMode::Sequential,
            "2",
        );
        let (index, track) = picked.expect("next track");
        assert_eq!(index, 1);
        assert_eq!(track.id, "3");
        assert_eq!(queue_ids(&queue), vec!["1", "3"]);
        assert_eq!(queue_ids(&original), vec!["1", "3"]);
    }

    #[test]
    fn failed_track_end_of_sequential_has_no_next() {
        let mut queue = vec![test_track("1", "One", "A"), test_track("2", "Two", "A")];
        let mut original = queue.clone();
        let picked = remove_failed_track_and_pick_next(
            &mut queue,
            &mut original,
            1,
            PlayMode::Sequential,
            "2",
        );
        assert!(picked.is_none());
        assert_eq!(queue_ids(&queue), vec!["1"]);
        assert_eq!(queue_ids(&original), vec!["1"]);
    }

    #[test]
    fn failed_track_end_wraps_for_repeating_modes() {
        for mode in [PlayMode::Loop, PlayMode::Shuffle, PlayMode::Single] {
            let mut queue = vec![
                test_track("1", "One", "A"),
                test_track("2", "Two", "A"),
                test_track("3", "Three", "A"),
            ];
            let mut original = queue.clone();
            let (index, track) =
                remove_failed_track_and_pick_next(&mut queue, &mut original, 2, mode, "3")
                    .expect("wrap to first");
            assert_eq!(index, 0);
            assert_eq!(track.id, "1");
            assert_eq!(queue_ids(&queue), vec!["1", "2"]);
            assert_eq!(queue_ids(&original), vec!["1", "2"]);
        }
    }

    #[test]
    fn failed_track_shuffle_non_tail_advances() {
        let mut queue = vec![
            test_track("1", "One", "A"),
            test_track("2", "Two", "A"),
            test_track("3", "Three", "A"),
            test_track("4", "Four", "A"),
        ];
        let mut original = queue.clone();
        let (index, track) =
            remove_failed_track_and_pick_next(&mut queue, &mut original, 1, PlayMode::Shuffle, "2")
                .expect("next track");
        assert_eq!(index, 1);
        assert_eq!(track.id, "3");
        assert_eq!(queue_ids(&queue), vec!["1", "3", "4"]);
        assert_eq!(queue_ids(&original), vec!["1", "3", "4"]);
    }

    #[test]
    fn failed_track_with_duplicate_ids_removes_all_copies() {
        let mut queue = vec![
            test_track("a", "A", "X"),
            test_track("b", "B", "X"),
            test_track("a", "A2", "X"),
            test_track("c", "C", "X"),
        ];
        let mut original = queue.clone();
        let (index, track) =
            remove_failed_track_and_pick_next(&mut queue, &mut original, 2, PlayMode::Loop, "a")
                .expect("advance past duplicate");
        assert_eq!(index, 1);
        assert_eq!(track.id, "c");
        assert_eq!(queue_ids(&queue), vec!["b", "c"]);
        assert_eq!(queue_ids(&original), vec!["b", "c"]);
    }

    #[test]
    fn failed_track_when_only_track_remains_returns_none() {
        for mode in [
            PlayMode::Sequential,
            PlayMode::Loop,
            PlayMode::Shuffle,
            PlayMode::Single,
        ] {
            let mut queue = vec![test_track("1", "One", "A")];
            let mut original = queue.clone();
            assert!(
                remove_failed_track_and_pick_next(&mut queue, &mut original, 0, mode, "1")
                    .is_none()
            );
            assert!(queue.is_empty());
            assert!(original.is_empty());
        }
    }

    #[test]
    fn failed_track_empty_queue_returns_none() {
        let mut queue: Vec<TrackDto> = Vec::new();
        let mut original = vec![test_track("1", "One", "A")];
        assert!(remove_failed_track_and_pick_next(
            &mut queue,
            &mut original,
            0,
            PlayMode::Loop,
            "1"
        )
        .is_none());
        assert!(original.is_empty());
    }

    #[test]
    fn failed_track_not_current_cleans_queues_without_advancing() {
        let mut queue = vec![test_track("1", "One", "A"), test_track("2", "Two", "A")];
        let mut original = queue.clone();
        assert!(remove_failed_track_and_pick_next(
            &mut queue,
            &mut original,
            0,
            PlayMode::Loop,
            "2"
        )
        .is_none());
        assert_eq!(queue_ids(&queue), vec!["1"]);
        assert_eq!(queue_ids(&original), vec!["1"]);
    }

    #[test]
    fn queued_track_removal_after_current_keeps_index() {
        let mut queue = vec![
            test_track("1", "One", "A"),
            test_track("2", "Two", "A"),
            test_track("3", "Three", "A"),
        ];
        let mut original = queue.clone();
        let mut index = 0usize;
        assert!(remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            Some("1"),
            "2"
        ));
        assert_eq!(index, 0);
        assert_eq!(queue_ids(&queue), vec!["1", "3"]);
        assert_eq!(queue_ids(&original), vec!["1", "3"]);
    }

    #[test]
    fn queued_track_removal_before_current_keeps_same_current() {
        let mut queue = vec![
            test_track("1", "One", "A"),
            test_track("2", "Two", "A"),
            test_track("3", "Three", "A"),
        ];
        let mut original = queue.clone();
        let mut index = 2usize;
        assert!(remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            Some("3"),
            "1"
        ));
        assert_eq!(index, 1);
        assert_eq!(queue[index].id, "3");
        assert_eq!(queue_ids(&queue), vec!["2", "3"]);
        assert_eq!(queue_ids(&original), vec!["2", "3"]);
    }

    #[test]
    fn queued_track_removal_never_touches_current() {
        let mut queue = vec![test_track("1", "One", "A"), test_track("2", "Two", "A")];
        let mut original = queue.clone();
        let mut index = 0usize;
        assert!(!remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            Some("1"),
            "1"
        ));
        assert_eq!(queue_ids(&queue), vec!["1", "2"]);
        assert_eq!(queue_ids(&original), vec!["1", "2"]);

        let mut index = 1usize;
        assert!(!remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            None,
            "2"
        ));
        assert_eq!(queue_ids(&queue), vec!["1", "2"]);
        assert_eq!(index, 1);
    }

    #[test]
    fn queued_track_removal_deletes_all_duplicates() {
        let mut queue = vec![
            test_track("a", "A", "X"),
            test_track("b", "B", "X"),
            test_track("a", "A2", "X"),
            test_track("c", "C", "X"),
        ];
        let mut original = queue.clone();
        let mut index = 3usize;
        assert!(remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            Some("c"),
            "a"
        ));
        assert_eq!(index, 1);
        assert_eq!(queue[index].id, "c");
        assert_eq!(queue_ids(&queue), vec!["b", "c"]);
        assert_eq!(queue_ids(&original), vec!["b", "c"]);
    }

    #[test]
    fn queued_track_removal_empty_queue_resets_index_and_reports_changes() {
        let mut queue = vec![test_track("1", "One", "A")];
        let mut original = queue.clone();
        let mut index = 3usize;
        assert!(remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            Some("other"),
            "1"
        ));
        assert!(queue.is_empty());
        assert!(original.is_empty());
        assert_eq!(index, 0);

        let mut queue = vec![test_track("1", "One", "A"), test_track("2", "Two", "A")];
        let mut original = queue.clone();
        let mut index = 0usize;
        assert!(!remove_queued_track_by_id(
            &mut queue,
            &mut original,
            &mut index,
            Some("1"),
            "missing"
        ));
        assert_eq!(queue_ids(&queue), vec!["1", "2"]);
        assert_eq!(index, 0);
    }

    #[test]
    fn track_availability_registry_tracks_states_without_global_state() {
        let mut availability = TrackAvailability::default();
        assert!(!availability.is_unavailable("1"));

        assert!(availability.begin_check("1"));
        assert!(!availability.begin_check("1"));
        availability.mark_available("1");
        assert!(!availability.checking.contains("1"));
        assert!(availability.checked.contains("1"));
        assert!(!availability.begin_check("1"));
        assert!(!availability.is_unavailable("1"));

        assert!(availability.begin_check("2"));
        assert!(availability.mark_unavailable("2"));
        assert!(!availability.mark_unavailable("2"));
        assert!(!availability.checking.contains("2"));
        assert!(availability.is_unavailable("2"));
        assert!(!availability.begin_check("2"));

        assert!(availability.begin_check("3"));
        assert!(availability.mark_unavailable("3"));
        assert!(!availability.checking.contains("3"));

        assert!(availability.begin_check("4"));
        availability.finish_check_unknown("4");
        assert!(!availability.checking.contains("4"));
        assert!(!availability.is_unavailable("4"));
        assert!(availability.begin_check("4"));
    }
}
