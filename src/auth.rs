//! Login/session persistence and token renewal.
//!
//! Invariants (see `docs/session-refresh.md`; do not regress):
//! - Token renewal always uses `libnetease::login_refresh()` (eapi
//!   `POST https://interface.music.163.com/eapi/login/token/refresh`) for
//!   every session with `MUSIC_U`, including QR/import cookies that have no
//!   `MUSIC_R_U`. `MUSIC_R_U` is issued by the refresh response; it is not a
//!   prerequisite. Web/weapi `/weapi/login/token/refresh` returns
//!   `bizCode=400` without a new `MUSIC_U` and must not be used.
//! - Only a response that rotates `MUSIC_U` (new fingerprint plus a non-empty
//!   `__csrf`) counts as a successful renewal. A 200 without a new `MUSIC_U`
//!   is a failure.
//! - Renewal `Set-Cookie` lines are captured, filtered and merged into a local
//!   candidate, then committed atomically under session/cookie epoch guards.
//! - `Failed`, `Transient`, `Skipped` and `Kept` never clear credentials; only
//!   `NoCredentials`, `Unauthorized` after an independent account check, or a
//!   still-null account after a verified rotation may expire the session.

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::secure_store;
use crate::state::{Account, AppState, API_BASE};

/// Keep one process-wide writer: several request paths call save_cookies()
/// concurrently (home feed fans out parallel get_json calls), and the
/// temporary file name is shared by every thread.
static SAVE_LOCK: Mutex<()> = Mutex::new(());
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CHECK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Set when the server explicitly says the session is gone. Stops the
/// heartbeat from retrying a dead token every 15 minutes; cleared by a new
/// login or a successful restore.
static SESSION_EXPIRED: AtomicBool = AtomicBool::new(false);
/// Consecutive rejected/transient refreshes and the next allowed attempt.
/// A bizCode=400 is not a logout and must not pause refresh forever; it gets
/// a 30 minute / 2 hour / 6 hour backoff instead.
static REFRESH_FAILURES: AtomicU32 = AtomicU32::new(0);
static REFRESH_BACKOFF_UNTIL: AtomicU64 = AtomicU64::new(0);
const REFRESH_BACKOFF_STEPS_SECS: [u64; 3] = [30 * 60, 2 * 60 * 60, 6 * 60 * 60];
/// Set when a background heartbeat recovers an account after the UI had
/// already been told the session was unknown. The UI timer consumes this once
/// and re-applies the logged-in state.
static SESSION_REVIVED: AtomicBool = AtomicBool::new(false);

pub fn take_session_revived() -> bool {
    SESSION_REVIVED.swap(false, Ordering::Relaxed)
}

fn refresh_backoff_secs(failures: u32) -> u64 {
    let index = failures.saturating_sub(1) as usize;
    REFRESH_BACKOFF_STEPS_SECS[index.min(REFRESH_BACKOFF_STEPS_SECS.len() - 1)]
}

fn reset_refresh_backoff() {
    REFRESH_FAILURES.store(0, Ordering::Relaxed);
    REFRESH_BACKOFF_UNTIL.store(0, Ordering::Relaxed);
}

fn note_refresh_failure(reason: &str) {
    let failures = REFRESH_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    let wait = refresh_backoff_secs(failures);
    let until = unix_seconds().saturating_add(wait);
    REFRESH_BACKOFF_UNTIL.store(until, Ordering::Relaxed);
    crate::logger::log(
        "warn",
        "auth",
        &format!("refresh backoff failures={failures} wait={wait}s reason={reason}"),
    );
}

// The log from 2026-12-02 showed a 12.4h-old refresh being skipped by the old
// 24h interval, followed by a 301 ten minutes later. Six hours keeps the
// access token warmer without touching the login endpoint.
const REFRESH_INTERVAL_SECS: u64 = 6 * 60 * 60;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QrStart {
    pub unikey: String,
    pub qr_url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QrPoll {
    pub code: i32,
    pub message: String,
    pub account: Option<Account>,
}

/// Four-state session model. The UI must only show the QR login dialog for
/// `LoggedOut`; a network failure with saved credentials is `Offline` and
/// keeps the cached account/library visible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Unknown,
    LoggedOut,
    Offline(Option<Account>),
    LoggedIn(Account),
}

fn load_cached_account() -> Option<Account> {
    let text = fs::read_to_string(crate::paths::account_cache_path()).ok()?;
    let account: Account = serde_json::from_str(&text).ok()?;
    (!account.user_id.is_empty()).then_some(account)
}

/// Caller must hold `state::lock_auth_commit()`.
fn save_cached_account_locked(account: &Account) {
    let Ok(text) = serde_json::to_string(account) else {
        return;
    };
    let path = crate::paths::account_cache_path();
    let temporary = path.with_extension(format!(
        "json.tmp.{}.{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    if let Err(error) = fs::write(&temporary, &text) {
        let _ = fs::remove_file(&temporary);
        crate::logger::log(
            "warn",
            "auth",
            &format!("account cache write failed: {error}"),
        );
        return;
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        crate::logger::log(
            "warn",
            "auth",
            &format!("account cache rename failed: {error}"),
        );
    }
}

/// Caller must hold `state::lock_auth_commit()`.
fn clear_cached_account_locked() {
    let _ = fs::remove_file(crate::paths::account_cache_path());
}

/// Pure classification used by `auth_status`; network errors never become a
/// logout when saved credentials still exist.
fn classify_restore_outcome(
    has_saved_cookies: bool,
    fetched: &Result<Option<Account>, String>,
) -> SessionStatus {
    if !has_saved_cookies {
        return SessionStatus::LoggedOut;
    }
    match fetched {
        Ok(Some(account)) => SessionStatus::LoggedIn(account.clone()),
        Ok(None) => SessionStatus::LoggedOut,
        Err(_) => SessionStatus::Offline(load_cached_account()),
    }
}

fn auth_path() -> Result<PathBuf, String> {
    let path = crate::paths::auth_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("无法创建应用数据目录: {e}"))?;
    }
    Ok(path)
}

/// Result of loading `netease-auth.bin`. Only `Empty` is a clean logged-out
/// state; `Unreadable` means the file exists but could not be read, decrypted
/// or decoded, and must never trigger deletion of the DPAPI file, account
/// cache or C cookie jar.
#[derive(Debug, PartialEq, Eq)]
enum SavedCookiesOutcome {
    Empty,
    Valid(String),
    Unreadable(String),
}

/// Pure classification of a saved cookie file so the dangerous cases can be
/// tested without Windows DPAPI. `decrypt` only runs for non-empty file
/// contents.
fn classify_cookie_file(
    read_result: Result<Vec<u8>, std::io::Error>,
    decrypt: impl FnOnce(&[u8]) -> Result<Vec<u8>, String>,
) -> SavedCookiesOutcome {
    let encrypted = match read_result {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SavedCookiesOutcome::Empty;
        }
        Err(error) => {
            return SavedCookiesOutcome::Unreadable(format!("读取登录凭证失败: {error}"));
        }
    };
    if encrypted.is_empty() {
        return SavedCookiesOutcome::Empty;
    }
    let plain = match decrypt(&encrypted) {
        Ok(plain) => plain,
        Err(error) => return SavedCookiesOutcome::Unreadable(error),
    };
    match String::from_utf8(plain) {
        Ok(text) if text.trim().is_empty() => SavedCookiesOutcome::Empty,
        Ok(text) => SavedCookiesOutcome::Valid(text),
        Err(_) => SavedCookiesOutcome::Unreadable("登录凭证编码异常".to_string()),
    }
}

fn read_cookie_file(path: &Path) -> SavedCookiesOutcome {
    classify_cookie_file(fs::read(path), secure_store::unprotect)
}

fn load_cookies() -> SavedCookiesOutcome {
    match auth_path() {
        Ok(path) => read_cookie_file(&path),
        Err(error) => SavedCookiesOutcome::Unreadable(error),
    }
}

fn save_cookies(cookies: &str) -> Result<(), String> {
    let _guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = auth_path()?;
    let encrypted = secure_store::protect(cookies.as_bytes())?;
    let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&temporary, encrypted).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        let message = format!("写入登录凭证失败: {e}");
        crate::logger::log("warn", "auth", &format!("cookie save failed: {message}"));
        message
    })?;
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        let message = format!("写入登录凭证失败: {error}");
        crate::logger::log("warn", "auth", &format!("cookie save failed: {message}"));
        return Err(message);
    }
    crate::logger::log(
        "debug",
        "auth",
        &format!("cookie save ok len={}", cookies.len()),
    );
    Ok(())
}

fn clear_cookies() -> Result<(), String> {
    let _guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = auth_path()?;
    if path.exists() {
        fs::remove_file(path).map_err(|e| format!("清除登录凭证失败: {e}"))?;
    }
    Ok(())
}

fn cookie_map(cookies: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for part in cookies.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        if !name.trim().is_empty() && !value.trim().is_empty() {
            map.insert(name.trim().to_string(), value.trim().to_string());
        }
    }
    map
}

/// Fill a missing `__csrf` for a QR-login or imported candidate before its
/// first validation. This plain web GET is **not** token renewal and must
/// never be called from `refresh_session`: renewal always goes through
/// `libnetease::login_refresh` (eapi
/// `https://interface.music.163.com/eapi/login/token/refresh`), which works
/// for QR/import cookies without `MUSIC_R_U` (see `docs/session-refresh.md`).
async fn refresh_session_cookies(state: &AppState, cookies: &str) -> String {
    let mut jar = cookie_map(cookies);
    let request_epoch = crate::state::cookie_epoch();
    if let Ok(response) = state
        .api
        .get(API_BASE)
        .header(reqwest::header::COOKIE, cookies)
        .header(reqwest::header::REFERER, format!("{API_BASE}/"))
        .send()
        .await
    {
        merge_set_cookies(response.headers(), &mut jar, request_epoch);
    }
    let merged = cookie_header(&jar);
    if merged.is_empty() {
        cookies.to_string()
    } else {
        merged
    }
}

