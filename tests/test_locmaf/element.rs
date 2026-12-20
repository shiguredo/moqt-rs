use super::*;
use shiguredo_moqt::locmaf::LocmafHeaderKind;

#[test]
fn full_object_with_gen_boxes_preserves_element_order() {
    // §7.1: genBox は moof より前の box を再構成順に運び、header は mdat の直前の
    // 最後の要素でなければならない。ここでは genBox 2 個 + full header + mdat を並べる。
    let mut object = Vec::new();
    // genBox 1: styp (box_size = 4 + payload 4 = 8、再構成すると 12 バイトの ISO box)
    object.extend_from_slice(&gen_box_element(*b"styp", &[0x00, 0x00, 0x00, 0x00]));
    // genBox 2: emsg (box_size = 4 + payload 3 = 7、再構成すると 11 バイトの ISO box)
    object.extend_from_slice(&gen_box_element(*b"emsg", &[0x01, 0x02, 0x03]));
    // locmafFullHeader: 次の 4 バイトが property block
    //   ID 10 (tfdtBaseMediaDecodeTime) = 0
    //   ID 14 (trunSampleCount) = 1
    object.extend_from_slice(&full_header_element(&[0x0A, 0x00, 0x0E, 0x01]));
    // mdat payload: 1 バイト (n = 1 なので sample size は payload 長そのもの)
    object.push(0xAA);

    let decoded = LocmafObject::decode(&object).expect("要素列を decode できること");
    assert_eq!(decoded.header_kind(), Some(LocmafHeaderKind::Full));
    assert_eq!(decoded.gen_boxes().len(), 2);
    assert_eq!(decoded.gen_boxes()[0].box_name, *b"styp");
    assert_eq!(decoded.gen_boxes()[0].payload, vec![0x00, 0x00, 0x00, 0x00]);
    assert_eq!(decoded.gen_boxes()[1].box_name, *b"emsg");
    assert_eq!(decoded.gen_boxes()[1].payload, vec![0x01, 0x02, 0x03]);
    assert_eq!(decoded.mdat_payload(), &[0xAA]);

    let mut state = LocmafGroupState::new(audio_defaults());
    let chunk = state
        .apply(&decoded)
        .expect("full header を適用できること")
        .expect("moof を持つ Object は chunk を返すこと");
    assert_eq!(chunk.gen_boxes, decoded.gen_boxes());
    assert_eq!(chunk.mdat_payload, vec![0xAA]);
    assert_eq!(chunk.sample_sizes, vec![1]);

    // §15.9: field ID は昇順、vi64 は最短形なので、この要素列は正規形でもある
    assert_eq!(decoded.encode().expect("encode できること"), object);
}

#[test]
fn bytes_after_header_are_the_mdat_payload() {
    // §7.1: header の property block の後ろから Object の末尾までが mdat payload であり、
    // 受信側はそこを要素として解析しない。header の後ろに genBox の element_type と
    // 似たバイト列が続いても、それは mdat payload の一部として透過する。
    let block = [0x0A, 0x00, 0x0E, 0x00];
    let mut object = full_header_element(&block);
    // mdat payload の先頭に genBox (element_type 1, box_size 4) を模した 6 バイトを置く
    let mdat_payload = vec![0x01, 0x04, b'a', b'b', b'c', b'd'];
    object.extend_from_slice(&mdat_payload);

    let decoded = LocmafObject::decode(&object).expect("decode できること");
    assert_eq!(decoded.mdat_payload(), mdat_payload.as_slice());
    assert!(decoded.gen_boxes().is_empty());
    assert_eq!(decoded.header_kind(), Some(LocmafHeaderKind::Full));
}

