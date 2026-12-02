use super::*;

#[test]
fn sample_sizes_come_from_the_list_with_the_last_derived() {
    // §11.2: ID 1 (trunSampleSizes) がある場合、先頭 n-1 個はその値で、最後の
    // sample_size[n-1] = P - sum(listed) である。
    // ID 10 = 0、ID 14 = 2、ID 1 = [100]、mdat payload = 220 バイト。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x01, 0x01, 0x64, // ID 1: length 1, value 100
    ];
    let chunk = apply_full(&full_object(&block, &[0xAB; 220])).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![100, 120]);
}

#[test]
fn sample_sizes_allow_a_zero_size_last_sample() {
    // §11.2: sum(listed) が P と等しい場合、最後の sample size は 0 になる。
    // ID 1 = [200]、mdat payload = 200 バイト。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x01, 0x02, 0x80, 0xC8, // ID 1: length 2, value 200 (vi64 2 バイト)
    ];
    let chunk = apply_full(&full_object(&block, &[0xAB; 200])).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![200, 0]);
}

#[test]
fn sample_sizes_come_from_three_listed_values() {
    // §11.2: n = 3 のとき ID 1 は 2 個。最後の size は 60 - (10 + 20) = 30。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x03, // ID 14 = 3
        0x01, 0x02, 0x0A, 0x14, // ID 1: length 2, values 10, 20
    ];
    let chunk = apply_full(&full_object(&block, &[0xAB; 60])).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![10, 20, 30]);
}

#[test]
fn sample_sizes_come_from_the_tfhd_default_size() {
    // §11.2: ID 6 (tfhdDefaultSampleSize) がある場合、全 sample がその size を持つ。
    // ID 6 = 50、n = 2、P = 100 なので全 sample が 50 バイト。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x06, 0x32, // ID 6 = 50
    ];
    let chunk = apply_full(&full_object(&block, &[0xAB; 100])).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![50, 50]);
}

#[test]
fn sample_sizes_of_a_single_sample_come_from_the_payload_length() {
    // §11.2: n == 1 の場合、唯一の sample size は P そのものであり、
    // trex.default_sample_size は参照しない。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x01, // ID 14 = 1
    ];
    let chunk = apply_full(&full_object(&block, &[0xAB; 7])).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![7]);
}

#[test]
fn sample_sizes_come_from_the_trex_default_size() {
    // §11.2: ID 1 も ID 6 も無く、n > 1 の場合は trex.default_sample_size が非 0 なら
    // 全 sample がその size を持つ。
    let defaults = audio_defaults_with_sample_size(50);
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    let chunk =
        apply_full_with(&full_object(&block, &[0xAB; 100]), &defaults).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![50, 50]);
}

#[test]
fn sample_sizes_are_zero_when_the_payload_is_empty() {
    // §11.2: trex.default_sample_size が 0 で P == 0 の場合、全 sample の size は 0。
    // event track が 0 サイズの sample を複数運ぶケースである。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    let chunk = apply_full(&full_object(&block, &[])).expect("適用できること");
    assert_eq!(chunk.sample_sizes, vec![0, 0]);
}

