//! AV1 の OBU とタイル境界から subsample map を組み立てる
//!
//! AV1 Codec ISO Media File Format Binding v1.3.0 §4.1 は、`cenc` の subsample 暗号化に
//! ついて次の 3 条件を課す。
//!
//! - `BytesOfProtectedData` は 16 バイトの倍数であること
//! - `BytesOfProtectedData` は `decode_tile` の最後のバイト (trailing bits を含む) で
//!   終わること
//! - `BytesOfProtectedData` は `decode_tile` の完全な 16 バイトブロックすべてを覆うこと
//!
//! タイルのサイズが 16 の倍数でない場合、3 条件を満たすには保護区間の開始を後ろへずらし、
//! 終端はタイルの最後のバイトに固定する。原文の NOTE もこの解釈を明示する
//! (`partial blocks are not used and it is possible that BytesOfProtectedData does not
//! start at the first byte of the decode_tile structure, but some number of bytes
//! following that`)。
//!
//! サンプル内の OBU を走査し、uncompressed frame header から各タイルのバイト範囲を求める。
//! `tile_info` より後の `quantization_params` から `film_grain_params` までも解析するのは、
//! `tile_info` より後も uncompressed header を読み切って frame header の長さを確定させる
//! ためである。`tile_info` の直後で止めると frame header の長さを誤り、タイルの開始位置が
//! ずれる。
//!
//! `shiguredo_mp4::bitstream::av1` の `parse_obus` と `decode_leb128` は再利用していない。
//! `parse_obus` は OBU ごとの借用スライスだけを返し、payload がサンプル先頭から何バイト目に
//! あるかを数値で返さない。スライスの長さを積み上げれば位置は復元できるが、その位置管理は
//! ここでも同じだけ必要になる。また、`parse_obus` はサンプル内の OBU をすべて `Vec` に
//! 読み切ってから返すため、Sequence Header を状態へ保存して次の frame header を解析すると
//! いう順序に依存するこの走査とは二段構えになる。加えて、§5.3.2 / §5.3.3 / §6.2.2 の予約
//! ビット検査と Binding §2.4 の `OBU_TILE_LIST` 拒否は、このモジュールのエラーで返す必要が
//! あるため、`shiguredo_mp4` のエラーを変換する層を挟むより、OBU ヘッダの走査をここに
//! 閉じ込めるほうが素直である。`decode_leb128` だけを借りる選択肢も検討したが、
//! `obu_has_size_field = 0` の扱いとサイズフィールドのバイト数は OBU ヘッダの解析と不可分で
//! あり、分ける利点がない。
//!
//! 参照した仕様は次のとおり。
//!
//! - AV1 Bitstream & Decoding Process Specification (<https://aomediacodec.github.io/av1-spec/>)
//! - AV1 Codec ISO Media File Format Binding v1.3.0
//!   (<https://aomediacodec.github.io/av1-isobmff/>)

use shiguredo_mp4::boxes::Subsample;

use crate::bit::BitReader;
use crate::error::{Error, Result};
use crate::subsample::{AES_BLOCK_SIZE, SubsampleBuilder};

/// AV1 spec §6.2.2 の `obu_type`
const OBU_TYPE_SEQUENCE_HEADER: u8 = 1;
const OBU_TYPE_TEMPORAL_DELIMITER: u8 = 2;
const OBU_TYPE_FRAME_HEADER: u8 = 3;
const OBU_TYPE_TILE_GROUP: u8 = 4;
const OBU_TYPE_FRAME: u8 = 6;
const OBU_TYPE_REDUNDANT_FRAME_HEADER: u8 = 7;
const OBU_TYPE_TILE_LIST: u8 = 8;

/// AV1 spec §5.9.2 の `KEY_FRAME`
const FRAME_TYPE_KEY: u32 = 0;

/// AV1 spec §5.9.2 の `INTRA_ONLY_FRAME`
const FRAME_TYPE_INTRA_ONLY: u32 = 2;

/// AV1 spec §5.9.2 の `SWITCH_FRAME`
const FRAME_TYPE_SWITCH: u32 = 3;

/// AV1 spec §5.9.2 の `NUM_REF_FRAMES`
const NUM_REF_FRAMES: usize = 8;

/// AV1 spec §5.9.2 の `REFS_PER_FRAME`
const REFS_PER_FRAME: usize = 7;

/// AV1 spec §5.9.2 の `PRIMARY_REF_NONE`
const PRIMARY_REF_NONE: u32 = 7;

/// AV1 spec §7.8 の `RefFrame` を `ref_frame_idx` の添字に直した値
///
/// `ref_frame_idx` の添字は `refFrame - LAST_FRAME` である。
const LAST_FRAME_INDEX: usize = 0;
const LAST2_FRAME_INDEX: usize = 1;
const LAST3_FRAME_INDEX: usize = 2;
const GOLDEN_FRAME_INDEX: usize = 3;
const BWDREF_FRAME_INDEX: usize = 4;
const ALTREF2_FRAME_INDEX: usize = 5;
const ALTREF_FRAME_INDEX: usize = 6;

/// AV1 spec §7.8 の `Ref_Frame_List`
///
/// 仕様の `{ LAST2_FRAME, LAST3_FRAME, BWDREF_FRAME, ALTREF2_FRAME, ALTREF_FRAME }` を
/// `ref_frame_idx` の添字に直したものである。
const REF_FRAME_LIST: [usize; REFS_PER_FRAME - 2] = [
    LAST2_FRAME_INDEX,
    LAST3_FRAME_INDEX,
    BWDREF_FRAME_INDEX,
    ALTREF2_FRAME_INDEX,
    ALTREF_FRAME_INDEX,
];

/// AV1 spec §6.4.2 の `SELECT_SCREEN_CONTENT_TOOLS`
const SELECT_SCREEN_CONTENT_TOOLS: u32 = 2;

/// AV1 spec §6.4.2 の `SELECT_INTEGER_MV`
const SELECT_INTEGER_MV: u32 = 2;

/// AV1 spec §5.9.14 の `MAX_SEGMENTS`
const MAX_SEGMENTS: usize = 8;

/// AV1 spec §5.9.14 の `SEG_LVL_MAX`
const SEG_LVL_MAX: usize = 8;

/// AV1 spec §5.9.14 の `SEG_LVL_ALT_Q`
const SEG_LVL_ALT_Q: usize = 0;

/// AV1 spec §5.9.14 の `MAX_LOOP_FILTER`
const MAX_LOOP_FILTER: i32 = 63;

/// AV1 spec §5.9.14 の `Segmentation_Feature_Bits`
const SEGMENTATION_FEATURE_BITS: [u32; SEG_LVL_MAX] = [8, 6, 6, 6, 6, 3, 0, 0];

/// AV1 spec §5.9.14 の `Segmentation_Feature_Signed`
const SEGMENTATION_FEATURE_SIGNED: [bool; SEG_LVL_MAX] =
    [true, true, true, true, true, false, false, false];

/// AV1 spec §5.9.14 の `Segmentation_Feature_Max`
const SEGMENTATION_FEATURE_MAX: [i32; SEG_LVL_MAX] = [
    255,
    MAX_LOOP_FILTER,
    MAX_LOOP_FILTER,
    MAX_LOOP_FILTER,
    MAX_LOOP_FILTER,
    7,
    0,
    0,
];

/// AV1 spec §5.9.11 の `TOTAL_REFS_PER_FRAME`
const TOTAL_REFS_PER_FRAME: usize = 8;

/// AV1 spec §5.9.24 の `IDENTITY`
const GM_TYPE_IDENTITY: u32 = 0;

/// AV1 spec §5.9.24 の `TRANSLATION`
const GM_TYPE_TRANSLATION: u32 = 1;

/// AV1 spec §5.9.24 の `ROTZOOM`
const GM_TYPE_ROTZOOM: u32 = 2;

/// AV1 spec §5.9.24 の `AFFINE`
const GM_TYPE_AFFINE: u32 = 3;

/// AV1 spec §5.9.25 の `GM_ABS_ALPHA_BITS`
const GM_ABS_ALPHA_BITS: u32 = 12;

/// AV1 spec §5.9.25 の `GM_ABS_TRANS_ONLY_BITS`
const GM_ABS_TRANS_ONLY_BITS: u32 = 9;

/// AV1 spec §5.9.25 の `GM_ABS_TRANS_BITS`
const GM_ABS_TRANS_BITS: u32 = 12;

/// AV1 spec §5.9.2 の `MAX_TILE_WIDTH`
const MAX_TILE_WIDTH: u32 = 4096;

/// AV1 spec §5.9.2 の `MAX_TILE_AREA`
const MAX_TILE_AREA: u32 = 4096 * 2304;

/// AV1 spec §5.9.2 の `MAX_TILE_COLS`
const MAX_TILE_COLS: u32 = 64;

/// AV1 spec §5.9.2 の `MAX_TILE_ROWS`
const MAX_TILE_ROWS: u32 = 64;

/// AV1 spec §5.9.2 の `SUPERRES_DENOM_BITS`
const SUPERRES_DENOM_BITS: u32 = 3;

/// AV1 spec §5.9.2 の `SUPERRES_DENOM_MIN`
const SUPERRES_DENOM_MIN: u32 = 9;

/// AV1 spec §5.9.2 の `SUPERRES_NUM`
const SUPERRES_NUM: u32 = 8;

/// AV1 の track ごとの subsample 組み立て
///
/// `frame_size_with_refs()` と `set_frame_refs()` は直前までのフレームの状態を参照するため、
/// 参照フレームの情報をサンプルをまたいで保持する。LOCMAF では 1 sample = 1 Object であり、
/// Object の到着順がデコード順になる。track ごとに 1 つ作ること。
#[derive(Debug, Default)]
pub struct Av1SubsampleContext {
    /// 参照フレームの状態
    reference_frames: [ReferenceFrame; NUM_REF_FRAMES],
    /// 直近に読んだ Sequence Header
    sequence_header: Option<SequenceHeader>,
    /// `SeenFrameHeader` (AV1 §5.10)
    seen_frame_header: bool,
}

impl Av1SubsampleContext {
    /// 状態を作る
    pub fn new() -> Self {
        Self::default()
    }

    /// 1 sample 分の subsample map を組み立てる
    ///
    /// `sample` は MP4 の 1 sample (OBU の列) である。返す [`Subsample`] の clear +
    /// protected の合計は、必ず `sample.len()` と一致する。空のサンプルは空の
    /// subsample map を返す。空の subsample map は [`crate::cenc::encrypt_sample`] では
    /// サンプル全体を 1 つの保護区間として扱う契約だが、空のサンプルには保護するバイトが
    /// 無いため結果は同じになる。
    ///
    /// 解析に失敗した場合、この呼び出しで更新した状態 (参照フレーム、Sequence Header、
    /// `SeenFrameHeader`) をすべて解析前へ戻す。壊れたサンプルが状態を進めたまま残ると、
    /// 次に正常なサンプルを渡したときに誤って拒否するためである。
    ///
    /// # Errors
    ///
    /// OBU の走査に失敗した場合、Sequence Header が無い場合、frame header の解析に失敗した
    /// 場合、タイル境界がサンプルの範囲を超える場合にエラーになる。
    pub fn subsamples(&mut self, sample: &[u8]) -> Result<Vec<Subsample>> {
        // 状態を更新するのは `tile_ranges` だけだが、`build_subsamples` の検査も含めて
        // サンプル 1 つの解析全体を 1 つのトランザクションとして扱う
        let sequence_header = self.sequence_header.clone();
        let seen_frame_header = self.seen_frame_header;
        // `ReferenceFrame` は `Copy` であるため、スナップショットは安価である
        let reference_frames = self.reference_frames;
        let result = self
            .tile_ranges(sample)
            .and_then(|tiles| build_subsamples(sample.len(), &tiles));
        if result.is_err() {
            self.sequence_header = sequence_header;
            self.seen_frame_header = seen_frame_header;
            self.reference_frames = reference_frames;
        }
        result
    }

