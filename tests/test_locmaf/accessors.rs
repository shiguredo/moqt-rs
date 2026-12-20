use super::*;
use shiguredo_moqt::locmaf::{LocmafCenc, LocmafSubsampleMap};

#[test]
fn sample_byte_ranges_follow_the_sample_sizes() {
    // §16: frame interface は mdat payload を sample 単位に切り出す。
    // sample の byte range はサイズの累積で決まる。
    let chunk = chunk_with_payload(&[100, 120, 5], &[1024, 1024, 1024], 225);
    assert_eq!(chunk.sample_byte_range(0), Some(0..100));
    assert_eq!(chunk.sample_byte_range(1), Some(100..220));
    assert_eq!(chunk.sample_byte_range(2), Some(220..225));
    assert_eq!(chunk.sample_byte_range(3), None);
    assert_eq!(chunk.sample_byte_range(usize::MAX), None);
}

#[test]
fn sample_initialization_vectors_are_addressed_per_sample() {
    // §16: 保護された track では sample ごとの IV を frame interface に渡す。
    let mut chunk = chunk_with_payload(&[10, 20], &[1024, 1024], 30);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (0u8..16).collect(),
        subsample_map: None,
    });
    assert_eq!(
        chunk.sample_initialization_vector(0),
        Some([0, 1, 2, 3, 4, 5, 6, 7].as_slice())
    );
    assert_eq!(
        chunk.sample_initialization_vector(1),
        Some([8, 9, 10, 11, 12, 13, 14, 15].as_slice())
    );
    assert_eq!(chunk.sample_initialization_vector(2), None);
    assert_eq!(chunk.sample_initialization_vector(usize::MAX), None);

    // CENC 情報を持たない chunk は None
    let plain = chunk_with_payload(&[10, 20], &[1024, 1024], 30);
    assert_eq!(plain.sample_initialization_vector(0), None);

    // per-sample IV を持たない (per_sample_iv_size = 0) 場合も None
    let mut constant_iv = plain;
    constant_iv.cenc = Some(LocmafCenc {
        per_sample_iv_size: 0,
        initialization_vectors: Vec::new(),
        subsample_map: None,
    });
    assert_eq!(constant_iv.sample_initialization_vector(0), None);
}

#[test]
fn subsample_ranges_are_flattened_in_chunk_order() {
    // §16: sub-sample の clear / protected のリストは chunk 順に flatten されており、
    // sample ごとの範囲は sencSubsampleCount の累積で決まる。
    let mut chunk = chunk_with_payload(&[100, 140], &[1024, 1024], 240);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (0u8..16).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 2],
            bytes_of_clear_data: vec![10, 20, 30],
            bytes_of_protected_data: vec![90, 40, 50],
        }),
    });
    assert_eq!(chunk.sample_subsample_range(0), Some(0..1));
    assert_eq!(chunk.sample_subsample_range(1), Some(1..3));
    assert_eq!(chunk.sample_subsample_range(2), None);

    // sub-sample map を持たない chunk は None
    let mut no_map = chunk.clone();
    no_map.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (0u8..16).collect(),
        subsample_map: None,
    });
    assert_eq!(no_map.sample_subsample_range(0), None);

    // CENC 情報を持たない chunk も None
    let plain = chunk_with_payload(&[100, 140], &[1024, 1024], 240);
    assert_eq!(plain.sample_subsample_range(0), None);
}

/// 全 sample の byte range を線形の走査で返し、個別 accessor と一致すること
#[test]
fn sample_byte_ranges_match_the_accessors_and_scale_linearly() {
    let chunk = chunk_with_payload(&[100, 120, 5], &[1024, 1024, 1024], 225);
    let ranges: Vec<_> = chunk.sample_byte_ranges().collect();
    assert_eq!(
        ranges,
        vec![0..100, 100..220, 220..225],
        "sample size の累積を先頭から順に返すこと"
    );
    for (index, range) in ranges.iter().enumerate() {
        assert_eq!(
            chunk.sample_byte_range(index),
            Some(range.clone()),
            "sample {index} の結果が個別 accessor と一致すること"
        );
    }

    // sample_sizes が sample_count に足りない chunk では、範囲を表せる sample までで終了する
    let mut short = chunk.clone();
    short.sample_count = 5;
    let ranges: Vec<_> = short.sample_byte_ranges().collect();
    assert_eq!(
        ranges,
        vec![0..100, 100..220, 220..225],
        "範囲を表せない sample に達したら終了すること"
    );

    // 65,536 sample でも 1 回の線形走査で全 sample を返す (以前は O(N²) だった)
    let sample_count = 65_536usize;
    let sizes = vec![1u32; sample_count];
    let chunk = chunk_with_payload(&sizes, &sizes, sample_count);
    let mut expected_start = 0usize;
    let mut seen = 0usize;
    for range in chunk.sample_byte_ranges() {
        assert_eq!(
            range,
            expected_start..expected_start + 1,
            "{seen} 番目の範囲が size 1 の累積と一致すること"
        );
        expected_start += 1;
        seen += 1;
    }
    assert_eq!(seen, sample_count, "sample_count 個の範囲を返すこと");
    assert_eq!(
        expected_start, sample_count,
        "最後の範囲の終わりが全長であること"
    );
}

/// 全 sample の sub-sample range を線形の走査で返し、個別 accessor と一致すること
#[test]
fn sample_subsample_ranges_match_the_accessors_and_cover_flattened_entries() {
    let mut chunk = chunk_with_payload(&[100, 140, 10, 10], &[1024, 1024, 1024, 1024], 260);
    chunk.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (0u8..32).collect(),
        subsample_map: Some(LocmafSubsampleMap {
            counts: vec![1, 2, 0, 3],
            bytes_of_clear_data: vec![10, 20, 30, 40, 50, 60],
            bytes_of_protected_data: vec![90, 40, 50, 60, 70, 80],
        }),
    });
    let ranges: Vec<_> = chunk.sample_subsample_ranges().collect();
    assert_eq!(
        ranges,
        vec![0..1, 1..3, 3..3, 3..6],
        "sub-sample 数の累積を先頭から順に返すこと"
    );
    for (index, range) in ranges.iter().enumerate() {
        assert_eq!(
            chunk.sample_subsample_range(index),
            Some(range.clone()),
            "sample {index} の結果が個別 accessor と一致すること"
        );
    }
    assert_eq!(
        chunk.sample_subsample_range(4),
        None,
        "sample 数以上の index は範囲を持たないこと"
    );

    // sub-sample map を持たない chunk は空になる
    let mut no_map = chunk.clone();
    no_map.cenc = Some(LocmafCenc {
        per_sample_iv_size: 8,
        initialization_vectors: (0u8..32).collect(),
        subsample_map: None,
    });
    assert_eq!(
        no_map.sample_subsample_ranges().count(),
        0,
        "sub-sample map が無ければ空であること"
    );

    // CENC 情報を持たない chunk も空になる
    let plain = chunk_with_payload(&[100, 140, 10, 10], &[1024, 1024, 1024, 1024], 260);
    assert_eq!(
        plain.sample_subsample_ranges().count(),
        0,
        "CENC 情報が無ければ空であること"
    );
}
