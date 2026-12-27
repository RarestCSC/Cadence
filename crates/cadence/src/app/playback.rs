//! 音源解析、解码准备和播放控制；队列组成在 queue，外部状态同步在 playback_sync。

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cadence_api::{
    CredentialSession, PlaybackOption, PlaylistPage, ProtocolClient, Quality, Track,
};
use futures_util::future::FutureExt as _;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use gpui::{Context, Entity, EventEmitter, WeakEntity};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cache::{AudioCache, PreparedStream};
use crate::player::{AudioPlayer, PreparedPlayback};
use crate::runtime::RUNTIME;
use crate::settings::{
    AppSettings, CdnCacheStore, PersistedPlayback, PersistedQueueContinuation, RepeatMode,
};
use crate::source::SourceScript;
use crate::source_runtime::{fetch_playback_cancellable, log_script_error, sanitize_log_text};

use super::account::Account;
use super::lyrics_loading::LyricsCache;
use super::navigation::SharedPlaylistResource;
#[cfg(target_os = "linux")]
use super::playback_sync::{duration_micros, mpris_track_id};
use super::playlists::PlaylistPageKey;
use super::preferences::Preferences;
use super::queue::PlaybackQueue;
use super::search_provider::strict_recording_match;
use crate::singleflight::SingleFlight;
#[cfg(target_os = "linux")]
use crate::{inhibit::InhibitHandle, mpris::MprisHandle};

const CDN_REFRESH_RETRY: Duration = Duration::from_secs(60);
const TRACK_PRESENTATION_TIMEOUT: Duration = Duration::from_millis(450);

pub(crate) struct Playback {
    pub(super) state: PlaybackState,
    pub(super) account: Entity<Account>,
    pub(super) preferences: Entity<Preferences>,
    pub(super) lyrics: Entity<LyricsCache>,
    pub(super) audio_cache: Option<AudioCache>,
    cdn_maintenance: Option<JoinHandle<()>>,
    audio_cache_maintenance: Option<JoinHandle<()>>,
    pub(super) protocol_client: Option<ProtocolClient>,
    pub(super) playlist_page_requests: SingleFlight<PlaylistPageKey, PlaylistPage>,
    pub(super) background_tick_wake: Option<mpsc::Sender<()>>,
    #[cfg(target_os = "linux")]
    pub(super) mpris: Option<MprisHandle>,
    #[cfg(target_os = "linux")]
    pub(super) inhibit: Option<InhibitHandle>,
    #[cfg(target_os = "linux")]
    pub(super) last_mpris_position_sync: Instant,
}

pub(super) enum PlaybackEvent {
    TrackStarted {
        mid: String,
        duration: Duration,
        position: Duration,
        same_track: bool,
        generation: u64,
    },
    Stopped,
    PositionTick,
    PlayBrowsedTrack,
    CloseQualityMenu,
    VolumeChanged(f32),
    PlaylistLoaded(SharedPlaylistResource),
    Error(String),
}

impl EventEmitter<PlaybackEvent> for Playback {}

impl Playback {
    pub(super) fn new(
        state: PlaybackState,
        account: Entity<Account>,
        preferences: Entity<Preferences>,
        lyrics: Entity<LyricsCache>,
        audio_cache: Option<AudioCache>,
        protocol_client: Option<ProtocolClient>,
        playlist_page_requests: SingleFlight<PlaylistPageKey, PlaylistPage>,
    ) -> Self {
        Self {
            state,
            account,
            preferences,
            lyrics,
            audio_cache,
            cdn_maintenance: None,
            audio_cache_maintenance: None,
            protocol_client,
            playlist_page_requests,
            background_tick_wake: None,
            #[cfg(target_os = "linux")]
            mpris: None,
            #[cfg(target_os = "linux")]
            inhibit: None,
            #[cfg(target_os = "linux")]
            last_mpris_position_sync: Instant::now(),
        }
    }

    pub(super) fn start_cdn_maintenance(&mut self) {
        if let Some(task) = self.cdn_maintenance.take() {
            task.abort();
        }
        let Some(client) = self.protocol_client.clone() else {
            return;
        };
        self.cdn_maintenance = Some(RUNTIME.spawn(async move {
            loop {
                let delay = client.cdn_refresh_delay().await;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                match client.refresh_cdn().await {
                    Ok(cache) => {
                        let _ =
                            tokio::task::spawn_blocking(move || CdnCacheStore::save(&cache)).await;
                    }
                    Err(_) => tokio::time::sleep(CDN_REFRESH_RETRY).await,
                }
            }
        }));
    }

    pub(super) fn start_audio_cache_maintenance(&mut self) {
        if let Some(task) = self.audio_cache_maintenance.take() {
            task.abort();
        }
        let Some(cache) = self.audio_cache.clone() else {
            return;
        };
        self.audio_cache_maintenance = Some(RUNTIME.spawn(async move {
            let _ = cache.maintain().await;
        }));
    }

    pub(super) fn stop_maintenance(&mut self) {
        if let Some(task) = self.cdn_maintenance.take() {
            task.abort();
        }
        if let Some(task) = self.audio_cache_maintenance.take() {
            task.abort();
        }
    }

    // 退出账号先失效并停止设备，撤销凭据后才清空可见状态。
    pub(super) fn invalidate_session(&mut self) {
        self.state.queue_generation = self.state.queue_generation.wrapping_add(1);
        self.state.load.invalidate();
        if let Some(audio) = &self.state.audio {
            audio.stop();
        }
    }

