use super::*;

#[test]
fn full_header_resets_reference_state() {
    // §7.1: full header は受信側の in-group delta state を捨て、新しい参照にする。
    // mid-group の full header で参照が re-anchor されることを、delta の適用結果で確認する。
    let defaults = audio_defaults();
    let mut encoder = LocmafGroupState::new(defaults.clone());

    let first = audio_chunk(&[10, 20], &[100, 200]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    // 2 個目の full chunk。BMDT と sequence number を大きく変える。
    let mut second = audio_chunk(&[30, 40], &[300, 400]);
    second.base_media_decode_time = 5_000;
    second.sequence_number = 7;
    let second_object = encoder
        .encode_full(&second)
        .expect("full encode に成功すること");

    // 2 個目の full chunk を参照する delta chunk。BMDT は 5000 + (300 + 400)。
    let mut third = audio_chunk(&[50, 60], &[500, 600]);
    third.base_media_decode_time = 5_700;
    third.sequence_number = 7;
    let third_object = encoder
        .encode_delta(&third)
        .expect("delta encode に成功すること");

    let objects =
        [first_object, second_object, third_object].map(|object| roundtrip_object(&object));
    let mut decoder = LocmafGroupState::new(defaults);
    let applied_first = decoder
        .apply(&objects[0])
        .expect("1 個目を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied_first, first);
    let applied_second = decoder
        .apply(&objects[1])
        .expect("2 個目を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied_second, second);
    let applied_third = decoder
        .apply(&objects[2])
        .expect("3 個目を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied_third, third);
}

#[test]
fn reset_discards_reference_and_encoding_requires_it() {
    // §3 / §12: 参照状態が無い delta header は拒否し、encoder も delta を生成できない。
    let mut state = LocmafGroupState::new(audio_defaults());
    assert!(!state.has_reference());

    let chunk = audio_chunk(&[1], &[1024]);
    assert_eq!(
        state
            .encode_delta(&chunk)
            .expect_err("参照なしの delta encode は失敗すること"),
        LocmafError::DeltaWithoutReference
    );

    state
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    assert!(state.has_reference());

    // §3: 新しい group を開始する場合や Object 欠落を検出した場合に reset する
    state.reset();
    assert!(!state.has_reference());
    assert_eq!(
        state
            .encode_delta(&chunk)
            .expect_err("reset 後の delta encode は失敗すること"),
        LocmafError::DeltaWithoutReference
    );
}

#[test]
fn delta_derives_bmdt_from_previous_effective_durations() {
    // §12.2: delta の BMDT は、前の chunk の effective な sample duration の合計を
    // 前の BMDT に足して導出する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let mut first = audio_chunk(&[10, 20], &[100, 200]);
    first.base_media_decode_time = 1_000;
    first.sequence_number = 5;
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    // §12.5: 空 delta は「前の chunk から何も変わっていない」を意味する
    let delta_bytes = delta_object(&[], &[0xAB; 30]);
    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let delta = LocmafObject::decode(&delta_bytes).expect("delta を decode できること");
    let next = decoder
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next.base_media_decode_time, 1_300, "1000 + (100 + 200)");
    assert_eq!(next.sequence_number, 5, "step 0 なので変わらない");
    assert_eq!(next.sample_durations, vec![100, 200]);
    assert_eq!(next.sample_sizes, vec![10, 20]);
}

#[test]
fn delta_derives_bmdt_from_trex_default_duration() {
    // §12.2 / §15.1: per-sample の duration field が無い場合、前の chunk の duration は
    // trex の既定値から effective 値として決まる。その合計を BMDT に足す。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[1024, 1024]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let delta_bytes = delta_object(&[], &[0xAB; 30]);
    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let delta = LocmafObject::decode(&delta_bytes).expect("delta を decode できること");
    let next = decoder
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next.base_media_decode_time, 2_048, "1024 × 2");
    assert_eq!(next.sample_durations, vec![1024, 1024]);
}

#[test]
fn delta_sequence_number_uses_step_field() {
    // §12.3: delta の sequence number は前の値と step から導出する。
    // ID 20 (mfhdSequenceNumberStep) は zigzag の差分であり、省略時は step を維持する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let mut first = audio_chunk(&[10, 20], &[1024, 1024]);
    first.sequence_number = 10;
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    let applied = decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied.sequence_number, 10);

    // ID 20 に zigzag(1) = 2 を置くと step が +1 になる
    let delta_step = LocmafObject::decode(&delta_object(&[0x14, 0x02], &[0xAB; 30]))
        .expect("delta を decode できること");
    let second = decoder
        .apply(&delta_step)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(second.sequence_number, 11);

    // ID 20 を省略すると step を維持するので、次の delta でも +1 される
    let delta_empty =
        LocmafObject::decode(&delta_object(&[], &[0xAB; 30])).expect("delta を decode できること");
    let third = decoder
        .apply(&delta_empty)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(third.sequence_number, 12);

    // ID 20 に zigzag(-1) = 1 を置くと step が 0 に戻る
    let delta_reset = LocmafObject::decode(&delta_object(&[0x14, 0x01], &[0xAB; 30]))
        .expect("delta を decode できること");
    let fourth = decoder
        .apply(&delta_reset)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(fourth.sequence_number, 12);
}

#[test]
fn delta_sequence_number_wraps_modulo_32_bits() {
    // §12.3: sequence_number = (previous + step) mod 2^32。
    // 0xFFFFFFFF から step +1 で 0 に wrap する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let mut first = audio_chunk(&[10, 20], &[1024, 1024]);
    first.sequence_number = 0xFFFF_FFFF;
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    let applied = decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied.sequence_number, 0xFFFF_FFFF);

    let delta = LocmafObject::decode(&delta_object(&[0x14, 0x02], &[0xAB; 30]))
        .expect("delta を decode できること");
    let next = decoder
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next.sequence_number, 0);
}

