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
//! サンプル内の OBU を走査し、uncompressed frame header を `tile_info` まで解析して各タイル
//! のバイト範囲を求める。`tile_info` は `quantization_params` より前に現れるため、量子化・
//! セグメンテーション・ループフィルタなどの解析は不要である。
//!
//! 参照した仕様は次のとおり。
//!
//! - AV1 Bitstream & Decoding Process Specification (<https://aomediacodec.github.io/av1-spec/>)
//! - AV1 Codec ISO Media File Format Binding v1.3.0
//!   (<https://aomediacodec.github.io/av1-isobmff/>)

use shiguredo_mp4::boxes::Subsample;

use crate::bit::BitReader;
use crate::error::{Error, Result};
use crate::subsample::SubsampleBuilder;

/// AES のブロック長
///
/// AV1 binding §4.1 は cenc の `BytesOfProtectedData` を 16 バイトの倍数に限る。
const AES_BLOCK_SIZE: usize = 16;

/// AV1 spec §6.2.2 の `obu_type`
const OBU_TYPE_SEQUENCE_HEADER: u8 = 1;
const OBU_TYPE_TEMPORAL_DELIMITER: u8 = 2;
const OBU_TYPE_FRAME_HEADER: u8 = 3;
const OBU_TYPE_TILE_GROUP: u8 = 4;
const OBU_TYPE_FRAME: u8 = 6;
const OBU_TYPE_REDUNDANT_FRAME_HEADER: u8 = 7;

/// AV1 spec §5.9.2 の `KEY_FRAME`
const FRAME_TYPE_KEY: u32 = 0;

/// AV1 spec §5.9.2 の `SWITCH_FRAME`
const FRAME_TYPE_SWITCH: u32 = 3;

/// AV1 spec §5.9.2 の `NUM_REF_FRAMES`
const NUM_REF_FRAMES: usize = 8;

/// AV1 spec §5.9.2 の `REFS_PER_FRAME`
const REFS_PER_FRAME: usize = 7;

/// AV1 spec §6.4.2 の `SELECT_SCREEN_CONTENT_TOOLS`
const SELECT_SCREEN_CONTENT_TOOLS: u32 = 2;

