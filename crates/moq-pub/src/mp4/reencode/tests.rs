//! mp4 reencode の単体テスト

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;

use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
use shiguredo_mp4::mux::{Mp4FileMuxer, Sample};

use super::*;

/// テスト用の出力パスを作る
///
/// 前回クラッシュの残骸で偽陽性にならないよう、使用前に削除する。
fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "moq-pub-reencode-{}-{name}.mp4",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    path
}

/// テスト用に書き出すサンプル
struct TestSample<'a> {
    /// キーフレームかどうか
    keyframe: bool,
    /// 尺 (トラックの timescale 単位)
    duration: u32,
    /// サンプルデータ
    data: &'a [u8],
}

/// テスト用の 1 トラック MP4 を書き出す
fn write_test_mp4(
    path: &Path,
    entry: &SampleEntry,
    track_kind: TrackKind,
    timescale: u32,
    samples: &[TestSample<'_>],
) {
    let mut muxer = Mp4FileMuxer::new().expect("MP4 muxer を作成できること");
    let initial_bytes = muxer.initial_boxes_bytes().to_vec();
    let mut file = File::create(path).expect("MP4 ファイルを作成できること");
    file.write_all(&initial_bytes)
        .expect("初期ボックスを書き込めること");
    let mut position = initial_bytes.len() as u64;
    for (i, sample) in samples.iter().enumerate() {
        file.write_all(sample.data)
            .expect("サンプルデータを書き込めること");
        muxer
            .append_sample(&Sample {
                track_kind,
                sample_entry: (i == 0).then(|| entry.clone()),
                keyframe: sample.keyframe,
                timescale: NonZeroU32::new(timescale).expect("timescale は非ゼロであること"),
                duration: sample.duration,
                composition_time_offset: None,
                data_offset: position,
                data_size: sample.data.len(),
                encryption_info: None,
            })
            .expect("サンプルを追加できること");
        position += sample.data.len() as u64;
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

/// `moov` が無いファイルでは編集リストを補正しないこと
///
/// `find_moov_box` はトップレベルのボックスを走査し、`moov` が無ければ `None` を返す。
/// 空のデータでは補正値が 0 になることを固定する。
#[test]
fn moov_scan_returns_none_without_moov() {
    assert!(
        find_moov_box(&[]).is_none(),
        "空のデータでは None になること"
    );
    assert!(
        find_moov_box(&[0, 0, 0, 8, b'f', b'r', b'e', b'e']).is_none(),
        "moov 以外のボックスだけなら None になること"
    );
}

/// 編集リストの `media_time` だけが PTS の補正値になること
///
/// `Mp4FileDemuxer` は編集リストを公開しないため、`moov` を直接デコードして読む。
/// `media_time` が 0 または負 (メディア無しの空白) のトラックは補正しない。
#[test]
fn edit_list_media_time_is_read_from_entries() {
    let entry = |media_time: i64| ElstEntry {
        edit_duration: 2_000,
        media_time,
        media_rate: shiguredo_mp4::FixedPointNumber::new(1, 0),
    };
    assert_eq!(edit_media_time_from_entries(&[entry(1_024)]), 1_024);
    assert_eq!(edit_media_time_from_entries(&[entry(0)]), 0);
    assert_eq!(edit_media_time_from_entries(&[entry(-1)]), 0);
    assert_eq!(edit_media_time_from_entries(&[]), 0);
    // 複数エントリーは先頭だけを適用する
    assert_eq!(
        edit_media_time_from_entries(&[entry(1_024), entry(512)]),
        1_024
    );
}

/// 先頭 PTS から編集リストの開始オフセットを差し引くこと
///
/// 編集リストの `media_time` は media timescale 単位の「メディアの開始位置」であり、
/// B フレームを含む映像では先頭フレームの composition time offset と一致する。
/// 差し引かないと映像だけが `media_time` 分遅れて A/V がずれる。
#[test]
fn edit_list_offset_shifts_video_pts() {
    let sample = ReencodeSample {
        is_video: true,
        timestamp: 0,
        composition_time_offset: Some(1_024),
        keyframe: true,
        data: Vec::new(),
    };
    // 補正前は composition time offset がそのまま PTS になる
    assert_eq!(sample.pts(0), 1_024);

    // 編集リストの media_time を差し引くと先頭フレームの PTS が 0 になる
    assert_eq!(sample.pts(1_024), 0, "先頭フレームの PTS が 0 になること");

    // 編集リストが無い (0) 場合は補正しない
    assert_eq!(sample.pts(0), 1_024, "編集リストが無ければ補正しないこと");

    // 音声は編集リストの補正を受けない (Opus pre-skip で補正済み)
    let audio = ReencodeSample {
        is_video: false,
        timestamp: 0,
        composition_time_offset: None,
        keyframe: true,
        data: Vec::new(),
    };
    assert_eq!(audio.pts(1_024), 0, "音声は編集リストで補正しないこと");
}

/// 入力 PTS は表示順 (最小値) で出力フレームへ対応付けられること
///
/// B フレームではデコード順 (DTS) と表示順 (PTS) が異なる。0 フレームを返した入力の
/// PTS も次の出力フレームへ引き継がれる。
#[test]
fn pts_queue_assigns_input_pts_in_display_order() {
    let mut queue = PtsQueue::new();
    // DTS 順に PTS 0, 3, 1 を入力する (B フレームがあるため表示順は 0, 1, 3)
    queue.push_input(0);
    queue.push_input(3);
    queue.push_input(1);
    assert_eq!(queue.take_output(), Some(0));
    assert_eq!(queue.take_output(), Some(1));
    // 4 番目のサンプル (PTS 2) を入力してから残りを取り出す
    queue.push_input(2);
    assert_eq!(queue.take_output(), Some(2));
    assert_eq!(queue.take_output(), Some(3));
    assert_eq!(queue.take_output(), None);

    // 0 フレームを返した入力の PTS も次の出力へ引き継がれる
    queue.push_input(100);
    queue.push_input(200);
    assert_eq!(queue.take_output(), Some(100));
    assert_eq!(queue.take_output(), Some(200));

    // 周回の先頭では破棄する
    queue.push_input(300);
    queue.clear();
    assert_eq!(queue.take_output(), None);
}

/// 遅延フレームへ対応付ける PTS を、表示順の最小値として確認してから取り出せること
///
/// デコーダがサンプルの供給なしにフレームを吐き出したときは、残っている入力 PTS の
/// うち表示順で最小のものを対応付ける。`peek_output` と `take_specific_output` の
/// 組み合わせでその対応付けができることを固定する。
#[test]
fn pts_queue_peeks_and_takes_the_minimum_pts() {
    let mut queue = PtsQueue::new();
    queue.push_input(300);
    queue.push_input(100);
    queue.push_input(200);

    assert_eq!(
        queue.peek_output(),
        Some(100),
        "最小の PTS を確認できること"
    );
    assert_eq!(
        queue.peek_output(),
        Some(100),
        "確認だけでは取り出さないこと"
    );
    assert_eq!(
        queue.take_specific_output(200),
        None,
        "先頭でない PTS は取り出さないこと"
    );
    assert_eq!(queue.take_specific_output(100), Some(100));
    assert_eq!(queue.peek_output(), Some(200));

    assert_eq!(queue.take_specific_output(200), Some(200));
    assert_eq!(queue.peek_output(), Some(300));

    // PTS が余っていない場合は確認できない (遅延フレームを破棄する判断に使う)
    assert_eq!(queue.take_specific_output(300), Some(300));
    assert_eq!(queue.peek_output(), None);
}

/// テスト用の生フレームを構築する
fn test_video_frame(id: u8) -> VideoFrameOwned {
    VideoFrameOwned {
        data: vec![id],
        uv_data: None,
        width: 0,
        height: 0,
        stride: 0,
        stride_uv: 0,
        pixel_format: VideoPixelFormat::Nv12,
        timestamp_us: 0,
        pixel_buffer: None,
    }
}

/// 周回オフセットを反映した表示順 PTS 列で並べ替えられること
///
/// 2 周目以降の PTS は生 PTS に周回オフセットを加算した値になる。
#[test]
fn video_reorder_accepts_loop_offset_pts() {
    let display_pts = display_pts_with_offset(&[0, 1_000, 2_000], 3_000);
    assert_eq!(display_pts, vec![3_000, 4_000, 5_000]);
    let mut reorder = VideoReorder::new(display_pts);

    // 周回の先頭は即座に確定する (周回内で供給される)
    let ready = reorder.push(3_000, test_video_frame(0));
    assert_eq!(ready.len(), 1, "周回の先頭で確定すること");
    assert_eq!(ready[0].0, 3_000);
    // デコード順 (3, 5, 4) でも表示順になる
    assert!(reorder.push(5_000, test_video_frame(2)).is_empty());
    let ready = reorder.push(4_000, test_video_frame(1));
    let pts: Vec<u64> = ready.iter().map(|(pts, _)| *pts).collect();
    assert_eq!(pts, vec![4_000, 5_000]);
    assert!(reorder.drain().is_empty(), "残りが無いこと");
}

/// 表示順の PTS 列に従ってフレームが並べ替えられること
///
/// Video Toolbox はデコード順で出力するため、到着順ではなく表示順で供給する。
#[test]
fn video_reorder_supplies_frames_in_display_order() {
    // 表示順は 0, 1000, 2000, 3000
    let mut reorder = VideoReorder::new(vec![0, 1_000, 2_000, 3_000]);

    // デコード順 (PTS 0, 3000, 1000, 2000) に到着しても表示順で取り出される
    let ready = reorder.push(0, test_video_frame(0));
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].0, 0);
    assert!(reorder.push(3_000, test_video_frame(3)).is_empty());
    let ready = reorder.push(1_000, test_video_frame(1));
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].0, 1_000);
    let ready = reorder.push(2_000, test_video_frame(2));
    let pts: Vec<u64> = ready.iter().map(|(pts, _)| *pts).collect();
    assert_eq!(pts, vec![2_000, 3_000], "表示順に確定した分が返ること");
    assert!(reorder.drain().is_empty(), "残りが無いこと");

    // 周回の末尾では到着済みのフレームを表示順に取り出す
    let mut reorder = VideoReorder::new(vec![0, 1_000, 2_000, 3_000]);
    assert!(reorder.push(3_000, test_video_frame(3)).is_empty());
    let drained: Vec<u64> = reorder.drain().iter().map(|(pts, _)| *pts).collect();
    assert_eq!(drained, vec![3_000]);

    // 同じ PTS のフレームは到着順に取り出される
    let mut reorder = VideoReorder::new(vec![0, 0]);
    let ready = reorder.push(0, test_video_frame(1));
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].1.data, vec![1]);
    let ready = reorder.push(0, test_video_frame(2));
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].1.data, vec![2]);
}

