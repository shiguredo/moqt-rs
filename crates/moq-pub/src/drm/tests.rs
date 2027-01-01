use shiguredo_moqt::msf::MsfCatalogDocument;
use shiguredo_moqt::msf::{CmsfDrmUrl, CmsfScheme, MSF_VERSION, MsfCompression};
use shiguredo_mp4::Decode;

use super::*;

/// テスト用の KID を生成する
///
/// 実在の KID をリテラルで書かないため、テストコード内で毎回生成する。
fn test_kid() -> [u8; 16] {
    let mut kid = [0u8; 16];
    for (index, byte) in kid.iter_mut().enumerate() {
        *byte = 0x40 + u8::try_from(index).expect("index が 16 未満であること");
    }
    kid
}

/// テスト用の保護された track の tenc の既定値を作る
fn tenc(default_kid: [u8; 16], scheme_type: [u8; 4]) -> LocmafTencDefaults {
    LocmafTencDefaults {
        default_is_protected: true,
        default_per_sample_iv_size: 8,
        default_constant_iv: Vec::new(),
        default_kid,
        scheme_type,
        default_crypt_byte_block: 0,
        default_skip_byte_block: 0,
    }
}

/// テスト用の PSSH box を作る
fn pssh(system_id: [u8; 16], version: u8, kids: Vec<[u8; 16]>, data: &[u8]) -> PsshBox {
    PsshBox {
        version,
        system_id,
        kids,
        data: data.to_vec(),
    }
}

/// 入力の PSSH box を Base64 にした値
fn expected_base64(pssh_box: &PsshBox) -> String {
    Base64::encode_string(
        &pssh_box
            .encode_to_vec()
            .expect("pssh box をエンコードできること"),
    )
}

/// テストで使うライセンスサーバーの URL
///
/// 実在の URL をテストに書かないため、`example.com` だけを使う。
const TEST_LA_URL: &str = "https://example.com/license";

/// テストで使う FairPlay の証明書サーバーの URL
///
/// 実在の証明書 URL をテストに書かないため、`example.com` だけを使う。
const TEST_CERT_URL: &str = "https://example.com/fairplay/cert";

/// ClearKey の pssh を持つ入力では、その PSSH box を再エンコードした Base64 を使うこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH) / §5.4 (ClearKey content protection):
/// 入力の box は version も KID リストも書き換えず、そのままカタログの `pssh` に載せる。
#[test]
fn clearkey_uses_the_input_pssh_box() {
    let kid = test_kid();
    let input = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey-data");
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        DrmOptions::default(),
        "cp-",
    )
    .expect("Content Protection を組み立てられること");
    let entries = outcome.content_protections.clone();
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(entries.len(), 1, "pssh ごとに 1 entry を作ること");
    let entry = &entries[0];
    assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
    assert_eq!(
        entry.drm_system.system_id,
        uuid_string(&CLEARKEY_SYSTEM_ID),
        "systemID が ClearKey の UUID 表記であること"
    );
    assert_eq!(
        entry.default_kids,
        vec![uuid_string(&kid)],
        "defaultKID が tenc の KID の UUID 表記であること"
    );
    assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
    assert_eq!(
        entry.drm_system.pssh.as_deref(),
        Some(expected_base64(&input).as_str()),
        "入力の PSSH box を Base64 にした値を使うこと"
    );
    assert!(
        entry.drm_system.la_url.is_none(),
        "laURL の指定が無ければ載せないこと"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string()]),
        "track が全 entry の refID を参照すること"
    );
}

/// ClearKey の pssh が無く `--drm-system clearkey` のとき、version 1 の PSSH box を合成すること
///
/// draft-ietf-moq-cmsf-02 §5.4: ClearKey の pssh は version 1、Common System ID、KID リストを
/// 持ち、`tenc.default_kid` から合成できる。`data` は空にする。
#[test]
fn clearkey_synthesizes_a_version_1_pssh_box_from_tenc() {
    let kid = test_kid();
    let options = DrmOptions {
        system: Some(DrmSystem::ClearKey),
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
        .expect("pssh なしの ClearKey を組み立てられること");
    let entries = outcome.content_protections.clone();
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(entries.len(), 1, "合成した entry が 1 つであること");
    let entry = &entries[0];
    assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
    assert_eq!(
        entry.drm_system.system_id,
        uuid_string(&CLEARKEY_SYSTEM_ID),
        "systemID が ClearKey の UUID 表記であること"
    );
    assert_eq!(
        entry.default_kids,
        vec![uuid_string(&kid)],
        "defaultKID が tenc の KID であること"
    );
    assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
    assert_eq!(
        entry.drm_system.la_url,
        Some(CmsfDrmUrl {
            url: TEST_LA_URL.to_string(),
            kind: None,
        }),
        "指定した laURL を載せること"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string()]),
        "track が合成した entry の refID を参照すること"
    );

    // 合成した Base64 を PsshBox に戻し、§5.4 の形になっていることを確かめる
    let pssh_base64 = entry
        .drm_system
        .pssh
        .as_deref()
        .expect("合成した pssh を持つこと");
    let bytes = Base64::decode_vec(pssh_base64).expect("pssh が Base64 であること");
    let (decoded, _) = PsshBox::decode(&bytes).expect("pssh を PSSH box に戻せること");
    assert_eq!(decoded.version, 1, "version 1 であること");
    assert_eq!(
        decoded.system_id, COMMON_SYSTEM_ID,
        "pssh の systemID が W3C Common SystemID であること"
    );
    assert_eq!(
        decoded.kids,
        vec![kid],
        "KID リストが tenc の KID であること"
    );
    assert!(
        decoded.data.is_empty(),
        "system ID と KID リストだけを持つこと"
    );
}

