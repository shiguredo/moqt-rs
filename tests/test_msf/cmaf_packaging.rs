use super::*;

// ─── cmaf packaging (CMSF-02) ────────────────────────────────────────────────

/// inline の initDataList entry を作る
fn inline_init(id: &str) -> MsfInitData {
    MsfInitData {
        id: id.to_string(),
        kind: MsfInitDataKind::Inline,
        data: "AAEC".to_string(),
    }
}

/// cmaf の track を必須フィールドだけで作る
fn cmaf_track(name: &str, init_ref: &str) -> MsfTrack {
    let mut track = MsfTrack::new(name.to_string(), MsfPackaging::Cmaf, true);
    track.init_ref = Some(init_ref.to_string());
    track
}

/// cmaf の track と initDataList の組を JSON にする
///
/// role は省略可、extra は track に追加する JSON メンバー (先頭の `,` を含む) である。
fn cmaf_track_with_init_json(
    role: Option<&str>,
    extra: &str,
    init_kind: &str,
    init_data: &str,
) -> String {
    let role_member = role
        .map(|role| format!(r#","role":"{role}""#))
        .unwrap_or_default();
    format!(
        r#"{{
            "version": "draft-02",
            "tracks": [{{"name": "t", "packaging": "cmaf", "isLive": true{role_member}, "initRef": "i1"{extra}}}],
            "initDataList": [{{"id": "i1", "type": "{init_kind}", "data": "{init_data}"}}]
        }}"#
    )
}

/// cmaf で role に対応する必須フィールドを JSON のメンバーとして返す
fn cmaf_role_fields(role: Option<&str>) -> &'static str {
    match role {
        Some("video") => r#","codec":"avc1.640028","bitrate":5000000,"framerate":30"#,
        Some("audio") => {
            r#","codec":"mp4a.40.2","bitrate":67071,"samplerate":48000,"channelConfig":"2""#
        }
        Some("audiodescription") => {
            r#","codec":"opus","bitrate":32000,"samplerate":48000,"channelConfig":"2","lang":"en""#
        }
        _ => "",
    }
}

#[test]
fn cmaf_packaging_str_roundtrip() {
    // draft-ietf-moq-cmsf-02 §3.7.1 (CMAF packaging type): cmaf を許容値として扱うこと
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true, "initRef": "i1"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("cmaf のカタログが decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].packaging, MsfPackaging::Cmaf);

    // encode で "cmaf" がそのまま出力されること
    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("cmaf のカタログが encode できること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        text.contains("\"packaging\":\"cmaf\""),
        "packaging が cmaf として出力されること: {text}"
    );
}

/// Shaka Player が受け付ける旧称 `chunk-per-object` を cmaf として decode すること
///
/// CMSF-02 が定義する値は `cmaf` だけである。旧称で公開されたカタログも再生できるよう、
/// decode では cmaf と同じ packaging として扱い、encode では `cmaf` に正規化する。
#[test]
fn chunk_per_object_is_decoded_as_cmaf() {
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "chunk-per-object", "isLive": true, "initRef": "i1"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("旧称 chunk-per-object のカタログが decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(
        catalog.tracks[0].packaging,
        MsfPackaging::Cmaf,
        "chunk-per-object を cmaf として扱うこと"
    );

    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("chunk-per-object のカタログが encode できること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        text.contains("\"packaging\":\"cmaf\"") && !text.contains("chunk-per-object"),
        "旧称を cmaf に正規化して出力すること: {text}"
    );
}

#[test]
fn cmaf_catalog_roundtrip_with_sap_starting_types() {
    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): cmaf の track では
    // maxGrpSapStartingType / maxObjSapStartingType を往復できること
    let mut track = cmaf_track("v", "i1");
    track.max_grp_sap_starting_type = Some(2);
    track.max_obj_sap_starting_type = Some(3);
    let doc = full_doc(vec![track], Vec::new(), vec![inline_init("i1")]);

    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("encode に成功すること");
    let decoded = MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
        .expect("encode した cmaf のカタログが decode できること");
    let MsfCatalogDocument::Full(catalog) = &decoded else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].max_grp_sap_starting_type, Some(2));
    assert_eq!(catalog.tracks[0].max_obj_sap_starting_type, Some(3));
    assert_eq!(decoded, doc, "cmaf のカタログが往復一致すること");
}