#[test]
fn delta_step_outside_range_is_rejected() {
    // §12.3 / §18: step は -2^31〜2^31−1 の範囲でなければならず、外れたら拒否する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[1024, 1024]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");

    // ID 20 に zigzag(2^31) = 2^32 を置くと、step が i32 の範囲を超える
    let mut block = Vec::new();
    push_scalar_field(&mut block, 20, 4_294_967_296);
    let delta = LocmafObject::decode(&delta_object(&block, &[0xAB; 30]))
        .expect("delta の decode 自体は成功すること");
    assert_eq!(
        decoder
            .apply(&delta)
            .expect_err("範囲外の step は拒否すること"),
        LocmafError::InvalidSequenceNumberStep
    );
}

#[test]
fn empty_delta_is_valid_and_has_zero_properties_length() {
    // §12.5: properties_length == 0 の delta は「前の chunk から何も変わっていない」を
    // 意味し、有効である。wire 上は delta header 要素と mdat payload だけになる。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[1024, 1024]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut second = audio_chunk(&[10, 20], &[1024, 1024]);
    second.base_media_decode_time = 2_048;
    let delta = encoder
        .encode_delta(&second)
        .expect("delta encode に成功すること");
    let bytes = delta.encode().expect("encode に成功すること");

    // element_type 3 + properties_length 0 + mdat payload
    let mut expected = vec![0x03, 0x00];
    expected.extend_from_slice(&[0xAB; 30]);
    assert_eq!(bytes, expected);

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let applied = decoder
        .apply(&LocmafObject::decode(&bytes).expect("encode した delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied, second);
}

#[test]
fn delta_handles_list_length_increase_and_decrease() {
    // §12.1.1: list の長さは effective な trunSampleCount で決まる。長くなった要素は
    // 絶対値、短くなった要素は切り捨てになる。n = 2 → 3 → 2 の往復で確認する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[100, 200]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    // n = 3 に増やす。BMDT は前の duration 合計 100 + 200。
    let mut larger = audio_chunk(&[10, 20, 30], &[100, 200, 300]);
    larger.base_media_decode_time = 300;
    let grow_object = encoder
        .encode_delta(&larger)
        .expect("delta encode に成功すること");

    // n = 2 に減らす。BMDT は前の duration 合計 100 + 200 + 300 を足した 900。
    let mut smaller = audio_chunk(&[10, 20], &[100, 200]);
    smaller.base_media_decode_time = 900;
    let shrink_object = encoder
        .encode_delta(&smaller)
        .expect("delta encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let grown = decoder
        .apply(&roundtrip_object(&grow_object))
        .expect("増加 delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(grown, larger);
    let shrunk = decoder
        .apply(&roundtrip_object(&shrink_object))
        .expect("減少 delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(shrunk, smaller);
}

#[test]
fn delta_deletes_sample_sizes_when_sizes_become_uniform() {
    // §12.4: 前の chunk が表現していた field が現在の chunk に無い場合、ID 27
    // (deltaDeletedLocmafIDs) で削除する。
    // §12.1.1 / §11.2: 全 sample が同じ size になると ID 1 (trunSampleSizes) は消え、
    // ID 6 (tfhdDefaultSampleSize) が現れる。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[1024, 1024]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut second = audio_chunk(&[15, 15], &[1024, 1024]);
    second.base_media_decode_time = 2_048;
    let delta = encoder
        .encode_delta(&second)
        .expect("delta encode に成功すること");
    let bytes = delta.encode().expect("encode に成功すること");

    // ID 6 に zigzag(15) = 30 = 0x1E、ID 27 に削除対象 ID 1 を plain unsigned の 0x01 で置く
    let mut expected = vec![0x03, 0x05, 0x06, 0x1E, 0x1B, 0x01, 0x01];
    expected.extend_from_slice(&[0xAB; 30]);
    assert_eq!(bytes, expected);

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let applied = decoder
        .apply(&LocmafObject::decode(&bytes).expect("encode した delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied, second);
}

#[test]
fn raw_boxes_between_chunks_requires_new_full() {
    // §9.3: rawBoxes Object は delta 状態を reset し、直後の delta header は拒否する。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[1024, 1024]);
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(&roundtrip_object(&first_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");

    let raw = LocmafObject::decode(&raw_boxes_element(&iso_box(*b"styp", &[0, 0, 0, 0])))
        .expect("rawBoxes を decode できること");
    assert_eq!(
        decoder.apply(&raw).expect("rawBoxes を適用できること"),
        None
    );
    assert!(!decoder.has_reference());

    let delta =
        LocmafObject::decode(&delta_object(&[], &[0xAB; 30])).expect("delta を decode できること");
    assert_eq!(
        decoder
            .apply(&delta)
            .expect_err("rawBoxes 直後の delta は拒否すること"),
        LocmafError::DeltaWithoutReference
    );

    // 次の full header から再開できる
    let mut next = audio_chunk(&[10, 20], &[1024, 1024]);
    next.base_media_decode_time = 9_000;
    next.sequence_number = 3;
    let mut next_encoder = LocmafGroupState::new(audio_defaults());
    let next_object = next_encoder
        .encode_full(&next)
        .expect("full encode に成功すること");
    let applied = decoder
        .apply(&roundtrip_object(&next_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(applied, next);
}

#[test]
fn delta_after_event_only_full_header_is_valid() {
    // §14: sample を持たない track は trunSampleCount = 0 と空の mdat payload で表現できる。
    // §12.5: その後の空 delta は「前の chunk から何も変わっていない」を意味し、有効である。
    // §12.1.1: n == 0 では ID 1 (trunSampleSizes) は現れない。
    // §12.2: 前の chunk の duration 合計は 0 なので BMDT も変わらない。
    let mut encoder = LocmafGroupState::new(audio_defaults());
    let mut event_chunk = chunk_with_payload(&[], &[], 0);
    event_chunk.base_media_decode_time = 5_000;
    let event_object = encoder
        .encode_full(&event_chunk)
        .expect("full encode に成功すること");

    let mut decoder = LocmafGroupState::new(audio_defaults());
    let first = decoder
        .apply(&roundtrip_object(&event_object))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(first, event_chunk);

    let delta = LocmafObject::decode(&delta_object(&[], &[])).expect("delta を decode できること");
    let next = decoder
        .apply(&delta)
        .expect("n == 0 の空 delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next, event_chunk);
}

#[test]
fn inherited_lists_are_truncated_when_the_sample_count_shrinks() {
    // §12.1.1: current shorter の位置には bytes が運ばれず、受信側は len(current) へ
    // 切り詰める。正規形の encoder は長さが変わったリストを必ず運ぶ (§15.9) が、
    // 継承リストの切り詰めに頼る conformant な非正規形も受理しなければならない。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 3);
    push_list_field(&mut full_block, 3, &[100, 200, 300]);
    push_scalar_field(&mut full_block, 6, 10);
    let full = full_object(&full_block, &[0xAB; 30]);

    // ID 14 の差分 -1 だけを運び、ID 3 (durations) と ID 1 は運ばない
    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-1));
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 20]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");

    assert_eq!(chunk.sample_count, 2);
    // 継承した durations は先頭 2 個へ切り詰められる
    assert_eq!(chunk.sample_durations, vec![100, 200]);
    // tfhd の default size 10 × 2 sample = mdat payload 20
    assert_eq!(chunk.sample_sizes, vec![10, 10]);
    // 前の chunk の duration 合計 100 + 200 + 300
    assert_eq!(chunk.base_media_decode_time, 600);
}

#[test]
fn inherited_lists_are_truncated_to_empty_when_the_sample_count_becomes_zero() {
    // §12.1.1 / §14: n を 0 に落とす delta では、継承した per-sample リストは空になり、
    // ID 1 (trunSampleSizes) は表現されない。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_list_field(&mut full_block, 3, &[100, 200]);
    push_scalar_field(&mut full_block, 6, 10);
    let full = full_object(&full_block, &[0xAB; 20]);

    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-2));
    let delta = delta_header_element(&delta_block);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");

    assert_eq!(chunk.sample_count, 0);
    assert!(chunk.sample_durations.is_empty());
    assert!(chunk.sample_sizes.is_empty());
    assert_eq!(chunk.base_media_decode_time, 300);
    assert!(chunk.mdat_payload.is_empty());
}

#[test]
fn inherited_subsample_lists_are_truncated_with_the_sample_count() {
    // §12.1.1 / §15.8: sencSubsampleCount の合計が新しい長さを決めるため、n が減った
    // delta では per-subsample リストも新しい合計へ切り詰める。
    let mut defaults = protected_audio_defaults(0);
    defaults.trex.default_sample_size = 100;

    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_list_field(&mut full_block, 11, &[1, 1]);
    push_list_field(&mut full_block, 13, &[4, 6]);
    push_list_field(&mut full_block, 15, &[96, 94]);
    let full = full_object(&full_block, &[0xAB; 200]);

    // ID 14 の差分 -1 だけを運ぶ。per-subsample リストは継承して切り詰める。
    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-1));
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 100]);

    let mut state = LocmafGroupState::new(defaults);
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");

    assert_eq!(chunk.sample_count, 1);
    assert_eq!(chunk.sample_sizes, vec![100]);
    let map = chunk
        .cenc
        .as_ref()
        .and_then(|cenc| cenc.subsample_map.as_ref())
        .expect("sub-sample map が継承されること");
    assert_eq!(map.counts, vec![1]);
    assert_eq!(map.bytes_of_clear_data, vec![4]);
    assert_eq!(map.bytes_of_protected_data, vec![96]);
}

#[test]
fn encode_delta_rejects_a_divergent_base_media_decode_time() {
    // §12.2: delta の BMDT は前の chunk の effective な duration の合計から導出する。
    // ずれが生じる場合は encoder が full header を出さなければならない。
    let mut state = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[100, 200]);
    state
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut second = audio_chunk(&[10, 20], &[100, 200]);
    second.base_media_decode_time = 301;
    assert_eq!(
        state
            .encode_delta(&second)
            .expect_err("BMDT が導出とずれた delta は拒否すること"),
        LocmafError::ChunkMismatch
    );

    second.base_media_decode_time = 300;
    assert!(
        state.encode_delta(&second).is_ok(),
        "BMDT が導出と一致する delta は受理すること"
    );
}

/// delta Object の property block に現れる field ID を列挙する
///
/// genBox 要素は box_size で読み飛ばし、locmafHeader の property block を走査する。
/// canonical encoding が特定の field を出したことを bytes で確認するために使う。
fn delta_field_ids(payload: &[u8]) -> Vec<u64> {
    use shiguredo_moqt::varint;

    let mut pos = 0;
    loop {
        let (element_type, len) =
            varint::decode(&payload[pos..]).expect("element_type を読めること");
        pos += len;
        if element_type == 1 {
            let (box_size, len) = varint::decode(&payload[pos..]).expect("box_size を読めること");
            pos += len + box_size as usize;
            continue;
        }
        assert_eq!(element_type, 3, "delta header の要素であること");
        let (properties_length, len) =
            varint::decode(&payload[pos..]).expect("properties_length を読めること");
        pos += len;
        let end = pos + properties_length as usize;
        let mut ids = Vec::new();
        while pos < end {
            let (id, len) = varint::decode(&payload[pos..]).expect("field ID を読めること");
            pos += len;
            ids.push(id);
            if id % 2 == 0 {
                let (_, len) = varint::decode(&payload[pos..]).expect("scalar を読めること");
                pos += len;
            } else {
                let (byte_length, len) =
                    varint::decode(&payload[pos..]).expect("byte length を読めること");
                pos += len + byte_length as usize;
            }
        }
        return ids;
    }
}

#[test]
fn canonical_delta_emits_lists_whose_length_changed() {
    // §15.9: リストは長さが変わっただけで changed として出す。inherited-list truncation
    // に頼らず、prefix が同じでも n 3→2 で ID 1 / ID 3 / ID 14 を運ぶ。
    let mut state = LocmafGroupState::new(audio_defaults());
    let full = audio_chunk(&[10, 20, 30], &[100, 200, 300]);
    state
        .encode_full(&full)
        .expect("full encode に成功すること");

    let mut shorter = audio_chunk(&[10, 20], &[100, 200]);
    shorter.base_media_decode_time = 600;
    let delta = state
        .encode_delta(&shorter)
        .expect("delta encode に成功すること");
    let ids = delta_field_ids(&delta.encode().expect("delta の encode に成功すること"));
    assert!(
        ids.contains(&1),
        "長さが変わった trunSampleSizes (ID 1) を changed として出すこと: {ids:?}"
    );
    assert!(
        ids.contains(&3),
        "長さが変わった trunSampleDurations (ID 3) を changed として出すこと: {ids:?}"
    );
    assert!(
        ids.contains(&14),
        "変化した trunSampleCount (ID 14) を運ぶこと: {ids:?}"
    );
}

#[test]
fn delta_rejects_a_list_with_the_wrong_length() {
    // §18: delta の per-sample リストの要素数は effective な trunSampleCount から
    // 決まる。要素数が一致しない delta は拒否する。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 3);
    push_list_field(&mut full_block, 3, &[100, 200, 300]);
    push_scalar_field(&mut full_block, 6, 10);
    let full = full_object(&full_block, &[0xAB; 30]);

    // n を 2 に減らしつつ、ID 3 に 3 要素 (期待は 2) を運ぶ
    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-1));
    push_signed_list_field(&mut delta_block, 3, &[0, 0, 0]);
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 20]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        state
            .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
            .expect_err("要素数が一致しない delta のリストは拒否すること"),
        LocmafError::InvalidListLength
    );
}

