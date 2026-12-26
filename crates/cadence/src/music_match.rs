//! 迁移预览的本地匹配评分。只比较已读取的源曲目与目标目录候选，不发起远端请求。

use std::collections::{BTreeSet, HashMap};

use crate::music_transfer::{
    PlatformTrackRef, TransferCandidate, TransferTrack, TransferTrackStatus,
};

pub const TITLE_WEIGHT: f32 = 0.55;
pub const ARTIST_WEIGHT: f32 = 0.35;
pub const DURATION_WEIGHT: f32 = 0.10;
pub const AUTO_MATCH_THRESHOLD: f32 = 0.82;
pub const AMBIGUITY_MARGIN: f32 = 0.08;
pub const UNMATCHED_THRESHOLD: f32 = 0.40;
pub const MISSING_DURATION_CAP: f32 = 0.74;
pub const CONFLICT_CONFIDENCE_CAP: f32 = 0.72;

fn normalized_text(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect()
}

/// 用于标题比较的归一化文本：转小写并忽略空白、标点和符号。
pub fn normalize_title(title: &str) -> String {
    normalized_text(title)
}

/// 歌手字段常由 `/`、`、`、`feat.` 等分隔；转成归一化歌手集合。
pub fn normalize_artists(artists: &str) -> BTreeSet<String> {
    let mut text = artists.to_lowercase();
    for separator in [
        "featuring",
        "feat.",
        "feat ",
        "ft.",
        "ft ",
        "/",
        "&",
        "、",
        "，",
        ";",
        "；",
        ",",
        "|",
        "×",
        " x ",
    ] {
        text = text.replace(separator, ",");
    }
    text.split(',')
        .map(normalized_text)
        .filter(|artist| !artist.is_empty())
        .collect()
}

fn bigram_dice(left: &str, right: &str) -> f32 {
    if left == right {
        return if left.is_empty() { 0.0 } else { 1.0 };
    }
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    if left.len() == 1 || right.len() == 1 {
        return 0.0;
    }
    let mut left_bigrams: HashMap<(char, char), usize> = HashMap::new();
    for pair in left.windows(2) {
        *left_bigrams.entry((pair[0], pair[1])).or_default() += 1;
    }
    let mut right_bigrams: HashMap<(char, char), usize> = HashMap::new();
    for pair in right.windows(2) {
        *right_bigrams.entry((pair[0], pair[1])).or_default() += 1;
    }
    let intersection: usize = left_bigrams
        .iter()
        .map(|(pair, count)| count.min(right_bigrams.get(pair).unwrap_or(&0)))
        .sum();
    let total = (left.len() - 1) + (right.len() - 1);
    (2 * intersection) as f32 / total as f32
}

fn title_score(source: &str, candidate: &str) -> (f32, Option<&'static str>) {
    let source = normalize_title(source);
    let candidate = normalize_title(candidate);
    if source.is_empty() || candidate.is_empty() {
        return (0.0, Some("缺少标题信息"));
    }
    if source == candidate {
        return (1.0, Some("标题一致"));
    }
    let similarity = bigram_dice(&source, &candidate);
    if similarity >= 0.5 {
        (similarity, Some("标题相似"))
    } else {
        (similarity, None)
    }
}

fn artist_score(
    source: &BTreeSet<String>,
    candidate: &BTreeSet<String>,
) -> (f32, Option<&'static str>) {
    if source.is_empty() || candidate.is_empty() {
        return (0.0, Some("缺少歌手信息"));
    }
    if source == candidate {
        return (1.0, Some("歌手一致"));
    }
    let intersection = source.intersection(candidate).count();
    if intersection == 0 {
        return (0.0, Some("歌手不一致"));
    }
    let union = source.union(candidate).count();
    let jaccard = intersection as f32 / union as f32;
    let primary_bonus = if source.first() == candidate.first() {
        0.25
    } else {
        0.0
    };
    (
        (jaccard * 0.75 + primary_bonus).min(1.0),
        Some("歌手部分匹配"),
    )
}

fn duration_score(
    source: &TransferTrack,
    candidate: &TransferTrack,
) -> (f32, bool, bool, Option<&'static str>) {
    if source.duration_seconds == 0 || candidate.duration_seconds == 0 {
        return (0.0, true, false, Some("缺少时长，需人工确认"));
    }
    let difference = source.duration_seconds.abs_diff(candidate.duration_seconds);
    let conflict = difference > 20 || difference.saturating_mul(5) > source.duration_seconds.max(1);
    let score = match difference {
        0..=2 => 1.0,
        3..=5 => 0.9,
        6..=10 => 0.65,
        11..=20 => 0.3,
        _ => 0.0,
    };
    if conflict {
        (score, false, true, Some("时长差异过大，需人工确认"))
    } else {
        (score, false, false, None)
    }
}