fn cookie_header(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn merge_set_cookies(
    headers: &reqwest::header::HeaderMap,
    jar: &mut BTreeMap<String, String>,
    request_epoch: u64,
) {
    let raw = headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let snapshot = crate::state::cookie_snapshot();
    let filtered = crate::cookie_policy::filter_set_cookies(
        &raw,
        &crate::cookie_policy::CookieFilterContext {
            request_authenticated: true,
            request_epoch,
            current_epoch: snapshot.epoch,
            current_authenticated: snapshot.authenticated,
            login_request: true,
            allow_auth_delete: false,
        },
    );
    crate::logger::log(
        "debug",
        "auth",
        &format!(
            "set-cookie source=refresh-session-cookies {}",
            filtered.summary()
        ),
    );
    crate::cookie_policy::merge_set_cookie_lines(jar, &filtered.kept);
}

fn account_from_json(json: &Value) -> Option<Account> {
    let profile = json.get("profile").unwrap_or(json);
    let user_id = profile.get("userId").map(|value| match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    })?;
    if user_id.is_empty() {
        return None;
    }
    Some(Account {
        user_id,
        nickname: profile
            .get("nickname")
            .and_then(Value::as_str)
            .unwrap_or("网易云用户")
            .to_string(),
        avatar_url: profile
            .get("avatarUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn payload_code(json: &Value) -> Option<i64> {
    match json.get("code") {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                text.parse().ok()
            }
        }
        _ => None,
    }
}

/// A successful HTTP response can still carry a NetEase business error. Only a
/// valid account payload or the explicit "not logged in" codes may be treated
/// as a null profile; missing/non-integer codes are errors, never success, and
/// risk-control/transient codes must keep the saved cookie.
fn classify_account_payload(http_status: u16, json: &Value) -> Result<Option<Account>, String> {
    if !(200..=299).contains(&http_status) {
        return Err(format!("账号信息读取失败: HTTP {http_status}"));
    }
    let Some(code) = payload_code(json) else {
        return Err("账号信息缺少有效的状态码".to_string());
    };
    if matches!(code, 0 | 200 | 301) {
        return Ok(account_from_json(json));
    }
    let message = json
        .get("message")
        .or_else(|| json.get("msg"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("网易云拒绝了账号检查");
    Err(format!("{message}（{code}）"))
}

const MAX_ACCOUNT_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

async fn fetch_account(state: &AppState, cookies: &str) -> Result<Option<Account>, String> {
    let request_epoch = crate::state::cookie_epoch();
    let request_authenticated = has_auth_cookie(cookies);
    let response = state
        .api
        .get(format!("{API_BASE}/api/nuser/account/get"))
        .header(reqwest::header::COOKIE, cookies)
        .header(reqwest::header::REFERER, format!("{API_BASE}/"))
        .send()
        .await
        .map_err(|e| format!("读取账号信息失败: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let error = format!("账号信息读取失败: HTTP {status}");
        crate::logger::log("warn", "auth", &format!("account check failed: {error}"));
        return Err(error);
    }
    let raw = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let bytes = crate::libnetease::read_response_limited(response, MAX_ACCOUNT_RESPONSE_BYTES)
        .await
        .map_err(|e| format!("账号信息读取失败: {e}"))?;
    let json: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("账号信息格式异常: {e}"))?;
    let result = classify_account_payload(status.as_u16(), &json);
    if let Err(error) = &result {
        crate::logger::log("warn", "auth", &format!("account check failed: {error}"));
        return Err(error.clone());
    }
    if matches!(&result, Ok(Some(_))) && !raw.is_empty() {
        let filtered = crate::libnetease::filter_response_set_cookies(
            &raw,
            "/api/nuser/account/get",
            request_authenticated,
            request_epoch,
        );
        let _auth = crate::state::lock_auth_commit();
        if crate::libnetease::apply_filtered_response_cookies_locked(
            &filtered,
            "/api/nuser/account/get",
            request_epoch,
        ) {
            let merge_epoch = crate::state::cookie_epoch();
            if state.merge_set_cookie_locked(&filtered.kept, "/api/nuser/account/get", merge_epoch)
            {
                persist_state_cookies_locked(state);
            }
        }
    }
    result
}

/// Account validation used before a candidate cookie set is allowed into the
/// live jars. It deliberately ignores response Set-Cookie headers so a
/// rejected/guest session cannot touch C, Rust or DPAPI state.
async fn fetch_account_quiet(state: &AppState, cookies: &str) -> Result<Option<Account>, String> {
    let response = state
        .api
        .get(format!("{API_BASE}/api/nuser/account/get"))
        .header(reqwest::header::COOKIE, cookies)
        .header(reqwest::header::REFERER, format!("{API_BASE}/"))
        .send()
        .await
        .map_err(|e| format!("读取账号信息失败: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("账号信息读取失败: HTTP {status}"));
    }
    let bytes = crate::libnetease::read_response_limited(response, MAX_ACCOUNT_RESPONSE_BYTES)
        .await
        .map_err(|e| format!("账号信息读取失败: {e}"))?;
    let json: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("账号信息格式异常: {e}"))?;
    classify_account_payload(status.as_u16(), &json)
}

async fn fetch_account_with_retry(state: &AppState, cookies: &str) -> Option<Account> {
    for attempt in 0..3 {
        match fetch_account(state, cookies).await {
            Ok(Some(account)) => return Some(account),
            Ok(None) | Err(_) if attempt < 2 => {
                tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            }
            _ => break,
        }
    }
    None
}

async fn fetch_account_with_retry_quiet(state: &AppState, cookies: &str) -> Option<Account> {
    for attempt in 0..3 {
        match fetch_account_quiet(state, cookies).await {
            Ok(Some(account)) => return Some(account),
            Ok(None) | Err(_) if attempt < 2 => {
                tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            }
            _ => break,
        }
    }
    None
}

const VERIFY_AFTER_REFRESH_ATTEMPTS: usize = 3;
const VERIFY_AFTER_REFRESH_DELAYS_MS: [u64; 2] = [350, 500];

/// Validate the account after a verified token rotation; shared by the startup
/// restore and `refresh_after_null_account`. Each attempt reads the newest live
/// jar because `fetch_account` may have merged rotated cookies. `Ok(None)` is
/// returned only when all attempts completed without an error and still saw
/// `account=null`; any error without a valid account becomes `Err` so callers
/// keep credentials offline instead of expiring them.
async fn verify_account_after_refresh(state: &AppState) -> Result<Option<Account>, String> {
    let mut last_error: Option<String> = None;
    for attempt in 0..VERIFY_AFTER_REFRESH_ATTEMPTS {
        let cookies = current_cookies(state);
        if !has_auth_cookie(&cookies) {
            return Err("账号复核时没有可用的登录凭证".to_string());
        }
        match fetch_account(state, &cookies).await {
            Ok(Some(account)) => return Ok(Some(account)),
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < VERIFY_AFTER_REFRESH_ATTEMPTS {
            tokio::time::sleep(std::time::Duration::from_millis(
                VERIFY_AFTER_REFRESH_DELAYS_MS[attempt],
            ))
            .await;
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

fn normalize_cookie_input(raw: &str) -> Result<String, String> {
    if raw.len() > 8192 {
        return Err("登录凭证过长".to_string());
    }
    const ALLOWED: &[&str] = &[
        "MUSIC_U",
        "MUSIC_R_U",
        "__csrf",
        "NMTID",
        "MUSIC_A",
        "MUSIC_A_T",
        "MUSIC_R_T",
        "_ntes_nnid",
        "_ntes_nuid",
        "JSESSIONID-WYYY",
        "WNMCID",
        "WEVNSM",
        "_iuqxldmzr_",
        "WM_NI",
        "WM_NIKE",
        "WM_TID",
    ];

    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim()
        .replace(['\r', '\n'], ";");
    let mut seen = BTreeSet::new();
    let mut pairs = Vec::new();
    for part in trimmed.split(';') {
        let part = part.trim();
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        let Some(canonical) = ALLOWED
            .iter()
            .find(|allowed| allowed.eq_ignore_ascii_case(name))
            .copied()
        else {
            continue;
        };
        if name.is_empty()
            || value.is_empty()
            || value.chars().any(char::is_control)
            || !seen.insert(canonical.to_string())
        {
            continue;
        }
        pairs.push(format!("{canonical}={value}"));
    }

    let normalized = pairs.join("; ");
    let has_auth_cookie = crate::cookie_policy::has_auth_cookie(&normalized);
    if !has_auth_cookie {
        return Err(
            "凭证中缺少 MUSIC_U/MUSIC_R_U/MUSIC_A，请从已登录的网页版复制 MUSIC_U 与 __csrf"
                .to_string(),
        );
    }
    Ok(normalized)
}

pub async fn qr_login_start(state: &AppState) -> Result<QrStart, String> {
    if let Some(account) = logged_in_account(state) {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "qr start skipped: already logged in user_id={}",
                account.user_id
            ),
        );
        return Err("当前已是登录状态，无需扫码".to_string());
    }
    let _guard = state.qr_poll_lock.lock().await;
    let (unikey, qr_url) = tokio::task::spawn_blocking(crate::libnetease::qr_start)
        .await
        .map_err(|e| format!("登录线程失败: {e}"))??;
    crate::logger::log(
        "debug",
        "auth",
        &format!("qr start key_len={} url_host=music.163.com", unikey.len()),
    );
    Ok(QrStart { unikey, qr_url })
}

fn poll_message(code: i32, raw: &str) -> String {
    match code {
        800 => "二维码已过期，请刷新".to_string(),
        -462 => "网易要求完成人机验证，请更换网络后重试".to_string(),
        8821 => "网易要求升级登录方式，请更换网络后重试".to_string(),
        8810 => "当前网络存在安全风险，请更换网络后重试".to_string(),
        -460 => "检测到网络环境风险，请稍后再试".to_string(),
        _ if !raw.is_empty() => raw.to_string(),
        _ => format!("登录状态异常（{code}），请刷新二维码重试"),
    }
}

fn has_auth_cookie(cookies: &str) -> bool {
    crate::cookie_policy::has_auth_cookie(cookies)
}

fn has_csrf_cookie(cookies: &str) -> bool {
    has_cookie(cookies, "__csrf")
}

fn has_cookie(cookies: &str, expected: &str) -> bool {
    cookies.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        name.eq_ignore_ascii_case(expected) && !value.trim().is_empty()
    })
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn refresh_marker_path() -> PathBuf {
    crate::paths::data_dir().join("netease-refresh.txt")
}

fn last_refresh_unix() -> Option<u64> {
    fs::read_to_string(refresh_marker_path())
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Record the last successful login, import or verified token rotation. The
/// marker is only used to throttle the next renewal to 6h; failed attempts
/// live in memory (`REFRESH_FAILURES`/`REFRESH_BACKOFF_UNTIL`) so a restart
/// may retry once immediately against the old marker.
fn mark_refresh_success() {
    let now = unix_seconds();
    if let Err(error) = fs::write(refresh_marker_path(), now.to_string()) {
        crate::logger::log(
            "warn",
            "auth",
            &format!("refresh marker write failed: {error}"),
        );
    }
}

fn current_cookies(state: &AppState) -> String {
    let jar = crate::libnetease::cookie_header();
    if jar.trim().is_empty() {
        state.cookie_header().unwrap_or_default()
    } else {
        jar
    }
}

fn cookie_summary(cookies: &str) -> String {
    let mut names = BTreeSet::new();
    let mut music_u = false;
    let mut music_r_u = false;
    let mut music_a = false;
    let mut csrf = false;
    let mut nmtid = false;
    let mut sdevice = false;
    let mut fingerprints = Vec::new();
    for part in cookies.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || value.trim().is_empty() {
            continue;
        }
        names.insert(name.to_string());
        if name.eq_ignore_ascii_case("MUSIC_U") {
            music_u = true;
            fingerprints.push(format!(
                "MUSIC_U:{}",
                crate::cookie_policy::cookie_fingerprint(value)
            ));
        } else if name.eq_ignore_ascii_case("MUSIC_R_U") {
            music_r_u = true;
            fingerprints.push(format!(
                "MUSIC_R_U:{}",
                crate::cookie_policy::cookie_fingerprint(value)
            ));
        } else if name.eq_ignore_ascii_case("MUSIC_A") {
            music_a = true;
            fingerprints.push(format!(
                "MUSIC_A:{}",
                crate::cookie_policy::cookie_fingerprint(value)
            ));
        } else if name.eq_ignore_ascii_case("__csrf") {
            csrf = true;
            fingerprints.push(format!(
                "__csrf:{}",
                crate::cookie_policy::cookie_fingerprint(value)
            ));
        } else if name.eq_ignore_ascii_case("NMTID") {
            nmtid = true;
        } else if name.eq_ignore_ascii_case("sDeviceId") {
            sdevice = true;
        }
    }
    format!(
        "count={} names={} MUSIC_U={music_u} MUSIC_R_U={music_r_u} MUSIC_A={music_a} __csrf={csrf} NMTID={nmtid} sDeviceId={sdevice} fp=[{}]",
        names.len(),
        names.iter().cloned().collect::<Vec<_>>().join(","),
        fingerprints.join(",")
    )
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshClass {
    Ok,
    Unauthorized,
    Failed,
    Transient,
}

fn classify_refresh(http_status: i64, code: i64, biz_code: Option<i64>) -> RefreshClass {
    if http_status == 0 || http_status == 429 || http_status >= 500 {
        return RefreshClass::Transient;
    }
    if http_status == 401 {
        return RefreshClass::Unauthorized;
    }
    if code == 301 || code == 504 || biz_code == Some(504) {
        return RefreshClass::Unauthorized;
    }
    if code != 200 {
        return RefreshClass::Failed;
    }
    match biz_code {
        None | Some(200) | Some(201) => RefreshClass::Ok,
        Some(400) => RefreshClass::Failed,
        Some(504) => RefreshClass::Unauthorized,
        Some(_) => RefreshClass::Failed,
    }
}

/// Whether a session is allowed to call the eapi token refresh
/// (`https://interface.music.163.com/eapi/login/token/refresh`).
///
/// `MUSIC_R_U` is intentionally not checked: QR-login and imported cookies
/// usually lack it, and NetEase issues it from the refresh response itself.
/// See `docs/session-refresh.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshPrecondition {
    Ready,
    NoCredentials,
    MissingCsrf,
}

fn refresh_precondition(cookies: &str) -> RefreshPrecondition {
    if !has_cookie(cookies, "MUSIC_U") {
        RefreshPrecondition::NoCredentials
    } else if !has_csrf_cookie(cookies) {
        RefreshPrecondition::MissingCsrf
    } else {
        RefreshPrecondition::Ready
    }
}

/// The candidate must carry a non-empty `MUSIC_U` whose fingerprint differs
/// from the request jar. Changes to os/NMTID/__csrf or a first-time
/// `MUSIC_R_U` do not count as a rotation.
fn refresh_music_u_rotated(before: &str, candidate: &str) -> bool {
    let Some(candidate_music_u) = crate::cookie_policy::cookie_value(candidate, "MUSIC_U") else {
        return false;
    };
    let candidate_fp = crate::cookie_policy::cookie_fingerprint(candidate_music_u);
    let before_fp = crate::cookie_policy::cookie_value(before, "MUSIC_U")
        .map(crate::cookie_policy::cookie_fingerprint);
    before_fp.as_deref() != Some(candidate_fp.as_str())
}

/// A token refresh only counts as successful when `MUSIC_U` actually rotated
/// to a new value and the candidate still has a non-empty `__csrf` needed by
/// the next refresh. An HTTP 200 without a new `MUSIC_U` is a failure.
fn refresh_rotation_succeeded(before: &str, candidate: &str) -> bool {
    refresh_music_u_rotated(before, candidate) && has_csrf_cookie(candidate)
}

/// Build a local candidate cookie jar from the request jar and raw response
/// `Set-Cookie` lines without touching the live C jar, Rust mirror or DPAPI.
/// A stale `request_epoch` filters every line out, so callers still reject the
/// result when the cookie epoch moved.
fn build_refresh_candidate(
    before: &str,
    raw_set_cookies: &str,
    request_epoch: u64,
    current_epoch: u64,
) -> (String, crate::cookie_policy::FilteredSetCookies) {
    let filtered = if raw_set_cookies.trim().is_empty() {
        crate::cookie_policy::FilteredSetCookies::default()
    } else {
        crate::cookie_policy::filter_set_cookies(
            raw_set_cookies,
            &crate::cookie_policy::CookieFilterContext {
                request_authenticated: true,
                request_epoch,
                current_epoch,
                current_authenticated: true,
                login_request: true,
                allow_auth_delete: false,
            },
        )
    };
    let mut jar = cookie_map(before);
    crate::cookie_policy::merge_set_cookie_lines(&mut jar, &filtered.kept);
    (cookie_header(&jar), filtered)
}

#[derive(Debug)]
pub enum SessionRefresh {
    /// Refresh was not attempted or its result was discarded because another
    /// refresh holds the lock, backoff is active, or the session/cookie epoch
    /// changed. This is not proof that the credentials are invalid.
    Skipped,
    /// There is no auth cookie to refresh. Unlike `Skipped`, this is a real
    /// logged-out state and must not keep the app in an offline retry loop.
    NoCredentials,
    Ok {
        rotated: bool,
        biz_code: Option<i64>,
    },
    /// The token endpoint rejected the refresh, but an independent account
    /// lookup proved the credentials still belong to a valid account. Keep
    /// the live session intact instead of expiring it.
    Kept {
        account: Account,
        message: String,
    },
    Unauthorized {
        code: i64,
        biz_code: Option<i64>,
        message: String,
    },
    Failed {
        code: i64,
        biz_code: Option<i64>,
        message: String,
    },
    Transient {
        message: String,
    },
}

/// How a successful account lookup that returned no profile must be handled.
///
/// A completed account lookup with `profile == null` is only proof of logout
/// when the token refresh could not produce a renewable session: `NoCredentials`
/// (nothing left to try), `Unauthorized` (already confirmed dead by an
/// independent account check) or a completed rotation that still sees no
/// account. A rejected refresh (`Failed`), transport error (`Transient`),
/// inconclusive skip (`Skipped`), `Kept` session or non-rotating `Ok` keeps
/// the credentials for an offline/backoff retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NullAccountOutcome {
    LoggedOut,
    Offline,
}

fn null_account_outcome(refresh: &SessionRefresh) -> NullAccountOutcome {
    match refresh {
        SessionRefresh::Failed { .. }
        | SessionRefresh::Transient { .. }
        | SessionRefresh::Skipped
        | SessionRefresh::Kept { .. }
        | SessionRefresh::Ok { rotated: false, .. } => NullAccountOutcome::Offline,
        SessionRefresh::NoCredentials
        | SessionRefresh::Unauthorized { .. }
        | SessionRefresh::Ok { rotated: true, .. } => NullAccountOutcome::LoggedOut,
    }
}

/// A recovered account may only be written after every await point completed
/// and the session is still the one that was checked.
fn recovery_write_allowed(
    current_epoch: u64,
    expected_epoch: u64,
    session_expired: bool,
    has_auth: bool,
) -> bool {
    current_epoch == expected_epoch && !session_expired && has_auth
}

/// A verified refresh commit may clear the explicit-expiry marker only after
/// the session epoch and auth cookie were re-checked.
fn should_clear_session_expired(current_epoch: u64, expected_epoch: u64, has_auth: bool) -> bool {
    current_epoch == expected_epoch && has_auth
}

fn rotation_validation_matches(
    expected: Option<&Account>,
    result: &Result<Option<Account>, String>,
) -> bool {
    match (expected, result) {
        (Some(expected), Ok(Some(found))) => expected.user_id == found.user_id,
        (None, Ok(Some(_))) => true,
        _ => false,
    }
}

/// Apply verified refresh cookies to the C jar, Rust mirror and DPAPI file.
/// Caller must hold `state::lock_auth_commit()`; epoch/expired checks happen
/// inside the same critical section so no stale refresh can overwrite a newer
/// login, logout or expiry.
fn persist_refreshed_cookies_locked(
    state: &AppState,
    cookies: &str,
    reason: &str,
    expected_session_epoch: u64,
) -> bool {
    if !has_auth_cookie(cookies)
        || state.session_epoch() != expected_session_epoch
        || SESSION_EXPIRED.load(Ordering::Relaxed)
    {
        crate::logger::log(
            "info",
            "auth",
            &format!("{reason} cookies discarded: session changed or expired"),
        );
        return false;
    }
    crate::libnetease::set_cookies(cookies);
    crate::libnetease::clear_pending_set_cookies(reason);
    state.set_cookies_locked(Some(cookies.to_string()));
    if state.session_epoch() != expected_session_epoch {
        crate::logger::log(
            "info",
            "auth",
            &format!("{reason} persistence skipped: session changed"),
        );
        return false;
    }
    match save_cookies(cookies) {
        Ok(()) => true,
        Err(error) => {
            crate::logger::log(
                "warn",
                "auth",
                &format!("{reason} cookie save failed: {error}"),
            );
            false
        }
    }
}

/// Commit verified candidate cookies to the C jar, Rust mirror and DPAPI file.
/// Returns `None` when the commit was discarded because the session, expiry
/// flag or cookie epoch no longer matches (nothing is written); otherwise
/// `Some(persisted)` reports whether the DPAPI file write succeeded. Backoff
/// and the refresh marker are left to the caller so a failed persist is never
/// recorded as a successful renewal.
fn commit_refreshed_cookies(
    state: &AppState,
    cookies: &str,
    reason: &str,
    expected_session_epoch: u64,
    expected_cookie_epoch: Option<u64>,
) -> Option<bool> {
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != expected_session_epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
        crate::logger::log(
            "info",
            "auth",
            &format!("{reason} commit discarded: session changed or expired"),
        );
        return None;
    }
    if let Some(expected_cookie_epoch) = expected_cookie_epoch {
        if crate::state::cookie_epoch() != expected_cookie_epoch {
            crate::logger::log(
                "info",
                "auth",
                &format!("{reason} commit discarded: cookie epoch changed"),
            );
            return None;
        }
    }
    if !has_auth_cookie(cookies) {
        crate::logger::log(
            "info",
            "auth",
            &format!("{reason} commit discarded: no auth cookie"),
        );
        return None;
    }
    if !should_clear_session_expired(
        state.session_epoch(),
        expected_session_epoch,
        has_auth_cookie(cookies),
    ) {
        crate::logger::log(
            "info",
            "auth",
            &format!("{reason} commit discarded: session/auth check failed"),
        );
        return None;
    }
    let persisted =
        persist_refreshed_cookies_locked(state, cookies, reason, expected_session_epoch);
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    Some(persisted)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshSchedule {
    /// Normal 6h cadence: respects failure backoff.
    Scheduled,
    /// An independent account check already returned `null` (heartbeat or
    /// startup restore), so waiting out routine failure backoff can miss the
    /// renewal window. Still respects the refresh lock, precondition and
    /// session/cookie epoch guards.
    ForcedAfterNullAccount,
}

impl RefreshSchedule {
    fn bypasses_backoff(self) -> bool {
        matches!(self, Self::ForcedAfterNullAccount)
    }
}

fn refresh_backoff_blocks(
    schedule: RefreshSchedule,
    failures: u32,
    backoff_until: u64,
    now: u64,
) -> bool {
    !schedule.bypasses_backoff() && failures > 0 && backoff_until > now
}

/// Renew the login token through the eapi mobile channel
/// `POST https://interface.music.163.com/eapi/login/token/refresh` for every
/// session with `MUSIC_U` (QR/import cookies included; `MUSIC_R_U` is not a
/// prerequisite). See `docs/session-refresh.md` for the invariants.
///
/// The response Set-Cookie lines were captured by `libnetease::login_refresh`
/// and never touched the live jars. They are filtered and merged into a local
/// candidate first, then committed in one epoch-guarded transaction. Failures
/// are classified so a network blip, a rejected request or a 200 without a new
/// `MUSIC_U` never looks like a real logout or clears credentials.
pub async fn refresh_session(state: &AppState) -> SessionRefresh {
    refresh_session_with_schedule(state, RefreshSchedule::Scheduled).await
}

/// `account=null` is an explicit signal from an independent account check;
/// try one renewal even if a previous failure left routine backoff active.
async fn refresh_session_forced(state: &AppState) -> SessionRefresh {
    refresh_session_with_schedule(state, RefreshSchedule::ForcedAfterNullAccount).await
}

async fn refresh_session_with_schedule(
    state: &AppState,
    schedule: RefreshSchedule,
) -> SessionRefresh {
    let initial = current_cookies(state);
    if refresh_precondition(&initial) == RefreshPrecondition::NoCredentials {
        crate::logger::log("debug", "auth", "refresh skipped: no MUSIC_U auth cookie");
        return SessionRefresh::NoCredentials;
    }
    let Ok(_guard) = REFRESH_LOCK.try_lock() else {
        crate::logger::log("debug", "auth", "refresh skipped: already running");
        return SessionRefresh::Skipped;
    };
    let now = unix_seconds();
    let failures = REFRESH_FAILURES.load(Ordering::Relaxed);
    let backoff_until = REFRESH_BACKOFF_UNTIL.load(Ordering::Relaxed);
    if refresh_backoff_blocks(schedule, failures, backoff_until, now) {
        crate::logger::log(
            "debug",
            "auth",
            &format!(
                "refresh skipped: backoff remaining={}s failures={failures}",
                backoff_until.saturating_sub(now)
            ),
        );
        return SessionRefresh::Skipped;
    }
    if schedule.bypasses_backoff() && failures > 0 && backoff_until > now {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "refresh forced after account=null: bypassing backoff remaining={}s failures={failures}",
                backoff_until.saturating_sub(now)
            ),
        );
    }
    let (before, epoch) = {
        let _auth = crate::state::lock_auth_commit();
        let before = current_cookies(state);
        match refresh_precondition(&before) {
            RefreshPrecondition::Ready => {}
            RefreshPrecondition::NoCredentials => {
                crate::logger::log("debug", "auth", "refresh skipped: no MUSIC_U auth cookie");
                return SessionRefresh::NoCredentials;
            }
            RefreshPrecondition::MissingCsrf => {
                crate::logger::log(
                    "warn",
                    "auth",
                    "refresh skipped: missing __csrf; keeping credentials",
                );
                note_refresh_failure("missing-csrf");
                return SessionRefresh::Failed {
                    code: 0,
                    biz_code: None,
                    message: "续期缺少 __csrf".to_string(),
                };
            }
        }
        (before, state.session_epoch())
    };
    crate::logger::log(
        "info",
        "auth",
        &format!("refresh start {}", cookie_summary(&before)),
    );
    let report = match tokio::task::spawn_blocking(crate::libnetease::login_refresh).await {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => {
            if state.session_epoch() != epoch {
                return SessionRefresh::Skipped;
            }
            note_refresh_failure("transport");
            crate::logger::log(
                "warn",
                "auth",
                &format!("refresh transport failed: {error}"),
            );
            return SessionRefresh::Transient { message: error };
        }
        Err(error) => {
            if state.session_epoch() != epoch {
                return SessionRefresh::Skipped;
            }
            note_refresh_failure("thread");
            let message = format!("登录续期线程失败: {error}");
            crate::logger::log("warn", "auth", &format!("refresh thread failed: {error}"));
            return SessionRefresh::Transient { message };
        }
    };
    if state.session_epoch() != epoch {
        crate::logger::log("info", "auth", "refresh discarded: session changed");
        return SessionRefresh::Skipped;
    }
    let current_cookie_epoch = crate::state::cookie_epoch();
    if current_cookie_epoch != report.request_epoch {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "refresh discarded: cookie epoch changed request_epoch={} current_epoch={current_cookie_epoch}",
                report.request_epoch
            ),
        );
        return SessionRefresh::Skipped;
    }
    let message = if report.message.is_empty() {
        "-".to_string()
    } else {
        report.message.clone()
    };
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "refresh response http={} code={} bizCode={} bizCodeRaw={} bizCodeType={} message={}",
            report.http_status,
            report.code,
            report
                .biz_code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            report.biz_code_raw.as_deref().unwrap_or("-"),
            report.biz_code_type,
            message
        ),
    );
    let request_cookies = report.request_cookies.clone();
    let (candidate, filtered) = build_refresh_candidate(
        &request_cookies,
        &report.raw_set_cookies,
        report.request_epoch,
        current_cookie_epoch,
    );
    crate::logger::log(
        "debug",
        "auth",
        &format!("set-cookie source=refresh-token {}", filtered.summary()),
    );
    let rotated = refresh_rotation_succeeded(&request_cookies, &candidate);
    match classify_refresh(report.http_status, report.code, report.biz_code) {
        RefreshClass::Ok => {
            if !rotated {
                crate::logger::log(
                    "warn",
                    "auth",
                    &format!(
                        "refresh ok without new MUSIC_U; keeping credentials {}",
                        cookie_summary(&candidate)
                    ),
                );
                note_refresh_failure("no-new-music-u");
                return SessionRefresh::Failed {
                    code: report.code,
                    biz_code: report.biz_code,
                    message: "续期未返回新的 MUSIC_U".to_string(),
                };
            }
            match commit_refreshed_cookies(
                state,
                &candidate,
                "refresh-ok",
                epoch,
                Some(report.request_epoch),
            ) {
                None => {
                    crate::logger::log("info", "auth", "refresh ok discarded: state changed");
                    SessionRefresh::Skipped
                }
                Some(persisted) => {
                    if persisted {
                        mark_refresh_success();
                        reset_refresh_backoff();
                    } else {
                        crate::logger::log(
                            "warn",
                            "auth",
                            "refresh ok but cookie persistence failed; retrying after backoff",
                        );
                        note_refresh_failure("persist-failed");
                    }
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!(
                            "refresh ok rotated=true persisted={persisted} {}",
                            cookie_summary(&candidate)
                        ),
                    );
                    SessionRefresh::Ok {
                        rotated: true,
                        biz_code: report.biz_code,
                    }
                }
            }
        }
        RefreshClass::Failed => {
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "refresh rejected code={} bizCodeRaw={} bizCodeType={} rotated={rotated} message={message}",
                    report.code,
                    report.biz_code_raw.as_deref().unwrap_or("-"),
                    report.biz_code_type
                ),
            );
            // The endpoint may still have rotated MUSIC_U before rejecting the
            // request. Validate that candidate quietly against the same account
            // and persist it only when it is provably valid; no live jar was
            // touched, so nothing needs to be rolled back.
            if rotated {
                let expected_account = state.account();
                let validated = fetch_account_quiet(state, &candidate).await;
                if state.session_epoch() != epoch
                    || SESSION_EXPIRED.load(Ordering::Relaxed)
                    || crate::state::cookie_epoch() != report.request_epoch
                {
                    crate::logger::log(
                        "info",
                        "auth",
                        "refresh rejected rotation discarded: session or cookie epoch changed",
                    );
                    return SessionRefresh::Skipped;
                }
                if rotation_validation_matches(expected_account.as_ref(), &validated) {
                    if let Ok(Some(account)) = validated {
                        match commit_refreshed_cookies(
                            state,
                            &candidate,
                            "refresh-rejected-rotation",
                            epoch,
                            Some(report.request_epoch),
                        ) {
                            None => {
                                crate::logger::log(
                                    "info",
                                    "auth",
                                    "refresh rejected rotation discarded: state changed",
                                );
                                return SessionRefresh::Skipped;
                            }
                            Some(persisted) => {
                                if !persisted {
                                    crate::logger::log(
                                        "warn",
                                        "auth",
                                        "refresh rejected rotation validated but persist failed",
                                    );
                                }
                                crate::logger::log(
                                    "info",
                                    "auth",
                                    &format!(
                                        "refresh rejected rotation kept user_id={} persisted={persisted} {}",
                                        account.user_id,
                                        cookie_summary(&candidate)
                                    ),
                                );
                                note_refresh_failure("rejected-rotation-kept");
                                return SessionRefresh::Kept {
                                    account,
                                    message: "refresh rejected but rotated cookies validated"
                                        .to_string(),
                                };
                            }
                        }
                    }
                } else {
                    crate::logger::log(
                        "warn",
                        "auth",
                        "refresh rejected rotated cookies failed account validation; keeping previous cookies",
                    );
                }
            }
            note_refresh_failure("rejected");
            SessionRefresh::Failed {
                code: report.code,
                biz_code: report.biz_code,
                message,
            }
        }
        RefreshClass::Unauthorized => {
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "refresh unauthorized code={} bizCodeRaw={} rotated={rotated}; checking account independently",
                    report.code,
                    report.biz_code_raw.as_deref().unwrap_or("-")
                ),
            );
            // A refresh 301/504/401 can mean an invalid token, but the request
            // shape or a transient edge can also produce it. Captured cookies
            // never touched the live jar, so do one independent account lookup
            // on the request cookies before keeping or expiring the session.
            if state.session_epoch() != epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
                crate::logger::log(
                    "info",
                    "auth",
                    "refresh account check skipped: session changed",
                );
                return SessionRefresh::Skipped;
            }
            let account_check = fetch_account(state, &request_cookies).await;
            if state.session_epoch() != epoch {
                crate::logger::log(
                    "info",
                    "auth",
                    "refresh account check discarded: session changed",
                );
                return SessionRefresh::Skipped;
            }
            match account_check {
                Ok(Some(account)) => {
                    let allowed = {
                        let _auth = crate::state::lock_auth_commit();
                        if state.session_epoch() != epoch || SESSION_EXPIRED.load(Ordering::Relaxed)
                        {
                            false
                        } else {
                            save_cached_account_locked(&account);
                            true
                        }
                    };
                    if !allowed {
                        return SessionRefresh::Skipped;
                    }
                    note_refresh_failure("unauthorized-kept");
                    crate::logger::log(
                        "warn",
                        "auth",
                        &format!(
                            "refresh unauthorized but account still valid user_id={}; keeping session",
                            account.user_id
                        ),
                    );
                    SessionRefresh::Kept {
                        account,
                        message: "refresh unauthorized but account valid".to_string(),
                    }
                }
                Ok(None) => {
                    crate::logger::log(
                        "warn",
                        "auth",
                        "refresh unauthorized confirmed by account=null",
                    );
                    if !expire_if_current(state, epoch) {
                        return SessionRefresh::Skipped;
                    }
                    SessionRefresh::Unauthorized {
                        code: report.code,
                        biz_code: report.biz_code,
                        message: message.clone(),
                    }
                }
                Err(error) => {
                    if state.session_epoch() != epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
                        return SessionRefresh::Skipped;
                    }
                    note_refresh_failure("unauthorized-check-error");
                    crate::logger::log(
                        "warn",
                        "auth",
                        &format!(
                            "refresh unauthorized; independent account check failed: {error}; keeping session"
                        ),
                    );
                    SessionRefresh::Transient { message: error }
                }
            }
        }
        RefreshClass::Transient => {
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "refresh transient http={} code={} message={message}",
                    report.http_status, report.code
                ),
            );
            note_refresh_failure("transient");
            SessionRefresh::Transient { message }
        }
    }
}