#[test]
fn delta_rejects_a_subsample_count_list_with_the_wrong_length() {
    // §10.3 / §18: sencSubsampleCount のリスト長は effective な trunSampleCount と
    // 一致しなければならない。
    let defaults = protected_audio_defaults(0);
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_scalar_field(&mut full_block, 6, 100);
    push_list_field(&mut full_block, 11, &[1, 1]);
    push_list_field(&mut full_block, 13, &[4, 6]);
    push_list_field(&mut full_block, 15, &[96, 94]);
    let full = full_object(&full_block, &[0xAB; 200]);

    // n を 1 に減らしつつ、ID 11 に 2 要素 (期待は 1) を運ぶ
    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-1));
    push_signed_list_field(&mut delta_block, 11, &[0, 0]);
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 100]);

    let mut state = LocmafGroupState::new(defaults);
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        state
            .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
            .expect_err("要素数が一致しない subsample count は拒否すること"),
        LocmafError::InvalidListLength
    );
}

#[test]
fn delta_list_with_truncated_vi64_is_rejected_on_apply() {
    // §7.3 / §18: delta header のリストは参照状態の trunSampleCount で長さを境界して
    // apply で復号する。宣言長の中に途中で切れた vi64 があれば decode ではなく apply が
    // 拒否する。
    let defaults = audio_defaults();
    let mut encoder = LocmafGroupState::new(defaults.clone());
    let first = audio_chunk(&[10], &[1024]);
    let first_object = roundtrip_object(
        &encoder
            .encode_full(&first)
            .expect("full encode に成功すること"),
    );
    let mut state = LocmafGroupState::new(defaults);
    state
        .apply(&first_object)
        .expect("full を適用できること")
        .expect("chunk を返すこと");

    // ID 3 (trunSampleDurations) の wire が 1 バイトの 0x80 で途中終了している
    let delta_block = [0x03, 0x01, 0x80];
    let object = LocmafObject::decode(&delta_object(&delta_block, &[0xAB; 10]))
        .expect("framing としては delta を decode できること");
    assert_eq!(
        state
            .apply(&object)
            .expect_err("途中で切れた vi64 は apply で拒否すること"),
        LocmafError::UnexpectedEof
    );
}