#[test]
fn cmsf_6_1_example_roundtrip() {
    // draft-ietf-moq-cmsf-02 §6.1 の例を、version を draft-02 にし、
    // 省略記号の data を有効な Base64 に置き換えて往復できること
    let json = br#"{
      "version": "draft-02",
      "generatedAt": 1746104606044,
      "tracks":[
        {
          "name": "hd",
          "renderGroup": 1,
          "packaging": "cmaf",
          "isLive": true,
          "targetLatency": 2000,
          "initRef": "init-hd",
          "role": "video",
          "codec":"avc1.640028",
          "width":1920,
          "height":1080,
          "bitrate":5000000,
          "framerate":30,
          "altGroup":1
        },
        {
          "name": "md",
          "renderGroup": 1,
          "packaging": "cmaf",
          "isLive": true,
          "targetLatency": 2000,
          "initRef": "init-md",
          "role": "video",
          "codec":"avc1.64001f",
          "width":1280,
          "height":720,
          "bitrate":3000000,
          "framerate":30,
          "altGroup":1
        },
        {
          "name": "sd",
          "renderGroup": 1,
          "packaging": "cmaf",
          "isLive": true,
          "targetLatency": 2000,
          "initRef": "init-sd",
          "role": "video",
          "codec":"avc1.64000d",
          "width":192,
          "height":144,
          "bitrate":500000,
          "framerate":30,
          "altGroup":1
        },
        {
          "name": "audio",
          "renderGroup": 1,
          "packaging": "cmaf",
          "isLive": true,
          "targetLatency": 2000,
          "initRef": "init-audio",
          "role": "audio",
          "codec":"mp4a.40.5",
          "samplerate":48000,
          "channelConfig":"2",
          "bitrate":67071
        }
      ],
      "initDataList": [
        {"id": "init-hd", "type": "inline", "data": "AAEC"},
        {"id": "init-md", "type": "inline", "data": "AAED"},
        {"id": "init-sd", "type": "inline", "data": "AAEE"},
        {"id": "init-audio", "type": "inline", "data": "AAEF"}
      ]
    }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("CMSF-02 §6.1 の例が decode できること");
    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("CMSF-02 §6.1 の例が encode できること");
    let decoded = MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
        .expect("encode した結果が decode できること");
    assert_eq!(decoded, doc, "CMSF-02 §6.1 の例が往復一致すること");
}

#[test]
fn cmaf_track_without_init_ref_rejected() {
    // draft-ietf-moq-cmsf-02 §3.1: cmaf の track は initRef 必須
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn cmaf_publish_track_without_init_ref_rejected() {
    // draft-ietf-moq-cmsf-02 §3.1: publishTracks も同じ規則の対象
    let json = br#"{
            "version": "draft-02",
            "tracks": [],
            "publishTracks": [{"name": "v", "packaging": "cmaf", "isLive": true}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// cmaf の track が object-property の initDataList entry を参照したら拒否すること
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization headers): cmaf は `inline` と
/// `track-property` だけを許し、`object-property` を使うことはできない。
#[test]
fn cmaf_track_with_object_property_init_ref_rejected() {
    let json = cmaf_track_with_init_json(
        Some("video"),
        cmaf_role_fields(Some("video")),
        "object-property",
        "0x0D",
    );
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), shiguredo_moqt::msf::MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "cmaf の track が object-property を参照したら拒否されること"
    );
}

/// cmaf の track が role と property type の対応する track-property を参照できること
///
/// draft-ietf-moq-cmsf-02 §3.1: role が video なら VIDEO_CONFIG (0x0D)、audio なら
/// AUDIO_CONFIG (0x0F) の Track property を参照できる。
#[test]
fn cmaf_track_with_matching_track_property_init_ref_accepted() {
    for (role, data) in [("video", "0x0D"), ("audio", "0x0F")] {
        let json = cmaf_track_with_init_json(
            Some(role),
            cmaf_role_fields(Some(role)),
            "track-property",
            data,
        );
        let doc =
            MsfCatalogDocument::decode(json.as_bytes(), shiguredo_moqt::msf::MsfCompression::None)
                .unwrap_or_else(|e| {
                    panic!("role={role} の track-property {data} が受理されること: {e}")
                });
        let encoded = doc
            .encode(shiguredo_moqt::msf::MsfCompression::None)
            .expect("track-property の cmaf カタログを encode できること");
        let decoded =
            MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
                .expect("encode した track-property の cmaf カタログを decode できること");
        assert_eq!(
            decoded, doc,
            "track-property の cmaf カタログが往復すること"
        );
    }
}

/// cmaf の track-property が role と property type に対応しなければ拒否されること
///
/// draft-ietf-moq-cmsf-02 §3.1: MSF は VIDEO_CONFIG を role video だけ、AUDIO_CONFIG を
/// role audio だけに定義する。それ以外の role は inline を使わなければならない。
/// property type が 0x0D / 0x0F 以外の track-property も拒否する。
#[test]
fn cmaf_track_with_mismatched_track_property_init_ref_rejected() {
    let cases = [
        // role video に AUDIO_CONFIG
        (Some("video"), "0x0F"),
        // role audio に VIDEO_CONFIG
        (Some("audio"), "0x0D"),
        // role なし
        (None, "0x0D"),
        // audiodescription は audio でも video でもない
        (Some("audiodescription"), "0x0F"),
        // 任意 role
        (Some("subtitle"), "0x0D"),
        // VIDEO_CONFIG でも AUDIO_CONFIG でもない property type
        (Some("video"), "0x1"),
    ];
    for (role, data) in cases {
        let json = cmaf_track_with_init_json(role, cmaf_role_fields(role), "track-property", data);
        assert!(
            matches!(
                MsfCatalogDocument::decode(
                    json.as_bytes(),
                    shiguredo_moqt::msf::MsfCompression::None
                ),
                Err(MessageError::InvalidCatalog(_))
            ),
            "role={role:?} の track-property {data} が拒否されること"
        );
    }
}