/// 对候选评分、稳定排序并按目标平台稳定 id 去重。精确平台 id 始终排在首位。
pub fn rank_candidates(
    source: &TransferTrack,
    candidates: impl IntoIterator<Item = TransferTrack>,
) -> Vec<TransferCandidate> {
    let source_title = normalize_title(&source.title);
    let source_artists = normalize_artists(&source.artists);
    let mut ranked = Vec::new();
    for track in candidates {
        if !track.reference.is_complete() {
            continue;
        }
        let exact_id =
            source.reference.is_complete() && track.reference.same_track(&source.reference);
        if exact_id {
            ranked.push(TransferCandidate {
                track,
                score: 1.0,
                exact_id: true,
                reasons: vec!["平台歌曲 ID 精确匹配".to_owned()],
            });
            continue;
        }

        let (title, title_reason) = title_score(&source_title, &track.title);
        let target_artists = normalize_artists(&track.artists);
        let (artist, artist_reason) = artist_score(&source_artists, &target_artists);
        let (duration, missing_duration, duration_conflict, duration_reason) =
            duration_score(source, &track);
        let mut score = title * TITLE_WEIGHT + artist * ARTIST_WEIGHT + duration * DURATION_WEIGHT;
        let mut reasons = Vec::new();
        if let Some(reason) = title_reason {
            reasons.push(reason.to_owned());
        }
        if let Some(reason) = artist_reason {
            reasons.push(reason.to_owned());
        }
        if let Some(reason) = duration_reason {
            reasons.push(reason.to_owned());
        }
        if missing_duration {
            score = score.min(MISSING_DURATION_CAP);
        }
        if duration_conflict || artist_reason == Some("歌手不一致") {
            score = score.min(CONFLICT_CONFIDENCE_CAP);
        }
        score = score.clamp(0.0, 1.0);
        if reasons.is_empty() && score > 0.0 {
            reasons.push("标题、歌手与时长综合评分".to_owned());
        }
        ranked.push(TransferCandidate {
            track,
            score,
            exact_id: false,
            reasons,
        });
    }

    ranked.sort_by(|left, right| {
        right
            .exact_id
            .cmp(&left.exact_id)
            .then_with(|| right.score.total_cmp(&left.score))
    });
    let mut seen = HashMap::new();
    let mut deduplicated = Vec::with_capacity(ranked.len());
    for candidate in ranked {
        let key = candidate.track.reference.key();
        if seen.insert(key, ()).is_none() {
            deduplicated.push(candidate);
        }
    }
    deduplicated
}

/// 根据排序后的候选给出预览建议状态；有多个相近候选时保留为歧义。
pub fn classify_candidates(candidates: &[TransferCandidate]) -> TransferTrackStatus {
    let Some(top) = candidates.first() else {
        return TransferTrackStatus::Unmatched;
    };
    if top.exact_id {
        return TransferTrackStatus::Matched;
    }
    if top.score < UNMATCHED_THRESHOLD {
        return TransferTrackStatus::Unmatched;
    }
    if let Some(second) = candidates.get(1)
        && top.score - second.score < AMBIGUITY_MARGIN
        && second.score >= UNMATCHED_THRESHOLD
    {
        return TransferTrackStatus::Ambiguous;
    }
    if top.score >= AUTO_MATCH_THRESHOLD {
        TransferTrackStatus::Matched
    } else {
        TransferTrackStatus::NeedsConfirmation
    }
}

/// 选择默认写入目标：仅唯一且高置信的匹配自动选中，其余保留候选等待用户确认。
pub fn default_selection(
    status: TransferTrackStatus,
    candidates: &[TransferCandidate],
) -> Option<PlatformTrackRef> {
    if status != TransferTrackStatus::Matched {
        return None;
    }
    candidates
        .first()
        .map(|candidate| candidate.track.reference.clone())
}

#[cfg(test)]
mod tests {
    use crate::music_transfer::{PlatformId, PlatformTrackRef};

    use super::*;

    fn reference(id: &str) -> PlatformTrackRef {
        PlatformTrackRef {
            platform_id: PlatformId::qq(),
            track_id: id.to_owned(),
            private_data: None,
        }
    }

    fn track(id: &str, title: &str, artists: &str, duration: u64) -> TransferTrack {
        TransferTrack {
            reference: reference(id),
            title: title.to_owned(),
            artists: artists.to_owned(),
            album: String::new(),
            duration_seconds: duration,
        }
    }

    fn status(source: &TransferTrack, candidates: Vec<TransferTrack>) -> TransferTrackStatus {
        let ranked = rank_candidates(source, candidates);
        classify_candidates(&ranked)
    }