#[test]
fn failed_delta_application_keeps_the_reference_state() {
    // 不正な delta で apply が失敗しても、参照状態は失敗前のままである。失敗後に有効な
    // delta を適用し、BMDT / sequence number / sample count が失敗前の状態から導出される
    // ことを確認する。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_list_field(&mut full_block, 3, &[100, 200]);
    push_scalar_field(&mut full_block, 6, 10);
    let full = full_object(&full_block, &[0xAB; 20]);

    // n を 1 に減らしつつ、ID 3 に 2 要素 (期待は 1) を運ぶ不正な delta
    let mut bad_block = Vec::new();
    push_scalar_field(&mut bad_block, 14, zigzag(-1));
    push_signed_list_field(&mut bad_block, 3, &[0, 0]);
    let mut bad_delta = delta_header_element(&bad_block);
    bad_delta.extend_from_slice(&[0xAB; 10]);

    // 失敗後に適用する有効な空 delta (step +1)
    let mut good_block = Vec::new();
    push_scalar_field(&mut good_block, 20, zigzag(1));
    let mut good_delta = delta_header_element(&good_block);
    good_delta.extend_from_slice(&[0xAB; 20]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        state
            .apply(&LocmafObject::decode(&bad_delta).expect("bad delta を decode できること"))
            .expect_err("不正な delta は拒否すること"),
        LocmafError::InvalidListLength
    );
    let chunk = state
        .apply(&LocmafObject::decode(&good_delta).expect("good delta を decode できること"))
        .expect("失敗後の有効な delta は適用できること")
        .expect("chunk を返すこと");
    assert_eq!(chunk.sample_count, 2);
    assert_eq!(chunk.base_media_decode_time, 300);
    assert_eq!(chunk.sequence_number, 1);
}