    /// サンプル内の各タイルのバイト範囲を返す
    fn tile_ranges(&mut self, sample: &[u8]) -> Result<Vec<TileRange>> {
        // `OBU_FRAME_HEADER` と `OBU_TILE_GROUP` が分かれて届く場合に備え、frame header の
        // 解析結果を最後のタイルグループまで保持する
        let mut pending_frame: Option<(TileInfo, ParsedHeader)> = None;
        // タイルデータを持つ frame header を読んだ数。frame header だけが届いてタイルが
        // 1 つも無い場合を検出するために数える
        let mut frames_with_tiles = 0usize;
        // 次に期待するタイル番号。タイルグループがタイルを飛ばさずに連続しているかを
        // 検査するために使う。新しい frame header を読んだ時点で 0 に戻る
        let mut next_tile = 0u32;
        let mut tiles = Vec::new();
        let mut position = 0usize;
        while position < sample.len() {
            let header = ObuHeader::parse(&sample[position..])?;
            let payload_start = position + header.header_len + header.leb_len;
            let payload_end = payload_start
                .checked_add(header.size)
                .ok_or_else(|| Error::InvalidBitstream("the OBU size overflows".to_string()))?;
            if payload_end > sample.len() {
                return Err(Error::InvalidBitstream(
                    "the OBU size exceeds the sample".to_string(),
                ));
            }
            let payload = &sample[payload_start..payload_end];
            match header.obu_type {
                OBU_TYPE_SEQUENCE_HEADER => {
                    self.sequence_header = Some(parse_sequence_header(payload)?);
                }
                OBU_TYPE_FRAME_HEADER | OBU_TYPE_REDUNDANT_FRAME_HEADER => {
                    if self.seen_frame_header {
                        // §5.10: `SeenFrameHeader == 1` のときは frame_header_copy() を
                        // 読み、状態を変えない
                        position = payload_end;
                        continue;
                    }
                    let sequence_header = self.require_sequence_header()?;
                    let mut reader = BitReader::new(payload);
                    let parsed = parse_uncompressed_header(
                        &mut reader,
                        sequence_header,
                        &self.reference_frames,
                    )?;
                    self.seen_frame_header = !parsed.show_existing_frame;
                    if parsed.show_existing_frame {
                        // `show_existing_frame` はデコード済みのフレームを表示するだけで
                        // タイルデータを持たない。AV1 spec §7.4 の参照フレームの更新だけを
                        // 行う。`ParsedHeader` は参照元のスロットの値を写しているため、
                        // 参照元が `KEY_FRAME` なら `finish_frame()` が全スロットを更新する
                        self.finish_frame(&parsed);
                        pending_frame = None;
                    } else {
                        // `tile_info()` を持たない frame header は不正である。
                        // `show_existing_frame` 以外では必ず `Some` になる
                        let Some(tile_info) = parsed.tile_info else {
                            return Err(Error::InvalidBitstream(
                                "the AV1 frame header has no tile info".to_string(),
                            ));
                        };
                        if pending_frame.is_some() {
                            // 前の frame header のタイルグループが揃う前に次の frame header が
                            // 来た。前のフレームのタイルが clear のまま配信されるためエラーにする
                            return Err(no_tile_group_error());
                        }
                        frames_with_tiles += 1;
                        pending_frame = Some((tile_info, parsed));
                        // 新しいフレームのタイルは 0 番から始まる
                        next_tile = 0;
                    }
                }
                OBU_TYPE_FRAME => {
                    let sequence_header = self.require_sequence_header()?;
                    let mut reader = BitReader::new(payload);
                    let parsed = parse_uncompressed_header(
                        &mut reader,
                        sequence_header,
                        &self.reference_frames,
                    )?;
                    let Some(tile_info) = parsed.tile_info else {
                        // `show_existing_frame` はタイルデータを持たない。参照フレームの
                        // 更新だけを行う (AV1 spec §7.4)
                        self.finish_frame(&parsed);
                        self.seen_frame_header = false;
                        pending_frame = None;
                        position = payload_end;
                        continue;
                    };
                    frames_with_tiles += 1;
                    // `frame_obu()` は frame_header_obu の後に byte_alignment を置く (§5.10)
                    reader.check_byte_alignment()?;
                    let header_bytes = reader.position() / 8;
                    let tile_payload = &payload[header_bytes..];
                    let mut tile_reader = BitReader::new(tile_payload);
                    let next = collect_tiles(
                        &mut tile_reader,
                        tile_payload.len(),
                        tile_info,
                        payload_start + header_bytes,
                        0,
                        &mut tiles,
                    )?;
                    if next != tile_info.num_tiles() {
                        // `OBU_FRAME` は frame header とすべてのタイルを 1 つの OBU に含む。
                        // 一部のタイルだけで終わると、残りのタイルが clear のまま配信される
                        // ためエラーにする
                        return Err(Error::InvalidBitstream(
                            "the AV1 frame OBU does not contain all tiles".to_string(),
                        ));
                    }
                    self.finish_frame(&parsed);
                    self.seen_frame_header = false;
                    // `OBU_FRAME` は 1 つの OBU に frame header とすべてのタイルを含むため、
                    // ここで frame が完了する
                    pending_frame = None;
                    next_tile = 0;
                }
                OBU_TYPE_TILE_GROUP => {
                    let (tile_info, parsed) = pending_frame.ok_or_else(|| {
                        Error::InvalidBitstream(
                            "the AV1 tile group OBU has no preceding frame header".to_string(),
                        )
                    })?;
                    let mut reader = BitReader::new(payload);
                    let next = collect_tiles(
                        &mut reader,
                        payload.len(),
                        tile_info,
                        payload_start,
                        next_tile,
                        &mut tiles,
                    )?;
                    if next == tile_info.num_tiles() {
                        // AV1 spec §5.11.1: `tg_end == NumTiles - 1` のときは
                        // `decode_frame_wrapup()` を呼び、`SeenFrameHeader` を 0 にする
                        self.finish_frame(&parsed);
                        self.seen_frame_header = false;
                        pending_frame = None;
                        next_tile = 0;
                    } else {
                        // 続きのタイルグループが同じフレームのタイルを持つため、frame
                        // header の解析結果を保持したままにする
                        pending_frame = Some((tile_info, parsed));
                        next_tile = next;
                    }
                }
                OBU_TYPE_TILE_LIST => {
                    // AV1 Codec ISO Media File Format Binding v1.3.0 §2.4 は、MP4 のサンプルで
                    // `OBU_TILE_LIST` を使うことを SHALL NOT としている
                    return Err(Error::InvalidBitstream(
                        "the AV1 sample contains an OBU_TILE_LIST".to_string(),
                    ));
                }
                OBU_TYPE_TEMPORAL_DELIMITER => {
                    // AV1 spec §5.10: temporal delimiter は `SeenFrameHeader` を 0 に戻す。
                    // タイルグループが揃わないまま次の temporal unit に入ると、そのフレームの
                    // タイルが clear のまま配信されるため、捨てずにエラーにする
                    if pending_frame.is_some() {
                        return Err(no_tile_group_error());
                    }
                    self.seen_frame_header = false;
                }
                _ => {}
            }
            position = payload_end;
        }
        if pending_frame.is_some() {
            // frame header を読んだまま対応するタイルグループが届いていない。このまま
            // 返すとそのフレームのタイルが clear のまま配信されるため、エラーにする
            return Err(no_tile_group_error());
        }
        if frames_with_tiles > 0 && tiles.is_empty() {
            // タイルデータを持つ frame header を読んだのにタイルを 1 つも収集できていない。
            // 全 clear の subsample map を返すと暗号化されないまま配信される fail-open に
            // なるため、エラーにする
            return Err(Error::InvalidBitstream(
                "the AV1 sample has no tile data for its frame header".to_string(),
            ));
        }
        Ok(tiles)
    }

    /// Sequence Header が解析済みであることを確かめる
    ///
    /// 呼び出し元は解析結果を読むだけなので、clone せずに借用を返す。
    fn require_sequence_header(&self) -> Result<&SequenceHeader> {
        self.sequence_header.as_ref().ok_or_else(|| {
            Error::InvalidBitstream(
                "the AV1 sample has a frame header before the sequence header".to_string(),
            )
        })
    }

    /// `decode_frame_wrapup()` のうち参照フレームの更新だけを行う (AV1 §7.4)
    fn finish_frame(&mut self, parsed: &ParsedHeader) {
        // `KEY_FRAME` かつ `show_frame` のとき、AV1 §5.9.2 は参照フレームをすべて
        // 無効にする (`RefValid[i] = 0`)。無効なスロットは `show_existing_frame` で
        // 参照できないため、ここでは寸法と順序だけを更新する
        if parsed.frame_type == FRAME_TYPE_KEY && parsed.show_frame {
            self.reference_frames = [ReferenceFrame::default(); NUM_REF_FRAMES];
        }
        for index in 0..NUM_REF_FRAMES {
            if (parsed.refresh_frame_flags >> index) & 1 == 1 {
                self.reference_frames[index] = ReferenceFrame {
                    order_hint: parsed.order_hint,
                    frame_type: parsed.frame_type,
                    upscaled_width: parsed.upscaled_width,
                    frame_width: parsed.frame_width,
                    frame_height: parsed.frame_height,
                };
            }
        }
    }
}

/// タイルグループが揃っていないフレームを検出したときのエラーを返す
///
/// タイルが clear のまま配信される fail-open を防ぐため、走査の 3 箇所で同じエラーを返す。
fn no_tile_group_error() -> Error {
    Error::InvalidBitstream("the AV1 frame header has no tile group".to_string())
}

/// 1 つの参照フレームスロット
#[derive(Debug, Clone, Copy, Default)]
struct ReferenceFrame {
    /// `RefOrderHint`
    order_hint: u32,
    /// `RefFrameType`
    frame_type: u32,
    /// `RefUpscaledWidth`
    upscaled_width: u32,
    /// `RefFrameWidth`
    frame_width: u32,
    /// `RefFrameHeight`
    frame_height: u32,
}

/// uncompressed header の解析結果のうち、タイル境界に必要な値
#[derive(Debug, Clone, Copy)]
struct ParsedHeader {
    /// `tile_info()`。`show_existing_frame` のときは `None`
    tile_info: Option<TileInfo>,
    /// `show_existing_frame`
    show_existing_frame: bool,
    /// `refresh_frame_flags`
    ///
    /// `show_existing_frame` のときは構文に現れない。参照元が `KEY_FRAME` なら全スロット、
    /// そうでなければ 0 を入れる。
    refresh_frame_flags: u32,
    /// `frame_type`
    frame_type: u32,
    /// `show_frame`
    show_frame: bool,
    /// `UpscaledWidth`
    upscaled_width: u32,
    /// `FrameWidth` (superres 適用後)
    frame_width: u32,
    /// `FrameHeight`
    frame_height: u32,
    /// `OrderHint`
    order_hint: u32,
}

/// `tile_info()` の解析結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TileInfo {
    /// `TileCols`
    tile_cols: u32,
    /// `TileRows`
    tile_rows: u32,
    /// `TileColsLog2`
    tile_cols_log2: u32,
    /// `TileRowsLog2`
    tile_rows_log2: u32,
    /// `TileSizeBytes`。1 タイルのときは未使用であり 0 にする
    tile_size_bytes: u32,
}

impl TileInfo {
    /// `NumTiles` を返す
    fn num_tiles(&self) -> u32 {
        self.tile_cols * self.tile_rows
    }
}

