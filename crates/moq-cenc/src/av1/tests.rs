//! av1 の単体テスト

use super::*;

/// テスト用にビット列を組み立てる writer
///
/// AV1 のビットストリームはテスト内で組み立てる。モックではなくテストフィクスチャで
/// あり、実装のビット位置の扱いをそのまま検証するために使う。
#[derive(Default)]
struct BitWriter {
    /// 1 要素が 1 ビットの列
    bits: Vec<u8>,
}

impl BitWriter {
    /// `value` の下位 `bits` ビットを追加する
    fn push_bits(&mut self, value: u32, bits: u32) {
        for shift in (0..bits).rev() {
            self.bits.push(((value >> shift) & 1) as u8);
        }
    }

    /// 1 ビットを追加する
    fn push_bit(&mut self, value: bool) {
        self.push_bits(u32::from(value), 1);
    }

    /// 8 の倍数まで 0 で埋めてバイト列にする
    fn into_bytes(mut self) -> Vec<u8> {
        while !self.bits.len().is_multiple_of(8) {
            self.bits.push(0);
        }
        self.bits
            .chunks(8)
            .map(|chunk| chunk.iter().fold(0u8, |acc, bit| (acc << 1) | bit))
            .collect()
    }
}

/// テスト用に OBU を組み立てる
///
/// `obu_size` は 1 バイトの LEB128 に収まる 127 バイト以下に限る。
fn build_obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let size =
        u8::try_from(payload.len()).expect("テスト用の OBU サイズは 127 バイト以下であること");
    let mut obu = vec![(obu_type << 3) | 0x02, size];
    obu.extend_from_slice(payload);
    obu
}

/// テスト用に `reduced_still_picture_header` の Sequence Header を組み立てる
///
/// profile 0、8 ビット、4:2:0、最大 64x64 のフレームを想定する。
fn build_reduced_sequence_header() -> Vec<u8> {
    let mut writer = BitWriter::default();
    writer.push_bits(0, 3); // seq_profile (profile 0)
    writer.push_bit(true); // still_picture
    writer.push_bit(true); // reduced_still_picture_header (1 にする)
    writer.push_bits(0, 5); // seq_level_idx_0
    writer.push_bits(5, 4); // frame_width_bits_minus_1 (6 ビット幅)
    writer.push_bits(5, 4); // frame_height_bits_minus_1 (6 ビット幅)
    writer.push_bits(63, 6); // max_frame_width_minus_1 (64 ピクセル)
    writer.push_bits(63, 6); // max_frame_height_minus_1 (64 ピクセル)
    writer.push_bit(false); // use_128x128_superblock
    writer.push_bit(false); // enable_filter_intra
    writer.push_bit(false); // enable_intra_edge_filter
    writer.push_bit(false); // enable_superres
    writer.push_bit(false); // enable_cdef
    writer.push_bit(false); // enable_restoration
    writer.push_bit(false); // high_bitdepth (8 ビット)
    writer.push_bit(false); // mono_chrome
    writer.push_bit(false); // color_description_present_flag
    writer.push_bit(false); // color_range
    writer.push_bits(0, 2); // chroma_sample_position (CSP_UNKNOWN)
    writer.push_bit(false); // separate_uv_delta_q
    writer.push_bit(false); // film_grain_params_present
    build_obu(OBU_TYPE_SEQUENCE_HEADER, &writer.into_bytes())
}

/// テスト用にキーフレームの frame header を組み立てる
///
/// [`build_reduced_sequence_header`] の Sequence Header と組み合わせる。量子化を
/// すべて 0 にして CodedLossless にし、ループフィルタ以降のビットを読ませない。
/// `tile_info()` は 1 タイルである。
fn build_key_frame_header() -> Vec<u8> {
    let mut writer = BitWriter::default();
    writer.push_bit(false); // disable_cdf_update
    writer.push_bit(false); // allow_screen_content_tools
    writer.push_bit(false); // render_and_frame_size_different
    writer.push_bit(true); // uniform_tile_spacing_flag (1 タイルにする)
    writer.push_bits(0, 8); // base_q_idx (0 で CodedLossless にする)
    writer.push_bit(false); // DeltaQYDc の delta_coded
    writer.push_bit(false); // DeltaQUDc の delta_coded
    writer.push_bit(false); // DeltaQUAc の delta_coded
    writer.push_bit(false); // using_qmatrix
    writer.push_bit(false); // segmentation_enabled
    writer.push_bit(false); // reduced_tx_set
    build_obu(OBU_TYPE_FRAME_HEADER, &writer.into_bytes())
}

/// LEB128 を読めること
#[test]
fn decodes_leb128() {
    assert_eq!(decode_leb128(&[0x00]).expect("0 を読めること"), (0, 1));
    assert_eq!(decode_leb128(&[0x7f]).expect("127 を読めること"), (127, 1));
    assert_eq!(
        decode_leb128(&[0x80, 0x01]).expect("128 を読めること"),
        (128, 2)
    );
}

