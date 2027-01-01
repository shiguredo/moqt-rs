//! locmaf の受信経路の単体テスト

use std::sync::Arc;

use super::test_support::*;
use super::*;
use shiguredo_mp4::boxes::{EdtsBox, MoovBox};

/// テスト用の 1 chunk 分の sample データ
const KEYFRAME: &[u8] = b"keyframe";
/// テスト用の delta sample データ
const DELTA: &[u8] = b"delta";
/// テスト用のもう 1 つの delta sample データ
const DELTA2: &[u8] = b"delta2";

/// full → delta の Object 列から sample を取り出せること
///
/// draft-einarsson-moq-locmaf-02 §7 / §15: full header と delta header を apply し、
/// 再構成した CMAF chunk を `Fmp4SegmentDemuxer` に渡して sample を得る。
#[test]
fn full_and_delta_objects_reconstruct_to_samples() {
    let chunks = [(true, KEYFRAME), (false, DELTA)];
    let (track, chunk_bytes) = build_track(&chunks);
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    assert_eq!(chunk_bytes.len(), 2, "2 chunk の fMP4 を組み立てること");

    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));
    let first = match receiver.accept_object(0, &payloads[0]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header から sample を取り出せること: {other:?}"),
    };
    assert_eq!(first.len(), 1, "1 chunk = 1 sample であること");
    assert_eq!(first[0].data, KEYFRAME, "mdat の sample データを写すこと");
    assert_eq!(
        first[0].decode_time, 0,
        "先頭 sample の DTS は 0 であること"
    );
    assert!(
        first[0].keyframe,
        "full chunk の先頭はキーフレームであること"
    );

    let second = match receiver.accept_object(1, &payloads[1]) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("delta header から sample を取り出せること: {other:?}"),
    };
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].data, DELTA, "delta の sample データを写すこと");
    assert_eq!(
        second[0].decode_time,
        u64::from(SAMPLE_DURATION),
        "2 つ目の sample の DTS は直前の尺の分だけ進むこと"
    );
    assert!(!second[0].keyframe, "delta chunk はキーフレームでないこと");
}

/// rawBoxes Object の sample が入力の `Bytes` の範囲を共有すること
#[test]
fn raw_boxes_samples_share_input_allocation() {
    let chunks = [(true, KEYFRAME)];
    let (track, chunk_bytes) = build_track(&chunks);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    let input = Bytes::from(raw_boxes_payload(&chunk_bytes[0]));
    let start = input.as_ptr() as usize;
    let end = start + input.len();
    let samples = match receiver.accept_object_bytes(0, input) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("rawBoxes Object から sample を取り出せること: {other:?}"),
    };
    assert!(!samples.is_empty(), "rawBoxes Object は sample を返すこと");
    for sample in &samples {
        let ptr = sample.data.as_ptr() as usize;
        assert!(
            ptr >= start && ptr < end,
            "rawBoxes Object の sample が入力の Bytes の範囲を共有すること"
        );
    }
}

/// moof を持つ Object の sample が再構成したバッファを共有すること
#[test]
fn moof_samples_share_reconstructed_allocation() {
    let chunks = [(true, KEYFRAME)];
    let (track, _) = build_track(&chunks);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));
    let input = Bytes::from(full_object_payload(&track, KEYFRAME, 0, 0));
    let start = input.as_ptr() as usize;
    let end = start + input.len();
    let samples = match receiver.accept_object_bytes(0, input) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("full header Object から sample を取り出せること: {other:?}"),
    };
    assert!(
        !samples.is_empty(),
        "full header Object は sample を返すこと"
    );
    for sample in &samples {
        let ptr = sample.data.as_ptr() as usize;
        assert!(
            ptr < start || ptr >= end,
            "moof を持つ Object の sample は再構成したバッファを共有し、入力の範囲を指さないこと"
        );
    }
}

/// group をまたいだら前の group の参照状態を引き継がないこと
#[test]
fn group_boundary_starts_without_the_previous_reference() {
    let chunks = [(true, KEYFRAME), (false, DELTA)];
    let (track, _) = build_track(&chunks);
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    let track = Arc::new(track);

    // 前の group で full → delta を適用する
    let mut previous_group = LocmafGroupReceiver::new(Arc::clone(&track));
    assert!(matches!(
        previous_group.accept_object(0, &payloads[0]),
        LocmafObjectOutcome::Samples(_)
    ));
    assert!(matches!(
        previous_group.accept_object(1, &payloads[1]),
        LocmafObjectOutcome::Samples(_)
    ));

    // 次の group の最初の Object が delta なら、参照が無いため適用しない
    let mut next_group = LocmafGroupReceiver::new(Arc::clone(&track));
    assert_eq!(
        next_group.accept_object(0, &payloads[1]),
        LocmafObjectOutcome::Dropped,
        "前の group の参照状態を引き継がないこと"
    );
    // 次の full chunk から再開する
    assert!(matches!(
        next_group.accept_object(1, &payloads[0]),
        LocmafObjectOutcome::Samples(_)
    ));
}