/// Widevine の pssh を持つ入力では、入力の PSSH box と指定した laURL を使うこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.5 (PSSH): Widevine の
/// `pssh` はライセンス取得に必要な初期化データを持つため、tenc から合成できない。
#[test]
fn widevine_uses_the_input_pssh_box_and_the_license_url() {
    let kid = test_kid();
    let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
    let options = DrmOptions {
        system: Some(DrmSystem::Widevine),
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        options,
        "cp-",
    )
    .expect("Content Protection を組み立てられること");
    let entries = outcome.content_protections.clone();
    let ref_ids = outcome.content_protection_ref_ids;

    let entry = &entries[0];
    assert_eq!(
        entry.drm_system.system_id,
        uuid_string(&WIDEVINE_SYSTEM_ID),
        "systemID が Widevine の UUID 表記であること"
    );
    assert_eq!(
        entry.drm_system.pssh.as_deref(),
        Some(expected_base64(&input).as_str()),
        "入力の PSSH box を Base64 にした値を使うこと"
    );
    assert_eq!(
        entry.drm_system.la_url,
        Some(CmsfDrmUrl {
            url: TEST_LA_URL.to_string(),
            kind: None,
        }),
        "laURL が url だけを持つこと"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string()]),
        "track が全 entry の refID を参照すること"
    );
}

/// `--drm-la-url` を指定しない場合、laURL を載せないこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は Optional である。
#[test]
fn la_url_is_absent_when_not_specified() {
    let kid = test_kid();
    let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        DrmOptions::default(),
        "cp-",
    )
    .expect("laURL なしの entry を組み立てられること");
    let entries = outcome.content_protections;
    assert!(
        entries[0].drm_system.la_url.is_none(),
        "laURL の指定が無ければ載せないこと"
    );
}

/// 複数の pssh のうち同じシステムは 1 つにまとめ、cbcs も scheme に写すこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): root の配列の各要素は単一の
/// DRM システムを表す。§5.2.1.3 (Scheme): scheme は `tenc` の `schm.scheme_type` を写す。
#[test]
fn duplicates_are_collapsed_and_the_scheme_is_copied() {
    let kid = test_kid();
    let first = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"first");
    let second = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"second");
    let playready = pssh(
        [
            0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88,
            0x5f, 0x95,
        ],
        0,
        Vec::new(),
        b"playready",
    );
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cbcs")),
        &[first.clone(), second, playready],
        DrmOptions::default(),
        "cp-",
    )
    .expect("Content Protection を組み立てられること");
    let entries = outcome.content_protections.clone();
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(entries.len(), 2, "同じ system ID は 1 つにまとめること");
    assert_eq!(entries[0].ref_id, "cp-0", "先頭の refID であること");
    assert_eq!(entries[1].ref_id, "cp-1", "2 番目の refID であること");
    assert_eq!(
        entries[0].drm_system.pssh.as_deref(),
        Some(expected_base64(&first).as_str()),
        "同じ system ID では先頭の pssh を使うこと"
    );
    assert_eq!(
        entries[0].scheme,
        CmsfScheme::Cbcs,
        "schm の scheme_type が scheme に載ること"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
        "track が複数の entry を参照すること"
    );
}

/// 映像と音声で refID が衝突しないよう、渡した prefix で払い出すこと
#[test]
fn ref_ids_use_the_given_prefix() {
    let kid = test_kid();
    let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine-data");
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: None,
            cert_url: None,
        },
        "cp-audio-",
    )
    .expect("音声用の prefix で entry を組み立てられること");
    let entries = outcome.content_protections;
    assert_eq!(entries[0].ref_id, "cp-audio-0", "渡した prefix を使うこと");
}

/// 同じ DRM システムの映像と音声を連結しても、両方の entry と laURL を残すこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL の割り当て先は DRM システムで
/// 決まり、entry の数ではない。映像と音声が同じ Widevine なら、entry が 2 つ並んでも
/// 両方に同じ URL を載せられる。
#[test]
fn the_same_system_can_be_concatenated_with_a_license_url() {
    let kid = test_kid();
    let video_pssh = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"video-widevine");
    let audio_pssh = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"audio-widevine");
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let video = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&video_pssh),
        options,
        "cp-",
    )
    .expect("映像の Content Protection を組み立てられること")
    .content_protections;
    let audio = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&audio_pssh),
        options,
        "cp-audio-",
    )
    .expect("音声の Content Protection を組み立てられること")
    .content_protections;

    let merged = concatenate_content_protections(&video, &audio, options)
        .expect("同じシステムの映像と音声を連結できること");
    assert_eq!(merged.len(), 2, "映像と音声の entry を連結すること");
    assert_eq!(
        merged[0].ref_id, "cp-0",
        "映像の refID が規則どおりであること"
    );
    assert_eq!(
        merged[1].ref_id, "cp-audio-0",
        "音声の refID が映像と衝突しないこと"
    );
    for entry in &merged {
        assert_eq!(
            entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "同じシステムの両方の entry に laURL を載せること"
        );
    }
}

