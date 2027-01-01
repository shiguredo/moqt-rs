use super::*;

// ─── CMSF の Content Protection (draft-ietf-moq-cmsf-02 §5) ──────────────────

/// encode が InvalidCatalog を返し、そのメッセージが指定の語を含むことを確認する
fn assert_encode_invalid_contains(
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

/// decode が InvalidCatalog を返し、そのメッセージが指定の語を含むことを確認する
fn assert_decode_invalid_contains(json: &str, needle: &str, context: &str) {
    match MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None) {
        Err(MessageError::InvalidCatalog(message)) => assert!(
            message.contains(needle),
            "{context}: メッセージに '{needle}' が含まれること: {message}"
        ),
        other => panic!("{context}: InvalidCatalog を期待した: {other:?}"),
    }
}

/// decode が InvalidCatalog を返すことだけを確認する
///
/// 欠如したフィールド名は JSON パーサの位置情報としてしか現れないため、
/// メッセージの語では判定しない。
fn assert_decode_is_invalid(json: &str, context: &str) {
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "{context}: InvalidCatalog を期待した"
    );
}

/// テスト用の KID (実在の鍵ではない)
const KID_1: &str = "11111111-2222-3333-4444-555555555555";
/// テスト用の KID (実在の鍵ではない)
const KID_2: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

/// テスト用の Widevine の systemID (CMSF-02 Table 12)
const WIDEVINE: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";
/// テスト用の PlayReady の systemID (CMSF-02 Table 12)
const PLAYREADY: &str = "9a04f079-9840-4286-ab92-e65be0885f95";

/// テスト用の Content Protection エントリを作る
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): Widevine と PlayReady は pssh を要するため、
/// 既定で有効な Base64 の pssh を持たせる。pssh の欠落を検証するテストでは None にする。
fn content_protection(ref_id: &str, system_id: &str) -> CmsfContentProtection {
    CmsfContentProtection {
        ref_id: ref_id.to_string(),
        default_kids: vec![KID_1.to_string()],
        scheme: CmsfScheme::Cbcs,
        drm_system: CmsfDrmSystem {
            system_id: system_id.to_string(),
            la_url: None,
            cert_url: None,
            authz_url: None,
            pssh: Some("AAEC".to_string()),
            robustness: None,
        },
    }
}

/// cmaf の track を initRef と contentProtectionRefIDs 付きで作る
fn protected_cmaf_track(name: &str, init_ref: &str, ref_ids: &[&str]) -> MsfTrack {
    let mut track = MsfTrack::new(name.to_string(), MsfPackaging::Cmaf, true);
    track.init_ref = Some(init_ref.to_string());
    track.content_protection_ref_ids = Some(ref_ids.iter().map(|v| v.to_string()).collect());
    track
}

/// inline の initDataList entry を作る
fn inline_entry(id: &str) -> MsfInitData {
    MsfInitData {
        id: id.to_string(),
        kind: MsfInitDataKind::Inline,
        data: "AAEC".to_string(),
    }
}

/// contentProtections と contentProtectionRefIDs を持つカタログを組み立てる
fn protected_catalog() -> MsfCatalogDocument {
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    MsfCatalogDocument::Full(catalog)
}

#[test]
fn content_protection_roundtrips_through_encode_and_decode() {
    // draft-ietf-moq-cmsf-02 §5.2.1 / §5.2.2: root の contentProtections と
    // track の contentProtectionRefIDs が encode / decode で往復すること
    let doc = protected_catalog();
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    let decoded =
        MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること");
    assert_eq!(
        decoded, doc,
        "contentProtections と contentProtectionRefIDs が往復すること"
    );
}

#[test]
fn content_protection_json_uses_the_cmsf_key_names() {
    // draft-ietf-moq-cmsf-02 §5.2.1 / §5.2.1.4: JSON のキー名が仕様どおりであること
    let encoded = protected_catalog()
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    let json = String::from_utf8(encoded).expect("UTF-8 であること");
    for key in [
        "\"contentProtections\"",
        "\"refID\"",
        "\"defaultKID\"",
        "\"scheme\"",
        "\"cbcs\"",
        "\"drmSystem\"",
        "\"systemID\"",
        "\"contentProtectionRefIDs\"",
    ] {
        assert!(json.contains(key), "JSON に {key} が含まれること: {json}");
    }
}

#[test]
fn content_protection_entry_with_all_optional_fields_roundtrips() {
    // draft-ietf-moq-cmsf-02 §5.2.1.4.2〜§5.2.1.4.6: laURL / certURL / authzURL / pssh /
    // robustness は Optional
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.default_kids = vec![KID_1.to_string(), KID_2.to_string()];
    entry.scheme = CmsfScheme::Cenc;
    entry.drm_system.la_url = Some(CmsfDrmUrl {
        url: "https://example.com/license".to_string(),
        kind: Some("EME-1.0".to_string()),
    });
    entry.drm_system.cert_url = Some(CmsfDrmUrl {
        url: "https://example.com/cert".to_string(),
        kind: None,
    });
    entry.drm_system.authz_url = Some(CmsfDrmUrl {
        url: "https://example.com/authz".to_string(),
        kind: Some("OAuth2".to_string()),
    });
    entry.drm_system.pssh = Some("AAEC".to_string());
    entry.drm_system.robustness = Some("HW_SECURE_ALL".to_string());
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![entry];
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    let json = String::from_utf8(encoded.clone()).expect("UTF-8 であること");
    for key in ["\"authzURL\"", "\"robustness\"", "\"OAuth2\""] {
        assert!(
            json.contains(key),
            "Optional の authzURL / robustness を JSON に出力すること: {json}"
        );
    }
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること"),
        doc,
        "Optional の URL と pssh と robustness が往復すること"
    );
}

#[test]
fn duplicate_content_protection_ref_id_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1.1: refID は一意
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![
        content_protection("cp-0", WIDEVINE),
        content_protection("cp-0", WIDEVINE),
    ];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "MUST NOT be duplicated",
        "refID の重複",
    );
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","contentProtections":[
            {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
             "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}},
            {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
             "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}}],
            "tracks":[]}"#,
        "MUST NOT be duplicated",
        "decode の refID の重複",
    );
}

#[test]
fn empty_default_kid_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1.2: defaultKID は必須で 1 要素以上
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.default_kids.clear();
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![entry];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "at least one defaultKID",
        "defaultKID の空配列",
    );
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","contentProtections":[
            {"refID":"cp-0","defaultKID":[],
             "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"}}],
            "tracks":[]}"#,
        "at least one defaultKID",
        "decode の defaultKID の空配列",
    );
}

