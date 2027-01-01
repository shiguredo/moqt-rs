//! locmaf の cmaf object の単体テスト

use std::sync::Arc;

use super::test_support::*;
use super::*;
use moq_codec::emsg::EventMessagePresentationTime;
use shiguredo_mp4::TrackKind;
use shiguredo_mp4::boxes::MoovBox;

/// テスト用のキーフレームのデータ
const KEYFRAME: &[u8] = b"keyframe";
/// テスト用の delta sample のデータ
const DELTA: &[u8] = b"delta";
/// テスト用のもう 1 つの delta sample のデータ
const DELTA2: &[u8] = b"delta2";

/// テスト用の cmaf の track を作る
fn build_cmaf_track(entry: &SampleEntry, kind: TrackKind) -> Arc<CmafTrack> {
    let (init, _) = build_init_and_chunks_with_kind(kind, entry, &[(true, KEYFRAME)]);
    Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("テスト用の cmaf の track を組み立てられること"),
    )
}

/// テスト用の Event Message Box (`emsg`) を作る
fn event_message(
    scheme_id_uri: &str,
    value: &str,
    id: u32,
    presentation_time: EventMessagePresentationTime,
    message_data: &[u8],
) -> EventMessage {
    EventMessage {
        flags: 0,
        scheme_id_uri: scheme_id_uri.to_string(),
        value: value.to_string(),
        timescale: TIMESCALE,
        presentation_time,
        event_duration: SAMPLE_DURATION,
        id,
        message_data: message_data.to_vec(),
    }
}

/// 複数の CMAF Chunk を持つ Object を分割して demux できること
///
/// draft-ietf-moq-cmsf-02 §3.3 は 1 Object に複数の CMAF Chunk を許す。`Fmp4SegmentDemuxer`
/// は 1 回に 1 組しか処理できないため、呼び出し側が box の境界で分割する。
#[test]
fn multiple_chunks_are_split_and_demuxed() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_chunks_with_entry(
        &entry,
        &[(true, KEYFRAME), (false, DELTA), (false, DELTA2)],
    );
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    // 2 chunk を 1 Object にまとめる
    let mut payload = chunks[0].clone();
    payload.extend_from_slice(&chunks[1]);
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
    let samples = cmaf_samples(receiver.accept_object(0, &payload));
    assert_eq!(samples.len(), 2, "2 chunk から 2 sample を取り出すこと");
    assert_eq!(
        samples[0].data, KEYFRAME,
        "1 つ目の chunk の sample を写すこと"
    );
    assert_eq!(
        samples[1].data, DELTA,
        "2 つ目の chunk の sample を写すこと"
    );
    assert_eq!(
        samples[0].decode_time, 0,
        "先頭 sample の DTS は 0 であること"
    );
    assert_eq!(
        samples[1].decode_time,
        u64::from(SAMPLE_DURATION),
        "2 つ目の DTS は直前の sample の尺だけ進むこと"
    );
    assert!(
        samples[0].keyframe,
        "先頭の sample はキーフレームであること"
    );
    assert!(!samples[1].keyframe, "delta chunk はキーフレームでないこと");
}

/// cmaf の Object の sample が入力の `Bytes` の範囲を共有すること
#[test]
fn cmaf_samples_share_input_allocation() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let input = Bytes::from(chunks[0].clone());
    let start = input.as_ptr() as usize;
    let end = start + input.len();
    let mut receiver = CmafObjectReceiver::new(track);
    let samples = cmaf_samples(receiver.accept_object_bytes(0, &input));
    assert!(!samples.is_empty(), "cmaf Object は sample を返すこと");
    for sample in &samples {
        let ptr = sample.data.as_ptr() as usize;
        assert!(
            ptr >= start && ptr < end,
            "cmaf Object の sample が入力の Bytes の範囲を共有すること"
        );
    }
}

