use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
/// A rejected refresh (bizCode=400) is usually a request-shape problem, not
/// a transient network issue. Pause automatic refreshes until the next
/// process start or a new login instead of retrying every heartbeat.
static REFRESH_PAUSED: AtomicBool = AtomicBool::new(false);

// The log from 2026-12-02 showed a 12.4h-old refresh being skipped by the old
// 24h interval, followed by a 301 ten minutes later. Six hours keeps the
// access token warmer without touching the login endpoint.
const REFRESH_INTERVAL_SECS: u64 = 6 * 60 * 60;
const AUTH_COOKIE_NAMES: [&str; 3] = ["MUSIC_U", "MUSIC_R_U", "MUSIC_A"];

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

fn save_cached_account(account: &Account) {
    if let Ok(text) = serde_json::to_string(account) {
        let path = crate::paths::account_cache_path();
        let temporary = path.with_extension(format!("json.tmp.{}", std::process::id()));
        if fs::write(&temporary, &text).is_ok() {
            if fs::rename(&temporary, &path).is_err() {
                let _ = fs::remove_file(&temporary);
            }
        }
    }
}

fn clear_cached_account() {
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

fn read_cookie_file(path: &Path) -> Option<String> {
    let encrypted = fs::read(path).ok()?;
    let plain = secure_store::unprotect(&encrypted).ok()?;
    String::from_utf8(plain)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn load_cookies() -> Option<String> {
    let path = auth_path().ok()?;
    read_cookie_file(&path)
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

async fn refresh_session_cookies(state: &AppState, cookies: &str) -> String {
    let mut jar = cookie_map(cookies);
    if let Ok(response) = state
        .api
        .get(API_BASE)
        .header(reqwest::header::COOKIE, cookies)
        .header(reqwest::header::REFERER, format!("{API_BASE}/"))
        .send()
        .await
    {
        merge_set_cookies(response.headers(), &mut jar);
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

fn merge_set_cookies(headers: &reqwest::header::HeaderMap, jar: &mut BTreeMap<String, String>) {
    for value in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        let Some(pair) = raw.split(';').next() else {
            continue;
        };
        let Some((name, val)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let val = val.trim();
        if name.is_empty() {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        let expired = val.is_empty()
            || lower.contains("max-age=0")
            || lower.contains("expires=thu, 01 jan 1970");
        if expired {
            jar.remove(name);
        } else {
            jar.insert(name.to_string(), val.to_string());
        }
    }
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

async fn fetch_account(state: &AppState, cookies: &str) -> Result<Option<Account>, String> {
    let response = state
        .api
        .get(format!("{API_BASE}/api/nuser/account/get"))
        .header(reqwest::header::COOKIE, cookies)
        .header(reqwest::header::REFERER, format!("{API_BASE}/"))
        .send()
        .await
        .map_err(|e| format!("读取账号信息失败: {e}"))?;

    let json: Value = response
        .json()
        .await
        .map_err(|e| format!("账号信息格式异常: {e}"))?;

    Ok(account_from_json(&json))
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
    let has_auth_cookie = normalized.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        is_auth_cookie_name(name) && !value.trim().is_empty()
    });
    if !has_auth_cookie {
        return Err(
            "凭证中缺少 MUSIC_U/MUSIC_R_U/MUSIC_A，请从已登录的网页版复制 MUSIC_U 与 __csrf"
                .to_string(),
        );
    }
    Ok(normalized)
}

pub async fn qr_login_start(state: &AppState) -> Result<QrStart, String> {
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

fn is_auth_cookie_name(name: &str) -> bool {
    AUTH_COOKIE_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name.trim()))
}

fn has_auth_cookie(cookies: &str) -> bool {
    cookies.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        is_auth_cookie_name(name) && !value.trim().is_empty()
    })
}

fn has_csrf_cookie(cookies: &str) -> bool {
    cookies.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        name.eq_ignore_ascii_case("__csrf") && !value.trim().is_empty()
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

fn mark_refresh_attempt() {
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
        } else if name.eq_ignore_ascii_case("MUSIC_R_U") {
            music_r_u = true;
        } else if name.eq_ignore_ascii_case("MUSIC_A") {
            music_a = true;
        } else if name.eq_ignore_ascii_case("__csrf") {
            csrf = true;
        } else if name.eq_ignore_ascii_case("NMTID") {
            nmtid = true;
        } else if name.eq_ignore_ascii_case("sDeviceId") {
            sdevice = true;
        }
    }
    format!(
        "count={} names={} MUSIC_U={music_u} MUSIC_R_U={music_r_u} MUSIC_A={music_a} __csrf={csrf} NMTID={nmtid} sDeviceId={sdevice}",
        names.len(),
        names.iter().cloned().collect::<Vec<_>>().join(",")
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

#[derive(Debug)]
pub enum SessionRefresh {
    Skipped,
    Ok {
        rotated: bool,
        biz_code: Option<i64>,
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

/// Renew the login token. Failures are classified so a network blip or a
/// `bizCode=400` parameter problem never looks like a real logout.
pub async fn refresh_session(state: &AppState) -> SessionRefresh {
    let Ok(_guard) = REFRESH_LOCK.try_lock() else {
        crate::logger::log("debug", "auth", "refresh skipped: already running");
        return SessionRefresh::Skipped;
    };
    let before = current_cookies(state);
    if !has_auth_cookie(&before) {
        crate::logger::log("debug", "auth", "refresh skipped: no auth cookie");
        return SessionRefresh::Skipped;
    }
    // Record the attempt before the network call: a rejected/transient
    // refresh must not be retried every heartbeat.
    mark_refresh_attempt();
    let epoch = state.session_epoch();
    crate::logger::log(
        "info",
        "auth",
        &format!("refresh start {}", cookie_summary(&before)),
    );
    let report = match tokio::task::spawn_blocking(crate::libnetease::login_refresh).await {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => {
            crate::logger::log(
                "warn",
                "auth",
                &format!("refresh transport failed: {error}"),
            );
            return SessionRefresh::Transient { message: error };
        }
        Err(error) => {
            let message = format!("登录续期线程失败: {error}");
            crate::logger::log("warn", "auth", &format!("refresh thread failed: {error}"));
            return SessionRefresh::Transient { message };
        }
    };
    if state.session_epoch() != epoch {
        crate::logger::log("info", "auth", "refresh discarded: session changed");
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
            "refresh response http={} code={} bizCode={} message={}",
            report.http_status,
            report.code,
            report
                .biz_code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            message
        ),
    );
    match classify_refresh(report.http_status, report.code, report.biz_code) {
        RefreshClass::Ok => {}
        RefreshClass::Unauthorized => {
            SESSION_EXPIRED.store(true, Ordering::Relaxed);
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "refresh unauthorized code={} bizCode={:?}",
                    report.code, report.biz_code
                ),
            );
            return SessionRefresh::Unauthorized {
                code: report.code,
                biz_code: report.biz_code,
                message,
            };
        }
        RefreshClass::Failed => {
            REFRESH_PAUSED.store(true, Ordering::Relaxed);
            crate::logger::log(
                "warn",
                "auth",
                &format!(
                    "refresh rejected code={} bizCode={:?} message={message}",
                    report.code, report.biz_code
                ),
            );
            return SessionRefresh::Failed {
                code: report.code,
                biz_code: report.biz_code,
                message,
            };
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
            return SessionRefresh::Transient { message };
        }
    }

    let cookies = if report.cookies.trim().is_empty() {
        crate::libnetease::cookie_header()
    } else {
        report.cookies
    };
    if !has_auth_cookie(&cookies) {
        crate::logger::log(
            "warn",
            "auth",
            "refresh returned no usable auth cookie; keeping current session",
        );
        return SessionRefresh::Failed {
            code: report.code,
            biz_code: report.biz_code,
            message: "refresh returned no auth cookie".to_string(),
        };
    }
    let rotated = cookies != before;
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    REFRESH_PAUSED.store(false, Ordering::Relaxed);
    state.set_cookies(Some(cookies.clone()));
    let persisted = match save_cookies(&cookies) {
        Ok(()) => {
            crate::logger::log(
                "info",
                "auth",
                &format!(
                    "refresh ok persisted rotated={rotated} {}",
                    cookie_summary(&cookies)
                ),
            );
            true
        }
        Err(error) => {
            // Keep the renewed token in memory, but do not advance the
            // 6h marker: the next heartbeat will retry the save.
            crate::logger::log(
                "warn",
                "auth",
                &format!("refresh ok but cookie save failed: {error}"),
            );
            false
        }
    };
    crate::logger::log(
        "info",
        "auth",
        &format!("refresh outcome persisted={persisted}"),
    );
    SessionRefresh::Ok {
        rotated,
        biz_code: report.biz_code,
    }
}

/// Refresh at most once per 6h. Called at startup, after a heartbeat, and
/// from the window-restore path.
pub async fn refresh_if_due(state: &AppState) -> SessionRefresh {
    if SESSION_EXPIRED.load(Ordering::Relaxed) || REFRESH_PAUSED.load(Ordering::Relaxed) {
        return SessionRefresh::Skipped;
    }
    let cookies = current_cookies(state);
    if !has_auth_cookie(&cookies) {
        return SessionRefresh::Skipped;
    }
    if let Some(last) = last_refresh_unix() {
        let age = unix_seconds().saturating_sub(last);
        if age < REFRESH_INTERVAL_SECS {
            crate::logger::log("debug", "auth", &format!("refresh not due age={age}s"));
            return SessionRefresh::Skipped;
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

/// Heartbeat entry point: verify the account, refresh when due, and only try
/// a refresh when the server explicitly returns no account. A transient
/// network error leaves the session untouched.
pub async fn maintain_session(state: &AppState) {
    if SESSION_EXPIRED.load(Ordering::Relaxed) {
        return;
    }
    // A launch that started offline keeps the saved cookies but may not know
    // the account yet. Retry the account lookup instead of returning forever
    // just because the in-memory account is empty.
    if state.account().is_none() {
        let cookies = current_cookies(state);
        if !has_auth_cookie(&cookies) {
            return;
        }
        match fetch_account(state, &cookies).await {
            Ok(Some(account)) => {
                save_cached_account(&account);
                state.set_session(Some(cookies), Some(account));
            }
            Ok(None) => {}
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
    let epoch = state.session_epoch();
    crate::logger::log("debug", "auth", "heartbeat start");
    match verify_session(state).await {
        Ok(Some(account)) => {
            if state.session_epoch() != epoch {
                return;
            }
            let current_id = state.account().map(|account| account.user_id);
            if current_id.as_deref() != Some(account.user_id.as_str()) {
                save_cached_account(&account);
                state.set_session(Some(current_cookies(state)), Some(account.clone()));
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
            if REFRESH_PAUSED.load(Ordering::Relaxed) {
                crate::logger::log(
                    "warn",
                    "auth",
                    "heartbeat account=null but refresh is paused; waiting for a new login",
                );
                return;
            }
            crate::logger::log("warn", "auth", "heartbeat account=null; attempting refresh");
            match refresh_session(state).await {
                SessionRefresh::Ok { rotated, biz_code } => {
                    crate::logger::log(
                        "info",
                        "auth",
                        &format!(
                            "session refresh ok rotated={rotated} bizCode={:?}",
                            biz_code
                        ),
                    );
                    match verify_session(state).await {
                        Ok(Some(account)) => crate::logger::log(
                            "info",
                            "auth",
                            &format!("session recovered user_id={}", account.user_id),
                        ),
                        Ok(None) => {
                            crate::logger::log("warn", "auth", "session still invalid after refresh")
                        }
                        Err(error) => crate::logger::log(
                            "warn",
                            "auth",
                            &format!("session verify after refresh failed: {error}"),
                        ),
                    }
                }
                SessionRefresh::Unauthorized {
                    code,
                    biz_code,
                    message,
                } => crate::logger::log(
                    "warn",
                    "auth",
                    &format!(
                        "session expired (refresh unauthorized code={code} bizCode={biz_code:?} message={message})"
                    ),
                ),
                SessionRefresh::Failed {
                    code,
                    biz_code,
                    message,
                } => crate::logger::log(
                    "warn",
                    "auth",
                    &format!(
                        "session check failed (refresh rejected code={code} bizCode={biz_code:?} message={message})"
                    ),
                ),
                SessionRefresh::Transient { message } => crate::logger::log(
                    "warn",
                    "auth",
                    &format!("session check failed (transient): {message}"),
                ),
                SessionRefresh::Skipped => {}
            }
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

/// Clear the dead local credentials and account state after a confirmed 301.
/// The current playback queue is intentionally left alone; the UI decides how
/// much personal data to drop and opens the login dialog separately.
pub fn expire_session(state: &AppState) {
    SESSION_EXPIRED.store(true, Ordering::Relaxed);
    let _ = clear_cookies();
    clear_cached_account();
    crate::libnetease::clear_cookies();
    let _ = fs::remove_file(refresh_marker_path());
    state.set_session(None, None);
    crate::logger::log(
        "warn",
        "auth",
        "session expired; cleared DPAPI credentials and C cookie jar",
    );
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
    out.push_str(&format!(
        "expired={} refresh_paused={}\n",
        SESSION_EXPIRED.load(Ordering::Relaxed),
        REFRESH_PAUSED.load(Ordering::Relaxed)
    ));
    let now = unix_seconds();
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
    let account = fetch_account_with_retry(state, &cookies).await?;
    save_cached_account(&account);
    state.set_session(Some(cookies), Some(account.clone()));
    Some(account)
}

pub async fn qr_login_poll(state: &AppState, key: String) -> Result<QrPoll, String> {
    let _guard = state.qr_poll_lock.lock().await;
    let key_for_call = key.clone();
    let (code, body) =
        tokio::task::spawn_blocking(move || crate::libnetease::qr_check(&key_for_call))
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
        let epoch = state.session_epoch();
        // The QR success response sometimes carries the cookie jar in its
        // body instead of Set-Cookie headers. Merge that fallback first.
        if let Some(body_cookie) = json
            .get("cookie")
            .or_else(|| json.pointer("/data/cookie"))
            .and_then(Value::as_str)
        {
            if !body_cookie.trim().is_empty() {
                crate::libnetease::merge_cookies(body_cookie);
            }
        }
        let mut cookies = crate::libnetease::cookie_header();
        if !has_auth_cookie(&cookies) {
            return Err(
                "扫码成功，但未获取到 MUSIC_U/MUSIC_R_U/MUSIC_A 登录凭证，请重试".to_string(),
            );
        }
        if !has_csrf_cookie(&cookies) {
            cookies = refresh_session_cookies(&state, &cookies).await;
            crate::libnetease::set_cookies(&cookies);
            if !has_csrf_cookie(&cookies) {
                return Err("登录成功，但未获取到 __csrf，请重试".to_string());
            }
        }
        // Persist the verified cookies before the profile lookup: the login
        // itself has succeeded even if the profile endpoint is down.
        let _ = save_cookies(&cookies);
        let account = fetch_account_with_retry(&state, &cookies)
            .await
            .or_else(|| account_from_json(&json))
            .or_else(load_cached_account)
            .unwrap_or_else(|| Account {
                user_id: String::new(),
                nickname: "网易云用户".to_string(),
                avatar_url: String::new(),
            });
        if state.session_epoch() != epoch {
            return Ok(QrPoll {
                code,
                message: "登录状态已变化，请重新扫码".to_string(),
                account: None,
            });
        }
        mark_refresh_attempt();
        SESSION_EXPIRED.store(false, Ordering::Relaxed);
        REFRESH_PAUSED.store(false, Ordering::Relaxed);
        if account.user_id.is_empty() {
            clear_cached_account();
            crate::logger::log(
                "warn",
                "auth",
                "login cookies saved but profile lookup failed; using placeholder profile",
            );
        } else {
            save_cached_account(&account);
        }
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
                cookie_summary(&cookies)
            ),
        );
        state.set_session(Some(cookies), Some(account.clone()));
        return Ok(QrPoll {
            code,
            message: "登录成功，正在同步你的音乐库".to_string(),
            account: Some(account),
        });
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
    let cookies = normalize_cookie_input(&cookie)?;
    let cookies = if has_csrf_cookie(&cookies) {
        cookies
    } else {
        refresh_session_cookies(&state, &cookies).await
    };
    if !has_auth_cookie(&cookies) || !has_csrf_cookie(&cookies) {
        return Err("凭证已失效，或不是有效的网易云网页版 Cookie".to_string());
    }
    let account = fetch_account_with_retry(&state, &cookies)
        .await
        .ok_or_else(|| "凭证已失效，或不是有效的网易云网页版 Cookie".to_string())?;
    if state.session_epoch() != epoch {
        return Err("登录状态已变化，请重试".to_string());
    }
    // Persistence may be unavailable on non-Windows dev builds; the session
    // still works in memory rather than making the import fail outright.
    crate::libnetease::set_cookies(&cookies);
    // Save the live jar, not the normalized input: it carries the generated
    // sDeviceId, so an imported session does not look like a new device on
    // every launch.
    let jar_cookies = crate::libnetease::cookie_header();
    let persisted = if jar_cookies.trim().is_empty() {
        cookies
    } else {
        jar_cookies
    };
    let _ = save_cookies(&persisted);
    mark_refresh_attempt();
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    REFRESH_PAUSED.store(false, Ordering::Relaxed);
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "cookie import ok user_id={} {}",
            account.user_id,
            cookie_summary(&persisted)
        ),
    );
    state.set_session(Some(persisted), Some(account.clone()));
    save_cached_account(&account);
    Ok(account)
}

pub async fn auth_status(state: &AppState) -> SessionStatus {
    if let Some(account) = state.account() {
        if state.cookie_header().is_some() {
            crate::logger::log(
                "debug",
                "auth",
                &format!("restore cached user_id={}", account.user_id),
            );
            return SessionStatus::LoggedIn(account);
        }
    }

    let Some(cookies) = load_cookies() else {
        crate::logger::log("info", "auth", "restore none: no saved credentials");
        return SessionStatus::LoggedOut;
    };
    crate::logger::log(
        "info",
        "auth",
        &format!("restore start {}", cookie_summary(&cookies)),
    );
    // Put the saved jar in the C layer before validation: if the access
    // token is stale but the renewal token is still good, the recovery
    // refresh below can use it.
    crate::libnetease::set_cookies(&cookies);
    let epoch = state.session_epoch();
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
        return finish_restore(state, cookies, account.clone(), epoch);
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
            match refresh_session(state).await {
                SessionRefresh::Ok { .. } => {
                    let refreshed = current_cookies(state);
                    let refreshed = if refreshed.trim().is_empty() {
                        cookies.clone()
                    } else {
                        refreshed
                    };
                    let mut account = None;
                    let mut refresh_error = None;
                    for attempt in 0..3 {
                        match fetch_account(state, &refreshed).await {
                            Ok(Some(value)) => {
                                account = Some(value);
                                break;
                            }
                            Ok(None) => break,
                            Err(error) => {
                                refresh_error = Some(error);
                                if attempt < 2 {
                                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                                }
                            }
                        }
                    }
                    if let Some(account) = account {
                        return finish_restore(state, refreshed, account, epoch);
                    }
                    if let Some(error) = refresh_error {
                        crate::logger::log(
                            "warn",
                            "auth",
                            &format!(
                                "restore account check after refresh failed; keeping offline: {error}"
                            ),
                        );
                        if state.session_epoch() != epoch {
                            return SessionStatus::Unknown;
                        }
                        return offline_status(state, refreshed);
                    }
                    // The token endpoint says the session is healthy but the
                    // account endpoint still returns null: this is a real
                    // logout, not a transient network error.
                    crate::logger::log(
                        "warn",
                        "auth",
                        "restore still invalid after successful refresh",
                    );
                    expire_session(state);
                    return SessionStatus::LoggedOut;
                }
                SessionRefresh::Unauthorized { .. } => {
                    expire_session(state);
                    return SessionStatus::LoggedOut;
                }
                SessionRefresh::Transient { .. }
                | SessionRefresh::Failed { .. }
                | SessionRefresh::Skipped => {
                    // A transient network error or a rejected request shape is
                    // not proof that the credentials are dead. Keep them and
                    // show the offline state.
                    if state.session_epoch() != epoch {
                        return SessionStatus::Unknown;
                    }
                    return offline_status(state, cookies);
                }
            }
        }
        clear_cached_account();
        return SessionStatus::LoggedOut;
    }

    let outcome = Err(last_error.unwrap_or_else(|| "读取账号信息失败".to_string()));
    if state.session_epoch() != epoch {
        return SessionStatus::Unknown;
    }
    match classify_restore_outcome(true, &outcome) {
        SessionStatus::Offline(account) => {
            if let Some(account) = &account {
                state.set_session(Some(cookies), Some(account.clone()));
            } else {
                state.set_cookies(Some(cookies));
            }
            SessionStatus::Offline(account)
        }
        other => other,
    }
}

fn finish_restore(
    state: &AppState,
    cookies: String,
    account: Account,
    epoch: u64,
) -> SessionStatus {
    if state.session_epoch() != epoch {
        crate::logger::log("info", "auth", "restore discarded: session changed");
        return SessionStatus::Unknown;
    }
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    REFRESH_PAUSED.store(false, Ordering::Relaxed);
    // Save the live jar, not the file contents: the C layer may have added a
    // stable sDeviceId (notably for sessions imported before that was fixed).
    let jar_cookies = crate::libnetease::cookie_header();
    let persisted = if jar_cookies.trim().is_empty() {
        cookies
    } else {
        jar_cookies
    };
    let _ = save_cookies(&persisted);
    save_cached_account(&account);
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "restore ok user_id={} {}",
            account.user_id,
            cookie_summary(&persisted)
        ),
    );
    state.set_session(Some(persisted), Some(account.clone()));
    SessionStatus::LoggedIn(account)
}

fn offline_status(state: &AppState, cookies: String) -> SessionStatus {
    let cached = load_cached_account();
    if let Some(account) = &cached {
        crate::logger::log(
            "warn",
            "auth",
            &format!(
                "restore network error; offline with cached user_id={}",
                account.user_id
            ),
        );
        state.set_session(Some(cookies), Some(account.clone()));
    } else {
        crate::logger::log(
            "warn",
            "auth",
            "restore network error; keeping credentials for retry",
        );
        state.set_cookies(Some(cookies));
    }
    SessionStatus::Offline(cached)
}

pub async fn logout(state: &AppState) -> Result<(), String> {
    // Clear the in-memory session first so a failed file deletion can never
    // leave the app half-logged-in.
    let file_result = clear_cookies();
    clear_cached_account();
    let _ = fs::remove_file(refresh_marker_path());
    crate::libnetease::clear_cookies();
    state.set_session(None, None);
    SESSION_EXPIRED.store(false, Ordering::Relaxed);
    REFRESH_PAUSED.store(false, Ordering::Relaxed);
    crate::logger::log("info", "auth", "logout completed");
    file_result
}

/// Persist the current session cookies after a server-side rotation.
pub fn persist_state_cookies(state: &AppState) {
    if let Some(cookies) = state.cookie_header() {
        let _ = save_cookies(&cookies);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_refresh, classify_restore_outcome, normalize_cookie_input, RefreshClass,
        SessionStatus,
    };
    use crate::state::Account;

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
    fn null_account_with_cookies_is_logged_out() {
        assert_eq!(
            classify_restore_outcome(true, &Ok::<_, String>(None)),
            SessionStatus::LoggedOut
        );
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
