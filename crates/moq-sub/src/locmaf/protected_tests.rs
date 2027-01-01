//! locmaf の保護コンテンツの単体テスト

use std::sync::Arc;

use super::test_support::*;
use super::*;
use shiguredo_moqt::locmaf::LocmafCenc;
use shiguredo_mp4::TrackKind;
use shiguredo_mp4::Uint;
use shiguredo_mp4::boxes::EncvBox;

/// テスト用のキーフレームのデータ
const KEYFRAME: &[u8] = b"keyframe";
/// テスト用の delta sample のデータ
const DELTA: &[u8] = b"delta";

/// per-sample IV の初期化ベクトルを作る
fn iv(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|index| seed.wrapping_add(index as u8))
        .collect()
}

/// 保護された CMAF Header から tenc の既定値を取り出せること
///
/// draft-einarsson-moq-locmaf-02 §13.1: 保護スキームは `tenc.default_isProtected` と
/// `schm.scheme_type` で示し、両方を CMAF Header に置く。内側の codec は `frma` から
/// 判定する (draft-ietf-moq-cmsf-02 §5.3)。VP8 の catalog codec は登録名 `vp8` で、
/// `frma` は fourcc の `vp08` であるため、この 2 つの表記を同一視する。
#[test]
fn protected_init_segment_yields_tenc_defaults() {
    let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(16, None, None));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 16),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "vp8")
        .expect("保護された VP8 の CMAF Header を解析できること");
    assert!(track.is_protected(), "保護された track であること");
    assert!(
        matches!(track.sample_entry(), SampleEntry::Encv(_)),
        "stsd の保護された sample entry を取り出すこと"
    );
    assert!(
        track.video_config().is_none(),
        "VP8 は codec 固有の設定を持たないためレコードを取り出さないこと"
    );
    let tenc = track
        .track_defaults()
        .tenc
        .as_ref()
        .expect("保護された track は tenc の既定値を持つこと");
    assert!(tenc.default_is_protected, "default_isProtected を写すこと");
    assert_eq!(
        tenc.default_per_sample_iv_size, 16,
        "per-sample IV サイズを写すこと"
    );
    assert!(
        tenc.default_constant_iv.is_empty(),
        "constant IV の None を空のベクタにすること"
    );
    assert_eq!(tenc.default_kid, TEST_KID, "KID を写すこと");
    assert_eq!(tenc.scheme_type, *b"cenc", "schm の scheme_type を写すこと");
    assert_eq!(
        tenc.default_crypt_byte_block, 0,
        "パターン値の None を 0 にすること"
    );
    assert_eq!(
        tenc.default_skip_byte_block, 0,
        "パターン値の None を 0 にすること"
    );
    assert_eq!(
        track.pssh_boxes().len(),
        1,
        "CMAF Header の pssh を保持すること"
    );
    assert_eq!(
        track.pssh_boxes()[0].system_id,
        WIDEVINE_SYSTEM_ID,
        "pssh の systemID をそのまま保持すること"
    );
}

/// 保護された avc1 の `encv` から avcC のレコード本体を取り出せること
///
/// 保護された track を復号して再生するデコーダは、保護されていない track と同じ avcC を
/// 要求する。`encv` の子ボックスの並びは保護されていない sample entry と同じである
/// (ISO/IEC 14496-12 8.12.1 / draft-ietf-moq-cmsf-02 §5.3)。
#[test]
fn protected_avc1_sample_entry_yields_the_avcc_record() {
    let entry = protected_avc1_sample_entry(*b"cenc", tenc_box(8, None, None));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "avc1.640028")
        .expect("保護された avc1 の CMAF Header を解析できること");
    assert!(track.is_protected(), "保護された track であること");
    let SampleEntry::Avc1(plain) = avc1_sample_entry() else {
        unreachable!("avc1_sample_entry は avc1 を返す");
    };
    let expected = plain
        .avcc_box
        .encode_to_vec()
        .expect("avcC を encode できること");
    assert_eq!(
        track.video_config(),
        Some(&expected[BoxHeader::MIN_SIZE..]),
        "保護されていない avc1 と同じ avcC のレコード本体を取り出すこと"
    );
}