/// 1 つのタイルのバイト範囲
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TileRange {
    /// サンプル先頭からの開始バイト位置
    start: usize,
    /// タイルのバイト長
    size: usize,
}

/// タイルの範囲から subsample map を組み立てる
///
/// タイルの手前 (OBU ヘッダ、`obu_size`、frame header、`tile_size_minus_1`) は clear に
/// する。タイルのデータは末尾を固定して 16 バイトの倍数だけを保護し、先頭の端数を clear に
/// する。
fn build_subsamples(sample_len: usize, tiles: &[TileRange]) -> Result<Vec<Subsample>> {
    let mut builder = SubsampleBuilder::new();
    let mut cursor = 0usize;
    for tile in tiles {
        if tile.start < cursor {
            return Err(Error::InvalidBitstream(
                "the AV1 tile ranges are not monotonic".to_string(),
            ));
        }
        let tile_end = tile
            .start
            .checked_add(tile.size)
            .ok_or_else(|| Error::InvalidBitstream("the AV1 tile size overflows".to_string()))?;
        if tile_end > sample_len {
            return Err(Error::InvalidBitstream(
                "the AV1 tile range exceeds the sample size".to_string(),
            ));
        }
        // タイルの手前は clear。タイル先頭の端数も clear にして 16 バイト境界に揃える
        let protect = tile.size - (tile.size % AES_BLOCK_SIZE);
        builder.add_clear(tile.start - cursor);
        builder.add_clear(tile.size - protect);
        builder.add_protected(protect)?;
        cursor = tile_end;
    }
    builder.add_clear(sample_len - cursor);
    builder.finish(sample_len)
}

/// OBU ヘッダ
#[derive(Debug, Clone, Copy)]
struct ObuHeader {
    /// `obu_type`
    obu_type: u8,
    /// OBU ヘッダのバイト数 (拡張ヘッダを含む)
    header_len: usize,
    /// `obu_size` の LEB128 のバイト数
    leb_len: usize,
    /// `obu_size`
    size: usize,
}

impl ObuHeader {
    /// OBU ヘッダを解析する
    fn parse(input: &[u8]) -> Result<Self> {
        let first = *input
            .first()
            .ok_or_else(|| Error::InvalidBitstream("the OBU header is missing".to_string()))?;
        if (first >> 7) & 1 != 0 {
            return Err(Error::InvalidBitstream(
                "the OBU header has the forbidden bit set".to_string(),
            ));
        }
        // AV1 spec §5.3.2: `obu_reserved_1bit` は 0 であること
        if first & 0x01 != 0 {
            return Err(Error::InvalidBitstream(
                "the OBU header has obu_reserved_1bit set".to_string(),
            ));
        }
        let obu_type = (first >> 3) & 0x0f;
        let extension = (first >> 2) & 1 == 1;
        let has_size = (first >> 1) & 1 == 1;
        let mut offset = 1usize;
        if extension {
            let extension_header = *input.get(offset).ok_or_else(|| {
                Error::InvalidBitstream("the OBU extension header is missing".to_string())
            })?;
            // AV1 spec §5.3.3: `extension_header_reserved_3bits` は 0 であること
            if extension_header & 0x07 != 0 {
                return Err(Error::InvalidBitstream(
                    "the OBU extension header has extension_header_reserved_3bits set".to_string(),
                ));
            }
            // AV1 spec §6.2.2: Sequence Header と Temporal Delimiter は非 layer-specific
            // であるため、`obu_extension_flag` は 0 であること
            if obu_type == OBU_TYPE_SEQUENCE_HEADER {
                return Err(Error::InvalidBitstream(
                    "the AV1 sequence header OBU must not have an extension header".to_string(),
                ));
            }
            if obu_type == OBU_TYPE_TEMPORAL_DELIMITER {
                return Err(Error::InvalidBitstream(
                    "the AV1 temporal delimiter OBU must not have an extension header".to_string(),
                ));
            }
            offset += 1;
        }
        let (size, leb_len) =
            if has_size {
                decode_leb128(input.get(offset..).ok_or_else(|| {
                    Error::InvalidBitstream("the OBU size is missing".to_string())
                })?)?
            } else {
                (input.len() - offset, 0)
            };
        Ok(Self {
            obu_type,
            header_len: offset,
            leb_len,
            size,
        })
    }
}

/// LEB128 を読む (AV1 §4.10.5)
fn decode_leb128(input: &[u8]) -> Result<(usize, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (index, byte) in input.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            let size = usize::try_from(value).map_err(|_| {
                Error::InvalidBitstream("the OBU size exceeds the platform limit".to_string())
            })?;
            return Ok((size, index + 1));
        }
        shift += 7;
    }
    Err(Error::InvalidBitstream(
        "the OBU size LEB128 is too long".to_string(),
    ))
}

/// Sequence Header OBU のうち、frame header の解析に必要な値
#[derive(Debug, Clone, Default)]
struct SequenceHeader {
    /// `reduced_still_picture_header`
    reduced_still_picture_header: bool,
    /// `decoder_model_info_present_flag`
    decoder_model_info_present_flag: bool,
    /// `equal_picture_interval` (`timing_info` 由来)
    equal_picture_interval: bool,
    /// `buffer_delay_length_minus_1`
    ///
    /// `operating_parameters_info()` の `decoder_buffer_delay` と `encoder_buffer_delay`
    /// のビット数 (`buffer_delay_length_minus_1 + 1`) に使う (AV1 spec §5.5.3)。
    buffer_delay_length_minus_1: u32,
    /// `frame_presentation_time_length_minus_1`
    frame_presentation_time_length_minus_1: u32,
    /// `frame_width_bits_minus_1`
    frame_width_bits_minus_1: u32,
    /// `frame_height_bits_minus_1`
    frame_height_bits_minus_1: u32,
    /// `max_frame_width_minus_1 + 1`
    max_frame_width: u32,
    /// `max_frame_height_minus_1 + 1`
    max_frame_height: u32,
    /// `frame_id_numbers_present_flag`
    frame_id_numbers_present_flag: bool,
    /// `delta_frame_id_length_minus_2`
    delta_frame_id_length_minus_2: u32,
    /// `additional_frame_id_length_minus_1`
    additional_frame_id_length_minus_1: u32,
    /// `use_128x128_superblock`
    use_128x128_superblock: bool,
    /// `enable_order_hint`
    enable_order_hint: bool,
    /// `enable_warped_motion`
    enable_warped_motion: bool,
    /// `enable_ref_frame_mvs`
    enable_ref_frame_mvs: bool,
    /// `enable_cdef`
    enable_cdef: bool,
    /// `enable_restoration`
    enable_restoration: bool,
    /// `mono_chrome`
    mono_chrome: bool,
    /// `subsampling_x`
    subsampling_x: u32,
    /// `subsampling_y`
    subsampling_y: u32,
    /// `separate_uv_delta_q`
    separate_uv_delta_q: bool,
    /// `NumPlanes`
    num_planes: u32,
    /// `OrderHintBits`
    order_hint_bits: u32,
    /// `seq_force_screen_content_tools`
    seq_force_screen_content_tools: u32,
    /// `seq_force_integer_mv`
    seq_force_integer_mv: u32,
    /// `enable_superres`
    enable_superres: bool,
    /// `film_grain_params_present`
    film_grain_params_present: bool,
}

impl SequenceHeader {
    /// `idLen` を返す
    fn id_len(&self) -> u32 {
        self.additional_frame_id_length_minus_1 + self.delta_frame_id_length_minus_2 + 3
    }
}

/// `sequence_header_obu()` を解析する (AV1 §5.5.1)
fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeader> {
    let mut reader = BitReader::new(payload);
    let seq_profile = reader.read_bits(3)?;
    let _still_picture = reader.read_bit()?;
    let reduced_still_picture_header = reader.read_bit()? != 0;
    let mut header = SequenceHeader {
        reduced_still_picture_header,
        seq_force_screen_content_tools: SELECT_SCREEN_CONTENT_TOOLS,
        seq_force_integer_mv: SELECT_INTEGER_MV,
        ..Default::default()
    };
    if reduced_still_picture_header {
        let _seq_level_idx_0 = reader.read_bits(5)?;
    } else {
        let timing_info_present_flag = reader.read_bit()? != 0;
        if timing_info_present_flag {
            let _num_units_in_display_tick = reader.read_bits(32)?;
            let _time_scale = reader.read_bits(32)?;
            header.equal_picture_interval = reader.read_bit()? != 0;
            if header.equal_picture_interval {
                skip_uvlc(&mut reader)?;
            }
            header.decoder_model_info_present_flag = reader.read_bit()? != 0;
            if header.decoder_model_info_present_flag {
                header.buffer_delay_length_minus_1 = reader.read_bits(5)?;
                let _num_units_in_decoding_tick = reader.read_bits(32)?;
                // `buffer_removal_time_length_minus_1` は `buffer_removal_time` を読む
                // ときだけ使うが、`buffer_removal_time` は未対応なので値を捨てる
                let _buffer_removal_time_length_minus_1 = reader.read_bits(5)?;
                header.frame_presentation_time_length_minus_1 = reader.read_bits(5)?;
            }
        }
        let initial_display_delay_present_flag = reader.read_bit()? != 0;
        let operating_points_cnt_minus_1 = reader.read_bits(5)?;
        // `operating_points_cnt_minus_1` は 5 ビットであるため、`count` は 32 を超えない
        let count = operating_points_cnt_minus_1 as usize + 1;
        for _ in 0..count {
            let _operating_point_idc = reader.read_bits(12)?;
            let seq_level_idx = reader.read_bits(5)?;
            if seq_level_idx > 7 {
                let _seq_tier = reader.read_bit()?;
            }
            if header.decoder_model_info_present_flag {
                let present = reader.read_bit()? != 0;
                if present {
                    let bits = header.buffer_delay_length_minus_1 + 1;
                    let _decoder_buffer_delay = reader.read_bits(bits)?;
                    let _encoder_buffer_delay = reader.read_bits(bits)?;
                    let _low_delay_mode_flag = reader.read_bit()?;
                }
            }
            if initial_display_delay_present_flag {
                let present = reader.read_bit()? != 0;
                if present {
                    let _initial_display_delay_minus_1 = reader.read_bits(4)?;
                }
            }
        }
    }
    header.frame_width_bits_minus_1 = reader.read_bits(4)?;
    header.frame_height_bits_minus_1 = reader.read_bits(4)?;
    header.max_frame_width = reader.read_bits(header.frame_width_bits_minus_1 + 1)? + 1;
    header.max_frame_height = reader.read_bits(header.frame_height_bits_minus_1 + 1)? + 1;
    if !reduced_still_picture_header {
        header.frame_id_numbers_present_flag = reader.read_bit()? != 0;
    }
    if header.frame_id_numbers_present_flag {
        header.delta_frame_id_length_minus_2 = reader.read_bits(4)?;
        header.additional_frame_id_length_minus_1 = reader.read_bits(3)?;
    }
    header.use_128x128_superblock = reader.read_bit()? != 0;
    let _enable_filter_intra = reader.read_bit()?;
    let _enable_intra_edge_filter = reader.read_bit()?;
    if reduced_still_picture_header {
        header.enable_order_hint = false;
        header.order_hint_bits = 0;
    } else {
        let _enable_interintra_compound = reader.read_bit()?;
        let _enable_masked_compound = reader.read_bit()?;
        header.enable_warped_motion = reader.read_bit()? != 0;
        let _enable_dual_filter = reader.read_bit()?;
        header.enable_order_hint = reader.read_bit()? != 0;
        if header.enable_order_hint {
            let _enable_jnt_comp = reader.read_bit()?;
            header.enable_ref_frame_mvs = reader.read_bit()? != 0;
        }
        let seq_choose_screen_content_tools = reader.read_bit()? != 0;
        if seq_choose_screen_content_tools {
            header.seq_force_screen_content_tools = SELECT_SCREEN_CONTENT_TOOLS;
        } else {
            header.seq_force_screen_content_tools = reader.read_bits(1)?;
        }
        if header.seq_force_screen_content_tools > 0 {
            let seq_choose_integer_mv = reader.read_bit()? != 0;
            if seq_choose_integer_mv {
                header.seq_force_integer_mv = SELECT_INTEGER_MV;
            } else {
                header.seq_force_integer_mv = reader.read_bits(1)?;
            }
        } else {
            header.seq_force_integer_mv = SELECT_INTEGER_MV;
        }
        if header.enable_order_hint {
            header.order_hint_bits = reader.read_bits(3)? + 1;
        }
    }
    header.enable_superres = reader.read_bit()? != 0;
    header.enable_cdef = reader.read_bit()? != 0;
    header.enable_restoration = reader.read_bit()? != 0;
    parse_color_config(&mut reader, seq_profile, &mut header)?;
    header.film_grain_params_present = reader.read_bit()? != 0;
    Ok(header)
}

