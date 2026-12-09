//! VP9 のサンプルから subsample map を組み立てる
//!
//! VP Codec ISO Media File Format Binding v1.0 の "Common Encryption" は、VP9 の
//! subsample 暗号化について次のことを定める。
//!
//! - uncompressed header は暗号化しない (MUST)
//! - ブロック境界への整列は "adjusting the size of the unencrypted bytes that precede
//!   the encrypted bytes for the frame" で行う。すなわち保護区間の開始を後ろへずらし、
//!   終端はフレームの末尾に固定する
//! - superframe では、表示フレームとすべての altref フレームの uncompressed header、
//!   および superframe index を暗号化しない
//! - `sinf` の `schm.scheme_type` は `cenc` でなければならない (SHALL)
//!
//! 整列の単位は 16 バイトである (AES のブロック長)。binding に数値の記載は無いが、
//! 開始を 16 バイト境界へ揃えれば `BytesOfProtectedData` は自動的に 16 の倍数になり、
//! 直後の "so that the counter state can be computed for each frame within the superframe"
//! という理由とも整合する。
//!
//! フレームごとにカウンタをリセットはしない。サンプル全体で 1 本の CTR を連続させ、
//! フレームの境界が分かるように整列しておくことで、途中から復号を始めるときにも
//! カウンタを計算できる、というのがこの条件の趣旨である。
//!
//! `shiguredo_mp4::bitstream::vp9::parse_frame_header` は再利用していない。この関数は
//! `render_size` までで読み取りを打ち切り、uncompressed header と compressed header の
//! 境界 (`header_size_in_bytes` の後) を返さない。CENC では uncompressed header の終端が
//! そのまま clear の終端になるため、`header_size_in_bytes` まで読み切って `trailing_bits()`
//! の詰めを切り上げるこのモジュールの走査を使う。
//!
//! 参照した仕様は次のとおり。
//!
//! - VP Codec ISO Media File Format Binding v1.0 (<https://www.webmproject.org/vp9/mp4/>)
//! - VP9 Bitstream & Decoding Process Specification v0.6
//!   (<https://storage.googleapis.com/downloads.webmproject.org/docs/vp9/vp9-bitstream-specification-v0.6-20160331-draft.pdf>)

use shiguredo_mp4::boxes::Subsample;

use crate::bit::BitReader;
use crate::error::{Error, Result};
use crate::subsample::{AES_BLOCK_SIZE, SubsampleBuilder};

/// VP9 spec §6.2 の `frame_marker`
const FRAME_MARKER: u32 = 2;

/// VP9 spec §6.2 の `KEY_FRAME`
const KEY_FRAME: u32 = 0;

/// VP9 spec §6.2 の `CS_RGB`
const COLOR_SPACE_RGB: u32 = 7;

/// VP9 spec §6.2 の `REFS_PER_FRAME`
const REFS_PER_FRAME: usize = 3;

/// VP9 spec §6.2 の `REF_FRAMES_LOG2`
const REF_FRAMES_LOG2: u32 = 3;

/// VP9 spec §6.2 の `REF_FRAMES`
const REF_FRAMES: usize = 1 << REF_FRAMES_LOG2;

/// `refresh_frame_flags` のビット数
///
/// VP9 spec §6.2 の `refresh_frame_flags` は参照フレームスロット 1 つにつき 1 ビットで
/// あり、スロット数 `REF_FRAMES` と一致する。
const REFRESH_FRAME_FLAGS_BITS: u32 = REF_FRAMES as u32;

/// VP9 spec §6.2 の `FRAME_CONTEXTS_LOG2`
const FRAME_CONTEXTS_LOG2: u32 = 2;

/// VP9 spec §6.2 の `MAX_REF_LF_DELTAS`
const MAX_REF_LF_DELTAS: usize = 4;

/// VP9 spec §6.2 の `MAX_MODE_LF_DELTAS`
const MAX_MODE_LF_DELTAS: usize = 2;

/// VP9 spec §6.2 の `QINDEX_BITS`
const QINDEX_BITS: u32 = 8;

/// VP9 spec §6.2 の `MAX_SEGMENTS`
const MAX_SEGMENTS: usize = 8;

/// VP9 spec §6.2 の `SEG_TREE_PROBS`
const SEG_TREE_PROBS: usize = MAX_SEGMENTS - 1;

/// VP9 spec §6.2 の `PREDICTION_PROBS`
const PREDICTION_PROBS: usize = 3;

/// VP9 spec §6.2 の `SEG_LVL_MAX`
const SEG_LVL_MAX: usize = 4;

/// VP9 spec §6.2 の `Segmentation_Feature_Signed`
const SEGMENTATION_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, true, false, false];

/// VP9 spec §6.2 の `Segmentation_Feature_Bits`
const SEGMENTATION_FEATURE_BITS: [u32; SEG_LVL_MAX] = [8, 6, 2, 0];

