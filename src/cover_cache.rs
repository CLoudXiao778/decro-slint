//! Persistent on-disk cover cache.
//!
//! Images are stored in `data/covers/` under a hash of their sized URL. The
//! index remembers how often and how recently each file was used so the cache
//! can stay under a configurable byte limit. Eviction scores a file as
//! `uses × 1 day − age`, so a rarely used image that has not been opened for a
//! long time goes first, while a genuinely popular cover survives.
//!
//! Startup only parses the index file so the first screen can hit cached
//! covers immediately. Scanning the cover directory, validating new or
//! resized files and enforcing the limit happens later on a background thread.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths;

pub const DEFAULT_LIMIT_MB: u64 = 256;
pub const LIMIT_OPTIONS_MB: [u64; 5] = [128, 256, 512, 1024, 2048];
pub const EVICT_TARGET_PERCENT: u64 = 90;

const MIB: u64 = 1024 * 1024;
const INDEX_VERSION: u32 = 1;
const SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// Leftover temporary cover writes older than this are removed by the
/// background reconcile. Fresh temp files may belong to an in-flight download.
const STALE_TEMP_AGE: Duration = Duration::from_secs(300);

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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexFileRef<'a> {
    version: u32,
    entries: &'a BTreeMap<String, CoverEntry>,
}

fn index_version() -> u32 {
    INDEX_VERSION
}

#[derive(Clone, Debug, Default)]
struct CoverIndex {
    entries: BTreeMap<String, CoverEntry>,
    /// File name -> canonical index key. Kept in sync with `entries` so
    /// startup reconcile and file-based cleanup are O(N) instead of scanning
    /// the whole B-tree for every file.
    by_file: HashMap<String, String>,
}

impl CoverIndex {
    fn from_entries(entries: BTreeMap<String, CoverEntry>) -> Self {
        let mut by_file = HashMap::with_capacity(entries.len());
        for (key, entry) in &entries {
            match by_file.get(&entry.file) {
                None => {
                    by_file.insert(entry.file.clone(), key.clone());
                }
                Some(existing) => {
                    // Prefer a real URL key over the synthetic `file:` key.
                    if existing.starts_with("file:") && !key.starts_with("file:") {
                        by_file.insert(entry.file.clone(), key.clone());
                    }
                }
            }
        }
        Self { entries, by_file }
    }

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

    fn key_for_file(&self, file: &str) -> Option<&str> {
        self.by_file.get(file).map(String::as_str)
    }

    fn insert(&mut self, key: &str, file: &str, size: u64, now: u64) {
        // A file can still be indexed under the synthetic `file:` key left by
        // the startup scan when the URL was not known yet.
        if let Some(existing_key) = self.by_file.get(file).cloned() {
            if existing_key != key {
                if let Some(removed) = self.entries.remove(&existing_key) {
                    if self.by_file.get(&removed.file).map(String::as_str)
                        == Some(existing_key.as_str())
                    {
                        self.by_file.remove(&removed.file);
                    }
                }
            }
        }
        if let Some(old) = self.entries.get(key).cloned() {
            if old.file.as_str() != file
                && self.by_file.get(&old.file).map(String::as_str) == Some(key)
            {
                self.by_file.remove(&old.file);
            }
        }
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
        self.by_file.insert(file.to_string(), key.to_string());
    }

    fn insert_discovered(&mut self, file: &str, size: u64, last_used: u64) {
        let key = format!("file:{file}");
        self.entries.insert(
            key.clone(),
            CoverEntry {
                file: file.to_string(),
                size,
                last_used,
                uses: 1,
            },
        );
        self.by_file.insert(file.to_string(), key);
    }

    fn remove_key(&mut self, key: &str) -> Option<CoverEntry> {
        let entry = self.entries.remove(key)?;
        if self.by_file.get(&entry.file).map(String::as_str) == Some(key) {
            self.by_file.remove(&entry.file);
        }
        Some(entry)
    }

    fn remove_file(&mut self, file: &str) -> Option<(String, CoverEntry)> {
        let key = self.by_file.get(file)?.clone();
        let entry = self.entries.remove(&key)?;
        if self.by_file.get(file).map(String::as_str) == Some(key.as_str()) {
            self.by_file.remove(file);
        }
        Some((key, entry))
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
            let _ = self.remove_key(&key);
            total = total.saturating_sub(entry.size);
            removed.push((key, entry.file));
        }
        removed
    }
}

struct Store {
    loaded: bool,
    reconciled: bool,
    reconciling: bool,
    dirty: bool,
    reconcile_generation: u64,
    reconcile_touched: HashSet<String>,
    index: CoverIndex,
    last_save: Instant,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            loaded: false,
            reconciled: false,
            reconciling: false,
            dirty: false,
            reconcile_generation: 0,
            reconcile_touched: HashSet::new(),
            index: CoverIndex::default(),
            last_save: Instant::now(),
        }
    }
}

impl Store {
    fn touch_file(&mut self, file: &str) {
        if self.reconciling {
            self.reconcile_touched.insert(file.to_string());
        }
    }
}