/// 映像と音声で DRM システムが異なるとき、`--drm-system` 未指定の `--drm-la-url` を
/// 連結時点で英語のエラーにすること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は 1 つの DRM システムに
/// 対するライセンスサーバーである。track 単位の組み立てではもう一方の track の
/// システムを見られないため、連結後にシステムが 2 つ並ぶ場合をここで拒否する。
#[test]
fn concatenation_rejects_different_systems_with_a_license_url() {
    let kid = test_kid();
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let video = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey")],
        options,
        "cp-",
    )
    .expect("映像の Content Protection を組み立てられること")
    .content_protections;
    let audio = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine")],
        options,
        "cp-audio-",
    )
    .expect("音声の Content Protection を組み立てられること")
    .content_protections;

    let error = concatenate_content_protections(&video, &audio, options)
        .expect_err("システムの異なる映像と音声への laURL はエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("different DRM systems") && message.contains("--drm-system"),
        "エラーがシステムの選択を求めること: {message}"
    );

    // laURL を指定しなければ、システムが 2 つ並ぶカタログを作れる
    let merged = concatenate_content_protections(
        &video,
        &audio,
        DrmOptions {
            system: None,
            la_url: None,
            cert_url: None,
        },
    )
    .expect("laURL が無ければ異なるシステムを連結できること");
    assert_eq!(merged.len(), 2, "異なるシステムの entry を連結すること");
}

/// 音声の entry の laURL が `url` だけを持ち、`type` を持たないこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): `type` は Optional であり、この
/// publisher は `--drm-la-url` から URL だけを受け取る。
#[test]
fn the_audio_entry_license_url_has_no_type() {
    let kid = test_kid();
    let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: Some(DrmSystem::Widevine),
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        options,
        "cp-audio-",
    )
    .expect("音声の entry を組み立てられること");
    let entries = outcome.content_protections;
    assert_eq!(
        entries[0].ref_id, "cp-audio-0",
        "音声の refID が規則どおりであること"
    );

    let catalog = shiguredo_moqt::msf::MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks: Vec::new(),
        publish_tracks: Vec::new(),
        init_data_list: Vec::new(),
        content_protections: entries,
        removed_tracks: Default::default(),
    };
    let json = MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("音声の entry を持つカタログを JSON にできること");
    let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
    assert!(
        text.contains(r#""laURL":{"url":"https://example.com/license"}"#),
        "音声の laURL の JSON が url だけを持つこと: {text}"
    );
    assert!(
        !text.contains(r#""laURL":{"url":"https://example.com/license","type""#),
        "音声の laURL に type が入らないこと: {text}"
    );
}

/// pssh が無く ClearKey として扱えない入力を英語のエラーにすること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): Widevine は `pssh` を必要とする。
/// `--drm-system` が無い入力を ClearKey と誤って通知しない。
#[test]
fn a_protected_track_without_pssh_needs_an_explicit_clearkey_system() {
    let kid = test_kid();
    let tenc = tenc(kid, *b"cenc");

    let error = build_content_protections(Some(&tenc), &[], DrmOptions::default(), "cp-")
        .expect_err("pssh なしで DRM システム未指定はエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("no pssh box"),
        "エラーが pssh の欠如を示すこと: {message}"
    );
    assert!(
        message.contains("--drm-system clearkey"),
        "エラーが ClearKey の指定方法を示すこと: {message}"
    );

    let error = build_content_protections(
        Some(&tenc),
        &[],
        DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: None,
            cert_url: None,
        },
        "cp-",
    )
    .expect_err("pssh なしの Widevine はエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("Widevine") && message.contains("pssh"),
        "エラーが Widevine に pssh が必要であることを示すこと: {message}"
    );
}

/// 選択した DRM システムの pssh が無い入力を英語のエラーにすること
///
/// `--drm-system` は入力の pssh が示すシステムと一致しなければならない。ClearKey の
/// pssh しか無い入力を Widevine として通知すると、購読者はライセンスを取得できない。
#[test]
fn the_selected_drm_system_must_be_signaled_by_the_input() {
    let kid = test_kid();
    let clearkey = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
    let error = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&clearkey),
        DrmOptions {
            system: Some(DrmSystem::Widevine),
            la_url: None,
            cert_url: None,
        },
        "cp-",
    )
    .expect_err("ClearKey の pssh だけがある入力で Widevine はエラーになること");
    assert!(
        format!("{error}").contains("widevine"),
        "エラーが選択したシステムを示すこと: {error}"
    );

    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let error = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&widevine),
        DrmOptions {
            system: Some(DrmSystem::ClearKey),
            la_url: None,
            cert_url: None,
        },
        "cp-",
    )
    .expect_err("Widevine の pssh だけがある入力で ClearKey はエラーになること");
    assert!(
        format!("{error}").contains("clearkey"),
        "エラーが選択したシステムを示すこと: {error}"
    );
}

/// FairPlay の pssh に `--drm-cert-url` が無い入力を英語のエラーにすること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): FairPlay は certURL が REQUIRED
/// だが、入力の pssh からは得られない。エラーで --drm-cert-url の指定を案内する。
#[test]
fn fairplay_without_a_certificate_url_is_rejected() {
    let kid = test_kid();
    let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
    let error = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&fairplay),
        DrmOptions::default(),
        "cp-",
    )
    .expect_err("FairPlay の pssh は --drm-cert-url 無しではエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("FairPlay") && message.contains("--drm-cert-url"),
        "エラーが FairPlay と --drm-cert-url の指定を示すこと: {message}"
    );
}

