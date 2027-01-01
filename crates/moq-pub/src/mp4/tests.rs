//! mp4 の単体テスト

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;

use shiguredo_mp4::Uint;
use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};
use shiguredo_mp4::bitstream::h265::{
    H265ConstantFrameRate, H265SampleEntryConfig, build_hvc1_box,
};
use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
use shiguredo_mp4::boxes::{
    Av01Box, Av1cBox, Avc1Box, AvccBox, Hvc1Box, VisualSampleEntryFields, Vp09Box, VpccBox,
};
use shiguredo_mp4::mux::{Mp4FileMuxer, Sample};

use super::*;

/// shiguredo_mp4 のテストデータ (`tests/testdata/h264-sps-pps-annexb.bin`) の SPS
/// (start code を除いた NAL)
const H264_SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01,
    0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/h264-sps-pps-annexb.bin`) の PPS
const H264_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

/// shiguredo_mp4 のテストデータ (`tests/testdata/black-av1-config-obus.bin`) の
/// AV1 の config OBUs (Sequence Header OBU)
const AV1_CONFIG_OBUS: &[u8] = &[
    0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の VPS
const H265_VPS: &[u8] = &[
    0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
    0x00, 0x00, 0x03, 0x00, 0x5A, 0x95, 0x98, 0x09,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の SPS
const H265_SPS: &[u8] = &[
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x5A, 0xA0, 0x05, 0x02, 0x01, 0xE1, 0x65, 0x95, 0x9A, 0x49, 0x32, 0xBC, 0x05, 0xA0, 0x20,
    0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の PPS
const H265_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40];

/// テスト用の出力パスを作る
///
/// 前回クラッシュの残骸で偽陽性にならないよう、使用前に削除する。
fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("moq-pub-mp4-{}-{name}.mp4", std::process::id()));
    std::fs::remove_file(&path).ok();
    path
}

/// テスト用の H.264 サンプルエントリーを構築する
fn build_test_avc1_entry() -> SampleEntry {
    let entry = build_avc1_box(
        &[H264_SPS.to_vec()],
        &[H264_PPS.to_vec()],
        &H264SampleEntryConfig {
            length_size: LengthSize::from_length_size_minus_one(3)
                .expect("length_size は有効な値であること"),
        },
    )
    .expect("H.264 サンプルエントリーを構築できること");
    SampleEntry::Avc1(entry)
}

/// テスト用の MP4 ファイルを書き出す
///
/// `samples` は (キーフレームかどうか, 尺, データ) の列である。
fn write_test_mp4(
    path: &Path,
    entry: &SampleEntry,
    track_kind: TrackKind,
    timescale: u32,
    composition_time_offsets: &[i64],
    samples: &[(bool, u32, &[u8])],
) {
    let mut muxer = Mp4FileMuxer::new().expect("MP4 muxer を作成できること");
    let initial_bytes = muxer.initial_boxes_bytes().to_vec();
    let mut file = File::create(path).expect("MP4 ファイルを作成できること");
    file.write_all(&initial_bytes)
        .expect("初期ボックスを書き込めること");

    let mut position = initial_bytes.len() as u64;
    for (i, (keyframe, duration, data)) in samples.iter().enumerate() {
        file.write_all(data)
            .expect("サンプルデータを書き込めること");
        let sample = Sample {
            track_kind,
            sample_entry: (i == 0).then(|| entry.clone()),
            keyframe: *keyframe,
            timescale: NonZeroU32::new(timescale).expect("timescale は非ゼロであること"),
            duration: *duration,
            composition_time_offset: composition_time_offsets.get(i).copied(),
            data_offset: position,
            data_size: data.len(),
            encryption_info: None,
        };
        muxer
            .append_sample(&sample)
            .expect("サンプルを追加できること");
        position += data.len() as u64;
    }

    let finalized = muxer.finalize().expect("MP4 をファイナライズできること");
    for (offset, bytes) in finalized.offset_and_bytes_pairs() {
        file.seek(SeekFrom::Start(offset))
            .expect("ファイナライズ後の位置へ移動できること");
        file.write_all(bytes)
            .expect("ファイナライズ後のボックスを書き込めること");
    }
    file.flush().expect("MP4 ファイルを書き込めること");
}

/// 途中で sample entry が変わる MP4 ファイルを書き出す
///
/// cmaf packaging は track の sample entry を 1 つだけ init segment に載せられるため、
/// 2 種類以上ある MP4 を拒否する。パススルー配信は警告して最初の entry を使う。
fn write_test_mp4_with_changing_entry(
    path: &Path,
    first_entry: &SampleEntry,
    second_entry: &SampleEntry,
    samples: &[(bool, u32, &[u8])],
) {
    let mut muxer = Mp4FileMuxer::new().expect("MP4 muxer を作成できること");
    let initial_bytes = muxer.initial_boxes_bytes().to_vec();
    let mut file = File::create(path).expect("MP4 ファイルを作成できること");
    file.write_all(&initial_bytes)
        .expect("初期ボックスを書き込めること");

    let mut position = initial_bytes.len() as u64;
    for (i, (keyframe, duration, data)) in samples.iter().enumerate() {
        file.write_all(data)
            .expect("サンプルデータを書き込めること");
        let sample_entry = match i {
            0 => Some(first_entry.clone()),
            1 => Some(second_entry.clone()),
            _ => None,
        };
        let sample = Sample {
            track_kind: TrackKind::Video,
            sample_entry,
            keyframe: *keyframe,
            timescale: NonZeroU32::new(90_000).expect("timescale は非ゼロであること"),
            duration: *duration,
            composition_time_offset: None,
            data_offset: position,
            data_size: data.len(),
            encryption_info: None,
        };
        muxer
            .append_sample(&sample)
            .expect("サンプルを追加できること");
        position += data.len() as u64;
    }

    let finalized = muxer.finalize().expect("MP4 をファイナライズできること");
    for (offset, bytes) in finalized.offset_and_bytes_pairs() {
        file.seek(SeekFrom::Start(offset))
            .expect("ファイナライズ後の位置へ移動できること");
        file.write_all(bytes)
            .expect("ファイナライズ後のボックスを書き込めること");
    }
    file.flush().expect("MP4 ファイルを書き込めること");
}

/// H.264 の avcC から PROP_VIDEO_CONFIG (AVCDecoderConfigurationRecord 本体) を取り出せること
#[test]
fn video_config_from_avc1_sample_entry() {
    let entry = build_test_avc1_entry();
    let SampleEntry::Avc1(avc1) = &entry else {
        panic!("H.264 サンプルエントリーが構築されること");
    };
    let (codec, config) = video_codec_and_config(&entry)
        .expect("avcC を取り出せること")
        .expect("対応コーデックであること");
    assert_eq!(codec, Mp4VideoCodec::H264);

    // ボックスヘッダを含まない AVCDecoderConfigurationRecord であること
    let avcc = &avc1.avcc_box;
    let mut expected = vec![
        1,
        avcc.avc_profile_indication,
        avcc.profile_compatibility,
        avcc.avc_level_indication,
        0xFC | avcc.length_size_minus_one.get(),
        0xE0 | 1,
    ];
    expected.extend_from_slice(&(H264_SPS.len() as u16).to_be_bytes());
    expected.extend_from_slice(H264_SPS);
    expected.push(1);
    expected.extend_from_slice(&(H264_PPS.len() as u16).to_be_bytes());
    expected.extend_from_slice(H264_PPS);
    // プロファイル 66 / 77 / 88 以外ではクロマフォーマットとビット深度と SPS 拡張数が続く
    // (ISO/IEC 14496-15 §5.2.4.1.1)
    if let (Some(chroma_format), Some(luma), Some(chroma)) = (
        avcc.chroma_format,
        avcc.bit_depth_luma_minus8,
        avcc.bit_depth_chroma_minus8,
    ) {
        expected.push(0xFC | chroma_format.get());
        expected.push(0xF8 | luma.get());
        expected.push(0xF8 | chroma.get());
        expected.push(avcc.sps_ext_list.len() as u8);
    }
    assert_eq!(
        config, expected,
        "AVCDecoderConfigurationRecord 本体であること"
    );
}

/// H.265 の hvcC から PROP_VIDEO_CONFIG (HEVCDecoderConfigurationRecord 本体) を取り出せること
#[test]
fn video_config_from_hvc1_sample_entry() {
    let entry = SampleEntry::Hvc1(
        build_hvc1_box(
            &[H265_VPS.to_vec()],
            &[H265_SPS.to_vec()],
            &[H265_PPS.to_vec()],
            &H265SampleEntryConfig {
                length_size: LengthSize::from_length_size_minus_one(3)
                    .expect("length_size は有効な値であること"),
                avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
                constant_frame_rate: H265ConstantFrameRate::Unknown,
            },
        )
        .expect("H.265 サンプルエントリーを構築できること"),
    );
    let (codec, config) = video_codec_and_config(&entry)
        .expect("hvcC を取り出せること")
        .expect("対応コーデックであること");
    assert_eq!(codec, Mp4VideoCodec::H265);

    // configurationVersion から始まり、ボックスヘッダを含まないこと
    assert_eq!(config[0], 1, "configurationVersion は 1 であること");
    for nal in [H265_VPS, H265_SPS, H265_PPS] {
        assert!(
            config.windows(nal.len()).any(|w| w == nal),
            "HEVCDecoderConfigurationRecord に NAL が含まれること"
        );
    }
}

/// AV1 の av1C から config OBUs を取り出せること
#[test]
fn video_config_from_av01_sample_entry() {
    let entry = build_test_av01_entry();
    let (codec, config) = video_codec_and_config(&entry)
        .expect("config OBUs を取り出せること")
        .expect("対応コーデックであること");
    assert_eq!(codec, Mp4VideoCodec::Av1);
    assert_eq!(config, AV1_CONFIG_OBUS, "config OBUs がそのまま返ること");
}

/// cmaf では sample entry が 2 種類以上ある MP4 を拒否し、パススルーは最初の entry で
/// 開くこと
///
/// cmaf の init segment には track の sample entry を 1 つだけ載せられる。配信の途中で
/// entry が変わると init segment の差し替えが必要になり、本実装の範囲を超える。loc の
/// パススルーは従来どおり最初の entry を使って配信を続ける。
#[test]
fn reader_for_cmaf_rejects_multiple_sample_entries() {
    let path = temp_path("cmaf-multiple-entries");
    let first_entry = build_test_av01_entry();
    let mut second_config_obus = AV1_CONFIG_OBUS.to_vec();
    second_config_obus.push(0x00);
    let second_entry = build_test_av01_entry_with_config_obus(&second_config_obus);
    assert_ne!(
        first_entry, second_entry,
        "テスト用の 2 つの sample entry が異なること"
    );
    let samples: &[(bool, u32, &[u8])] = &[
        (true, 3_000, AV1_CONFIG_OBUS),
        (false, 3_000, &[0x32, 0x00]),
    ];
    write_test_mp4_with_changing_entry(&path, &first_entry, &second_entry, samples);

    let Err(error) = Mp4VideoReader::open_for_cmaf(&path) else {
        panic!("cmaf では sample entry が 2 種類以上ある MP4 を拒否すること");
    };
    assert!(
        error
            .to_string()
            .contains("more than one video sample entry"),
        "sample entry が複数あることが理由として分かること: {error}"
    );

    // パススルー配信は最初の entry を使って開けること
    let reader = Mp4VideoReader::open(&path).expect("パススルーは警告して開けること");
    assert_eq!(
        reader.sample_entry(),
        &first_entry,
        "パススルーは最初の sample entry を使うこと"
    );

    std::fs::remove_file(&path).ok();
}

/// SPS / PPS を持たない avcC を拒否すること
#[test]
fn video_codec_rejects_avcc_without_parameter_sets() {
    let entry = SampleEntry::Avc1(Avc1Box {
        visual: test_visual_fields(640, 480),
        avcc_box: AvccBox {
            avc_profile_indication: 66,
            profile_compatibility: 0,
            avc_level_indication: 30,
            length_size_minus_one: Uint::new(3),
            sps_list: Vec::new(),
            pps_list: Vec::new(),
            chroma_format: None,
            bit_depth_luma_minus8: None,
            bit_depth_chroma_minus8: None,
            sps_ext_list: Vec::new(),
        },
        unknown_boxes: Vec::new(),
    });
    assert!(
        video_codec_and_config(&entry).is_err(),
        "SPS / PPS が無い avcC はエラーになること"
    );
}

/// VPS / SPS / PPS を持たない hvcC を拒否すること
#[test]
fn video_codec_rejects_hvcc_without_parameter_sets() {
    let entry = SampleEntry::Hvc1(Hvc1Box {
        visual: test_visual_fields(640, 480),
        hvcc_box: HvccBox {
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
        },
        unknown_boxes: Vec::new(),
    });
    assert!(
        video_codec_and_config(&entry).is_err(),
        "VPS / SPS / PPS が無い hvcC はエラーになること"
    );
}

/// av1C の config OBUs が空でも、キーフレームに Sequence Header があれば配信できること
#[test]
fn reader_accepts_av1_without_config_obus_when_keyframe_has_sequence_header() {
    let path = temp_path("av1-empty-config");
    let entry = build_test_av01_entry_with_config_obus(&[]);
    // キーフレームのサンプルに Sequence Header を含める
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, AV1_CONFIG_OBUS)];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);
    let mut reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    assert!(
        reader.info().codec.starts_with("av01"),
        "codec は av01 であること"
    );
    let stop = AtomicBool::new(false);

    let keyframe = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(keyframe.data, AV1_CONFIG_OBUS, "payload は変更されないこと");
    assert_eq!(
        keyframe.video_config.as_deref(),
        Some(AV1_CONFIG_OBUS),
        "キーフレームから取り出した Sequence Header が設定になること"
    );

    std::fs::remove_file(&path).ok();
}

/// av1C の config OBUs とキーフレームの両方に Sequence Header がある場合は
/// キーフレームの Sequence Header を使うこと
#[test]
fn reader_prefers_sequence_header_from_keyframe() {
    let path = temp_path("av1-prefer-keyframe");
    // config OBUs の Sequence Header の後ろに Metadata OBU を付けて、
    // どちらの Sequence Header を使ったかを区別できるようにする
    let mut config_obus = AV1_CONFIG_OBUS.to_vec();
    config_obus.extend_from_slice(&[0x2A, 0x00]);
    let entry = build_test_av01_entry_with_config_obus(&config_obus);
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, AV1_CONFIG_OBUS)];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);
    let mut reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    let stop = AtomicBool::new(false);

    let keyframe = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(
        keyframe.video_config.as_deref(),
        Some(AV1_CONFIG_OBUS),
        "キーフレームの Sequence Header が使われること"
    );
    assert_eq!(keyframe.data, AV1_CONFIG_OBUS, "payload は変更されないこと");

    std::fs::remove_file(&path).ok();
}

/// av1C の config OBUs もキーフレームの Sequence Header も無い MP4 を拒否すること
#[test]
fn reader_rejects_av1_without_sequence_header() {
    let path = temp_path("av1-no-sequence-header");
    let entry = build_test_av01_entry_with_config_obus(&[]);
    // Sequence Header を含まないキーフレーム (OBU type 6 の frame OBU のみ)
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, &[0x32, 0x00])];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);

    let Err(error) = Mp4VideoReader::open(&path) else {
        panic!("Sequence Header が無い場合はエラーになること");
    };
    assert!(
        error.to_string().contains("no AV1 Sequence Header"),
        "Sequence Header が無いことが分かること: {error}"
    );

    std::fs::remove_file(&path).ok();
}

/// AV1 のキーフレーム: Sequence Header が無いサンプルには config OBUs を先頭に付与すること
#[test]
fn av1_payload_prepends_sequence_header() {
    // OBU type 6 (frame) の OBU のみを持つ payload
    let frame_only = vec![0x32, 0x00];
    let payload = av1_payload_with_sequence_header(AV1_CONFIG_OBUS, frame_only.clone());
    let mut expected = AV1_CONFIG_OBUS.to_vec();
    expected.extend_from_slice(&frame_only);
    assert_eq!(payload, expected, "Sequence Header が先頭に付与されること");

    // Sequence Header を持つ payload は変更しないこと
    let payload = av1_payload_with_sequence_header(AV1_CONFIG_OBUS, AV1_CONFIG_OBUS.to_vec());
    assert_eq!(payload, AV1_CONFIG_OBUS, "付与されないこと");
}

/// 平均フレームレートは四捨五入されること
#[test]
fn average_fps_rounds_to_nearest() {
    // 1 秒 (timescale 1000、尺 1000) に 30 サンプル
    assert_eq!(average_fps(30, 1_000, 1_000).expect("算出できること"), 30);
    // 29.5 fps は 30 に丸められる
    assert_eq!(average_fps(59, 2_000, 1_000).expect("算出できること"), 30);
    // 尺が 0 の場合はエラー
    assert!(
        average_fps(1, 0, 1_000).is_err(),
        "尺が 0 の場合はエラーになること"
    );
    // 四捨五入して 0 fps になる場合もエラー
    assert!(
        average_fps(1, 3_000, 1_000).is_err(),
        "平均が 0 fps に丸められる場合はエラーになること"
    );
}

/// 最大ビットレートは 1 秒幅のスライディングウィンドウの最大値になること
#[test]
fn max_bitrate_uses_sliding_window() {
    // timescale = 1000 で、最初の 1 秒に 2000 バイト、次の 1 秒に 200 バイト
    let metas = vec![
        SampleMeta {
            timestamp: 0,
            duration: 500,
            size: 1_000,
        },
        SampleMeta {
            timestamp: 500,
            duration: 500,
            size: 1_000,
        },
        SampleMeta {
            timestamp: 1_000,
            duration: 500,
            size: 100,
        },
        SampleMeta {
            timestamp: 1_500,
            duration: 500,
            size: 100,
        },
    ];
    // 2000 バイト * 8 = 16000 bps → 16 kbps
    assert_eq!(
        max_bitrate_kbps(&metas, 1_000, 2_000).expect("算出できること"),
        16
    );
}

/// 全尺が 1 秒未満の場合は全尺で平均すること
#[test]
fn max_bitrate_uses_whole_duration_when_shorter_than_one_second() {
    let metas = vec![
        SampleMeta {
            timestamp: 0,
            duration: 250,
            size: 1_000,
        },
        SampleMeta {
            timestamp: 250,
            duration: 250,
            size: 1_000,
        },
    ];
    // 2000 バイト * 8 bps / 0.5 秒 = 32000 bps → 32 kbps
    assert_eq!(
        max_bitrate_kbps(&metas, 1_000, 500).expect("算出できること"),
        32
    );
}

/// スライディングウィンドウは左境界を含めないこと
#[test]
fn max_bitrate_window_excludes_the_left_boundary() {
    // timescale 1000 でちょうど 1 秒間隔の 2 サンプルは同じウィンドウに入らない
    let metas = vec![
        SampleMeta {
            timestamp: 0,
            duration: 1_000,
            size: 1_000,
        },
        SampleMeta {
            timestamp: 1_000,
            duration: 1_000,
            size: 1_000,
        },
    ];
    // 1000 バイト / 1 秒 = 8000 bps → 8 kbps
    assert_eq!(
        max_bitrate_kbps(&metas, 1_000, 2_000).expect("算出できること"),
        8
    );
}

/// 周回でファイル末尾と先頭をまたぐウィンドウも最大ビットレートに含めること
#[test]
fn max_bitrate_considers_loop_boundary() {
    // timescale 1000、尺 2000 のクリップ。ts=0 と ts=1500 に 1000 バイトずつ
    let metas = vec![
        SampleMeta {
            timestamp: 0,
            duration: 1_500,
            size: 1_000,
        },
        SampleMeta {
            timestamp: 1_500,
            duration: 500,
            size: 1_000,
        },
    ];
    // 周回をまたぐ [1000, 2000] の窓に 2 サンプルが入るため 2000 バイト → 16000 bps
    assert_eq!(
        max_bitrate_kbps(&metas, 1_000, 2_000).expect("算出できること"),
        16
    );
}

/// メディア時刻を実時間に変換できること
#[test]
fn media_time_converts_to_duration() {
    assert_eq!(media_time_to_duration(0, 90_000), Duration::ZERO);
    assert_eq!(
        media_time_to_duration(45_000, 90_000),
        Duration::from_millis(500)
    );
}

/// MP4 を読み込んで映像トラック情報を集計し、周回時にタイムスタンプを加算すること
#[test]
fn reader_reads_video_track_and_loops() {
    let path = temp_path("loop");
    let entry = build_test_avc1_entry();
    let (expected_width, expected_height) =
        entry.video_resolution().expect("解像度を取得できること");
    let samples: &[(bool, u32, &[u8])] = &[
        (true, 3_000, &[0x01, 0x02, 0x03, 0x04, 0x05]),
        (false, 3_000, &[0x06, 0x07]),
        (false, 3_000, &[0x08]),
    ];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);

    let mut reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    let info = reader.info();
    assert!(info.codec.starts_with("avc1"), "codec は avc1 であること");
    assert_eq!(info.width, u32::from(expected_width));
    assert_eq!(info.height, u32::from(expected_height));
    assert_eq!(info.timescale, 90_000);
    // 3 サンプル / (9000 / 90000) 秒 = 30 fps
    assert_eq!(info.fps, 30);
    // 8 バイト * 8 bps / 0.1 秒 = 640 bps → 1 kbps
    assert_eq!(info.bitrate_kbps, 1);

    let stop = AtomicBool::new(false);
    let first = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert!(first.is_keyframe, "先頭はキーフレームであること");
    assert_eq!(first.timestamp, 0);
    assert!(
        first.video_config.is_some(),
        "キーフレームに設定が付与されること"
    );
    assert_eq!(first.data, vec![0x01, 0x02, 0x03, 0x04, 0x05]);

    let second = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert!(!second.is_keyframe, "2 番目は非キーフレームであること");
    assert_eq!(second.timestamp, 3_000);
    assert!(second.video_config.is_none());

    let third = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(third.timestamp, 6_000);

    // 末尾の次は先頭に戻り、1 周分の尺 (9000) が加算される
    let looped = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert!(looped.is_keyframe, "周回後の先頭はキーフレームであること");
    assert_eq!(looped.timestamp, 9_000);

    std::fs::remove_file(&path).ok();
}

/// B フレームを含む MP4 を拒否すること
#[test]
fn reader_rejects_b_frames() {
    let path = temp_path("b-frames");
    let entry = build_test_avc1_entry();
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, &[0x01]), (false, 3_000, &[0x02])];
    write_test_mp4(
        &path,
        &entry,
        TrackKind::Video,
        90_000,
        &[0, 3_000],
        samples,
    );

    let Err(error) = Mp4VideoReader::open(&path) else {
        panic!("B フレームがあるとエラーになること");
    };
    assert!(
        error.to_string().contains("B frames"),
        "B フレームが原因であることが分かること: {error}"
    );

    std::fs::remove_file(&path).ok();
}

/// テスト用の映像サンプルエントリー共通フィールドを構築する
fn test_visual_fields(width: u16, height: u16) -> VisualSampleEntryFields {
    VisualSampleEntryFields {
        data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
        width,
        height,
        horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
        vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
        frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
        compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
        depth: VisualSampleEntryFields::DEFAULT_DEPTH,
    }
}

/// テスト用の VP9 サンプルエントリーを構築する (未対応コーデックの検証用)
fn build_test_vp09_entry() -> SampleEntry {
    SampleEntry::Vp09(Vp09Box {
        visual: test_visual_fields(640, 480),
        vpcc_box: VpccBox {
            profile: 0,
            level: 31,
            bit_depth: Uint::new(8),
            chroma_subsampling: Uint::new(1),
            video_full_range_flag: Uint::new(0),
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
            codec_initialization_data: Vec::new(),
        },
        unknown_boxes: Vec::new(),
    })
}

/// テスト用の AV1 サンプルエントリーを構築する
fn build_test_av01_entry() -> SampleEntry {
    SampleEntry::Av01(
        build_av01_box_from_config_obus(
            AV1_CONFIG_OBUS,
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .expect("AV1 サンプルエントリーを構築できること"),
    )
}

/// config OBUs を直接指定した AV1 サンプルエントリーを構築する
///
/// `build_av01_box_from_config_obus` は Sequence Header を要求するため、
/// config OBUs が空のファイルを再現するにはこちらを使う。
fn build_test_av01_entry_with_config_obus(config_obus: &[u8]) -> SampleEntry {
    SampleEntry::Av01(Av01Box {
        visual: test_visual_fields(320, 240),
        av1c_box: Av1cBox {
            seq_profile: Uint::new(0),
            seq_level_idx_0: Uint::new(0),
            seq_tier_0: Uint::new(0),
            high_bitdepth: Uint::new(0),
            twelve_bit: Uint::new(0),
            monochrome: Uint::new(0),
            chroma_subsampling_x: Uint::new(1),
            chroma_subsampling_y: Uint::new(1),
            chroma_sample_position: Uint::new(0),
            initial_presentation_delay_minus_one: None,
            config_obus: config_obus.to_vec(),
        },
        unknown_boxes: Vec::new(),
    })
}

/// 周回は 1 周分のメディア尺 (最終サンプルの尺を含む) 以上かかること
///
/// 最終サンプルの尺を待たずに次の周回へ入ると、周回ごとにその分だけ実時間より速く進む。
#[test]
fn reader_loop_takes_the_whole_media_duration() {
    let path = temp_path("loop-timing");
    let entry = build_test_avc1_entry();
    // timescale 1000、500 ms のサンプル 2 個で 1 秒のクリップ
    let samples: &[(bool, u32, &[u8])] = &[(true, 500, &[0x01]), (false, 500, &[0x02])];
    write_test_mp4(&path, &entry, TrackKind::Video, 1_000, &[], samples);
    let mut reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    // 計測起点のずれでテストが不安定にならないよう、ペーシング基準を計測直前に合わせる
    reader.loop_start = Instant::now();
    let stop = AtomicBool::new(false);

    let started = Instant::now();
    let first = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(first.timestamp, 0);
    let second = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(second.timestamp, 500);

    // 2 周目の先頭は 1 周分の尺 (1000 ms) が経過するまで返らない。
    // 負荷による遅延を見込んで 800 ms を下限にする (最終サンプルの尺を待たない
    // 実装では 500 ms 程度で返ってしまう)。
    let looped = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(looped.timestamp, 1_000);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(800),
        "周回は 1 周分のメディア尺 (1000 ms) 以上かかること: {elapsed:?}"
    );

    std::fs::remove_file(&path).ok();
}

/// 映像トラックを持たない MP4 を拒否すること
#[test]
fn reader_rejects_mp4_without_video_track() {
    let path = temp_path("audio-only");
    let entry = SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 0,
        input_sample_rate: 48_000,
        output_gain: 0,
    }));
    let samples: &[(bool, u32, &[u8])] = &[(true, 960, &[0x01, 0x02])];
    write_test_mp4(&path, &entry, TrackKind::Audio, 48_000, &[], samples);

    let Err(error) = Mp4VideoReader::open(&path) else {
        panic!("映像トラックが無い場合はエラーになること");
    };
    assert!(
        error.to_string().contains("has no video track"),
        "映像トラックが無いことが分かること: {error}"
    );

    std::fs::remove_file(&path).ok();
}

/// 対応していない映像コーデックの MP4 を拒否すること
#[test]
fn reader_rejects_unsupported_video_codec() {
    let path = temp_path("vp9");
    let entry = build_test_vp09_entry();
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, &[0x01])];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);

    let Err(error) = Mp4VideoReader::open(&path) else {
        panic!("未対応コーデックの場合はエラーになること");
    };
    let message = error.to_string();
    assert!(
        message.contains("unsupported video codec") && message.contains("vp09"),
        "未対応コーデックであることが分かること: {error}"
    );

    std::fs::remove_file(&path).ok();
}

/// 先頭のキーフレームより前のサンプルを読み飛ばすこと
#[test]
fn reader_skips_samples_before_the_first_keyframe() {
    let path = temp_path("leading-non-keyframe");
    let entry = build_test_avc1_entry();
    let samples: &[(bool, u32, &[u8])] = &[
        (false, 3_000, &[0x01]),
        (true, 3_000, &[0x02]),
        (false, 3_000, &[0x03]),
    ];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);
    let mut reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    let stop = AtomicBool::new(false);

    let first = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert!(first.is_keyframe, "最初のキーフレームから始まること");
    assert_eq!(first.timestamp, 3_000);

    let second = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(second.timestamp, 6_000);

    // 周回時は 1 周分の尺 (9000) と先頭キーフレームの時刻 (3000) の和になる
    let looped = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(looped.timestamp, 12_000);

    std::fs::remove_file(&path).ok();
}

/// AV1 はキーフレームに Sequence Header を付与し、設定を LOC プロパティ用に返すこと
#[test]
fn reader_publishes_av1_with_sequence_header() {
    let path = temp_path("av1");
    let entry = build_test_av01_entry();
    // キーフレームのサンプルには Sequence Header を含めない (付与を確認する)
    let samples: &[(bool, u32, &[u8])] = &[
        (true, 3_000, &[0x32, 0x00]),
        (false, 3_000, &[0x32, 0x01, 0xAA]),
    ];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);
    let mut reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    assert!(
        reader.info().codec.starts_with("av01"),
        "codec は av01 であること"
    );
    let stop = AtomicBool::new(false);

    let keyframe = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    let mut expected = AV1_CONFIG_OBUS.to_vec();
    expected.extend_from_slice(&[0x32, 0x00]);
    assert_eq!(
        keyframe.data, expected,
        "config OBUs が先頭に付与されること"
    );
    assert_eq!(
        keyframe.video_config.as_deref(),
        Some(AV1_CONFIG_OBUS),
        "キーフレームに設定が付与されること"
    );

    let non_keyframe = reader
        .next_frame_paced(&stop)
        .expect("フレームを読めること")
        .expect("フレームがあること");
    assert_eq!(
        non_keyframe.data,
        vec![0x32, 0x01, 0xAA],
        "非キーフレームは変更されないこと"
    );
    assert!(non_keyframe.video_config.is_none());

    std::fs::remove_file(&path).ok();
}

/// MP4 として解釈できないファイルを拒否すること
#[test]
fn reader_rejects_invalid_mp4() {
    let path = temp_path("invalid");
    std::fs::write(&path, b"this is not an MP4 file").expect("テスト用ファイルを書き込めること");

    let Err(error) = Mp4VideoReader::open(&path) else {
        panic!("MP4 として解釈できない場合はエラーになること");
    };
    assert!(
        error.to_string().contains("failed to read MP4 file"),
        "MP4 の読み込みに失敗したことが分かること: {error}"
    );

    std::fs::remove_file(&path).ok();
}

/// リーダースレッドを開始し、フレームを受信した後に停止できること
#[test]
fn reader_source_stops_after_receiving_frames() {
    let path = temp_path("start-stop");
    let entry = build_test_avc1_entry();
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, &[0x01]), (false, 3_000, &[0x02])];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);

    let reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    let (sender, mut receiver) = mpsc::channel::<VideoInput>(4);
    let source = reader.start(sender).expect("スレッドを開始できること");
    let frame = receiver.blocking_recv().expect("フレームを受信できること");
    let VideoInput::Encoded(frame) = frame else {
        panic!("パススルーではエンコード済みフレームが届くこと");
    };
    assert_eq!(frame.timestamp, 0, "先頭フレームのタイムスタンプであること");
    source.stop().expect("停止できること");

    std::fs::remove_file(&path).ok();
}

/// 受信側が閉じている場合でもリーダースレッドを停止できること
#[test]
fn reader_source_stops_when_receiver_is_closed() {
    let path = temp_path("start-stop-closed");
    let entry = build_test_avc1_entry();
    let samples: &[(bool, u32, &[u8])] = &[(true, 3_000, &[0x01])];
    write_test_mp4(&path, &entry, TrackKind::Video, 90_000, &[], samples);

    let reader = Mp4VideoReader::open(&path).expect("MP4 を開けること");
    let (sender, receiver) = mpsc::channel::<VideoInput>(4);
    // 受信側を閉じてから開始する (送信できないことを検出してスレッドが終了する)
    drop(receiver);
    let source = reader.start(sender).expect("スレッドを開始できること");
    source.stop().expect("停止できること");

    std::fs::remove_file(&path).ok();
}