#[test]
fn missing_required_content_protection_field_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1: refID / defaultKID / scheme / drmSystem は Required
    for (json, context) in [
        (
            r#"{"version":"draft-02","contentProtections":[
                {"defaultKID":["11111111-2222-3333-4444-555555555555"],
                 "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"}}],
                "tracks":[]}"#,
            "refID の欠如",
        ),
        (
            r#"{"version":"draft-02","contentProtections":[
                {"refID":"cp-0","scheme":"cbcs",
                 "drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"}}],
                "tracks":[]}"#,
            "defaultKID の欠如",
        ),
        (
            r#"{"version":"draft-02","contentProtections":[
                {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
                 "drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"}}],
                "tracks":[]}"#,
            "scheme の欠如",
        ),
        (
            r#"{"version":"draft-02","contentProtections":[
                {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
                 "scheme":"cbcs"}],
                "tracks":[]}"#,
            "drmSystem の欠如",
        ),
        (
            r#"{"version":"draft-02","contentProtections":[
                {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
                 "scheme":"cbcs","drmSystem":{}}],
                "tracks":[]}"#,
            "systemID の欠如",
        ),
    ] {
        assert_decode_is_invalid(json, context);
    }
}

#[test]
fn unsupported_content_protection_scheme_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1.3 Table 10: 許容値は cenc / cbcs だけ
    for scheme in ["cbc1", "cens", "CENC"] {
        assert_decode_invalid_contains(
            &format!(
                r#"{{"version":"draft-02","contentProtections":[
                    {{"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
                      "scheme":"{scheme}","drmSystem":{{"systemID":"{WIDEVINE}"}}}}],
                    "tracks":[]}}"#
            ),
            "scheme",
            &format!("scheme '{}' の拒否", scheme),
        );
    }
}

#[test]
fn malformed_uuid_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1.2 / §5.2.1.4.1: UUID の 8-4-4-4-12 表記
    for kid in [
        "11111111222233334444555555555555",
        "1111-2222-3333-4444",
        "11111111-2222-3333-4444-55555555555g",
        "",
    ] {
        assert_decode_invalid_contains(
            &format!(
                r#"{{"version":"draft-02","contentProtections":[
                    {{"refID":"cp-0","defaultKID":["{kid}"],
                      "scheme":"cbcs","drmSystem":{{"systemID":"{WIDEVINE}"}}}}],
                    "tracks":[]}}"#
            ),
            "UUID",
            &format!("defaultKID '{kid}' の書式違反"),
        );
    }
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","contentProtections":[
            {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
             "scheme":"cbcs","drmSystem":{"systemID":"not-a-uuid"}}],
            "tracks":[]}"#,
        "UUID",
        "systemID の書式違反",
    );
}

#[test]
fn uuid_hex_digits_accept_upper_and_lower_case() {
    // draft-ietf-moq-cmsf-02 §5.2.1.2: 大文字小文字は問わない (実装判断)
    let upper = "11111111-2222-3333-4444-55555555555A";
    let mut entry = content_protection("cp-0", "EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED");
    entry.default_kids = vec![upper.to_string()];
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![entry];
    MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("大文字の UUID も受理されること");
}

#[test]
fn non_base64_pssh_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1.4.5: pssh は Base64
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","contentProtections":[
            {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
             "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
             "pssh":"not base64!!"}}],
            "tracks":[]}"#,
        "Base64",
        "pssh の Base64 違反",
    );
}

#[test]
fn fairplay_without_cert_url_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1.4.3: FairPlay は certURL が REQUIRED
    let mut entry = content_protection("cp-0", CMSF_FAIRPLAY_SYSTEM_ID);
    entry.drm_system.cert_url = None;
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![entry];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "certURL",
        "FairPlay の certURL の欠如",
    );
    // 大文字の systemID でも同じ検査を通ること
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","contentProtections":[
            {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
             "scheme":"cbcs","drmSystem":{"systemID":"94CE86FB-07FF-4F43-ADB8-93D2FA968CA2"}}],
            "tracks":[]}"#,
        "certURL",
        "大文字の FairPlay systemID",
    );
}

#[test]
fn fairplay_with_cert_url_is_accepted() {
    // draft-ietf-moq-cmsf-02 §6.4: FairPlay は certURL を持つ (pssh は省略できる)
    let mut entry = content_protection("cp-0", CMSF_FAIRPLAY_SYSTEM_ID);
    entry.drm_system.pssh = None;
    entry.drm_system.cert_url = Some(CmsfDrmUrl {
        url: "https://example.com/fairplay/cert".to_string(),
        kind: None,
    });
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![entry];
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること"),
        doc,
        "FairPlay の entry が往復すること"
    );
}

#[test]
fn empty_content_protection_ref_ids_is_rejected_for_cmaf() {
    // draft-ietf-moq-cmsf-02 §5.2.2: 空配列は「暗号化されているが参照が無い」状態
    let mut track = MsfTrack::new("v".to_string(), MsfPackaging::Cmaf, true);
    track.init_ref = Some("i1".to_string());
    track.content_protection_ref_ids = Some(Vec::new());
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![track];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "empty contentProtectionRefIDs",
        "cmaf の contentProtectionRefIDs の空配列",
    );
    // locmaf でも同じ
    assert_decode_invalid_contains(
        r#"{"version":"draft-02",
            "contentProtections":[{"refID":"cp-0",
              "defaultKID":["11111111-2222-3333-4444-555555555555"],
              "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}}],
            "tracks":[{"name":"v","packaging":"locmaf","isLive":true,"initRef":"i1",
              "packagingMetadata":"version=0.4","contentProtectionRefIDs":[]}],
            "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#,
        "empty contentProtectionRefIDs",
        "locmaf の contentProtectionRefIDs の空配列",
    );
}

#[test]
fn unresolvable_content_protection_ref_id_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.2: 各要素は root の refID に解決できること
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-9"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "not declared in contentProtections",
        "解決できない contentProtectionRefIDs",
    );
    assert_decode_invalid_contains(
        r#"{"version":"draft-02",
            "contentProtections":[{"refID":"cp-0",
              "defaultKID":["11111111-2222-3333-4444-555555555555"],
              "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}}],
            "tracks":[{"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1",
              "contentProtectionRefIDs":["cp-9"]}],
            "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#,
        "not declared in contentProtections",
        "decode の解決不能参照",
    );
}

#[test]
fn multiple_ref_ids_are_resolved_across_entries() {
    // draft-ietf-moq-cmsf-02 §5.2.1: 複数の DRM システムがある track は全 refID を並べる
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![protected_cmaf_track("v", "i1", &["cp-0", "cp-1"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![
        content_protection("cp-0", WIDEVINE),
        content_protection("cp-1", CMSF_FAIRPLAY_SYSTEM_ID),
    ];
    catalog.content_protections[1].drm_system.cert_url = Some(CmsfDrmUrl {
        url: "https://example.com/fairplay/cert".to_string(),
        kind: None,
    });
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること"),
        doc,
        "2 つの entry を参照する track が往復すること"
    );
}

#[test]
fn content_protection_ref_ids_on_non_cmsf_packaging_is_ignored_on_decode() {
    // draft-ietf-moq-msf-02 §5 の MUST ignore: cmaf / locmaf 以外では未知フィールド扱い
    let json = r#"{"version":"draft-02","tracks":[
        {"name":"v","packaging":"loc","isLive":true,
         "contentProtectionRefIDs":["cp-0"],"initRef":"i1"}],
        "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#;
    let decoded = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("decode に成功すること");
    let MsfCatalogDocument::Full(catalog) = decoded else {
        panic!("Full カタログであること");
    };
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids, None,
        "loc の track では contentProtectionRefIDs を捨てること"
    );
}

#[test]
fn content_protection_ref_ids_on_non_cmsf_packaging_is_rejected_on_encode() {
    // draft-ietf-moq-msf-02 §5.2.4.1 の SHOULD NOT: 手組みでも値を出力させない
    let mut track = MsfTrack::new("v".to_string(), MsfPackaging::Loc, true);
    track.init_ref = Some("i1".to_string());
    track.content_protection_ref_ids = Some(vec!["cp-0".to_string()]);
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![track];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "unless packaging is 'cmaf' or 'locmaf'",
        "loc の track の contentProtectionRefIDs",
    );
}