#[test]
fn raw_boxes_object_is_verbatim_and_resets_state() {
    // §9.1 / §9.4: rawBoxes の boxes は完全な ISO BMFF box を連結したバイト列そのもので、
    // 正規形も運ばれた bytes そのものである。
    let boxes = [
        iso_box(*b"ftyp", &[0x01, 0x02, 0x03, 0x04]),
        iso_box(*b"emsg", &[]),
    ]
    .concat();
    let object_bytes = raw_boxes_element(&boxes);

    let decoded = LocmafObject::decode(&object_bytes).expect("decode できること");
    assert_eq!(decoded.header_kind(), None);
    assert_eq!(decoded.raw_boxes(), Some(boxes.as_slice()));
    assert!(
        decoded.gen_boxes().is_empty(),
        "rawBoxes は genBox を持たない"
    );
    assert!(
        decoded.mdat_payload().is_empty(),
        "rawBoxes は mdat を持たない"
    );
    assert_eq!(decoded.encode().expect("encode できること"), object_bytes);
    // new_raw_boxes で組み立てても同じ bytes になる
    let built = LocmafObject::new_raw_boxes(boxes.clone()).expect("boxes から rawBoxes を作れる");
    assert_eq!(built.encode().expect("encode できること"), object_bytes);

    // §9.3: rawBoxes Object は in-group の delta 状態を reset する。
    // 先に full chunk を encode して参照を確立しておく。
    let mut state = LocmafGroupState::new(audio_defaults());
    let full = state
        .encode_full(&audio_chunk(&[1], &[1024]))
        .expect("full encode に成功すること");
    assert!(state.has_reference());
    assert_eq!(
        state.apply(&full).expect("full を適用できること"),
        Some(audio_chunk(&[1], &[1024]))
    );
    assert!(state.has_reference());
    assert_eq!(
        state.apply(&decoded).expect("rawBoxes を適用できること"),
        None,
        "rawBoxes Object は chunk を返さない"
    );
    assert!(!state.has_reference(), "rawBoxes は参照状態を捨てる");
}

#[test]
fn raw_boxes_after_gen_box_is_rejected() {
    // §9.2: element_type 4 は Object の先頭にだけ現れる。rawBoxes は単独の要素である。
    let mut object = gen_box_element(*b"styp", &[]);
    object.extend_from_slice(&raw_boxes_element(&iso_box(*b"emsg", &[])));
    assert_eq!(
        LocmafObject::decode(&object).expect_err("rawBoxes が先頭以外なら拒否すること"),
        LocmafError::InvalidElementOrder
    );
}

#[test]
fn missing_header_is_rejected() {
    // §7.1: moof を持つ Object には header がちょうど 1 個必要である。
    // genBox だけで Object が終わると、次の element_type を読めずに UnexpectedEof になる。
    let only_gen_box = gen_box_element(*b"styp", &[]);
    // header の欠如は malformed であり、具体的な variant は仕様が定めない
    let error =
        LocmafObject::decode(&only_gen_box).expect_err("header が無い Object は拒否すること");
    assert!(
        matches!(
            error,
            LocmafError::UnexpectedEof | LocmafError::InvalidElementOrder
        ),
        "header の欠如として拒否すること: {error:?}"
    );
    assert_eq!(
        LocmafObject::decode(&[]).expect_err("空の Object は拒否すること"),
        LocmafError::UnexpectedEof
    );
    // header の element_type だけで properties_length が無い場合も同じ
    assert_eq!(
        LocmafObject::decode(&[0x02]).expect_err("properties_length が無い Object は拒否すること"),
        LocmafError::UnexpectedEof
    );
}

#[test]
fn unknown_leading_element_type_is_rejected() {
    // §7.1 / §18: 未知の先頭 element_type は自己区切りではないため読み飛ばさず、
    // Object 全体を malformed として拒否する。
    assert_eq!(
        LocmafObject::decode(&[0x00, 0xAA]).expect_err("element_type 0 は拒否すること"),
        LocmafError::UnknownElementType(0)
    );
    assert_eq!(
        LocmafObject::decode(&[0x05, 0xAA]).expect_err("element_type 5 は拒否すること"),
        LocmafError::UnknownElementType(5)
    );
    // genBox の後ろに現れた未知の element_type も拒否する (要素は自己区切りではない)
    let mut object = gen_box_element(*b"styp", &[]);
    object.push(0x07);
    assert_eq!(
        LocmafObject::decode(&object).expect_err("genBox 後の未知 element_type は拒否すること"),
        LocmafError::UnknownElementType(7)
    );
    // 2 バイト vi64 の大きな未知 ID でも同じ
    assert_eq!(
        LocmafObject::decode(&[0x81, 0x2C]).expect_err("element_type 300 は拒否すること"),
        LocmafError::UnknownElementType(300)
    );
}

