//! 迁移功能的 GPUI 应用侧状态、QQ 歌单快照读取、候选预览和小月 API 执行入口。
//! 远端写入只有在能力矩阵声明目标平台可写且经过协议验证后才会执行。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use cadence_api::{CredentialSession, PlaylistPage, ProtocolClient, Track, UserPlaylistId};
use futures_util::StreamExt as _;
use gpui::{AsyncApp, Entity};
use serde_json::{Value, json};

use super::CadenceView;
use super::playlists::{PlaylistPageKey, request_playlist_page};
use crate::music_match::{classify_candidates, default_selection, rank_candidates};
use crate::music_transfer::{
    MusicTransferState, PlatformId, PlatformPlaylistRef, PlatformTrackRef, TransferJob,
    TransferJobStatus, TransferPlaylist, TransferTrack, TransferTrackResult, TransferTrackStatus,
    can_read_catalog, can_read_playlists, can_write_playlists, capabilities, pending_write_plan,
};
use crate::music_transfer_store::{MusicTransferStore, unix_timestamp_secs};
use crate::singleflight::SingleFlight;
use crate::xiaoyue::{ApiError, ApiResult, Command};

pub(crate) struct MusicTransfer {
    state: MusicTransferState,
    path: Option<PathBuf>,
    load_error: Option<String>,
}

impl MusicTransfer {
    pub(super) fn load() -> Self {
        match MusicTransferStore::default_path() {
            Ok(path) => Self::load_path(path),
            Err(error) => Self {
                state: MusicTransferState::default(),
                path: None,
                load_error: Some(format!("无法确定迁移数据目录：{error:#}")),
            },
        }
    }

    fn load_path(path: PathBuf) -> Self {
        match MusicTransferStore::load_from(&path) {
            Ok(state) => Self {
                state,
                path: Some(path),
                load_error: None,
            },
            Err(error) => Self {
                state: MusicTransferState::default(),
                path: Some(path),
                load_error: Some(format!("迁移数据读取失败：{error:#}")),
            },
        }
    }