/// 映像と音声の尺が異なる場合、周回の周期が最大尺になり、短いトラックは残りを送らないこと
#[test]
fn reader_loops_with_the_longest_track_period() {
    use crate::encoder::opus::OpusEncoder;
    use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
    use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};

    const VIDEO_TIMESCALE: u32 = 30_000;
    const VIDEO_DURATION: u32 = 1_000;
    const AUDIO_TIMESCALE: u32 = 48_000;

    // 映像 0.1 秒 (3 フレーム) と音声 0.06 秒 (3 パケット) を用意する
    let mut video_encoder = crate::encoder::av1::Av1Encoder::new(64, 64, 30, 500, 60)
        .expect("AV1 エンコーダを作成できること");
    let frame = VideoFrameOwned {
        data: vec![128u8; 64 * 64],
        uv_data: Some(vec![128u8; 64 * 64 / 2]),
        width: 64,
        height: 64,
        stride: 64,
        stride_uv: 64,
        pixel_format: VideoPixelFormat::Nv12,
        timestamp_us: 0,
        pixel_buffer: None,
    };
    let mut video_samples = Vec::new();
    for index in 0..3u64 {
        // 30 fps のフレーム間隔で Timestamp を進める
        video_samples.extend(
            video_encoder
                .encode(&frame, index * 33_333, false)
                .expect("エンコードできること"),
        );
    }
    let mut audio_encoder =
        OpusEncoder::new(AUDIO_TIMESCALE, 1, 64_000).expect("Opus エンコーダを作成できること");
    let pcm = vec![0i16; audio_encoder.samples_per_frame()];
    let packets: Vec<Vec<u8>> = (0..3)
        .map(|_| audio_encoder.encode(&pcm).expect("エンコードできること"))
        .collect();

    let video_entry = SampleEntry::Av01(
        build_av01_box_from_config_obus(
            video_samples[0]
                .video_config
                .as_deref()
                .expect("Sequence Header があること"),
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .expect("av01 サンプルエントリーを構築できること"),
    );
    let audio_entry = SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 0,
        input_sample_rate: AUDIO_TIMESCALE,
        output_gain: 0,
    }));

    // 2 トラックをタイムスタンプ順に mux する
    let entries = [video_entry, audio_entry];
    let kinds = [TrackKind::Video, TrackKind::Audio];
    let timescales = [VIDEO_TIMESCALE, AUDIO_TIMESCALE];
    let ordered: Vec<(usize, bool, u32, &[u8])> = vec![
        (
            0,
            video_samples[0].is_keyframe,
            VIDEO_DURATION,
            &video_samples[0].data,
        ),
        (1, true, 960, &packets[0]),
        (1, true, 960, &packets[1]),
        (
            0,
            video_samples[1].is_keyframe,
            VIDEO_DURATION,
            &video_samples[1].data,
        ),
        (1, true, 960, &packets[2]),
        (
            0,
            video_samples[2].is_keyframe,
            VIDEO_DURATION,
            &video_samples[2].data,
        ),
    ];
    let path = temp_path("loop-period");
    let mut muxer = Mp4FileMuxer::new().expect("MP4 muxer を作成できること");
    let initial_bytes = muxer.initial_boxes_bytes().to_vec();
    let mut file = File::create(&path).expect("MP4 ファイルを作成できること");
    file.write_all(&initial_bytes)
        .expect("初期ボックスを書き込めること");
    let mut position = initial_bytes.len() as u64;
    let mut entry_written = [false, false];
    for (track_index, keyframe, duration, data) in &ordered {
        file.write_all(data)
            .expect("サンプルデータを書き込めること");
        muxer
            .append_sample(&Sample {
                track_kind: kinds[*track_index],
                sample_entry: (!entry_written[*track_index]).then(|| entries[*track_index].clone()),
                keyframe: *keyframe,
                timescale: NonZeroU32::new(timescales[*track_index])
                    .expect("timescale は非ゼロであること"),
                duration: *duration,
                composition_time_offset: None,
                data_offset: position,
                data_size: data.len(),
                encryption_info: None,
            })
            .expect("サンプルを追加できること");
        entry_written[*track_index] = true;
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

    // 2 周分 (映像 6 フレーム / 音声 6 パケット) を収集する
    let reader = Mp4ReencodeReader::open(&path, true, true).expect("MP4 を開けること");
    let (video_sender, mut video_receiver) = mpsc::channel::<VideoInput>(4);
    let (audio_sender, mut audio_receiver) = mpsc::channel::<AudioInput>(4);
    let source = reader
        .start(Some(video_sender), Some(audio_sender))
        .expect("スレッドを開始できること");
    let audio_handle = std::thread::spawn(move || {
        let mut timestamps = Vec::new();
        while timestamps.len() < 6 {
            match audio_receiver.blocking_recv() {
                Some(AudioInput::Reencode { timestamp, .. }) => timestamps.push(timestamp),
                Some(AudioInput::Raw(_)) | Some(AudioInput::Locmaf(_)) => {
                    panic!("再エンコードでは Reencode が届くこと")
                }
                None => break,
            }
        }
        timestamps
    });
    let mut video_timestamps = Vec::new();
    while video_timestamps.len() < 6 {
        match video_receiver.blocking_recv() {
            Some(VideoInput::Reencode { timestamp, .. }) => video_timestamps.push(timestamp),
            Some(_) => panic!("再エンコードでは Reencode が届くこと"),
            None => break,
        }
    }
    let audio_timestamps = audio_handle.join().expect("収集スレッドが終了すること");
    source.stop().expect("停止できること");

    // 周期は映像の 0.1 秒。音声は 0.06 秒で終わり、次の周回で +0.1 秒される
    assert_eq!(video_timestamps, vec![0, 1_000, 2_000, 3_000, 4_000, 5_000]);
    assert_eq!(
        audio_timestamps,
        vec![0, 960, 1_920, 4_800, 5_760, 6_720],
        "音声は周期 (4800 units) ごとに先頭から再開すること"
    );

    std::fs::remove_file(&path).ok();
}

