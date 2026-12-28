//! Safe-ish FFI boundary around the original Cirro `libnetease` C library.
//!
//! The library provides the weapi/eapi signing and cookie jar that NetEase
//! expects; Decro injects a reqwest-backed transport instead of libcurl.
//! Only the endpoints Decro needs (QR login, song URL, like) are wrapped here.

use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use libc::c_long;
use rand::Rng;
use serde_json::Value;

use crate::cookie_policy::{self, CookieFilterContext, FilteredSetCookies, PendingSetCookies};
use crate::state;

const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const MAC_UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

#[repr(C)]
struct NeHttpResp {
    status: c_long,
    body: *mut c_char,
    body_len: usize,
    err: *mut c_char,
    set_cookies: *mut c_char,
}

#[repr(C)]
struct NeHttpTransport {
    request: Option<
        unsafe extern "C" fn(
            url: *const c_char,
            method: *const c_char,
            body: *const c_char,
            content_type: *const c_char,
            cookie_header: *const c_char,
            user_agent: *const c_char,
        ) -> *mut NeHttpResp,
    >,
}

#[repr(C)]
struct NeResp {
    code: f64,
    http_status: c_long,
    body: *mut c_char,
    body_len: usize,
    err: i32,
}

/// Result of the eapi `/api/login/token/refresh` request
/// (`POST https://interface.music.163.com/eapi/login/token/refresh`).
/// `biz_code` is NetEase's real success signal (200 success, 400 rejected,
/// 504 expired) and may arrive as a JSON string (`"200"`) or number (`200`);
/// `biz_code_raw`/`biz_code_type` preserve the original shape for diagnostics.
/// `code` can stay 200 even when `bizCode` is 400.
///
/// `request_cookies` is the full live-jar snapshot before the request (the
/// eapi request itself uses an ephemeral iPhone-identity Cookie header and
/// does not mutate the jar); `raw_set_cookies` holds the response
/// `Set-Cookie` lines captured on this thread (never applied to the live jar
/// by the transport); `request_epoch` is the cookie epoch captured before
/// sending so `auth::refresh_session` can discard results that raced a login
/// or logout.
#[derive(Clone, Debug)]
pub struct RefreshReport {
    pub http_status: i64,
    pub code: i64,
    pub biz_code: Option<i64>,
    pub biz_code_raw: Option<String>,
    pub biz_code_type: &'static str,
    pub message: String,
    pub request_cookies: String,
    pub raw_set_cookies: String,
    pub request_epoch: u64,
}

#[repr(C)]
struct Jmap {
    _private: [u8; 0],
}

extern "C" {
    fn ne_http_set_transport(transport: *const NeHttpTransport);
    fn ne_set_api_base(base: *const c_char);
    fn ne_set_cookie_file(path: *const c_char);
    fn ne_jar_reload();
    fn ne_jar_import_cookies(cookie_str: *const c_char);
    fn ne_jar_apply_set_cookies(set_cookies: *const c_char);
    fn ne_global_cookie_header() -> *mut c_char;

    fn ne_qr_get_key(
        code_out: *mut f64,
        body_out: *mut *mut c_char,
        body_len: *mut usize,
    ) -> *mut c_char;
    fn ne_qr_check(unikey: *const c_char, code_out: *mut f64, body_len: *mut usize) -> *mut c_char;
    fn ne_qr_build_url(unikey: *const c_char) -> *mut c_char;

    fn ne_song_url_v1(id: *const c_char, level: *const c_char) -> *mut NeResp;
    fn ne_song_like(track_id: *const c_char, like: *const c_char) -> *mut NeResp;
    fn ne_login_refresh() -> *mut NeResp;
    fn ne_login_refresh_build(
        jar_cookie: *const c_char,
        request_id: *const c_char,
        buildver: *const c_char,
        url_out: *mut *mut c_char,
        cookie_out: *mut *mut c_char,
        form_out: *mut *mut c_char,
        json_out: *mut *mut c_char,
    ) -> i32;
    fn ne_eapi(url: *const c_char, data: *const Jmap) -> *mut c_char;
    fn jmap_new() -> *mut Jmap;
    fn jmap_put(map: *mut Jmap, key: *const c_char, value: *const c_char);
    fn jmap_put_map(map: *mut Jmap, key: *const c_char, value: *mut Jmap);
    fn jmap_free(map: *mut Jmap);
    fn ne_album_detail(id: *const c_char) -> *mut NeResp;
    fn ne_recommend_resource() -> *mut NeResp;
    fn ne_recommend_songs() -> *mut NeResp;
    fn ne_playlist_list(
        cat: *const c_char,
        limit: *const c_char,
        offset: *const c_char,
    ) -> *mut NeResp;
    fn ne_playlist_subscribe(id: *const c_char, t: *const c_char) -> *mut NeResp;
    fn ne_playlist_create(name: *const c_char, privacy: *const c_char) -> *mut NeResp;
    fn ne_resp_free(resp: *mut NeResp);
    fn decro_alloc(size: usize) -> *mut c_void;
    fn decro_free(ptr: *mut c_void);
}

static TRANSPORT: NeHttpTransport = NeHttpTransport {
    request: Some(transport_request),
};

static INIT: OnceLock<()> = OnceLock::new();
static CRYPTO_LOCK: Mutex<()> = Mutex::new(());
static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
static PENDING_SET_COOKIES: Mutex<Option<PendingSetCookies>> = Mutex::new(None);

/// When active, `qr_check_capture` and `login_refresh` capture the response
/// `Set-Cookie` headers on the calling thread instead of letting the transport
/// apply them to the live jar before the caller has verified and committed the
/// candidate cookies. Transport requests run synchronously on the same thread,
/// so a thread-local buffer is sufficient and cannot leak across concurrent
/// QR/refresh calls.
thread_local! {
    static DEFERRED_SET_COOKIE_CAPTURE: RefCell<Option<String>> = RefCell::new(None);
}

fn capture_deferred_set_cookies(raw: &str) -> bool {
    DEFERRED_SET_COOKIE_CAPTURE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(buffer) = slot.as_mut() else {
            return false;
        };
        if !raw.trim().is_empty() {
            if !buffer.is_empty() {
                buffer.push('\n');
            }
            buffer.push_str(raw);
        }
        true
    })
}

/// Starts a deferred Set-Cookie capture on the current thread. Dropping the
/// guard (including on early error returns) always clears the buffer so the
/// next request on this thread applies Set-Cookie normally again.
struct DeferredSetCookieCaptureGuard;

impl DeferredSetCookieCaptureGuard {
    fn start() -> Self {
        DEFERRED_SET_COOKIE_CAPTURE.with(|slot| {
            *slot.borrow_mut() = Some(String::new());
        });
        Self
    }

    fn take(&self) -> String {
        DEFERRED_SET_COOKIE_CAPTURE.with(|slot| slot.borrow_mut().take().unwrap_or_default())
    }
}