    pub(super) fn clear_session(&mut self, cx: &mut Context<Self>) {
        self.state.queue = None;
        self.state.queue_version = self.state.queue_version.wrapping_add(1);
        self.state.recommendation_loading = false;
        self.state.waiting_for_recommendation = false;
        self.state.current_track = None;
        self.state.load.clear();
        self.state.started = false;
        self.wake_playback_tick();
        self.state.location = None;
        self.state.active_quality = self.preferences.read(cx).settings.playback_quality;
        self.state.available_qualities.clear();
        self.state.position = Duration::ZERO;
        self.clear_persisted_playback(cx);
        #[cfg(target_os = "linux")]
        {
            self.sync_mpris(false, cx);
            self.sync_inhibit();
        }
        cx.notify();
    }

    pub(super) fn notify_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(PlaybackEvent::Error(message.into()));
    }
}

// 播放会话独立于当前浏览页和窗口控件；关闭窗口后仍由应用实体持有。
pub(super) struct PlaybackState {
    pub(super) audio: Option<Arc<AudioPlayer>>,
    pub(super) queue: Option<PlaybackQueue>,
    pub(super) queue_generation: u64,
    // 队列歌曲或播放顺序变化时递增；播放队列面板据此按需同步，不在每次渲染时复制队列。
    pub(super) queue_version: u64,
    pub(super) xiaoyue_queue_name: Option<String>,
    // loading 可在当前歌曲播放时预取；waiting 表示已到队尾，结果到达后需要续播。
    pub(super) recommendation_loading: bool,
    pub(super) waiting_for_recommendation: bool,
    // 属于播放队列，不是当前页面表格中的行号。
    pub(super) current_track: Option<usize>,
    pub(super) load: PlaybackLoad,
    // 表示音源已装入播放器；暂停时仍为 true，用于区分暂停与尚未开始/已经停止。
    pub(super) started: bool,
    pub(super) location: Option<PlaybackLocation>,
    // 记录回退后实际采用的音质；用户偏好保存在 settings.playback_quality。
    pub(super) active_quality: Quality,
    pub(super) available_qualities: Vec<Quality>,
    pub(super) position: Duration,
    pub(super) shuffle: bool,
    pub(super) repeat_mode: RepeatMode,
    pub(super) pending_restore: Option<PersistedPlayback>,
    pub(super) last_persisted_at: Instant,
}

impl PlaybackState {
    pub(super) fn new(audio: Option<Arc<AudioPlayer>>, settings: &AppSettings) -> Self {
        Self {
            audio,
            queue: None,
            queue_generation: 0,
            queue_version: 0,
            xiaoyue_queue_name: None,
            recommendation_loading: false,
            waiting_for_recommendation: false,
            current_track: None,
            load: PlaybackLoad::default(),
            started: false,
            location: None,
            active_quality: settings.playback_quality,
            available_qualities: Vec::new(),
            position: Duration::ZERO,
            shuffle: settings.shuffle,
            repeat_mode: settings.repeat_mode,
            pending_restore: settings.current_playback.clone(),
            last_persisted_at: Instant::now(),
        }
    }

    pub(super) fn replace_queue(&mut self, queue: PlaybackQueue) -> u64 {
        // 队列补全与音源加载有不同的寿命；换队列不代替随后 start_playback 的音源失效。
        self.queue_generation = self.queue_generation.wrapping_add(1);
        self.xiaoyue_queue_name = None;
        self.recommendation_loading = false;
        self.waiting_for_recommendation = false;
        self.queue = Some(queue);
        self.queue_version = self.queue_version.wrapping_add(1);
        self.queue_generation
    }

    pub(super) fn restore_queue(
        &mut self,
        restore: PersistedPlayback,
    ) -> Option<(usize, Duration)> {
        let index = restore
            .queue_tracks
            .iter()
            .position(|track| track.mid == restore.track_mid)?;
        let resume_at = restore.resume_position(restore.queue_tracks[index].duration_seconds);
        let shuffle_order = restore.queue_shuffle_order.filter(|order| {
            let mut sorted = order.clone();
            sorted.sort_unstable();
            sorted.into_iter().eq(0..restore.queue_tracks.len())
        });
        let mut queue = PlaybackQueue {
            playlist_id: restore.playlist_id,
            tracks: restore.queue_tracks,
            modified: restore.queue_modified,
            continuation: restore.queue_continuation,
            shuffle_order,
        };
        queue.set_shuffle(self.shuffle, Some(index));
        self.pending_restore = None;
        self.replace_queue(queue);
        Some((index, resume_at))
    }

    pub(super) fn track(&self) -> Option<&Track> {
        self.queue
            .as_ref()?
            .tracks
            .get(self.current_track?)
            .map(Arc::as_ref)
    }

    pub(super) fn set_shuffle(&mut self, enabled: bool) {
        self.shuffle = enabled;
        if let Some(queue) = &mut self.queue {
            let shuffled = queue.shuffle_order.is_some();
            queue.set_shuffle(enabled, self.current_track);
            if queue.shuffle_order.is_some() != shuffled {
                self.queue_version = self.queue_version.wrapping_add(1);
            }
        }
    }

    pub(super) fn next_track(&self, automatic: bool) -> Option<usize> {
        let index = self.current_track?;
        let queue = self.queue.as_ref()?;
        queue.tracks.get(index)?;
        if automatic && self.repeat_mode == RepeatMode::One {
            return Some(index);
        }
        let can_extend = queue
            .continuation
            .is_some_and(PersistedQueueContinuation::can_load_more);
        queue.adjacent_index(index, 1, self.repeat_mode == RepeatMode::All && !can_extend)
    }

    pub(super) fn previous_track(&self) -> Option<usize> {
        let index = self.current_track?;
        let queue = self.queue.as_ref()?;
        queue.tracks.get(index)?;
        if self.position >= Duration::from_secs(3) {
            return Some(index);
        }
        queue.adjacent_index(index, -1, self.repeat_mode == RepeatMode::All)
    }