/// Refresh at most once per 6h. Called at startup, after a heartbeat, and
/// from the window-restore path.
pub async fn refresh_if_due(state: &AppState) -> SessionRefresh {
    if SESSION_EXPIRED.load(Ordering::Relaxed) {
        return SessionRefresh::Skipped;
    }
    let cookies = current_cookies(state);
    if !has_auth_cookie(&cookies) {
        return SessionRefresh::Skipped;
    }
    let now = unix_seconds();
    let failures = REFRESH_FAILURES.load(Ordering::Relaxed);
    let backoff_until = REFRESH_BACKOFF_UNTIL.load(Ordering::Relaxed);
    if failures > 0 && backoff_until > now {
        crate::logger::log(
            "debug",
            "auth",
            &format!(
                "refresh not due backoff={}s failures={failures}",
                backoff_until.saturating_sub(now)
            ),
        );
        return SessionRefresh::Skipped;
    }
    // A failed attempt keeps its own shorter backoff. Only a clean streak
    // uses the normal 6h interval.
    if failures == 0 {
        if let Some(last) = last_refresh_unix() {
            let age = now.saturating_sub(last);
            if age < REFRESH_INTERVAL_SECS {
                crate::logger::log("debug", "auth", &format!("refresh not due age={age}s"));
                return SessionRefresh::Skipped;
            }
        }
    }
    refresh_session(state).await
}

