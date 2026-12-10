//! Safe-ish FFI boundary around the original Cirro `libnetease` C library.
//!
//! The library provides the weapi/eapi signing and cookie jar that NetEase
//! expects; Decro injects a reqwest-backed transport instead of libcurl.
//! Only the endpoints Decro needs (QR login, song URL, like) are wrapped here.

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

/// Result of `/weapi/login/token/refresh`. `biz_code` is NetEase's real
/// success signal (201 success, 400 rejected, 504 expired); `code` can stay
/// 200 even when `bizCode` is 400.
#[derive(Clone, Debug)]
pub struct RefreshReport {
    pub http_status: i64,
    pub code: i64,
    pub biz_code: Option<i64>,
    pub message: String,
    pub cookies: String,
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
    fn ne_apply_request_strategy();
    fn ne_login_refresh() -> *mut NeResp;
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
    let lines = pending.take_if_epoch(epoch);
    if lines.is_none() && before > 0 {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "pending set-cookie discarded: session epoch changed (pending_epoch={})",
                pending.epoch
            ),
        );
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
    let current_epoch = state::cookie_epoch();
    let current_authenticated = state::cookie_session_authenticated();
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

/// Commit filtered lines to the pending Rust mirror. If an auth cookie was
/// kept, bump the cookie epoch first so every response already in flight is
/// discarded instead of rotating the new session back.
pub fn commit_response_set_cookies(filtered: &FilteredSetCookies, source: &str) {
    if filtered.kept.trim().is_empty() {
        return;
    }
    if filtered.has_auth_update() {
        state::begin_cookie_session(true);
    }
    let epoch = state::cookie_epoch();
    note_set_cookies(&filtered.kept, source, epoch);
}

/// Apply filtered lines to the live C jar and queue them for the Rust mirror,
/// but only if the session epoch still matches the request that produced them.
pub fn apply_filtered_response_cookies(
    filtered: &FilteredSetCookies,
    source: &str,
    request_epoch: u64,
) -> bool {
    if filtered.kept.trim().is_empty() {
        return false;
    }
    if state::cookie_epoch() != request_epoch {
        crate::logger::log(
            "info",
            "auth",
            &format!(
                "set-cookie dropped source={source} reason=epoch-changed request_epoch={request_epoch} current_epoch={}",
                state::cookie_epoch()
            ),
        );
        return false;
    }
    apply_set_cookies(&filtered.kept);
    commit_response_set_cookies(filtered, source);
    true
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

/// Report a "startplay" event to NetEase's desktop log endpoint. This is what
/// updates the account's 最近播放 list; the old `/weapi/feedback/weblog`
/// endpoint returns success but is silently discarded by the server.
pub fn report_play_start(id: &str, source_id: &str) -> Result<(), String> {
    init();
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return Err("无效的歌曲 ID".to_string());
    }

    let raw_cookie = cookie_header();
    if raw_cookie.trim().is_empty() {
        return Err("请先登录网易云".to_string());
    }
    let mut cookies = cookie_pairs(&raw_cookie);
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
    let text = response
        .text()
        .map_err(|error| format!("播放上报响应读取失败: {error}"))?;
    if !status.is_success() {
        return Err(format!("播放上报失败: HTTP {status}"));
    }
    let json: Value =
        serde_json::from_str(&text).map_err(|error| format!("播放上报响应格式异常: {error}"))?;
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

pub fn qr_check(unikey: &str) -> Result<(i32, String), String> {
    init();
    unsafe {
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
            return Err("网易云登录状态响应为空".to_string());
        }
        Ok((code as i32, body))
    }
}