    fn commit(&mut self, candidate: MusicTransferState) -> Result<(), ApiError> {
        if let Some(error) = &self.load_error {
            return Err(ApiError::unavailable(format!(
                "{error}；为避免覆盖原文件，已阻止修改迁移数据"
            )));
        }
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("迁移数据存储路径不可用"))?;
        MusicTransferStore::save_to(path, &candidate)
            .map_err(|error| ApiError::unavailable(format!("无法保存迁移数据：{error:#}")))?;
        self.state = candidate;
        Ok(())
    }

    pub(super) fn state(&self) -> &MusicTransferState {
        &self.state
    }

    pub(super) fn upsert_snapshot(
        &mut self,
        snapshot: TransferPlaylist,
    ) -> Result<Value, ApiError> {
        let mut next = self.state.clone();
        let id = next.upsert_playlist(snapshot);
        self.commit(next)?;
        let playlist = self
            .state
            .playlist(&id)
            .ok_or_else(|| ApiError::unavailable("无法读取迁移歌单快照"))?;
        Ok(playlist_summary_json(playlist))
    }

    pub(super) fn insert_preview_job(&mut self, job: TransferJob) -> Result<Value, ApiError> {
        let mut next = self.state.clone();
        let id = next.insert_job(job);
        self.commit(next)?;
        let job = self
            .state
            .job(&id)
            .ok_or_else(|| ApiError::unavailable("无法读取迁移任务"))?;
        Ok(job_detail_json(job))
    }

    fn capabilities_json(&self) -> Value {
        serde_json::to_value(capabilities()).unwrap_or_else(|_| json!({}))
    }

    fn status(&self, job_id: Option<&str>) -> Result<Value, ApiError> {
        if let Some(job_id) = job_id {
            let job = self
                .state
                .job(job_id)
                .ok_or_else(|| ApiError::missing("迁移任务不存在"))?;
            return Ok(job_detail_json(job));
        }
        let playlists = self
            .state
            .playlists
            .iter()
            .map(playlist_summary_json)
            .collect::<Vec<_>>();
        let jobs = self
            .state
            .jobs
            .iter()
            .map(job_summary_json)
            .collect::<Vec<_>>();
        let mut value = json!({
            "capabilities": self.capabilities_json(),
            "playlists": playlists,
            "jobs": jobs,
        });
        if let Some(error) = &self.load_error {
            value["store_error"] = json!(error);
        }
        Ok(value)
    }

    fn complete_local_job(
        &mut self,
        job_id: &str,
        operation: &crate::local_playlists::LocalOperation,
        now: u64,
    ) -> Result<Value, ApiError> {
        let mut next = self.state.clone();
        let job = next
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .ok_or_else(|| ApiError::missing("迁移任务不存在"))?;
        if job.status == TransferJobStatus::Completed {
            return Ok(local_job_result_json(job, operation));
        }
        job.target_playlist_id = Some(operation.playlist_id.clone());
        job.updated_at = now;
        job.status = TransferJobStatus::Completed;
        for track in &mut job.tracks {
            if track.status != TransferTrackStatus::Skipped {
                track.status = TransferTrackStatus::Written;
                track.error = None;
            }
        }
        let result = local_job_result_json(job, operation);
        self.commit(next)?;
        Ok(result)
    }

    /// 确认前校验任务状态、账号与来源快照；尚无经验证目标写入接口时明确拒绝。
    fn confirm_job(&self, job_id: &str, current_account: Option<u64>) -> Result<Value, ApiError> {
        let job = self
            .state
            .job(job_id)
            .ok_or_else(|| ApiError::missing("迁移任务不存在"))?;
        if job.status != TransferJobStatus::AwaitingConfirmation {
            return Err(ApiError::conflict(format!(
                "迁移任务当前状态为“{}”，不能确认写入",
                job.status.label()
            )));
        }
        let playlist = self
            .state
            .playlist(&job.source_playlist_id)
            .ok_or_else(|| ApiError::conflict("来源歌单快照不存在，请重新导入并预览"))?;
        if job.source != playlist.source
            || (job.source_imported_at != 0 && playlist.imported_at != job.source_imported_at)
        {
            return Err(ApiError::conflict(
                "来源歌单快照已更新，请重新生成迁移预览后再确认",
            ));
        }
        if job.account_id.is_some() && job.account_id != current_account {
            return Err(ApiError::conflict("QQ 音乐账号已切换，无法继续该迁移任务"));
        }
        if playlist.account_id.is_some() && playlist.account_id != current_account {
            return Err(ApiError::conflict(
                "来源歌单快照属于其他 QQ 音乐账号，无法继续该迁移任务",
            ));
        }
        if !can_write_playlists(&job.target) {
            return Err(ApiError::unavailable(format!(
                "目标平台 {} 尚无经验证的歌单创建或曲目写入接口，无法确认写入；本地任务保持待确认状态",
                job.target.as_str()
            )));
        }
        // 目前只有一个平台且未声明可写；新增可写平台时必须同时接入经过验证的写入客户端。
        let _ = pending_write_plan(job);
        Err(ApiError::unavailable("目标平台写入编排尚未接入"))
    }
}