/// FETCH 応答で Group ID が変わったら再構成状態を切り替えること
#[test]
fn group_receiver_set_switches_groups() {
    let chunks = [(true, KEYFRAME), (false, DELTA)];
    let (track, _) = build_track(&chunks);
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    let track = Arc::new(track);
    let mut groups = LocmafGroupReceiverSet::new(Arc::clone(&track));

    assert!(matches!(
        groups.receiver_for(10).accept_object(0, &payloads[0]),
        LocmafObjectOutcome::Samples(_)
    ));
    assert!(matches!(
        groups.receiver_for(10).accept_object(1, &payloads[1]),
        LocmafObjectOutcome::Samples(_)
    ));

    // Group 11 の最初の Object が delta なら、Group 10 の参照状態を使わない
    assert_eq!(
        groups.receiver_for(11).accept_object(0, &payloads[1]),
        LocmafObjectOutcome::Dropped,
        "Group ID が変わったら前の group の参照状態を捨てること"
    );
    assert!(matches!(
        groups
            .receiver_for(11)
            .accept_object(1, &full_object_payload(&track, KEYFRAME, 0, 0)),
        LocmafObjectOutcome::Samples(_)
    ));
}

/// Object ID の飛びを検出したら参照状態を捨て、次の full chunk から再開すること
#[test]
fn object_id_gap_resets_the_reference() {
    let chunks = [(true, KEYFRAME), (false, DELTA), (false, DELTA2)];
    let (track, _) = build_track(&chunks);
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

    assert!(matches!(
        receiver.accept_object(0, &payloads[0]),
        LocmafObjectOutcome::Samples(_)
    ));
    // Object 1 を欠落させて Object 2 の delta を届ける
    assert_eq!(
        receiver.accept_object(2, &payloads[2]),
        LocmafObjectOutcome::Dropped,
        "Object ID の飛びを検出して delta を適用しないこと"
    );
    // reset 後の delta も適用しない
    assert_eq!(
        receiver.accept_object(3, &payloads[1]),
        LocmafObjectOutcome::Dropped,
        "reset 後の delta を適用しないこと"
    );
    // 次の full chunk から再開する
    assert!(matches!(
        receiver.accept_object(
            4,
            &full_object_payload(&track, KEYFRAME, 2 * u64::from(SAMPLE_DURATION), 0)
        ),
        LocmafObjectOutcome::Samples(_)
    ));
}

/// rawBoxes Object は再構成せずに demux し、参照状態を reset すること
#[test]
fn raw_boxes_object_is_demuxed_and_resets_the_reference() {
    let chunks = [(true, KEYFRAME), (false, DELTA), (false, DELTA2)];
    let (track, chunk_bytes) = build_track(&chunks);
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

    assert!(matches!(
        receiver.accept_object(0, &payloads[0]),
        LocmafObjectOutcome::Samples(_)
    ));
    // rawBoxes Object の bytes は CMAF chunk そのものである (§9.4)
    let raw = raw_boxes_payload(&chunk_bytes[1]);
    let samples = match receiver.accept_object(1, &raw) {
        LocmafObjectOutcome::Samples(samples) => samples,
        other => panic!("rawBoxes Object から sample を取り出せること: {other:?}"),
    };
    assert_eq!(samples.len(), 1);
    assert_eq!(
        samples[0].data, DELTA,
        "rawBoxes の sample データを写すこと"
    );
    // rawBoxes は参照状態を reset するため、次の delta は適用しない (§9.3)
    assert_eq!(
        receiver.accept_object(2, &payloads[2]),
        LocmafObjectOutcome::Dropped,
        "rawBoxes Object の後の delta を適用しないこと"
    );
    assert!(matches!(
        receiver.accept_object(
            3,
            &full_object_payload(&track, KEYFRAME, 2 * u64::from(SAMPLE_DURATION), 0)
        ),
        LocmafObjectOutcome::Samples(_)
    ));
}

