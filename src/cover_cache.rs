//! Persistent on-disk cover cache.
//!
//! Images are stored in `data/covers/` under a hash of their sized URL. The
//! index remembers how often and how recently each file was used so the cache
//! can stay under a configurable byte limit. Eviction scores a file as
//! `uses × 1 day − age`, so a rarely used image that has not been opened for a
//! long time goes first, while a genuinely popular cover survives.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths;

pub const DEFAULT_LIMIT_MB: u64 = 256;
pub const LIMIT_OPTIONS_MB: [u64; 5] = [128, 256, 512, 1024, 2048];
pub const EVICT_TARGET_PERCENT: u64 = 90;

const MIB: u64 = 1024 * 1024;
const INDEX_VERSION: u32 = 1;
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

static LIMIT_BYTES: AtomicU64 = AtomicU64::new(DEFAULT_LIMIT_MB * MIB);
static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
static PROTECTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static CURRENT: OnceLock<Mutex<Option<String>>> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverEntry {
    pub file: String,
    pub size: u64,
    pub last_used: u64,
    pub uses: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexFile {
    #[serde(default = "index_version")]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, CoverEntry>,
}

fn index_version() -> u32 {
    INDEX_VERSION
}

#[derive(Clone, Debug, Default)]
struct CoverIndex {
    entries: BTreeMap<String, CoverEntry>,
}

impl CoverIndex {
    fn total_bytes(&self) -> u64 {
        self.entries.values().map(|entry| entry.size).sum()
    }

    fn hit(&mut self, key: &str, now: u64) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        entry.uses = entry.uses.saturating_add(1);
        entry.last_used = now;
        true
    }

    fn insert(&mut self, key: &str, file: &str, size: u64, now: u64) {
        // A file can still be indexed under the synthetic `file:` key left by
        // the startup scan when the URL was not known yet.
        self.entries
            .retain(|other, entry| other.as_str() == key || entry.file.as_str() != file);
        let entry = self
            .entries
            .entry(key.to_string())
            .or_insert_with(|| CoverEntry {
                file: file.to_string(),
                size,
                last_used: now,
                // A freshly downloaded cover is about to be displayed. Keeping
                // one extra "use" makes it slightly less attractive to the
                // first eviction pass than a stale one-off file.
                uses: 2,
            });
        entry.file = file.to_string();
        entry.size = size;
        entry.last_used = now;
    }

    /// Remove the lowest-scoring files first until the cache is at or below
    /// `EVICT_TARGET_PERCENT` of the limit.
    ///
    /// Score = uses × 1 day − age. One use is worth roughly one day of
    /// recency, so an old file with a few uses can lose to a recently opened
    /// one, while a genuinely hot file survives. The oldest file wins ties.
    fn evict_to(
        &mut self,
        limit: u64,
        protected: &HashSet<String>,
        now: u64,
    ) -> Vec<(String, String)> {
        let mut removed = Vec::new();
        if limit == 0 || self.total_bytes() <= limit {
            return removed;
        }
        let target = limit.saturating_mul(EVICT_TARGET_PERCENT) / 100;
        let mut candidates: Vec<(String, CoverEntry)> = self
            .entries
            .iter()
            .filter(|(key, _)| !protected.contains(*key))
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect();
        candidates.sort_by(|a, b| {
            let score = |entry: &CoverEntry| {
                entry.uses as i128 * 86_400 - now.saturating_sub(entry.last_used) as i128
            };
            score(&a.1)
                .cmp(&score(&b.1))
                .then_with(|| a.1.last_used.cmp(&b.1.last_used))
                .then_with(|| a.0.cmp(&b.0))
        });
        let mut total = self.total_bytes();
        for (key, entry) in candidates {
            if total <= target {
                break;
            }
            self.entries.remove(&key);
            total = total.saturating_sub(entry.size);
            removed.push((key, entry.file));
        }
        removed
    }
}

struct Store {
    loaded: bool,
    dirty: bool,
    index: CoverIndex,
    last_save: Instant,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            loaded: false,
            dirty: false,
            index: CoverIndex::default(),
            last_save: Instant::now(),
        }
    }
}

