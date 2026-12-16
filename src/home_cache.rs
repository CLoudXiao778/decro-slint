//! Cache snapshot for the home page.
//!
//! NetEase's daily recommendations do not change within a day, so fetching
//! them on every visit only adds latency and can make overlapping responses
//! overwrite each other. Fresh data is still fetched on every launch; the
//! cache records the local recommendation date and account id, and a snapshot
//! from an earlier day for the same account is kept as the first-frame/offline
//! fallback (fresh data replaces it once the network answers).
//! Recent plays are intentionally not cached; they are merged from the local
//! play history on every home render.

use std::fs;
#[cfg(not(windows))]
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::netease::{HomeFeed, PlaylistDto, TrackDto};

const CACHE_VERSION: u32 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedHome {
    pub version: u32,
    pub date: String,
    pub account_id: String,
    pub recommended: Vec<PlaylistDto>,
    #[serde(default)]
    pub feature: Option<PlaylistDto>,
    pub daily: Vec<TrackDto>,
    pub new_songs: Vec<TrackDto>,
}

impl CachedHome {
    pub fn from_home(account_id: &str, home: &HomeFeed) -> Self {
        Self {
            version: CACHE_VERSION,
            date: today_key(),
            account_id: account_id.to_string(),
            recommended: home.recommended.clone(),
            feature: home.feature.clone(),
            daily: home.daily.clone(),
            new_songs: home.new_songs.clone(),
        }
    }

    /// Version and account only: a snapshot from an earlier day (for example
    /// across the 06:00 recommendation rollover) is still a valid fallback
    /// when the network fails, and a successful refresh replaces it.
    pub fn matches(&self, account_id: &str) -> bool {
        self.version == CACHE_VERSION && self.account_id == account_id
    }

    pub fn to_home_feed(&self) -> HomeFeed {
        HomeFeed {
            recommended: self.recommended.clone(),
            feature: self.feature.clone(),
            new_songs: self.new_songs.clone(),
            daily: self.daily.clone(),
            recent: Vec::new(),
            error: None,
        }
    }
}

fn cache_path() -> std::path::PathBuf {
    crate::paths::data_dir().join("home-cache.json")
}

pub fn load() -> Option<CachedHome> {
    let text = fs::read_to_string(cache_path()).ok()?;
    let cache: CachedHome = serde_json::from_str(&text).ok()?;
    if cache.version == CACHE_VERSION {
        Some(cache)
    } else {
        None
    }
}

pub fn save(cache: &CachedHome) {
    if let Ok(text) = serde_json::to_string(cache) {
        let path = cache_path();
        let temporary = path.with_extension(format!("json.tmp.{}", rand::random::<u64>()));
        if let Err(error) = fs::write(&temporary, &text) {
            let _ = fs::remove_file(&temporary);
            crate::logger::log("warn", "home", &format!("write home cache failed: {error}"));
        } else if fs::rename(&temporary, &path).is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }
}

pub fn clear() {
    let _ = fs::remove_file(cache_path());
}

/// A cached home page is only a first-frame snapshot. Every launch/refresh
/// still fetches fresh data, and section-level failures keep the old values.
pub fn merge_home(cached: &HomeFeed, mut fresh: HomeFeed) -> HomeFeed {
    if fresh.recommended.is_empty() {
        fresh.recommended = cached.recommended.clone();
    }
    if fresh.feature.is_none() {
        fresh.feature = cached.feature.clone();
    }
    if fresh.new_songs.is_empty() {
        fresh.new_songs = cached.new_songs.clone();
    }
    if fresh.daily.is_empty() {
        fresh.daily = cached.daily.clone();
    }
    fresh
}

/// Never pin an empty shelf for a whole day. New songs failing is the common
/// case; a missing recommendation/daily block is also not worth caching.
pub fn is_cacheable(home: &HomeFeed, logged_in: bool) -> bool {
    !home.recommended.is_empty()
        && !home.new_songs.is_empty()
        && (!logged_in || (home.feature.is_some() && !home.daily.is_empty()))
}

