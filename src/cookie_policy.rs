//! Cookie mutation policy shared by the C transport, direct reqwest calls and
//! the 15-second pending-Set-Cookie flush.
//!
//! The C jar, the Rust mirror and the DPAPI file must never let a late or
//! anonymous response overwrite a freshly logged-in `MUSIC_U`. The policy is
//! deliberately pure so the dangerous combinations can be tested without a
//! network or a Windows credential store.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::time::{SystemTime, UNIX_EPOCH};

pub const AUTH_COOKIE_NAMES: [&str; 3] = ["MUSIC_U", "MUSIC_R_U", "MUSIC_A"];

pub fn is_auth_cookie_name(name: &str) -> bool {
    AUTH_COOKIE_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

/// Cookies that must not be deleted by a normal response's Set-Cookie. `__csrf`
/// is not a login token, but the refresh request needs it.
pub fn is_protected_cookie_name(name: &str) -> bool {
    is_auth_cookie_name(name) || name.eq_ignore_ascii_case("__csrf")
}

pub fn has_auth_cookie(cookies: &str) -> bool {
    cookies.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        is_auth_cookie_name(name.trim()) && !value.trim().is_empty()
    })
}

pub fn cookie_map(cookies: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for part in cookies.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if !name.is_empty() && !value.is_empty() {
            map.insert(name.to_string(), value.to_string());
        }
    }
    map
}

pub fn cookie_header(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Cookie names only, for redacted request diagnostics.
pub fn cookie_names(cookies: &str) -> Vec<String> {
    cookie_map(cookies).into_keys().collect()
}

/// Case-insensitive lookup that returns the value only to the caller; callers
/// must never put the value itself into a log line.
pub fn cookie_value<'a>(cookies: &'a str, expected: &str) -> Option<&'a str> {
    cookies.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        if name.eq_ignore_ascii_case(expected) {
            let value = value.trim();
            (!value.is_empty()).then_some(value)
        } else {
            None
        }
    })
}