/// タイルが 16 の倍数でないとき、開始側をずらして終端を固定すること
#[test]
fn aligns_the_start_of_a_single_tile() {
    let tiles = [TileRange {
        start: 10,
        size: 20,
    }];
    let subsamples = build_subsamples(40, &tiles).expect("subsample を組み立てられること");
    assert_eq!(
        subsamples,
        vec![
            Subsample {
                bytes_of_clear_data: 14,
                bytes_of_protected_data: 16,
            },
            Subsample {
                bytes_of_clear_data: 10,
                bytes_of_protected_data: 0,
            },
        ],
        "タイル手前の 10 バイトとタイル先頭の端数 4 バイトが clear、残り 16 バイトが protected であること"
    );
}

/// 16 バイト未満のタイルをすべて clear にすること
#[test]
fn keeps_a_small_tile_clear() {
    let tiles = [TileRange { start: 5, size: 8 }];
    let subsamples = build_subsamples(20, &tiles).expect("subsample を組み立てられること");
    assert_eq!(
        subsamples,
        vec![Subsample {
            bytes_of_clear_data: 20,
            bytes_of_protected_data: 0,
        }],
        "16 バイト未満のタイルは保護しないこと"
    );
}

/// 複数タイルの先行する clear が 1 つの subsample にまとまること
#[test]
fn merges_consecutive_clear_ranges() {
    let tiles = [
        TileRange { start: 4, size: 32 },
        TileRange {
            start: 36,
            size: 32,
        },
        TileRange {
            start: 68,
            size: 20,
        },
    ];
    let subsamples = build_subsamples(120, &tiles).expect("subsample を組み立てられること");
    assert_eq!(
        subsamples,
        vec![
            Subsample {
                bytes_of_clear_data: 4,
                bytes_of_protected_data: 32,
            },
            Subsample {
                bytes_of_clear_data: 0,
                bytes_of_protected_data: 32,
            },
            Subsample {
                bytes_of_clear_data: 4,
                bytes_of_protected_data: 16,
            },
            Subsample {
                bytes_of_clear_data: 32,
                bytes_of_protected_data: 0,
            },
        ],
        "連続する clear をまとめ、タイルごとに protected を置くこと"
    );
}

/// `tile_log2` が仕様どおりの値を返すこと
#[test]
fn computes_tile_log2() {
    assert_eq!(tile_log2(1, 1), 0);
    assert_eq!(tile_log2(1, 2), 1);
    assert_eq!(tile_log2(1, 3), 2);
    assert_eq!(tile_log2(4096, 4096), 0);
    // 境界の値を仕様の定義から直接確かめる。`tile_log2(blkSize, target)` は
    // `blkSize * 2^k >= target` を満たす最小の k である
    assert_eq!(tile_log2(64, 30), 0, "64 * 2^0 >= 30 なので 0");
    assert_eq!(tile_log2(1, 30), 5, "2^5 = 32 >= 30 なので 5");
    assert_eq!(tile_log2(1, 64), 6, "2^6 = 64 >= 64 なので 6");
}

/// `ns(n)` を読めること
#[test]
fn reads_ns_values() {
    // n = 1 は 0 を返しビットを消費しない
    let mut reader = BitReader::new(&[0x00]);
    assert_eq!(read_ns(&mut reader, 1).expect("n=1 を読めること"), 0);
    assert_eq!(reader.position(), 0, "ビットを消費しないこと");

    // n = 3 は w = 2、m = 1。v = 0 なら 0
    let mut reader = BitReader::new(&[0b0000_0000]);
    assert_eq!(read_ns(&mut reader, 3).expect("n=3 の v=0 を読めること"), 0);

    // v = 1 は m 以上なので追加ビットを 1 つ読む。(1 << 1) - 1 + extra になる
    let mut reader = BitReader::new(&[0b1000_0000]);
    assert_eq!(
        read_ns(&mut reader, 3).expect("n=3 の v=1 を読めること"),
        1,
        "追加ビットが 0 のとき (1 << 1) - 1 + 0 = 1 になること"
    );

    // 追加ビットが 1 なら (1 << 1) - 1 + 1 = 2 になる
    let mut reader = BitReader::new(&[0b1100_0000]);
    assert_eq!(
        read_ns(&mut reader, 3).expect("n=3 の追加ビット 1 を読めること"),
        2,
        "追加ビットが 1 のとき (1 << 1) - 1 + 1 = 2 になること"
    );
}