pub(super) async fn execute_transfer(
    command: Command,
    view: &Entity<CadenceView>,
    cx: &mut AsyncApp,
) -> ApiResult {
    match &command {
        Command::TransferCapabilities => {
            return cx.update(|cx| Ok(view.read(cx).music_transfer.read(cx).capabilities_json()));
        }
        Command::TransferStatus { job_id } => {
            return cx.update(|cx| {
                view.read(cx)
                    .music_transfer
                    .read(cx)
                    .status(job_id.as_deref())
            });
        }
        _ => {}
    }

    if let Command::TransferConfirm { job_id } = &command {
        let local_target = cx.update(|cx| {
            view.read(cx)
                .music_transfer
                .read(cx)
                .state()
                .job(job_id)
                .is_some_and(|job| job.target.as_str() == crate::local_playlists::LOCAL_PLATFORM)
        });
        if local_target {
            return confirm_local_job(job_id, view, cx).await;
        }
    }
    if let Command::TransferPreview {
        playlist_id,
        target_platform,
    } = &command
        && target_platform == crate::local_playlists::LOCAL_PLATFORM
    {
        return preview_local_snapshot(
            playlist_id,
            view,
            cx,
            crate::local_playlists::unix_timestamp_secs(),
        )
        .await;
    }

    let (account_id, credential, client, pages) = cx.update(|cx| -> Result<_, ApiError> {
        let playback = view.read(cx).playback.read(cx);
        let session = playback
            .account
            .read(cx)
            .credential
            .clone()
            .ok_or_else(|| ApiError::unavailable("QQ 音乐登录已失效，请重新登录"))?;
        let snapshot = session
            .snapshot()
            .ok_or_else(|| ApiError::unavailable("QQ 音乐登录已失效，请重新登录"))?;
        let account_id = snapshot.music_id;
        let client = playback
            .protocol_client
            .clone()
            .ok_or_else(|| ApiError::unavailable("QQ 音乐客户端暂不可用"))?;
        Ok((
            account_id,
            session,
            client,
            playback.playlist_page_requests.clone(),
        ))
    })?;

    match command {
        Command::TransferImport { playlist_id } => {
            let now = unix_timestamp_secs();
            let snapshot =
                import_qq_snapshot(&client, &credential, pages, &playlist_id, account_id, now)
                    .await?;
            cx.update(|cx| {
                if view.read(cx).playback.read(cx).account.read(cx).id() != Some(account_id) {
                    return Err(ApiError::conflict("QQ 音乐账号已切换，导入已取消"));
                }
                view.read(cx)
                    .music_transfer
                    .clone()
                    .update(cx, |transfer, cx| {
                        let result = transfer.upsert_snapshot(snapshot);
                        cx.notify();
                        result
                    })
            })
        }
        Command::TransferPreview {
            playlist_id,
            target_platform,
        } => {
            let target = PlatformId::new(target_platform);
            let source_playlist = cx.update(|cx| -> Result<TransferPlaylist, ApiError> {
                let transfer = view.read(cx).music_transfer.read(cx);
                let playlist = transfer
                    .state
                    .playlist(&playlist_id)
                    .cloned()
                    .ok_or_else(|| ApiError::missing("迁移歌单快照不存在，请先导入"))?;
                if playlist.account_id.is_some_and(|owner| owner != account_id) {
                    return Err(ApiError::conflict("来源歌单快照属于其他 QQ 音乐账号"));
                }
                Ok(playlist)
            })?;
            let now = unix_timestamp_secs();
            let job = preview_transfer_playlist(
                &client,
                &credential,
                &source_playlist,
                &playlist_id,
                target,
                account_id,
                now,
            )
            .await?;
            cx.update(|cx| {
                if view.read(cx).playback.read(cx).account.read(cx).id() != Some(account_id) {
                    return Err(ApiError::conflict("QQ 音乐账号已切换，预览已取消"));
                }
                view.read(cx)
                    .music_transfer
                    .clone()
                    .update(cx, |transfer, cx| {
                        let result = transfer.insert_preview_job(job);
                        cx.notify();
                        result
                    })
            })
        }
        Command::TransferConfirm { job_id } => cx.update(|cx| {
            let current = view.read(cx).playback.read(cx).account.read(cx).id();
            view.read(cx)
                .music_transfer
                .read(cx)
                .confirm_job(&job_id, current)
        }),
        _ => Err(ApiError::bad("无效的迁移命令")),
    }
}

async fn preview_local_snapshot(
    playlist_id: &str,
    view: &Entity<CadenceView>,
    cx: &mut AsyncApp,
    now: u64,
) -> ApiResult {
    let (source_playlist, current_account) = cx.update(|cx| -> Result<_, ApiError> {
        let transfer = view.read(cx).music_transfer.read(cx);
        let playlist = transfer
            .state()
            .playlist(playlist_id)
            .cloned()
            .ok_or_else(|| ApiError::missing("迁移歌单快照不存在，请先导入"))?;
        let current_account = view.read(cx).playback.read(cx).account.read(cx).id();
        if playlist.account_id.is_some() && playlist.account_id != current_account {
            return Err(ApiError::conflict("来源歌单快照属于其他 QQ 音乐账号"));
        }
        Ok((playlist, current_account))
    })?;
    let tracks = source_playlist
        .tracks
        .iter()
        .map(|source| {
            let candidate = crate::music_transfer::TransferCandidate {
                track: source.clone(),
                score: 1.0,
                exact_id: true,
                reasons: vec!["导入本地歌单保留原始曲目信息，不下载音频".to_owned()],
            };
            TransferTrackResult {
                source: source.reference.clone(),
                source_title: source.title.clone(),
                source_artists: source.artists.clone(),
                source_album: source.album.clone(),
                source_duration_seconds: source.duration_seconds,
                candidates: vec![candidate],
                selection: Some(source.reference.clone()),
                status: TransferTrackStatus::Matched,
                error: None,
            }
        })
        .collect::<Vec<_>>();
    let job = TransferJob {
        id: String::new(),
        source_playlist_id: playlist_id.to_owned(),
        source_imported_at: source_playlist.imported_at,
        account_id: source_playlist.account_id.or(current_account),
        source: source_playlist.source.clone(),
        target: PlatformId::new(crate::local_playlists::LOCAL_PLATFORM),
        status: TransferJobStatus::AwaitingConfirmation,
        target_playlist_id: None,
        new_playlist_title: None,
        created_at: now,
        updated_at: now,
        tracks,
    };
    cx.update(|cx| {
        view.read(cx)
            .music_transfer
            .clone()
            .update(cx, |transfer, cx| {
                let result = transfer.insert_preview_job(job);
                cx.notify();
                result
            })
    })
}