fn store() -> &'static Mutex<Store> {
    STORE.get_or_init(|| Mutex::new(Store::default()))
}

fn protected_set() -> &'static Mutex<HashSet<String>> {
    PROTECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn current_set() -> &'static Mutex<Option<String>> {
    CURRENT.get_or_init(|| Mutex::new(None))
}

fn index_path() -> PathBuf {
    paths::data_dir().join("cover-cache.json")
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn hash_url(url: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    hasher.finish()
}

/// File name used for a sized cover URL. The extension follows the response
/// bytes, so callers can pass `jpg` or `png`.
pub fn file_name(url: &str, extension: &str) -> String {
    format!("{:016x}.{extension}", hash_url(url))
}

pub fn normalize_limit_mb(value: u64) -> u64 {
    if LIMIT_OPTIONS_MB.contains(&value) {
        value
    } else {
        DEFAULT_LIMIT_MB
    }
}

/// Settings may be missing (fresh install) or hold a value written by a newer
/// build. Both fall back to the default instead of creating an unbounded cache.
pub fn limit_from_setting(value: Option<u64>) -> u64 {
    normalize_limit_mb(value.unwrap_or(DEFAULT_LIMIT_MB))
}

pub fn set_limit_mb(value: u64) -> u64 {
    let value = normalize_limit_mb(value);
    LIMIT_BYTES.store(value * MIB, Ordering::Relaxed);
    value
}

pub fn limit_mb() -> u64 {
    LIMIT_BYTES.load(Ordering::Relaxed) / MIB
}

fn limit_bytes() -> u64 {
    LIMIT_BYTES.load(Ordering::Relaxed)
}

pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 MB".to_string();
    }
    if bytes < MIB {
        return format!("{} KB", bytes.saturating_add(1023) / 1024);
    }
    let mb = bytes as f64 / MIB as f64;
    if mb >= 99.95 {
        format!("{mb:.0} MB")
    } else {
        format!("{mb:.1} MB")
    }
}

pub fn status_text() -> String {
    format!(
        "{} / {}",
        format_size(usage_bytes()),
        format_size(limit_bytes())
    )
}

fn usage_bytes() -> u64 {
    let mut store = match store().lock() {
        Ok(store) => store,
        Err(_) => return 0,
    };
    ensure_loaded(&mut store);
    store.index.total_bytes()
}

fn read_index() -> CoverIndex {
    let file = match fs::read_to_string(index_path())
        .ok()
        .and_then(|text| serde_json::from_str::<IndexFile>(&text).ok())
    {
        Some(file) if file.version == INDEX_VERSION => CoverIndex {
            entries: file.entries,
        },
        _ => CoverIndex::default(),
    };
    file
}

fn write_index(index: &CoverIndex) -> bool {
    let payload = IndexFile {
        version: INDEX_VERSION,
        entries: index.entries.clone(),
    };
    let Ok(text) = serde_json::to_string(&payload) else {
        return false;
    };
    let path = index_path();
    let temporary = path.with_extension(format!("json.tmp.{}", rand::random::<u64>()));
    if let Err(error) = fs::write(&temporary, text.as_bytes()) {
        let _ = fs::remove_file(&temporary);
        crate::logger::log(
            "warn",
            "cover",
            &format!("cover index write failed: {error}"),
        );
        return false;
    }
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        return false;
    }
    true
}

fn is_cover_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|value| value.to_str()),
        Some("jpg") | Some("png")
    )
}