/// AV1 spec §5.9.12 の `qm_v` は `!separate_uv_delta_q` のときだけ読むこと
///
/// 仕様の `quantization_params()` は `if ( !separate_uv_delta_q ) qm_v f(4)` である。
/// `separate_uv_delta_q` が真なら V は U と同じ量子化行列を使うため `qm_v` は現れない。
/// 条件を逆にすると 4 ビットずれ、後続の解析がすべて狂う。
#[test]
fn reads_qm_v_only_when_uv_delta_q_is_shared() {
    // 仕様の `quantization_params()` の順序と実装のビット数:
    //   base_q_idx                f(8)
    //   DeltaQYDc = read_delta_q()  -> delta_coded f(1)
    //   separate_uv_delta_q が偽なので diff_uv_delta は読まない
    //   DeltaQUDc / DeltaQUAc       -> それぞれ delta_coded f(1)
    //   diff_uv_delta が偽なので DeltaQVDc / DeltaQVAc は読まない
    //   using_qmatrix             f(1)
    //   qm_y f(4) / qm_u f(4) / qm_v f(4)   (!separate_uv_delta_q なので qm_v あり)
    // 合計 8 + 1 + 1 + 1 + 1 + 4 + 4 + 4 = 24 ビット = 3 バイト
    //
    // ビット列 (MSB から): 8 ビットの base_q_idx、delta_coded 3 個 (0)、
    // using_qmatrix = 1、qm_y / qm_u / qm_v の 0
    //   0000_0000 | 0 0 0 | 1 | 0000 0000 0000
    // = 0x00, 0b0001_0000, 0x00
    let bytes = [0x00, 0b0001_0000, 0x00];
    let mut seq = SequenceHeader {
        num_planes: 3,
        separate_uv_delta_q: false,
        ..Default::default()
    };
    let mut reader = BitReader::new(&bytes);
    parse_quantization_params(&mut reader, &seq).expect("quantization_params を読めること");
    assert_eq!(
        reader.position(),
        24,
        "separate_uv_delta_q が偽なら qm_v を含む 24 ビットを読むこと"
    );

    // `separate_uv_delta_q` が真なら diff_uv_delta f(1) が増え、qm_v f(4) が消える。
    // diff_uv_delta はテストのビット列で 0 なので DeltaQVDc / DeltaQVAc は増えない。
    // 8 + 1 + 1(diff_uv_delta) + 1 + 1 + 1(using_qmatrix) + 4 + 4 = 20 ビット
    seq.separate_uv_delta_q = true;
    let mut reader = BitReader::new(&bytes);
    parse_quantization_params(&mut reader, &seq).expect("quantization_params を読めること");
    assert_eq!(
        reader.position(),
        20,
        "separate_uv_delta_q が真なら qm_v を読まず 20 ビットになること"
    );
}

/// AV1 spec §4.10.7 の `ns(n)` の式どおりの値を返すこと
///
/// `w = FloorLog2(n) + 1`、`m = (1 << w) - n`、`v = f(w - 1)` としたとき、
/// `v < m` なら `v`、そうでなければ `(v << 1) - m + extra_bit` を返す。
/// ここでは仕様の式に数値を当てはめて、両方の分岐を通す。
#[test]
fn reads_ns_values_from_the_spec_formula() {
    // n = 5: w = 3、m = 8 - 5 = 3。v = f(2) = 0b01 = 1 で 1 < 3 なので 1
    let bytes = [0b0100_0000];
    let mut reader = BitReader::new(&bytes);
    assert_eq!(read_ns(&mut reader, 5).expect("ns(5) を読めること"), 1);

    // n = 8: w = 4、m = 16 - 8 = 8。v = f(3) = 0b111 = 7 で 7 < 8 なので 7
    let bytes = [0b1110_0000];
    let mut reader = BitReader::new(&bytes);
    assert_eq!(read_ns(&mut reader, 8).expect("ns(8) を読めること"), 7);
}

/// `ns(n)` の結果が常に `n` 未満であること
///
/// 仕様の定義から `w = FloorLog2(n) + 1` かつ `0 <= v < 2^(w-1)` なので、
/// どちらの分岐でも結果は `n` 未満に収まる。
#[test]
fn ns_results_are_below_the_symbol_count() {
    for n in 2u32..=64 {
        // 0 ビットだけを並べた入力で、どの `n` でも `n` 未満の値になること
        let bytes = [0u8; 8];
        let mut reader = BitReader::new(&bytes);
        let value = read_ns(&mut reader, n).expect("ns を読めること");
        assert!(
            value < n,
            "ns(n) の結果が n 未満であること: n={n}, value={value}"
        );
    }
}