struct ReconcileJob {
    generation: u64,
    epoch: u64,
    known: HashMap<String, u64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScannedFile {
    size: u64,
    modified: u64,
}

#[derive(Default)]
struct ReconcileScan {
    valid: HashMap<String, ScannedFile>,
    invalid: HashMap<String, ScannedFile>,
    scanned: usize,
    trusted: usize,
    validated: usize,
    stale_temps_removed: usize,
}

#[derive(Default)]
struct ApplyOutcome {
    added: usize,
    updated: usize,
    removed: usize,
    evicted: usize,
    changed: bool,
    remove_files: Vec<String>,
}

struct CoverStore {
    dir: PathBuf,
    index_path: PathBuf,
    limit_bytes: AtomicU64,
    status_revision: AtomicU64,
    cancel_epoch: AtomicU64,
    store: Mutex<Store>,
    protected: Mutex<HashSet<String>>,
    current: Mutex<Option<String>>,
}

impl CoverStore {
    fn new(dir: PathBuf, index_path: PathBuf, limit_bytes: u64) -> Self {
        Self {
            dir,
            index_path,
            limit_bytes: AtomicU64::new(limit_bytes),
            status_revision: AtomicU64::new(0),
            cancel_epoch: AtomicU64::new(0),
            store: Mutex::new(Store::default()),
            protected: Mutex::new(HashSet::new()),
            current: Mutex::new(None),
        }
    }

    fn ensure_loaded_locked(&self, store: &mut Store) {
        if store.loaded {
            return;
        }
        store.index = read_index_from(&self.index_path);
        store.loaded = true;
    }

    fn init(&self, limit_mb: u64) {
        let value = normalize_limit_mb(limit_mb);
        self.limit_bytes.store(value * MIB, Ordering::Relaxed);
        let mut store = match self.store.lock() {
            Ok(store) => store,
            Err(_) => return,
        };
        let was_loaded = store.loaded;
        self.ensure_loaded_locked(&mut store);
        if !was_loaded && store.loaded {
            self.status_revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn limit_mb(&self) -> u64 {
        self.limit_bytes.load(Ordering::Relaxed) / MIB
    }

    fn usage_bytes(&self) -> u64 {
        match self.store.lock() {
            Ok(store) => {
                if store.loaded {
                    store.index.total_bytes()
                } else {
                    0
                }
            }
            Err(_) => 0,
        }
    }

    fn status_text(&self) -> String {
        format!(
            "{} / {}",
            format_size(self.usage_bytes()),
            format_size(self.limit_bytes.load(Ordering::Relaxed))
        )
    }

    fn protected_keys(&self) -> HashSet<String> {
        let mut keys = self
            .protected
            .lock()
            .map(|keys| keys.clone())
            .unwrap_or_default();
        if let Some(current) = self.current.lock().ok().and_then(|current| current.clone()) {
            keys.insert(current);
        }
        keys
    }

    fn protect_page(&self, urls: impl IntoIterator<Item = String>) {
        if let Ok(mut protected) = self.protected.lock() {
            protected.clear();
            protected.extend(urls.into_iter().filter(|url| !url.is_empty()));
        }
    }

    fn protect_current(&self, url: Option<String>) {
        if let Ok(mut current) = self.current.lock() {
            *current = url.filter(|url| !url.is_empty());
        }
    }

    fn remove_files(&self, removed: Vec<(String, String)>) {
        for (_, file) in removed {
            let _ = fs::remove_file(self.dir.join(file));
        }
    }

    fn cached_path(&self, url: &str) -> Option<PathBuf> {
        if url.is_empty() {
            return None;
        }
        let mut store = match self.store.lock() {
            Ok(store) => store,
            Err(_) => return None,
        };
        self.ensure_loaded_locked(&mut store);
        let now = now_seconds();
        if let Some(entry) = store.index.entries.get(url).cloned() {
            let path = self.dir.join(&entry.file);
            if let Some(size) = verified_entry_size(&path, entry.size) {
                if size != entry.size {
                    if let Some(current) = store.index.entries.get_mut(url) {
                        current.size = size;
                    }
                    store.dirty = true;
                    self.status_revision.fetch_add(1, Ordering::Relaxed);
                }
                store.index.hit(url, now);
                store.dirty = true;
                maybe_save(&self.index_path, &mut store);
                return Some(path);
            }
            store.index.remove_key(url);
            store.touch_file(&entry.file);
            store.dirty = true;
            self.status_revision.fetch_add(1, Ordering::Relaxed);
            let _ = fs::remove_file(&path);
        }
        let base = format!("{:016x}", hash_url(url));
        for extension in ["jpg", "png"] {
            let file = format!("{base}.{extension}");
            let path = self.dir.join(&file);
            let Some(size) = validated_cover_size(&path) else {
                continue;
            };
            store.touch_file(&file);
            store.index.insert(url, &file, size, now);
            store.dirty = true;
            self.status_revision.fetch_add(1, Ordering::Relaxed);
            maybe_save(&self.index_path, &mut store);
            return Some(path);
        }
        None
    }

    fn remember(&self, url: &str, file: &str, size: u64) {
        if url.is_empty() || file.is_empty() {
            return;
        }
        let removed = {
            let mut store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return,
            };
            self.ensure_loaded_locked(&mut store);
            let mut protected = self.protected_keys();
            protected.insert(url.to_string());
            let now = now_seconds();
            store.touch_file(file);
            store.index.insert(url, file, size, now);
            store.dirty = true;
            self.status_revision.fetch_add(1, Ordering::Relaxed);
            let removed =
                store
                    .index
                    .evict_to(self.limit_bytes.load(Ordering::Relaxed), &protected, now);
            if !removed.is_empty() {
                store.dirty = true;
                for (_, evicted_file) in &removed {
                    store.touch_file(evicted_file);
                }
                self.status_revision.fetch_add(1, Ordering::Relaxed);
            }
            save_now(&self.index_path, &mut store);
            removed
        };
        self.remove_files(removed);
    }

    fn forget_path(&self, path: &Path) {
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
        else {
            return;
        };
        {
            let mut store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return,
            };
            self.ensure_loaded_locked(&mut store);
            store.touch_file(&name);
            if store.index.remove_file(&name).is_some() {
                store.dirty = true;
                self.status_revision.fetch_add(1, Ordering::Relaxed);
                save_now(&self.index_path, &mut store);
            }
        }
        let _ = fs::remove_file(path);
    }