/// moof の前の prft を直後の組に対応づけて分割できること
///
/// ISO/IEC 14496-12:2022 §8.16.5.1: `prft` は次の `moof` の前に置かれる。
/// `Fmp4SegmentDemuxer` は `moof` の前の box を種別を問わず読み飛ばすため、直後の組に
/// 含めて渡す。分割と検証の関数は組ごとの prft を返すだけで、時刻の換算はしない。
#[test]
fn prft_before_moof_is_included_in_the_segment() {
    let entry = vp8_sample_entry();
    let (init, chunks) =
        build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME), (false, DELTA)]);
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    // 1 つ目の chunk の末尾に prft を置き、2 つ目の組に含める
    let mut payload = chunks[0].clone();
    payload.extend_from_slice(&prft_box(1));
    payload.extend_from_slice(&chunks[1]);
    assert_eq!(
        split_media_segments(&payload)
            .expect("prft を含む Object を分割できること")
            .len(),
        2,
        "prft は次の組に含めて 2 組に分割すること"
    );
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
    let segments = match receiver.accept_object(0, &payload) {
        CmafObjectOutcome::Segments(segments) => segments,
        other => panic!("prft を含む Object から sample を取り出せること: {other:?}"),
    };
    assert_eq!(segments.len(), 2, "2 組に分割すること");
    assert_eq!(
        segments[0].prft,
        CmafSegmentPrft::None,
        "1 つ目の組は prft を持たないこと"
    );
    assert!(
        matches!(segments[1].prft, CmafSegmentPrft::Correspondence(_)),
        "prft を直後の組に対応づけること"
    );
    assert_eq!(segments[0].samples.len(), 1, "1 組目は 1 sample であること");
    assert_eq!(segments[1].samples.len(), 1, "2 組目は 1 sample であること");
    assert_eq!(segments[0].samples[0].data, KEYFRAME);
    assert_eq!(segments[1].samples[0].data, DELTA);
    assert!(
        segments
            .iter()
            .flat_map(|segment| &segment.samples)
            .all(|sample| sample.wall_clock_us.is_none()),
        "分割と検証の関数は時刻の換算をしないこと"
    );
}

/// moof より前の emsg を組ごとに出現順で取り出すこと
///
/// ISO/IEC 23009-1:2022 の Event Message Box は moof の前に置かれ、直後の CMAF Chunk の
/// イベントを運ぶ。1 つの組に複数の emsg を置け、複数の組がある Object ではそれぞれの
/// 組へ割り当てる。emsg が無い組は空のままにする。
#[test]
fn emsg_boxes_are_parsed_in_order_for_each_segment() {
    let entry = vp8_sample_entry();
    let (init, chunks) =
        build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME), (false, DELTA)]);
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let first = event_message(
        "urn:example:first",
        "",
        1,
        EventMessagePresentationTime::Delta(1_500),
        b"first-data",
    );
    let second = event_message(
        "urn:example:second",
        "value",
        2,
        EventMessagePresentationTime::Absolute(2_500),
        b"second-data",
    );
    let third = event_message(
        "urn:example:third",
        "",
        3,
        EventMessagePresentationTime::Delta(3_500),
        &[],
    );
    let mut payload = first
        .encode_box()
        .expect("1 つ目の emsg を組み立てられること");
    payload.extend_from_slice(&chunks[0]);
    payload.extend_from_slice(
        &second
            .encode_box()
            .expect("2 つ目の emsg を組み立てられること"),
    );
    payload.extend_from_slice(
        &third
            .encode_box()
            .expect("3 つ目の emsg を組み立てられること"),
    );
    payload.extend_from_slice(&chunks[1]);

    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
    let segments = expect_segments(receiver.accept_object(0, &payload));
    assert_eq!(segments.len(), 2, "2 つの CMAF Chunk に分割すること");
    assert_eq!(
        segments[0].event_messages,
        vec![first],
        "1 つ目の組は直後の moof の emsg だけを持つこと"
    );
    assert_eq!(
        segments[1].event_messages,
        vec![second, third],
        "2 つ目の組は 2 つの emsg を出現順に持つこと"
    );
    assert_eq!(segments[0].samples[0].data, KEYFRAME);
    assert_eq!(segments[1].samples[0].data, DELTA);
    assert_eq!(segments[0].prft, CmafSegmentPrft::None);
    assert_eq!(segments[1].prft, CmafSegmentPrft::None);

    // emsg が無い Object では event_messages は空のままである
    let mut plain_receiver = CmafObjectReceiver::new(track);
    let plain_segments = expect_segments(plain_receiver.accept_object(0, &chunks[0]));
    assert!(
        plain_segments[0].event_messages.is_empty(),
        "emsg が無い組は event_messages を空にすること"
    );
}