/// `uvlc()` を読み飛ばす (AV1 §4.10.3)
///
/// 仕様は `leadingZeros == 32` のとき `(1 << 32) - 1` を値として返し、値ビットを読まない。
/// 32 ビットを読み飛ばすと、その後のビット位置が 32 ビットずれる。
fn skip_uvlc(reader: &mut BitReader<'_>) -> Result<()> {
    let mut leading_zeros = 0u32;
    while reader.read_bit()? == 0 {
        leading_zeros += 1;
        if leading_zeros > 32 {
            return Err(Error::InvalidBitstream(
                "the AV1 uvlc leading zeros exceed 32".to_string(),
            ));
        }
    }
    if leading_zeros >= 32 {
        // `leadingZeros == 32` は最大値を表し、値ビットは存在しない
        return Ok(());
    }
    if leading_zeros > 0 {
        reader.skip_bits(leading_zeros as usize)?;
    }
    Ok(())
}

/// `color_config()` を解析する (AV1 §5.5.2)
///
/// `separate_uv_delta_q` と `NumPlanes` は `quantization_params()` と `cdef_params()` の
/// ビット数に影響するため、`header` へ書き戻す。
fn parse_color_config(
    reader: &mut BitReader<'_>,
    seq_profile: u32,
    header: &mut SequenceHeader,
) -> Result<()> {
    /// AV1 spec §6.4.2 の `CP_BT_709`
    const CP_BT_709: u32 = 1;
    /// AV1 spec §6.4.2 の `TC_SRGB`
    const TC_SRGB: u32 = 13;
    /// AV1 spec §6.4.2 の `MC_IDENTITY`
    const MC_IDENTITY: u32 = 0;
    let high_bitdepth = reader.read_bit()? != 0;
    let bit_depth = if seq_profile == 2 && high_bitdepth {
        let twelve_bit = reader.read_bit()? != 0;
        if twelve_bit { 12 } else { 10 }
    } else if seq_profile <= 2 {
        if high_bitdepth { 10 } else { 8 }
    } else {
        return Err(Error::InvalidBitstream(format!(
            "the AV1 seq_profile {seq_profile} is reserved"
        )));
    };
    let mono_chrome = if seq_profile == 1 {
        false
    } else {
        reader.read_bit()? != 0
    };
    let color_description_present_flag = reader.read_bit()? != 0;
    let (color_primaries, transfer_characteristics, matrix_coefficients) =
        if color_description_present_flag {
            (
                reader.read_bits(8)?,
                reader.read_bits(8)?,
                reader.read_bits(8)?,
            )
        } else {
            (2, 2, 2)
        };
    header.mono_chrome = mono_chrome;
    header.num_planes = if mono_chrome { 1 } else { 3 };
    if mono_chrome {
        let _color_range = reader.read_bit()?;
        header.subsampling_x = 1;
        header.subsampling_y = 1;
        header.separate_uv_delta_q = false;
        return Ok(());
    }
    if color_primaries == CP_BT_709
        && transfer_characteristics == TC_SRGB
        && matrix_coefficients == MC_IDENTITY
    {
        header.subsampling_x = 0;
        header.subsampling_y = 0;
        header.separate_uv_delta_q = reader.read_bit()? != 0;
        return Ok(());
    }
    let _color_range = reader.read_bit()?;
    if seq_profile == 0 {
        header.subsampling_x = 1;
        header.subsampling_y = 1;
    } else if seq_profile == 1 {
        header.subsampling_x = 0;
        header.subsampling_y = 0;
    } else if bit_depth == 12 {
        header.subsampling_x = reader.read_bits(1)?;
        if header.subsampling_x == 1 {
            header.subsampling_y = reader.read_bits(1)?;
        } else {
            header.subsampling_y = 0;
        }
    } else {
        header.subsampling_x = 1;
        header.subsampling_y = 0;
    }
    // AV1 spec §5.5.2: `chroma_sample_position` は `subsampling_x` と `subsampling_y` が
    // ともに 1 のときだけ 2 ビット現れる
    if header.subsampling_x == 1 && header.subsampling_y == 1 {
        let _chroma_sample_position = reader.read_bits(2)?;
    }
    header.separate_uv_delta_q = reader.read_bit()? != 0;
    Ok(())
}

/// `uncompressed_header()` を `tile_info` まで解析する (AV1 §5.9.2)
///
/// `tile_info` より後も uncompressed header を読み切るために
/// [`parse_post_tile_info`] を呼ぶ。`tile_info` の直後で止めると frame header の長さを
/// 誤り、タイルの開始位置がずれる。
///
/// `buffer_removal_time` は未対応である。`decoder_model_info_present_flag` が真で
/// `buffer_removal_time_present_flag` が立つ frame header はエラーにする。
fn parse_uncompressed_header(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    reference_frames: &[ReferenceFrame; NUM_REF_FRAMES],
) -> Result<ParsedHeader> {
    let id_len = seq.id_len();
    let all_frames = (1u32 << NUM_REF_FRAMES) - 1;
    let frame_type;
    let frame_is_intra;
    let show_frame;
    let showable_frame;
    let error_resilient_mode;
    if seq.reduced_still_picture_header {
        frame_type = FRAME_TYPE_KEY;
        frame_is_intra = true;
        show_frame = true;
        showable_frame = false;
        error_resilient_mode = true;
    } else {
        let show_existing_frame = reader.read_bit()? != 0;
        if show_existing_frame {
            let frame_to_show_map_idx = reader.read_bits(3)? as usize;
            if seq.decoder_model_info_present_flag && !seq.equal_picture_interval {
                skip_temporal_point_info(reader, seq)?;
            }
            let mut refresh = 0u32;
            if seq.frame_id_numbers_present_flag {
                let _display_frame_id = reader.read_bits(id_len)?;
            }
            let reference = reference_frames
                .get(frame_to_show_map_idx)
                .copied()
                .unwrap_or_default();
            // `ReferenceFrame::default()` は `frame_type = KEY_FRAME` と同じ 0 なので、
            // 未初期化のスロットを KEY_FRAME と誤認しうる。幅 0 は有効なフレームでは
            // ありえないため、参照先が未初期化ならエラーにする (AV1 §5.9.2 は
            // `RefValid[frame_to_show_map_idx] == 1` を要求する)
            if reference.upscaled_width == 0 || reference.frame_height == 0 {
                return Err(Error::InvalidBitstream(
                    "the AV1 show_existing_frame refers to an unknown reference frame".to_string(),
                ));
            }
            if reference.frame_type == FRAME_TYPE_KEY {
                refresh = all_frames;
            }
            return Ok(ParsedHeader {
                tile_info: None,
                show_existing_frame: true,
                refresh_frame_flags: refresh,
                frame_type: reference.frame_type,
                show_frame: true,
                upscaled_width: reference.upscaled_width,
                frame_width: reference.frame_width,
                frame_height: reference.frame_height,
                order_hint: reference.order_hint,
            });
        }
        frame_type = reader.read_bits(2)?;
        frame_is_intra = frame_type == FRAME_TYPE_KEY || frame_type == FRAME_TYPE_INTRA_ONLY;
        show_frame = reader.read_bit()? != 0;
        if show_frame && seq.decoder_model_info_present_flag && !seq.equal_picture_interval {
            skip_temporal_point_info(reader, seq)?;
        }
        showable_frame = if show_frame {
            frame_type != FRAME_TYPE_KEY
        } else {
            reader.read_bit()? != 0
        };
        error_resilient_mode =
            if frame_type == FRAME_TYPE_SWITCH || (frame_type == FRAME_TYPE_KEY && show_frame) {
                true
            } else {
                reader.read_bit()? != 0
            };
    }
    let disable_cdf_update = reader.read_bit()? != 0;
    let allow_screen_content_tools =
        if seq.seq_force_screen_content_tools == SELECT_SCREEN_CONTENT_TOOLS {
            reader.read_bit()? != 0
        } else {
            seq.seq_force_screen_content_tools != 0
        };
    let force_integer_mv = if allow_screen_content_tools {
        if seq.seq_force_integer_mv == SELECT_INTEGER_MV {
            reader.read_bit()? != 0
        } else {
            seq.seq_force_integer_mv != 0
        }
    } else {
        false
    };
    // FrameIsIntra のときは force_integer_mv = 1
    let force_integer_mv = force_integer_mv || frame_is_intra;
    if seq.frame_id_numbers_present_flag {
        let _current_frame_id = reader.read_bits(id_len)?;
    }
    let frame_size_override_flag = if frame_type == FRAME_TYPE_SWITCH {
        true
    } else if seq.reduced_still_picture_header {
        false
    } else {
        reader.read_bit()? != 0
    };
    let order_hint = reader.read_bits(seq.order_hint_bits)?;
    let primary_ref_frame = if frame_is_intra || error_resilient_mode {
        PRIMARY_REF_NONE
    } else {
        reader.read_bits(3)?
    };
    if seq.decoder_model_info_present_flag {
        let buffer_removal_time_present_flag = reader.read_bit()? != 0;
        if buffer_removal_time_present_flag {
            return Err(Error::InvalidBitstream(
                "the AV1 buffer_removal_time is not supported".to_string(),
            ));
        }
    }
    let refresh = if frame_type == FRAME_TYPE_SWITCH || (frame_type == FRAME_TYPE_KEY && show_frame)
    {
        all_frames
    } else {
        reader.read_bits(8)?
    };
    if (!frame_is_intra || refresh != all_frames) && error_resilient_mode && seq.enable_order_hint {
        for _ in 0..NUM_REF_FRAMES {
            let _ref_order_hint = reader.read_bits(seq.order_hint_bits)?;
        }
    }
    let upscaled_width;
    let frame_width;
    let frame_height;
    let mut allow_intrabc = false;
    let mut allow_high_precision_mv = false;
    // `skip_mode_params()` と `set_frame_refs()` は参照フレームを使う。`FrameIsIntra` の
    // ときは参照しないため、既定値のままにする
    let mut ref_frame_idx = [0usize; REFS_PER_FRAME];
    if frame_is_intra {
        let size = read_frame_size(reader, seq, frame_size_override_flag)?;
        upscaled_width = size.upscaled_width;
        frame_width = size.frame_width;
        frame_height = size.frame_height;
        skip_render_size(reader)?;
        if allow_screen_content_tools && upscaled_width == frame_width {
            allow_intrabc = reader.read_bit()? != 0;
        }
    } else {
        let frame_refs_short_signaling = if !seq.enable_order_hint {
            false
        } else {
            reader.read_bit()? != 0
        };
        if frame_refs_short_signaling {
            let last_frame_idx = reader.read_bits(3)? as usize;
            let gold_frame_idx = reader.read_bits(3)? as usize;
            ref_frame_idx = set_frame_refs(
                seq,
                reference_frames,
                order_hint,
                last_frame_idx,
                gold_frame_idx,
            );
        }
        for slot in ref_frame_idx.iter_mut() {
            if !frame_refs_short_signaling {
                *slot = reader.read_bits(3)? as usize;
            }
            if seq.frame_id_numbers_present_flag {
                let _delta_frame_id_minus_1 =
                    reader.read_bits(seq.delta_frame_id_length_minus_2 + 2)?;
            }
        }
        if frame_size_override_flag && !error_resilient_mode {
            let size = read_frame_size_with_refs(
                reader,
                seq,
                frame_size_override_flag,
                reference_frames,
                &ref_frame_idx,
            )?;
            upscaled_width = size.upscaled_width;
            frame_width = size.frame_width;
            frame_height = size.frame_height;
        } else {
            let size = read_frame_size(reader, seq, frame_size_override_flag)?;
            upscaled_width = size.upscaled_width;
            frame_width = size.frame_width;
            frame_height = size.frame_height;
            skip_render_size(reader)?;
        }
        if !force_integer_mv {
            allow_high_precision_mv = reader.read_bit()? != 0;
        }
        // `read_interpolation_filter()` を読む (AV1 §5.9.2)
        let is_filter_switchable = reader.read_bit()? != 0;
        if !is_filter_switchable {
            let _interpolation_filter = reader.read_bits(2)?;
        }
        let _is_motion_mode_switchable = reader.read_bit()?;
        // AV1 §5.9.2: error_resilient_mode と enable_ref_frame_mvs の両方が 0 でなければ
        // use_ref_frame_mvs を読まない
        if !error_resilient_mode && seq.enable_ref_frame_mvs {
            let _use_ref_frame_mvs = reader.read_bit()?;
        }
    }
    // AV1 §5.9.2: `reduced_still_picture_header` または `disable_cdf_update` が真なら
    // `disable_frame_end_update_cdf` はビットストリームに現れない
    if !seq.reduced_still_picture_header && !disable_cdf_update {
        let _disable_frame_end_update_cdf = reader.read_bit()?;
    }
    let tile_info = parse_tile_info(reader, seq, frame_width, frame_height)?;
    // `tile_info` より後の構文は、uncompressed header をちょうど読み切るために必要である。
    // `tile_info` の直後の `byte_alignment` までで止めると、frame header の長さを誤る
    // (実際、libaom の出力では 16 バイト近い余りが残る)
    parse_post_tile_info(
        reader,
        seq,
        PostTileInfoInput {
            primary_ref_frame,
            frame_is_intra,
            error_resilient_mode,
            allow_intrabc,
            allow_high_precision_mv,
            show_frame,
            showable_frame,
            frame_type,
            frame_width,
            upscaled_width,
            order_hint,
            ref_frame_idx,
            reference_frames: *reference_frames,
        },
    )?;
    Ok(ParsedHeader {
        tile_info: Some(tile_info),
        show_existing_frame: false,
        refresh_frame_flags: refresh,
        frame_type,
        show_frame,
        upscaled_width,
        frame_width,
        frame_height,
        order_hint,
    })
}