    fn clear(&self) -> u64 {
        let mut files = HashSet::new();
        let mut freed = 0u64;
        if let Ok(entries) = fs::read_dir(&self.dir) {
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
            let mut store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return 0,
            };
            self.cancel_epoch.fetch_add(1, Ordering::AcqRel);
            store.reconcile_generation = store.reconcile_generation.wrapping_add(1);
            store.reconciling = false;
            store.reconciled = true;
            store.reconcile_touched.clear();
            store.loaded = true;
            store.index = CoverIndex::default();
            store.dirty = true;
            save_now(&self.index_path, &mut store);
            self.status_revision.fetch_add(1, Ordering::Relaxed);
        }
        for file in files {
            let _ = fs::remove_file(self.dir.join(file));
        }
        freed
    }

    fn evict_now(&self) {
        let removed = {
            let mut store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return,
            };
            self.ensure_loaded_locked(&mut store);
            let protected = self.protected_keys();
            let now = now_seconds();
            let removed =
                store
                    .index
                    .evict_to(self.limit_bytes.load(Ordering::Relaxed), &protected, now);
            if !removed.is_empty() {
                store.dirty = true;
                for (_, file) in &removed {
                    store.touch_file(file);
                }
                self.status_revision.fetch_add(1, Ordering::Relaxed);
                save_now(&self.index_path, &mut store);
            }
            removed
        };
        self.remove_files(removed);
    }

    fn save_index(&self) {
        if let Ok(mut store) = self.store.lock() {
            if store.loaded {
                save_now(&self.index_path, &mut store);
            }
        }
    }

    fn begin_reconcile(&self) -> Option<ReconcileJob> {
        let mut store = self.store.lock().ok()?;
        if store.reconciled || store.reconciling {
            return None;
        }
        self.ensure_loaded_locked(&mut store);
        let known: HashMap<String, u64> = store
            .index
            .by_file
            .iter()
            .filter_map(|(file, key)| {
                store
                    .index
                    .entries
                    .get(key)
                    .map(|entry| (file.clone(), entry.size))
            })
            .collect();
        store.reconciling = true;
        store.reconcile_generation = store.reconcile_generation.wrapping_add(1);
        store.reconcile_touched.clear();
        let generation = store.reconcile_generation;
        let epoch = self.cancel_epoch.load(Ordering::Acquire);
        Some(ReconcileJob {
            generation,
            epoch,
            known,
        })
    }

    fn spawn_reconcile(store: &Arc<Self>) -> bool {
        let Some(job) = store.begin_reconcile() else {
            return false;
        };
        let generation = job.generation;
        let worker = Arc::clone(store);
        if std::thread::Builder::new()
            .name("decro-cover-reconcile".into())
            .spawn(move || worker.run_reconcile(job))
            .is_err()
        {
            if let Ok(mut guard) = store.store.lock() {
                if guard.reconcile_generation == generation {
                    guard.reconciling = false;
                    guard.reconcile_touched.clear();
                }
            }
            crate::logger::log("warn", "cover", "cover reconcile thread spawn failed");
            return false;
        }
        true
    }

    fn run_reconcile(&self, job: ReconcileJob) {
        let started = Instant::now();
        let epoch = job.epoch;
        let cancelled = || self.cancel_epoch.load(Ordering::Acquire) != epoch;
        let scan = match scan_cover_dir(&self.dir, &job.known, &cancelled) {
            Some(scan) => scan,
            None => {
                crate::logger::log(
                    "info",
                    "cover",
                    &format!(
                        "reconcile cancelled elapsed_ms={}",
                        started.elapsed().as_millis()
                    ),
                );
                return;
            }
        };
        let (added, updated, removed, evicted, files_to_remove, saved) = {
            let mut store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return,
            };
            if store.reconcile_generation != job.generation || !store.reconciling {
                return;
            }
            let touched = std::mem::take(&mut store.reconcile_touched);
            let protected = self.protected_keys();
            let now = now_seconds();
            let limit = self.limit_bytes.load(Ordering::Relaxed);
            let outcome =
                apply_reconcile(&mut store.index, &touched, &scan, limit, &protected, now);
            if outcome.changed {
                store.dirty = true;
            }
            let saved = save_now(&self.index_path, &mut store);
            (
                outcome.added,
                outcome.updated,
                outcome.removed,
                outcome.evicted,
                outcome.remove_files,
                saved,
            )
        };
        for file in files_to_remove {
            let _ = fs::remove_file(self.dir.join(file));
        }
        {
            let mut store = match self.store.lock() {
                Ok(store) => store,
                Err(_) => return,
            };
            if self.cancel_epoch.load(Ordering::Acquire) != epoch
                || store.reconcile_generation != job.generation
            {
                return;
            }
            store.reconciled = true;
            store.reconciling = false;
            store.reconcile_touched.clear();
        }
        self.status_revision.fetch_add(1, Ordering::Relaxed);
        crate::logger::log(
            "info",
            "cover",
            &format!(
                "reconcile scanned={} trusted={} validated={} invalid={} added={} updated={} removed={} evicted={} temps={} saved={} elapsed_ms={}",
                scan.scanned,
                scan.trusted,
                scan.validated,
                scan.invalid.len(),
                added,
                updated,
                removed,
                evicted,
                scan.stale_temps_removed,
                saved,
                started.elapsed().as_millis()
            ),
        );
    }
}

static GLOBAL: OnceLock<Arc<CoverStore>> = OnceLock::new();