/// Lightweight account check. Network errors are returned as Err so callers
/// can keep the existing session instead of treating them as a logout.
pub async fn verify_session(state: &AppState) -> Result<Option<Account>, String> {
    let cookies = current_cookies(state);
    if !has_auth_cookie(&cookies) {
        return Ok(None);
    }
    match fetch_account(state, &cookies).await {
        Ok(Some(account)) => {
            crate::logger::log(
                "debug",
                "auth",
                &format!(
                    "heartbeat ok user_id={} {}",
                    account.user_id,
                    cookie_summary(&cookies)
                ),
            );
            Ok(Some(account))
        }
        Ok(None) => {
            crate::logger::log(
                "warn",
                "auth",
                &format!("heartbeat account=null {}", cookie_summary(&cookies)),
            );
            Ok(None)
        }
        Err(error) => {
            crate::logger::log("warn", "auth", &format!("heartbeat error={error}"));
            Err(error)
        }
    }
}

fn live_cookies_or(state: &AppState, fallback: &str) -> String {
    let live = current_cookies(state);
    if live.trim().is_empty() {
        fallback.to_string()
    } else {
        live
    }
}

/// Install an account that was verified after an await point. The caller must
/// not write any state before the session epoch and expiry flag are re-checked
/// here.
fn install_recovered_account(
    state: &AppState,
    epoch: u64,
    account: Account,
    fallback_cookies: &str,
) -> bool {
    let _auth = crate::state::lock_auth_commit();
    let live = live_cookies_or(state, fallback_cookies);
    if !recovery_write_allowed(
        state.session_epoch(),
        epoch,
        SESSION_EXPIRED.load(Ordering::Relaxed),
        has_auth_cookie(&live),
    ) {
        crate::logger::log(
            "info",
            "auth",
            "recovered account discarded: session changed, expired, or no auth cookie",
        );
        return false;
    }
    save_cached_account_locked(&account);
    if state.account().as_ref() == Some(&account) {
        return true;
    }
    // Re-check immediately before bumping the session epoch so a concurrent
    // login/expire cannot be overwritten by this recovery.
    let live = live_cookies_or(state, fallback_cookies);
    if !recovery_write_allowed(
        state.session_epoch(),
        epoch,
        SESSION_EXPIRED.load(Ordering::Relaxed),
        has_auth_cookie(&live),
    ) {
        crate::logger::log(
            "info",
            "auth",
            "recovered account discarded: session changed before install",
        );
        return false;
    }
    state.set_session_locked(Some(live), Some(account));
    // The startup UI may already have reported Unknown; ask the main timer
    // to re-apply the recovered account once.
    SESSION_REVIVED.store(true, Ordering::Relaxed);
    true
}

fn expire_if_current(state: &AppState, expected_epoch: u64) -> bool {
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != expected_epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
        return false;
    }
    expire_session_locked(state, expected_epoch)
}

/// Shared null-account handling for both the recovery and steady-state
/// heartbeat paths: try one refresh, then classify whether the session was
/// recovered, kept offline, or confirmed dead. All awaits happen before any
/// session write, and every write is guarded by the captured epoch.
async fn refresh_after_null_account(
    state: &AppState,
    epoch: u64,
    fallback_cookies: &str,
    context: &str,
) {
    crate::logger::log(
        "warn",
        "auth",
        &format!("{context}: account=null; attempting refresh"),
    );
    let refresh = refresh_session_forced(state).await;
    if state.session_epoch() != epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
        return;
    }
    match refresh {
        SessionRefresh::Ok { rotated, biz_code } => {
            crate::logger::log(
                "info",
                "auth",
                &format!("session refresh ok rotated={rotated} bizCode={biz_code:?}"),
            );
            match verify_account_after_refresh(state).await {
                Ok(Some(account)) => {
                    let user_id = account.user_id.clone();
                    if install_recovered_account(state, epoch, account, fallback_cookies) {
                        crate::logger::log(
                            "info",
                            "auth",
                            &format!("session recovered user_id={user_id}"),
                        );
                    }
                }
                Ok(None) => {
                    if state.session_epoch() != epoch {
                        return;
                    }
                    crate::logger::log(
                        "warn",
                        "auth",
                        "session still invalid after refresh; clearing credentials",
                    );
                    let _ = expire_if_current(state, epoch);
                }
                Err(error) => crate::logger::log(
                    "warn",
                    "auth",
                    &format!("session verify after refresh failed; keeping credentials: {error}"),
                ),
            }
        }
        SessionRefresh::Kept { account, message } => {
            crate::logger::log(
                "info",
                "auth",
                &format!("session refresh kept credentials: {message}"),
            );
            if install_recovered_account(state, epoch, account, fallback_cookies) {
                crate::logger::log("info", "auth", "session kept after refresh");
            }
        }
        SessionRefresh::Unauthorized {
            code,
            biz_code,
            message,
        } => {
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "session expired (refresh unauthorized code={code} bizCode={biz_code:?} message={message})"
                ),
            );
            let _ = expire_if_current(state, epoch);
        }
        outcome => match null_account_outcome(&outcome) {
            NullAccountOutcome::Offline => match &outcome {
                SessionRefresh::Failed {
                    code,
                    biz_code,
                    message,
                } => {
                    crate::logger::log(
                        "warn",
                        "auth",
                        &format!(
                            "session refresh rejected (code={code} bizCode={biz_code:?} message={message}); keeping credentials for backoff retry"
                        ),
                    );
                }
                SessionRefresh::Transient { message } => {
                    crate::logger::log(
                        "warn",
                        "auth",
                        &format!(
                            "session check failed (transient): {message}; keeping credentials"
                        ),
                    );
                }
                SessionRefresh::Skipped => {
                    crate::logger::log(
                        "info",
                        "auth",
                        "session check skipped (refresh busy/backoff); keeping credentials",
                    );
                }
                _ => {}
            },
            NullAccountOutcome::LoggedOut => {
                if matches!(&outcome, SessionRefresh::NoCredentials) {
                    crate::logger::log(
                        "info",
                        "auth",
                        "heartbeat account=null with no auth cookie; clearing credentials",
                    );
                }
                crate::logger::log(
                    "warn",
                    "auth",
                    "heartbeat account=null and no renewable session; clearing credentials",
                );
                if !expire_if_current(state, epoch) {
                    crate::logger::log(
                        "info",
                        "auth",
                        "expire skipped: session changed or already expired",
                    );
                }
            }
        },
    }
}