#[test]
fn sample_sizes_are_rejected_without_any_source() {
    // §11.2: size を導出できる条件がすべて成り立たない chunk は malformed である。
    // n = 2、trex.default_sample_size = 0、P = 10、ID 1 / ID 6 なし。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    assert_eq!(
        apply_full(&full_object(&block, &[0xAB; 10]))
            .expect_err("size を導出できない chunk は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn sample_sizes_reject_a_list_sum_above_the_payload() {
    // §11.2 / §18: sum(listed) > P の chunk は拒否する。ID 1 = [230]、P = 220。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x01, 0x02, 0x80, 0xE6, // ID 1: length 2, value 230
    ];
    assert_eq!(
        apply_full(&full_object(&block, &[0xAB; 220])).expect_err("sum(listed) > P は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn sample_sizes_reject_a_default_that_does_not_fill_the_payload() {
    // §11.2 / §18: default から導出した n × size が P と一致しない chunk は拒否する。
    // ID 6 = 50、n = 2、P = 90 なので 100 ≠ 90。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x06, 0x32, // ID 6 = 50
    ];
    assert_eq!(
        apply_full(&full_object(&block, &[0xAB; 90])).expect_err("n × size != P は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn sample_sizes_reject_the_trex_default_when_it_does_not_fill_the_payload() {
    // §11.2: trex.default_sample_size = 50、n = 2、P = 90 では 100 ≠ 90 なので拒否する。
    let defaults = audio_defaults_with_sample_size(50);
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
    ];
    assert_eq!(
        apply_full_with(&full_object(&block, &[0xAB; 90]), &defaults)
            .expect_err("trex 由来の n × size != P は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn sample_sizes_accept_redundant_size_fields_for_a_single_sample() {
    // §11.2 は encoder に n == 1 で ID 1 / ID 6 を省略する MUST を課すが、同じ節の
    // 受信側 MUST reject 一覧には含まれない。受信側は、値が P と矛盾しない decode 等価な
    // 冗長 field を受理する。ID 1 が present な場合は §11.2 の MUST NOT consult により
    // ID 6 の値を参照しない。
    //
    // ID 1 を長さ 0 のリストとして持つ full header
    let list_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x01, // ID 14 = 1
        0x01, 0x00, // ID 1: length 0
    ];
    let chunk = apply_full(&full_object(&list_block, &[0xAB; 10]))
        .expect("n == 1 で空の ID 1 を持つ chunk は受理");
    assert_eq!(chunk.sample_sizes, vec![10]);

    // ID 6 が payload 長と一致する full header
    let default_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x01, // ID 14 = 1
        0x06, 0x0A, // ID 6 = 10
    ];
    let chunk = apply_full(&full_object(&default_block, &[0xAB; 10]))
        .expect("n == 1 で ID 6 = P を持つ chunk は受理");
    assert_eq!(chunk.sample_sizes, vec![10]);

    // ID 6 が payload 長と一致しない場合は拒否する
    let inconsistent_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x01, // ID 14 = 1
        0x06, 0x09, // ID 6 = 9
    ];
    assert_eq!(
        apply_full(&full_object(&inconsistent_block, &[0xAB; 10]))
            .expect_err("n == 1 で ID 6 != P は拒否"),
        LocmafError::InvalidSampleSize
    );

    // ID 1 (空) と ID 6 が同時に present の場合、§11.2 の MUST NOT consult により
    // ID 6 を参照せず size は P になる。
    let both_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x01, // ID 14 = 1
        0x01, 0x00, // ID 1: length 0
        0x06, 0x09, // ID 6 = 9 (P = 10 と矛盾するが ID 1 が優先される)
    ];
    let chunk = apply_full(&full_object(&both_block, &[0xAB; 10]))
        .expect("ID 1 が present なら ID 6 を参照せず受理");
    assert_eq!(chunk.sample_sizes, vec![10]);

    // ID 1 が空でない場合は n - 1 = 0 個と一致しないため拒否する
    let non_empty_list_block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x01, // ID 14 = 1
        0x01, 0x01, 0x0A, // ID 1: length 1, value 10
    ];
    assert_eq!(
        apply_full(&full_object(&non_empty_list_block, &[0xAB; 10]))
            .expect_err("n == 1 で空でない ID 1 は拒否"),
        LocmafError::InvalidListLength
    );
}

#[test]
fn sample_sizes_reject_an_event_only_chunk_with_payload() {
    // §11.2 / §15.6.1: n == 0 の chunk の mdat payload は空でなければならない。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x00, // ID 14 = 0
    ];
    assert_eq!(
        apply_full(&full_object(&block, &[0xAB])).expect_err("n == 0 で P != 0 は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn sample_sizes_reject_id1_when_sample_count_is_zero() {
    // §10.3 / §11.2: n == 0 のとき ID 1 は現れない。ID 14 = 0 と ID 1 = [1] の
    // 組み合わせは decode の時点でリスト長の不一致として拒否する。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x00, // ID 14 = 0
        0x01, 0x01, 0x01, // ID 1: length 1, value 1
    ];
    assert_eq!(
        LocmafObject::decode(&full_object(&block, &[]))
            .expect_err("n == 0 で ID 1 を持つ chunk は拒否"),
        LocmafError::InvalidListLength
    );
}

#[test]
fn sample_sizes_reject_a_list_with_the_wrong_length() {
    // §10.3: ID 1 は n-1 個である。n = 3 で 1 個しかないリストは拒否する。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x03, // ID 14 = 3
        0x01, 0x01, 0x0A, // ID 1: length 1, value 10
    ];
    assert_eq!(
        LocmafObject::decode(&full_object(&block, &[0xAB; 60]))
            .expect_err("ID 1 の要素数が n-1 でない chunk は拒否"),
        LocmafError::InvalidListLength
    );
}

