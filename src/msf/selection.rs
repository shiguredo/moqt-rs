//! カタログから購読する track を選ぶ規則 (draft-ietf-moq-msf-02 §4.1 / §5.2)
//!
//! media track は `packaging: "loc"` で配送され (draft-ietf-moq-msf-02 §4.1 (LOC packaging) /
//! §5.2.4 (Packaging))、予約 role が content の種別を示す (§5.2.7 (Track role))。
//! track が宣言した namespace は catalog track の namespace を上書きし、宣言が無ければ
//! 継承する (§5.2.2 (Track namespace))。
//!
//! draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) は packaging 値 `locmaf` を追加する。
//! `locmaf` の track は同じ version の受信側だけが購読できるため、選択の述語で version を
//! 検査する。Content Protection を持つ `locmaf` の track も購読候補にする。保護の有無は
//! カタログと CMAF Header の両方で判定する必要があるため、選択の述語ではなく呼び出し側が
//! track ごとに検査する。
//!
//! draft-ietf-moq-cmsf-02 §3 (CMAF Packaging) は packaging 値 `cmaf` を追加する。`cmaf` の
//! track は CMAF Header を initRef の initDataList entry で運ぶため、`initRef` の解決と
//! ヘッダの検査は呼び出し側が行う。CENC で保護された `cmaf` の track も購読候補にする。
//! 保護の有無、復号できるかどうかは呼び出し側が track ごとに検査し、復号できない保護
//! `cmaf` は次の候補へ進む。
//!
//! Sans I/O である。コーデックの対応可否は呼び出し側の述語で受け取り、I/O も時刻も持たない。

use crate::error::MessageError;
use crate::locmaf::LOCMAF_VERSION;
use crate::message::common::TrackNamespace;
use crate::msf::{
    CMSF_SAP_TYPE_EVENT_TYPE, MsfCatalog, MsfDependency, MsfInitDataKind, MsfPackaging, MsfTrack,
    is_audio_codec, is_video_codec, parse_catalog_namespace,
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

/// LOCMAF packaging の track を購読してよいか
///
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): `locmaf` の track は
/// `packagingMetadata` の `version` キーで packaging の版を通知する。受信側は、未対応の版の
/// track と `version` キーを持たない track を購読してはならない (MUST NOT)。本実装が対応する
/// 版は [`LOCMAF_VERSION`] だけである。
///
/// Content Protection を持つ track (draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection
/// Reference IDs)) も購読候補にする。保護の有無と保護スキームは、カタログの
/// `contentProtectionRefIDs` だけでなく CMAF Header の `tenc` / `schm` とも突き合わせる
/// 必要があるため、本述語では判定しない。
///
/// この仕様は draft 由来であり、将来の改訂で変更される可能性がある。
pub fn is_locmaf_packaging(track: &MsfTrack) -> bool {
    matches!(track.packaging, MsfPackaging::Locmaf)
        && track.locmaf_version() == Some(LOCMAF_VERSION)
}

/// loc 系列 (loc / locmaf) の packaging を持つ track か
///
/// `loc` packaging は draft-ietf-moq-msf-02 §4.1 (LOC packaging) の従来の packaging であり、
/// `locmaf` packaging は同じ source の Object payload だけを LOCMAF に変えたものである
/// (draft-einarsson-moq-locmaf-02 §5)。`is_loc_packaging` の意味は変えず、購読候補を
/// 広げるための述語をここに分けている。
///
/// [`select_track`] は候補をカタログの順に見て最初に条件を満たす track を返す。そのため、
/// 未対応の版の `locmaf` track をこの述語で除外しても、同じ source の `loc` track が
/// カタログに残っていればそちらが選ばれる (§5 の MAY)。
pub fn is_loc_family_packaging(track: &MsfTrack) -> bool {
    is_loc_packaging(track) || is_locmaf_packaging(track)
}

