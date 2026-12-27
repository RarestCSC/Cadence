//! 仅保存在本机的用户歌单。与 QQ 账号目录和迁移快照分离，不下载音频。
//! 所有成功修改都通过单一写入者原子替换 `local-playlists.json`。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use cadence_api::{Track, UserPlaylist, UserPlaylistId};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::music_transfer::{
    PlatformId, PlatformPlaylistRef, PlatformTrackRef, TransferPlaylist, TransferTrack,
};

pub const LOCAL_PLAYLISTS_FORMAT_VERSION: u32 = 1;
pub const LOCAL_PLATFORM: &str = "local";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct LocalTrack {
    pub reference: PlatformTrackRef,
    pub alternatives: Vec<PlatformTrackRef>,
    pub title: String,
    pub artists: String,
    pub album: String,
    pub album_mid: String,
    pub cover_url: Option<String>,
    pub duration_seconds: u64,
    pub source_label: String,
    pub unplayable_reason: Option<String>,
}

impl LocalTrack {
    pub fn from_track(track: &Track) -> Self {
        let platform = if track.source_platform.trim().is_empty() {
            "qq"
        } else {
            track.source_platform.trim()
        };
        let track_id = if platform == "itunes" {
            track.mid.strip_prefix("itunes:").unwrap_or(&track.mid)
        } else {
            track.mid.as_str()
        };
        let source_label = if track.source_label.trim().is_empty() {
            platform_label(&PlatformId::new(platform)).to_owned()
        } else {
            track.source_label.clone()
        };
        let unplayable_reason = (!matches!(platform, "qq" | "itunes")).then(|| {
            format!(
                "该曲目仅保存了 {source_label} 目录引用，尚未接入可验证的播放音源，不会下载音频"
            )
        });
        let alternatives = track
            .alternatives
            .iter()
            .map(|alternative| PlatformTrackRef {
                platform_id: PlatformId::new(alternative.platform_id.clone()),
                track_id: alternative.track_id.clone(),
                private_data: None,
            })
            .collect();
        Self {
            reference: PlatformTrackRef {
                platform_id: PlatformId::new(platform),
                track_id: track_id.to_owned(),
                private_data: None,
            },
            alternatives,
            title: track.title.clone(),
            artists: track.artists.clone(),
            album: track.album.clone(),
            album_mid: track.album_mid.clone(),
            cover_url: track.cover_url.clone(),
            duration_seconds: track.duration_seconds,
            source_label,
            unplayable_reason,
        }
    }

    pub fn from_qq_track(track: &Track) -> Self {
        Self {
            reference: PlatformTrackRef {
                platform_id: PlatformId::qq(),
                track_id: track.mid.clone(),
                private_data: None,
            },
            alternatives: Vec::new(),
            title: track.title.clone(),
            artists: track.artists.clone(),
            album: track.album.clone(),
            album_mid: track.album_mid.clone(),
            cover_url: track.cover_url.clone(),
            duration_seconds: track.duration_seconds,
            source_label: "QQ 音乐".to_owned(),
            unplayable_reason: None,
        }
    }

