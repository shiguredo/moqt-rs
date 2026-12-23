use super::*;

#[test]
fn canonical_full_object_bytes_for_varying_sizes() {
    // §11.1 / §15.9: sizes が揃っていない chunk は ID 1 (trunSampleSizes) に先頭 n-1 個を
    // 運ぶ。duration は trex の既定値と同じ、flags と composition time offset は全て 0、
    // sequence number も 0 なので、field は ID 1、ID 10、ID 14 だけになる。
    let chunk = audio_chunk(&[100, 120], &[1024, 1024]);
    let mut state = LocmafGroupState::new(audio_defaults());
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    let bytes = object.encode().expect("encode に成功すること");

    let mut expected = vec![
        0x02, // element_type 2 (locmafFullHeader)
        0x07, // properties_length 7
        0x01, 0x01, 0x64, // ID 1: byte_length 1, 値 100 の vi64
        0x0A, 0x00, // ID 10 (tfdtBaseMediaDecodeTime) = 0
        0x0E, 0x02, // ID 14 (trunSampleCount) = 2
    ];
    expected.extend_from_slice(&[0xAB; 220]);
    assert_eq!(bytes, expected);

    // decode し直しても同じ正規形になる (§15.9)
    assert_eq!(
        roundtrip_object(&object)
            .encode()
            .expect("encode に成功すること"),
        bytes
    );
}

#[test]
fn canonical_full_omits_fields_that_match_the_trex_defaults() {
    // §11.1: duration は trex と同じ 1024、size は全 sample 同じで trex と同じ 50、flags も
    // trex と同じ 0 なので、追加の field を出さず ID 10 と ID 14 だけになる。
    let mut state = LocmafGroupState::new(audio_defaults_with_sample_size(50));
    let chunk = audio_chunk(&[50, 50], &[1024, 1024]);
    let bytes = state
        .encode_full(&chunk)
        .expect("full encode に成功すること")
        .encode()
        .expect("encode に成功すること");

    let mut expected = vec![
        0x02, // element_type 2
        0x04, // properties_length 4
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    expected.extend_from_slice(&[0xAB; 100]);
    assert_eq!(bytes, expected);
}

#[test]
fn canonical_full_emits_sequence_number_and_sample_description_index() {
    // §11.1: sequence number が 0 でなければ ID 18、sample description index が trex の
    // 既定値と違えば ID 2 を出す。
    let mut state = LocmafGroupState::new(audio_defaults_with_sample_size(50));
    let mut chunk = audio_chunk(&[50, 50], &[1024, 1024]);
    chunk.sequence_number = 7;
    chunk.sample_description_index = 2;
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, // element_type 2
        0x08, // properties_length 8
        0x02, 0x02, // ID 2 (tfhdSampleDescriptionIndex) = 2
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x12, 0x07, // ID 18 (mfhdSequenceNumber) = 7
    ];
    expected.extend_from_slice(&[0xAB; 100]);
    assert_eq!(object.encode().expect("encode に成功すること"), expected);

    let applied = apply_full_with(
        &roundtrip_object(&object)
            .encode()
            .expect("encode に成功すること"),
        &audio_defaults_with_sample_size(50),
    )
    .expect("適用できること");
    assert_eq!(applied.sequence_number, 7);
    assert_eq!(applied.sample_description_index, 2);
}

#[test]
fn canonical_full_emits_default_duration_when_it_differs_from_trex() {
    // §11.1: duration が全 sample 同じで trex の既定値と違う場合は ID 4 に集約する。
    let mut state = LocmafGroupState::new(audio_defaults_with_sample_size(50));
    let chunk = audio_chunk(&[50, 50], &[512, 512]);
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, // element_type 2
        0x07, // properties_length 7
        0x04, 0x82, 0x00, // ID 4 (tfhdDefaultSampleDuration) = 512
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    expected.extend_from_slice(&[0xAB; 100]);
    assert_eq!(object.encode().expect("encode に成功すること"), expected);

    let applied = apply_full_with(
        &object.encode().expect("encode に成功すること"),
        &audio_defaults_with_sample_size(50),
    )
    .expect("適用できること");
    assert_eq!(applied.sample_durations, vec![512, 512]);
}

#[test]
fn canonical_full_emits_first_sample_flags_when_only_the_first_differs() {
    // §11.1: flags が全 sample 同じではなく、先頭だけ異なり残りが同じなら ID 12 に先頭の
    // flags を出す。残りの flags は trex と同じ 0 なので ID 8 は出ない。
    let mut state = LocmafGroupState::new(audio_defaults_with_sample_size(50));
    let mut chunk = audio_chunk(&[50, 50], &[1024, 1024]);
    chunk.sample_flags = vec![0x0200_0000, 0];
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, // element_type 2
        0x09, // properties_length 9
        0x0A, 0x00, // ID 10 = 0
        0x0C, 0xE2, 0x00, 0x00, 0x00, // ID 12 (trunFirstSampleFlags) = 0x02000000
        0x0E, 0x02, // ID 14 = 2
    ];
    expected.extend_from_slice(&[0xAB; 100]);
    assert_eq!(object.encode().expect("encode に成功すること"), expected);

    let applied = apply_full_with(
        &object.encode().expect("encode に成功すること"),
        &audio_defaults_with_sample_size(50),
    )
    .expect("適用できること");
    assert_eq!(applied.sample_flags, vec![0x0200_0000, 0]);
}

