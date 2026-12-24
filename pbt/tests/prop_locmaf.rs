//! LOCMAF の Object codec と正規化再構成の PBT
//!
//! draft-einarsson-moq-locmaf-02 §7〜§15 の規則に基づき、公開 API だけで次を検証する。
//!
//! - 有効な full chunk の encode → decode → apply が effective 値を保存すること (§11, §15.1)
//! - full header の後に delta header を積む列で各 chunk が復元されること (§12)
//! - 正規化再構成が同じ effective 値から常に同じ bytes を返すこと (§15)
//! - rawBoxes Object の encode → decode 往復 (§9)
//!
//! 生成器は valid-by-construction とし、sample size の合計と mdat payload 長、
//! CENC の幅と合計、BMDT と sequence number の導出規則を常に満たす値だけを作る。
//! 検証対象は公開 API ([`LocmafChunk`] / [`LocmafObject`] / [`LocmafGroupState`]) に限る。

use bytes::Bytes;
use pbt::common::test_runner;
use shiguredo_moqt::locmaf::{
    LocmafCenc, LocmafChunk, LocmafGenBox, LocmafGroupState, LocmafHeaderKind, LocmafObject,
    LocmafSubsampleMap, LocmafTencDefaults, LocmafTrackDefaults, LocmafTrexDefaults,
};
use shiguredo_moqt::varint;

/// 1 chunk の sample 数の上限 (生成器側)
///
/// 低遅延 CMAF の chunk は数 sample 程度であるため、全分岐を踏むには 0〜8 で十分である。
const MAX_SAMPLES: usize = 8;

/// LOCMAF Object payload の locmafHeader の properties_length を返す
///
/// genBox 要素は box_size で自己区切りされるため、先頭から読み飛ばして header を探す。
/// 空 delta の検証で、property block が実際に空であることを確かめるために使う。
fn header_properties_length(payload: &[u8]) -> usize {
    let mut pos = 0;
    loop {
        let (element_type, len) =
            varint::decode(&payload[pos..]).expect("element_type を読めること");
        pos += len;
        match element_type {
            1 => {
                let (box_size, len) =
                    varint::decode(&payload[pos..]).expect("box_size を読めること");
                pos += len + box_size as usize;
            }
            2 | 3 => {
                let (properties_length, _) =
                    varint::decode(&payload[pos..]).expect("properties_length を読めること");
                return properties_length as usize;
            }
            other => panic!("想定外の element type: {other}"),
        }
    }
}

/// 代表値と乱数を混ぜて u32 を生成する
///
/// trex の既定値と一致する値を高確率で含め、既定値の省略経路 (§11.1) を踏む。
fn sample_u32_value(ctx: &mut noprop::TestCaseContext, values: &[u32]) -> u32 {
    if noprop::sample_bool(ctx) {
        noprop::sample_choice(ctx, values)
    } else {
        noprop::sample_u32_in(ctx, 0..=64)
    }
}

/// 再構成の既定値を生成する
///
/// draft-einarsson-moq-locmaf-02 §6 / §15.6: track_ID、timescale、hdlr、elst の有無、
/// trex の既定値、tenc の既定値は呼び出し側が CMAF Header から取り出す。audio / video の
/// 両方と、保護あり / なしの両方を生成する。
fn sample_track_defaults(ctx: &mut noprop::TestCaseContext) -> LocmafTrackDefaults {
    let handler_type = if noprop::sample_bool(ctx) {
        *b"vide"
    } else {
        *b"soun"
    };
    let trex = LocmafTrexDefaults {
        default_sample_description_index: noprop::sample_u32_in(ctx, 0..=2),
        default_sample_duration: sample_u32_value(ctx, &[0, 1024]),
        default_sample_size: sample_u32_value(ctx, &[0, 100]),
        default_sample_flags: sample_u32_value(ctx, &[0, 0x0200_0000]),
    };
    // 保護された track では per-sample IV サイズを変え、ID 9 / ID 16 の省略と明示の
    // 両方を踏む (§11.1, §15.8)。tenc の残りの既定値は再構成に影響しない。
    let tenc = if noprop::sample_bool(ctx) {
        Some(LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: noprop::sample_choice(ctx, &[0u8, 8, 16]),
            default_constant_iv: Vec::new(),
            default_kid: [0; 16],
            scheme_type: *b"cenc",
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
        })
    } else {
        None
    };
    LocmafTrackDefaults {
        track_id: noprop::sample_u32(ctx),
        timescale: noprop::sample_choice(ctx, &[48_000, 90_000, 1_000]),
        handler_type,
        has_edit_list: noprop::sample_bool(ctx),
        trex,
        tenc,
    }
}