/// 不正な emsg をその box だけ読み飛ばし、media と他の emsg を壊さないこと
///
/// version 不正など decode に失敗する emsg と、box size が FullBox header より小さい
/// emsg を正常な emsg の間に置いても、sample と後続の正常な emsg は残る。警告ログは出るが
/// Object は受理される。
#[test]
fn malformed_emsg_is_skipped_without_affecting_media_or_later_events() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let first = event_message(
        "urn:example:first",
        "",
        1,
        EventMessagePresentationTime::Delta(1_500),
        b"first-data",
    );
    let last = event_message(
        "urn:example:last",
        "value",
        2,
        EventMessagePresentationTime::Absolute(2_500),
        b"last-data",
    );
    // version を 2 に壊した emsg (box の size と枠は正しい)
    let mut invalid_version = event_message(
        "urn:example:invalid",
        "",
        3,
        EventMessagePresentationTime::Delta(0),
        &[],
    )
    .encode_box()
    .expect("壊す前の emsg を組み立てられること");
    invalid_version[8] = 2;
    // size を box header と同じ 8 バイトにした emsg (FullBox header より小さい)
    let mut invalid_size = 8u32.to_be_bytes().to_vec();
    invalid_size.extend_from_slice(b"emsg");

    let mut payload = first
        .encode_box()
        .expect("1 つ目の emsg を組み立てられること");
    payload.extend_from_slice(&invalid_version);
    payload.extend_from_slice(&invalid_size);
    payload.extend_from_slice(
        &last
            .encode_box()
            .expect("2 つ目の emsg を組み立てられること"),
    );
    payload.extend_from_slice(&chunks[0]);

    let mut receiver = CmafObjectReceiver::new(track);
    let segments = expect_segments(receiver.accept_object(0, &payload));
    assert_eq!(segments[0].event_messages, vec![first, last]);
    assert_eq!(
        segments[0].samples.len(),
        1,
        "不正な emsg で sample を失わないこと"
    );
    assert_eq!(segments[0].samples[0].data, KEYFRAME);
}

/// moof + mdat の組を持たない Object を破棄すること
///
/// CMSF-02 §3.3: cmaf の Object は 1 つ以上の CMAF Chunk を含む。空の Object と、
/// moof だけを持つ (mdat が無い) Object はどちらも破棄する。
#[test]
fn object_without_a_moof_mdat_pair_is_dropped() {
    let entry = vp8_sample_entry();
    let track = build_cmaf_track(&entry, TrackKind::Video);
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
    assert_eq!(
        receiver.accept_object(0, &[]),
        CmafObjectOutcome::Dropped,
        "空の Object を破棄すること"
    );
    let mut free_only = free_box();
    free_only.extend_from_slice(&free_box());
    assert_eq!(
        receiver.accept_object(0, &free_only),
        CmafObjectOutcome::Dropped,
        "moof + mdat を持たない Object を破棄すること"
    );
    let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let moof_without_mdat = chunks[0][..moof_range(&chunks[0]).end].to_vec();
    assert_eq!(
        receiver.accept_object(0, &moof_without_mdat),
        CmafObjectOutcome::Dropped,
        "mdat を持たない Object を破棄すること"
    );
}

/// media trak 以外の track_ID の traf を含む Object を破棄すること
///
/// CMSF-02 §3.3: cmaf の Object は単一の track だけを運ぶ。`Fmp4SegmentDemuxer` は init
/// segment で読み飛ばしたトラックの traf を黙って捨てるため、moof の traf を直接照合する。
/// traf の数は問わない (同じトラックの traf を複数置ける)。
#[test]
fn object_with_a_traf_for_another_track_is_dropped() {
    let entry = vp8_sample_entry();
    let track = build_cmaf_track(&entry, TrackKind::Video);
    let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

    let other_track = rewrite_chunk_moof(&chunks[0], |moof| {
        moof.traf_boxes[0].tfhd_box.track_id = 99;
    });
    assert_eq!(
        receiver.accept_object(0, &other_track),
        CmafObjectOutcome::Dropped,
        "track_ID が一致しない traf を含む Object を破棄すること"
    );

    // 同じトラックの traf が複数あっても受け付ける
    let duplicated = rewrite_chunk_moof(&chunks[0], |moof| {
        let traf = moof.traf_boxes[0].clone();
        moof.traf_boxes.push(traf);
    });
    assert!(
        matches!(
            receiver.accept_object(0, &duplicated),
            CmafObjectOutcome::Segments(_)
        ),
        "同じトラックの traf が複数あっても受理すること"
    );
}