/// VP9 spec §6.2 の `MI_SIZE_LOG2`
const MI_SIZE_LOG2: u32 = 3;

/// VP9 spec §6.2 の `MI_BLOCK_SIZE_LOG2`
const MI_BLOCK_SIZE_LOG2: u32 = 6 - MI_SIZE_LOG2;

/// VP9 spec §6.2.14 の `MIN_TILE_WIDTH_B64`
const MIN_TILE_WIDTH_B64: u32 = 4;

/// VP9 spec §6.2.14 の `MAX_TILE_WIDTH_B64`
const MAX_TILE_WIDTH_B64: u32 = 64;

/// VP9 の track ごとの subsample 組み立て
///
/// inter frame の `frame_size_with_refs()` は参照フレームの寸法を使うため、8 スロットの
/// 寸法をサンプルをまたいで保持する。LOCMAF では 1 sample = 1 Object であり、Object の
/// 到着順がデコード順になる。track ごとに 1 つ作ること。
#[derive(Debug, Default)]
pub struct Vp9SubsampleContext {
    /// 参照フレームスロットの `FrameWidth`
    ref_width: [u32; REF_FRAMES],
    /// 参照フレームスロットの `FrameHeight`
    ref_height: [u32; REF_FRAMES],
}

impl Vp9SubsampleContext {
    /// 状態を作る
    pub fn new() -> Self {
        Self::default()
    }

    /// 1 sample 分の subsample map を組み立てる
    ///
    /// `sample` は MP4 の 1 sample (1 フレームまたは 1 superframe) である。返す
    /// [`Subsample`] の clear + protected の合計は、必ず `sample.len()` と一致する。空の
    /// サンプルは空の subsample map を返す。空の subsample map は
    /// [`crate::cenc::encrypt_sample`] ではサンプル全体を 1 つの保護区間として扱う契約だが、
    /// 空のサンプルには保護するバイトが無いため結果は同じになる。
    ///
    /// 解析に失敗した場合、この呼び出しで更新した参照フレームの寸法を解析前へ戻す。壊れた
    /// superframe が寸法を更新したまま残ると、次の inter frame が誤った寸法で解析される
    /// ためである。
    ///
    /// # Errors
    ///
    /// superframe index が壊れている場合、uncompressed header の解析に失敗した場合、
    /// フレームの範囲がサンプルを超える場合にエラーになる。
    pub fn subsamples(&mut self, sample: &[u8]) -> Result<Vec<Subsample>> {
        // 解析の途中で `refresh_reference_frames()` が状態を更新するため、サンプル 1 つの
        // 解析を 1 つのトランザクションとして扱う
        let ref_width = self.ref_width;
        let ref_height = self.ref_height;
        let result = self.subsamples_inner(sample);
        if result.is_err() {
            self.ref_width = ref_width;
            self.ref_height = ref_height;
        }
        result
    }

    /// 1 sample 分の subsample map を組み立てる本体
    ///
    /// 状態の巻き戻しは [`Self::subsamples`] が行う。
    fn subsamples_inner(&mut self, sample: &[u8]) -> Result<Vec<Subsample>> {
        let layout = SuperframeLayout::parse(sample)?;
        let mut builder = SubsampleBuilder::new();
        for (index, &frame_size) in layout.frame_sizes.iter().enumerate() {
            let start = layout.frame_offsets[index];
            let end = start.checked_add(frame_size).ok_or_else(|| {
                Error::InvalidBitstream("the VP9 frame size overflows".to_string())
            })?;
            if end > sample.len() {
                return Err(Error::InvalidBitstream(
                    "the VP9 frame range exceeds the sample".to_string(),
                ));
            }
            let frame = &sample[start..end];
            let header_size = self.uncompressed_header_size(frame)?;
            // 保護区間の開始を 16 バイト境界へ揃え、終端はフレームの末尾に固定する
            let protect = (frame_size - header_size) - (frame_size - header_size) % AES_BLOCK_SIZE;
            builder.add_clear(header_size + (frame_size - header_size - protect));
            builder.add_protected(protect)?;
        }
        // superframe index は clear
        builder.add_clear(layout.index_size);
        builder.finish(sample.len())
    }