/// `tile_info()` より後ろの uncompressed header を読むための値
struct PostTileInfoInput {
    /// `primary_ref_frame`
    primary_ref_frame: u32,
    /// `FrameIsIntra`
    frame_is_intra: bool,
    /// `error_resilient_mode`
    error_resilient_mode: bool,
    /// `allow_intrabc`
    allow_intrabc: bool,
    /// `allow_high_precision_mv`
    allow_high_precision_mv: bool,
    /// `show_frame`
    show_frame: bool,
    /// `showable_frame`
    showable_frame: bool,
    /// `frame_type`
    frame_type: u32,
    /// `FrameWidth`
    frame_width: u32,
    /// `UpscaledWidth`
    upscaled_width: u32,
    /// `OrderHint`
    order_hint: u32,
    /// `ref_frame_idx`
    ref_frame_idx: [usize; REFS_PER_FRAME],
    /// 参照フレームスロット
    reference_frames: [ReferenceFrame; NUM_REF_FRAMES],
}

/// `tile_info()` より後の uncompressed header を読む (AV1 §5.9.2)
///
/// `quantization_params()` から `film_grain_params()` までのビット数を消費する。
fn parse_post_tile_info(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    input: PostTileInfoInput,
) -> Result<()> {
    let quantization = parse_quantization_params(reader, seq)?;
    let segmentation = parse_segmentation_params(reader, input.primary_ref_frame)?;
    let delta_q_present = skip_delta_q_params(reader, quantization.base_q_idx)?;
    skip_delta_lf_params(reader, delta_q_present, input.allow_intrabc)?;
    let coded_lossless = compute_coded_lossless(&quantization, &segmentation);
    let all_lossless = coded_lossless && input.frame_width == input.upscaled_width;
    parse_loop_filter_params(reader, seq, coded_lossless, input.allow_intrabc)?;
    parse_cdef_params(reader, seq, coded_lossless, input.allow_intrabc)?;
    parse_lr_params(reader, seq, all_lossless, input.allow_intrabc)?;
    skip_tx_mode(reader, coded_lossless)?;
    let reference_select = parse_frame_reference_mode(reader, input.frame_is_intra)?;
    skip_skip_mode_params(
        reader,
        seq,
        input.frame_is_intra,
        reference_select,
        input.order_hint,
        &input.ref_frame_idx,
        &input.reference_frames,
    )?;
    if !(input.frame_is_intra || input.error_resilient_mode || !seq.enable_warped_motion) {
        let _allow_warped_motion = reader.read_bit()?;
    }
    let _reduced_tx_set = reader.read_bit()?;
    skip_global_motion_params(reader, input.frame_is_intra, input.allow_high_precision_mv)?;
    skip_film_grain_params(
        reader,
        seq,
        input.show_frame,
        input.showable_frame,
        input.frame_type,
    )?;
    Ok(())
}

/// `frame_size()` の解析結果
#[derive(Debug, Clone, Copy)]
struct FrameSize {
    /// `UpscaledWidth`
    upscaled_width: u32,
    /// `FrameWidth`
    frame_width: u32,
    /// `FrameHeight`
    frame_height: u32,
}

/// `superres_params()` を読み、`FrameWidth` を返す (AV1 §5.9.4)
///
/// `UpscaledWidth` は `superres_params()` の影響を受けないため、呼び出し側から受け取る。
fn read_frame_width(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    upscaled_width: u32,
) -> Result<u32> {
    let use_superres = if seq.enable_superres {
        reader.read_bit()? != 0
    } else {
        false
    };
    let superres_denom = if use_superres {
        reader.read_bits(SUPERRES_DENOM_BITS)? + SUPERRES_DENOM_MIN
    } else {
        SUPERRES_NUM
    };
    // AV1 spec §5.9.4 の式どおりに `FrameWidth` を求める
    Ok((upscaled_width * SUPERRES_NUM + (superres_denom / 2)) / superres_denom)
}

/// `frame_size()` を解析する (AV1 §5.9.5)
fn read_frame_size(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    frame_size_override_flag: bool,
) -> Result<FrameSize> {
    let (width, height) = if frame_size_override_flag {
        (
            reader.read_bits(seq.frame_width_bits_minus_1 + 1)? + 1,
            reader.read_bits(seq.frame_height_bits_minus_1 + 1)? + 1,
        )
    } else {
        (seq.max_frame_width, seq.max_frame_height)
    };
    let upscaled_width = width;
    let frame_width = read_frame_width(reader, seq, upscaled_width)?;
    Ok(FrameSize {
        upscaled_width,
        frame_width,
        frame_height: height,
    })
}

/// `render_size()` を読み飛ばす (AV1 §5.9.6)
fn skip_render_size(reader: &mut BitReader<'_>) -> Result<()> {
    let render_and_frame_size_different = reader.read_bit()? != 0;
    if render_and_frame_size_different {
        let _render_width_minus_1 = reader.read_bits(16)?;
        let _render_height_minus_1 = reader.read_bits(16)?;
    }
    Ok(())
}

/// `frame_size_with_refs()` を解析する (AV1 §5.9.7)
fn read_frame_size_with_refs(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    frame_size_override_flag: bool,
    reference_frames: &[ReferenceFrame; NUM_REF_FRAMES],
    ref_frame_idx: &[usize; REFS_PER_FRAME],
) -> Result<FrameSize> {
    let mut found = None;
    // `found_ref` は先頭から順に読み、最初に立った位置の参照フレームを使う。印が立たない
    // 場合も 7 個ぶん読み切る必要がある
    for slot in ref_frame_idx {
        let found_ref = reader.read_bit()? != 0;
        if found_ref {
            found = reference_frames.get(*slot).copied();
            break;
        }
    }
    match found {
        Some(reference) => {
            // 参照先の寸法が未初期化のままだと `superres_params()` の後半で 0 除算になる
            if reference.upscaled_width == 0 || reference.frame_height == 0 {
                return Err(Error::InvalidBitstream(
                    "the AV1 frame refers to an unknown frame size".to_string(),
                ));
            }
            let upscaled_width = reference.upscaled_width;
            let frame_width = read_frame_width(reader, seq, upscaled_width)?;
            Ok(FrameSize {
                upscaled_width,
                frame_width,
                frame_height: reference.frame_height,
            })
        }
        None => {
            let size = read_frame_size(reader, seq, frame_size_override_flag)?;
            skip_render_size(reader)?;
            Ok(size)
        }
    }
}

/// `set_frame_refs()` を実行する (AV1 §7.8)
///
/// `ref_frame_idx` の添字は `refFrame - LAST_FRAME` である。`LAST_FRAME` は 1 なので、
/// `LAST_FRAME` は 0、`GOLDEN_FRAME` は 3、`BWDREF_FRAME` は 4、`ALTREF2_FRAME` は 5、
/// `ALTREF_FRAME` は 6 になる。
fn set_frame_refs(
    seq: &SequenceHeader,
    reference_frames: &[ReferenceFrame; NUM_REF_FRAMES],
    order_hint: u32,
    last_frame_idx: usize,
    gold_frame_idx: usize,
) -> [usize; REFS_PER_FRAME] {
    // `frame_refs_short_signaling` は `enable_order_hint` が真のときだけ現れるため、
    // `order_hint_bits == 0` では到達しない。それでも 0 ビットシフトで未定義に
    // ならないよう防御する
    let cur_frame_hint = if seq.order_hint_bits == 0 {
        0i64
    } else {
        1i64 << (seq.order_hint_bits - 1)
    };
    let mut shifted = [0i64; NUM_REF_FRAMES];
    for index in 0..NUM_REF_FRAMES {
        shifted[index] = cur_frame_hint
            + get_relative_dist(
                reference_frames[index].order_hint,
                order_hint,
                seq.order_hint_bits,
            );
    }
    let mut used = [false; NUM_REF_FRAMES];
    used[last_frame_idx] = true;
    used[gold_frame_idx] = true;
    let mut refs: [Option<usize>; REFS_PER_FRAME] = [None; REFS_PER_FRAME];
    // LAST_FRAME と GOLDEN_FRAME は読み取った添字をそのまま使う
    refs[LAST_FRAME_INDEX] = Some(last_frame_idx);
    refs[GOLDEN_FRAME_INDEX] = Some(gold_frame_idx);
    // ALTREF_FRAME は後方参照のうち最も遅いフレームにする
    refs[ALTREF_FRAME_INDEX] = find_latest_backward(&shifted, &mut used, cur_frame_hint);
    // BWDREF_FRAME と ALTREF2_FRAME は後方参照のうち最も早いフレームを順に割り当てる
    refs[BWDREF_FRAME_INDEX] = find_earliest_backward(&shifted, &mut used, cur_frame_hint);
    refs[ALTREF2_FRAME_INDEX] = find_earliest_backward(&shifted, &mut used, cur_frame_hint);
    // 残りの参照は前方参照のうち最も遅いフレームを順に割り当てる
    for slot in REF_FRAME_LIST {
        if refs[slot].is_some() {
            continue;
        }
        refs[slot] = find_latest_forward(&shifted, &mut used, cur_frame_hint);
    }
    // 最後に残った参照は最も小さい出力順のフレームにする
    let mut earliest = shifted[0];
    let mut fallback = 0usize;
    for (index, &hint) in shifted.iter().enumerate() {
        if index == 0 || hint < earliest {
            fallback = index;
            earliest = hint;
        }
    }
    let mut result = [fallback; REFS_PER_FRAME];
    for (index, slot) in refs.iter().enumerate() {
        if let Some(slot) = *slot {
            result[index] = slot;
        }
    }
    result
}