    pub(super) fn duration(&self) -> Option<Duration> {
        self.track()
            .map(|track| Duration::from_secs(track.duration_seconds))
    }

    pub(super) fn is_advancing(&self) -> bool {
        self.started
            && self.load.track.is_none()
            && self.audio.as_deref().is_some_and(AudioPlayer::is_playing)
    }

    pub(super) fn snapshot(&mut self, account_id: u64) -> Option<PersistedPlayback> {
        let queue = self.queue.as_ref()?;
        let track = queue.tracks.get(self.current_track?)?;
        // 加载/停止时设备时钟可能仍属于上一音源；保存显式位置，不能用设备位置覆盖。
        let position = if self.load.track.is_some() || !self.started {
            self.position
        } else {
            self.audio
                .as_deref()
                .map(AudioPlayer::position)
                .unwrap_or(self.position)
        };
        self.position = position;
        Some(PersistedPlayback {
            account_id,
            playlist_id: queue.playlist_id.clone(),
            track_mid: track.mid.clone(),
            position_ms: position.as_millis().min(u64::MAX as u128) as u64,
            queue_tracks: queue.tracks.clone(),
            queue_modified: queue.modified,
            queue_continuation: queue.continuation,
            queue_shuffle_order: queue.shuffle_order.clone(),
        })
    }
}

#[derive(Default)]
pub(super) struct PlaybackLoad {
    pub(super) generation: u64,
    pub(super) xiaoyue_waiters: Vec<tokio::sync::oneshot::Sender<bool>>,
    presentation: Option<(Instant, tokio::sync::oneshot::Sender<()>)>,
    // 属于播放队列，不是当前页面表格中的行号。
    pub(super) track: Option<usize>,
    // 加载中再次切换音质时沿用原来的播放意图，此时不能从已停止的音频设备推断。
    pub(super) autoplay: bool,
}

