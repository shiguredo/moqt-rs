use super::*;

// ─── locmaf packaging (LOCMAF-02) ────────────────────────────────────────────

/// encode が InvalidCatalog を返し、そのメッセージが指定の語を含むことを確認する
fn assert_invalid_catalog_contains(
    result: Result<Vec<u8>, MessageError>,
    needle: &str,
    context: &str,
) {
    match result {
        Err(MessageError::InvalidCatalog(message)) => assert!(
            message.contains(needle),
            "{context}: メッセージに '{needle}' が含まれること: {message}"
        ),
        other => panic!("{context}: InvalidCatalog を期待した: {other:?}"),
    }
}

/// inline の initDataList entry を作る
fn inline_init(id: &str) -> MsfInitData {
    MsfInitData {
        id: id.to_string(),
        kind: MsfInitDataKind::Inline,
        data: "AAEC".to_string(),
    }
}

/// property type の initDataList entry を作る
fn property_init(id: &str) -> MsfInitData {
    MsfInitData {
        id: id.to_string(),
        kind: MsfInitDataKind::TrackProperty,
        data: "0x1".to_string(),
    }
}

/// locmaf の track を initRef だけで作る (version は付けない)
fn locmaf_track_without_version(name: &str, init_ref: &str) -> MsfTrack {
    let mut track = MsfTrack::new(name.to_string(), MsfPackaging::Locmaf, true);
    track.init_ref = Some(init_ref.to_string());
    track
}

/// locmaf の track を必須フィールドと version だけで作る
fn locmaf_track(name: &str, init_ref: &str) -> MsfTrack {
    let mut track = locmaf_track_without_version(name, init_ref);
    track.packaging_metadata = Some("version=0.4".to_string());
    track
}

#[test]
fn locmaf_packaging_str_roundtrip() {
    // draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) の Table 1:
    // packaging 値 "locmaf" を decode / encode の両方向で扱うこと
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "initRef": "i1", "packagingMetadata": "version=0.4"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("locmaf のカタログが decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].packaging, MsfPackaging::Locmaf);
    assert_eq!(
        catalog.tracks[0].locmaf_version(),
        Some("0.4"),
        "packagingMetadata の version が読めること"
    );

    // encode で "locmaf" と version がそのまま出力されること
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("locmaf のカタログが encode できること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        text.contains("\"packaging\":\"locmaf\""),
        "packaging が locmaf として出力されること: {text}"
    );
    assert!(
        text.contains("\"packagingMetadata\":\"version=0.4\""),
        "packagingMetadata の version が出力されること: {text}"
    );
}

#[test]
fn locmaf_track_without_init_ref_rejected() {
    // draft-einarsson-moq-locmaf-02 §5: locmaf の track は全 role で initRef が必須。
    // tracks と publishTracks の両方が検証対象である
    let tracks_json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "packagingMetadata": "version=0.4"}]
        }"#;
    assert!(
        matches!(
            MsfCatalogDocument::decode(tracks_json, MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "tracks の locmaf の track が initRef なしで拒否されること"
    );

    let publish_json = br#"{
            "version": "draft-02",
            "tracks": [],
            "publishTracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                               "packagingMetadata": "version=0.4"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(
        matches!(
            MsfCatalogDocument::decode(publish_json, MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "publishTracks の locmaf の track が initRef なしで拒否されること"
    );
}

#[test]
fn locmaf_track_with_missing_init_ref_id_rejected() {
    // draft-einarsson-moq-locmaf-02 §5 / draft-ietf-moq-msf-02 §5.2.14:
    // initRef は initDataList の id を指さなければならない
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "initRef": "missing", "packagingMetadata": "version=0.4"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn locmaf_track_with_non_inline_init_ref_accepted() {
    // draft-einarsson-moq-locmaf-02 §5 / §6: locmaf は参照先の initDataList entry の
    // type を問わない。cmaf の inline 必須を locmaf に適用してはならない
    for kind in ["track-property", "object-property"] {
        let json = format!(
            r#"{{
                "version": "draft-02",
                "tracks": [{{"name": "v", "packaging": "locmaf", "isLive": true,
                             "initRef": "i1", "packagingMetadata": "version=0.4"}}],
                "initDataList": [{{"id": "i1", "type": "{kind}", "data": "0x1"}}]
            }}"#
        );
        let doc = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None).unwrap_or_else(
            |error| panic!("locmaf の track が {kind} を参照しても受理されること: {error}"),
        );
        let MsfCatalogDocument::Full(catalog) = &doc else {
            panic!("完全カタログとして decode されること");
        };
        assert_eq!(catalog.tracks[0].init_ref.as_deref(), Some("i1"));

        // encode した結果を decode し直しても同じカタログになること
        let encoded = doc
            .encode(MsfCompression::None)
            .expect("locmaf のカタログが encode できること");
        let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode した locmaf のカタログが decode できること");
        assert_eq!(decoded, doc, "locmaf のカタログが往復一致すること");
    }
}