#[test]
fn invalid_element_type_in_ref_ids_is_rejected_for_cmsf() {
    // draft-ietf-moq-cmsf-02 §5.2.2: 配列と文字列以外は reject する
    for value in ["\"cp-0\"", "[1]", "[null]", "[true]", "[{}]"] {
        assert_decode_is_invalid(
            &format!(
                r#"{{"version":"draft-02","tracks":[
                    {{"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1",
                      "contentProtectionRefIDs":{value}}}],
                    "initDataList":[{{"id":"i1","type":"inline","data":"AAEC"}}]}}"#
            ),
            &format!("contentProtectionRefIDs の型不正 {value}"),
        );
    }
}

#[test]
fn track_level_content_protections_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1: track-level への複製は禁止
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","tracks":[
            {"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1",
             "contentProtections":[]}],
            "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#,
        "MUST NOT be present at the track level",
        "cmaf の track-level contentProtections",
    );
    // locmaf 以外の packaging では未知フィールドとして無視する
    let json = r#"{"version":"draft-02","tracks":[
        {"name":"v","packaging":"loc","isLive":true,
         "contentProtections":[],"initRef":"i1"}],
        "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#;
    MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("loc の track では無視されること");
}

#[test]
fn delta_root_content_protections_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1: contentProtections は root field であり、
    // draft-ietf-moq-msf-02 §5.3: delta update は他の Root Catalog fields を含まない
    assert_decode_invalid_contains(
        r#"{"contentProtections":[],"generatedAt":1,"deltaUpdate":[{"op":"add","tracks":[]}]}"#,
        "MUST NOT contain 'contentProtections'",
        "delta の contentProtections",
    );
}

#[test]
fn delta_added_track_resolves_ref_ids_against_the_base_catalog() {
    // draft-ietf-moq-cmsf-02 §5.2.2: delta で追加した track の参照は
    // 基底カタログの entry に対して解決する
    let mut catalog = MsfCatalog::new();
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![protected_cmaf_track("v", "i1", &["cp-0"])],
        }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("既存 entry に解決できること");
    assert_eq!(catalog.tracks.len(), 1, "delta で追加した track が残ること");
}

#[test]
fn delta_added_track_with_unresolvable_ref_id_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.2: 解決できない参照はカタログ不正
    let mut catalog = MsfCatalog::new();
    catalog.init_data_list = vec![inline_entry("i1")];
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![protected_cmaf_track("v", "i1", &["cp-9"])],
        }],
    };
    assert!(matches!(
        catalog.apply_delta(&delta, None),
        Err(MessageError::InvalidCatalog(_))
    ));
    assert!(
        catalog.tracks.is_empty(),
        "失敗時は track が追加されないこと"
    );
}

#[test]
fn clone_fragment_with_cmsf_content_protections_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.1: clone / update の断片でも track-level の複製を拒否する。
    // packaging を省略した断片も、key の存在を保持する手段がないため断片の時点で拒否する。
    for fragment in [
        r#"{"op":"clone","tracks":[{"name":"c","parentName":"v",
            "contentProtections":[]}]}"#,
        r#"{"op":"clone","tracks":[{"name":"c","parentName":"v","packaging":"cmaf",
            "contentProtections":[]}]}"#,
    ] {
        assert_decode_invalid_contains(
            &format!(r#"{{"generatedAt":1,"deltaUpdate":[{fragment}]}}"#),
            "MUST NOT be present at the track level",
            "clone の track-level contentProtections",
        );
    }
}

#[test]
fn clone_fragment_with_empty_ref_ids_is_rejected_for_explicit_cmaf() {
    // draft-ietf-moq-cmsf-02 §5.2.2: packaging を cmaf / locmaf と明示した断片は
    // 空配列を断片の時点で拒否する
    assert_decode_invalid_contains(
        r#"{"generatedAt":1,"deltaUpdate":[{"op":"clone","tracks":[
            {"name":"c","parentName":"v","packaging":"cmaf",
             "contentProtectionRefIDs":[]}]}]}"#,
        "empty contentProtectionRefIDs",
        "clone の空配列",
    );
}

#[test]
fn clone_fragment_keeps_ref_ids_when_packaging_is_omitted() {
    // draft-ietf-moq-msf-02 §5.1.6: packaging を省略した断片は親から継承するため、
    // 断片の時点では値を保持し、継承の解決後に判定する
    let json = r#"{"generatedAt":1,"deltaUpdate":[{"op":"clone","tracks":[
        {"name":"c","parentName":"v","contentProtectionRefIDs":["cp-0"]}]}]}"#;
    let doc = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("decode に成功すること");
    let MsfCatalogDocument::Delta(delta) = doc else {
        panic!("delta update であること");
    };
    let MsfDeltaOperation::Clone { tracks } = &delta.operations[0] else {
        panic!("clone であること");
    };
    assert_eq!(
        tracks[0].content_protection_ref_ids,
        Some(vec!["cp-0".to_string()]),
        "packaging を省略した断片は値を保持すること"
    );
}

#[test]
fn clone_inherits_ref_ids_from_parent_and_drops_them_for_other_packaging() {
    // draft-ietf-moq-msf-02 §5.1.6 + draft-ietf-moq-cmsf-02 §5.2.2: 継承の解決後に
    // cmaf / locmaf なら値を残し、それ以外なら捨てる
    let mut parent = MsfTrack::new("v".to_string(), MsfPackaging::Cmaf, true);
    parent.init_ref = Some("i1".to_string());
    parent.content_protection_ref_ids = Some(vec!["cp-0".to_string()]);
    let mut clone = MsfCloneTrack::new("c".to_string(), "v".to_string());
    clone.init_ref = Some("i1".to_string());
    let resolved = clone
        .clone()
        .into_track(&parent)
        .expect("継承が解決できること");
    assert_eq!(
        resolved.content_protection_ref_ids,
        Some(vec!["cp-0".to_string()]),
        "cmaf を継承した clone は値を保持すること"
    );

    let mut clone = MsfCloneTrack::new("c".to_string(), "v".to_string());
    clone.packaging = Some(MsfPackaging::Loc);
    clone.init_ref = Some("i1".to_string());
    let resolved = clone.into_track(&parent).expect("継承が解決できること");
    assert_eq!(
        resolved.content_protection_ref_ids, None,
        "cmaf 以外を明示した clone は値を捨てること"
    );
}