/// 保護された hvc1 の `encv` から hvcC のレコード本体を取り出せること
#[test]
fn protected_hvc1_sample_entry_yields_the_hvcc_record() {
    let entry = protected_hvc1_sample_entry(*b"cenc", tenc_box(8, None, None));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120.90")
        .expect("保護された hvc1 の CMAF Header を解析できること");
    assert!(track.is_protected(), "保護された track であること");
    let SampleEntry::Hvc1(plain) = hvc1_sample_entry() else {
        unreachable!("hvc1_sample_entry は hvc1 を返す");
    };
    let expected = plain
        .hvcc_box
        .encode_to_vec()
        .expect("hvcC を encode できること");
    assert_eq!(
        track.video_config(),
        Some(&expected[BoxHeader::MIN_SIZE..]),
        "保護されていない hvc1 と同じ hvcC のレコード本体を取り出すこと"
    );
}

/// 保護された avc1 の `encv` に avcC が無い場合も録画できること
///
/// `hev1` はパラメータセットを in-band のみで運べるため、保護された sample entry に
/// avcC が無い入力は仕様上許容される。起動を失敗させず、`video_config` を `None` に
/// して復号して再生するときだけ codec 設定を要求する。
#[test]
fn protected_avc1_without_avcc_is_tolerated() {
    let entry = SampleEntry::Encv(EncvBox {
        visual: visual_fields(64, 48),
        sinf_box: sinf_box(*b"avc1", *b"cenc", tenc_box(8, None, None)),
        unknown_boxes: Vec::new(),
    });
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    assert!(
        decode_cmaf_init_segment(&init, TrackRole::Video, "avc1.640028")
            .expect("avcC の無い encv も解析できること")
            .lacks_video_decoder_config(),
        "avcC を取り出せなかったことを表すこと"
    );
}

/// 保護された hvc1 の `encv` の hvcC が VPS / SPS / PPS を持たない場合も解析できること
///
/// `hev1` はパラメータセットを in-band のみで運べるため、パラメータセットを持たない
/// hvcC も仕様上許容される。起動を失敗させず、復号して再生するときだけ codec 設定を
/// 要求する。
#[test]
fn protected_hvc1_without_parameter_sets_is_tolerated() {
    let empty_hvcc = HvccBox {
        general_profile_space: Uint::new(0),
        general_tier_flag: Uint::new(0),
        general_profile_idc: Uint::new(1),
        general_profile_compatibility_flags: 0,
        general_constraint_indicator_flags: Uint::new(0),
        general_level_idc: 120,
        min_spatial_segmentation_idc: Uint::new(0),
        parallelism_type: Uint::new(0),
        chroma_format_idc: Uint::new(1),
        bit_depth_luma_minus8: Uint::new(0),
        bit_depth_chroma_minus8: Uint::new(0),
        avg_frame_rate: 0,
        constant_frame_rate: Uint::new(0),
        num_temporal_layers: Uint::new(1),
        temporal_id_nested: Uint::new(1),
        length_size_minus_one: Uint::new(3),
        nalu_arrays: Vec::new(),
    };
    let entry = SampleEntry::Encv(EncvBox {
        visual: visual_fields(64, 48),
        sinf_box: sinf_box(*b"hvc1", *b"cenc", tenc_box(8, None, None)),
        unknown_boxes: vec![unknown_box(&empty_hvcc)],
    });
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    assert!(
        decode_cmaf_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120.90")
            .expect("パラメータセットの無い hvcC も解析できること")
            .lacks_video_decoder_config(),
        "パラメータセットを取り出せなかったことを表すこと"
    );
}