    #[test]
    fn exact_platform_id_is_prioritized() {
        let source = track("source-id", "Title", "Artist", 200);
        let ranked = rank_candidates(
            &source,
            [
                track("same-metadata", "Title", "Artist", 200),
                track("source-id", "Different", "Other", 0),
            ],
        );
        assert_eq!(ranked[0].track.reference.track_id, "source-id");
        assert!(ranked[0].exact_id);
        assert_eq!(ranked[0].score, 1.0);
        assert_eq!(classify_candidates(&ranked), TransferTrackStatus::Matched);
        assert_eq!(
            default_selection(TransferTrackStatus::Matched, &ranked),
            Some(reference("source-id"))
        );
    }

    #[test]
    fn same_title_different_artist_is_not_auto_merged() {
        let source = track("source", "晴天", "周杰伦", 269);
        let ranked = rank_candidates(&source, [track("target", "晴天", "其他歌手", 269)]);
        assert_eq!(ranked.len(), 1);
        assert!(ranked[0].score < AUTO_MATCH_THRESHOLD);
        assert_eq!(
            classify_candidates(&ranked),
            TransferTrackStatus::NeedsConfirmation
        );
        assert!(
            ranked[0]
                .reasons
                .iter()
                .any(|reason| reason.contains("歌手不一致"))
        );
        assert!(default_selection(classify_candidates(&ranked), &ranked).is_none());
    }

    #[test]
    fn severe_duration_conflict_requires_confirmation() {
        let source = track("source", "Song", "Artist", 200);
        let ranked = rank_candidates(&source, [track("target", "Song", "Artist", 300)]);
        assert!(ranked[0].score < AUTO_MATCH_THRESHOLD);
        assert!(ranked[0].score <= CONFLICT_CONFIDENCE_CAP);
        assert_eq!(
            classify_candidates(&ranked),
            TransferTrackStatus::NeedsConfirmation
        );
        let close = rank_candidates(&source, [track("close", "Song", "Artist", 203)]);
        assert!(close[0].score >= AUTO_MATCH_THRESHOLD);
    }

    #[test]
    fn missing_duration_is_low_confidence_unless_exact_id() {
        let source = track("source", "Song", "Artist", 0);
        let ranked = rank_candidates(&source, [track("target", "Song", "Artist", 180)]);
        assert!(ranked[0].score <= MISSING_DURATION_CAP);
        assert_eq!(
            classify_candidates(&ranked),
            TransferTrackStatus::NeedsConfirmation
        );
        let ranked = rank_candidates(
            &track("source", "Song", "Artist", 180),
            [track("target", "Song", "Artist", 0)],
        );
        assert!(ranked[0].score <= MISSING_DURATION_CAP);
        assert_eq!(
            classify_candidates(&ranked),
            TransferTrackStatus::NeedsConfirmation
        );
        let exact = rank_candidates(&source, [track("source", "Song", "Artist", 0)]);
        assert_eq!(classify_candidates(&exact), TransferTrackStatus::Matched);
    }

    #[test]
    fn multiple_close_candidates_are_preserved_as_ambiguous() {
        let source = track("source", "Song", "Artist", 200);
        let ranked = rank_candidates(
            &source,
            [
                track("first", "Song", "Artist", 200),
                track("second", "Song", "Artist", 200),
            ],
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].score, ranked[1].score);
        assert_eq!(classify_candidates(&ranked), TransferTrackStatus::Ambiguous);
        assert!(default_selection(TransferTrackStatus::Ambiguous, &ranked).is_none());
    }

    #[test]
    fn duplicate_candidates_keep_only_best_scored_reference() {
        let source = track("source", "Song", "Artist", 200);
        let ranked = rank_candidates(
            &source,
            [
                track("target", "Song", "Other", 300),
                track("target", "Song", "Artist", 200),
                track("other", "Song", "Artist", 200),
            ],
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].track.reference.track_id, "target");
        assert_eq!(ranked[0].score, 1.0);
        assert_eq!(ranked[1].track.reference.track_id, "other");
    }

    #[test]
    fn empty_and_irrelevant_candidates_are_unmatched() {
        let source = track("source", "Song", "Artist", 200);
        assert_eq!(rank_candidates(&source, []).len(), 0);
        assert_eq!(status(&source, Vec::new()), TransferTrackStatus::Unmatched);
        let ranked = rank_candidates(
            &source,
            [track("target", "Completely Different", "Nobody", 400)],
        );
        assert_eq!(classify_candidates(&ranked), TransferTrackStatus::Unmatched);
    }

    #[test]
    fn artist_separators_normalize_to_set() {
        let left = normalize_artists("Artist A / Artist B");
        let right = normalize_artists("artist a、artist b");
        assert_eq!(left, right);
        assert_eq!(left.len(), 2);
        assert!(normalize_artists("Artist A feat. Artist B").contains("artista"));
        assert_eq!(normalize_title("Hello, World!"), "helloworld");
    }
}