impl PlaybackLoad {
    // 只使旧结果失效，不取消任务或清除加载标记。
    // 停止和退出需要先失效，再停止设备，最后清除加载标记。
    pub(super) fn invalidate(&mut self) -> u64 {
        self.xiaoyue_waiters.clear();
        self.presentation = None;
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    pub(super) fn wait_for_presentation(
        &mut self,
        now: Instant,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (ready, presented) = tokio::sync::oneshot::channel();
        self.presentation = Some((now + TRACK_PRESENTATION_TIMEOUT, ready));
        presented
    }

    pub(super) fn pending_presentation(&self) -> Option<(u64, Instant)> {
        self.presentation
            .as_ref()
            .map(|(deadline, _)| (self.generation, *deadline))
    }

    pub(super) fn present(&mut self, generation: u64) {
        if self.is_current(generation)
            && let Some((_, ready)) = self.presentation.take()
        {
            let _ = ready.send(());
        }
    }

    pub(super) fn clear(&mut self) {
        self.xiaoyue_waiters.clear();
        // 保留版本，不能用 Default 重置；重新登录后的新请求仍须排除退出前的结果。
        self.track = None;
        self.autoplay = false;
    }
}

#[derive(Clone)]
pub(super) struct PlaybackLocation {
    pub(super) track_mid: String,
    pub(super) quality: Quality,
    pub(super) options: Vec<PlaybackOption>,
}

async fn prepare_playback_option(
    audio_cache: &AudioCache,
    option: &PlaybackOption,
    track: &Track,
) -> anyhow::Result<PreparedStream> {
    let urls = option.urls().map(str::to_owned).collect::<Vec<_>>();
    if option.encrypted {
        let ekey = option.ekey.as_deref().context("QQ 音乐加密音源缺少 ekey")?;
        audio_cache
            .prepare_encrypted(urls, ekey, track, option.quality)
            .await
    } else {
        audio_cache
            .prepare_with_fallbacks(urls, track, option.quality)
            .await
    }
}

enum PlaybackLoadEvent {
    ResolvingOptions,
    Options(Vec<Quality>),
    LyricsTrackResolved(Track),
    Finished(anyhow::Result<(PreparedPlayback, PlaybackLocation, Vec<Quality>)>),
}

// 只准备音源，不读取或修改界面状态；返回后仍由 GPUI 接收端检查播放版本。
async fn prepare_qq_playback_stream(
    audio_cache: &AudioCache,
    client: &ProtocolClient,
    credential: &CredentialSession,
    track: &Track,
    desired_quality: Quality,
    reused_options: Option<Vec<PlaybackOption>>,
    sender: &mpsc::Sender<PlaybackLoadEvent>,
) -> anyhow::Result<(PreparedStream, PlaybackLocation, Vec<Quality>)> {
    // 旧地址可能已过期；复用失败后重新解析音源，再尝试当前可用的音质。
    let reused_stream = if let Some(options) = reused_options
        && let Some(option) = options
            .iter()
            .find(|option| option.quality == desired_quality)
    {
        prepare_playback_option(audio_cache, option, track)
            .await
            .ok()
            .map(|stream| {
                (
                    desired_quality,
                    stream,
                    options.iter().map(|option| option.quality).collect(),
                    options,
                )
            })
    } else {
        None
    };
    let (quality, stream, available_qualities, options) = match reused_stream {
        Some(reused) => reused,
        None => {
            let _ = sender.send(PlaybackLoadEvent::ResolvingOptions).await;
            let options = client.playback_options(credential, track).await?;
            let mut available_qualities = options
                .iter()
                .map(|option| option.quality)
                .collect::<Vec<_>>();
            let _ = sender
                .send(PlaybackLoadEvent::Options(available_qualities.clone()))
                .await;
            let candidates = Quality::fallback_order(&available_qualities, desired_quality);
            let mut prepared = None;
            let mut last_error = None;
            for quality in candidates {
                let Some(option) = options.iter().find(|option| option.quality == quality) else {
                    continue;
                };
                let stream_result = prepare_playback_option(audio_cache, option, track).await;
                match stream_result {
                    Ok(stream) => {
                        prepared = Some((quality, stream));
                        break;
                    }
                    Err(error) => {
                        available_qualities.retain(|candidate| *candidate != quality);
                        last_error = Some(error.context(format!(
                            "“{}”的{}音源不可用",
                            track.title,
                            quality.label()
                        )));
                    }
                }
            }
            let (quality, stream) = prepared.ok_or_else(|| {
                last_error.unwrap_or_else(|| anyhow::anyhow!("QQ 音乐没有返回当前账号可播放的音质"))
            })?;
            (quality, stream, available_qualities, options)
        }
    };
    Ok((
        stream,
        PlaybackLocation {
            track_mid: track.mid.clone(),
            quality,
            options,
        },
        available_qualities,
    ))
}

fn match_itunes_qq_track(itunes: &Track, candidates: &[Track]) -> Option<Track> {
    candidates
        .iter()
        .filter(|candidate| {
            let platform = candidate.source_platform.trim();
            platform.is_empty() || platform == "qq"
        })
        .filter(|candidate| strict_recording_match(itunes, candidate))
        .min_by_key(|candidate| itunes.duration_seconds.abs_diff(candidate.duration_seconds))
        .cloned()
}

async fn search_netease_track(track: &Track) -> anyhow::Result<Option<Track>> {
    static CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
            reqwest::Client::builder()
                .no_proxy()
                .dns_resolver(Arc::new(crate::source::PublicDns))
                .connect_timeout(Duration::from_secs(4))
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::limited(2))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("网易云音乐搜索客户端不可用：{error}"))?;
    let query = format!("{} {}", track.title.trim(), track.artists.trim());
    let response = client
        .get("https://music.163.com/api/cloudsearch/pc")
        .query(&[
            ("s", query.as_str()),
            ("type", "1"),
            ("offset", "0"),
            ("limit", "20"),
        ])
        .header("Referer", "https://music.163.com/")
        .header(
            "User-Agent",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120 Safari/537.36",
        )
        .send()
        .await
        .context("网易云音乐公开搜索请求失败")?;
    anyhow::ensure!(
        response.status().is_success(),
        "网易云音乐公开搜索返回 HTTP {}",
        response.status()
    );
    let value: serde_json::Value = response
        .json()
        .await
        .context("网易云音乐搜索结果格式无效")?;
    let songs = value
        .pointer("/result/songs")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut matches = Vec::new();
    for song in songs {
        let Some(id) = song.get("id").and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        }) else {
            continue;
        };
        let Some(title) = song
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
        else {
            continue;
        };
        let artists = song
            .get("ar")
            .or_else(|| song.get("artists"))
            .and_then(serde_json::Value::as_array)
            .map(|artists| {
                artists
                    .iter()
                    .filter_map(|artist| artist.get("name").and_then(serde_json::Value::as_str))
                    .filter(|name| !name.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        if artists.is_empty() {
            continue;
        }
        let Some(duration_ms) = song.get("dt").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let album = song
            .get("al")
            .and_then(|album| album.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let cover_url = song
            .get("al")
            .and_then(|album| album.get("picUrl"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let candidate = Track {
            source_platform: "wy".to_owned(),
            source_label: "网易云音乐".to_owned(),
            alternatives: Vec::new(),
            song_id: Some(id),
            song_type: 0,
            mid: id.to_string(),
            media_mid: None,
            standard_size_bytes: None,
            high_size_bytes: None,
            lossless_size_bytes: None,
            hi_res_size_bytes: None,
            atmos_stereo_size_bytes: None,
            atmos_surround_size_bytes: None,
            master_size_bytes: None,
            title: title.to_owned(),
            artists,
            artist_details: Vec::new(),
            album,
            album_mid: String::new(),
            cover_url,
            duration_seconds: duration_ms / 1000,
        };
        if strict_recording_match(track, &candidate) {
            matches.push(candidate);
        }
    }
    Ok(matches
        .into_iter()
        .min_by_key(|candidate| track.duration_seconds.abs_diff(candidate.duration_seconds)))
}

async fn resolve_playable_track(
    client: Option<&ProtocolClient>,
    track: &Track,
    candidates: &[Track],
) -> anyhow::Result<Track> {
    let platform = if track.source_platform.trim().is_empty() {
        "qq"
    } else {
        track.source_platform.trim()
    };
    if platform == "qq" {
        return Ok(track.clone());
    }
    if platform != "itunes" {
        let label = if track.source_label.trim().is_empty() {
            platform
        } else {
            track.source_label.trim()
        };
        anyhow::bail!(
            "“{}”来自 {label} 目录，仅保存歌单引用与元数据，尚未接入可验证的播放音源；不会下载音频或同名替换",
            track.title
        );
    }
    if let Some(matched) = match_itunes_qq_track(track, candidates) {
        return Ok(matched);
    }
    let query = format!("{} {}", track.title.trim(), track.artists.trim());
    let qq_detail = match client {
        Some(client) => match client.search_songs(None, &query, 0, 20).await {
            Ok(page) => match match_itunes_qq_track(track, &page.items) {
                Some(matched) => return Ok(matched),
                None => "QQ 音乐搜索结果中没有同名同歌手版本".to_owned(),
            },
            Err(error) => format!("QQ 音乐匿名搜索失败：{error:#}"),
        },
        None => "QQ 音乐客户端不可用，无法进行匿名搜索".to_owned(),
    };
    match search_netease_track(track).await {
        Ok(Some(matched)) => Ok(matched),
        Ok(None) => anyhow::bail!(
            "未找到与“{}”（{}）同名同歌手的可播版本，不会用其他曲目替代（{}；网易云音乐公开搜索亦无同名同歌手版本）",
            track.title,
            track.artists,
            qq_detail
        ),
        Err(error) => anyhow::bail!(
            "未找到与“{}”（{}）同名同歌手的可播版本，不会用其他曲目替代（{}；网易云音乐公开搜索失败：{error:#}）",
            track.title,
            track.artists,
            qq_detail
        ),
    }
}

fn format_script_failure(name: &str, reason: &str) -> String {
    let reason = sanitize_log_text(reason);
    let reason = reason.chars().take(180).collect::<String>();
    format!("{name}：{reason}")
}

fn summarize_script_failures(failures: &[String]) -> String {
    let mut summary = failures
        .iter()
        .take(2)
        .cloned()
        .collect::<Vec<_>>()
        .join("；");
    if failures.len() > 2 {
        summary.push_str(&format!("；另有 {} 个音源失败", failures.len() - 2));
    }
    summary
}

// 只准备音源，不读取或修改界面状态；返回后仍由 GPUI 接收端检查播放版本。
async fn prepare_playback_stream(
    audio_cache: &AudioCache,
    client: Option<&ProtocolClient>,
    credential: Option<&CredentialSession>,
    track: &Track,
    desired_quality: Quality,
    source_scripts: &[SourceScript],
    candidates: &[Track],
    reused_options: Option<Vec<PlaybackOption>>,
    sender: &mpsc::Sender<PlaybackLoadEvent>,
) -> anyhow::Result<(PreparedStream, PlaybackLocation, Vec<Quality>)> {
    let platform = if track.source_platform.trim().is_empty() {
        "qq"
    } else {
        track.source_platform.trim()
    };
    let enabled_scripts = source_scripts
        .iter()
        .filter(|script| script.enabled)
        .cloned()
        .collect::<Vec<_>>();
    let playback_track = if platform == "qq" {
        track.clone()
    } else {
        if platform == "itunes" && enabled_scripts.is_empty() {
            anyhow::bail!(
                "Apple iTunes 曲目“{}”尚未启用支持取链的 LX 三方音源；请先启用音源或登录 QQ 音乐",
                track.title
            );
        }
        let resolved = resolve_playable_track(client, track, candidates).await?;
        if platform == "itunes" {
            let _ = sender
                .send(PlaybackLoadEvent::LyricsTrackResolved(resolved.clone()))
                .await;
        }
        resolved
    };
    let mut qq_error = None;
    if platform == "qq" {
        match (credential, client) {
            (Some(credential), Some(client)) => {
                match prepare_qq_playback_stream(
                    audio_cache,
                    client,
                    credential,
                    &playback_track,
                    desired_quality,
                    reused_options,
                    sender,
                )
                .await
                {
                    Ok(result) => return Ok(result),
                    Err(error) => {
                        qq_error = Some(error);
                        let _ = sender.send(PlaybackLoadEvent::Options(Vec::new())).await;
                    }
                }
            }
            (Some(_), None) => {
                qq_error = Some(anyhow::anyhow!(
                    "QQ 音乐客户端不可用，无法回退到 QQ 音乐播放"
                ));
            }
            (None, _) => {}
        }
    }
    if enabled_scripts.is_empty() {
        if let Some(error) = qq_error {
            return Err(error);
        }
        anyhow::bail!(
            "未登录 QQ 音乐，且没有已启用的 LX 三方音源；请启用受支持的 LX 音源或登录 QQ 音乐"
        );
    }

    let mut pending = enabled_scripts.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut race_cancel = CancellationToken::new();
    let mut failures = Vec::new();
    loop {
        while in_flight.len() < 2 {
            let Some(script) = pending.next() else {
                break;
            };
            let cancel = race_cancel.clone();
            let script_name = script.name.clone();
            let fetch_track = playback_track.clone();
            in_flight.push(
                async move {
                    let result =
                        fetch_playback_cancellable(&script, &fetch_track, desired_quality, cancel)
                            .await;
                    (script_name, result)
                }
                .boxed(),
            );
        }
        let Some((script_name, result)) = in_flight.next().await else {
            break;
        };
        let script_playback = match result {
            Ok(playback) => playback,
            Err(error) => {
                log_script_error(script_name.as_str(), "取链", &error);
                failures.push(format_script_failure(
                    script_name.as_str(),
                    &format!("{error:#}"),
                ));
                continue;
            }
        };
        // 已有音源取链成功，立即取消同批其他脚本，避免继续等待或重复下载。
        race_cancel.cancel();
        in_flight = FuturesUnordered::new();
        let option = PlaybackOption {
            quality: script_playback.quality,
            url: script_playback.url,
            fallback_urls: Vec::new(),
            encrypted: false,
            ekey: None,
        };
        match prepare_playback_option(audio_cache, &option, track).await {
            Ok(stream) => {
                let _ = sender
                    .send(PlaybackLoadEvent::Options(
                        script_playback.available_qualities.clone(),
                    ))
                    .await;
                return Ok((
                    stream,
                    PlaybackLocation {
                        track_mid: track.mid.clone(),
                        quality: script_playback.quality,
                        options: Vec::new(),
                    },
                    script_playback.available_qualities,
                ));
            }
            Err(error) => {
                log_script_error(script_name.as_str(), "音频流准备", &error);
                failures.push(format_script_failure(
                    script_name.as_str(),
                    &format!("已取到链接，但音频流下载或解码失败：{error:#}"),
                ));
                race_cancel = CancellationToken::new();
            }
        }
    }

    let summary = summarize_script_failures(&failures);
    if let Some(error) = qq_error {
        return Err(error.context(format!("已启用的 LX 音源回退也失败（{summary}）")));
    }
    if platform == "itunes" {
        anyhow::bail!(
            "Apple iTunes 曲目“{}”已匹配到可播放平台，但已启用的 {} 个 LX 音源均未能取链或下载音频（{}）；请更换可用音源或登录 QQ 音乐",
            track.title,
            failures.len(),
            summary
        );
    }
    anyhow::bail!(
        "未登录 QQ 音乐，已启用的 {} 个 LX 音源未能取链或下载音频（{}）；请更换可用音源或登录 QQ 音乐",
        failures.len(),
        summary
    );
}

impl Playback {
    pub(super) fn start_playback(
        &mut self,
        index: usize,
        resume_at: Duration,
        requested_quality: Option<Quality>,
        autoplay: bool,
        cx: &mut Context<Self>,
    ) {
        self.start_playback_with_candidates(index, resume_at, requested_quality, autoplay, &[], cx);
    }

    pub(super) fn start_playback_with_candidates(
        &mut self,
        index: usize,
        resume_at: Duration,
        requested_quality: Option<Quality>,
        autoplay: bool,
        candidates: &[Track],
        cx: &mut Context<Self>,
    ) {
        let credential = self.account.read(cx).credential.clone();
        let Some(track) = self
            .state
            .queue
            .as_ref()
            .and_then(|queue| queue.tracks.get(index))
            .cloned()
        else {
            return;
        };
        let Some(audio_cache) = self.audio_cache.clone() else {
            self.notify_error("音频缓存不可用，无法创建播放流", cx);
            cx.notify();
            return;
        };
        let Some(audio) = &self.state.audio else {
            self.notify_error("没有可用的音频输出设备", cx);
            cx.notify();
            return;
        };
        let client = self.protocol_client.clone();
        let platform = if track.source_platform.trim().is_empty() {
            "qq"
        } else {
            track.source_platform.trim()
        };
        if platform != "qq" && platform != "itunes" {
            let label = if track.source_label.trim().is_empty() {
                platform
            } else {
                track.source_label.trim()
            };
            self.notify_error(
                format!(
                    "“{}”来自 {label} 目录，仅保存歌单引用与元数据，尚未接入可验证的播放音源；不会下载音频或同名替换",
                    track.title
                ),
                cx,
            );
            cx.notify();
            return;
        }

        let (desired_quality, source_scripts) = {
            let settings = &self.preferences.read(cx).settings;
            (
                requested_quality.unwrap_or(settings.playback_quality),
                settings.source_scripts.clone(),
            )
        };
        let same_track = (self.state.current_track == Some(index)
            && self.state.load.track.is_some())
            || self
                .state
                .location
                .as_ref()
                .is_some_and(|location| location.track_mid == track.mid);
        if !same_track {
            self.state.available_qualities.clear();
            cx.emit(PlaybackEvent::CloseQualityMenu);
        }
        let reused_options = self
            .state
            .location
            .as_ref()
            .filter(|location| location.track_mid == track.mid)
            .map(|location| location.options.clone());

        audio.stop();
        let current_is_same_track = self
            .state
            .track()
            .is_some_and(|current| current.mid == track.mid);
        let playback = cx.weak_entity();
        if platform == "qq" {
            self.lyrics.update(cx, |lyrics, cx| {
                lyrics.ensure_track_lyrics(
                    client.clone(),
                    credential.clone(),
                    track.as_ref().clone(),
                    None,
                    current_is_same_track,
                    playback.clone(),
                    cx,
                );
            });
        }
        let generation = self.state.load.invalidate();
        let presentation = self.state.load.wait_for_presentation(Instant::now());
        self.state.current_track = Some(index);
        self.state.set_shuffle(self.state.shuffle);
        self.state.load.track = Some(index);
        self.state.load.autoplay = autoplay;
        self.state.started = false;
        self.wake_playback_tick();
        self.state.position = resume_at;
        cx.emit(PlaybackEvent::TrackStarted {
            mid: track.mid.clone(),
            duration: Duration::from_secs(track.duration_seconds),
            position: resume_at,
            same_track,
            generation,
        });
        self.state.waiting_for_recommendation = false;
        self.persist_current_playback(cx);

        #[cfg(target_os = "linux")]
        self.sync_mpris(!same_track && !resume_at.is_zero(), cx);
        #[cfg(target_os = "linux")]
        self.sync_inhibit();
        cx.notify();
        self.maybe_load_queue_recommendations(false, cx);

        let track_title = track.title.clone();
        let candidate_tracks = candidates.to_vec();
        let lyrics_track = track.as_ref().clone();
        let lyrics_playback = playback;
        let (sender, mut receiver) = mpsc::channel(1);
        // 丢弃 Tokio JoinHandle 会让任务继续运行。即使界面已离开，缓存准备仍可完成；
        // 通道关闭只表示结果无人接收，不能因此改变已启动任务的执行路径。
        drop(RUNTIME.spawn(async move {
            let result = async {
                let (stream, location, available_qualities) = prepare_playback_stream(
                    &audio_cache,
                    client.as_ref(),
                    credential.as_ref(),
                    &track,
                    desired_quality,
                    &source_scripts,
                    &candidate_tracks,
                    reused_options,
                    &sender,
                )
                .await?;
                let playback =
                    tokio::task::spawn_blocking(move || PreparedPlayback::new(stream, resume_at))
                        .await
                        .context("音频解码准备任务异常退出")??;
                Ok::<_, anyhow::Error>((playback, location, available_qualities))
            }
            .await;
            let _ = sender.send(PlaybackLoadEvent::Finished(result)).await;
        }));

        cx.spawn(async move |this, cx| {
            let mut presentation = Some(presentation);
            while let Some(event) = receiver.recv().await {
                let finished = matches!(&event, PlaybackLoadEvent::Finished(_));
                if finished
                    && let Some(presented) = presentation.take()
                    && presented.await.is_err()
                {
                    break;
                }
                let seeked = matches!(&event, PlaybackLoadEvent::Finished(Ok(_)));
                let _ = this.update(cx, |this, cx| {
                    // 切歌、切音质或停止后，旧任务仍可能发来结果；不能据此替换当前音源。
                    if !this.state.load.is_current(generation) {
                        return;
                    }
                    match event {
                        // 保留有界通道中的事件，以及下方的列表同步和界面通知。
                        PlaybackLoadEvent::ResolvingOptions => {}
                        PlaybackLoadEvent::Options(available_qualities) => {
                            this.state.available_qualities = available_qualities;
                        }
                        PlaybackLoadEvent::LyricsTrackResolved(resolved) => {
                            this.handle_lyrics_track_resolved(
                                generation,
                                &lyrics_track,
                                current_is_same_track,
                                resolved,
                                lyrics_playback.clone(),
                                cx,
                            );
                        }
                        PlaybackLoadEvent::Finished(result) => {
                            let waiters = std::mem::take(&mut this.state.load.xiaoyue_waiters);
                            let autoplay = this.state.load.autoplay;
                            this.state.load.clear();
                            let playback_result = match result {
                                Ok((playback, location, available_qualities)) => {
                                    let quality = location.quality;
                                    this.state.location = Some(location);
                                    this.state.active_quality = quality;
                                    this.state.available_qualities = available_qualities;
                                    this.state
                                        .audio
                                        .as_ref()
                                        .context("音频输出设备不可用")
                                        .and_then(|audio| audio.replace(playback, autoplay))
                                        .map_err(|error| {
                                            format!("播放歌曲“{}”失败：{error:#}", track_title)
                                        })
                                }
                                Err(error) => {
                                    Err(format!("获取歌曲“{}”失败：{error:#}", track_title))
                                }
                            };
                            for waiter in waiters {
                                let _ = waiter.send(playback_result.is_ok());
                            }
                            match playback_result {
                                Ok(()) => {
                                    if let Some(audio) = &this.state.audio {
                                        audio.set_volume(this.preferences.read(cx).settings.volume);
                                    }
                                    this.state.started = true;
                                    this.wake_playback_tick();
                                }
                                Err(error) => {
                                    // 源不可用/未登录/无音源时保留当前队列位置，避免继续自动跳歌形成循环。
                                    this.notify_error(error, cx);
                                }
                            }
                        }
                    }

                    #[cfg(target_os = "linux")]
                    if finished {
                        this.sync_mpris(seeked, cx);
                        this.sync_inhibit();
                    }
                    cx.notify();
                });
                if finished {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn handle_lyrics_track_resolved(
        &mut self,
        generation: u64,
        queue_track: &Track,
        current_is_same_track: bool,
        resolved: Track,
        playback: WeakEntity<Playback>,
        cx: &mut Context<Self>,
    ) {
        if !self.state.load.is_current(generation) {
            return;
        }
        let client = self.protocol_client.clone();
        let credential = self.account.read(cx).credential.clone();
        self.lyrics.update(cx, |lyrics, cx| {
            lyrics.ensure_track_lyrics(
                client,
                credential,
                queue_track.clone(),
                Some(resolved),
                current_is_same_track,
                playback,
                cx,
            );
        });
    }

    pub(super) fn toggle_playback(&mut self, cx: &mut Context<Self>) {
        if self.state.load.track.is_some() {
            return;
        }
        let Some(index) = self.state.current_track else {
            cx.emit(PlaybackEvent::PlayBrowsedTrack);
            return;
        };
        let Some(audio) = &self.state.audio else {
            return;
        };
        if !self.state.started || audio.is_empty() {
            self.start_playback(index, Duration::ZERO, None, true, cx);
            return;
        }
        audio.toggle();
        self.wake_playback_tick();
        self.persist_current_playback(cx);

        #[cfg(target_os = "linux")]
        self.sync_mpris(false, cx);
        #[cfg(target_os = "linux")]
        self.sync_inhibit();
        cx.notify();
    }

    pub(super) fn play(&mut self, cx: &mut Context<Self>) {
        if self.state.load.track.is_some() {
            return;
        }
        let Some(index) = self.state.current_track else {
            cx.emit(PlaybackEvent::PlayBrowsedTrack);
            return;
        };
        let Some(audio) = &self.state.audio else {
            return;
        };
        if !self.state.started || audio.is_empty() {
            self.start_playback(index, Duration::ZERO, None, true, cx);
        } else if !audio.is_playing() {
            self.toggle_playback(cx);
        }
    }

    pub(super) fn pause_playback(&mut self, cx: &mut Context<Self>) {
        if self.state.load.track.is_none()
            && self
                .state
                .audio
                .as_deref()
                .is_some_and(AudioPlayer::is_playing)
        {
            self.toggle_playback(cx);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn stop_playback(&mut self, cx: &mut Context<Self>) {
        if self.state.current_track.is_none() {
            return;
        }
        self.state.load.invalidate();
        if let Some(audio) = &self.state.audio {
            audio.stop();
        }
        self.state.load.clear();
        self.state.started = false;
        self.wake_playback_tick();
        self.state.position = Duration::ZERO;
        cx.emit(PlaybackEvent::Stopped);
        self.persist_current_playback(cx);

        self.sync_mpris(false, cx);
        self.sync_inhibit();
        cx.notify();
    }

    pub(super) fn seek_to(&mut self, target: Duration, cx: &mut Context<Self>) {
        let Some(index) = self.state.current_track else {
            return;
        };
        let target = self
            .state
            .duration()
            .map_or(target, |duration| target.min(duration));
        let autoplay = self
            .state
            .audio
            .as_deref()
            .is_some_and(AudioPlayer::is_playing);
        self.start_playback(index, target, Some(self.state.active_quality), autoplay, cx);
        #[cfg(target_os = "linux")]
        self.sync_mpris(true, cx);
        #[cfg(target_os = "linux")]
        self.sync_inhibit();
    }

    #[cfg(target_os = "linux")]
    pub(super) fn seek_by(&mut self, offset_micros: i64, cx: &mut Context<Self>) {
        if self.state.load.track.is_some() || !self.state.started {
            return;
        }
        let Some(duration) = self.state.duration() else {
            return;
        };
        let position = self
            .state
            .audio
            .as_deref()
            .map(AudioPlayer::position)
            .unwrap_or(self.state.position);
        let target_micros = duration_micros(position) as i128 + offset_micros as i128;
        let target_micros = target_micros.clamp(0, i64::MAX as i128) as i64;
        if target_micros >= duration_micros(duration) {
            self.play_next(false, cx);
        } else {
            self.seek_to(Duration::from_micros(target_micros as u64), cx);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn set_mpris_position(
        &mut self,
        track_id: &str,
        position_micros: i64,
        cx: &mut Context<Self>,
    ) {
        if self.state.load.track.is_some() || !self.state.started {
            return;
        }
        let Some(track) = self.state.track() else {
            return;
        };
        if track_id != mpris_track_id(&track.mid) || position_micros < 0 {
            return;
        }
        let duration_micros = track
            .duration_seconds
            .saturating_mul(1_000_000)
            .min(i64::MAX as u64) as i64;
        if position_micros >= duration_micros {
            return;
        }
        self.seek_to(Duration::from_micros(position_micros as u64), cx);
    }

    pub(super) fn play_previous(&mut self, cx: &mut Context<Self>) {
        let Some(previous) = self.state.previous_track() else {
            return;
        };
        if self.state.position >= Duration::from_secs(3) {
            self.seek_to(Duration::ZERO, cx);
            return;
        }
        self.start_playback(previous, Duration::ZERO, None, true, cx);
    }

    pub(super) fn play_next(&mut self, automatic: bool, cx: &mut Context<Self>) {
        if self.state.current_track.is_none() {
            return;
        }
        let continuation = self
            .state
            .queue
            .as_ref()
            .and_then(|queue| queue.continuation);
        let can_extend = continuation.is_some_and(PersistedQueueContinuation::can_load_more);
        if let Some(next) = self.state.next_track(automatic) {
            self.start_playback(next, Duration::ZERO, None, true, cx);
            return;
        }

        self.state.load.invalidate();
        if let Some(audio) = &self.state.audio {
            audio.stop();
        }
        self.state.load.clear();
        self.state.started = false;
        self.wake_playback_tick();
        if can_extend {
            self.state.waiting_for_recommendation = true;
            self.maybe_load_queue_recommendations(true, cx);
        } else {
            self.state.position = self.state.duration().unwrap_or_default();
        }
        self.persist_current_playback(cx);
        #[cfg(target_os = "linux")]
        self.sync_mpris(false, cx);
        #[cfg(target_os = "linux")]
        self.sync_inhibit();
        cx.notify();
    }

    pub(super) fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.preferences.update(cx, |preferences, cx| {
            preferences.settings.volume = volume.clamp(0., 1.);
            if preferences.settings.volume > 0. {
                preferences.settings.last_nonzero_volume = preferences.settings.volume;
            }
            cx.notify();
        });
        if let Some(audio) = &self.state.audio {
            audio.set_volume(self.preferences.read(cx).settings.volume);
        }
        #[cfg(target_os = "linux")]
        self.sync_mpris(false, cx);
        cx.notify();
    }

    pub(super) fn set_playback_quality(&mut self, quality: Quality, cx: &mut Context<Self>) {
        if !self.state.available_qualities.contains(&quality) {
            return;
        }
        cx.emit(PlaybackEvent::CloseQualityMenu);
        if self.preferences.read(cx).settings.playback_quality != quality {
            self.preferences.update(cx, |preferences, cx| {
                preferences.settings.playback_quality = quality;
                cx.notify();
            });
            self.preferences.read(cx).save();
        }
        if self.state.active_quality == quality {
            cx.notify();
            return;
        }
        let Some(index) = self.state.current_track else {
            cx.notify();
            return;
        };
        let loading = self.state.load.track.is_some();
        let autoplay = if loading {
            self.state.load.autoplay
        } else {
            self.state
                .audio
                .as_deref()
                .is_some_and(AudioPlayer::is_playing)
        };
        let resume_at = if loading {
            self.state.position
        } else {
            self.state
                .audio
                .as_deref()
                .map(AudioPlayer::position)
                .unwrap_or(self.state.position)
        };
        self.start_playback(index, resume_at, Some(quality), autoplay, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(platform: &str, mid: &str, title: &str, artists: &str, duration: u64) -> Track {
        Track {
            source_platform: platform.to_owned(),
            source_label: platform.to_owned(),
            alternatives: Vec::new(),
            song_id: None,
            song_type: 0,
            mid: mid.to_owned(),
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
    fn test_itunes_qq_match_requires_same_title_artist_and_version() {
        let itunes = track("itunes", "itunes:1", "黑色幽默", "周杰伦", 283);
        let candidates = vec![
            track("qq", "qq-other-artist", "黑色幽默", "其他歌手", 283),
            track("qq", "qq-live", "黑色幽默 (Live)", "周杰伦", 283),
            track("qq", "qq-duration", "黑色幽默", "周杰伦", 200),
            track("qq", "qq-match", "黑色幽默", "周杰伦", 284),
        ];
        let matched = match_itunes_qq_track(&itunes, &candidates).unwrap();
        assert_eq!(matched.mid, "qq-match");
    }
}