/// traf を持たない moof を含む Object を破棄すること
///
/// CMSF-02 §3.3: moof は mfhd と、track_ID が一致する traf を持たなければならない。
/// moof + mdat の組が 1 つあっても、traf が 0 個なら単一の track を運ぶ CMAF chunk では
/// ないため破棄する。Group の先頭 Object かどうかには依存しない。
#[test]
fn object_with_a_moof_without_traf_is_dropped() {
    let entry = vp8_sample_entry();
    let track = build_cmaf_track(&entry, TrackKind::Video);
    let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

    let without_traf = rewrite_chunk_moof(&chunks[0], |moof| {
        moof.traf_boxes.clear();
    });
    assert_eq!(
        receiver.accept_object(0, &without_traf),
        CmafObjectOutcome::Dropped,
        "traf を持たない moof を含む Object を破棄すること"
    );
    // Group 先頭以外の Object でも同じく破棄する
    assert_eq!(
        receiver.accept_object(1, &without_traf),
        CmafObjectOutcome::Dropped,
        "Group 先頭以外でも traf を持たない moof を含む Object を破棄すること"
    );
}

/// Group の先頭 Object の先頭 sample がキーフレームでなければ破棄すること
///
/// CMSF-02 §3.4: Group の先頭 Object はキーフレーム (SAP type 1 / 2) から始まる。
#[test]
fn group_leading_object_without_a_keyframe_is_dropped() {
    let entry = vp8_sample_entry();
    let track = build_cmaf_track(&entry, TrackKind::Video);
    let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(false, DELTA)]);
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
    assert_eq!(
        receiver.accept_object(0, &chunks[0]),
        CmafObjectOutcome::Dropped,
        "Group 先頭の非キーフレームを破棄すること"
    );
    // 2 つ目以降の Object はキーフレームでなくても受け付ける
    assert!(
        matches!(
            receiver.accept_object(1, &chunks[0]),
            CmafObjectOutcome::Segments(_)
        ),
        "2 つ目以降の Object はキーフレームでなくても受理すること"
    );
}

/// 0 でない composition time offset を対応外として返すこと
///
/// B フレームは CMSF の違反ではないため、Object の破棄ではなく track の対応外として扱う。
#[test]
fn non_zero_composition_offset_is_unsupported() {
    let entry = vp8_sample_entry();
    let (init, chunk) = build_init_and_chunk_with_composition_offset(
        TrackKind::Video,
        &entry,
        true,
        KEYFRAME,
        Some(-3_000),
    );
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let mut receiver = CmafObjectReceiver::new(track);
    assert_eq!(
        receiver.accept_object(0, &chunk),
        CmafObjectOutcome::UnsupportedCompositionOffset,
        "0 でない composition time offset を検出すること"
    );
}

/// 1 Object に複数の sample があるとき、sample ごとの DTS を返すこと
///
/// CMSF-02 §3.3 は 1 Object に複数の sample を許す。`Fmp4SegmentMuxer` に複数の `Sample` を
/// 渡して 1 つの moof に複数 sample を持つ Object を組み、sample ごとの decode time を
/// 確かめる。
#[test]
fn an_object_with_multiple_samples_reports_each_dts() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_multi_sample_chunks(
        TrackKind::Video,
        &entry,
        &[&[(true, KEYFRAME), (false, DELTA), (false, DELTA2)]],
    );
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let mut receiver = CmafObjectReceiver::new(track);
    let samples = cmaf_samples(receiver.accept_object(0, &chunks[0]));
    assert_eq!(samples.len(), 3, "1 Object から 3 sample を取り出すこと");
    let expected: Vec<u64> = (0..3)
        .map(|index| u64::from(SAMPLE_DURATION) * index)
        .collect();
    assert_eq!(
        samples
            .iter()
            .map(|sample| sample.decode_time)
            .collect::<Vec<_>>(),
        expected,
        "sample ごとの DTS が尺の累積になること"
    );
    assert_eq!(samples[0].data, KEYFRAME);
    assert_eq!(samples[1].data, DELTA);
    assert_eq!(samples[2].data, DELTA2);
}