#[test]
fn failed_delta_encoding_keeps_the_reference_state() {
    // BMDT 不一致で encode_delta が失敗しても参照状態は変わらず、続けて有効な delta を
    // encode できる。
    let mut state = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[100, 200]);
    state
        .encode_full(&first)
        .expect("full encode に成功すること");

    let mut divergent = audio_chunk(&[10, 20], &[100, 200]);
    divergent.base_media_decode_time = 301;
    assert_eq!(
        state
            .encode_delta(&divergent)
            .expect_err("BMDT が導出とずれた delta は拒否すること"),
        LocmafError::ChunkMismatch
    );

    let mut valid = audio_chunk(&[10, 20], &[100, 200]);
    valid.base_media_decode_time = 300;
    let delta = state
        .encode_delta(&valid)
        .expect("失敗後の有効な delta は encode できること");

    // encode した delta が失敗前の状態から正しく復元されることまで確認する
    let mut fresh_encoder = LocmafGroupState::new(audio_defaults());
    let full_object = fresh_encoder
        .encode_full(&first)
        .expect("full encode に成功すること");
    let mut decoder = LocmafGroupState::new(audio_defaults());
    decoder
        .apply(
            &LocmafObject::decode(&full_object.encode().expect("full の encode に成功すること"))
                .expect("full を decode できること"),
        )
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let applied = decoder
        .apply(
            &LocmafObject::decode(&delta.encode().expect("delta の encode に成功すること"))
                .expect("delta を decode できること"),
        )
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        applied, valid,
        "失敗後の delta が有効な chunk を復元すること"
    );
}