/// Check the file header before trusting the index. A truncated or otherwise
/// corrupt cache entry is removed and downloaded again.
pub fn file_is_valid(path: &Path) -> bool {
    if path.metadata().map(|meta| meta.len()).unwrap_or(0) < 8 {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    header.starts_with(&[0xFF, 0xD8, 0xFF]) || header.starts_with(b"\x89PNG\r\n\x1a\n")
}

fn protected_keys() -> HashSet<String> {
    let mut keys = protected_set()
        .lock()
        .map(|keys| keys.clone())
        .unwrap_or_default();
    if let Some(current) = current_set()
        .lock()
        .ok()
        .and_then(|current| current.clone())
    {
        keys.insert(current);
    }
    keys
}

fn evict_locked(store: &mut Store) -> Vec<(String, String)> {
    let protected = protected_keys();
    let removed = store
        .index
        .evict_to(limit_bytes(), &protected, now_seconds());
    if !removed.is_empty() {
        store.dirty = true;
    }
    removed
}

fn remove_files(removed: Vec<(String, String)>) {
    let dir = paths::cover_dir();
    for (_, file) in removed {
        let _ = fs::remove_file(dir.join(file));
    }
}

fn save_now(store: &mut Store) {
    if write_index(&store.index) {
        store.dirty = false;
        store.last_save = Instant::now();
    }
}

fn maybe_save(store: &mut Store) {
    if store.dirty && store.last_save.elapsed() >= SAVE_INTERVAL {
        save_now(store);
    }
}

fn ensure_loaded(store: &mut Store) {
    if store.loaded {
        return;
    }
    store.loaded = true;
    let mut index = read_index();
    let dir = paths::cover_dir();
    let mut found = HashSet::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !is_cover_file(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if !file_is_valid(&path) {
                let _ = fs::remove_file(&path);
                continue;
            }
            found.insert(name.to_string());
            let existing_key = index
                .entries
                .iter()
                .find(|(_, entry)| entry.file == name)
                .map(|(key, _)| key.clone());
            if let Some(key) = existing_key {
                if let Some(existing) = index.entries.get_mut(&key) {
                    existing.size = meta.len();
                }
            } else {
                let available = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs())
                    .unwrap_or_else(now_seconds);
                index.entries.insert(
                    format!("file:{name}"),
                    CoverEntry {
                        file: name.to_string(),
                        size: meta.len(),
                        last_used: available,
                        uses: 1,
                    },
                );
            }
        }
    }
    index.entries.retain(|_, entry| found.contains(&entry.file));
    store.index = index;
    store.dirty = true;
    let removed = evict_locked(store);
    save_now(store);
    remove_files(removed);
}

/// Load the index, reconcile it with the files on disk and enforce the limit.
/// Call once at startup before rendering cover-bearing pages.
pub fn init(limit: u64) {
    set_limit_mb(limit);
    let dir = paths::cover_dir();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".tmp"))
            {
                let _ = fs::remove_file(path);
            }
        }
    }
    let mut store = match store().lock() {
        Ok(store) => store,
        Err(_) => return,
    };
    ensure_loaded(&mut store);
    let removed = evict_locked(&mut store);
    save_now(&mut store);
    drop(store);
    remove_files(removed);
}

/// Look up a sized cover URL. A legacy file written by an older version is
/// adopted into the index on first use so upgrades keep their covers.
pub fn cached_path(url: &str) -> Option<PathBuf> {
    if url.is_empty() {
        return None;
    }
    let dir = paths::cover_dir();
    let mut store = match store().lock() {
        Ok(store) => store,
        Err(_) => return None,
    };
    ensure_loaded(&mut store);
    let known = store.index.entries.get(url).cloned();
    if let Some(entry) = known {
        let path = dir.join(&entry.file);
        if file_is_valid(&path) {
            store.index.hit(url, now_seconds());
            store.dirty = true;
            maybe_save(&mut store);
            return Some(path);
        }
        store.index.entries.remove(url);
        store.dirty = true;
        let _ = fs::remove_file(&path);
    }
    let base = format!("{:016x}", hash_url(url));
    for extension in ["jpg", "png"] {
        let file = format!("{base}.{extension}");
        let path = dir.join(&file);
        if file_is_valid(&path) {
            let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            store.index.insert(url, &file, size, now_seconds());
            store.dirty = true;
            maybe_save(&mut store);
            return Some(path);
        }
    }
    None
}

/// Record a successfully written file and run eviction when the limit is
/// exceeded. The newly written key is protected for this pass so it cannot be
/// selected as its own eviction victim.
pub fn remember(url: &str, file: &str, size: u64) {
    if url.is_empty() || file.is_empty() {
        return;
    }
    let removed = {
        let mut store = match store().lock() {
            Ok(store) => store,
            Err(_) => return,
        };
        ensure_loaded(&mut store);
        let mut protected = protected_keys();
        protected.insert(url.to_string());
        let now = now_seconds();
        store.index.insert(url, file, size, now);
        store.dirty = true;
        let removed = store.index.evict_to(limit_bytes(), &protected, now);
        if !removed.is_empty() {
            store.dirty = true;
        }
        save_now(&mut store);
        removed
    };
    remove_files(removed);
}

