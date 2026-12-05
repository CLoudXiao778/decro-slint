use std::fs;
use std::path::PathBuf;

pub fn data_dir() -> PathBuf {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|parent| parent.join("data")))
        .unwrap_or_else(|| std::env::temp_dir().join("decro-slint-data"));
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn auth_path() -> PathBuf {
    data_dir().join("netease-auth.bin")
}

/// Non-secret account profile cache, used to render the offline UI before the
/// network answers. Cookies remain in the DPAPI-protected file above.
pub fn account_cache_path() -> PathBuf {
    data_dir().join("account.json")
}

pub fn log_dir() -> PathBuf {
    data_dir().join("logs")
}

pub fn cover_dir() -> PathBuf {
    let dir = data_dir().join("covers");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Temporary, per-play audio files. Streaming the source to disk keeps the
/// memory footprint independent of the track length (important for Hi-Res).
pub fn audio_cache_dir() -> PathBuf {
    let dir = data_dir().join("audio-cache");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Remove leftovers from a previous run. Called once at startup before any
/// playback begins; files of the current session are deleted track-by-track.
pub fn clean_audio_cache() {
    let dir = audio_cache_dir();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
}