impl Drop for DeferredSetCookieCaptureGuard {
    fn drop(&mut self) {
        DEFERRED_SET_COOKIE_CAPTURE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

fn cstring(value: &str) -> CString {
    CString::new(value).unwrap_or_else(|_| CString::new("").expect("empty CString"))
}

fn cookie_path() -> CString {
    // Empty path disables the C jar's disk persistence; the DPAPI file owned
    // by auth.rs is the single persistent copy of the session. The old "NUL"
    // device trick still made the jar attempt "NUL.tmp<pid>" writes.
    cstring("")
}

pub fn init() {
    INIT.get_or_init(|| {
        // Browser-like headers reduce HTTP fingerprint differences without
        // faking an IP or bypassing any verification.
        std::env::set_var("NE_BROWSER_HEADERS", "1");
        unsafe {
            ne_set_api_base(cstring("https://music.163.com").as_ptr());
            ne_set_cookie_file(cookie_path().as_ptr());
            ne_http_set_transport(&TRANSPORT);
            // Risk-control retries are deliberately left off: the same switch
            // also retries non-idempotent writes such as playlist creation.
        }
    });
}

pub fn set_cookies(cookies: &str) {
    init();
    // The C jar has its own lock. Reload + import are both thread-safe and
    // must not be serialized with in-flight HTTP requests by the Rust layer.
    let raw = cstring(cookies);
    unsafe {
        ne_jar_reload();
        ne_jar_import_cookies(raw.as_ptr());
    }
}

/// Merge a cookie string into the live jar without clearing it first. Used for
/// the QR 803 response, whose `cookie` field is not always mirrored in
/// Set-Cookie headers.
#[allow(dead_code)]
pub fn merge_cookies(cookies: &str) {
    init();
    let raw = cstring(cookies);
    unsafe {
        ne_jar_import_cookies(raw.as_ptr());
    }
}

pub fn clear_cookies() {
    init();
    unsafe {
        ne_jar_reload();
    }
}

pub fn cookie_header() -> String {
    init();
    unsafe {
        let ptr = ne_global_cookie_header();
        take_c_string(ptr)
    }
}

/// Caller must hold `state::lock_auth_commit()`.
fn note_set_cookies(value: &str, source: &str, epoch: u64) {
    if value.trim().is_empty() {
        return;
    }
    let names = value
        .lines()
        .filter_map(|line| line.split('=').next())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    crate::logger::log(
        "debug",
        "auth",
        &format!(
            "set-cookie pending source={source} epoch={epoch} names={} count={}",
            names.join(","),
            names.len()
        ),
    );
    if let Ok(mut slot) = PENDING_SET_COOKIES.lock() {
        slot.get_or_insert_with(PendingSetCookies::default)
            .push(value, epoch);
    }
}

/// Take `Set-Cookie` lines observed by the C transport. Lines captured before
/// a login/logout/rotation are discarded because their epoch no longer matches.
pub fn take_pending_set_cookies(epoch: u64) -> Option<String> {
    let mut slot = PENDING_SET_COOKIES.lock().ok()?;
    let pending = slot.as_mut()?;
    let before = pending.lines.len();
    let pending_epoch = pending.epoch;
    let lines = pending.take_if_epoch(epoch);
    if lines.is_none() && before > 0 {
        if pending_epoch > epoch {
            crate::logger::log(
                "debug",
                "auth",
                &format!(
                    "pending set-cookie kept newer batch pending_epoch={pending_epoch} caller_epoch={epoch}"
                ),
            );
        } else {
            crate::logger::log(
                "info",
                "auth",
                &format!(
                    "pending set-cookie discarded: session epoch changed (pending_epoch={pending_epoch} caller_epoch={epoch})"
                ),
            );
        }
    }
    lines
}

pub fn clear_pending_set_cookies(reason: &str) {
    if let Ok(mut slot) = PENDING_SET_COOKIES.lock() {
        if let Some(pending) = slot.take() {
            if !pending.lines.trim().is_empty() {
                crate::logger::log(
                    "info",
                    "auth",
                    &format!(
                        "pending set-cookie cleared reason={reason} epoch={} count={}",
                        pending.epoch,
                        pending.lines.lines().count()
                    ),
                );
            }
        }
    }
}

/// Apply filtered Set-Cookie lines to the live C jar (direct reqwest responses
/// do not pass through the C transport). This function preserves the C jar's
/// Max-Age/Expires deletion semantics.
pub fn apply_set_cookies(raw: &str) {
    if raw.trim().is_empty() {
        return;
    }
    init();
    let raw = cstring(raw);
    unsafe {
        ne_jar_apply_set_cookies(raw.as_ptr());
    }
}

/// Filter a response's Set-Cookie headers against the current cookie session
/// and log exactly what was kept or ignored (names + fingerprints, never
/// values).
pub fn filter_response_set_cookies(
    raw: &str,
    source: &str,
    request_authenticated: bool,
    request_epoch: u64,
) -> FilteredSetCookies {
    let snapshot = state::cookie_snapshot();
    let current_epoch = snapshot.epoch;
    let current_authenticated = snapshot.authenticated;
    let filtered = cookie_policy::filter_set_cookies(
        raw,
        &CookieFilterContext {
            request_authenticated,
            request_epoch,
            current_epoch,
            current_authenticated,
            login_request: cookie_policy::is_login_path(source),
            allow_auth_delete: false,
        },
    );
    let level = if filtered.has_auth_update() || !filtered.ignored.is_empty() {
        "info"
    } else {
        "debug"
    };
    crate::logger::log(
        level,
        "auth",
        &format!(
            "set-cookie source={source} auth_request={request_authenticated} session_auth={current_authenticated} epoch_ok={} {}",
            request_epoch == current_epoch,
            filtered.summary()
        ),
    );
    filtered
}

/// Apply filtered lines to the live C jar and queue them for the Rust mirror,
/// but only if the session epoch still matches the request that produced them.
/// Caller must hold `state::lock_auth_commit()`.
pub(crate) fn apply_filtered_response_cookies_locked(
    filtered: &FilteredSetCookies,
    source: &str,
    request_epoch: u64,
) -> bool {
    if filtered.kept.trim().is_empty() {
        return false;
    }
    let snapshot = state::cookie_snapshot();
    if snapshot.epoch != request_epoch {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "set-cookie dropped source={source} reason=epoch-changed request_epoch={request_epoch} current_epoch={}",
                snapshot.epoch
            ),
        );
        return false;
    }
    let mut epoch = snapshot.epoch;
    if filtered.has_auth_update() {
        // Bump before writing the jar/pending so every response already in
        // flight is discarded instead of rotating the new session back.
        state::begin_cookie_session_locked(true);
        epoch = state::cookie_snapshot().epoch;
    }
    apply_set_cookies(&filtered.kept);
    note_set_cookies(&filtered.kept, source, epoch);
    true
}

/// Apply filtered lines to the live C jar and queue them for the Rust mirror,
/// but only if the session epoch still matches the request that produced them.
pub fn apply_filtered_response_cookies(
    filtered: &FilteredSetCookies,
    source: &str,
    request_epoch: u64,
) -> bool {
    let _guard = state::lock_auth_commit();
    apply_filtered_response_cookies_locked(filtered, source, request_epoch)
}

fn cookie_pairs(header: &str) -> Vec<(String, String)> {
    header
        .split(';')
        .filter_map(|part| {
            let mut pieces = part.trim().splitn(2, '=');
            let key = pieces.next()?.trim();
            let value = pieces.next()?.trim();
            if key.is_empty() {
                None
            } else {
                Some((key.to_string(), value.to_string()))
            }
        })
        .collect()
}

fn cookie_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