/// moof より前に置く genBox 列を生成する
///
/// draft-einarsson-moq-locmaf-02 §8: genBox は 1 要素に 1 つの ISO box を運び、
/// payload は 8 バイトの box header を除いた内容である。内容は再構成まで不透明である。
fn sample_gen_boxes(ctx: &mut noprop::TestCaseContext) -> Vec<LocmafGenBox> {
    let count = noprop::sample_usize_in(ctx, 0..=2);
    (0..count)
        .map(|_| {
            let box_name = noprop::sample_choice(ctx, &[*b"styp", *b"emsg", *b"prft", *b"uuid"]);
            // draft-einarsson-moq-locmaf-02 §8.1: uuid box の payload は 16 バイトの
            // usertype を先頭に含む。それ以外の box の内容は再構成まで不透明である。
            let payload_len = if &box_name == b"uuid" {
                noprop::sample_usize_in(ctx, 16..=32)
            } else {
                // FullBox の version/flags を含む最小構成を生成し、LOCMAF の外側の
                // ISO BMFF 構造検証を呼び出し側に委ねる方針と整合させる。
                noprop::sample_usize_in(ctx, 4..=12)
            };
            LocmafGenBox::new(box_name, noprop::sample_bytes_vec(ctx, payload_len))
        })
        .collect()
}

/// sub-sample map を生成する
///
/// draft-einarsson-moq-locmaf-02 §15.8: sub-sample ごとの BytesOfClearData と
/// BytesOfProtectedData の合計は、その sample の size に一致しなければならない。
/// aux_size = per_sample_IV_size + 2 + 6 * subsample_count は 255 以下でなければならない
/// ため、各 sample の sub-sample 数は 0〜2 に抑える。
fn sample_subsample_map(
    ctx: &mut noprop::TestCaseContext,
    sample_sizes: &[u32],
) -> LocmafSubsampleMap {
    let mut counts = Vec::new();
    let mut bytes_of_clear_data = Vec::new();
    let mut bytes_of_protected_data = Vec::new();
    for size in sample_sizes {
        let count = noprop::sample_u16_in(ctx, 0..=2);
        counts.push(count);
        let mut remaining = *size;
        for index in 0..count {
            // 最後の sub-sample に残りをまとめ、合計を sample size に一致させる
            let clear = if index + 1 == count {
                0
            } else {
                noprop::sample_u32_in(ctx, 0..=remaining)
            };
            remaining -= clear;
            let protected = if index + 1 == count {
                remaining
            } else {
                noprop::sample_u32_in(ctx, 0..=remaining)
            };
            remaining -= protected;
            bytes_of_clear_data.push(clear as u16);
            bytes_of_protected_data.push(protected);
        }
    }
    LocmafSubsampleMap {
        counts,
        bytes_of_clear_data,
        bytes_of_protected_data,
    }
}

