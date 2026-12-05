use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const API_BASE: &str = "https://music.163.com";
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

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
            api,
            stream,
        }
    }

    /// Merge raw `Set-Cookie` header lines into the cookie jar used by direct
    /// reqwest calls. Expired cookies remove the previous value.
    pub fn merge_set_cookie(&self, raw: &str) {
        let mut jar = BTreeMap::new();
        if let Some(current) = self.cookie_header() {
            for part in current.split(';') {
                if let Some((name, value)) = part.trim().split_once('=') {
                    if !name.trim().is_empty() && !value.trim().is_empty() {
                        jar.insert(name.trim().to_string(), value.trim().to_string());
                    }
                }
            }
        }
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
            if expired {
                if name.eq_ignore_ascii_case("MUSIC_U")
                    || name.eq_ignore_ascii_case("MUSIC_R_U")
                    || name.eq_ignore_ascii_case("MUSIC_A")
                {
                    crate::logger::log(
                        "warn",
                        "auth",
                        &format!("cookie {name} removed by Set-Cookie"),
                    );
                }
                jar.remove(name);
            } else {
                if name.eq_ignore_ascii_case("MUSIC_U")
                    || name.eq_ignore_ascii_case("MUSIC_R_U")
                    || name.eq_ignore_ascii_case("MUSIC_A")
                {
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!("cookie {name} updated by Set-Cookie"),
                    );
                }
                jar.insert(name.to_string(), value.to_string());
            }
        }
        if jar.is_empty() {
            return;
        }
        let merged = jar
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = Some(merged);
        }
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
        if let Ok(mut slot) = self.cookies.lock() {
            *slot = cookies;
        }
    }

    pub fn account(&self) -> Option<Account> {
        self.account.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn session_epoch(&self) -> u64 {
        self.session_epoch.lock().map(|epoch| *epoch).unwrap_or(0)
    }

    pub fn set_session(&self, cookies: Option<String>, account: Option<Account>) {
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
    }
}
