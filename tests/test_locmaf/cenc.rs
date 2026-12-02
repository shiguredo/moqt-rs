use super::*;
use shiguredo_moqt::locmaf::{LocmafCenc, LocmafSubsampleMap};

#[test]
fn cenc_reconstructs_senc_saiz_saio_in_order() {
    // §15.2 / §15.8: traf の中は tfhd → tfdt → trun → saiz → saio → senc の順で、
    // 保護された chunk の per-sample IV と subsample map から 3 つの box を再構成する。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[100, 120], &[1024, 1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (1u8..=16).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![10, 20],
            bytes_of_protected_data: vec![90, 100],
        }),
    });
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");

    // box の並びと位置を固定する
    let saiz_start = find_box(&bytes, *b"saiz");
    let saio_start = find_box(&bytes, *b"saio");
    let senc_start = find_box(&bytes, *b"senc");
    assert_eq!(saiz_start, 96);
    assert_eq!(saio_start, 113);
    assert_eq!(senc_start, 133);
    assert_eq!(
        u32::from_be_bytes(bytes[0..4].try_into().expect("moof の size")),
        181
    );
    // §15.7: trun.data_offset は moof のサイズ + 8。CENC の box を足しても変わらない。
    let trun_start = find_box(&bytes, *b"trun");
    let data_offset = u32::from_be_bytes(
        bytes[trun_start + 16..trun_start + 20]
            .try_into()
            .expect("data_offset は 4 バイト"),
    ) as usize;
    assert_eq!(data_offset, 181 + 8);

    // saiz: size = 17 (0x11)、version/flags = 0、default_sample_info_size = 16、
    // sample_count = 2。aux = IV 8 + subsample_count 2 + 6 × 1 = 16 で全 sample 同じ。
    assert_eq!(
        &bytes[saiz_start..saiz_start + 17],
        &[
            0x00, 0x00, 0x00, 0x11, b's', b'a', b'i', b'z', //
            0x00, 0x00, 0x00, 0x00, // version/flags
            0x10, // default_sample_info_size = 16
            0x00, 0x00, 0x00, 0x02, // sample_count
        ]
    );

    // saio: size = 20 (0x14)、version/flags = 0、entry_count = 1、
    // offset = moof 内の senc の位置 133 + 16 = 149 (0x95)
    assert_eq!(
        &bytes[saio_start..saio_start + 20],
        &[
            0x00, 0x00, 0x00, 0x14, b's', b'a', b'i', b'o', //
            0x00, 0x00, 0x00, 0x00, // version/flags
            0x00, 0x00, 0x00, 0x01, // entry_count
            0x00, 0x00, 0x00, 0x95, // offset
        ]
    );

    // senc: size = 48 (0x30)、flags = senc_use_subsamples (0x000002)、sample_count = 2
    assert_eq!(
        &bytes[senc_start..senc_start + 48],
        &[
            0x00, 0x00, 0x00, 0x30, b's', b'e', b'n', b'c', //
            0x00, 0x00, 0x00, 0x02, // flags
            0x00, 0x00, 0x00, 0x02, // sample_count
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // sample[0] の IV
            0x00, 0x01, // subsample_count = 1
            0x00, 0x0A, 0x00, 0x00, 0x00, 0x5A, // clear 10, protected 90
            0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, // sample[1] の IV
            0x00, 0x01, // subsample_count = 1
            0x00, 0x14, 0x00, 0x00, 0x00, 0x64, // clear 20, protected 100
        ]
    );

    // mdat は moof (181 バイト) の直後。size = 8 + 220 = 228 (0xE4)
    assert_eq!(
        &bytes[181..189],
        &[0x00, 0x00, 0x00, 0xE4, b'm', b'd', b'a', b't']
    );
}

