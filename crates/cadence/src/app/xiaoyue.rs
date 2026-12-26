use std::sync::Arc;
use std::time::Duration;

use cadence_api::{
    CredentialSession, PlaylistPage, ProtocolClient, Track, UserPlaylist, UserPlaylistId,
};
use gpui::{App, Entity};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::CadenceView;
use super::music_transfer::execute_transfer;
use super::navigation::lock_resource;
use super::playback::{Playback, PlaybackEvent};
use super::playlists::{PlaylistPageKey, request_playlist_page};
use super::queue::{PlaybackQueue, insert_external_track_after_current};
use crate::runtime::RUNTIME;
use crate::settings::RepeatMode;
use crate::singleflight::SingleFlight;
use crate::xiaoyue::{ApiError, ApiResult, Command, Mode, Service, TrackSelection};

impl CadenceView {
    pub(crate) fn start_xiaoyue(view: &Entity<Self>, cx: &mut App) {
        let (service, mut jobs) = Service::start();
        let mut service = Some(service);
        cx.on_app_quit(move |_| {
            drop(service.take());
            async {}
        })
        .detach();

        let view = view.downgrade();
        cx.spawn(async move |cx| {
            while let Some((command, reply)) = jobs.recv().await {
                let Some(view) = view.upgrade() else { break };
                if reply.is_closed() {
                    continue;
                }
                cx.spawn(async move |cx| {
                    let mut reply = reply;
                    let result = tokio::select! {
                        _ = reply.closed() => return,
                        result = execute(command, &view, cx) => result,
                    };
                    let _ = reply.send(result);
                })
                .detach();
            }
        })
        .detach();
    }
}