#[test]
fn cmaf_track_with_missing_init_ref_id_rejected() {
    // draft-ietf-moq-cmsf-02 §3.1: initRef は initDataList の id を指す
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true, "initRef": "missing"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn cmaf_max_grp_sap_starting_type_out_of_range_rejected() {
    // draft-ietf-moq-cmsf-02 §3.4: Group は SAP type 1 か 2 で始まるため、
    // maxGrpSapStartingType は 1〜2 に限る
    for value in [0, 3] {
        let json = format!(
            r#"{{
                "version": "draft-02",
                "tracks": [{{"name": "v", "packaging": "cmaf", "isLive": true,
                             "initRef": "i1", "maxGrpSapStartingType": {value}}}],
                "initDataList": [{{"id": "i1", "type": "inline", "data": "AAEC"}}]
            }}"#
        );
        assert!(
            matches!(
                MsfCatalogDocument::decode(
                    json.as_bytes(),
                    shiguredo_moqt::msf::MsfCompression::None
                ),
                Err(MessageError::InvalidCatalog(_))
            ),
            "maxGrpSapStartingType={value} が拒否されること"
        );
    }
}

#[test]
fn cmaf_max_obj_sap_starting_type_zero_rejected() {
    // draft-ietf-moq-cmsf-02 §3.7.4.2: track の Object には必ず Group 先頭の Object
    // (SAP type 1 か 2) が含まれるため、maxObjSapStartingType は 1 以上に限る
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true,
                        "initRef": "i1", "maxObjSapStartingType": 0}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn cmaf_sap_starting_type_order_rejected() {
    // draft-ietf-moq-cmsf-02 §3.7.4: Group 先頭の Object は track の Object の一部なので、
    // maxObjSapStartingType は maxGrpSapStartingType を下回らない
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true,
                        "initRef": "i1", "maxGrpSapStartingType": 2,
                        "maxObjSapStartingType": 1}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn cmaf_sap_starting_type_equal_accepted() {
    // maxObjSapStartingType == maxGrpSapStartingType は違反ではない
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true,
                        "initRef": "i1", "maxGrpSapStartingType": 2,
                        "maxObjSapStartingType": 2}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None).is_ok());
}

#[test]
fn non_cmaf_track_sap_starting_type_dropped_on_decode() {
    // draft-ietf-moq-msf-02 §5.2.4.1 (SHOULD NOT) / §5 の MUST ignore:
    // cmaf 以外の track の SAP starting type は未知フィールドとして捨てる
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "loc", "isLive": true,
                        "maxGrpSapStartingType": 2, "maxObjSapStartingType": 3}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("cmaf 以外の SAP starting type は無視されて decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].max_grp_sap_starting_type, None);
    assert_eq!(catalog.tracks[0].max_obj_sap_starting_type, None);

    // decode で捨てた結果を encode しても値が復活しないこと (往復が崩れないこと)
    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("encode に成功すること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        !text.contains("maxGrpSapStartingType") && !text.contains("maxObjSapStartingType"),
        "cmaf 以外の track に SAP starting type が出力されないこと: {text}"
    );
}

#[test]
fn non_cmaf_track_sap_starting_type_with_wrong_type_dropped_on_decode() {
    // draft-ietf-moq-msf-02 §5 の MUST ignore: cmaf 以外の track にとってこのフィールドは
    // 未知フィールドである。値の型が数値でなくてもカタログ全体を拒否せず、真に未知の
    // フィールドと同じように捨てること。
    for value in ["\"2\"", "null", "true", "[2]", "{\"a\":1}"] {
        let json = format!(
            r#"{{
                "version": "draft-02",
                "tracks": [{{"name": "v", "packaging": "loc", "isLive": true,
                             "maxGrpSapStartingType": {value}}}]
            }}"#
        );
        let doc =
            MsfCatalogDocument::decode(json.as_bytes(), shiguredo_moqt::msf::MsfCompression::None)
                .unwrap_or_else(|error| {
                    panic!(
                        "cmaf 以外の未知フィールドは型を問わず捨てられること (値 {value}): {error}"
                    )
                });
        let MsfCatalogDocument::Full(catalog) = &doc else {
            panic!("完全カタログとして decode されること");
        };
        assert_eq!(catalog.tracks[0].max_grp_sap_starting_type, None);
    }
}