/// 有効な chunk を生成する
///
/// - sample size の合計は mdat payload 長に一致させる (§11.2)
/// - n == 0 のときは mdat payload を空にする (§11.2, §14)
/// - CENC は per-sample IV サイズ、IV の連結長、sub-sample map の合計を整合させる (§15.8)
fn sample_chunk(ctx: &mut noprop::TestCaseContext, defaults: &LocmafTrackDefaults) -> LocmafChunk {
    let sample_count = noprop::sample_usize_in(ctx, 0..=MAX_SAMPLES) as u32;
    let n = sample_count as usize;

    // sample size: 全 sample 同一 / 非一様 / 全 0 を作り分ける (§11.2, §15.6.1)
    let size_mode = noprop::sample_weighted_index(ctx, &[1, 1, 1]);
    let sample_sizes: Vec<u32> = if n == 0 {
        Vec::new()
    } else {
        match size_mode {
            0 => {
                let size = sample_u32_value(ctx, &[0, 100, defaults.trex.default_sample_size]);
                vec![size; n]
            }
            1 if n > 1 => {
                // n > 1 で必ず非一様にする
                let base = noprop::sample_u32_in(ctx, 0..=64);
                let mut sizes = vec![base; n];
                sizes[1] = base + 1 + noprop::sample_u32_in(ctx, 0..=3);
                for size in sizes.iter_mut().skip(2) {
                    *size = noprop::sample_u32_in(ctx, 0..=64);
                }
                sizes
            }
            _ => (0..n).map(|_| noprop::sample_u32_in(ctx, 0..=64)).collect(),
        }
    };
    let mdat_len: usize = sample_sizes.iter().map(|size| *size as usize).sum();

    // duration: 全て同一 / 非一様 (§11.1)
    let sample_durations: Vec<u32> = if n == 0 {
        Vec::new()
    } else if noprop::sample_bool(ctx) {
        let duration = sample_u32_value(ctx, &[0, 512, defaults.trex.default_sample_duration]);
        vec![duration; n]
    } else if n > 1 {
        let base = noprop::sample_u32_in(ctx, 0..=1024);
        let mut durations = vec![base; n];
        durations[0] = base + 1 + noprop::sample_u32_in(ctx, 0..=3);
        durations
    } else {
        vec![noprop::sample_u32_in(ctx, 0..=1024)]
    };

    // sample flags: 全 sample 同一 / 先頭だけ異なる / 単一値にも先頭差にも集約できない形、
    // の 3 通りを作り分ける (§11.1)
    let sample_flags: Vec<u32> = if n == 0 {
        Vec::new()
    } else {
        match noprop::sample_weighted_index(ctx, &[1, 1, 1]) {
            0 => {
                let flags =
                    sample_u32_value(ctx, &[0, 0x0200_0000, defaults.trex.default_sample_flags]);
                vec![flags; n]
            }
            1 if n > 1 => {
                let rest = sample_u32_value(ctx, &[0, defaults.trex.default_sample_flags]);
                let mut flags = vec![rest; n];
                flags[0] = rest.wrapping_add(1);
                flags
            }
            _ if n > 2 => {
                let base =
                    sample_u32_value(ctx, &[0, 0x0200_0000, defaults.trex.default_sample_flags]);
                let mut flags = vec![base; n];
                flags[2] = base.wrapping_add(1);
                flags
            }
            _ => (0..n)
                .map(|_| sample_u32_value(ctx, &[0, 0x0200_0000]))
                .collect(),
        }
    };

    // composition time offset: 全て 0 / 負を含む / 非負のみ (§7.3, §11.1)
    let composition_time_offsets: Vec<i32> = if n == 0 {
        Vec::new()
    } else {
        match noprop::sample_weighted_index(ctx, &[2, 1, 1]) {
            0 => vec![0; n],
            1 => {
                let mut offsets = (0..n)
                    .map(|_| noprop::sample_i32_in(ctx, -1000..=1000))
                    .collect::<Vec<_>>();
                // 負の offset を必ず含め、trun version 1 の分岐を踏む (§15.6)
                offsets[0] = -noprop::sample_i32_in(ctx, 1..=1000);
                offsets
            }
            _ => (0..n)
                .map(|_| noprop::sample_i32_in(ctx, 0..=1000))
                .collect(),
        }
    };

    let sample_description_index = if noprop::sample_bool(ctx) {
        defaults.trex.default_sample_description_index
    } else {
        noprop::sample_u32(ctx)
    };

    // sequence number は 0 と 32 bit 全域と境界値を混ぜる (§10.1, §12.3)
    let sequence_number = match noprop::sample_weighted_index(ctx, &[1, 1, 1]) {
        0 => 0,
        1 => u32::MAX,
        _ => noprop::sample_u32(ctx),
    };
    let base_media_decode_time = match noprop::sample_weighted_index(ctx, &[1, 1, 2]) {
        0 => 0,
        1 => u64::from(noprop::sample_u32(ctx)),
        _ => noprop::sample_u64(ctx),
    };

    // CENC: 保護された track でだけ生成する (§10.4, §15.8)
    let protected = defaults
        .tenc
        .as_ref()
        .is_some_and(|tenc| tenc.default_is_protected);
    let default_iv_size = defaults
        .tenc
        .as_ref()
        .map_or(0, |tenc| tenc.default_per_sample_iv_size);
    // per-sample IV を持つ scheme は every chunk で ID 9 を運ぶ必要があるため、
    // tenc の既定 IV サイズが 0 より大きい protected track では必ず CENC 情報を生成する。
    let cenc = if protected && n > 0 && (default_iv_size > 0 || noprop::sample_bool(ctx)) {
        let per_sample_iv_size = noprop::sample_choice(ctx, &[0u8, 8, 16, default_iv_size]);
        let initialization_vectors = noprop::sample_bytes_vec(ctx, n * per_sample_iv_size as usize);
        // per-sample IV サイズが 0 で sub-sample map も無い chunk は
        // 再構成対象の CENC 情報を持たないため生成しない (§15.8)
        let subsample_map = if per_sample_iv_size == 0 || noprop::sample_bool(ctx) {
            Some(sample_subsample_map(ctx, &sample_sizes))
        } else {
            None
        };
        Some(LocmafCenc {
            per_sample_iv_size,
            initialization_vectors,
            subsample_map,
        })
    } else {
        None
    };

    LocmafChunk {
        sample_count,
        base_media_decode_time,
        sequence_number,
        sample_description_index,
        sample_durations,
        sample_sizes,
        sample_flags,
        composition_time_offsets,
        cenc,
        gen_boxes: sample_gen_boxes(ctx),
        mdat_payload: noprop::sample_bytes_vec(ctx, mdat_len).into(),
    }
}