/// AV1 spec §4.10.6 の `su(n)` は符号ビットを別に持たない。7 ビットのすべてのパターン
/// で期待値と消費ビット数を確かめる。
#[test]
fn reads_su_values_with_two_complement() {
    for raw in 0u8..=127 {
        // 7 ビットの値の後ろに 1 を置く。実装が 8 ビット目を読むとこの 1 が消費され、
        // 次のビットが 0 になる
        let bytes = [(raw << 1) | 0x01, 0x00];
        let mut reader = BitReader::new(&bytes);
        let expected = if raw < 64 {
            i32::from(raw)
        } else {
            i32::from(raw) - 128
        };
        assert_eq!(
            read_su(&mut reader, 7).expect("7 ビットの su を読めること"),
            expected,
            "0x{raw:02x} が {expected} になること"
        );
        assert_eq!(
            reader.position(),
            7,
            "0x{raw:02x} で 7 ビットだけ消費すること"
        );
        assert_eq!(
            reader.read_bit().expect("後続のビットを読めること"),
            1,
            "0x{raw:02x} で 8 ビット目を消費していないこと"
        );
    }
}

/// `delta_coded == 1` の `delta_q()` が 1 + 7 ビットを消費すること
///
/// AV1 spec §5.9.13 の `delta_q()` は `delta_coded` の 1 ビットと `su(7)` の 7 ビットを
/// 読む。`su(7)` が符号ビットを別に読む実装だと 9 ビット消費してしまう。
#[test]
fn consumes_eight_bits_for_a_coded_delta_q() {
    // 0b1111_1101 は delta_coded=1 と su(7) の -3 である
    let bytes = [0b1111_1101, 0b1111_1111];
    let mut reader = BitReader::new(&bytes);
    assert_eq!(
        read_delta_q(&mut reader).expect("負の delta_q を読めること"),
        -3,
        "2 の補数として -3 を読むこと"
    );
    assert_eq!(
        reader.position(),
        8,
        "delta_coded と su(7) で 8 ビットを消費すること"
    );
    assert_eq!(
        reader.read_bit().expect("後続のビットを読めること"),
        1,
        "9 ビット目を消費していないこと"
    );

    // 0b1000_0011 は delta_coded=1 と su(7) の 3 である
    let bytes = [0b1000_0011, 0b1111_1111];
    let mut reader = BitReader::new(&bytes);
    assert_eq!(
        read_delta_q(&mut reader).expect("正の delta_q を読めること"),
        3,
        "そのまま 3 を読むこと"
    );
    assert_eq!(reader.position(), 8, "正の値でも 8 ビットを消費すること");
}

/// 2 の補数の計算で扱えない `su(n)` のビット幅を拒否すること
///
/// 32 ビット以上はシフトが壊れるため、ビットを読む前にエラーにする。
#[test]
fn rejects_an_su_width_the_shift_cannot_handle() {
    for bits in [0u32, 32, 33] {
        let mut reader = BitReader::new(&[0xff; 8]);
        let error = read_su(&mut reader, bits).expect_err("扱えないビット幅を拒否すること");
        assert!(
            format!("{error}").contains("su(n)"),
            "su(n) のビット幅のエラーであること: {error}"
        );
        assert_eq!(
            reader.position(),
            0,
            "ビット幅 {bits} ではビットを読まないこと"
        );
    }
}

/// `uvlc()` の `leadingZeros == 32` が値ビットを読まないこと
///
/// AV1 spec §4.10.3 は `leadingZeros == 32` のとき `(1 << 32) - 1` を返し、値ビットを
/// 読まない。32 ビットを読み飛ばすとビット位置が 32 ビットずれる。
#[test]
fn skips_a_maximal_uvlc_without_value_bits() {
    // 0 が 32 個、その後に終端の 1、その後ろに次のビットとして 1 を置く
    let mut bytes = [0u8; 5];
    bytes[4] = 0b1100_0000;
    let mut reader = BitReader::new(&bytes);
    skip_uvlc(&mut reader).expect("最大値の uvlc を読み飛ばせること");
    assert_eq!(reader.position(), 33, "終端の 1 までで 33 ビットであること");
    assert_eq!(
        reader.read_bit().expect("後続のビットを読めること"),
        1,
        "値ビットを読んでいないこと"
    );

    // leadingZeros が 32 未満なら値ビットを leadingZeros 個読む。
    // 0b0011_0000 は 0 が 2 個、終端の 1、値ビット 1 と 0 である
    let mut reader = BitReader::new(&[0b0011_0000]);
    skip_uvlc(&mut reader).expect("小さい uvlc を読み飛ばせること");
    assert_eq!(reader.position(), 5, "値ビット 2 個まで読むこと");
}