#[test]
fn locmaf_version_is_none_for_other_packaging() {
    // locmaf_version は packaging が locmaf のときだけ値を返す。
    // 他の packaging では packagingMetadata に version があっても None になること
    let mut track = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    track.packaging_metadata = Some("version=0.4".to_string());
    assert_eq!(track.packaging_metadata_value("version"), Some("0.4"));
    assert_eq!(
        track.locmaf_version(),
        None,
        "locmaf 以外の packaging では version を解釈しないこと"
    );
}

#[test]
fn locmaf_track_without_version_accepted_on_decode() {
    // draft-einarsson-moq-locmaf-02 §5: version なしの track は「購読しない」規則の対象で
    // あり、カタログ自体の malformed ではない。そのため decode は受理する
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "initRef": "i1"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("version なしの locmaf の track が decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].locmaf_version(), None);

    // delta の add でも version なしを受理すること (decode は購読可否を判定しない)
    let delta_json = br#"{
            "generatedAt": 1,
            "deltaUpdate": [{
                "op": "add",
                "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                            "initRef": "i1"}]
            }]
        }"#;
    let delta_doc = MsfCatalogDocument::decode(delta_json, MsfCompression::None)
        .expect("version なしの locmaf の track を add する delta が decode できること");
    let MsfCatalogDocument::Delta(delta) = &delta_doc else {
        panic!("delta update として decode されること");
    };
    let MsfDeltaOperation::Add { tracks } = &delta.operations[0] else {
        panic!("add 操作がデコードされること");
    };
    assert_eq!(tracks[0].locmaf_version(), None);
}

#[test]
fn locmaf_track_with_unknown_version_accepted_on_decode() {
    // draft-einarsson-moq-locmaf-02 §5: 未対応の version は購読しない規則の対象であり、
    // カタログの malformed ではない。値は検査せず、そのまま転送できること
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "initRef": "i1", "packagingMetadata": "version=9.9"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    let doc = MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("未対応の version を持つ locmaf の track が decode できること");
    let MsfCatalogDocument::Full(catalog) = &doc else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].locmaf_version(), Some("9.9"));

    // encode でも値を書き換えないこと (将来の version をそのまま転送する)
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("未対応の version を持つ locmaf のカタログが encode できること");
    let text = String::from_utf8(encoded).expect("encode の出力は UTF-8 であること");
    assert!(
        text.contains("\"packagingMetadata\":\"version=9.9\""),
        "version がそのまま出力されること: {text}"
    );
}

#[test]
fn locmaf_track_without_version_rejected_on_encode() {
    // draft-einarsson-moq-locmaf-02 §5: locmaf の track は packagingMetadata の version
    // キーが MUST。完全カタログの tracks と publishTracks の両方で検査すること
    let doc = full_doc(
        vec![locmaf_track_without_version("v", "i1")],
        Vec::new(),
        vec![inline_init("i1")],
    );
    assert_invalid_catalog_contains(
        doc.encode(MsfCompression::None),
        "version key",
        "tracks の locmaf の track が version なしで encode を拒否されること",
    );

    let doc = full_doc(
        Vec::new(),
        vec![locmaf_track_without_version("v", "i1")],
        vec![inline_init("i1")],
    );
    assert_invalid_catalog_contains(
        doc.encode(MsfCompression::None),
        "version key",
        "publishTracks の locmaf の track が version なしで encode を拒否されること",
    );
}