#[test]
fn duplicate_field_id_is_rejected() {
    // §7.3: 同じ field ID が 1 つの property block に 2 回現れてはならない。
    // ID 14 (trunSampleCount) の重複
    let duplicate_even = full_object(&[0x0A, 0x00, 0x0E, 0x02, 0x0E, 0x02], &[0xAB; 2]);
    assert_eq!(
        LocmafObject::decode(&duplicate_even).expect_err("偶数 ID の重複は拒否すること"),
        LocmafError::DuplicateFieldId(14)
    );
    // ID 1 (trunSampleSizes) の重複
    let duplicate_odd = full_object(
        &[
            0x0A, 0x00, // ID 10 = 0
            0x0E, 0x02, // ID 14 = 2
            0x01, 0x01, 0x64, // ID 1: length 1, value 100
            0x01, 0x01, 0x64, // ID 1 を再度
        ],
        &[0xAB; 220],
    );
    assert_eq!(
        LocmafObject::decode(&duplicate_odd).expect_err("奇数 ID の重複は拒否すること"),
        LocmafError::DuplicateFieldId(1)
    );
}

#[test]
fn unknown_field_ids_are_skipped_by_parity() {
    // §7.3: 未知の field ID は偶奇の framing で読み飛ばす。未知の偶数 ID は scalar 1 個、
    // 未知の奇数 ID は byte_length + bytes として読む。
    let block = [
        0x0A, 0x00, // ID 10 (tfdtBaseMediaDecodeTime) = 0
        0x1E, 0x80,
        0xC8, // ID 30 (未知の偶数) = 200。2 バイト vi64 の scalar として読む
        0x1F, 0x03, 0xFF, 0xFF,
        0xFF, // ID 31 (未知の奇数): byte_length 3 の生バイト列
        0x0E, 0x01, // ID 14 (trunSampleCount) = 1
    ];
    let object = full_object(&block, &[0xAA]);

    let chunk = apply_full(&object).expect("未知 field を無視して適用できること");
    assert_eq!(chunk.sample_count, 1);
    assert_eq!(chunk.sample_sizes, vec![1]);

    // 未知の field ID は保持せず、正規形の encode では落ちる (§15.9)
    let decoded = LocmafObject::decode(&object).expect("decode できること");
    assert_eq!(
        decoded.encode().expect("encode できること"),
        full_object(&[0x0A, 0x00, 0x0E, 0x01], &[0xAA])
    );
}

#[test]
fn unknown_field_ids_are_skipped_in_delta_headers() {
    // §7.3: delta header でも未知の field ID は偶奇の framing で読み飛ばす。
    // 未知の偶数 ID 30 (scalar) と未知の奇数 ID 31 (長さ付きバイト列) を挟んでも、
    // 後続の ID 20 (mfhdSequenceNumberStep) を正しく読める。
    let mut state = LocmafGroupState::new(audio_defaults());
    let first = audio_chunk(&[10, 20], &[1024, 1024]);
    // encode_full は適用後の参照状態と同じ状態を group state に残す
    let full = state
        .encode_full(&first)
        .expect("full encode に成功すること");
    state
        .apply(&full)
        .expect("full を適用できること")
        .expect("chunk を返すこと");

    let delta_block = [
        0x1E, 0x63, // ID 30 (未知の偶数) = 99
        0x1F, 0x03, 0xAA, 0xBB, 0xCC, // ID 31 (未知の奇数): byte_length 3
        0x14, 0x02, // ID 20: zigzag(1) = 2
    ];
    let delta =
        LocmafObject::decode(&delta_object(&delta_block, &[0xAB; 30])).expect("delta を decode");
    let next = state
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next.sequence_number, 1);
}

