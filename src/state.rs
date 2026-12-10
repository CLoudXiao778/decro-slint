use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const API_BASE: &str = "https://music.163.com";
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

/// Cookie-session generation used to discard Set-Cookie responses that were
/// already in flight when a login, logout or token rotation happened. This is
/// separate from `AppState::session_epoch`: a refresh rotates cookies without
/// invalidating the UI/session identity.
static COOKIE_EPOCH: AtomicU64 = AtomicU64::new(0);
static COOKIE_AUTHENTICATED: AtomicBool = AtomicBool::new(false);
/// Serializes cookie-mirror writes with epoch bumps, so an expiring session
/// cannot be resurrected by a pending-Set-Cookie flush that started earlier.
static COOKIE_STATE_LOCK: Mutex<()> = Mutex::new(());

pub fn cookie_epoch() -> u64 {
    COOKIE_EPOCH.load(Ordering::Relaxed)
}

pub fn cookie_session_authenticated() -> bool {
    COOKIE_AUTHENTICATED.load(Ordering::Relaxed)
}

fn bump_cookie_session(authenticated: bool) {
    COOKIE_EPOCH.fetch_add(1, Ordering::Relaxed);
    COOKIE_AUTHENTICATED.store(authenticated, Ordering::Relaxed);
}

pub(crate) fn begin_cookie_session(authenticated: bool) {
    let _guard = COOKIE_STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    bump_cookie_session(authenticated);
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub user_id: String,
    pub nickname: String,
    pub avatar_url: String,
}

/// Shared state for the application and the NetEase request layer.
///
/// The type is cheap to clone: all mutable state sits behind `Arc<Mutex<_>>`.
pub fn is_allowed_audio_host(host: &str) -> bool {
    host.ends_with(".music.126.net")
        || host.ends_with(".126.net")
        || host.ends_with(".netease.com")
        || host.ends_with(".127.net")
}

#[derive(Clone, Debug)]
pub struct CachedSongUrl {
    pub url: String,
    pub actual_level: String,
    pub br: u64,
    pub trial: bool,
    pub at: Instant,
}

#[derive(Clone)]
pub struct AppState {
    pub cookies: Arc<Mutex<Option<String>>>,
    pub account: Arc<Mutex<Option<Account>>>,
    pub url_cache: Arc<Mutex<HashMap<String, CachedSongUrl>>>,
    pub session_epoch: Arc<Mutex<u64>>,
    pub qr_poll_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes the startup restore with heartbeat/window-restore account
    /// checks. A heartbeat that runs while the restore is validating the same
    /// cookies must not call `set_session` and invalidate the restore epoch.
    pub auth_restore_lock: Arc<tokio::sync::Mutex<()>>,
    pub api: reqwest::Client,
    pub stream: reqwest::Client,
}

impl AppState {
    pub fn new() -> Self {
        let api = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(8))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        // Audio responses are long-lived; a total request timeout would cut the
        // stream off after a few seconds. Only cap connection establishment.
        let stream = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.url().host_str().is_some_and(is_allowed_audio_host) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            cookies: Arc::new(Mutex::new(None)),
            account: Arc::new(Mutex::new(None)),
            url_cache: Arc::new(Mutex::new(HashMap::new())),
            session_epoch: Arc::new(Mutex::new(0)),
            qr_poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            auth_restore_lock: Arc::new(tokio::sync::Mutex::new(())),
            api,
            stream,
        }
    }

    /// Merge already-filtered `Set-Cookie` lines into the Rust mirror.
    ///
    /// The live C jar is preferred as the base: it receives every transport
    /// response and is the persistence source. Auth-cookie deletion is never
    /// accepted here; only the explicit logout/expire path may clear it.
    pub fn merge_set_cookie(&self, raw: &str, source: &str, expected_epoch: u64) -> bool {
        let live = crate::libnetease::cookie_header();
        let _guard = COOKIE_STATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cookie_epoch() != expected_epoch {
            crate::logger::log(
                "info",
                "auth",
                &format!(
                    "cookie merge discarded source={source}: epoch changed expected={expected_epoch} current={}",
                    cookie_epoch()
                ),
            );
            return false;
        }
        let current = if live.trim().is_empty() {
            self.cookie_header()
        } else {
            Some(live)
        };
        let mut jar = BTreeMap::new();
        if let Some(current) = current {
            for part in current.split(';') {
                if let Some((name, value)) = part.trim().split_once('=') {
                    if !name.trim().is_empty() && !value.trim().is_empty() {
                        jar.insert(name.trim().to_string(), value.trim().to_string());
                    }
                }
            }
        }
        let mut auth_changed = false;
        for line in raw.lines() {
            let Some(pair) = line.split(';').next() else {
                continue;
            };
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            let lower = line.to_ascii_lowercase();
            let expired = name.is_empty()
                || value.is_empty()
                || lower.contains("max-age=0")
                || lower.contains("expires=thu, 01 jan 1970");
            let auth = crate::cookie_policy::is_auth_cookie_name(name);
            if expired {
                if crate::cookie_policy::is_protected_cookie_name(name) {
                    crate::logger::log(
                        "warn",
                        "auth",
                        &format!(
                            "cookie {name} delete blocked via merge source={source}; only explicit logout/expire may clear auth"
                        ),
                    );
                    continue;
                }
                jar.remove(name);
                continue;
            }
            if auth {
                if jar.get(name).map(String::as_str) != Some(value) {
                    auth_changed = true;
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!(
                            "cookie {name} updated via merge source={source} fp={}",
                            crate::cookie_policy::cookie_fingerprint(value)
                        ),
                    );
                }
            }
            jar.insert(name.to_string(), value.to_string());
        }
        if jar.is_empty() {
            if let Ok(mut slot) = self.cookies.lock() {
                *slot = None;
            }
            return true;
        }
        let merged = crate::cookie_policy::cookie_header(&jar);
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = Some(merged.clone());
        }
        if auth_changed {
            bump_cookie_session(crate::cookie_policy::has_auth_cookie(&merged));
        }
        true
    }

    pub fn cookie_header(&self) -> Option<String> {
        self.cookies
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .filter(|value| !value.trim().is_empty())
    }

    /// Replace the in-memory mirror without starting a new session. The C
    /// cookie jar remains authoritative; this is only used after a token
    /// refresh so direct reqwest calls see the renewed cookies.
    pub fn set_cookies(&self, cookies: Option<String>) {
        let authenticated = cookies
            .as_deref()
            .is_some_and(crate::cookie_policy::has_auth_cookie);
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = cookies;
        }
        begin_cookie_session(authenticated);
    }

    pub fn account(&self) -> Option<Account> {
        self.account.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn session_epoch(&self) -> u64 {
        self.session_epoch.lock().map(|epoch| *epoch).unwrap_or(0)
    }

    pub fn set_session(&self, cookies: Option<String>, account: Option<Account>) {
        let authenticated = cookies
            .as_deref()
            .is_some_and(crate::cookie_policy::has_auth_cookie);
        if let Ok(mut epoch) = self.session_epoch.lock() {
            *epoch = epoch.wrapping_add(1);
        }
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = cookies;
        }
        if let Ok(mut slot) = self.account.lock() {
            *slot = account;
        }
        if let Ok(mut cache) = self.url_cache.lock() {
            cache.clear();
        }
        begin_cookie_session(authenticated);
    }
}
