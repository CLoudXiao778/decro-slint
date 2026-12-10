//! Cookie mutation policy shared by the C transport, direct reqwest calls and
//! the 15-second pending-Set-Cookie flush.
//!
//! The C jar, the Rust mirror and the DPAPI file must never let a late or
//! anonymous response overwrite a freshly logged-in `MUSIC_U`. The policy is
//! deliberately pure so the dangerous combinations can be tested without a
//! network or a Windows credential store.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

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

/// Fingerprints of only the authentication cookies. A web refresh counts as
/// rotated only when one of these changes; NMTID/sDeviceId/__csrf churn is
/// not a renewed login.
pub fn auth_cookie_fingerprints(cookies: &str) -> BTreeMap<String, String> {
    cookie_map(cookies)
        .into_iter()
        .filter(|(name, _)| is_auth_cookie_name(name))
        .map(|(name, value)| (name, cookie_fingerprint(&value)))
        .collect()
}

/// Merge already-filtered Set-Cookie lines into a temporary jar. Used to
/// validate a candidate cookie set before it is allowed into the live C jar.
pub fn merge_set_cookie_lines(jar: &mut BTreeMap<String, String>, raw: &str) {
    for line in raw.lines() {
        let Some(pair) = line.split(';').next() else {
            continue;
        };
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        let lower = line.to_ascii_lowercase();
        let expired = value.is_empty()
            || lower.contains("max-age=0")
            || lower.contains("expires=thu, 01 jan 1970");
        if expired {
            jar.remove(name);
        } else {
            jar.insert(name.to_string(), value.to_string());
        }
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
        let lower = line.to_ascii_lowercase();
        let expired = value.is_empty()
            || lower.contains("max-age=0")
            || lower.contains("expires=thu, 01 jan 1970");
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
            let lines = std::mem::take(&mut self.lines);
            Some(lines)
        } else {
            self.lines.clear();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cookie_fingerprint, cookie_header, cookie_map, filter_set_cookies, has_auth_cookie,
        is_auth_cookie_name, is_login_path, CookieFilterContext, PendingSetCookies,
    };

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
