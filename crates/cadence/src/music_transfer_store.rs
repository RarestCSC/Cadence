//! `music-transfer.json` 的版本校验、恢复与原子替换。
//! 与 `settings.json` 分离，避免歌单快照和迁移历史混入偏好设置。

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use directories::ProjectDirs;

use crate::music_transfer::{MUSIC_TRANSFER_FORMAT_VERSION, MusicTransferState};

pub struct MusicTransferStore;

impl MusicTransferStore {
    pub fn default_path() -> Result<PathBuf> {
        let dirs =
            ProjectDirs::from("dev", "cadence", "Cadence").context("无法确定 Cadence 配置目录")?;
        Ok(dirs.config_dir().join("music-transfer.json"))
    }

    pub fn load_from(path: &Path) -> Result<MusicTransferState> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(MusicTransferState::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("无法读取 {}", path.display()));
            }
        };
        let mut state: MusicTransferState = serde_json::from_str(&contents)
            .with_context(|| format!("无法解析 {}", path.display()))?;
        state.normalize()?;
        state.recover_interrupted_jobs(unix_timestamp_secs());
        Ok(state)
    }

    pub fn save_to(path: &Path, state: &MusicTransferState) -> Result<()> {
        let mut normalized = state.clone();
        normalized.normalize()?;
        ensure!(
            normalized.format_version == MUSIC_TRANSFER_FORMAT_VERSION,
            "不支持的迁移数据格式版本"
        );
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("无法创建迁移数据目录 {}", parent.display()))?;
        }
        let temporary = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(&normalized).context("无法序列化迁移数据")?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)
            .with_context(|| format!("无法打开临时迁移数据文件 {}", temporary.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("无法写入 {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("无法同步 {}", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, path)
            .with_context(|| format!("无法替换迁移数据文件 {}", path.display()))?;
        Ok(())
    }
}

pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use serde_json::json;

    use super::*;
    use crate::music_transfer::{
        PlatformId, PlatformPlaylistRef, PlatformTrackRef, TransferJob, TransferJobStatus,
        TransferTrackResult, TransferTrackStatus,
    };

    #[test]
    fn round_trip_and_atomic_replace_preserve_previous_file() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("music-transfer.json");
        let temporary = path.with_extension("json.tmp");
        let mut state = MusicTransferState::default();
        let mut job = TransferJob {
            id: "job-1".to_owned(),
            source_playlist_id: "playlist-1".to_owned(),
            source_imported_at: 10,
            account_id: Some(10001),
            source: PlatformPlaylistRef {
                platform_id: PlatformId::qq(),
                playlist_id: "source".to_owned(),
            },
            target: PlatformId::qq(),
            target_playlist_id: None,
            new_playlist_title: None,
            status: TransferJobStatus::AwaitingConfirmation,
            created_at: 10,
            updated_at: 10,
            tracks: Vec::new(),
        };
        job.tracks.push(TransferTrackResult {
            source: PlatformTrackRef {
                platform_id: PlatformId::qq(),
                track_id: "track-1".to_owned(),
                private_data: None,
            },
            source_title: "歌曲".to_owned(),
            ..Default::default()
        });
        state.jobs.push(job);

        MusicTransferStore::save_to(&path, &state)?;
        let original = fs::read(&path)?;
        let loaded = MusicTransferStore::load_from(&path)?;
        assert_eq!(loaded.jobs.len(), 1);
        assert_eq!(loaded.jobs[0].id, "job-1");
        assert_eq!(loaded.format_version, MUSIC_TRANSFER_FORMAT_VERSION);

        let mut original_file = fs::File::open(&path)?;
        fs::write(&temporary, b"{\"format_version\":")?;
        assert_eq!(MusicTransferStore::load_from(&path)?.jobs.len(), 1);
        state.jobs[0].status = TransferJobStatus::Completed;
        MusicTransferStore::save_to(&path, &state)?;
        assert_eq!(
            MusicTransferStore::load_from(&path)?.jobs[0].status,
            TransferJobStatus::Completed
        );
        assert!(!temporary.exists());
        let mut previous = Vec::new();
        original_file.read_to_end(&mut previous)?;
        assert_eq!(previous, original);
        Ok(())
    }

    #[test]
    fn failed_save_keeps_existing_file_and_corrupt_file_is_reported() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("music-transfer.json");
        let state = MusicTransferState::default();
        MusicTransferStore::save_to(&path, &state)?;
        let original = fs::read(&path)?;
        fs::create_dir(path.with_extension("json.tmp"))?;
        let mut changed = state.clone();
        changed.jobs.push(TransferJob {
            id: "job-1".to_owned(),
            target: PlatformId::qq(),
            status: TransferJobStatus::AwaitingConfirmation,
            ..Default::default()
        });
        assert!(MusicTransferStore::save_to(&path, &changed).is_err());
        assert_eq!(fs::read(&path)?, original);
        fs::remove_dir(path.with_extension("json.tmp"))?;

        fs::write(&path, b"{broken")?;
        assert!(MusicTransferStore::load_from(&path).is_err());
        assert_eq!(fs::read(&path)?, b"{broken");
        Ok(())
    }

    #[test]
    fn legacy_fields_and_interrupted_jobs_recover_on_load() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("music-transfer.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "playlists": [{
                    "id": "playlist-1",
                    "source": {"platform_id": "qq", "playlist_id": "liked"},
                    "title": "旧快照"
                }],
                "jobs": [{
                    "id": "job-writing",
                    "target": "qq",
                    "status": "writing",
                    "tracks": [{
                        "status": "pending_write",
                        "selection": {"platform_id": "qq", "track_id": "target-1"}
                    }]
                }]
            }))?,
        )?;
        let loaded = MusicTransferStore::load_from(&path)?;
        assert_eq!(loaded.format_version, MUSIC_TRANSFER_FORMAT_VERSION);
        assert_eq!(loaded.playlists[0].title, "旧快照");
        assert!(loaded.playlists[0].tracks.is_empty());
        assert_eq!(loaded.jobs[0].status, TransferJobStatus::PartialFailure);
        assert_eq!(
            loaded.jobs[0].tracks[0].status,
            TransferTrackStatus::NeedsVerification
        );
        Ok(())
    }

    #[test]
    fn future_format_version_is_rejected() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("music-transfer.json");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "format_version": MUSIC_TRANSFER_FORMAT_VERSION + 1
            }))?,
        )?;
        let error = MusicTransferStore::load_from(&path)
            .err()
            .expect("future version error");
        assert!(error.to_string().contains("高于当前支持"));
        let mut state = MusicTransferState::default();
        state.format_version = MUSIC_TRANSFER_FORMAT_VERSION + 1;
        assert!(MusicTransferStore::save_to(&path, &state).is_err());
        Ok(())
    }
}
