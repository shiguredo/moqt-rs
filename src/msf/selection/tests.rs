//! msf selection の単体テスト

use super::*;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

/// テスト用の track を作る
fn track(name: &str, packaging: MsfPackaging, role: Option<&str>, codec: Option<&str>) -> MsfTrack {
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
    crate::name::parse_namespace("moq-example").expect("テスト用の namespace をパースできること")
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
    let selected = select_track(&catalog, TrackRole::Video, |_| true).expect("video を選ぶこと");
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
    let selected =
        select_track(&catalog, TrackRole::Video, |codec| codec == "vp8").expect("vp8 を選ぶこと");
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
    let selected = select_track(&catalog, TrackRole::Video, |_| true).expect("locmaf を選ぶこと");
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
    let selected =
        select_track(&catalog, TrackRole::Video, |_| true).expect("保護された locmaf を選ぶこと");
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