/// cmaf packaging の track か
///
/// draft-ietf-moq-cmsf-02 §3.7.1 (CMAF packaging type): `cmaf` は CMAF でパッケージした
/// メディアを MSF の枠組みで運ぶ packaging である。`locmaf` と異なり、media Object の
/// payload は CMAF chunk (moof + mdat) そのものである。
///
/// この仕様は draft 由来であり、将来の改訂で変更される可能性がある。
pub fn is_cmaf_packaging(track: &MsfTrack) -> bool {
    matches!(track.packaging, MsfPackaging::Cmaf)
}

/// media として購読してよい packaging (loc / locmaf / cmaf) の track か
///
/// [`is_loc_family_packaging`] と [`is_cmaf_packaging`] の論理和である。個々の述語の意味は
/// 変えず、[`select_track`] が使う「購読候補の packaging」をここに集約する。
///
/// cmaf は `initRef` の解決を要するが、参照先が `inline` または `track-property` で
/// あることはカタログの decode が検査する (draft-ietf-moq-cmsf-02 §3.1)。そのため
/// locmaf と違い、`initRef` の種類をこの述語では条件にしない。
pub fn is_supported_media_packaging(track: &MsfTrack) -> bool {
    is_loc_family_packaging(track) || is_cmaf_packaging(track)
}

/// `locmaf` の track の `initRef` が `inline` の initDataList entry を指すか
///
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): `initRef` は全 role で必須であり、
/// 参照先の entry の type は問わない。ただし本実装は CMAF Header を `inline` の Base64 から
/// しか取り出せないため、それ以外を指す track は購読候補にしない。
pub fn locmaf_init_ref_is_inline(catalog: &MsfCatalog, track: &MsfTrack) -> bool {
    let Some(init_ref) = track.init_ref.as_deref() else {
        return false;
    };
    catalog
        .init_data_list
        .iter()
        .find(|entry| entry.id == init_ref)
        .is_some_and(|entry| matches!(entry.kind, MsfInitDataKind::Inline))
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

/// 指定の種別として購読できる track をカタログの順に返す
///
/// media として購読できる packaging ([`is_supported_media_packaging`]) と予約 role を満たし、
/// codec が種別に合い、かつ `supported` が真を返す track を順に返す。`supported` は
/// 呼び出し側のデコーダが扱える codec かを表す述語である (ライブラリは特定のコーデック実装に
/// 依存しない)。
///
/// `locmaf` の track は購読できる版のときだけ候補になる。保護された track も候補になる
/// ため、保護の判定と録画の可否は呼び出し側が決める。同じ source を `loc` でも提供している
/// カタログでは、`locmaf` の track が版または `initRef` の理由で除外されても `loc` の
/// track が候補に残る。保護の判定など、カタログだけでは決まらない理由で候補を外す場合は、
/// 呼び出し側がこの反復を続けて次の候補を選ぶ。
pub fn select_track_candidates<'a>(
    catalog: &'a MsfCatalog,
    role: TrackRole,
    supported: impl Fn(&str) -> bool + 'a,
) -> impl Iterator<Item = &'a MsfTrack> + 'a {
    catalog.tracks.iter().filter(move |track| {
        is_supported_media_packaging(track)
            // `locmaf` の CMAF Header は `initRef` でしか得られない。参照先が `inline` の
            // entry でない track は購読できないため候補から外し、同じ source の `loc` が
            // あればそちらを選べるようにする (draft-einarsson-moq-locmaf-02 §5 / §6)。
            && (!matches!(track.packaging, MsfPackaging::Locmaf)
                || locmaf_init_ref_is_inline(catalog, track))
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

/// 指定の種別として購読する最初の track を選ぶ
///
/// [`select_track_candidates`] の先頭を返す。保護された track も候補になるため、保護の
/// 判定や初期化データの解決で候補を外す場合は、呼び出し側が [`select_track_candidates`]
/// を反復して次の候補を選ぶ。
pub fn select_track<'a>(
    catalog: &'a MsfCatalog,
    role: TrackRole,
    supported: impl Fn(&str) -> bool + 'a,
) -> Option<&'a MsfTrack> {
    select_track_candidates(catalog, role, supported).next()
}

/// 指定の eventType と media track 名に対応する event timeline track を選ぶ
///
/// draft-ietf-moq-msf-02 §8 (Event Timeline track) / §8.3 (Event Timeline Catalog
/// requirements): event timeline track は `packaging` を `eventtimeline` にし、`eventType` で
/// data の構造を宣言する。timeline が media track の Object を参照する場合、その media track は
/// `depends` に列挙する。CMSF-02 §3.8.2 (SAP Type timeline catalog requirements) は
/// SAP Type timeline について、`eventType` を [`CMSF_SAP_TYPE_EVENT_TYPE`] にし、`depends` に
/// 対象 media track 名ちょうど 1 要素を持たなければならないと定める。
///
/// この関数は `catalog.tracks` だけを走査する。`publishTracks` は catalog の publisher が
/// 逆方向に購読したい track であり、subscriber が受信する track ではないため対象にしない。
/// 既存の [`select_track`] / [`select_track_candidates`] も `tracks` だけを使う。
///
/// 条件を満たす track が複数ある場合は catalog の順で最初のものを返す。`depends` は track 名だけを
/// 持ち namespace を含まないため、同じ名前の track が複数 namespace にある場合の対応付けは
/// 呼び出し側が行う。返した track の namespace の解決は [`resolve_track_namespace`] を使う。
pub fn select_event_timeline_track<'a>(
    catalog: &'a MsfCatalog,
    event_type: &str,
    media_track_name: &str,
) -> Option<&'a MsfTrack> {
    catalog.tracks.iter().find(|track| {
        matches!(track.packaging, MsfPackaging::EventTimeline)
            && track.event_type.as_deref() == Some(event_type)
            && matches!(
                track.depends.as_slice(),
                [MsfDependency::TrackName(name)] if name.as_str() == media_track_name
            )
    })
}