#[test]
fn field_order_is_tolerated_and_reencoded_ascending() {
    // §7.3: field ID は任意の順で現れてよい。§15.9: 正規形は昇順でなければならない。
    let block = [
        0x0E, 0x02, // ID 14 (trunSampleCount) = 2
        0x0A, 0x00, // ID 10 (tfdtBaseMediaDecodeTime) = 0
        0x01, 0x01, 0x64, // ID 1 (trunSampleSizes): length 1, value 100
    ];
    let mdat_payload = vec![0xAB; 220];
    let object = full_object(&block, &mdat_payload);

    let decoded = LocmafObject::decode(&object).expect("順序を問わず decode できること");
    let chunk = apply_full(&object).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![100, 120]);

    let canonical_block = [
        0x01, 0x01, 0x64, // ID 1: length 1, value 100
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    assert_eq!(
        decoded.encode().expect("encode できること"),
        full_object(&canonical_block, &mdat_payload)
    );
}

#[test]
fn composition_time_offsets_are_zigzag_in_both_header_kinds() {
    // §7.3 / §7.4: ID 5 (trunSampleCompositionTimeOffsets) の要素は full / delta の
    // どちらでも zigzag vi64 である。
    //
    // full header: ID 10 = 0、ID 14 = 2、ID 5 = zigzag([-1, 2]) = [1, 4]
    let full_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x05, 0x02, 0x01, 0x04, // ID 5: length 2, zigzag(-1) = 1, zigzag(2) = 4
    ];
    let full_bytes = full_object(&full_block, &[]);
    let mut state = LocmafGroupState::new(audio_defaults());
    let full = LocmafObject::decode(&full_bytes).expect("full を decode できること");
    let first = state
        .apply(&full)
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(first.composition_time_offsets, vec![-1, 2]);

    // delta header: 前の chunk との差分 [1, -5] を zigzag で [2, 9] として運ぶ
    let mut delta_block = Vec::new();
    push_signed_list_field(&mut delta_block, 5, &[1, -5]);
    assert_eq!(
        delta_block,
        vec![0x05, 0x02, 0x02, 0x09],
        "ID 5: length 2, zigzag(1) = 2, zigzag(-5) = 9"
    );
    let delta = LocmafObject::decode(&delta_object(&delta_block, &[])).expect("delta を decode");
    let next = state
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next.composition_time_offsets, vec![0, -3]);
}

#[test]
fn initialization_vector_is_raw_bytes_and_delta_overwrites() {
    // §7.3: ID 9 (sencInitializationVector) は full / delta のどちらでも生バイト列を
    // そのまま運び、delta では上書きする。0xFF は vi64 の先頭バイトとしては 9 バイト形を
    // 要求する値だが、生バイト列なので framing の影響を受けない。
    let defaults = protected_audio_defaults(2);
    // full header: ID 10 = 0、ID 14 = 2、ID 9 = 4 バイト (2 sample × IV size 2)
    let full_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x09, 0x04, 0xFF, 0x00, 0x80, 0x01, // ID 9: length 4, raw bytes
    ];
    let full_bytes = full_object(&full_block, &[]);
    let mut state = LocmafGroupState::new(defaults);
    let full = LocmafObject::decode(&full_bytes).expect("full を decode できること");
    let first = state
        .apply(&full)
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let cenc = first.cenc.as_ref().expect("CENC 情報を持つこと");
    assert_eq!(cenc.per_sample_iv_size, 2);
    assert_eq!(cenc.initialization_vectors, vec![0xFF, 0x00, 0x80, 0x01]);

    // delta header: ID 9 を新しい生バイト列で上書きする (差分ではない)
    let delta_block = [0x09, 0x04, 0xFE, 0xED, 0xBE, 0xEF];
    let delta = LocmafObject::decode(&delta_object(&delta_block, &[])).expect("delta を decode");
    let next = state
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    let cenc = next.cenc.as_ref().expect("CENC 情報を引き継ぐこと");
    assert_eq!(cenc.per_sample_iv_size, 2);
    assert_eq!(cenc.initialization_vectors, vec![0xFE, 0xED, 0xBE, 0xEF]);
}