    /// 1 フレームの uncompressed header のバイト長を返す
    ///
    /// `frame` は superframe index を除いた 1 フレーム分のバイト列である。VP9 spec §6.1 の
    /// `frame()` は `header_size_in_bytes` を読んだ後に `trailing_bits()` でバイト境界へ
    /// 揃えるため、`header_size_in_bytes` まで読んだビット位置を切り上げた値が
    /// uncompressed header の終端になる。
    ///
    /// 副作用として、`refresh_frame_flags` に従って参照フレームの寸法 ([`Self::ref_width`] /
    /// [`Self::ref_height`]) を更新する。[`Self::subsamples`] はサンプル内のフレーム順にこの
    /// 関数を呼ぶため、次のサンプルの inter frame は直前までに更新された参照フレームを
    /// 参照できる。
    ///
    /// # Errors
    ///
    /// `frame` が空の場合、uncompressed header の構文が壊れている場合、compressed header が
    /// フレームの範囲を超える場合にエラーになる。
    fn uncompressed_header_size(&mut self, frame: &[u8]) -> Result<usize> {
        if frame.is_empty() {
            return Err(Error::InvalidBitstream(
                "the VP9 frame is empty".to_string(),
            ));
        }
        let mut reader = BitReader::new(frame);
        let frame_marker = reader.read_bits(2)?;
        if frame_marker != FRAME_MARKER {
            return Err(Error::InvalidBitstream(format!(
                "the VP9 frame marker is {frame_marker}, expected {FRAME_MARKER}"
            )));
        }
        let profile_low_bit = reader.read_bits(1)?;
        let profile_high_bit = reader.read_bits(1)?;
        let profile = (profile_high_bit << 1) + profile_low_bit;
        if profile == 3 {
            let reserved_zero = reader.read_bits(1)?;
            if reserved_zero != 0 {
                return Err(Error::InvalidBitstream(
                    "the VP9 profile 3 reserved bit is not zero".to_string(),
                ));
            }
        }
        let show_existing_frame = reader.read_bits(1)? != 0;
        if show_existing_frame {
            // `show_existing_frame` のフレームは compressed header もタイルデータも持たず、
            // 全体が clear になる
            return Ok(frame.len());
        }
        let frame_type = reader.read_bits(1)?;
        let show_frame = reader.read_bits(1)? != 0;
        let error_resilient_mode = reader.read_bits(1)? != 0;
        let is_key_frame = frame_type == KEY_FRAME;
        let width;
        let height;
        let refresh_frame_flags;
        if is_key_frame {
            read_frame_sync_code(&mut reader)?;
            read_color_config(&mut reader, profile)?;
            (width, height) = read_frame_size(&mut reader)?;
            read_render_size(&mut reader)?;
            refresh_frame_flags = (1u32 << REF_FRAMES) - 1;
        } else {
            let intra_only = if show_frame {
                false
            } else {
                reader.read_bits(1)? != 0
            };
            if !error_resilient_mode {
                let _reset_frame_context = reader.read_bits(2)?;
            }
            if intra_only {
                read_frame_sync_code(&mut reader)?;
                if profile > 0 {
                    read_color_config(&mut reader, profile)?;
                }
                refresh_frame_flags = reader.read_bits(REFRESH_FRAME_FLAGS_BITS)?;
                (width, height) = read_frame_size(&mut reader)?;
                read_render_size(&mut reader)?;
            } else {
                refresh_frame_flags = reader.read_bits(REFRESH_FRAME_FLAGS_BITS)?;
                let mut ref_frame_idx = [0usize; REFS_PER_FRAME];
                for slot in ref_frame_idx.iter_mut() {
                    *slot = reader.read_bits(REF_FRAMES_LOG2)? as usize;
                    let _ref_frame_sign_bias = reader.read_bits(1)?;
                }
                (width, height) = self.read_frame_size_with_refs(&mut reader, &ref_frame_idx)?;
                let _allow_high_precision_mv = reader.read_bits(1)?;
                let is_filter_switchable = reader.read_bits(1)? != 0;
                if !is_filter_switchable {
                    let _interpolation_filter = reader.read_bits(2)?;
                }
            }
        }
        if !error_resilient_mode {
            let _refresh_frame_context = reader.read_bits(1)?;
            let _frame_parallel_decoding_mode = reader.read_bits(1)?;
        }
        let _frame_context_idx = reader.read_bits(FRAME_CONTEXTS_LOG2)?;
        read_loop_filter_params(&mut reader)?;
        read_quantization_params(&mut reader)?;
        read_segmentation_params(&mut reader)?;
        read_tile_info(&mut reader, width)?;
        let header_size_in_bytes = reader.read_bits(16)?;
        // `trailing_bits()` は 0 ビットを並べてバイト境界へ揃える (VP9 spec §6.1)
        let header_size = reader.position() / 8 + usize::from(!reader.position().is_multiple_of(8));
        if header_size > frame.len() {
            return Err(Error::InvalidBitstream(
                "the VP9 uncompressed header exceeds the frame".to_string(),
            ));
        }
        // compressed header は uncompressed header の直後から `header_size_in_bytes` 続く
        // header_size_in_bytes は 16 ビットの値であり、usize (32 ビット以上) に収まる
        let compressed_bits = header_size_in_bytes as usize * 8;
        if compressed_bits > reader.remaining_bits() {
            return Err(Error::InvalidBitstream(
                "the VP9 compressed header exceeds the frame".to_string(),
            ));
        }
        self.refresh_reference_frames(refresh_frame_flags, width, height);
        Ok(header_size)
    }