/// track の情報 (mdhd の timescale) を init segment から取ること
#[test]
fn track_information_comes_from_the_init_segment() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let rewritten = rewrite_moov(&init, |moov: &mut MoovBox| {
        moov.trak_boxes[0].mdia_box.mdhd_box.timescale =
            std::num::NonZeroU32::new(48_000).expect("timescale は非ゼロであること");
    });
    let track = Arc::new(
        decode_cmaf_init_segment(&rewritten, TrackRole::Video, TEST_CODEC)
            .expect("書き換えた CMAF Header を解析できること"),
    );
    assert_eq!(
        track.track_defaults().timescale,
        48_000,
        "mdhd の timescale を init segment から取ること"
    );
    let mut receiver = CmafObjectReceiver::new(track);
    assert!(
        matches!(
            receiver.accept_object(0, &chunks[0]),
            CmafObjectOutcome::Segments(_)
        ),
        "書き換えた init segment の track でも Object を demux できること"
    );
}

/// 不正な prft を「不正」として返すこと
///
/// ISO/IEC 14496-12:2022 §8.16.5: 長さと version が構造に合わない prft、
/// reference_track_ID が media trak と一致しない prft、flags が live capture の時刻を
/// 表さない prft は「不正」として返す。呼び出し側は prft が無いものとして扱う。
#[test]
fn invalid_prft_is_reported_as_invalid() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

    // 正しい prft は受理できる
    let mut valid = capture_prft_box(1, 0);
    valid.extend_from_slice(&chunks[0]);
    let outcome = receiver.accept_object(0, &valid);
    match expect_first_segment_prft(&outcome) {
        CmafSegmentPrft::Correspondence(prft) => {
            assert_eq!(prft.reference_track_id, 1, "reference_track_ID を読むこと");
        }
        other => panic!("正しい prft を受理すること: {other:?}"),
    }

    // flags が live capture の値でない (24 の下位バイトを 0 にする)
    let mut wrong_flags = capture_prft_box(1, 0);
    wrong_flags[11] = 0;
    let mut payload = wrong_flags;
    payload.extend_from_slice(&chunks[0]);
    let outcome = receiver.accept_object(0, &payload);
    assert_invalid_prft(&outcome, "flags");

    // reference_track_ID が media trak と一致しない
    let mut payload = capture_prft_box(99, 0);
    payload.extend_from_slice(&chunks[0]);
    let outcome = receiver.accept_object(0, &payload);
    assert_invalid_prft(&outcome, "track_ID");

    // version が 0 と 1 以外である
    let mut wrong_version = capture_prft_box(1, 0);
    wrong_version[8] = 2;
    let mut payload = wrong_version;
    payload.extend_from_slice(&chunks[0]);
    let outcome = receiver.accept_object(0, &payload);
    assert_invalid_prft(&outcome, "version");

    // version 1 なのに 28 バイトである (長さが構造に合わない)
    let mut short = capture_prft_box(1, 0);
    short[0..4].copy_from_slice(&28u32.to_be_bytes());
    short.truncate(28);
    let mut payload = short;
    payload.extend_from_slice(&chunks[0]);
    let outcome = receiver.accept_object(0, &payload);
    assert_invalid_prft(&outcome, "32 bytes");
}