/// Fingerprints of only the authentication cookies. A token rotation counts
/// as changed only when one of these changes; NMTID/sDeviceId/__csrf churn is
/// not a renewed login.
pub fn auth_cookie_fingerprints(cookies: &str) -> BTreeMap<String, String> {
    cookie_map(cookies)
        .into_iter()
        .filter(|(name, _)| is_auth_cookie_name(name))
        .map(|(name, value)| (name, cookie_fingerprint(&value)))
        .collect()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn trim_start_c_whitespace(value: &str) -> &str {
    value.trim_start_matches(|c: char| c.is_ascii_whitespace())
}

fn trim_end_c_whitespace(value: &str) -> &str {
    value.trim_end_matches(|c: char| c.is_ascii_whitespace())
}

/// Extract the trimmed `name=value` pair before the first attribute separator.
/// Used by the shared Set-Cookie expiry parser and the Rust mirror merge.
pub fn set_cookie_name_value(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let pair = line.split(';').next()?;
    let (name, value) = pair.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((name, value.trim()))
}

/// Prefix parser matching `strtoll(v, &endp, 10)` followed by `endp != v`.
/// Returns `None` when no digits were consumed (empty value/garbage), so an
/// unreadable Max-Age is treated as absent rather than as zero.
fn parse_strtoll_prefix(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() && (bytes[index] as char).is_ascii_whitespace() {
        index += 1;
    }
    let mut negative = false;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        negative = bytes[index] == b'-';
        index += 1;
    }
    let digit_start = index;
    let mut magnitude: i128 = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add((bytes[index] - b'0') as i128);
        index += 1;
    }
    if index == digit_start {
        return None;
    }
    let parsed = if negative { -magnitude } else { magnitude };
    Some(if parsed > i64::MAX as i128 {
        i64::MAX
    } else if parsed < i64::MIN as i128 {
        i64::MIN
    } else {
        parsed as i64
    })
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i128 {
    let mut year = year as i128;
    let month = month as i128;
    let day = day as i128;
    year -= if month <= 2 { 1 } else { 0 };
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let yoe = year - era * 400;
    let adjusted_month = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * adjusted_month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

const HTTP_DATE_MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// Parse `[Wday,] DD Mon YYYY HH:MM:SS` as UTC seconds, mirroring
/// `parse_http_date` in `vendor/libnetease/src/core/cookiejar.c`.
fn parse_http_date(value: &str) -> Option<i64> {
    let tokens: Vec<&str> = value.split_ascii_whitespace().collect();
    let (day, month, year, time) = if tokens.len() >= 5
        && tokens[1].parse::<i64>().is_ok()
        && tokens[3].parse::<i64>().is_ok()
    {
        (tokens[1], tokens[2], tokens[3], tokens[4])
    } else if tokens.len() >= 4
        && tokens[0].parse::<i64>().is_ok()
        && tokens[2].parse::<i64>().is_ok()
    {
        (tokens[0], tokens[1], tokens[2], tokens[3])
    } else {
        return None;
    };
    let day: i64 = day.parse().ok()?;
    let year: i64 = year.parse().ok()?;
    let lower_month = month.to_ascii_lowercase();
    let month_index = HTTP_DATE_MONTHS
        .iter()
        .position(|candidate| lower_month.as_bytes().get(..3) == Some(candidate.as_bytes()))?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    if day <= 0 || hour < 0 || minute < 0 || second < 0 {
        return None;
    }
    let year = if year < 100 {
        if year < 70 {
            year + 2000
        } else {
            year + 1900
        }
    } else {
        year
    };
    let days = days_from_civil(year, (month_index + 1) as i64, day);
    let total = days * 86400 + hour as i128 * 3600 + minute as i128 * 60 + second as i128;
    Some(if total > i64::MAX as i128 {
        i64::MAX
    } else if total < i64::MIN as i128 {
        i64::MIN
    } else {
        total as i64
    })
}

/// Whether a `Set-Cookie` line means "delete this cookie", matching the C jar's
/// `set_cookie_says_delete`: only the attribute section after the first `;` is
/// inspected, Max-Age wins over Expires, and unparseable attributes are treated
/// as absent (conservative: never delete on a malformed line).
pub fn set_cookie_deletes(line: &str, now_unix: u64) -> bool {
    let Some(semicolon) = line.find(';') else {
        return false;
    };
    let mut has_max_age = false;
    let mut max_age: i64 = 0;
    let mut has_expires = false;
    let mut expires: i64 = 0;
    for attribute in line[semicolon + 1..].split(';') {
        let attribute = trim_start_c_whitespace(attribute);
        if attribute.is_empty() {
            continue;
        }
        let Some(equals) = attribute.find('=') else {
            continue;
        };
        let key = trim_end_c_whitespace(&attribute[..equals]);
        let value = &attribute[equals + 1..];
        if key.len() == 7 && key.eq_ignore_ascii_case("Max-Age") {
            match parse_strtoll_prefix(value) {
                Some(parsed) => {
                    has_max_age = true;
                    max_age = parsed;
                }
                None => has_max_age = false,
            }
        } else if key.len() == 7 && key.eq_ignore_ascii_case("Expires") {
            match parse_http_date(value) {
                Some(parsed) => {
                    has_expires = true;
                    expires = parsed;
                }
                None => has_expires = false,
            }
        }
    }
    if has_max_age {
        max_age <= 0
    } else if has_expires {
        let now = if now_unix > i64::MAX as u64 {
            i64::MAX
        } else {
            now_unix as i64
        };
        expires <= now
    } else {
        false
    }
}

fn is_cookie_attribute_name(name: &str) -> bool {
    const ATTRS: [&str; 14] = [
        "path",
        "domain",
        "expires",
        "max-age",
        "secure",
        "httponly",
        "samesite",
        "version",
        "comment",
        "commenturl",
        "discard",
        "port",
        "priority",
        "partitioned",
    ];
    ATTRS.iter().any(|attr| name.eq_ignore_ascii_case(attr))
}

/// Apply one `Set-Cookie` line to a temporary/live jar using the same
/// Max-Age/Expires deletion rules as the C cookie jar.
pub fn apply_set_cookie_line(jar: &mut BTreeMap<String, String>, line: &str, now_unix: u64) {
    let trimmed = trim_start_c_whitespace(line);
    if trimmed.is_empty() {
        return;
    }
    let first = trimmed.split(';').next().unwrap_or(trimmed);
    let Some(equals) = first.find('=') else {
        if set_cookie_deletes(trimmed, now_unix) {
            let name = first.trim();
            if !name.is_empty() {
                jar.remove(name);
            }
        }
        return;
    };
    let name = first[..equals].trim();
    if name.is_empty() {
        return;
    }
    if set_cookie_deletes(trimmed, now_unix) {
        jar.remove(name);
        return;
    }
    let value = first[equals + 1..].trim();
    if is_cookie_attribute_name(name)
        || (name.eq_ignore_ascii_case("NMTID") && value == "some_random_id_from_strategy")
    {
        return;
    }
    jar.insert(name.to_string(), value.to_string());
}

/// Merge already-filtered Set-Cookie lines into a temporary jar. Used to
/// validate a candidate cookie set before it is allowed into the live C jar.
pub fn merge_set_cookie_lines(jar: &mut BTreeMap<String, String>, raw: &str) {
    let now = unix_seconds();
    for line in raw.lines() {
        apply_set_cookie_line(jar, line, now);
    }
}

/// Merge a `Cookie`/document.cookie-style header (`a=b; c=d`) into a temporary
/// jar, mirroring the C `ne_jar_merge_cookie_str` attribute filtering.
pub fn merge_cookie_header_into(jar: &mut BTreeMap<String, String>, raw: &str) {
    for part in raw.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || is_cookie_attribute_name(name) {
            continue;
        }
        if name.eq_ignore_ascii_case("NMTID") && value == "some_random_id_from_strategy" {
            continue;
        }
        jar.insert(name.to_string(), value.to_string());
    }
}