#[test]
fn cenc_saiz_uses_the_sample_info_size_array_when_aux_sizes_differ() {
    // §15.8: aux_size が sample ごとに違う場合、default_sample_info_size = 0 と
    // して n 個の sample_info_size 配列を出す。
    // sample[0] は subsample 2 個で aux = 8 + 2 + 6 × 2 = 22、
    // sample[1] は subsample 0 個で aux = 8 + 2 + 0 = 10。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[220, 0], &[1024, 1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (1u8..=16).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![2, 0],
            bytes_of_clear_data: vec![10, 20],
            bytes_of_protected_data: vec![90, 100],
        }),
    });
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");

    // saiz: size = 19 (0x13)、default_sample_info_size = 0、sample_count = 2、
    // 配列 = [22 (0x16), 10 (0x0A)]
    let saiz_start = find_box(&bytes, *b"saiz");
    assert_eq!(
        &bytes[saiz_start..saiz_start + 19],
        &[
            0x00, 0x00, 0x00, 0x13, b's', b'a', b'i', b'z', //
            0x00, 0x00, 0x00, 0x00, // version/flags
            0x00, // default_sample_info_size = 0
            0x00, 0x00, 0x00, 0x02, // sample_count
            0x16, 0x0A, // sample_info_size 配列
        ]
    );

    // senc: size = 48 (0x30)、sample[0] は IV + count 2 + 2 組、
    // sample[1] は IV + count 0
    let senc_start = find_box(&bytes, *b"senc");
    assert_eq!(
        &bytes[senc_start..senc_start + 48],
        &[
            0x00, 0x00, 0x00, 0x30, b's', b'e', b'n', b'c', //
            0x00, 0x00, 0x00, 0x02, // flags = senc_use_subsamples
            0x00, 0x00, 0x00, 0x02, // sample_count
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // sample[0] の IV
            0x00, 0x02, // subsample_count = 2
            0x00, 0x0A, 0x00, 0x00, 0x00, 0x5A, // clear 10, protected 90
            0x00, 0x14, 0x00, 0x00, 0x00, 0x64, // clear 20, protected 100
            0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, // sample[1] の IV
            0x00, 0x00, // subsample_count = 0
        ]
    );

    // saio の offset は moof 内の senc の位置 + 16
    let saio_start = find_box(&bytes, *b"saio");
    let saio_offset = u32::from_be_bytes(
        bytes[saio_start + 16..saio_start + 20]
            .try_into()
            .expect("saio の offset は 4 バイト"),
    ) as usize;
    // genBox が無いので moof は offset 0 から始まり、senc の位置がそのまま moof 内の位置になる
    assert_eq!(saio_offset, senc_start + 16);
}

#[test]
fn cenc_constant_iv_track_reconstructs_subsample_map_without_per_sample_iv() {
    // §13.1 / §15.8: cbcs のような per_sample_IV_size = 0 の track では、senc は IV を
    // 運ばず、flags = senc_use_subsamples と subsample map を運ぶ。
    let defaults = protected_audio_defaults(0);
    let mut chunk = audio_chunk(&[100, 120], &[1024, 1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 0,
        initialization_vectors: Vec::new(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![10, 20],
            bytes_of_protected_data: vec![90, 100],
        }),
    });
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");

    // saiz: aux = 0 + 2 + 6 × 1 = 8 で全 sample 同じ
    let saiz_start = find_box(&bytes, *b"saiz");
    assert_eq!(
        &bytes[saiz_start..saiz_start + 17],
        &[
            0x00, 0x00, 0x00, 0x11, b's', b'a', b'i', b'z', //
            0x00, 0x00, 0x00, 0x00, // version/flags
            0x08, // default_sample_info_size = 8
            0x00, 0x00, 0x00, 0x02, // sample_count
        ]
    );

    // senc: size = 32 (0x20)、per-sample IV は無く subsample map だけを運ぶ
    let senc_start = find_box(&bytes, *b"senc");
    assert_eq!(
        &bytes[senc_start..senc_start + 32],
        &[
            0x00, 0x00, 0x00, 0x20, b's', b'e', b'n', b'c', //
            0x00, 0x00, 0x00, 0x02, // flags = senc_use_subsamples
            0x00, 0x00, 0x00, 0x02, // sample_count
            0x00, 0x01, // sample[0] の subsample_count = 1
            0x00, 0x0A, 0x00, 0x00, 0x00, 0x5A, // clear 10, protected 90
            0x00, 0x01, // sample[1] の subsample_count = 1
            0x00, 0x14, 0x00, 0x00, 0x00, 0x64, // clear 20, protected 100
        ]
    );

    // encode / decode の往復でも同じ effective 値になる
    let mut state = LocmafGroupState::new(defaults.clone());
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    let applied = apply_full_with(&object.encode().expect("encode に成功すること"), &defaults)
        .expect("適用できること");
    assert_eq!(applied, chunk);
}