/// Heartbeat entry point: verify the account and refresh when due. A completed
/// account check with no profile is not logged out while a refresh is merely
/// skipped or transient; only an explicit rejection or a refresh that still
/// leaves the account null clears credentials.
pub async fn maintain_session(state: &AppState) {
    // Do not race the startup restore: it is already checking the same
    // cookies, and an uncoordinated set_session would invalidate its epoch.
    let Ok(_restore_guard) = state.auth_restore_lock.try_lock() else {
        crate::logger::log(
            "debug",
            "auth",
            "heartbeat skipped: startup restore is still running",
        );
        return;
    };
    if SESSION_EXPIRED.load(Ordering::Relaxed) {
        return;
    }
    let epoch = state.session_epoch();
    // A launch that started offline keeps the saved cookies but may not know
    // the account yet. Retry the account lookup instead of returning forever
    // just because the in-memory account is empty.
    if state.account().is_none() {
        let cookies = current_cookies(state);
        if !has_auth_cookie(&cookies) {
            crate::logger::log(
                "debug",
                "auth",
                "heartbeat recovery skipped: no auth cookie",
            );
            return;
        }
        match fetch_account(state, &cookies).await {
            Ok(Some(account)) => {
                if state.session_epoch() != epoch {
                    crate::logger::log(
                        "info",
                        "auth",
                        "offline restore account discarded: session changed",
                    );
                    return;
                }
                let user_id = account.user_id.clone();
                if install_recovered_account(state, epoch, account, &cookies) {
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!("offline restore recovered user_id={user_id}"),
                    );
                }
            }
            Ok(None) => {
                refresh_after_null_account(state, epoch, &cookies, "heartbeat recovery").await;
            }
            Err(error) => {
                crate::logger::log(
                    "debug",
                    "auth",
                    &format!("offline restore retry failed: {error}"),
                );
            }
        }
        return;
    }
    let Ok(_guard) = CHECK_LOCK.try_lock() else {
        return;
    };
    crate::logger::log("debug", "auth", "heartbeat start");
    match verify_session(state).await {
        Ok(Some(account)) => {
            if state.session_epoch() != epoch {
                return;
            }
            let current_id = state.account().map(|account| account.user_id);
            if current_id.as_deref() != Some(account.user_id.as_str()) {
                let cookies = current_cookies(state);
                let user_id = account.user_id.clone();
                if install_recovered_account(state, epoch, account.clone(), &cookies) {
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!("heartbeat account refreshed user_id={user_id}"),
                    );
                }
            }
            crate::logger::log(
                "debug",
                "auth",
                &format!("heartbeat healthy user_id={}", account.user_id),
            );
            let _ = refresh_if_due(state).await;
        }
        Ok(None) => {
            if state.session_epoch() != epoch {
                return;
            }
            let cookies = current_cookies(state);
            refresh_after_null_account(state, epoch, &cookies, "heartbeat").await;
        }
        Err(error) => {
            crate::logger::log(
                "warn",
                "auth",
                &format!("heartbeat network error; keeping session: {error}"),
            );
        }
    }
}

/// True once the server explicitly invalidated the session and the UI has not
/// completed a new login yet. The main loop turns this into a visible login
/// prompt; it must not be treated as a transient network error.
pub fn session_expired() -> bool {
    SESSION_EXPIRED.load(Ordering::Relaxed)
}

/// The account and cookie jar currently represent a usable session. This is
/// deliberately synchronous: UI callbacks use it to avoid opening the QR
/// dialog when the network layer is already authenticated.
pub fn logged_in_account(state: &AppState) -> Option<Account> {
    if SESSION_EXPIRED.load(Ordering::Relaxed) {
        return None;
    }
    let account = state.account()?;
    let cookies = current_cookies(state);
    has_auth_cookie(&cookies).then_some(account)
}

/// Decide what to tell the UI when a restore was superseded by another
/// session transition. An epoch change is not proof of logout: if a heartbeat
/// or a new login has already installed a valid account, use that state.
fn resolve_status_after_race(
    account: Option<Account>,
    live_cookies: Option<&str>,
    expired: bool,
) -> SessionStatus {
    if expired {
        return SessionStatus::LoggedOut;
    }
    let has_live_auth = live_cookies.is_some_and(has_auth_cookie);
    if let Some(account) = account {
        if has_live_auth {
            return SessionStatus::LoggedIn(account);
        }
    }
    if !has_live_auth {
        return SessionStatus::LoggedOut;
    }
    SessionStatus::Unknown
}

/// Re-read the current in-memory session after an epoch race. Never reports
/// `Unknown` when an account and auth cookie are already present.
pub fn current_session_status(state: &AppState) -> SessionStatus {
    let live = current_cookies(state);
    let account = state.account();
    let status = resolve_status_after_race(
        account,
        Some(live.as_str()),
        SESSION_EXPIRED.load(Ordering::Relaxed),
    );
    if matches!(status, SessionStatus::LoggedIn(_)) {
        crate::logger::log("info", "auth", "session rechecked: using current account");
    }
    status
}

fn status_after_session_change(state: &AppState) -> SessionStatus {
    current_session_status(state)
}

fn expire_allowed(current_epoch: u64, expected_epoch: u64) -> bool {
    current_epoch == expected_epoch
}

/// Clear the dead local credentials and account state after a confirmed 301.
/// The current playback queue is intentionally left alone; the UI decides how
/// much personal data to drop and opens the login dialog separately.
///
/// `expected_epoch` is the session generation captured before the refresh or
/// account check. If a QR/import/refresh established a new session while that
/// check was in flight, this stale result must not clear it.
pub fn expire_session(state: &AppState, expected_epoch: u64) -> bool {
    let _auth = crate::state::lock_auth_commit();
    expire_session_locked(state, expected_epoch)
}

/// Caller must hold `state::lock_auth_commit()`.
fn expire_session_locked(state: &AppState, expected_epoch: u64) -> bool {
    if !expire_allowed(state.session_epoch(), expected_epoch) {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "expire discarded: session changed current_epoch={} expected_epoch={expected_epoch}",
                state.session_epoch()
            ),
        );
        return false;
    }
    // Stop persistence first, then invalidate the cookie epoch before
    // clearing so a pending-Set-Cookie flush that already took a batch cannot
    // resurrect the dead session.
    SESSION_EXPIRED.store(true, Ordering::Relaxed);
    crate::state::set_persistence_allowed(false);
    crate::state::begin_cookie_session_locked(false);
    crate::libnetease::clear_pending_set_cookies("session-expired");
    let _ = clear_cookies();
    clear_cached_account_locked();
    crate::libnetease::clear_cookies();
    let _ = fs::remove_file(refresh_marker_path());
    state.set_session_locked(None, None);
    crate::logger::log(
        "warn",
        "auth",
        &format!(
            "session expired expected_epoch={expected_epoch}; cleared DPAPI credentials and C cookie jar"
        ),
    );
    true
}

/// Decide the status to report after attempting to expire the session.
/// `expire_session` bumps the session epoch itself when it succeeds, so the
/// old captured epoch must never be compared again afterwards; a rejected
/// expire means a newer login already owns the state.
fn status_after_expire_attempt(
    expire_succeeded: bool,
    live_account: Option<Account>,
    live_cookies: Option<&str>,
    expired_flag: bool,
) -> SessionStatus {
    if expire_succeeded && expired_flag {
        return SessionStatus::LoggedOut;
    }
    resolve_status_after_race(live_account, live_cookies, expired_flag)
}

/// Expire the session if the expected epoch still owns it, then report the
/// live state instead of blindly returning LoggedOut. This keeps a concurrent
/// new login from being overwritten by a stale expiry result.
fn expire_then_status(state: &AppState, expected_epoch: u64) -> SessionStatus {
    let expired = expire_session(state, expected_epoch);
    if !expired {
        crate::logger::log(
            "info",
            "auth",
            "expire skipped: session changed; re-reading current session",
        );
    }
    let live = current_cookies(state);
    let account = state.account();
    status_after_expire_attempt(
        expired,
        account,
        Some(live.as_str()),
        SESSION_EXPIRED.load(Ordering::Relaxed),
    )
}

/// Redacted text for the settings-page "copy login diagnostics" action.
pub fn diagnostic_text(state: &AppState) -> String {
    let cookies = current_cookies(state);
    let account = state.account();
    let mut out = String::new();
    out.push_str("Decro 登录诊断\n");
    out.push_str(&format!("build={}\n", env!("DECRO_GIT_HASH")));
    out.push_str(&format!(
        "account={}\n",
        account
            .as_ref()
            .map(|account| account.user_id.as_str())
            .unwrap_or("none")
    ));
    out.push_str(&format!("cookies={}\n", cookie_summary(&cookies)));
    let now = unix_seconds();
    out.push_str(&format!(
        "expired={} refresh_failures={} refresh_backoff={}s cookie_epoch={} cookie_auth={}\n",
        SESSION_EXPIRED.load(Ordering::Relaxed),
        REFRESH_FAILURES.load(Ordering::Relaxed),
        REFRESH_BACKOFF_UNTIL
            .load(Ordering::Relaxed)
            .saturating_sub(now),
        crate::state::cookie_epoch(),
        crate::state::cookie_session_authenticated()
    ));
    out.push_str(&format!(
        "last_refresh={}\n",
        last_refresh_unix()
            .map(|last| format!("{}s ago", now.saturating_sub(last)))
            .unwrap_or_else(|| "unknown".to_string())
    ));
    out.push_str("---\n");
    let lines = crate::logger::tail_matching(160, &["target=auth", "target=qr"]);
    if lines.is_empty() {
        out.push_str("(no auth logs yet)\n");
    } else {
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// Re-read the account profile for an already-authenticated cookie jar. Used
/// when QR login succeeded but the profile endpoint was temporarily down.
pub async fn recover_account(state: &AppState) -> Option<Account> {
    let cookies = current_cookies(state);
    if !has_auth_cookie(&cookies) {
        return None;
    }
    let epoch = state.session_epoch();
    let account = fetch_account_with_retry(state, &cookies).await?;
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
        crate::logger::log(
            "info",
            "auth",
            "account recovery discarded: session changed",
        );
        return None;
    }
    // The account lookup may have rotated cookies through Set-Cookie. Keep the
    // live C jar as the source so the Rust mirror and DPAPI stay consistent.
    let live = current_cookies(state);
    let kept = if live.trim().is_empty() {
        cookies
    } else {
        live
    };
    if !has_auth_cookie(&kept) {
        crate::logger::log("info", "auth", "account recovery discarded: no auth cookie");
        return None;
    }
    state.set_session_locked(Some(kept), Some(account.clone()));
    save_cached_account_locked(&account);
    Some(account)
}

pub async fn qr_login_poll(state: &AppState, key: String) -> Result<QrPoll, String> {
    let _guard = state.qr_poll_lock.lock().await;
    let (epoch, request_epoch, request_authenticated, base_cookies) = {
        let _auth = crate::state::lock_auth_commit();
        let base = current_cookies(state);
        (
            state.session_epoch(),
            crate::state::cookie_epoch(),
            has_auth_cookie(&base),
            base,
        )
    };
    let key_for_call = key.clone();
    let (code, body, captured_set_cookies) =
        tokio::task::spawn_blocking(move || crate::libnetease::qr_check_capture(&key_for_call))
            .await
            .map_err(|e| format!("登录线程失败: {e}"))??;
    let json: Value = serde_json::from_str(&body).map_err(|e| format!("登录状态格式异常: {e}"))?;
    let raw_message = json.get("message").and_then(Value::as_str).unwrap_or("");
    crate::logger::log(
        "debug",
        "auth",
        &format!("qr poll code={code} body_len={}", body.len()),
    );

    if code == 803 {
        if state.session_epoch() != epoch {
            crate::logger::log(
                "info",
                "auth",
                "qr login discarded: session changed before candidate build",
            );
            return Ok(QrPoll {
                code,
                message: "登录状态已变化，请重新扫码".to_string(),
                account: None,
            });
        }
        let filtered = if captured_set_cookies.trim().is_empty() {
            crate::cookie_policy::FilteredSetCookies::default()
        } else {
            crate::libnetease::filter_response_set_cookies(
                &captured_set_cookies,
                "/weapi/login/qrcode/client/login",
                request_authenticated,
                request_epoch,
            )
        };
        let base = crate::libnetease::cookie_header();
        let base = if base.trim().is_empty() {
            base_cookies
        } else {
            base
        };
        let mut jar = crate::cookie_policy::cookie_map(&base);
        crate::cookie_policy::merge_set_cookie_lines(&mut jar, &filtered.kept);
        // The QR success response sometimes carries the cookie jar in its body
        // instead of Set-Cookie headers. Merge it into the local candidate
        // only; the live jar is written during the commit below.
        if let Some(body_cookie) = json
            .get("cookie")
            .or_else(|| json.pointer("/data/cookie"))
            .and_then(Value::as_str)
        {
            if !body_cookie.trim().is_empty() {
                crate::cookie_policy::merge_cookie_header_into(&mut jar, body_cookie);
            }
        }
        let mut cookies = cookie_header(&jar);
        if !has_auth_cookie(&cookies) {
            return Err(
                "扫码成功，但未获取到 MUSIC_U/MUSIC_R_U/MUSIC_A 登录凭证，请重试".to_string(),
            );
        }
        if !has_csrf_cookie(&cookies) {
            cookies = refresh_session_cookies(state, &cookies).await;
            if state.session_epoch() != epoch {
                crate::logger::log(
                    "info",
                    "auth",
                    "qr login discarded: session changed during csrf refresh",
                );
                return Ok(QrPoll {
                    code,
                    message: "登录状态已变化，请重新扫码".to_string(),
                    account: None,
                });
            }
            if !has_csrf_cookie(&cookies) {
                return Err("登录成功，但未获取到 __csrf，请重试".to_string());
            }
        }
        let account = fetch_account_with_retry_quiet(state, &cookies)
            .await
            .or_else(|| account_from_json(&json))
            .unwrap_or_else(|| Account {
                user_id: String::new(),
                nickname: "网易云用户".to_string(),
                avatar_url: String::new(),
            });
        if state.session_epoch() != epoch {
            crate::logger::log(
                "info",
                "auth",
                "qr login discarded: session changed before commit",
            );
            return Ok(QrPoll {
                code,
                message: "登录状态已变化，请重新扫码".to_string(),
                account: None,
            });
        }
        let committed_account = {
            let _auth = crate::state::lock_auth_commit();
            if state.session_epoch() != epoch {
                None
            } else {
                // Bump epoch/auth before the jar/mirror/DPAPI writes so every
                // in-flight guest response is discarded once committed.
                crate::state::begin_cookie_session_locked(true);
                crate::libnetease::set_cookies(&cookies);
                crate::libnetease::clear_pending_set_cookies("login-ok");
                let live = crate::libnetease::cookie_header();
                let persisted = if live.trim().is_empty() {
                    cookies
                } else {
                    live
                };
                state.set_session_locked(Some(persisted.clone()), Some(account.clone()));
                let _ = save_cookies(&persisted);
                if account.user_id.is_empty() {
                    clear_cached_account_locked();
                    crate::logger::log(
                        "warn",
                        "auth",
                        "login cookies saved but profile lookup failed; using placeholder profile",
                    );
                } else {
                    save_cached_account_locked(&account);
                }
                mark_refresh_success();
                SESSION_EXPIRED.store(false, Ordering::Relaxed);
                reset_refresh_backoff();
                crate::logger::log(
                    "info",
                    "auth",
                    &format!(
                        "login ok user_id={} {}",
                        if account.user_id.is_empty() {
                            "-"
                        } else {
                            account.user_id.as_str()
                        },
                        cookie_summary(&persisted)
                    ),
                );
                Some(account)
            }
        };
        let Some(account) = committed_account else {
            return Ok(QrPoll {
                code,
                message: "登录状态已变化，请重新扫码".to_string(),
                account: None,
            });
        };
        return Ok(QrPoll {
            code,
            message: "登录成功，正在同步你的音乐库".to_string(),
            account: Some(account),
        });
    }

    if !captured_set_cookies.trim().is_empty() && state.session_epoch() == epoch {
        let filtered = crate::libnetease::filter_response_set_cookies(
            &captured_set_cookies,
            "/weapi/login/qrcode/client/login",
            request_authenticated,
            request_epoch,
        );
        let _auth = crate::state::lock_auth_commit();
        if crate::libnetease::apply_filtered_response_cookies_locked(
            &filtered,
            "/weapi/login/qrcode/client/login",
            request_epoch,
        ) {
            let merge_epoch = crate::state::cookie_epoch();
            if state.merge_set_cookie_locked(
                &filtered.kept,
                "/weapi/login/qrcode/client/login",
                merge_epoch,
            ) {
                persist_state_cookies_locked(state);
            }
        }
    }

    Ok(QrPoll {
        code,
        message: poll_message(code, raw_message),
        account: None,
    })
}

pub async fn import_cookie(state: &AppState, cookie: String) -> Result<Account, String> {
    let _guard = state.qr_poll_lock.lock().await;
    let epoch = state.session_epoch();
    let mut cookies = normalize_cookie_input(&cookie)?;
    if !has_csrf_cookie(&cookies) {
        cookies = refresh_session_cookies(state, &cookies).await;
        if state.session_epoch() != epoch {
            return Err("登录状态已变化，请重试".to_string());
        }
    }
    if !has_auth_cookie(&cookies) || !has_csrf_cookie(&cookies) {
        return Err("凭证已失效，或不是有效的网易云网页版 Cookie".to_string());
    }
    let account = fetch_account_with_retry_quiet(state, &cookies)
        .await
        .ok_or_else(|| "凭证已失效，或不是有效的网易云网页版 Cookie".to_string())?;
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != epoch {
        return Err("登录状态已变化，请重试".to_string());
    }
    // Never fall back to whatever auth cookie was already in the live jar:
    // the validated candidate is the only session this import may install.
    crate::state::begin_cookie_session_locked(true);
    crate::libnetease::set_cookies(&cookies);
    crate::libnetease::clear_pending_set_cookies("import-ok");
    // Save the live jar, not the normalized input: it carries the generated
    // sDeviceId, so an imported session does not look like a new device on
    // every launch.
    let jar_cookies = crate::libnetease::cookie_header();
    let persisted = if jar_cookies.trim().is_empty() {
        cookies
    } else {
        jar_cookies
    };
    state.set_session_locked(Some(persisted.clone()), Some(account.clone()));
    let _ = save_cookies(&persisted);
    save_cached_account_locked(&account);
    mark_refresh_success();
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    reset_refresh_backoff();
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "cookie import ok user_id={} {}",
            account.user_id,
            cookie_summary(&persisted)
        ),
    );
    Ok(account)
}