/// Short, non-reversible fingerprint for diagnostics. Cookie values are
/// password-equivalent and must never be logged.
pub fn cookie_fingerprint(value: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    let hash = hasher.finish();
    format!("{:08x}", (hash ^ (hash >> 32)) as u32)
}

pub fn is_login_path(url_or_path: &str) -> bool {
    let lower = url_or_path.to_ascii_lowercase();
    lower.contains("/login/") || lower.contains("/login?") || lower.contains("/qr/")
}

#[derive(Clone, Copy, Debug)]
pub struct CookieFilterContext {
    pub request_authenticated: bool,
    pub request_epoch: u64,
    pub current_epoch: u64,
    pub current_authenticated: bool,
    pub login_request: bool,
    pub allow_auth_delete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookieMeta {
    pub name: String,
    pub fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoredSetCookie {
    pub name: String,
    pub reason: &'static str,
    pub fingerprint: String,
}

#[derive(Clone, Debug, Default)]
pub struct FilteredSetCookies {
    pub kept: String,
    pub kept_names: Vec<String>,
    pub kept_auth: Vec<CookieMeta>,
    pub ignored: Vec<IgnoredSetCookie>,
}

impl FilteredSetCookies {
    pub fn has_auth_update(&self) -> bool {
        !self.kept_auth.is_empty()
    }

    pub fn summary(&self) -> String {
        let kept = self
            .kept_auth
            .iter()
            .map(|meta| format!("{}:{}", meta.name, meta.fingerprint))
            .chain(
                self.kept_names
                    .iter()
                    .filter(|name| !is_auth_cookie_name(name.as_str()))
                    .map(|name| name.as_str().to_string()),
            )
            .collect::<Vec<_>>()
            .join(",");
        let ignored = self
            .ignored
            .iter()
            .map(|item| format!("{}:{}:{}", item.name, item.reason, item.fingerprint))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "kept_count={} kept=[{}] ignored_count={} ignored=[{}]",
            self.kept_names.len(),
            kept,
            self.ignored.len(),
            ignored
        )
    }
}

/// Apply the same safety rules to every Set-Cookie response:
///
/// - a response from a previous cookie epoch is entirely stale;
/// - an expired auth cookie is ignored unless the explicit logout/expire path
///   asked for deletion;
/// - auth cookies are accepted only from a login response or an authenticated
///   request in the current authenticated session;
/// - anonymous responses cannot mutate any cookie once the current session is
///   authenticated (this is what prevents pre-login home requests from
///   overwriting the new `MUSIC_U` when they finish late).
pub fn filter_set_cookies(raw: &str, context: &CookieFilterContext) -> FilteredSetCookies {
    let mut result = FilteredSetCookies::default();
    let mut kept_lines = Vec::new();
    let now = unix_seconds();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let pair = line.split(';').next().unwrap_or(line);
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() {
            continue;
        }
        let expired = set_cookie_deletes(line, now);
        let auth = is_auth_cookie_name(name);
        let reason = if context.request_epoch != context.current_epoch {
            Some("stale-epoch")
        } else if expired && is_protected_cookie_name(name) && !context.allow_auth_delete {
            Some("auth-delete-blocked")
        } else if auth
            && !(context.login_request
                || (context.request_authenticated && context.current_authenticated))
        {
            Some("auth-cookie-untrusted")
        } else if !auth
            && !(context.request_authenticated
                || !context.current_authenticated
                || context.login_request)
        {
            Some("anonymous-stale")
        } else {
            None
        };
        if let Some(reason) = reason {
            result.ignored.push(IgnoredSetCookie {
                name: name.to_string(),
                reason,
                fingerprint: cookie_fingerprint(value),
            });
            continue;
        }
        kept_lines.push(line.to_string());
        result.kept_names.push(name.to_string());
        if auth {
            result.kept_auth.push(CookieMeta {
                name: name.to_string(),
                fingerprint: cookie_fingerprint(value),
            });
        }
    }
    result.kept = kept_lines.join("\n");
    result
}