#[test]
fn locmaf_track_with_version_accepted_on_encode() {
    // version キーを持つ locmaf の track は encode できること
    let doc = full_doc(
        vec![locmaf_track("v", "i1")],
        Vec::new(),
        vec![inline_init("i1")],
    );
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("version を持つ locmaf のカタログが encode できること");
    let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
        .expect("encode した locmaf のカタログが decode できること");
    assert_eq!(decoded, doc, "locmaf のカタログが往復一致すること");
}

#[test]
fn locmaf_delta_add_without_version_rejected_on_encode() {
    // draft-einarsson-moq-locmaf-02 §5: delta の add も locmaf の track に version を要求する
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![locmaf_track_without_version("v", "i1")],
        }],
    });
    assert_invalid_catalog_contains(
        doc.encode(MsfCompression::None),
        "version key",
        "delta の add の locmaf の track が version なしで拒否されること",
    );
}

#[test]
fn locmaf_delta_add_with_version_accepted_on_encode() {
    // version を持つ locmaf の track を add する delta は encode できること
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![locmaf_track("v", "i1")],
        }],
    });
    doc.encode(MsfCompression::None)
        .expect("version を持つ locmaf の track を add する delta が encode できること");
}

#[test]
fn locmaf_clone_fragment_with_explicit_metadata_without_version_rejected_on_encode() {
    // draft-einarsson-moq-locmaf-02 §5: clone の断片で packaging と packagingMetadata の
    // 両方を明示している場合は、親からの継承に依存せず version キーが必要になる
    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("frame=1".to_string());
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    });
    assert_invalid_catalog_contains(
        doc.encode(MsfCompression::None),
        "version key",
        "clone の断片が version なしで拒否されること",
    );
}

#[test]
fn locmaf_update_fragment_with_explicit_metadata_without_version_rejected_on_encode() {
    // draft-einarsson-moq-locmaf-02 §5: update の断片も clone と同じ規則で検査すること
    let mut fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("frame=1".to_string());
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    });
    assert_invalid_catalog_contains(
        doc.encode(MsfCompression::None),
        "version key",
        "update の断片が version なしで拒否されること",
    );
}

#[test]
fn locmaf_fragment_with_one_explicit_field_accepted_on_encode() {
    // packaging と packagingMetadata の片方だけを明示した断片は、もう片方を親から
    // 継承し得るため encode では version の存在を検査しない
    let mut packaging_only = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    packaging_only.packaging = Some(MsfPackaging::Locmaf);
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![packaging_only],
        }],
    });
    doc.encode(MsfCompression::None)
        .expect("packaging だけを明示した locmaf の断片が encode できること");

    let mut metadata_only = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    metadata_only.packaging_metadata = Some("frame=1".to_string());
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![metadata_only],
        }],
    });
    doc.encode(MsfCompression::None)
        .expect("packagingMetadata だけを明示した断片が encode できること");
}

#[test]
fn clone_without_packaging_inherits_locmaf_version() {
    // 継承を解決した結果が locmaf になる clone は、親の version を引き継ぐこと
    let parent = locmaf_track("v", "i1");
    let fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    let resolved = fragment
        .into_track(&parent)
        .expect("locmaf の親から version を継承できること");
    assert_eq!(resolved.packaging, MsfPackaging::Locmaf);
    assert_eq!(resolved.locmaf_version(), Some("0.4"));
}

#[test]
fn clone_with_explicit_locmaf_metadata_keeps_version() {
    // packaging と packagingMetadata の両方を明示した clone は、明示した version を持つこと
    let parent = locmaf_track("v", "i1");
    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("version=0.5".to_string());
    let resolved = fragment
        .into_track(&parent)
        .expect("locmaf の version を上書きして clone できること");
    assert_eq!(resolved.locmaf_version(), Some("0.5"));
}

#[test]
fn update_without_packaging_inherits_locmaf_version() {
    // update の継承でも locmaf の version が引き継がれること
    let doc = full_doc(
        vec![locmaf_track("v", "i1")],
        Vec::new(),
        vec![inline_init("i1")],
    );
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("packaging を省略した update が受理されること");
    assert_eq!(catalog.tracks[0].packaging, MsfPackaging::Locmaf);
    assert_eq!(catalog.tracks[0].locmaf_version(), Some("0.4"));
}