pub async fn auth_status(state: &AppState) -> SessionStatus {
    // The startup restore owns the session transition until it finishes.
    // Window-restore and 15-minute heartbeats use try_lock and stand down
    // instead of racing this check with their own set_session.
    let _restore_guard = state.auth_restore_lock.lock().await;
    if let Some(account) = logged_in_account(state) {
        crate::logger::log(
            "debug",
            "auth",
            &format!("restore cached user_id={}", account.user_id),
        );
        return SessionStatus::LoggedIn(account);
    }

    let initial_epoch = state.session_epoch();
    let cookies = match load_cookies() {
        SavedCookiesOutcome::Valid(cookies) => cookies,
        SavedCookiesOutcome::Empty => {
            crate::logger::log("info", "auth", "restore none: no saved credentials");
            if cleanup_logged_out_if_current(state, initial_epoch) {
                return SessionStatus::LoggedOut;
            }
            return status_after_session_change(state);
        }
        SavedCookiesOutcome::Unreadable(error) => {
            // A read/DPAPI/encoding failure is not a logout. Never delete the
            // DPAPI file, account cache or C jar and do not touch session
            // state; report offline with the cached account if one exists.
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "restore unreadable saved credentials: {error}; keeping files and reporting offline"
                ),
            );
            return SessionStatus::Offline(load_cached_account());
        }
    };
    crate::logger::log(
        "info",
        "auth",
        &format!("restore start {}", cookie_summary(&cookies)),
    );
    // Put the saved jar in the C layer before validation: if the access
    // token is stale but the renewal token is still good, the recovery
    // refresh below can use it. Mirror it into the Rust jar too so late
    // anonymous responses are classified against this authenticated session.
    let epoch = {
        let _auth = crate::state::lock_auth_commit();
        if state.session_epoch() != initial_epoch {
            return status_after_session_change(state);
        }
        state.set_cookies_locked(Some(cookies.clone()));
        crate::libnetease::set_cookies(&cookies);
        state.session_epoch()
    };
    let mut fetched: Result<Option<Account>, String> = Ok(None);
    let mut saw_null = false;
    let mut last_error = None;
    for attempt in 0..2 {
        match fetch_account(&state, &cookies).await {
            Ok(Some(value)) => {
                fetched = Ok(Some(value));
                break;
            }
            Ok(None) => {
                saw_null = true;
                fetched = Ok(None);
                break;
            }
            Err(error) => {
                last_error = Some(error);
                if attempt == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                }
            }
        }
    }
    if let Ok(Some(account)) = &fetched {
        return finish_restore(state, cookies, account.clone(), epoch, true);
    }
    if saw_null {
        crate::logger::log(
            "warn",
            "auth",
            &format!("restore none: account=null {}", cookie_summary(&cookies)),
        );
        // The access token may have expired while the renewal token is still
        // valid. Try one refresh before showing the login dialog.
        if has_auth_cookie(&cookies) {
            crate::logger::log("info", "auth", "restore null; attempting refresh");
            match refresh_session_forced(state).await {
                SessionRefresh::Ok { .. } => {
                    let refreshed = || {
                        let live = current_cookies(state);
                        if live.trim().is_empty() {
                            cookies.clone()
                        } else {
                            live
                        }
                    };
                    match verify_account_after_refresh(state).await {
                        Ok(Some(account)) => {
                            return finish_restore(state, refreshed(), account, epoch, false);
                        }
                        Ok(None) => {
                            // The token endpoint returned a new MUSIC_U but the
                            // account endpoint still returns null after short
                            // retries: this is a real logout, not a network error.
                            if state.session_epoch() != epoch {
                                return status_after_session_change(state);
                            }
                            crate::logger::log(
                                "warn",
                                "auth",
                                "restore still invalid after verified refresh",
                            );
                            return expire_then_status(state, epoch);
                        }
                        Err(error) => {
                            crate::logger::log(
                                "warn",
                                "auth",
                                &format!(
                                    "restore account check after refresh failed; keeping offline: {error}"
                                ),
                            );
                            if state.session_epoch() != epoch {
                                return status_after_session_change(state);
                            }
                            return offline_status(state, refreshed(), epoch);
                        }
                    }
                }
                SessionRefresh::Kept { account, message } => {
                    // An independent account check proved the cookies are still
                    // valid even though the token refresh was rejected.
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!("restore kept valid session: {message}"),
                    );
                    let live = current_cookies(state);
                    let kept = if live.trim().is_empty() {
                        cookies.clone()
                    } else {
                        live
                    };
                    return finish_restore(state, kept, account, epoch, false);
                }
                SessionRefresh::Unauthorized { .. } => {
                    // refresh_session already performed the epoch-guarded
                    // expire after the independent account check. Re-read the
                    // live state so a login that replaced the expired session
                    // is not overwritten with LoggedOut.
                    return status_after_session_change(state);
                }
                outcome => match null_account_outcome(&outcome) {
                    NullAccountOutcome::Offline => {
                        if let SessionRefresh::Failed {
                            code,
                            biz_code,
                            message,
                        } = &outcome
                        {
                            crate::logger::log(
                                "warn",
                                "auth",
                                &format!(
                                    "restore refresh rejected (code={code} bizCode={biz_code:?} message={message}); keeping credentials offline"
                                ),
                            );
                        }
                        // A rejected/transient/skipped refresh keeps the
                        // cookie for a later retry; only confirmed dead
                        // credentials are cleared.
                        if state.session_epoch() != epoch {
                            return status_after_session_change(state);
                        }
                        let live = current_cookies(state);
                        let kept = if live.trim().is_empty() {
                            cookies
                        } else {
                            live
                        };
                        return offline_status(state, kept, epoch);
                    }
                    NullAccountOutcome::LoggedOut => {
                        if state.session_epoch() != epoch {
                            return status_after_session_change(state);
                        }
                        crate::logger::log(
                            "warn",
                            "auth",
                            "restore account=null and no renewed session; clearing credentials",
                        );
                        return expire_then_status(state, epoch);
                    }
                },
            }
        }
        if cleanup_logged_out_if_current(state, epoch) {
            return SessionStatus::LoggedOut;
        }
        return status_after_session_change(state);
    }

    let outcome = Err(last_error.unwrap_or_else(|| "读取账号信息失败".to_string()));
    if state.session_epoch() != epoch {
        return status_after_session_change(state);
    }
    match classify_restore_outcome(true, &outcome) {
        SessionStatus::Offline(_) => {
            let live = current_cookies(state);
            let kept = if live.trim().is_empty() {
                cookies
            } else {
                live
            };
            offline_status(state, kept, epoch)
        }
        other => other,
    }
}

/// Clear a confirmed logged-out session's local credentials/cache without
/// marking `SESSION_EXPIRED` (the user did not hit an explicit expiry).
fn cleanup_logged_out_if_current(state: &AppState, expected_epoch: u64) -> bool {
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != expected_epoch {
        crate::logger::log(
            "info",
            "auth",
            "logged-out cleanup discarded: session changed",
        );
        return false;
    }
    crate::state::set_persistence_allowed(false);
    crate::state::begin_cookie_session_locked(false);
    crate::libnetease::clear_pending_set_cookies("logged-out");
    let _ = clear_cookies();
    crate::libnetease::clear_cookies();
    clear_cached_account_locked();
    state.clear_logged_out_state_locked();
    crate::logger::log(
        "info",
        "auth",
        "logged-out cleanup cleared DPAPI credentials, C cookie jar and account cache",
    );
    true
}

/// Install a verified account during startup restore. `reset_backoff` is only
/// true for a direct healthy restore; refreshes decide their own backoff
/// (success resets it, a rejected rotation kept by `Kept` must keep it).
fn finish_restore(
    state: &AppState,
    cookies: String,
    account: Account,
    epoch: u64,
    reset_backoff: bool,
) -> SessionStatus {
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != epoch {
        crate::logger::log("info", "auth", "restore discarded: session changed");
        return status_after_session_change(state);
    }
    // Save the live jar, not the file contents: the C layer may have added a
    // stable sDeviceId (notably for sessions imported before that was fixed).
    let jar_cookies = crate::libnetease::cookie_header();
    let persisted = if jar_cookies.trim().is_empty() {
        cookies
    } else {
        jar_cookies
    };
    if !has_auth_cookie(&persisted) {
        crate::logger::log(
            "info",
            "auth",
            "restore discarded: no auth cookie in restored jar",
        );
        return status_after_session_change(state);
    }
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    if reset_backoff {
        reset_refresh_backoff();
    }
    state.set_session_locked(Some(persisted.clone()), Some(account.clone()));
    crate::libnetease::set_cookies(&persisted);
    crate::libnetease::clear_pending_set_cookies("restore-ok");
    let _ = save_cookies(&persisted);
    save_cached_account_locked(&account);
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "restore ok user_id={} {}",
            account.user_id,
            cookie_summary(&persisted)
        ),
    );
    SessionStatus::LoggedIn(account)
}