#[test]
fn cenc_delta_inherits_and_overwrites_per_sample_fields() {
    // §7.3 / §12.1: ID 9 は生バイト列の上書き、ID 13 / 15 は要素ごとの差分である。
    let defaults = protected_audio_defaults(8);
    let mut first = audio_chunk(&[100, 120], &[1024, 1024]);
    first.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (1u8..=16).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![10, 20],
            bytes_of_protected_data: vec![90, 100],
        }),
    });
    let mut second = audio_chunk(&[100, 120], &[1024, 1024]);
    second.base_media_decode_time = 2_048;
    second.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (17u8..=32).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![11, 21],
            bytes_of_protected_data: vec![89, 99],
        }),
    });

    let mut encoder = LocmafGroupState::new(defaults.clone());
    let first_object = encoder
        .encode_full(&first)
        .expect("full encode に成功すること");
    let second_object = encoder
        .encode_delta(&second)
        .expect("delta encode に成功すること");

    let mut decoder = LocmafGroupState::new(defaults);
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
fn cenc_fields_on_unprotected_track_are_rejected() {
    // §10.4: tenc.default_isProtected = 1 でない track が CENC の field を持つ chunk は
    // 拒否する。
    //
    // full header: ID 10 = 0、ID 14 = 1、ID 9 = 8 バイトの IV
    let block = [
        0x0A, 0x00, 0x0E, 0x01, // ID 10 = 0, ID 14 = 1
        0x09, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ID 9: 8 バイト
    ];
    assert_eq!(
        apply_full(&full_object(&block, &[])).expect_err("保護されていない track の CENC は拒否"),
        LocmafError::CencOnUnprotectedTrack
    );

    // encode 側も同じ検査を行う
    let mut chunk = chunk_with_payload(&[0], &[1024], 0);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: vec![0; 8],
        subsample_map: None,
    });
    let mut state = LocmafGroupState::new(audio_defaults());
    assert_eq!(
        state
            .encode_full(&chunk)
            .expect_err("保護されていない track の CENC は拒否"),
        LocmafError::CencOnUnprotectedTrack
    );
}

#[test]
fn cenc_aux_size_above_255_is_rejected() {
    // §15.8 / §18: saiz の sample_info_size は 8 bit なので、aux_size が 255 を超える
    // chunk は拒否する。n = 1、per_sample_IV_size = 8、subsample_count = 43 のとき
    // aux = 8 + 2 + 6 × 43 = 268 > 255。
    let defaults = protected_audio_defaults(8);
    let mut block = minimal_full_block(1, 0);
    push_scalar_field(&mut block, 16, 8); // ID 16 (sencPerSampleIVSize) = 8
    push_bytes_field(&mut block, 9, &[0u8; 8]); // ID 9: 1 sample 分の IV
    push_list_field(&mut block, 11, &[43]); // ID 11: subsample_count = 43
    push_list_field(&mut block, 13, &[0u64; 43]); // ID 13: clear 43 個
    push_list_field(&mut block, 15, &[0u64; 43]); // ID 15: protected 43 個
    assert_eq!(
        apply_full_with(&full_object(&block, &[]), &defaults)
            .expect_err("aux_size > 255 は拒否すること"),
        LocmafError::InvalidCenc
    );
}

#[test]
fn cenc_rejects_an_initialization_vector_length_mismatch() {
    // §10.3 / §15.8: ID 9 の長さは sample_count × per_sample_IV_size でなければならない。
    // n = 2、ID 16 = 4 なら 8 バイト必要だが 4 バイトしかない。
    let defaults = protected_audio_defaults(8);
    let mut block = minimal_full_block(2, 0);
    push_scalar_field(&mut block, 16, 4); // ID 16 = 4
    push_bytes_field(&mut block, 9, &[0u8; 4]); // ID 9: 4 バイト
    assert_eq!(
        apply_full_with(&full_object(&block, &[]), &defaults)
            .expect_err("IV の長さが sample_count × IV size でない chunk は拒否"),
        LocmafError::InvalidCenc
    );
}