fn global() -> &'static Arc<CoverStore> {
    GLOBAL.get_or_init(|| {
        Arc::new(CoverStore::new(
            paths::cover_dir(),
            paths::data_dir().join("cover-cache.json"),
            DEFAULT_LIMIT_MB * MIB,
        ))
    })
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
    global().limit_bytes.store(value * MIB, Ordering::Relaxed);
    value
}

pub fn limit_mb() -> u64 {
    global().limit_mb()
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
    global().status_text()
}

/// Monotonic revision of the cache usage/state. The UI timer reads this to
/// refresh the settings status after background reconcile without polling
/// disk or triggering a load.
pub fn status_revision() -> u64 {
    global().status_revision.load(Ordering::Relaxed)
}

fn read_index_from(path: &Path) -> CoverIndex {
    match fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<IndexFile>(&text).ok())
    {
        Some(file) if file.version == INDEX_VERSION => CoverIndex::from_entries(file.entries),
        _ => CoverIndex::default(),
    }
}

fn write_index_to(path: &Path, index: &CoverIndex) -> bool {
    let payload = IndexFileRef {
        version: INDEX_VERSION,
        entries: &index.entries,
    };
    let Ok(text) = serde_json::to_string(&payload) else {
        return false;
    };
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
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        crate::logger::log(
            "warn",
            "cover",
            &format!("cover index replace failed: {error}"),
        );
        return false;
    }
    true
}

fn save_now(index_path: &Path, store: &mut Store) -> bool {
    if !store.dirty {
        return false;
    }
    if write_index_to(index_path, &store.index) {
        store.dirty = false;
        store.last_save = Instant::now();
        true
    } else {
        false
    }
}

fn maybe_save(index_path: &Path, store: &mut Store) {
    if store.dirty && store.last_save.elapsed() >= SAVE_INTERVAL {
        save_now(index_path, store);
    }
}

fn is_cover_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|value| value.to_str()),
        Some("jpg") | Some("png")
    )
}

fn file_header_is_valid(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 8];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    header.starts_with(&[0xFF, 0xD8, 0xFF]) || header.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// Check the file header before trusting an unindexed cache entry. A truncated
/// or otherwise corrupt cache entry is removed and downloaded again.
pub fn file_is_valid(path: &Path) -> bool {
    if path.metadata().map(|meta| meta.len()).unwrap_or(0) < 8 {
        return false;
    }
    file_header_is_valid(path)
}

/// Existing index entries with an unchanged size are trusted without opening
/// the file. A size mismatch falls back to validating the header.
fn verified_entry_size(path: &Path, expected_size: u64) -> Option<u64> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if size < 8 {
        return None;
    }
    if size == expected_size || file_header_is_valid(path) {
        Some(size)
    } else {
        None
    }
}

fn validated_cover_size(path: &Path) -> Option<u64> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if size < 8 || !file_header_is_valid(path) {
        return None;
    }
    Some(size)
}

fn scan_cover_dir(
    dir: &Path,
    known: &HashMap<String, u64>,
    cancelled: &dyn Fn() -> bool,
) -> Option<ReconcileScan> {
    let mut scan = ReconcileScan::default();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Some(scan),
    };
    let now_secs = now_seconds();
    for (index, entry) in entries.flatten().enumerate() {
        if index % 256 == 0 {
            if cancelled() {
                return None;
            }
            std::thread::yield_now();
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_cover_file(&path) {
            if name.ends_with(".tmp") {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        let old = meta
                            .modified()
                            .ok()
                            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                            .map(|duration| duration.as_secs())
                            .is_some_and(|secs| {
                                now_secs.saturating_sub(secs) >= STALE_TEMP_AGE.as_secs()
                            });
                        if old && fs::remove_file(&path).is_ok() {
                            scan.stale_temps_removed += 1;
                        }
                    }
                }
            }
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        scan.scanned += 1;
        let size = meta.len();
        let trusted = known.get(name).copied() == Some(size) && size >= 8;
        let valid = if trusted {
            scan.trusted += 1;
            true
        } else {
            scan.validated += 1;
            file_header_is_valid(&path)
        };
        if !valid {
            scan.invalid
                .insert(name.to_string(), ScannedFile { size, modified: 0 });
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(now_secs);
        scan.valid
            .insert(name.to_string(), ScannedFile { size, modified });
    }
    if cancelled() {
        return None;
    }
    Some(scan)
}