#[test]
fn deletions_are_applied_before_deltas_for_the_same_field() {
    // §12.4: 削除を差分より先に適用する。ID 12 (first sample flags) を削除し、同じ delta で
    // ID 12 の差分を運ぶと、前回値 0 からの差分として扱われる。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_scalar_field(&mut full_block, 6, 10);
    push_scalar_field(&mut full_block, 12, 1);
    let full = full_object(&full_block, &[0xAB; 20]);

    let mut delta_block = Vec::new();
    push_list_field(&mut delta_block, 27, &[12]);
    push_scalar_field(&mut delta_block, 12, zigzag(5));
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 20]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        chunk.sample_flags,
        vec![5, 0],
        "削除後の前回値 0 に差分 5 を足した flags になること"
    );
}

#[test]
fn delta_deletion_resets_sequence_step_and_rejects_sample_count() {
    // §12.3: ID 27 に ID 20 を列挙すると step が 0 に戻る。
    // §12.4: sample count には既定値が無いため削除できない。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_scalar_field(&mut full_block, 6, 10);
    let full = full_object(&full_block, &[0xAB; 20]);

    let mut step_block = Vec::new();
    push_scalar_field(&mut step_block, 20, zigzag(1));
    let mut step_delta = delta_header_element(&step_block);
    step_delta.extend_from_slice(&[0xAB; 20]);

    let mut delete_step_block = Vec::new();
    push_list_field(&mut delete_step_block, 27, &[20]);
    let mut delete_step_delta = delta_header_element(&delete_step_block);
    delete_step_delta.extend_from_slice(&[0xAB; 20]);

    let mut empty_delta = delta_header_element(&[]);
    empty_delta.extend_from_slice(&[0xAB; 20]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let stepped = state
        .apply(&LocmafObject::decode(&step_delta).expect("step delta を decode できること"))
        .expect("step delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(stepped.sequence_number, 1);
    let reset = state
        .apply(
            &LocmafObject::decode(&delete_step_delta)
                .expect("delete step delta を decode できること"),
        )
        .expect("delete step delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(reset.sequence_number, 1, "step が 0 に戻ること");
    let still = state
        .apply(&LocmafObject::decode(&empty_delta).expect("empty delta を decode できること"))
        .expect("empty delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(still.sequence_number, 1, "step 0 が維持されること");

    let mut delete_count_block = Vec::new();
    push_list_field(&mut delete_count_block, 27, &[14]);
    let mut delete_count_delta = delta_header_element(&delete_count_block);
    delete_count_delta.extend_from_slice(&[0xAB; 20]);
    assert_eq!(
        state
            .apply(
                &LocmafObject::decode(&delete_count_delta)
                    .expect("delete count delta を decode できること")
            )
            .expect_err("sample count の削除は拒否すること"),
        // §12.4 は sample count の削除を定めないが、既定値が無いため本実装は拒否する
        LocmafError::InvalidFieldValue(14)
    );
}

#[test]
fn delta_truncates_inherited_sample_sizes_to_n_minus_one() {
    // §10.3 / §12.1.1: ID 1 (trunSampleSizes) は n - 1 個であり、n が減った delta では
    // 継承したリストを新しい長さへ切り詰める。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 3);
    push_list_field(&mut full_block, 1, &[10, 20]);
    let full = full_object(&full_block, &[0xAB; 60]);

    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-1));
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 20]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(chunk.sample_count, 2);
    assert_eq!(chunk.sample_sizes, vec![10, 10]);
}

#[test]
fn delta_rejects_a_too_short_sample_size_list_for_a_larger_count() {
    // §11.2 / §18: n が増えたのに ID 1 が新しい n - 1 個に満たない場合は拒否する。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_list_field(&mut full_block, 1, &[10]);
    let full = full_object(&full_block, &[0xAB; 30]);

    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(1));
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 30]);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        state
            .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
            .expect_err("n - 1 個に満たない ID 1 は拒否すること"),
        LocmafError::InvalidListLength
    );
}