/// パラメータセットを in-band のみで運ぶ `hev1` の `encv` を解析できること
///
/// `hev1` はパラメータセットを in-band で運べるため、`encv` が hvcC を持たなくても
/// 仕様に適合する (ISO/IEC 14496-15:2022 §8.4.1)。録画は hvcC を使わないため、
/// この入力を録画だけの購読で起動できるようにする。復号して再生するときだけ codec 設定を
/// 要求する。
#[test]
fn protected_hev1_without_hvcc_is_tolerated_for_recording() {
    let entry = SampleEntry::Encv(EncvBox {
        visual: visual_fields(64, 48),
        sinf_box: sinf_box(*b"hev1", *b"cenc", tenc_box(8, None, None)),
        unknown_boxes: Vec::new(),
    });
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "hev1.1.6.L120.90")
        .expect("hvcC の無い hev1 の CMAF Header を解析できること");
    assert!(track.is_protected(), "保護された track であること");
    assert!(
        track.video_config().is_none(),
        "hvcC が無いためデコーダに渡す設定を持たないこと"
    );
    assert!(
        track.lacks_video_decoder_config(),
        "デコーダを初期化できないことを表すこと"
    );
    let tenc = track
        .track_defaults()
        .tenc
        .as_ref()
        .expect("保護された track は tenc の既定値を持つこと");
    assert_eq!(
        tenc.default_per_sample_iv_size, 8,
        "録画に使う tenc の per-sample IV サイズを引き継ぐこと"
    );
}

/// cbcs の constant IV とパターン値を写すこと
///
/// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は constant IV とパターンを CMAF Header に
/// 置き、per-sample IV を持たない。
#[test]
fn cbcs_init_segment_maps_the_constant_iv_and_pattern() {
    let entry = protected_vp8_sample_entry(*b"cbcs", tenc_box(0, Some(iv(0x20, 16)), Some((1, 9))));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "vp8")
        .expect("cbcs の CMAF Header を解析できること");
    let tenc = track
        .track_defaults()
        .tenc
        .as_ref()
        .expect("cbcs の track は tenc の既定値を持つこと");
    assert_eq!(tenc.scheme_type, *b"cbcs", "schm の scheme_type を写すこと");
    assert_eq!(
        tenc.default_per_sample_iv_size, 0,
        "constant IV の track は per-sample IV を持たないこと"
    );
    assert_eq!(
        tenc.default_constant_iv,
        iv(0x20, 16),
        "constant IV を写すこと"
    );
    assert_eq!(
        tenc.default_crypt_byte_block, 1,
        "crypt_byte_block を写すこと"
    );
    assert_eq!(
        tenc.default_skip_byte_block, 9,
        "skip_byte_block を写すこと"
    );
}

/// 保護された音声の sample entry を受け付けること
///
/// draft-ietf-moq-cmsf-02 §5.3: 保護された track の init data は `sinf` / `schm` /
/// `schi` / `tenc` を含む。音声は `enca` になり、内側の codec は `frma` から判定する。
#[test]
fn protected_audio_entry_is_accepted() {
    let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Audio,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(2, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
        .expect("保護された Opus の CMAF Header を解析できること");
    assert!(track.is_protected(), "保護された track であること");
    assert!(
        matches!(track.sample_entry(), SampleEntry::Enca(_)),
        "stsd の保護された音声 sample entry を取り出すこと"
    );
    assert!(
        track.opus_head().is_none(),
        "音声のデコーダは catalog の値から作るため dOps から OpusHead を組み立てないこと"
    );
    assert_eq!(
        track
            .track_defaults()
            .tenc
            .as_ref()
            .expect("tenc の既定値を持つこと")
            .default_per_sample_iv_size,
        8,
        "per-sample IV サイズを写すこと"
    );
}

/// `frma` の codec が catalog の codec と一致しない入力を拒否すること
///
/// draft-ietf-moq-cmsf-02 §5.3 / ISO/IEC 14496-12:2022 §8.12.1 / §8.12.3 (frma):
/// 保護された sample entry の内側の codec は `frma` が指す。
#[test]
fn protected_init_segment_rejects_a_codec_mismatch() {
    let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(16, None, None));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(1, 16),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let error = decode_cmaf_init_segment(&init, TrackRole::Video, "vp09.00.10.08")
        .expect_err("frma の codec と catalog の codec が一致しない入力を拒否すること");
    assert!(error.to_string().contains("does not match"), "{error}");
}