async fn confirm_local_job(
    job_id: &str,
    view: &Entity<CadenceView>,
    cx: &mut AsyncApp,
) -> ApiResult {
    let (job, playlist, current_account, local) = cx.update(|cx| -> Result<_, ApiError> {
        let transfer = view.read(cx).music_transfer.read(cx);
        let job = transfer
            .state()
            .job(job_id)
            .cloned()
            .ok_or_else(|| ApiError::missing("迁移任务不存在"))?;
        let playlist = transfer
            .state()
            .playlist(&job.source_playlist_id)
            .cloned()
            .ok_or_else(|| ApiError::conflict("来源歌单快照不存在，请重新导入并预览"))?;
        let current_account = view.read(cx).playback.read(cx).account.read(cx).id();
        let local = view.read(cx).browser.read(cx).local_playlists.clone();
        Ok((job, playlist, current_account, local))
    })?;
    if job.target.as_str() != crate::local_playlists::LOCAL_PLATFORM {
        return Err(ApiError::conflict("迁移任务目标不是本地歌单"));
    }
    if job.source != playlist.source
        || (job.source_imported_at != 0 && playlist.imported_at != job.source_imported_at)
    {
        return Err(ApiError::conflict(
            "来源歌单快照已更新，请重新生成迁移预览后再确认",
        ));
    }
    if job.account_id.is_some() && job.account_id != current_account {
        return Err(ApiError::conflict("QQ 音乐账号已切换，无法继续该迁移任务"));
    }
    if playlist.account_id.is_some() && playlist.account_id != current_account {
        return Err(ApiError::conflict(
            "来源歌单快照属于其他 QQ 音乐账号，无法继续该迁移任务",
        ));
    }
    if job.status == TransferJobStatus::Completed {
        let operation = cx.update(|cx| local.read(cx).state.operations.get(&job.id).cloned());
        let Some(operation) = operation else {
            return Err(ApiError::conflict("任务已完成，但找不到本地写入结果"));
        };
        let mut detail = job_detail_json(&job);
        detail["local_playlist_id"] = json!(operation.playlist_id);
        detail["added"] = json!(operation.added);
        detail["duplicates"] = json!(operation.duplicates);
        return Ok(detail);
    }
    if job.status != TransferJobStatus::AwaitingConfirmation {
        return Err(ApiError::conflict(format!(
            "迁移任务当前状态为“{}”，不能确认写入",
            job.status.label()
        )));
    }
    let now = crate::local_playlists::unix_timestamp_secs();
    let operation = cx.update(|cx| {
        local.update(cx, |store, cx| -> Result<_, ApiError> {
            if let Some(target_id) = &job.target_playlist_id
                && store.local_playlist(target_id).is_none()
            {
                return Err(ApiError::conflict(
                    "目标本地歌单不存在，请重新预览并选择目标",
                ));
            }
            let operation = store
                .import_transfer_snapshot(
                    &playlist,
                    job.target_playlist_id.as_deref(),
                    job.new_playlist_title.as_deref(),
                    now,
                    Some(&job.id),
                )
                .map_err(|error| ApiError::unavailable(format!("写入本地歌单失败：{error:#}")))?;
            cx.notify();
            Ok(operation)
        })
    })?;
    cx.update(|cx| {
        view.read(cx)
            .music_transfer
            .clone()
            .update(cx, |transfer, cx| {
                let result = transfer.complete_local_job(job_id, &operation, now);
                cx.notify();
                result
            })
    })
}