/// event-only (n == 0) の chunk を生成する
///
/// draft-einarsson-moq-locmaf-02 §14: sample を持たない track の chunk は
/// trunSampleCount = 0 と空の mdat payload で表す。emsg などの genBox は header の前に
/// 運ぶ。BMDT と sequence number は呼び出し側が導出規則に合わせて与える。
fn zero_sample_chunk(
    ctx: &mut noprop::TestCaseContext,
    base_media_decode_time: u64,
    sequence_number: u32,
) -> LocmafChunk {
    LocmafChunk {
        sample_count: 0,
        base_media_decode_time,
        sequence_number,
        sample_description_index: 1,
        sample_durations: Vec::new(),
        sample_sizes: Vec::new(),
        sample_flags: Vec::new(),
        composition_time_offsets: Vec::new(),
        cenc: None,
        gen_boxes: sample_gen_boxes(ctx),
        mdat_payload: Bytes::new(),
    }
}

/// full header の encode → decode → apply が effective 値を保存すること
///
/// draft-einarsson-moq-locmaf-02 §11.1 の emission rule で組んだ header を decode し、
/// §11.2 / §12.2 / §12.3 / §15.1 の導出を経た effective 値が元の chunk と一致することを
/// 検証する。n == 0 の event-only chunk も対象に含める (§14)。
#[test]
fn full_chunk_roundtrip() -> noprop::TestResult {
    // 生成器が全分岐を踏んだことを事後確認するためのカバレッジゲート
    let audio_seen = std::cell::Cell::new(false);
    let video_seen = std::cell::Cell::new(false);
    let zero_sample_seen = std::cell::Cell::new(false);
    let one_sample_seen = std::cell::Cell::new(false);
    let uniform_size_seen = std::cell::Cell::new(false);
    let varying_size_seen = std::cell::Cell::new(false);
    let negative_cto_seen = std::cell::Cell::new(false);
    let cenc_seen = std::cell::Cell::new(false);
    let iv_zero_seen = std::cell::Cell::new(false);
    let subsample_seen = std::cell::Cell::new(false);
    let gen_box_seen = std::cell::Cell::new(false);

    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let defaults = sample_track_defaults(ctx);
        let chunk = sample_chunk(ctx, &defaults);

        if defaults.handler_type == *b"vide" {
            video_seen.set(true);
        } else {
            audio_seen.set(true);
        }
        if chunk.sample_count == 0 {
            zero_sample_seen.set(true);
        }
        if chunk.sample_count == 1 {
            one_sample_seen.set(true);
        }
        if chunk.sample_count > 1 {
            if chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]) {
                uniform_size_seen.set(true);
            } else {
                varying_size_seen.set(true);
            }
        }
        if chunk
            .composition_time_offsets
            .iter()
            .any(|offset| *offset < 0)
        {
            negative_cto_seen.set(true);
        }
        if let Some(ref cenc) = chunk.cenc {
            cenc_seen.set(true);
            if cenc.per_sample_iv_size == 0 {
                iv_zero_seen.set(true);
            }
            if cenc.subsample_map.is_some() {
                subsample_seen.set(true);
            }
        }
        if !chunk.gen_boxes.is_empty() {
            gen_box_seen.set(true);
        }

        // full header の Object を組み立て、wire bytes を経由して decode する (§7, §11)
        let mut encode_state = LocmafGroupState::new(defaults.clone());
        let object = encode_state
            .encode_full(&chunk)
            .expect("生成した有効な chunk の full encode は成功すること");
        assert_eq!(
            object.header_kind(),
            Some(LocmafHeaderKind::Full),
            "encode_full は full header の Object を返すこと"
        );
        let bytes = object.encode().expect("full Object の encode は成功すること");
        let decoded_object =
            LocmafObject::decode(&bytes).expect("encode した full Object を decode できること");
        let input = Bytes::from(bytes.clone());
        let input_start = input.as_ptr() as usize;
        let input_end = input_start + input.len();
        let decoded_bytes = LocmafObject::decode_bytes(input)
            .expect("encode した full Object を Bytes 入力で decode できること");
        let mdat_payload = decoded_bytes.mdat_payload();
        if !mdat_payload.is_empty() {
            assert!(
                mdat_payload.as_ptr() as usize >= input_start
                    && (mdat_payload.as_ptr() as usize) < input_end,
                "decode_bytes の mdat payload が入力の Bytes の範囲を共有すること"
            );
        }
        for gen_box in decoded_bytes.gen_boxes() {
            if !gen_box.payload.is_empty() {
                assert!(
                    gen_box.payload.as_ptr() as usize >= input_start
                        && (gen_box.payload.as_ptr() as usize) < input_end,
                    "decode_bytes の genBox payload が入力の Bytes の範囲を共有すること"
                );
            }
        }
        assert_eq!(
            decoded_bytes, object,
            "Bytes 入力の full Object の decode / encode が往復すること"
        );
        assert_eq!(
            decoded_object, object,
            "full Object の decode / encode が往復すること"
        );
        assert_eq!(
            decoded_object.encode().expect("decode した Object の再 encode"),
            bytes,
            "decode した Object の再 encode が同じ bytes になること"
        );

        // 参照状態を空から作り直して apply する (§15.1)
        let mut apply_state = LocmafGroupState::new(defaults.clone());
        let applied = apply_state
            .apply(&decoded_object)
            .expect("full header の Object を apply できること")
            .expect("moof を持つ Object は chunk を返すこと");
        assert_eq!(
            applied, chunk,
            "full header の往復で effective 値 (sample size / duration / flags / CTO / CENC) が一致すること"
        );
        assert!(
            decoded_object.raw_boxes_bytes().is_none(),
            "moof を持つ Object は rawBoxes の Bytes を返さないこと"
        );

        // apply が返す mdat_payload も decode_bytes の入力の範囲を共有する
        let mut bytes_apply_state = LocmafGroupState::new(defaults.clone());
        let applied_bytes = bytes_apply_state
            .apply(&decoded_bytes)
            .expect("Bytes 入力の Object を apply できること")
            .expect("moof を持つ Object は chunk を返すこと");
        if !applied_bytes.mdat_payload.is_empty() {
            assert!(
                applied_bytes.mdat_payload.as_ptr() as usize >= input_start
                    && (applied_bytes.mdat_payload.as_ptr() as usize) < input_end,
                "apply が返す mdat_payload が decode_bytes の入力の Bytes の範囲を共有すること"
            );
        }

        // draft-einarsson-moq-locmaf-02 §16: sample の byte range は sample size の累積である
        let mut start = 0usize;
        for index in 0..applied.sample_count as usize {
            let expected = start..start + applied.sample_sizes[index] as usize;
            assert_eq!(
                applied.sample_byte_range(index),
                Some(expected),
                "sample {index} の byte range が sample size の累積と一致すること"
            );
            assert_eq!(
                applied.sample_duration_at(index),
                Some(applied.sample_durations[index]),
                "sample {index} の duration accessor が effective 値と一致すること"
            );
            assert_eq!(
                applied.sample_flags_at(index),
                Some(applied.sample_flags[index]),
                "sample {index} の flags accessor が effective 値と一致すること"
            );
            assert_eq!(
                applied.sample_composition_time_offset(index),
                Some(applied.composition_time_offsets[index]),
                "sample {index} の composition time offset accessor が effective 値と一致すること"
            );
            start += applied.sample_sizes[index] as usize;
        }
        // 全 sample を順に返す iterator が、個別 accessor と同じ範囲を同じ順で返すこと
        let byte_ranges: Vec<_> = applied.sample_byte_ranges().collect();
        assert_eq!(
            byte_ranges.len(),
            applied.sample_count as usize,
            "sample_byte_ranges が全 sample の範囲を返すこと"
        );
        for (index, range) in byte_ranges.iter().enumerate() {
            assert_eq!(
                applied.sample_byte_range(index),
                Some(range.clone()),
                "sample {index} の byte range が iterator と accessor で一致すること"
            );
        }
        let subsample_ranges: Vec<_> = applied.sample_subsample_ranges().collect();
        let subsample_count = applied
            .cenc
            .as_ref()
            .and_then(|cenc| cenc.subsample_map.as_ref())
            .map_or(0, |map| map.counts.len());
        assert_eq!(
            subsample_ranges.len(),
            subsample_count,
            "sample_subsample_ranges が sub-sample map の全 sample の範囲を返すこと"
        );
        for (index, range) in subsample_ranges.iter().enumerate() {
            assert_eq!(
                applied.sample_subsample_range(index),
                Some(range.clone()),
                "sample {index} の sub-sample range が iterator と accessor で一致すること"
            );
        }
        assert_eq!(
            applied.sample_byte_range(applied.sample_count as usize),
            None,
            "sample 数以上の index は byte range を持たないこと"
        );
        assert_eq!(
            applied.sample_duration_at(applied.sample_count as usize),
            None,
            "sample 数以上の index は duration を持たないこと"
        );
        assert_eq!(
            applied.sample_flags_at(applied.sample_count as usize),
            None,
            "sample 数以上の index は flags を持たないこと"
        );
        assert_eq!(
            applied.sample_composition_time_offset(applied.sample_count as usize),
            None,
            "sample 数以上の index は composition time offset を持たないこと"
        );
        Ok(())
    })?;

    assert!(
        audio_seen.get(),
        "audio track のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        video_seen.get(),
        "video track のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        zero_sample_seen.get(),
        "n == 0 の event-only chunk のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        one_sample_seen.get(),
        "n == 1 の chunk のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        uniform_size_seen.get(),
        "sample size が一様なケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        varying_size_seen.get(),
        "sample size が非一様なケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        negative_cto_seen.get(),
        "負の composition time offset のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        cenc_seen.get(),
        "CENC を持つ chunk のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        iv_zero_seen.get(),
        "per-sample IV サイズ 0 の CENC のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        subsample_seen.get(),
        "sub-sample map を持つ CENC のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        gen_box_seen.get(),
        "genBox を持つ chunk のケースが 1 つも観測されなかった\n{runner}"
    );
    Ok(())
}