/// 後方参照のうち最も遅いフレームを選ぶ
///
/// AV1 spec §7.8 の `find_latest_backward()` に対応する。選んだフレームは `used` に
/// 記録し、次以降の探索から外す。
fn find_latest_backward(
    shifted: &[i64; NUM_REF_FRAMES],
    used: &mut [bool; NUM_REF_FRAMES],
    cur_frame_hint: i64,
) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut latest = 0i64;
    for (index, &hint) in shifted.iter().enumerate() {
        let better = match best {
            None => true,
            Some(_) => hint >= latest,
        };
        if !used[index] && hint >= cur_frame_hint && better {
            best = Some(index);
            latest = hint;
        }
    }
    if let Some(index) = best {
        used[index] = true;
    }
    best
}

/// 後方参照のうち最も早いフレームを選ぶ
///
/// AV1 spec §7.8 の `find_earliest_backward()` に対応する。`BWDREF_FRAME` と
/// `ALTREF2_FRAME` の両方で使う。
fn find_earliest_backward(
    shifted: &[i64; NUM_REF_FRAMES],
    used: &mut [bool; NUM_REF_FRAMES],
    cur_frame_hint: i64,
) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut earliest = 0i64;
    for (index, &hint) in shifted.iter().enumerate() {
        let better = match best {
            None => true,
            Some(_) => hint < earliest,
        };
        if !used[index] && hint >= cur_frame_hint && better {
            best = Some(index);
            earliest = hint;
        }
    }
    if let Some(index) = best {
        used[index] = true;
    }
    best
}

/// 前方参照のうち最も遅いフレームを選ぶ
///
/// AV1 spec §7.8 の `find_latest_forward()` に対応する。
fn find_latest_forward(
    shifted: &[i64; NUM_REF_FRAMES],
    used: &mut [bool; NUM_REF_FRAMES],
    cur_frame_hint: i64,
) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut latest = 0i64;
    for (index, &hint) in shifted.iter().enumerate() {
        let better = match best {
            None => true,
            Some(_) => hint >= latest,
        };
        if !used[index] && hint < cur_frame_hint && better {
            best = Some(index);
            latest = hint;
        }
    }
    if let Some(index) = best {
        used[index] = true;
    }
    best
}

/// `get_relative_dist()` を計算する (AV1 §5.9.3)
fn get_relative_dist(a: u32, b: u32, order_hint_bits: u32) -> i64 {
    if order_hint_bits == 0 {
        return 0;
    }
    let diff = i64::from(a) - i64::from(b);
    let m = 1i64 << (order_hint_bits - 1);
    (diff & (m - 1)) - (diff & m)
}

/// `temporal_point_info()` を読み飛ばす (AV1 §5.9.50)
fn skip_temporal_point_info(reader: &mut BitReader<'_>, seq: &SequenceHeader) -> Result<()> {
    let bits = seq.frame_presentation_time_length_minus_1 + 1;
    let _frame_presentation_time = reader.read_bits(bits)?;
    Ok(())
}

/// `tile_info()` を解析する (AV1 §5.9.15)
fn parse_tile_info(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    frame_width: u32,
    frame_height: u32,
) -> Result<TileInfo> {
    // 参照フレームの寸法が 0 のまま届くと、superblock 数の計算で 0 除算になる。
    // `read_frame_size_with_refs()` でも同じ検査をしているが、ここでも多層防御として
    // 0 を拒否する
    if frame_width == 0 || frame_height == 0 {
        return Err(Error::InvalidBitstream(
            "the AV1 frame refers to an unknown frame size".to_string(),
        ));
    }
    // `compute_image_size()` で superblock 単位の寸法を求める (AV1 §5.9.8)
    let mi_cols = 2 * ((frame_width + 7) >> 3);
    let mi_rows = 2 * ((frame_height + 7) >> 3);
    let sb_shift = if seq.use_128x128_superblock { 5 } else { 4 };
    let sb_cols = if seq.use_128x128_superblock {
        (mi_cols + 31) >> 5
    } else {
        (mi_cols + 15) >> 4
    };
    let sb_rows = if seq.use_128x128_superblock {
        (mi_rows + 31) >> 5
    } else {
        (mi_rows + 15) >> 4
    };
    let sb_size = sb_shift + 2;
    let max_tile_width_sb = MAX_TILE_WIDTH >> sb_size;
    let max_tile_area_sb = MAX_TILE_AREA >> (2 * sb_size);
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_tile_cols = tile_log2(1, sb_cols.min(MAX_TILE_COLS));
    let max_log2_tile_rows = tile_log2(1, sb_rows.min(MAX_TILE_ROWS));
    let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
    let uniform_tile_spacing_flag = reader.read_bit()? != 0;
    let (tile_cols, tile_cols_log2, tile_rows, tile_rows_log2) = if uniform_tile_spacing_flag {
        let mut tile_cols_log2 = min_log2_tile_cols;
        while tile_cols_log2 < max_log2_tile_cols {
            if reader.read_bit()? == 1 {
                tile_cols_log2 += 1;
            } else {
                break;
            }
        }
        let tile_width_sb = (sb_cols + (1 << tile_cols_log2) - 1) >> tile_cols_log2;
        let tile_cols = sb_cols.div_ceil(tile_width_sb);
        let min_log2_tile_rows = min_log2_tiles.saturating_sub(tile_cols_log2);
        let mut tile_rows_log2 = min_log2_tile_rows;
        while tile_rows_log2 < max_log2_tile_rows {
            if reader.read_bit()? == 1 {
                tile_rows_log2 += 1;
            } else {
                break;
            }
        }
        let tile_height_sb = (sb_rows + (1 << tile_rows_log2) - 1) >> tile_rows_log2;
        let tile_rows = sb_rows.div_ceil(tile_height_sb);
        (tile_cols, tile_cols_log2, tile_rows, tile_rows_log2)
    } else {
        let mut widest_tile_sb = 1;
        let mut start_sb = 0;
        let mut tile_cols = 0;
        while start_sb < sb_cols {
            let max_width = (sb_cols - start_sb).min(max_tile_width_sb);
            let width_in_sbs_minus_1 = read_ns(reader, max_width)?;
            let size_sb = width_in_sbs_minus_1 + 1;
            widest_tile_sb = widest_tile_sb.max(size_sb);
            start_sb += size_sb;
            tile_cols += 1;
        }
        let tile_cols_log2 = tile_log2(1, tile_cols);
        let mut max_tile_area_sb = if min_log2_tiles > 0 {
            (sb_rows * sb_cols) >> (min_log2_tiles + 1)
        } else {
            sb_rows * sb_cols
        };
        max_tile_area_sb = max_tile_area_sb.max(1);
        let max_tile_height_sb = (max_tile_area_sb / widest_tile_sb).max(1);
        let mut start_sb = 0;
        let mut tile_rows = 0;
        while start_sb < sb_rows {
            let max_height = (sb_rows - start_sb).min(max_tile_height_sb);
            let height_in_sbs_minus_1 = read_ns(reader, max_height)?;
            start_sb += height_in_sbs_minus_1 + 1;
            tile_rows += 1;
        }
        let tile_rows_log2 = tile_log2(1, tile_rows);
        (tile_cols, tile_cols_log2, tile_rows, tile_rows_log2)
    };
    if tile_cols == 0 || tile_rows == 0 {
        return Err(Error::InvalidBitstream(
            "the AV1 tile_info produced no tiles".to_string(),
        ));
    }
    let tile_size_bytes = if tile_cols_log2 > 0 || tile_rows_log2 > 0 {
        let _context_update_tile_id = reader.read_bits(tile_rows_log2 + tile_cols_log2)?;
        reader.read_bits(2)? + 1
    } else {
        0
    };
    Ok(TileInfo {
        tile_cols,
        tile_rows,
        tile_cols_log2,
        tile_rows_log2,
        tile_size_bytes,
    })
}

/// `tile_log2()` を計算する (AV1 §5.9.16)
fn tile_log2(blk_size: u32, target: u32) -> u32 {
    let mut k = 0;
    while (u64::from(blk_size) << k) < u64::from(target) {
        k += 1;
        if k > 32 {
            break;
        }
    }
    k
}

/// `ns(n)` を読む (AV1 §4.10.7)
fn read_ns(reader: &mut BitReader<'_>, n: u32) -> Result<u32> {
    if n <= 1 {
        return Ok(0);
    }
    let w = 32 - n.leading_zeros();
    // `w == 32` のとき `1u32 << w` がシフト溢れになる。呼び出し元はこれより小さい値しか
    // 渡さないが、公開 API として値を制限していないため防ぐ
    if w >= 32 {
        return Err(Error::InvalidBitstream(format!(
            "the AV1 ns(n) value {n} is out of range"
        )));
    }
    let m = (1u32 << w) - n;
    let v = reader.read_bits(w - 1)?;
    if v < m {
        return Ok(v);
    }
    let extra_bit = reader.read_bits(1)?;
    Ok((v << 1) - m + extra_bit)
}