/// composition time offset が 0 でない chunk を対応外として返すこと
#[test]
fn non_zero_composition_time_offset_is_unsupported() {
    let chunks = [(true, KEYFRAME)];
    let (track, _) = build_track(&chunks);
    let payload = full_object_payload(&track, KEYFRAME, 0, -1);
    let track = Arc::new(track);
    let mut receiver = LocmafGroupReceiver::new(track);
    assert_eq!(
        receiver.accept_object(0, &payload),
        LocmafObjectOutcome::UnsupportedCompositionOffset,
        "0 でない composition time offset を検出すること"
    );
}

/// CMAF Header から再構成の既定値と sample entry を取り出すこと
#[test]
fn init_segment_yields_track_defaults_and_sample_entry() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
        .expect("CMAF Header を解析できること");
    assert_eq!(track.track_defaults.track_id, 1, "単一 trak の track_ID");
    assert_eq!(
        track.track_defaults.timescale, TIMESCALE,
        "mdhd.timescale を取り出すこと"
    );
    assert_eq!(track.track_defaults.handler_type, *b"vide");
    assert!(!track.track_defaults.has_edit_list);
    assert!(
        matches!(track.sample_entry(), SampleEntry::Vp08(_)),
        "stsd の sample entry を取り出すこと"
    );
    assert!(
        track.video_config().is_none(),
        "VP8 は codec 設定を持たない"
    );
    assert_eq!(
        track.track_defaults.trex.default_sample_description_index, 1,
        "trex の既定値を取り出すこと"
    );
}

/// H.264 の avcC からレコード本体を取り出すこと
#[test]
fn avc1_sample_entry_yields_the_avcc_record() {
    let (init, _) = build_init_and_chunks_with_entry(&avc1_sample_entry(), &[(true, KEYFRAME)]);
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "avc1.640028")
        .expect("avc1 の CMAF Header を解析できること");
    let config = track.video_config().expect("avcC のレコード本体を持つこと");
    assert_eq!(config[0], 1, "configurationVersion から始まること");
    assert!(
        config.windows(3).any(|window| window == [0x67, 0x64, 0x00]),
        "SPS をレコード本体に含むこと"
    );
}

/// H.265 の hvcC からレコード本体を取り出すこと
#[test]
fn hvc1_sample_entry_yields_the_hvcc_record() {
    let (init, _) = build_init_and_chunks_with_entry(&hvc1_sample_entry(), &[(true, KEYFRAME)]);
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120")
        .expect("hvc1 の CMAF Header を解析できること");
    let config = track.video_config().expect("hvcC のレコード本体を持つこと");
    assert_eq!(config[0], 1, "configurationVersion から始まること");
}

/// Opus の dOps から OpusHead を取り出すこと
#[test]
fn opus_sample_entry_yields_an_opus_head() {
    let (init, _) = build_init_and_chunks_with_kind(
        TrackKind::Audio,
        &opus_sample_entry(),
        &[(true, KEYFRAME)],
    );
    let track = decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
        .expect("Opus の CMAF Header を解析できること");
    let head = track.opus_head().expect("dOps から OpusHead を作ること");
    assert_eq!(head.channel_count, 1);
    assert_eq!(head.input_sample_rate, 48_000);
    assert_eq!(head.pre_skip, 312);
}

/// `has_edit_list` が elst の有無で決まること
#[test]
fn has_edit_list_follows_the_elst_box() {
    // elst あり
    let (with_edit_list, _) = build_init_and_chunks_with_muxer(
        muxer_with_edit_list(),
        TrackKind::Video,
        &vp8_sample_entry(),
        &[(true, KEYFRAME)],
    );
    let track = decode_cmaf_init_segment(&with_edit_list, TrackRole::Video, TEST_CODEC)
        .expect("elst 付きの CMAF Header を解析できること");
    assert!(track.track_defaults.has_edit_list, "elst があれば true");

    // edts あり elst なし
    let (plain, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let without_elst = rewrite_moov(&plain, |moov| {
        moov.trak_boxes[0].edts_box = Some(EdtsBox {
            elst_box: None,
            unknown_boxes: Vec::new(),
        });
    });
    let track = decode_cmaf_init_segment(&without_elst, TrackRole::Video, TEST_CODEC)
        .expect("edts のみの CMAF Header を解析できること");
    assert!(
        !track.track_defaults.has_edit_list,
        "edts があっても elst が無ければ false"
    );

    // どちらもなし
    let track = decode_cmaf_init_segment(&plain, TrackRole::Video, TEST_CODEC)
        .expect("elst を持たない CMAF Header を解析できること");
    assert!(!track.track_defaults.has_edit_list);
}

/// moov を持たない入力は拒否すること
#[test]
fn init_segment_without_moov_is_rejected() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let range = find_moov_range(&init).expect("moov の範囲を求めること");
    let ftyp_only = &init[..range.start];
    let error = decode_cmaf_init_segment(ftyp_only, TrackRole::Video, TEST_CODEC)
        .expect_err("moov の無い入力を拒否すること");
    assert!(error.to_string().contains("moov"), "{error}");
}