#[test]
fn delta_deletion_marker_uses_plain_unsigned_ids() {
    // §10.5 / §12.4: ID 27 (deltaDeletedLocmafIDs) の要素は zigzag ではない符号なし
    // vi64 の field ID である。
    // full header: ID 12 (trunFirstSampleFlags) = 1 を立てる。
    // 他の sample の flags は trex の既定値 0 になる。
    let full_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x0C, 0x01, // ID 12 (trunFirstSampleFlags) = 1
    ];
    let full_bytes = full_object(&full_block, &[]);
    let mut state = LocmafGroupState::new(audio_defaults());
    let full = LocmafObject::decode(&full_bytes).expect("full を decode できること");
    let first = state
        .apply(&full)
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(first.sample_flags, vec![1, 0]);

    // delta header: ID 27 のリスト [12]。12 は zigzag せず 0x0C をそのまま置く。
    // zigzag で符号化すると 24 (0x18) になり、ID 12 を削除できない。
    let delta_block = [0x1B, 0x01, 0x0C];
    let delta = LocmafObject::decode(&delta_object(&delta_block, &[])).expect("delta を decode");
    let next = state
        .apply(&delta)
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(next.sample_flags, vec![0, 0]);
}

#[test]
fn full_header_requires_sample_count_and_bmdt() {
    // §10.3 / §11.1: full header は trunSampleCount (ID 14) と
    // tfdtBaseMediaDecodeTime (ID 10) を必ず持つ。
    assert_eq!(
        LocmafObject::decode(&full_object(&[0x0A, 0x00], &[]))
            .expect_err("ID 14 が無い full header は拒否すること"),
        LocmafError::MissingRequiredField(14)
    );
    assert_eq!(
        LocmafObject::decode(&full_object(&[0x0E, 0x01], &[]))
            .expect_err("ID 10 が無い full header は拒否すること"),
        LocmafError::MissingRequiredField(10)
    );
    let error = LocmafObject::decode(&full_object(&[], &[]))
        .expect_err("必須 field が両方無い full header は拒否すること");
    // どちらの必須 field を先に報告するかは仕様が定めていないため、両方を許す
    assert!(
        matches!(
            error,
            LocmafError::MissingRequiredField(14) | LocmafError::MissingRequiredField(10)
        ),
        "必須 field のどちらかを報告すること: {error:?}"
    );
}

#[test]
fn header_kind_restricts_fields() {
    // §7.3: ID 10 / ID 18 は full header だけに、ID 20 / ID 27 は delta header だけに
    // 現れる。
    let full_step = full_object(&[0x0A, 0x00, 0x0E, 0x00, 0x14, 0x02], &[]);
    assert_eq!(
        LocmafObject::decode(&full_step).expect_err("full header の ID 20 は拒否すること"),
        LocmafError::InvalidHeaderKind(20)
    );
    let full_deleted = full_object(&[0x0A, 0x00, 0x0E, 0x00, 0x1B, 0x01, 0x0C], &[]);
    assert_eq!(
        LocmafObject::decode(&full_deleted).expect_err("full header の ID 27 は拒否すること"),
        LocmafError::InvalidHeaderKind(27)
    );
    let delta_bmdt = delta_object(&[0x0A, 0x00], &[]);
    assert_eq!(
        LocmafObject::decode(&delta_bmdt).expect_err("delta header の ID 10 は拒否すること"),
        LocmafError::InvalidHeaderKind(10)
    );
    let delta_sequence = delta_object(&[0x12, 0x01], &[]);
    assert_eq!(
        LocmafObject::decode(&delta_sequence).expect_err("delta header の ID 18 は拒否すること"),
        LocmafError::InvalidHeaderKind(18)
    );
}

