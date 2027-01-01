//! mp4 の単体テスト

use super::*;
use shiguredo_mp4::bitstream::h264::{H264NalUnitType, collect_nal_units, parse_annexb_nal_units};
use shiguredo_mp4::demux::{Input, Mp4FileDemuxer};

/// shiguredo_mp4 のテストデータ (`tests/testdata/h264-sps-pps-annexb.bin`) の
/// SPS / PPS (Annex B、SPS 1 個 + PPS 1 個)
const H264_SPS_PPS_ANNEXB: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00,
    0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96, 0x00, 0x00, 0x00,
    0x01, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/black-av1-config-obus.bin`) の
/// AV1 の config OBUs (Sequence Header OBU)
const AV1_CONFIG_OBUS: &[u8] = &[
    0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の VPS
/// (start code を除いた NAL)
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

/// shiguredo_mp4 のテストデータ (`tests/testdata/black-vp8-keyframe.vp8`, 320x240) の
/// libvpx が生成した VP8 のキーフレーム
const VP8_KEYFRAME: &[u8] = &[
    0x30, 0x12, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85, 0x88,
    0x85, 0x84, 0x88, 0x02, 0x02, 0x00, 0x06, 0x16, 0x04, 0xF7, 0x06, 0x81, 0x64, 0x9F, 0x6B, 0xDB,
    0x9B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
    0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27,
    0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38,
    0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
    0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27,
    0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38,
    0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
    0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7A, 0xF4, 0x00, 0xFE, 0xFF, 0xAB, 0x50, 0x80,
];

/// shiguredo_mp4 のテストデータ (`tests/testdata/black-vp9-keyframe.vp9`) の
/// libvpx-vp9 が生成した VP9 のキーフレーム
const VP9_KEYFRAME: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0x00, 0x13, 0xF0, 0x0E, 0xF6, 0x00, 0x38, 0x24, 0x1C, 0x18, 0x8A, 0x00,
    0x00, 0x50, 0x61, 0xF6, 0x30, 0x00, 0x00, 0x67, 0x08, 0xBA, 0x12, 0x77, 0x71, 0x6A, 0x6E, 0xBB,
    0x7D, 0x35, 0xCA, 0x73, 0x80,
];

/// 48 kHz モノラルの AAC-LC の AudioSpecificConfig
///
/// audioObjectType = 2 (AAC-LC) / samplingFrequencyIndex = 3 (48 kHz) /
/// channelConfiguration = 1 (mono) であり、ISO/IEC 14496-3 §1.6.2.1 の正規形である。
const AAC_LC_48K_MONO_ASC: &[u8] = &[0x11, 0x88];

/// テスト用の出力パスを作る
///
/// 前回クラッシュの残骸で偽陽性にならないよう、使用前に削除する。
fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("moq-sub-mp4-{}-{name}.mp4", std::process::id()));
    std::fs::remove_file(&path).ok();
    path
}

/// テスト用の映像セットアップを作る
fn video_setup(codec: &str, width: u32, height: u32) -> VideoSetup {
    VideoSetup {
        codec: codec.to_string(),
        fps: 30.0,
        width,
        height,
        sample_entry: None,
    }
}

/// テスト用の音声セットアップを作る
fn audio_setup(codec: &str, sample_rate: u32, channels: u8) -> AudioSetup {
    AudioSetup {
        sample_rate,
        channels,
        codec: codec.to_string(),
        sample_entry: None,
    }
}

/// MP4 を読み戻してトラック数と (トラック種別, timestamp, duration) を返す
fn read_samples(path: &Path) -> (usize, Vec<(TrackKind, u64, u32)>) {
    let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
    let mut demuxer = Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    let track_count = demuxer
        .tracks()
        .expect("トラック情報を取得できること")
        .len();
    let mut samples = Vec::new();
    while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
        samples.push((sample.track.kind, sample.timestamp, sample.duration));
    }
    (track_count, samples)
}

/// テスト用の AVCDecoderConfigurationRecord を組み立てる
fn build_test_avc_record(
    sps_list: &[&[u8]],
    pps_list: &[&[u8]],
    length_size_minus_one: u8,
) -> Vec<u8> {
    let mut buf = vec![
        1,
        0x64,
        0x00,
        0x1E,
        0xFC | length_size_minus_one,
        0xE0 | sps_list.len() as u8,
    ];
    for sps in sps_list {
        buf.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        buf.extend_from_slice(sps);
    }
    buf.push(pps_list.len() as u8);
    for pps in pps_list {
        buf.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        buf.extend_from_slice(pps);
    }
    buf
}

/// テスト用の HEVCDecoderConfigurationRecord を組み立てる
fn build_test_hvcc_record(
    vps_list: &[&[u8]],
    sps_list: &[&[u8]],
    pps_list: &[&[u8]],
    length_size_minus_one: u8,
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(1);
    buf.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00]);
    buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    buf.push(0x5A);
    buf.extend_from_slice(&[0xF0, 0x00]);
    buf.push(0xFC);
    buf.push(0xFD);
    buf.push(0xF8);
    buf.push(0xF8);
    buf.extend_from_slice(&[0x00, 0x00]);
    buf.push((3 << 3) | length_size_minus_one);
    buf.push(3);
    for (nal_type, nals) in [(32u8, vps_list), (33, sps_list), (34, pps_list)] {
        buf.push(0x80 | nal_type);
        buf.extend_from_slice(&(nals.len() as u16).to_be_bytes());
        for nal in nals {
            buf.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            buf.extend_from_slice(nal);
        }
    }
    buf
}

/// テスト用: MP4 の最初の sample が持つ sample entry を取り出す
fn first_sample_entry(path: &Path) -> SampleEntry {
    let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
    let mut demuxer = Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    let sample = demuxer
        .next_sample()
        .expect("サンプルを読めること")
        .expect("サンプルがあること");
    sample
        .sample_entry
        .expect("最初の sample が sample entry を持つこと")
        .clone()
}

/// テスト用: 指定したトラックの最初の sample が持つ sample entry を取り出す
fn first_sample_entry_of(path: &Path, kind: TrackKind) -> SampleEntry {
    let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
    let mut demuxer = Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    demuxer.tracks().expect("トラック情報を取得できること");
    while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
        if sample.track.kind == kind {
            return sample
                .sample_entry
                .expect("対象トラックの最初の sample が sample entry を持つこと")
                .clone();
        }
    }
    panic!("対象トラックの sample があること");
}

/// テスト用: VP9 の sample entry を作る
fn vp09_entry() -> SampleEntry {
    use shiguredo_mp4::Uint;
    use shiguredo_mp4::boxes::{VisualSampleEntryFields, Vp09Box, VpccBox};

    let visual = VisualSampleEntryFields {
        data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
        width: 64,
        height: 48,
        horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
        vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
        frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
        compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
        depth: VisualSampleEntryFields::DEFAULT_DEPTH,
    };
    SampleEntry::Vp09(Vp09Box {
        visual,
        vpcc_box: VpccBox {
            profile: 0,
            level: 10,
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

/// テスト用: VP8 の sample entry を作る
fn vp8_entry() -> shiguredo_mp4::boxes::Vp08Box {
    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};

    build_vp08_box(&Vp8SampleEntryConfig {
        video_full_range_flag: false,
        colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_BT709,
        transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_BT709,
        matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_BT709,
        width: 64,
        height: 48,
    })
}

/// テスト用: AAC の sample entry を作る
fn aac_entry() -> SampleEntry {
    use shiguredo_mp4::bitstream::aac::{
        AudioObjectType, AudioSpecificConfig, ChannelConfiguration, Mp4aSampleEntryConfig,
        SamplingFrequency, build_mp4a_box,
    };

    let asc = AudioSpecificConfig {
        audio_object_type: AudioObjectType::AacLc,
        sampling_frequency: SamplingFrequency::from_hz(48_000)
            .expect("48 kHz は ASC で表現できること"),
        channel_configuration: ChannelConfiguration::Mono,
    };
    SampleEntry::Mp4a(
        build_mp4a_box(
            &asc,
            &Mp4aSampleEntryConfig {
                es_id: 1,
                buffer_size_db: 0,
                max_bitrate: 128_000,
                avg_bitrate: 128_000,
            },
        )
        .expect("mp4a の sample entry を組み立てられること"),
    )
}

/// テスト用の audio セットアップを返す
fn test_audio_setup() -> Setup {
    Setup {
        fragmented: false,
        pssh_boxes: Vec::new(),
        video: None,
        audio: Some(AudioSetup {
            sample_rate: 48_000,
            channels: 1,
            codec: "opus".to_string(),
            sample_entry: None,
        }),
    }
}

/// timestamp が None なら変換しない
#[test]
fn to_microseconds_returns_none_without_timestamp() {
    let mut timescale = None;
    assert_eq!(to_microseconds(&mut timescale, None, None), None);
}

/// timescale があればマイクロ秒へ変換し、以降は観測値を再利用する
#[test]
fn to_microseconds_uses_observed_timescale() {
    let mut timescale = None;
    assert_eq!(
        to_microseconds(&mut timescale, Some(48_000), Some(48_000)),
        Some(1_000_000),
        "timescale 48000 の 48000 は 1 秒"
    );
    assert_eq!(
        to_microseconds(&mut timescale, Some(960), None),
        Some(20_000),
        "timescale を持たないサンプルは直前に観測した値を使う"
    );
}

/// timescale を一度も観測していなければ epoch マイクロ秒として扱う
#[test]
fn to_microseconds_falls_back_to_epoch_microseconds() {
    let mut timescale = None;
    assert_eq!(
        to_microseconds(&mut timescale, Some(1_700_000_000_000_000), None),
        Some(1_700_000_000_000_000),
        "LOC-05 §2.3.1.1 の既定 (Unix エポックからのマイクロ秒)"
    );
}

/// timescale 0 は不正なため既定 (epoch マイクロ秒) にフォールバックする
#[test]
fn to_microseconds_ignores_zero_timescale() {
    let mut timescale = None;
    assert_eq!(
        to_microseconds(&mut timescale, Some(1_000), Some(0)),
        Some(1_000),
        "timescale 0 は観測値として採用しない"
    );
    assert_eq!(timescale, None, "timescale 0 では状態を更新しない");
}

/// 巨大な timestamp でも飽和して panic しない
#[test]
fn to_microseconds_saturates_on_huge_timestamp() {
    let mut timescale = Some(1);
    assert_eq!(
        to_microseconds(&mut timescale, Some(u64::MAX), Some(1)),
        Some(u64::MAX),
        "u64 に収まらない値は飽和する"
    );
}

/// 期待尺以内のギャップはそのまま尺になる
#[test]
fn content_duration_uses_gap_within_expected_duration() {
    assert_eq!(
        content_duration_us(Some(20_000), 0, 20_000, None, Duration::ZERO, false),
        Some(20_000),
        "期待尺と同じギャップは確定する"
    );
}

/// 期待尺を大きく超えるギャップは後続の到着を待つ (到着順の入れ替わり対策)
#[test]
fn content_duration_waits_for_far_successor() {
    assert_eq!(
        content_duration_us(Some(2_000_000), 0, 33_333, None, Duration::ZERO, false),
        None,
        "遠い未来のサンプルは後続とみなさない"
    );
    assert_eq!(
        content_duration_us(
            Some(2_000_000),
            0,
            33_333,
            None,
            REORDER_HOLD_DURATION,
            false
        ),
        Some(2_000_000),
        "保持時間を超えたら実際のギャップとして確定する"
    );
    assert_eq!(
        content_duration_us(Some(2_000_000), 0, 33_333, None, Duration::ZERO, true),
        Some(2_000_000),
        "終了時はギャップをそのまま使う"
    );
    // 期待尺の 1.5 倍の境界 (ちょうどは確定、1 マイクロ秒超は待つ)
    assert_eq!(
        content_duration_us(Some(30_000), 0, 20_000, None, Duration::ZERO, false),
        Some(30_000),
        "期待尺の 1.5 倍ちょうどは確定する"
    );
    assert_eq!(
        content_duration_us(Some(30_001), 0, 20_000, None, Duration::ZERO, false),
        None,
        "期待尺の 1.5 倍を 1 マイクロ秒超えたら待つ"
    );
}

/// 同一 timestamp と後続なしは直前の尺 (無ければ期待尺) を使う
#[test]
fn content_duration_reuses_last_duration() {
    assert_eq!(
        content_duration_us(Some(0), 0, 20_000, Some(20_000), Duration::ZERO, false),
        Some(20_000),
        "差分 0 は直前の尺を使う"
    );
    assert_eq!(
        content_duration_us(None, 0, 20_000, Some(20_000), Duration::ZERO, true),
        Some(20_000),
        "終了時は直前の尺を使う"
    );
    assert_eq!(
        content_duration_us(None, 0, 20_000, None, Duration::ZERO, false),
        None,
        "後続が無ければ終了時まで待つ"
    );
    assert_eq!(
        content_duration_us(None, 0, 20_000, None, REORDER_HOLD_DURATION, false),
        None,
        "後続が無い場合は保持時間を超えても停止区間を失わないよう待つ"
    );
}

/// 直前の尺が期待尺より長い場合は期待尺に丸める (ギャップの再利用を防ぐ)
#[test]
fn content_duration_clamps_reused_duration() {
    assert_eq!(
        content_duration_us(None, 0, 20_000, Some(5_000_000), Duration::ZERO, true),
        Some(20_000),
        "直前の尺がギャップで膨張していても最後のサンプルには使わない"
    );
}

/// AVCDecoderConfigurationRecord から SPS / PPS / 長さフィールド幅を取り出せる
#[test]
fn parse_avc_decoder_config_record_extracts_parameter_sets() {
    let nals = parse_annexb_nal_units(H264_SPS_PPS_ANNEXB).expect("Annex B をパースできること");
    let sps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Sps);
    let pps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Pps);
    let record = build_test_avc_record(&sps_list, &pps_list, 3);

    let parsed = parse_avc_decoder_config_record(&record).expect("レコードをパースできること");
    assert_eq!(
        parsed.length_size,
        LengthSize::FourBytes,
        "長さフィールド幅"
    );
    assert_eq!(parsed.sps_list, sps_list, "SPS リスト");
    assert_eq!(parsed.pps_list, pps_list, "PPS リスト");
}

/// 切り詰められた AVCDecoderConfigurationRecord はエラーになる
#[test]
fn parse_avc_decoder_config_record_rejects_truncated_input() {
    assert!(
        parse_avc_decoder_config_record(&[]).is_err(),
        "空入力はエラー"
    );
    // SPS の宣言長が実データを超える
    let mut record = vec![1, 0x64, 0x00, 0x1E, 0xFF, 0xE1];
    record.extend_from_slice(&[0xFF, 0xFF]);
    assert!(
        parse_avc_decoder_config_record(&record).is_err(),
        "SPS の切り詰めはエラー"
    );
}

/// AVCDecoderConfigurationRecord の不正なフィールドはエラーになる
#[test]
fn parse_avc_decoder_config_record_rejects_invalid_fields() {
    let mut wrong_version = build_test_avc_record(&[&[0x67, 0x00]], &[&[0x68, 0x00]], 3);
    wrong_version[0] = 2;
    assert!(
        parse_avc_decoder_config_record(&wrong_version).is_err(),
        "configurationVersion 2 はエラー"
    );
    // lengthSizeMinusOne = 2 は ISO/IEC 14496-15 で予約
    let reserved_length = build_test_avc_record(&[&[0x67, 0x00]], &[&[0x68, 0x00]], 2);
    assert!(
        parse_avc_decoder_config_record(&reserved_length).is_err(),
        "予約値の lengthSize はエラー"
    );
    let no_sps = build_test_avc_record(&[], &[&[0x68, 0x00]], 3);
    assert!(
        parse_avc_decoder_config_record(&no_sps).is_err(),
        "SPS が無ければエラー"
    );
    let no_pps = build_test_avc_record(&[&[0x67, 0x00]], &[], 3);
    assert!(
        parse_avc_decoder_config_record(&no_pps).is_err(),
        "PPS が無ければエラー"
    );
}

/// HEVCDecoderConfigurationRecord から VPS / SPS / PPS を取り出せる
#[test]
fn parse_hevc_decoder_config_record_extracts_parameter_sets() {
    let vps = [0x40u8, 0x01];
    let sps = [0x42u8, 0x01, 0x02];
    let pps = [0x44u8, 0x01];
    let record = build_test_hvcc_record(&[&vps], &[&sps], &[&pps], 3);

    let parsed = parse_hevc_decoder_config_record(&record).expect("レコードをパースできること");
    assert_eq!(
        parsed.length_size,
        LengthSize::FourBytes,
        "長さフィールド幅"
    );
    assert_eq!(parsed.vps_list, vec![vps.to_vec()], "VPS リスト");
    assert_eq!(parsed.sps_list, vec![sps.to_vec()], "SPS リスト");
    assert_eq!(parsed.pps_list, vec![pps.to_vec()], "PPS リスト");
}

/// PPS を欠く HEVCDecoderConfigurationRecord はエラーになる
#[test]
fn parse_hevc_decoder_config_record_requires_all_parameter_sets() {
    let vps = [0x40u8, 0x01];
    let sps = [0x42u8, 0x01];
    let record = build_test_hvcc_record(&[&vps], &[&sps], &[], 3);
    assert!(
        parse_hevc_decoder_config_record(&record).is_err(),
        "PPS が無ければエラー"
    );
}

/// 切り詰められた HEVCDecoderConfigurationRecord はエラーになる
#[test]
fn parse_hevc_decoder_config_record_rejects_truncated_input() {
    let vps = [0x40u8, 0x01];
    let sps = [0x42u8, 0x01];
    let pps = [0x44u8, 0x01];
    let record = build_test_hvcc_record(&[&vps], &[&sps], &[&pps], 3);
    assert!(
        parse_hevc_decoder_config_record(&record[..22]).is_err(),
        "ヘッダの切り詰めはエラー"
    );
    // array の個数を 4 に偽装してデータを欠けさせる
    let mut truncated = record.clone();
    truncated[22] = 4;
    assert!(
        parse_hevc_decoder_config_record(&truncated).is_err(),
        "array の切り詰めはエラー"
    );
}

/// OpusHead の値が dOps に写る
#[test]
fn build_audio_entry_uses_opus_head_values() {
    let head = OpusHead {
        channel_count: 1,
        pre_skip: 312,
        input_sample_rate: 48_000,
        output_gain: -512,
    };
    let entry = build_audio_entry(
        &audio_setup("opus", 48_000, 2),
        &AudioConfigState::Opus(head),
    )
    .expect("Opus の sample entry を構築できること");
    let SampleEntry::Opus(opus) = entry else {
        panic!("Opus sample entry になること");
    };
    assert_eq!(opus.audio.channelcount, 1, "チャンネル数 (Channel Count)");
    assert_eq!(opus.dops_box.output_channel_count, 1, "dOps のチャンネル数");
    assert_eq!(opus.dops_box.pre_skip, 312, "Pre-skip (事前スキップ)");
    assert_eq!(
        opus.dops_box.input_sample_rate, 48_000,
        "入力サンプルレート"
    );
    assert_eq!(opus.dops_box.output_gain, -512, "出力ゲイン");
}

/// OpusHead が無ければ catalog の値を使う
#[test]
fn build_audio_entry_falls_back_to_catalog_values() {
    let entry = build_audio_entry(&audio_setup("opus", 48_000, 2), &AudioConfigState::None)
        .expect("catalog の値から Opus の sample entry を構築できること");
    let SampleEntry::Opus(opus) = entry else {
        panic!("Opus sample entry になること");
    };
    assert_eq!(opus.audio.channelcount, 2, "catalog のチャンネル数");
    assert_eq!(opus.dops_box.pre_skip, 0, "Pre-skip は 0");
    assert_eq!(
        opus.dops_box.input_sample_rate, 48_000,
        "Input Sample Rate は catalog の値"
    );
    assert_eq!(opus.dops_box.output_gain, 0, "Output Gain は 0");
}

/// OpusHead のチャンネル数が未対応なら catalog の値にフォールバックする
#[test]
fn build_audio_entry_falls_back_on_unsupported_opus_channels() {
    let head = OpusHead {
        channel_count: 3,
        pre_skip: 0,
        input_sample_rate: 48_000,
        output_gain: 0,
    };
    let entry = build_audio_entry(
        &audio_setup("opus", 48_000, 2),
        &AudioConfigState::Opus(head),
    )
    .expect("Opus の sample entry を構築できること");
    let SampleEntry::Opus(opus) = entry else {
        panic!("Opus sample entry になること");
    };
    assert_eq!(
        opus.audio.channelcount, 2,
        "未対応の Channel Count は catalog の値を使う"
    );
}

/// AV1 の config OBUs から av01 sample entry を構築できる
#[test]
fn build_video_entry_builds_av01_box() {
    let entry = build_video_entry(
        &video_setup("av01.0.08M.08", 640, 360),
        Some(AV1_CONFIG_OBUS),
        &[],
    )
    .expect("av01 を構築できること");
    let SampleEntry::Av01(av01) = entry else {
        panic!("Av01 sample entry になること");
    };
    assert_eq!(
        av01.av1c_box.config_obus, AV1_CONFIG_OBUS,
        "config OBUs が保持されること"
    );
    assert!(
        av01.visual.width > 0 && av01.visual.height > 0,
        "Sequence Header から解像度が導出されること"
    );
}

/// H.264 の avcC から avc1 sample entry を構築できる
#[test]
fn build_video_entry_builds_avc1_box() {
    let nals = parse_annexb_nal_units(H264_SPS_PPS_ANNEXB).expect("Annex B をパースできること");
    let sps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Sps);
    let pps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Pps);
    let record = build_test_avc_record(&sps_list, &pps_list, 3);

    let entry = build_video_entry(&video_setup("avc1.64001E", 640, 360), Some(&record), &[])
        .expect("avc1 を構築できること");
    let SampleEntry::Avc1(avc1) = entry else {
        panic!("Avc1 sample entry になること");
    };
    assert_eq!(avc1.avcc_box.sps_list, sps_list, "SPS リスト");
    assert_eq!(avc1.avcc_box.pps_list, pps_list, "PPS リスト");
    assert_eq!(
        avc1.visual.width, 640,
        "SPS から解像度が導出されること (fixture は 640x360)"
    );
}

/// H.265 の hvcC から hvc1 / hev1 sample entry を構築できる
#[test]
fn build_video_entry_builds_hvc_boxes() {
    let record = build_test_hvcc_record(&[H265_VPS], &[H265_SPS], &[H265_PPS], 3);

    let entry = build_video_entry(
        &video_setup("hvc1.1.6.L93.B0", 640, 360),
        Some(&record),
        &[],
    )
    .expect("hvc1 を構築できること");
    let SampleEntry::Hvc1(hvc1) = entry else {
        panic!("Hvc1 sample entry になること");
    };
    assert_eq!(
        hvc1.hvcc_box.nalu_arrays.len(),
        3,
        "VPS / SPS / PPS の 3 配列"
    );
    assert!(
        hvc1.visual.width > 0 && hvc1.visual.height > 0,
        "SPS から解像度が導出されること"
    );

    let entry = build_video_entry(
        &video_setup("hev1.1.6.L93.B0", 640, 360),
        Some(&record),
        &[],
    )
    .expect("hev1 を構築できること");
    let SampleEntry::Hev1(hev1) = entry else {
        panic!("Hev1 sample entry になること");
    };
    assert!(
        hev1.visual.width > 0 && hev1.visual.height > 0,
        "SPS から解像度が導出されること"
    );
}

/// 小数の framerate を保持し、期待尺を丸めて計算すること
#[test]
fn expected_duration_keeps_fractional_fps() {
    let path = temp_path("fractional-fps");
    let writer = Writer::new(
        path,
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(VideoSetup {
                codec: "av01.0.08M.08".to_string(),
                fps: 29.97,
                width: 640,
                height: 360,
                sample_entry: None,
            }),
            audio: None,
        },
    );
    assert_eq!(
        writer.expected_duration_us(TrackId::Video),
        33_367,
        "29.97 fps の期待尺を f64 のまま計算すること"
    );
}

/// 未対応の video codec はエラーになる
///
/// VP8 / VP9 は録画に対応したため、未対応の例には別の codec 文字列を使う。
#[test]
fn build_video_entry_rejects_unsupported_codec() {
    assert!(
        build_video_entry(&video_setup("mp4v.20.9", 320, 240), None, &[0x00]).is_err(),
        "未対応 codec はエラー"
    );
}

/// VP8 の sample entry は catalog の幅・高さと固定の vpcC を持つ
///
/// VP8 のキーフレームヘッダー (RFC 6386 §9.1) から色特性は得られないため、色特性は
/// Unspecified になる。profile / level / bit depth / chroma_subsampling は VP Codec ISO
/// Media File Format Binding の VP8 の固定値になる。
#[test]
fn build_video_entry_builds_vp08_box() {
    // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
    let entry = build_video_entry(&video_setup("vp8", 640, 360), None, VP8_KEYFRAME)
        .expect("VP8 の sample entry を構築できること");
    let SampleEntry::Vp08(vp08) = entry else {
        panic!("Vp08 sample entry になること");
    };
    assert_eq!(vp08.vpcc_box.profile, 0, "VP8 の profile は 0");
    assert_eq!(vp08.vpcc_box.level, 0, "VP8 の level は 0 (Undefined)");
    assert_eq!(vp08.vpcc_box.bit_depth.get(), 8, "bit depth は 8");
    assert_eq!(
        vp08.vpcc_box.chroma_subsampling.get(),
        1,
        "chroma_subsampling は 4:2:0 colocated"
    );
    assert_eq!(
        vp08.vpcc_box.video_full_range_flag.get(),
        0,
        "video_full_range_flag は false"
    );
    assert_eq!(
        vp08.vpcc_box.colour_primaries,
        Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
        "色特性は Unspecified"
    );
    assert_eq!(vp08.visual.width, 640, "catalog の幅を使うこと");
    assert_eq!(vp08.visual.height, 360, "catalog の高さを使うこと");
}

/// VP9 の sample entry はキーフレームの uncompressed header と catalog の寸法から作る
///
/// profile / bit depth / chroma_subsampling / video_full_range_flag は
/// VP9 Bitstream and Decoding Process Specification §6.2 の uncompressed header から写し、
/// level は単一のキーフレームから確定できないため Undefined (0) になる。
#[test]
fn build_video_entry_builds_vp09_box() {
    let header = shiguredo_mp4::bitstream::vp9::parse_frame_header(VP9_KEYFRAME)
        .expect("テストデータの VP9 キーフレームを解析できること");
    // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
    let entry = build_video_entry(&video_setup("vp09.00.40.08", 640, 360), None, VP9_KEYFRAME)
        .expect("VP9 の sample entry を構築できること");
    let SampleEntry::Vp09(vp09) = entry else {
        panic!("Vp09 sample entry になること");
    };
    assert_eq!(vp09.vpcc_box.profile, header.profile, "profile");
    assert_eq!(vp09.vpcc_box.level, 0, "level は Undefined (0)");
    assert_eq!(vp09.vpcc_box.bit_depth.get(), header.bit_depth, "bit depth");
    let expected_chroma = match (header.subsampling_x, header.subsampling_y) {
        (1, 1) => 1,
        (1, 0) => 2,
        (0, 0) => 3,
        _ => panic!("VP9 の 4:4:0 は vpcC で表せないこと"),
    };
    assert_eq!(
        vp09.vpcc_box.chroma_subsampling.get(),
        expected_chroma,
        "chroma_subsampling"
    );
    assert_eq!(
        vp09.vpcc_box.video_full_range_flag.get(),
        header.color_range,
        "video_full_range_flag"
    );
    assert_eq!(vp09.visual.width, 640, "catalog の幅を使うこと");
    assert_eq!(vp09.visual.height, 360, "catalog の高さを使うこと");
}

/// 幅・高さが 0 または 16 ビットに収まらない場合はエラーになる
///
/// Visual Sample Entry の幅・高さは 16 ビットである (ISO/IEC 14496-12 §12.1.3)。
#[test]
fn build_video_entry_rejects_unusable_dimensions() {
    for (width, height) in [(0, 240), (320, 0), (70_000, 240), (320, 70_000)] {
        assert!(
            build_video_entry(&video_setup("vp8", width, height), None, VP8_KEYFRAME).is_err(),
            "使えない幅・高さはエラーになること: {width}x{height}"
        );
    }
}

/// VP8 の映像を Video Config なしで録画できる
#[test]
fn recorder_writes_vp08_sample_entry() {
    let path = temp_path("vp08-entry");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
            video: Some(video_setup("vp8", 640, 360)),
            audio: None,
        },
    )
    .expect("録画を開始できること");
    recorder.sender().video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: None,
        data: VP8_KEYFRAME.to_vec().into(),
    });
    recorder.finish().expect("MP4 を finalize できること");

    let entry = first_sample_entry_of(&path, TrackKind::Video);
    let SampleEntry::Vp08(vp08) = entry else {
        panic!("VP8 の sample entry が書かれること");
    };
    assert_eq!(vp08.vpcc_box.profile, 0, "profile 0");
    assert_eq!(vp08.vpcc_box.level, 0, "level 0");
    assert_eq!(vp08.vpcc_box.bit_depth.get(), 8, "bit depth 8");
    assert_eq!(
        vp08.vpcc_box.chroma_subsampling.get(),
        1,
        "chroma_subsampling 1"
    );
    assert_eq!(vp08.visual.width, 640, "catalog の幅を使うこと");
    assert_eq!(vp08.visual.height, 360, "catalog の高さを使うこと");
    std::fs::remove_file(&path).ok();
}

/// mixed time base でも AV1 の Video Config を最初のキーフレームから保つこと
///
/// Video Config は先頭のサンプルにしか付かない。録画の基準時刻より前の delta が先に
/// flush されても、sample entry は最初に受け入れたキーフレームの Video Config から
/// 構築する必要がある。
#[test]
fn recorder_keeps_the_av1_config_from_the_first_keyframe_with_mixed_time_base() {
    let path = temp_path("av1-mixed-time-base");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("av01.0.08M.08", 640, 360)),
            audio: None,
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    sender.video(VideoSample {
        timestamp: Some(90_000_000),
        timescale: Some(1_000_000),
        keyframe: true,
        config: Some(AV1_CONFIG_OBUS.to_vec()),
        data: vec![0x11; 4].into(),
    });
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: false,
        config: None,
        data: vec![0x22; 4].into(),
    });
    recorder.finish().expect("MP4 を finalize できること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 1, "映像トラックが作られること");
    assert_eq!(samples.len(), 2, "2 sample が書き出されること");
    let entry = first_sample_entry_of(&path, TrackKind::Video);
    let SampleEntry::Av01(av01) = entry else {
        panic!("av01 の sample entry が書かれること");
    };
    assert_eq!(
        av01.av1c_box.config_obus, AV1_CONFIG_OBUS,
        "キーフレームの Video Config を使うこと"
    );
    std::fs::remove_file(&path).ok();
}

/// VP9 の映像を Video Config なしで録画できる
#[test]
fn recorder_writes_vp09_sample_entry() {
    let path = temp_path("vp09-entry");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
            video: Some(video_setup("vp09.00.40.08", 640, 360)),
            audio: None,
        },
    )
    .expect("録画を開始できること");
    recorder.sender().video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: None,
        data: VP9_KEYFRAME.to_vec().into(),
    });
    recorder.finish().expect("MP4 を finalize できること");

    let header = shiguredo_mp4::bitstream::vp9::parse_frame_header(VP9_KEYFRAME)
        .expect("テストデータの VP9 キーフレームを解析できること");
    let entry = first_sample_entry_of(&path, TrackKind::Video);
    let SampleEntry::Vp09(vp09) = entry else {
        panic!("VP9 の sample entry が書かれること");
    };
    assert_eq!(vp09.vpcc_box.profile, header.profile, "keyframe の profile");
    assert_eq!(vp09.vpcc_box.level, 0, "level は Undefined (0)");
    assert_eq!(
        vp09.vpcc_box.bit_depth.get(),
        header.bit_depth,
        "keyframe の bit depth"
    );
    assert_eq!(
        vp09.vpcc_box.video_full_range_flag.get(),
        header.color_range,
        "keyframe の video_full_range_flag"
    );
    let expected_chroma = match (header.subsampling_x, header.subsampling_y) {
        (1, 1) => 1,
        (1, 0) => 2,
        (0, 0) => 3,
        _ => panic!("VP9 の 4:4:0 は vpcC で表せないこと"),
    };
    assert_eq!(
        vp09.vpcc_box.chroma_subsampling.get(),
        expected_chroma,
        "keyframe の chroma_subsampling"
    );
    // 幅・高さは catalog の値を使う (キーフレームの寸法ではない)
    assert_eq!(vp09.visual.width, 640, "catalog の幅を使うこと");
    assert_eq!(vp09.visual.height, 360, "catalog の高さを使うこと");
    std::fs::remove_file(&path).ok();
}

/// Video Config を持たない VP8 の映像と Opus の音声を同時に録画できる
///
/// 映像のキーフレームを待つ間に音声が録画されない状態にならないこと (音声は映像の
/// 開始後に破棄されずに書かれること) も確かめる。
#[test]
fn recorder_records_vp8_video_and_opus_audio_without_video_config() {
    let path = temp_path("vp8-opus");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("vp8", 320, 240)),
            audio: Some(audio_setup("opus", 48_000, 1)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: None,
        data: VP8_KEYFRAME.to_vec().into(),
    });
    for timestamp in [0u64, 20_000] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 2, "映像と音声の 2 トラックを録画すること");
    assert_eq!(
        samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .count(),
        2,
        "音声のサンプルが録画されること"
    );
    assert!(
        matches!(
            first_sample_entry_of(&path, TrackKind::Video),
            SampleEntry::Vp08(_)
        ),
        "VP8 の sample entry が書かれること"
    );
    assert!(
        matches!(
            first_sample_entry_of(&path, TrackKind::Audio),
            SampleEntry::Opus(_)
        ),
        "Opus の sample entry が書かれること"
    );
    std::fs::remove_file(&path).ok();
}

/// Video Config を持たない VP9 の映像と Audio Config を持たない AAC-LC の音声を
/// 同時に録画できる
///
/// どちらの sample entry も最初のキーフレーム (映像) と catalog の値 (音声) から作れる
/// ため、映像の開始待ちで音声が録画されない状態にならないこと。
#[test]
fn recorder_records_vp9_video_and_aac_audio_without_configs() {
    let path = temp_path("vp9-aac");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("vp09.00.40.08", 320, 240)),
            audio: Some(audio_setup("mp4a.40.2", 48_000, 1)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: None,
        data: VP9_KEYFRAME.to_vec().into(),
    });
    for timestamp in [0u64, 960] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 2, "映像と音声の 2 トラックを録画すること");
    assert_eq!(
        samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .count(),
        2,
        "音声のサンプルが録画されること"
    );
    assert!(
        matches!(
            first_sample_entry_of(&path, TrackKind::Video),
            SampleEntry::Vp09(_)
        ),
        "VP9 の sample entry が書かれること"
    );
    assert!(
        matches!(
            first_sample_entry_of(&path, TrackKind::Audio),
            SampleEntry::Mp4a(_)
        ),
        "AAC-LC の sample entry が書かれること"
    );
    std::fs::remove_file(&path).ok();
}

/// 音声が映像のキーフレームより先に届いても、キーフレーム到着後の音声を録画できる
///
/// 映像の録画開始 (最初のキーフレーム) を待つ間の音声は、映像とタイムラインを揃えるため
/// 破棄する。キーフレームの到着後に届いた音声は破棄されず、映像と同時に録画できること。
#[test]
fn recorder_records_audio_that_arrives_before_the_video_keyframe() {
    let path = temp_path("audio-first");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("vp09.00.40.08", 640, 360)),
            audio: Some(audio_setup("opus", 48_000, 1)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    // 映像のキーフレームより前の音声は破棄される
    for timestamp in [0u64, 960] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 16].into(),
        });
    }
    // キーフレームが届いて映像の録画が始まる
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: None,
        data: VP9_KEYFRAME.to_vec().into(),
    });
    // キーフレーム到着後の音声は映像と一緒に録画される
    for timestamp in [1_920u64, 2_880, 3_840] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xBB; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 2, "映像と音声の 2 トラックを録画すること");
    assert_eq!(
        samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .count(),
        3,
        "キーフレーム到着後の音声が録画されること"
    );
    assert!(
        matches!(
            first_sample_entry_of(&path, TrackKind::Video),
            SampleEntry::Vp09(_)
        ),
        "VP9 の sample entry が書かれること"
    );
    std::fs::remove_file(&path).ok();
}

/// 基準時刻より 60 秒以上前の delta が先に書き出されても VP9 の entry は keyframe から作る
///
/// `MAX_TRACK_START_OFFSET_US` を超える差は受理されるため、flush の順序に依ると最初の
/// 映像サンプルが delta になりうる。sample entry は最初に受け入れたキーフレームの payload
/// から構築されること。
#[test]
fn recorder_builds_vp09_entry_from_the_first_keyframe_with_mixed_time_base() {
    let path = temp_path("vp09-mixed-time-base");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("vp09.00.40.08", 320, 240)),
            audio: None,
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    // キーフレーム (録画の基準時刻) を先に受け入れる
    sender.video(VideoSample {
        timestamp: Some(90_000_000),
        timescale: Some(1_000_000),
        keyframe: true,
        config: None,
        data: VP9_KEYFRAME.to_vec().into(),
    });
    // 基準時刻より 90 秒前の delta は破棄されずに受理され、先に flush されうる
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: false,
        config: None,
        data: vec![0x00; 8].into(),
    });
    recorder.finish().expect("MP4 を finalize できること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 1, "映像トラックが作られること");
    assert_eq!(samples.len(), 2, "2 sample が書き出されること");
    assert_eq!(
        samples[0].1, 0,
        "delta が先に書かれること (mixed time base の並べ替え)"
    );
    let header = shiguredo_mp4::bitstream::vp9::parse_frame_header(VP9_KEYFRAME)
        .expect("テストデータの VP9 キーフレームを解析できること");
    let entry = first_sample_entry_of(&path, TrackKind::Video);
    let SampleEntry::Vp09(vp09) = entry else {
        panic!("VP9 の sample entry が書かれること");
    };
    assert_eq!(
        vp09.vpcc_box.profile, header.profile,
        "先に flush された delta ではなくキーフレームの profile を使うこと"
    );
    assert_eq!(
        vp09.vpcc_box.bit_depth.get(),
        header.bit_depth,
        "先に flush された delta ではなくキーフレームの bit depth を使うこと"
    );
    std::fs::remove_file(&path).ok();
}

/// Audio Config を持たない音声でも catalog から mp4a の entry を作って録画できる
///
/// `mp4a.40.2` は AAC-LC が確定しているため、catalog の samplerate / channelConfig から
/// AudioSpecificConfig を合成できる (RFC 6381 §3.3)。
#[test]
fn recorder_writes_mp4a_entry_from_catalog_values() {
    let path = temp_path("mp4a-catalog");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(audio_setup("mp4a.40.2", 48_000, 1)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    for timestamp in [0u64, 960] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    let entry = first_sample_entry_of(&path, TrackKind::Audio);
    let SampleEntry::Mp4a(mp4a) = entry else {
        panic!("mp4a の sample entry が書かれること");
    };
    assert_eq!(mp4a.audio.channelcount, 1, "catalog の 1 チャンネル");
    assert_eq!(mp4a.audio.samplerate.integer, 48_000, "catalog の 48 kHz");
    let asc = mp4a
        .esds_box
        .es
        .dec_config_descr
        .dec_specific_info
        .as_ref()
        .expect("DecoderSpecificInfo を持つこと");
    assert_eq!(
        asc.payload, AAC_LC_48K_MONO_ASC,
        "catalog から合成した AAC-LC の ASC が DecoderSpecificInfo に入ること"
    );
    std::fs::remove_file(&path).ok();
}

/// Audio Config の ASC を sample entry の正とする
///
/// ASC のサンプリング周波数・チャンネル数が catalog と食い違っても、録画の sample entry は
/// ASC から作り、警告メッセージは `aac_audio_config_mismatch_warnings` が返す。
#[test]
fn recorder_writes_mp4a_entry_from_audio_config() {
    let path = temp_path("mp4a-asc");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(audio_setup("mp4a.40.2", 44_100, 2)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    for (index, timestamp) in [0u64, 960].into_iter().enumerate() {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: if index == 0 {
                AudioConfigState::Aac(
                    parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
                        .expect("テストデータの ASC を解析できること"),
                )
            } else {
                AudioConfigState::None
            },
            data: vec![0xAA; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    let entry = first_sample_entry_of(&path, TrackKind::Audio);
    let SampleEntry::Mp4a(mp4a) = entry else {
        panic!("mp4a の sample entry が書かれること");
    };
    assert_eq!(
        mp4a.audio.channelcount, 1,
        "catalog の 2 ではなく ASC の 1 チャンネルになること"
    );
    assert_eq!(
        mp4a.audio.samplerate.integer, 48_000,
        "catalog の 44.1 kHz ではなく ASC の 48 kHz になること"
    );
    let asc = mp4a
        .esds_box
        .es
        .dec_config_descr
        .dec_specific_info
        .as_ref()
        .expect("DecoderSpecificInfo を持つこと");
    assert_eq!(
        asc.payload,
        shiguredo_mp4::bitstream::aac::encode_audio_specific_config(
            &parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
                .expect("テストデータの ASC を解析できること")
        ),
        "ASC の正規形が DecoderSpecificInfo に入ること"
    );
    std::fs::remove_file(&path).ok();
}

/// 映像の開始待ちで破棄した音声の ASC も sample entry に使われる
#[test]
fn recorder_keeps_aac_config_from_dropped_audio() {
    let path = temp_path("aac-config-retained");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("av01.0.08M.08", 640, 360)),
            // ASC は 48 kHz モノラル、catalog は 44.1 kHz ステレオである
            audio: Some(audio_setup("mp4a.40.2", 44_100, 2)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    // 映像のキーフレームより前の音声 (ASC 付き) は破棄されるが、設定は保持される
    sender.audio(AudioSample {
        timestamp: Some(0),
        timescale: Some(48_000),
        config: AudioConfigState::Aac(
            parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
                .expect("テストデータの ASC を解析できること"),
        ),
        data: vec![0xAA; 16].into(),
    });
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: Some(AV1_CONFIG_OBUS.to_vec()),
        data: vec![0x11; 4].into(),
    });
    for timestamp in [960u64, 1_920] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xBB; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    // 破棄された先頭の音声は書かれず、後続の 2 sample だけが残る
    let (_, samples) = read_samples(&path);
    let audio_samples = samples
        .iter()
        .filter(|(kind, _, _)| *kind == TrackKind::Audio)
        .count();
    assert_eq!(audio_samples, 2, "破棄された先頭の音声を書かないこと");
    let entry = first_sample_entry_of(&path, TrackKind::Audio);
    let SampleEntry::Mp4a(mp4a) = entry else {
        panic!("mp4a の sample entry が書かれること");
    };
    assert_eq!(
        mp4a.audio.channelcount, 1,
        "破棄した音声が運んだ ASC の 1 チャンネルになること"
    );
    assert_eq!(
        mp4a.audio.samplerate.integer, 48_000,
        "破棄した音声が運んだ ASC の 48 kHz になること"
    );
    std::fs::remove_file(&path).ok();
}

/// ASC の解析に失敗したら音声の録画を止め、映像の録画は続ける
///
/// 解析失敗の警告は録画器が track の録画を止めるときに 1 回だけ出す
/// (`Writer::try_flush`)。entry 構築の失敗後は `EntryState::Failed` になり、以後の
/// 音声サンプルは受理しない。
#[test]
fn recorder_stops_audio_after_an_invalid_aac_config() {
    let path = temp_path("aac-invalid");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: Some(video_setup("av01.0.08M.08", 640, 360)),
            audio: Some(audio_setup("mp4a.40.2", 48_000, 1)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    sender.video(VideoSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        keyframe: true,
        config: Some(AV1_CONFIG_OBUS.to_vec()),
        data: vec![0x11; 4].into(),
    });
    // 解析できない Audio Config は Invalid として渡る
    sender.audio(AudioSample {
        timestamp: Some(0),
        timescale: Some(48_000),
        config: AudioConfigState::Invalid,
        data: vec![0xAA; 16].into(),
    });
    for timestamp in [960u64, 1_920] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xBB; 16].into(),
        });
    }
    recorder.finish().expect("MP4 を finalize できること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 1, "音声トラックは作られないこと");
    assert!(
        samples.iter().all(|(kind, _, _)| *kind == TrackKind::Video),
        "映像の録画は続くこと"
    );
    std::fs::remove_file(&path).ok();
}

/// bare `mp4a` で Audio Config が無ければ音声を録画しない
///
/// bare `mp4a` は AAC-LC を特定しない (RFC 6381 §3.3) ため、Audio Config が AAC-LC と
/// 解析できた場合だけ録画する。
#[test]
fn recorder_does_not_record_bare_mp4a_without_an_audio_config() {
    let path = temp_path("mp4a-bare");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(audio_setup("mp4a", 48_000, 1)),
        },
    )
    .expect("録画を開始できること");
    let sender = recorder.sender();
    for timestamp in [0u64, 960] {
        sender.audio(AudioSample {
            timestamp: Some(timestamp),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 16].into(),
        });
    }
    recorder.finish().expect("finalize に成功すること");
    assert!(
        !path.exists(),
        "録画する sample が無いためファイルを作らないこと"
    );
}

/// ASC と catalog の samplerate / channelConfig の不一致を警告メッセージにする
#[test]
fn aac_audio_config_mismatch_warnings_reports_differences() {
    let asc = parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
        .expect("テストデータの ASC を解析できること");
    assert!(
        aac_audio_config_mismatch_warnings(&asc, 48_000, 1).is_empty(),
        "整合する場合は警告が 0 件であること"
    );
    let warnings = aac_audio_config_mismatch_warnings(&asc, 44_100, 2);
    assert_eq!(
        warnings.len(),
        2,
        "サンプリング周波数とチャンネル数の両方の不一致で警告が 2 件であること"
    );
    assert!(
        warnings[0].contains("48000")
            && warnings[0].contains("44100")
            && warnings[0].contains("playback continues with the catalog value"),
        "警告に ASC と catalog の両方の値と再生非影響の旨が含まれること: {}",
        warnings[0],
    );
    assert!(
        warnings[1].contains("channel configuration 1") && warnings[1].contains("channelConfig 2"),
        "警告に ASC と catalog のチャンネル数が含まれること: {}",
        warnings[1],
    );
}

/// 録画できる音声 codec の判定
///
/// Opus と AAC-LC (`mp4a.40.2`)、および ASC を見て判定する bare `mp4a` が対象になる。
/// AAC-LC 以外の `mp4a.*` は対象外である。
#[test]
fn is_recordable_audio_codec_accepts_opus_and_aac_lc() {
    for codec in ["opus", "mp4a", "mp4a.40.2"] {
        assert!(
            is_recordable_audio_codec(codec),
            "録画対象の codec であること: {codec}"
        );
    }
    for codec in ["mp4a.40.5", "mp4a.40.29", "aac", "unknown"] {
        assert!(
            !is_recordable_audio_codec(codec),
            "録画対象外の codec であること: {codec}"
        );
    }
}

/// Audio Config の解釈は「未観測」と「解析失敗」を区別する
#[test]
fn parse_audio_config_distinguishes_missing_and_invalid() {
    assert_eq!(
        parse_audio_config(AudioCodecKind::Opus, None),
        AudioConfigState::None,
        "Audio Config が無い場合は未観測"
    );
    assert_eq!(
        parse_audio_config(AudioCodecKind::Opus, Some(&[0x00])),
        AudioConfigState::Invalid,
        "OpusHead として解析できない場合は Invalid"
    );
    assert!(
        matches!(
            parse_audio_config(AudioCodecKind::Aac, Some(AAC_LC_48K_MONO_ASC)),
            AudioConfigState::Aac(_)
        ),
        "AAC-LC の ASC は解析できること"
    );
    assert_eq!(
        parse_audio_config(AudioCodecKind::Aac, Some(&[0x11])),
        AudioConfigState::Invalid,
        "切り詰められた ASC は Invalid"
    );
    assert_eq!(
        parse_audio_config(AudioCodecKind::Other, Some(&[0x00])),
        AudioConfigState::Invalid,
        "録画対象外の codec の Audio Config は解釈しない"
    );
}

/// 音声の期待尺は Opus が 20 ms、AAC-LC が 1024 / sample rate になる
#[test]
fn expected_duration_uses_the_aac_lc_frame_length() {
    let setup = |codec: &str, sample_rate: u32| Setup {
        fragmented: false,
        pssh_boxes: Vec::new(),
        video: None,
        audio: Some(audio_setup(codec, sample_rate, 1)),
    };
    let opus = Writer::new(temp_path("opus-duration"), setup("opus", 48_000));
    assert_eq!(
        opus.expected_duration_us(TrackId::Audio),
        20_000,
        "Opus は 20 ms"
    );
    let aac = Writer::new(temp_path("aac-duration"), setup("mp4a.40.2", 48_000));
    assert_eq!(
        aac.expected_duration_us(TrackId::Audio),
        1_024u64 * 1_000_000 / 48_000,
        "AAC-LC は 1024 / sample rate"
    );
    let aac_zero = Writer::new(temp_path("aac-duration-zero"), setup("mp4a.40.2", 0));
    assert_eq!(
        aac_zero.expected_duration_us(TrackId::Audio),
        20_000,
        "sample rate 0 ではゼロ除算せず 20 ms にフォールバックする"
    );
}

/// bare `mp4a` は ASC が AAC-LC と解析できた場合だけ entry を作る
#[test]
fn build_audio_entry_requires_aac_lc_for_bare_mp4a() {
    let asc = parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
        .expect("テストデータの ASC を解析できること");
    let bare = audio_setup("mp4a", 48_000, 1);
    let error = build_audio_entry(&bare, &AudioConfigState::None)
        .expect_err("ASC が無い bare mp4a は録画しないこと");
    assert!(
        error
            .to_string()
            .contains("no Audio Config (AudioSpecificConfig) for mp4a"),
        "ASC が無い理由を英語で示すこと: {error}"
    );
    let error = build_audio_entry(&bare, &AudioConfigState::Invalid)
        .expect_err("ASC が不正な bare mp4a は録画しないこと");
    assert!(
        error
            .to_string()
            .contains("Audio Config (AudioSpecificConfig) cannot be parsed"),
        "ASC が解析できない理由を英語で示すこと: {error}"
    );
    assert!(
        build_audio_entry(&bare, &AudioConfigState::Aac(asc.clone())).is_ok(),
        "ASC が AAC-LC と解析できた bare mp4a は録画できること"
    );
    let lc = audio_setup("mp4a.40.2", 48_000, 1);
    assert!(
        build_audio_entry(&lc, &AudioConfigState::None).is_ok(),
        "mp4a.40.2 は catalog から ASC を合成できること"
    );
    let error = build_audio_entry(&lc, &AudioConfigState::Invalid)
        .expect_err("mp4a.40.2 でも ASC が不正なら録画しないこと");
    assert!(
        error
            .to_string()
            .contains("Audio Config (AudioSpecificConfig) cannot be parsed"),
        "ASC が解析できない理由を英語で示すこと: {error}"
    );
    let other = audio_setup("mp4a.40.5", 48_000, 1);
    let error = build_audio_entry(&other, &AudioConfigState::Aac(asc))
        .expect_err("AAC-LC 以外の object type は録画しないこと");
    assert!(
        error
            .to_string()
            .contains("unsupported audio codec for MP4 recording: mp4a.40.5"),
        "録画対象外の codec である理由を英語で示すこと: {error}"
    );
    assert!(
        matches!(
            build_audio_entry(&audio_setup("opus", 48_000, 1), &AudioConfigState::Invalid),
            Ok(SampleEntry::Opus(_))
        ),
        "Opus は解析に失敗しても catalog の値で dOps を構築すること"
    );
}

/// video のキーフレームが来るまでファイルを作らない
#[test]
fn recorder_does_not_create_file_without_video_keyframe() {
    let path = temp_path("no-keyframe");
    {
        let mut writer = Writer::new(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: None,
            },
        );
        // キーフレームでないサンプルは録画を開始しない
        writer.handle_video(VideoSample {
            timestamp: Some(0),
            timescale: Some(90_000),
            keyframe: false,
            config: None,
            data: vec![0x33; 4].into(),
        });
        writer.finish().expect("finalize に成功すること");
    }
    assert!(
        !path.exists(),
        "キーフレームが無ければファイルを作らないこと"
    );
}

/// audio のみの録画で到着順が前後しても timestamp 昇順に書き出される
#[test]
fn recorder_writes_audio_samples_in_timestamp_order() {
    let path = temp_path("audio-order");
    {
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        // 意図的に到着順を入れ替える (960 -> 0 -> 1920)
        for timestamp in [960u64, 0, 1920] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 1, "audio トラックのみ");
    assert_eq!(
        samples,
        vec![
            (TrackKind::Audio, 0, 20_000),
            (TrackKind::Audio, 20_000, 20_000),
            (TrackKind::Audio, 40_000, 20_000),
        ],
        "到着順ではなく timestamp 昇順で書き出されること"
    );
    std::fs::remove_file(&path).ok();
}

/// 遠い未来のサンプルが先着しても duration が膨張しない
///
/// 後続 GOP のキーフレームが中間サンプルより先に到着する状況を模す。
#[test]
fn recorder_does_not_inflate_duration_for_far_successor() {
    let path = temp_path("far-successor");
    {
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        // 0 -> 2 秒 -> 20 ms の順で到着する
        for timestamp in [0u64, 2_000_000, 20_000] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (_, samples) = read_samples(&path);
    assert_eq!(
        samples,
        vec![
            (TrackKind::Audio, 0, 20_000),
            (TrackKind::Audio, 20_000, 1_980_000),
            (TrackKind::Audio, 2_000_000, 20_000),
        ],
        "遅れて届いたサンプルでタイムラインが膨張しないこと"
    );
    std::fs::remove_file(&path).ok();
}

/// 同一 timestamp のサンプルを 2 件とも書き出せる
#[test]
fn recorder_writes_duplicate_timestamps() {
    let path = temp_path("duplicate-timestamps");
    {
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        for timestamp in [0u64, 0, 960] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (_, samples) = read_samples(&path);
    assert_eq!(
        samples,
        vec![
            (TrackKind::Audio, 0, 20_000),
            (TrackKind::Audio, 20_000, 20_000),
            (TrackKind::Audio, 40_000, 20_000),
        ],
        "同一 timestamp で停止せず、直前の尺で書き出されること"
    );
    std::fs::remove_file(&path).ok();
}

/// 書き出し済みの時刻以前に到着したサンプルは破棄される
#[test]
fn recorder_discards_samples_written_after_timeline() {
    let path = temp_path("late-arrival");
    {
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        // 0 / 20 ms / 40 ms を順に受け取り、0 と 20 ms を書き出させる
        for timestamp in [0u64, 20_000, 40_000] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 4].into(),
            });
        }
        // 20 ms は書き出し済みのため、10 ms のサンプルは昇順を保てず破棄される
        writer.handle_audio(AudioSample {
            timestamp: Some(10_000),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: vec![0xCC; 4].into(),
        });
        writer.finish().expect("finalize に成功すること");
    }

    let (_, samples) = read_samples(&path);
    assert_eq!(
        samples
            .iter()
            .map(|(_, timestamp, _)| *timestamp)
            .collect::<Vec<_>>(),
        vec![0, 20_000, 40_000],
        "書き出し済みの時刻以前のサンプルは含まれないこと"
    );
    std::fs::remove_file(&path).ok();
}

/// video のキーフレームを基準に audio の先頭オフセットを加算する
#[test]
fn recorder_aligns_tracks_to_the_first_video_keyframe() {
    let path = temp_path("track-offset");
    {
        let mut writer = Writer::new(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        );
        // video のキーフレームより前の audio は録画しない
        writer.handle_audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0x00; 4].into(),
        });
        // video のキーフレーム (timescale 90000 の 90000 = 1 秒) が基準になる
        writer.handle_video(VideoSample {
            timestamp: Some(90_000),
            timescale: Some(90_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        // 基準の 20 ms 後に始まる audio は先頭にオフセットが加算される
        for timestamp in [48_960u64, 49_920] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0x22; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 2, "video と audio の 2 トラック");
    let video: Vec<_> = samples
        .iter()
        .filter(|(kind, _, _)| *kind == TrackKind::Video)
        .collect();
    let audio: Vec<_> = samples
        .iter()
        .filter(|(kind, _, _)| *kind == TrackKind::Audio)
        .collect();
    assert_eq!(video.len(), 1, "video はキーフレームの 1 サンプル");
    assert_eq!(
        video[0].1, 0,
        "video トラックの先頭サンプルはトラック内の 0 から始まる"
    );
    assert_eq!(video[0].2, 33_333, "最後の video は fps 由来の期待尺");
    assert_eq!(audio.len(), 2, "基準より前の audio は録画されない");
    assert_eq!(
        audio[0].1, 0,
        "audio トラックの先頭もトラック内の 0 から始まる"
    );
    assert_eq!(
        audio[0].2, 40_000,
        "audio の先頭 duration には基準時刻との差 20 ms が加算される"
    );
    assert_eq!(audio[1].1, 40_000, "audio の 2 番目");
    assert_eq!(audio[1].2, 20_000, "最後の audio は直前の duration");
    std::fs::remove_file(&path).ok();
}

/// video の sample entry 構築に失敗しても audio の録画は継続する
#[test]
fn recorder_isolates_failed_video_entry() {
    let path = temp_path("entry-failure");
    {
        let mut writer = Writer::new(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "avc1.64001E".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        );
        // 不正な avcC (configurationVersion が 2) を持つキーフレーム
        writer.handle_video(VideoSample {
            timestamp: Some(0),
            timescale: Some(90_000),
            keyframe: true,
            config: Some(vec![2, 0x64, 0x00, 0x1E, 0xFF, 0xE1, 0x00]),
            data: vec![0x11; 4].into(),
        });
        for timestamp in [0u64, 960] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0x22; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 1, "video トラックは作られない");
    assert_eq!(samples.len(), 2, "audio は録画が継続すること");
    assert!(
        samples.iter().all(|(kind, _, _)| *kind == TrackKind::Audio),
        "残るのは audio トラックのみ"
    );
    std::fs::remove_file(&path).ok();
}

/// Timescale が混在するトラックでも片方が全滅せず録画される
///
/// LOC-05 §2.3.1.1 は Timescale が無い場合を epoch マイクロ秒と定めるため、
/// media time のトラックと epoch マイクロ秒のトラックが混在し得る。
#[test]
fn recorder_keeps_tracks_with_mixed_time_bases() {
    let path = temp_path("mixed-time-bases");
    {
        let mut writer = Writer::new(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        );
        // video は media time (timescale 90000)、audio は Timescale なし (epoch マイクロ秒)
        writer.handle_video(VideoSample {
            timestamp: Some(90_000),
            timescale: Some(90_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        for timestamp in [1_700_000_000_000_000u64, 1_700_000_001_000_000] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: None,
                config: AudioConfigState::None,
                data: vec![0x22; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 2, "video と audio の両トラックが残ること");
    assert_eq!(
        samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .count(),
        2,
        "audio が全滅しないこと"
    );
    std::fs::remove_file(&path).ok();
}

/// 書き出し済みサンプルの終端と同時刻のサンプルは受理される
#[test]
fn recorder_accepts_sample_at_flushed_timeline_end() {
    let path = temp_path("timeline-end");
    {
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        // 0 と 20 ms を順に受け取り、0 を 20 ms で書き出す (終端は 20 ms)
        writer.handle_audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 4].into(),
        });
        writer.handle_audio(AudioSample {
            timestamp: Some(960),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xBB; 4].into(),
        });
        // 書き出し済み終端 (20 ms) と同時刻のサンプルは遅着でも受理される
        writer.handle_audio(AudioSample {
            timestamp: Some(960),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xCC; 4].into(),
        });
        writer.finish().expect("finalize に成功すること");
    }

    let (_, samples) = read_samples(&path);
    assert_eq!(
        samples,
        vec![
            (TrackKind::Audio, 0, 20_000),
            (TrackKind::Audio, 20_000, 20_000),
            (TrackKind::Audio, 40_000, 20_000),
        ],
        "終端と同時刻のサンプルが書き出されること"
    );
    std::fs::remove_file(&path).ok();
}

/// video のキーフレーム待ちで破棄した audio の OpusHead が dOps に反映される
#[test]
fn recorder_keeps_opus_head_from_dropped_audio() {
    let path = temp_path("opus-head-retained");
    {
        let mut writer = Writer::new(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        );
        // video のキーフレームより前の audio (OpusHead 付き) は破棄されるが、head は保持される
        writer.handle_audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(48_000),
            config: AudioConfigState::Opus(OpusHead {
                channel_count: 1,
                pre_skip: 312,
                input_sample_rate: 48_000,
                output_gain: 0,
            }),
            data: vec![0xAA; 4].into(),
        });
        writer.handle_video(VideoSample {
            timestamp: Some(0),
            timescale: Some(90_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        writer.handle_audio(AudioSample {
            timestamp: Some(960),
            timescale: Some(48_000),
            config: AudioConfigState::None,
            data: vec![0xBB; 4].into(),
        });
        writer.finish().expect("finalize に成功すること");
    }

    let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
    let mut demuxer = Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    demuxer.tracks().expect("トラック情報を取得できること");
    let mut audio_entry = None;
    while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
        if sample.track.kind == TrackKind::Audio && audio_entry.is_none() {
            audio_entry = sample.sample_entry.cloned();
        }
    }
    let Some(SampleEntry::Opus(opus)) = audio_entry else {
        panic!("audio の Opus sample entry が取得できること");
    };
    assert_eq!(
        opus.dops_box.pre_skip, 312,
        "破棄した audio の OpusHead の Pre-skip が dOps に反映されること"
    );
    std::fs::remove_file(&path).ok();
}

/// 遅れて始まるトラックのサンプルが offset 込みの境界で誤破棄されない
#[test]
fn recorder_keeps_samples_after_late_track_start() {
    let path = temp_path("late-track-start");
    {
        let mut writer = Writer::new(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "opus".to_string(),
                    sample_entry: None,
                }),
            },
        );
        // video のキーフレームが録画の基準になる
        writer.handle_video(VideoSample {
            timestamp: Some(0),
            timescale: Some(90_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        // audio は 40 ms 遅れて始まり、60 ms / 80 ms と続く (1920 / 2880 / 3840 ticks)
        for timestamp in [1_920u64, 2_880, 3_840] {
            writer.handle_audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0x22; 4].into(),
            });
        }
        writer.finish().expect("finalize に成功すること");
    }

    let (_, samples) = read_samples(&path);
    let audio: Vec<_> = samples
        .iter()
        .filter(|(kind, _, _)| *kind == TrackKind::Audio)
        .collect();
    assert_eq!(
        audio.len(),
        3,
        "遅れて始まるトラックのサンプルが誤って破棄されないこと"
    );
    assert_eq!(
        audio[0].2, 60_000,
        "先頭サンプルだけに基準時刻との差 (40 ms) が加算される"
    );
    assert_eq!(audio[1].2, 20_000, "2 番目以降は差分がそのまま尺になる");
    std::fs::remove_file(&path).ok();
}

/// 録画対象サンプルが 1 件も無い場合はファイルを作らない
#[test]
fn recorder_does_not_create_file_without_samples() {
    let path = temp_path("no-samples");
    {
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        writer.finish().expect("finalize に成功すること");
    }
    assert!(!path.exists(), "サンプルが無ければファイルを作らないこと");
}

/// ファイル作成に失敗した場合はエラーを返す
#[test]
fn recorder_reports_file_creation_failure() {
    // 存在しないディレクトリの下を出力先にする
    let path = std::env::temp_dir()
        .join(format!("moq-sub-mp4-{}-missing-dir", std::process::id()))
        .join("out.mp4");
    std::fs::remove_dir_all(path.parent().expect("親ディレクトリが存在すること")).ok();
    let mut writer = Writer::new(path.clone(), test_audio_setup());
    writer.handle_audio(AudioSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        config: AudioConfigState::None,
        data: vec![0xAA; 4].into(),
    });
    let result = writer.finish();
    assert!(
        result.is_err(),
        "ファイル作成に失敗したら finalize でエラーを返すこと"
    );
    assert!(!path.exists(), "ファイルは作られないこと");
}

/// RecorderSender の clone が生きていても finish が返る
#[test]
fn recorder_finishes_while_sender_clone_is_alive() {
    let path = temp_path("finish-with-clone");
    let recorder = Recorder::start(path.clone(), test_audio_setup())
        .expect("ライタースレッドを起動できること");
    let sender = recorder.sender();
    sender.audio(AudioSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        config: AudioConfigState::None,
        data: vec![0xAA; 4].into(),
    });
    // sender を drop せずに finish する
    recorder.finish().expect("finalize に成功すること");

    let (track_count, samples) = read_samples(&path);
    assert_eq!(track_count, 1, "audio トラックが確定すること");
    assert_eq!(samples.len(), 1, "サンプルが書き出されること");
    drop(sender);
    std::fs::remove_file(&path).ok();
}

/// LOCMAF の video track は CMAF Header の sample entry をそのまま書くこと
///
/// LOCMAF の track は CMAF Header の stsd の sample entry をそのまま使う。LOC の track は
/// codec に応じて builder で sample entry を組み立てるが、LOCMAF の track ではその経路を
/// 通らない。
#[test]
fn locmaf_video_sample_entries_are_written_as_is() {
    let entries = [
        ("vp8", SampleEntry::Vp08(vp8_entry())),
        ("vp9", vp09_entry()),
    ];
    for (name, entry) in entries {
        let path = temp_path(&format!("locmaf-{name}"));
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: name.to_string(),
                    fps: 30.0,
                    width: 640,
                    height: 360,
                    sample_entry: Some(entry.clone()),
                }),
                audio: None,
            },
        )
        .expect("ライタースレッドを起動できること");
        recorder.sender().video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: vec![0xAA; 4].into(),
        });
        recorder.finish().expect("finalize に成功すること");
        assert_eq!(
            first_sample_entry(&path),
            entry,
            "CMAF Header の {name} sample entry をそのまま書くこと"
        );
        std::fs::remove_file(&path).ok();
    }
}

/// LOCMAF の audio track は AAC の sample entry もそのまま書くこと
///
/// LOCMAF の track は CMAF Header の stsd の sample entry をそのまま使う。LOC の track は
/// OpusHead / AudioSpecificConfig / catalog の値から builder で組み立てるが、LOCMAF の
/// track ではその経路を通らない。
#[test]
fn locmaf_audio_sample_entries_are_written_as_is() {
    let entry = aac_entry();
    let path = temp_path("locmaf-aac");
    let recorder = Recorder::start(
        path.clone(),
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "mp4a".to_string(),
                sample_entry: Some(entry.clone()),
            }),
        },
    )
    .expect("ライタースレッドを起動できること");
    recorder.sender().audio(AudioSample {
        timestamp: Some(0),
        timescale: Some(1_000_000),
        config: AudioConfigState::None,
        data: vec![0xBB; 4].into(),
    });
    recorder.finish().expect("finalize に成功すること");
    assert_eq!(
        first_sample_entry(&path),
        entry,
        "CMAF Header の AAC sample entry をそのまま書くこと"
    );
    std::fs::remove_file(&path).ok();
}