    pub fn from_transfer_track(track: &TransferTrack) -> Self {
        let source_label = platform_label(&track.reference.platform_id).to_owned();
        let unplayable_reason = (!matches!(track.reference.platform_id.as_str(), "qq" | "itunes"))
            .then(|| {
                format!(
                    "该曲目仅保存了 {source_label} 目录引用，尚未接入可验证的播放音源，不会下载音频"
                )
            });
        Self {
            reference: PlatformTrackRef {
                platform_id: track.reference.platform_id.clone(),
                track_id: track.reference.track_id.clone(),
                private_data: None,
            },
            alternatives: Vec::new(),
            title: track.title.clone(),
            artists: track.artists.clone(),
            album: track.album.clone(),
            album_mid: String::new(),
            cover_url: None,
            duration_seconds: track.duration_seconds,
            source_label,
            unplayable_reason,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.reference.is_complete() && !self.title.trim().is_empty()
    }

    pub fn track_key(&self) -> (String, String) {
        self.reference.key()
    }

    /// 转换成播放队列中的稳定曲目；跨平台使用带前缀的 mid，避免与 QQ mid 冲突。
    pub fn to_track(&self) -> Track {
        let mid = if self.reference.platform_id.as_str() == "qq" {
            self.reference.track_id.clone()
        } else {
            format!(
                "{}:{}",
                self.reference.platform_id.as_str(),
                self.reference.track_id
            )
        };
        Track {
            source_platform: self.reference.platform_id.as_str().to_owned(),
            source_label: self.source_label.clone(),
            alternatives: self
                .alternatives
                .iter()
                .map(|reference| cadence_api::TrackSourceRef {
                    platform_id: reference.platform_id.as_str().to_owned(),
                    track_id: reference.track_id.clone(),
                    private_data: None,
                })
                .collect(),
            song_id: None,
            song_type: 0,
            mid,
            media_mid: None,
            standard_size_bytes: None,
            high_size_bytes: None,
            lossless_size_bytes: None,
            hi_res_size_bytes: None,
            atmos_stereo_size_bytes: None,
            atmos_surround_size_bytes: None,
            master_size_bytes: None,
            title: self.title.clone(),
            artists: self.artists.clone(),
            artist_details: Vec::new(),
            album: self.album.clone(),
            album_mid: self.album_mid.clone(),
            cover_url: self.cover_url.clone(),
            duration_seconds: self.duration_seconds,
        }
    }

    pub fn queue_track(&self) -> Track {
        self.to_track()
    }
}

pub fn platform_label(platform: &PlatformId) -> &'static str {
    match platform.as_str() {
        "qq" => "QQ 音乐",
        "local" => "本地歌单",
        "kw" => "酷我音乐",
        "kg" => "酷狗音乐",
        "tx" => "QQ 音乐（LX）",
        "wy" => "网易云音乐",
        "mg" => "咪咕音乐",
        "itunes" => "Apple iTunes 目录",
        _ => "外部目录",
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct LocalPlaylist {
    pub id: String,
    pub title: String,
    pub tracks: Vec<LocalTrack>,
    pub created_at: u64,
    pub updated_at: u64,
    pub revision: u64,
    pub origin: Option<PlatformPlaylistRef>,
}

impl LocalPlaylist {
    pub fn as_user_playlist(&self) -> UserPlaylist {
        let cover_url = self.tracks.iter().find_map(|track| track.cover_url.clone());
        UserPlaylist {
            id: UserPlaylistId::Local {
                id: self.id.clone(),
            },
            title: self.title.clone(),
            cover_url,
            description: "仅保存在本机".to_owned(),
            owner: String::new(),
            owner_avatar_url: None,
            track_count: self.tracks.len() as u64,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct LocalOperation {
    pub playlist_id: String,
    pub added: u64,
    pub duplicates: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct LocalPlaylistsState {
    pub format_version: u32,
    pub playlists: Vec<LocalPlaylist>,
    pub operations: BTreeMap<String, LocalOperation>,
}

impl Default for LocalPlaylistsState {
    fn default() -> Self {
        Self {
            format_version: LOCAL_PLAYLISTS_FORMAT_VERSION,
            playlists: Vec::new(),
            operations: BTreeMap::new(),
        }
    }
}

impl LocalPlaylistsState {
    pub fn normalize(&mut self) -> Result<()> {
        if self.format_version == 0 {
            self.format_version = LOCAL_PLAYLISTS_FORMAT_VERSION;
        }
        ensure!(
            self.format_version == LOCAL_PLAYLISTS_FORMAT_VERSION,
            "local-playlists.json 格式版本 {} 不受当前版本支持",
            self.format_version
        );
        let mut playlist_ids = HashSet::new();
        for playlist in &mut self.playlists {
            playlist.title = playlist.title.trim().chars().take(120).collect();
            ensure!(!playlist.id.trim().is_empty(), "本地歌单缺少稳定 ID");
            ensure!(
                playlist_ids.insert(playlist.id.clone()),
                "local-playlists.json 中存在重复的本地歌单 ID"
            );
            if playlist.title.is_empty() {
                playlist.title = "未命名歌单".to_owned();
            }
            ensure!(playlist.tracks.len() <= 10_000, "本地歌单曲目数量超过上限");
            let mut seen = HashSet::new();
            playlist
                .tracks
                .retain(|track| track.is_complete() && seen.insert(track.track_key()));
        }
        Ok(())
    }

    pub fn playlist(&self, id: &str) -> Option<&LocalPlaylist> {
        self.playlists.iter().find(|playlist| playlist.id == id)
    }

    pub fn playlist_mut(&mut self, id: &str) -> Option<&mut LocalPlaylist> {
        self.playlists.iter_mut().find(|playlist| playlist.id == id)
    }

    fn next_playlist_id(&self, now: u64) -> String {
        let base = format!("local-playlist-{now}");
        if self.playlist(&base).is_none() {
            return base;
        }
        let mut suffix = 2_u64;
        loop {
            let candidate = format!("{base}-{suffix}");
            if self.playlist(&candidate).is_none() {
                return candidate;
            }
            suffix += 1;
        }
    }

    fn operation_result(
        &self,
        operation_id: Option<&str>,
        playlist_id: &str,
        added: u64,
        duplicates: u64,
    ) -> Option<LocalOperation> {
        operation_id
            .and_then(|id| self.operations.get(id))
            .cloned()
            .or_else(|| {
                self.playlist(playlist_id).map(|playlist| LocalOperation {
                    playlist_id: playlist.id.clone(),
                    added,
                    duplicates,
                    revision: playlist.revision,
                })
            })
    }

    /// 创建歌单；传入同一操作 ID 重试时返回原结果，不重复创建。
    pub fn create_playlist(
        &mut self,
        title: &str,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        if let Some(operation) = operation_id.and_then(|id| self.operations.get(id))
            && self.playlist(&operation.playlist_id).is_some()
        {
            return Ok(operation.clone());
        }
        let mut title: String = title.trim().chars().take(120).collect();
        if title.is_empty() {
            title = "新建本地歌单".to_owned();
        }
        let id = self.next_playlist_id(now);
        self.playlists.push(LocalPlaylist {
            id: id.clone(),
            title,
            tracks: Vec::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            origin: None,
        });
        let operation = LocalOperation {
            playlist_id: id,
            added: 0,
            duplicates: 0,
            revision: 1,
        };
        if let Some(operation_id) = operation_id {
            self.operations
                .insert(operation_id.to_owned(), operation.clone());
        }
        Ok(operation)
    }

    pub fn rename_playlist(&mut self, id: &str, title: &str, now: u64) -> Result<()> {
        let title: String = title.trim().chars().take(120).collect();
        ensure!(!title.is_empty(), "歌单名称不能为空");
        let playlist = self
            .playlist_mut(id)
            .context("本地歌单不存在，可能已被删除")?;
        if playlist.title != title {
            playlist.title = title;
            playlist.updated_at = now;
            playlist.revision = playlist.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn delete_playlist(&mut self, id: &str) -> Result<LocalPlaylist> {
        let index = self
            .playlists
            .iter()
            .position(|playlist| playlist.id == id)
            .context("本地歌单不存在，可能已被删除")?;
        Ok(self.playlists.remove(index))
    }

    /// 向歌单追加曲目；按平台 + 原生 ID 去重并保持导入顺序。
    pub fn append_tracks(
        &mut self,
        playlist_id: &str,
        tracks: impl IntoIterator<Item = LocalTrack>,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        if let Some(operation) = operation_id.and_then(|id| self.operations.get(id))
            && self.playlist(&operation.playlist_id).is_some()
        {
            return Ok(operation.clone());
        }
        // 先完整校验再修改，任何无效项都不会造成部分写入。
        let incoming: Vec<LocalTrack> = tracks.into_iter().collect();
        ensure!(
            incoming.iter().all(LocalTrack::is_complete),
            "曲目缺少有效引用或标题"
        );
        let playlist = self
            .playlist_mut(playlist_id)
            .context("目标本地歌单不存在，请重新选择")?;
        let mut seen: HashSet<(String, String)> =
            playlist.tracks.iter().map(LocalTrack::track_key).collect();
        let mut added = 0_u64;
        let mut duplicates = 0_u64;
        for mut track in incoming {
            let key = track.track_key();
            if !seen.insert(key) {
                duplicates += 1;
                // 已有同一平台曲目时保留原顺序，仅补全缺失的可选来源。
                if let Some(existing) = playlist
                    .tracks
                    .iter_mut()
                    .find(|item| item.track_key() == track.track_key())
                {
                    for alternative in track.alternatives.drain(..) {
                        if alternative.is_complete()
                            && !existing.alternatives.contains(&alternative)
                        {
                            existing.alternatives.push(alternative);
                        }
                    }
                }
                continue;
            }
            track
                .alternatives
                .retain(|alternative| alternative.is_complete());
            track.alternatives.sort_by(|a, b| {
                (a.platform_id.as_str(), a.track_id.as_str())
                    .cmp(&(b.platform_id.as_str(), b.track_id.as_str()))
            });
            track.alternatives.dedup();
            playlist.tracks.push(track);
            added += 1;
        }
        if added > 0 {
            playlist.updated_at = now;
            playlist.revision = playlist.revision.saturating_add(1);
        }
        let operation = LocalOperation {
            playlist_id: playlist.id.clone(),
            added,
            duplicates,
            revision: playlist.revision,
        };
        if let Some(operation_id) = operation_id {
            self.operations
                .insert(operation_id.to_owned(), operation.clone());
        }
        Ok(operation)
    }

    pub fn remove_track(
        &mut self,
        playlist_id: &str,
        index: usize,
        now: u64,
    ) -> Result<LocalTrack> {
        let playlist = self
            .playlist_mut(playlist_id)
            .context("本地歌单不存在，可能已被删除")?;
        ensure!(index < playlist.tracks.len(), "曲目不在该本地歌单中");
        let track = playlist.tracks.remove(index);
        playlist.updated_at = now;
        playlist.revision = playlist.revision.saturating_add(1);
        Ok(track)
    }

    /// 将本地歌单完整复制到另一个本地歌单或新歌单，保留曲目顺序和元数据并幂等去重。
    pub fn copy_playlist(
        &mut self,
        source_id: &str,
        target_id: Option<&str>,
        new_title: Option<&str>,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        if let Some(operation) = operation_id.and_then(|id| self.operations.get(id))
            && self.playlist(&operation.playlist_id).is_some()
        {
            return Ok(operation.clone());
        }
        let source = self
            .playlist(source_id)
            .cloned()
            .context("来源本地歌单不存在，可能已被删除")?;
        let target_id = match target_id {
            Some(id) => id.to_owned(),
            None => {
                let title = new_title
                    .filter(|title| !title.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{} 副本", source.title));
                let created = self.create_playlist(&title, now, None)?;
                if let Some(playlist) = self.playlist_mut(&created.playlist_id) {
                    playlist.origin = Some(PlatformPlaylistRef {
                        platform_id: PlatformId::new(LOCAL_PLATFORM),
                        playlist_id: source.id.clone(),
                    });
                }
                created.playlist_id
            }
        };
        self.append_tracks(&target_id, source.tracks, now, operation_id)
    }

    /// 将迁移快照完整追加到已有歌单或新建的歌单。以快照当前版本和操作 ID 保证重试幂等。
    pub fn import_transfer_snapshot(
        &mut self,
        snapshot: &TransferPlaylist,
        target_playlist_id: Option<&str>,
        new_title: Option<&str>,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        if let Some(operation) = operation_id.and_then(|id| self.operations.get(id))
            && self.playlist(&operation.playlist_id).is_some()
        {
            return Ok(operation.clone());
        }
        let tracks = snapshot
            .tracks
            .iter()
            .map(LocalTrack::from_transfer_track)
            .collect::<Vec<_>>();
        let target_id = match target_playlist_id {
            Some(id) => id.to_owned(),
            None => {
                let title = new_title
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or(&snapshot.title);
                let created = self.create_playlist(title, now, None)?;
                if let Some(playlist) = self.playlist_mut(&created.playlist_id) {
                    playlist.origin = Some(snapshot.source.clone());
                }
                created.playlist_id
            }
        };
        self.append_tracks(&target_id, tracks, now, operation_id)
    }
}

pub struct LocalPlaylistsStore;

impl LocalPlaylistsStore {
    pub fn default_path() -> Result<PathBuf> {
        let dirs =
            ProjectDirs::from("dev", "cadence", "Cadence").context("无法确定 Cadence 配置目录")?;
        Ok(dirs.config_dir().join("local-playlists.json"))
    }

    pub fn load_from(path: &Path) -> Result<LocalPlaylistsState> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(LocalPlaylistsState::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("无法读取 {}", path.display()));
            }
        };
        let mut state: LocalPlaylistsState = serde_json::from_str(&contents)
            .with_context(|| format!("无法解析 {}", path.display()))?;
        state.normalize()?;
        Ok(state)
    }

    pub fn save_to(path: &Path, state: &LocalPlaylistsState) -> Result<()> {
        let mut normalized = state.clone();
        normalized.normalize()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("无法创建本地歌单目录 {}", parent.display()))?;
        }
        let temporary = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(&normalized).context("无法序列化本地歌单")?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temporary)
            .with_context(|| format!("无法打开临时本地歌单文件 {}", temporary.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("无法写入 {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("无法同步 {}", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, path)
            .with_context(|| format!("无法替换本地歌单文件 {}", path.display()))?;
        Ok(())
    }
}

pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 应用持有的本地歌单存储；每次成功修改先原子写盘，再发布到内存状态。
pub struct LocalPlaylists {
    pub state: LocalPlaylistsState,
    path: Option<PathBuf>,
    pub load_error: Option<String>,
}

impl LocalPlaylists {
    pub fn load() -> Self {
        match LocalPlaylistsStore::default_path() {
            Ok(path) => Self::load_path(path),
            Err(error) => Self {
                state: LocalPlaylistsState::default(),
                path: None,
                load_error: Some(format!("无法确定本地歌单数据目录：{error:#}")),
            },
        }
    }

    pub fn load_path(path: PathBuf) -> Self {
        match LocalPlaylistsStore::load_from(&path) {
            Ok(state) => Self {
                state,
                path: Some(path),
                load_error: None,
            },
            Err(error) => Self {
                state: LocalPlaylistsState::default(),
                path: Some(path),
                load_error: Some(format!("本地歌单读取失败：{error:#}")),
            },
        }
    }

    pub fn commit(&mut self, candidate: LocalPlaylistsState) -> Result<()> {
        if let Some(error) = &self.load_error {
            anyhow::bail!("{error}；为避免覆盖原文件，已阻止修改本地歌单");
        }
        let path = self.path.as_ref().context("本地歌单存储路径不可用")?;
        LocalPlaylistsStore::save_to(path, &candidate)
            .with_context(|| "无法保存本地歌单，原数据保持不变")?;
        self.state = candidate;
        Ok(())
    }

    pub fn create_playlist(
        &mut self,
        title: &str,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        let mut next = self.state.clone();
        let operation = next.create_playlist(title, now, operation_id)?;
        self.commit(next)?;
        Ok(operation)
    }

    pub fn rename_playlist(&mut self, id: &str, title: &str, now: u64) -> Result<()> {
        let mut next = self.state.clone();
        next.rename_playlist(id, title, now)?;
        self.commit(next)
    }

    pub fn delete_playlist(&mut self, id: &str) -> Result<LocalPlaylist> {
        let mut next = self.state.clone();
        let deleted = next.delete_playlist(id)?;
        self.commit(next)?;
        Ok(deleted)
    }

    pub fn append_tracks(
        &mut self,
        playlist_id: &str,
        tracks: impl IntoIterator<Item = LocalTrack>,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        let mut next = self.state.clone();
        let operation = next.append_tracks(playlist_id, tracks, now, operation_id)?;
        self.commit(next)?;
        Ok(operation)
    }

    pub fn remove_track(
        &mut self,
        playlist_id: &str,
        index: usize,
        now: u64,
    ) -> Result<LocalTrack> {
        let mut next = self.state.clone();
        let removed = next.remove_track(playlist_id, index, now)?;
        self.commit(next)?;
        Ok(removed)
    }

    pub fn import_transfer_snapshot(
        &mut self,
        snapshot: &TransferPlaylist,
        target_playlist_id: Option<&str>,
        new_title: Option<&str>,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        let mut next = self.state.clone();
        let operation = next.import_transfer_snapshot(
            snapshot,
            target_playlist_id,
            new_title,
            now,
            operation_id,
        )?;
        self.commit(next)?;
        Ok(operation)
    }

    pub fn copy_playlist(
        &mut self,
        source_id: &str,
        target_id: Option<&str>,
        new_title: Option<&str>,
        now: u64,
        operation_id: Option<&str>,
    ) -> Result<LocalOperation> {
        let mut next = self.state.clone();
        let operation = next.copy_playlist(source_id, target_id, new_title, now, operation_id)?;
        self.commit(next)?;
        Ok(operation)
    }

    pub fn local_playlist(&self, id: &str) -> Option<&LocalPlaylist> {
        self.state.playlist(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, platform: &str) -> LocalTrack {
        LocalTrack {
            reference: PlatformTrackRef {
                platform_id: PlatformId::new(platform),
                track_id: id.to_owned(),
                private_data: None,
            },
            title: format!("track-{id}"),
            artists: "artist".to_owned(),
            duration_seconds: 200,
            source_label: platform_label(&PlatformId::new(platform)).to_owned(),
            unplayable_reason: (platform != "qq").then(|| "仅目录引用".to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn local_multiple_playlists_copy_and_dedup_idempotent() -> Result<()> {
        let mut state = LocalPlaylistsState::default();
        let first = state.create_playlist("第一张", 10, Some("create-first"))?;
        let repeat = state.create_playlist("重试", 11, Some("create-first"))?;
        assert_eq!(first.playlist_id, repeat.playlist_id);
        assert_eq!(state.playlists.len(), 1);
        let second = state.create_playlist("第二张", 12, None)?;
        assert_ne!(first.playlist_id, second.playlist_id);

        let added = state.append_tracks(
            &first.playlist_id,
            vec![
                track("qq-1", "qq"),
                track("itunes:2", "itunes"),
                track("qq-1", "qq"),
            ],
            20,
            Some("add-batch"),
        )?;
        assert_eq!(added.added, 2);
        assert_eq!(added.duplicates, 1);
        assert_eq!(state.playlist(&first.playlist_id).unwrap().tracks.len(), 2);
        // 同一操作 ID 重试返回原结果，不重复追加。
        let retried = state.append_tracks(
            &first.playlist_id,
            vec![track("qq-3", "qq")],
            30,
            Some("add-batch"),
        )?;
        assert_eq!(retried.added, 2);
        assert_eq!(state.playlist(&first.playlist_id).unwrap().tracks.len(), 2);

        let copy = state.copy_playlist(
            &first.playlist_id,
            Some(&second.playlist_id),
            None,
            40,
            Some("copy-batch"),
        )?;
        assert_eq!(copy.added, 2);
        let copied = state.playlist(&second.playlist_id).unwrap();
        assert_eq!(copied.tracks[0].reference.track_id, "qq-1");
        assert_eq!(copied.tracks[1].reference.track_id, "itunes:2");
        let copied_again = state.copy_playlist(
            &first.playlist_id,
            Some(&second.playlist_id),
            None,
            50,
            Some("copy-batch"),
        )?;
        assert_eq!(copied_again.added, 2);
        assert_eq!(state.playlist(&second.playlist_id).unwrap().tracks.len(), 2);
        Ok(())
    }

    #[test]
    fn local_store_round_trip_and_corrupt_blocks_overwrite() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("local-playlists.json");
        let mut store = LocalPlaylists::load_path(path.clone());
        let created = store.create_playlist("离线歌单", 10, None)?;
        store.append_tracks(&created.playlist_id, vec![track("qq-9", "qq")], 11, None)?;
        let reloaded = LocalPlaylists::load_path(path.clone());
        assert!(reloaded.load_error.is_none());
        let playlist = reloaded.local_playlist(&created.playlist_id).unwrap();
        assert_eq!(playlist.title, "离线歌单");
        assert_eq!(playlist.tracks.len(), 1);

        std::fs::write(&path, b"{broken")?;
        let mut corrupt = LocalPlaylists::load_path(path.clone());
        assert!(corrupt.load_error.is_some());
        assert!(corrupt.create_playlist("不应覆盖", 20, None).is_err());
        assert_eq!(std::fs::read(&path)?, b"{broken");

        std::fs::write(&path, br#"{"format_version":99,"playlists":[]}"#)?;
        let mut future = LocalPlaylists::load_path(path.clone());
        assert!(future.load_error.is_some());
        assert!(future.create_playlist("不应覆盖", 21, None).is_err());
        assert_eq!(
            std::fs::read(&path)?,
            br#"{"format_version":99,"playlists":[]}"#
        );
        Ok(())
    }
}