#[test]
fn debug_output_hides_content_protection_urls_and_pssh() {
    // URL は認証トークンを含み得るため、Debug では値ではなくバイト長だけを表示する
    let entry = CmsfContentProtection {
        ref_id: "cp-0".to_string(),
        default_kids: vec![KID_1.to_string()],
        scheme: CmsfScheme::Cenc,
        drm_system: CmsfDrmSystem {
            system_id: WIDEVINE.to_string(),
            la_url: Some(CmsfDrmUrl {
                url: "https://secret.example.com/license?token=abc".to_string(),
                kind: None,
            }),
            cert_url: Some(CmsfDrmUrl {
                url: "https://secret.example.com/cert?token=def".to_string(),
                kind: None,
            }),
            authz_url: Some(CmsfDrmUrl {
                url: "https://secret.example.com/authz?token=ghi".to_string(),
                kind: Some("OAuth2".to_string()),
            }),
            pssh: Some("ZGVhZGJlZWY=".to_string()),
            robustness: Some("HW_SECURE_ALL".to_string()),
        },
    };
    let debug = format!("{entry:?}");
    for secret in [
        "secret.example.com",
        "token=abc",
        "token=def",
        "token=ghi",
        "ZGVhZGJlZWY=",
    ] {
        assert!(
            !debug.contains(secret),
            "Debug に '{secret}' が出ないこと: {debug}"
        );
    }
    // CmsfDrmUrl を単独で Debug 出力しても値が漏れないこと
    let url = CmsfDrmUrl {
        url: "https://secret.example.com/license?token=abc".to_string(),
        kind: None,
    };
    let debug = format!("{url:?}");
    assert!(
        !debug.contains("secret.example.com") && !debug.contains("token=abc"),
        "CmsfDrmUrl の Debug に url が出ないこと: {debug}"
    );
}

#[test]
fn cmsf_scheme_strings_match_the_specification() {
    // draft-ietf-moq-cmsf-02 §5.2.1.3 Table 10
    assert_eq!(CmsfScheme::Cenc.as_str(), "cenc");
    assert_eq!(CmsfScheme::Cbcs.as_str(), "cbcs");
}

#[test]
fn cmsf_5_2_example_roundtrip() {
    // draft-ietf-moq-cmsf-02 §6.4 の例を、version を draft-02 にし、省略記号の
    // data / pssh を有効な Base64 に置き換えて往復できること。
    // 例は Widevine / PlayReady / FairPlay の 3 entry を参照する保護映像と、
    // 保護されていない音声からなる。
    let json = r#"{
      "version": "draft-02",
      "generatedAt": 1746104606044,
      "contentProtections": [
        {
          "refID": "1",
          "defaultKID": ["01234567-89ab-cdef-0123-456789abcdef"],
          "scheme": "cbcs",
          "drmSystem": {
            "systemID": "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
            "laURL": {"url": "https://widevine-license.example.com/proxy"},
            "pssh": "AAAAP3Bzc2g="
          }
        },
        {
          "refID": "2",
          "defaultKID": ["01234567-89ab-cdef-0123-456789abcdef"],
          "scheme": "cbcs",
          "drmSystem": {
            "systemID": "9a04f079-9840-4286-ab92-e65be0885f95",
            "laURL": {"url": "https://playready-license.example.com/auth"},
            "pssh": "AAACvnBzc2g=",
            "robustness": "3000"
          }
        },
        {
          "refID": "3",
          "defaultKID": ["01234567-89ab-cdef-0123-456789abcdef"],
          "scheme": "cbcs",
          "drmSystem": {
            "systemID": "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
            "laURL": {"url": "https://fps-license.example.com/api/licenses"},
            "certURL": {"url": "https://fps-license.example.com/cert"}
          }
        }
      ],
      "tracks": [
        {
          "name": "video_protected",
          "packaging": "cmaf",
          "isLive": true,
          "buffers": {"target": 1500},
          "role": "video",
          "renderGroup": 1,
          "altGroup": 1,
          "initRef": "1",
          "codec": "avc3.4D401F",
          "framerate": 25,
          "bitrate": 581905,
          "width": 1280,
          "height": 720,
          "contentProtectionRefIDs": ["1", "2", "3"]
        },
        {
          "name": "audio",
          "packaging": "cmaf",
          "isLive": true,
          "buffers": {"target": 1500},
          "role": "audio",
          "renderGroup": 1,
          "initRef": "2",
          "codec": "mp4a.40.5",
          "samplerate": 48000,
          "channelConfig": "2",
          "bitrate": 67071
        }
      ],
      "initDataList": [
        {"id": "1", "type": "inline", "data": "AAAAHGZ0eXBjbWYy"},
        {"id": "2", "type": "inline", "data": "AAAAHGZ0eXBjbWYy"}
      ]
    }"#;
    let decoded = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("§5.2 の例を decode できること");
    let encoded = decoded
        .encode(MsfCompression::None)
        .expect("§5.2 の例を encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        decoded,
        "§5.2 の例が往復すること"
    );
    let MsfCatalogDocument::Full(catalog) = decoded else {
        panic!("Full カタログであること");
    };
    assert_eq!(
        catalog.content_protections.len(),
        3,
        "§5.2 の例は 3 entry を持つこと"
    );
    assert!(
        catalog.content_protections[2].drm_system.pssh.is_none(),
        "§5.2 の FairPlay entry は pssh を持たないこと"
    );
    assert_eq!(
        catalog.content_protections[1]
            .drm_system
            .robustness
            .as_deref(),
        Some("3000"),
        "§5.2 の PlayReady entry は robustness を持つこと"
    );
    assert!(
        catalog.tracks[1].content_protection_ref_ids.is_none(),
        "保護されていない音声 track は contentProtectionRefIDs を持たないこと"
    );
}