/// AV1 spec §6.4.2 の `SELECT_INTEGER_MV`
const SELECT_INTEGER_MV: u32 = 2;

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
    /// protected の合計は、必ず `sample.len()` と一致する。
    ///
    /// # Errors
    ///
    /// OBU の走査に失敗した場合、Sequence Header が無い場合、frame header の解析に失敗した
    /// 場合、タイル境界がサンプルの範囲を超える場合にエラーになる。
    pub fn subsamples(&mut self, sample: &[u8]) -> Result<Vec<Subsample>> {
        let tiles = self.tile_ranges(sample)?;
        build_subsamples(sample.len(), &tiles)
    }

    /// サンプル内の各タイルのバイト範囲を返す
    fn tile_ranges(&mut self, sample: &[u8]) -> Result<Vec<TileRange>> {
        let mut pending_tile_info: Option<TileInfo> = None;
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
                        &sequence_header,
                        &self.reference_frames,
                    )?;
                    self.seen_frame_header = !parsed.show_existing_frame;
                    pending_tile_info = parsed.tile_info;
                }
                OBU_TYPE_FRAME => {
                    let sequence_header = self.require_sequence_header()?;
                    let mut reader = BitReader::new(payload);
                    let parsed = parse_uncompressed_header(
                        &mut reader,
                        &sequence_header,
                        &self.reference_frames,
                    )?;
                    let Some(tile_info) = parsed.tile_info else {
                        // show_existing_frame はタイルデータを持たない
                        self.seen_frame_header = false;
                        pending_tile_info = None;
                        position = payload_end;
                        continue;
                    };
                    // `frame_obu()` は frame_header_obu の後に byte_alignment を置く (§5.10)
                    reader.check_byte_alignment()?;
                    let header_bytes = reader.position() / 8;
                    let tile_payload = &payload[header_bytes..];
                    let mut tile_reader = BitReader::new(tile_payload);
                    collect_tiles(
                        &mut tile_reader,
                        tile_payload.len(),
                        tile_info,
                        payload_start + header_bytes,
                        &mut tiles,
                    )?;
                    self.finish_frame(&parsed);
                    self.seen_frame_header = false;
                    pending_tile_info = Some(tile_info);
                }
                OBU_TYPE_TILE_GROUP => {
                    let tile_info = pending_tile_info.ok_or_else(|| {
                        Error::InvalidBitstream(
                            "the AV1 tile group OBU has no preceding frame header".to_string(),
                        )
                    })?;
                    let mut reader = BitReader::new(payload);
                    collect_tiles(
                        &mut reader,
                        payload.len(),
                        tile_info,
                        payload_start,
                        &mut tiles,
                    )?;
                }
                OBU_TYPE_TEMPORAL_DELIMITER => {
                    self.seen_frame_header = false;
                }
                _ => {}
            }
            position = payload_end;
        }
        Ok(tiles)
    }

    /// Sequence Header が解析済みであることを確かめる
    fn require_sequence_header(&self) -> Result<SequenceHeader> {
        self.sequence_header.clone().ok_or_else(|| {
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
        let Some(refresh_frame_flags) = parsed.refresh_frame_flags else {
            return;
        };
        for index in 0..NUM_REF_FRAMES {
            if (refresh_frame_flags >> index) & 1 == 1 {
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
    /// `refresh_frame_flags`。`show_existing_frame` のときは `None`
    refresh_frame_flags: Option<u32>,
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
        let obu_type = (first >> 3) & 0x0f;
        let extension = (first >> 2) & 1 == 1;
        let has_size = (first >> 1) & 1 == 1;
        let mut offset = 1usize;
        if extension {
            if input.get(offset).is_none() {
                return Err(Error::InvalidBitstream(
                    "the OBU extension header is missing".to_string(),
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
    /// `operating_points_cnt_minus_1`
    operating_points_cnt_minus_1: u32,
    /// `operating_point_idc`
    operating_point_idc: [u32; 32],
    /// `decoder_model_present_for_this_op`
    decoder_model_present_for_this_op: [bool; 32],
    /// `buffer_removal_time_length_minus_1`
    buffer_removal_time_length_minus_1: u32,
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
                header.buffer_removal_time_length_minus_1 = reader.read_bits(5)?;
                let _num_units_in_decoding_tick = reader.read_bits(32)?;
                let _buffer_removal_time_length_minus_1 = reader.read_bits(5)?;
                header.frame_presentation_time_length_minus_1 = reader.read_bits(5)?;
            }
        }
        let initial_display_delay_present_flag = reader.read_bit()? != 0;
        header.operating_points_cnt_minus_1 = reader.read_bits(5)?;
        let count = header.operating_points_cnt_minus_1 as usize + 1;
        if count > 32 {
            return Err(Error::InvalidBitstream(
                "the AV1 operating point count exceeds 32".to_string(),
            ));
        }
        for index in 0..count {
            header.operating_point_idc[index] = reader.read_bits(12)?;
            let seq_level_idx = reader.read_bits(5)?;
            if seq_level_idx > 7 {
                let _seq_tier = reader.read_bit()?;
            }
            if header.decoder_model_info_present_flag {
                let present = reader.read_bit()? != 0;
                header.decoder_model_present_for_this_op[index] = present;
                if present {
                    let bits = header.buffer_removal_time_length_minus_1 + 1;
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
    skip_color_config(&mut reader, seq_profile, &mut header)?;
    header.film_grain_params_present = reader.read_bit()? != 0;
    Ok(header)
}

/// `uvlc()` を読み飛ばす (AV1 §4.10.3)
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
    if leading_zeros > 0 {
        reader.skip_bits(leading_zeros as usize)?;
    }
    Ok(())
}

/// `color_config()` を読み飛ばす (AV1 §5.5.2)
///
/// `separate_uv_delta_q` と `NumPlanes` は `quantization_params()` と `cdef_params()` の
/// ビット数に影響するため、`header` へ書き戻す。
fn skip_color_config(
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
            if header.subsampling_y == 1 {
                let _chroma_sample_position = reader.read_bits(2)?;
            }
        } else {
            header.subsampling_y = 0;
        }
    } else {
        header.subsampling_x = 1;
        header.subsampling_y = 0;
    }
    if header.subsampling_x == 1 && header.subsampling_y == 1 {
        let _chroma_sample_position = reader.read_bits(2)?;
    }
    header.separate_uv_delta_q = reader.read_bit()? != 0;
    Ok(())
}

/// `uncompressed_header()` を `tile_info` まで解析する (AV1 §5.9.2)
///
/// `tile_info` より後はタイル境界に影響しないため読まない。
fn parse_uncompressed_header(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    reference_frames: &[ReferenceFrame; NUM_REF_FRAMES],
) -> Result<ParsedHeader> {
    /// AV1 spec §5.9.2 の `PRIMARY_REF_NONE`
    const PRIMARY_REF_NONE: u32 = 7;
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
            if reference.frame_type == FRAME_TYPE_KEY {
                refresh = all_frames;
            }
            return Ok(ParsedHeader {
                tile_info: None,
                show_existing_frame: true,
                refresh_frame_flags: Some(refresh),
                frame_type: reference.frame_type,
                show_frame: true,
                upscaled_width: reference.upscaled_width,
                frame_width: reference.frame_width,
                frame_height: reference.frame_height,
                order_hint: reference.order_hint,
            });
        }
        frame_type = reader.read_bits(2)?;
        frame_is_intra = frame_type == FRAME_TYPE_KEY
            || frame_type == 2 /* INTRA_ONLY_FRAME */;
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
    let refresh_frame_flags = Some(refresh);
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
        // read_interpolation_filter()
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
    let coded_lossless = parse_post_tile_info(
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
    let _ = coded_lossless;
    Ok(ParsedHeader {
        tile_info: Some(tile_info),
        show_existing_frame: false,
        refresh_frame_flags,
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
/// `CodedLossless` を返す。
fn parse_post_tile_info(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    input: PostTileInfoInput,
) -> Result<bool> {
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
    Ok(coded_lossless)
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
    // superres_params()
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
    let upscaled_width = width;
    let frame_width = (upscaled_width * SUPERRES_NUM + (superres_denom / 2)) / superres_denom;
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
            let upscaled_width = reference.upscaled_width;
            let frame_width =
                (upscaled_width * SUPERRES_NUM + (superres_denom / 2)) / superres_denom;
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
fn set_frame_refs(
    seq: &SequenceHeader,
    reference_frames: &[ReferenceFrame; NUM_REF_FRAMES],
    order_hint: u32,
    last_frame_idx: usize,
    gold_frame_idx: usize,
) -> [usize; REFS_PER_FRAME] {
    if !seq.enable_order_hint || seq.order_hint_bits == 0 {
        // `get_relative_dist` は常に 0 を返すため、後段の解決に任せる
        let mut refs = [last_frame_idx; REFS_PER_FRAME];
        refs[1] = gold_frame_idx;
        return refs;
    }
    let cur_frame_hint = 1i64 << (seq.order_hint_bits - 1);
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
    let mut refs = [-1i64; REFS_PER_FRAME];
    // LAST_FRAME と GOLDEN_FRAME
    refs[0] = last_frame_idx as i64;
    refs[1] = gold_frame_idx as i64;
    // ALTREF_FRAME (find_latest_backward)
    let mut latest = 0i64;
    let mut best = -1i64;
    for index in 0..NUM_REF_FRAMES {
        let hint = shifted[index];
        if !used[index] && hint >= cur_frame_hint && (best < 0 || hint >= latest) {
            best = index as i64;
            latest = hint;
        }
    }
    if best >= 0 {
        refs[4] = best;
        used[best as usize] = true;
    }
    // BWDREF_FRAME (find_earliest_backward)
    let mut earliest = 0i64;
    let mut best = -1i64;
    for index in 0..NUM_REF_FRAMES {
        let hint = shifted[index];
        if !used[index] && hint >= cur_frame_hint && (best < 0 || hint < earliest) {
            best = index as i64;
            earliest = hint;
        }
    }
    if best >= 0 {
        refs[2] = best;
        used[best as usize] = true;
    }
    // ALTREF2_FRAME (find_earliest_backward)
    let mut earliest = 0i64;
    let mut best = -1i64;
    for index in 0..NUM_REF_FRAMES {
        let hint = shifted[index];
        if !used[index] && hint >= cur_frame_hint && (best < 0 || hint < earliest) {
            best = index as i64;
            earliest = hint;
        }
    }
    if best >= 0 {
        refs[3] = best;
        used[best as usize] = true;
    }
    // 残りの前方参照 (find_latest_forward)
    const REF_FRAME_LIST: [usize; REFS_PER_FRAME - 2] = [2, 3, 4, 6, 5];
    for slot in REF_FRAME_LIST {
        if refs[slot] >= 0 {
            continue;
        }
        let mut latest = 0i64;
        let mut best = -1i64;
        for index in 0..NUM_REF_FRAMES {
            let hint = shifted[index];
            if !used[index] && hint < cur_frame_hint && (best < 0 || hint >= latest) {
                best = index as i64;
                latest = hint;
            }
        }
        if best >= 0 {
            refs[slot] = best;
            used[best as usize] = true;
        }
    }
    // 最後に残った参照は最も小さい出力順のフレームにする
    let mut earliest = 0i64;
    let mut fallback = 0i64;
    for (index, &hint) in shifted.iter().enumerate() {
        if index == 0 || hint < earliest {
            fallback = index as i64;
            earliest = hint;
        }
    }
    let mut result = [0usize; REFS_PER_FRAME];
    for index in 0..REFS_PER_FRAME {
        result[index] = if refs[index] < 0 {
            fallback as usize
        } else {
            refs[index] as usize
        };
    }
    result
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
    // compute_image_size() (AV1 §5.9.8)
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
    let m = (1u32 << w) - n;
    let v = reader.read_bits(w - 1)?;
    if v < m {
        return Ok(v);
    }
    let extra_bit = reader.read_bits(1)?;
    Ok((v << 1) - m + extra_bit)
}

/// `tile_group_obu()` を解析してタイルの範囲を集める (AV1 §5.11.1)
fn collect_tiles(
    reader: &mut BitReader<'_>,
    size: usize,
    tile_info: TileInfo,
    base: usize,
    tiles: &mut Vec<TileRange>,
) -> Result<()> {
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
            let tile_size = tile_size_minus_1 as usize + 1;
            let consumed = tile_size + tile_info.tile_size_bytes as usize;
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
    Ok(())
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
        if seq.separate_uv_delta_q {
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
fn read_su(reader: &mut BitReader<'_>, bits: u32) -> Result<i32> {
    let value = reader.read_bits(bits)?;
    let sign = reader.read_bit()?;
    let value = i32::try_from(value).unwrap_or(i32::MAX);
    if sign == 1 { Ok(-value) } else { Ok(value) }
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

/// `MAX_SEGMENTS`
const MAX_SEGMENTS: usize = 8;

/// `SEG_LVL_MAX`
const SEG_LVL_MAX: usize = 8;

/// `SEG_LVL_ALT_Q`
const SEG_LVL_ALT_Q: usize = 0;

/// `PRIMARY_REF_NONE`
const PRIMARY_REF_NONE: u32 = 7;

/// `MAX_LOOP_FILTER`
const MAX_LOOP_FILTER: i32 = 63;

/// `Segmentation_Feature_Bits`
const SEGMENTATION_FEATURE_BITS: [u32; SEG_LVL_MAX] = [8, 6, 6, 6, 6, 3, 0, 0];

/// `Segmentation_Feature_Signed`
const SEGMENTATION_FEATURE_SIGNED: [bool; SEG_LVL_MAX] =
    [true, true, true, true, true, false, false, false];

/// `Segmentation_Feature_Max`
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
    let segmentation_update_data = if primary_ref_frame == PRIMARY_REF_NONE {
        true
    } else {
        let _segmentation_update_map = reader.read_bit()?;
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

/// `TOTAL_REFS_PER_FRAME`
const TOTAL_REFS_PER_FRAME: usize = 8;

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
    /// `IDENTITY`
    const GM_TYPE_IDENTITY: u32 = 0;
    /// `TRANSLATION`
    const GM_TYPE_TRANSLATION: u32 = 1;
    /// `ROTZOOM`
    const GM_TYPE_ROTZOOM: u32 = 2;
    /// `AFFINE`
    const GM_TYPE_AFFINE: u32 = 3;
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

/// `GM_ABS_ALPHA_BITS`
const GM_ABS_ALPHA_BITS: u32 = 12;

/// `GM_ABS_TRANS_ONLY_BITS`
const GM_ABS_TRANS_ONLY_BITS: u32 = 9;

/// `GM_ABS_TRANS_BITS`
const GM_ABS_TRANS_BITS: u32 = 12;

/// `global_param()` を読む (AV1 §5.9.25)
fn skip_global_param(
    reader: &mut BitReader<'_>,
    gm_type: u32,
    index: usize,
    allow_high_precision_mv: bool,
) -> Result<()> {
    /// `TRANSLATION`
    const GM_TYPE_TRANSLATION: u32 = 1;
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
}