    /// `frame_size_with_refs()` を解析する (VP9 spec §6.2.5)
    fn read_frame_size_with_refs(
        &mut self,
        reader: &mut BitReader<'_>,
        ref_frame_idx: &[usize; REFS_PER_FRAME],
    ) -> Result<(u32, u32)> {
        let mut found = None;
        for &slot in ref_frame_idx {
            let found_ref = reader.read_bits(1)? != 0;
            if found_ref {
                found = Some(slot);
                break;
            }
        }
        match found {
            Some(slot) => {
                let width = self.ref_width.get(slot).copied().unwrap_or(0);
                let height = self.ref_height.get(slot).copied().unwrap_or(0);
                if width == 0 || height == 0 {
                    return Err(Error::InvalidBitstream(
                        "the VP9 frame refers to an unknown frame size".to_string(),
                    ));
                }
                read_render_size(reader)?;
                Ok((width, height))
            }
            None => {
                let size = read_frame_size(reader)?;
                read_render_size(reader)?;
                Ok(size)
            }
        }
    }

    /// `refresh_frame_flags` に従って参照フレームの寸法を更新する (VP9 spec §8.10)
    ///
    /// key frame は `refresh_frame_flags = 0xFF` で全スロットを更新するため、直前の key
    /// frame より前の寸法が残ることはない。key frame の前に inter frame が届いた場合は
    /// 参照先の寸法が 0 のままであり、[`Self::read_frame_size_with_refs`] がエラーにする。
    fn refresh_reference_frames(&mut self, refresh_frame_flags: u32, width: u32, height: u32) {
        for slot in 0..REF_FRAMES {
            if (refresh_frame_flags >> slot) & 1 == 1 {
                self.ref_width[slot] = width;
                self.ref_height[slot] = height;
            }
        }
    }
}

/// superframe index の解析結果
#[derive(Debug)]
struct SuperframeLayout {
    /// 各フレームのサンプル先頭からの開始位置
    frame_offsets: Vec<usize>,
    /// 各フレームのバイト長
    frame_sizes: Vec<usize>,
    /// superframe index のバイト長。superframe でなければ 0
    index_size: usize,
}

impl SuperframeLayout {
    /// サンプルが superframe かどうかを判定し、各フレームの範囲を求める
    ///
    /// VP9 spec Annex B.4 の手順に従う。末尾バイトの上位 3 ビットが `0b110` でなく、
    /// または index の先頭バイトが末尾バイトと一致しなければ superframe ではない。
    /// 空のサンプルはフレームを持たないため、フレームの並びが空のレイアウトを返す。
    fn parse(sample: &[u8]) -> Result<Self> {
        let Some(&last) = sample.last() else {
            // 空のサンプルは空の subsample map になる。呼び出し元は空のサンプルを
            // エラーにしない契約である
            return Ok(Self {
                frame_offsets: Vec::new(),
                frame_sizes: Vec::new(),
                index_size: 0,
            });
        };
        if last & 0xe0 != 0xc0 {
            // superframe ではない。サンプル全体が 1 フレームである
            return Ok(Self {
                frame_offsets: vec![0],
                frame_sizes: vec![sample.len()],
                index_size: 0,
            });
        }
        let num_frames = usize::from(last & 0x07) + 1;
        let frame_size_bytes = usize::from((last >> 3) & 0x03) + 1;
        // マーカー 2 バイト + フレームサイズの列
        let index_size = 2 + num_frames * frame_size_bytes;
        if sample.len() < index_size {
            return Err(Error::InvalidBitstream(
                "the VP9 superframe index exceeds the sample".to_string(),
            ));
        }
        let index_start = sample.len() - index_size;
        if sample[index_start] != last {
            return Err(Error::InvalidBitstream(
                "the VP9 superframe index markers do not match".to_string(),
            ));
        }
        let mut frame_sizes = Vec::new();
        let mut offset = index_start + 1;
        for _ in 0..num_frames {
            let mut size = 0usize;
            for byte_index in 0..frame_size_bytes {
                // VP9 spec はエンディアンを明記していないが、libvpx / Shaka / GPAC は
                // いずれもリトルエンディアンで書く
                size |= usize::from(sample[offset + byte_index]) << (byte_index * 8);
            }
            offset += frame_size_bytes;
            frame_sizes.push(size);
        }
        let mut frame_offsets = Vec::new();
        let mut total = 0usize;
        for (index, &size) in frame_sizes.iter().enumerate() {
            frame_offsets.push(total);
            total = total.checked_add(size).ok_or_else(|| {
                Error::InvalidBitstream("the VP9 frame size overflows".to_string())
            })?;
            if total > index_start {
                return Err(Error::InvalidBitstream(format!(
                    "the VP9 frame {index} exceeds the sample"
                )));
            }
        }
        if total != index_start {
            return Err(Error::InvalidBitstream(
                "the VP9 superframe sizes do not cover the sample".to_string(),
            ));
        }
        Ok(Self {
            frame_offsets,
            frame_sizes,
            index_size,
        })
    }
}