#[test]
fn delta_rejects_sample_sizes_when_the_count_becomes_zero() {
    // §11.2: n == 0 の chunk は trunSampleSizes を持てない。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 1);
    let full = full_object(&full_block, &[0xAB; 10]);

    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-1));
    push_list_field(&mut delta_block, 1, &[]);
    let delta = delta_header_element(&delta_block);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(
        state
            .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
            .expect_err("n == 0 で ID 1 を運ぶ delta は拒否すること"),
        LocmafError::InvalidSampleCount
    );
}

#[test]
fn delta_drops_inherited_sample_sizes_when_the_count_becomes_zero() {
    // §12.1.1: n が 0 になったとき、継承した ID 1 は表現されなくなる。
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_list_field(&mut full_block, 1, &[10]);
    let full = full_object(&full_block, &[0xAB; 30]);

    let mut delta_block = Vec::new();
    push_scalar_field(&mut delta_block, 14, zigzag(-2));
    let delta = delta_header_element(&delta_block);

    let mut state = LocmafGroupState::new(audio_defaults());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(chunk.sample_count, 0);
    assert!(chunk.sample_sizes.is_empty());
    assert!(chunk.mdat_payload.is_empty());
}

#[test]
fn canonical_delta_sorts_deleted_field_ids() {
    // §15.9: canonical encoding は field ID を昇順に並べる。ID 27 の要素 (削除対象 ID) も
    // 昇順であり、複数 field の削除で決定的な bytes になる。
    let mut state = LocmafGroupState::new(audio_defaults());
    let mut full_chunk = audio_chunk(&[10, 20, 30], &[100, 200, 300]);
    full_chunk.sample_flags = vec![1, 2, 3];
    full_chunk.composition_time_offsets = vec![-1, 0, 0];
    state
        .encode_full(&full_chunk)
        .expect("full encode に成功すること");

    let mut shorter = audio_chunk(&[60], &[1024]);
    shorter.base_media_decode_time = 600;
    let delta = state
        .encode_delta(&shorter)
        .expect("delta encode に成功すること");
    let bytes = delta.encode().expect("delta の encode に成功すること");
    // ID 27 (0x1B) | length 4 | 1, 3, 5, 7 の昇順
    let expected_id27 = [0x1B, 0x04, 0x01, 0x03, 0x05, 0x07];
    assert!(
        bytes
            .windows(expected_id27.len())
            .any(|window| window == expected_id27),
        "削除対象の field ID が昇順で並ぶこと: {bytes:?}"
    );
}