#[test]
fn scalar_field_values_are_bounded_by_their_wire_types() {
    // §10.1: ID 18 (mfhdSequenceNumber) は 0xFFFFFFFF 以下でなければならない。
    // wire は vi64 なので 2^32 も表現できるが、u32 に収まらない値は拒否する。
    let sequence_overflow = full_object(
        &[
            0x0A, 0x00, // ID 10 = 0
            0x0E, 0x01, // ID 14 = 1
            0x12, 0xF1, 0x00, 0x00, 0x00, 0x00, // ID 18 = 2^32 (vi64 5 バイト)
        ],
        &[0xAB],
    );
    assert_eq!(
        LocmafObject::decode(&sequence_overflow).expect_err("u32 を超える ID 18 は拒否すること"),
        LocmafError::InvalidSequenceNumber
    );
    // ID 2 (tfhdSampleDescriptionIndex) も u32 の範囲に収まらなければ拒否する
    let index_overflow = full_object(
        &[
            0x02, 0xF1, 0x00, 0x00, 0x00, 0x00, // ID 2 = 2^32
            0x0A, 0x00, // ID 10 = 0
            0x0E, 0x01, // ID 14 = 1
        ],
        &[0xAB],
    );
    assert_eq!(
        LocmafObject::decode(&index_overflow).expect_err("u32 を超える ID 2 は拒否すること"),
        LocmafError::InvalidFieldValue(2)
    );
}

#[test]
fn declared_lengths_must_fit_the_payload() {
    // §7.2 / §8.1 / §18: properties_length、box_size、奇数 field の byte_length は、
    // 実際に存在するバイト数を超えてはならない。
    //
    // header の properties_length = 64 だが properties は 1 バイトしか続かない
    assert_eq!(
        LocmafObject::decode(&[0x02, 0x40, 0x00]).expect_err("properties 不足は拒否すること"),
        LocmafError::UnexpectedEof
    );
    // genBox の box_size = 64 だが続きが無い
    assert_eq!(
        LocmafObject::decode(&[0x01, 0x40]).expect_err("genBox payload 不足は拒否すること"),
        LocmafError::UnexpectedEof
    );
    // 奇数 field の byte_length = 64 だが続きが無い
    let block = [0x0A, 0x00, 0x0E, 0x00, 0x01, 0x40];
    assert_eq!(
        LocmafObject::decode(&full_object(&block, &[]))
            .expect_err("field の byte_length 不足は拒否すること"),
        LocmafError::UnexpectedEof
    );
}

#[test]
fn gen_box_size_bounds() {
    // §8.1 / §8.3: box_size は 4 未満が malformed であり、4 + box_size が 32 bit に
    // 収まらなければ malformed である。
    //
    // box_size = 3 (< 4 なので box_name すら収まらない)
    assert_eq!(
        LocmafObject::decode(&[0x01, 0x03, b'a', b'b', b'c'])
            .expect_err("box_size 3 は拒否すること"),
        LocmafError::InvalidBoxSize
    );
    // box_size = 0xFFFFFFFC (4 + box_size = 0x100000000 で 32 bit を超える)。
    // 32 bit 超過と payload 不足の両方に該当し、仕様は検査順を定めないためどれでも許す。
    let error = LocmafObject::decode(&[0x01, 0xF0, 0xFF, 0xFF, 0xFF, 0xFC])
        .expect_err("box_size が 32 bit を超える genBox は拒否すること");
    assert!(
        matches!(
            error,
            LocmafError::BoxSizeOverflow | LocmafError::InvalidBoxSize | LocmafError::UnexpectedEof
        ),
        "サイズ超過として拒否すること: {error:?}"
    );
    // box_size = 4 は payload 0 の box として有効である
    let mut object = gen_box_element(*b"emsg", &[]);
    object.extend_from_slice(&full_header_element(&[0x0A, 0x00, 0x0E, 0x00]));
    let decoded = LocmafObject::decode(&object).expect("payload 0 の genBox を decode できること");
    assert_eq!(decoded.gen_boxes()[0].box_name, *b"emsg");
    assert!(decoded.gen_boxes()[0].payload.is_empty());
}

