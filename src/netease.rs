use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};

use crate::state::{AppState, API_BASE};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackDto {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub artist_id: String,
    pub artists: Vec<ArtistRef>,
    pub album: String,
    pub album_id: String,
    pub duration_ms: u64,
    pub cover_url: String,
    pub fee: i64,
    pub quality: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistDto {
    pub id: String,
    pub name: String,
    pub cover_url: String,
    pub track_count: u64,
    pub play_count: u64,
    pub description: String,
    pub creator: String,
    pub special_type: i64,
    pub update_time: u64,
    pub subscribed: bool,
    pub tracks: Vec<TrackDto>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeFeed {
    pub recommended: Vec<PlaylistDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<PlaylistDto>,
    pub new_songs: Vec<TrackDto>,
    pub daily: Vec<TrackDto>,
    pub recent: Vec<TrackDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryData {
    pub playlists: Vec<PlaylistDto>,
    pub recent: Vec<TrackDto>,
    pub liked: Option<PlaylistDto>,
    /// Liked-track ids only; the full liked playlist is fetched on demand.
    #[serde(default)]
    pub liked_ids: Vec<String>,
    /// Section-level success flags. A failed section returns an empty list,
    /// and the caller keeps the previous snapshot instead of clearing the page.
    pub playlists_ok: bool,
    pub recent_ok: bool,
    pub liked_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchData {
    pub songs: Vec<TrackDto>,
    pub playlists: Vec<PlaylistDto>,
    pub artists: Vec<ArtistInfo>,
    pub albums: Vec<AlbumInfo>,
    pub lyrics: Vec<LyricSearchDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricSearchDto {
    pub track: TrackDto,
    pub lines: Vec<String>,
}

impl SearchData {
    fn empty() -> Self {
        Self {
            songs: Vec::new(),
            playlists: Vec::new(),
            artists: Vec::new(),
            albums: Vec::new(),
            lyrics: Vec::new(),
            error: None,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricLine {
    pub time: f64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistInfo {
    pub id: String,
    pub name: String,
    pub avatar_url: String,
    pub brief_desc: String,
    pub aliases: Vec<String>,
    pub album_count: u64,
    pub song_count: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumInfo {
    pub id: String,
    pub name: String,
    pub cover_url: String,
    pub publish_time: u64,
    pub size: u64,
    pub company: String,
    pub kind: String,
    pub artist: String,
    pub artist_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistRef {
    pub id: String,
    pub name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistPageData {
    pub artist: ArtistInfo,
    pub songs: Vec<TrackDto>,
    pub albums: Vec<AlbumInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumPageData {
    pub album: AlbumInfo,
    pub description: String,
    pub artists: Vec<ArtistRef>,
    pub songs: Vec<TrackDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricData {
    pub lines: Vec<LyricLine>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LikeResult {
    pub liked: bool,
}

async fn get_json(state: &AppState, path: &str, query: &[(&str, String)]) -> Result<Value, String> {
    let mut request = state
        .api
        .get(format!("{API_BASE}{path}"))
        .query(query)
        .header(reqwest::header::REFERER, format!("{API_BASE}/"));
    // The C jar also receives Set-Cookie updates from weapi calls, so prefer
    // it when present to keep direct requests in sync with the login session.
    let jar_cookies = crate::libnetease::cookie_header();
    let cookies = if !jar_cookies.trim().is_empty() {
        Some(jar_cookies)
    } else {
        state.cookie_header()
    };
    let request_epoch = crate::state::cookie_epoch();
    let request_authenticated = cookies
        .as_deref()
        .is_some_and(crate::cookie_policy::has_auth_cookie);
    if let Some(cookies) = cookies.as_deref() {
        request = request.header(reqwest::header::COOKIE, cookies);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("网易云请求失败: {e}"))?;
    let set_cookies = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !set_cookies.is_empty() {
        let filtered = crate::libnetease::filter_response_set_cookies(
            &set_cookies,
            path,
            request_authenticated,
            request_epoch,
        );
        if crate::libnetease::apply_filtered_response_cookies(&filtered, path, request_epoch) {
            let merge_epoch = crate::state::cookie_epoch();
            if state.merge_set_cookie(&filtered.kept, path, merge_epoch) {
                crate::auth::persist_state_cookies(state);
            }
        }
    }
    if !response.status().is_success() {
        return Err(format!("网易云接口返回 HTTP {}", response.status()));
    }
    // Cap the streamed body before parsing so a runaway/gzip-bombed response
    // cannot grow the process without bound.
    const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
    let bytes = match crate::libnetease::read_response_limited(response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) if error == "response too large" => return Err("网易云响应过大".to_string()),
        Err(error) => return Err(format!("网易云响应读取失败: {error}")),
    };
    let json: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("网易云响应格式异常: {e}"))?;
    check_code(&json, path)?;
    Ok(json)
}

fn check_code(json: &Value, path: &str) -> Result<(), String> {
    let Some(code) = json.get("code").and_then(Value::as_i64) else {
        return Ok(());
    };
    if code == 200 || code == 0 {
        return Ok(());
    }
    let message = json
        .get("message")
        .or_else(|| json.get("msg"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("网易云拒绝了这次请求，请稍后重试");
    if code == 301 {
        crate::logger::log(
            "warn",
            "auth",
            &format!("need login path={path} code=301 message={message}"),
        );
    }
    Err(format!("网易云：{message}（{code}）"))
}

fn value_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// NetEase mixes integer and floating-point numbers (play counts are often
/// `2.11E7`). Accept both instead of silently turning them into 0.
fn value_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
}

fn sized_cover(url: &str) -> String {
    let url = url.trim();
    if url.is_empty() {
        return String::new();
    }
    let url = https_url(url);
    if url.contains('?') {
        format!("{url}&param=500y500")
    } else {
        format!("{url}?param=500y500")
    }
}

fn https_url(url: &str) -> String {
    url.strip_prefix("http://")
        .map(|rest| format!("https://{rest}"))
        .unwrap_or_else(|| url.to_string())
}

fn has_object(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(|item| !item.is_null())
}

fn first_artist_id(value: &Value) -> String {
    value
        .get("ar")
        .or_else(|| value.get("artists"))
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(|artist| artist.get("id"))
        .and_then(value_string)
        .unwrap_or_default()
}

fn normalize_artist(value: &Value) -> Option<ArtistInfo> {
    let id = value.get("id").and_then(value_string)?;
    let aliases = value
        .get("alias")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .filter(|alias| !alias.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(ArtistInfo {
        id,
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("未知歌手")
            .to_string(),
        avatar_url: value
            .get("picUrl")
            .or_else(|| value.get("img1v1Url"))
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(sized_cover)
            .unwrap_or_default(),
        brief_desc: value
            .get("briefDesc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        aliases,
        album_count: value.get("albumSize").and_then(value_u64).unwrap_or(0),
        song_count: value.get("musicSize").and_then(value_u64).unwrap_or(0),
    })
}

fn normalize_album(
    value: &Value,
    fallback_artist_id: &str,
    fallback_artist: &str,
) -> Option<AlbumInfo> {
    let id = value.get("id").and_then(value_string)?;
    let artists = value.get("artists").and_then(Value::as_array);
    let artist = artists
        .map(|list| {
            list.iter()
                .filter_map(|artist| artist.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| fallback_artist.to_string());
    let artist_id = artists
        .and_then(|list| list.first())
        .and_then(|artist| artist.get("id"))
        .and_then(value_string)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| fallback_artist_id.to_string());
    Some(AlbumInfo {
        id,
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("未命名专辑")
            .to_string(),
        cover_url: value
            .get("picUrl")
            .or_else(|| value.get("blurPicUrl"))
            .and_then(Value::as_str)
            .map(sized_cover)
            .unwrap_or_default(),
        publish_time: value.get("publishTime").and_then(value_u64).unwrap_or(0),
        size: value.get("size").and_then(value_u64).unwrap_or(0),
        company: value
            .get("company")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        kind: value
            .get("subType")
            .or_else(|| value.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("专辑")
            .to_string(),
        artist,
        artist_id,
    })
}

pub fn normalize_song(value: &Value) -> Option<TrackDto> {
    let id = value.get("id").and_then(value_string)?;
    let name = value
        .get("name")
        .or_else(|| value.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("未知歌曲")
        .to_string();

    let artist_list = value
        .get("ar")
        .or_else(|| value.get("artists"))
        .and_then(Value::as_array);
    let artists = artist_list
        .map(|list| {
            list.iter()
                .filter_map(|artist| artist.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "未知艺人".to_string());
    let artist_refs = artist_list
        .map(|list| {
            list.iter()
                .filter_map(|artist| {
                    let id = artist.get("id").and_then(value_string)?;
                    let name = artist.get("name").and_then(Value::as_str)?;
                    Some(ArtistRef {
                        id,
                        name: name.to_string(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let album_value = value.get("al").or_else(|| value.get("album"));
    let album = album_value
        .and_then(|album| album.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("未知专辑")
        .to_string();
    let cover = album_value
        .and_then(|album| {
            album
                .get("picUrl")
                .or_else(|| album.get("blurPicUrl"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("picUrl").and_then(Value::as_str))
        .map(sized_cover)
        .unwrap_or_default();

    let artist_id = first_artist_id(value);
    let album_id = album_value
        .and_then(|album| album.get("id"))
        .and_then(value_string)
        .unwrap_or_default();
    let duration_ms = value
        .get("dt")
        .or_else(|| value.get("duration"))
        .and_then(value_u64)
        .unwrap_or(0);
    let fee = value.get("fee").and_then(Value::as_i64).unwrap_or(0);

    let quality = if has_object(value, "hr") || has_object(value, "hrMusic") {
        "Hi-Res"
    } else if has_object(value, "sq") || has_object(value, "sqMusic") {
        "SQ"
    } else if has_object(value, "h") || has_object(value, "hMusic") {
        "HQ"
    } else {
        "标准"
    }
    .to_string();

    Some(TrackDto {
        id,
        name,
        artist: artists,
        artist_id,
        artists: artist_refs,
        album,
        album_id,
        duration_ms,
        cover_url: cover,
        fee,
        quality,
    })
}

fn normalize_tracks(value: Option<&Value>) -> Vec<TrackDto> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(normalize_song).collect())
        .unwrap_or_default()
}

pub fn normalize_playlist(value: &Value) -> Option<PlaylistDto> {
    let id = value.get("id").and_then(value_string)?;
    let tracks = normalize_tracks(value.get("tracks"));
    let track_count = value
        .get("trackCount")
        .and_then(value_u64)
        .unwrap_or(tracks.len() as u64);
    let play_count = value.get("playCount").and_then(value_u64).unwrap_or(0);
    let cover_url = value
        .get("coverImgUrl")
        .or_else(|| value.get("picUrl"))
        .and_then(Value::as_str)
        .map(sized_cover)
        .unwrap_or_default();
    let creator = value
        .get("creator")
        .and_then(|creator| creator.get("nickname"))
        .and_then(Value::as_str)
        .unwrap_or("网易云音乐")
        .to_string();
    let description = value
        .get("description")
        .or_else(|| value.get("copywriter"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let special_type = value
        .get("specialType")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let update_time = value.get("updateTime").and_then(value_u64).unwrap_or(0);
    let subscribed = value
        .get("subscribed")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(PlaylistDto {
        id,
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("未命名歌单")
            .to_string(),
        cover_url,
        track_count,
        play_count,
        description,
        creator,
        special_type,
        update_time,
        subscribed,
        tracks,
    })
}

fn playlists_from(value: Option<&Value>) -> Vec<PlaylistDto> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(normalize_playlist).collect())
        .unwrap_or_default()
}

fn parse_daily(value: &Value) -> Vec<TrackDto> {
    let daily = normalize_tracks(value.pointer("/data/dailySongs"));
    if !daily.is_empty() {
        return daily;
    }
    value
        .get("recommend")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(normalize_song).collect())
        .unwrap_or_default()
}

fn parse_recent(value: &Value) -> Vec<TrackDto> {
    let list = value
        .get("allData")
        .or_else(|| value.get("weekData"))
        .and_then(Value::as_array);
    list.map(|items| {
        items
            .iter()
            .map(|item| item.get("song").unwrap_or(item))
            .filter_map(normalize_song)
            .collect()
    })
    .unwrap_or_default()
}

fn parse_recent_song_list(value: &Value) -> Vec<TrackDto> {
    let list = value
        .get("data")
        .and_then(|data| {
            data.get("list")
                .and_then(Value::as_array)
                .or_else(|| data.as_array())
        })
        .or_else(|| value.get("list").and_then(Value::as_array));
    list.map(|items| {
        items
            .iter()
            .filter_map(|item| {
                let song = item
                    .get("song")
                    .or_else(|| item.get("data"))
                    .or_else(|| item.get("track"))
                    .unwrap_or(item);
                normalize_song(song)
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Recent play history: prefer the chronological endpoint, fall back to the
/// all-time play ranking (the week-only ranking is too short for this list).
pub async fn recent_played(state: &AppState) -> Result<Vec<TrackDto>, String> {
    match get_json(
        state,
        "/api/play-record/song/list",
        &[("limit", "100".to_string())],
    )
    .await
    {
        Ok(value) => {
            let list = parse_recent_song_list(&value);
            crate::logger::log(
                "debug",
                "recent",
                &format!("play-record/song/list count={}", list.len()),
            );
            if !list.is_empty() {
                return Ok(list);
            }
        }
        Err(error) => crate::logger::log(
            "debug",
            "recent",
            &format!("play-record/song/list failed: {error}"),
        ),
    }

    let uid = state
        .account()
        .ok_or_else(|| "请先登录网易云".to_string())?
        .user_id;
    let value = get_json(
        state,
        "/api/v1/play/record",
        &[
            ("uid", uid),
            ("type", "0".to_string()),
            ("limit", "100".to_string()),
        ],
    )
    .await?;
    let list = parse_recent(&value);
    crate::logger::log(
        "debug",
        "recent",
        &format!("user/record allData count={}", list.len()),
    );
    Ok(list)
}

async fn daily_recommend_songs(state: &AppState) -> Result<Value, String> {
    if state.account().is_some() {
        match tokio::task::spawn_blocking(crate::libnetease::recommend_songs).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => {
                crate::logger::log("warn", "home", &format!("daily songs failed: {error}"));
            }
            Err(error) => {
                crate::logger::log("warn", "home", &format!("daily songs task failed: {error}"));
            }
        }
    }
    let query = [("limit", "30".to_string())];
    get_json(state, "/api/v3/discovery/recommend/songs", &query).await
}

fn push_playlist_unique(
    list: &mut Vec<PlaylistDto>,
    ids: &mut std::collections::HashSet<String>,
    names: &mut std::collections::HashSet<String>,
    playlist: PlaylistDto,
) {
    let name = playlist.name.trim().to_string();
    if ids.contains(&playlist.id) || names.contains(&name) {
        return;
    }
    ids.insert(playlist.id.clone());
    names.insert(name);
    list.push(playlist);
}

fn retain_playlists_with_sets(
    list: &mut Vec<PlaylistDto>,
    ids: &mut std::collections::HashSet<String>,
    names: &mut std::collections::HashSet<String>,
    predicate: impl FnMut(&PlaylistDto) -> bool,
) {
    list.retain(predicate);
    ids.clear();
    names.clear();
    for playlist in list.iter() {
        ids.insert(playlist.id.clone());
        names.insert(playlist.name.trim().to_string());
    }
}

fn is_official_radar(playlist: &PlaylistDto) -> bool {
    let creator = playlist.creator.to_ascii_lowercase();
    creator.contains("云音乐") || creator.contains("网易") || creator.contains("netease")
}

/// The official private radar is a daily mix (tens of tracks). A same-named
/// user playlist with hundreds of tracks must never become the hero card.
fn is_plausible_radar(playlist: &PlaylistDto) -> bool {
    playlist.track_count <= 200
}

/// Only an official, plausibly sized playlist may use the fixed
/// "欧美私人雷达" slot, regardless of whether it came from search, random
/// playlists, or daily recommendations.
fn is_allowed_europe_radar(playlist: &PlaylistDto) -> bool {
    !playlist.name.contains("欧美私人雷达")
        || (is_official_radar(playlist) && is_plausible_radar(playlist))
}

fn promote_europe_radar_first(list: &mut Vec<PlaylistDto>) {
    if let Some(index) = list
        .iter()
        .position(|playlist| playlist.name.contains("欧美私人雷达"))
    {
        if index > 0 {
            let fixed = list.remove(index);
            list.insert(0, fixed);
        }
    }
}

fn clean_search_name(name: &str) -> String {
    name.replace("<em>", "")
        .replace("</em>", "")
        .replace("&amp;", "&")
}

async fn search_radar_playlists(state: &AppState) -> Result<Vec<PlaylistDto>, String> {
    let query = [
        ("s", "私人雷达".to_string()),
        ("type", "1000".to_string()),
        ("limit", "50".to_string()),
        ("offset", "0".to_string()),
    ];
    let value = get_json(state, "/api/cloudsearch/pc", &query).await?;
    let mut items = value
        .pointer("/result/playlists")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(normalize_playlist)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for item in &mut items {
        item.name = clean_search_name(&item.name);
    }
    Ok(items)
}

async fn random_playlists() -> Vec<PlaylistDto> {
    use rand::Rng;

    let offset = rand::thread_rng().gen_range(0..8usize) * 30;
    for (cat, offset) in [("欧美", offset), ("全部", 0)] {
        let cat_text = cat.to_string();
        let result = tokio::task::spawn_blocking(move || {
            crate::libnetease::playlist_list(&cat_text, 30, offset)
        })
        .await;
        let Ok(Ok(value)) = result else {
            continue;
        };
        let items = value
            .get("playlists")
            .or_else(|| value.pointer("/result/playlists"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(normalize_playlist)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !items.is_empty() {
            crate::logger::log(
                "info",
                "home",
                &format!(
                    "random playlists cat={cat} offset={offset} count={}",
                    items.len()
                ),
            );
            return items;
        }
    }
    crate::logger::log("warn", "home", "random playlist list failed or empty");
    Vec::new()
}

pub async fn home_feed(state: &AppState) -> Result<HomeFeed, String> {
    let new_songs_query = [("limit", "12".to_string())];
    let logged_in = state.account().is_some();

    // The shelf is intentionally not built from the old public
    // /api/personalized/playlist stream. It starts with the fixed
    // "欧美私人雷达" playlist and fills the rest with a random page from the
    // playlist square. The large hero card is a separate official "私人雷达"
    // entry, never an arbitrary user playlist with the same name.
    let recommended_task = async {
        let radar = match search_radar_playlists(state).await {
            Ok(list) => list,
            Err(error) => {
                crate::logger::log("warn", "home", &format!("radar search failed: {error}"));
                Vec::new()
            }
        };
        let mut list = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();

        let fixed = radar
            .iter()
            .find(|playlist| {
                playlist.name.contains("欧美私人雷达")
                    && is_official_radar(playlist)
                    && is_plausible_radar(playlist)
            })
            .cloned();
        if let Some(fixed) = fixed {
            push_playlist_unique(&mut list, &mut ids, &mut names, fixed);
        }
        for playlist in random_playlists().await {
            if !is_allowed_europe_radar(&playlist) {
                continue;
            }
            push_playlist_unique(&mut list, &mut ids, &mut names, playlist);
        }

        let mut daily_playlists = Vec::new();
        let mut feature = None;
        if logged_in {
            match tokio::task::spawn_blocking(crate::libnetease::recommend_resource).await {
                Ok(Ok(value)) => {
                    daily_playlists = playlists_from(value.get("recommend"))
                        .into_iter()
                        .chain(playlists_from(value.get("result")))
                        .collect();
                    feature = daily_playlists
                        .iter()
                        .find(|playlist| {
                            playlist.name.trim() == "私人雷达"
                                && is_official_radar(playlist)
                                && is_plausible_radar(playlist)
                        })
                        .or_else(|| {
                            daily_playlists.iter().find(|playlist| {
                                playlist.name.contains("私人雷达")
                                    && is_official_radar(playlist)
                                    && is_plausible_radar(playlist)
                                    && !playlist.name.contains("欧美私人雷达")
                            })
                        })
                        .cloned();
                }
                Ok(Err(error)) => {
                    crate::logger::log("warn", "home", &format!("daily resource failed: {error}"));
                }
                Err(error) => {
                    crate::logger::log(
                        "warn",
                        "home",
                        &format!("daily resource task failed: {error}"),
                    );
                }
            }
        }

        if feature.is_none() {
            feature = radar
                .iter()
                .find(|playlist| {
                    playlist.name.trim() == "私人雷达"
                        && is_official_radar(playlist)
                        && is_plausible_radar(playlist)
                })
                .or_else(|| {
                    radar.iter().find(|playlist| {
                        playlist.name.contains("私人雷达")
                            && is_official_radar(playlist)
                            && is_plausible_radar(playlist)
                            && !playlist.name.contains("欧美私人雷达")
                    })
                })
                .cloned();
        }

        // The daily recommendation card is a marketing snapshot: its title,
        // cover and track count can differ from the actual playlist. Resolve
        // the hero through the playlist detail endpoint so the home card and
        // the detail page show the same name, cover and song count.
        if let Some(feature_playlist) = feature.clone() {
            match fetch_playlist_meta(state, &feature_playlist.id).await {
                Ok(mut detail) => {
                    if detail.track_count == 0 {
                        // Some endpoints omit trackCount with n=0; fall back to
                        // the full detail once and discard the track list.
                        if let Ok(mut full) =
                            fetch_playlist_detail(state, &feature_playlist.id).await
                        {
                            full.tracks.clear();
                            detail = full;
                        }
                    }
                    feature = Some(detail);
                }
                Err(error) => {
                    crate::logger::log(
                        "warn",
                        "home",
                        &format!("feature playlist detail failed: {error}"),
                    );
                }
            }
        }

        if let Some(fixed) = daily_playlists
            .iter()
            .find(|playlist| {
                playlist.name.contains("欧美私人雷达")
                    && is_official_radar(playlist)
                    && is_plausible_radar(playlist)
            })
            .cloned()
        {
            // A search result with the same name but a user creator must not
            // occupy the fixed first slot. Rebuild the dedupe sets so the
            // removed playlist cannot block the official fixed entry by name.
            retain_playlists_with_sets(&mut list, &mut ids, &mut names, is_allowed_europe_radar);
            push_playlist_unique(&mut list, &mut ids, &mut names, fixed);
        }

        if list.len() < 10 {
            for playlist in daily_playlists {
                if !is_allowed_europe_radar(&playlist) {
                    continue;
                }
                push_playlist_unique(&mut list, &mut ids, &mut names, playlist);
            }
        }

        // Never allow a same-named user playlist to occupy the fixed
        // "欧美私人雷达" slot; keep the dedupe sets in sync with removals.
        retain_playlists_with_sets(&mut list, &mut ids, &mut names, is_allowed_europe_radar);
        promote_europe_radar_first(&mut list);

        // Never let a user-created playlist named "私人雷达" appear in the
        // shelf or the "more" list; the hero is shown separately.
        if let Some(feature) = &feature {
            let feature_name = feature.name.trim().to_string();
            retain_playlists_with_sets(&mut list, &mut ids, &mut names, |playlist| {
                playlist.id != feature.id && playlist.name.trim() != feature_name
            });
        }
        retain_playlists_with_sets(&mut list, &mut ids, &mut names, |playlist| {
            playlist.name.trim() != "私人雷达"
        });

        list.truncate(30);
        promote_europe_radar_first(&mut list);

        if list.is_empty() && feature.is_none() {
            return Err("推荐歌单：没有获取到歌单".to_string());
        }
        Ok((list, feature))
    };

    let (recommended_result, new_songs_result) = tokio::join!(
        recommended_task,
        get_json(state, "/api/personalized/newsong", &new_songs_query),
    );
    if recommended_result.is_err() && new_songs_result.is_err() {
        return Err(recommended_result
            .err()
            .or_else(|| new_songs_result.err())
            .unwrap_or_else(|| "首页加载失败".to_string()));
    }

    let mut errors = Vec::new();
    let (recommended, feature) = match recommended_result {
        Ok((list, feature)) => {
            crate::logger::log(
                "info",
                "home",
                &format!(
                    "recommended count={} first={} feature={}",
                    list.len(),
                    list.first()
                        .map(|playlist| format!("{}:{}", playlist.id, playlist.name))
                        .unwrap_or_else(|| "-".to_string()),
                    feature
                        .as_ref()
                        .map(|playlist| format!("{}:{}", playlist.id, playlist.name))
                        .unwrap_or_else(|| "-".to_string())
                ),
            );
            (list, feature)
        }
        Err(error) => {
            errors.push(error);
            (Vec::new(), None)
        }
    };
    let new_songs = match new_songs_result {
        Ok(value) => value
            .get("result")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.get("song").unwrap_or(item))
                    .filter_map(normalize_song)
                    .collect()
            })
            .unwrap_or_default(),
        Err(error) => {
            errors.push(format!("新歌：{error}"));
            Vec::new()
        }
    };

    let mut daily = Vec::new();
    let mut recent = Vec::new();

    if state.account().is_some() {
        let (daily_result, recent_result) =
            tokio::join!(daily_recommend_songs(state), recent_played(state),);

        match daily_result {
            Ok(value) => {
                daily = parse_daily(&value);
                crate::logger::log(
                    "info",
                    "home",
                    &format!(
                        "daily count={} first={}",
                        daily.len(),
                        daily
                            .first()
                            .map(|track| format!("{}:{}", track.id, track.name))
                            .unwrap_or_else(|| "-".to_string())
                    ),
                );
            }
            Err(error) => errors.push(format!("每日推荐：{error}")),
        }
        match recent_result {
            Ok(list) => recent = list,
            Err(error) => errors.push(format!("最近播放：{error}")),
        }
    }

    Ok(HomeFeed {
        recommended,
        feature,
        new_songs,
        daily,
        recent,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("；"))
        },
    })
}

async fn fetch_playlist_meta(state: &AppState, id: &str) -> Result<PlaylistDto, String> {
    // n=0 returns playlist metadata + track IDs without downloading every
    // track, which is all the hero card needs.
    let value = get_json(
        state,
        "/api/v6/playlist/detail",
        &[
            ("id", id.to_string()),
            ("n", "0".to_string()),
            ("s", "8".to_string()),
        ],
    )
    .await?;
    value
        .get("playlist")
        .and_then(normalize_playlist)
        .ok_or_else(|| "歌单不存在、已下架或不可访问".to_string())
}

async fn fetch_playlist_detail(state: &AppState, id: &str) -> Result<PlaylistDto, String> {
    let value = get_json(
        state,
        "/api/v6/playlist/detail",
        &[
            ("id", id.to_string()),
            ("n", "100000".to_string()),
            ("s", "8".to_string()),
        ],
    )
    .await?;
    value
        .get("playlist")
        .and_then(normalize_playlist)
        .ok_or_else(|| "歌单不存在、已下架或不可访问".to_string())
}

/// Extract liked-track ids from a lightweight `playlist/detail?n=0` response.
/// The endpoint returns `trackIds` (objects or numbers) instead of full tracks.
pub fn parse_liked_ids(value: &Value) -> Vec<String> {
    let playlist = value.get("playlist").unwrap_or(value);
    let mut ids = Vec::new();
    if let Some(items) = playlist.get("trackIds").and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item
                .get("id")
                .and_then(value_string)
                .or_else(|| value_string(item))
            {
                if !id.is_empty() {
                    ids.push(id);
                }
            }
        }
    }
    if ids.is_empty() {
        if let Some(items) = playlist.get("tracks").and_then(Value::as_array) {
            ids = items
                .iter()
                .filter_map(|item| item.get("id").and_then(value_string))
                .collect();
        }
    }
    ids
}

async fn fetch_liked_ids(state: &AppState, id: &str) -> Result<Vec<String>, String> {
    let value = get_json(
        state,
        "/api/v6/playlist/detail",
        &[
            ("id", id.to_string()),
            ("n", "0".to_string()),
            ("s", "8".to_string()),
        ],
    )
    .await?;
    let ids = parse_liked_ids(&value);
    if ids.is_empty() {
        // An empty liked list is valid; only treat a malformed response as an
        // error. A non-empty response with trackIds handled above.
        if value
            .get("playlist")
            .and_then(|playlist| playlist.get("trackIds"))
            .is_none()
        {
            return Err("我喜欢的音乐列表格式异常".to_string());
        }
    }
    Ok(ids)
}

pub async fn playlist_detail(state: &AppState, id: String) -> Result<PlaylistDto, String> {
    fetch_playlist_detail(&state, &id).await
}

pub async fn artist_page(state: &AppState, id: String) -> Result<ArtistPageData, String> {
    let id = id.trim().to_string();
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return Err("歌手 ID 无效".to_string());
    }
    let detail = get_json(state, &format!("/api/v1/artist/{id}"), &[]).await?;
    let artist_value = detail
        .get("artist")
        .ok_or_else(|| "网易云没有返回歌手信息".to_string())?;
    let artist = normalize_artist(artist_value).ok_or_else(|| "歌手信息格式异常".to_string())?;
    let songs = normalize_tracks(detail.get("hotSongs"));

    let albums_query = [("limit", "1000".to_string()), ("offset", "0".to_string())];
    let albums_result = get_json(state, &format!("/api/artist/albums/{id}"), &albums_query).await;
    let (albums, album_error) = match albums_result {
        Ok(value) => {
            let albums = value
                .get("hotAlbums")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|album| normalize_album(album, &id, &artist.name))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (albums, None)
        }
        Err(error) => {
            crate::logger::log("warn", "artist", &format!("id={id} albums failed: {error}"));
            (Vec::new(), Some(error))
        }
    };

    crate::logger::log(
        "info",
        "artist",
        &format!(
            "id={id} name={} songs={} albums={} album_error={}",
            artist.name,
            songs.len(),
            albums.len(),
            album_error.is_some()
        ),
    );
    Ok(ArtistPageData {
        artist,
        songs,
        albums,
        album_error,
    })
}

pub async fn album_page(id: String) -> Result<AlbumPageData, String> {
    let id = id.trim().to_string();
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return Err("专辑 ID 无效".to_string());
    }
    let detail_id = id.clone();
    let value = tokio::task::spawn_blocking(move || crate::libnetease::album_detail(&detail_id))
        .await
        .map_err(|e| format!("专辑详情线程失败: {e}"))??;
    let album_value = value
        .get("album")
        .ok_or_else(|| "网易云没有返回专辑信息".to_string())?;
    let artists = album_value
        .get("artists")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|artist| {
                    let id = artist.get("id").and_then(value_string)?;
                    let name = artist
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("未知歌手")
                        .to_string();
                    Some(ArtistRef { id, name })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let artist_id = artists
        .first()
        .map(|artist| artist.id.clone())
        .unwrap_or_default();
    let artist_name = artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(" / ");
    let album = normalize_album(album_value, &artist_id, &artist_name)
        .ok_or_else(|| "专辑信息格式异常".to_string())?;
    let songs = normalize_tracks(value.get("songs"));
    let description = album_value
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    crate::logger::log(
        "info",
        "album",
        &format!("id={id} name={} songs={}", album.name, songs.len()),
    );
    Ok(AlbumPageData {
        album,
        description,
        artists,
        songs,
    })
}

const USER_PLAYLIST_PAGE_SIZE: usize = 100;
const USER_PLAYLIST_MAX_PAGES: usize = 100;

fn playlist_page_more(value: &Value) -> Option<bool> {
    let flag = value
        .get("more")
        .or_else(|| value.pointer("/result/more"))?;
    match flag {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number
            .as_i64()
            .map(|value| value != 0)
            .or_else(|| number.as_u64().map(|value| value != 0))
            .or_else(|| number.as_f64().map(|value| value != 0.0)),
        _ => None,
    }
}

fn should_fetch_next_playlist_page(more: Option<bool>, page_len: usize, page_size: usize) -> bool {
    if page_len == 0 || page_size == 0 {
        return false;
    }
    match more {
        Some(more) => more,
        None => page_len >= page_size,
    }
}

struct UserPlaylistPager {
    offset: usize,
    pages_fetched: usize,
    done: bool,
    playlists: Vec<PlaylistDto>,
    seen_ids: std::collections::HashSet<String>,
}

impl UserPlaylistPager {
    fn new() -> Self {
        Self {
            offset: 0,
            pages_fetched: 0,
            done: false,
            playlists: Vec::new(),
            seen_ids: std::collections::HashSet::new(),
        }
    }

    fn next_offset(&self) -> Option<usize> {
        (!self.done).then_some(self.offset)
    }

    fn accept_page(&mut self, result: Result<Value, String>) -> Result<(), String> {
        let value = result?;
        let page_len = value
            .get("playlist")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let more = playlist_page_more(&value);
        self.pages_fetched = self.pages_fetched.saturating_add(1);
        let mut added = 0usize;
        for playlist in playlists_from(value.get("playlist")) {
            if self.seen_ids.insert(playlist.id.clone()) {
                self.playlists.push(playlist);
                added += 1;
            }
        }
        if page_len == 0 || added == 0 {
            self.done = true;
            return Ok(());
        }
        self.offset = self.offset.saturating_add(page_len);
        if self.pages_fetched >= USER_PLAYLIST_MAX_PAGES
            || !should_fetch_next_playlist_page(more, page_len, USER_PLAYLIST_PAGE_SIZE)
        {
            self.done = true;
        }
        Ok(())
    }

    fn into_playlists(self) -> Vec<PlaylistDto> {
        self.playlists
    }
}

async fn fetch_user_playlists_page(
    state: &AppState,
    uid: &str,
    offset: usize,
) -> Result<Value, String> {
    let query = [
        ("uid", uid.to_string()),
        ("limit", USER_PLAYLIST_PAGE_SIZE.to_string()),
        ("offset", offset.to_string()),
    ];
    get_json(state, "/api/user/playlist", &query).await
}

async fn fetch_all_user_playlists(state: &AppState, uid: &str) -> Result<Vec<PlaylistDto>, String> {
    let mut pager = UserPlaylistPager::new();
    while let Some(offset) = pager.next_offset() {
        let page = fetch_user_playlists_page(state, uid, offset).await;
        pager.accept_page(page)?;
    }
    Ok(pager.into_playlists())
}

pub async fn library_data(state: &AppState) -> Result<LibraryData, String> {
    let account = state
        .account()
        .ok_or_else(|| "请先登录网易云".to_string())?;
    let uid = account.user_id;

    let (playlists_result, recent_result) =
        tokio::join!(fetch_all_user_playlists(state, &uid), recent_played(state),);

    let mut errors = Vec::new();
    let playlists_ok = playlists_result.is_ok();
    let playlists = match playlists_result {
        Ok(list) => list,
        Err(error) => {
            errors.push(format!("歌单：{error}"));
            Vec::new()
        }
    };
    let recent_ok = recent_result.is_ok();
    let recent = match recent_result {
        Ok(list) => list,
        Err(error) => {
            errors.push(format!("最近播放：{error}"));
            Vec::new()
        }
    };

    let liked_summary = playlists
        .iter()
        .find(|playlist| playlist.special_type == 5)
        .or_else(|| {
            playlists
                .iter()
                .find(|playlist| playlist.name.contains("喜欢的音乐"))
        })
        .cloned();

    let mut liked_ok = false;
    let mut liked_ids = Vec::new();
    let liked = match liked_summary {
        Some(summary) => {
            let mut header = summary.clone();
            header.tracks.clear();
            match fetch_liked_ids(&state, &summary.id).await {
                Ok(ids) => {
                    liked_ids = ids;
                    liked_ok = true;
                }
                Err(error) => errors.push(format!("我喜欢的音乐：{error}")),
            }
            Some(header)
        }
        None => None,
    };

    Ok(LibraryData {
        playlists,
        recent,
        liked,
        liked_ids,
        playlists_ok,
        recent_ok,
        liked_ok,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("；"))
        },
    })
}

pub async fn create_playlist(name: String) -> Result<String, String> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("歌单名称不能为空".to_string());
    }
    if name.chars().count() > 40 {
        return Err("歌单名称过长".to_string());
    }
    tokio::task::spawn_blocking(move || crate::libnetease::playlist_create(&name))
        .await
        .map_err(|error| format!("新建歌单线程失败: {error}"))?
}

pub async fn subscribe_playlist(id: String, subscribe: bool) -> Result<(), String> {
    let id = id.trim().to_string();
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return Err("歌单 ID 无效".to_string());
    }
    tokio::task::spawn_blocking(move || crate::libnetease::playlist_subscribe(&id, subscribe))
        .await
        .map_err(|error| format!("收藏歌单线程失败: {error}"))?
}

pub async fn search_music(state: &AppState, keyword: String) -> Result<SearchData, String> {
    let keyword = keyword.trim().to_string();
    if keyword.is_empty() {
        return Ok(SearchData::empty());
    }

    let song_query = [
        ("s", keyword.clone()),
        ("type", "1".to_string()),
        ("limit", "30".to_string()),
        ("offset", "0".to_string()),
    ];
    let playlist_query = [
        ("s", keyword.clone()),
        ("type", "1000".to_string()),
        ("limit", "12".to_string()),
        ("offset", "0".to_string()),
    ];
    let artist_query = [
        ("s", keyword.clone()),
        ("type", "100".to_string()),
        ("limit", "18".to_string()),
        ("offset", "0".to_string()),
    ];
    let album_query = [
        ("s", keyword),
        ("type", "10".to_string()),
        ("limit", "24".to_string()),
        ("offset", "0".to_string()),
    ];
    let (songs_result, playlists_result, artists_result, albums_result) = tokio::join!(
        get_json(state, "/api/cloudsearch/pc", &song_query),
        get_json(state, "/api/cloudsearch/pc", &playlist_query),
        get_json(state, "/api/cloudsearch/pc", &artist_query),
        get_json(state, "/api/cloudsearch/pc", &album_query),
    );

    let mut errors = Vec::new();
    if let Err(error) = &songs_result {
        errors.push(format!("歌曲：{error}"));
    }
    if let Err(error) = &playlists_result {
        errors.push(format!("歌单：{error}"));
    }
    if let Err(error) = &artists_result {
        errors.push(format!("歌手：{error}"));
    }
    if let Err(error) = &albums_result {
        errors.push(format!("专辑：{error}"));
    }
    if songs_result.is_err()
        && playlists_result.is_err()
        && artists_result.is_err()
        && albums_result.is_err()
    {
        return Err(songs_result
            .err()
            .or_else(|| playlists_result.err())
            .or_else(|| artists_result.err())
            .or_else(|| albums_result.err())
            .unwrap_or_else(|| "搜索失败，请稍后再试".to_string()));
    }

    let songs = songs_result
        .ok()
        .and_then(|value| {
            value
                .pointer("/result/songs")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(normalize_song).collect())
        })
        .unwrap_or_default();
    let playlists = playlists_result
        .ok()
        .and_then(|value| {
            value
                .pointer("/result/playlists")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(normalize_playlist).collect())
        })
        .unwrap_or_default();

    let artists = artists_result
        .ok()
        .and_then(|value| {
            value
                .pointer("/result/artists")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(normalize_artist).collect())
        })
        .unwrap_or_default();
    let albums = albums_result
        .ok()
        .and_then(|value| {
            value
                .pointer("/result/albums")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|album| normalize_album(album, "", ""))
                        .collect()
                })
        })
        .unwrap_or_default();

    Ok(SearchData {
        songs,
        playlists,
        artists,
        albums,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("；"))
        },
        ..SearchData::empty()
    })
}

pub async fn search_kind(
    state: &AppState,
    kind: String,
    keyword: String,
) -> Result<SearchData, String> {
    let keyword = keyword.trim().to_string();
    if keyword.is_empty() {
        return Ok(SearchData::empty());
    }
    let (type_id, limit) = match kind.as_str() {
        "playlist" => ("1000", "24"),
        "artist" => ("100", "18"),
        "album" => ("10", "24"),
        "lyric" => ("1006", "18"),
        _ => ("1", "30"),
    };
    let query = [
        ("s", keyword.clone()),
        ("type", type_id.to_string()),
        ("limit", limit.to_string()),
        ("offset", "0".to_string()),
    ];
    let value = get_json(state, "/api/cloudsearch/pc", &query).await?;
    let result = value.get("result");
    let mut data = SearchData::empty();

    match kind.as_str() {
        "playlist" => {
            data.playlists = result
                .and_then(|value| value.get("playlists"))
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(normalize_playlist).collect())
                .unwrap_or_default();
        }
        "artist" => {
            data.artists = result
                .and_then(|value| value.get("artists"))
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(normalize_artist).collect())
                .unwrap_or_default();
        }
        "album" => {
            data.albums = result
                .and_then(|value| value.get("albums"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|album| normalize_album(album, "", ""))
                        .collect()
                })
                .unwrap_or_default();
        }
        "lyric" => {
            let needle = keyword.to_lowercase();
            data.lyrics = result
                .and_then(|value| value.get("songs"))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|song| {
                            let track = normalize_song(song)?;
                            let all = song
                                .get("lyrics")
                                .and_then(Value::as_array)
                                .map(|lines| {
                                    lines
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(|line| {
                                            line.replace("<b>", "")
                                                .replace("</b>", "")
                                                .replace("<em>", "")
                                                .replace("</em>", "")
                                        })
                                        .filter(|line| !line.trim().is_empty())
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            let matched = all
                                .iter()
                                .filter(|line| line.to_lowercase().contains(&needle))
                                .take(3)
                                .cloned()
                                .collect::<Vec<_>>();
                            let lines = if matched.is_empty() {
                                all.into_iter().take(4).collect()
                            } else {
                                matched
                            };
                            Some(LyricSearchDto { track, lines })
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        _ => {
            data.songs = result
                .and_then(|value| value.get("songs"))
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(normalize_song).collect())
                .unwrap_or_default();
        }
    }

    crate::logger::log(
        "debug",
        "search",
        &format!(
            "kind={kind} keyword_len={} songs={} playlists={} artists={} albums={} lyrics={}",
            keyword.len(),
            data.songs.len(),
            data.playlists.len(),
            data.artists.len(),
            data.albums.len(),
            data.lyrics.len()
        ),
    );
    Ok(data)
}

fn parse_lrc_offset_tag(tag: &str) -> Option<f64> {
    tag.strip_prefix("offset:")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn lrc_offset_ms(text: &str) -> Option<f64> {
    let mut offset = None;
    for raw in text.lines() {
        let mut rest = raw.trim();
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[1..end];
            if let Some(value) = parse_lrc_offset_tag(tag) {
                offset = Some(value);
            }
            rest = &rest[end + 1..];
        }
    }
    offset
}

fn parse_lrc_with_offset(text: &str, default_offset_ms: f64) -> Vec<(f64, String)> {
    let mut lines = Vec::new();
    let mut offset_ms = default_offset_ms;
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut times = Vec::new();
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[1..end];
            if let Some(value) = parse_lrc_offset_tag(tag) {
                offset_ms = value;
            } else if let Some(time) = parse_lrc_time(tag) {
                times.push(time);
            }
            rest = &rest[end + 1..];
        }
        let content = rest.trim();
        if content.is_empty() {
            continue;
        }
        for time in times {
            lines.push((time, content.to_string()));
        }
    }
    lines.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let offset = offset_ms / 1000.0;
    if offset != 0.0 {
        for line in &mut lines {
            // LRC convention: a positive offset moves lyrics earlier.
            line.0 = (line.0 - offset).max(0.0);
        }
    }
    lines
}

fn parse_lrc(text: &str) -> Vec<(f64, String)> {
    parse_lrc_with_offset(text, 0.0)
}

fn parse_lrc_time(tag: &str) -> Option<f64> {
    let (minutes, seconds) = tag.split_once(':')?;
    let minutes: f64 = minutes.trim().parse().ok()?;
    let seconds: f64 = seconds.trim().parse().ok()?;
    let time = minutes * 60.0 + seconds;
    // f64 parsing accepts "NaN"/"inf"; those would later panic when converted
    // to a Duration for seeking.
    time.is_finite().then_some(time)
}

/// Chinese/role keywords that are only trusted when the line has a colon,
/// e.g. `作词 : 周杰伦`. Deliberately a conservative subset: a false positive
/// here would delete a real lyric line.
const HARD_CREDIT_KEYWORDS: &[&str] = &[
    "作词",
    "作曲",
    "编曲",
    "制作人",
    "制作",
    "监制",
    "出品",
    "发行",
    "混音",
    "母带",
    "录音",
    "和声",
    "吉他",
    "贝斯",
    "鼓",
    "键盘",
    "弦乐",
    "编程",
    "统筹",
    "企划",
    "封面",
    "文案",
    "版权",
    "词",
    "曲",
    "OP",
    "SP",
];

/// English credit/copyright markers are weak: they are only removed inside a
/// head/tail block that already has a hard keyword anchor.
const WEAK_CREDIT_MARKERS: &[&str] = &[
    "written by",
    "lyrics by",
    "composed by",
    "produced by",
    "arranged by",
    "mixed by",
    "mastered by",
    "recorded by",
    "recording engineer",
    "mixing engineer",
    "mastering engineer",
    "executive producer",
    "producer",
    "guitar",
    "bass",
    "drums",
    "keyboards",
    "strings",
    "vocals",
    "backing vocals",
    "copyright",
    "isrc",
    "phonographic",
    "studio",
    "op:",
    "sp:",
];

fn trim_info_text(text: &str) -> &str {
    text.trim().trim_matches(|character: char| {
        matches!(
            character,
            '《' | '》'
                | '"'
                | '\''
                | '“'
                | '”'
                | '‘'
                | '’'
                | '('
                | ')'
                | '（'
                | '）'
                | '['
                | ']'
                | '【'
                | '】'
        )
    })
}

fn normalized_info_text(text: &str) -> String {
    let mut out = String::new();
    let mut last_space = false;
    for character in trim_info_text(text).chars().flat_map(char::to_lowercase) {
        if character.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(character);
            last_space = false;
        }
    }
    out.trim().to_string()
}

fn is_hard_credit(text: &str) -> bool {
    let text = text.trim_start();
    let lower = text.to_ascii_lowercase();
    for keyword in HARD_CREDIT_KEYWORDS.iter().copied() {
        let rest = if keyword.is_ascii() {
            let lower_keyword = keyword.to_ascii_lowercase();
            lower.strip_prefix(lower_keyword.as_str())
        } else {
            text.strip_prefix(keyword)
        };
        if let Some(rest) = rest {
            let rest = rest.trim_start();
            if rest.starts_with(':') || rest.starts_with('：') {
                return true;
            }
        }
    }
    false
}

fn is_weak_credit(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    if lower.contains('℗') || lower.contains('©') {
        return true;
    }
    if text.contains("未经许可") || text.contains("不得翻唱") {
        return true;
    }
    WEAK_CREDIT_MARKERS
        .iter()
        .any(|marker| lower.starts_with(*marker))
}

fn split_title_artist(text: &str) -> Option<(&str, &str)> {
    for separator in [" - ", " – ", " — ", "－", "–", "—"] {
        if let Some((left, right)) = text.split_once(separator) {
            let left = trim_info_text(left);
            let right = trim_info_text(right);
            if !left.is_empty() && !right.is_empty() {
                return Some((left, right));
            }
        }
    }
    None
}

fn artist_parts(text: &str) -> Vec<String> {
    text.split(['/', '&', ',', '、', ';', '；'])
        .map(normalized_info_text)
        .filter(|part| !part.is_empty())
        .collect()
}

/// A title line is only removed when it is exactly `title - artist` (both
/// sides must match); merely containing the song name is not enough.
fn is_title_line(text: &str, title: &str, artist: &str) -> bool {
    if title.trim().is_empty() || artist.trim().is_empty() {
        return false;
    }
    let Some((left, right)) = split_title_artist(text) else {
        return false;
    };
    let title = normalized_info_text(title);
    let left = normalized_info_text(left);
    if left != title {
        return false;
    }
    let expected = artist_parts(artist);
    let actual = artist_parts(right);
    expected
        .iter()
        .any(|artist| actual.iter().any(|candidate| candidate == artist))
}

fn is_info_line(text: &str, title: &str, artist: &str) -> bool {
    is_hard_credit(text) || is_weak_credit(text) || is_title_line(text, title, artist)
}

/// Remove credit/copyright blocks from the head and tail only. A block is a
/// contiguous run of info-looking lines; it is removed only when it contains
/// at least one hard keyword anchor. Body lines are never touched.
fn filter_info_lines(lines: &mut Vec<(f64, String)>, title: &str, artist: &str) {
    let mut head_end = 0usize;
    let mut head_has_hard = false;
    while head_end < lines.len() {
        let text = &lines[head_end].1;
        if !is_info_line(text, title, artist) {
            break;
        }
        head_has_hard |= is_hard_credit(text);
        head_end += 1;
    }
    if head_has_hard {
        lines.drain(..head_end);
    }

    let mut tail_start = lines.len();
    let mut tail_has_hard = false;
    while tail_start > 0 {
        let text = &lines[tail_start - 1].1;
        if !is_info_line(text, title, artist) {
            break;
        }
        tail_has_hard |= is_hard_credit(text);
        tail_start -= 1;
    }
    if tail_has_hard {
        lines.truncate(tail_start);
    }
}

pub async fn lyric(
    state: &AppState,
    id: String,
    title: String,
    artist: String,
) -> Result<LyricData, String> {
    let value = get_json(
        &state,
        "/api/song/lyric",
        &[
            ("id", id),
            ("lv", "-1".to_string()),
            ("kv", "-1".to_string()),
            ("tv", "-1".to_string()),
        ],
    )
    .await?;

    let original = value
        .pointer("/lrc/lyric")
        .and_then(Value::as_str)
        .unwrap_or("");
    let translated = value
        .pointer("/tlyric/lyric")
        .and_then(Value::as_str)
        .unwrap_or("");

    Ok(LyricData {
        lines: build_lyric_lines(original, translated, &title, &artist),
    })
}

/// Parse an LRC translation with the original's offset when the translation
/// has no offset tag of its own. A translation that declares its own offset
/// overrides the inherited value (same last-tag-wins semantics as parse_lrc).
fn build_lyric_lines(
    original: &str,
    translated: &str,
    title: &str,
    artist: &str,
) -> Vec<LyricLine> {
    let original_offset_ms = lrc_offset_ms(original).unwrap_or(0.0);
    let mut translated_lines = parse_lrc_with_offset(translated, original_offset_ms);
    filter_info_lines(&mut translated_lines, title, artist);
    let mut parsed = parse_lrc(original);
    filter_info_lines(&mut parsed, title, artist);
    merge_translations(&parsed, &translated_lines)
}

/// Match original and translated lines one-to-one by nearest timestamp within
/// tolerance. A translation is consumed by at most one original line, and
/// unmatched original lines keep `translation: None` (extra translations are
/// dropped). On an exact distance tie the later translation wins, matching
/// the previous map-based last-write-wins behavior for duplicate timestamps.
fn merge_translations(original: &[(f64, String)], translated: &[(f64, String)]) -> Vec<LyricLine> {
    const TRANSLATION_TOLERANCE_SECONDS: f64 = 0.2;
    let mut lines = Vec::with_capacity(original.len());
    let mut next_translation = 0usize;
    for (time, text) in original {
        while next_translation < translated.len()
            && translated[next_translation].0 < *time - TRANSLATION_TOLERANCE_SECONDS
        {
            next_translation += 1;
        }
        let mut best: Option<(usize, f64)> = None;
        let mut index = next_translation;
        while index < translated.len() {
            let candidate_time = translated[index].0;
            if candidate_time > *time + TRANSLATION_TOLERANCE_SECONDS {
                break;
            }
            let distance = (candidate_time - *time).abs();
            let closer = match best {
                Some((_, best_distance)) => distance <= best_distance,
                None => true,
            };
            if closer {
                best = Some((index, distance));
            }
            index += 1;
        }
        let translation = if let Some((match_index, _)) = best {
            next_translation = match_index + 1;
            Some(translated[match_index].1.clone())
        } else {
            None
        };
        lines.push(LyricLine {
            time: *time,
            text: text.clone(),
            translation,
        });
    }
    lines
}

pub async fn like_song(state: &AppState, id: String, like: bool) -> Result<LikeResult, String> {
    if state.account().is_none() {
        return Err("请先登录网易云".to_string());
    }
    let id_for_log = id.clone();
    tokio::task::spawn_blocking(move || crate::libnetease::song_like(&id, like))
        .await
        .map_err(|e| format!("喜欢操作线程失败: {e}"))??;
    crate::logger::log("info", "like", &format!("id={id_for_log} like={like}"));
    Ok(LikeResult { liked: like })
}

pub async fn report_play_start(
    state: &AppState,
    id: String,
    source_id: String,
) -> Result<(), String> {
    if state.account().is_none() {
        return Err("请先登录网易云".to_string());
    }
    tokio::task::spawn_blocking(move || crate::libnetease::report_play_start(&id, &source_id))
        .await
        .map_err(|error| format!("播放上报线程失败: {error}"))?
}

/// Report using cookies captured when playback started, so retries cannot
/// switch to a different account's live jar.
pub async fn report_play_start_with_cookies(
    state: &AppState,
    cookies: &str,
    id: String,
    source_id: String,
) -> Result<(), String> {
    if state.account().is_none() {
        return Err("请先登录网易云".to_string());
    }
    let cookies = cookies.to_string();
    tokio::task::spawn_blocking(move || {
        crate::libnetease::report_play_start_with_cookies(&id, &source_id, &cookies)
    })
    .await
    .map_err(|error| format!("播放上报线程失败: {error}"))?
}

#[derive(Clone, Debug)]
pub struct ResolvedSong {
    pub url: String,
    /// Quality level the server actually granted, not the requested tier.
    pub actual_level: String,
    pub br: u64,
    pub trial: bool,
}

/// Resolve a playable CDN URL through libnetease's weapi/eapi implementation.
/// The original Cirro library adds the `os=ios`/`appver` cookie pair that the
/// player URL endpoint requires; a plain web request gets `url: null`.
pub async fn resolve_song_url(
    state: &AppState,
    id: &str,
    requested_level: Option<&str>,
) -> Result<ResolvedSong, String> {
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit()) {
        return Err("无效的歌曲 ID".to_string());
    }
    let requested_level = requested_level.filter(|level| {
        matches!(
            *level,
            "auto" | "standard" | "higher" | "exhigh" | "lossless" | "hires"
        )
    });
    let cache_key = format!("{}:{id}", requested_level.unwrap_or("auto"));

    if let Ok(cache) = state.url_cache.lock() {
        if let Some(entry) = cache.get(&cache_key) {
            if entry.at.elapsed() < Duration::from_secs(240) {
                return Ok(ResolvedSong {
                    url: entry.url.clone(),
                    actual_level: entry.actual_level.clone(),
                    br: entry.br,
                    trial: entry.trial,
                });
            }
        }
    }

    let id_owned = id.to_string();
    let requested = requested_level.map(str::to_string);
    let resolved = tokio::task::spawn_blocking(move || {
        let mut levels = Vec::new();
        if let Some(level) = requested {
            levels.push(level);
        }
        for fallback in ["exhigh", "standard"] {
            if !levels.iter().any(|level| level == fallback) {
                levels.push(fallback.to_string());
            }
        }
        let mut last_error = String::new();
        for level in levels.iter().map(String::as_str) {
            match crate::libnetease::song_url(&id_owned, level) {
                Ok(song) => return Ok(song),
                Err(error) => {
                    crate::logger::log(
                        "debug",
                        "song",
                        &format!("id={id_owned} level={level} failed: {error}"),
                    );
                    last_error = error;
                }
            }
        }
        Err(if last_error.is_empty() {
            "该歌曲暂不可播放".to_string()
        } else {
            last_error
        })
    })
    .await
    .map_err(|e| format!("音源解析线程失败: {e}"))??;

    let url = resolved
        .url
        .strip_prefix("http://")
        .map(|rest| format!("https://{rest}"))
        .unwrap_or_else(|| resolved.url.clone());
    let parsed = reqwest::Url::parse(&url).map_err(|_| "音源地址格式异常".to_string())?;
    if parsed.scheme() != "https" {
        return Err("音源地址必须使用 HTTPS".to_string());
    }
    if !parsed
        .host_str()
        .is_some_and(crate::state::is_allowed_audio_host)
    {
        return Err("音源地址不在允许的网易云域名内".to_string());
    }

    crate::logger::log(
        "debug",
        "song",
        &format!(
            "id={} url_host={} level={} br={} trial={}",
            id,
            reqwest::Url::parse(&url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
                .unwrap_or_else(|| "?".to_string()),
            resolved.actual_level,
            resolved.br,
            resolved.trial
        ),
    );
    if let Ok(mut cache) = state.url_cache.lock() {
        cache.insert(
            cache_key,
            crate::state::CachedSongUrl {
                url: url.clone(),
                actual_level: resolved.actual_level.clone(),
                br: resolved.br,
                trial: resolved.trial,
                at: Instant::now(),
            },
        );
    }
    Ok(ResolvedSong {
        url,
        actual_level: resolved.actual_level,
        br: resolved.br,
        trial: resolved.trial,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        build_lyric_lines, filter_info_lines, is_allowed_europe_radar, merge_translations,
        normalize_song, parse_liked_ids, parse_lrc, playlist_page_more, promote_europe_radar_first,
        push_playlist_unique, retain_playlists_with_sets, should_fetch_next_playlist_page,
        PlaylistDto, UserPlaylistPager, USER_PLAYLIST_MAX_PAGES, USER_PLAYLIST_PAGE_SIZE,
    };
    use serde_json::json;
    use std::collections::HashSet;

    fn mk_lines(items: &[(f64, &str)]) -> Vec<(f64, String)> {
        items
            .iter()
            .map(|(time, text)| (*time, (*text).to_string()))
            .collect()
    }

    fn playlist(id: &str, name: &str, creator: &str, track_count: u64) -> PlaylistDto {
        PlaylistDto {
            id: id.to_string(),
            name: name.to_string(),
            cover_url: String::new(),
            track_count,
            play_count: 0,
            description: String::new(),
            creator: creator.to_string(),
            special_type: 0,
            update_time: 0,
            subscribed: false,
            tracks: Vec::new(),
        }
    }

    fn playlist_page(ids: &[String], more: Option<serde_json::Value>) -> serde_json::Value {
        let items: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({
                    "id": id,
                    "name": id,
                })
            })
            .collect();
        match more {
            Some(more) => json!({ "playlist": items, "more": more }),
            None => json!({ "playlist": items }),
        }
    }

    #[test]
    fn lyric_search_song_maps_the_album_cover_url() {
        let value = json!({
            "id": 123,
            "name": "晴天",
            "ar": [{"id": 1, "name": "周杰伦"}],
            "al": {
                "id": 2,
                "name": "叶惠美",
                "picUrl": "http://p1.music.126.net/cover.jpg"
            },
            "dt": 269000,
            "fee": 0
        });
        let track = normalize_song(&value).expect("song");
        assert_eq!(
            track.cover_url,
            "https://p1.music.126.net/cover.jpg?param=500y500"
        );
    }

    #[test]
    fn lrc_handles_multiple_timestamps() {
        let lines = parse_lrc("[00:01.00][00:02.50]hello\n[00:03.00]world");
        assert_eq!(lines.len(), 3);
        assert!((lines[0].0 - 1.0).abs() < 0.001);
        assert!((lines[1].0 - 2.5).abs() < 0.001);
        assert_eq!(lines[2].1, "world");
    }

    #[test]
    fn lrc_positive_offset_moves_lyrics_earlier() {
        let lines = parse_lrc("[offset:500]\n[00:01.00]hello");
        assert_eq!(lines.len(), 1);
        assert!((lines[0].0 - 0.5).abs() < 0.001);
    }

    #[test]
    fn lrc_negative_offset_moves_lyrics_later() {
        let lines = parse_lrc("[offset:-500]\n[00:01.00]hello");
        assert_eq!(lines.len(), 1);
        assert!((lines[0].0 - 1.5).abs() < 0.001);
    }

    #[test]
    fn lrc_offset_never_moves_before_zero() {
        let lines = parse_lrc("[offset:5000]\n[00:01.00]hello");
        assert_eq!(lines.len(), 1);
        assert!((lines[0].0 - 0.0).abs() < 0.001);
    }

    #[test]
    fn lrc_ignores_non_finite_timestamps() {
        let lines = parse_lrc("[NaN:0]bad\n[inf:0]bad\n[00:01.00]good");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].1, "good");
    }

    #[test]
    fn lrc_filters_head_credits_but_keeps_interior_production_line() {
        let mut lines = mk_lines(&[
            (0.0, "作词 : 周杰伦"),
            (1.0, "作曲 : 周杰伦"),
            (2.0, "编曲 : 钟兴民"),
            (3.0, "制作人：周杰伦"),
            (28.95, "故事的小黄花"),
            (30.0, "制作：梦境"),
            (32.0, "雨渐渐大到我看你不见"),
        ]);
        filter_info_lines(&mut lines, "晴天", "周杰伦");
        let texts: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["故事的小黄花", "制作：梦境", "雨渐渐大到我看你不见"]
        );
    }

    #[test]
    fn lrc_filters_title_line_and_tail_copyright() {
        let mut lines = mk_lines(&[
            (0.0, "晴天 - 周杰伦"),
            (1.0, "作词 : 周杰伦"),
            (2.0, "作曲 : 周杰伦"),
            (10.0, "故事的小黄花"),
            (200.0, "版权：北京某公司"),
        ]);
        filter_info_lines(&mut lines, "晴天", "周杰伦");
        let texts: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(texts, vec!["故事的小黄花"]);
    }

    #[test]
    fn lrc_requires_both_title_sides_to_match() {
        let mut lines = mk_lines(&[(0.0, "晴天"), (1.0, "晴天 - 某翻唱歌手"), (2.0, "故事")]);
        filter_info_lines(&mut lines, "晴天", "周杰伦");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn lrc_keeps_weak_english_block_without_hard_anchor() {
        let mut lines = mk_lines(&[
            (0.0, "Produced by the pain"),
            (1.0, "I keep moving on"),
            (2.0, "Written by the night"),
        ]);
        filter_info_lines(&mut lines, "Pain", "Someone");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn lrc_filters_english_credits_after_a_hard_anchor() {
        let mut lines = mk_lines(&[
            (0.0, "作词 : 周杰伦"),
            (1.0, "Written by Jay Chou"),
            (2.0, "Produced by Someone"),
            (3.0, "故事的小黄花"),
        ]);
        filter_info_lines(&mut lines, "晴天", "周杰伦");
        let texts: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(texts, vec!["故事的小黄花"]);
    }

    #[test]
    fn lrc_keeps_body_credit_words() {
        let mut lines = mk_lines(&[
            (0.0, "作词 : 周杰伦"),
            (1.0, "故事的小黄花"),
            (2.0, "Written by the pain"),
            (3.0, "晴天 - 周杰伦"),
            (4.0, "雨渐渐大到我看你不见"),
        ]);
        filter_info_lines(&mut lines, "晴天", "周杰伦");
        let texts: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "故事的小黄花",
                "Written by the pain",
                "晴天 - 周杰伦",
                "雨渐渐大到我看你不见"
            ]
        );
    }
    #[test]
    fn liked_ids_parses_track_ids_objects_and_numbers() {
        let value = json!({
            "playlist": {
                "trackIds": [{"id": 123}, {"id": "456"}, 789]
            }
        });
        assert_eq!(
            parse_liked_ids(&value),
            vec!["123".to_string(), "456".to_string(), "789".to_string()]
        );
    }

    #[test]
    fn liked_ids_falls_back_to_tracks() {
        let value = json!({
            "playlist": {
                "tracks": [{"id": 11}, {"id": 22}]
            }
        });
        assert_eq!(
            parse_liked_ids(&value),
            vec!["11".to_string(), "22".to_string()]
        );
    }

    #[test]
    fn playlist_page_more_accepts_bool_number_and_missing() {
        assert_eq!(playlist_page_more(&json!({"more": true})), Some(true));
        assert_eq!(playlist_page_more(&json!({"more": false})), Some(false));
        assert_eq!(playlist_page_more(&json!({"more": 1})), Some(true));
        assert_eq!(playlist_page_more(&json!({"more": 0})), Some(false));
        assert_eq!(playlist_page_more(&json!({})), None);
        assert_eq!(
            playlist_page_more(&json!({"result": {"more": 2}})),
            Some(true)
        );
    }

    #[test]
    fn playlist_page_continue_decision_handles_more_and_page_length() {
        assert!(should_fetch_next_playlist_page(Some(true), 1, 100));
        assert!(!should_fetch_next_playlist_page(Some(false), 100, 100));
        assert!(!should_fetch_next_playlist_page(Some(true), 0, 100));
        assert!(!should_fetch_next_playlist_page(None, 99, 100));
        assert!(should_fetch_next_playlist_page(None, 100, 100));
    }

    #[test]
    fn playlist_pagination_follows_more_flag() {
        let mut pager = UserPlaylistPager::new();
        assert_eq!(pager.next_offset(), Some(0));
        pager
            .accept_page(Ok(playlist_page(
                &["p1".to_string(), "p2".to_string()],
                Some(json!(true)),
            )))
            .unwrap();
        assert_eq!(pager.next_offset(), Some(2));
        pager
            .accept_page(Ok(playlist_page(&["p3".to_string()], Some(json!(false)))))
            .unwrap();
        assert_eq!(pager.next_offset(), None);
        let ids: Vec<String> = pager
            .into_playlists()
            .into_iter()
            .map(|playlist| playlist.id)
            .collect();
        assert_eq!(
            ids,
            vec!["p1".to_string(), "p2".to_string(), "p3".to_string()]
        );
    }

    #[test]
    fn playlist_pagination_without_more_uses_page_length() {
        let full_ids: Vec<String> = (0..USER_PLAYLIST_PAGE_SIZE)
            .map(|index| format!("full-{index}"))
            .collect();
        let mut pager = UserPlaylistPager::new();
        pager
            .accept_page(Ok(playlist_page(&full_ids, None)))
            .unwrap();
        assert_eq!(pager.next_offset(), Some(USER_PLAYLIST_PAGE_SIZE));
        pager
            .accept_page(Ok(playlist_page(&["short".to_string()], None)))
            .unwrap();
        assert_eq!(pager.next_offset(), None);
        assert_eq!(pager.into_playlists().len(), USER_PLAYLIST_PAGE_SIZE + 1);

        let empty_ids: Vec<String> = Vec::new();
        let mut empty_pager = UserPlaylistPager::new();
        empty_pager
            .accept_page(Ok(playlist_page(&empty_ids, Some(json!(true)))))
            .unwrap();
        assert_eq!(empty_pager.next_offset(), None);
    }

    #[test]
    fn playlist_pagination_stops_at_max_pages() {
        let mut pager = UserPlaylistPager::new();
        for page in 0..USER_PLAYLIST_MAX_PAGES {
            assert_eq!(pager.next_offset(), Some(page));
            let ids = vec![format!("p-{page}")];
            pager
                .accept_page(Ok(playlist_page(&ids, Some(json!(true)))))
                .unwrap();
        }
        assert_eq!(pager.next_offset(), None);
        assert_eq!(pager.into_playlists().len(), USER_PLAYLIST_MAX_PAGES);
    }

    #[test]
    fn playlist_pagination_propagates_mid_page_failure() {
        let mut pager = UserPlaylistPager::new();
        pager
            .accept_page(Ok(playlist_page(&["p1".to_string()], Some(json!(true)))))
            .unwrap();
        assert_eq!(pager.next_offset(), Some(1));
        let error = pager
            .accept_page(Err("第二页网络失败".to_string()))
            .unwrap_err();
        assert_eq!(error, "第二页网络失败");
    }

    #[test]
    fn europe_radar_filter_requires_official_creator_and_plausible_count() {
        let user_radar = playlist("u1", "欧美私人雷达", "普通用户", 40);
        let official_radar = playlist("o1", "欧美私人雷达", "网易云音乐", 40);
        let official_huge = playlist("o2", "欧美私人雷达", "网易云音乐", 300);
        let user_other = playlist("u2", "其他歌单", "普通用户", 40);
        assert!(!is_allowed_europe_radar(&user_radar));
        assert!(is_allowed_europe_radar(&official_radar));
        assert!(!is_allowed_europe_radar(&official_huge));
        assert!(is_allowed_europe_radar(&user_other));
    }

    #[test]
    fn retaining_radar_syncs_sets_and_lets_official_fixed_be_inserted() {
        let user_radar = playlist("u1", "欧美私人雷达", "普通用户", 40);
        let official_radar = playlist("o1", "欧美私人雷达", "网易云音乐", 40);
        let other = playlist("x1", "其他", "普通用户", 10);
        let mut list = vec![user_radar.clone(), other.clone()];
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for item in &list {
            ids.insert(item.id.clone());
            names.insert(item.name.trim().to_string());
        }
        retain_playlists_with_sets(&mut list, &mut ids, &mut names, is_allowed_europe_radar);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "x1");
        assert!(!ids.contains("u1"));
        assert!(!names.contains("欧美私人雷达"));

        push_playlist_unique(&mut list, &mut ids, &mut names, official_radar.clone());
        assert_eq!(list.len(), 2);
        assert!(ids.contains("o1"));
        assert!(names.contains("欧美私人雷达"));
        push_playlist_unique(&mut list, &mut ids, &mut names, official_radar);
        assert_eq!(list.len(), 2);
        promote_europe_radar_first(&mut list);
        assert_eq!(list[0].id, "o1");
        assert_eq!(list[1].id, "x1");
    }

    #[test]
    fn push_playlist_unique_does_not_record_id_when_name_duplicates() {
        let mut list = vec![playlist("a", "同名", "creator", 1)];
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        ids.insert("a".to_string());
        names.insert("同名".to_string());
        push_playlist_unique(
            &mut list,
            &mut ids,
            &mut names,
            playlist("b", "同名", "creator", 1),
        );
        assert_eq!(list.len(), 1);
        assert!(!ids.contains("b"));
    }

    #[test]
    fn lyric_translation_matches_exact_and_small_drift() {
        let lines = build_lyric_lines(
            "[00:01.00]hello\n[00:02.00]world",
            "[00:01.00]你好\n[00:02.03]世界",
            "",
            "",
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].translation.as_deref(), Some("你好"));
        assert_eq!(lines[1].translation.as_deref(), Some("世界"));
    }

    #[test]
    fn lyric_translation_drops_matches_outside_tolerance() {
        let lines = build_lyric_lines(
            "[00:01.00]hello\n[00:02.00]world",
            "[00:01.25]你好\n[00:05.00]多余",
            "",
            "",
        );
        assert_eq!(lines.len(), 2);
        assert!(lines[0].translation.is_none());
        assert!(lines[1].translation.is_none());
    }

    #[test]
    fn lyric_translation_inherits_missing_offset_from_original() {
        let lines = build_lyric_lines("[offset:500]\n[00:01.00]hello", "[00:01.00]你好", "", "");
        assert_eq!(lines.len(), 1);
        assert!((lines[0].time - 0.5).abs() < 0.001);
        assert_eq!(lines[0].translation.as_deref(), Some("你好"));
    }

    #[test]
    fn lyric_translation_own_offset_overrides_original_offset() {
        let lines = build_lyric_lines(
            "[offset:500]\n[00:01.00]hello",
            "[offset:-500]\n[00:01.00]你好",
            "",
            "",
        );
        assert_eq!(lines.len(), 1);
        assert!((lines[0].time - 0.5).abs() < 0.001);
        assert!(lines[0].translation.is_none());
    }

    #[test]
    fn lyric_translation_uses_own_offset_without_original_offset() {
        let lines = build_lyric_lines("[00:01.50]hello", "[offset:-500]\n[00:01.00]你好", "", "");
        assert_eq!(lines.len(), 1);
        assert!((lines[0].time - 1.5).abs() < 0.001);
        assert_eq!(lines[0].translation.as_deref(), Some("你好"));
    }

    #[test]
    fn lyric_translation_matches_nearest_line_without_reuse() {
        let original = mk_lines(&[(1.0, "one"), (2.0, "two")]);
        let translated = mk_lines(&[(1.02, "一"), (1.99, "二")]);
        let lines = merge_translations(&original, &translated);
        assert_eq!(lines[0].translation.as_deref(), Some("一"));
        assert_eq!(lines[1].translation.as_deref(), Some("二"));
    }

    #[test]
    fn lyric_translation_duplicate_translation_timestamp_is_deterministic() {
        let original = mk_lines(&[(1.0, "hello")]);
        let translated = mk_lines(&[(1.0, "first"), (1.0, "second")]);
        let lines = merge_translations(&original, &translated);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].translation.as_deref(), Some("second"));
    }

    #[test]
    fn lyric_translation_duplicate_original_timestamp_is_not_reused() {
        let original = mk_lines(&[(1.0, "a"), (1.0, "b")]);
        let translated = mk_lines(&[(1.0, "only")]);
        let lines = merge_translations(&original, &translated);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].translation.as_deref(), Some("only"));
        assert!(lines[1].translation.is_none());
    }
}