/// Drop a cache file whose header claimed an image but which the decoder could
/// not read. The next request downloads it again instead of decoding the same
/// corrupt bytes forever.
pub fn forget_path(path: &Path) {
    let Some(name) = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
    else {
        return;
    };
    {
        let mut store = match store().lock() {
            Ok(store) => store,
            Err(_) => return,
        };
        ensure_loaded(&mut store);
        store
            .index
            .entries
            .retain(|_, entry| entry.file.as_str() != name.as_str());
        store.dirty = true;
        save_now(&mut store);
    }
    let _ = fs::remove_file(path);
}

/// Delete every cached cover and return the number of bytes that were freed.
/// Slint images already decoded into the UI are unaffected.
pub fn clear() -> u64 {
    let dir = paths::cover_dir();
    let mut files = HashSet::new();
    let mut freed = 0u64;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_cover_file(&path) {
                continue;
            }
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                files.insert(name.to_string());
                freed = freed.saturating_add(size);
            }
        }
    }
    {
        let mut store = match store().lock() {
            Ok(store) => store,
            Err(_) => return 0,
        };
        store.loaded = true;
        store.index = CoverIndex::default();
        store.dirty = false;
        save_now(&mut store);
    }
    for file in files {
        let _ = fs::remove_file(dir.join(file));
    }
    freed
}

/// Evict down to the target percentage after the limit changed.
pub fn evict_now() {
    let removed = {
        let mut store = match store().lock() {
            Ok(store) => store,
            Err(_) => return,
        };
        ensure_loaded(&mut store);
        let removed = evict_locked(&mut store);
        save_now(&mut store);
        removed
    };
    remove_files(removed);
}

pub fn save_index() {
    if let Ok(mut store) = store().lock() {
        if store.loaded {
            save_now(&mut store);
        }
    }
}

/// Covers that belong to the page currently on screen.
pub fn protect_page(urls: impl IntoIterator<Item = String>) {
    if let Ok(mut protected) = protected_set().lock() {
        protected.clear();
        protected.extend(urls.into_iter().filter(|url| !url.is_empty()));
    }
}