#[test]
fn cenc_rejects_subsample_sums_that_do_not_match_sample_sizes() {
    // §18: subsample_count が 0 でない sample では、BytesOfClearData と
    // BytesOfProtectedData の合計がその sample の size と一致しなければならない。
    // sample[0] = 10 + 90 = 100 (size 100)、sample[1] = 20 + 101 = 121 (size 120)。
    let defaults = protected_audio_defaults(8);
    let mut block = minimal_full_block(2, 0);
    push_list_field(&mut block, 1, &[100]); // ID 1: n-1 = 1 個。sizes = [100, 120]
    push_bytes_field(&mut block, 9, &[0u8; 16]); // ID 9: 2 sample × 8 バイト
    push_list_field(&mut block, 11, &[1, 1]); // ID 11
    push_list_field(&mut block, 13, &[10, 20]); // ID 13
    push_list_field(&mut block, 15, &[90, 101]); // ID 15: sample[1] の合計が 121
    assert_eq!(
        apply_full_with(&full_object(&block, &[0xAB; 220]), &defaults)
            .expect_err("subsample の合計が sample size と違う chunk は拒否"),
        LocmafError::InvalidCenc
    );
}

#[test]
fn cenc_field_widths_are_bounded() {
    // §18: senc の field 幅は BytesOfClearData が 16 bit、BytesOfProtectedData が 32 bit、
    // per_sample_IV_size が 8 bit である。wire の vi64 がその幅を超えたら拒否する。
    //
    // ID 11 (sencSubsampleCount) の 65536 は u16 に収まらない
    let mut subsample_count = minimal_full_block(1, 0);
    push_list_field(&mut subsample_count, 11, &[65_536]);
    assert_eq!(
        LocmafObject::decode(&full_object(&subsample_count, &[])).expect_err("ID 11 の幅超過"),
        LocmafError::InvalidFieldValue(11)
    );
    // ID 13 (sencBytesOfClearData) の 65536 は u16 に収まらない
    let mut clear_data = minimal_full_block(1, 0);
    push_list_field(&mut clear_data, 13, &[65_536]);
    assert_eq!(
        LocmafObject::decode(&full_object(&clear_data, &[])).expect_err("ID 13 の幅超過"),
        LocmafError::InvalidFieldValue(13)
    );
    // ID 15 (sencBytesOfProtectedData) の 2^32 は u32 に収まらない
    let mut protected_data = minimal_full_block(1, 0);
    push_list_field(&mut protected_data, 15, &[4_294_967_296]);
    assert_eq!(
        LocmafObject::decode(&full_object(&protected_data, &[])).expect_err("ID 15 の幅超過"),
        LocmafError::InvalidFieldValue(15)
    );
    // ID 16 (sencPerSampleIVSize) の 256 は u8 に収まらない
    let mut iv_size = minimal_full_block(1, 0);
    push_scalar_field(&mut iv_size, 16, 256);
    assert_eq!(
        LocmafObject::decode(&full_object(&iv_size, &[])).expect_err("ID 16 の幅超過"),
        LocmafError::InvalidFieldValue(16)
    );
}

#[test]
fn cenc_golden_bytes_without_a_subsample_map() {
    // §15.8: subsample map を持たない protected chunk は senc.flags = 0、senc は
    // per-sample IV だけ、saiz は default_sample_info_size = per_sample_IV_size になる。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[10, 10], &[1024, 1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (1u8..=16).collect(),
        subsample_map: None,
    });
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");

    let senc = find_box(&bytes, *b"senc");
    let mut expected_senc = vec![
        0x00, 0x00, 0x00, 0x20, b's', b'e', b'n', b'c', // size 32
        0x00, 0x00, 0x00, 0x00, // version 0, flags 0 (subsample map なし)
        0x00, 0x00, 0x00, 0x02, // sample_count = 2
    ];
    expected_senc.extend(1u8..=16);
    assert_eq!(&bytes[senc..senc + expected_senc.len()], &expected_senc);

    let saiz = find_box(&bytes, *b"saiz");
    let expected_saiz = [
        0x00, 0x00, 0x00, 0x11, b's', b'a', b'i', b'z', // size 17
        0x00, 0x00, 0x00, 0x00, // version 0, flags 0
        0x08, // default_sample_info_size = 8
        0x00, 0x00, 0x00, 0x02, // sample_count = 2
    ];
    assert_eq!(&bytes[saiz..saiz + expected_saiz.len()], &expected_saiz);

    // saio.offset は moof 内の senc の先頭 + 16 である (§15.8)
    let saio = find_box(&bytes, *b"saio");
    let offset = u32::from_be_bytes(
        bytes[saio + 16..saio + 20]
            .try_into()
            .expect("saio の offset は 4 バイトであること"),
    );
    let moof = find_box(&bytes, *b"moof");
    assert_eq!(offset as usize, senc - moof + 16);
}