/// Pending Set-Cookie lines are tied to one cookie epoch. A login, logout or
/// token rotation bumps the epoch, so anything captured before it is dropped
/// instead of being applied to the new session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingSetCookies {
    pub epoch: u64,
    pub lines: String,
}

impl PendingSetCookies {
    pub fn push(&mut self, raw: &str, epoch: u64) {
        if raw.trim().is_empty() {
            return;
        }
        if self.epoch != epoch {
            self.epoch = epoch;
            self.lines.clear();
        }
        if !self.lines.is_empty() {
            self.lines.push('\n');
        }
        self.lines.push_str(raw);
    }

    pub fn take_if_epoch(&mut self, epoch: u64) -> Option<String> {
        if self.lines.trim().is_empty() {
            self.lines.clear();
            return None;
        }
        if self.epoch == epoch {
            return Some(std::mem::take(&mut self.lines));
        }
        if self.epoch < epoch {
            // Old pending batch from a previous cookie session: drop it.
            self.lines.clear();
            return None;
        }
        // A newer rotation's batch arrived after the caller captured its
        // epoch; keep it for the matching flush instead of dropping it.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_set_cookie_line, cookie_fingerprint, cookie_header, cookie_map, filter_set_cookies,
        has_auth_cookie, is_auth_cookie_name, is_login_path, merge_cookie_header_into,
        merge_set_cookie_lines, set_cookie_deletes, CookieFilterContext, PendingSetCookies,
    };
    use std::collections::BTreeMap;

    fn context() -> CookieFilterContext {
        CookieFilterContext {
            request_authenticated: true,
            request_epoch: 7,
            current_epoch: 7,
            current_authenticated: true,
            login_request: false,
            allow_auth_delete: false,
        }
    }

    #[test]
    fn anonymous_music_u_cannot_overwrite_a_logged_in_session() {
        let filtered = filter_set_cookies(
            "MUSIC_U=guest; Path=/",
            &CookieFilterContext {
                request_authenticated: false,
                ..context()
            },
        );
        assert!(filtered.kept.is_empty());
        assert_eq!(filtered.ignored[0].name, "MUSIC_U");
        assert_eq!(filtered.ignored[0].reason, "auth-cookie-untrusted");
    }

    #[test]
    fn expired_auth_cookie_cannot_delete_the_session() {
        let filtered = filter_set_cookies("MUSIC_U=; Max-Age=0; Path=/", &context());
        assert!(filtered.kept.is_empty());
        assert_eq!(filtered.ignored[0].reason, "auth-delete-blocked");
    }

    #[test]
    fn expired_csrf_cookie_is_not_deleted_by_a_normal_response() {
        let filtered = filter_set_cookies("__csrf=; Max-Age=0", &context());
        assert!(filtered.kept.is_empty());
        assert_eq!(filtered.ignored[0].reason, "auth-delete-blocked");
    }