pub(super) async fn import_qq_snapshot(
    client: &ProtocolClient,
    credential: &CredentialSession,
    pages: SingleFlight<PlaylistPageKey, PlaylistPage>,
    playlist_id: &str,
    account_id: u64,
    now: u64,
) -> Result<TransferPlaylist, ApiError> {
    if !can_read_playlists(&PlatformId::qq()) {
        return Err(ApiError::unavailable("当前平台不支持读取 QQ 音乐歌单"));
    }
    let snapshot = credential
        .snapshot()
        .ok_or_else(|| ApiError::unavailable("QQ 音乐登录已失效，请重新登录后重试"))?;
    if snapshot.music_id != account_id {
        return Err(ApiError::conflict("QQ 音乐账号已切换，请重试"));
    }
    drop(snapshot);
    let playlists = tokio::time::timeout(
        Duration::from_secs(30),
        client.user_playlists(credential),
    )
    .await
    .map_err(|_| ApiError::upstream("加载 QQ 音乐歌单超时，请稍后重试；本地已有快照未被覆盖"))?
    .map_err(|_| {
        ApiError::upstream(
            "加载 QQ 音乐歌单失败，登录可能已失效或服务暂不可用，请重新登录后重试；本地已有快照未被覆盖",
        )
    })?;
    let mut playlist = playlists
        .into_iter()
        .find(|playlist| encode_playlist_id(&playlist.id) == playlist_id)
        .ok_or_else(|| ApiError::missing("歌单不存在，或不在当前账号的歌单中"))?;
    let mut tracks = Vec::new();
    let mut offset = 0_u64;
    let mut seen_offsets = std::collections::HashSet::new();
    loop {
        if !seen_offsets.insert(offset) {
            return Err(ApiError::upstream(
                "QQ 音乐歌单分页偏移重复，导入已取消；本地已有快照未被覆盖",
            ));
        }
        let page = request_playlist_page(
            pages.clone(),
            client.clone(),
            credential.clone(),
            playlist.clone(),
            offset,
            true,
        )
        .await
        .map_err(|_| {
            ApiError::upstream(
                "加载 QQ 音乐歌单分页失败，或登录已失效，请稍后重试；本地已有快照未被覆盖",
            )
        })?;
        playlist = page.playlist;
        tracks.extend(
            page.tracks
                .into_iter()
                .filter(|track| !track.mid.trim().is_empty())
                .map(transfer_track_from_qq),
        );
        if !page.has_more {
            break;
        }
        if page.next_offset <= offset {
            return Err(ApiError::upstream(
                "QQ 音乐未返回后续歌单歌曲，导入已取消；本地已有快照未被覆盖",
            ));
        }
        offset = page.next_offset;
    }
    Ok(TransferPlaylist {
        id: String::new(),
        account_id: Some(account_id),
        source: PlatformPlaylistRef {
            platform_id: PlatformId::qq(),
            playlist_id: playlist_id.to_owned(),
        },
        title: playlist.title,
        cover_url: playlist.cover_url,
        description: playlist.description,
        tracks,
        imported_at: now,
    })
}

async fn preview_transfer_playlist(
    client: &ProtocolClient,
    credential: &CredentialSession,
    source_playlist: &TransferPlaylist,
    source_playlist_id: &str,
    target: PlatformId,
    account_id: u64,
    now: u64,
) -> Result<TransferJob, ApiError> {
    if !can_read_catalog(&target) {
        return Err(ApiError::unavailable(format!(
            "目标平台 {} 暂不支持曲目目录搜索，无法生成迁移预览",
            target.as_str()
        )));
    }
    let snapshot = credential
        .snapshot()
        .ok_or_else(|| ApiError::unavailable("QQ 音乐登录已失效，请重新登录后重试"))?;
    if snapshot.music_id != account_id {
        return Err(ApiError::conflict("QQ 音乐账号已切换，请重试"));
    }
    drop(snapshot);
    let tracks = futures_util::stream::iter(source_playlist.tracks.iter().cloned().map(|source| {
        let client = client.clone();
        let credential = credential.clone();
        let target = target.clone();
        async move { preview_track(&client, &credential, &target, &source).await }
    }))
    .buffered(6)
    .collect::<Vec<_>>()
    .await;
    let status = if !tracks.is_empty()
        && tracks
            .iter()
            .all(|track| track.status == TransferTrackStatus::Failed)
    {
        TransferJobStatus::Failed
    } else {
        TransferJobStatus::AwaitingConfirmation
    };
    Ok(TransferJob {
        id: String::new(),
        source_playlist_id: source_playlist_id.to_owned(),
        source_imported_at: source_playlist.imported_at,
        account_id: Some(account_id),
        source: source_playlist.source.clone(),
        target,
        target_playlist_id: None,
        new_playlist_title: None,
        status,
        created_at: now,
        updated_at: now,
        tracks,
    })
}