/// `set_frame_refs` が AV1 spec §7.8 の `RefFrame` の添字どおりに参照を並べること
///
/// `ref_frame_idx` の添字は `refFrame - LAST_FRAME` であり、`GOLDEN_FRAME` は 3、
/// `BWDREF_FRAME` は 4、`ALTREF2_FRAME` は 5、`ALTREF_FRAME` は 6 になる。
#[test]
fn places_frame_refs_at_the_spec_indices() {
    let seq = SequenceHeader {
        enable_order_hint: true,
        order_hint_bits: 3,
        ..Default::default()
    };
    // `OrderHint` を 4 とし、スロットごとに異なる `RefOrderHint` を割り当てる。
    // スロット 0 と 4 は last / gold として使うため、後方参照の候補から外れる
    let order_hints = [0u32, 4, 5, 6, 3, 2, 7, 1];
    let mut reference_frames = [ReferenceFrame::default(); NUM_REF_FRAMES];
    for (frame, hint) in reference_frames.iter_mut().zip(order_hints) {
        frame.order_hint = hint;
    }

    let refs = set_frame_refs(&seq, &reference_frames, 4, 0, 4);

    assert_eq!(
        refs[LAST_FRAME_INDEX], 0,
        "LAST_FRAME は last_frame_idx であること"
    );
    assert_eq!(
        refs[GOLDEN_FRAME_INDEX], 4,
        "GOLDEN_FRAME は gold_frame_idx であること"
    );
    assert_eq!(
        refs[ALTREF_FRAME_INDEX], 6,
        "ALTREF_FRAME は find_latest_backward() が選んだスロットであること"
    );
    assert_eq!(
        refs[BWDREF_FRAME_INDEX], 1,
        "BWDREF_FRAME は find_earliest_backward() が選んだスロットであること"
    );
    assert_eq!(
        refs[ALTREF2_FRAME_INDEX], 2,
        "ALTREF2_FRAME は 2 回目の find_earliest_backward() が選んだスロットであること"
    );
    assert_eq!(
        refs[LAST2_FRAME_INDEX], 5,
        "LAST2_FRAME は前方参照のうち最も遅いスロットであること"
    );
    assert_eq!(
        refs[LAST3_FRAME_INDEX], 7,
        "LAST3_FRAME は残った前方参照のスロットであること"
    );
    assert_eq!(
        refs,
        [0, 5, 7, 4, 1, 2, 6],
        "仕様の並び (LAST, LAST2, LAST3, GOLDEN, BWDREF, ALTREF2, ALTREF) になること"
    );
}

/// `OrderHintBits` が 0 でも `set_frame_refs` がパニックしないこと
///
/// `frame_refs_short_signaling` は `enable_order_hint` が真のときだけ現れるため実際には
/// 到達しない経路だが、シフト量が負にならないようガードしていることを確かめる。
#[test]
fn keeps_frame_refs_without_order_hint_bits() {
    let seq = SequenceHeader::default();
    let reference_frames = [ReferenceFrame::default(); NUM_REF_FRAMES];
    let refs = set_frame_refs(&seq, &reference_frames, 0, 0, 4);
    assert_eq!(
        refs[LAST_FRAME_INDEX], 0,
        "LAST_FRAME は last_frame_idx のままであること"
    );
    assert_eq!(
        refs[GOLDEN_FRAME_INDEX], 4,
        "GOLDEN_FRAME は gold_frame_idx のままであること"
    );
}

/// 幅 0 のフレームで `tile_info()` が 0 除算せずエラーになること
#[test]
fn rejects_zero_frame_size_in_tile_info() {
    let mut reader = BitReader::new(&[0x00; 8]);
    let error = parse_tile_info(&mut reader, &SequenceHeader::default(), 0, 48)
        .expect_err("幅 0 の tile_info を拒否すること");
    assert!(
        format!("{error}").contains("unknown frame size"),
        "未知のフレームサイズであることを示すエラーであること: {error}"
    );
    assert_eq!(reader.position(), 0, "ビットを読まずにエラーにすること");
}

/// `segmentation_update_map == 1` のとき `segmentation_temporal_update` の 1 ビットを
/// 余分に読むこと
#[test]
fn consumes_temporal_update_bit_when_segmentation_updates_the_map() {
    // `primary_ref_frame != PRIMARY_REF_NONE` では、segmentation_enabled の後に
    // update_map、update_map が真なら temporal_update、その後に update_data が続く。
    // ビット列: enabled=1, update_map=1, temporal_update=1, update_data=0
    let mut reader = BitReader::new(&[0b1110_0000]);
    let params =
        parse_segmentation_params(&mut reader, 0).expect("segmentation_params を読めること");
    assert!(params.enabled, "segmentation_enabled が真であること");
    assert_eq!(
        reader.position(),
        4,
        "temporal_update を含む 4 ビットを消費すること"
    );

    // update_map が 0 なら temporal_update は現れないため 3 ビットで終わる
    let mut reader = BitReader::new(&[0b1000_0000]);
    parse_segmentation_params(&mut reader, 0).expect("segmentation_params を読めること");
    assert_eq!(
        reader.position(),
        3,
        "temporal_update が無い場合は 3 ビットだけ消費すること"
    );

    // `primary_ref_frame == PRIMARY_REF_NONE` では update_map も temporal_update も
    // 現れず、update_data は 1 として扱うため、enabled の 1 ビットの後に
    // 8 x 8 個の feature_enabled がそのまま続く
    let mut reader = BitReader::new(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0]);
    parse_segmentation_params(&mut reader, PRIMARY_REF_NONE)
        .expect("segmentation_params を読めること");
    assert_eq!(
        reader.position(),
        1 + MAX_SEGMENTS * SEG_LVL_MAX,
        "primary_ref_frame が PRIMARY_REF_NONE のときは update_data を読まないこと"
    );
}