fn value_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// Renew `MUSIC_U` through `/weapi/login/token/refresh`.
///
/// The C wrapper keeps the request cookie set verbatim (os=pc from
/// ApplyRequestStrategy), matching the Go `LoginRefreshService`; see the
/// comment in `vendor/libnetease/src/service/services.c`.
pub fn login_refresh() -> Result<RefreshReport, String> {
    init();
    // Apply os=pc/NMTID before snapshotting the request diagnostics; the C
    // refresh entry point applies the same idempotent strategy again.
    unsafe { ne_apply_request_strategy() };
    let request_jar = cookie_header();
    let names = crate::cookie_policy::cookie_names(&request_jar);
    let csrf_len = crate::cookie_policy::cookie_value(&request_jar, "__csrf")
        .map(str::len)
        .unwrap_or(0);
    let os = crate::cookie_policy::cookie_value(&request_jar, "os").unwrap_or("-");
    let music_r_u = crate::cookie_policy::cookie_value(&request_jar, "MUSIC_R_U").is_some();
    crate::logger::log(
        "info",
        "auth",
        &format!(
            "refresh request path=/weapi/login/token/refresh body=[csrf_token] cookie_names=[{}] csrf_len={csrf_len} os={os} music_r_u={music_r_u}",
            names.join(",")
        ),
    );
    let resp = unsafe { ne_login_refresh() };
    let (code, http_status, err, body) = unsafe { take_resp_full(resp)? };
    if http_status == 0 && !err.is_empty() {
        return Err(err);
    }
    let json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let code = if code == 0 {
        json.get("code").and_then(value_i64).unwrap_or(0)
    } else {
        code
    };
    let biz_code = json
        .get("bizCode")
        .and_then(value_i64)
        .or_else(|| json.get("biz_code").and_then(value_i64));
    let message = json
        .get("message")
        .or_else(|| json.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cookies = cookie_header();
    crate::logger::log(
        "debug",
        "auth",
        &format!(
            "refresh response http={http_status} code={code} bizCode={} body_len={}",
            biz_code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            body.len()
        ),
    );
    Ok(RefreshReport {
        http_status,
        code,
        biz_code,
        message,
        cookies,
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

/// Parse a `player/url/v1` response. Extracted from `song_url` so the
/// requested/actual quality rules can be tested without network access.
pub fn parse_song_url_response(
    id: &str,
    json: &Value,
    requested_level: &str,
    transport_code: i64,
) -> Result<SongUrl, String> {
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
        return Err("该歌曲仅提供试听片段（需要会员）".to_string());
    }
    if transport_code == 301 || inner_code == 301 {
        crate::logger::log(
            "warn",
            "auth",
            &format!("need login song-url id={id} code=301"),
        );
    }
    Err(json
        .pointer("/data/0/message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("该歌曲暂不可播放（code={inner_code}）")))
}

pub fn song_url(id: &str, level: &str) -> Result<SongUrl, String> {
    init();
    unsafe {
        let resp = ne_song_url_v1(cstring(id).as_ptr(), cstring(level).as_ptr());
        let (code, err, body) = take_resp(resp)?;
        crate::logger::log(
            "debug",
            "song",
            &format!("id={id} level={level} code={code} body_len={}", body.len()),
        );
        let json: Value =
            serde_json::from_str(&body).map_err(|e| format!("音源响应格式异常: {e}"))?;
        match parse_song_url_response(id, &json, level, code) {
            Ok(song) => Ok(song),
            Err(_message) if !err.is_empty() => Err(err),
            Err(message) => Err(message),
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
    if code == 0 && http_status == 0 && !err.is_empty() {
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
            .redirect(reqwest::redirect::Policy::limited(8))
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
            // Apply inside the transport, before returning, so the C response
            // layer has nothing left to apply after the policy decision.
            apply_filtered_response_cookies(&filtered, &safe_url, request_epoch);
            const MAX_TRANSPORT_BYTES: usize = 16 * 1024 * 1024;
            if response
                .content_length()
                .is_some_and(|len| len > MAX_TRANSPORT_BYTES as u64)
            {
                return make_response(
                    status,
                    Vec::new(),
                    None,
                    Some("response too large".to_string()),
                );
            }
            match response.bytes() {
                Ok(bytes) if bytes.len() <= MAX_TRANSPORT_BYTES => {
                    make_response(status, bytes.to_vec(), None, None)
                }
                Ok(_) => make_response(
                    status,
                    Vec::new(),
                    None,
                    Some("response too large".to_string()),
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
        let body_ptr = alloc_bytes(&body);
        let err_ptr = err
            .as_deref()
            .map(|value| alloc_c_string(value))
            .unwrap_or(ptr::null_mut());
        let cookies_ptr = set_cookies
            .as_deref()
            .map(|value| alloc_c_string(value))
            .unwrap_or(ptr::null_mut());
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
    use super::{parse_song_url_response, qr_error};
    use serde_json::json;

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
        assert!(error.contains("资源不存在"));
    }
}