/// FairPlay の pssh と `--drm-cert-url` の入力では、入力の PSSH box と certURL を持つこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL) / §5.2.1.4.5 (PSSH): FairPlay の
/// entry は certURL を REQUIRED とし、pssh は Optional である。入力の box は version も
/// KID リストも書き換えずに再エンコードする。
#[test]
fn fairplay_uses_the_input_pssh_box_and_the_certificate_url() {
    let kid = test_kid();
    let input = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
    let options = DrmOptions {
        system: None,
        la_url: None,
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        options,
        "cp-",
    )
    .expect("FairPlay の Content Protection を組み立てられること");
    let entries = outcome.content_protections;
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(entries.len(), 1, "FairPlay の entry を 1 つだけ作ること");
    let entry = &entries[0];
    assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
    assert_eq!(
        entry.drm_system.system_id,
        uuid_string(&FAIRPLAY_SYSTEM_ID),
        "systemID が FairPlay の UUID 表記であること"
    );
    assert_eq!(
        entry.default_kids,
        vec![uuid_string(&kid)],
        "defaultKID が tenc の KID の UUID 表記であること"
    );
    assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
    assert_eq!(
        entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: TEST_CERT_URL.to_string(),
            kind: None,
        }),
        "certURL が url だけを持つこと"
    );
    assert_eq!(
        entry.drm_system.pssh.as_deref(),
        Some(expected_base64(&input).as_str()),
        "入力の PSSH box を Base64 にした値を使うこと"
    );
    assert!(
        entry.drm_system.la_url.is_none(),
        "laURL の指定が無ければ載せないこと"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string()]),
        "track が FairPlay の entry を参照すること"
    );

    // FairPlay 以外の entry に certURL を載せないことも確かめる
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[input, widevine],
        options,
        "cp-",
    )
    .expect("FairPlay と Widevine の Content Protection を組み立てられること");
    let entries = outcome.content_protections;
    assert_eq!(entries.len(), 2, "2 つのシステムの entry を作ること");
    for entry in &entries {
        if entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID) {
            assert!(
                entry.drm_system.cert_url.is_some(),
                "FairPlay の entry に certURL を載せること"
            );
        } else {
            assert!(
                entry.drm_system.cert_url.is_none(),
                "FairPlay 以外の entry に certURL を載せないこと"
            );
        }
    }
}

/// FairPlay の pssh が無く `--drm-cert-url` だけの入力では、pssh を持たない entry を作ること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): FairPlay の pssh は Optional であるため、
/// certURL だけで宣言できる。pssh が無い保護 track の従来のエラーにもならない。
#[test]
fn fairplay_without_pssh_is_declared_by_the_certificate_url() {
    let kid = test_kid();
    let options = DrmOptions {
        system: None,
        la_url: None,
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
        .expect("certURL だけで FairPlay の entry を組み立てられること");
    let entries = outcome.content_protections;
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(entries.len(), 1, "FairPlay の entry を 1 つだけ作ること");
    let entry = &entries[0];
    assert_eq!(
        entry.drm_system.system_id,
        uuid_string(&FAIRPLAY_SYSTEM_ID),
        "systemID が FairPlay であること"
    );
    assert_eq!(
        entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: TEST_CERT_URL.to_string(),
            kind: None,
        }),
        "certURL を載せること"
    );
    assert!(
        entry.drm_system.pssh.is_none(),
        "pssh を持たない entry であること"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string()]),
        "track が FairPlay の entry を参照すること"
    );
}

/// FairPlay 以外の `pssh` だけの入力に `--drm-cert-url` を指定すると FairPlay の entry を
/// 別に足すこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL) / §5.2.1.4.5 (PSSH): FairPlay は
/// pssh を必須としないため、Widevine などの `pssh` しか無い入力でも certURL だけで宣言
/// できる。他のシステムの entry には certURL を載せない。
#[test]
fn fairplay_is_added_alongside_the_pssh_systems() {
    let kid = test_kid();
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: Some(DrmSystem::Widevine),
        la_url: None,
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&widevine),
        options,
        "cp-",
    )
    .expect("Widevine と FairPlay の entry を組み立てられること");
    let entries = outcome.content_protections;
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(
        entries.len(),
        2,
        "Widevine と FairPlay の 2 entry を作ること"
    );
    assert_eq!(
        entries[0].drm_system.system_id,
        uuid_string(&WIDEVINE_SYSTEM_ID),
        "1 番目が Widevine であること"
    );
    assert_eq!(
        entries[0].drm_system.pssh.as_deref(),
        Some(expected_base64(&widevine).as_str()),
        "Widevine の pssh を残すこと"
    );
    assert!(
        entries[0].drm_system.cert_url.is_none(),
        "Widevine に certURL を載せないこと"
    );
    assert_eq!(
        entries[1].drm_system.system_id,
        uuid_string(&FAIRPLAY_SYSTEM_ID),
        "2 番目が FairPlay であること"
    );
    assert!(
        entries[1].drm_system.pssh.is_none(),
        "FairPlay の pssh は入力に無いため持たないこと"
    );
    assert_eq!(
        entries[1].drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: TEST_CERT_URL.to_string(),
            kind: None,
        }),
        "FairPlay に certURL を載せること"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
        "track が両方の entry を参照すること"
    );
}