async fn preview_track(
    client: &ProtocolClient,
    credential: &CredentialSession,
    target: &PlatformId,
    source: &TransferTrack,
) -> TransferTrackResult {
    let mut result = TransferTrackResult {
        source: source.reference.clone(),
        source_title: source.title.clone(),
        source_artists: source.artists.clone(),
        source_album: source.album.clone(),
        source_duration_seconds: source.duration_seconds,
        ..Default::default()
    };
    if !source.reference.is_complete() {
        result.status = TransferTrackStatus::Unmatched;
        result.error = Some("来源曲目缺少稳定标识".to_owned());
        return result;
    }
    let query = format!("{} {}", source.title.trim(), source.artists.trim())
        .trim()
        .to_owned();
    if query.is_empty() {
        result.status = TransferTrackStatus::Unmatched;
        result.error = Some("来源曲目缺少标题与歌手，无法搜索".to_owned());
        return result;
    }
    let search = tokio::time::timeout(
        Duration::from_secs(20),
        client.search_songs(Some(credential), &query, 0, 8),
    )
    .await;
    let mut target_tracks = match search {
        Err(_) => {
            result.status = TransferTrackStatus::Failed;
            result.error = Some("搜索目标平台超时".to_owned());
            return result;
        }
        Ok(Err(_)) => {
            result.status = TransferTrackStatus::Failed;
            result.error = Some("搜索目标平台失败，请检查登录状态或稍后重试".to_owned());
            return result;
        }
        Ok(Ok(page)) => page
            .items
            .into_iter()
            .map(transfer_track_from_qq)
            .collect::<Vec<_>>(),
    };
    if target == &source.reference.platform_id {
        target_tracks.push(source.clone());
    }
    let candidates = rank_candidates(source, target_tracks);
    let status = classify_candidates(&candidates);
    result.selection = default_selection(status, &candidates);
    result.candidates = candidates;
    result.status = status;
    result
}

fn transfer_track_from_qq(track: Track) -> TransferTrack {
    TransferTrack {
        reference: PlatformTrackRef {
            platform_id: PlatformId::qq(),
            track_id: track.mid,
            private_data: None,
        },
        title: track.title,
        artists: track.artists,
        album: track.album,
        duration_seconds: track.duration_seconds,
    }
}

pub(super) fn encode_playlist_id(id: &UserPlaylistId) -> String {
    base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        serde_json::to_vec(id).expect("serializable playlist ID"),
    )
}

fn local_job_result_json(
    job: &TransferJob,
    operation: &crate::local_playlists::LocalOperation,
) -> Value {
    let mut value = job_detail_json(job);
    value["local_playlist_id"] = json!(operation.playlist_id);
    value["added"] = json!(operation.added);
    value["duplicates"] = json!(operation.duplicates);
    value
}

fn playlist_ref_json(reference: &PlatformPlaylistRef) -> Value {
    json!({
        "platform": reference.platform_id.as_str(),
        "playlist_id": reference.playlist_id,
    })
}

fn track_ref_json(reference: &PlatformTrackRef) -> Value {
    json!({
        "platform": reference.platform_id.as_str(),
        "track_id": reference.track_id,
    })
}

fn playlist_summary_json(playlist: &TransferPlaylist) -> Value {
    json!({
        "id": playlist.id,
        "title": playlist.title,
        "description": playlist.description,
        "source": playlist_ref_json(&playlist.source),
        "track_count": playlist.tracks.len(),
        "imported_at": playlist.imported_at,
    })
}