/// `tile_group_obu()` を解析してタイルの範囲を集める (AV1 §5.11.1)
///
/// `expected_start` はこのフレームで次に現れるべきタイル番号である。`tg_start` がこれと
/// 一致しなければ、タイルが飛ばされたまま clear で配信されることになるためエラーにする。
///
/// 次に期待するタイル番号 (`tg_end + 1`) を返す。`NumTiles` と等しければこのフレームの
/// タイルがすべて揃っている。
fn collect_tiles(
    reader: &mut BitReader<'_>,
    size: usize,
    tile_info: TileInfo,
    base: usize,
    expected_start: u32,
    tiles: &mut Vec<TileRange>,
) -> Result<u32> {
    let num_tiles = tile_info.num_tiles();
    if num_tiles == 0 {
        return Err(Error::InvalidBitstream(
            "the AV1 frame has no tiles".to_string(),
        ));
    }
    let start_bit = reader.position();
    let tile_start_and_end_present_flag = if num_tiles > 1 {
        reader.read_bit()? != 0
    } else {
        false
    };
    let (tg_start, tg_end) = if num_tiles == 1 || !tile_start_and_end_present_flag {
        (0u32, num_tiles - 1)
    } else {
        let tile_bits = tile_info.tile_cols_log2 + tile_info.tile_rows_log2;
        (reader.read_bits(tile_bits)?, reader.read_bits(tile_bits)?)
    };
    if tg_start > tg_end || tg_end >= num_tiles {
        return Err(Error::InvalidBitstream(
            "the AV1 tile group range is invalid".to_string(),
        ));
    }
    if tg_start != expected_start {
        // 飛ばされたタイルは subsample map に現れず clear のまま配信されるため、
        // fail-open を避けてエラーにする
        return Err(Error::InvalidBitstream(format!(
            "the AV1 tile group starts at tile {tg_start}, expected {expected_start}"
        )));
    }
    reader.check_byte_alignment()?;
    let header_bytes = (reader.position() - start_bit) / 8;
    let mut remaining = size.checked_sub(header_bytes).ok_or_else(|| {
        Error::InvalidBitstream("the AV1 tile group header exceeds the payload".to_string())
    })?;
    let mut tile_num = tg_start;
    while tile_num <= tg_end {
        let last_tile = tile_num == tg_end;
        let tile_size = if last_tile {
            remaining
        } else {
            let tile_size_minus_1 = read_little_endian(reader, tile_info.tile_size_bytes)?;
            // `tile_size_minus_1` は u32 の最大値まで取り得るため、usize が 32 ビットの
            // 環境では `as usize + 1` が 0 に wrap する。u64 で計算してから変換する
            let tile_size = usize::try_from(u64::from(tile_size_minus_1) + 1).map_err(|_| {
                Error::InvalidBitstream("the AV1 tile size exceeds the platform limit".to_string())
            })?;
            let consumed = tile_size
                .checked_add(tile_info.tile_size_bytes as usize)
                .ok_or_else(|| {
                    Error::InvalidBitstream("the AV1 tile size overflows".to_string())
                })?;
            remaining = remaining.checked_sub(consumed).ok_or_else(|| {
                Error::InvalidBitstream(
                    "the AV1 tile size exceeds the remaining payload".to_string(),
                )
            })?;
            tile_size
        };
        let offset = reader.position() / 8;
        tiles.push(TileRange {
            start: base + offset,
            size: tile_size,
        });
        reader.skip_bits(tile_size.saturating_mul(8))?;
        tile_num += 1;
    }
    Ok(tg_end + 1)
}

/// `quantization_params()` の解析結果
#[derive(Debug, Clone, Copy, Default)]
struct QuantizationParams {
    /// `base_q_idx`
    base_q_idx: u32,
    /// `DeltaQYDc`
    delta_qy_dc: i32,
    /// `DeltaQUDc`
    delta_qu_dc: i32,
    /// `DeltaQUAc`
    delta_qu_ac: i32,
    /// `DeltaQVDc`
    delta_qv_dc: i32,
    /// `DeltaQVAc`
    delta_qv_ac: i32,
}

/// `quantization_params()` を解析する (AV1 §5.9.12)
fn parse_quantization_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
) -> Result<QuantizationParams> {
    let base_q_idx = reader.read_bits(8)?;
    let delta_qy_dc = read_delta_q(reader)?;
    let mut params = QuantizationParams {
        base_q_idx,
        delta_qy_dc,
        ..Default::default()
    };
    if seq.num_planes > 1 {
        let diff_uv_delta = if seq.separate_uv_delta_q {
            reader.read_bit()? != 0
        } else {
            false
        };
        params.delta_qu_dc = read_delta_q(reader)?;
        params.delta_qu_ac = read_delta_q(reader)?;
        if diff_uv_delta {
            params.delta_qv_dc = read_delta_q(reader)?;
            params.delta_qv_ac = read_delta_q(reader)?;
        } else {
            params.delta_qv_dc = params.delta_qu_dc;
            params.delta_qv_ac = params.delta_qu_ac;
        }
    }
    let using_qmatrix = reader.read_bit()? != 0;
    if using_qmatrix {
        let _qm_y = reader.read_bits(4)?;
        let _qm_u = reader.read_bits(4)?;
        // AV1 §5.9.12: `qm_v` は `!separate_uv_delta_q` のときだけ現れる。
        // `separate_uv_delta_q` が真なら V は U と同じ量子化行列を使うため読まない
        if !seq.separate_uv_delta_q {
            let _qm_v = reader.read_bits(4)?;
        }
    }
    Ok(params)
}

/// `delta_q()` を読む (AV1 §5.9.13)
fn read_delta_q(reader: &mut BitReader<'_>) -> Result<i32> {
    let delta_coded = reader.read_bit()? != 0;
    if !delta_coded {
        return Ok(0);
    }
    read_su(reader, 1 + 6)
}

/// `su(n)` を読む (AV1 §4.10.6)
///
/// `su(n)` は n ビットの 2 の補数 1 個である (`dav1d_get_sbits(gb, n)` と同じ)。符号ビットを
/// 別に読むと、`delta_q` や `segmentation_params()` の符号付き feature を読むたびに
/// ビット位置が 1 ビットずれる。
///
/// # Errors
///
/// `bits` が 0 または 32 以上の場合、ビットストリームが途中で切れている場合にエラーになる。
/// 32 ビット以上を受け付けると 2 の補数の計算でシフトが壊れるため、呼び出し元の誤りとして
/// 扱う。
fn read_su(reader: &mut BitReader<'_>, bits: u32) -> Result<i32> {
    if bits == 0 || bits >= 32 {
        return Err(Error::InvalidBitstream(format!(
            "the AV1 su(n) bit width {bits} is out of range"
        )));
    }
    let value = i64::from(reader.read_bits(bits)?);
    // 最上位ビットが 1 なら 2 の補数として負に解釈する
    let value = if value & (1i64 << (bits - 1)) != 0 {
        value - (1i64 << bits)
    } else {
        value
    };
    // `bits` は 32 未満に限っているため、値は i32 の範囲に収まる
    i32::try_from(value).map_err(|_| {
        Error::InvalidBitstream(format!("the AV1 su(n) value {value} is out of range"))
    })
}

/// `segmentation_params()` のうち `feature_enabled` だけを保持する
#[derive(Debug, Clone, Copy, Default)]
struct SegmentationParams {
    /// `segmentation_enabled`
    enabled: bool,
    /// `feature_enabled[segment][level]` のうち、量子化に影響する `SEG_LVL_ALT_Q`
    alt_q_enabled: [bool; MAX_SEGMENTS],
    /// `FeatureData[segment][SEG_LVL_ALT_Q]`
    alt_q: [i32; MAX_SEGMENTS],
}

/// `segmentation_params()` を解析する (AV1 §5.9.14)
fn parse_segmentation_params(
    reader: &mut BitReader<'_>,
    primary_ref_frame: u32,
) -> Result<SegmentationParams> {
    let enabled = reader.read_bit()? != 0;
    let mut params = SegmentationParams {
        enabled,
        ..Default::default()
    };
    if !enabled {
        return Ok(params);
    }
    // AV1 spec §5.9.14: `primary_ref_frame == PRIMARY_REF_NONE` のときは
    // `segmentation_update_map = 1`、`segmentation_temporal_update = 0`、
    // `segmentation_update_data = 1` として扱い、ビットを読まない
    let segmentation_update_data = if primary_ref_frame == PRIMARY_REF_NONE {
        true
    } else {
        // `segmentation_update_map == 1` のときだけ `segmentation_temporal_update` が
        // 1 ビット現れる
        let segmentation_update_map = reader.read_bit()? != 0;
        if segmentation_update_map {
            // `segmentation_temporal_update` は値を使わないが、ビット位置を進めるために
            // 読む必要がある
            let _segmentation_temporal_update = reader.read_bit()?;
        }
        reader.read_bit()? != 0
    };
    if segmentation_update_data {
        for segment in 0..MAX_SEGMENTS {
            for level in 0..SEG_LVL_MAX {
                let feature_enabled = reader.read_bit()? != 0;
                if !feature_enabled {
                    continue;
                }
                let value = if SEGMENTATION_FEATURE_SIGNED[level] {
                    read_su(reader, 1 + SEGMENTATION_FEATURE_BITS[level])?
                } else {
                    i32::try_from(reader.read_bits(SEGMENTATION_FEATURE_BITS[level])?)
                        .unwrap_or(i32::MAX)
                };
                let limit = SEGMENTATION_FEATURE_MAX[level];
                let clipped = value.clamp(-limit, limit);
                if level == SEG_LVL_ALT_Q {
                    params.alt_q_enabled[segment] = true;
                    params.alt_q[segment] = clipped;
                }
            }
        }
    }
    Ok(params)
}

/// `get_qindex()` を計算する (AV1 §7.12.2)
fn get_qindex(
    ignore_delta_q: bool,
    quantization: &QuantizationParams,
    segmentation: &SegmentationParams,
    segment_id: usize,
) -> i32 {
    let mut qindex = i32::try_from(quantization.base_q_idx).unwrap_or(i32::MAX);
    if segmentation.enabled && segmentation.alt_q_enabled[segment_id] {
        qindex += segmentation.alt_q[segment_id];
    }
    if ignore_delta_q {
        qindex = qindex.clamp(0, 255);
    }
    qindex
}

/// `CodedLossless` を計算する (AV1 §5.9.2)
fn compute_coded_lossless(
    quantization: &QuantizationParams,
    segmentation: &SegmentationParams,
) -> bool {
    for segment_id in 0..MAX_SEGMENTS {
        let qindex = get_qindex(true, quantization, segmentation, segment_id);
        let lossless = qindex == 0
            && quantization.delta_qy_dc == 0
            && quantization.delta_qu_ac == 0
            && quantization.delta_qu_dc == 0
            && quantization.delta_qv_ac == 0
            && quantization.delta_qv_dc == 0;
        if !lossless {
            return false;
        }
    }
    true
}

/// `delta_q_params()` を読む (AV1 §5.9.17)
fn skip_delta_q_params(reader: &mut BitReader<'_>, base_q_idx: u32) -> Result<bool> {
    if base_q_idx == 0 {
        return Ok(false);
    }
    let delta_q_present = reader.read_bit()? != 0;
    if delta_q_present {
        let _delta_q_res = reader.read_bits(2)?;
    }
    Ok(delta_q_present)
}

/// `delta_lf_params()` を読む (AV1 §5.9.18)
fn skip_delta_lf_params(
    reader: &mut BitReader<'_>,
    delta_q_present: bool,
    allow_intrabc: bool,
) -> Result<()> {
    if !delta_q_present {
        return Ok(());
    }
    let delta_lf_present = if allow_intrabc {
        false
    } else {
        reader.read_bit()? != 0
    };
    if delta_lf_present {
        let _delta_lf_res = reader.read_bits(2)?;
        let _delta_lf_multi = reader.read_bit()?;
    }
    Ok(())
}

/// `loop_filter_params()` を読む (AV1 §5.9.11)
fn parse_loop_filter_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    coded_lossless: bool,
    allow_intrabc: bool,
) -> Result<()> {
    if coded_lossless || allow_intrabc {
        return Ok(());
    }
    let loop_filter_level_0 = reader.read_bits(6)?;
    let loop_filter_level_1 = reader.read_bits(6)?;
    if seq.num_planes > 1 && (loop_filter_level_0 != 0 || loop_filter_level_1 != 0) {
        let _loop_filter_level_2 = reader.read_bits(6)?;
        let _loop_filter_level_3 = reader.read_bits(6)?;
    }
    let _loop_filter_sharpness = reader.read_bits(3)?;
    let loop_filter_delta_enabled = reader.read_bit()? != 0;
    if !loop_filter_delta_enabled {
        return Ok(());
    }
    let loop_filter_delta_update = reader.read_bit()? != 0;
    if !loop_filter_delta_update {
        return Ok(());
    }
    for _ in 0..TOTAL_REFS_PER_FRAME {
        let update_ref_delta = reader.read_bit()? != 0;
        if update_ref_delta {
            read_su(reader, 1 + 6)?;
        }
    }
    for _ in 0..2 {
        let update_mode_delta = reader.read_bit()? != 0;
        if update_mode_delta {
            read_su(reader, 1 + 6)?;
        }
    }
    Ok(())
}