/// SAP Type timeline track を対象 media track 名から選ぶ
///
/// [`select_event_timeline_track`] に [`CMSF_SAP_TYPE_EVENT_TYPE`] を渡す。SAP Type timeline
/// track は `packaging == EventTimeline`、`eventType == CMSF_SAP_TYPE_EVENT_TYPE`、
/// `depends == [MsfDependency::TrackName(media_track_name)]` を満たす必要がある
/// (draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements))。
///
/// `catalog.tracks` だけを対象にし、条件を満たす最初の track を返す。
pub fn select_sap_type_timeline_track<'a>(
    catalog: &'a MsfCatalog,
    media_track_name: &str,
) -> Option<&'a MsfTrack> {
    select_event_timeline_track(catalog, CMSF_SAP_TYPE_EVENT_TYPE, media_track_name)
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
    use alloc::vec;
    use alloc::vec::Vec;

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

    /// テスト用の locmaf track を catalog に追加する
    ///
    /// CMAF Header を `inline` の initDataList entry として持ち、`initRef` から参照する
    /// (draft-einarsson-moq-locmaf-02 §5 / §6)。
    fn push_locmaf_track(catalog: &mut MsfCatalog, name: &str, role: &str, codec: &str) -> usize {
        let init_id = format!("init-{name}");
        catalog.init_data_list.push(crate::msf::MsfInitData {
            id: init_id.clone(),
            kind: MsfInitDataKind::Inline,
            data: "AAAAHGZ0eXBjbWYy".to_string(),
        });
        let mut track = track(name, MsfPackaging::Locmaf, Some(role), Some(codec));
        track.packaging_metadata = Some("version=0.4".to_string());
        track.init_ref = Some(init_id);
        catalog.tracks.push(track);
        catalog.tracks.len() - 1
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

        // 予約外の custom role は種別を制限しない
        let custom = track("c", MsfPackaging::Loc, Some("custom-role"), None);
        assert!(role_allows_video(&custom));
        assert!(role_allows_audio(&custom));

        // 映像の予約 role (signlanguage) は音声として選ばない
        let sign = track("s", MsfPackaging::Loc, Some("signlanguage"), None);
        assert!(role_allows_video(&sign));
        assert!(!role_allows_audio(&sign));

        // 音声の予約 role (audiodescription) は映像として選ばない
        let described = track("ad", MsfPackaging::Loc, Some("audiodescription"), None);
        assert!(!role_allows_video(&described));
        assert!(role_allows_audio(&described));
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
        let mut timeline = track(
            "timeline",
            MsfPackaging::MediaTimeline,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        assert!(
            !is_loc_packaging(&timeline),
            "timeline は LOC とみなさないこと"
        );
        timeline.packaging = MsfPackaging::Catalog;
        assert!(
            !is_loc_packaging(&timeline),
            "catalog は LOC とみなさないこと"
        );
        let loc = track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        assert!(is_loc_packaging(&loc), "loc は LOC とみなすこと");
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(timeline);
        catalog.tracks.push(loc);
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

    /// `inline` 以外の `initRef` を指す locmaf を除外し、同じ source の loc を選ぶこと
    ///
    /// draft-einarsson-moq-locmaf-02 §5 / §6: CMAF Header は `initRef` で運ぶ。本実装は
    /// `inline` の Base64 からしか取り出せないため、それ以外を指す track は候補から外し、
    /// 同じ source の `loc` があればそちらを選ぶ。
    #[test]
    fn selection_falls_back_to_loc_when_the_locmaf_init_ref_is_not_inline() {
        let mut catalog = MsfCatalog::new();
        catalog.init_data_list.push(crate::msf::MsfInitData {
            id: "init-video".to_string(),
            kind: MsfInitDataKind::Inline,
            data: "AAAAHGZ0eXBjbWYy".to_string(),
        });
        // inline 以外の entry を指す `initRef` を持つ track を作る
        catalog.init_data_list.push(crate::msf::MsfInitData {
            id: "init-external".to_string(),
            kind: MsfInitDataKind::TrackProperty,
            data: "property".to_string(),
        });
        let mut locmaf = track(
            "video",
            MsfPackaging::Locmaf,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        locmaf.packaging_metadata = Some("version=0.4".to_string());
        locmaf.init_ref = Some("init-external".to_string());
        catalog.tracks.push(locmaf);
        catalog.tracks.push(track(
            "video-loc",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        let selected = select_track(&catalog, TrackRole::Video, |_| true).expect("loc を選ぶこと");
        assert_eq!(selected.name, "video-loc");
    }

    /// 対応する version を持つ locmaf packaging を選ぶこと
    ///
    /// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): `locmaf` の track は
    /// `packagingMetadata` の `version` キーで版を通知する。本実装が対応する 0.4 の
    /// track は購読候補になる。
    #[test]
    fn selection_accepts_a_supported_locmaf_version() {
        let mut catalog = MsfCatalog::new();
        push_locmaf_track(&mut catalog, "video", "video", "av01.0.08M.08");
        let selected =
            select_track(&catalog, TrackRole::Video, |_| true).expect("locmaf を選ぶこと");
        assert_eq!(selected.name, "video");
        assert!(
            !is_loc_packaging(selected),
            "is_loc_packaging の意味は変えず、locmaf を loc とみなさないこと"
        );
    }

    /// version を持たない locmaf packaging を選ばないこと
    ///
    /// draft-einarsson-moq-locmaf-02 §5 の MUST NOT に対応する。
    #[test]
    fn selection_skips_locmaf_without_a_version() {
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(track(
            "video",
            MsfPackaging::Locmaf,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        assert!(
            select_track(&catalog, TrackRole::Video, |_| true).is_none(),
            "version の無い locmaf を購読しないこと"
        );
    }

    /// 未対応の version の locmaf を除外し、同じ source の loc を選ぶこと
    ///
    /// draft-einarsson-moq-locmaf-02 §5: 未対応の版の track を購読してはならないが、
    /// 同じ source を別の packaging で提供している場合はそちらを選んでもよい (MAY)。
    #[test]
    fn selection_falls_back_to_loc_when_the_locmaf_version_is_unsupported() {
        let mut catalog = MsfCatalog::new();
        let mut locmaf = track(
            "video",
            MsfPackaging::Locmaf,
            Some("video"),
            Some("av01.0.08M.08"),
        );
        locmaf.packaging_metadata = Some("version=0.3".to_string());
        catalog.tracks.push(locmaf);
        catalog.tracks.push(track(
            "video-loc",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        let selected = select_track(&catalog, TrackRole::Video, |_| true).expect("loc を選ぶこと");
        assert_eq!(selected.name, "video-loc");
    }

    /// Content Protection を持つ locmaf packaging も選ぶこと
    ///
    /// 保護の有無と保護スキームはカタログと CMAF Header の両方で判定する必要があるため、
    /// 選択の述語では除外しない (draft-ietf-moq-cmsf-02 §5.2.2 / §5.3)。
    #[test]
    fn selection_accepts_a_protected_locmaf_track() {
        let mut catalog = MsfCatalog::new();
        let index = push_locmaf_track(&mut catalog, "video", "video", "av01.0.08M.08");
        catalog.tracks[index].content_protection_ref_ids = Some(vec!["drm".to_string()]);
        let selected = select_track(&catalog, TrackRole::Video, |_| true)
            .expect("保護された locmaf を選ぶこと");
        assert!(selected.content_protection_ref_ids.is_some());
    }

    /// テスト用の cmaf track を catalog に追加する
    ///
    /// cmaf の track も CMAF Header を `inline` の initDataList entry から参照する
    /// (draft-ietf-moq-cmsf-02 §3.1 は `inline` と `track-property` を許す)。参照先の
    /// type がこの 2 つであることはカタログの decode が検査するため、ここでは選択の述語だけを
    /// 対象にする。
    fn push_cmaf_track(catalog: &mut MsfCatalog, name: &str, role: &str, codec: &str) -> usize {
        let init_id = format!("init-{name}");
        catalog.init_data_list.push(crate::msf::MsfInitData {
            id: init_id.clone(),
            kind: MsfInitDataKind::Inline,
            data: "AAAAHGZ0eXBjbWYy".to_string(),
        });
        let mut track = track(name, MsfPackaging::Cmaf, Some(role), Some(codec));
        track.init_ref = Some(init_id);
        catalog.tracks.push(track);
        catalog.tracks.len() - 1
    }

    /// media として購読できる packaging に loc / locmaf / cmaf を含めること
    ///
    /// `is_loc_family_packaging` の意味は変えず、cmaf を含む述語を別に用意する。
    /// cmaf packaging は draft-ietf-moq-cmsf-02 §3.7.1 (CMAF packaging type) が追加した。
    #[test]
    fn supported_media_packaging_includes_cmaf_without_changing_the_loc_family() {
        let loc = track("loc", MsfPackaging::Loc, Some("video"), Some("vp8"));
        let mut locmaf = track("locmaf", MsfPackaging::Locmaf, Some("video"), Some("vp8"));
        locmaf.packaging_metadata = Some("version=0.4".to_string());
        let cmaf = track("cmaf", MsfPackaging::Cmaf, Some("video"), Some("vp8"));
        let timeline = track(
            "timeline",
            MsfPackaging::MediaTimeline,
            Some("video"),
            Some("vp8"),
        );

        assert!(
            is_supported_media_packaging(&loc),
            "loc は購読候補であること"
        );
        assert!(
            is_supported_media_packaging(&locmaf),
            "対応版の locmaf は購読候補であること"
        );
        assert!(
            is_supported_media_packaging(&cmaf),
            "cmaf は購読候補であること"
        );
        assert!(
            !is_supported_media_packaging(&timeline),
            "media でない packaging は購読候補にしないこと"
        );
        assert!(
            !is_loc_family_packaging(&cmaf),
            "is_loc_family_packaging の意味は変えないこと"
        );
    }

    /// cmaf packaging の track を選ぶこと
    ///
    /// draft-ietf-moq-cmsf-02 §3.7.1: cmaf の track は loc / locmaf と同じく media の購読候補
    /// である。
    #[test]
    fn selection_accepts_a_cmaf_track() {
        let mut catalog = MsfCatalog::new();
        push_cmaf_track(&mut catalog, "video", "video", "av01.0.08M.08");
        let selected = select_track(&catalog, TrackRole::Video, |_| true).expect("cmaf を選ぶこと");
        assert_eq!(selected.name, "video");
        assert!(is_cmaf_packaging(selected), "cmaf packaging として選ぶこと");
    }

    /// 保護された cmaf も購読候補に含めること
    ///
    /// ClearKey の CENC を復号できるため、保護された cmaf を選択の述語では除外しない。
    /// 保護の判定と鍵の有無による再生可否は呼び出し側が決める
    /// (draft-ietf-moq-cmsf-02 §5.2.2 / §5.3)。
    #[test]
    fn selection_accepts_a_protected_cmaf_track() {
        let mut catalog = MsfCatalog::new();
        let index = push_cmaf_track(&mut catalog, "video", "video", "av01.0.08M.08");
        catalog.tracks[index].content_protection_ref_ids = Some(vec!["drm".to_string()]);
        let selected =
            select_track(&catalog, TrackRole::Video, |_| true).expect("保護された cmaf を選ぶこと");
        assert_eq!(selected.name, "video");
        assert!(is_cmaf_packaging(selected));
    }

    /// カタログ順に候補を返し、呼び出し側が次の候補を選べること
    ///
    /// 先頭の track が初期化や保護の判定で使えない場合に、次の候補へ進めるようにする。
    #[test]
    fn candidates_keep_the_catalog_order() {
        let mut catalog = MsfCatalog::new();
        let first = push_cmaf_track(&mut catalog, "video-cmaf", "video", "av01.0.08M.08");
        catalog.tracks[first].content_protection_ref_ids = Some(vec!["drm".to_string()]);
        catalog.tracks.push(track(
            "video-loc",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        let names: Vec<&str> = select_track_candidates(&catalog, TrackRole::Video, |_| true)
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(names, ["video-cmaf", "video-loc"]);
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

    /// テスト用の event timeline track を作る
    fn event_timeline_track(name: &str, event_type: &str, depends: Vec<MsfDependency>) -> MsfTrack {
        let mut track = track(name, MsfPackaging::EventTimeline, None, None);
        track.event_type = Some(event_type.to_string());
        track.depends = depends;
        track
    }

    /// media track 名から SAP Type timeline track を選べること
    ///
    /// draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements): SAP Type
    /// timeline track は `packaging == EventTimeline`、`eventType == CMSF_SAP_TYPE_EVENT_TYPE`、
    /// `depends == [MsfDependency::TrackName(media_track_name)]` を満たさなければならない。
    #[test]
    fn selection_finds_the_sap_type_timeline_for_a_media_track() {
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        catalog.tracks.push(event_timeline_track(
            "sap",
            CMSF_SAP_TYPE_EVENT_TYPE,
            vec![MsfDependency::TrackName("video".to_string())],
        ));
        catalog.tracks.push(event_timeline_track(
            "telemetry",
            "com.example.telemetry",
            vec![MsfDependency::TrackName("video".to_string())],
        ));

        assert_eq!(
            select_sap_type_timeline_track(&catalog, "video").map(|track| track.name.as_str()),
            Some("sap"),
            "SAP Type timeline track を選ぶこと"
        );
        assert_eq!(
            select_event_timeline_track(&catalog, CMSF_SAP_TYPE_EVENT_TYPE, "video")
                .map(|track| track.name.as_str()),
            Some("sap"),
            "eventType と media track 名の指定で SAP Type timeline track を選ぶこと"
        );
        assert_eq!(
            select_event_timeline_track(&catalog, "com.example.telemetry", "video")
                .map(|track| track.name.as_str()),
            Some("telemetry"),
            "SAP 以外の event timeline track も eventType と media track 名で選べること"
        );
        assert!(
            select_sap_type_timeline_track(&catalog, "audio").is_none(),
            "対象 media track 名が一致しない SAP Type timeline track を選ばないこと"
        );
    }

    /// SAP Type timeline track の条件を 1 つでも満たさない track を選ばないこと
    ///
    /// draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements): packaging、
    /// eventType、depends の media track 名 1 要素のすべてを満たす必要がある。`publishTracks`
    /// は catalog の publisher が逆方向に購読したい track であり、subscriber が選ぶ対象ではない。
    #[test]
    fn selection_rejects_sap_type_timeline_tracks_that_do_not_match() {
        let mut catalog = MsfCatalog::new();
        catalog.tracks.push(track(
            "video",
            MsfPackaging::Loc,
            Some("video"),
            Some("av01.0.08M.08"),
        ));
        catalog.tracks.push(event_timeline_track(
            "wrong-event-type",
            "com.example.other",
            vec![MsfDependency::TrackName("video".to_string())],
        ));
        catalog.tracks.push(event_timeline_track(
            "other-depends",
            CMSF_SAP_TYPE_EVENT_TYPE,
            vec![MsfDependency::TrackName("audio".to_string())],
        ));
        catalog.tracks.push(event_timeline_track(
            "render-group-depends",
            CMSF_SAP_TYPE_EVENT_TYPE,
            vec![MsfDependency::RenderGroup(1)],
        ));
        catalog.tracks.push(event_timeline_track(
            "no-depends",
            CMSF_SAP_TYPE_EVENT_TYPE,
            Vec::new(),
        ));

        // packaging が eventtimeline でない track は SAP Type timeline として選ばない
        let mut loc_packaging = track("loc-packaging", MsfPackaging::Loc, None, None);
        loc_packaging.event_type = Some(CMSF_SAP_TYPE_EVENT_TYPE.to_string());
        loc_packaging.depends = vec![MsfDependency::TrackName("video".to_string())];
        catalog.tracks.push(loc_packaging);
        let mut media_timeline_packaging = track(
            "media-timeline-packaging",
            MsfPackaging::MediaTimeline,
            None,
            None,
        );
        media_timeline_packaging.event_type = Some(CMSF_SAP_TYPE_EVENT_TYPE.to_string());
        media_timeline_packaging.depends = vec![MsfDependency::TrackName("video".to_string())];
        catalog.tracks.push(media_timeline_packaging);

        assert!(
            select_sap_type_timeline_track(&catalog, "video").is_none(),
            "SAP Type timeline の条件を満たさない track を選ばないこと"
        );
        assert!(
            select_event_timeline_track(&catalog, CMSF_SAP_TYPE_EVENT_TYPE, "video").is_none(),
            "event timeline の条件を満たさない track を選ばないこと"
        );

        let mut publish_only = MsfCatalog::new();
        publish_only.publish_tracks.push(event_timeline_track(
            "sap",
            CMSF_SAP_TYPE_EVENT_TYPE,
            vec![MsfDependency::TrackName("video".to_string())],
        ));
        assert!(
            select_sap_type_timeline_track(&publish_only, "video").is_none(),
            "publishTracks だけにある track を選ばないこと"
        );
    }
}