/// profile 2 / 12 ビット / 4:2:0 で `chroma_sample_position` を 1 回だけ読むこと
#[test]
fn reads_chroma_sample_position_once() {
    // ビット列: high_bitdepth=1, twelve_bit=1, mono_chrome=0,
    // color_description_present_flag=0, color_range=0, subsampling_x=1,
    // subsampling_y=1, chroma_sample_position=0b10, separate_uv_delta_q=0
    let mut reader = BitReader::new(&[0b1100_0111, 0b0000_0000]);
    let mut header = SequenceHeader::default();
    parse_color_config(&mut reader, 2, &mut header).expect("color_config を読めること");
    assert_eq!(
        reader.position(),
        10,
        "chroma_sample_position を二重に読まず 10 ビットで終わること"
    );
    assert_eq!(header.num_planes, 3, "NumPlanes が 3 になること");
    assert_eq!(header.subsampling_x, 1, "subsampling_x が 1 になること");
    assert_eq!(header.subsampling_y, 1, "subsampling_y が 1 になること");
    assert!(!header.mono_chrome, "mono_chrome が偽であること");
    assert!(
        !header.separate_uv_delta_q,
        "separate_uv_delta_q が偽であること"
    );
}

/// タイルグループを読むと次に期待するタイル番号を返すこと
///
/// 戻り値が `NumTiles` と等しければ、そのフレームのタイルがすべて揃っている。
#[test]
fn reports_completion_of_a_tile_group() {
    // 1 タイルのフレームはタイルグループヘッダを持たず、必ず完了する
    let single = TileInfo {
        tile_cols: 1,
        tile_rows: 1,
        tile_cols_log2: 0,
        tile_rows_log2: 0,
        tile_size_bytes: 0,
    };
    let payload = [0u8; 4];
    let mut reader = BitReader::new(&payload);
    let mut tiles = Vec::new();
    let next = collect_tiles(&mut reader, payload.len(), single, 0, 0, &mut tiles)
        .expect("1 タイルのタイルグループを読めること");
    assert_eq!(next, single.num_tiles(), "1 タイルのフレームは完了すること");
    assert_eq!(
        tiles,
        vec![TileRange { start: 0, size: 4 }],
        "サンプル全体を 1 タイルとして扱うこと"
    );

    // 2 タイルのうち先頭だけを含むタイルグループは未完になる。
    // ビット列: tile_start_and_end_present_flag=1, tg_start=0, tg_end=0
    let split = TileInfo {
        tile_cols: 2,
        tile_rows: 1,
        tile_cols_log2: 1,
        tile_rows_log2: 0,
        tile_size_bytes: 1,
    };
    let payload = [0b1000_0000, 0x00, 0x00];
    let mut reader = BitReader::new(&payload);
    let mut tiles = Vec::new();
    let next = collect_tiles(&mut reader, payload.len(), split, 0, 0, &mut tiles)
        .expect("先頭のタイルグループを読めること");
    assert!(
        next < split.num_tiles(),
        "残りのタイルが無いので未完であること"
    );
    assert_eq!(
        tiles,
        vec![TileRange { start: 1, size: 2 }],
        "最後のタイルが残りのバイトをすべて使うこと"
    );
}

/// 最初のタイルグループがタイル 0 から始まらない場合にエラーになること
///
/// `tg_start != 0` を許すと、先頭のタイルが subsample map に現れず clear のまま
/// 配信される。
#[test]
fn rejects_a_tile_group_that_does_not_start_at_the_first_tile() {
    // 2 タイルのフレーム。ビット列: tile_start_and_end_present_flag=1, tg_start=1,
    // tg_end=1
    let split = TileInfo {
        tile_cols: 2,
        tile_rows: 1,
        tile_cols_log2: 1,
        tile_rows_log2: 0,
        tile_size_bytes: 1,
    };
    let payload = [0b1110_0000, 0x00];
    let mut reader = BitReader::new(&payload);
    let mut tiles = Vec::new();
    let error = collect_tiles(&mut reader, payload.len(), split, 0, 0, &mut tiles)
        .expect_err("タイル 0 から始まらないタイルグループを拒否すること");
    assert!(
        format!("{error}").contains("starts at tile 1"),
        "先頭タイルの不一致を示すエラーであること: {error}"
    );
    assert!(tiles.is_empty(), "タイルを集めずにエラーにすること");
}