/// 周回の周期は映像と音声のトラック尺の最大値になること
#[test]
fn loop_period_selects_the_longest_track() {
    // 映像 1 秒 (90000 units @ 90000)、音声 2 秒 (96000 units @ 48000)
    let (period_us, video_units, audio_units) =
        loop_period(Some((90_000, 90_000)), Some((96_000, 48_000)));
    assert_eq!(period_us, 2_000_000);
    assert_eq!(video_units, 180_000, "映像は 2 秒分になること");
    assert_eq!(audio_units, 96_000);

    // 映像のみの場合
    let (period_us, video_units, audio_units) = loop_period(Some((90_000, 90_000)), None);
    assert_eq!(period_us, 1_000_000);
    assert_eq!(video_units, 90_000);
    assert_eq!(audio_units, 0);

    // 音声のみの場合
    let (period_us, video_units, audio_units) = loop_period(None, Some((48_000, 48_000)));
    assert_eq!(period_us, 1_000_000);
    assert_eq!(video_units, 0);
    assert_eq!(audio_units, 48_000);
}

/// PTS はタイムスタンプとコンポジション時間オフセットの和になること
#[test]
fn sample_pts_adds_composition_time_offset() {
    let sample = ReencodeSample {
        is_video: true,
        timestamp: 3_000,
        composition_time_offset: Some(1_000),
        keyframe: false,
        data: Vec::new(),
    };
    assert_eq!(sample.pts(0), 4_000);

    let sample = ReencodeSample {
        is_video: true,
        timestamp: 3_000,
        composition_time_offset: None,
        keyframe: false,
        data: Vec::new(),
    };
    assert_eq!(sample.pts(0), 3_000);

    // 負になる PTS は 0 に丸める (編集リストは適用しない)
    let sample = ReencodeSample {
        is_video: true,
        timestamp: 100,
        composition_time_offset: Some(-1_000),
        keyframe: false,
        data: Vec::new(),
    };
    assert_eq!(sample.pts(0), 0);
}

