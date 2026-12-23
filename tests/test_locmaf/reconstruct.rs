use super::*;

#[test]
fn reconstruct_golden_bytes_for_audio_chunk() {
    // §15.2〜§15.7 の正規形を手で組み立てた bytes と比較する。
    // chunk は 2 sample、sizes = [100, 120]、duration は trex の既定値 1024、
    // flags と composition time offset は 0、BMDT と sequence number は 0。
    let chunk = audio_chunk(&[100, 120], &[1024, 1024]);
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    let mut expected = Vec::new();
    // moof: size = 96 (0x60)
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x60, b'm', b'o', b'o', b'f']);
    // mfhd: size = 16, version/flags = 0, sequence_number = 0 (§15.3)
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x10, b'm', b'f', b'h', b'd', //
        0x00, 0x00, 0x00, 0x00, // version/flags
        0x00, 0x00, 0x00, 0x00, // sequence_number
    ]);
    // traf: size = 72 (0x48)
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x48, b't', b'r', b'a', b'f']);
    // tfhd: size = 16, flags = default-base-is-moof (0x020000), track_ID = 1 (§15.4)
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x10, b't', b'f', b'h', b'd', //
        0x00, 0x02, 0x00, 0x00, // tf_flags
        0x00, 0x00, 0x00, 0x01, // track_ID
    ]);
    // tfdt: size = 20, version = 1 (64 bit BMDT), flags = 0, BMDT = 0 (§15.5)
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x14, b't', b'f', b'd', b't', //
        0x01, 0x00, 0x00, 0x00, // version/flags
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // baseMediaDecodeTime
    ]);
    // trun: size = 28, version = 0, flags = data-offset-present (0x001) |
    // sample-size-present (0x200) = 0x00000201、sample_count = 2、
    // data_offset = moof_size (96) + 8 = 104 (0x68)、sizes = 100 (0x64), 120 (0x78)
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x1C, b't', b'r', b'u', b'n', //
        0x00, 0x00, 0x02, 0x01, // version/flags
        0x00, 0x00, 0x00, 0x02, // sample_count
        0x00, 0x00, 0x00, 0x68, // data_offset
        0x00, 0x00, 0x00, 0x64, // sample[0].size
        0x00, 0x00, 0x00, 0x78, // sample[1].size
    ]);
    // mdat: size = 8 + 220 = 228 (0xE4)。payload はそのまま透過する (§15.7, §15.10)
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0xE4, b'm', b'd', b'a', b't']);
    expected.extend_from_slice(&chunk.mdat_payload);

    assert_eq!(bytes, expected);
}

#[test]
fn reconstruct_uses_trun_version_one_for_video_without_edit_list() {
    // §15.6: hdlr が vide で elst を持たない track は、composition time offset が全て 0 でも
    // trun version 1 になる。n = 1、size = 10 の chunk を使う。
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.mdat_payload = vec![0xAB; 10].into();
    let bytes = chunk
        .reconstruct(&video_defaults(false))
        .expect("reconstruct に成功すること");

    // tfhd は default-sample-size-present (0x010) を立てて size 10 を運ぶ
    let tfhd_start = find_box(&bytes, *b"tfhd");
    assert_eq!(
        &bytes[tfhd_start..tfhd_start + 20],
        &[
            0x00, 0x00, 0x00, 0x14, b't', b'f', b'h', b'd', //
            0x00, 0x02, 0x00, 0x10, // tf_flags
            0x00, 0x00, 0x00, 0x01, // track_ID
            0x00, 0x00, 0x00, 0x0A, // default_sample_size = 10
        ]
    );
    // trun: size = 20, version = 1, flags = data-offset-present (0x001)、
    // data_offset = moof_size (92) + 8 = 100 (0x64)
    let trun_start = find_box(&bytes, *b"trun");
    assert_eq!(
        &bytes[trun_start..trun_start + 20],
        &[
            0x00, 0x00, 0x00, 0x14, b't', b'r', b'u', b'n', //
            0x01, 0x00, 0x00, 0x01, // version/flags
            0x00, 0x00, 0x00, 0x01, // sample_count
            0x00, 0x00, 0x00, 0x64, // data_offset
        ]
    );
}