    #[test]
    fn stale_epoch_discards_every_cookie() {
        let filtered = filter_set_cookies(
            "MUSIC_U=new\nNMTID=guest",
            &CookieFilterContext {
                request_epoch: 6,
                ..context()
            },
        );
        assert!(filtered.kept.is_empty());
        assert_eq!(filtered.ignored.len(), 2);
        assert!(filtered
            .ignored
            .iter()
            .all(|item| item.reason == "stale-epoch"));
    }

    #[test]
    fn login_response_can_create_auth_cookies() {
        let filtered = filter_set_cookies(
            "MUSIC_U=new\n__csrf=csrf",
            &CookieFilterContext {
                request_authenticated: false,
                request_epoch: 3,
                current_epoch: 3,
                current_authenticated: false,
                login_request: true,
                allow_auth_delete: false,
            },
        );
        assert_eq!(
            filtered
                .kept_names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["MUSIC_U", "__csrf"]
        );
        assert!(filtered.has_auth_update());
    }

    #[test]
    fn authenticated_refresh_may_rotate_music_u() {
        let filtered = filter_set_cookies("MUSIC_U=rotated\n__csrf=next", &context());
        assert_eq!(
            filtered
                .kept_names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["MUSIC_U", "__csrf"]
        );
        assert_eq!(filtered.kept_auth[0].name, "MUSIC_U");
        assert_eq!(filtered.kept_auth[0].fingerprint.len(), 8);
    }

    #[test]
    fn anonymous_non_auth_cookie_is_ignored_after_login() {
        let filtered = filter_set_cookies(
            "NMTID=guest",
            &CookieFilterContext {
                request_authenticated: false,
                ..context()
            },
        );
        assert!(filtered.kept.is_empty());
        assert_eq!(filtered.ignored[0].reason, "anonymous-stale");
    }

    #[test]
    fn guest_session_may_store_non_auth_cookies_but_not_auth_cookies() {
        let filtered = filter_set_cookies(
            "NMTID=guest\nMUSIC_U=guest",
            &CookieFilterContext {
                request_authenticated: false,
                request_epoch: 1,
                current_epoch: 1,
                current_authenticated: false,
                login_request: false,
                allow_auth_delete: false,
            },
        );
        assert_eq!(
            filtered
                .kept_names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["NMTID"]
        );
        assert_eq!(filtered.ignored[0].name, "MUSIC_U");
    }

    #[test]
    fn pending_cookies_are_dropped_when_the_epoch_changes() {
        let mut pending = PendingSetCookies::default();
        pending.push("MUSIC_U=old", 4);
        assert_eq!(pending.take_if_epoch(5), None);
        assert!(pending.lines.is_empty());

        pending.push("MUSIC_U=new", 5);
        pending.push("__csrf=next", 5);
        assert_eq!(
            pending.take_if_epoch(5).as_deref(),
            Some("MUSIC_U=new\n__csrf=next")
        );
    }

    #[test]
    fn pending_newer_batch_is_preserved_for_the_matching_flush() {
        let mut pending = PendingSetCookies::default();
        pending.push("MUSIC_U=rotated", 6);
        // A timer that captured epoch 5 must not discard the newer epoch 6
        // batch; the next timer tick with epoch 6 takes it intact.
        assert_eq!(pending.take_if_epoch(5), None);
        assert_eq!(pending.epoch, 6);
        assert_eq!(pending.lines, "MUSIC_U=rotated");
        assert_eq!(pending.take_if_epoch(6).as_deref(), Some("MUSIC_U=rotated"));
        assert!(pending.lines.is_empty());
        assert_eq!(pending.take_if_epoch(6), None);
    }