/// full header の後に delta header を積む列が各 chunk を復元すること
///
/// draft-einarsson-moq-locmaf-02 §12.2 / §12.3: delta chunk の BMDT は直前の chunk の
/// effective な sample duration の合計から、sequence number は直前の値と step から導出する。
/// その導出に合わせて chunk を作り、encode_full / encode_delta → decode → apply が
/// 各 chunk を復元することを検証する。§12.5 の空 delta (properties_length == 0)、
/// §14 の event-only chunk (n == 0)、および n == 0 の chunk に対する delta も作る。
#[test]
fn delta_chain_roundtrip() -> noprop::TestResult {
    let delta_seen = std::cell::Cell::new(false);
    let empty_delta_seen = std::cell::Cell::new(false);
    let step_change_seen = std::cell::Cell::new(false);
    let wrap_seen = std::cell::Cell::new(false);
    let zero_sample_delta_seen = std::cell::Cell::new(false);
    let zero_to_zero_seen = std::cell::Cell::new(false);
    let nonzero_to_zero_seen = std::cell::Cell::new(false);
    let zero_empty_delta_seen = std::cell::Cell::new(false);

    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let defaults = sample_track_defaults(ctx);
        let force_wrap = noprop::sample_bool(ctx);

        // §14 の event-only track を確実に作るため、半分のケースで先頭 chunk を n == 0 にする
        let force_event_only = noprop::sample_bool(ctx);
        // BMDT の導出で桁あふれしないよう、group 先頭の BMDT は十分小さくする
        let first_decode_time = noprop::sample_u64_in(ctx, 0..=1_000_000_000_000);
        let mut full = if force_event_only {
            zero_sample_chunk(ctx, first_decode_time, 0)
        } else {
            let mut chunk = sample_chunk(ctx, &defaults);
            chunk.base_media_decode_time = first_decode_time;
            chunk
        };
        if force_wrap {
            // §12.3: 0xFFFFFFFF から 0 への wrap を step +1 として扱えること
            full.sequence_number = u32::MAX;
        }

        let mut encode_state = LocmafGroupState::new(defaults.clone());
        let mut chunks = vec![full];
        let mut objects = vec![
            encode_state
                .encode_full(&chunks[0])
                .expect("生成した有効な先頭 chunk の full encode は成功すること"),
        ];

        let delta_count = noprop::sample_usize_in(ctx, 1..=4);
        let mut current_step = 0i32;
        for iteration in 0..delta_count {
            let previous = chunks
                .last()
                .expect("先頭 chunk は必ず存在すること")
                .clone();

            // 直前 chunk の表現値をそのまま使い、導出値だけを変えると空 delta になる (§12.5)
            // event-only の先頭 chunk では、n == 0 のまま空 delta を積むケースを必ず作る。
            let reuse_previous = (force_event_only && iteration == 0)
                || (!(force_wrap && iteration == 0)
                    && noprop::sample_ratio(ctx, noprop::Ratio::new(1, 4)));
            let next_step = if reuse_previous {
                current_step
            } else if force_wrap && iteration == 0 {
                1
            } else {
                match noprop::sample_weighted_index(ctx, &[1, 1, 1, 2]) {
                    0 => current_step,
                    1 => current_step.wrapping_add(1),
                    2 => current_step.wrapping_sub(1),
                    _ => noprop::sample_i32_in(ctx, -(1 << 20)..=(1 << 20)),
                }
            };

            // §12.3: step を 32 bit の剰余で加える
            let sequence_number = previous.sequence_number.wrapping_add(next_step as u32);
            let wrapped = if next_step >= 0 {
                previous
                    .sequence_number
                    .checked_add(next_step as u32)
                    .is_none()
            } else {
                previous
                    .sequence_number
                    .checked_sub(next_step.unsigned_abs())
                    .is_none()
            };
            if wrapped {
                wrap_seen.set(true);
            }

            // §12.2: 直前 chunk の effective な duration の合計を BMDT に足す
            // 直前 chunk が n == 0 なら合計は 0 なので、BMDT は変わらない。
            let duration_sum: u64 = previous
                .sample_durations
                .iter()
                .map(|duration| u64::from(*duration))
                .sum();
            let base_media_decode_time = previous
                .base_media_decode_time
                .checked_add(duration_sum)
                .expect("生成した duration の合計は BMDT に収まること");

            let chunk = if reuse_previous {
                let mut reused = previous.clone();
                reused.base_media_decode_time = base_media_decode_time;
                reused.sequence_number = sequence_number;
                empty_delta_seen.set(true);
                if reused.sample_count == 0 {
                    zero_empty_delta_seen.set(true);
                }
                reused
            } else {
                let mut fresh = sample_chunk(ctx, &defaults);
                fresh.base_media_decode_time = base_media_decode_time;
                fresh.sequence_number = sequence_number;
                fresh
            };

            if chunk.sample_count == 0 {
                zero_sample_delta_seen.set(true);
            }
            if previous.sample_count == 0 && chunk.sample_count == 0 {
                zero_to_zero_seen.set(true);
            }
            if previous.sample_count > 0 && chunk.sample_count == 0 {
                nonzero_to_zero_seen.set(true);
            }

            let object = encode_state
                .encode_delta(&chunk)
                .expect("生成した有効な delta chunk の encode は成功すること");
            assert_eq!(
                object.header_kind(),
                Some(LocmafHeaderKind::Delta),
                "encode_delta は delta header の Object を返すこと"
            );
            if reuse_previous {
                // §12.5: 直前 chunk と同じ表現値なら properties_length は 0 になる。
                // ゲートを立てるだけでなく、実際の bytes で空 delta を確認する。
                let encoded = object.encode().expect("空 delta の encode は成功すること");
                assert_eq!(
                    header_properties_length(&encoded),
                    0,
                    "同じ表現値を再利用した delta の properties_length は 0 であること"
                );
            }
            if next_step != current_step {
                step_change_seen.set(true);
            }
            objects.push(object);
            chunks.push(chunk);
            current_step = next_step;
            delta_seen.set(true);
        }

        // decode と apply を先頭から順に行い、各 chunk が復元されることを確かめる
        let mut apply_state = LocmafGroupState::new(defaults.clone());
        for (index, object) in objects.iter().enumerate() {
            let bytes = object.encode().expect("Object の encode は成功すること");
            let decoded =
                LocmafObject::decode(&bytes).expect("encode した Object を decode できること");
            assert_eq!(
                decoded, *object,
                "delta 列の {index} 番目の Object の decode / encode が往復すること"
            );
            let applied = apply_state
                .apply(&decoded)
                .expect("delta 列の Object を apply できること")
                .expect("moof を持つ Object は chunk を返すこと");
            assert_eq!(
                applied, chunks[index],
                "delta 列の {index} 番目の chunk で effective 値が一致すること"
            );

            // §15: 同じ effective 値からは常に同じ bytes に再構成される
            let first = applied
                .reconstruct(&defaults)
                .expect("decode した chunk の再構成は成功すること");
            let second = applied
                .reconstruct(&defaults)
                .expect("同じ chunk の再構成は成功すること");
            assert_eq!(
                first, second,
                "delta 列の {index} 番目の chunk の再構成が決定的であること"
            );
        }
        Ok(())
    })?;

    assert!(
        delta_seen.get(),
        "delta chunk のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        empty_delta_seen.get(),
        "空 delta のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        step_change_seen.get(),
        "sequence number の step が変化するケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        wrap_seen.get(),
        "sequence number が wrap するケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        zero_sample_delta_seen.get(),
        "n == 0 の delta chunk のケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        zero_to_zero_seen.get(),
        "n == 0 の chunk に n == 0 の delta を積むケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        nonzero_to_zero_seen.get(),
        "n > 0 の chunk に n == 0 の delta を積むケースが 1 つも観測されなかった\n{runner}"
    );
    assert!(
        zero_empty_delta_seen.get(),
        "n == 0 の chunk に対する空 delta のケースが 1 つも観測されなかった\n{runner}"
    );
    Ok(())
}