#[test]
fn cenc_omits_all_boxes_when_a_protected_chunk_has_no_aux_info() {
    // §15.8: protected track でも per_sample_IV_size = 0 かつ subsample map が無い
    // chunk (cbcs の constant IV) は senc / saiz / saio を出さない。
    let defaults = protected_audio_defaults(0);
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.cenc = None;
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");
    for box_name in [b"senc", b"saiz", b"saio"] {
        assert!(
            !bytes.windows(4).any(|window| window == box_name),
            "per-sample の補助情報が無い chunk に box を出さないこと"
        );
    }
}

#[test]
fn cenc_rejects_a_protected_chunk_without_required_per_sample_ivs() {
    // §13.1 / §15.8: tenc の既定 per-sample IV サイズが 8 の track では、cenc chunk は
    // 毎 chunk IV を運ぶ。CENC field が 1 つも無い chunk は再構成できないため拒否する。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.cenc = None;
    assert_eq!(
        chunk
            .reconstruct(&defaults)
            .expect_err("IV が必要な protected chunk に CENC 情報が無い場合は拒否"),
        LocmafError::InvalidCenc
    );

    // full header の decode / apply 経路でも同じ規則で拒否する
    let block = minimal_full_block(1, 0);
    let object = full_object(&block, &[0xAB; 10]);
    assert_eq!(
        apply_full_with(&object, &defaults)
            .expect_err("CENC field の無い protected full header は拒否"),
        LocmafError::InvalidCenc
    );
}

#[test]
fn cenc_saio_offset_is_relative_to_the_moof() {
    // §15.8: saio.offset は moof 内の senc の先頭 + 16 であり、moof より前の genBox の
    // 長さは入らない。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (1u8..=8).collect(),
        subsample_map: None,
    });
    chunk.gen_boxes = vec![LocmafGenBox::new(*b"styp", vec![0x00, 0x00, 0x00, 0x00])];
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");

    let moof = find_box(&bytes, *b"moof");
    let senc = find_box(&bytes, *b"senc");
    let saio = find_box(&bytes, *b"saio");
    let offset = u32::from_be_bytes(
        bytes[saio + 16..saio + 20]
            .try_into()
            .expect("saio の offset は 4 バイトであること"),
    );
    assert_eq!(offset as usize, senc - moof + 16);
}