/// タイムスケール単位への変換が正しいこと
#[test]
fn media_time_conversions() {
    // 1 秒 = timescale 単位
    assert_eq!(duration_us(90_000, 90_000), 1_000_000);
    assert_eq!(period_units(1_000_000, 90_000), 90_000);
    assert_eq!(period_units(1_000_000, 1_000), 1_000);
}

/// 8-bit 4:2:0 以外の映像サンプルエントリーを拒否すること
#[test]
fn validate_8bit_420_rejects_unsupported_entries() {
    // AV1: 10-bit は拒否する
    let entry = SampleEntry::Av01(shiguredo_mp4::boxes::Av01Box {
        visual: test_visual_fields(),
        av1c_box: shiguredo_mp4::boxes::Av1cBox {
            seq_profile: shiguredo_mp4::Uint::new(0),
            seq_level_idx_0: shiguredo_mp4::Uint::new(0),
            seq_tier_0: shiguredo_mp4::Uint::new(0),
            high_bitdepth: shiguredo_mp4::Uint::new(1),
            twelve_bit: shiguredo_mp4::Uint::new(0),
            monochrome: shiguredo_mp4::Uint::new(0),
            chroma_subsampling_x: shiguredo_mp4::Uint::new(1),
            chroma_subsampling_y: shiguredo_mp4::Uint::new(1),
            chroma_sample_position: shiguredo_mp4::Uint::new(0),
            initial_presentation_delay_minus_one: None,
            config_obus: vec![0x0A, 0x00],
        },
        unknown_boxes: Vec::new(),
    });
    assert!(
        validate_8bit_420(&entry).is_err(),
        "10-bit の AV1 はエラーになること"
    );

    // AV1: 4:2:0 / 8-bit は許容する
    let entry = SampleEntry::Av01(shiguredo_mp4::boxes::Av01Box {
        visual: test_visual_fields(),
        av1c_box: shiguredo_mp4::boxes::Av1cBox {
            seq_profile: shiguredo_mp4::Uint::new(0),
            seq_level_idx_0: shiguredo_mp4::Uint::new(0),
            seq_tier_0: shiguredo_mp4::Uint::new(0),
            high_bitdepth: shiguredo_mp4::Uint::new(0),
            twelve_bit: shiguredo_mp4::Uint::new(0),
            monochrome: shiguredo_mp4::Uint::new(0),
            chroma_subsampling_x: shiguredo_mp4::Uint::new(1),
            chroma_subsampling_y: shiguredo_mp4::Uint::new(1),
            chroma_sample_position: shiguredo_mp4::Uint::new(0),
            initial_presentation_delay_minus_one: None,
            config_obus: vec![0x0A, 0x00],
        },
        unknown_boxes: Vec::new(),
    });
    assert!(
        validate_8bit_420(&entry).is_ok(),
        "8-bit 4:2:0 の AV1 は許容されること"
    );
}