fn set_cookie(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some((_, current)) = pairs
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        *current = value.to_string();
    } else {
        pairs.push((key.to_string(), value.to_string()));
    }
}

fn cookie_string(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn random_device_id() -> String {
    let mut rng = rand::thread_rng();
    (0..52)
        .map(|_| format!("{:X}", rng.gen_range(0..16u8)))
        .collect()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

const RESPONSE_TOO_LARGE: &str = "response too large";

/// Append `chunk` only when the cumulative body length stays within `limit`.
fn append_limited(out: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    if out.len().saturating_add(chunk.len()) > limit {
        return false;
    }
    out.extend_from_slice(chunk);
    true
}

/// Stream an async response body with a hard cap on the decompressed bytes.
pub(crate) async fn read_response_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(RESPONSE_TOO_LARGE.to_string());
    }
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if !append_limited(&mut out, &chunk, limit) {
            return Err(RESPONSE_TOO_LARGE.to_string());
        }
    }
    Ok(out)
}

/// Blocking counterpart used by the C transport and the play reporter.
fn read_blocking_response_limited(
    mut response: reqwest::blocking::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(RESPONSE_TOO_LARGE.to_string());
    }
    let mut out = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        if !append_limited(&mut out, &buffer[..read], limit) {
            return Err(RESPONSE_TOO_LARGE.to_string());
        }
    }
    Ok(out)
}

/// Report a "startplay" event to NetEase's desktop log endpoint. This is what
/// updates the account's 最近播放 list; the old `/weapi/feedback/weblog`
/// endpoint returns success but is silently discarded by the server.
pub fn report_play_start(id: &str, source_id: &str) -> Result<(), String> {
    let raw_cookie = cookie_header();
    report_play_start_with_cookies(id, source_id, &raw_cookie)
}

/// Report with a previously captured raw cookie header. This path never reads
/// the live C cookie jar, so a retried report cannot be attributed to a newly
/// logged-in account after the original session ends.
pub fn report_play_start_with_cookies(
    id: &str,
    source_id: &str,
    raw_cookie: &str,
) -> Result<(), String> {
    init();
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return Err("无效的歌曲 ID".to_string());
    }
    if raw_cookie.trim().is_empty() {
        return Err("请先登录网易云".to_string());
    }
    let mut cookies = cookie_pairs(raw_cookie);
    let music_u = cookie_value(&cookies, "MUSIC_U").unwrap_or("").to_string();
    let music_a = cookie_value(&cookies, "MUSIC_A").unwrap_or("").to_string();
    if music_u.is_empty() && music_a.is_empty() {
        return Err("请先登录网易云".to_string());
    }

    let now = unix_seconds();
    let mut rng = rand::thread_rng();
    let device_id = cookie_value(&cookies, "deviceId")
        .or_else(|| cookie_value(&cookies, "sDeviceId"))
        .map(str::to_string)
        .unwrap_or_else(random_device_id);
    let csrf = cookie_value(&cookies, "__csrf").unwrap_or("").to_string();
    let buildver = now.to_string();
    let request_id = format!("{}{:03}", now.saturating_mul(1000), rng.gen_range(0..1000));
    let source_id = if source_id.is_empty() { "0" } else { source_id };

    let overrides = [
        ("os", "osx"),
        ("appver", "3.1.10.5100"),
        ("osver", "15.5"),
        ("channel", "netease"),
        ("deviceId", device_id.as_str()),
        ("versioncode", "140"),
        ("mobilename", ""),
        ("buildver", buildver.as_str()),
        ("resolution", "1920x1080"),
        ("__csrf", csrf.as_str()),
        ("requestId", request_id.as_str()),
    ];
    for (key, value) in overrides {
        set_cookie(&mut cookies, key, value);
    }

    let track_id = id.parse::<u64>().map_err(|_| "无效的歌曲 ID".to_string())?;
    let logs = serde_json::json!([{
        "action": "startplay",
        "json": {
            "id": track_id,
            "type": "song",
            "mainsite": "1",
            "mainsiteWeb": "1",
            "content": format!("id={source_id}")
        }
    }])
    .to_string();

    let mut header = vec![
        ("osver".to_string(), "15.5".to_string()),
        ("deviceId".to_string(), device_id.clone()),
        ("appver".to_string(), "3.1.10.5100".to_string()),
        ("versioncode".to_string(), "140".to_string()),
        ("mobilename".to_string(), String::new()),
        ("buildver".to_string(), buildver),
        ("resolution".to_string(), "1920x1080".to_string()),
        ("__csrf".to_string(), csrf),
        ("os".to_string(), "osx".to_string()),
        ("channel".to_string(), "netease".to_string()),
        ("requestId".to_string(), request_id),
    ];
    if !music_u.is_empty() {
        header.push(("MUSIC_U".to_string(), music_u));
    }
    if !music_a.is_empty() {
        header.push(("MUSIC_A".to_string(), music_a));
    }

    let params = {
        // The C eapi/JMap helpers are not documented as thread-safe; the
        // encryption section is short and does not perform network I/O.
        let _guard = CRYPTO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        unsafe {
            let data = jmap_new();
            if data.is_null() {
                return Err("播放上报初始化失败".to_string());
            }
            jmap_put(data, cstring("logs").as_ptr(), cstring(&logs).as_ptr());
            let header_map = jmap_new();
            if header_map.is_null() {
                jmap_free(data);
                return Err("播放上报初始化失败".to_string());
            }
            for (key, value) in &header {
                jmap_put(header_map, cstring(key).as_ptr(), cstring(value).as_ptr());
            }
            jmap_put_map(data, cstring("header").as_ptr(), header_map);
            let encrypted = ne_eapi(cstring("/api/feedback/weblog").as_ptr(), data);
            jmap_free(data);
            take_c_string(encrypted)
        }
    };
    if params.is_empty() {
        return Err("播放上报加密失败".to_string());
    }

    let response = client()
        .post("https://clientlog.music.163.com/eapi/feedback/weblog")
        .header(reqwest::header::REFERER, "https://music.163.com/")
        .header(reqwest::header::ORIGIN, "https://music.163.com")
        .header(reqwest::header::USER_AGENT, MAC_UA)
        .header(reqwest::header::COOKIE, cookie_string(&cookies))
        .form(&[("params", params.as_str())])
        .send()
        .map_err(|error| format!("播放上报失败: {error}"))?;
    let status = response.status();
    const MAX_REPORT_RESPONSE_BYTES: usize = 1024 * 1024;
    let bytes =
        read_blocking_response_limited(response, MAX_REPORT_RESPONSE_BYTES).map_err(|error| {
            if error == RESPONSE_TOO_LARGE {
                "播放上报响应过大".to_string()
            } else {
                format!("播放上报响应读取失败: {error}")
            }
        })?;
    if !status.is_success() {
        return Err(format!("播放上报失败: HTTP {status}"));
    }
    let json: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("播放上报响应格式异常: {error}"))?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(200);
    if code != 200 {
        let message = json
            .get("message")
            .or_else(|| json.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("网易云拒绝了播放上报");
        return Err(format!("{message}（{code}）"));
    }
    crate::logger::log(
        "info",
        "play",
        &format!("reported id={id} source={source_id}"),
    );
    Ok(())
}

