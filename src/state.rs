use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const API_BASE: &str = "https://music.163.com";
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

/// Serializes every auth/cookie transaction: C jar commit, Rust mirror,
/// pending Set-Cookie clear, DPAPI/account-cache writes and session/epoch
/// transitions. Lock order is AUTH_COMMIT_LOCK -> cookie session state ->
/// pending/SAVE/C jar; never acquire AUTH while holding an inner lock, and
/// never hold it across an await/network request.
static AUTH_COMMIT_LOCK: Mutex<()> = Mutex::new(());

/// Cookie-session generation and authentication flag kept in one mutex so a
/// snapshot pair can never be torn. This is separate from
/// `AppState::session_epoch`: a refresh rotates cookies without invalidating
/// the UI/session identity.
static COOKIE_SESSION: Mutex<CookieSnapshot> = Mutex::new(CookieSnapshot {
    epoch: 0,
    authenticated: false,
});

/// Allows the last-rotation flush/exit persistence unless the session was
/// explicitly logged out or expired.
static PERSISTENCE_ALLOWED: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CookieSnapshot {
    pub epoch: u64,
    pub authenticated: bool,
}

pub(crate) fn lock_auth_commit() -> MutexGuard<'static, ()> {
    AUTH_COMMIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn cookie_snapshot() -> CookieSnapshot {
    let snapshot = COOKIE_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *snapshot
}

pub fn cookie_epoch() -> u64 {
    cookie_snapshot().epoch
}

pub fn cookie_session_authenticated() -> bool {
    cookie_snapshot().authenticated
}

/// Must be called with `lock_auth_commit()` held.
pub(crate) fn begin_cookie_session_locked(authenticated: bool) {
    let mut snapshot = COOKIE_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    snapshot.epoch = snapshot.epoch.wrapping_add(1);
    snapshot.authenticated = authenticated;
}

pub(crate) fn set_persistence_allowed(allowed: bool) {
    PERSISTENCE_ALLOWED.store(allowed, Ordering::Relaxed);
}

pub(crate) fn persistence_allowed() -> bool {
    PERSISTENCE_ALLOWED.load(Ordering::Relaxed)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[derive(Default, Debug, PartialEq, Eq)]
struct MergeOutcome {
    auth_changed: bool,
    blocked: Vec<String>,
    stale_auth: Vec<String>,
    auth_updates: Vec<(String, String)>,
}

fn merge_cookie_lines_into_jar(
    jar: &mut BTreeMap<String, String>,
    raw: &str,
    now_unix: u64,
    live: Option<&str>,
    persistence_allowed: bool,
) -> MergeOutcome {
    let live_non_empty = live.is_some_and(|value| !value.trim().is_empty());
    let live_header = live.filter(|value| !value.trim().is_empty());
    let mut outcome = MergeOutcome::default();
    for line in raw.lines() {
        let Some((name, value)) = crate::cookie_policy::set_cookie_name_value(line) else {
            continue;
        };
        let expired = crate::cookie_policy::set_cookie_deletes(line, now_unix);
        let auth = crate::cookie_policy::is_auth_cookie_name(name);
        if expired {
            if crate::cookie_policy::is_protected_cookie_name(name) {
                outcome.blocked.push(name.to_string());
                continue;
            }
            jar.remove(name);
            continue;
        }
        let stale_auth = auth
            && ((live_non_empty
                && !value.is_empty()
                && live_header
                    .and_then(|header| crate::cookie_policy::cookie_value(header, name))
                    != Some(value))
                || (!live_non_empty && !persistence_allowed));
        if stale_auth {
            outcome.stale_auth.push(name.to_string());
            continue;
        }
        if auth && jar.get(name).map(String::as_str) != Some(value) {
            outcome.auth_changed = true;
            outcome.auth_updates.push((
                name.to_string(),
                crate::cookie_policy::cookie_fingerprint(value),
            ));
        }
        jar.insert(name.to_string(), value.to_string());
    }
    outcome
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

/// Hosts the API client may contact directly or through a redirect. The API
/// client is also used for cover downloads, so audio/image CDNs are included.
/// Everything else (including plain HTTP, localhost and private addresses) is
/// rejected before the redirect is followed.
pub fn is_allowed_api_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    !host.is_empty()
        && (host == "music.163.com"
            || host.ends_with(".music.163.com")
            || is_allowed_audio_host(&host))
}

pub fn is_allowed_redirect_target(url: &reqwest::Url) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(is_allowed_api_host)
}