fn apply_reconcile(
    index: &mut CoverIndex,
    touched: &HashSet<String>,
    scan: &ReconcileScan,
    limit: u64,
    protected: &HashSet<String>,
    now: u64,
) -> ApplyOutcome {
    let mut outcome = ApplyOutcome::default();

    let duplicate_keys: Vec<String> = {
        let by_file = &index.by_file;
        index
            .entries
            .iter()
            .filter(|(key, entry)| {
                by_file.get(&entry.file).map(String::as_str) != Some(key.as_str())
            })
            .map(|(key, _)| key.clone())
            .collect()
    };
    for key in duplicate_keys {
        if index.remove_key(&key).is_some() {
            outcome.removed += 1;
            outcome.changed = true;
        }
    }

    for file in scan.invalid.keys() {
        if touched.contains(file) {
            continue;
        }
        outcome.remove_files.push(file.clone());
        if index.remove_file(file).is_some() {
            outcome.removed += 1;
            outcome.changed = true;
        }
    }

    for (file, info) in &scan.valid {
        if touched.contains(file) {
            continue;
        }
        let key = index.key_for_file(file).map(str::to_string);
        if let Some(key) = key {
            if let Some(entry) = index.entries.get_mut(&key) {
                if entry.size != info.size {
                    entry.size = info.size;
                    outcome.updated += 1;
                    outcome.changed = true;
                }
            }
        } else {
            index.insert_discovered(file, info.size, info.modified);
            outcome.added += 1;
            outcome.changed = true;
        }
    }

    let missing_keys: Vec<String> = index
        .entries
        .iter()
        .filter(|(_, entry)| {
            !touched.contains(&entry.file)
                && !scan.valid.contains_key(&entry.file)
                && !scan.invalid.contains_key(&entry.file)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in missing_keys {
        if index.remove_key(&key).is_some() {
            outcome.removed += 1;
            outcome.changed = true;
        }
    }

    let evicted = index.evict_to(limit, protected, now);
    if !evicted.is_empty() {
        outcome.evicted = evicted.len();
        outcome.changed = true;
        for (_, file) in evicted {
            outcome.remove_files.push(file);
        }
    }
    outcome
}

/// Lightweight startup initialization: load the existing index file only.
/// The directory scan/validation/eviction runs later in the background via
/// [`start_background_reconcile`].
pub fn init(limit: u64) {
    global().init(limit);
}

/// Start the deferred directory reconcile. Safe to call repeatedly: only the
/// first call while the cache is not yet reconciled starts a worker.
pub fn start_background_reconcile() -> bool {
    CoverStore::spawn_reconcile(global())
}

/// Look up a sized cover URL. A legacy file written by an older version is
/// adopted into the index on first use so upgrades keep their covers.
pub fn cached_path(url: &str) -> Option<PathBuf> {
    global().cached_path(url)
}

/// Record a successfully written file and run eviction when the limit is
/// exceeded. The newly written key is protected for this pass so it cannot be
/// selected as its own eviction victim.
pub fn remember(url: &str, file: &str, size: u64) {
    global().remember(url, file, size);
}

/// Drop a cache file whose header claimed an image but which the decoder could
/// not read. The next request downloads it again instead of decoding the same
/// corrupt bytes forever.
pub fn forget_path(path: &Path) {
    global().forget_path(path);
}

/// Delete every cached cover and return the number of bytes that were freed.
/// Slint images already decoded into the UI are unaffected.
pub fn clear() -> u64 {
    global().clear()
}

/// Evict down to the target percentage after the limit changed.
pub fn evict_now() {
    global().evict_now();
}

pub fn save_index() {
    global().save_index();
}

/// Covers that belong to the page currently on screen.
pub fn protect_page(urls: impl IntoIterator<Item = String>) {
    global().protect_page(urls);
}

/// The dock / now-playing cover is protected independently of page switches.
pub fn protect_current(url: Option<String>) {
    global().protect_current(url);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn entry(file: &str, size: u64, uses: u64, last_used: u64) -> CoverEntry {
        CoverEntry {
            file: file.to_string(),
            size,
            last_used,
            uses,
        }
    }

    fn index(entries: &[(&str, CoverEntry)]) -> CoverIndex {
        CoverIndex::from_entries(
            entries
                .iter()
                .map(|(key, entry)| (key.to_string(), entry.clone()))
                .collect(),
        )
    }

    fn temp_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "decro-slint-cover-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn test_store(label: &str, limit_mb: u64) -> (Arc<CoverStore>, PathBuf, PathBuf) {
        let root = temp_root(label);
        let covers = root.join("covers");
        fs::create_dir_all(&covers).unwrap();
        let index_path = root.join("cover-cache.json");
        let store = Arc::new(CoverStore::new(
            covers.clone(),
            index_path.clone(),
            limit_mb * MIB,
        ));
        (store, covers, index_path)
    }

    fn write_seed_index(path: &Path, entries: &[(&str, CoverEntry)], pretty: bool) -> Vec<u8> {
        let file = IndexFile {
            version: INDEX_VERSION,
            entries: entries
                .iter()
                .map(|(key, entry)| ((*key).to_string(), entry.clone()))
                .collect(),
        };
        let text = if pretty {
            serde_json::to_string_pretty(&file).unwrap()
        } else {
            serde_json::to_string(&file).unwrap()
        };
        fs::write(path, text.as_bytes()).unwrap();
        text.into_bytes()
    }

    fn valid_jpeg(len: usize) -> Vec<u8> {
        let mut bytes = vec![0x5Au8; len.max(8)];
        bytes[..3].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        bytes
    }

    fn invalid_image(len: usize) -> Vec<u8> {
        vec![0x11u8; len.max(8)]
    }

    fn run_reconcile_once(store: &Arc<CoverStore>) {
        let job = store.begin_reconcile().expect("reconcile should start");
        store.run_reconcile(job);
    }

    fn wait_reconciled(store: &Arc<CoverStore>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let done = store
                .store
                .lock()
                .map(|store| store.reconciled)
                .unwrap_or(false);
            if done {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "reconcile did not finish in time"
            );
            thread::sleep(Duration::from_millis(5));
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
        assert!(!index.by_file.contains_key("rare-old.jpg"));
        assert!(!index.by_file.contains_key("rare-new.jpg"));
        assert!(index.by_file.contains_key("hot.jpg"));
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
        assert_eq!(
            index.by_file.get("a.jpg").map(String::as_str),
            Some("https://example/a.jpg?param=256y256")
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

    #[test]
    fn reconcile_aligns_keys_cleans_missing_invalid_and_updates_sizes() {
        let (store, covers, index_path) = test_store("reconcile-align", 512);
        let url_key = "https://example/urlcover?param=256y256";
        fs::write(covers.join("urlcover.jpg"), valid_jpeg(16)).unwrap();
        fs::write(covers.join("legacy.png"), valid_jpeg(20)).unwrap();
        fs::write(covers.join("fresh.jpg"), valid_jpeg(14)).unwrap();
        fs::write(covers.join("corrupt.jpg"), invalid_image(12)).unwrap();
        fs::write(covers.join("stale.png"), invalid_image(10)).unwrap();
        write_seed_index(
            &index_path,
            &[
                (url_key, entry("urlcover.jpg", 16, 4, 1000)),
                ("file:legacy.png", entry("legacy.png", 12, 3, 500)),
                ("file:missing.jpg", entry("missing.jpg", 10, 1, 300)),
                ("file:stale.png", entry("stale.png", 8, 1, 200)),
            ],
            false,
        );
        store.init(512);
        run_reconcile_once(&store);

        let guard = store.store.lock().unwrap();
        assert!(guard.reconciled);
        assert!(!guard.reconciling);
        assert!(!guard.dirty);
        let index = &guard.index;
        assert_eq!(index.entries.len(), 3);
        let url_entry = &index.entries[url_key];
        assert_eq!(url_entry.file, "urlcover.jpg");
        assert_eq!(url_entry.size, 16);
        assert_eq!(url_entry.uses, 4);
        assert_eq!(url_entry.last_used, 1000);
        assert_eq!(index.key_for_file("urlcover.jpg"), Some(url_key));
        let legacy = &index.entries["file:legacy.png"];
        assert_eq!(legacy.size, 20);
        assert_eq!(legacy.uses, 3);
        assert_eq!(legacy.last_used, 500);
        let fresh = &index.entries["file:fresh.jpg"];
        assert_eq!(fresh.size, 14);
        assert_eq!(fresh.uses, 1);
        assert!(fresh.last_used > 0);
        assert!(index.entries.get("file:missing.jpg").is_none());
        assert!(index.entries.get("file:corrupt.jpg").is_none());
        assert!(index.entries.get("file:stale.png").is_none());
        assert_eq!(index.key_for_file("missing.jpg"), None);
        assert_eq!(index.key_for_file("corrupt.jpg"), None);
        assert_eq!(index.key_for_file("stale.png"), None);
        assert_eq!(index.total_bytes(), 16 + 20 + 14);
        drop(guard);

        assert!(!covers.join("corrupt.jpg").exists());
        assert!(!covers.join("stale.png").exists());
        assert!(covers.join("urlcover.jpg").exists());
        assert!(covers.join("legacy.png").exists());
        assert!(covers.join("fresh.jpg").exists());

        let saved: IndexFile =
            serde_json::from_str(&fs::read_to_string(&index_path).unwrap()).unwrap();
        assert_eq!(saved.version, INDEX_VERSION);
        assert_eq!(saved.entries.len(), 3);
        assert_eq!(saved.entries[url_key].size, 16);
        assert_eq!(saved.entries["file:legacy.png"].size, 20);
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn reconcile_skips_header_check_for_trusted_same_size_entry_and_does_not_rewrite() {
        let (store, covers, index_path) = test_store("reconcile-trusted", 512);
        let url_key = "https://example/trusted?param=256y256";
        fs::write(covers.join("trusted.jpg"), invalid_image(12)).unwrap();
        let before = write_seed_index(
            &index_path,
            &[(url_key, entry("trusted.jpg", 12, 2, 42))],
            true,
        );
        store.init(512);
        run_reconcile_once(&store);

        assert!(covers.join("trusted.jpg").exists());
        assert_eq!(fs::read(&index_path).unwrap(), before);
        let guard = store.store.lock().unwrap();
        assert!(guard.reconciled);
        assert!(!guard.dirty);
        let saved = &guard.index.entries[url_key];
        assert_eq!(saved.size, 12);
        assert_eq!(saved.uses, 2);
        assert_eq!(saved.last_used, 42);
        drop(guard);
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn reconcile_drops_duplicate_entries_for_same_file() {
        let (store, covers, index_path) = test_store("reconcile-duplicates", 512);
        fs::write(covers.join("dup.jpg"), valid_jpeg(12)).unwrap();
        let url_key = "https://example/dup?param=256y256";
        write_seed_index(
            &index_path,
            &[
                ("file:dup.jpg", entry("dup.jpg", 12, 1, 10)),
                (url_key, entry("dup.jpg", 12, 5, 77)),
            ],
            false,
        );
        store.init(512);
        run_reconcile_once(&store);
        let guard = store.store.lock().unwrap();
        assert_eq!(guard.index.entries.len(), 1);
        assert!(guard.index.entries.contains_key(url_key));
        assert_eq!(guard.index.key_for_file("dup.jpg"), Some(url_key));
        assert_eq!(guard.index.entries[url_key].uses, 5);
        drop(guard);
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn init_is_lazy_and_reads_do_not_scan_or_write() {
        let (store, covers, index_path) = test_store("init-lazy", 512);
        let url_key = "https://example/hit?param=256y256";
        fs::write(covers.join("hit.jpg"), valid_jpeg(16)).unwrap();
        fs::write(covers.join("bad.jpg"), invalid_image(10)).unwrap();
        let before = write_seed_index(
            &index_path,
            &[
                (url_key, entry("hit.jpg", 16, 1, 10)),
                (
                    "https://example/gone?param=256y256",
                    entry("gone.jpg", 20, 1, 20),
                ),
            ],
            false,
        );
        store.init(512);

        {
            let guard = store.store.lock().unwrap();
            assert!(guard.loaded);
            assert!(!guard.reconciled);
            assert!(!guard.dirty);
            assert_eq!(guard.index.entries.len(), 2);
        }
        assert_eq!(fs::read(&index_path).unwrap(), before);
        assert!(covers.join("bad.jpg").exists());
        assert_eq!(store.usage_bytes(), 36);
        assert_eq!(
            store.status_text(),
            format!("{} / {}", format_size(36), format_size(512 * MIB))
        );
        assert_eq!(fs::read(&index_path).unwrap(), before);
        assert!(covers.join("bad.jpg").exists());

        let path = store
            .cached_path(url_key)
            .expect("indexed cover should hit");
        assert_eq!(path, covers.join("hit.jpg"));
        assert!(covers.join("bad.jpg").exists());
        assert_eq!(fs::read(&index_path).unwrap(), before);
        {
            let guard = store.store.lock().unwrap();
            assert!(!guard.reconciled);
            assert!(guard.dirty);
            let hit = &guard.index.entries[url_key];
            assert_eq!(hit.uses, 2);
            assert_eq!(guard.index.entries.len(), 2);
        }
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn cached_path_trusts_same_size_and_rejects_changed_corrupt_file() {
        let (store, covers, index_path) = test_store("cached-path-trust", 512);
        let trusted_url = "https://example/trusted?param=256y256";
        let bad_url = "https://example/bad?param=256y256";
        fs::write(covers.join("trusted.jpg"), invalid_image(12)).unwrap();
        fs::write(covers.join("bad2.jpg"), invalid_image(13)).unwrap();
        write_seed_index(
            &index_path,
            &[
                (trusted_url, entry("trusted.jpg", 12, 1, 10)),
                (bad_url, entry("bad2.jpg", 12, 1, 10)),
            ],
            false,
        );
        store.init(512);
        assert_eq!(
            store.cached_path(trusted_url),
            Some(covers.join("trusted.jpg"))
        );
        assert!(covers.join("trusted.jpg").exists());
        assert_eq!(store.cached_path(bad_url), None);
        assert!(!covers.join("bad2.jpg").exists());
        let guard = store.store.lock().unwrap();
        assert!(guard.index.entries.contains_key(trusted_url));
        assert!(!guard.index.entries.contains_key(bad_url));
        assert_eq!(guard.index.key_for_file("bad2.jpg"), None);
        drop(guard);
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn reconcile_evicts_over_limit_and_removes_files_respecting_protection() {
        let (store, covers, index_path) = test_store("reconcile-evict", 512);
        for file in ["a.jpg", "b.jpg", "c.jpg"] {
            fs::write(covers.join(file), valid_jpeg(400)).unwrap();
        }
        let key_a = "https://example/a?param=256y256";
        let key_b = "https://example/b?param=256y256";
        let key_c = "https://example/c?param=256y256";
        write_seed_index(
            &index_path,
            &[
                (key_a, entry("a.jpg", 400, 1, 100)),
                (key_b, entry("b.jpg", 400, 2, 100)),
                (key_c, entry("c.jpg", 400, 3, 100)),
            ],
            false,
        );
        store.init(512);
        store.limit_bytes.store(1000, Ordering::Relaxed);
        store.protect_page([key_a.to_string()]);
        run_reconcile_once(&store);

        let guard = store.store.lock().unwrap();
        assert!(guard.index.entries.contains_key(key_a));
        assert!(!guard.index.entries.contains_key(key_b));
        assert!(guard.index.entries.contains_key(key_c));
        assert!(guard.index.total_bytes() <= 900);
        assert_eq!(guard.index.key_for_file("b.jpg"), None);
        assert!(!guard.dirty);
        drop(guard);
        assert!(covers.join("a.jpg").exists());
        assert!(!covers.join("b.jpg").exists());
        assert!(covers.join("c.jpg").exists());
        let saved: IndexFile =
            serde_json::from_str(&fs::read_to_string(&index_path).unwrap()).unwrap();
        assert!(!saved.entries.contains_key(key_b));
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn reconcile_is_idempotent_and_preserves_mutations_made_during_scan() {
        let (store, covers, index_path) = test_store("reconcile-inflight", 512);
        let old_url = "https://example/old?param=256y256";
        fs::write(covers.join("old.jpg"), valid_jpeg(12)).unwrap();
        write_seed_index(
            &index_path,
            &[(old_url, entry("old.jpg", 12, 1, 10))],
            false,
        );
        store.init(512);
        let job = store.begin_reconcile().expect("first begin succeeds");
        assert!(store.begin_reconcile().is_none());
        assert!(!CoverStore::spawn_reconcile(&store));

        fs::write(covers.join("new.jpg"), valid_jpeg(12)).unwrap();
        store.remember("https://example/new?param=256y256", "new.jpg", 12);
        fs::write(covers.join("race.jpg"), invalid_image(12)).unwrap();
        store.remember("https://example/race?param=256y256", "race.jpg", 12);
        assert!(store.cached_path(old_url).is_some());
        store.save_index();
        assert!(store.status_text().contains("512 MB"));

        store.run_reconcile(job);
        let guard = store.store.lock().unwrap();
        assert!(guard.reconciled);
        assert!(!guard.reconciling);
        assert!(!guard.dirty);
        assert!(guard
            .index
            .entries
            .contains_key("https://example/new?param=256y256"));
        assert!(guard
            .index
            .entries
            .contains_key("https://example/race?param=256y256"));
        assert_eq!(
            guard.index.key_for_file("new.jpg"),
            Some("https://example/new?param=256y256")
        );
        assert_eq!(
            guard.index.key_for_file("race.jpg"),
            Some("https://example/race?param=256y256")
        );
        assert_eq!(guard.index.entries[old_url].uses, 2);
        drop(guard);
        assert!(covers.join("race.jpg").exists());
        assert!(store.begin_reconcile().is_none());
        assert!(!CoverStore::spawn_reconcile(&store));
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn background_reconcile_runs_once_and_save_index_does_not_deadlock() {
        let (store, covers, index_path) = test_store("reconcile-thread", 512);
        fs::write(covers.join("keep.jpg"), valid_jpeg(16)).unwrap();
        fs::write(covers.join("bad.png"), invalid_image(10)).unwrap();
        write_seed_index(
            &index_path,
            &[(
                "https://example/keep?param=256y256",
                entry("keep.jpg", 16, 1, 10),
            )],
            false,
        );
        store.init(512);
        assert!(CoverStore::spawn_reconcile(&store));
        assert!(!CoverStore::spawn_reconcile(&store));
        for _ in 0..20 {
            let _ = store.status_text();
            store.save_index();
        }
        wait_reconciled(&store);
        assert!(!covers.join("bad.png").exists());
        assert!(covers.join("keep.jpg").exists());
        assert!(!CoverStore::spawn_reconcile(&store));
        let guard = store.store.lock().unwrap();
        assert!(guard.reconciled);
        assert!(!guard.reconciling);
        assert_eq!(guard.index.entries.len(), 1);
        drop(guard);
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn clear_during_reconcile_cancels_and_discards_stale_scan() {
        let (store, covers, index_path) = test_store("reconcile-clear", 512);
        fs::write(covers.join("old.jpg"), valid_jpeg(12)).unwrap();
        write_seed_index(
            &index_path,
            &[(
                "https://example/old?param=256y256",
                entry("old.jpg", 12, 1, 10),
            )],
            false,
        );
        store.init(512);
        let job = store.begin_reconcile().unwrap();
        let freed = store.clear();
        assert_eq!(freed, 12);
        fs::write(covers.join("after.jpg"), valid_jpeg(12)).unwrap();
        store.run_reconcile(job);

        let guard = store.store.lock().unwrap();
        assert!(guard.reconciled);
        assert!(!guard.reconciling);
        assert!(guard.index.entries.is_empty());
        drop(guard);
        assert!(covers.join("after.jpg").exists());
        let saved: IndexFile =
            serde_json::from_str(&fs::read_to_string(&index_path).unwrap()).unwrap();
        assert!(saved.entries.is_empty());
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn repeated_and_concurrent_init_is_safe_and_does_not_rescan() {
        let (store, covers, index_path) = test_store("init-concurrent", 128);
        let url_key = "https://example/init?param=256y256";
        fs::write(covers.join("init.jpg"), valid_jpeg(16)).unwrap();
        fs::write(covers.join("bad.jpg"), invalid_image(10)).unwrap();
        let before = write_seed_index(
            &index_path,
            &[(url_key, entry("init.jpg", 16, 3, 44))],
            false,
        );

        let mut handles = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            handles.push(thread::spawn(move || {
                for _ in 0..8 {
                    store.init(512);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(store.limit_mb(), 512);
        assert!(covers.join("bad.jpg").exists());
        assert_eq!(fs::read(&index_path).unwrap(), before);
        {
            let guard = store.store.lock().unwrap();
            assert!(guard.loaded);
            assert!(!guard.reconciled);
            assert!(!guard.dirty);
            assert_eq!(guard.index.entries[url_key].uses, 3);
        }

        let replacement = write_seed_index(
            &index_path,
            &[(
                "https://example/replacement?param=256y256",
                entry("init.jpg", 16, 9, 99),
            )],
            false,
        );
        store.init(256);
        assert_eq!(store.limit_mb(), 256);
        assert_eq!(fs::read(&index_path).unwrap(), replacement);
        let guard = store.store.lock().unwrap();
        assert!(guard.index.entries.contains_key(url_key));
        assert_eq!(guard.index.entries[url_key].uses, 3);
        assert!(!guard.dirty);
        drop(guard);
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn forget_path_removes_entry_and_only_writes_when_index_changes() {
        let (store, covers, index_path) = test_store("forget", 512);
        let key = "https://example/forget?param=256y256";
        let path = covers.join("forget.jpg");
        fs::write(&path, valid_jpeg(12)).unwrap();
        let before = write_seed_index(&index_path, &[(key, entry("forget.jpg", 12, 1, 10))], true);
        store.init(512);
        store.forget_path(&covers.join("unknown.jpg"));
        assert_eq!(fs::read(&index_path).unwrap(), before);
        store.forget_path(&path);
        assert!(!path.exists());
        let guard = store.store.lock().unwrap();
        assert!(!guard.index.entries.contains_key(key));
        assert_eq!(guard.index.key_for_file("forget.jpg"), None);
        assert!(!guard.dirty);
        drop(guard);
        let saved: IndexFile =
            serde_json::from_str(&fs::read_to_string(&index_path).unwrap()).unwrap();
        assert!(saved.entries.is_empty());
        let _ = fs::remove_dir_all(covers.parent().unwrap());
    }

    #[test]
    fn reconcile_handles_many_unindexed_files_linearly() {
        let mut index = CoverIndex::default();
        let mut scan = ReconcileScan::default();
        for number in 0..2000 {
            let file = format!("{number:016x}.jpg");
            scan.valid.insert(
                file.clone(),
                ScannedFile {
                    size: 100,
                    modified: 1,
                },
            );
        }
        let outcome = apply_reconcile(
            &mut index,
            &HashSet::new(),
            &scan,
            10 * MIB,
            &HashSet::new(),
            100,
        );
        assert_eq!(outcome.added, 2000);
        assert_eq!(index.entries.len(), 2000);
        assert_eq!(index.by_file.len(), 2000);
        for number in 0..2000 {
            let file = format!("{number:016x}.jpg");
            let expected = format!("file:{file}");
            assert_eq!(index.key_for_file(&file), Some(expected.as_str()));
        }
    }
}