/// trak が 1 つでなければ拒否すること
#[test]
fn init_segment_requires_a_single_trak() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let duplicated = rewrite_moov(&init, |moov: &mut MoovBox| {
        let trak = moov.trak_boxes[0].clone();
        moov.trak_boxes.push(trak);
    });
    let error = decode_cmaf_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
        .expect_err("trak が複数の入力を拒否すること");
    assert!(error.to_string().contains("exactly one trak"), "{error}");
}

/// trex が 1 つで track_ID が一致しなければ拒否すること
#[test]
fn init_segment_requires_a_single_matching_trex() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let duplicated = rewrite_moov(&init, |moov| {
        let trex = moov.mvex_box.as_ref().expect("mvex").trex_boxes[0].clone();
        moov.mvex_box.as_mut().expect("mvex").trex_boxes.push(trex);
    });
    let error = decode_cmaf_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
        .expect_err("trex が複数の入力を拒否すること");
    assert!(error.to_string().contains("exactly one trex"), "{error}");

    let mismatched = rewrite_moov(&init, |moov| {
        moov.mvex_box.as_mut().expect("mvex").trex_boxes[0].track_id = 99;
    });
    let error = decode_cmaf_init_segment(&mismatched, TrackRole::Video, TEST_CODEC)
        .expect_err("track_ID が一致しない入力を拒否すること");
    assert!(error.to_string().contains("does not match"), "{error}");
}

/// stsd の entry が 1 つでなければ拒否すること
#[test]
fn init_segment_requires_a_single_sample_entry() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let duplicated = rewrite_moov(&init, |moov| {
        let entry = moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
            .clone();
        moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries
            .push(entry);
    });
    let error = decode_cmaf_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
        .expect_err("stsd の entry が複数の入力を拒否すること");
    assert!(
        error.to_string().contains("exactly one sample entry"),
        "{error}"
    );
}

/// handler type が role と一致しなければ拒否すること
#[test]
fn init_segment_requires_the_handler_to_match_the_role() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let audio_handler = rewrite_moov(&init, |moov| {
        moov.trak_boxes[0].mdia_box.hdlr_box.handler_type = *b"soun";
    });
    let error = decode_cmaf_init_segment(&audio_handler, TrackRole::Video, TEST_CODEC)
        .expect_err("role と handler が一致しない入力を拒否すること");
    assert!(error.to_string().contains("handler type"), "{error}");
}

/// catalog の codec と sample entry の種類が一致しなければ拒否すること
#[test]
fn init_segment_requires_the_catalog_codec_to_match_the_sample_entry() {
    let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
    let error = decode_cmaf_init_segment(&init, TrackRole::Video, "vp09.00.10.08")
        .expect_err("codec と sample entry が一致しない入力を拒否すること");
    assert!(error.to_string().contains("does not match"), "{error}");
}

/// avcC に SPS / PPS が無ければ拒否すること
#[test]
fn init_segment_rejects_avcc_without_parameter_sets() {
    let (init, _) = build_init_and_chunks_with_entry(&avc1_sample_entry(), &[(true, KEYFRAME)]);
    let without_sps = rewrite_moov(&init, |moov| {
        if let SampleEntry::Avc1(entry) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
        {
            entry.avcc_box.sps_list.clear();
        }
    });
    let error = decode_cmaf_init_segment(&without_sps, TrackRole::Video, "avc1.640028")
        .expect_err("SPS の無い avcC を拒否すること");
    assert!(error.to_string().contains("SPS"), "{error}");
}

/// hvcC に VPS / SPS / PPS が無ければ拒否すること
#[test]
fn init_segment_rejects_hvcc_without_parameter_sets() {
    let (init, _) = build_init_and_chunks_with_entry(&hvc1_sample_entry(), &[(true, KEYFRAME)]);
    let without_arrays = rewrite_moov(&init, |moov| {
        if let SampleEntry::Hvc1(entry) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
        {
            entry.hvcc_box.nalu_arrays.clear();
        }
    });
    let error = decode_cmaf_init_segment(&without_arrays, TrackRole::Video, "hvc1.1.6.L120")
        .expect_err("パラメータセットの無い hvcC を拒否すること");
    assert!(error.to_string().contains("VPS"), "{error}");
}