/// `frame_sync_code()` を読み、値が仕様どおりであることを確かめる (VP9 spec §6.2.1)
fn read_frame_sync_code(reader: &mut BitReader<'_>) -> Result<()> {
    let sync_code = [
        reader.read_bits(8)?,
        reader.read_bits(8)?,
        reader.read_bits(8)?,
    ];
    if sync_code != [0x49, 0x83, 0x42] {
        return Err(Error::InvalidBitstream(format!(
            "the VP9 frame sync code is {sync_code:02x?}, expected [49, 83, 42]"
        )));
    }
    Ok(())
}

/// `color_config()` を読み飛ばす (VP9 spec §6.2.2)
fn read_color_config(reader: &mut BitReader<'_>, profile: u32) -> Result<()> {
    if profile >= 2 {
        let _ten_or_twelve_bit = reader.read_bits(1)?;
    }
    let color_space = reader.read_bits(3)?;
    if color_space != COLOR_SPACE_RGB {
        let _color_range = reader.read_bits(1)?;
        if profile == 1 || profile == 3 {
            let _subsampling_x = reader.read_bits(1)?;
            let _subsampling_y = reader.read_bits(1)?;
            let reserved_zero = reader.read_bits(1)?;
            if reserved_zero != 0 {
                return Err(Error::InvalidBitstream(
                    "the VP9 color config reserved bit is not zero".to_string(),
                ));
            }
        }
    } else if profile == 1 || profile == 3 {
        let reserved_zero = reader.read_bits(1)?;
        if reserved_zero != 0 {
            return Err(Error::InvalidBitstream(
                "the VP9 color config reserved bit is not zero".to_string(),
            ));
        }
    }
    Ok(())
}

/// `frame_size()` を解析する (VP9 spec §6.2.3)
fn read_frame_size(reader: &mut BitReader<'_>) -> Result<(u32, u32)> {
    let width = reader.read_bits(16)? + 1;
    let height = reader.read_bits(16)? + 1;
    Ok((width, height))
}

/// `render_size()` を読み飛ばす (VP9 spec §6.2.4)
fn read_render_size(reader: &mut BitReader<'_>) -> Result<()> {
    let render_and_frame_size_different = reader.read_bits(1)? != 0;
    if render_and_frame_size_different {
        let _render_width_minus_1 = reader.read_bits(16)?;
        let _render_height_minus_1 = reader.read_bits(16)?;
    }
    Ok(())
}

/// `loop_filter_params()` を読み飛ばす (VP9 spec §6.2.8)
fn read_loop_filter_params(reader: &mut BitReader<'_>) -> Result<()> {
    let _loop_filter_level = reader.read_bits(6)?;
    let _loop_filter_sharpness = reader.read_bits(3)?;
    let loop_filter_delta_enabled = reader.read_bits(1)? != 0;
    if !loop_filter_delta_enabled {
        return Ok(());
    }
    let loop_filter_delta_update = reader.read_bits(1)? != 0;
    if !loop_filter_delta_update {
        return Ok(());
    }
    // update_ref_delta (4 個) と update_mode_delta (2 個) を順に読む
    for _ in 0..MAX_REF_LF_DELTAS + MAX_MODE_LF_DELTAS {
        let update = reader.read_bits(1)? != 0;
        if update {
            let _delta = reader.read_bits(6)?;
            let _sign = reader.read_bits(1)?;
        }
    }
    Ok(())
}

/// `quantization_params()` を読み飛ばす (VP9 spec §6.2.9)
fn read_quantization_params(reader: &mut BitReader<'_>) -> Result<()> {
    let _base_q_idx = reader.read_bits(QINDEX_BITS)?;
    // y_ac / y_dc / uv_ac の 3 つを読む
    for _ in 0..3 {
        let delta_coded = reader.read_bits(1)? != 0;
        if delta_coded {
            let _delta_q = reader.read_bits(4)?;
            let _sign = reader.read_bits(1)?;
        }
    }
    Ok(())
}