#[test]
fn canonical_delta_sorts_mixed_scalar_and_list_deletions() {
    // §15.9: field ID は昇順。ID 27 の要素はスカラー削除とリスト削除が混ざっても
    // 昇順に並ばなければならない (push 順はスカラーが先、リストが後)。
    let mut state = LocmafGroupState::new(audio_defaults());
    let mut full_chunk = audio_chunk(&[10, 20], &[1024, 1024]);
    full_chunk.sample_flags = vec![0x0200_0000, 0];
    state
        .encode_full(&full_chunk)
        .expect("full encode に成功すること");

    // sizes を一様にし (ID 1 削除)、flags を既定値に戻す (ID 12 削除)。
    let mut next = audio_chunk(&[10, 10], &[1024, 1024]);
    next.base_media_decode_time = 2048;
    let delta = state
        .encode_delta(&next)
        .expect("delta encode に成功すること");

    let mut expected = vec![
        0x03, 0x06, // locmafDeltaHeader, properties_length = 6
        0x06, 0x14, // ID 6: zigzag(10)。uniform size 10 を導入する
        0x1B, 0x02, 0x01, 0x0C, // ID 27: 削除対象 [1, 12] (昇順)
    ];
    expected.extend_from_slice(&[0xAB; 20]);
    assert_eq!(
        delta.encode().expect("encode に成功すること"),
        expected,
        "スカラー削除とリスト削除が field ID 昇順に並ぶこと"
    );
}
