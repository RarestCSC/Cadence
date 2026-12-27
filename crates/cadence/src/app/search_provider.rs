//! 搜索来源决议、QQ 匿名/登录查询与 Apple iTunes 目录聚合。
//! 每次查询冻结账号作用域、登录代际和来源列表，结果不跨上下文复用。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use cadence_api::{
    CredentialSession, ProtocolClient, SearchAlbum, SearchArtist, SearchPage, Track,
    TrackSourceRef, UserPlaylist,
};
use serde_json::Value;

use crate::music_match::{normalize_artists, normalize_title};
use crate::settings::SearchMode;

const SOURCE_TIMEOUT: Duration = Duration::from_secs(5);
const ITUNES_SEARCH_URL: &str = "https://itunes.apple.com/search";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum SearchProvider {
    Qq,
    Itunes,
}

impl SearchProvider {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Qq => "QQ 音乐",
            Self::Itunes => "Apple iTunes",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum SearchRoute {
    QqAuthenticated,
    QqAnonymous,
    Aggregate,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct SearchContext {
    pub(super) account_scope: u64,
    pub(super) generation: u64,
    pub(super) mode: SearchMode,
    pub(super) route: SearchRoute,
    pub(super) authenticated: bool,
    pub(super) providers: Vec<SearchProvider>,
}

impl SearchContext {
    pub(super) fn resolve(mode: SearchMode, account_id: Option<u64>, generation: u64) -> Self {
        let authenticated = account_id.is_some();
        let route = match mode {
            SearchMode::Auto => {
                if authenticated {
                    SearchRoute::QqAuthenticated
                } else {
                    SearchRoute::Aggregate
                }
            }
            SearchMode::QqOnly => {
                if authenticated {
                    SearchRoute::QqAuthenticated
                } else {
                    SearchRoute::QqAnonymous
                }
            }
            SearchMode::Aggregate => SearchRoute::Aggregate,
        };
        let providers = match route {
            SearchRoute::Aggregate => vec![SearchProvider::Qq, SearchProvider::Itunes],
            SearchRoute::QqAuthenticated | SearchRoute::QqAnonymous => vec![SearchProvider::Qq],
        };
        Self {
            account_scope: account_id.unwrap_or(0),
            generation,
            mode,
            route,
            authenticated,
            providers,
        }
    }

    pub(super) fn display_label(&self) -> String {
        match (self.route, self.authenticated) {
            (SearchRoute::QqAuthenticated, _) => "QQ 音乐搜索（已登录）".to_owned(),
            (SearchRoute::QqAnonymous, _) => "QQ 音乐匿名搜索（未登录）".to_owned(),
            (SearchRoute::Aggregate, true) => {
                "聚合搜索（QQ 音乐已登录会话 + Apple iTunes）".to_owned()
            }
            (SearchRoute::Aggregate, false) => "聚合搜索（QQ 音乐匿名 + Apple iTunes）".to_owned(),
        }
    }

    pub(super) fn has_itunes(&self) -> bool {
        self.providers.contains(&SearchProvider::Itunes)
    }

    pub(super) fn is_current(&self, account_id: Option<u64>, generation: u64) -> bool {
        self.account_scope == account_id.unwrap_or(0) && self.generation == generation
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct SearchOffsets {
    pub(super) songs: u64,
    pub(super) artists: u64,
    pub(super) albums: u64,
    pub(super) playlists: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SearchSourceStatus {
    pub(super) provider: SearchProvider,
    pub(super) ok: bool,
    pub(super) message: String,
}

#[derive(Clone, Debug)]
pub(super) struct SongsPageRound {
    pub(super) merged: Vec<Track>,
    pub(super) qq_has_more: bool,
    pub(super) qq_next: u64,
    pub(super) itunes_has_more: bool,
    pub(super) itunes_next: u64,
    pub(super) qq_error: Option<String>,
    pub(super) itunes_attempted: bool,
    pub(super) itunes_error: Option<String>,
    pub(super) itunes_count: usize,
}

impl SongsPageRound {
    pub(super) fn has_more(&self) -> bool {
        self.qq_has_more || self.itunes_has_more
    }

    pub(super) fn status_for(&self) -> SearchSourceStatus {
        let mut parts = Vec::new();
        if let Some(error) = &self.qq_error {
            parts.push(format!("单曲查询失败：{error}"));
        }
        if let Some(error) = &self.itunes_error {
            parts.push(format!("目录查询失败：{error}"));
        }
        if self.itunes_attempted && self.itunes_error.is_none() && self.qq_error.is_none() {
            parts.push(format!(
                "单曲 {} 首，含 Apple iTunes {} 首",
                self.merged.len(),
                self.itunes_count
            ));
        } else if self.qq_error.is_none() {
            parts.push(format!("单曲 {} 首", self.merged.len()));
        } else if self.itunes_error.is_none() && self.itunes_attempted {
            parts.push(format!("仅返回 Apple iTunes {} 首", self.itunes_count));
        }
        SearchSourceStatus {
            provider: SearchProvider::Qq,
            ok: self.qq_error.is_none() && self.itunes_error.is_none(),
            message: parts.join("；"),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct SearchRound {
    pub(super) songs: SongsPageRound,
    pub(super) artists: Result<SearchPage<SearchArtist>, String>,
    pub(super) albums: Result<SearchPage<SearchAlbum>, String>,
    pub(super) playlists: Result<SearchPage<UserPlaylist>, String>,
}

async fn timeout_search<T>(
    future: impl std::future::Future<Output = anyhow::Result<SearchPage<T>>>,
) -> Result<SearchPage<T>, String> {
    match tokio::time::timeout(SOURCE_TIMEOUT, future).await {
        Ok(Ok(page)) => Ok(page),
        Ok(Err(error)) => Err(format!("{error:#}")),
        Err(_) => Err("请求超过 5 秒".to_owned()),
    }
}

pub(super) async fn run_songs_round(
    client: &ProtocolClient,
    credential: Option<&CredentialSession>,
    context: &SearchContext,
    query: &str,
    qq_offset: u64,
    itunes_offset: u64,
    limit: usize,
) -> SongsPageRound {
    let limit = limit.max(1);
    let itunes_future = async {
        if context.has_itunes() {
            let result =
                tokio::time::timeout(SOURCE_TIMEOUT, fetch_itunes(query, itunes_offset, limit))
                    .await;
            Some(match result {
                Ok(Ok(tracks)) => Ok(tracks),
                Ok(Err(error)) => Err(error),
                Err(_) => Err("请求超过 5 秒".to_owned()),
            })
        } else {
            None
        }
    };
    let (qq_result, itunes_result) = tokio::join!(
        timeout_search(client.search_songs(credential, query, qq_offset, limit as u64)),
        itunes_future
    );
    let (mut qq_items, qq_has_more, qq_next, qq_error) = match qq_result {
        Ok(page) => (page.items, page.has_more, page.next_offset, None),
        Err(error) => (
            Vec::new(),
            false,
            qq_offset,
            Some(format!("QQ 音乐：{error}")),
        ),
    };
    let mut itunes_items = Vec::new();
    let mut itunes_has_more = false;
    let mut itunes_next = itunes_offset;
    let mut itunes_error = None;
    let itunes_attempted = itunes_result.is_some();
    match itunes_result {
        Some(Ok(tracks)) => {
            itunes_has_more = tracks.len() >= limit;
            itunes_next = itunes_offset.saturating_add(tracks.len() as u64);
            itunes_items = tracks;
        }
        Some(Err(error)) => itunes_error = Some(format!("Apple iTunes：{error}")),
        None => {}
    }
    let itunes_count = itunes_items.len();
    let merged = merge_search_tracks(std::mem::take(&mut qq_items), itunes_items);
    SongsPageRound {
        merged,
        qq_has_more,
        qq_next,
        itunes_has_more,
        itunes_next,
        qq_error,
        itunes_attempted,
        itunes_error,
        itunes_count,
    }
}

pub(super) async fn run_search_round(
    client: &ProtocolClient,
    credential: Option<CredentialSession>,
    context: &SearchContext,
    query: &str,
    offsets: &SearchOffsets,
    limit: usize,
) -> SearchRound {
    let credential_ref = credential.as_ref();
    let songs = run_songs_round(
        client,
        credential_ref,
        context,
        query,
        offsets.songs,
        0,
        limit,
    );
    let artists =
        timeout_search(client.search_artists(credential_ref, query, offsets.artists, limit as u64));
    let albums =
        timeout_search(client.search_albums(credential_ref, query, offsets.albums, limit as u64));
    let playlists = timeout_search(client.search_playlists(
        credential_ref,
        query,
        offsets.playlists,
        limit as u64,
    ));
    let (songs, artists, albums, playlists) = tokio::join!(songs, artists, albums, playlists);
    SearchRound {
        songs,
        artists: artists.map_err(|error| format!("QQ 音乐歌手搜索失败：{error}")),
        albums: albums.map_err(|error| format!("QQ 音乐专辑搜索失败：{error}")),
        playlists: playlists.map_err(|error| format!("QQ 音乐歌单搜索失败：{error}")),
    }
}

pub(super) async fn fetch_itunes(
    query: &str,
    offset: u64,
    limit: usize,
) -> Result<Vec<Track>, String> {
    let client = reqwest::Client::builder()
        .timeout(SOURCE_TIMEOUT)
        .build()
        .map_err(|error| format!("无法创建客户端：{error}"))?;
    let response = client
        .get(ITUNES_SEARCH_URL)
        .query(&[
            ("term", query),
            // 使用华语目录区域，实测 CN 商店搜索常返回空结果。
            ("country", "TW"),
            ("media", "music"),
            ("entity", "song"),
            ("limit", &limit.to_string()),
            ("offset", &offset.to_string()),
        ])
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("请求失败：{error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("服务返回 HTTP {}", status.as_u16()));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| format!("响应格式无效：{error}"))?;
    let results = body
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| "响应缺少 results 列表".to_owned())?;
    Ok(results.iter().filter_map(itunes_track_from_value).collect())
}

fn itunes_track_from_value(value: &Value) -> Option<Track> {
    let track_id = value.get("trackId").and_then(Value::as_u64).or_else(|| {
        value
            .get("trackId")
            .and_then(Value::as_i64)
            .and_then(|id| u64::try_from(id).ok())
    })?;
    let title = value
        .get("trackName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())?
        .to_owned();
    let artists = value
        .get("artistName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let album = value
        .get("collectionName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let duration_millis = value
        .get("trackTimeMillis")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let cover_url = value
        .get("artworkUrl100")
        .or_else(|| value.get("artworkUrl60"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    Some(Track {
        source_platform: "itunes".to_owned(),
        source_label: "Apple iTunes".to_owned(),
        alternatives: Vec::new(),
        song_id: None,
        song_type: 0,
        mid: format!("itunes:{track_id}"),
        media_mid: None,
        standard_size_bytes: None,
        high_size_bytes: None,
        lossless_size_bytes: None,
        hi_res_size_bytes: None,
        atmos_stereo_size_bytes: None,
        atmos_surround_size_bytes: None,
        master_size_bytes: None,
        title,
        artists,
        artist_details: Vec::new(),
        album,
        album_mid: String::new(),
        cover_url,
        duration_seconds: duration_millis / 1000,
    })
}

fn version_markers(track: &Track) -> BTreeSet<&'static str> {
    let text = format!("{} {}", track.title, track.album).to_lowercase();
    let candidates = [
        ("live", ["live", "现场"].as_slice()),
        ("cover", ["cover", "翻唱"].as_slice()),
        ("remix", ["remix", "混音", "dj版"].as_slice()),
        (
            "instrumental",
            ["instrumental", "伴奏", "karaoke"].as_slice(),
        ),
        ("acoustic", ["acoustic", "不插电"].as_slice()),
        ("demo", ["demo"].as_slice()),
        (
            "speed",
            ["sped up", "speed up", "nightcore", "加速版", "降调版"].as_slice(),
        ),
    ];
    let mut markers = BTreeSet::new();
    for (marker, needles) in candidates {
        if needles.iter().any(|needle| text.contains(needle)) {
            markers.insert(marker);
        }
    }
    markers
}

pub(super) fn strict_recording_match(left: &Track, right: &Track) -> bool {
    let left_title = normalize_title(&left.title);
    let right_title = normalize_title(&right.title);
    if left_title.is_empty() || left_title != right_title {
        return false;
    }
    let left_artists = normalize_artists(&left.artists);
    let right_artists = normalize_artists(&right.artists);
    if left_artists.is_empty() || left_artists != right_artists {
        return false;
    }
    if left.duration_seconds == 0
        || right.duration_seconds == 0
        || left.duration_seconds.abs_diff(right.duration_seconds) > 2
    {
        return false;
    }
    version_markers(left) == version_markers(right)
}

fn track_key(track: &Track) -> (String, String) {
    let platform = if track.source_platform.trim().is_empty() {
        "qq".to_owned()
    } else {
        track.source_platform.clone()
    };
    (platform, track.mid.clone())
}

fn track_source_ref(track: &Track) -> TrackSourceRef {
    let platform = if track.source_platform.trim().is_empty() {
        "qq".to_owned()
    } else {
        track.source_platform.clone()
    };
    let track_id = track
        .mid
        .strip_prefix("itunes:")
        .unwrap_or(&track.mid)
        .to_owned();
    TrackSourceRef {
        platform_id: platform,
        track_id,
        private_data: None,
    }
}

// 只有严格同标题、同歌手集合、双方时长已知且相差不超过 2 秒、版本标记不冲突，
// 并且两边各只有一个候选时才合并为同一行的不同来源；否则保留为独立条目。
pub(super) fn merge_search_tracks(qq: Vec<Track>, itunes: Vec<Track>) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut qq = qq
        .into_iter()
        .filter(|track| seen.insert(track_key(track)))
        .collect::<Vec<_>>();
    let itunes = itunes
        .into_iter()
        .filter(|track| seen.insert(track_key(track)))
        .collect::<Vec<_>>();
    let mut qq_matches: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut itunes_matches: HashMap<usize, Vec<usize>> = HashMap::new();
    for (qq_index, qq_track) in qq.iter().enumerate() {
        for (itunes_index, itunes_track) in itunes.iter().enumerate() {
            if strict_recording_match(qq_track, itunes_track) {
                qq_matches.entry(qq_index).or_default().push(itunes_index);
                itunes_matches
                    .entry(itunes_index)
                    .or_default()
                    .push(qq_index);
            }
        }
    }
    let mut consumed_itunes = BTreeSet::new();
    let mut merged_qq = Vec::with_capacity(qq.len());
    for (qq_index, mut track) in qq.drain(..).enumerate() {
        if let Some(candidates) = qq_matches.get(&qq_index)
            && candidates.len() == 1
        {
            let itunes_index = candidates[0];
            if itunes_matches
                .get(&itunes_index)
                .is_some_and(|matches| matches.len() == 1)
            {
                let other = &itunes[itunes_index];
                let alternative = track_source_ref(other);
                if !track.alternatives.contains(&alternative) {
                    track.alternatives.push(alternative);
                }
                if !track.source_label.contains("Apple iTunes") {
                    track.source_label = if track.source_label.trim().is_empty() {
                        "QQ 音乐 + Apple iTunes".to_owned()
                    } else {
                        format!("{} + Apple iTunes", track.source_label)
                    };
                }
                consumed_itunes.insert(itunes_index);
            }
        }
        merged_qq.push(track);
    }
    let mut output = Vec::with_capacity(merged_qq.len() + itunes.len());
    let max = merged_qq.len().max(itunes.len());
    for index in 0..max {
        if let Some(track) = merged_qq.get(index) {
            output.push(track.clone());
        }
        if let Some(track) = itunes.get(index)
            && !consumed_itunes.contains(&index)
        {
            output.push(track.clone());
        }
    }
    output
}

pub(super) fn dedup_append_tracks(
    existing: &[std::sync::Arc<Track>],
    incoming: Vec<Track>,
) -> Vec<Track> {
    let mut seen = existing
        .iter()
        .map(|track| track_key(track))
        .collect::<HashSet<_>>();
    incoming
        .into_iter()
        .filter(|track| seen.insert(track_key(track)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(platform: &str, id: &str, title: &str, artists: &str, duration: u64) -> Track {
        Track {
            source_platform: platform.to_owned(),
            source_label: platform.to_owned(),
            alternatives: Vec::new(),
            song_id: None,
            song_type: 0,
            mid: id.to_owned(),
            media_mid: None,
            standard_size_bytes: None,
            high_size_bytes: None,
            lossless_size_bytes: None,
            hi_res_size_bytes: None,
            atmos_stereo_size_bytes: None,
            atmos_surround_size_bytes: None,
            master_size_bytes: None,
            title: title.to_owned(),
            artists: artists.to_owned(),
            artist_details: Vec::new(),
            album: String::new(),
            album_mid: String::new(),
            cover_url: None,
            duration_seconds: duration,
        }
    }

    #[test]
    fn test_search_merge_strict_and_keep_separate() {
        let qq = vec![
            track("qq", "qq-1", "晴天", "周杰伦", 269),
            track("qq", "qq-2", "晴天 (Live)", "周杰伦", 269),
        ];
        let itunes = vec![
            track("itunes", "itunes:11", "晴天", "周杰伦", 270),
            track("itunes", "itunes:12", "晴天", "其他歌手", 269),
            track("itunes", "itunes:13", "晴天 (Live)", "周杰伦", 269),
        ];
        let merged = merge_search_tracks(qq, itunes);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].mid, "qq-1");
        assert_eq!(merged[0].alternatives.len(), 1);
        assert_eq!(merged[0].alternatives[0].platform_id, "itunes");
        assert!(merged.iter().any(|track| track.mid == "itunes:12"));
        assert!(merged.iter().any(|track| track.mid == "qq-2"));
        assert!(merged.iter().any(|track| track.mid == "itunes:13"));
    }

    #[test]
    fn test_search_context_routes_and_identity() {
        let signed_in = SearchContext::resolve(SearchMode::Auto, Some(10001), 3);
        assert_eq!(signed_in.route, SearchRoute::QqAuthenticated);
        assert!(!signed_in.has_itunes());
        let guest = SearchContext::resolve(SearchMode::Auto, None, 2);
        assert_eq!(guest.route, SearchRoute::Aggregate);
        assert!(guest.has_itunes());
        let only = SearchContext::resolve(SearchMode::QqOnly, None, 2);
        assert_eq!(only.route, SearchRoute::QqAnonymous);
        assert!(!only.has_itunes());
        assert_ne!(
            signed_in,
            SearchContext::resolve(SearchMode::Auto, Some(10001), 4)
        );
        assert!(!signed_in.is_current(None, 3));
    }
}