#[test]
fn cmsf_6_5_example_roundtrip() {
    // draft-ietf-moq-cmsf-02 §6.5 の例を、version を draft-02 にし、省略記号の
    // data / pssh を有効な Base64 に置き換えて往復できること。
    // ClearKey の laURL が type を持ち、systemID が DASH-IF Clear Key の値を持つ例である。
    let json = r#"{
      "version": "draft-02",
      "generatedAt": 1746104606044,
      "contentProtections": [
        {
          "refID": "1",
          "defaultKID": ["01234567-89ab-cdef-0123-456789abcdef"],
          "scheme": "cenc",
          "drmSystem": {
            "systemID": "e2719d58-a985-b3c9-781a-b030af78d30e",
            "laURL": {
              "url": "https://clearkey-server.example.com/clearkey",
              "type": "EME-1.0"
            },
            "pssh": "AAAANHBzc2gBAAAAEHfv7MCyTQKs"
          }
        }
      ],
      "tracks": [
        {
          "name": "video",
          "packaging": "cmaf",
          "isLive": true,
          "buffers": {"target": 1500},
          "role": "video",
          "renderGroup": 1,
          "initRef": "init-video",
          "codec": "avc1.640028",
          "framerate": 30,
          "bitrate": 5000000,
          "width": 1920,
          "height": 1080,
          "contentProtectionRefIDs": ["1"]
        }
      ],
      "initDataList": [
        {"id": "init-video", "type": "inline", "data": "AAAAHGZ0eXBjbWYy"}
      ]
    }"#;
    let decoded = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("§6.5 の例を decode できること");
    let MsfCatalogDocument::Full(catalog) = &decoded else {
        panic!("Full カタログであること");
    };
    assert_eq!(
        catalog.content_protections[0]
            .drm_system
            .la_url
            .as_ref()
            .expect("laURL を持つこと")
            .kind
            .as_deref(),
        Some("EME-1.0"),
        "§6.5 の例の laURL は type を持つこと"
    );
    assert_eq!(
        catalog.content_protections[0].drm_system.system_id, CMSF_CLEARKEY_SYSTEM_ID,
        "§6.5 の例の systemID が DASH-IF Clear Key の値であること"
    );
    let encoded = decoded
        .encode(MsfCompression::None)
        .expect("§6.5 の例を encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        decoded,
        "§6.5 の例が往復すること"
    );
}

#[test]
fn update_fragment_rejects_empty_ref_ids_for_cmaf() {
    // draft-ietf-moq-cmsf-02 §5.2.2: update の断片でも、packaging を cmaf と明示した
    // 断片の空配列は継承の解決前に拒否する
    assert_decode_invalid_contains(
        r#"{"deltaUpdate":[{"op":"update","tracks":[
            {"name":"v","parentName":"v","packaging":"cmaf",
             "contentProtectionRefIDs":[]}]}],"generatedAt":1}"#,
        "empty contentProtectionRefIDs",
        "update の空配列",
    );
}

#[test]
fn update_fragment_with_other_packaging_drops_ref_ids() {
    // draft-ietf-moq-cmsf-02 §5.2.2: packaging を cmaf / locmaf 以外と明示した断片は
    // 未知フィールドとして捨て、継承した値も残さない
    let json = r#"{"version":"draft-02","tracks":[
        {"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1",
         "contentProtectionRefIDs":["cp-0"]}],
        "contentProtections":[{"refID":"cp-0",
          "defaultKID":["11111111-2222-3333-4444-555555555555"],
          "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}}],
        "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#;
    let MsfCatalogDocument::Full(mut base) =
        MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
            .expect("decode に成功すること")
    else {
        panic!("Full カタログであること");
    };
    let delta_json = r#"{"deltaUpdate":[{"op":"update","tracks":[
        {"name":"v","parentName":"v","packaging":"loc"}]}],"generatedAt":1}"#;
    let MsfCatalogDocument::Delta(delta) =
        MsfCatalogDocument::decode(delta_json.as_bytes(), MsfCompression::None)
            .expect("decode に成功すること")
    else {
        panic!("delta update であること");
    };
    base.apply_delta(&delta, None).expect("適用に成功すること");
    assert_eq!(
        base.tracks[0].content_protection_ref_ids, None,
        "packaging を loc に変えた update は参照を捨てること"
    );
}

#[test]
fn clone_fragment_with_other_packaging_ignores_track_level_content_protections() {
    // draft-ietf-moq-cmsf-02 §5.2.1: packaging を明示して cmaf / locmaf 以外とした
    // 断片では、他の CMSF フィールドと同じく未知フィールドとして無視する
    let json = r#"{"deltaUpdate":[{"op":"clone","tracks":[
        {"name":"c","parentName":"v","packaging":"loc","contentProtections":[]}]}],"generatedAt":1}"#;
    MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("loc を明示した clone では無視されること");
}

#[test]
fn empty_content_protections_is_not_emitted() {
    // draft-ietf-moq-cmsf-02 §5.2.1: contentProtections は Optional であり、
    // 保護された track が 1 つも無いカタログでは出力しない
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![MsfTrack::new("v".to_string(), MsfPackaging::Loc, true)];
    let encoded = MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    let json = String::from_utf8(encoded).expect("UTF-8 であること");
    assert!(
        !json.contains("contentProtections"),
        "空の contentProtections は出力しないこと: {json}"
    );
}

#[test]
fn empty_ref_id_and_empty_drm_url_are_rejected() {
    // 実装判断: refID と drmSystem の URL は空文字列を拒否する。
    // 空の ID は track から参照できず、空の URL は取得先を示さないためである。
    let mut entry = content_protection("", WIDEVINE);
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry.clone()];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "refID MUST NOT be empty",
        "空の refID",
    );
    entry.ref_id = "cp-0".to_string();
    entry.drm_system.la_url = Some(CmsfDrmUrl {
        url: String::new(),
        kind: None,
    });
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "URL MUST NOT be empty",
        "空の laURL",
    );

    // authzURL の空文字列も encode と decode の両方で拒否する
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.drm_system.authz_url = Some(CmsfDrmUrl {
        url: String::new(),
        kind: None,
    });
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "URL MUST NOT be empty",
        "空の authzURL",
    );
    assert_decode_invalid_contains(
        r#"{"version":"draft-02","contentProtections":[
            {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
             "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
               "pssh":"AAEC","authzURL":{"url":""}}}],
            "tracks":[]}"#,
        "URL MUST NOT be empty",
        "空の authzURL (decode)",
    );
}

#[test]
fn drm_system_authz_url_and_robustness_are_parsed_and_unknown_keys_are_ignored() {
    // draft-ietf-moq-cmsf-02 §5.2.1.4.4 (Authorization URL) / §5.2.1.4.6 (Robustness):
    // authzURL は laURL / certURL と同じ URL object、robustness は任意の文字列である。
    // authzURL / robustness を未知 key として捨てない。定義されていない key は引き続き
    // 無視する (§5 の MUST ignore)。
    let json = r#"{"version":"draft-02","contentProtections":[
        {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
         "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
           "pssh":"AAEC",
           "authzURL":{"url":"https://example.com/authz","type":"OAuth2"},
           "robustness":"HW_SECURE_ALL",
           "authorizationURL":{"url":"https://example.com/legacy"}}}],
        "tracks":[]}"#;
    let decoded = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("authzURL / robustness と未知 key を持つカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = decoded else {
        panic!("Full カタログであること");
    };
    let drm = &catalog.content_protections[0].drm_system;
    assert_eq!(
        drm.authz_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/authz".to_string(),
            kind: Some("OAuth2".to_string()),
        }),
        "authzURL の url と type を保持すること"
    );
    assert_eq!(
        drm.robustness.as_deref(),
        Some("HW_SECURE_ALL"),
        "robustness を保持すること"
    );
    assert_eq!(drm.la_url, None, "未知 key は laURL として解釈しないこと");
    assert_eq!(
        drm.cert_url, None,
        "未知 key は certURL として解釈しないこと"
    );

    // robustness は DRM 固有の文字列であり、空文字列も値の制約なしに往復する
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.drm_system.robustness = Some(String::new());
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry];
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("空文字列の robustness を encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("空文字列の robustness を decode できること"),
        doc,
        "空文字列の robustness が往復すること"
    );
}