/// cbcs に per-sample IV がある入力を拒否すること
///
/// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は constant IV を使い、per_sample_IV_size は
/// 0 である。per-sample IV を持つ `cbcs` は再構成できない。
#[test]
fn cbcs_init_segment_rejects_per_sample_ivs() {
    let entry = protected_vp8_sample_entry(*b"cbcs", tenc_box(8, None, Some((1, 9))));
    let (init, _) = build_init_and_chunks_with_encryption(
        TrackKind::Video,
        &entry,
        Vec::new(),
        &[(true, KEYFRAME)],
        &[SampleEncryptionInfo {
            iv: iv(3, 8),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }],
    );
    let error = decode_cmaf_init_segment(&init, TrackRole::Video, "vp8")
        .expect_err("cbcs の per-sample IV を拒否すること");
    assert!(error.to_string().contains("cbcs"), "{error}");
    assert!(error.to_string().contains("per-sample IV"), "{error}");
}

/// per-sample IV と sub-sample map が demux した暗号化情報に現れること
///
/// draft-einarsson-moq-locmaf-02 §15.8: LOCMAF の field から再構成した `senc` / `saiz` /
/// `saio` を `Fmp4SegmentDemuxer` が解釈し、`Sample::encryption_info` を返す。
#[test]
fn per_sample_iv_and_subsamples_are_demuxed() {
    let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
    let encryption_infos = vec![
        SampleEncryptionInfo {
            iv: iv(4, 8),
            subsamples: vec![subsample(2, 6)],
            kid: None,
            constant_iv: None,
        },
        SampleEncryptionInfo {
            iv: iv(5, 8),
            subsamples: vec![subsample(1, 4)],
            kid: None,
            constant_iv: None,
        },
    ];
    let chunks = [(true, KEYFRAME), (false, DELTA)];
    let (track, _, source) = build_protected_track(
        TrackRole::Video,
        TrackKind::Video,
        "vp8",
        &entry,
        Vec::new(),
        &chunks,
        &encryption_infos,
    );
    // CENC 情報は chunk 単位である。各 chunk は 1 sample なので、chunk ごとの暗号化情報
    // から組み立てる (IV の長さは sample 数 × IV サイズでなければならない)
    let cencs: Vec<Option<LocmafCenc>> = encryption_infos
        .iter()
        .map(|info| {
            Some(
                locmaf_cenc_from_encryption_infos(std::slice::from_ref(info))
                    .expect("per-sample IV を持つ chunk は CENC 情報を持つこと"),
            )
        })
        .collect();
    let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    let first = match receiver.accept_object(0, &payloads[0]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header から sample を取り出せること: {other:?}"),
    };
    let second = match receiver.accept_object(1, &payloads[1]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("delta header から sample を取り出せること: {other:?}"),
    };
    assert_eq!(
        first[0].encryption_info.as_ref(),
        Some(&source[0]),
        "IV と sub-sample map を入力と同じ形で取り出すこと"
    );
    assert_eq!(
        second[0].encryption_info.as_ref(),
        Some(&source[1]),
        "delta chunk の IV と sub-sample map も取り出すこと"
    );
}

/// 16 バイトの per-sample IV を sub-sample map なしで取り出すこと
///
/// draft-einarsson-moq-locmaf-02 §13.1: per-sample IV を使う scheme は IV サイズを
/// tenc の既定値 (8 または 16) で示す。sub-sample map を持たない chunk は `senc` に
/// IV だけを持ち、`saiz` は IV サイズと同じ補助情報サイズになる。
#[test]
fn per_sample_iv_16_without_subsamples_is_demuxed() {
    let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(16, None, None));
    let encryption_infos = vec![SampleEncryptionInfo {
        iv: iv(0x10, 16),
        subsamples: Vec::new(),
        kid: None,
        constant_iv: None,
    }];
    let chunks = [(true, KEYFRAME)];
    let (track, _, source) = build_protected_track(
        TrackRole::Video,
        TrackKind::Video,
        "vp8",
        &entry,
        Vec::new(),
        &chunks,
        &encryption_infos,
    );
    let cenc = locmaf_cenc_from_encryption_infos(&encryption_infos)
        .expect("per-sample IV を持つ chunk は CENC 情報を持つこと");
    assert_eq!(cenc.per_sample_iv_size, 16, "IV サイズを 16 にすること");
    assert!(
        cenc.subsample_map.is_none(),
        "sub-sample map を持たないこと"
    );
    let payloads = protected_locmaf_payloads(&track, &chunks, &[Some(cenc)]);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    let samples = match receiver.accept_object(0, &payloads[0]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header から sample を取り出せること: {other:?}"),
    };
    assert_eq!(
        samples[0].encryption_info.as_ref(),
        Some(&source[0]),
        "16 バイトの IV を sub-sample map なしで取り出すこと"
    );
}