/// `pssh` が無く `--drm-system clearkey` と `--drm-cert-url` のとき、ClearKey と FairPlay の
/// entry を並べること
///
/// draft-ietf-moq-cmsf-02 §5.4 (ClearKey) / §5.2.1.4.3 (Certificate URL): ClearKey は
/// `tenc.default_kid` から pssh を合成し、FairPlay は certURL だけで宣言する。
#[test]
fn clearkey_and_fairplay_are_built_without_pssh() {
    let kid = test_kid();
    let options = DrmOptions {
        system: Some(DrmSystem::ClearKey),
        la_url: Some(TEST_LA_URL),
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
        .expect("ClearKey と FairPlay の entry を組み立てられること");
    let entries = outcome.content_protections;
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(
        entries.len(),
        2,
        "ClearKey と FairPlay の 2 entry を作ること"
    );
    assert_eq!(
        entries[0].drm_system.system_id,
        uuid_string(&CLEARKEY_SYSTEM_ID),
        "1 番目が ClearKey であること"
    );
    assert_eq!(
        entries[0].drm_system.la_url,
        Some(CmsfDrmUrl {
            url: TEST_LA_URL.to_string(),
            kind: None,
        }),
        "ClearKey に laURL を載せること"
    );
    assert_eq!(
        entries[1].drm_system.system_id,
        uuid_string(&FAIRPLAY_SYSTEM_ID),
        "2 番目が FairPlay であること"
    );
    assert_eq!(
        entries[1].drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: TEST_CERT_URL.to_string(),
            kind: None,
        }),
        "FairPlay に certURL を載せること"
    );
    assert!(
        entries[1].drm_system.la_url.is_none(),
        "FairPlay に laURL を載せないこと"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
        "track が両方の entry を参照すること"
    );
}

/// FairPlay と Widevine の pssh に `--drm-cert-url` と `--drm-la-url` を指定すると、
/// Widevine に laURL、FairPlay に certURL を載せること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.3 (Certificate URL):
/// laURL の適用先は Widevine だけであり、FairPlay には laURL を載せない。
#[test]
fn fairplay_and_widevine_receive_their_own_urls() {
    let kid = test_kid();
    let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[fairplay, widevine],
        options,
        "cp-",
    )
    .expect("FairPlay と Widevine の entry を組み立てられること");
    let entries = outcome.content_protections;

    assert_eq!(entries.len(), 2, "2 つのシステムの entry を作ること");
    let fairplay_entry = entries
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID))
        .expect("FairPlay の entry を持つこと");
    assert_eq!(
        fairplay_entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: TEST_CERT_URL.to_string(),
            kind: None,
        }),
        "FairPlay に certURL を載せること"
    );
    assert!(
        fairplay_entry.drm_system.la_url.is_none(),
        "FairPlay に laURL を載せないこと"
    );
    let widevine_entry = entries
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
        .expect("Widevine の entry を持つこと");
    assert_eq!(
        widevine_entry.drm_system.la_url,
        Some(CmsfDrmUrl {
            url: TEST_LA_URL.to_string(),
            kind: None,
        }),
        "Widevine に laURL を載せること"
    );
    assert!(
        widevine_entry.drm_system.cert_url.is_none(),
        "Widevine に certURL を載せないこと"
    );
}

/// FairPlay の pssh だけの入力に `--drm-cert-url` と `--drm-la-url` を指定すると、
/// laURL の適用先が無いため英語のエラーになること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): FairPlay の entry に laURL を
/// 載せて回避しない。
#[test]
fn a_certificate_url_does_not_give_the_license_url_a_target() {
    let kid = test_kid();
    let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&fairplay),
        options,
        "cp-",
    )
    .expect("track 1 本では laURL の適用先を決めずに entry を組み立てること");
    let error = concatenate_content_protections(&outcome.content_protections, &[], options)
        .expect_err("FairPlay だけへの --drm-la-url はエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("--drm-la-url")
            && message.contains("ClearKey")
            && message.contains("Widevine"),
        "エラーが laURL の適用先を示すこと: {message}"
    );
}

/// FairPlay だけの映像 track と Widevine の音声 track でも laURL を割り当てられること
///
/// track 1 本では適用先が決まらないため、`build_content_protections` は laURL を載せずに
/// entry を返し、連結後の `concatenate_content_protections` が音声側の Widevine を見て
/// 割り当てる。
#[test]
fn a_license_url_is_assigned_after_concatenation() {
    let kid = test_kid();
    let fairplay = pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay");
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: Some(TEST_CERT_URL),
    };
    let video = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&fairplay),
        options,
        "cp-",
    )
    .expect("映像 track の entry を組み立てられること");
    assert!(
        video.content_protections[0].drm_system.la_url.is_none(),
        "track 1 本では laURL を載せないこと"
    );
    let audio = build_content_protections(
        Some(&tenc(kid, *b"cbcs")),
        std::slice::from_ref(&widevine),
        DrmOptions {
            system: None,
            la_url: None,
            cert_url: None,
        },
        "cp-audio-",
    )
    .expect("音声 track の entry を組み立てられること");

    let merged = concatenate_content_protections(
        &video.content_protections,
        &audio.content_protections,
        options,
    )
    .expect("連結後の entry に laURL を割り当てられること");
    assert_eq!(
        merged.len(),
        2,
        "FairPlay と Widevine の 2 entry になること"
    );
    let fairplay_entry = merged
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID))
        .expect("FairPlay の entry があること");
    assert!(
        fairplay_entry.drm_system.la_url.is_none(),
        "FairPlay の entry に laURL を載せないこと"
    );
    let widevine_entry = merged
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
        .expect("Widevine の entry があること");
    assert_eq!(
        widevine_entry
            .drm_system
            .la_url
            .as_ref()
            .map(|url| url.url.as_str()),
        Some(TEST_LA_URL),
        "音声側の Widevine に laURL を載せること"
    );
}

