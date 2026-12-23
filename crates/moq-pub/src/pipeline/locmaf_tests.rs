//! LOCMAF の Object 選択 (full / delta) のテスト

use super::*;
use shiguredo_moqt::locmaf::{LocmafHeaderKind, LocmafTrexDefaults};

/// テスト用の再構成既定値
fn track_defaults() -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: 1,
        timescale: 90_000,
        handler_type: *b"vide",
        has_edit_list: false,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 3_000,
            default_sample_size: 5,
            default_sample_flags: 0,
        },
        tenc: None,
    }
}

/// テスト用の 1 sample の chunk を作る
fn chunk(sequence_number: u32, base_media_decode_time: u64) -> LocmafChunk {
    LocmafChunk {
        sample_count: 1,
        base_media_decode_time,
        sequence_number,
        sample_description_index: 1,
        sample_durations: vec![3_000],
        sample_sizes: vec![5],
        sample_flags: vec![0],
        composition_time_offsets: vec![0],
        cenc: None,
        gen_boxes: Vec::new(),
        mdat_payload: b"abcde".to_vec().into(),
    }
}

/// テスト用の音声 track の再構成既定値
///
/// draft-einarsson-moq-locmaf-02 §15.6: handler type が `vide` でない track の canonical
/// trun version は composition time offset だけで決まる。
fn audio_track_defaults() -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: 1,
        timescale: 48_000,
        handler_type: *b"soun",
        has_edit_list: false,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 960,
            default_sample_size: 5,
            default_sample_flags: 0,
        },
        tenc: None,
    }
}

/// テスト用の 1 sample の音声 chunk を作る
fn audio_chunk(sequence_number: u32, base_media_decode_time: u64) -> LocmafChunk {
    LocmafChunk {
        sample_count: 1,
        base_media_decode_time,
        sequence_number,
        sample_description_index: 1,
        sample_durations: vec![960],
        sample_sizes: vec![5],
        sample_flags: vec![0],
        composition_time_offsets: vec![0],
        cenc: None,
        gen_boxes: Vec::new(),
        mdat_payload: b"abcde".to_vec().into(),
    }
}

/// 音声 track でも group の最初は full、続く chunk は delta になること
///
/// draft-einarsson-moq-locmaf-02 §3 / §7.1: group の最初の moof を持つ Object は完全な
/// 参照を持つ full header でなければならない。以降は直前の chunk との差分でよい。
/// track 種別に依存しない規則であることを音声でも固定する。
#[test]
fn audio_chunks_use_a_full_header_first_and_delta_afterwards() {
    let mut state = LocmafGroupState::new(audio_track_defaults());
    let first =
        encode_locmaf_object(&mut state, &audio_chunk(1, 0)).expect("Object を組み立てられること");
    assert_eq!(
        first.header_kind(),
        Some(LocmafHeaderKind::Full),
        "音声 group の最初の chunk は full header であること"
    );
    let second = encode_locmaf_object(&mut state, &audio_chunk(2, 960))
        .expect("Object を組み立てられること");
    assert_eq!(
        second.header_kind(),
        Some(LocmafHeaderKind::Delta),
        "音声 group の 2 番目以降の chunk は delta header であること"
    );
}

/// 音声 chunk の BMDT が導出値と合わないとき full header で出し直すこと
///
/// draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
/// sample duration の合計から導出される。ずれた chunk は full header で出さなければ
/// ならない。
#[test]
fn an_audio_timeline_discontinuity_sends_a_full_header() {
    let mut state = LocmafGroupState::new(audio_track_defaults());
    encode_locmaf_object(&mut state, &audio_chunk(1, 0)).expect("Object を組み立てられること");
    // 直前の chunk の duration は 960 であるため、BMDT 3840 は導出値 960 と合わない
    let discontinuous = encode_locmaf_object(&mut state, &audio_chunk(2, 3_840))
        .expect("Object を組み立てられること");
    assert_eq!(
        discontinuous.header_kind(),
        Some(LocmafHeaderKind::Full),
        "ChunkMismatch の音声 chunk は full header になること"
    );
}