async fn execute(
    command: Command,
    view: &Entity<CadenceView>,
    cx: &mut gpui::AsyncApp,
) -> ApiResult {
    if matches!(
        &command,
        Command::TransferCapabilities
            | Command::TransferStatus { .. }
            | Command::TransferImport { .. }
            | Command::TransferPreview { .. }
            | Command::TransferConfirm { .. }
    ) {
        return execute_transfer(command, view, cx).await;
    }
    let playback = cx.update(|cx| view.read(cx).playback.clone());
    let command = match command {
        Command::Status => return cx.update(|cx| Ok(status(view, cx))),
        Command::Lyrics => return cx.update(|cx| Ok(lyrics(playback.read(cx), cx))),
        command => command,
    };

    match command {
        Command::Playlists
        | Command::PlaylistTracks(_)
        | Command::Search { .. }
        | Command::PlayTrack(_)
        | Command::Queue { .. } => {
            let library = cx.update(|cx| Library::new(playback.read(cx), cx))?;
            let account = library.account;
            let cached_track = match &command {
                Command::PlayTrack(TrackSelection::Track(id))
                | Command::Queue { track_id: id, .. } => cx.update(|cx| find_track(view, id, cx)),
                _ => None,
            };
            let task = RUNTIME.spawn(async move { library.resolve(command, cached_track).await });
            let mut task = tokio_util::task::AbortOnDropHandle::new(task);
            let resolved = (&mut task)
                .await
                .map_err(|_| ApiError::unavailable("QQ 音乐请求已中断"))??;
            cx.update(|cx| {
                if playback.read(cx).account.read(cx).id() != account {
                    return Err(ApiError::unavailable("QQ 音乐账号已切换，请重试"));
                }
                Ok(())
            })?;
            match resolved {
                Resolved::Data(data) => return Ok(data),
                Resolved::Play {
                    playlist,
                    tracks,
                    index,
                } => {
                    cx.update(|cx| {
                        playback.update(cx, |playback, cx| {
                            check_playback(playback, cx)?;
                            let name = playlist.title.clone();
                            playback.replace_playback_queue(playlist, tracks, false, None, cx);
                            playback.state.xiaoyue_queue_name = Some(name);
                            playback.start_playback(index, Duration::ZERO, None, true, cx);
                            Ok(())
                        })
                    })?;
                }
                Resolved::Queue { track, next } => {
                    return cx.update(|cx| {
                        playback.update(cx, |playback, cx| queue_track(playback, track, next, cx));
                        Ok(status(view, cx))
                    });
                }
            }
        }
        command => {
            let wait = cx.update(|cx| {
                playback.update(cx, |playback, cx| {
                    let wait = match command {
                        Command::Play => {
                            check_playback(playback, cx)?;
                            if playback.state.load.track.is_some() {
                                playback.state.load.autoplay = true;
                                return Ok(true);
                            }
                            let first_queued = playback.state.queue.as_ref().and_then(|queue| {
                                if playback.state.current_track.is_some() || queue.tracks.is_empty()
                                {
                                    None
                                } else {
                                    Some(queue.shuffle_order.as_ref().map_or(0, |order| order[0]))
                                }
                            });
                            if let Some(index) = first_queued {
                                playback.start_playback(index, Duration::ZERO, None, true, cx);
                            } else {
                                playback.play(cx);
                            }
                            true
                        }
                        Command::Pause => {
                            if playback.state.load.track.is_some() {
                                playback.state.load.autoplay = false;
                            } else {
                                playback.pause_playback(cx);
                            }
                            false
                        }
                        Command::Next => {
                            if playback.state.next_track(false).is_some() {
                                check_playback(playback, cx)?;
                            }
                            playback.play_next(false, cx);
                            true
                        }
                        Command::Prev => {
                            if playback.state.previous_track().is_some() {
                                check_playback(playback, cx)?;
                            }
                            playback.play_previous(cx);
                            true
                        }
                        Command::Seek(seconds) => {
                            if playback.state.current_track.is_none() {
                                return Err(ApiError::bad("当前没有可调整进度的歌曲"));
                            }
                            check_playback(playback, cx)?;
                            let position = Duration::try_from_secs_f64(seconds)
                                .map_err(|_| ApiError::bad("无效的播放进度"))?;
                            playback.seek_to(position, cx);
                            true
                        }
                        Command::Volume(volume) => {
                            cx.emit(PlaybackEvent::VolumeChanged(volume));
                            playback.set_volume(volume, cx);
                            playback
                                .preferences
                                .update(cx, |preferences, _| preferences.save());
                            false
                        }
                        Command::Mode(mode) => {
                            playback.state.repeat_mode = match mode {
                                Mode::Sequence | Mode::Shuffle => RepeatMode::Off,
                                Mode::RepeatOne => RepeatMode::One,
                                Mode::RepeatAll => RepeatMode::All,
                            };
                            playback.state.set_shuffle(matches!(mode, Mode::Shuffle));
                            playback.persist_playback_options(cx);
                            #[cfg(target_os = "linux")]
                            playback.sync_mpris(false, cx);
                            cx.notify();
                            false
                        }
                        _ => unreachable!(),
                    };
                    Ok(wait)
                })
            })?;
            if !wait {
                return cx.update(|cx| Ok(status(view, cx)));
            }
        }
    }

    // /play may select a browsed track via an event emitted during the first update.
    let pending = cx.update(|cx| {
        playback.update(cx, |playback, _| {
            let load = &mut playback.state.load;
            load.track?;
            let (sender, receiver) = oneshot::channel();
            load.xiaoyue_waiters.retain(|waiter| !waiter.is_closed());
            load.xiaoyue_waiters.push(sender);
            Some((
                load.generation,
                receiver,
                playback.state.track().map(|track| track.title.clone()),
            ))
        })
    });
    let superseded = || {
        ApiError(
            hyper::StatusCode::CONFLICT,
            "播放操作已被新的操作替换".into(),
        )
    };
    if let Some((generation, result, title)) = pending {
        if !result.await.map_err(|_| superseded())? {
            return Err(ApiError::upstream(format!(
                "无法播放歌曲“{}”；可能受版权限制，或音源不可用",
                title.as_deref().unwrap_or("未知歌曲")
            )));
        }
        return cx.update(|cx| {
            if !playback.read(cx).state.load.is_current(generation) {
                return Err(superseded());
            }
            Ok(status(view, cx))
        });
    }
    cx.update(|cx| Ok(status(view, cx)))
}