#[test]
fn cloned_catalog_preserves_authz_url_and_robustness() {
    // draft-ietf-moq-cmsf-02 §5.2.1.4 (DRM System): authzURL と robustness を持つ
    // カタログの複製でも値が失われないこと
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.drm_system.authz_url = Some(CmsfDrmUrl {
        url: "https://example.com/authz".to_string(),
        kind: Some("OAuth2".to_string()),
    });
    entry.drm_system.robustness = Some("HW_SECURE_ALL".to_string());
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry];
    let doc = MsfCatalogDocument::Full(catalog);
    assert_eq!(
        doc.clone(),
        doc,
        "authzURL と robustness を持つカタログを clone しても値が保たれること"
    );
}

#[test]
fn non_cmsf_track_ignores_all_ref_ids_shapes() {
    // draft-ietf-moq-msf-02 §5 の MUST ignore: cmaf / locmaf 以外の track では
    // 型・空配列・解決のいずれも検証せずに捨てる
    for value in ["[]", "[\"cp-0\"]", "\"cp-0\"", "[1]", "[null]"] {
        let json = format!(
            r#"{{"version":"draft-02","tracks":[
                {{"name":"v","packaging":"loc","isLive":true,
                  "contentProtectionRefIDs":{value}}}],
                "initDataList":[]}}"#
        );
        let decoded = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
            .unwrap_or_else(|e| panic!("loc の track では {value} を捨てること: {e:?}"));
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("Full カタログであること");
        };
        assert_eq!(
            catalog.tracks[0].content_protection_ref_ids, None,
            "loc の track では {value} を捨てること"
        );
    }
}

#[test]
fn publish_tracks_empty_ref_ids_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.2: tracks と publishTracks の両方を対象にする
    let mut track = MsfTrack::new("v".to_string(), MsfPackaging::Cmaf, true);
    track.init_ref = Some("i1".to_string());
    track.content_protection_ref_ids = Some(Vec::new());
    let mut catalog = MsfCatalog::new();
    catalog.publish_tracks = vec![track];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "empty contentProtectionRefIDs",
        "publishTracks の空配列",
    );
    assert_decode_invalid_contains(
        r#"{"version":"draft-02",
            "contentProtections":[{"refID":"cp-0",
              "defaultKID":["11111111-2222-3333-4444-555555555555"],
              "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}}],
            "tracks":[],
            "publishTracks":[{"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1",
              "contentProtectionRefIDs":[]}],
            "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#,
        "empty contentProtectionRefIDs",
        "publishTracks の空配列 (decode)",
    );
}

#[test]
fn publish_tracks_unresolvable_ref_id_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.2: publishTracks の参照も解決できること
    let mut catalog = MsfCatalog::new();
    catalog.publish_tracks = vec![protected_cmaf_track("v", "i1", &["cp-9"])];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "not declared in contentProtections",
        "publishTracks の解決不能参照",
    );
}

#[test]
fn delta_add_empty_ref_ids_is_rejected() {
    // draft-ietf-moq-cmsf-02 §5.2.2: delta の add も cmaf / locmaf の空配列を拒否する
    let mut catalog = MsfCatalog::new();
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![protected_cmaf_track("v", "i1", &[])],
        }],
    };
    match catalog.apply_delta(&delta, None) {
        Err(MessageError::InvalidCatalog(message)) => assert!(
            message.contains("empty contentProtectionRefIDs"),
            "delta add の空配列を理由に拒否すること: {message}"
        ),
        other => panic!("InvalidCatalog を期待した: {other:?}"),
    }
}

#[test]
fn delta_apply_revalidates_content_protection_urls() {
    // draft-ietf-moq-cmsf-02 §5.2.1: delta update は root の contentProtections を持てないが、
    // 適用後の完全なカタログとして基底カタログの entry を再検証する。
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![MsfTrack::new("v".to_string(), MsfPackaging::Loc, true)];
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.drm_system.authz_url = Some(CmsfDrmUrl {
        url: String::new(),
        kind: None,
    });
    catalog.content_protections = vec![entry];
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add {
            tracks: vec![MsfTrack::new("w".to_string(), MsfPackaging::Loc, true)],
        }],
    };
    match catalog.apply_delta(&delta, None) {
        Err(MessageError::InvalidCatalog(message)) => assert!(
            message.contains("URL MUST NOT be empty"),
            "delta 適用後に空の authzURL を拒否すること: {message}"
        ),
        other => panic!("InvalidCatalog を期待した: {other:?}"),
    }
}

#[test]
fn clone_inheritance_with_empty_ref_ids_is_rejected_after_resolution() {
    // draft-ietf-moq-cmsf-02 §5.2.2: packaging を省略した clone の空配列は、
    // 継承の解決後に cmaf なら拒否する
    let parent = protected_cmaf_track("v", "i1", &["cp-0"]);
    let mut clone = MsfCloneTrack::new("c".to_string(), "v".to_string());
    clone.init_ref = Some("i1".to_string());
    clone.content_protection_ref_ids = Some(Vec::new());
    assert!(matches!(
        clone.into_track(&parent),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn cloned_track_with_ref_ids_is_encoded_and_decoded() {
    // draft-ietf-moq-msf-02 §5.1.6: clone 断片で再定義した contentProtectionRefIDs が
    // encode / decode で往復すること
    let mut clone = MsfCloneTrack::new("c".to_string(), "v".to_string());
    clone.content_protection_ref_ids = Some(vec!["cp-0".to_string()]);
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Clone {
            tracks: vec![clone.clone()],
        }],
    };
    let doc = MsfCatalogDocument::Delta(delta);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    let decoded =
        MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること");
    let MsfCatalogDocument::Delta(delta) = decoded else {
        panic!("delta update であること");
    };
    let MsfDeltaOperation::Clone { tracks } = &delta.operations[0] else {
        panic!("clone であること");
    };
    assert_eq!(
        tracks[0].content_protection_ref_ids,
        Some(vec!["cp-0".to_string()]),
        "clone 断片の contentProtectionRefIDs が往復すること"
    );
}

#[test]
fn fabricated_clone_fragments_are_rejected_on_encode() {
    // draft-ietf-moq-cmsf-02 §5.2.2: 手組みの delta でも、packaging を cmaf と明示した
    // 断片の空配列と、cmaf / locmaf 以外と明示した断片の値は encode で拒否する
    for (track, context) in [
        (
            {
                let mut t = MsfCloneTrack::new("c".to_string(), "v".to_string());
                t.packaging = Some(MsfPackaging::Cmaf);
                t.content_protection_ref_ids = Some(Vec::new());
                t
            },
            "cmaf 明示 + 空配列",
        ),
        (
            {
                let mut t = MsfCloneTrack::new("c".to_string(), "v".to_string());
                t.packaging = Some(MsfPackaging::Loc);
                t.content_protection_ref_ids = Some(vec!["cp-0".to_string()]);
                t
            },
            "loc 明示 + 値あり",
        ),
    ] {
        let delta = MsfDeltaUpdate {
            generated_at: 1,
            operations: vec![MsfDeltaOperation::Clone {
                tracks: vec![track],
            }],
        };
        assert_encode_invalid_contains(
            MsfCatalogDocument::Delta(delta).encode(MsfCompression::None),
            "contentProtectionRefIDs",
            context,
        );
    }
}

#[test]
fn entry_level_violations_are_rejected_on_both_decode_and_encode() {
    // draft-ietf-moq-cmsf-02 §5.2.1: entry 単位の検証は decode と encode の両方で行う
    let uuid_invalid = r#"{"version":"draft-02","contentProtections":[
        {"refID":"cp-0","defaultKID":["bad-uuid"],
         "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"}}],
        "tracks":[]}"#;
    assert_decode_invalid_contains(uuid_invalid, "UUID", "decode の UUID 違反");
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.default_kids = vec!["bad-uuid".to_string()];
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "UUID",
        "encode の UUID 違反",
    );

    let pssh_invalid = r#"{"version":"draft-02","contentProtections":[
        {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
         "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
          "pssh":"not base64!!"}}],
        "tracks":[]}"#;
    assert_decode_invalid_contains(pssh_invalid, "Base64", "decode の Base64 違反");
    let mut entry = content_protection("cp-0", WIDEVINE);
    entry.drm_system.pssh = Some("not base64!!".to_string());
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![entry];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "Base64",
        "encode の Base64 違反",
    );
}