#[test]
fn cenc_delta_deletes_per_sample_fields() {
    // §12.4: 前の chunk が表現していた CENC field を削除する。cbcs の constant IV
    // (tenc の既定 IV サイズ 0) では、ID 11 / 13 / 15 を消すと補助情報なしの chunk になる。
    let defaults = protected_audio_defaults(0);
    let mut full_block = Vec::new();
    push_scalar_field(&mut full_block, 10, 0);
    push_scalar_field(&mut full_block, 14, 2);
    push_scalar_field(&mut full_block, 6, 100);
    push_list_field(&mut full_block, 11, &[1, 1]);
    push_list_field(&mut full_block, 13, &[4, 6]);
    push_list_field(&mut full_block, 15, &[96, 94]);
    let full = full_object(&full_block, &[0xAB; 200]);

    // ID 27 に削除対象の field ID を plain unsigned で並べる
    let mut delta_block = Vec::new();
    push_list_field(&mut delta_block, 27, &[11, 13, 15]);
    let mut delta = delta_header_element(&delta_block);
    delta.extend_from_slice(&[0xAB; 200]);

    let mut state = LocmafGroupState::new(defaults.clone());
    state
        .apply(&LocmafObject::decode(&full).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let chunk = state
        .apply(&LocmafObject::decode(&delta).expect("delta を decode できること"))
        .expect("delta を適用できること")
        .expect("chunk を返すこと");
    assert!(
        chunk.cenc.is_none(),
        "CENC field を全て削除した chunk は補助情報を持たないこと"
    );
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");
    for box_name in [b"senc", b"saiz", b"saio"] {
        assert!(
            !bytes.windows(4).any(|window| window == box_name),
            "CENC field が無い chunk に {box_name:?} を出さないこと"
        );
    }
}

#[test]
fn canonical_full_encodes_cenc_fields() {
    // §11.1 / §15.9: CENC の per-sample field を field ID 昇順・最小 vi64 で運ぶ。
    // per_sample_iv_size が tenc の既定値 (8) と異なるため ID 16 も出す。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[100, 100], &[1024, 1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 16,
        initialization_vectors: (1u8..=32).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![4, 6],
            bytes_of_protected_data: vec![96, 94],
        }),
    });
    let object = LocmafGroupState::new(defaults)
        .encode_full(&chunk)
        .expect("full encode に成功すること");

    let mut expected = vec![
        0x02, 0x36, // locmafFullHeader, properties_length = 54
        0x06, 0x64, // ID 6: default sample size 100
        0x09, 0x20, // ID 9: initialization vector, length 32
    ];
    expected.extend(1u8..=32);
    expected.extend_from_slice(&[
        0x0A, 0x00, // ID 10: BMDT 0
        0x0B, 0x02, 0x01, 0x01, // ID 11: subsample counts [1, 1]
        0x0D, 0x02, 0x04, 0x06, // ID 13: clear data [4, 6]
        0x0E, 0x02, // ID 14: sample count 2
        0x0F, 0x02, 0x60, 0x5E, // ID 15: protected data [96, 94]
        0x10, 0x10, // ID 16: per-sample IV size 16
    ]);
    expected.extend_from_slice(&[0xAB; 200]);
    assert_eq!(
        object.encode().expect("encode に成功すること"),
        expected,
        "canonical full header の CENC field が仕様の emission rule と一致すること"
    );
}

#[test]
fn cenc_accepts_an_explicit_zero_per_sample_iv_size_without_subsamples() {
    // §15.8: effective な per_sample_iv_size = 0 かつ subsample map なしなら
    // senc / saiz / saio を出さない。ID 16 = 0 は tenc の既定 IV サイズ 8 を上書きする。
    let defaults = protected_audio_defaults(8);
    let mut block = Vec::new();
    push_scalar_field(&mut block, 10, 0);
    push_scalar_field(&mut block, 14, 1);
    push_scalar_field(&mut block, 16, 0);
    let object = full_object(&block, &[0xAB; 10]);

    let mut state = LocmafGroupState::new(defaults.clone());
    let chunk = state
        .apply(&LocmafObject::decode(&object).expect("full を decode できること"))
        .expect("full を適用できること")
        .expect("chunk を返すこと");
    let cenc = chunk
        .cenc
        .as_ref()
        .expect("明示的な ID 16 = 0 は CENC 情報として保持されること");
    assert_eq!(cenc.per_sample_iv_size, 0);
    assert!(cenc.subsample_map.is_none());

    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");
    for box_name in [b"senc", b"saiz", b"saio"] {
        assert!(
            !bytes.windows(4).any(|window| window == box_name),
            "per-sample の補助情報が無い chunk に {box_name:?} を出さないこと"
        );
    }
}