/// 正規化再構成が同じ effective 値から常に同じ bytes を返すこと
///
/// draft-einarsson-moq-locmaf-02 §15: 同じ effective 値、genBox 列、mdat payload、
/// CMAF Header からは byte 単位で同一の CMAF chunk を再構成しなければならない。
/// 再構成は 2 回呼んでも一致し、encode 前の chunk と decode 後の chunk でも一致する。
/// mdat は genBox 列と moof の直後に、`uint32be(8 + len(P)) | 'mdat'` ヘッダ付きで置かれる
/// (§15.2, §15.7)。
#[test]
fn reconstruct_is_deterministic() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let defaults = sample_track_defaults(ctx);
        let chunk = sample_chunk(ctx, &defaults);

        let mut encode_state = LocmafGroupState::new(defaults.clone());
        let object = encode_state
            .encode_full(&chunk)
            .expect("生成した有効な chunk の full encode は成功すること");
        let bytes = object.encode().expect("Object の encode は成功すること");

        let decoded =
            LocmafObject::decode(&bytes).expect("encode した Object を decode できること");
        let mut apply_state = LocmafGroupState::new(defaults.clone());
        let applied = apply_state
            .apply(&decoded)
            .expect("full header の Object を apply できること")
            .expect("moof を持つ Object は chunk を返すこと");
        assert_eq!(
            applied, chunk,
            "再構成の入力になる effective 値が往復すること"
        );

        let first = applied
            .reconstruct(&defaults)
            .expect("decode した chunk の再構成は成功すること");
        let second = applied
            .reconstruct(&defaults)
            .expect("同じ chunk の再構成は成功すること");
        assert_eq!(
            first, second,
            "同じ effective 値からの再構成は常に同じ bytes を返すこと"
        );

        let original = chunk
            .reconstruct(&defaults)
            .expect("encode 前の chunk の再構成は成功すること");
        assert_eq!(
            first, original,
            "encode → decode を経ても正規形の bytes が変わらないこと"
        );

        // §15.2: mdat は genBox 列と moof の直後に置かれる
        // §15.7: mdat のヘッダは uint32be(8 + len(P)) | 'mdat' である
        let mdat_start = first
            .len()
            .checked_sub(chunk.mdat_payload.len() + 8)
            .expect("再構成の出力は mdat ヘッダと payload を含むこと");
        assert_eq!(
            &first[mdat_start..mdat_start + 4],
            &(8 + chunk.mdat_payload.len() as u32).to_be_bytes(),
            "mdat の box size が 8 + payload 長であること"
        );
        assert_eq!(
            &first[mdat_start + 4..mdat_start + 8],
            b"mdat",
            "mdat の box type が正しいこと"
        );
        assert_eq!(
            &first[mdat_start + 8..],
            &chunk.mdat_payload[..],
            "mdat payload が変更されずに運ばれること"
        );
        Ok(())
    })?;
    Ok(())
}