#[test]
fn cmsf_clearkey_system_ids_match_the_specification() {
    // draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4 (ClearKey content protection):
    // catalog の drmSystem.systemID は DASH-IF Clear Key の値、PSSH box は W3C Common
    // SystemID を使う。この 2 つは別物である。
    assert_eq!(
        CMSF_CLEARKEY_SYSTEM_ID, "e2719d58-a985-b3c9-781a-b030af78d30e",
        "ClearKey の DRM systemID が仕様の値と一致すること"
    );
    assert_eq!(
        CMSF_COMMON_SYSTEM_ID, "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b",
        "ClearKey の PSSH に載せる Common SystemID が仕様の値と一致すること"
    );
    assert_ne!(
        CMSF_CLEARKEY_SYSTEM_ID, CMSF_COMMON_SYSTEM_ID,
        "ClearKey の DRM systemID と PSSH の Common SystemID が異なること"
    );
}

/// 同じ altGroup の track が異なる content protection scheme を参照する catalog を拒否する
///
/// draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme): "All tracks of a switching set MUST use
/// the same scheme." switching set は同じ altGroup を持つ track 群である (§3.2)。
#[test]
fn alt_group_with_mixed_content_protection_schemes_is_rejected() {
    let mut cbcs = content_protection("cp-0", WIDEVINE);
    cbcs.scheme = CmsfScheme::Cbcs;
    let mut cenc = content_protection("cp-1", WIDEVINE);
    cenc.scheme = CmsfScheme::Cenc;
    let mut a = protected_cmaf_track("a", "i1", &["cp-0"]);
    a.alt_group = Some(1);
    let mut b = protected_cmaf_track("b", "i1", &["cp-1"]);
    b.alt_group = Some(1);
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![a, b];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![cbcs, cenc];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "MUST use the same content protection scheme",
        "encode の altGroup 内 scheme 不一致",
    );
    assert_decode_invalid_contains(
        r#"{"version":"draft-02",
            "contentProtections":[
              {"refID":"cp-0","defaultKID":["11111111-2222-3333-4444-555555555555"],
               "scheme":"cbcs","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}},
              {"refID":"cp-1","defaultKID":["11111111-2222-3333-4444-555555555555"],
               "scheme":"cenc","drmSystem":{"systemID":"edef8ba9-79d6-4ace-a3c8-27dcd51d21ed","pssh":"AAEC"}}],
            "tracks":[
              {"name":"a","packaging":"cmaf","isLive":true,"altGroup":1,
               "initRef":"i1","contentProtectionRefIDs":["cp-0"]},
              {"name":"b","packaging":"cmaf","isLive":true,"altGroup":1,
               "initRef":"i1","contentProtectionRefIDs":["cp-1"]}],
            "initDataList":[{"id":"i1","type":"inline","data":"AAEC"}]}"#,
        "MUST use the same content protection scheme",
        "decode の altGroup 内 scheme 不一致",
    );
}

/// 同じ altGroup の track が同じ scheme を参照する catalog は受理されること
#[test]
fn alt_group_with_same_content_protection_scheme_is_accepted() {
    let mut a = protected_cmaf_track("a", "i1", &["cp-0"]);
    a.alt_group = Some(1);
    let mut b = protected_cmaf_track("b", "i1", &["cp-1"]);
    b.alt_group = Some(1);
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![a, b];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![
        content_protection("cp-0", WIDEVINE),
        content_protection("cp-1", WIDEVINE),
    ];
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること"),
        doc,
        "同じ scheme の track 群が往復すること"
    );
}

/// altGroup が同じでも、保護されていない track は scheme 比較の対象にしないこと
#[test]
fn alt_group_with_unprotected_track_is_accepted() {
    let mut a = protected_cmaf_track("a", "i1", &["cp-0"]);
    a.alt_group = Some(1);
    let mut b = MsfTrack::new("b".to_string(), MsfPackaging::Cmaf, true);
    b.init_ref = Some("i1".to_string());
    b.alt_group = Some(1);
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![a, b];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![content_protection("cp-0", WIDEVINE)];
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("encode に成功すること");
    MsfCatalogDocument::decode(&encoded, MsfCompression::None).expect("decode に成功すること");
}

/// tracks と publishTracks をまたいでも altGroup の scheme を比較すること
#[test]
fn alt_group_scheme_mismatch_across_tracks_and_publish_tracks_is_rejected() {
    let mut a = protected_cmaf_track("a", "i1", &["cp-0"]);
    a.alt_group = Some(1);
    let mut b = protected_cmaf_track("b", "i1", &["cp-1"]);
    b.alt_group = Some(1);
    let mut cbcs = content_protection("cp-0", WIDEVINE);
    cbcs.scheme = CmsfScheme::Cbcs;
    let mut cenc = content_protection("cp-1", WIDEVINE);
    cenc.scheme = CmsfScheme::Cenc;
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![a];
    catalog.publish_tracks = vec![b];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![cbcs, cenc];
    assert_encode_invalid_contains(
        MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
        "MUST use the same content protection scheme",
        "tracks と publishTracks をまたぐ altGroup の scheme 不一致",
    );
}