#[test]
fn cenc_reconstruct_rejects_invalid_cenc_shapes() {
    // §18: 再構成の入口でも、CENC の長さ・幅・合計の bounds を検証する。
    let defaults = protected_audio_defaults(8);

    // n == 0 の chunk は per-sample の補助情報を持てない
    let mut chunk = chunk_with_payload(&[], &[], 0);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: Vec::new(),
        subsample_map: None,
    });
    assert_eq!(
        chunk
            .reconstruct(&defaults)
            .expect_err("n == 0 で CENC 情報を持つ chunk は拒否"),
        LocmafError::InvalidCenc
    );

    // subsample count の要素数が sample 数と一致しない
    let mut chunk = chunk_with_payload(&[10, 10], &[1024, 1024], 20);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: vec![0; 16],
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1],
            bytes_of_clear_data: vec![4],
            bytes_of_protected_data: vec![96],
        }),
    });
    assert_eq!(
        chunk
            .reconstruct(&defaults)
            .expect_err("subsample count の要素数不一致は拒否"),
        LocmafError::InvalidCenc
    );

    // aux_size が 255 を超える
    let mut chunk = chunk_with_payload(&[258], &[1024], 258);
    let mut protected = vec![0u32; 43];
    protected[0] = 258;
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: vec![0; 8],
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![43],
            bytes_of_clear_data: vec![0; 43],
            bytes_of_protected_data: protected,
        }),
    });
    assert_eq!(
        chunk
            .reconstruct(&defaults)
            .expect_err("aux_size が 255 を超える chunk は拒否"),
        LocmafError::InvalidCenc
    );

    // sub-sample の clear + protected の合計が sample size と一致しない
    let mut chunk = chunk_with_payload(&[100, 100], &[1024, 1024], 200);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: vec![0; 16],
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![4, 6],
            bytes_of_protected_data: vec![96, 93],
        }),
    });
    assert_eq!(
        chunk
            .reconstruct(&defaults)
            .expect_err("subsample の合計が sample size と一致しない場合は拒否"),
        LocmafError::InvalidCenc
    );
}

#[test]
fn cenc_rejects_a_redundant_no_aux_override_on_a_constant_iv_track() {
    // tenc の既定 IV サイズが 0 の track では、ID 16 = 0 かつ subsample map なしの明示は
    // 冗長であり、decode 経路では None に正規化される。手組みの chunk では拒否する。
    let defaults = protected_audio_defaults(0);
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 0,
        initialization_vectors: Vec::new(),
        subsample_map: None,
    });
    assert_eq!(
        chunk
            .reconstruct(&defaults)
            .expect_err("冗長な CENC no-aux の明示は拒否すること"),
        LocmafError::InvalidCenc
    );
}

#[test]
fn canonical_full_omits_redundant_cenc_fields() {
    // §11.1 / §15.9: per_sample_IV_size が tenc の既定値と等しいときは ID 16 を出さず、
    // per_sample_IV_size が 0 のときは ID 9 を出さない。
    let defaults = protected_audio_defaults(0);
    let mut chunk = audio_chunk(&[100, 120], &[1024, 1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 0,
        initialization_vectors: Vec::new(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 1],
            bytes_of_clear_data: vec![4, 6],
            bytes_of_protected_data: vec![96, 114],
        }),
    });
    let object = LocmafGroupState::new(defaults)
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    let mut expected = vec![
        0x02, 0x13, // locmafFullHeader, properties_length = 19
        0x01, 0x01, 0x64, // ID 1: sample sizes (先頭 n-1 = 1 個) [100]
        0x0A, 0x00, // ID 10: BMDT 0
        0x0B, 0x02, 0x01, 0x01, // ID 11: subsample counts [1, 1]
        0x0D, 0x02, 0x04, 0x06, // ID 13: clear data [4, 6]
        0x0E, 0x02, // ID 14: sample count 2
        0x0F, 0x02, 0x60, 0x72, // ID 15: protected data [96, 114]
    ];
    expected.extend_from_slice(&[0xAB; 220]);
    assert_eq!(
        object.encode().expect("encode に成功すること"),
        expected,
        "ID 9 / ID 16 を出さないこと"
    );

    // per_sample_iv_size が tenc の既定値 8 と等しく、subsample map も無い場合は
    // ID 9 だけを出し、ID 16 を出さない。
    let defaults = protected_audio_defaults(8);
    let mut chunk = audio_chunk(&[100], &[1024]);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (1u8..=8).collect(),
        subsample_map: None,
    });
    let object = LocmafGroupState::new(defaults)
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    let mut expected = vec![
        0x02, 0x0E, // locmafFullHeader, properties_length = 14
        0x09, 0x08, // ID 9: initialization vector, length 8
    ];
    expected.extend(1u8..=8);
    expected.extend_from_slice(&[
        0x0A, 0x00, // ID 10: BMDT 0
        0x0E, 0x01, // ID 14: sample count 1
    ]);
    expected.extend_from_slice(&[0xAB; 100]);
    assert_eq!(
        object.encode().expect("encode に成功すること"),
        expected,
        "ID 16 を出さないこと"
    );
}