/// laURL は適用先が 1 システムに決まれば、未対応システムが混在していても載せられること
///
/// ClearKey / Widevine 以外のシステムは laURL の適用先にしないため、適用先の数には
/// 数えない。
#[test]
fn unrelated_systems_do_not_block_the_license_url() {
    /// PlayReady の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
    const PLAYREADY_SYSTEM_ID: [u8; 16] = [
        0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f,
        0x95,
    ];

    let kid = test_kid();
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let playready = pssh(PLAYREADY_SYSTEM_ID, 0, Vec::new(), b"playready");
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[widevine, playready],
        options,
        "cp-",
    )
    .expect("2 つの pssh から entry を組み立てられること");
    let merged = concatenate_content_protections(&outcome.content_protections, &[], options)
        .expect("適用先が Widevine 1 つに決まること");
    let widevine_entry = merged
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
        .expect("Widevine の entry があること");
    assert!(
        widevine_entry.drm_system.la_url.is_some(),
        "Widevine に laURL を載せること"
    );
    let playready_entry = merged
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&PLAYREADY_SYSTEM_ID))
        .expect("PlayReady の entry があること");
    assert!(
        playready_entry.drm_system.la_url.is_none(),
        "適用先でない entry に laURL を載せないこと"
    );
}

/// Widevine の `pssh` だけに `--drm-cert-url` を指定すると FairPlay の entry が加わること
///
/// `--drm-system` を指定しない場合でも、入力の `pssh` から Widevine の entry を作り、
/// `certURL` から FairPlay の entry を別に作る (draft-ietf-moq-cmsf-02 §5.2.1.4.3)。
#[test]
fn widevine_without_a_selected_system_gets_a_fairplay_entry() {
    let kid = test_kid();
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: None,
        la_url: None,
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&widevine),
        options,
        "cp-",
    )
    .expect("Widevine と FairPlay の entry を組み立てられること");
    let entries = concatenate_content_protections(&outcome.content_protections, &[], options)
        .expect("カタログの entry を連結できること");
    assert_eq!(
        entries.len(),
        2,
        "Widevine と FairPlay の 2 entry になること"
    );
    assert_eq!(
        entries[0].drm_system.system_id,
        uuid_string(&WIDEVINE_SYSTEM_ID),
        "入力の pssh の entry が先になること"
    );
    assert!(
        entries[0].drm_system.cert_url.is_none(),
        "FairPlay 以外の entry に certURL を載せないこと"
    );
    assert_eq!(
        entries[1].drm_system.system_id,
        uuid_string(&FAIRPLAY_SYSTEM_ID),
        "FairPlay の entry が加わること"
    );
    assert!(
        entries[1].drm_system.pssh.is_none(),
        "FairPlay の pssh は無いこと"
    );
    assert_eq!(
        outcome.content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
        "track が 2 つの entry を参照すること"
    );
}

/// `--drm-la-url` は 1 つのシステムにだけ載せること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は 1 つのライセンスサーバーを
/// 指す。複数システムの入力では `--drm-system` で選ばずに URL を割り当てない。
#[test]
fn la_url_requires_a_single_selected_system() {
    let kid = test_kid();
    let clearkey = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let error = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[clearkey, widevine],
        options,
        "cp-",
    )
    .expect_err("複数システムで --drm-system が無い --drm-la-url はエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("multiple DRM systems") && message.contains("--drm-system"),
        "エラーがシステムの選択を求めること: {message}"
    );
}

/// ClearKey と Widevine の両方の pssh に `--drm-system widevine` を指定した場合、
/// 両方の entry が残り、laURL は Widevine の entry にだけ載ること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は `--drm-system` で選んだ
/// 1 つのシステムにだけ載せる。
#[test]
fn la_url_is_attached_only_to_the_selected_system() {
    let kid = test_kid();
    let clearkey = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
    let widevine = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: Some(DrmSystem::Widevine),
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[clearkey, widevine],
        options,
        "cp-",
    )
    .expect("Content Protection を組み立てられること");
    let entries = outcome.content_protections.clone();
    let ref_ids = outcome.content_protection_ref_ids;

    assert_eq!(entries.len(), 2, "両方の entry が残ること");
    assert_eq!(
        entries[0].drm_system.system_id,
        uuid_string(&CLEARKEY_SYSTEM_ID),
        "1 番目が ClearKey であること"
    );
    assert!(
        entries[0].drm_system.la_url.is_none(),
        "選択していない ClearKey には laURL を載せないこと"
    );
    assert_eq!(
        entries[1].drm_system.system_id,
        uuid_string(&WIDEVINE_SYSTEM_ID),
        "2 番目が Widevine であること"
    );
    assert_eq!(
        entries[1].drm_system.la_url,
        Some(CmsfDrmUrl {
            url: TEST_LA_URL.to_string(),
            kind: None,
        }),
        "選択した Widevine にだけ laURL を載せること"
    );
    assert_eq!(
        ref_ids,
        Some(vec!["cp-0".to_string(), "cp-1".to_string()]),
        "track が両方の entry を参照すること"
    );
}