/// delta 適用後の altGroup の scheme 不一致を拒否し、適用を巻き戻すこと
#[test]
fn delta_added_track_with_different_alt_group_scheme_is_rejected() {
    let mut a = protected_cmaf_track("a", "i1", &["cp-0"]);
    a.alt_group = Some(1);
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![a];
    catalog.init_data_list = vec![inline_entry("i1")];
    let mut cbcs = content_protection("cp-0", WIDEVINE);
    cbcs.scheme = CmsfScheme::Cbcs;
    let mut cenc = content_protection("cp-1", WIDEVINE);
    cenc.scheme = CmsfScheme::Cenc;
    catalog.content_protections = vec![cbcs, cenc];
    let mut b = protected_cmaf_track("b", "i1", &["cp-1"]);
    b.alt_group = Some(1);
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add { tracks: vec![b] }],
    };
    let error = catalog
        .apply_delta(&delta, None)
        .expect_err("altGroup 内の scheme 不一致は拒否されること");
    assert!(
        matches!(&error, MessageError::InvalidCatalog(message) if message.contains("MUST use the same content protection scheme")),
        "エラーメッセージが scheme 不一致を示すこと: {error:?}"
    );
    assert_eq!(catalog.tracks.len(), 1, "失敗時は track が追加されないこと");
}

/// delta 適用後の altGroup の scheme が一致すれば受理されること
#[test]
fn delta_added_track_with_same_alt_group_scheme_is_accepted() {
    let mut a = protected_cmaf_track("a", "i1", &["cp-0"]);
    a.alt_group = Some(1);
    let mut catalog = MsfCatalog::new();
    catalog.tracks = vec![a];
    catalog.init_data_list = vec![inline_entry("i1")];
    catalog.content_protections = vec![
        content_protection("cp-0", WIDEVINE),
        content_protection("cp-1", WIDEVINE),
    ];
    let mut b = protected_cmaf_track("b", "i1", &["cp-1"]);
    b.alt_group = Some(1);
    let delta = MsfDeltaUpdate {
        generated_at: 1,
        operations: vec![MsfDeltaOperation::Add { tracks: vec![b] }],
    };
    catalog
        .apply_delta(&delta, None)
        .expect("同じ scheme の track は追加できること");
    assert_eq!(catalog.tracks.len(), 2, "track が追加されること");
}

/// Widevine と PlayReady の entry は pssh を必須とすること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): "This field SHOULD be present for DRM systems
/// that require PSSH data (e.g., Widevine, PlayReady)." 仕様が名指しする 2 種の entry で
/// pssh の欠落と空文字列を拒否し、有効な Base64 の pssh があれば受理する。
#[test]
fn widevine_and_playready_require_pssh() {
    for (system_id, label) in [(WIDEVINE, "Widevine"), (PLAYREADY, "PlayReady")] {
        // pssh が無い entry を encode で拒否する
        let mut entry = content_protection("cp-0", system_id);
        entry.drm_system.pssh = None;
        let mut catalog = MsfCatalog::new();
        catalog.content_protections = vec![entry];
        assert_encode_invalid_contains(
            MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
            "MUST have pssh",
            &format!("{label} の pssh 欠落 (encode)"),
        );

        // pssh が空文字列の entry を encode で拒否する
        let mut entry = content_protection("cp-0", system_id);
        entry.drm_system.pssh = Some(String::new());
        let mut catalog = MsfCatalog::new();
        catalog.content_protections = vec![entry];
        assert_encode_invalid_contains(
            MsfCatalogDocument::Full(catalog).encode(MsfCompression::None),
            "MUST NOT have an empty pssh",
            &format!("{label} の空 pssh (encode)"),
        );

        // pssh が無い entry を decode で拒否する
        let json = format!(
            r#"{{"version":"draft-02","contentProtections":[
                {{"refID":"cp-0","defaultKID":["{KID_1}"],
                  "scheme":"cbcs","drmSystem":{{"systemID":"{system_id}"}}}}],
                "tracks":[]}}"#
        );
        assert_decode_invalid_contains(
            &json,
            "MUST have pssh",
            &format!("{label} の pssh 欠落 (decode)"),
        );

        // pssh が空文字列の entry を decode で拒否する
        let json = format!(
            r#"{{"version":"draft-02","contentProtections":[
                {{"refID":"cp-0","defaultKID":["{KID_1}"],
                  "scheme":"cbcs","drmSystem":{{"systemID":"{system_id}","pssh":""}}}}],
                "tracks":[]}}"#
        );
        assert_decode_invalid_contains(
            &json,
            "MUST NOT have an empty pssh",
            &format!("{label} の空 pssh (decode)"),
        );

        // systemID の大文字小文字は区別しない
        let upper = system_id.to_ascii_uppercase();
        let json = format!(
            r#"{{"version":"draft-02","contentProtections":[
                {{"refID":"cp-0","defaultKID":["{KID_1}"],
                  "scheme":"cbcs","drmSystem":{{"systemID":"{upper}"}}}}],
                "tracks":[]}}"#
        );
        assert_decode_invalid_contains(
            &json,
            "MUST have pssh",
            &format!("{label} の大文字 systemID の pssh 欠落 (decode)"),
        );

        // 有効な Base64 の pssh があれば encode / decode できる
        let mut entry = content_protection("cp-0", system_id);
        entry.drm_system.pssh = Some("AAEC".to_string());
        let mut catalog = MsfCatalog::new();
        catalog.content_protections = vec![entry];
        let doc = MsfCatalogDocument::Full(catalog);
        let encoded = doc
            .encode(MsfCompression::None)
            .expect("pssh を持つ entry は encode できること");
        assert_eq!(
            MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                .expect("pssh を持つ entry は decode できること"),
            doc,
            "{label} の entry が往復すること"
        );
    }
}

/// Widevine / PlayReady 以外の DRM システムは pssh を省略できること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH) は Widevine と PlayReady を "e.g." で例示する
/// だけであり、仕様が名指ししないシステムの pssh 欠落は受理する。
#[test]
fn other_drm_systems_may_omit_pssh() {
    // FairPlay は certURL があれば pssh なしで受理する
    let mut fairplay = content_protection("cp-0", CMSF_FAIRPLAY_SYSTEM_ID);
    fairplay.drm_system.pssh = None;
    fairplay.drm_system.cert_url = Some(CmsfDrmUrl {
        url: "https://example.com/fairplay/cert".to_string(),
        kind: None,
    });
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![fairplay];
    let doc = MsfCatalogDocument::Full(catalog);
    let encoded = doc
        .encode(MsfCompression::None)
        .expect("FairPlay は pssh なしで encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("FairPlay は pssh なしで decode できること"),
        doc,
        "FairPlay の entry が pssh なしで往復すること"
    );

    // 仕様が名指ししない DRM システムも pssh なしで受理する
    let mut other = content_protection("cp-0", "12345678-1234-4234-8234-123456789abc");
    other.drm_system.pssh = None;
    let mut catalog = MsfCatalog::new();
    catalog.content_protections = vec![other];
    MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("名前指しされていない DRM システムは pssh なしで encode できること");
}