#[test]
fn canonical_full_emits_per_sample_flags_when_they_differ_across_samples() {
    // §11.1: 全 sample 同じにも先頭だけ異なる形にも集約できない flags は ID 7 に
    // 全 sample 分を運ぶ。sizes は全 sample 同じ 10 で trex の既定値 0 と違うので ID 6 も出る。
    let mut state = LocmafGroupState::new(audio_defaults());
    let mut chunk = audio_chunk(&[10, 10, 10], &[1024, 1024, 1024]);
    chunk.sample_flags = vec![1, 2, 3];
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, // element_type 2
        0x0B, // properties_length 11
        0x06, 0x0A, // ID 6 (tfhdDefaultSampleSize) = 10
        0x07, 0x03, 0x01, 0x02, 0x03, // ID 7 (trunSampleFlags): length 3, values 1, 2, 3
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x03, // ID 14 = 3
    ];
    expected.extend_from_slice(&[0xAB; 30]);
    assert_eq!(object.encode().expect("encode に成功すること"), expected);

    let applied = apply_full(
        &roundtrip_object(&object)
            .encode()
            .expect("encode に成功すること"),
    )
    .expect("適用できること");
    assert_eq!(applied.sample_flags, vec![1, 2, 3]);
}

#[test]
fn canonical_delta_encodes_changed_sample_sizes() {
    // §12.1 / §15.9: delta header は参照状態から変わった field だけを運ぶ。
    // size のリストは前の [100] に対する差分 100 を zigzag(100) = 200 として運ぶ。
    // sequence number は 0 → 1 なので step が変わり、ID 20 に zigzag(1) = 2 を出す。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[100, 120], &[1024, 1024]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut second = audio_chunk(&[200, 100], &[1024, 1024]);
    second.base_media_decode_time = 2_048;
    second.sequence_number = 1;
    let delta = encoder
        .encode_delta(&second)
        .expect("delta encode に成功すること");
    let bytes = delta.encode().expect("encode に成功すること");

    let mut expected = vec![
        0x03, // element_type 3 (locmafDeltaHeader)
        0x06, // properties_length 6
        0x01, 0x02, 0x80, 0xC8, // ID 1: length 2, zigzag(100) = 200
        0x14, 0x02, // ID 20 (mfhdSequenceNumberStep): zigzag(1) = 2
    ];
    expected.extend_from_slice(&[0xAB; 300]);
    assert_eq!(bytes, expected);

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let applied = decoder
        .apply(&LocmafObject::decode(&bytes).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied, second);
}

#[test]
fn canonical_delta_deletes_first_sample_flags() {
    // §12.4 / §15.9: 前の chunk が ID 12 (trunFirstSampleFlags) を持ち、現在の chunk が
    // trex と同じ uniform な flags になると、ID 27 で ID 12 を削除する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let mut first = audio_chunk(&[10, 20], &[1024, 1024]);
    first.sample_flags = vec![0x0200_0000, 0];
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut second = audio_chunk(&[10, 20], &[1024, 1024]);
    second.base_media_decode_time = 2_048;
    let delta = encoder
        .encode_delta(&second)
        .expect("delta encode に成功すること");
    let bytes = delta.encode().expect("encode に成功すること");

    // ID 27 の要素は plain unsigned の field ID 12 = 0x0C
    let mut expected = vec![0x03, 0x03, 0x1B, 0x01, 0x0C];
    expected.extend_from_slice(&[0xAB; 30]);
    assert_eq!(bytes, expected);

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let applied = decoder
        .apply(&LocmafObject::decode(&bytes).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied, second);
}

#[test]
fn encode_full_roundtrip_preserves_effective_values() {
    // §15.1 の effective 値をすべて変えた chunk を full header で往復する。
    let mut chunk = audio_chunk(&[10, 20, 30], &[100, 200, 300]);
    chunk.base_media_decode_time = 123_456_789_012;
    chunk.sequence_number = 42;
    chunk.sample_description_index = 3;
    chunk.sample_flags = vec![0x0200_0000, 0x0001_0001, 0x0001_0001];
    chunk.composition_time_offsets = vec![-1, 0, 2];
    chunk.gen_boxes = vec![
        LocmafGenBox::new(*b"styp", vec![0x01, 0x02]),
        LocmafGenBox::new(*b"emsg", vec![0x03]),
    ];

    let mut encoder = LocmafGroupState::new(audio_defaults());
    let object = encoder
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    let applied =
        apply_full(&object.encode().expect("encode に成功すること")).expect("適用できること");
    assert_eq!(applied, chunk);
}