/// 8-bit 4:2:0 以外の H.264 / H.265 を拒否すること
#[test]
fn validate_8bit_420_rejects_h264_and_h265() {
    use shiguredo_mp4::Uint;
    use shiguredo_mp4::boxes::{Avc1Box, AvccBox, Hvc1Box, HvccBox};

    // H.264: 4:2:2 (chroma_format = 2) は拒否する
    let entry = SampleEntry::Avc1(Avc1Box {
        visual: test_visual_fields(),
        avcc_box: AvccBox {
            avc_profile_indication: 100,
            profile_compatibility: 0,
            avc_level_indication: 40,
            length_size_minus_one: Uint::new(3),
            sps_list: vec![vec![0x67]],
            pps_list: vec![vec![0x68]],
            chroma_format: Some(Uint::new(2)),
            bit_depth_luma_minus8: Some(Uint::new(0)),
            bit_depth_chroma_minus8: Some(Uint::new(0)),
            sps_ext_list: Vec::new(),
        },
        unknown_boxes: Vec::new(),
    });
    assert!(
        validate_8bit_420(&entry).is_err(),
        "4:2:2 の H.264 はエラーになること"
    );

    // H.264: 8-bit 4:2:0 (chroma_format = 1) は許容する
    let SampleEntry::Avc1(mut avc1) = entry else {
        panic!("H.264 サンプルエントリーであること");
    };
    avc1.avcc_box.chroma_format = Some(Uint::new(1));
    assert!(
        validate_8bit_420(&SampleEntry::Avc1(avc1)).is_ok(),
        "8-bit 4:2:0 の H.264 は許容されること"
    );

    // H.265: 10-bit は拒否する
    let entry = SampleEntry::Hvc1(Hvc1Box {
        visual: test_visual_fields(),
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
            bit_depth_luma_minus8: Uint::new(2),
            bit_depth_chroma_minus8: Uint::new(2),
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
        validate_8bit_420(&entry).is_err(),
        "10-bit の H.265 はエラーになること"
    );

    // H.265: 8-bit 4:2:0 は許容する
    let SampleEntry::Hvc1(mut hvc1) = entry else {
        panic!("H.265 サンプルエントリーであること");
    };
    hvc1.hvcc_box.bit_depth_luma_minus8 = Uint::new(0);
    hvc1.hvcc_box.bit_depth_chroma_minus8 = Uint::new(0);
    assert!(
        validate_8bit_420(&SampleEntry::Hvc1(hvc1)).is_ok(),
        "8-bit 4:2:0 の H.265 は許容されること"
    );
}

/// テスト用の映像サンプルエントリー共通フィールドを構築する
fn test_visual_fields() -> shiguredo_mp4::boxes::VisualSampleEntryFields {
    use shiguredo_mp4::boxes::VisualSampleEntryFields;
    VisualSampleEntryFields {
        data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
        width: 320,
        height: 240,
        horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
        vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
        frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
        compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
        depth: VisualSampleEntryFields::DEFAULT_DEPTH,
    }
}

/// I420 から NV12 への UV インターリーブが正しいこと
#[test]
fn interleave_uv_pairs_u_and_v() {
    let u = [1u8, 3, 5];
    let v = [2u8, 4, 6];
    assert_eq!(interleave_uv(&u, &v), vec![1, 2, 3, 4, 5, 6]);
}

/// 音声フレームのタイムスタンプがマイクロ秒に変換されること
#[test]
fn audio_frame_uses_microsecond_timestamp() {
    let frame = build_audio_frame(&[0i16; AUDIO_SAMPLES_PER_FRAME], 48_000, 48_000);
    assert_eq!(frame.timestamp_us, 1_000_000);
    assert_eq!(frame.frames, AUDIO_SAMPLES_PER_FRAME as i32);
    assert_eq!(frame.channels, 1);
    assert_eq!(frame.sample_rate, 48_000);
    assert_eq!(frame.format, AudioFormat::S16);
    assert_eq!(frame.data.len(), AUDIO_SAMPLES_PER_FRAME * 2);
}

/// 実際の AV1 ビットストリームをデコードして表示順に供給できること
///
/// moq-pub の AV1 エンコーダで生成したサンプルを MP4 に mux し、リーダーが
/// デコードして生フレームを供給することを確認する。
#[test]
fn reader_decodes_av1_and_supplies_frames() {
    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 64;
    const TIMESCALE: u32 = 30_000;
    const FRAME_DURATION: u32 = 1_000;

    // AV1 エンコーダで 3 フレーム生成する
    let mut encoder = crate::encoder::av1::Av1Encoder::new(WIDTH, HEIGHT, 30, 500, 60)
        .expect("AV1 エンコーダを作成できること");
    let frame = VideoFrameOwned {
        data: vec![128u8; (WIDTH * HEIGHT) as usize],
        uv_data: Some(vec![128u8; (WIDTH * HEIGHT / 2) as usize]),
        width: WIDTH as i32,
        height: HEIGHT as i32,
        stride: WIDTH as i32,
        stride_uv: WIDTH as i32,
        pixel_format: VideoPixelFormat::Nv12,
        timestamp_us: 0,
        pixel_buffer: None,
    };
    let mut samples = Vec::new();
    for index in 0..3u64 {
        // 30 fps のフレーム間隔で Timestamp を進める
        samples.extend(
            encoder
                .encode(&frame, index * 33_333, false)
                .expect("エンコードできること"),
        );
    }
    assert_eq!(samples.len(), 3, "3 フレームが生成されること");

    // キーフレームの Sequence Header から av01 サンプルエントリーを構築する
    let config_obus = samples[0]
        .video_config
        .as_deref()
        .expect("キーフレームに Sequence Header があること");
    let entry = SampleEntry::Av01(
        build_av01_box_from_config_obus(
            config_obus,
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .expect("av01 サンプルエントリーを構築できること"),
    );

    // MP4 に mux する
    let path = temp_path("av1");
    let test_samples: Vec<TestSample<'_>> = samples
        .iter()
        .map(|sample| TestSample {
            keyframe: sample.is_keyframe,
            duration: FRAME_DURATION,
            data: &sample.data,
        })
        .collect();
    write_test_mp4(&path, &entry, TrackKind::Video, TIMESCALE, &test_samples);

    // リーダーでデコードして供給する
    let reader = Mp4ReencodeReader::open(&path, true, false).expect("MP4 を開けること");
    let info = reader.video_info().expect("映像トラック情報があること");
    assert_eq!(info.width, WIDTH);
    assert_eq!(info.height, HEIGHT);
    assert_eq!(info.fps, 30);
    assert_eq!(info.timescale, u64::from(TIMESCALE));

    let (sender, mut receiver) = mpsc::channel::<VideoInput>(4);
    let source = reader
        .start(Some(sender), None)
        .expect("スレッドを開始できること");
    let mut timestamps = Vec::new();
    for _ in 0..3 {
        let input = receiver.blocking_recv().expect("フレームを受信できること");
        let VideoInput::Reencode { frame, timestamp } = input else {
            panic!("再エンコードでは Reencode が届くこと");
        };
        assert_eq!(frame.width, WIDTH as i32);
        assert_eq!(frame.height, HEIGHT as i32);
        assert_eq!(frame.stride, WIDTH as i32);
        assert_eq!(frame.stride_uv, WIDTH as i32);
        assert_eq!(frame.data.len(), (WIDTH * HEIGHT) as usize);
        assert_eq!(
            frame.uv_data.as_ref().map(|uv| uv.len()),
            Some((WIDTH * HEIGHT / 2) as usize)
        );
        timestamps.push(timestamp);
    }
    source.stop().expect("停止できること");
    assert_eq!(
        timestamps,
        vec![0, 1_000, 2_000],
        "PTS がそのまま供給されること"
    );

    std::fs::remove_file(&path).ok();
}

/// 実際の Opus 音声をデコードして 20 ms 単位で供給できること
#[test]
fn reader_decodes_opus_and_supplies_audio_frames() {
    use crate::encoder::opus::OpusEncoder;
    use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};

    const TIMESCALE: u32 = 48_000;

    // Opus エンコーダで 3 パケット (20 ms 単位) 生成する
    let mut encoder =
        OpusEncoder::new(TIMESCALE, 1, 64_000).expect("Opus エンコーダを作成できること");
    let samples_per_frame = encoder.samples_per_frame();
    let pcm: Vec<i16> = (0..samples_per_frame)
        .map(|i| ((i as f64 * 0.1).sin() * 10_000.0) as i16)
        .collect();
    let packets: Vec<Vec<u8>> = (0..3)
        .map(|_| encoder.encode(&pcm).expect("エンコードできること"))
        .collect();

    // Opus サンプルエントリーを構築して MP4 に mux する (映像なし)
    let entry = SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 0,
        input_sample_rate: TIMESCALE,
        output_gain: 0,
    }));
    let test_samples: Vec<TestSample<'_>> = packets
        .iter()
        .map(|packet| TestSample {
            keyframe: true,
            duration: samples_per_frame as u32,
            data: packet,
        })
        .collect();
    let path = temp_path("opus");
    write_test_mp4(&path, &entry, TrackKind::Audio, TIMESCALE, &test_samples);

    // リーダーでデコードして供給する
    let reader = Mp4ReencodeReader::open(&path, false, true).expect("MP4 を開けること");
    assert!(reader.video_info().is_none(), "映像トラックは無いこと");
    assert_eq!(
        reader.audio_info().map(|info| info.timescale),
        Some(u64::from(TIMESCALE))
    );

    let (sender, mut receiver) = mpsc::channel::<AudioInput>(4);
    let source = reader
        .start(None, Some(sender))
        .expect("スレッドを開始できること");
    let mut timestamps = Vec::new();
    for _ in 0..3 {
        let input = receiver
            .blocking_recv()
            .expect("音声フレームを受信できること");
        let AudioInput::Reencode { frame, timestamp } = input else {
            panic!("再エンコードでは Reencode が届くこと");
        };
        assert_eq!(frame.frames, samples_per_frame as i32);
        assert_eq!(frame.channels, 1);
        assert_eq!(frame.sample_rate, TIMESCALE as i32);
        assert_eq!(frame.data.len(), samples_per_frame * 2);
        timestamps.push(timestamp);
    }
    source.stop().expect("停止できること");
    assert_eq!(
        timestamps,
        vec![0, samples_per_frame as u64, samples_per_frame as u64 * 2],
        "入力サンプルのタイムスタンプが使われること"
    );

    std::fs::remove_file(&path).ok();
}
