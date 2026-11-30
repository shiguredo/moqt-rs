//! カタログから購読する track を選ぶ規則 (draft-ietf-moq-msf-02 §4.1 / §5.2)
//!
//! media track は `packaging: "loc"` で配送され (draft-ietf-moq-msf-02 §4.1 (LOC packaging) /
//! §5.2.4 (Packaging))、予約 role が content の種別を示す (§5.2.7 (Track role))。
//! track が宣言した namespace は catalog track の namespace を上書きし、宣言が無ければ
//! 継承する (§5.2.2 (Track namespace))。
//!
//! Sans I/O である。コーデックの対応可否は呼び出し側の述語で受け取り、I/O も時刻も持たない。

use crate::error::MessageError;
use crate::message::common::TrackNamespace;
use crate::msf::{
    MsfCatalog, MsfPackaging, MsfTrack, is_audio_codec, is_video_codec, parse_catalog_namespace,
};
use alloc::format;

/// 購読する track の種別
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackRole {
    /// 映像として購読する
    Video,
    /// 音声として購読する
    Audio,
}

/// 購読中の track の再生パラメータ
///
/// [`catalog_target_latency_ms`] が、購読する track と同じ render group に属する track の
/// `targetLatency` を求めるために使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscribedTrackLatency {
    /// カタログの `renderGroup` (§5.2.12 (Render group))
    pub render_group: Option<u64>,
    /// カタログの `targetLatency` (ミリ秒, §5.2.9 (Target latency))
    pub target_latency: Option<u64>,
}

/// track の購読に使う namespace を解決する
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は「track が宣言した namespace は継承した
/// namespace を上書きする」と定める。宣言が無ければ catalog track の namespace を継承する。
///
/// 宣言された namespace は §5.2.2 / §11.2 (Mapping catalog strings to MOQT byte values) の
/// `/` 区切り表現として [`parse_catalog_namespace`] で解決する。
///
/// # Errors
///
/// - 宣言された namespace が §5.2.2 の表現として不正: `InvalidCatalog`
/// - 解決した namespace が 0 フィールド: `InvalidCatalog`
pub fn resolve_track_namespace(
    track: &MsfTrack,
    inherited: &TrackNamespace,
) -> Result<TrackNamespace, MessageError> {
    let namespace = match track.namespace.as_deref() {
        Some(declared) => parse_catalog_namespace(declared).map_err(|e| {
            MessageError::InvalidCatalog(format!(
                "catalog media track {:?} has an invalid namespace {declared:?}: {e} \
                 ('/' separates namespace fields in the draft-ietf-moq-msf-02 form)",
                track.name
            ))
        })?,
        None => inherited.clone(),
    };
    if namespace.fields().is_empty() {
        return Err(MessageError::InvalidCatalog(format!(
            "catalog media track {:?} has an empty namespace",
            track.name
        )));
    }
    Ok(namespace)
}

/// media として購読してよい LOC packaging の track か
///
/// draft-ietf-moq-msf-02 §4.1 (LOC packaging) / §5.2.4 (Packaging): media track は
/// `packaging: "loc"` で配送する。timeline / moqlog / moqmetrics / catalog の track を
/// LOC として購読すると payload をデコードできない。
pub fn is_loc_packaging(track: &MsfTrack) -> bool {
    matches!(track.packaging, MsfPackaging::Loc)
}

/// 映像として購読してよい予約 role か
///
/// draft-ietf-moq-msf-02 §5.2.7 (Track role): `video` と `signlanguage` は映像、
/// `audio` / `audiodescription` は音声、`data` はどちらでもない。予約外の role は
/// アプリケーション定義のため、codec と packaging が合えば購読する。
pub fn role_allows_video(track: &MsfTrack) -> bool {
    match track.role.as_deref() {
        None | Some("video" | "signlanguage") => true,
        Some("audio" | "audiodescription" | "data") => false,
        Some(_) => true,
    }
}