fn track_result_json(track: &TransferTrackResult) -> Value {
    let candidates = track
        .candidates
        .iter()
        .map(|candidate| {
            json!({
                "platform": candidate.track.reference.platform_id.as_str(),
                "track_id": candidate.track.reference.track_id,
                "title": candidate.track.title,
                "artists": candidate.track.artists,
                "album": candidate.track.album,
                "duration": candidate.track.duration_seconds,
                "score": candidate.score,
                "exact_id": candidate.exact_id,
                "reasons": candidate.reasons,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "source": track_ref_json(&track.source),
        "source_title": track.source_title,
        "source_artists": track.source_artists,
        "source_album": track.source_album,
        "source_duration": track.source_duration_seconds,
        "candidates": candidates,
        "selection": track.selection.as_ref().map(track_ref_json),
        "status": track.status.id(),
        "status_label": track.status.label(),
        "error": track.error,
    })
}

fn job_counts(job: &TransferJob) -> Value {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for status in [
        TransferTrackStatus::Pending,
        TransferTrackStatus::Matched,
        TransferTrackStatus::NeedsConfirmation,
        TransferTrackStatus::Ambiguous,
        TransferTrackStatus::Unmatched,
        TransferTrackStatus::Skipped,
        TransferTrackStatus::PendingWrite,
        TransferTrackStatus::Written,
        TransferTrackStatus::Failed,
        TransferTrackStatus::NeedsVerification,
    ] {
        counts.insert(
            status.id(),
            job.tracks
                .iter()
                .filter(|track| track.status == status)
                .count(),
        );
    }
    json!(counts)
}

fn job_summary_json(job: &TransferJob) -> Value {
    json!({
        "id": job.id,
        "source_playlist_id": job.source_playlist_id,
        "source": playlist_ref_json(&job.source),
        "target": job.target.as_str(),
        "status": job.status.id(),
        "status_label": job.status.label(),
        "created_at": job.created_at,
        "updated_at": job.updated_at,
        "track_count": job.tracks.len(),
        "counts": job_counts(job),
    })
}

fn job_detail_json(job: &TransferJob) -> Value {
    let mut value = job_summary_json(job);
    value["tracks"] = json!(job.tracks.iter().map(track_result_json).collect::<Vec<_>>());
    value
}

#[cfg(test)]
mod tests {
    use std::fs;

    use anyhow::Result;
    use serde_json::json;

    use super::*;
    use crate::music_transfer::MUSIC_TRANSFER_FORMAT_VERSION;

    fn test_transfer(path: PathBuf, state: MusicTransferState) -> MusicTransfer {
        MusicTransfer {
            state,
            path: Some(path),
            load_error: None,
        }
    }

    fn source_playlist(imported_at: u64) -> TransferPlaylist {
        TransferPlaylist {
            id: "playlist-1".to_owned(),
            account_id: Some(10001),
            source: PlatformPlaylistRef {
                platform_id: PlatformId::qq(),
                playlist_id: "encoded-liked".to_owned(),
            },
            title: "来源歌单".to_owned(),
            cover_url: Some("https://cover.example/expired-signature".to_owned()),
            description: "描述".to_owned(),
            tracks: vec![TransferTrack {
                reference: PlatformTrackRef {
                    platform_id: PlatformId::qq(),
                    track_id: "track-1".to_owned(),
                    private_data: Some(json!({
                        "url": "https://audio.example/expired?token=secret",
                        "token": "secret"
                    })),
                },
                title: "歌曲".to_owned(),
                artists: "歌手".to_owned(),
                album: "专辑".to_owned(),
                duration_seconds: 200,
            }],
            imported_at,
        }
    }

    fn preview_job(status: TransferJobStatus) -> TransferJob {
        TransferJob {
            id: "job-1".to_owned(),
            source_playlist_id: "playlist-1".to_owned(),
            source_imported_at: 100,
            account_id: Some(10001),
            source: PlatformPlaylistRef {
                platform_id: PlatformId::qq(),
                playlist_id: "encoded-liked".to_owned(),
            },
            target: PlatformId::qq(),
            target_playlist_id: None,
            new_playlist_title: None,
            status,
            created_at: 120,
            updated_at: 120,
            tracks: vec![TransferTrackResult {
                source: PlatformTrackRef {
                    platform_id: PlatformId::qq(),
                    track_id: "track-1".to_owned(),
                    private_data: Some(json!({"secret": "hidden"})),
                },
                source_title: "歌曲".to_owned(),
                source_artists: "歌手".to_owned(),
                candidates: Vec::new(),
                selection: None,
                status: TransferTrackStatus::Matched,
                error: None,
                ..Default::default()
            }],
        }
    }

    #[test]
    fn status_output_redacts_private_urls_and_secrets() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut state = MusicTransferState::default();
        state.upsert_playlist(source_playlist(100));
        state.insert_job(preview_job(TransferJobStatus::AwaitingConfirmation));
        let transfer = test_transfer(directory.path().join("music-transfer.json"), state);
        let value = transfer
            .status(None)
            .map_err(|error| anyhow::anyhow!(error.1))?;
        let text = serde_json::to_string(&value)?;
        assert!(!text.contains("expired"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("cover_url"));
        assert!(!text.contains("private_data"));
        assert!(!text.contains("account_id"));
        assert_eq!(value["playlists"][0]["id"], "playlist-1");
        assert_eq!(value["jobs"][0]["counts"]["matched"], 1);
        let detail = transfer
            .status(Some("job-1"))
            .map_err(|error| anyhow::anyhow!(error.1))?;
        let detail_text = serde_json::to_string(&detail)?;
        assert!(!detail_text.contains("hidden"));
        assert!(transfer.status(Some("missing")).is_err());
        Ok(())
    }

    #[test]
    fn capabilities_expose_no_qq_write_target() -> Result<()> {
        let transfer = test_transfer(
            PathBuf::from("/tmp/unused-music-transfer.json"),
            MusicTransferState::default(),
        );
        let value = transfer.capabilities_json();
        assert_eq!(value["platforms"][0]["platform_id"], "qq");
        assert_eq!(value["platforms"][0]["write_playlists"], false);
        let targets = value["executable_targets"].as_array().unwrap();
        assert!(targets.iter().any(|target| {
            target["source_platform"] == "qq" && target["target_platform"] == "local"
        }));
        assert!(targets.iter().any(|target| {
            target["source_platform"] == "local" && target["target_platform"] == "local"
        }));
        assert!(
            !targets
                .iter()
                .any(|target| target["target_platform"] == "qq")
        );
        assert_eq!(MUSIC_TRANSFER_FORMAT_VERSION, 1);
        Ok(())
    }

    #[test]
    fn confirm_validates_state_account_snapshot_and_capability() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut state = MusicTransferState::default();
        state.upsert_playlist(source_playlist(100));
        state.insert_job(preview_job(TransferJobStatus::AwaitingConfirmation));
        let mut transfer = test_transfer(directory.path().join("music-transfer.json"), state);
        transfer
            .commit(transfer.state.clone())
            .map_err(|error| anyhow::anyhow!(error.1))?;

        let invalid_state = transfer.confirm_job("missing", Some(10001)).unwrap_err();
        assert_eq!(invalid_state.0, hyper::StatusCode::NOT_FOUND);
        let changed_account = transfer.confirm_job("job-1", Some(10002)).unwrap_err();
        assert_eq!(changed_account.0, hyper::StatusCode::CONFLICT);
        let unchanged = transfer
            .confirm_job("job-1", Some(10001))
            .expect_err("QQ write is unavailable");
        assert_eq!(unchanged.0, hyper::StatusCode::SERVICE_UNAVAILABLE);
        assert!(unchanged.1.contains("尚未"));

        transfer.state.playlists[0].imported_at = 200;
        let changed_snapshot = transfer
            .confirm_job("job-1", Some(10001))
            .expect_err("snapshot changed");
        assert_eq!(changed_snapshot.0, hyper::StatusCode::CONFLICT);
        transfer.state.playlists[0].imported_at = 100;
        transfer.state.jobs[0].status = TransferJobStatus::Completed;
        let completed = transfer
            .confirm_job("job-1", Some(10001))
            .expect_err("completed state");
        assert_eq!(completed.0, hyper::StatusCode::CONFLICT);

        assert_eq!(transfer.state.jobs[0].status, TransferJobStatus::Completed);
        assert_eq!(
            transfer.state.jobs[0].tracks[0].status,
            TransferTrackStatus::Matched
        );
        Ok(())
    }

    #[test]
    fn failed_store_save_does_not_mutate_in_memory_state() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("music-transfer.json");
        fs::create_dir(path.with_extension("json.tmp"))?;
        let mut transfer = test_transfer(path, MusicTransferState::default());
        let snapshot = source_playlist(100);
        assert!(transfer.upsert_snapshot(snapshot).is_err());
        assert!(transfer.state.playlists.is_empty());
        assert!(transfer.state.jobs.is_empty());
        Ok(())
    }

    #[test]
    fn corrupt_store_blocks_overwriting_existing_file() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("music-transfer.json");
        std::fs::write(&path, b"{broken")?;
        let mut transfer = MusicTransfer::load_path(path.clone());
        let status = transfer
            .status(None)
            .map_err(|error| anyhow::anyhow!(error.1))?;
        assert!(status["store_error"].as_str().unwrap().contains("读取失败"));
        assert!(
            transfer
                .insert_preview_job(preview_job(TransferJobStatus::AwaitingConfirmation))
                .is_err()
        );
        assert_eq!(std::fs::read(&path)?, b"{broken");
        Ok(())
    }
}