fn offline_status(state: &AppState, cookies: String, expected_epoch: u64) -> SessionStatus {
    let _auth = crate::state::lock_auth_commit();
    if state.session_epoch() != expected_epoch || SESSION_EXPIRED.load(Ordering::Relaxed) {
        crate::logger::log(
            "info",
            "auth",
            "offline restore discarded: session changed or expired",
        );
        return status_after_session_change(state);
    }
    let cached = load_cached_account();
    state.set_cookies_locked(Some(cookies.clone()));
    crate::libnetease::set_cookies(&cookies);
    crate::libnetease::clear_pending_set_cookies("offline");
    if let Some(account) = &cached {
        crate::logger::log(
            "warn",
            "auth",
            &format!(
                "restore network error; offline with cached user_id={}",
                account.user_id
            ),
        );
        state.set_session_locked(Some(cookies), Some(account.clone()));
    } else {
        crate::logger::log(
            "warn",
            "auth",
            "restore network error; keeping credentials for retry",
        );
    }
    SessionStatus::Offline(cached)
}

fn logout_locked(state: &AppState) -> Result<(), String> {
    let _auth = crate::state::lock_auth_commit();
    // Stop persistence and invalidate the cookie epoch before clearing so any
    // in-flight response or pending flush is discarded and the exit flush
    // cannot write the logged-out cookies back to DPAPI.
    crate::state::set_persistence_allowed(false);
    crate::state::begin_cookie_session_locked(false);
    crate::libnetease::clear_pending_set_cookies("logout");
    let file_result = clear_cookies();
    clear_cached_account_locked();
    let _ = fs::remove_file(refresh_marker_path());
    crate::libnetease::clear_cookies();
    state.set_session_locked(None, None);
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    reset_refresh_backoff();
    crate::logger::log("info", "auth", "logout completed");
    file_result
}

pub async fn logout(state: &AppState) -> Result<(), String> {
    logout_locked(state)
}

/// Persist the live C jar without needing an `AppState`. Used on shutdown so a
/// rotation in the last 15-second flush window is not lost.
pub fn persist_live_cookies() {
    let _auth = crate::state::lock_auth_commit();
    if !crate::state::persistence_allowed() || SESSION_EXPIRED.load(Ordering::Relaxed) {
        return;
    }
    let jar = crate::libnetease::cookie_header();
    if has_auth_cookie(&jar) {
        let _ = save_cookies(&jar);
    }
}

/// Persist the live C jar after a server-side rotation. The C jar receives
/// every transport response and the filtered direct-response updates, so it
/// is the single authoritative copy for the DPAPI file; the Rust jar remains
/// a mirror for direct requests and diagnostics.
pub fn persist_state_cookies(state: &AppState) {
    let _auth = crate::state::lock_auth_commit();
    persist_state_cookies_locked(state);
}