#[test]
fn reconstruct_uses_trun_version_zero_for_video_with_edit_list() {
    // §15.6: hdlr が vide でも elst を持つ track は version 0 になる。
    // 負の composition time offset が無い限り version 1 にはしない。
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.mdat_payload = vec![0xAB; 10].into();
    let bytes = chunk
        .reconstruct(&video_defaults(true))
        .expect("reconstruct に成功すること");

    // trun: size = 20, version = 0, flags = data-offset-present (0x001)、
    // data_offset = 100 (0x64)
    let trun_start = find_box(&bytes, *b"trun");
    assert_eq!(
        &bytes[trun_start..trun_start + 20],
        &[
            0x00, 0x00, 0x00, 0x14, b't', b'r', b'u', b'n', //
            0x00, 0x00, 0x00, 0x01, // version/flags
            0x00, 0x00, 0x00, 0x01, // sample_count
            0x00, 0x00, 0x00, 0x64, // data_offset
        ]
    );
}

#[test]
fn reconstruct_uses_trun_version_one_for_negative_composition_time_offset() {
    // §15.6: 負の composition time offset が 1 つでもあれば、audio track でも version 1。
    // 負の offset は version 0 では運べない。
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.mdat_payload = vec![0xAB; 10].into();
    chunk.composition_time_offsets = vec![-5];
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    // trun: size = 24, version = 1, flags = data-offset-present (0x001) |
    // sample-composition-time-offsets-present (0x800) = 0x00000801、
    // data_offset = moof_size (96) + 8 = 104 (0x68)、offset = -5 (0xFFFFFFFB)
    let trun_start = find_box(&bytes, *b"trun");
    assert_eq!(
        &bytes[trun_start..trun_start + 24],
        &[
            0x00, 0x00, 0x00, 0x18, b't', b'r', b'u', b'n', //
            0x01, 0x00, 0x08, 0x01, // version/flags
            0x00, 0x00, 0x00, 0x01, // sample_count
            0x00, 0x00, 0x00, 0x68, // data_offset
            0xFF, 0xFF, 0xFF, 0xFB, // sample_composition_time_offset = -5
        ]
    );
    // tfhd は default-sample-size-present と size 10 を運ぶ
    let tfhd_start = find_box(&bytes, *b"tfhd");
    assert_eq!(
        &bytes[tfhd_start..tfhd_start + 20],
        &[
            0x00, 0x00, 0x00, 0x14, b't', b'f', b'h', b'd', //
            0x00, 0x02, 0x00, 0x10, // tf_flags
            0x00, 0x00, 0x00, 0x01, // track_ID
            0x00, 0x00, 0x00, 0x0A, // default_sample_size = 10
        ]
    );
}

#[test]
fn reconstruct_golden_bytes_for_event_only_chunk() {
    // §14: event-only track は trunSampleCount = 0 と空の mdat payload で表現する。
    // emsg は genBox として header の前に運ぶ。再構成した mdat は 8 バイトのヘッダだけになる。
    let mut chunk = chunk_with_payload(&[], &[], 0);
    chunk.base_media_decode_time = 5_000;
    chunk.sequence_number = 3;
    chunk.gen_boxes = vec![LocmafGenBox::new(*b"emsg", vec![0xAA])];
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    let mut expected = Vec::new();
    // genBox: size = 8 + 1 = 9 の ISO box
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x09, b'e', b'm', b's', b'g', 0xAA]);
    // moof: size = 88 (0x58)
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x58, b'm', b'o', b'o', b'f']);
    // mfhd: size = 16, sequence_number = 3
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x10, b'm', b'f', b'h', b'd', //
        0x00, 0x00, 0x00, 0x00, // version/flags
        0x00, 0x00, 0x00, 0x03, // sequence_number
    ]);
    // traf: size = 64 (0x40)。n == 0 なので optional な tfhd default は出さない (§15.4)
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x40, b't', b'r', b'a', b'f']);
    // tfhd: size = 16, flags = default-base-is-moof, track_ID = 1
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x10, b't', b'f', b'h', b'd', //
        0x00, 0x02, 0x00, 0x00, //
        0x00, 0x00, 0x00, 0x01, //
    ]);
    // tfdt: size = 20, version = 1, BMDT = 5000 (0x1388)
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x14, b't', b'f', b'd', b't', //
        0x01, 0x00, 0x00, 0x00, //
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x13, 0x88, //
    ]);
    // trun: size = 20, version = 0, flags = data-offset-present, sample_count = 0、
    // data_offset = moof_size (88) + 8 = 96 (0x60)
    expected.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x14, b't', b'r', b'u', b'n', //
        0x00, 0x00, 0x00, 0x01, //
        0x00, 0x00, 0x00, 0x00, //
        0x00, 0x00, 0x00, 0x60, //
    ]);
    // mdat: 空なので 8 バイトのヘッダだけ
    expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x08, b'm', b'd', b'a', b't']);

    assert_eq!(bytes, expected);
}