#[test]
fn cmaf_track_sap_starting_type_with_wrong_type_rejected_on_decode() {
    // cmaf の track ではこのフィールドを解釈するため、数値以外は受け付けない
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "cmaf", "isLive": true,
                        "initRef": "i1", "maxGrpSapStartingType": "2"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn non_cmaf_track_sap_starting_type_rejected_on_encode() {
    // cmaf 以外の track に値があれば encode 前の検証で拒否する。
    // こうすると decode で捨てる規則と対称になり、往復が崩れない。
    let mut track = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    track.max_grp_sap_starting_type = Some(2);
    let doc = full_doc(vec![track], Vec::new(), Vec::new());
    assert!(matches!(
        doc.encode(shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn delta_add_cmaf_track_without_init_ref_rejected_after_apply() {
    // delta で add した cmaf の track も、適用後のカタログで initRef が検証されること
    let json = br#"{
            "version": "draft-02",
            "tracks": [],
            "initDataList": []
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("テストフィクスチャの前提条件を満たす");
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let before = catalog.clone();
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![cmaf_track("v", "missing")],
        }],
    };
    assert!(matches!(
        catalog.apply_delta(&delta, None),
        Err(MessageError::InvalidCatalog(_))
    ));
    // 適用後検証で失敗したら、追加した track と generatedAt が巻き戻ること
    assert_eq!(catalog, before, "失敗した delta はカタログを変更しないこと");
}

#[test]
fn delta_add_cmaf_track_with_track_property_without_role_rejected_after_apply() {
    // draft-ietf-moq-cmsf-02 §3.1: track-property を参照できるのは role video / audio
    // だけである。role のない cmaf の track が track-property を参照したら拒否されること
    let json = br#"{
            "version": "draft-02",
            "tracks": [],
            "initDataList": [{"id": "tp", "type": "track-property", "data": "0x0D"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("テストフィクスチャの前提条件を満たす");
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![cmaf_track("v", "tp")],
        }],
    };
    assert!(matches!(
        catalog.apply_delta(&delta, None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn delta_add_cmaf_video_track_with_track_property_init_ref_accepted() {
    // draft-ietf-moq-cmsf-02 §3.1: role video の cmaf の track は VIDEO_CONFIG
    // (0x0D) の track-property を参照できる。
    let json = br#"{
            "version": "draft-02",
            "tracks": [],
            "initDataList": [{"id": "tp", "type": "track-property", "data": "0x0D"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("テストフィクスチャの前提条件を満たす");
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let mut track = cmaf_track("v", "tp");
    track.role = Some("video".to_string());
    track.codec = Some("avc1.640028".to_string());
    track.bitrate = Some(5_000_000);
    track.framerate = Some(30.0);
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![track],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("cmaf の video track を track-property 付きで add できること");
    assert_eq!(catalog.tracks.len(), 1);
    assert_eq!(catalog.tracks[0].init_ref.as_deref(), Some("tp"));
}

#[test]
fn delta_add_cmaf_track_with_inline_init_ref_accepted() {
    // 正しい cmaf の track を delta で add できること
    let json = br#"{
            "version": "draft-02",
            "tracks": [],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("テストフィクスチャの前提条件を満たす");
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![cmaf_track("v", "i1")],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("cmaf の track を delta で add できること");
    assert_eq!(catalog.tracks.len(), 1);
    assert_eq!(catalog.tracks[0].packaging, MsfPackaging::Cmaf);
}

#[test]
fn clone_without_packaging_inherits_sap_starting_types_from_cmaf_parent() {
    // packaging を省略した clone は SAP starting type を保持し、cmaf の親から継承できること
    let mut parent = cmaf_track("v", "i1");
    parent.max_grp_sap_starting_type = Some(2);
    parent.max_obj_sap_starting_type = Some(3);

    // MsfCloneTrack::new は packaging を None で作るため、省略した clone になる
    let fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    let resolved = fragment
        .into_track(&parent)
        .expect("cmaf の親から SAP starting type を継承できること");
    assert_eq!(resolved.max_grp_sap_starting_type, Some(2));
    assert_eq!(resolved.max_obj_sap_starting_type, Some(3));
}

#[test]
fn clone_cmaf_parent_as_loc_drops_sap_starting_types() {
    // cmaf の親を packaging: "loc" で clone した delta が受理され、
    // 結果の track から SAP starting type が落ちていること
    let mut parent = cmaf_track("v", "i1");
    parent.max_grp_sap_starting_type = Some(2);
    parent.max_obj_sap_starting_type = Some(3);

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Loc);
    let resolved = fragment
        .into_track(&parent)
        .expect("cmaf の親を loc で clone できること");
    assert_eq!(resolved.packaging, MsfPackaging::Loc);
    assert_eq!(resolved.max_grp_sap_starting_type, None);
    assert_eq!(resolved.max_obj_sap_starting_type, None);
}

#[test]
fn clone_without_packaging_breaking_order_rejected() {
    // 継承の解決後に大小関係が崩れる delta が拒否されること。
    // cmaf の親 (maxObjSapStartingType: 1) を packaging 省略で
    // maxGrpSapStartingType: 2 と clone すると 2 > 1 になる。
    let mut parent = cmaf_track("v", "i1");
    parent.max_obj_sap_starting_type = Some(1);

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.max_grp_sap_starting_type = Some(2);
    assert!(matches!(
        fragment.into_track(&parent),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn clone_explicit_non_cmaf_packaging_drops_sap_starting_types() {
    // packaging を cmaf 以外と明示した clone の断片では、値が未知フィールドとして
    // 捨てられること (decode 側の挙動)。delta update は root field を持たないため、
    // 単独のドキュメントとして decode する。
    let json = br#"{
            "generatedAt": 1,
            "deltaUpdate": [{
                "op": "clone",
                "tracks": [{
                    "name": "v2", "parentName": "v", "packaging": "loc",
                    "maxGrpSapStartingType": 3
                }]
            }]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("cmaf 以外を明示した断片の SAP starting type は捨てられること");
    let MsfCatalogDocument::Delta(delta) = &doc else {
        panic!("delta update として decode されること");
    };
    let MsfDeltaOperation::Clone { tracks } = &delta.operations[0] else {
        panic!("clone 操作がデコードされること");
    };
    assert_eq!(tracks[0].max_grp_sap_starting_type, None);
}

#[test]
fn clone_explicit_cmaf_with_out_of_range_value_rejected() {
    // packaging を cmaf と明示した clone の断片で、値域外の値 (maxGrpSapStartingType: 3) が
    // decode の時点で拒否されること
    let json = br#"{
            "generatedAt": 1,
            "deltaUpdate": [{
                "op": "clone",
                "tracks": [{
                    "name": "v2", "parentName": "v", "packaging": "cmaf",
                    "maxGrpSapStartingType": 3
                }]
            }]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn clone_without_packaging_out_of_range_value_inherits_from_loc_parent_and_dropped() {
    // packaging を省略した clone で値域外の値を持つ場合、親が loc なら受理され値が捨てられること
    let parent = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.max_grp_sap_starting_type = Some(3);
    let resolved = fragment
        .into_track(&parent)
        .expect("親が loc なら値域外の値も受理されて捨てられること");
    assert_eq!(resolved.max_grp_sap_starting_type, None);
}

#[test]
fn clone_without_packaging_out_of_range_value_with_cmaf_parent_rejected() {
    // packaging を省略した clone で値域外の値を持つ場合、親が cmaf なら
    // 継承の解決後に拒否されること
    let parent = cmaf_track("v", "i1");

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.max_grp_sap_starting_type = Some(3);
    assert!(matches!(
        fragment.into_track(&parent),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn clone_explicit_non_cmaf_with_value_rejected_on_encode() {
    // packaging を cmaf 以外と明示した断片に値があれば、encode 前の検証で拒否すること
    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Loc);
    fragment.max_grp_sap_starting_type = Some(2);
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    });
    assert!(matches!(
        doc.encode(shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn update_merge_drops_sap_starting_types_when_packaging_changes_from_cmaf() {
    // cmaf の親を packaging: "loc" で update しても、マージ結果から値が落ちること
    let mut parent = cmaf_track("v", "i1");
    parent.max_grp_sap_starting_type = Some(2);
    parent.max_obj_sap_starting_type = Some(3);

    let mut fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Loc);
    let resolved = fragment
        .into_track(&parent)
        .expect("cmaf の親を loc で update できること");
    assert_eq!(resolved.max_grp_sap_starting_type, None);
    assert_eq!(resolved.max_obj_sap_starting_type, None);
}

#[test]
fn cmaf_video_track_requires_framerate() {
    // draft-ietf-moq-cmsf-02 §3.7.2 Table 3: cmaf の video は codec / bitrate /
    // framerate / initRef を必須とする。
    let mut track = cmaf_track("v", "i1");
    track.role = Some("video".to_string());
    track.codec = Some("avc1.640028".to_string());
    track.bitrate = Some(5_000_000);
    let doc = full_doc(vec![track.clone()], Vec::new(), vec![inline_init("i1")]);
    let error = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect_err("cmaf の video は framerate なしで encode できないこと");
    assert!(
        error.to_string().contains("framerate"),
        "framerate の不足を示すこと: {error}"
    );

    track.framerate = Some(30.0);
    let doc = full_doc(vec![track], Vec::new(), vec![inline_init("i1")]);
    doc.encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("framerate を持つ cmaf の video を encode できること");
}

#[test]
fn cmaf_audiodescription_track_requires_lang() {
    // draft-ietf-moq-cmsf-02 §3.7.2 Table 3: cmaf の audiodescription は codec /
    // samplerate / channelConfig / lang / initRef を必須とする。
    let mut track = cmaf_track("a", "i1");
    track.role = Some("audiodescription".to_string());
    track.codec = Some("opus".to_string());
    track.bitrate = Some(32_000);
    track.samplerate = Some(48_000);
    track.channel_config = Some("2".to_string());
    let doc = full_doc(vec![track.clone()], Vec::new(), vec![inline_init("i1")]);
    let error = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect_err("cmaf の audiodescription は lang なしで encode できないこと");
    assert!(
        error.to_string().contains("lang"),
        "lang の不足を示すこと: {error}"
    );

    track.lang = Some("en".to_string());
    let doc = full_doc(vec![track], Vec::new(), vec![inline_init("i1")]);
    doc.encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("lang を持つ cmaf の audiodescription を encode できること");
}

#[test]
fn cmaf_track_without_codec_rejected() {
    // role / codec / mimeType から導く条件付き必須は cmaf でも課す
    let mut track = cmaf_track("v", "i1");
    track.role = Some("video".to_string());
    track.framerate = Some(30.0);
    let doc = full_doc(vec![track], Vec::new(), vec![inline_init("i1")]);
    assert!(matches!(
        doc.encode(shiguredo_moqt::msf::MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn delta_clone_to_cmaf_with_unresolvable_init_ref_rejected_after_apply() {
    // draft-ietf-moq-cmsf-02 §3.1: cmaf の track は initRef を必要とし、参照先は inline
    // または track-property でなければならない。
    // clone の継承結果が cmaf になる場合も、差し替えた initRef の解決は
    // 適用後検証 (validate_after_delta) でだけ判定できる。
    // loc の親を cmaf と明示して clone し、存在しない initRef を指定する。
    let parent = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    let doc = full_doc(vec![parent], Vec::new(), vec![inline_init("i1")]);
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let before = catalog.clone();

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Cmaf);
    fragment.init_ref = Some("missing".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    };
    assert!(
        matches!(
            catalog.apply_delta(&delta, None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "clone で cmaf になった track の initRef 解決失敗は適用後に検出されること"
    );
    assert_eq!(catalog, before, "失敗した delta はカタログを変更しないこと");
}

#[test]
fn delta_clone_to_cmaf_with_track_property_without_role_rejected_after_apply() {
    // draft-ietf-moq-cmsf-02 §3.1: track-property を参照できるのは role video / audio
    // だけである。clone で cmaf になった role のない track が track-property を参照したら
    // 適用後に拒否されること。
    let parent = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    let property_init = MsfInitData {
        id: "tp".to_string(),
        kind: MsfInitDataKind::TrackProperty,
        data: "0x0D".to_string(),
    };
    let doc = full_doc(vec![parent], Vec::new(), vec![property_init]);
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let before = catalog.clone();

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Cmaf);
    fragment.init_ref = Some("tp".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    };
    assert!(
        matches!(
            catalog.apply_delta(&delta, None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "clone で cmaf になった track の inline 以外の参照は適用後に検出されること"
    );
    assert_eq!(catalog, before, "失敗した delta はカタログを変更しないこと");
}

#[test]
fn delta_update_to_cmaf_inheriting_loc_init_ref_rejected_after_apply() {
    // loc の track を update で cmaf に変えると、親の initRef を継承する。
    // 継承した initRef が解決できない場合、適用後検証で拒否されること。
    let parent = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    let doc = full_doc(vec![parent], Vec::new(), Vec::new());
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let before = catalog.clone();

    let mut fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Cmaf);
    // initRef は指定しない。親 (loc) の initRef は None なので継承しても None のまま。
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    };
    assert!(
        matches!(
            catalog.apply_delta(&delta, None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "update で cmaf になった track の initRef 欠如は適用後に検出されること"
    );
    assert_eq!(catalog, before, "失敗した delta はカタログを変更しないこと");
}

#[test]
fn clone_fragment_explicit_cmaf_with_out_of_range_value_rejected_on_encode() {
    // draft-ietf-moq-cmsf-02 §3.7.4: packaging を cmaf と明示した clone の断片で、
    // 値域外の値は encode の時点で拒否されること。decode 側は
    // clone_explicit_cmaf_with_out_of_range_value_rejected が固定している。
    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Cmaf);
    fragment.max_grp_sap_starting_type = Some(3);
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    });
    assert!(
        matches!(
            doc.encode(shiguredo_moqt::msf::MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "cmaf を明示した clone 断片の値域外の値は encode で拒否されること"
    );
}

#[test]
fn clone_fragment_without_packaging_keeps_sap_starting_types_on_decode() {
    // packaging を省略した clone 断片は、親が cmaf かどうか分からないため
    // SAP starting type を保持すること (継承の解決まで判断を保留する)。
    let json = br#"{
            "generatedAt": 1,
            "deltaUpdate": [{
                "op": "clone",
                "tracks": [{
                    "name": "v2", "parentName": "v",
                    "maxGrpSapStartingType": 2, "maxObjSapStartingType": 3
                }]
            }]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("packaging 省略の clone 断片が decode できること");
    let MsfCatalogDocument::Delta(delta) = &doc else {
        panic!("delta update として decode されること");
    };
    let MsfDeltaOperation::Clone { tracks } = &delta.operations[0] else {
        panic!("clone 操作がデコードされること");
    };
    assert_eq!(tracks[0].max_grp_sap_starting_type, Some(2));
    assert_eq!(tracks[0].max_obj_sap_starting_type, Some(3));

    // encode しても値が保持されること
    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("packaging 省略の clone 断片が encode できること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        text.contains("maxGrpSapStartingType") && text.contains("maxObjSapStartingType"),
        "packaging 省略時は SAP starting type が出力されること: {text}"
    );
}

#[test]
fn cmaf_alt_group_tracks_must_use_same_stream_mapping() {
    // draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): 同じ altGroup の値を持つ track は
    // 同じ streamMapping を使わなければならない (MUST)。キーがない場合は group である。
    let json = br#"{
            "version": "draft-02",
            "tracks": [
                {"name": "v1", "packaging": "cmaf", "isLive": true, "initRef": "i1",
                 "altGroup": 1, "packagingMetadata": "streamMapping=object"},
                {"name": "v2", "packaging": "cmaf", "isLive": true, "initRef": "i1",
                 "altGroup": 1}
            ],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let error = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect_err("altGroup 内で streamMapping が食い違うカタログは拒否すること");
    assert!(
        error.to_string().contains("streamMapping"),
        "streamMapping の不一致を示すこと: {error}"
    );

    // 同じ streamMapping なら受理すること
    let json = br#"{
            "version": "draft-02",
            "tracks": [
                {"name": "v1", "packaging": "cmaf", "isLive": true, "initRef": "i1",
                 "altGroup": 1, "packagingMetadata": "streamMapping=object"},
                {"name": "v2", "packaging": "cmaf", "isLive": true, "initRef": "i1",
                 "altGroup": 1, "packagingMetadata": "streamMapping=object"}
            ],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("altGroup 内で streamMapping が一致するカタログを受理すること");

    // キーがない track 同士は既定の group として一致すること。また、cmaf の altGroup が
    // 複数 track でも、multi-variant switching を使わない catalog は keyframeSpacing を
    // 省略できる (CMSF-02 §3.6 は multi-variant switching を使う publisher にだけ
    // keyframeSpacing を要求する)
    let json = br#"{
            "version": "draft-02",
            "tracks": [
                {"name": "v1", "packaging": "cmaf", "isLive": true, "initRef": "i1", "altGroup": 1},
                {"name": "v2", "packaging": "cmaf", "isLive": true, "initRef": "i1", "altGroup": 1}
            ],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("streamMapping を省略した track 同士を group として受理すること");
}

#[test]
fn cmaf_emsg_roundtrip() {
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): emsg は cmaf の track が
    // 運び得る Event Message box の schemeIdUri と任意の value を宣言する。
    let json = br#"{
            "version": "draft-02",
            "tracks": [{
                "name": "v", "packaging": "cmaf", "isLive": true, "initRef": "i1",
                "emsg": [
                    {"schemeIdUri": "urn:example:empty", "value": ""},
                    {"schemeIdUri": "urn:example:any"},
                    {"schemeIdUri": "urn:example:ad", "value": "v"}
                ]
            }],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("emsg を持つ cmaf カタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(
        catalog.tracks[0].emsg,
        Some(vec![
            CmsfEmsg {
                scheme_id_uri: "urn:example:empty".to_string(),
                value: Some(String::new()),
            },
            CmsfEmsg {
                scheme_id_uri: "urn:example:any".to_string(),
                value: None,
            },
            CmsfEmsg {
                scheme_id_uri: "urn:example:ad".to_string(),
                value: Some("v".to_string()),
            },
        ])
    );

    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("emsg を持つ cmaf カタログを encode できること");
    let text = String::from_utf8(encoded.clone()).expect("encode の出力は UTF-8 であること");
    assert!(
        text.contains("\"emsg\":["),
        "emsg が JSON に出力されること: {text}"
    );
    let decoded = MsfCatalogDocument::decode(&encoded, shiguredo_moqt::msf::MsfCompression::None)
        .expect("encode した emsg 付きカタログを decode できること");
    assert_eq!(decoded, doc, "emsg を含む cmaf カタログが往復すること");
}

#[test]
fn cmsf_emsg_matches_event_message_boxes() {
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): schemeIdUri は完全一致で、
    // value が無い宣言は任意の value に一致する。Some("") は値が空の Event Message box だけに
    // 一致し、通常の value は完全一致する。
    let any_value = CmsfEmsg {
        scheme_id_uri: "urn:example:any".to_string(),
        value: None,
    };
    assert!(
        any_value.matches("urn:example:any", "x"),
        "value が無い宣言は任意の値に一致すること"
    );
    assert!(
        any_value.matches("urn:example:any", ""),
        "value が無い宣言は空の値にも一致すること"
    );
    assert!(
        !any_value.matches("urn:example:other", "x"),
        "schemeIdUri が異なる Event Message box に一致しないこと"
    );
    assert!(
        !any_value.matches("URN:EXAMPLE:ANY", "x"),
        "schemeIdUri は大文字小文字を区別して完全一致すること"
    );

    let empty = CmsfEmsg {
        scheme_id_uri: "urn:example:empty".to_string(),
        value: Some(String::new()),
    };
    assert!(
        empty.matches("urn:example:empty", ""),
        "Some(\"\") は値が空の Event Message box に一致すること"
    );
    assert!(
        !empty.matches("urn:example:empty", "x"),
        "Some(\"\") は値がある Event Message box に一致しないこと"
    );

    let exact = CmsfEmsg {
        scheme_id_uri: "urn:example:ad".to_string(),
        value: Some("v".to_string()),
    };
    assert!(
        exact.matches("urn:example:ad", "v"),
        "通常の value は完全一致すること"
    );
    assert!(
        !exact.matches("urn:example:ad", "w"),
        "通常の value は異なる値に一致しないこと"
    );
    assert!(
        !exact.matches("urn:example:ad", ""),
        "通常の value は空の値に一致しないこと"
    );
    assert!(
        !exact.matches("urn:example:other", "v"),
        "schemeIdUri が異なる Event Message box に一致しないこと"
    );
}

#[test]
fn cmaf_emsg_rejects_empty_and_overlapping_entries() {
    // draft-ietf-moq-cmsf-02 §3.7.5.1:
    // - emsg がある場合は空配列でないこと
    // - 同じ schemeIdUri と value の entry を重複させないこと
    // - 値なし entry と同じ schemeIdUri の別 entry を組み合わせないこと
    let cases = [
        ("[]", "空配列"),
        (
            r#"[{"schemeIdUri":"urn:a","value":"x"},{"schemeIdUri":"urn:a","value":"x"}]"#,
            "同じ schemeIdUri と value の重複",
        ),
        (
            r#"[{"schemeIdUri":"urn:a"},{"schemeIdUri":"urn:a","value":"x"}]"#,
            "値なし entry と値あり entry の重なり",
        ),
        (
            r#"[{"schemeIdUri":"urn:a","value":"x"},{"schemeIdUri":"urn:a"}]"#,
            "値あり entry と値なし entry の重なり",
        ),
        (r#"[{"value":"x"}]"#, "schemeIdUri の欠如"),
        (r#"[{"schemeIdUri":1}]"#, "schemeIdUri の型不正"),
        (r#"[{"schemeIdUri":"urn:a","value":1}]"#, "value の型不正"),
    ];
    for (emsg, reason) in cases {
        let json = format!(
            r#"{{
                "version": "draft-02",
                "tracks": [{{"name": "v", "packaging": "cmaf", "isLive": true,
                             "initRef": "i1", "emsg": {emsg}}}],
                "initDataList": [{{"id": "i1", "type": "inline", "data": "AAEC"}}]
            }}"#
        );
        assert!(
            matches!(
                MsfCatalogDocument::decode(
                    json.as_bytes(),
                    shiguredo_moqt::msf::MsfCompression::None
                ),
                Err(MessageError::InvalidCatalog(_))
            ),
            "{reason} を拒否すること"
        );
    }

    // 同じ schemeIdUri でも値が異なる entry は重ならないため受理すること
    let json = br#"{
            "version": "draft-02",
            "tracks": [{
                "name": "v", "packaging": "cmaf", "isLive": true, "initRef": "i1",
                "emsg": [
                    {"schemeIdUri": "urn:a", "value": "x"},
                    {"schemeIdUri": "urn:a", "value": "y"}
                ]
            }],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("同じ schemeIdUri で値が異なる emsg を受理すること");
}

#[test]
fn emsg_is_dropped_on_non_cmaf_and_rejected_on_encode() {
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): emsg は packaging が cmaf の
    // track にだけ置ける。cmaf 以外の track では未知フィールドとして捨てる。
    let json = br#"{
            "version": "draft-02",
            "tracks": [{
                "name": "t", "packaging": "loc", "isLive": true,
                "emsg": [{"schemeIdUri": "urn:a"}]
            }]
        }"#;
    let doc = MsfCatalogDocument::decode(json, shiguredo_moqt::msf::MsfCompression::None)
        .expect("loc の track の emsg は未知フィールドとして無視されること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].emsg, None);
    let encoded = doc
        .encode(shiguredo_moqt::msf::MsfCompression::None)
        .expect("emsg を捨てた loc カタログを encode できること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        !text.contains("emsg"),
        "loc の track に emsg を出力しないこと: {text}"
    );

    // 手組みの MsfTrack では cmaf 以外の emsg を encode で拒否すること
    let mut track = MsfTrack::new("t".to_string(), MsfPackaging::Loc, true);
    track.emsg = Some(vec![CmsfEmsg {
        scheme_id_uri: "urn:a".to_string(),
        value: None,
    }]);
    let doc = full_doc(vec![track], Vec::new(), Vec::new());
    assert!(
        matches!(
            doc.encode(shiguredo_moqt::msf::MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "cmaf 以外の track に emsg を持つカタログを encode してはならない"
    );
}

#[test]
fn cmaf_emsg_is_inherited_by_clone_and_dropped_when_packaging_changes() {
    // draft-ietf-moq-cmsf-02 §3.7.5.1 / MSF-02 §5.1.6: clone は親の属性を継承する。
    // cmaf の親から包装を省略して clone すると emsg を継承し、packaging を loc に変えると
    // cmaf 以外になるため捨てる。
    let emsg = vec![CmsfEmsg {
        scheme_id_uri: "urn:a".to_string(),
        value: None,
    }];
    let mut parent = cmaf_track("v", "i1");
    parent.emsg = Some(emsg.clone());

    let fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    let inherited = fragment
        .into_track(&parent)
        .expect("cmaf の親から emsg を継承できること");
    assert_eq!(inherited.emsg, Some(emsg));

    let mut fragment = MsfCloneTrack::new("v3".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Loc);
    let resolved = fragment
        .into_track(&parent)
        .expect("cmaf の親を loc として clone できること");
    assert_eq!(resolved.emsg, None);
}