pub fn qr_start() -> Result<(String, String), String> {
    init();
    unsafe {
        let mut code = 0.0f64;
        let mut body_ptr = ptr::null_mut();
        let mut body_len = 0usize;
        let key_ptr = ne_qr_get_key(&mut code, &mut body_ptr, &mut body_len);
        let key = take_c_string(key_ptr);
        let body = take_c_string(body_ptr);
        crate::logger::log(
            "debug",
            "qr",
            &format!(
                "key_len={} body_len={} code={code:.0}",
                key.len(),
                body.len()
            ),
        );
        if key.is_empty() {
            return Err(qr_error(&body, code, "网易云未返回二维码 key"));
        }
        let url_ptr = ne_qr_build_url(cstring(&key).as_ptr());
        let url = take_c_string(url_ptr);
        if url.is_empty() {
            return Err("网易云未返回二维码地址".to_string());
        }
        Ok((key, url))
    }
}

#[allow(dead_code)]
pub fn qr_check(unikey: &str) -> Result<(i32, String), String> {
    qr_check_capture(unikey).map(|(code, body, _)| (code, body))
}

/// Poll the QR login state while capturing the response `Set-Cookie` headers
/// instead of letting the transport mutate the live jar. The 803 login path
/// builds and validates a local candidate before committing it atomically.
pub fn qr_check_capture(unikey: &str) -> Result<(i32, String, String), String> {
    init();
    let capture = DeferredSetCookieCaptureGuard::start();
    let result = unsafe {
        let mut code = 0.0f64;
        let mut body_len = 0usize;
        let body_ptr = ne_qr_check(cstring(unikey).as_ptr(), &mut code, &mut body_len);
        let body = take_c_string(body_ptr);
        crate::logger::log(
            "debug",
            "qr",
            &format!("check body_len={} code={code:.0}", body.len()),
        );
        if body.is_empty() {
            Err("网易云登录状态响应为空".to_string())
        } else {
            Ok((code as i32, body))
        }
    }?;
    let captured = capture.take();
    Ok((result.0, result.1, captured))
}

fn value_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// Parse a `/api/login/token/refresh` JSON body. `bizCode` may be a string
/// (`"200"`/`"400"`) or a number (`200`/`400`); preserve both the numeric
/// classification and the raw/type diagnostics.
pub(crate) fn parse_login_refresh_body(
    body: &str,
    response_code: i64,
) -> (i64, Option<i64>, Option<String>, &'static str, String) {
    let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = if response_code == 0 {
        json.get("code").and_then(value_i64).unwrap_or(0)
    } else {
        response_code
    };
    let biz_value = json.get("bizCode").or_else(|| json.get("biz_code"));
    let biz_code = biz_value.and_then(value_i64);
    let (biz_code_raw, biz_code_type) = match biz_value {
        Some(Value::String(text)) => (Some(format!("\"{text}\"")), "string"),
        Some(Value::Number(number)) => (Some(number.to_string()), "number"),
        Some(Value::Null) | None => (None, "missing"),
        Some(other) => (Some(other.to_string()), "other"),
    };
    let message = json
        .get("message")
        .or_else(|| json.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (code, biz_code, biz_code_raw, biz_code_type, message)
}

/// Renew `MUSIC_U` through the eapi mobile channel:
/// `POST https://interface.music.163.com/eapi/login/token/refresh`.
///
/// 0.4.6 called `/weapi/login/token/refresh` (weapi + os=pc); production logs
/// showed every attempt returning HTTP 200 / code=200 / bizCode=400 without a
/// new MUSIC_U (30 attempts, 0 successes), so the session expired after ~72h.
/// hana-music-api PR #147 / ADR-0007 confirmed web returns bizCode 400 while
/// eapi (iPhone identity + eapi encryption, payload path
/// `/api/login/token/refresh` + `header` + `e_r:false`) returns bizCode 200 and
/// rotates `MUSIC_U` via Set-Cookie. Do not revert to weapi or the removed
/// web-session renewal path.
///
/// Invariants (see `docs/session-refresh.md`; do not regress):
/// - Every session with `MUSIC_U` may call this endpoint, including QR/import
///   cookies without `MUSIC_R_U`; `MUSIC_R_U` is issued by the response, not a
///   prerequisite.
/// - The eapi request uses an ephemeral iPhone identity built from the live
///   jar snapshot and never mutates the jar's durable `os=pc`/`NMTID`.
/// - `request_cookies` is the full live-jar snapshot before the request and
///   serves as the candidate merge base.
/// - Response `Set-Cookie` lines are captured on this thread and returned in
///   `RefreshReport::raw_set_cookies`; the transport must not mutate the live
///   jar. `auth::refresh_session` validates and commits a local candidate in
///   one epoch-guarded transaction.
pub fn login_refresh() -> Result<RefreshReport, String> {
    init();
    let request_cookies = cookie_header();
    let request_epoch = state::cookie_epoch();
    let names = crate::cookie_policy::cookie_names(&request_cookies);
    let csrf_len = crate::cookie_policy::cookie_value(&request_cookies, "__csrf")
        .map(|value| value.len())
        .unwrap_or(0);
    let has_value = |name: &str| {
        crate::cookie_policy::cookie_value(&request_cookies, name)
            .is_some_and(|value| !value.trim().is_empty())
    };
    let music_u = has_value("MUSIC_U");
    let music_r_u = has_value("MUSIC_R_U");
    let nmtid = has_value("NMTID");
    let device_id_source = if has_value("deviceId") {
        "deviceId"
    } else if has_value("sDeviceId") {
        "sDeviceId"
    } else {
        "missing"
    };
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "refresh request protocol=eapi host=interface.music.163.com path=/eapi/login/token/refresh api_path=/api/login/token/refresh body=[header,e_r] cookie_names=[{}] csrf_len={csrf_len} music_u={music_u} music_r_u={music_r_u} nmtid={nmtid} device_id_source={device_id_source}",
            names.join(",")
        ),
    );
    let capture = DeferredSetCookieCaptureGuard::start();
    let resp = unsafe { ne_login_refresh() };
    let (code, http_status, err, body) = unsafe { take_resp_full(resp)? };
    let raw_set_cookies = capture.take();
    if http_status == 0 && !err.is_empty() {
        return Err(err);
    }
    let (code, biz_code, biz_code_raw, biz_code_type, message) =
        parse_login_refresh_body(&body, code);
    crate::logger::log(
        "debug",
        "auth",
        &format!(
            "refresh response http={http_status} code={code} bizCode={} bizCodeType={biz_code_type} body_len={} captured_set_cookie_lines={}",
            biz_code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            body.len(),
            raw_set_cookies
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count()
        ),
    );
    Ok(RefreshReport {
        http_status,
        code,
        biz_code,
        biz_code_raw,
        biz_code_type,
        message,
        request_cookies,
        raw_set_cookies,
        request_epoch,
    })
}

fn response_json(resp: *mut NeResp, target: &str) -> Result<Value, String> {
    let (code, err, body) = unsafe { take_resp(resp)? };
    if !err.is_empty() {
        return Err(err);
    }
    if body.is_empty() {
        return Err(format!("{target}响应为空"));
    }
    let json: Value =
        serde_json::from_str(&body).map_err(|e| format!("{target}响应格式异常: {e}"))?;
    if let Some(status) = json.get("code").and_then(Value::as_i64) {
        if status == 301 {
            crate::logger::log(
                "warn",
                "auth",
                &format!("need login target={target} code=301"),
            );
        }
        if status != 200 && status != 0 {
            let message = json
                .get("message")
                .or_else(|| json.get("msg"))
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .unwrap_or("网易云拒绝了这次请求");
            return Err(format!("网易云：{message}（{status}, code={code}）"));
        }
    }
    Ok(json)
}