/// 音声として購読してよい予約 role か
///
/// 予約 role の扱いは [`role_allows_video`] と同じである。
pub fn role_allows_audio(track: &MsfTrack) -> bool {
    match track.role.as_deref() {
        None | Some("audio" | "audiodescription") => true,
        Some("video" | "signlanguage" | "data") => false,
        Some(_) => true,
    }
}

/// 指定の種別として購読する最初の track を選ぶ
///
/// LOC packaging と予約 role を満たし、codec が種別に合い、かつ `supported` が真を返す
/// 最初の track を返す。`supported` は呼び出し側のデコーダが扱える codec かを表す述語である
/// (ライブラリは特定のコーデック実装に依存しない)。
pub fn select_track(
    catalog: &MsfCatalog,
    role: TrackRole,
    supported: impl Fn(&str) -> bool,
) -> Option<&MsfTrack> {
    catalog.tracks.iter().find(|track| {
        is_loc_packaging(track)
            && match role {
                TrackRole::Video => role_allows_video(track),
                TrackRole::Audio => role_allows_audio(track),
            }
            && track.codec.as_deref().is_some_and(|codec| {
                (match role {
                    TrackRole::Video => is_video_codec(codec),
                    TrackRole::Audio => is_audio_codec(codec),
                }) && supported(codec)
            })
    })
}