/// group の最初は full header、続く chunk は delta header になること
///
/// draft-einarsson-moq-locmaf-02 §3 / §7.1: group の最初の moof を持つ Object は完全な
/// 参照を持つ full header でなければならない。以降は直前の chunk との差分でよい。
#[test]
fn first_chunk_is_full_and_later_chunks_are_delta() {
    let mut state = LocmafGroupState::new(track_defaults());
    let first =
        encode_locmaf_object(&mut state, &chunk(1, 0)).expect("Object を組み立てられること");
    assert_eq!(
        first.header_kind(),
        Some(LocmafHeaderKind::Full),
        "group の最初の chunk は full header であること"
    );
    let second =
        encode_locmaf_object(&mut state, &chunk(2, 3_000)).expect("Object を組み立てられること");
    assert_eq!(
        second.header_kind(),
        Some(LocmafHeaderKind::Delta),
        "2 番目以降の chunk は delta header であること"
    );
    let third =
        encode_locmaf_object(&mut state, &chunk(3, 6_000)).expect("Object を組み立てられること");
    assert_eq!(
        third.header_kind(),
        Some(LocmafHeaderKind::Delta),
        "delta header が続くこと"
    );
}

/// segment (group) の切り替えで full header に戻ること
///
/// 1 group = 1 CMAF segment であるため、segment の先頭では `LocmafGroupState` を作り直し、
/// 最初の chunk を full header にする (draft-einarsson-moq-locmaf-02 §3)。
#[test]
fn a_new_group_starts_with_a_full_header() {
    let mut first_segment = LocmafGroupState::new(track_defaults());
    encode_locmaf_object(&mut first_segment, &chunk(1, 0)).expect("Object を組み立てられること");
    let second = encode_locmaf_object(&mut first_segment, &chunk(2, 3_000))
        .expect("Object を組み立てられること");
    assert_eq!(
        second.header_kind(),
        Some(LocmafHeaderKind::Delta),
        "同じ segment の 2 番目の chunk は delta であること"
    );

    // segment の切り替えは新しい group state を作り直す
    let mut second_segment = LocmafGroupState::new(track_defaults());
    let first = encode_locmaf_object(&mut second_segment, &chunk(3, 6_000))
        .expect("Object を組み立てられること");
    assert_eq!(
        first.header_kind(),
        Some(LocmafHeaderKind::Full),
        "segment の先頭の chunk は full header に戻ること"
    );
}

/// BMDT が導出値と合わない chunk は full header で出し直すこと
///
/// draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
/// sample duration の合計から導出される。ずれた chunk (splice など) は full header で
/// 出さなければならない。
#[test]
fn a_timeline_discontinuity_sends_a_full_header() {
    let mut state = LocmafGroupState::new(track_defaults());
    encode_locmaf_object(&mut state, &chunk(1, 0)).expect("Object を組み立てられること");
    // 直前の chunk の duration は 3000 であるため、BMDT 9000 は導出値 3000 と合わない
    let discontinuous =
        encode_locmaf_object(&mut state, &chunk(2, 9_000)).expect("Object を組み立てられること");
    assert_eq!(
        discontinuous.header_kind(),
        Some(LocmafHeaderKind::Full),
        "ChunkMismatch の chunk は full header になること"
    );
    // full header で参照を作り直したため、次の chunk は再び delta になる
    let next =
        encode_locmaf_object(&mut state, &chunk(3, 12_000)).expect("Object を組み立てられること");
    assert_eq!(
        next.header_kind(),
        Some(LocmafHeaderKind::Delta),
        "full header の後は delta header に戻ること"
    );
}

/// rawBoxes の直後は full header に戻ること
///
/// draft-einarsson-moq-locmaf-02 §9.3: rawBoxes Object は in-group の参照状態を捨てる。
/// 次の moof を持つ Object は full header でなければならない。
#[test]
fn raw_boxes_reset_returns_to_a_full_header() {
    let mut state = LocmafGroupState::new(track_defaults());
    encode_locmaf_object(&mut state, &chunk(1, 0)).expect("Object を組み立てられること");
    state.reset();
    let after_reset =
        encode_locmaf_object(&mut state, &chunk(2, 3_000)).expect("Object を組み立てられること");
    assert_eq!(
        after_reset.header_kind(),
        Some(LocmafHeaderKind::Full),
        "rawBoxes の直後の chunk は full header になること"
    );
}