/// The dock / now-playing cover is protected independently of page switches.
pub fn protect_current(url: Option<String>) {
    if let Ok(mut current) = current_set().lock() {
        *current = url.filter(|url| !url.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::{
        file_name, format_size, limit_from_setting, normalize_limit_mb, CoverEntry, CoverIndex,
        IndexFile, EVICT_TARGET_PERCENT, INDEX_VERSION, LIMIT_OPTIONS_MB,
    };
    use std::collections::{BTreeMap, HashSet};

    fn entry(file: &str, size: u64, uses: u64, last_used: u64) -> CoverEntry {
        CoverEntry {
            file: file.to_string(),
            size,
            last_used,
            uses,
        }
    }

    fn index(entries: &[(&str, CoverEntry)]) -> CoverIndex {
        CoverIndex {
            entries: entries
                .iter()
                .map(|(key, entry)| (key.to_string(), entry.clone()))
                .collect(),
        }
    }

    #[test]
    fn limit_defaults_for_missing_or_invalid_values() {
        assert_eq!(normalize_limit_mb(0), 256);
        assert_eq!(normalize_limit_mb(300), 256);
        assert_eq!(normalize_limit_mb(999_999), 256);
        assert_eq!(limit_from_setting(None), 256);
        assert_eq!(limit_from_setting(Some(300)), 256);
        assert_eq!(limit_from_setting(Some(512)), 512);
        for value in LIMIT_OPTIONS_MB {
            assert_eq!(normalize_limit_mb(value), value);
        }
    }

    #[test]
    fn persisted_index_restores_usage_counts() {
        let mut entries = BTreeMap::new();
        entries.insert("cover".to_string(), entry("cover.png", 123, 7, 456));
        let file = IndexFile {
            version: INDEX_VERSION,
            entries,
        };
        let text = serde_json::to_string(&file).unwrap();
        let restored: IndexFile = serde_json::from_str(&text).unwrap();
        assert_eq!(restored.version, INDEX_VERSION);
        assert_eq!(restored.entries["cover"], entry("cover.png", 123, 7, 456));
    }

    #[test]
    fn eviction_prefers_fewer_uses_then_older_access() {
        let mut index = index(&[
            ("hot", entry("hot.jpg", 400, 8, 100)),
            ("rare-new", entry("rare-new.jpg", 400, 1, 900)),
            ("rare-old", entry("rare-old.jpg", 400, 1, 100)),
            ("warm", entry("warm.jpg", 400, 3, 50)),
        ]);
        let removed = index.evict_to(1000, &HashSet::new(), 1000);
        let files: Vec<&str> = removed.iter().map(|(_, file)| file.as_str()).collect();
        assert_eq!(files, vec!["rare-old.jpg", "rare-new.jpg"]);
        assert_eq!(index.total_bytes(), 800);
    }

    #[test]
    fn eviction_stops_at_ninety_percent_of_the_limit() {
        let mut index = index(&[
            ("a", entry("a.jpg", 1000, 1, 10)),
            ("b", entry("b.jpg", 1000, 2, 20)),
            ("c", entry("c.jpg", 1000, 3, 30)),
        ]);
        let removed = index.evict_to(2500, &HashSet::new(), 1000);
        assert_eq!(removed.len(), 1);
        assert_eq!(index.total_bytes(), 2000);
        assert!(index.total_bytes() <= 2500 * EVICT_TARGET_PERCENT / 100);
    }

    #[test]
    fn protected_entries_are_never_evicted() {
        let mut index = index(&[
            ("visible", entry("visible.jpg", 800, 1, 10)),
            ("stale", entry("stale.jpg", 800, 9, 900)),
        ]);
        let protected: HashSet<String> = ["visible".to_string()].into_iter().collect();
        let removed = index.evict_to(1000, &protected, 1000);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, "stale");
        assert!(index.entries.contains_key("visible"));
    }

    #[test]
    fn a_very_old_popular_file_loses_to_a_recent_one() {
        let now = 200 * 86_400;
        let mut index = index(&[
            ("old-hot", entry("old-hot.jpg", 800, 100, 0)),
            ("new-rare", entry("new-rare.jpg", 800, 2, now)),
        ]);
        let removed = index.evict_to(1000, &HashSet::new(), now);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, "old-hot");
    }

    #[test]
    fn hit_updates_usage_and_recency() {
        let mut index = index(&[("a", entry("a.jpg", 100, 2, 10))]);
        assert!(index.hit("a", 99));
        assert_eq!(index.entries["a"].uses, 3);
        assert_eq!(index.entries["a"].last_used, 99);
        assert!(!index.hit("missing", 100));
    }

    #[test]
    fn insert_replaces_legacy_orphan_for_same_file() {
        let mut index = index(&[("file:a.jpg", entry("a.jpg", 100, 1, 10))]);
        index.insert("https://example/a.jpg?param=256y256", "a.jpg", 120, 20);
        assert_eq!(index.entries.len(), 1);
        assert_eq!(
            index.entries["https://example/a.jpg?param=256y256"].size,
            120
        );
    }

    #[test]
    fn file_names_are_stable_and_size_specific() {
        let small = "https://p1.music.126.net/a.jpg?param=256y256";
        let large = "https://p1.music.126.net/a.jpg?param=500y500";
        assert_eq!(file_name(small, "png"), file_name(small, "png"));
        assert_ne!(file_name(small, "png"), file_name(large, "png"));
        assert!(file_name(small, "png").ends_with(".png"));
    }

    #[test]
    fn size_text_is_compact() {
        assert_eq!(format_size(0), "0 MB");
        assert_eq!(format_size(1024), "1 KB");
        assert_eq!(format_size(512 * 1024), "512 KB");
        assert_eq!(format_size(256 * 1024 * 1024), "256 MB");
    }
}
