//! 跨平台歌单迁移的稳定模型、状态转换与能力矩阵。
//! 账号、凭据和播放链路不在此模块中，迁移快照与任务由独立 store 持久化。

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MUSIC_TRANSFER_FORMAT_VERSION: u32 = 1;
pub const QQ_PLATFORM: &str = "qq";

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct PlatformId(pub String);

impl PlatformId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn qq() -> Self {
        Self(QQ_PLATFORM.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for PlatformId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(default)]
pub struct PlatformPlaylistRef {
    pub platform_id: PlatformId,
    pub playlist_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(default)]
pub struct PlatformTrackRef {
    pub platform_id: PlatformId,
    pub track_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_data: Option<Value>,
}

impl PlatformTrackRef {
    pub fn key(&self) -> (String, String) {
        (self.platform_id.as_str().to_owned(), self.track_id.clone())
    }

    pub fn same_track(&self, other: &Self) -> bool {
        self.platform_id == other.platform_id && self.track_id == other.track_id
    }

    pub fn is_complete(&self) -> bool {
        !self.platform_id.as_str().trim().is_empty() && !self.track_id.trim().is_empty()
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct TransferTrack {
    pub reference: PlatformTrackRef,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub duration_seconds: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct TransferPlaylist {
    pub id: String,
    pub account_id: Option<u64>,
    pub source: PlatformPlaylistRef,
    pub title: String,
    pub cover_url: Option<String>,
    pub description: String,
    pub tracks: Vec<TransferTrack>,
    pub imported_at: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct TransferCandidate {
    pub track: TransferTrack,
    pub score: f32,
    pub exact_id: bool,
    pub reasons: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferTrackStatus {
    #[default]
    Pending,
    Matched,
    NeedsConfirmation,
    Ambiguous,
    Unmatched,
    Skipped,
    PendingWrite,
    Written,
    Failed,
    NeedsVerification,
}

impl TransferTrackStatus {
    pub fn id(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Matched => "matched",
            Self::NeedsConfirmation => "needs_confirmation",
            Self::Ambiguous => "ambiguous",
            Self::Unmatched => "unmatched",
            Self::Skipped => "skipped",
            Self::PendingWrite => "pending_write",
            Self::Written => "written",
            Self::Failed => "failed",
            Self::NeedsVerification => "needs_verification",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "待处理",
            Self::Matched => "已匹配",
            Self::NeedsConfirmation => "待人工确认",
            Self::Ambiguous => "多个候选",
            Self::Unmatched => "未匹配",
            Self::Skipped => "已跳过",
            Self::PendingWrite => "待写入",
            Self::Written => "已写入",
            Self::Failed => "失败",
            Self::NeedsVerification => "待核实",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct TransferTrackResult {
    pub source: PlatformTrackRef,
    pub source_title: String,
    pub source_artists: String,
    pub source_album: String,
    pub source_duration_seconds: u64,
    pub candidates: Vec<TransferCandidate>,
    pub selection: Option<PlatformTrackRef>,
    pub status: TransferTrackStatus,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferJobStatus {
    #[default]
    Previewing,
    AwaitingConfirmation,
    Writing,
    Completed,
    PartialFailure,
    Failed,
    NeedsVerification,
}

impl TransferJobStatus {
    pub fn id(self) -> &'static str {
        match self {
            Self::Previewing => "previewing",
            Self::AwaitingConfirmation => "awaiting_confirmation",
            Self::Writing => "writing",
            Self::Completed => "completed",
            Self::PartialFailure => "partial_failure",
            Self::Failed => "failed",
            Self::NeedsVerification => "needs_verification",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Previewing => "预览中",
            Self::AwaitingConfirmation => "等待确认",
            Self::Writing => "写入中",
            Self::Completed => "已完成",
            Self::PartialFailure => "部分失败",
            Self::Failed => "失败",
            Self::NeedsVerification => "待核实",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct TransferJob {
    pub id: String,
    pub source_playlist_id: String,
    pub source_imported_at: u64,
    pub account_id: Option<u64>,
    pub source: PlatformPlaylistRef,
    pub target: PlatformId,
    pub status: TransferJobStatus,
    #[serde(default)]
    pub target_playlist_id: Option<String>,
    #[serde(default)]
    pub new_playlist_title: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub tracks: Vec<TransferTrackResult>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct MusicTransferState {
    pub format_version: u32,
    pub playlists: Vec<TransferPlaylist>,
    pub jobs: Vec<TransferJob>,
}

impl Default for MusicTransferState {
    fn default() -> Self {
        Self {
            format_version: MUSIC_TRANSFER_FORMAT_VERSION,
            playlists: Vec::new(),
            jobs: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PlatformCapabilities {
    pub platform_id: PlatformId,
    pub label: String,
    pub read_playlists: bool,
    pub read_catalog: bool,
    pub write_playlists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_note: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TransferTarget {
    pub source_platform: PlatformId,
    pub target_platform: PlatformId,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransferCapabilities {
    pub platforms: Vec<PlatformCapabilities>,
    /// 仅列出已同时具备来源读取和目标写入能力的组合；当前为空。
    pub executable_targets: Vec<TransferTarget>,
}

pub fn capabilities() -> TransferCapabilities {
    TransferCapabilities {
        platforms: vec![
            PlatformCapabilities {
                platform_id: PlatformId::qq(),
                label: "QQ 音乐".to_owned(),
                read_playlists: true,
                read_catalog: true,
                write_playlists: false,
                write_note: Some(
                    "当前仅接入歌单、目录读取与单曲喜欢接口，尚未接入经验证的歌单创建或曲目写入接口"
                        .to_owned(),
                ),
            },
            PlatformCapabilities {
                platform_id: PlatformId::new(crate::local_playlists::LOCAL_PLATFORM),
                label: "本地歌单".to_owned(),
                read_playlists: true,
                read_catalog: false,
                write_playlists: true,
                write_note: Some(
                    "写入本机 local-playlists.json；只保存曲目引用和目录信息，不下载音频".to_owned(),
                ),
            },
        ],
        executable_targets: vec![
            TransferTarget {
                source_platform: PlatformId::qq(),
                target_platform: PlatformId::new(crate::local_playlists::LOCAL_PLATFORM),
            },
            TransferTarget {
                source_platform: PlatformId::new(crate::local_playlists::LOCAL_PLATFORM),
                target_platform: PlatformId::new(crate::local_playlists::LOCAL_PLATFORM),
            },
        ],
    }
}

pub fn can_write_playlists(platform: &PlatformId) -> bool {
    capabilities()
        .platforms
        .iter()
        .any(|capability| &capability.platform_id == platform && capability.write_playlists)
}

pub fn can_read_catalog(platform: &PlatformId) -> bool {
    capabilities()
        .platforms
        .iter()
        .any(|capability| &capability.platform_id == platform && capability.read_catalog)
}

pub fn can_read_playlists(platform: &PlatformId) -> bool {
    capabilities()
        .platforms
        .iter()
        .any(|capability| &capability.platform_id == platform && capability.read_playlists)
}

impl MusicTransferState {
    pub fn normalize(&mut self) -> Result<()> {
        if self.format_version == 0 {
            self.format_version = MUSIC_TRANSFER_FORMAT_VERSION;
        }
        if self.format_version > MUSIC_TRANSFER_FORMAT_VERSION {
            bail!(
                "music-transfer.json 格式版本 {} 高于当前支持的版本 {}",
                self.format_version,
                MUSIC_TRANSFER_FORMAT_VERSION
            );
        }
        Ok(())
    }

    pub fn playlist(&self, id: &str) -> Option<&TransferPlaylist> {
        self.playlists.iter().find(|playlist| playlist.id == id)
    }

    pub fn job(&self, id: &str) -> Option<&TransferJob> {
        self.jobs.iter().find(|job| job.id == id)
    }

    pub fn next_playlist_id(&self, now: u64) -> String {
        next_id("playlist", now, |candidate| {
            self.playlists
                .iter()
                .any(|playlist| playlist.id == candidate)
        })
    }

    pub fn next_job_id(&self, now: u64) -> String {
        next_id("job", now, |candidate| {
            self.jobs.iter().any(|job| job.id == candidate)
        })
    }

    /// 同一账号重新导入同一来源歌单时保留本地 id；旧快照只在完整分页成功后替换。
    pub fn upsert_playlist(&mut self, mut snapshot: TransferPlaylist) -> String {
        if let Some(index) = self.playlists.iter().position(|playlist| {
            playlist.account_id == snapshot.account_id && playlist.source == snapshot.source
        }) {
            let id = self.playlists[index].id.clone();
            snapshot.id.clone_from(&id);
            self.playlists[index] = snapshot;
            id
        } else {
            if snapshot.id.trim().is_empty() {
                snapshot.id = self.next_playlist_id(snapshot.imported_at);
            }
            let id = snapshot.id.clone();
            self.playlists.push(snapshot);
            id
        }
    }

    pub fn insert_job(&mut self, mut job: TransferJob) -> String {
        if job.id.trim().is_empty() {
            job.id = self.next_job_id(job.created_at);
        }
        let id = job.id.clone();
        self.jobs.push(job);
        id
    }

    /// 写入进行中退出后，不把未确认的曲目当作成功；重启后标记部分失败并等待核实。
    pub fn recover_interrupted_jobs(&mut self, now: u64) -> bool {
        let mut changed = false;
        for job in &mut self.jobs {
            if job.status != TransferJobStatus::Writing {
                continue;
            }
            job.status = TransferJobStatus::PartialFailure;
            job.updated_at = now;
            for track in &mut job.tracks {
                if track.status == TransferTrackStatus::PendingWrite {
                    track.status = TransferTrackStatus::NeedsVerification;
                    track.error = Some("上次写入中断，结果待核实；不会自动重放".to_owned());
                }
            }
            changed = true;
        }
        changed
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn update_track_status(
        &mut self,
        job_id: &str,
        track_index: usize,
        status: TransferTrackStatus,
        error: Option<String>,
        now: u64,
    ) -> Result<()> {
        let job = self
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .ok_or_else(|| anyhow::anyhow!("迁移任务不存在"))?;
        let track = job
            .tracks
            .get_mut(track_index)
            .ok_or_else(|| anyhow::anyhow!("迁移任务中不存在该曲目"))?;
        track.status = status;
        track.error = error;
        job.updated_at = now;
        job.status = job_status_after_tracks(&job.tracks);
        Ok(())
    }
}

fn next_id(prefix: &str, now: u64, exists: impl Fn(&str) -> bool) -> String {
    let base = format!("{prefix}-{now}");
    if !exists(&base) {
        return base;
    }
    let mut suffix = 2_u64;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !exists(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn job_status_after_tracks(tracks: &[TransferTrackResult]) -> TransferJobStatus {
    if tracks.is_empty() {
        return TransferJobStatus::AwaitingConfirmation;
    }
    if tracks
        .iter()
        .any(|track| track.status == TransferTrackStatus::PendingWrite)
    {
        return TransferJobStatus::Writing;
    }
    if tracks.iter().all(|track| {
        matches!(
            track.status,
            TransferTrackStatus::Written | TransferTrackStatus::Skipped
        )
    }) {
        return TransferJobStatus::Completed;
    }
    let has_written = tracks
        .iter()
        .any(|track| track.status == TransferTrackStatus::Written);
    let has_failure = tracks.iter().any(|track| {
        matches!(
            track.status,
            TransferTrackStatus::Failed | TransferTrackStatus::NeedsVerification
        )
    });
    if has_failure
        && !has_written
        && tracks.iter().all(|track| {
            matches!(
                track.status,
                TransferTrackStatus::Failed
                    | TransferTrackStatus::NeedsVerification
                    | TransferTrackStatus::Skipped
            )
        })
    {
        return TransferJobStatus::Failed;
    }
    if has_written || has_failure {
        return TransferJobStatus::PartialFailure;
    }
    if tracks.iter().any(|track| {
        matches!(
            track.status,
            TransferTrackStatus::Pending
                | TransferTrackStatus::NeedsConfirmation
                | TransferTrackStatus::Ambiguous
                | TransferTrackStatus::Unmatched
        )
    }) {
        return TransferJobStatus::PartialFailure;
    }
    TransferJobStatus::AwaitingConfirmation
}

/// 只返回尚未写入且已选定目标引用的曲目；同一目标平台 id 只第一次出现时写入。
pub fn pending_write_plan(job: &TransferJob) -> Vec<PlatformTrackRef> {
    let mut seen: HashSet<(String, String)> = job
        .tracks
        .iter()
        .filter(|track| track.status == TransferTrackStatus::Written)
        .filter_map(|track| track.selection.as_ref().map(PlatformTrackRef::key))
        .collect();
    let mut plan = Vec::new();
    for track in &job.tracks {
        let retryable = matches!(
            track.status,
            TransferTrackStatus::Matched
                | TransferTrackStatus::PendingWrite
                | TransferTrackStatus::Failed
        );
        if !retryable {
            continue;
        }
        let Some(selection) = track.selection.as_ref() else {
            continue;
        };
        if !selection.is_complete() || !seen.insert(selection.key()) {
            continue;
        }
        plan.push(selection.clone());
    }
    plan
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn track_ref(platform: &str, id: &str) -> PlatformTrackRef {
        PlatformTrackRef {
            platform_id: PlatformId::new(platform),
            track_id: id.to_owned(),
            private_data: None,
        }
    }

    fn sample_playlist(account: u64, source_id: &str) -> TransferPlaylist {
        TransferPlaylist {
            id: String::new(),
            account_id: Some(account),
            source: PlatformPlaylistRef {
                platform_id: PlatformId::qq(),
                playlist_id: source_id.to_owned(),
            },
            title: "来源歌单".to_owned(),
            cover_url: None,
            description: String::new(),
            tracks: vec![TransferTrack {
                reference: track_ref("qq", "track-1"),
                title: "歌曲".to_owned(),
                artists: "歌手".to_owned(),
                album: String::new(),
                duration_seconds: 180,
            }],
            imported_at: 100,
        }
    }

    fn sample_job(id: &str, target: &str) -> TransferJob {
        TransferJob {
            id: id.to_owned(),
            source_playlist_id: "playlist-1".to_owned(),
            source_imported_at: 100,
            account_id: Some(1),
            source: PlatformPlaylistRef {
                platform_id: PlatformId::qq(),
                playlist_id: "source".to_owned(),
            },
            target: PlatformId::new(target),
            target_playlist_id: None,
            new_playlist_title: None,
            status: TransferJobStatus::AwaitingConfirmation,
            created_at: 100,
            updated_at: 100,
            tracks: Vec::new(),
        }
    }

    #[test]
    fn capabilities_do_not_advertise_unverified_qq_write_target() {
        let capabilities = capabilities();
        let qq = capabilities
            .platforms
            .iter()
            .find(|platform| platform.platform_id == PlatformId::qq())
            .expect("qq capability");
        assert!(qq.read_playlists);
        assert!(qq.read_catalog);
        assert!(!qq.write_playlists);
        assert!(capabilities.executable_targets.iter().any(|target| {
            target.source_platform == PlatformId::qq() && target.target_platform.as_str() == "local"
        }));
        assert!(capabilities.executable_targets.iter().any(|target| {
            target.source_platform.as_str() == "local" && target.target_platform.as_str() == "local"
        }));
        assert!(
            !capabilities
                .executable_targets
                .iter()
                .any(|target| target.target_platform == PlatformId::qq())
        );
        assert!(!can_write_playlists(&PlatformId::qq()));
        assert!(can_write_playlists(&PlatformId::new("local")));
    }

    #[test]
    fn track_identity_keeps_platform_and_track_id() {
        let qq = track_ref("qq", "same-id");
        let other = track_ref("other", "same-id");
        assert_ne!(qq.key(), other.key());
        assert!(!qq.same_track(&other));
        assert!(qq.same_track(&track_ref("qq", "same-id")));
    }

    #[test]
    fn state_reimport_preserves_local_id_per_account() -> Result<()> {
        let mut state = MusicTransferState::default();
        let first_id = state.upsert_playlist(sample_playlist(1, "liked"));
        let second_account_id = state.upsert_playlist(sample_playlist(2, "liked"));
        assert_ne!(first_id, second_account_id);
        assert_eq!(state.playlists.len(), 2);
        let mut updated = sample_playlist(1, "liked");
        updated.title = "更新后的歌单".to_owned();
        updated.imported_at = 200;
        let updated_id = state.upsert_playlist(updated);
        assert_eq!(updated_id, first_id);
        assert_eq!(state.playlists.len(), 2);
        assert_eq!(state.playlist(&first_id).unwrap().title, "更新后的歌单");
        Ok(())
    }

    #[test]
    fn job_ids_do_not_collide_within_same_second() {
        let mut state = MusicTransferState::default();
        let first = state.insert_job(sample_job("", "qq"));
        let second = state.insert_job(sample_job("", "qq"));
        assert_ne!(first, second);
        assert_eq!(state.jobs.len(), 2);
    }

    #[test]
    fn interrupted_writes_are_not_assumed_successful() {
        let mut state = MusicTransferState::default();
        let mut job = sample_job("job-1", "qq");
        job.status = TransferJobStatus::Writing;
        job.tracks.push(TransferTrackResult {
            status: TransferTrackStatus::PendingWrite,
            selection: Some(track_ref("qq", "target-1")),
            ..Default::default()
        });
        state.insert_job(job);
        assert!(state.recover_interrupted_jobs(200));
        let recovered = state.job("job-1").unwrap();
        assert_eq!(recovered.status, TransferJobStatus::PartialFailure);
        assert_eq!(
            recovered.tracks[0].status,
            TransferTrackStatus::NeedsVerification
        );
        assert!(
            recovered.tracks[0]
                .error
                .as_deref()
                .unwrap()
                .contains("待核实")
        );
        assert!(pending_write_plan(recovered).is_empty());
    }

    #[test]
    fn pending_write_plan_skips_written_and_duplicate_targets() {
        let mut job = sample_job("job-1", "qq");
        let mut written = TransferTrackResult {
            selection: Some(track_ref("qq", "already")),
            status: TransferTrackStatus::Written,
            ..Default::default()
        };
        written.source = track_ref("qq", "source-0");
        let mut matched = TransferTrackResult {
            selection: Some(track_ref("qq", "target-1")),
            status: TransferTrackStatus::Matched,
            ..Default::default()
        };
        matched.source = track_ref("qq", "source-1");
        let mut duplicate = TransferTrackResult {
            selection: Some(track_ref("qq", "target-1")),
            status: TransferTrackStatus::PendingWrite,
            ..Default::default()
        };
        duplicate.source = track_ref("qq", "source-2");
        let mut retry_written = TransferTrackResult {
            selection: Some(track_ref("qq", "already")),
            status: TransferTrackStatus::Failed,
            ..Default::default()
        };
        retry_written.source = track_ref("qq", "source-3");
        let mut failed_retry = TransferTrackResult {
            selection: Some(track_ref("qq", "target-2")),
            status: TransferTrackStatus::Failed,
            ..Default::default()
        };
        failed_retry.source = track_ref("qq", "source-4");
        let mut skipped = TransferTrackResult {
            selection: Some(track_ref("qq", "target-3")),
            status: TransferTrackStatus::Skipped,
            ..Default::default()
        };
        skipped.source = track_ref("qq", "source-5");
        job.tracks = vec![
            written,
            matched,
            duplicate,
            retry_written,
            failed_retry,
            skipped,
        ];

        let plan = pending_write_plan(&job);
        let keys: Vec<_> = plan.iter().map(PlatformTrackRef::key).collect();
        assert_eq!(
            keys,
            vec![
                ("qq".to_owned(), "target-1".to_owned()),
                ("qq".to_owned(), "target-2".to_owned())
            ]
        );
        assert_eq!(pending_write_plan(&sample_job("job-empty", "qq")).len(), 0);
    }

    #[test]
    fn track_updates_recompute_job_status() -> Result<()> {
        let mut state = MusicTransferState::default();
        let mut job = sample_job("job-1", "qq");
        job.tracks = vec![
            TransferTrackResult {
                selection: Some(track_ref("qq", "target-1")),
                status: TransferTrackStatus::PendingWrite,
                ..Default::default()
            },
            TransferTrackResult {
                status: TransferTrackStatus::PendingWrite,
                ..Default::default()
            },
        ];
        state.insert_job(job);
        state.update_track_status("job-1", 0, TransferTrackStatus::Written, None, 101)?;
        assert_eq!(
            state.job("job-1").unwrap().status,
            TransferJobStatus::Writing
        );
        state.update_track_status(
            "job-1",
            1,
            TransferTrackStatus::PendingWrite,
            Some("result unknown".to_owned()),
            102,
        )?;
        state.update_track_status(
            "job-1",
            1,
            TransferTrackStatus::NeedsVerification,
            Some("待核实".to_owned()),
            103,
        )?;
        let job = state.job("job-1").unwrap();
        assert_eq!(job.status, TransferJobStatus::PartialFailure);
        assert_eq!(job.updated_at, 103);
        assert!(
            state
                .update_track_status("missing", 0, TransferTrackStatus::Written, None, 104)
                .is_err()
        );
        assert!(
            state
                .update_track_status("job-1", 9, TransferTrackStatus::Written, None, 104)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn legacy_state_defaults_missing_fields_and_rejects_future_version() -> Result<()> {
        let mut legacy: MusicTransferState = serde_json::from_value(json!({
            "playlists": [{
                "id": "playlist-1",
                "source": {"platform_id": "qq", "playlist_id": "liked"},
                "title": "旧歌单"
            }]
        }))?;
        assert_eq!(legacy.format_version, 0);
        legacy.normalize()?;
        assert_eq!(legacy.format_version, MUSIC_TRANSFER_FORMAT_VERSION);
        assert_eq!(legacy.playlists[0].tracks.len(), 0);
        assert_eq!(legacy.playlists[0].account_id, None);

        let mut future: MusicTransferState = serde_json::from_value(json!({
            "format_version": MUSIC_TRANSFER_FORMAT_VERSION + 1
        }))?;
        assert!(future.normalize().is_err());
        Ok(())
    }
}