#[test]
fn raw_boxes_require_complete_boxes() {
    // §9.1 / §18: boxes は 1 つ以上の完全な ISO BMFF box であり、各 box の宣言サイズは
    // 8 以上、ISO の size escape (0 と 1) を使わず、サイズの合計が boxes の長さと一致する。
    //
    // boxes が空
    assert_eq!(
        LocmafObject::decode(&[0x04]).expect_err("空の rawBoxes は拒否すること"),
        LocmafError::RawBoxesEmpty
    );
    // size = 0 (ファイル末尾まで) は使わない
    assert_eq!(
        LocmafObject::decode(&raw_boxes_element(&[
            0x00, 0x00, 0x00, 0x00, b'f', b't', b'y', b'p'
        ]))
        .expect_err("size 0 の box は拒否すること"),
        LocmafError::InvalidBoxSize
    );
    // size = 1 (64 bit largesize) は使わない
    assert_eq!(
        LocmafObject::decode(&raw_boxes_element(&[
            0x00, 0x00, 0x00, 0x01, b'f', b't', b'y', b'p'
        ]))
        .expect_err("size 1 の box は拒否すること"),
        LocmafError::InvalidBoxSize
    );
    // size = 4 は 8 未満
    assert_eq!(
        LocmafObject::decode(&raw_boxes_element(&[
            0x00, 0x00, 0x00, 0x04, b'f', b't', b'y', b'p'
        ]))
        .expect_err("size 8 未満の box は拒否すること"),
        LocmafError::InvalidBoxSize
    );
    // 宣言サイズ 16 だが 8 バイトしか存在しない
    assert_eq!(
        LocmafObject::decode(&raw_boxes_element(&[
            0x00, 0x00, 0x00, 0x10, b'f', b't', b'y', b'p'
        ]))
        .expect_err("宣言サイズが残りを超える box は拒否すること"),
        LocmafError::InvalidBoxSize
    );
    // 2 個目が 8 バイトを宣言するが、4 バイトしか残っていない
    let mut boxes = vec![0x00, 0x00, 0x00, 0x10, b'f', b't', b'y', b'p'];
    boxes.extend_from_slice(&[0x00; 8]);
    boxes.extend_from_slice(&[0x00, 0x00, 0x00, 0x08]);
    assert_eq!(
        LocmafObject::decode(&raw_boxes_element(&boxes))
            .expect_err("2 個目のサイズ合計が合わない rawBoxes は拒否すること"),
        LocmafError::InvalidBoxSize
    );
    // new_raw_boxes も同じ検証を行う
    assert_eq!(
        LocmafObject::new_raw_boxes(Vec::new()).expect_err("空の boxes は拒否すること"),
        LocmafError::RawBoxesEmpty
    );
}

#[test]
fn uuid_box_requires_the_sixteen_byte_usertype() {
    // §8.1: uuid box の 16 バイト usertype は payload の先頭 16 バイトである。
    // payload が 16 バイト未満の genBox は malformed として拒否する。
    let mut object = gen_box_element(*b"uuid", &[0u8; 15]);
    object.extend_from_slice(&full_header_element(&[0x0A, 0x00, 0x0E, 0x00]));
    assert_eq!(
        LocmafObject::decode(&object).expect_err("usertype が 15 バイトの genBox は拒否すること"),
        LocmafError::InvalidBoxSize
    );

    // ちょうど 16 バイトなら usertype として受理する
    let mut object = gen_box_element(*b"uuid", &[0u8; 16]);
    object.extend_from_slice(&full_header_element(&[0x0A, 0x00, 0x0E, 0x00]));
    assert!(
        LocmafObject::decode(&object).is_ok(),
        "usertype 16 バイトの genBox は受理すること"
    );

    // §9.1 / §18: rawBoxes の uuid box も box header 8 バイト + usertype 16 バイトを
    // 最低限持たなければならない。
    let boxes = raw_boxes_element(&iso_box(*b"uuid", &[0u8; 15]));
    assert_eq!(
        LocmafObject::decode(&boxes).expect_err("usertype が 15 バイトの rawBoxes は拒否すること"),
        LocmafError::InvalidBoxSize
    );

    let boxes = raw_boxes_element(&iso_box(*b"uuid", &[0u8; 16]));
    assert!(
        LocmafObject::decode(&boxes).is_ok(),
        "usertype 16 バイトの rawBoxes は受理すること"
    );
}