/// 前のタイルグループから続いていない場合にエラーになること
///
/// タイル 2 が飛ばされたまま次のグループが始まると、タイル 2 が clear のまま配信される。
#[test]
fn rejects_a_gap_between_tile_groups() {
    // 4 タイルのフレーム。ビット列: tile_start_and_end_present_flag=1,
    // tg_start=0 (2 ビット), tg_end=1 (2 ビット)
    let frame = TileInfo {
        tile_cols: 4,
        tile_rows: 1,
        tile_cols_log2: 2,
        tile_rows_log2: 0,
        tile_size_bytes: 1,
    };
    let payload = [0b1000_1000, 0x01, 0xaa, 0xbb];
    let mut reader = BitReader::new(&payload);
    let mut tiles = Vec::new();
    let next = collect_tiles(&mut reader, payload.len(), frame, 0, 0, &mut tiles)
        .expect("タイル 0 と 1 のグループを読めること");
    assert_eq!(next, 2, "次に期待するタイル番号が 2 になること");

    // 2 つ目のグループがタイル 2 ではなくタイル 3 から始まる。
    // ビット列: tile_start_and_end_present_flag=1, tg_start=3, tg_end=3
    let payload = [0b1111_1000, 0xaa];
    let mut reader = BitReader::new(&payload);
    let error = collect_tiles(&mut reader, payload.len(), frame, 0, next, &mut tiles)
        .expect_err("タイル 2 を飛ばしたタイルグループを拒否すること");
    assert!(
        format!("{error}").contains("starts at tile 3, expected 2"),
        "飛ばしたタイルを示すエラーであること: {error}"
    );
}

/// 壊れたビットストリームでは `subsamples()` が panic せずエラーを返すこと
#[test]
fn rejects_broken_bitstreams() {
    let mut context = Av1SubsampleContext::new();

    // OBU ヘッダだけで obu_size の LEB128 が無い
    assert!(
        context.subsamples(&[0x0a]).is_err(),
        "obu_size が無い OBU を拒否すること"
    );

    // LEB128 の継続ビットが 8 バイト続き、サイズを読めない
    assert!(
        context
            .subsamples(&[0x0a, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80])
            .is_err(),
        "長すぎる LEB128 を拒否すること"
    );

    // obu_size がサンプルの範囲を超える
    assert!(
        context.subsamples(&[0x0a, 0x10]).is_err(),
        "サンプルを超える obu_size を拒否すること"
    );

    // Sequence Header のペイロードが途中で切れている
    assert!(
        context.subsamples(&[0x0a, 0x01, 0x00]).is_err(),
        "切り詰められた Sequence Header を拒否すること"
    );
}

/// frame header だけでタイルが無いサンプルを拒否すること
///
/// タイルを 1 つも収集できていないのに全 clear の subsample map を返すと、
/// 暗号化されないまま配信される fail-open になる。
#[test]
fn rejects_a_frame_header_without_tiles() {
    let mut sample = build_reduced_sequence_header();
    sample.extend_from_slice(&build_key_frame_header());
    let mut context = Av1SubsampleContext::new();
    let error = context
        .subsamples(&sample)
        .expect_err("タイルの無い frame header を拒否すること");
    assert!(
        format!("{error}").contains("tile group"),
        "タイルグループが無いことを示すエラーであること: {error}"
    );
}

/// `OBU_TILE_LIST` を含むサンプルを拒否すること
///
/// AV1 Codec ISO Media File Format Binding v1.3.0 §2.4 は、MP4 のサンプルで
/// `OBU_TILE_LIST` を使うことを SHALL NOT としている。
#[test]
fn rejects_an_obu_tile_list() {
    let mut sample = build_reduced_sequence_header();
    sample.extend_from_slice(&build_key_frame_header());
    sample.extend_from_slice(&build_obu(OBU_TYPE_TILE_LIST, &[0x00]));
    let mut context = Av1SubsampleContext::new();
    let error = context
        .subsamples(&sample)
        .expect_err("OBU_TILE_LIST を含むサンプルを拒否すること");
    assert!(
        format!("{error}").contains("OBU_TILE_LIST"),
        "タイルリストのエラーであること: {error}"
    );
}