#[test]
fn reconstruct_places_gen_boxes_before_the_moof_in_payload_order() {
    // §15.2 / §8.4: genBox は payload 順に moof の前に再構成する。
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.mdat_payload = vec![0xAB; 10].into();
    chunk.gen_boxes = vec![
        LocmafGenBox::new(*b"styp", vec![0x01, 0x02]),
        LocmafGenBox::new(*b"emsg", vec![0x03]),
    ];
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    let mut expected_prefix = Vec::new();
    expected_prefix.extend_from_slice(&iso_box(*b"styp", &[0x01, 0x02]));
    expected_prefix.extend_from_slice(&iso_box(*b"emsg", &[0x03]));
    assert_eq!(&bytes[..expected_prefix.len()], expected_prefix.as_slice());
    // genBox の直後は moof
    assert_eq!(
        &bytes[expected_prefix.len() + 4..expected_prefix.len() + 8],
        b"moof"
    );
}

#[test]
fn reconstruct_sets_data_offset_and_mdat_header() {
    // §15.7: trun.data_offset は moof のサイズ + 8、mdat のヘッダは
    // uint32be(8 + len(P)) | 'mdat' である。genBox は offset に影響しない。
    let mut chunk = audio_chunk(&[100, 120], &[1024, 1024]);
    chunk.gen_boxes = vec![LocmafGenBox::new(*b"prft", vec![0x01, 0x02, 0x03])];
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    // 先頭の genBox は size 4 + box_name 4 + payload 3 = 11 バイト
    let moof_start = iso_box(*b"prft", &[0x01, 0x02, 0x03]).len();
    let moof_size = u32::from_be_bytes(
        bytes[moof_start..moof_start + 4]
            .try_into()
            .expect("moof の size は 4 バイト"),
    ) as usize;

    let trun_start = find_box(&bytes, *b"trun");
    // trun の payload は version/flags、sample_count、data_offset の順
    let data_offset = u32::from_be_bytes(
        bytes[trun_start + 16..trun_start + 20]
            .try_into()
            .expect("data_offset は 4 バイト"),
    ) as usize;
    assert_eq!(data_offset, moof_size + 8);

    let mdat_start = moof_start + moof_size;
    assert_eq!(&bytes[mdat_start + 4..mdat_start + 8], b"mdat");
    let mdat_size = u32::from_be_bytes(
        bytes[mdat_start..mdat_start + 4]
            .try_into()
            .expect("mdat の size は 4 バイト"),
    ) as usize;
    assert_eq!(mdat_size, chunk.mdat_payload.len() + 8);
    assert_eq!(
        &bytes[mdat_start + 8..],
        &chunk.mdat_payload[..],
        "mdat payload はそのまま透過すること"
    );
}

#[test]
fn reconstruct_is_deterministic_and_matches_the_effective_values() {
    // §15: 同じ effective 値からは常に同じ bytes になる。decode / apply を経た chunk も
    // 同じ bytes を再構成する。
    let mut chunk = audio_chunk(&[10, 20, 30], &[100, 200, 300]);
    chunk.sample_flags = vec![1, 2, 2];
    chunk.composition_time_offsets = vec![-1, 0, 2];
    let first = chunk
        .reconstruct(&audio_defaults())
        .expect("1 回目の reconstruct に成功すること");
    let second = chunk
        .reconstruct(&audio_defaults())
        .expect("2 回目の reconstruct に成功すること");
    assert_eq!(first, second);

    let mut state = LocmafGroupState::new(audio_defaults());
    let object = state
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    let applied =
        apply_full(&object.encode().expect("encode に成功すること")).expect("適用できること");
    assert_eq!(
        applied
            .reconstruct(&audio_defaults())
            .expect("再構成できること"),
        first
    );
}

