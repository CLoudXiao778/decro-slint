use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

fn data_dir_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe_data) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|parent| parent.join("data")))
    {
        candidates.push(exe_data);
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        candidates.push(local_app_data.join("decro-slint").join("data"));
    } else {
        candidates.push(std::env::temp_dir().join("decro-slint-data"));
    }
    let temp_fallback = std::env::temp_dir().join("decro-slint").join("data");
    if !candidates.contains(&temp_fallback) {
        candidates.push(temp_fallback);
    }
    candidates
}

fn probe_writable_dir(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(
        ".decro-slint-write-probe-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    if fs::write(&probe, b"probe").is_err() {
        let _ = fs::remove_file(&probe);
        return false;
    }
    let _ = fs::remove_file(&probe);
    true
}

fn select_writable_data_dir(candidates: &[PathBuf]) -> PathBuf {
    for candidate in candidates {
        if probe_writable_dir(candidate) {
            return candidate.clone();
        }
    }
    candidates
        .last()
        .cloned()
        .unwrap_or_else(|| std::env::temp_dir().join("decro-slint-data"))
}

pub fn data_dir() -> PathBuf {
    static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
    DATA_DIR
        .get_or_init(|| select_writable_data_dir(&data_dir_candidates()))
        .clone()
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

fn clean_dir_older_than(dir: &Path, cutoff: SystemTime) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta
                .modified()
                .map(|modified| modified < cutoff)
                .unwrap_or(false)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Remove leftovers from a previous run. Called on a background thread at
/// startup; files created after `cutoff` (the process start time) are kept so
/// the cleanup can never delete audio downloaded by the current session.
pub fn clean_audio_cache_older_than(cutoff: SystemTime) {
    let dir = audio_cache_dir();
    clean_dir_older_than(&dir, cutoff);
}

/// Convenience wrapper that cleans everything already present. Startup uses
/// [`clean_audio_cache_older_than`] with the process start time instead.
#[allow(dead_code)]
pub fn clean_audio_cache() {
    clean_audio_cache_older_than(SystemTime::now());
}

#[cfg(test)]
mod tests {
    use super::{clean_dir_older_than, probe_writable_dir, select_writable_data_dir};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    fn temp_test_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "decro-slint-paths-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ))
    }

    #[test]
    fn writable_candidate_is_created_and_probe_removed() {
        let dir = temp_test_dir("writable");
        let chosen = select_writable_data_dir(std::slice::from_ref(&dir));
        assert_eq!(chosen, dir);
        let is_dir = dir.is_dir();
        let entries = fs::read_dir(&dir)
            .map(|entries| entries.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);
        assert!(is_dir);
        assert!(entries.is_empty());
    }

    #[test]
    fn blocked_candidate_falls_back_to_next_writable_candidate() {
        let root = temp_test_dir("fallback");
        fs::create_dir_all(&root).unwrap();
        let blocker = root.join("not-a-dir");
        fs::write(&blocker, b"file").unwrap();
        let blocked = blocker.join("data");
        let writable = root.join("writable-data");
        let chosen = select_writable_data_dir(&[blocked.clone(), writable.clone()]);
        let blocked_exists = blocker.exists();
        let blocked_data_exists = blocked.exists();
        let writable_is_dir = writable.is_dir();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chosen, writable);
        assert!(blocked_exists);
        assert!(!blocked_data_exists);
        assert!(writable_is_dir);
    }

    #[test]
    fn all_candidates_failing_returns_last_candidate() {
        let root = temp_test_dir("all-fail");
        fs::create_dir_all(&root).unwrap();
        let blocker = root.join("not-a-dir");
        fs::write(&blocker, b"file").unwrap();
        let first = blocker.join("data-1");
        let second = blocker.join("data-2");
        let chosen = select_writable_data_dir(&[first, second.clone()]);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(chosen, second);
    }

    #[test]
    fn probe_rejects_existing_regular_file() {
        let root = temp_test_dir("probe-file");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("data");
        fs::write(&path, b"file").unwrap();
        let writable = probe_writable_dir(&path);
        let _ = fs::remove_dir_all(&root);
        assert!(!writable);
    }

    #[test]
    fn audio_cache_cleanup_only_removes_files_older_than_cutoff() {
        let dir = temp_test_dir("audio-clean");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("1-1.audio");
        fs::write(&file, b"audio").unwrap();
        let past = SystemTime::now() - Duration::from_secs(3600);
        let future = SystemTime::now() + Duration::from_secs(3600);
        clean_dir_older_than(&dir, past);
        assert!(file.exists());
        clean_dir_older_than(&dir, future);
        assert!(!file.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