/// Cache day used by the home page. NetEase refreshes the daily
/// recommendations at 06:00 local time, so a launch at 05:00 still belongs to
/// the previous recommendation day.
pub fn today_key() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;

        let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe {
            GetLocalTime(&mut time);
        }
        let mut year = time.wYear as i32;
        let mut month = time.wMonth as u32;
        let mut day = time.wDay as u32;
        if time.wHour < 6 {
            if day > 1 {
                day -= 1;
            } else if month > 1 {
                month -= 1;
                day = days_in_month(year, month);
            } else {
                year -= 1;
                month = 12;
                day = 31;
            }
        }
        format!("{year:04}-{month:02}-{day:02}")
    }
    #[cfg(not(windows))]
    {
        let days = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs().saturating_sub(6 * 3_600) / 86_400)
            .unwrap_or(0);
        format!("utc-day-{days}")
    }
}

#[cfg(windows)]
fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

#[cfg(test)]
mod tests {
    use super::{is_cacheable, merge_home, CachedHome};
    use crate::netease::{HomeFeed, PlaylistDto, TrackDto};

    fn track(id: &str) -> TrackDto {
        TrackDto {
            id: id.to_string(),
            name: id.to_string(),
            artist: "artist".to_string(),
            artist_id: "1".to_string(),
            artists: Vec::new(),
            album: "album".to_string(),
            album_id: "2".to_string(),
            duration_ms: 1000,
            cover_url: String::new(),
            fee: 0,
            quality: String::new(),
        }
    }

    fn playlist(id: &str) -> PlaylistDto {
        PlaylistDto {
            id: id.to_string(),
            name: id.to_string(),
            cover_url: String::new(),
            track_count: 1,
            play_count: 0,
            description: String::new(),
            creator: String::new(),
            special_type: 0,
            update_time: 0,
            subscribed: false,
            tracks: Vec::new(),
        }
    }

    fn home(new_songs: Vec<TrackDto>, daily: Vec<TrackDto>) -> HomeFeed {
        HomeFeed {
            recommended: vec![playlist("p1")],
            feature: Some(playlist("feature")),
            new_songs,
            daily,
            recent: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn empty_new_songs_is_not_cacheable() {
        assert!(!is_cacheable(&home(Vec::new(), vec![track("d1")]), true));
        assert!(is_cacheable(
            &home(vec![track("n1")], vec![track("d1")]),
            true
        ));
    }

    #[test]
    fn stale_day_cache_still_matches_same_account() {
        let mut cached =
            CachedHome::from_home("account-1", &home(vec![track("n1")], vec![track("d1")]));
        cached.date = "2000-01-01".to_string();
        assert!(cached.matches("account-1"));
        assert!(!cached.matches("account-2"));
        assert!(!cached.matches(""));

        let mut old_version = cached.clone();
        old_version.version = 0;
        assert!(!old_version.matches("account-1"));
    }

    #[test]
    fn failed_new_songs_section_keeps_cached_values() {
        let cached = home(vec![track("old")], vec![track("daily-old")]);
        let fresh = HomeFeed {
            recommended: vec![playlist("fresh")],
            feature: None,
            new_songs: Vec::new(),
            daily: Vec::new(),
            recent: Vec::new(),
            error: Some("新歌：网络错误".to_string()),
        };
        let merged = merge_home(&cached, fresh);
        assert_eq!(merged.recommended[0].id, "fresh");
        assert_eq!(merged.feature.as_ref().unwrap().id, "feature");
        assert_eq!(merged.new_songs[0].id, "old");
        assert_eq!(merged.daily[0].id, "daily-old");
    }

    #[test]
    fn failed_recommendation_section_keeps_cached_values() {
        let cached = home(vec![track("old")], vec![track("daily")]);
        let fresh = HomeFeed {
            recommended: Vec::new(),
            feature: Some(playlist("feature")),
            new_songs: vec![track("new")],
            daily: vec![track("daily")],
            recent: Vec::new(),
            error: Some("推荐：网络错误".to_string()),
        };
        let merged = merge_home(&cached, fresh);
        assert_eq!(merged.recommended[0].id, "p1");
        assert_eq!(merged.new_songs[0].id, "new");
    }
}