fn check_playback(playback: &Playback, _cx: &App) -> Result<(), ApiError> {
    if playback.state.audio.is_none() {
        return Err(ApiError::unavailable("没有可用的音频输出设备"));
    }
    if playback.audio_cache.is_none() || playback.protocol_client.is_none() {
        return Err(ApiError::unavailable("Cadence 播放服务暂不可用"));
    }
    Ok(())
}

fn playlist_id(id: &UserPlaylistId) -> String {
    // Encode a stable URL-safe ID; callers only ever need to send it back verbatim.
    base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        serde_json::to_vec(id).expect("serializable playlist ID"),
    )
}

fn playlist_name(playlist: &UserPlaylist) -> &str {
    if playlist.id == UserPlaylistId::Liked {
        "我喜欢"
    } else {
        &playlist.title
    }
}

fn track_summary(track: &Track) -> Value {
    json!({"id": track.mid, "title": track.title, "artist": track.artists,
        "album": track.album, "duration": track.duration_seconds})
}

fn status(view: &Entity<CadenceView>, cx: &App) -> Value {
    let view = view.read(cx);
    let playback = view.playback.read(cx);
    let state = &playback.state;
    let track = state.track().filter(|_| state.started).map(|track| {
        let mut data = track_summary(track);
        data["cover"] = json!(track.cover_url);
        data
    });
    let position = if state.started {
        state
            .audio
            .as_ref()
            .map_or(state.position, |audio| audio.position())
    } else {
        Duration::ZERO
    };
    let playlist = state.queue.as_ref().map(|queue| {
        let id = &queue.playlist_id;
        let browser = view.browser.read(cx);
        let list = browser.playlist_list.read(cx).delegate();
        let name = if *id == UserPlaylistId::Liked {
            "我喜欢".to_owned()
        } else if let Some(name) = &state.xiaoyue_queue_name {
            name.clone()
        } else if let Some(playlist) = (0..)
            .map_while(|index| list.playlist(index))
            .find(|p| p.id == *id)
        {
            playlist.title.clone()
        } else if let Some(resource) = playback
            .account
            .read(cx)
            .id()
            .and_then(|account| browser.page_resource_cache.cached_playlist(account, id))
        {
            lock_resource(&resource).playlist.title.clone()
        } else if let UserPlaylistId::Search { query } = id {
            query.clone()
        } else {
            "当前队列".to_owned()
        };
        json!({"id": playlist_id(id), "name": name})
    });
    let mode = match (state.repeat_mode, state.shuffle) {
        (RepeatMode::One, _) => "repeat_one",
        (RepeatMode::All, _) => "repeat_all",
        (RepeatMode::Off, true) => "shuffle",
        (RepeatMode::Off, false) => "sequence",
    };
    json!({"playing": state.is_advancing(), "track": track, "position": position.as_secs_f64(),
        "volume": playback.preferences.read(cx).settings.volume, "playlist": playlist,
        "queue_length": state.queue.as_ref().map_or(0, |queue| queue.tracks.len()),
        "queue_index": state.current_track, "mode": mode})
}