/// ClearKey / Widevine 以外のシステムしかない入力への `--drm-la-url` を英語のエラーにすること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): この publisher が laURL を扱えるのは
/// ClearKey と Widevine だけである。
#[test]
fn la_url_is_rejected_for_other_drm_systems() {
    let kid = test_kid();
    let playready = pssh(
        [
            0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88,
            0x5f, 0x95,
        ],
        0,
        Vec::new(),
        b"playready",
    );
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&playready),
        options,
        "cp-",
    )
    .expect("track 1 本では laURL の適用先を決めずに entry を組み立てること");
    let error = concatenate_content_protections(&outcome.content_protections, &[], options)
        .expect_err("ClearKey / Widevine 以外への --drm-la-url はエラーになること");
    let message = format!("{error}");
    assert!(
        message.contains("ClearKey") && message.contains("Widevine"),
        "エラーが対応するシステムを示すこと: {message}"
    );
}

/// 保護されていない track では DRM オプションを無視し、entry も refID も作らないこと
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されていない
/// track に `contentProtectionRefIDs` を載せてはならない。入力が pssh を持つ平文の track でも
/// 同じく無視する。警告そのものは、映像と音声の両方を見たうえで 1 回だけ出すために
/// 呼び出し側が担う (`ContentProtectionOutcome::ignored_options`)。
#[test]
fn an_unprotected_track_ignores_the_drm_options() {
    let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: Some(DrmSystem::Widevine),
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(None, std::slice::from_ref(&input), options, "cp-")
        .expect("保護されていない track はエラーにならないこと");
    assert!(
        outcome.content_protections.is_empty(),
        "contentProtections を作らないこと"
    );
    assert!(
        outcome.content_protection_ref_ids.is_none(),
        "contentProtectionRefIDs を作らないこと"
    );
    assert!(
        outcome.ignored_options,
        "DRM オプションを無視したことを呼び出し側へ伝えること"
    );
}

/// 保護されていない track では DRM オプションが無ければ無視したことを伝えないこと
#[test]
fn an_unprotected_track_without_drm_options_reports_nothing() {
    let outcome = build_content_protections(None, &[], DrmOptions::default(), "cp-")
        .expect("保護されていない track はエラーにならないこと");
    assert!(outcome.content_protections.is_empty());
    assert!(
        !outcome.ignored_options,
        "DRM オプションが無ければ通知しないこと"
    );
}

/// 組み立てた entry がカタログ JSON の decode / encode を往復すること
///
/// `laURL` の JSON に `url` だけが入り、`type` が入らないことも確かめる。
#[test]
fn the_entry_round_trips_through_the_catalog_json() {
    let kid = test_kid();
    let input = pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"widevine");
    let options = DrmOptions {
        system: Some(DrmSystem::Widevine),
        la_url: Some(TEST_LA_URL),
        cert_url: None,
    };
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        options,
        "cp-",
    )
    .expect("entry を組み立てられること");
    let entries = outcome.content_protections;

    // Content Protection だけを持つ最小のカタログを組み立て、JSON の形を確かめる
    let catalog = shiguredo_moqt::msf::MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks: Vec::new(),
        publish_tracks: Vec::new(),
        init_data_list: Vec::new(),
        content_protections: entries.clone(),
        removed_tracks: Default::default(),
    };
    let json = MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("カタログを JSON にできること");
    let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
    assert!(
        text.contains(r#""laURL":{"url":"https://example.com/license"}"#),
        "laURL の JSON が url だけを持つこと: {text}"
    );
    assert!(
        !text.contains(r#""laURL":{"url":"https://example.com/license","type""#),
        "laURL に type が入らないこと: {text}"
    );

    let decode = MsfCatalogDocument::decode(text.as_bytes(), MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(decoded) = decode else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        decoded.content_protections, entries,
        "contentProtections が往復で保たれること"
    );
}

/// 保護されていない track では `--drm-cert-url` だけでも無視すること
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されていない
/// track に `contentProtectionRefIDs` を載せてはならない。FairPlay の entry も作らない。
#[test]
fn an_unprotected_track_ignores_the_certificate_url() {
    let options = DrmOptions {
        system: None,
        la_url: None,
        cert_url: Some(TEST_CERT_URL),
    };
    let outcome = build_content_protections(None, &[], options, "cp-")
        .expect("保護されていない track はエラーにならないこと");
    assert!(
        outcome.content_protections.is_empty(),
        "contentProtections を作らないこと"
    );
    assert!(
        outcome.content_protection_ref_ids.is_none(),
        "contentProtectionRefIDs を作らないこと"
    );
    assert!(
        outcome.ignored_options,
        "DRM オプションを無視したことを呼び出し側へ伝えること"
    );
}

/// 映像と音声を連結するとき、FairPlay を `--drm-la-url` のシステム数に数えないこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.3 (Certificate URL):
/// FairPlay は `certURL` で宣言し `laURL` の適用先にしない。映像が FairPlay と Widevine、
/// 音声が Widevine でも、適用先の Widevine は 1 つであるため連結できる。
#[test]
fn concatenation_ignores_fairplay_for_the_license_url() {
    let kid = test_kid();
    let options = DrmOptions {
        system: None,
        la_url: Some(TEST_LA_URL),
        cert_url: Some(TEST_CERT_URL),
    };
    let video = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[
            pssh(FAIRPLAY_SYSTEM_ID, 0, Vec::new(), b"fairplay"),
            pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"video-widevine"),
        ],
        options,
        "cp-",
    )
    .expect("映像の Content Protection を組み立てられること")
    .content_protections;
    // 音声の走査には --drm-cert-url を渡さない (FairPlay は映像 track だけを対象にする)
    let audio = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        &[pssh(WIDEVINE_SYSTEM_ID, 0, Vec::new(), b"audio-widevine")],
        DrmOptions {
            cert_url: None,
            ..options
        },
        "cp-audio-",
    )
    .expect("音声の Content Protection を組み立てられること")
    .content_protections;

    let merged = concatenate_content_protections(&video, &audio, options)
        .expect("FairPlay を数えなければ Widevine だけで連結できること");
    assert_eq!(
        merged.len(),
        3,
        "映像 2 entry と音声 1 entry を連結すること"
    );
    let fairplay_entry = merged
        .iter()
        .find(|entry| entry.drm_system.system_id == uuid_string(&FAIRPLAY_SYSTEM_ID))
        .expect("FairPlay の entry を持つこと");
    assert!(
        fairplay_entry.drm_system.cert_url.is_some(),
        "FairPlay の entry に certURL を載せること"
    );
    assert!(
        fairplay_entry.drm_system.la_url.is_none(),
        "FairPlay の entry に laURL を載せないこと"
    );
    for entry in merged
        .iter()
        .filter(|entry| entry.drm_system.system_id == uuid_string(&WIDEVINE_SYSTEM_ID))
    {
        assert_eq!(
            entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: TEST_LA_URL.to_string(),
                kind: None,
            }),
            "Widevine の entry に laURL を載せること"
        );
    }
}