/// rawBoxes Object の encode → decode 往復
///
/// draft-einarsson-moq-locmaf-02 §9.1 / §9.4: boxes は 1 つ以上の完全な ISO BMFF box を
/// 連結したもので、box の size の合計は Object の残り全部に一致する。正規形は運ばれた
/// bytes そのものである。encode した Object を decode すると同じ boxes が得られる。
#[test]
fn raw_boxes_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let count = noprop::sample_usize_in(ctx, 1..=3);
        let mut boxes = Vec::new();
        for _ in 0..count {
            let box_name = noprop::sample_choice(ctx, &[*b"ftyp", *b"moov", *b"emsg", *b"uuid"]);
            // draft-einarsson-moq-locmaf-02 §8.1 / §9.1: uuid box は box header 8 バイト +
            // usertype 16 バイトを最低限持つ。それ以外の box の内容は不透明である。
            let payload_len = if &box_name == b"uuid" {
                noprop::sample_usize_in(ctx, 16..=32)
            } else {
                // FullBox / container の最小構成を生成し、LOCMAF の外側の ISO BMFF 構造検証を
                // 呼び出し側に委ねる方針と整合させる。
                noprop::sample_usize_in(ctx, 4..=16)
            };
            let payload = noprop::sample_bytes_vec(ctx, payload_len);
            let box_size = 8 + payload.len() as u32;
            boxes.extend_from_slice(&box_size.to_be_bytes());
            boxes.extend_from_slice(&box_name);
            boxes.extend_from_slice(&payload);
        }

        let object = LocmafObject::new_raw_boxes(boxes.clone())
            .expect("生成した完全な ISO BMFF box 列は rawBoxes にできること");
        assert_eq!(
            object.raw_boxes(),
            Some(boxes.as_slice()),
            "rawBoxes Object は運ばれた bytes をそのまま返すこと"
        );
        assert_eq!(
            object.raw_boxes_bytes().map(|bytes| bytes.as_ref()),
            Some(boxes.as_slice()),
            "rawBoxes Object の Bytes アクセサーが同じ bytes を返すこと"
        );
        assert_eq!(
            object.header_kind(),
            None,
            "rawBoxes Object は moof header を持たないこと"
        );

        let bytes = object
            .encode()
            .expect("rawBoxes Object の encode は成功すること");
        let input = Bytes::from(bytes.clone());
        let input_start = input.as_ptr() as usize;
        let input_end = input_start + input.len();
        let decoded_bytes = LocmafObject::decode_bytes(input)
            .expect("encode した rawBoxes Object を Bytes 入力で decode できること");
        let raw_boxes = decoded_bytes
            .raw_boxes_bytes()
            .expect("decode した rawBoxes Object が boxes を返すこと");
        assert!(
            raw_boxes.as_ptr() as usize >= input_start && (raw_boxes.as_ptr() as usize) < input_end,
            "decode_bytes の rawBoxes が入力の Bytes の範囲を共有すること"
        );
        assert_eq!(
            raw_boxes.as_ref(),
            boxes.as_slice(),
            "Bytes 入力の rawBoxes が元の box 列と一致すること"
        );
        let decoded =
            LocmafObject::decode(&bytes).expect("encode した rawBoxes Object を decode できること");
        assert_eq!(
            decoded.raw_boxes(),
            Some(boxes.as_slice()),
            "decode した rawBoxes の bytes が元の box 列と一致すること"
        );
        assert_eq!(
            decoded, object,
            "rawBoxes Object の decode / encode が往復すること"
        );
        assert_eq!(
            decoded.encode().expect("decode した Object の再 encode"),
            bytes,
            "decode した rawBoxes Object の再 encode が同じ bytes になること"
        );
        Ok(())
    })?;
    Ok(())
}