#[test]
fn encode_delta_roundtrip_preserves_effective_values() {
    // §12 / §15.9: full chunk の後に、多くの field が変わる delta chunk を往復する。
    let mut first = audio_chunk(&[10, 20, 30], &[100, 200, 300]);
    first.base_media_decode_time = 123_456_789_012;
    first.sequence_number = 42;
    first.sample_description_index = 3;
    first.sample_flags = vec![0x0200_0000, 0x0001_0001, 0x0001_0001];
    first.composition_time_offsets = vec![-1, 0, 2];

    let mut second = audio_chunk(&[11, 21], &[120, 120]);
    second.base_media_decode_time = 123_456_789_012 + 600;
    second.sequence_number = 43;
    second.sample_description_index = 1;
    second.sample_flags = vec![0, 0];
    second.composition_time_offsets = vec![0, 0];
    second.gen_boxes = vec![LocmafGenBox::new(*b"prft", vec![0x09])];

    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");
    let second_object = encoder
        .encode_delta(&second)
        .expect("delta encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    let applied_first = decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied_first, first);
    let applied_second = decoder
        .apply(&roundtrip_object(&second_object))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied_second, second);
}

#[test]
fn encode_rejects_inconsistent_chunk_vectors() {
    // §18: LocmafChunk の per-sample ベクトルは sample_count と一致しなければならない。
    let mut chunk = audio_chunk(&[10, 20], &[1024, 1024]);
    chunk.sample_durations = vec![1024];
    let mut state = LocmafGroupState::new(audio_defaults());
    assert_eq!(
        state
            .encode_full(&chunk)
            .expect_err("duration の長さが sample_count と違う chunk は拒否"),
        LocmafError::ChunkMismatch
    );
}

#[test]
fn encode_rejects_sample_size_sum_mismatch() {
    // §18: sample size の合計は mdat payload の長さと一致しなければならない。
    let mut chunk = audio_chunk(&[10, 20], &[1024, 1024]);
    chunk.mdat_payload = vec![0xAB; 20].into();
    let mut state = LocmafGroupState::new(audio_defaults());
    assert_eq!(
        state
            .encode_full(&chunk)
            .expect_err("sample size の合計が P と違う chunk は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn encode_rejects_event_only_chunk_with_payload() {
    // §15.6.1: n == 0 の chunk は空の mdat payload でなければならない。
    let mut chunk = chunk_with_payload(&[], &[], 0);
    chunk.mdat_payload = vec![0xAB].into();
    let mut state = LocmafGroupState::new(audio_defaults());
    assert_eq!(
        state
            .encode_full(&chunk)
            .expect_err("n == 0 で P != 0 の chunk は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn encode_rejects_excessive_sample_count() {
    // §18: 防御的上限を超える trunSampleCount は拒否する。sample 数の上限は
    // 巨大なメモリ確保を避けるための実装上の防御であり、仕様の下限ではない。
    let mut chunk = audio_chunk(&[], &[]);
    chunk.sample_count = 65_537;
    let mut state = LocmafGroupState::new(audio_defaults());
    assert_eq!(
        state
            .encode_full(&chunk)
            .expect_err("上限を超える sample_count は拒否"),
        LocmafError::InvalidSampleCount
    );
}

#[test]
fn canonical_full_encodes_durations_flags_and_offsets() {
    // §11.1 / §15.9: durations が非一様なら ID 3、flags が全 sample 同一で trex と異なれば
    // ID 8、composition time offset が 0 でなければ ID 5 を、field ID 昇順・最小 vi64 で出す。
    let mut chunk = audio_chunk(&[10, 10], &[100, 200]);
    chunk.sample_flags = vec![0x0200_0000, 0x0200_0000];
    chunk.composition_time_offsets = vec![-1, 0];
    let object = LocmafGroupState::new(audio_defaults())
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, 0x14, // locmafFullHeader, properties_length = 20
        0x03, 0x03, 0x64, 0x80, 0xC8, // ID 3: durations [100, 200] (200 は 2 バイト vi64)
        0x05, 0x02, 0x01, 0x00, // ID 5: zigzag [-1, 0]
        0x06, 0x0A, // ID 6: default sample size 10
        0x08, 0xE2, 0x00, 0x00, 0x00, // ID 8: default sample flags 0x02000000
        0x0A, 0x00, // ID 10: BMDT 0
        0x0E, 0x02, // ID 14: sample count 2
    ];
    expected.extend_from_slice(&[0xAB; 20]);
    assert_eq!(
        object.encode().expect("encode に成功すること"),
        expected,
        "canonical full header の bytes が仕様の emission rule と一致すること"
    );
}

#[test]
fn canonical_full_omits_size_fields_for_a_single_sample() {
    // §11.2: n == 1 では trunSampleSizes (ID 1) と tfhdDefaultSampleSize (ID 6) を
    // 出してはならない。size は mdat payload 長から決まる。
    let chunk = audio_chunk(&[10], &[1024]);
    let object = LocmafGroupState::new(audio_defaults())
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, 0x04, // locmafFullHeader, properties_length = 4
        0x0A, 0x00, // ID 10: BMDT 0
        0x0E, 0x01, // ID 14: sample count 1
    ];
    expected.extend_from_slice(&[0xAB; 10]);
    assert_eq!(
        object.encode().expect("encode に成功すること"),
        expected,
        "n == 1 では ID 1 / ID 6 を出さないこと"
    );
}