#[test]
fn delta_add_locmaf_track_with_unresolved_init_ref_rejected_after_apply() {
    // draft-einarsson-moq-locmaf-02 §5: delta で add した locmaf の track も、
    // 適用後のカタログで initRef の解決が検証されること
    let doc = full_doc(Vec::new(), Vec::new(), vec![inline_init("i1")]);
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let before = catalog.clone();
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![locmaf_track("v", "missing")],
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
fn delta_add_locmaf_track_without_version_accepted_after_apply() {
    // draft-einarsson-moq-locmaf-02 §5: version なしの locmaf の track は、
    // decode と同じく delta の適用でも拒否しない (購読可否の判断は購読側)
    let doc = full_doc(Vec::new(), Vec::new(), vec![inline_init("i1")]);
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![locmaf_track_without_version("v", "i1")],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("version なしの locmaf の track を add できること");
    assert_eq!(catalog.tracks[0].packaging, MsfPackaging::Locmaf);
    assert_eq!(catalog.tracks[0].locmaf_version(), None);
}

#[test]
fn delta_update_to_locmaf_without_init_ref_rejected_after_apply() {
    // draft-einarsson-moq-locmaf-02 §5: locmaf に変える update が親の initRef を継承せず、
    // 自分の initRef も持たなければ、適用後に拒否されること
    let parent = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    let doc = full_doc(vec![parent], Vec::new(), Vec::new());
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let before = catalog.clone();
    let mut fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("version=0.4".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    };
    assert!(matches!(
        catalog.apply_delta(&delta, None),
        Err(MessageError::InvalidCatalog(_))
    ));
    assert_eq!(catalog, before, "失敗した delta はカタログを変更しないこと");
}

#[test]
fn delta_update_to_locmaf_with_non_inline_init_ref_accepted() {
    // draft-einarsson-moq-locmaf-02 §5 / §6: locmaf は inline 以外の initDataList entry を
    // 参照できるため、loc から locmaf に変える update が track-property を継承しても受理される
    let mut parent = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    parent.init_ref = Some("tp".to_string());
    let doc = full_doc(vec![parent], Vec::new(), vec![property_init("tp")]);
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let mut fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("version=0.4".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("locmaf が track-property を参照する update が受理されること");
    assert_eq!(catalog.tracks[0].packaging, MsfPackaging::Locmaf);
    assert_eq!(catalog.tracks[0].init_ref.as_deref(), Some("tp"));
    assert_eq!(catalog.tracks[0].locmaf_version(), Some("0.4"));
}

#[test]
fn delta_clone_to_locmaf_inherits_init_ref() {
    // clone で locmaf を継承した track も、親の initRef を引き継いで適用後検証を通ること
    let doc = full_doc(
        vec![locmaf_track("v", "i1")],
        Vec::new(),
        vec![inline_init("i1")],
    );
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("locmaf の親を clone できること");
    assert_eq!(catalog.tracks[1].packaging, MsfPackaging::Locmaf);
    assert_eq!(catalog.tracks[1].init_ref.as_deref(), Some("i1"));
    assert_eq!(catalog.tracks[1].locmaf_version(), Some("0.4"));
}

#[test]
fn locmaf_catalog_roundtrip_with_sap_starting_types() {
    // draft-ietf-moq-cmsf-01 §3.5.2 / draft-einarsson-moq-locmaf-02 §5:
    // locmaf の track でも maxGrpSapStartingType / maxObjSapStartingType を往復できること
    let mut track = locmaf_track("v", "i1");
    track.max_grp_sap_starting_type = Some(2);
    track.max_obj_sap_starting_type = Some(3);
    let doc = full_doc(vec![track], Vec::new(), vec![inline_init("i1")]);

    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
        .expect("encode した locmaf のカタログが decode できること");
    let MsfCatalogDocument::Full(catalog) = &decoded else {
        panic!("完全カタログとして decode されること");
    };
    assert_eq!(catalog.tracks[0].max_grp_sap_starting_type, Some(2));
    assert_eq!(catalog.tracks[0].max_obj_sap_starting_type, Some(3));
    assert_eq!(decoded, doc, "locmaf のカタログが往復一致すること");
}

#[test]
fn locmaf_sap_starting_type_out_of_range_rejected_on_decode() {
    // draft-ietf-moq-cmsf-01 §3.4 / §3.5.2: locmaf でも値域は cmaf と同じ規則で検証する
    // (maxGrpSapStartingType は 1〜2、maxObjSapStartingType は 1 以上)
    for (field, value) in [
        ("maxGrpSapStartingType", "0"),
        ("maxGrpSapStartingType", "3"),
        ("maxObjSapStartingType", "0"),
    ] {
        let json = format!(
            r#"{{
                "version": "draft-02",
                "tracks": [{{"name": "v", "packaging": "locmaf", "isLive": true,
                             "initRef": "i1", "packagingMetadata": "version=0.4",
                             "{field}": {value}}}],
                "initDataList": [{{"id": "i1", "type": "inline", "data": "AAEC"}}]
            }}"#
        );
        assert!(
            matches!(
                MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
                Err(MessageError::InvalidCatalog(_))
            ),
            "locmaf の {field}={value} が拒否されること"
        );
    }
}

