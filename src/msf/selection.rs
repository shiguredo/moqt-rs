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
mod tests;