#[test]
fn full_header_rejects_a_sample_count_above_the_implementation_limit() {
    // §18: sample 数から effective 値の列を確保するため、実装は防御的な上限を持つ。
    // 上限を超える trunSampleCount は decode の時点で拒否する。
    let block = minimal_full_block(65_537, 0);
    let object = full_object(&block, &[]);
    assert_eq!(
        LocmafObject::decode(&object).expect_err("上限を超える sample 数は拒否すること"),
        LocmafError::InvalidSampleCount
    );
}

#[test]
fn non_minimal_vi64_is_accepted_and_normalized() {
    // MOQT §8.1 は decode 側で非最小の vi64 を許容する。LOCMAF の element_type /
    // properties_length / field ID / scalar 値を非最小形で組んでも受理し、encode では
    // 最短形に正規化すること。
    let non_minimal = [
        0x80, 0x02, // element_type 2 (full header) を 2 バイトで
        0x80, 0x08, // properties_length 8 を 2 バイトで
        0x80, 0x0A, 0x80, 0x00, // ID 10 = 0 をそれぞれ 2 バイトで
        0x80, 0x0E, 0x80, 0x00, // ID 14 = 0 をそれぞれ 2 バイトで
    ];
    let object = LocmafObject::decode(&non_minimal).expect("非最小 vi64 を受理すること");
    let mut state = LocmafGroupState::new(audio_defaults());
    let chunk = state
        .apply(&object)
        .expect("非最小 vi64 の full header を適用できること")
        .expect("chunk を返すこと");
    assert_eq!(chunk.sample_count, 0);
    assert_eq!(
        object.encode().expect("encode できること"),
        vec![0x02, 0x04, 0x0A, 0x00, 0x0E, 0x00],
        "encode では最短形に正規化されること"
    );
}

#[test]
fn non_minimal_vi64_in_delta_lists_is_normalized() {
    // §7.3 / §15.9: delta header のリストは参照状態の長さで要素を復号するまで wire
    // bytes のまま保持するが、encode では各要素を最短形の vi64 に正規化する。
    //
    // ID 5 (trunSampleCompositionTimeOffsets): zigzag(1) = 2 と zigzag(-5) = 9 を
    // それぞれ 2 バイトの非最小形で運ぶ
    let offsets = [0x05, 0x04, 0x80, 0x02, 0x80, 0x09];
    let object = LocmafObject::decode(&delta_object(&offsets, &[]))
        .expect("非最小 vi64 の delta リストを受理すること");
    assert_eq!(
        object.encode().expect("encode できること"),
        delta_object(&[0x05, 0x02, 0x02, 0x09], &[]),
        "ID 5 の要素が最短形へ正規化されること"
    );

    // ID 27 (deltaDeletedLocmafIDs): 符号なし ID 2 と 9 を非最小形で運ぶ
    let deleted = [0x1B, 0x04, 0x80, 0x02, 0x80, 0x09];
    let object = LocmafObject::decode(&delta_object(&deleted, &[]))
        .expect("非最小 vi64 の削除 marker を受理すること");
    assert_eq!(
        object.encode().expect("encode できること"),
        delta_object(&[0x1B, 0x02, 0x02, 0x09], &[]),
        "ID 27 の要素が最短形へ正規化されること"
    );
}

#[test]
fn full_header_accepts_the_maximum_sample_count() {
    // 実装上限 65,536 ちょうどの sample 数は受理する (boundary の受理側)。
    let block = minimal_full_block(65_536, 0);
    let chunk = apply_full(&full_object(&block, &[])).expect("上限ちょうどの sample 数は受理");
    assert_eq!(chunk.sample_count, 65_536);
    assert_eq!(chunk.sample_sizes.len(), 65_536);
    assert!(chunk.sample_sizes.iter().all(|size| *size == 0));
}

// 4 GiB 超の mdat payload / genBox を必要とする 32 bit 上限 (MdatTooLarge /
// BoxSizeOverflow) は cargo test では実行できない。境界比較は src/locmaf/reconstruct.rs の
// validate_chunk と src/locmaf.rs の LocmafGenBox::reconstructed_len をレビューで確認する。