fn lyrics(playback: &Playback, cx: &App) -> Value {
    let track = playback.state.track().filter(|_| playback.state.started);
    let lines = track
        .and_then(|track| playback.lyrics.read(cx).adopted.get(&track.mid))
        .map(|lyrics| {
            lyrics
                .parsed
                .lines
                .iter()
                .map(|line| json!({"time": line.start.as_secs_f64(), "text": line.text}))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({"title": track.map_or("", |track| track.title.as_str()), "lines": lines})
}

fn find_track(view: &Entity<CadenceView>, id: &str, cx: &App) -> Option<Arc<Track>> {
    let view = view.read(cx);
    let browser = view.browser.read(cx);
    let state = &view.playback.read(cx).state;
    state
        .queue
        .iter()
        .flat_map(|queue| queue.tracks.iter())
        .chain(browser.track_table.read(cx).delegate().tracks().iter())
        .chain(
            browser
                .search_track_table
                .read(cx)
                .delegate()
                .tracks()
                .iter(),
        )
        .chain(
            browser
                .artist_song_table
                .read(cx)
                .delegate()
                .tracks()
                .iter(),
        )
        .find(|track| track.mid == id)
        .cloned()
}

fn queue_track(
    playback: &mut Playback,
    track: Arc<Track>,
    next: bool,
    cx: &mut gpui::Context<Playback>,
) {
    let state = &mut playback.state;
    if state.queue.is_none() {
        state.replace_queue(PlaybackQueue {
            playlist_id: UserPlaylistId::Search {
                query: "播放队列".into(),
            },
            tracks: Vec::new(),
            modified: true,
            continuation: None,
            shuffle_order: None,
        });
    }
    let queue = state.queue.as_mut().expect("playback queue is present");
    if next {
        let current = state
            .current_track
            .and_then(|index| queue.tracks.get(index))
            .cloned();
        let loading = state
            .load
            .track
            .and_then(|index| queue.tracks.get(index))
            .cloned();
        insert_external_track_after_current(queue, state.current_track, track);
        let index = |track: Arc<Track>| queue.tracks.iter().position(|item| item.mid == track.mid);
        state.current_track = current.and_then(index);
        state.load.track = loading.and_then(index);
    } else if queue.append_tracks([track], state.current_track).is_some() {
        queue.modified = true;
    }
    state.queue_version = state.queue_version.wrapping_add(1);
    state.set_shuffle(state.shuffle);
    playback.persist_current_playback(cx);
    #[cfg(target_os = "linux")]
    playback.sync_mpris(false, cx);
    cx.notify();
}

struct Library {
    account: Option<u64>,
    credential: Option<CredentialSession>,
    client: ProtocolClient,
    pages: SingleFlight<PlaylistPageKey, PlaylistPage>,
}

enum Resolved {
    Data(Value),
    Play {
        playlist: UserPlaylist,
        tracks: Vec<Arc<Track>>,
        index: usize,
    },
    Queue {
        track: Arc<Track>,
        next: bool,
    },
}

impl Library {
    fn new(playback: &Playback, cx: &App) -> Result<Self, ApiError> {
        let account = playback.account.read(cx);
        let client = playback
            .protocol_client
            .clone()
            .ok_or_else(|| ApiError::unavailable("QQ 音乐客户端暂不可用"))?;
        Ok(Self {
            account: account.id(),
            credential: account.credential.clone(),
            client,
            pages: playback.playlist_page_requests.clone(),
        })
    }

    fn login_required() -> ApiError {
        ApiError::unavailable("未登录 QQ 音乐，无法读取用户歌单，请先登录")
    }

    async fn resolve(
        &self,
        command: Command,
        cached_track: Option<Arc<Track>>,
    ) -> Result<Resolved, ApiError> {
        match command {
            Command::Playlists => {
                let playlists = self.playlists().await?;
                Ok(Resolved::Data(json!(
                    playlists
                        .iter()
                        .map(|playlist| json!({
                            "id": playlist_id(&playlist.id), "name": playlist_name(playlist),
                            "count": playlist.track_count, "cover": playlist.cover_url,
                        }))
                        .collect::<Vec<_>>()
                )))
            }
            Command::PlaylistTracks(id) => {
                let (playlist, tracks) = self.playlist_tracks(&id).await?;
                Ok(Resolved::Data(json!({
                    "playlist": {"id": id, "name": playlist_name(&playlist)},
                    "tracks": tracks.iter().map(|track| track_summary(track)).collect::<Vec<_>>(),
                })))
            }
            Command::Search { query, limit } => {
                let tracks = self.search(&query, limit).await?;
                Ok(Resolved::Data(json!(
                    tracks.iter().map(track_summary).collect::<Vec<_>>()
                )))
            }
            Command::PlayTrack(TrackSelection::Playlist {
                playlist_id,
                track_id,
            }) => {
                let (playlist, tracks) = self.playlist_tracks(&playlist_id).await?;
                let index = tracks
                    .iter()
                    .position(|track| track.mid == track_id)
                    .ok_or_else(|| ApiError::missing("这首歌不在该歌单中"))?;
                Ok(Resolved::Play {
                    playlist,
                    tracks,
                    index,
                })
            }
            Command::PlayTrack(selection) => {
                let track = match selection {
                    TrackSelection::Track(id) => self.track(&id, cached_track).await?,
                    TrackSelection::Query(query) => Arc::new(
                        self.search(&query, 1)
                            .await?
                            .into_iter()
                            .next()
                            .ok_or_else(|| ApiError::missing("没有找到匹配的歌曲"))?,
                    ),
                    TrackSelection::Playlist { .. } => unreachable!(),
                };
                let playlist = UserPlaylist {
                    id: UserPlaylistId::Search {
                        query: track.title.clone(),
                    },
                    title: track.title.clone(),
                    cover_url: None,
                    description: String::new(),
                    owner: String::new(),
                    owner_avatar_url: None,
                    track_count: 1,
                };
                Ok(Resolved::Play {
                    playlist,
                    tracks: vec![track],
                    index: 0,
                })
            }
            Command::Queue { track_id, next } => {
                let track = self.track(&track_id, cached_track).await?;
                Ok(Resolved::Queue { track, next })
            }
            _ => unreachable!(),
        }
    }

    async fn playlists(&self) -> Result<Vec<UserPlaylist>, ApiError> {
        let credential = self.credential.as_ref().ok_or_else(Self::login_required)?;
        self.client
            .user_playlists(credential)
            .await
            .map_err(|_| ApiError::upstream("无法加载 QQ 音乐歌单，请稍后重试"))
    }

    async fn playlist_tracks(&self, id: &str) -> Result<(UserPlaylist, Vec<Arc<Track>>), ApiError> {
        let credential = self.credential.as_ref().ok_or_else(Self::login_required)?;
        let mut playlist = self
            .playlists()
            .await?
            .into_iter()
            .find(|playlist| playlist_id(&playlist.id) == id)
            .ok_or_else(|| ApiError::missing("歌单不存在，或不在当前账号的歌单中"))?;
        let mut offset = 0;
        let mut tracks = Vec::new();
        loop {
            let page = request_playlist_page(
                self.pages.clone(),
                self.client.clone(),
                credential.clone(),
                playlist.clone(),
                offset,
                false,
            )
            .await
            .map_err(|_| ApiError::upstream("无法加载歌单中的歌曲，请稍后重试"))?;
            playlist = page.playlist;
            tracks.extend(page.tracks.into_iter().map(Arc::new));
            if !page.has_more {
                return Ok((playlist, tracks));
            }
            if page.next_offset <= offset {
                return Err(ApiError::upstream("QQ 音乐未返回后续歌单歌曲"));
            }
            offset = page.next_offset;
        }
    }

    async fn search(&self, query: &str, limit: u64) -> Result<Vec<Track>, ApiError> {
        self.client
            .search_songs(self.credential.as_ref(), query, 0, limit)
            .await
            .map(|page| page.items)
            .map_err(|_| ApiError::upstream("QQ 音乐搜索失败，请稍后重试"))
    }

    async fn track(&self, id: &str, cached: Option<Arc<Track>>) -> Result<Arc<Track>, ApiError> {
        if let Some(track) = cached {
            return Ok(track);
        }
        self.client
            .track_by_mid(self.credential.as_ref(), id)
            .await
            .map_err(|_| {
                ApiError::upstream("无法读取歌曲信息；歌曲可能已下架，或 QQ 音乐暂不可用")
            })?
            .map(Arc::new)
            .ok_or_else(|| ApiError::missing("找不到这首歌，歌曲可能已下架"))
    }
}