/// prft の対応を組の順に適用し、より新しい対応だけを保持すること
///
/// prft のある組はその対応で換算し、prft のない組はその時点で保持している対応で換算する。
/// 保持している対応より media_time が小さい prft はその組の換算にだけ使い、状態を
/// 更新しない。不正な prft は prft が無いものとして、保持している対応で換算する。
/// 対応を持つ前の組はメディア時刻のままになる。
#[test]
fn cmaf_prft_state_converts_segments_in_order_and_keeps_the_newest() {
    let entry = vp8_sample_entry();
    let (init, chunks) = build_init_and_chunks_with_entry(
        &entry,
        &[
            (true, KEYFRAME),
            (false, DELTA),
            (false, DELTA2),
            (false, b"delta3"),
            (false, b"delta4"),
            (false, b"delta5"),
            (false, b"delta6"),
        ],
    );
    let track = Arc::new(
        decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること"),
    );
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let state = CmafPrftState::new();
    let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

    // 1. prft のない組 → prft のある組。1 つ目は対応を持たないためメディア時刻のまま、
    // 2 つ目は media_time = 3,000 (DTS と同じ) の対応で壁時計になる
    let mut first = chunks[0].clone();
    first.extend_from_slice(&capture_prft_box(1, u64::from(SAMPLE_DURATION)));
    first.extend_from_slice(&chunks[1]);
    let mut segments = expect_segments(receiver.accept_object(0, &first));
    state.apply(&mut segments, timescale);
    assert_eq!(segments.len(), 2, "2 組に分割すること");
    assert_eq!(
        segments[0].samples[0].wall_clock_us, None,
        "対応を持つ前の組はメディア時刻のままであること"
    );
    assert_eq!(
        segments[1].samples[0].wall_clock_us,
        Some(i64::from(SAMPLE_DURATION)),
        "prft の media_time と同じ DTS は ntp_timestamp の時刻になること"
    );

    // 2. prft のない組は保持している対応で換算する。DTS 6,000 は media_time 3,000 から
    // 3,000 tick 進んでおり、90 kHz では 33,333 マイクロ秒になる
    let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 1, &chunks[2]);
    assert_eq!(
        wall_clock_us,
        vec![Some(i64::from(SAMPLE_DURATION) + 33_333)],
        "prft のない組を保持している対応で換算すること"
    );

    // 3. 保持している対応より media_time が小さい prft は、その組の換算にだけ使う
    let mut stale = capture_prft_box(1, 0);
    stale.extend_from_slice(&chunks[3]);
    let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 2, &stale);
    assert_eq!(
        wall_clock_us,
        vec![Some(100_000)],
        "古い prft でもその組の換算には使うこと (DTS 9,000 を media_time 0 から換算)"
    );

    // 4. 状態は media_time 3,000 の対応のままである。DTS 12,000 は 9,000 tick 進む
    let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 3, &chunks[4]);
    assert_eq!(
        wall_clock_us,
        vec![Some(i64::from(SAMPLE_DURATION) + 100_000)],
        "古い prft で保持している対応を戻さないこと"
    );

    // 5. 不正な prft は prft が無いものとして扱い、保持している対応で換算する
    let mut invalid = capture_prft_box(1, 0);
    invalid[11] = 0;
    invalid.extend_from_slice(&chunks[5]);
    let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 4, &invalid);
    assert_eq!(
        wall_clock_us,
        vec![Some(i64::from(SAMPLE_DURATION) + 133_333)],
        "不正な prft は保持している対応で換算すること"
    );

    // 6. prft を一度も読んでいない track の組はメディア時刻のままである
    let fresh_state = CmafPrftState::new();
    let wall_clock_us = apply_prft_to_chunk(&mut receiver, &fresh_state, 5, &chunks[6]);
    assert_eq!(
        wall_clock_us,
        vec![None],
        "prft を一度も読んでいない track はメディア時刻のままであること"
    );
}

/// テスト用: 分割結果の先頭の組の prft を返す
fn expect_first_segment_prft(outcome: &CmafObjectOutcome) -> &CmafSegmentPrft {
    match outcome {
        CmafObjectOutcome::Segments(segments) => &segments[0].prft,
        other => panic!("cmaf の Object を分割できること: {other:?}"),
    }
}

/// テスト用: 分割結果を返す
fn expect_segments(outcome: CmafObjectOutcome) -> Vec<CmafObjectSegment> {
    match outcome {
        CmafObjectOutcome::Segments(segments) => segments,
        other => panic!("cmaf の Object を分割できること: {other:?}"),
    }
}

/// テスト用: prft が不正として返ることを確かめる
fn assert_invalid_prft(outcome: &CmafObjectOutcome, expected_reason: &str) {
    match expect_first_segment_prft(outcome) {
        CmafSegmentPrft::Invalid(reason) => assert!(
            reason.contains(expected_reason),
            "不正の理由に {expected_reason} を含むこと: {reason}"
        ),
        other => panic!("不正な prft を Invalid として返すこと: {other:?}"),
    }
}

/// テスト用: 1 chunk の Object に prft の状態を適用し、sample ごとの壁時計を返す
fn apply_prft_to_chunk(
    receiver: &mut CmafObjectReceiver,
    state: &CmafPrftState,
    object_id: u64,
    payload: &[u8],
) -> Vec<Option<i64>> {
    let mut segments = expect_segments(receiver.accept_object(object_id, payload));
    state.apply(
        &mut segments,
        NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
    );
    segments
        .into_iter()
        .flat_map(|segment| segment.samples)
        .map(|sample| sample.wall_clock_us)
        .collect()
}