pub fn recommend_resource() -> Result<Value, String> {
    init();
    let resp = unsafe { ne_recommend_resource() };
    response_json(resp, "每日推荐歌单")
}

pub fn recommend_songs() -> Result<Value, String> {
    init();
    let resp = unsafe { ne_recommend_songs() };
    response_json(resp, "每日推荐歌曲")
}

pub fn playlist_list(cat: &str, limit: usize, offset: usize) -> Result<Value, String> {
    init();
    let cat = cstring(cat);
    let limit = cstring(&limit.to_string());
    let offset = cstring(&offset.to_string());
    let resp = unsafe { ne_playlist_list(cat.as_ptr(), limit.as_ptr(), offset.as_ptr()) };
    response_json(resp, "歌单列表")
}

pub fn playlist_subscribe(id: &str, subscribe: bool) -> Result<(), String> {
    init();
    let resp = unsafe {
        ne_playlist_subscribe(
            cstring(id).as_ptr(),
            cstring(if subscribe { "1" } else { "0" }).as_ptr(),
        )
    };
    response_json(resp, "歌单收藏")?;
    crate::logger::log(
        "info",
        "playlist",
        &format!("id={id} subscribed={subscribe}"),
    );
    Ok(())
}

pub fn playlist_create(name: &str) -> Result<String, String> {
    init();
    let resp = unsafe { ne_playlist_create(cstring(name).as_ptr(), cstring("0").as_ptr()) };
    let json = response_json(resp, "新建歌单")?;
    let id = json
        .get("playlistId")
        .or_else(|| json.get("id"))
        .and_then(|value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .ok_or_else(|| "网易云没有返回新歌单 ID".to_string())?;
    crate::logger::log("info", "playlist", &format!("created id={id}"));
    Ok(id)
}

pub fn album_detail(id: &str) -> Result<Value, String> {
    init();
    let resp = unsafe { ne_album_detail(cstring(id).as_ptr()) };
    let json = response_json(resp, "专辑详情")?;
    crate::logger::log("debug", "album", &format!("id={id} detail loaded"));
    Ok(json)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SongUrl {
    pub url: String,
    /// Quality level the server actually granted. This can be lower than the
    /// requested tier when the account/region does not allow the higher one.
    pub actual_level: String,
    /// Actual bitrate reported by the server (0 when unknown).
    pub br: u64,
    pub trial: bool,
    pub code: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SongUrlError {
    pub message: String,
    pub unavailable: bool,
}

impl std::fmt::Display for SongUrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Parse a `player/url/v1` response. Extracted from `song_url` so the
/// requested/actual quality rules can be tested without network access.
pub fn parse_song_url_response(
    id: &str,
    json: &Value,
    requested_level: &str,
    transport_code: i64,
) -> Result<SongUrl, SongUrlError> {
    let trial = json
        .pointer("/data/0/freeTrialInfo")
        .is_some_and(|value| !value.is_null());
    let level = json
        .pointer("/data/0/level")
        .and_then(Value::as_str)
        .filter(|level| !level.is_empty())
        .unwrap_or(requested_level)
        .to_string();
    let br = json
        .pointer("/data/0/br")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0);
    let inner_code = json
        .pointer("/data/0/code")
        .and_then(Value::as_i64)
        .unwrap_or(transport_code);
    if let Some(url) = json
        .pointer("/data/0/url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
    {
        // A trial URL is still playable, but the caller must know so it
        // can show "试听" instead of the requested quality.
        return Ok(SongUrl {
            url: url.to_string(),
            actual_level: level,
            br,
            trial,
            code: inner_code,
        });
    }
    if trial {
        return Err(SongUrlError {
            message: "该歌曲仅提供试听片段（需要会员）".to_string(),
            unavailable: false,
        });
    }
    if inner_code == 404 {
        crate::logger::log(
            "info",
            "song",
            &format!("unavailable id={id} level={requested_level} code={inner_code}"),
        );
        return Err(SongUrlError {
            message: "该歌曲暂无版权或已下架，无法播放".to_string(),
            unavailable: true,
        });
    }
    if transport_code == 301 || inner_code == 301 {
        crate::logger::log(
            "warn",
            "auth",
            &format!("need login song-url id={id} code=301"),
        );
    }
    Err(SongUrlError {
        message: json
            .pointer("/data/0/message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("该歌曲暂不可播放（code={inner_code}）")),
        unavailable: false,
    })
}

pub fn song_url(id: &str, level: &str) -> Result<SongUrl, SongUrlError> {
    init();
    unsafe {
        let resp = ne_song_url_v1(cstring(id).as_ptr(), cstring(level).as_ptr());
        let (code, err, body) = take_resp(resp).map_err(|message| SongUrlError {
            message,
            unavailable: false,
        })?;
        crate::logger::log(
            "debug",
            "song",
            &format!("id={id} level={level} code={code} body_len={}", body.len()),
        );
        let json: Value = serde_json::from_str(&body).map_err(|e| SongUrlError {
            message: format!("音源响应格式异常: {e}"),
            unavailable: false,
        })?;
        match parse_song_url_response(id, &json, level, code) {
            Ok(song) => Ok(song),
            Err(error) if error.unavailable => Err(error),
            Err(_) if !err.is_empty() => Err(SongUrlError {
                message: err,
                unavailable: false,
            }),
            Err(error) => Err(error),
        }
    }
}

pub fn song_like(id: &str, like: bool) -> Result<(), String> {
    init();
    unsafe {
        let resp = ne_song_like(
            cstring(id).as_ptr(),
            cstring(if like { "true" } else { "false" }).as_ptr(),
        );
        let (code, err, body) = take_resp(resp)?;
        crate::logger::log("info", "like", &format!("id={id} like={like} code={code}"));
        if code == 301 {
            crate::logger::log("warn", "auth", &format!("need login like id={id} code=301"));
        }
        if code == 200 {
            return Ok(());
        }
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|json| {
                json.get("message")
                    .or_else(|| json.get("msg"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| {
                if err.is_empty() {
                    format!("喜欢操作失败（code={code}）")
                } else {
                    err
                }
            });
        Err(message)
    }
}

fn qr_error(body: &str, code: f64, fallback: &str) -> String {
    // The QR unikey endpoint can answer -462 both for an already-authenticated
    // session and for a risk-control challenge. The caller checks the live
    // session first; if there is none, this is the actionable message.
    if code == -462.0 {
        return "网易要求完成人机验证，请稍后重试".to_string();
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|json| {
            json.get("message")
                .or_else(|| json.get("msg"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| {
            if code != 0.0 && code != 200.0 {
                format!("{fallback}（code={code:.0}）")
            } else {
                fallback.to_string()
            }
        })
}

/// A response with HTTP status 0 carrying error text is a transport/local
/// failure, never a usable business response (even if `code` is non-zero).
fn is_transport_error(http_status: i64, err: &str) -> bool {
    http_status == 0 && !err.is_empty()
}

unsafe fn take_resp_full(resp: *mut NeResp) -> Result<(i64, i64, String, String), String> {
    if resp.is_null() {
        return Err("libnetease 返回空响应".to_string());
    }
    let body = if (*resp).body.is_null() {
        String::new()
    } else {
        let bytes = std::slice::from_raw_parts((*resp).body as *const u8, (*resp).body_len);
        String::from_utf8_lossy(bytes).into_owned()
    };
    let err = if (*resp).err == 0 {
        String::new()
    } else {
        let text = if (*resp).body.is_null() {
            String::new()
        } else {
            String::from_utf8_lossy(std::slice::from_raw_parts(
                (*resp).body as *const u8,
                (*resp).body_len,
            ))
            .into_owned()
        };
        text
    };
    let code = (*resp).code as i64;
    let http_status = (*resp).http_status as i64;
    ne_resp_free(resp);
    if is_transport_error(http_status, &err) {
        return Err(err);
    }
    Ok((code, http_status, err, body))
}

unsafe fn take_resp(resp: *mut NeResp) -> Result<(i64, String, String), String> {
    let (code, _http_status, err, body) = take_resp_full(resp)?;
    Ok((code, err, body))
}

unsafe fn take_c_string(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let value = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    decro_free(ptr as *mut c_void);
    value
}

unsafe fn read_c_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

fn client() -> &'static reqwest::blocking::Client {
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 8 {
                    return attempt.error("too many redirects");
                }
                if crate::state::is_allowed_redirect_target(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .timeout(std::time::Duration::from_secs(20))
            .gzip(true)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    })
}

unsafe extern "C" fn transport_request(
    url: *const c_char,
    method: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
    cookie_header: *const c_char,
    user_agent: *const c_char,
) -> *mut NeHttpResp {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        transport_impl(url, method, body, content_type, cookie_header, user_agent)
    }));
    match result {
        Ok(response) => response,
        Err(_) => make_response(0, Vec::new(), None, Some("transport panic".to_string())),
    }
}

unsafe fn transport_impl(
    url: *const c_char,
    method: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
    cookie_header: *const c_char,
    user_agent: *const c_char,
) -> *mut NeHttpResp {
    let url = read_c_string(url);
    if url.is_empty() {
        return make_response(0, Vec::new(), None, Some("empty transport URL".to_string()));
    }
    let method = read_c_string(method);
    let safe_url = url.split('?').next().unwrap_or(&url).to_string();
    let body = read_c_string(body);
    let content_type = read_c_string(content_type);
    let cookie = read_c_string(cookie_header);
    let agent = read_c_string(user_agent);
    let request_epoch = state::cookie_epoch();
    let request_authenticated = cookie_policy::has_auth_cookie(&cookie);

    crate::logger::log(
        "debug",
        "http",
        &format!("{} {} body_len={}", method, safe_url, body.len()),
    );
    let request_method = if method.eq_ignore_ascii_case("GET") {
        reqwest::Method::GET
    } else {
        reqwest::Method::POST
    };
    let mut request = client()
        .request(request_method, &url)
        .header(reqwest::header::REFERER, "https://music.163.com/")
        .header(reqwest::header::ACCEPT, "*/*")
        .header(
            reqwest::header::USER_AGENT,
            if agent.is_empty() { USER_AGENT } else { &agent },
        );
    if !cookie.is_empty() {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    if !body.is_empty() {
        request = request.header(
            reqwest::header::CONTENT_TYPE,
            if content_type.is_empty() {
                "application/x-www-form-urlencoded"
            } else {
                content_type.as_str()
            },
        );
        request = request.body(body);
    }

    match request.send() {
        Ok(response) => {
            let status = response.status().as_u16() as c_long;
            crate::logger::log(
                "debug",
                "http",
                &format!("{} {} status={}", method, safe_url, status),
            );
            let set_cookies = response
                .headers()
                .get_all(reqwest::header::SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            // QR polling and token refresh capture Set-Cookie on this thread
            // for their validation transaction instead of mutating the live
            // jar before the candidate cookies have been verified.
            if !capture_deferred_set_cookies(&set_cookies) {
                let filtered = if set_cookies.trim().is_empty() {
                    FilteredSetCookies::default()
                } else {
                    filter_response_set_cookies(
                        &set_cookies,
                        &safe_url,
                        request_authenticated,
                        request_epoch,
                    )
                };
                // Apply inside the transport, before returning, so the C
                // response layer has nothing left to apply after the policy
                // decision.
                apply_filtered_response_cookies(&filtered, &safe_url, request_epoch);
            }
            const MAX_TRANSPORT_BYTES: usize = 16 * 1024 * 1024;
            match read_blocking_response_limited(response, MAX_TRANSPORT_BYTES) {
                Ok(bytes) => make_response(status, bytes, None, None),
                Err(error) if error == RESPONSE_TOO_LARGE => make_response(
                    status,
                    Vec::new(),
                    None,
                    Some(RESPONSE_TOO_LARGE.to_string()),
                ),
                Err(error) => make_response(
                    status,
                    Vec::new(),
                    None,
                    Some(format!("response read failed: {error}")),
                ),
            }
        }
        Err(error) => make_response(
            0,
            Vec::new(),
            None,
            Some(format!("transport request failed: {error}")),
        ),
    }
}

fn make_response(
    status: c_long,
    body: Vec<u8>,
    set_cookies: Option<String>,
    err: Option<String>,
) -> *mut NeHttpResp {
    unsafe {
        // Any required allocation failing yields a NULL response: the C caller
        // (finish in request.c) turns NULL into a transport error, which is
        // safer than a partial response (e.g. NULL body with body_len != 0 or
        // a dropped err string that would look like an empty HTTP 200).
        let body_ptr = alloc_bytes(&body);
        if body_ptr.is_null() {
            return ptr::null_mut();
        }
        let err_ptr = match err.as_deref() {
            Some(value) => {
                let allocated = alloc_c_string(value);
                if allocated.is_null() {
                    decro_free(body_ptr as *mut c_void);
                    return ptr::null_mut();
                }
                allocated
            }
            None => ptr::null_mut(),
        };
        let cookies_ptr = match set_cookies.as_deref() {
            Some(value) => {
                let allocated = alloc_c_string(value);
                if allocated.is_null() {
                    decro_free(body_ptr as *mut c_void);
                    decro_free(err_ptr as *mut c_void);
                    return ptr::null_mut();
                }
                allocated
            }
            None => ptr::null_mut(),
        };
        let response = decro_alloc(std::mem::size_of::<NeHttpResp>()) as *mut NeHttpResp;
        if response.is_null() {
            decro_free(body_ptr as *mut c_void);
            decro_free(err_ptr as *mut c_void);
            decro_free(cookies_ptr as *mut c_void);
            return ptr::null_mut();
        }
        ptr::write(
            response,
            NeHttpResp {
                status,
                body: body_ptr,
                body_len: body.len(),
                err: err_ptr,
                set_cookies: cookies_ptr,
            },
        );
        response
    }
}

unsafe fn alloc_bytes(bytes: &[u8]) -> *mut c_char {
    let ptr = decro_alloc(bytes.len() + 1) as *mut u8;
    if ptr.is_null() {
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    *ptr.add(bytes.len()) = 0;
    ptr as *mut c_char
}

unsafe fn alloc_c_string(value: &str) -> *mut c_char {
    alloc_bytes(value.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{
        append_limited, capture_deferred_set_cookies, decro_free, is_transport_error,
        make_response, ne_login_refresh_build, parse_login_refresh_body, parse_song_url_response,
        qr_error, take_c_string, DeferredSetCookieCaptureGuard, DEFERRED_SET_COOKIE_CAPTURE,
    };
    use serde_json::json;
    use std::ffi::{c_void, CStr, CString};
    use std::ptr;

    fn build_eapi_refresh_request(
        jar: &str,
        request_id: &str,
        buildver: &str,
    ) -> (String, String, String, String) {
        let jar = CString::new(jar).unwrap();
        let request_id = CString::new(request_id).unwrap();
        let buildver = CString::new(buildver).unwrap();
        let mut url = ptr::null_mut();
        let mut cookie = ptr::null_mut();
        let mut form = ptr::null_mut();
        let mut plain = ptr::null_mut();
        let rc = unsafe {
            ne_login_refresh_build(
                jar.as_ptr(),
                request_id.as_ptr(),
                buildver.as_ptr(),
                &mut url,
                &mut cookie,
                &mut form,
                &mut plain,
            )
        };
        assert_eq!(rc, 0);
        unsafe {
            (
                take_c_string(url),
                take_c_string(cookie),
                take_c_string(form),
                take_c_string(plain),
            )
        }
    }

    #[test]
    fn eapi_refresh_request_uses_interface_host_iphone_identity_and_stable_device_id() {
        let jar = "MUSIC_A_T=a; MUSIC_R_T=r; MUSIC_U=old-u; NMTID=nmtid-value; __csrf=csrf-token; os=pc; sDeviceId=0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let (url, cookie, form, plain) =
            build_eapi_refresh_request(jar, "1700000000000_0042", "1700000000");
        assert_eq!(
            url,
            "https://interface.music.163.com/eapi/login/token/refresh"
        );
        assert!(!url.contains("/weapi/"));
        assert!(url.starts_with("https://interface.music.163.com/"));
        let payload: serde_json::Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(payload["e_r"], json!(false));
        let header = payload["header"].as_object().unwrap();
        assert_eq!(
            header.get("os").and_then(|value| value.as_str()),
            Some("iPhone OS")
        );
        assert_eq!(
            header.get("osver").and_then(|value| value.as_str()),
            Some("27.0")
        );
        assert_eq!(
            header.get("appver").and_then(|value| value.as_str()),
            Some("9.6.20")
        );
        assert_eq!(
            header.get("channel").and_then(|value| value.as_str()),
            Some("distribution")
        );
        assert_eq!(
            header.get("deviceId").and_then(|value| value.as_str()),
            Some("0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF")
        );
        assert_eq!(
            header.get("__csrf").and_then(|value| value.as_str()),
            Some("csrf-token")
        );
        assert_eq!(
            header.get("MUSIC_U").and_then(|value| value.as_str()),
            Some("old-u")
        );
        assert_eq!(
            header.get("requestId").and_then(|value| value.as_str()),
            Some("1700000000000_0042")
        );
        assert_eq!(
            header.get("buildver").and_then(|value| value.as_str()),
            Some("1700000000")
        );
        assert!(cookie.contains("os=iPhone%20OS"));
        assert!(cookie.contains("osver=27.0"));
        assert!(cookie.contains("appver=9.6.20"));
        assert!(cookie.contains("channel=distribution"));
        assert!(cookie
            .contains("deviceId=0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"));
        assert!(cookie.contains("__csrf=csrf-token"));
        assert!(cookie.contains("MUSIC_U=old-u"));
        assert!(cookie.contains("NMTID=nmtid-value"));
        assert!(!cookie.contains("os=pc"));
        assert!(!cookie.contains("sDeviceId="));
        assert!(!cookie.contains("MUSIC_A_T="));
        assert!(form.starts_with("params="));
        let params = &form["params=".len()..];
        assert!(!params.is_empty());
        assert!(params
            .chars()
            .all(|character| character.is_ascii_hexdigit()));
    }

    #[test]
    fn eapi_refresh_request_prefers_device_id_and_omits_absent_auth_cookies() {
        let jar =
            "MUSIC_U=u; __csrf=c; deviceId=stable-device-id; sDeviceId=fallback-device-id; os=pc";
        let (_url, cookie, _form, plain) =
            build_eapi_refresh_request(jar, "1700000000000_0001", "1700000000");
        assert!(cookie.contains("deviceId=stable-device-id"));
        assert!(!cookie.contains("fallback-device-id"));
        assert!(!cookie.contains("NMTID="));
        assert!(!cookie.contains("MUSIC_A="));
        let payload: serde_json::Value = serde_json::from_str(&plain).unwrap();
        assert!(payload["header"].get("MUSIC_A").is_none());
        assert!(payload["header"].get("MUSIC_U").is_some());
    }

    #[test]
    fn eapi_refresh_cookie_header_percent_encodes_values() {
        let jar = "MUSIC_U=a+b/c=; __csrf=c s; NMTID=n%1; sDeviceId=dev";
        let (_url, cookie, _form, _plain) =
            build_eapi_refresh_request(jar, "1700000000000_0002", "1700000000");
        assert!(cookie.contains("MUSIC_U=a%2Bb%2Fc%3D"));
        assert!(cookie.contains("__csrf=c%20s"));
        assert!(cookie.contains("NMTID=n%251"));
        assert!(cookie.contains("os=iPhone%20OS"));
    }

    #[test]
    fn parses_string_and_numeric_biz_codes_for_refresh() {
        let (code, biz, raw, kind, message) =
            parse_login_refresh_body(r#"{"code":200,"bizCode":"200"}"#, 0);
        assert_eq!(code, 200);
        assert_eq!(biz, Some(200));
        assert_eq!(raw.as_deref(), Some("\"200\""));
        assert_eq!(kind, "string");
        assert_eq!(message, "");

        let (_, biz, raw, kind, _) = parse_login_refresh_body(r#"{"code":200,"bizCode":200}"#, 0);
        assert_eq!(biz, Some(200));
        assert_eq!(raw.as_deref(), Some("200"));
        assert_eq!(kind, "number");

        let (_, biz, raw, kind, _) =
            parse_login_refresh_body(r#"{"code":200,"bizCode":"400","message":"rejected"}"#, 0);
        assert_eq!(biz, Some(400));
        assert_eq!(raw.as_deref(), Some("\"400\""));
        assert_eq!(kind, "string");

        let (_, biz, raw, kind, _) = parse_login_refresh_body(r#"{"code":200,"bizCode":400}"#, 0);
        assert_eq!(biz, Some(400));
        assert_eq!(raw.as_deref(), Some("400"));
        assert_eq!(kind, "number");

        let (code, biz, raw, kind, _) = parse_login_refresh_body(r#"{"biz_code":"504"}"#, 0);
        assert_eq!(code, 0);
        assert_eq!(biz, Some(504));
        assert_eq!(raw.as_deref(), Some("\"504\""));
        assert_eq!(kind, "string");

        let (code, biz, raw, kind, _) = parse_login_refresh_body("not-json", 301);
        assert_eq!(code, 301);
        assert_eq!(biz, None);
        assert!(raw.is_none());
        assert_eq!(kind, "missing");
    }

    #[test]
    fn qr_462_is_reported_as_a_retryable_challenge() {
        let error = qr_error(
            r#"{"code":-462,"message":"登录状态发生变化，请稍后再试"}"#,
            -462.0,
            "二维码获取失败",
        );
        assert!(error.contains("人机验证"));
        assert!(!error.contains("登录状态发生变化"));
    }

    #[test]
    fn song_url_reads_actual_level_and_bitrate() {
        let response = json!({
            "data": [{
                "url": "https://m7.music.126.net/test.mp3",
                "level": "standard",
                "br": 128000,
                "code": 200
            }]
        });
        let song = parse_song_url_response("1", &response, "hires", 200).unwrap();
        assert_eq!(song.actual_level, "standard");
        assert_eq!(song.br, 128000);
        assert!(!song.trial);
    }

    #[test]
    fn song_url_falls_back_to_requested_level_when_missing() {
        let response = json!({
            "data": [{
                "url": "https://m7.music.126.net/test.flac",
                "code": 200
            }]
        });
        let song = parse_song_url_response("2", &response, "lossless", 200).unwrap();
        assert_eq!(song.actual_level, "lossless");
        assert_eq!(song.br, 0);
    }

    #[test]
    fn song_url_marks_trial_without_rejecting_url() {
        let response = json!({
            "data": [{
                "url": "https://m7.music.126.net/trial.mp3",
                "level": "standard",
                "freeTrialInfo": {"start": 0, "end": 30}
            }]
        });
        let song = parse_song_url_response("3", &response, "exhigh", 200).unwrap();
        assert!(song.trial);
        assert_eq!(song.actual_level, "standard");
    }

    #[test]
    fn song_url_reports_missing_url() {
        let response = json!({
            "data": [{
                "level": "standard",
                "code": 404,
                "message": "资源不存在"
            }]
        });
        let error = parse_song_url_response("4", &response, "exhigh", 200).unwrap_err();
        assert!(error.unavailable);
        assert_eq!(error.message, "该歌曲暂无版权或已下架，无法播放");
        assert_eq!(error.to_string(), error.message);
    }

    #[test]
    fn song_url_404_without_message_is_unavailable() {
        let response = json!({
            "data": [{
                "level": "standard",
                "code": 404
            }]
        });
        let error = parse_song_url_response("25639007", &response, "standard", 200).unwrap_err();
        assert!(error.unavailable);
        assert_eq!(error.message, "该歌曲暂无版权或已下架，无法播放");
        assert!(!error.message.contains("404"));
    }

    #[test]
    fn song_url_non_404_code_is_not_unavailable() {
        let with_message = json!({
            "data": [{
                "code": 301,
                "message": "需要登录"
            }]
        });
        let error = parse_song_url_response("5", &with_message, "exhigh", 200).unwrap_err();
        assert!(!error.unavailable);
        assert_eq!(error.message, "需要登录");

        let fallback = json!({
            "data": [{
                "code": -110
            }]
        });
        let error = parse_song_url_response("6", &fallback, "hires", 200).unwrap_err();
        assert!(!error.unavailable);
        assert_eq!(error.message, "该歌曲暂不可播放（code=-110）");
    }

    #[test]
    fn append_limited_accepts_exact_limit_and_rejects_overflow() {
        let mut out = Vec::new();
        assert!(append_limited(&mut out, b"abc", 5));
        assert!(append_limited(&mut out, b"de", 5));
        assert_eq!(out, b"abcde");
        assert!(!append_limited(&mut out, b"f", 5));
        assert_eq!(out, b"abcde");

        let mut single = Vec::new();
        assert!(!append_limited(&mut single, b"abcdef", 5));
        assert!(single.is_empty());

        let mut zero = Vec::new();
        assert!(append_limited(&mut zero, b"", 0));
        assert!(!append_limited(&mut zero, b"x", 0));
    }

    #[test]
    fn transport_error_requires_zero_http_status_and_error_text() {
        assert!(is_transport_error(0, "encode failed"));
        assert!(is_transport_error(0, "transport request failed: timeout"));
        assert!(!is_transport_error(0, ""));
        assert!(!is_transport_error(200, ""));
        assert!(!is_transport_error(200, "unexpected body text"));
    }

    #[test]
    fn make_response_keeps_body_pointer_and_length_consistent() {
        let body = br#"{"code":200}"#;
        let response = make_response(200, body.to_vec(), Some("MUSIC_U=next".to_string()), None);
        assert!(!response.is_null());
        unsafe {
            assert_eq!((*response).status, 200);
            assert_eq!((*response).body_len, body.len());
            assert!(!(*response).body.is_null());
            assert_eq!(
                CStr::from_ptr((*response).body).to_str().unwrap(),
                r#"{"code":200}"#
            );
            assert!((*response).err.is_null());
            assert_eq!(
                CStr::from_ptr((*response).set_cookies).to_str().unwrap(),
                "MUSIC_U=next"
            );
            decro_free((*response).body as *mut c_void);
            decro_free((*response).set_cookies as *mut c_void);
            decro_free(response as *mut c_void);
        }
    }

    #[test]
    fn deferred_set_cookie_capture_accumulates_without_applying() {
        let guard = DeferredSetCookieCaptureGuard::start();
        assert!(capture_deferred_set_cookies("MUSIC_U=next; Path=/"));
        assert!(capture_deferred_set_cookies("__csrf=next"));
        assert!(capture_deferred_set_cookies(""));
        assert_eq!(guard.take(), "MUSIC_U=next; Path=/\n__csrf=next");
        assert!(guard.take().is_empty());
        assert!(!capture_deferred_set_cookies("NMTID=ignored"));
    }

    #[test]
    fn deferred_set_cookie_capture_guard_clears_buffer_on_drop() {
        {
            let _guard = DeferredSetCookieCaptureGuard::start();
            assert!(capture_deferred_set_cookies("MUSIC_U=next"));
            DEFERRED_SET_COOKIE_CAPTURE.with(|slot| assert!(slot.borrow().is_some()));
        }
        DEFERRED_SET_COOKIE_CAPTURE.with(|slot| assert!(slot.borrow().is_none()));
        assert!(!capture_deferred_set_cookies("MUSIC_U=late"));
    }

    #[test]
    fn deferred_set_cookie_capture_is_inactive_without_guard() {
        DEFERRED_SET_COOKIE_CAPTURE.with(|slot| *slot.borrow_mut() = None);
        assert!(!capture_deferred_set_cookies("MUSIC_U=next"));
        DEFERRED_SET_COOKIE_CAPTURE.with(|slot| assert!(slot.borrow().is_none()));
    }

    #[test]
    fn make_response_preserves_error_text_with_terminal_nul() {
        let response = make_response(0, Vec::new(), None, Some("transport error".to_string()));
        assert!(!response.is_null());
        unsafe {
            assert_eq!((*response).status, 0);
            assert_eq!((*response).body_len, 0);
            assert!(!(*response).body.is_null());
            assert_eq!(*((*response).body as *const u8), 0);
            assert!(!(*response).err.is_null());
            assert_eq!(
                CStr::from_ptr((*response).err).to_str().unwrap(),
                "transport error"
            );
            assert!((*response).set_cookies.is_null());
            decro_free((*response).body as *mut c_void);
            decro_free((*response).err as *mut c_void);
            decro_free(response as *mut c_void);
        }
    }
}