#[test]
fn reconstruct_golden_bytes_for_tfhd_track_id_and_sample_description_index() {
    // §15.4: tfhd.track_ID は CMAF Header の単一 trak の track_ID であり、
    // sample_description_index は effective 値が trex の既定値と異なるときに出す。
    let mut defaults = audio_defaults();
    defaults.track_id = 42;
    let mut chunk = chunk_with_payload(&[0], &[1024], 0);
    chunk.sample_description_index = 2;
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");

    let tfhd = find_box(&bytes, *b"tfhd");
    // size 20 = header 8 + version/flags 4 + track_ID 4 + sample_description_index 4
    let expected = [
        0x00, 0x00, 0x00, 0x14, b't', b'f', b'h', b'd', //
        0x00, 0x02, 0x00, 0x02, // default-base-is-moof | sample-description-index-present
        0x00, 0x00, 0x00, 0x2A, // track_ID = 42
        0x00, 0x00, 0x00, 0x02, // sample_description_index = 2
    ];
    assert_eq!(&bytes[tfhd..tfhd + expected.len()], &expected);
}

#[test]
fn reconstruct_golden_bytes_for_first_flags_durations_and_offsets() {
    // §15.4 / §15.6 / §15.6.1: 先頭 sample だけ flags が異なり、durations が非一様で、
    // 負の composition time offset を持つ chunk の tfhd と trun を固定する。
    // sizes は一様なので tfhd.default_sample_size、flags は先頭以外が一様なので
    // tfhd.default_sample_flags + trun.first_sample_flags になる。
    let mut chunk = audio_chunk(&[10, 10, 10], &[100, 200, 200]);
    chunk.sample_flags = vec![1, 2, 2];
    chunk.composition_time_offsets = vec![-1, 0, 2];
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    let tfhd = find_box(&bytes, *b"tfhd");
    // size 24 = header 8 + version/flags 4 + track_ID 4 + default_sample_size 4 +
    // default_sample_flags 4
    let expected_tfhd = [
        0x00, 0x00, 0x00, 0x18, b't', b'f', b'h', b'd', //
        0x00, 0x02, 0x00,
        0x30, // default-base-is-moof | default-sample-size | default-sample-flags
        0x00, 0x00, 0x00, 0x01, // track_ID = 1
        0x00, 0x00, 0x00, 0x0A, // default_sample_size = 10
        0x00, 0x00, 0x00, 0x02, // default_sample_flags = 2
    ];
    assert_eq!(&bytes[tfhd..tfhd + expected_tfhd.len()], &expected_tfhd);

    let trun = find_box(&bytes, *b"trun");
    // size 48 = header 8 + version/flags 4 + sample_count 4 + data_offset 4 +
    // first_sample_flags 4 + 3 sample * (duration 4 + composition offset 4)
    let expected_trun_header = [
        0x00, 0x00, 0x00, 0x30, b't', b'r', b'u', b'n', //
        0x01, 0x00, 0x09,
        0x05, // version 1 | first-sample-flags | sample-duration | cto | data-offset
        0x00, 0x00, 0x00, 0x03, // sample_count = 3
    ];
    assert_eq!(
        &bytes[trun..trun + expected_trun_header.len()],
        &expected_trun_header
    );

    // data_offset は moof のサイズ + 8 である (§15.7)
    let moof = find_box(&bytes, *b"moof");
    let moof_size = u32::from_be_bytes(
        bytes[moof..moof + 4]
            .try_into()
            .expect("moof の size は 4 バイトであること"),
    );
    let data_offset = u32::from_be_bytes(
        bytes[trun + 16..trun + 20]
            .try_into()
            .expect("trun の data_offset は 4 バイトであること"),
    );
    assert_eq!(data_offset, moof_size + 8);

    // first_sample_flags と per-sample record の並び (duration, composition offset)
    let expected_records = [
        0x00, 0x00, 0x00, 0x01, // first_sample_flags = 1
        0x00, 0x00, 0x00, 0x64, // duration[0] = 100
        0xFF, 0xFF, 0xFF, 0xFF, // cto[0] = -1 (signed 32 bit)
        0x00, 0x00, 0x00, 0xC8, // duration[1] = 200
        0x00, 0x00, 0x00, 0x00, // cto[1] = 0
        0x00, 0x00, 0x00, 0xC8, // duration[2] = 200
        0x00, 0x00, 0x00, 0x02, // cto[2] = 2
    ];
    assert_eq!(
        &bytes[trun + 20..trun + 20 + expected_records.len()],
        &expected_records
    );
}