/// `cdef_params()` を読む (AV1 §5.9.19)
fn parse_cdef_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    coded_lossless: bool,
    allow_intrabc: bool,
) -> Result<()> {
    if coded_lossless || allow_intrabc || !seq.enable_cdef {
        return Ok(());
    }
    let _cdef_damping_minus_3 = reader.read_bits(2)?;
    let cdef_bits = reader.read_bits(2)?;
    for _ in 0..(1u32 << cdef_bits) {
        let _cdef_y_pri_strength = reader.read_bits(4)?;
        let _cdef_y_sec_strength = reader.read_bits(2)?;
        if seq.num_planes > 1 {
            let _cdef_uv_pri_strength = reader.read_bits(4)?;
            let _cdef_uv_sec_strength = reader.read_bits(2)?;
        }
    }
    Ok(())
}

/// `lr_params()` を読む (AV1 §5.9.20)
fn parse_lr_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    all_lossless: bool,
    allow_intrabc: bool,
) -> Result<()> {
    if all_lossless || allow_intrabc || !seq.enable_restoration {
        return Ok(());
    }
    /// `Remap_Lr_Type`
    const REMAP_LR_TYPE: [u32; 4] = [0, 3, 1, 2];
    /// `RESTORE_NONE`
    const RESTORE_NONE: u32 = 0;
    let mut uses_lr = false;
    let mut uses_chroma_lr = false;
    for plane in 0..seq.num_planes {
        let lr_type = reader.read_bits(2)?;
        let frame_restoration_type = REMAP_LR_TYPE[(lr_type & 3) as usize];
        if frame_restoration_type != RESTORE_NONE {
            uses_lr = true;
            if plane > 0 {
                uses_chroma_lr = true;
            }
        }
    }
    if !uses_lr {
        return Ok(());
    }
    if seq.use_128x128_superblock {
        let _lr_unit_shift = reader.read_bit()?;
    } else {
        let lr_unit_shift = reader.read_bit()? != 0;
        if lr_unit_shift {
            let _lr_unit_extra_shift = reader.read_bit()?;
        }
    }
    if seq.subsampling_x == 1 && seq.subsampling_y == 1 && uses_chroma_lr {
        let _lr_uv_shift = reader.read_bit()?;
    }
    Ok(())
}

/// `read_tx_mode()` を読む (AV1 §5.9.21)
fn skip_tx_mode(reader: &mut BitReader<'_>, coded_lossless: bool) -> Result<()> {
    if !coded_lossless {
        let _tx_mode_select = reader.read_bit()?;
    }
    Ok(())
}

/// `frame_reference_mode()` を読む (AV1 §5.9.23)
fn parse_frame_reference_mode(reader: &mut BitReader<'_>, frame_is_intra: bool) -> Result<bool> {
    if frame_is_intra {
        return Ok(false);
    }
    Ok(reader.read_bit()? != 0)
}

/// `skip_mode_params()` を読む (AV1 §5.9.22)
fn skip_skip_mode_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    frame_is_intra: bool,
    reference_select: bool,
    order_hint: u32,
    ref_frame_idx: &[usize; REFS_PER_FRAME],
    reference_frames: &[ReferenceFrame; NUM_REF_FRAMES],
) -> Result<()> {
    let skip_mode_allowed = if frame_is_intra || !reference_select || !seq.enable_order_hint {
        false
    } else {
        let ref_hint = |index: usize| -> u32 {
            reference_frames
                .get(ref_frame_idx[index])
                .copied()
                .unwrap_or_default()
                .order_hint
        };
        let mut forward_idx: i32 = -1;
        let mut forward_hint = 0u32;
        let mut backward_idx: i32 = -1;
        for index in 0..REFS_PER_FRAME {
            let hint = ref_hint(index);
            let distance = get_relative_dist(hint, order_hint, seq.order_hint_bits);
            if distance < 0 {
                if forward_idx < 0 || get_relative_dist(hint, forward_hint, seq.order_hint_bits) > 0
                {
                    forward_idx = index as i32;
                    forward_hint = hint;
                }
            } else if distance > 0 && backward_idx < 0 {
                backward_idx = index as i32;
            }
        }
        if forward_idx < 0 {
            false
        } else if backward_idx >= 0 {
            true
        } else {
            let mut second_forward_idx = -1;
            for index in 0..REFS_PER_FRAME {
                let hint = ref_hint(index);
                if get_relative_dist(hint, forward_hint, seq.order_hint_bits) < 0 {
                    second_forward_idx = index as i32;
                }
            }
            second_forward_idx >= 0
        }
    };
    if skip_mode_allowed {
        let _skip_mode_present = reader.read_bit()?;
    }
    Ok(())
}

/// `global_motion_params()` を読む (AV1 §5.9.24)
fn skip_global_motion_params(
    reader: &mut BitReader<'_>,
    frame_is_intra: bool,
    allow_high_precision_mv: bool,
) -> Result<()> {
    if frame_is_intra {
        return Ok(());
    }
    for _ in 0..REFS_PER_FRAME {
        let is_global = reader.read_bit()? != 0;
        let gm_type = if is_global {
            let is_rot_zoom = reader.read_bit()? != 0;
            if is_rot_zoom {
                GM_TYPE_ROTZOOM
            } else {
                let is_translation = reader.read_bit()? != 0;
                if is_translation {
                    GM_TYPE_TRANSLATION
                } else {
                    GM_TYPE_AFFINE
                }
            }
        } else {
            GM_TYPE_IDENTITY
        };
        if gm_type >= GM_TYPE_ROTZOOM {
            skip_global_param(reader, gm_type, 2, allow_high_precision_mv)?;
            skip_global_param(reader, gm_type, 3, allow_high_precision_mv)?;
            if gm_type == GM_TYPE_AFFINE {
                skip_global_param(reader, gm_type, 4, allow_high_precision_mv)?;
                skip_global_param(reader, gm_type, 5, allow_high_precision_mv)?;
            }
        }
        if gm_type >= GM_TYPE_TRANSLATION {
            skip_global_param(reader, gm_type, 0, allow_high_precision_mv)?;
            skip_global_param(reader, gm_type, 1, allow_high_precision_mv)?;
        }
    }
    Ok(())
}

/// `global_param()` を読む (AV1 §5.9.25)
fn skip_global_param(
    reader: &mut BitReader<'_>,
    gm_type: u32,
    index: usize,
    allow_high_precision_mv: bool,
) -> Result<()> {
    let abs_bits = if index < 2 {
        if gm_type == GM_TYPE_TRANSLATION {
            GM_ABS_TRANS_ONLY_BITS - u32::from(!allow_high_precision_mv)
        } else {
            GM_ABS_TRANS_BITS
        }
    } else {
        GM_ABS_ALPHA_BITS
    };
    let mx = 1i64 << abs_bits;
    skip_decode_signed_subexp_with_ref(reader, -mx, mx + 1)
}

/// `decode_signed_subexp_with_ref()` を読む (AV1 §5.9.26)
fn skip_decode_signed_subexp_with_ref(
    reader: &mut BitReader<'_>,
    low: i64,
    high: i64,
) -> Result<()> {
    skip_decode_subexp(reader, high - low)
}

/// `decode_subexp()` を読む (AV1 §5.9.28)
fn skip_decode_subexp(reader: &mut BitReader<'_>, num_syms: i64) -> Result<()> {
    let mut index = 0i64;
    let mut mk = 0i64;
    let k = 3i64;
    loop {
        let b2 = if index > 0 { k + index - 1 } else { k };
        let a = 1i64 << b2;
        if num_syms <= mk + 3 * a {
            let n = num_syms - mk;
            if n > i64::from(u32::MAX) {
                return Err(Error::InvalidBitstream(
                    "the AV1 subexp symbol count exceeds u32".to_string(),
                ));
            }
            read_ns(reader, n as u32)?;
            return Ok(());
        }
        let subexp_more_bits = reader.read_bit()? != 0;
        if subexp_more_bits {
            index += 1;
            mk += a;
        } else {
            let b2 = u32::try_from(b2).map_err(|_| {
                Error::InvalidBitstream("the AV1 subexp bit count is negative".to_string())
            })?;
            reader.skip_bits(b2 as usize)?;
            return Ok(());
        }
    }
}

/// `film_grain_params()` を読む (AV1 §5.9.30)
fn skip_film_grain_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    show_frame: bool,
    showable_frame: bool,
    frame_type: u32,
) -> Result<()> {
    /// `INTER_FRAME`
    const FRAME_TYPE_INTER: u32 = 1;
    if !seq.film_grain_params_present || (!show_frame && !showable_frame) {
        return Ok(());
    }
    let apply_grain = reader.read_bit()? != 0;
    if !apply_grain {
        return Ok(());
    }
    let _grain_seed = reader.read_bits(16)?;
    let mut update_grain = true;
    if frame_type == FRAME_TYPE_INTER {
        update_grain = reader.read_bit()? != 0;
    }
    if !update_grain {
        let _film_grain_params_ref_idx = reader.read_bits(3)?;
        return Ok(());
    }
    let num_y_points = reader.read_bits(4)?;
    reader.skip_bits((8 + 8) * num_y_points as usize)?;
    let chroma_scaling_from_luma = if seq.mono_chrome {
        false
    } else {
        reader.read_bit()? != 0
    };
    let (num_cb_points, num_cr_points) = if seq.mono_chrome
        || chroma_scaling_from_luma
        || (seq.subsampling_x == 1 && seq.subsampling_y == 1 && num_y_points == 0)
    {
        (0, 0)
    } else {
        let num_cb_points = reader.read_bits(4)?;
        reader.skip_bits((8 + 8) * num_cb_points as usize)?;
        let num_cr_points = reader.read_bits(4)?;
        reader.skip_bits((8 + 8) * num_cr_points as usize)?;
        (num_cb_points, num_cr_points)
    };
    let _grain_scaling_minus_8 = reader.read_bits(2)?;
    let ar_coeff_lag = reader.read_bits(2)?;
    let num_pos_luma = 2 * ar_coeff_lag * (ar_coeff_lag + 1);
    let num_pos_chroma = if num_y_points > 0 {
        reader.skip_bits(8 * num_pos_luma as usize)?;
        num_pos_luma + 1
    } else {
        num_pos_luma
    };
    if chroma_scaling_from_luma || num_cb_points > 0 {
        reader.skip_bits(8 * num_pos_chroma as usize)?;
    }
    if chroma_scaling_from_luma || num_cr_points > 0 {
        reader.skip_bits(8 * num_pos_chroma as usize)?;
    }
    let _ar_coeff_shift_minus_6 = reader.read_bits(2)?;
    let _grain_scale_shift = reader.read_bits(2)?;
    if num_cb_points > 0 {
        let _cb_mult = reader.read_bits(8)?;
        let _cb_luma_mult = reader.read_bits(8)?;
        let _cb_offset = reader.read_bits(9)?;
    }
    if num_cr_points > 0 {
        let _cr_mult = reader.read_bits(8)?;
        let _cr_luma_mult = reader.read_bits(8)?;
        let _cr_offset = reader.read_bits(9)?;
    }
    let _overlap_flag = reader.read_bit()?;
    let _clip_to_restricted_range = reader.read_bit()?;
    Ok(())
}

/// `le(n)` を読む (AV1 §4.10.4)
fn read_little_endian(reader: &mut BitReader<'_>, bytes: u32) -> Result<u32> {
    if !(1..=4).contains(&bytes) {
        return Err(Error::InvalidBitstream(format!(
            "the AV1 le() field must be 1..=4 bytes, got {bytes}"
        )));
    }
    let mut value = 0u32;
    for index in 0..bytes {
        value |= reader.read_bits(8)? << (index * 8);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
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
}