#[test]
fn locmaf_sap_starting_type_order_rejected_on_decode() {
    // draft-ietf-moq-cmsf-01 §3.5.2: Group 先頭の Object は track の Object の一部なので、
    // maxObjSapStartingType は maxGrpSapStartingType を下回らない。locmaf でも同じ規則
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "initRef": "i1", "packagingMetadata": "version=0.4",
                        "maxGrpSapStartingType": 2, "maxObjSapStartingType": 1}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn locmaf_sap_starting_type_with_wrong_type_rejected_on_decode() {
    // locmaf の track では SAP starting type を解釈するため、数値以外は受け付けない
    let json = br#"{
            "version": "draft-02",
            "tracks": [{"name": "v", "packaging": "locmaf", "isLive": true,
                        "initRef": "i1", "packagingMetadata": "version=0.4",
                        "maxGrpSapStartingType": "2"}],
            "initDataList": [{"id": "i1", "type": "inline", "data": "AAEC"}]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn locmaf_sap_starting_type_violations_rejected_on_encode() {
    // draft-ietf-moq-cmsf-01 §3.5.2: 手組みの locmaf の track でも値を検証すること
    // 値域違反
    let mut out_of_range = locmaf_track("v", "i1");
    out_of_range.max_grp_sap_starting_type = Some(3);
    let doc = full_doc(vec![out_of_range], Vec::new(), vec![inline_init("i1")]);
    assert!(
        matches!(
            doc.encode(MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "locmaf の maxGrpSapStartingType=3 が encode で拒否されること"
    );

    // 大小関係違反
    let mut out_of_order = locmaf_track("v", "i1");
    out_of_order.max_grp_sap_starting_type = Some(2);
    out_of_order.max_obj_sap_starting_type = Some(1);
    let doc = full_doc(vec![out_of_order], Vec::new(), vec![inline_init("i1")]);
    assert!(
        matches!(
            doc.encode(MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "locmaf の maxObjSapStartingType < maxGrpSapStartingType が encode で拒否されること"
    );
}

#[test]
fn locmaf_clone_fragment_with_out_of_range_value_rejected_on_decode() {
    // packaging を locmaf と明示した clone の断片で、値域外の値 (maxGrpSapStartingType: 3) が
    // decode の時点で拒否されること
    let json = br#"{
            "generatedAt": 1,
            "deltaUpdate": [{
                "op": "clone",
                "tracks": [{
                    "name": "v2", "parentName": "v", "packaging": "locmaf",
                    "packagingMetadata": "version=0.4", "maxGrpSapStartingType": 3
                }]
            }]
        }"#;
    assert!(matches!(
        MsfCatalogDocument::decode(json, MsfCompression::None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn clone_without_packaging_inherits_sap_starting_types_from_locmaf_parent() {
    // packaging を省略した clone は SAP starting type を保持し、locmaf の親から継承できること
    let mut parent = locmaf_track("v", "i1");
    parent.max_grp_sap_starting_type = Some(2);
    parent.max_obj_sap_starting_type = Some(3);

    let fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    let resolved = fragment
        .into_track(&parent)
        .expect("locmaf の親から SAP starting type を継承できること");
    assert_eq!(resolved.max_grp_sap_starting_type, Some(2));
    assert_eq!(resolved.max_obj_sap_starting_type, Some(3));
}

#[test]
fn clone_cmaf_parent_as_locmaf_keeps_sap_starting_types() {
    // cmaf の親を packaging: "locmaf" で clone した場合も、SAP starting type を保持すること
    // (locmaf は cmaf と同じ packaging に従うため、捨てずに引き継ぐ)
    let mut parent = MsfTrack::new("v".to_string(), MsfPackaging::Cmaf, true);
    parent.init_ref = Some("i1".to_string());
    parent.max_grp_sap_starting_type = Some(2);
    parent.max_obj_sap_starting_type = Some(3);

    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    let resolved = fragment
        .into_track(&parent)
        .expect("cmaf の親を locmaf で clone できること");
    assert_eq!(resolved.packaging, MsfPackaging::Locmaf);
    assert_eq!(resolved.max_grp_sap_starting_type, Some(2));
    assert_eq!(resolved.max_obj_sap_starting_type, Some(3));
}

#[test]
fn update_without_packaging_inherits_sap_starting_types_from_locmaf_parent() {
    // update の継承でも locmaf の SAP starting type が引き継がれること
    let mut parent = locmaf_track("v", "i1");
    parent.max_grp_sap_starting_type = Some(2);
    parent.max_obj_sap_starting_type = Some(3);
    let doc = full_doc(vec![parent], Vec::new(), vec![inline_init("i1")]);
    let MsfCatalogDocument::Full(mut catalog) = doc else {
        panic!("完全カタログとして decode されること");
    };
    let fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("packaging を省略した update が受理されること");
    assert_eq!(catalog.tracks[0].max_grp_sap_starting_type, Some(2));
    assert_eq!(catalog.tracks[0].max_obj_sap_starting_type, Some(3));
}

#[test]
fn locmaf_version_constant_matches_the_supported_version() {
    // LOCMAF-02 §5: 本実装が対応する version は 0.4 である。定数を変更したときに
    // 気づけるよう、値をここで固定する。
    assert_eq!(shiguredo_moqt::locmaf::LOCMAF_VERSION, "0.4");
}

#[test]
fn locmaf_version_is_read_from_multi_key_packaging_metadata() {
    // §5: packagingMetadata は `;` 区切りの key=value であり、version 以外のキーが
    // 先にあっても version を読めること。
    let mut track = MsfTrack::new("v".to_string(), MsfPackaging::Locmaf, true);
    track.packaging_metadata = Some("frame=1;version=0.4".to_string());
    assert_eq!(track.locmaf_version(), Some("0.4"));
}

#[test]
fn locmaf_update_fragment_with_explicit_version_accepted_on_encode() {
    // packaging と packagingMetadata の両方を明示し、version を持つ update 断片は
    // encode できること (Update アームの受理経路)。
    let mut fragment = MsfCloneTrack::new("v".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("version=0.4".to_string());
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: fragment }],
        }],
    });
    doc.encode(MsfCompression::None)
        .expect("version を持つ locmaf の update 断片が encode できること");
}

#[test]
fn locmaf_clone_fragment_with_out_of_range_sap_starting_type_rejected_on_encode() {
    // cmaf / locmaf と明示した clone 断片の SAP starting type は encode 時にも値域を
    // 検査する (§3.5.2.1)。
    let mut fragment = MsfCloneTrack::new("v2".to_string(), "v".to_string());
    fragment.packaging = Some(MsfPackaging::Locmaf);
    fragment.packaging_metadata = Some("version=0.4".to_string());
    fragment.max_grp_sap_starting_type = Some(3);
    let doc = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![fragment],
        }],
    });
    assert_invalid_catalog_contains(
        doc.encode(MsfCompression::None),
        "maxGrpSapStartingType",
        "locmaf の clone 断片の SAP 値域違反が拒否されること",
    );
}