#[test]
fn reconstruct_uses_trun_version_one_for_video_with_edit_list_and_negative_offset() {
    // §15.6: elst ありの video は通常 version 0 だが、負の composition time offset を
    // 持つ chunk は version 0 では表現できないため version 1 になる。
    let defaults = video_defaults(true);
    let mut chunk = audio_chunk(&[10], &[1024]);
    chunk.composition_time_offsets = vec![-1];
    let bytes = chunk
        .reconstruct(&defaults)
        .expect("reconstruct に成功すること");
    let trun = find_box(&bytes, *b"trun");
    assert_eq!(
        bytes[trun + 8],
        1,
        "negative offset では version 1 になること"
    );
}

#[test]
fn reconstruct_golden_bytes_for_tfhd_default_sample_duration() {
    // §15.4: effective な durations が全て同じで trex の既定値と異なるとき、tfhd は
    // default-sample-duration-present (0x8) を立てて値を運ぶ。
    let chunk = audio_chunk(&[10, 10, 10], &[100, 100, 100]);
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    let tfhd = find_box(&bytes, *b"tfhd");
    // size 24 = header 8 + version/flags 4 + track_ID 4 + duration 4 + size 4
    let expected = [
        0x00, 0x00, 0x00, 0x18, b't', b'f', b'h', b'd', //
        0x00, 0x02, 0x00,
        0x18, // base-is-moof | default-sample-duration | default-sample-size
        0x00, 0x00, 0x00, 0x01, // track_ID = 1
        0x00, 0x00, 0x00, 0x64, // default_sample_duration = 100
        0x00, 0x00, 0x00, 0x0A, // default_sample_size = 10
    ];
    assert_eq!(&bytes[tfhd..tfhd + expected.len()], &expected);
}

#[test]
fn reconstruct_golden_bytes_for_trun_sample_flags() {
    // §15.6: effective な flags が「全 sample 同一」でも「先頭だけ異なる」でもないとき、
    // trun は sample-flags-present (0x400) を立てて per-sample の flags を運ぶ。
    let mut chunk = audio_chunk(&[10, 10, 10], &[1024, 1024, 1024]);
    chunk.sample_flags = vec![1, 2, 3];
    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");

    let trun = find_box(&bytes, *b"trun");
    // size 32 = header 8 + version/flags 4 + sample_count 4 + data_offset 4 +
    // sample_flags 3 * 4
    let expected_header = [
        0x00, 0x00, 0x00, 0x20, b't', b'r', b'u', b'n', //
        0x00, 0x00, 0x04, 0x01, // sample-flags-present | data-offset-present
        0x00, 0x00, 0x00, 0x03, // sample_count = 3
    ];
    assert_eq!(&bytes[trun..trun + expected_header.len()], &expected_header);

    let expected_flags = [
        0x00, 0x00, 0x00, 0x01, // sample_flags[0] = 1
        0x00, 0x00, 0x00, 0x02, // sample_flags[1] = 2
        0x00, 0x00, 0x00, 0x03, // sample_flags[2] = 3
    ];
    assert_eq!(
        &bytes[trun + 20..trun + 20 + expected_flags.len()],
        &expected_flags
    );
}

#[test]
fn reconstruct_omits_sample_description_index_for_event_only_chunks() {
    // §15.6: n == 0 の chunk は optional な tfhd default を出さない。§15.4 の
    // sample-description-index の条件より §15.6 を優先し、ID 2 が trex と異なっても
    // 再構成の tfhd には出さない。canonical encode は effective 値として ID 2 を出す。
    let mut chunk = chunk_with_payload(&[], &[], 0);
    chunk.sample_description_index = 2;
    let object = LocmafGroupState::new(audio_defaults())
        .encode_full(&chunk)
        .expect("full encode に成功すること");
    assert_eq!(
        object.encode().expect("encode に成功すること"),
        vec![0x02, 0x06, 0x02, 0x02, 0x0A, 0x00, 0x0E, 0x00],
        "canonical encode は n == 0 でも effective な ID 2 を出すこと"
    );

    let bytes = chunk
        .reconstruct(&audio_defaults())
        .expect("reconstruct に成功すること");
    let tfhd = find_box(&bytes, *b"tfhd");
    let expected = [
        0x00, 0x00, 0x00, 0x10, b't', b'f', b'h', b'd', //
        0x00, 0x02, 0x00, 0x00, // default-base-is-moof のみ
        0x00, 0x00, 0x00, 0x01, // track_ID = 1
    ];
    assert_eq!(&bytes[tfhd..tfhd + expected.len()], &expected);
}