/// `segmentation_params()` を読み飛ばす (VP9 spec §6.2.11)
fn read_segmentation_params(reader: &mut BitReader<'_>) -> Result<()> {
    let segmentation_enabled = reader.read_bits(1)? != 0;
    if !segmentation_enabled {
        return Ok(());
    }
    let segmentation_update_map = reader.read_bits(1)? != 0;
    if segmentation_update_map {
        for _ in 0..SEG_TREE_PROBS {
            let prob_coded = reader.read_bits(1)? != 0;
            if prob_coded {
                let _prob = reader.read_bits(8)?;
            }
        }
        let segmentation_temporal_update = reader.read_bits(1)? != 0;
        if segmentation_temporal_update {
            for _ in 0..PREDICTION_PROBS {
                let prob_coded = reader.read_bits(1)? != 0;
                if prob_coded {
                    let _prob = reader.read_bits(8)?;
                }
            }
        }
    }
    let segmentation_update_data = reader.read_bits(1)? != 0;
    if segmentation_update_data {
        let _segmentation_abs_or_delta_update = reader.read_bits(1)?;
        for _ in 0..MAX_SEGMENTS {
            for level in 0..SEG_LVL_MAX {
                let feature_enabled = reader.read_bits(1)? != 0;
                if feature_enabled {
                    let _feature_data = reader.read_bits(SEGMENTATION_FEATURE_BITS[level])?;
                    if SEGMENTATION_FEATURE_SIGNED[level] {
                        let _sign = reader.read_bits(1)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// `tile_info()` を読み飛ばす (VP9 spec §6.2.13)
fn read_tile_info(reader: &mut BitReader<'_>, width: u32) -> Result<()> {
    let mi_cols = roundup_shift(width, MI_SIZE_LOG2);
    let sb64_cols = roundup_shift(mi_cols, MI_BLOCK_SIZE_LOG2);
    let min_log2_tile_cols = min_log2_tile_cols(sb64_cols);
    let max_log2_tile_cols = max_log2_tile_cols(sb64_cols);
    let mut log2_tile_cols = min_log2_tile_cols;
    let mut max_ones = max_log2_tile_cols.saturating_sub(min_log2_tile_cols);
    while max_ones > 0 {
        max_ones -= 1;
        if reader.read_bits(1)? == 0 {
            break;
        }
        log2_tile_cols += 1;
    }
    if log2_tile_cols > 6 {
        return Err(Error::InvalidBitstream(
            "the VP9 tile column count exceeds 6 bits".to_string(),
        ));
    }
    // log2_tile_rows は 0..=2 の 2 ビットで表される。値そのものは使わない
    if reader.read_bits(1)? == 1 {
        let _increment_tile_rows_log2 = reader.read_bits(1)?;
    }
    Ok(())
}

/// `RoundupShift()` を計算する
fn roundup_shift(value: u32, bits: u32) -> u32 {
    (value + (1 << bits) - 1) >> bits
}

/// `calc_min_log2_tile_cols()` を計算する (VP9 spec §6.2.14)
fn min_log2_tile_cols(sb64_cols: u32) -> u32 {
    let mut min_log2 = 0;
    while (MAX_TILE_WIDTH_B64 << min_log2) < sb64_cols {
        min_log2 += 1;
        if min_log2 > 32 {
            break;
        }
    }
    min_log2
}

/// `calc_max_log2_tile_cols()` を計算する (VP9 spec §6.2.14)
fn max_log2_tile_cols(sb64_cols: u32) -> u32 {
    let mut max_log2 = 1;
    while (sb64_cols >> max_log2) >= MIN_TILE_WIDTH_B64 {
        max_log2 += 1;
        if max_log2 > 32 {
            break;
        }
    }
    max_log2 - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VP9 のビット列を組み立てるテスト用の writer
    struct BitWriter {
        /// 書き込み済みのビット (先頭が MSB)
        bits: Vec<bool>,
    }

    impl BitWriter {
        /// 空の writer を作る
        fn new() -> Self {
            Self { bits: Vec::new() }
        }

        /// `bits` ビットの `value` を書き込む
        fn put(&mut self, value: u32, bits: u32) {
            for shift in (0..bits).rev() {
                self.bits.push((value >> shift) & 1 == 1);
            }
        }

        /// バイト列にする。末尾は 0 ビットでバイト境界まで埋める
        fn finish(self) -> Vec<u8> {
            let mut bytes = Vec::new();
            for chunk in self.bits.chunks(8) {
                let mut byte = 0u8;
                for (index, bit) in chunk.iter().enumerate() {
                    if *bit {
                        byte |= 1 << (7 - index);
                    }
                }
                bytes.push(byte);
            }
            bytes
        }
    }

    /// テスト用の VP9 キーフレームを組み立てる
    ///
    /// profile 0、`show_frame` が真、`error_resilient_mode` が偽のキーフレームを作る。
    /// `width` と `height` は 16 の倍数の小さい値を渡す。uncompressed header は 14 バイトに
    /// なり、その後ろに `payload` が続く。
    fn build_keyframe(width: u32, height: u32, payload: &[u8]) -> Vec<u8> {
        let mut writer = BitWriter::new();
        writer.put(FRAME_MARKER, 2); // frame_marker (2 であること)
        writer.put(0, 1); // profile_low_bit
        writer.put(0, 1); // profile_high_bit
        writer.put(0, 1); // show_existing_frame
        writer.put(KEY_FRAME, 1); // frame_type (KEY_FRAME)
        writer.put(1, 1); // show_frame
        writer.put(0, 1); // error_resilient_mode
        writer.put(0x49, 8); // frame_sync_code の 1 バイト目
        writer.put(0x83, 8); // frame_sync_code の 2 バイト目
        writer.put(0x42, 8); // frame_sync_code の 3 バイト目
        writer.put(0, 3); // color_space = CS_UNKNOWN
        writer.put(0, 1); // color_range
        writer.put(width - 1, 16); // frame_width_minus_1
        writer.put(height - 1, 16); // frame_height_minus_1
        writer.put(0, 1); // render_and_frame_size_different
        writer.put(1, 1); // refresh_frame_context
        writer.put(1, 1); // frame_parallel_decoding_mode
        writer.put(0, 2); // frame_context_idx
        writer.put(0, 6); // loop_filter_level
        writer.put(0, 3); // loop_filter_sharpness
        writer.put(0, 1); // loop_filter_delta_enabled
        writer.put(0, 8); // base_q_idx
        writer.put(0, 1); // y_dc の delta_coded
        writer.put(0, 1); // y_ac の delta_coded
        writer.put(0, 1); // uv_ac の delta_coded
        writer.put(0, 1); // segmentation_enabled
        writer.put(0, 1); // tile_rows_log2 (16x16 はタイル列のビットを読まない)
        writer.put(0, 16); // header_size_in_bytes
        let mut frame = writer.finish();
        frame.extend_from_slice(payload);
        frame
    }

    /// superframe ではないサンプルを 1 フレームとして扱うこと
    #[test]
    fn treats_a_plain_sample_as_one_frame() {
        let sample = [0x00, 0x01, 0x02, 0x03];
        let layout = SuperframeLayout::parse(&sample).expect("解析できること");
        assert_eq!(layout.frame_offsets, vec![0]);
        assert_eq!(layout.frame_sizes, vec![4]);
        assert_eq!(layout.index_size, 0);
    }

    /// superframe index を解析できること
    #[test]
    fn parses_a_superframe_index() {
        // マーカー 0xc1 = 0b110_0_001 (フレーム 2 個、サイズ 1 バイト)
        let mut sample = vec![0xaa; 3];
        sample.extend_from_slice(&[0xbb; 5]);
        sample.push(0xc1);
        sample.push(3);
        sample.push(5);
        sample.push(0xc1);
        let layout = SuperframeLayout::parse(&sample).expect("解析できること");
        assert_eq!(layout.frame_offsets, vec![0, 3]);
        assert_eq!(layout.frame_sizes, vec![3, 5]);
        assert_eq!(layout.index_size, 4);
    }

    /// index の先頭マーカーが末尾と一致しなければエラーになること
    #[test]
    fn rejects_a_mismatched_superframe_marker() {
        let mut sample = vec![0xaa; 3];
        sample.push(0xc0);
        sample.push(3);
        sample.push(0xc1);
        assert!(
            SuperframeLayout::parse(&sample).is_err(),
            "マーカーが一致しない index を拒否すること"
        );
    }

    /// フレームサイズの合計がサンプル長と一致しなければエラーになること
    #[test]
    fn rejects_superframe_sizes_that_do_not_fill_the_sample() {
        let mut sample = vec![0xaa; 4];
        sample.push(0xc0);
        sample.push(3);
        sample.push(0xc0);
        assert!(
            SuperframeLayout::parse(&sample).is_err(),
            "サイズの合計が合わない index を拒否すること"
        );
    }

    /// 1 フレームの superframe でも index を clear にすること
    ///
    /// VP9 spec Annex B.3 は `NumFrames` が 1 の superframe も合法と明記する。Shaka
    /// Packager は `size() > 1` で判定するためこの場合に index が map から漏れるが、
    /// ここでは `index_size > 0` で判定する。
    #[test]
    fn keeps_a_single_frame_superframe_index_clear() {
        // 15 バイトのフレームを 1 個持つ superframe。マーカー 0xc0 は
        // 0b110_0_000 (フレーム 1 個、サイズ 1 バイト) である
        let mut sample = build_keyframe(16, 16, &[0x00]);
        let frame_size = u8::try_from(sample.len()).expect("フレームサイズが u8 に収まること");
        assert_eq!(
            frame_size, 15,
            "uncompressed header と 1 バイトの payload を持つこと"
        );
        sample.push(0xc0);
        sample.push(frame_size);
        sample.push(0xc0);
        let mut context = Vp9SubsampleContext::new();
        let subsamples = context.subsamples(&sample).expect("subsample を作れること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 18,
                bytes_of_protected_data: 0,
            }],
            "16 バイト未満のフレームと index がまとめて clear になること"
        );
    }

    /// フレームサイズが 2 バイトの superframe を解析できること
    #[test]
    fn parses_multi_byte_frame_sizes() {
        let mut sample = vec![0xaa; 300];
        sample.extend_from_slice(&[0xbb; 200]);
        // marker = 0b110_001_001 = 0xc9。上位 3 ビットが superframe marker、次の 2 ビットが
        // bytes_per_framesize_minus_1 = 1 (フレームサイズ 2 バイト)、下位 3 ビットが
        // frames_in_superframe_minus_1 = 1 (フレーム 2 個) である
        sample.push(0xc9);
        sample.extend_from_slice(&300u16.to_le_bytes());
        sample.extend_from_slice(&200u16.to_le_bytes());
        sample.push(0xc9);
        let layout = SuperframeLayout::parse(&sample).expect("解析できること");
        assert_eq!(layout.frame_offsets, vec![0, 300]);
        assert_eq!(layout.frame_sizes, vec![300, 200]);
        assert_eq!(layout.index_size, 6);
    }

    /// 16 バイト未満のフレームをすべて clear にすること
    #[test]
    fn keeps_a_small_frame_clear() {
        // uncompressed header 14 バイト + payload 1 バイト = 15 バイト
        let sample = build_keyframe(16, 16, &[0xaa]);
        let mut context = Vp9SubsampleContext::new();
        let subsamples = context.subsamples(&sample).expect("subsample を作れること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 15,
                bytes_of_protected_data: 0,
            }],
            "16 バイト未満のフレームは保護しないこと"
        );
    }

    /// 保護区間の開始を 16 バイト境界へ揃えること
    #[test]
    fn aligns_the_protected_start() {
        // uncompressed header 14 バイト + payload 20 バイト = 34 バイト。
        // 保護区間はフレーム末尾に固定するため、後ろから 16 バイトが protected になる
        let sample = build_keyframe(16, 16, &[0xbb; 20]);
        assert_eq!(sample.len(), 34, "header と payload の合計であること");
        let mut context = Vp9SubsampleContext::new();
        let subsamples = context.subsamples(&sample).expect("subsample を作れること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 18,
                bytes_of_protected_data: 16,
            }],
            "clear 18 バイトの後に protected 16 バイトを置くこと"
        );
    }

    /// `RoundupShift()` が切り上げになること
    #[test]
    fn rounds_up_shifted_values() {
        assert_eq!(roundup_shift(64, 3), 8);
        assert_eq!(roundup_shift(65, 3), 9);
        assert_eq!(roundup_shift(1, 3), 1);
    }

    /// 空のサンプルは空の subsample map になること
    ///
    /// `Av1SubsampleContext::subsamples()` と `nal::subsamples()` も空のサンプルに空の
    /// map を返す契約であり、3 つを揃えてある。
    #[test]
    fn returns_an_empty_map_for_an_empty_sample() {
        let mut context = Vp9SubsampleContext::new();
        let subsamples = context
            .subsamples(&[])
            .expect("空のサンプルを拒否しないこと");
        assert!(subsamples.is_empty(), "空のサンプルは空の map になること");
    }

    /// 解析に失敗した superframe が参照フレームの寸法を更新しないこと
    ///
    /// 1 つ目のフレームの解析で寸法が更新された後、2 つ目のフレームでエラーになる。
    /// 寸法を巻き戻さないと、次の inter frame が誤った寸法で解析される。
    #[test]
    fn keeps_the_reference_frames_after_an_error() {
        // 1 つ目のフレームは正常な 16x16 のキーフレーム、2 つ目は frame_marker が壊れた
        // フレームである
        let good = build_keyframe(16, 16, &[0xaa]);
        let mut sample = good.clone();
        sample.extend_from_slice(&[0x00; 4]);
        // superframe index。マーカー 0xc1 は 0b110_0_001 (フレーム 2 個、サイズ 1 バイト)
        sample.push(0xc1);
        sample.push(u8::try_from(good.len()).expect("フレームサイズが u8 に収まること"));
        sample.push(4);
        sample.push(0xc1);

        let mut context = Vp9SubsampleContext::new();
        context
            .subsamples(&sample)
            .expect_err("壊れたフレームを含む superframe を拒否すること");
        assert_eq!(
            context.ref_width, [0; REF_FRAMES],
            "参照フレームの幅が解析前のままであること"
        );
        assert_eq!(
            context.ref_height, [0; REF_FRAMES],
            "参照フレームの高さが解析前のままであること"
        );
    }

    /// タイル列数の下限と上限が仕様どおりであること
    #[test]
    fn computes_tile_column_bounds() {
        // 64 列の superblock は最小 1 タイル、最大 16 タイルに分けられる
        assert_eq!(min_log2_tile_cols(64), 0);
        assert_eq!(max_log2_tile_cols(64), 4);
        // 256 列は 4 タイル以上に分ける必要がある
        assert_eq!(min_log2_tile_cols(256), 2);
    }
}