/// カタログの track から、購読する track の `targetLatency` (ミリ秒) を求める
///
/// 対象は購読する track の `renderGroup` に属する track に限る。`renderGroup` は
/// 「一緒に描画される track の集合」であり (draft-ietf-moq-msf-02 §5.2.12)、同じ group の
/// track は同じ `targetLatency` を持たなければならない (§5.2.8 の MUST)。購読する group が
/// 複数あるときは、時間軸が持てる値が 1 つだけであるため最大値をすべての購読 track に掛ける。
///
/// 購読する track が `renderGroup` を宣言していないときはその track 自身の値を使う。
/// 購読する track が 1 つも宣言していないときは group が分からないため、全 track の値を
/// 対象にする。値が無い track は無視し、複数の値があるときは安全側に倒して大きい方を採る。
/// 対象のどの track も持たないときは `None`。
pub fn catalog_target_latency_ms(
    tracks: &[MsfTrack],
    subscribed: &[SubscribedTrackLatency],
) -> Option<i64> {
    let values: alloc::vec::Vec<u64> = if subscribed.iter().all(|s| s.render_group.is_none()) {
        tracks.iter().filter_map(|t| t.target_latency).collect()
    } else {
        let mut values = alloc::vec::Vec::new();
        for s in subscribed {
            match s.render_group {
                Some(group) => values.extend(
                    tracks
                        .iter()
                        .filter(|t| t.render_group == Some(group))
                        .filter_map(|t| t.target_latency),
                ),
                None => values.extend(s.target_latency),
            }
        }
        values
    };
    values
        .into_iter()
        .max()
        .and_then(|value| i64::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    /// テスト用の track を作る
    fn track(
        name: &str,
        packaging: MsfPackaging,
        role: Option<&str>,
        codec: Option<&str>,
    ) -> MsfTrack {
        let mut track = MsfTrack::new(name.to_string(), packaging, true);
        track.role = role.map(ToString::to_string);
        track.codec = codec.map(ToString::to_string);
        track
    }

    /// テスト用の catalog track の namespace を作る
    fn namespace() -> TrackNamespace {
        crate::name::parse_namespace("moq-example")
            .expect("テスト用の namespace をパースできること")
    }

    /// 宣言された namespace を解決すること
    #[test]
    fn resolve_track_namespace_uses_the_declared_namespace() {
        let mut track = track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        track.namespace = Some("customer/live".to_string());
        let resolved =
            resolve_track_namespace(&track, &namespace()).expect("namespace を解決できること");
        assert_eq!(resolved.fields().len(), 2);
    }

    /// 宣言が無ければ catalog track の namespace を継承すること
    #[test]
    fn resolve_track_namespace_inherits_the_catalog_namespace() {
        let track = track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        assert_eq!(
            resolve_track_namespace(&track, &namespace()).expect("namespace を継承できること"),
            namespace()
        );
    }

    /// 不正な namespace は `InvalidCatalog` にすること
    #[test]
    fn resolve_track_namespace_rejects_an_invalid_namespace() {
        let mut track = track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        track.namespace = Some("a//b".to_string());
        assert!(matches!(
            resolve_track_namespace(&track, &namespace()),
            Err(MessageError::InvalidCatalog(_))
        ));
    }

    /// 予約 role から種別を判定すること
    ///
    /// draft-ietf-moq-msf-02 §5.2.7 (Track role)。
    #[test]
    fn roles_restrict_the_track_kind() {
        let video = track("v", MsfPackaging::Loc, Some("video"), None);
        let audio = track("a", MsfPackaging::Loc, Some("audio"), None);
        let data = track("d", MsfPackaging::Loc, Some("data"), None);
        assert!(role_allows_video(&video));
        assert!(!role_allows_audio(&video));
        assert!(role_allows_audio(&audio));
        assert!(!role_allows_video(&audio));
        assert!(!role_allows_video(&data));
        assert!(!role_allows_audio(&data));
    }

    /// role が無い track は codec 次第でどちらにも選べること
    #[test]
    fn a_missing_role_allows_both_kinds() {
        let track = track("unknown", MsfPackaging::Loc, None, Some("av01.0.08M.08"));
        assert!(role_allows_video(&track));
        assert!(role_allows_audio(&track));
    }

    /// LOC packaging 以外を選ばないこと
    #[test]
    fn selection_skips_non_loc_packaging() {
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(track(
            "timeline",
            MsfPackaging::MediaTimeline,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        catalog.tracks.push(track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        let selected =
            select_track(&catalog, TrackRole::Video, |_| true).expect("video を選ぶこと");
        assert_eq!(selected.name, "video");
    }

    /// 呼び出し側の codec 述語を満たす最初の track を選ぶこと
    #[test]
    fn selection_uses_the_supported_codec_predicate() {
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(track(
            "av1",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        catalog
            .tracks
            .push(track("vp8", MsfPackaging::Loc, Some("video"), Some("vp8")));
        let selected = select_track(&catalog, TrackRole::Video, |codec| codec == "vp8")
            .expect("vp8 を選ぶこと");
        assert_eq!(selected.name, "vp8");
    }

    /// render group が同じ track の targetLatency を使うこと
    #[test]
    fn target_latency_uses_the_render_group() {
        let mut catalog = MsfCatalog::new();
        let mut video = track("video", MsfPackaging::Loc, Some("video"), None);
        video.render_group = Some(1);
        video.target_latency = Some(200);
        let mut audio = track("audio", MsfPackaging::Loc, Some("audio"), None);
        audio.render_group = Some(1);
        audio.target_latency = Some(300);
        let mut other = track("other", MsfPackaging::Loc, Some("video"), None);
        other.render_group = Some(2);
        other.target_latency = Some(900);
        catalog.tracks.extend([video, audio, other]);

        let subscribed = [SubscribedTrackLatency {
            render_group: Some(1),
            target_latency: Some(200),
        }];
        assert_eq!(
            catalog_target_latency_ms(&catalog.tracks, &subscribed),
            Some(300),
            "同じ render group の最大値を採ること"
        );
    }

    /// render group を宣言していない場合は全 track の最大値を採ること
    #[test]
    fn target_latency_falls_back_to_all_tracks() {
        let mut catalog = MsfCatalog::new();
        let mut video = track("video", MsfPackaging::Loc, Some("video"), None);
        video.target_latency = Some(200);
        let mut audio = track("audio", MsfPackaging::Loc, Some("audio"), None);
        audio.target_latency = Some(300);
        catalog.tracks.extend([video, audio]);

        let subscribed = [SubscribedTrackLatency {
            render_group: None,
            target_latency: None,
        }];
        assert_eq!(
            catalog_target_latency_ms(&catalog.tracks, &subscribed),
            Some(300)
        );
    }
}
