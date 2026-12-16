//! Per-account library snapshot.
//!
//! The library page can be opened before the network answers, and a single
//! failed section (playlists/recent/liked) must not clear the whole model.
//! The snapshot stores non-sensitive display data only; liked tracks are
//! reduced to ids so the file stays small.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::netease::{LibraryData, PlaylistDto, TrackDto};

const CACHE_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedLibrary {
    pub version: u32,
    pub account_id: String,
    pub playlists: Vec<PlaylistDto>,
    pub recent: Vec<TrackDto>,
    #[serde(default)]
    pub liked_header: Option<PlaylistDto>,
    #[serde(default)]
    pub liked_ids: Vec<String>,
}

impl CachedLibrary {
    pub fn from_parts(
        account_id: String,
        playlists: Vec<PlaylistDto>,
        recent: Vec<TrackDto>,
        liked: Option<&PlaylistDto>,
        liked_ids: Vec<String>,
    ) -> Self {
        let mut liked_header = liked.cloned();
        if let Some(header) = &mut liked_header {
            header.tracks.clear();
        }
        Self {
            version: CACHE_VERSION,
            account_id,
            playlists,
            recent,
            liked_header,
            liked_ids,
        }
    }

    pub fn matches(&self, account_id: &str) -> bool {
        self.version == CACHE_VERSION && !account_id.is_empty() && self.account_id == account_id
    }
}

fn cache_path() -> std::path::PathBuf {
    crate::paths::data_dir().join("library-cache.json")
}

pub fn load() -> Option<CachedLibrary> {
    let text = fs::read_to_string(cache_path()).ok()?;
    let cache: CachedLibrary = serde_json::from_str(&text).ok()?;
    (cache.version == CACHE_VERSION).then_some(cache)
}

pub fn save(cache: &CachedLibrary) {
    if let Ok(text) = serde_json::to_string(cache) {
        let path = cache_path();
        let temporary = path.with_extension(format!("json.tmp.{}", rand::random::<u64>()));
        if let Err(error) = fs::write(&temporary, &text) {
            let _ = fs::remove_file(&temporary);
            crate::logger::log(
                "warn",
                "state",
                &format!("write library cache failed: {error}"),
            );
        } else if fs::rename(&temporary, &path).is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }
}

pub fn clear() {
    let _ = fs::remove_file(cache_path());
}

/// Merge a refresh response with the previous snapshot. Failed sections keep
/// the old values; successful sections replace them. Returns `None` only when
/// the account is empty (anonymous mode has no library).
pub fn merge(
    previous: Option<&CachedLibrary>,
    fresh: &LibraryData,
    account_id: &str,
) -> Option<CachedLibrary> {
    if account_id.is_empty() {
        return None;
    }
    let playlists = if fresh.playlists_ok {
        fresh.playlists.clone()
    } else {
        previous
            .map(|cache| cache.playlists.clone())
            .unwrap_or_default()
    };
    let recent = if fresh.recent_ok {
        fresh.recent.clone()
    } else {
        previous
            .map(|cache| cache.recent.clone())
            .unwrap_or_default()
    };
    let mut liked_header = fresh
        .liked
        .clone()
        .or_else(|| previous.and_then(|cache| cache.liked_header.clone()));
    if let Some(header) = &mut liked_header {
        header.tracks.clear();
    }
    let liked_ids = if fresh.liked_ok {
        fresh.liked_ids.clone()
    } else {
        previous
            .map(|cache| cache.liked_ids.clone())
            .unwrap_or_default()
    };
    Some(CachedLibrary {
        version: CACHE_VERSION,
        account_id: account_id.to_string(),
        playlists,
        recent,
        liked_header,
        liked_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::{merge, CachedLibrary};
    use crate::netease::{LibraryData, PlaylistDto, TrackDto};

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

    fn previous() -> CachedLibrary {
        CachedLibrary::from_parts(
            "42".to_string(),
            vec![playlist("old-playlist")],
            vec![track("old-recent")],
            Some(&playlist("old-liked")),
            vec!["liked-1".to_string()],
        )
    }

    fn data(playlists_ok: bool, recent_ok: bool, liked_ok: bool) -> LibraryData {
        LibraryData {
            playlists: if playlists_ok {
                vec![playlist("new-playlist")]
            } else {
                Vec::new()
            },
            recent: if recent_ok {
                vec![track("new-recent")]
            } else {
                Vec::new()
            },
            liked: if liked_ok {
                Some(playlist("new-liked"))
            } else {
                None
            },
            liked_ids: if liked_ok {
                vec!["liked-2".to_string()]
            } else {
                Vec::new()
            },
            playlists_ok,
            recent_ok,
            liked_ok,
            error: None,
        }
    }

    #[test]
    fn failed_playlist_section_keeps_previous_values() {
        let previous = previous();
        let merged = merge(Some(&previous), &data(false, true, false), "42").unwrap();
        assert_eq!(merged.playlists[0].id, "old-playlist");
        assert_eq!(merged.recent[0].id, "new-recent");
        assert_eq!(merged.liked_ids, vec!["liked-1"]);
    }

    #[test]
    fn failed_recent_and_liked_sections_keep_previous_values() {
        let previous = previous();
        let merged = merge(Some(&previous), &data(true, false, false), "42").unwrap();
        assert_eq!(merged.playlists[0].id, "new-playlist");
        assert_eq!(merged.recent[0].id, "old-recent");
        assert_eq!(merged.liked_ids, vec!["liked-1"]);
        assert_eq!(merged.liked_header.as_ref().unwrap().id, "old-liked");
        assert!(merged.liked_header.as_ref().unwrap().tracks.is_empty());
    }

    #[test]
    fn successful_sections_replace_previous_values() {
        let previous = previous();
        let merged = merge(Some(&previous), &data(true, true, true), "42").unwrap();
        assert_eq!(merged.playlists[0].id, "new-playlist");
        assert_eq!(merged.recent[0].id, "new-recent");
        assert_eq!(merged.liked_ids, vec!["liked-2"]);
    }

    #[test]
    fn snapshot_is_account_scoped() {
        let previous = previous();
        assert!(previous.matches("42"));
        assert!(!previous.matches("43"));
        assert!(!previous.matches(""));
    }
}