fn api_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 8 {
            return attempt.error("too many redirects");
        }
        if is_allowed_redirect_target(attempt.url()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

fn stream_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 8 {
            return attempt.error("too many redirects");
        }
        let url = attempt.url();
        if url.scheme() == "https" && url.host_str().is_some_and(is_allowed_audio_host) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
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
            .redirect(api_redirect_policy())
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        // Audio responses are long-lived; a total request timeout would cut the
        // stream off after a few seconds. Only cap connection establishment.
        let stream = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(stream_redirect_policy())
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
        let _guard = lock_auth_commit();
        self.merge_set_cookie_locked(raw, source, expected_epoch)
    }

    /// Caller must hold `lock_auth_commit()`.
    pub(crate) fn merge_set_cookie_locked(
        &self,
        raw: &str,
        source: &str,
        expected_epoch: u64,
    ) -> bool {
        let snapshot = cookie_snapshot();
        if snapshot.epoch != expected_epoch {
            crate::logger::log(
                "info",
                "auth",
                &format!(
                    "cookie merge discarded source={source}: epoch changed expected={expected_epoch} current={}",
                    snapshot.epoch
                ),
            );
            return false;
        }
        let live = crate::libnetease::cookie_header();
        let live_non_empty = !live.trim().is_empty();
        let mirror = self.cookie_header();
        let mut jar: BTreeMap<String, String> = if live_non_empty {
            crate::cookie_policy::cookie_map(&live)
        } else {
            mirror
                .as_deref()
                .map(crate::cookie_policy::cookie_map)
                .unwrap_or_default()
        };
        let outcome = merge_cookie_lines_into_jar(
            &mut jar,
            raw,
            unix_seconds(),
            if live_non_empty { Some(&live) } else { None },
            persistence_allowed(),
        );
        for name in &outcome.blocked {
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "cookie {name} delete blocked via merge source={source}; only explicit logout/expire may clear auth"
                ),
            );
        }
        for name in &outcome.stale_auth {
            crate::logger::log(
                "info",
                "auth",
                &format!(
                    "cookie {name} stale auth ignored via merge source={source}; live jar already changed"
                ),
            );
        }
        for (name, fingerprint) in &outcome.auth_updates {
            crate::logger::log(
                "info",
                "auth",
                &format!("cookie {name} updated via merge source={source} fp={fingerprint}"),
            );
        }
        if jar.is_empty() {
            if let Ok(mut slot) = self.cookies.lock() {
                *slot = None;
            }
            return true;
        }
        let merged = crate::cookie_policy::cookie_header(&jar);
        if outcome.auth_changed {
            let authenticated = crate::cookie_policy::has_auth_cookie(&merged);
            begin_cookie_session_locked(authenticated);
            set_persistence_allowed(authenticated);
        }
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = Some(merged);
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
    #[allow(dead_code)]
    pub fn set_cookies(&self, cookies: Option<String>) {
        let _guard = lock_auth_commit();
        self.set_cookies_locked(cookies);
    }

    /// Caller must hold `lock_auth_commit()`.
    pub(crate) fn set_cookies_locked(&self, cookies: Option<String>) {
        let authenticated = cookies
            .as_deref()
            .is_some_and(crate::cookie_policy::has_auth_cookie);
        begin_cookie_session_locked(authenticated);
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = cookies;
        }
        set_persistence_allowed(authenticated);
    }

    pub fn account(&self) -> Option<Account> {
        self.account.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn session_epoch(&self) -> u64 {
        self.session_epoch.lock().map(|epoch| *epoch).unwrap_or(0)
    }

    #[allow(dead_code)]
    pub fn set_session(&self, cookies: Option<String>, account: Option<Account>) {
        let _guard = lock_auth_commit();
        self.set_session_locked(cookies, account);
    }

    /// Clear an already logged-out session's in-memory state without bumping
    /// `session_epoch` (there is no active session to invalidate, and a
    /// concurrent QR/import flow using the same epoch must stay valid).
    /// Caller must hold `lock_auth_commit()`.
    pub(crate) fn clear_logged_out_state_locked(&self) {
        begin_cookie_session_locked(false);
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.account.lock() {
            *slot = None;
        }
        if let Ok(mut cache) = self.url_cache.lock() {
            cache.clear();
        }
        set_persistence_allowed(false);
    }

    /// Caller must hold `lock_auth_commit()`.
    pub(crate) fn set_session_locked(&self, cookies: Option<String>, account: Option<Account>) {
        let authenticated = cookies
            .as_deref()
            .is_some_and(crate::cookie_policy::has_auth_cookie);
        if let Ok(mut epoch) = self.session_epoch.lock() {
            *epoch = epoch.wrapping_add(1);
        }
        begin_cookie_session_locked(authenticated);
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = cookies;
        }
        if let Ok(mut slot) = self.account.lock() {
            *slot = account;
        }
        if let Ok(mut cache) = self.url_cache.lock() {
            cache.clear();
        }
        set_persistence_allowed(authenticated);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        begin_cookie_session_locked, cookie_epoch, cookie_session_authenticated,
        is_allowed_api_host, is_allowed_redirect_target, lock_auth_commit,
        merge_cookie_lines_into_jar, persistence_allowed, set_persistence_allowed,
    };

    fn allowed(url: &str) -> bool {
        let parsed = reqwest::Url::parse(url).expect("test URL must parse");
        is_allowed_redirect_target(&parsed)
    }

    #[test]
    fn redirect_target_must_be_https_and_allowlisted() {
        assert!(allowed("https://music.163.com/api/cloudsearch/pc"));
        assert!(allowed("https://interface.music.163.com/eapi/path"));
        assert!(allowed("https://p1.music.126.net/cover.jpg"));
        assert!(allowed(
            "https://clientlog.music.163.com/eapi/feedback/weblog"
        ));
        assert!(!allowed("http://music.163.com/api/cloudsearch/pc"));
        assert!(!allowed("https://localhost/secret"));
        assert!(!allowed("https://127.0.0.1/secret"));
        assert!(!allowed("https://music.163.com.evil.example/steal"));
        assert!(!allowed("https://evil126.net/steal"));
        assert!(!allowed("https://169.254.169.254/latest/meta-data"));
        assert!(!is_allowed_api_host(""));
        assert!(!is_allowed_api_host("music.163.com.evil.example"));
    }

    #[test]
    fn cookie_session_bump_keeps_epoch_and_auth_consistent() {
        let _guard = lock_auth_commit();
        let before = cookie_epoch();
        let identity = cookie_session_authenticated();
        begin_cookie_session_locked(!identity);
        assert_eq!(cookie_epoch(), before.wrapping_add(1));
        assert_eq!(cookie_session_authenticated(), !identity);
        begin_cookie_session_locked(identity);
        assert_eq!(cookie_epoch(), before.wrapping_add(2));
        assert_eq!(cookie_session_authenticated(), identity);
    }

    #[test]
    fn persistence_gate_can_be_disabled_and_restored() {
        let _guard = lock_auth_commit();
        let previous = persistence_allowed();
        set_persistence_allowed(false);
        assert!(!persistence_allowed());
        set_persistence_allowed(true);
        assert!(persistence_allowed());
        set_persistence_allowed(previous);
    }

    #[test]
    fn merge_blocks_protected_delete_and_stale_auth_lines() {
        let mut jar = crate::cookie_policy::cookie_map("MUSIC_U=live; NMTID=one");
        let outcome = merge_cookie_lines_into_jar(
            &mut jar,
            "MUSIC_U=live; Max-Age=-1\nMUSIC_U=old; Path=/\nNMTID=two; Path=/",
            1_700_000_000,
            Some("MUSIC_U=live; NMTID=one"),
            true,
        );
        assert_eq!(outcome.blocked, vec!["MUSIC_U".to_string()]);
        assert_eq!(outcome.stale_auth, vec!["MUSIC_U".to_string()]);
        assert!(!outcome.auth_changed);
        assert_eq!(jar.get("MUSIC_U").map(String::as_str), Some("live"));
        assert_eq!(jar.get("NMTID").map(String::as_str), Some("two"));
    }

    #[test]
    fn merge_allows_auth_update_when_no_live_jar_but_not_after_logout() {
        let mut jar = crate::cookie_policy::cookie_map("MUSIC_U=old");
        let outcome =
            merge_cookie_lines_into_jar(&mut jar, "MUSIC_U=new; Path=/", 1_700_000_000, None, true);
        assert!(outcome.auth_changed);
        assert_eq!(outcome.auth_updates.len(), 1);
        assert_eq!(outcome.auth_updates[0].0, "MUSIC_U");
        assert_eq!(jar.get("MUSIC_U").map(String::as_str), Some("new"));

        let mut cleared = std::collections::BTreeMap::new();
        let outcome = merge_cookie_lines_into_jar(
            &mut cleared,
            "MUSIC_U=new; Path=/",
            1_700_000_000,
            None,
            false,
        );
        assert!(!outcome.auth_changed);
        assert_eq!(outcome.stale_auth, vec!["MUSIC_U".to_string()]);
        assert!(!cleared.contains_key("MUSIC_U"));
    }
}