/// OBU ヘッダの予約ビットと非 layer-specific OBU の拡張ヘッダを拒否すること
#[test]
fn rejects_reserved_bits_in_the_obu_header() {
    let mut context = Av1SubsampleContext::new();
    // AV1 spec §5.3.2: `obu_reserved_1bit` が 1 のヘッダ
    assert!(
        context.subsamples(&[0x0b, 0x00]).is_err(),
        "obu_reserved_1bit が立つ OBU ヘッダを拒否すること"
    );
    // AV1 spec §5.3.3: `extension_header_reserved_3bits` が 0 でない拡張ヘッダ
    assert!(
        context.subsamples(&[0x06, 0x01, 0x00]).is_err(),
        "拡張ヘッダの予約ビットが立つ OBU を拒否すること"
    );
    // AV1 spec §6.2.2: Sequence Header に `obu_extension_flag` を付けたヘッダ
    assert!(
        context.subsamples(&[0x0e, 0x00, 0x00]).is_err(),
        "Sequence Header の拡張ヘッダを拒否すること"
    );
    // AV1 spec §6.2.2: Temporal Delimiter に `obu_extension_flag` を付けたヘッダ
    assert!(
        context.subsamples(&[0x16, 0x00, 0x00]).is_err(),
        "Temporal Delimiter の拡張ヘッダを拒否すること"
    );
}

/// `OBU_FRAME_HEADER` と `OBU_TILE_GROUP` が分かれて届いても、最後のタイルグループで
/// 参照フレームが更新されること
///
/// `OBU_FRAME` だけで届くストリームは `collect_tiles` から `finish_frame` を呼ぶ経路を
/// 通らない。ここでは `reduced_still_picture_header` の 64x64 キーフレームをビット列で
/// 組み立て、`tile_group_obu` の完了時に `decode_frame_wrapup()` 相当の参照フレーム
/// 更新が行われることを確かめる。
#[test]
fn updates_reference_frames_when_a_tile_group_completes() {
    let sequence_header = build_reduced_sequence_header();
    let frame_header = build_key_frame_header();

    // 1 タイルのタイルグループ。サイズフィールドは現れず、残りがすべてタイルになる
    let tile_payload = vec![0xab_u8; 32];
    let tile_group = build_obu(OBU_TYPE_TILE_GROUP, &tile_payload);

    let mut sample = Vec::new();
    sample.extend_from_slice(&sequence_header);
    sample.extend_from_slice(&frame_header);
    sample.extend_from_slice(&tile_group);

    let mut context = Av1SubsampleContext::new();
    let subsamples = context
        .subsamples(&sample)
        .expect("frame header とタイルグループを解析できること");
    let total: usize = subsamples
        .iter()
        .map(|subsample| {
            usize::from(subsample.bytes_of_clear_data)
                + usize::try_from(subsample.bytes_of_protected_data)
                    .expect("protected のサイズが usize に収まること")
        })
        .sum();
    assert_eq!(total, sample.len(), "subsample がサンプル全体を覆うこと");

    assert!(
        !context.seen_frame_header,
        "タイルグループの完了で SeenFrameHeader が 0 になること"
    );
    // `refresh_frame_flags` はキーフレームのため全スロットである。全スロットが
    // このフレームの寸法と種別で更新されること
    for (index, frame) in context.reference_frames.iter().enumerate() {
        assert_eq!(
            frame.frame_type, FRAME_TYPE_KEY,
            "スロット {index} の frame_type がキーフレームになること"
        );
        assert_eq!(
            frame.upscaled_width, 64,
            "スロット {index} の UpscaledWidth が 64 になること"
        );
        assert_eq!(
            frame.frame_width, 64,
            "スロット {index} の FrameWidth が 64 になること"
        );
        assert_eq!(
            frame.frame_height, 64,
            "スロット {index} の FrameHeight が 64 になること"
        );
    }
}

/// エラーを返したサンプルが Context の状態を巻き戻すこと
///
/// frame header だけのサンプルは `SeenFrameHeader` を立てた後でエラーになる。状態を
/// 戻さないと、続く正常なサンプルが frame header の複製として扱われ、タイルが clear の
/// まま配信される。
#[test]
fn restores_the_context_after_an_error() {
    let tile_payload = vec![0xab_u8; 32];
    let mut good_sample = build_reduced_sequence_header();
    good_sample.extend_from_slice(&build_key_frame_header());
    good_sample.extend_from_slice(&build_obu(OBU_TYPE_TILE_GROUP, &tile_payload));

    let mut broken_sample = build_reduced_sequence_header();
    broken_sample.extend_from_slice(&build_key_frame_header());

    let mut context = Av1SubsampleContext::new();
    context
        .subsamples(&broken_sample)
        .expect_err("タイルグループの無いサンプルを拒否すること");

    // 新しい Context で同じサンプルを解析した結果を期待値にする
    let expected = Av1SubsampleContext::new()
        .subsamples(&good_sample)
        .expect("正常なサンプルを解析できること");
    let actual = context
        .subsamples(&good_sample)
        .expect("エラーの後でも正常なサンプルを解析できること");
    assert_eq!(
        actual, expected,
        "エラーの前後で同じ subsample map になること"
    );
    assert!(
        !context.seen_frame_header,
        "SeenFrameHeader が解析前へ戻っていること"
    );
    assert_eq!(
        context.reference_frames[0].frame_type, FRAME_TYPE_KEY,
        "参照フレームが正常なサンプルで更新されること"
    );
}