    #[test]
    fn expired_auth_cookie_variants_are_blocked_by_filter() {
        for line in [
            "MUSIC_U=old; Max-Age=-1",
            "MUSIC_U=old; Max-Age=0",
            "MUSIC_U=old; max-age=0",
            "MUSIC_U=old; Max-Age= 0",
            "MUSIC_U=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            "MUSIC_U=old; Max-Age=abc; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        ] {
            let filtered = filter_set_cookies(line, &context());
            assert!(filtered.kept.is_empty(), "must block deletion: {line}");
            assert_eq!(filtered.ignored[0].reason, "auth-delete-blocked");
        }
        for line in [
            "MUSIC_U=value_max-age=0; Path=/",
            "MUSIC_U=max-age=0",
            "MUSIC_U=old; Max-Age=3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            "MUSIC_U=old; Expires=not-a-date",
            "MUSIC_U=",
            "MUSIC_U=; Path=/",
        ] {
            let filtered = filter_set_cookies(line, &context());
            assert_eq!(filtered.kept.as_str(), line, "must keep non-delete: {line}");
            assert!(filtered.ignored.is_empty(), "unexpected ignore: {line}");
        }
    }

    #[test]
    fn set_cookie_delete_parser_matches_c_jar_semantics() {
        let now = 1_700_000_000;
        assert!(set_cookie_deletes("MUSIC_U=old; Max-Age=-1", now));
        assert!(set_cookie_deletes("MUSIC_U=old; Max-Age=0", now));
        assert!(set_cookie_deletes("MUSIC_U=old; max-age=0", now));
        assert!(set_cookie_deletes("MUSIC_U=old; Max-Age= 0", now));
        assert!(set_cookie_deletes("MUSIC_U=old; Max-Age=+0", now));
        assert!(set_cookie_deletes("MUSIC_U=old; Max-Age = -5", now));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            now
        ));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=01 Jan 1970 00:00:00",
            now
        ));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=Thu, 01 Jan 1970 00:00:00",
            now
        ));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=Sat, 01 Jan 2000 00:00:00 GMT",
            now
        ));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=01 Jan 70 00:00:00 GMT",
            now
        ));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=01 Jan 1970 00:00:00 GMT; Path=/",
            now
        ));
        assert!(!set_cookie_deletes(
            "MUSIC_U=old; Expires=Fri, 01 Jan 2099 00:00:00 GMT",
            now
        ));
        assert!(!set_cookie_deletes(
            "MUSIC_U=old; Expires=01 Jan 69 00:00:00 GMT",
            now
        ));
        // Max-Age takes precedence over a stale Expires attribute.
        assert!(!set_cookie_deletes(
            "MUSIC_U=old; Max-Age=3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            now
        ));
        assert!(!set_cookie_deletes("MUSIC_U=old; Max-Age=abc", now));
        assert!(!set_cookie_deletes("MUSIC_U=old; Max-Age=", now));
        assert!(!set_cookie_deletes("MUSIC_U=old; Max-Age=-", now));
        assert!(!set_cookie_deletes("MUSIC_U=old; Max-Age=+", now));
        // An invalid Max-Age is absent, so Expires still applies.
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Max-Age=abc; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            now
        ));
        // The keyword in the value or with no attribute section never deletes.
        assert!(!set_cookie_deletes("MUSIC_U=value_max-age=0; Path=/", now));
        assert!(!set_cookie_deletes("MUSIC_U=max-age=0", now));
        assert!(!set_cookie_deletes("MUSIC_U=old; Path=/", now));
        assert!(!set_cookie_deletes("MUSIC_U=", now));
        assert!(!set_cookie_deletes("MUSIC_U=; Path=/", now));
        // Malformed dates are conservative (kept).
        assert!(!set_cookie_deletes(
            "MUSIC_U=old; Expires=Thu, 00 Jan 1970 00:00:00 GMT",
            now
        ));
        assert!(!set_cookie_deletes("MUSIC_U=old; Expires=not-a-date", now));
        assert!(!set_cookie_deletes(
            "MUSIC_U=old; Expires=Thu, 01 Foo 1970 00:00:00 GMT",
            now
        ));
        // Last attribute of the same kind wins, mirroring the C parser.
        assert!(!set_cookie_deletes(
            "MUSIC_U=old; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Expires=bad",
            now
        ));
        assert!(set_cookie_deletes(
            "MUSIC_U=old; Expires=bad; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            now
        ));
    }

    #[test]
    fn apply_set_cookie_line_matches_expiry_and_empty_value_rules() {
        let now = 1_700_000_000;
        let mut jar = cookie_map("MUSIC_U=old; NMTID=keep");
        apply_set_cookie_line(&mut jar, "MUSIC_U=old; Max-Age=-1", now);
        assert!(!jar.contains_key("MUSIC_U"));
        assert_eq!(jar.get("NMTID").map(String::as_str), Some("keep"));

        apply_set_cookie_line(&mut jar, "NMTID=new; Path=/", now);
        assert_eq!(jar.get("NMTID").map(String::as_str), Some("new"));

        apply_set_cookie_line(&mut jar, "MUSIC_U=; Path=/", now);
        assert_eq!(jar.get("MUSIC_U").map(String::as_str), Some(""));

        let mut merged = cookie_map("NMTID=keep");
        merge_set_cookie_lines(
            &mut merged,
            "MUSIC_U=fresh; Max-Age=3600\nNMTID=gone; Max-Age=0",
        );
        assert_eq!(merged.get("MUSIC_U").map(String::as_str), Some("fresh"));
        assert!(!merged.contains_key("NMTID"));
    }

    #[test]
    fn merge_cookie_header_into_filters_attributes_and_fake_nmtid() {
        let mut jar = BTreeMap::new();
        jar.insert("OLD".to_string(), "1".to_string());
        merge_cookie_header_into(
            &mut jar,
            "MUSIC_U=music; __csrf=csrf; Path=/; NMTID=some_random_id_from_strategy",
        );
        assert_eq!(jar.get("MUSIC_U").map(String::as_str), Some("music"));
        assert_eq!(jar.get("__csrf").map(String::as_str), Some("csrf"));
        assert!(!jar.contains_key("Path"));
        assert!(!jar.contains_key("NMTID"));
        assert_eq!(jar.get("OLD").map(String::as_str), Some("1"));
    }

    #[test]
    fn cookie_jar_roundtrips_and_fingerprints_are_stable() {
        let text = "MUSIC_U=abc; __csrf=def; NMTID=xyz";
        let map = cookie_map(text);
        assert!(has_auth_cookie(text));
        assert!(is_auth_cookie_name("music_u"));
        assert!(!is_auth_cookie_name("__csrf"));
        assert_eq!(
            cookie_map(&cookie_header(&map)),
            map,
            "persist/restore must preserve names and values"
        );
        assert_eq!(cookie_fingerprint("abc"), cookie_fingerprint("abc"));
        assert_ne!(cookie_fingerprint("abc"), cookie_fingerprint("def"));
        assert_eq!(
            crate::cookie_policy::cookie_names(text),
            vec!["MUSIC_U", "NMTID", "__csrf"]
        );
        assert_eq!(
            crate::cookie_policy::cookie_value(text, "__CSRF"),
            Some("def")
        );
        assert_eq!(crate::cookie_policy::cookie_value(text, "MUSIC_R_U"), None);
    }

    #[test]
    fn only_auth_cookie_changes_count_as_a_rotation() {
        let before = "MUSIC_U=old; __csrf=a; NMTID=one";
        let non_auth = "MUSIC_U=old; __csrf=b; NMTID=two; sDeviceId=x";
        let auth = "MUSIC_U=new; __csrf=a; NMTID=one";
        assert_eq!(
            crate::cookie_policy::auth_cookie_fingerprints(before),
            crate::cookie_policy::auth_cookie_fingerprints(non_auth)
        );
        assert_ne!(
            crate::cookie_policy::auth_cookie_fingerprints(before),
            crate::cookie_policy::auth_cookie_fingerprints(auth)
        );
    }

    #[test]
    fn candidate_jar_merges_filtered_set_cookie_lines() {
        let mut jar = cookie_map("MUSIC_U=old; NMTID=one");
        crate::cookie_policy::merge_set_cookie_lines(
            &mut jar,
            "MUSIC_U=new; Path=/\nNMTID=one; Max-Age=0",
        );
        assert_eq!(jar.get("MUSIC_U").map(String::as_str), Some("new"));
        assert!(!jar.contains_key("NMTID"));
    }

    #[test]
    fn login_paths_are_detected() {
        assert!(is_login_path("/weapi/login/qrcode/client/login"));
        assert!(is_login_path(
            "https://music.163.com/weapi/login/token/refresh"
        ));
        assert!(!is_login_path("/api/nuser/account/get"));
    }
}