#[test]
fn sample_sizes_reject_an_explicit_zero_default_with_nonzero_payload() {
    // §11.2: ID 6 = 0 は n × 0 ≠ P なので、P != 0 の chunk では拒否する。
    let block = [
        0x0A, 0x00, // ID 10 = 0
        0x0E, 0x02, // ID 14 = 2
        0x06, 0x00, // ID 6 = 0
    ];
    assert_eq!(
        apply_full(&full_object(&block, &[0xAB; 10])).expect_err("ID 6 = 0 で P != 0 は拒否"),
        LocmafError::InvalidSampleSize
    );
}

#[test]
fn sample_sizes_of_a_single_sample_do_not_consult_the_trex_default() {
    // §11.2: n == 1 の sample size は mdat payload 長そのものであり、
    // trex.default_sample_size を参照しない。trex が 50 でも P = 7 なら size は 7。
    let defaults = audio_defaults_with_sample_size(50);
    let block = minimal_full_block(1, 0);
    let chunk = apply_full_with(&full_object(&block, &[0xAB; 7]), &defaults)
        .expect("n == 1 は trex の既定値を参照せずに受理");
    assert_eq!(chunk.sample_sizes, vec![7]);
}

#[test]
fn redundant_tfhd_defaults_are_accepted_and_ignored() {
    // §4.3 / §11.1: trex 既定と同値の冗長な tfhd default を出しても effective 値は変わらない
    // (strict cmf2)。decode / apply は有効値だけを見る。
    let block = [
        0x02, 0x01, // ID 2: sample description index 1 (trex と同値)
        0x04, 0x84, 0x00, // ID 4: default duration 1024 (trex と同値)
        0x06, 0x32, // ID 6: default size 50 (trex は 0)
        0x08, 0x00, // ID 8: default flags 0 (trex と同値)
        0x0A, 0x00, // ID 10: BMDT 0
        0x0E, 0x02, // ID 14: sample count 2
    ];
    let chunk = apply_full(&full_object(&block, &[0xAB; 100]))
        .expect("冗長な tfhd default を持つ full header は受理");
    assert_eq!(chunk.sample_description_index, 1);
    assert_eq!(chunk.sample_durations, vec![1024, 1024]);
    assert_eq!(chunk.sample_flags, vec![0, 0]);
    assert_eq!(chunk.sample_sizes, vec![50, 50]);
}

#[test]
fn redundant_tfhd_defaults_reconstruct_to_the_same_canonical_bytes() {
    // §15: canonical form は冗長な field の表現選択に依存しない。trex 既定と同値の
    // strict-cmf2 field を持つ full header と、最小形の full header が同じ effective 値に
    // なり、reconstruct と encode_full の bytes も一致すること。
    let strict_block = [
        0x02, 0x01, // ID 2: sample description index 1 (trex と同値)
        0x04, 0x84, 0x00, // ID 4: default duration 1024 (trex と同値)
        0x06, 0x32, // ID 6: default size 50
        0x08, 0x00, // ID 8: default flags 0 (trex と同値)
        0x0A, 0x00, // ID 10: BMDT 0
        0x0E, 0x02, // ID 14: sample count 2
    ];
    let strict = apply_full(&full_object(&strict_block, &[0xAB; 100]))
        .expect("冗長な tfhd default を持つ full header は受理");

    let minimal_block = [
        0x06, 0x32, // ID 6: default size 50
        0x0A, 0x00, // ID 10: BMDT 0
        0x0E, 0x02, // ID 14: sample count 2
    ];
    let minimal = apply_full(&full_object(&minimal_block, &[0xAB; 100]))
        .expect("最小形の full header は受理");

    assert_eq!(strict, minimal, "effective 値が一致すること");
    assert_eq!(
        strict
            .reconstruct(&audio_defaults())
            .expect("strict-cmf2 の再構成"),
        minimal
            .reconstruct(&audio_defaults())
            .expect("最小形の再構成"),
        "canonical 再構成が bytes で一致すること"
    );

    let strict_object = LocmafGroupState::new(audio_defaults())
        .encode_full(&strict)
        .expect("strict-cmf2 の encode");
    let minimal_object = LocmafGroupState::new(audio_defaults())
        .encode_full(&minimal)
        .expect("最小形の encode");
    assert_eq!(
        strict_object.encode().expect("strict-cmf2 の bytes"),
        minimal_object.encode().expect("最小形の bytes"),
        "canonical encode が bytes で一致すること"
    );
}