/// Caller must hold `state::lock_auth_commit()`.
pub(crate) fn persist_state_cookies_locked(state: &AppState) {
    if !crate::state::persistence_allowed() || SESSION_EXPIRED.load(Ordering::Relaxed) {
        return;
    }
    let live = crate::libnetease::cookie_header();
    let cookies = if live.trim().is_empty() {
        state.cookie_header()
    } else {
        Some(live)
    };
    if let Some(cookies) = cookies {
        if has_auth_cookie(&cookies) {
            let _ = save_cookies(&cookies);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_refresh_candidate, classify_account_payload, classify_cookie_file, classify_refresh,
        classify_restore_outcome, cookie_summary, expire_allowed, has_cookie,
        normalize_cookie_input, null_account_outcome, recovery_write_allowed,
        refresh_backoff_blocks, refresh_backoff_secs, refresh_precondition,
        refresh_rotation_succeeded, resolve_status_after_race, rotation_validation_matches,
        should_clear_session_expired, status_after_expire_attempt, NullAccountOutcome,
        RefreshClass, RefreshPrecondition, RefreshSchedule, SavedCookiesOutcome, SessionRefresh,
        SessionStatus,
    };
    use crate::state::Account;
    use serde_json::json;

    #[test]
    fn accepts_music_u() {
        assert_eq!(
            normalize_cookie_input("Cookie: MUSIC_U=abc; __csrf=def").unwrap(),
            "MUSIC_U=abc; __csrf=def"
        );
    }

    #[test]
    fn accepts_music_r_u() {
        assert_eq!(
            normalize_cookie_input("MUSIC_R_U=abc; __csrf=def").unwrap(),
            "MUSIC_R_U=abc; __csrf=def"
        );
    }

    #[test]
    fn rejects_missing_auth_cookie() {
        assert!(normalize_cookie_input("__csrf=def").is_err());
    }

    #[test]
    fn stale_refresh_cannot_expire_a_new_session() {
        assert!(expire_allowed(9, 9));
        assert!(!expire_allowed(10, 9));
        assert!(!expire_allowed(0, 9));
    }

    #[test]
    fn refresh_backoff_grows_then_caps_at_six_hours() {
        assert_eq!(refresh_backoff_secs(1), 30 * 60);
        assert_eq!(refresh_backoff_secs(2), 2 * 60 * 60);
        assert_eq!(refresh_backoff_secs(3), 6 * 60 * 60);
        assert_eq!(refresh_backoff_secs(99), 6 * 60 * 60);
    }

    #[test]
    fn cookie_presence_check_is_case_insensitive() {
        assert!(has_cookie("MUSIC_U=u; MUSIC_R_U=r", "music_r_u"));
        assert!(has_cookie("MUSIC_U=u; __csrf=c", "__csrf"));
        assert!(!has_cookie("MUSIC_U=u; MUSIC_R_U=", "MUSIC_R_U"));
        assert!(!has_cookie("MUSIC_U=u", "__csrf"));
    }

    const QR_SEVEN_COOKIES: &str =
        "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=u; NMTID=id; __csrf=csrf; os=pc; sDeviceId=dev";

    #[test]
    fn qr_cookies_without_music_r_u_are_ready_for_token_refresh() {
        assert!(!QR_SEVEN_COOKIES.contains("MUSIC_R_U"));
        assert_eq!(
            refresh_precondition(QR_SEVEN_COOKIES),
            RefreshPrecondition::Ready
        );
    }

    #[test]
    fn refresh_precondition_requires_music_u_and_csrf() {
        assert_eq!(
            refresh_precondition("MUSIC_A_T=a; MUSIC_R_U=r; __csrf=csrf"),
            RefreshPrecondition::NoCredentials
        );
        assert_eq!(
            refresh_precondition("MUSIC_U=u; os=pc"),
            RefreshPrecondition::MissingCsrf
        );
        assert_eq!(
            refresh_precondition("MUSIC_U=u; __csrf="),
            RefreshPrecondition::MissingCsrf
        );
        assert_eq!(
            refresh_precondition("MUSIC_U=u; __csrf=c"),
            RefreshPrecondition::Ready
        );
    }

    #[test]
    fn refresh_rotation_requires_a_new_music_u_and_csrf() {
        let before = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=old-u; NMTID=old-id; __csrf=old-csrf; os=pc; sDeviceId=dev";
        // Only non-auth cookies changed, or MUSIC_R_U first appeared while
        // MUSIC_U stayed the same: never a successful renewal.
        let non_auth = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=old-u; NMTID=new-id; __csrf=new-csrf; os=ios; sDeviceId=dev";
        let music_r_u_first = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=old-u; MUSIC_R_U=new-r; NMTID=old-id; __csrf=old-csrf; os=pc; sDeviceId=dev";
        assert!(!refresh_rotation_succeeded(before, non_auth));
        assert!(!refresh_rotation_succeeded(before, music_r_u_first));
        assert!(!refresh_rotation_succeeded(before, before));
        // New MUSIC_U without __csrf is not usable for the next renewal.
        let missing_csrf = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=new-u; MUSIC_R_U=new-r; NMTID=old-id; os=pc; sDeviceId=dev";
        assert!(!refresh_rotation_succeeded(before, missing_csrf));
        let empty_csrf = "MUSIC_U=new-u; __csrf=";
        assert!(!refresh_rotation_succeeded(before, empty_csrf));
        assert!(!refresh_rotation_succeeded(
            before,
            "MUSIC_U=; __csrf=new-csrf"
        ));
        // Real rotation: new MUSIC_U + new __csrf + first MUSIC_R_U.
        let rotated = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=new-u; MUSIC_R_U=new-r; NMTID=old-id; __csrf=new-csrf; os=pc; sDeviceId=dev";
        assert!(refresh_rotation_succeeded(before, rotated));
        assert!(refresh_rotation_succeeded(
            before,
            "MUSIC_U=new-u; __csrf=new-csrf"
        ));
    }

    #[test]
    fn build_refresh_candidate_filters_merges_and_keeps_before_unchanged() {
        let before = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=old-u; NMTID=old-id; __csrf=old-csrf; os=pc; sDeviceId=dev";
        let raw = [
            "MUSIC_U=new-u; Max-Age=15552000; Path=/; HttpOnly",
            "__csrf=new-csrf; Max-Age=1296010; Path=/",
            "MUSIC_R_U=new-r; Max-Age=15552000; Path=/",
            "MUSIC_A=; Max-Age=0; Path=/",
            "__csrf=; Max-Age=0; Path=/",
        ]
        .join("\n");
        let (candidate, filtered) = build_refresh_candidate(before, &raw, 7, 7);
        let jar = crate::cookie_policy::cookie_map(&candidate);
        assert_eq!(jar.get("MUSIC_U").map(String::as_str), Some("new-u"));
        assert_eq!(jar.get("__csrf").map(String::as_str), Some("new-csrf"));
        assert_eq!(jar.get("MUSIC_R_U").map(String::as_str), Some("new-r"));
        assert_eq!(jar.get("MUSIC_A_T").map(String::as_str), Some("a"));
        assert_eq!(jar.get("MUSIC_R_T").map(String::as_str), Some("r"));
        assert_eq!(jar.get("NMTID").map(String::as_str), Some("old-id"));
        assert_eq!(jar.get("os").map(String::as_str), Some("pc"));
        assert_eq!(jar.get("sDeviceId").map(String::as_str), Some("dev"));
        assert!(!jar.contains_key("MUSIC_A"));
        assert!(!jar.contains_key("Path"));
        assert_ne!(
            crate::cookie_policy::auth_cookie_fingerprints(before),
            crate::cookie_policy::auth_cookie_fingerprints(&candidate)
        );
        assert_eq!(
            filtered
                .ignored
                .iter()
                .map(|item| (item.name.as_str(), item.reason))
                .collect::<Vec<_>>(),
            vec![
                ("MUSIC_A", "auth-delete-blocked"),
                ("__csrf", "auth-delete-blocked")
            ]
        );
        assert_eq!(
            before,
            "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=old-u; NMTID=old-id; __csrf=old-csrf; os=pc; sDeviceId=dev"
        );
    }

    #[test]
    fn build_refresh_candidate_without_set_cookie_keeps_request_jar() {
        let before = QR_SEVEN_COOKIES;
        let (candidate, filtered) = build_refresh_candidate(before, "", 3, 3);
        assert_eq!(candidate, before);
        assert!(filtered.kept.is_empty());
        assert!(filtered.ignored.is_empty());
    }

    #[test]
    fn build_refresh_candidate_discards_stale_cookie_epoch_lines() {
        let before = "MUSIC_U=old-u; __csrf=old-csrf";
        let (candidate, filtered) = build_refresh_candidate(before, "MUSIC_U=new-u; Path=/", 4, 5);
        assert_eq!(candidate, before);
        assert!(filtered.kept.is_empty());
        assert_eq!(filtered.ignored.len(), 1);
        assert_eq!(filtered.ignored[0].name, "MUSIC_U");
        assert_eq!(filtered.ignored[0].reason, "stale-epoch");
    }

    #[test]
    fn restore_race_prefers_account_and_auth_cookie() {
        let status =
            resolve_status_after_race(Some(account()), Some("MUSIC_U=secret; __csrf=csrf"), false);
        assert!(matches!(status, SessionStatus::LoggedIn(ref account) if account.user_id == "42"));
    }

    #[test]
    fn restore_race_without_live_auth_cookie_is_logged_out() {
        assert!(matches!(
            resolve_status_after_race(Some(account()), None, false),
            SessionStatus::LoggedOut
        ));
        assert!(matches!(
            resolve_status_after_race(Some(account()), Some("__csrf=only"), false),
            SessionStatus::LoggedOut
        ));
    }

    #[test]
    fn restore_race_keeps_unknown_only_while_an_auth_cookie_has_no_account() {
        assert!(matches!(
            resolve_status_after_race(None, Some("MUSIC_U=secret"), false),
            SessionStatus::Unknown
        ));
        assert!(matches!(
            resolve_status_after_race(Some(account()), Some("MUSIC_U=secret"), true),
            SessionStatus::LoggedOut
        ));
    }

    #[test]
    fn cookie_summary_never_contains_values_and_exposes_fingerprints() {
        let summary = cookie_summary("MUSIC_U=secret-value; __csrf=csrf-secret; NMTID=id");
        assert!(!summary.contains("secret-value"));
        assert!(!summary.contains("csrf-secret"));
        assert!(summary.contains("MUSIC_U=true"));
        assert!(summary.contains("fp=[MUSIC_U:"));
    }

    #[test]
    fn classifies_refresh_results() {
        assert_eq!(classify_refresh(200, 200, Some(201)), RefreshClass::Ok);
        assert_eq!(classify_refresh(200, 200, None), RefreshClass::Ok);
        assert_eq!(classify_refresh(200, 200, Some(400)), RefreshClass::Failed);
        assert_eq!(
            classify_refresh(200, 200, Some(504)),
            RefreshClass::Unauthorized
        );
        assert_eq!(classify_refresh(200, 301, None), RefreshClass::Unauthorized);
        assert_eq!(classify_refresh(0, 520, None), RefreshClass::Transient);
        assert_eq!(classify_refresh(503, 503, None), RefreshClass::Transient);
        assert_eq!(classify_refresh(200, 400, None), RefreshClass::Failed);
    }

    #[test]
    fn parses_and_classifies_string_and_numeric_refresh_biz_codes() {
        let cases = [
            (
                r#"{"code":200,"bizCode":"200"}"#,
                RefreshClass::Ok,
                "string",
                Some(200),
            ),
            (
                r#"{"code":200,"bizCode":200}"#,
                RefreshClass::Ok,
                "number",
                Some(200),
            ),
            (
                r#"{"code":200,"bizCode":"400"}"#,
                RefreshClass::Failed,
                "string",
                Some(400),
            ),
            (
                r#"{"code":200,"bizCode":400}"#,
                RefreshClass::Failed,
                "number",
                Some(400),
            ),
        ];
        for (body, expected, kind, raw_code) in cases {
            let (code, biz_code, raw, biz_type, message) =
                crate::libnetease::parse_login_refresh_body(body, 0);
            assert_eq!(code, 200);
            assert_eq!(biz_code, raw_code);
            assert!(raw.is_some());
            assert_eq!(biz_type, kind);
            assert!(message.is_empty());
            assert_eq!(classify_refresh(200, code, biz_code), expected);
        }
        let (code, biz_code, raw, kind, _) =
            crate::libnetease::parse_login_refresh_body(r#"{"code":200,"bizCode":"504"}"#, 0);
        assert_eq!(code, 200);
        assert_eq!(biz_code, Some(504));
        assert!(raw.as_deref().unwrap().contains("504"));
        assert_eq!(kind, "string");
        assert_eq!(
            classify_refresh(200, code, biz_code),
            RefreshClass::Unauthorized
        );
    }

    #[test]
    fn forced_null_account_refresh_bypasses_backoff_but_scheduled_respects_it() {
        let now = 1_000;
        assert!(RefreshSchedule::ForcedAfterNullAccount.bypasses_backoff());
        assert!(!RefreshSchedule::Scheduled.bypasses_backoff());
        assert!(refresh_backoff_blocks(
            RefreshSchedule::Scheduled,
            1,
            now + 1,
            now
        ));
        assert!(refresh_backoff_blocks(
            RefreshSchedule::Scheduled,
            3,
            now + 21_600,
            now
        ));
        assert!(!refresh_backoff_blocks(
            RefreshSchedule::ForcedAfterNullAccount,
            3,
            now + 21_600,
            now
        ));
        assert!(!refresh_backoff_blocks(
            RefreshSchedule::Scheduled,
            0,
            now + 21_600,
            now
        ));
        assert!(!refresh_backoff_blocks(
            RefreshSchedule::Scheduled,
            1,
            now,
            now
        ));
        assert!(!refresh_backoff_blocks(
            RefreshSchedule::ForcedAfterNullAccount,
            1,
            now,
            now
        ));
    }

    fn account() -> Account {
        Account {
            user_id: "42".to_string(),
            nickname: "tester".to_string(),
            avatar_url: String::new(),
        }
    }

    #[test]
    fn logged_in_account_is_not_treated_as_logged_out() {
        let status = classify_restore_outcome(true, &Ok(Some(account())));
        assert!(matches!(status, SessionStatus::LoggedIn(account) if account.user_id == "42"));
    }

    #[test]
    fn account_business_errors_are_not_the_same_as_logged_out() {
        assert_eq!(
            classify_account_payload(200, &json!({"code": 200, "profile": null})),
            Ok(None)
        );
        assert_eq!(
            classify_account_payload(200, &json!({"code": 301, "msg": "需要登录"})),
            Ok(None)
        );
        let error = classify_account_payload(
            200,
            &json!({
                "code": -460,
                "message": "网络环境风险"
            }),
        )
        .expect_err("risk control must be a request error");
        assert!(error.contains("网络环境风险"));
        assert!(error.contains("-460"));
    }

    #[test]
    fn account_payload_requires_http_success_and_valid_code() {
        let profile = json!({
            "code": 200,
            "profile": {"userId": 42, "nickname": "tester", "avatarUrl": "a"}
        });
        let account = classify_account_payload(200, &profile).unwrap().unwrap();
        assert_eq!(account.user_id, "42");
        assert_eq!(account.nickname, "tester");

        // Numeric code strings are accepted defensively.
        let string_code = json!({
            "code": "200",
            "profile": {"userId": "43", "nickname": "s"}
        });
        assert_eq!(
            classify_account_payload(200, &string_code)
                .unwrap()
                .unwrap()
                .user_id,
            "43"
        );
        let spaced_code = json!({"code": " 200 ", "profile": {"userId": "44"}});
        assert_eq!(
            classify_account_payload(200, &spaced_code)
                .unwrap()
                .unwrap()
                .user_id,
            "44"
        );
        assert_eq!(
            classify_account_payload(200, &json!({"code": 0, "profile": null})),
            Ok(None)
        );

        // Missing, empty or non-integer codes must never be treated as success.
        for payload in [
            json!({"profile": {"userId": "1"}}),
            json!({"code": null}),
            json!({"code": ""}),
            json!({"code": "abc"}),
            json!({"code": 200.5}),
            json!({"code": true}),
        ] {
            assert!(
                classify_account_payload(200, &payload).is_err(),
                "must reject payload: {payload}"
            );
        }
        // Non-2xx HTTP is an error even when the JSON looks valid.
        assert!(classify_account_payload(500, &profile).is_err());
        assert!(classify_account_payload(302, &profile).is_err());
    }

    #[test]
    fn rejected_refresh_rotation_requires_same_valid_account() {
        let expected = account();
        let other = Account {
            user_id: "99".to_string(),
            ..expected.clone()
        };
        assert!(rotation_validation_matches(
            Some(&expected),
            &Ok(Some(account()))
        ));
        assert!(!rotation_validation_matches(
            Some(&expected),
            &Ok(Some(other.clone()))
        ));
        assert!(rotation_validation_matches(None, &Ok(Some(account()))));
        assert!(!rotation_validation_matches(Some(&expected), &Ok(None)));
        assert!(!rotation_validation_matches(
            Some(&expected),
            &Err("timeout".to_string())
        ));
        assert!(!rotation_validation_matches(None, &Ok(None)));
    }

    #[test]
    fn null_account_with_cookies_is_logged_out() {
        assert_eq!(
            classify_restore_outcome(true, &Ok::<_, String>(None)),
            SessionStatus::LoggedOut
        );
    }

    #[test]
    fn null_account_keeps_session_for_inconclusive_or_rejected_refresh_results() {
        let offline_cases = [
            SessionRefresh::Transient {
                message: "timeout".to_string(),
            },
            // A skipped refresh (lock busy / backoff / epoch race) is not proof
            // that the credentials are invalid.
            SessionRefresh::Skipped,
            // An independent account check proved the credentials are still valid.
            SessionRefresh::Kept {
                account: account(),
                message: "refresh unauthorized but account valid".to_string(),
            },
            // A rejected refresh (e.g. bizCode=400) or a 200 without a new
            // MUSIC_U never clears credentials; the session stays offline and
            // retries after backoff.
            SessionRefresh::Failed {
                code: 200,
                biz_code: Some(400),
                message: "no rotation".to_string(),
            },
            SessionRefresh::Failed {
                code: 200,
                biz_code: None,
                message: "续期未返回新的 MUSIC_U".to_string(),
            },
            SessionRefresh::Ok {
                rotated: false,
                biz_code: Some(201),
            },
        ];
        for outcome in offline_cases {
            assert_eq!(
                null_account_outcome(&outcome),
                NullAccountOutcome::Offline,
                "must keep credentials for {outcome:?}"
            );
        }
    }

    #[test]
    fn null_account_logs_out_only_when_credentials_are_confirmed_dead() {
        // No MUSIC_U at all means there is nothing to renew or keep offline.
        assert_eq!(
            null_account_outcome(&SessionRefresh::NoCredentials),
            NullAccountOutcome::LoggedOut
        );
        // Unauthorized is only returned after an independent account=null check.
        assert_eq!(
            null_account_outcome(&SessionRefresh::Unauthorized {
                code: 301,
                biz_code: None,
                message: "expired".to_string(),
            }),
            NullAccountOutcome::LoggedOut
        );
        // A verified rotation whose account lookup still returns null is a
        // confirmed logout.
        assert_eq!(
            null_account_outcome(&SessionRefresh::Ok {
                rotated: true,
                biz_code: Some(201)
            }),
            NullAccountOutcome::LoggedOut
        );
    }

    #[test]
    fn saved_cookie_classification_protects_unreadable_credentials() {
        fn unreachable_decrypt(_: &[u8]) -> Result<Vec<u8>, String> {
            panic!("missing or empty file must not reach DPAPI")
        }
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        assert_eq!(
            classify_cookie_file(Err(missing), unreachable_decrypt),
            SavedCookiesOutcome::Empty
        );
        assert_eq!(
            classify_cookie_file(Ok(Vec::new()), unreachable_decrypt),
            SavedCookiesOutcome::Empty
        );

        let encrypted = b"encrypted".to_vec();
        assert_eq!(
            classify_cookie_file(Ok(encrypted.clone()), |bytes| {
                assert_eq!(bytes, b"encrypted");
                Ok(b"MUSIC_U=u; __csrf=c".to_vec())
            }),
            SavedCookiesOutcome::Valid("MUSIC_U=u; __csrf=c".to_string())
        );
        assert_eq!(
            classify_cookie_file(Ok(encrypted.clone()), |_| Ok(b"   ".to_vec())),
            SavedCookiesOutcome::Empty
        );
        assert!(matches!(
            classify_cookie_file(Ok(encrypted.clone()), |_| Err("DPAPI failed".to_string())),
            SavedCookiesOutcome::Unreadable(message) if message.contains("DPAPI")
        ));
        assert!(matches!(
            classify_cookie_file(Ok(encrypted.clone()), |_| Ok(vec![0xff, 0xfe])),
            SavedCookiesOutcome::Unreadable(_)
        ));
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert!(matches!(
            classify_cookie_file(Err(denied), |_| Ok(Vec::new())),
            SavedCookiesOutcome::Unreadable(_)
        ));
    }

    #[test]
    fn recovered_account_write_requires_current_session_and_auth_cookie() {
        assert!(recovery_write_allowed(7, 7, false, true));
        assert!(!recovery_write_allowed(8, 7, false, true));
        assert!(!recovery_write_allowed(7, 7, true, true));
        assert!(!recovery_write_allowed(7, 7, false, false));
    }

    #[test]
    fn refresh_commit_only_clears_expiry_for_the_same_session() {
        assert!(should_clear_session_expired(7, 7, true));
        assert!(!should_clear_session_expired(8, 7, true));
        assert!(!should_clear_session_expired(7, 7, false));
    }

    #[test]
    fn expire_result_does_not_overwrite_a_concurrent_new_login() {
        let cookies = Some("MUSIC_U=secret; __csrf=csrf");
        // Successful expire: the live session is gone and the expiry flag is
        // set, so the result is LoggedOut.
        assert!(matches!(
            status_after_expire_attempt(true, None, None, true),
            SessionStatus::LoggedOut
        ));
        // A new login replaced the session after expire: report LoggedIn.
        assert!(matches!(
            status_after_expire_attempt(true, Some(account()), cookies, false),
            SessionStatus::LoggedIn(ref account) if account.user_id == "42"
        ));
        // expire_session returned false because the epoch already changed to
        // a new login: report the live session, never LoggedOut.
        assert!(matches!(
            status_after_expire_attempt(false, Some(account()), cookies, false),
            SessionStatus::LoggedIn(ref account) if account.user_id == "42"
        ));
        // A half-installed new login with only an auth cookie stays Unknown.
        assert!(matches!(
            status_after_expire_attempt(false, None, cookies, false),
            SessionStatus::Unknown
        ));
        // Without an auth cookie there is nothing to keep logged in.
        assert!(matches!(
            status_after_expire_attempt(false, Some(account()), Some("__csrf=only"), false),
            SessionStatus::LoggedOut
        ));
    }

    #[test]
    fn network_error_with_saved_cookies_is_offline() {
        let status = classify_restore_outcome(true, &Err("timeout".to_string()));
        assert!(matches!(status, SessionStatus::Offline(_)));
    }

    #[test]
    fn no_saved_cookies_is_logged_out_even_on_error() {
        assert_eq!(
            classify_restore_outcome(false, &Err("timeout".to_string())),
            SessionStatus::LoggedOut
        );
    }
}