/// FairPlay の entry がカタログ JSON を往復し、certURL を落とすと拒否されること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): FairPlay の entry は certURL を
/// REQUIRED とする。JSON には `url` だけを載せ、`type` は載せない。
#[test]
fn the_fairplay_entry_round_trips_and_requires_the_certificate_url() {
    let kid = test_kid();
    let options = DrmOptions {
        system: None,
        la_url: None,
        cert_url: Some(TEST_CERT_URL),
    };
    let entries = build_content_protections(Some(&tenc(kid, *b"cenc")), &[], options, "cp-")
        .expect("FairPlay の entry を組み立てられること")
        .content_protections;

    let catalog = shiguredo_moqt::msf::MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks: Vec::new(),
        publish_tracks: Vec::new(),
        init_data_list: Vec::new(),
        content_protections: entries.clone(),
        removed_tracks: Default::default(),
    };
    let json = MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("カタログを JSON にできること");
    let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
    assert!(
        text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert"}"#),
        "certURL の JSON が url だけを持つこと: {text}"
    );
    assert!(
        !text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert","type""#),
        "certURL に type が入らないこと: {text}"
    );
    let decode = MsfCatalogDocument::decode(text.as_bytes(), MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(decoded) = decode else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        decoded.content_protections, entries,
        "contentProtections が往復で保たれること"
    );

    // certURL を落としたカタログは decode でも encode でも拒否される
    let without_cert_url = text.replace(
        r#","certURL":{"url":"https://example.com/fairplay/cert"}"#,
        "",
    );
    assert_ne!(
        text, without_cert_url,
        "テストがカタログ JSON から certURL を落とせていること"
    );
    let error = MsfCatalogDocument::decode(without_cert_url.as_bytes(), MsfCompression::None)
        .expect_err("certURL の無い FairPlay の entry は decode できないこと");
    assert!(
        format!("{error}").contains("certURL"),
        "エラーが certURL の欠如を示すこと: {error}"
    );

    let mut invalid_entries = entries;
    invalid_entries[0].drm_system.cert_url = None;
    let catalog = shiguredo_moqt::msf::MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks: Vec::new(),
        publish_tracks: Vec::new(),
        init_data_list: Vec::new(),
        content_protections: invalid_entries,
        removed_tracks: Default::default(),
    };
    let error = MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect_err("certURL の無い FairPlay の entry は encode できないこと");
    assert!(
        format!("{error}").contains("certURL"),
        "エラーが certURL の欠如を示すこと: {error}"
    );
}

/// W3C Common SystemID の PSSH を持つ入力を `--drm-system clearkey` で選択できること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4: 入力の ClearKey PSSH は
/// Common SystemID を持ち、カタログの DRM systemID は DASH-IF Clear Key の値になる。
#[test]
fn clearkey_selection_accepts_a_common_system_id_pssh() {
    let kid = test_kid();
    let input = pssh(COMMON_SYSTEM_ID, 1, vec![kid], b"clearkey");
    let outcome = build_content_protections(
        Some(&tenc(kid, *b"cenc")),
        std::slice::from_ref(&input),
        DrmOptions {
            system: Some(DrmSystem::ClearKey),
            la_url: None,
            cert_url: None,
        },
        "cp-",
    )
    .expect("Common SystemID の PSSH を ClearKey として選択できること");
    let entries = outcome.content_protections;
    assert_eq!(entries.len(), 1, "ClearKey の entry を 1 つ作ること");
    assert_eq!(
        entries[0].drm_system.system_id,
        uuid_string(&CLEARKEY_SYSTEM_ID),
        "カタログの systemID が DASH-IF Clear Key の値になること"
    );
    assert_eq!(
        entries[0].drm_system.pssh.as_deref(),
        Some(expected_base64(&input).as_str()),
        "入力の PSSH box をそのまま Base64 にすること"
    );
}