/// sub-sample map を持つ cbcs の暗号化情報を取り出すこと
///
/// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は per-sample IV を持たず、sub-sample map を
/// `senc` に持つ。この場合も `senc` / `saiz` / `saio` の 3 box を再構成する。
#[test]
fn cbcs_subsamples_are_demuxed_without_per_sample_ivs() {
    let entry = protected_vp8_sample_entry(*b"cbcs", tenc_box(0, Some(iv(0x30, 16)), Some((1, 9))));
    let encryption_infos = vec![SampleEncryptionInfo {
        iv: Vec::new(),
        subsamples: vec![subsample(2, 6)],
        kid: None,
        constant_iv: None,
    }];
    let chunks = [(true, KEYFRAME)];
    let (track, _, source) = build_protected_track(
        TrackRole::Video,
        TrackKind::Video,
        "vp8",
        &entry,
        Vec::new(),
        &chunks,
        &encryption_infos,
    );
    let cenc = locmaf_cenc_from_encryption_infos(&encryption_infos)
        .expect("sub-sample map を持つ chunk は CENC 情報を持つこと");
    assert_eq!(cenc.per_sample_iv_size, 0, "per-sample IV を持たないこと");
    let payloads = protected_locmaf_payloads(&track, &chunks, &[Some(cenc)]);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    let samples = match receiver.accept_object(0, &payloads[0]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header から sample を取り出せること: {other:?}"),
    };
    assert_eq!(
        samples[0].encryption_info.as_ref(),
        Some(&source[0]),
        "IV が空で sub-sample map を持つ暗号化情報を取り出すこと"
    );
}

/// constant IV の full-sample 暗号化では全フィールドが空の暗号化情報を取り出すこと
///
/// draft-einarsson-moq-locmaf-02 §15.8: per-sample の補助情報が無い chunk は
/// `senc` / `saiz` / `saio` を再構成しない。demux は `SampleEncryptionInfo` を
/// `Some` (全フィールド空) で返す。
#[test]
fn cbcs_full_sample_samples_carry_empty_encryption_info() {
    let entry = protected_vp8_sample_entry(*b"cbcs", tenc_box(0, Some(iv(0x40, 16)), Some((1, 9))));
    let encryption_infos = vec![SampleEncryptionInfo {
        iv: Vec::new(),
        subsamples: Vec::new(),
        kid: None,
        constant_iv: None,
    }];
    let chunks = [(true, KEYFRAME)];
    let (track, _, _) = build_protected_track(
        TrackRole::Video,
        TrackKind::Video,
        "vp8",
        &entry,
        Vec::new(),
        &chunks,
        &encryption_infos,
    );
    assert!(
        locmaf_cenc_from_encryption_infos(&encryption_infos).is_none(),
        "補助情報の無い chunk は CENC 情報を持たないこと"
    );
    let payloads = protected_locmaf_payloads(&track, &chunks, &[None]);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    let samples = match receiver.accept_object(0, &payloads[0]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header から sample を取り出せること: {other:?}"),
    };
    assert_eq!(
        samples[0].encryption_info,
        Some(SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }),
        "補助情報が無くても保護された track は空の暗号化情報を返すこと"
    );
}

/// 保護されていない track の sample は暗号化情報を持たないこと
#[test]
fn clear_samples_have_no_encryption_info() {
    let chunks = [(true, KEYFRAME)];
    let (track, _) = build_track(&chunks);
    assert!(!track.is_protected(), "平文の track であること");
    assert!(
        track.pssh_boxes().is_empty(),
        "平文の track は pssh を持たないこと"
    );
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    let samples = match receiver.accept_object(0, &payloads[0]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header から sample を取り出せること: {other:?}"),
    };
    assert!(
        samples[0].encryption_info.is_none(),
        "平文の sample は暗号化情報を持たないこと"
    );
}
