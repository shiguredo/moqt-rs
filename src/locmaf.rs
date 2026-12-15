//! Low Overhead CMAF (LOCMAF) の Object codec と正規化再構成
//!
//! draft-einarsson-moq-locmaf-02 に基づく実装。LOCMAF は CMAF chunk の moof ヘッダを
//! 小さな tagged field の列にし、mdat payload をそのまま MOQT Object の payload として
//! 運ぶ packaging である。本モジュールは次の 3 つを提供する。
//!
//! - [`LocmafObject`](crate::locmaf::LocmafObject): LOCMAF Object payload の要素列 codec
//!   (draft-einarsson-moq-locmaf-02 §7)
//! - [`LocmafGroupState`](crate::locmaf::LocmafGroupState): in-group の full / delta
//!   参照状態と Object の encode (§11, §12)
//! - [`LocmafChunk`](crate::locmaf::LocmafChunk): effective 値と、正規形 CMAF chunk の
//!   再構成 (§15)
//!
//! # 境界
//!
//! 本モジュールは Sans I/O かつ no_std であり、ISO BMFF の解析ライブラリに依存しない。
//! CMAF Header (ftyp / moov) の解析は呼び出し側の責務であり、再構成に必要な値は
//! [`LocmafTrackDefaults`](crate::locmaf::LocmafTrackDefaults) として受け取る (§6)。
//! MOQT の transport や subgroup の順序保証、Object 欠落の検出も呼び出し側の責務である
//! (§3)。
//!
//! リスト長は trunSampleCount (と sencSubsampleCount の合計) を境界として、要素を確保する
//! 前に検証する (§10.3, §18)。full header のリストは decode 時に、delta header のリストは
//! 参照状態が決まる apply 時に復号する。
//!
//! 本モジュールは LOCMAF の bounds (要素の長さ、box_size、mdat 長、CENC の幅) を検証する
//! が、box_name ごとの ISO BMFF の構造 (FullBox の version/flags や emsg のフィールド
//! 配置など) は検証しない。draft-einarsson-moq-locmaf-02 §18 は、再構成した box を media
//! pipeline に渡す前に構造を検証することを受信側に求めており、この検証は ISO BMFF を知る
//! 呼び出し側の責務である。uuid box の 16 バイト usertype だけは LOCMAF の payload 構造
//! (§8.1) であるため、本モジュールで検証する。
//!
//! この仕様は draft 由来であり、将来の改訂で変更される可能性がある。

use crate::varint;
use alloc::{vec, vec::Vec};
use core::ops::Range;
use hashbrown::HashSet;

/// 本実装が対応する LOCMAF packaging version (draft-einarsson-moq-locmaf-02 §5)
///
/// `packagingMetadata` の `version` キーの値として通知する。publisher が
/// `packagingMetadata` を組み立てるときにこの定数を使う。
pub const LOCMAF_VERSION: &str = "0.4";

/// genBox の element_type (draft-einarsson-moq-locmaf-02 §7.1 Table 2)
pub const ELEMENT_TYPE_GEN_BOX: u64 = 1;

/// locmafFullHeader の element_type (draft-einarsson-moq-locmaf-02 §7.1 Table 2)
pub const ELEMENT_TYPE_FULL_HEADER: u64 = 2;

/// locmafDeltaHeader の element_type (draft-einarsson-moq-locmaf-02 §7.1 Table 2)
pub const ELEMENT_TYPE_DELTA_HEADER: u64 = 3;

/// rawBoxes の element_type (draft-einarsson-moq-locmaf-02 §7.1 Table 2)
pub const ELEMENT_TYPE_RAW_BOXES: u64 = 4;

// ─── header field IDs (draft-einarsson-moq-locmaf-02 §10 Table 3) ─────────────

/// trunSampleSizes (list)
const FIELD_TRUN_SAMPLE_SIZES: u64 = 1;
/// tfhdSampleDescriptionIndex (scalar)
const FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX: u64 = 2;
/// trunSampleDurations (list)
const FIELD_TRUN_SAMPLE_DURATIONS: u64 = 3;
/// tfhdDefaultSampleDuration (scalar)
const FIELD_TFHD_DEFAULT_SAMPLE_DURATION: u64 = 4;
/// trunSampleCompositionTimeOffsets (signed list)
const FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS: u64 = 5;
/// tfhdDefaultSampleSize (scalar)
const FIELD_TFHD_DEFAULT_SAMPLE_SIZE: u64 = 6;
/// trunSampleFlags (list)
const FIELD_TRUN_SAMPLE_FLAGS: u64 = 7;
/// tfhdDefaultSampleFlags (scalar)
const FIELD_TFHD_DEFAULT_SAMPLE_FLAGS: u64 = 8;
/// sencInitializationVector (raw bytes)
const FIELD_SENC_INITIALIZATION_VECTOR: u64 = 9;
/// tfdtBaseMediaDecodeTime (scalar)
const FIELD_TFDT_BASE_MEDIA_DECODE_TIME: u64 = 10;
/// sencSubsampleCount (list)
const FIELD_SENC_SUBSAMPLE_COUNT: u64 = 11;
/// trunFirstSampleFlags (scalar)
const FIELD_TRUN_FIRST_SAMPLE_FLAGS: u64 = 12;
/// sencBytesOfClearData (list)
const FIELD_SENC_BYTES_OF_CLEAR_DATA: u64 = 13;
/// trunSampleCount (scalar)
const FIELD_TRUN_SAMPLE_COUNT: u64 = 14;
/// sencBytesOfProtectedData (list)
const FIELD_SENC_BYTES_OF_PROTECTED_DATA: u64 = 15;
/// sencPerSampleIVSize (scalar)
const FIELD_SENC_PER_SAMPLE_IV_SIZE: u64 = 16;
/// mfhdSequenceNumber (scalar)
const FIELD_MFHD_SEQUENCE_NUMBER: u64 = 18;
/// mfhdSequenceNumberStep (scalar)
const FIELD_MFHD_SEQUENCE_NUMBER_STEP: u64 = 20;
/// deltaDeletedLocmafIDs (list)
const FIELD_DELTA_DELETED_LOCMAF_IDS: u64 = 27;

// ─── ISO BMFF / CENC の定数 ─────────────────────────────────────────────────

/// ISO BMFF の 32 bit box size で表現できる最大値
const MAX_BOX_SIZE: u64 = 0xFFFF_FFFF;
/// genBox の box_size の上限 (4 + box_size が 32 bit に収まること, §8.3)
const MAX_GEN_BOX_SIZE: u64 = 0xFFFF_FFFB;
/// mdat payload の上限 (8 + len(P) が 32 bit に収まること, §15.7)
const MAX_MDAT_PAYLOAD: u64 = 0xFFFF_FFF7;
/// 1 chunk の sample 数の防御的上限
///
/// LOCMAF-02 は trunSampleCount に上限を定めていないが、入力の sample 数から
/// effective 値の列を確保するため、悪意ある入力で巨大なメモリを確保しないよう上限を置く。
/// 低遅延 CMAF の chunk は通常 1〜数 sample であり、48 kHz 音声でも 1 秒あたり 48,000
/// sample であるため、65,536 は 1 秒強の音声 chunk を許す実用的な上限である。
const MAX_SAMPLES_PER_CHUNK: u32 = 65_536;
/// 1 sample あたりの sencSubsampleCount の上限
///
/// §15.8 の aux_size = per_sample_IV_size + 2 + 6 * subsample_count は 8 bit の
/// sample_info_size に収まらなければならない。per_sample_IV_size >= 0 なので
/// subsample_count は最大 42 であり、これを超える値を持つ chunk は malformed である。
const MAX_SUBSAMPLES_PER_SAMPLE: u16 = 42;
/// sencSubsampleCount の合計の防御的上限
///
/// 1 sample あたり 42 個 × sample 数 65,536 である。13 / 15 のリスト長をこの値で
/// 抑え、malformed な chunk で巨大なメモリを確保しない。
const MAX_SUBSAMPLE_TOTAL: usize =
    MAX_SAMPLES_PER_CHUNK as usize * MAX_SUBSAMPLES_PER_SAMPLE as usize;
/// tfhd の default-base-is-moof (ISO/IEC 14496-12 §8.8.7.1)
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x0002_0000;
/// tfhd の sample-description-index-present
const TFHD_SAMPLE_DESCRIPTION_INDEX_PRESENT: u32 = 0x0000_0002;
/// tfhd の default-sample-duration-present
const TFHD_DEFAULT_SAMPLE_DURATION_PRESENT: u32 = 0x0000_0008;
/// tfhd の default-sample-size-present
const TFHD_DEFAULT_SAMPLE_SIZE_PRESENT: u32 = 0x0000_0010;
/// tfhd の default-sample-flags-present
const TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT: u32 = 0x0000_0020;
/// trun の data-offset-present
const TRUN_DATA_OFFSET_PRESENT: u32 = 0x0000_0001;
/// trun の first-sample-flags-present
const TRUN_FIRST_SAMPLE_FLAGS_PRESENT: u32 = 0x0000_0004;
/// trun の sample-duration-present
const TRUN_SAMPLE_DURATION_PRESENT: u32 = 0x0000_0100;
/// trun の sample-size-present
const TRUN_SAMPLE_SIZE_PRESENT: u32 = 0x0000_0200;
/// trun の sample-flags-present
const TRUN_SAMPLE_FLAGS_PRESENT: u32 = 0x0000_0400;
/// trun の sample-composition-time-offsets-present
const TRUN_SAMPLE_CTO_PRESENT: u32 = 0x0000_0800;
/// senc の senc_use_subsamples
const SENC_USE_SUBSAMPLES: u32 = 0x0000_0002;
/// senc の先頭から最初の per-sample 補助情報までの固定長
/// (box header 8 + version/flags 4 + sample_count 4)
const SENC_AUX_OFFSET_FROM_BOX_START: u32 = 16;
/// saio の固定長 (box header 8 + version/flags 4 + entry_count 4 + 32 bit offset 4)
const SAIO_LEN: usize = 20;

/// LOCMAF の codec で発生するエラー
///
/// 本モジュールは MOQT のセッション終了コードを扱わない。エラーの種別に応じた
/// セッション終了コードへの写像は呼び出し側の責務である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocmafError {
    /// 入力が途中で終わっている
    UnexpectedEof,
    /// 未知の先頭 element_type を読んだ
    UnknownElementType(u64),
    /// 要素の並びが仕様に反する (rawBoxes が先頭以外、header が無いなど)
    InvalidElementOrder,
    /// genBox の box_size、または rawBoxes の box size が不正
    InvalidBoxSize,
    /// box size が 32 bit に収まらない
    BoxSizeOverflow,
    /// rawBoxes の boxes が空
    RawBoxesEmpty,
    /// 1 つの property block に同じ field ID が 2 回現れた
    DuplicateFieldId(u64),
    /// field の値が対象の型・範囲に収まらない
    InvalidFieldValue(u64),
    /// full / delta の種別に対して現れてはならない field ID
    InvalidHeaderKind(u64),
    /// full header に必須の field ID が無い
    MissingRequiredField(u64),
    /// 参照する full header が無い delta header
    DeltaWithoutReference,
    /// trunSampleCount が実装上限を超える、または n == 0 に trunSampleSizes が現れた
    InvalidSampleCount,
    /// sample size の導出結果が mdat payload と矛盾する
    InvalidSampleSize,
    /// リストの長さが trunSampleCount から決まる長さと一致しない
    InvalidListLength,
    /// CENC の field と sample の情報が矛盾する、または tenc の幅を超える
    InvalidCenc,
    /// 保護されていない track に CENC の field が現れた
    CencOnUnprotectedTrack,
    /// mfhdSequenceNumber の値が 32 bit に収まらない
    InvalidSequenceNumber,
    /// sequence number step が −2^31〜2^31−1 の範囲を外れた
    InvalidSequenceNumberStep,
    /// mdat payload が 32 bit の mdat サイズに収まらない
    MdatTooLarge,
    /// LocmafChunk の各フィールドの長さや値が相互に矛盾する
    ChunkMismatch,
}

impl core::fmt::Display for LocmafError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnexpectedEof => write!(f, "unexpected end of LOCMAF object"),
            Self::UnknownElementType(element_type) => {
                write!(f, "unknown LOCMAF element type: {element_type}")
            }
            Self::InvalidElementOrder => write!(f, "invalid LOCMAF element order"),
            Self::InvalidBoxSize => write!(f, "invalid ISO BMFF box size"),
            Self::BoxSizeOverflow => write!(f, "ISO BMFF box size exceeds 32 bits"),
            Self::RawBoxesEmpty => write!(f, "rawBoxes carries no boxes"),
            Self::DuplicateFieldId(field_id) => {
                write!(f, "duplicate LOCMAF field ID: {field_id}")
            }
            Self::InvalidFieldValue(field_id) => {
                write!(f, "invalid value for LOCMAF field ID: {field_id}")
            }
            Self::InvalidHeaderKind(field_id) => {
                write!(
                    f,
                    "LOCMAF field ID {field_id} is not allowed in this header kind"
                )
            }
            Self::MissingRequiredField(field_id) => {
                write!(f, "missing required LOCMAF field ID: {field_id}")
            }
            Self::DeltaWithoutReference => write!(f, "delta header has no in-group reference"),
            Self::InvalidSampleCount => write!(f, "invalid trun sample count"),
            Self::InvalidSampleSize => write!(f, "sample sizes do not match the mdat payload"),
            Self::InvalidListLength => write!(f, "list length does not match the sample count"),
            Self::InvalidCenc => write!(f, "invalid CENC metadata"),
            Self::CencOnUnprotectedTrack => {
                write!(f, "CENC fields are not allowed on an unprotected track")
            }
            Self::InvalidSequenceNumber => write!(f, "mfhd sequence number is out of range"),
            Self::InvalidSequenceNumberStep => {
                write!(f, "mfhd sequence number step is out of range")
            }
            Self::MdatTooLarge => write!(f, "mdat payload exceeds the 32-bit box size"),
            Self::ChunkMismatch => write!(f, "LocmafChunk fields are inconsistent"),
        }
    }
}

impl core::error::Error for LocmafError {}

/// LOCMAF で運ぶ moof 以外の ISO BMFF box (genBox)
///
/// draft-einarsson-moq-locmaf-02 §8: box_name は ISO の FourCC、payload は 8 バイトの
/// ISO box header を除いた box の内容である。uuid box の 16 バイト usertype は payload の
/// 先頭に置く (§8.1)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafGenBox {
    /// ISO BMFF の box type (FourCC)
    pub box_name: [u8; 4],
    /// box header を除いた box の内容
    pub payload: Vec<u8>,
}

impl LocmafGenBox {
    /// box 名と payload から genBox を作る
    pub fn new(box_name: [u8; 4], payload: Vec<u8>) -> Self {
        Self { box_name, payload }
    }

    /// 再構成した ISO BMFF box の長さ (8 バイトの box header を含む)
    ///
    /// uuid box の 16 バイト usertype を含まない payload は malformed として拒否する
    /// (draft-einarsson-moq-locmaf-02 §8.1)。
    fn reconstructed_len(&self) -> Result<usize, LocmafError> {
        validate_gen_box_payload(&self.box_name, self.payload.len())?;
        let box_size = 4u64
            .checked_add(self.payload.len() as u64)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        if box_size > MAX_GEN_BOX_SIZE {
            return Err(LocmafError::BoxSizeOverflow);
        }
        Ok((4 + box_size) as usize)
    }
}

/// CMAF Header の trex から取り出す既定値
///
/// draft-einarsson-moq-locmaf-02 §6: 呼び出し側が CMAF Header を解析して構築する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocmafTrexDefaults {
    /// trex.default_sample_description_index
    pub default_sample_description_index: u32,
    /// trex.default_sample_duration
    pub default_sample_duration: u32,
    /// trex.default_sample_size
    pub default_sample_size: u32,
    /// trex.default_sample_flags
    pub default_sample_flags: u32,
}

/// CMAF Header の tenc から取り出す既定値
///
/// draft-einarsson-moq-locmaf-02 §6 / §13: 再構成で使うのは `default_isProtected` と
/// `default_Per_Sample_IV_Size` だけである。残りのフィールドは、呼び出し側が CMAF Header
/// から同じ値を保持し、media pipeline や後続の処理に渡せるようにするためのもので、
/// 本モジュールでは読まない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafTencDefaults {
    /// tenc.default_isProtected
    pub default_is_protected: bool,
    /// tenc.default_Per_Sample_IV_Size
    pub default_per_sample_iv_size: u8,
    /// tenc.default_constant_IV
    pub default_constant_iv: Vec<u8>,
    /// tenc.default_KID
    pub default_kid: [u8; 16],
    /// schm.scheme_type
    pub scheme_type: [u8; 4],
    /// tenc.default_crypt_byte_block
    pub default_crypt_byte_block: u8,
    /// tenc.default_skip_byte_block
    pub default_skip_byte_block: u8,
}

impl LocmafTencDefaults {
    /// 保護されていない track 用の既定値
    pub fn unprotected() -> Self {
        Self {
            default_is_protected: false,
            default_per_sample_iv_size: 0,
            default_constant_iv: Vec::new(),
            default_kid: [0; 16],
            scheme_type: *b"cenc",
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
        }
    }
}

/// CMAF Header から呼び出し側が構築する再構成の既定値
///
/// draft-einarsson-moq-locmaf-02 §6: 単一 trak の track_ID、mdhd.timescale、trex の既定値、
/// tenc の既定値、hdlr の handler type、elst の有無を保持する。handler type と elst の
/// 有無は canonical trun の version を決める (§15.6)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafTrackDefaults {
    /// 単一 trak の track_ID
    pub track_id: u32,
    /// mdhd.timescale
    ///
    /// 本モジュールの再構成では使わない。frame interface (§16) の時刻換算のために
    /// 呼び出し側が CMAF Header の値を保持する。
    pub timescale: u32,
    /// hdlr の handler type (`vide` なら映像 track)
    pub handler_type: [u8; 4],
    /// CMAF Header の trak が EditListBox (elst) を持つか
    pub has_edit_list: bool,
    /// trex の既定値
    pub trex: LocmafTrexDefaults,
    /// tenc の既定値 (保護されていない track は `None`)
    pub tenc: Option<LocmafTencDefaults>,
}

impl LocmafTrackDefaults {
    /// hdlr の handler type が `vide` か
    fn is_video(&self) -> bool {
        &self.handler_type == b"vide"
    }

    /// track が CENC で保護されているか
    fn is_protected(&self) -> bool {
        self.tenc
            .as_ref()
            .is_some_and(|tenc| tenc.default_is_protected)
    }

    /// 保護されている track の tenc 既定値を返す
    fn protected_tenc(&self) -> Result<&LocmafTencDefaults, LocmafError> {
        match self.tenc.as_ref() {
            Some(tenc) if tenc.default_is_protected => Ok(tenc),
            _ => Err(LocmafError::CencOnUnprotectedTrack),
        }
    }
}

/// chunk 内の 1 sample の sub-sample 情報
///
/// draft-einarsson-moq-locmaf-02 §13.2 / §15.8: `senc` の subsample map を chunk 順に
/// flatten したものである。`counts[i]` が sample i の sub-sample 数、clear / protected の
/// 各リストは全 sample 分を連結したもので、長さは `counts` の合計に等しい。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafSubsampleMap {
    /// 各 sample の sub-sample 数
    pub counts: Vec<u16>,
    /// 各 sub-sample の BytesOfClearData (chunk 順)
    pub bytes_of_clear_data: Vec<u16>,
    /// 各 sub-sample の BytesOfProtectedData (chunk 順)
    pub bytes_of_protected_data: Vec<u32>,
}

/// chunk の CENC per-sample 情報
///
/// draft-einarsson-moq-locmaf-02 §15.1 / §15.8: 保護された track の effective な CENC 情報を
/// 表す。per-sample IV は連結した 1 本のバイト列で持つ。
/// `per_sample_iv_size == 0` かつ `subsample_map == None` は、ID 16 が明示的に 0 を
/// 指定した「per-sample 補助情報なし」を表し、再構成時に senc / saiz / saio を出さない。
/// tenc の既定 IV サイズが 0 で補助情報も無い場合は、冗長な上書きを避けるため
/// [`LocmafChunk::cenc`] は `None` になる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafCenc {
    /// per-sample IV のサイズ (0 なら per-sample IV 無し)
    pub per_sample_iv_size: u8,
    /// 各 sample の IV を連結したもの (長さは sample_count × per_sample_iv_size)
    pub initialization_vectors: Vec<u8>,
    /// sub-sample map (無ければ `None`)
    pub subsample_map: Option<LocmafSubsampleMap>,
}

/// 1 つの CMAF chunk の effective 値
///
/// draft-einarsson-moq-locmaf-02 §15.1: delta の適用と派生を終えた後の値を保持する。
/// この値と [`LocmafTrackDefaults`] から、[`LocmafChunk::reconstruct`] が正規形の
/// CMAF chunk を組み立てる。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafChunk {
    /// trunSampleCount
    pub sample_count: u32,
    /// tfdt の baseMediaDecodeTime
    pub base_media_decode_time: u64,
    /// mfhd の sequence_number
    pub sequence_number: u32,
    /// effective な sample_description_index
    pub sample_description_index: u32,
    /// sample ごとの duration
    pub sample_durations: Vec<u32>,
    /// sample ごとの size
    pub sample_sizes: Vec<u32>,
    /// sample ごとの sample_flags (32 bit 全体)
    pub sample_flags: Vec<u32>,
    /// sample ごとの composition time offset
    pub composition_time_offsets: Vec<i32>,
    /// CENC の per-sample 情報
    ///
    /// 保護された track では effective な CENC 情報を `Some` で表す。ID 16 = 0 の明示的な
    /// 上書きも含む。保護されていない track、および tenc の既定 IV サイズが 0 で補助情報も
    /// 無い場合は `None` になる。
    pub cenc: Option<LocmafCenc>,
    /// moof より前に置く genBox 列
    pub gen_boxes: Vec<LocmafGenBox>,
    /// mdat の生 payload
    pub mdat_payload: Vec<u8>,
}

impl LocmafChunk {
    /// sample の mdat payload 内におけるバイト範囲を返す
    ///
    /// frame interface (§16) が mdat payload を sample 単位に切り出すために使う。
    /// `index` が sample 数を超える場合は `None` を返す。計算量は `O(index)` である。
    pub fn sample_byte_range(&self, index: usize) -> Option<Range<usize>> {
        if index >= self.sample_count as usize || index >= self.sample_sizes.len() {
            return None;
        }
        let mut start = 0usize;
        for size in &self.sample_sizes[..index] {
            start = start.checked_add(*size as usize)?;
        }
        let end = start.checked_add(self.sample_sizes[index] as usize)?;
        Some(start..end)
    }

    /// sample の duration を返す
    ///
    /// frame interface (§16) が decode time を組み立てるために使う。`index` が sample
    /// 数を超える場合は `None` を返す。
    pub fn sample_duration_at(&self, index: usize) -> Option<u32> {
        if index >= self.sample_count as usize {
            return None;
        }
        self.sample_durations.get(index).copied()
    }

    /// sample の sample_flags (32 bit 全体) を返す
    ///
    /// frame interface (§16) が key / delta の種別を決めるために使う。`index` が sample
    /// 数を超える場合は `None` を返す。
    pub fn sample_flags_at(&self, index: usize) -> Option<u32> {
        if index >= self.sample_count as usize {
            return None;
        }
        self.sample_flags.get(index).copied()
    }

    /// sample の composition time offset を返す
    ///
    /// frame interface (§16) が presentation time を組み立てるために使う。`index` が
    /// sample 数を超える場合は `None` を返す。
    pub fn sample_composition_time_offset(&self, index: usize) -> Option<i32> {
        if index >= self.sample_count as usize {
            return None;
        }
        self.composition_time_offsets.get(index).copied()
    }

    /// sample の per-sample IV を返す
    ///
    /// per-sample IV を持たない track、または `index` が範囲外なら `None` を返す。
    pub fn sample_initialization_vector(&self, index: usize) -> Option<&[u8]> {
        let cenc = self.cenc.as_ref()?;
        let size = cenc.per_sample_iv_size as usize;
        if size == 0 || index >= self.sample_count as usize {
            return None;
        }
        let start = index.checked_mul(size)?;
        let end = start.checked_add(size)?;
        cenc.initialization_vectors.get(start..end)
    }

    /// sample の sub-sample 情報が占める、flatten 済みリストの範囲を返す
    ///
    /// 返した `Range<usize>` は [`LocmafCenc::subsample_map`] の
    /// `bytes_of_clear_data` / `bytes_of_protected_data` に共通で使う。sub-sample map が
    /// 無い場合と `index` が範囲外の場合は `None` を返す。計算量は `O(index)` である。
    pub fn sample_subsample_range(&self, index: usize) -> Option<Range<usize>> {
        let cenc = self.cenc.as_ref()?;
        let map = cenc.subsample_map.as_ref()?;
        if index >= map.counts.len() {
            return None;
        }
        let mut start = 0usize;
        for count in &map.counts[..index] {
            start = start.checked_add(*count as usize)?;
        }
        let end = start.checked_add(map.counts[index] as usize)?;
        Some(start..end)
    }
}

/// 符号付き整数から符号なし整数への zigzag 写像
///
/// draft-einarsson-moq-locmaf-02 §7.4: `z = (n << 1) ^ (n >> 63)`。
fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// zigzag 写像の逆変換
///
/// draft-einarsson-moq-locmaf-02 §7.4: `n = (z >> 1) ^ -(z & 1)`。
fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// 長さ付きバイト列を符号なし vi64 の列として読む
fn decode_unsigned_list(bytes: &[u8]) -> Result<Vec<u64>, LocmafError> {
    let mut values = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (value, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
        values.push(value);
        rest = &rest[len..];
    }
    Ok(values)
}

/// 長さ付きバイト列を zigzag vi64 の列として読む
fn decode_signed_list(bytes: &[u8]) -> Result<Vec<i64>, LocmafError> {
    let mut values = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (value, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
        values.push(zigzag_decode(value));
        rest = &rest[len..];
    }
    Ok(values)
}

/// locmafHeader の種別
///
/// draft-einarsson-moq-locmaf-02 §7.1: full と delta の区別は element_type だけで行う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocmafHeaderKind {
    /// 絶対値を運ぶ full header (element_type 2)
    Full,
    /// 直前の chunk との差分を運ぶ delta header (element_type 3)
    Delta,
}

/// LOCMAF Object payload
///
/// draft-einarsson-moq-locmaf-02 §7 の 2 つの形を表現する。moof を持つ形は genBox 列と
/// 1 つの locmafHeader、それに続く mdat payload からなる。rawBoxes の形は Object 全体が
/// 単一の rawBoxes 要素である。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocmafObject {
    /// Object の形
    body: ObjectBody,
}

/// [`LocmafObject`] の内部表現
#[derive(Debug, Clone, PartialEq, Eq)]
enum ObjectBody {
    /// moof を持つ形
    Chunk {
        /// moof より前の genBox 列
        gen_boxes: Vec<LocmafGenBox>,
        /// locmafHeader
        header: Header,
        /// mdat の生 payload
        mdat_payload: Vec<u8>,
    },
    /// rawBoxes の形
    RawBoxes(Vec<u8>),
}

/// 解析済みの locmafHeader
#[derive(Debug, Clone, PartialEq, Eq)]
struct Header {
    /// full / delta の種別
    kind: LocmafHeaderKind,
    /// property block の field (ID 昇順、未知 ID は含まない)
    fields: Vec<HeaderField>,
}

/// property block の 1 つの field
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeaderField {
    /// field ID
    id: u64,
    /// wire 上の値
    value: FieldValue,
}

/// field の wire 上の値
///
/// full header では絶対値、delta header では差分を保持する。ID 5 は full / delta の
/// どちらでも符号付き値であり、ID 9 は生バイト列、ID 27 は符号なしの field ID 列である
/// (draft-einarsson-moq-locmaf-02 §7.3, §10.5)。
#[derive(Debug, Clone, PartialEq, Eq)]
enum FieldValue {
    /// full header の偶数 ID スカラー (絶対値)
    Scalar(u64),
    /// delta header の偶数 ID スカラー (zigzag の差分)
    SignedScalar(i64),
    /// full header の奇数 ID リスト
    UnsignedList(Vec<u64>),
    /// full header の ID 5 の符号付きリスト
    SignedList(Vec<i64>),
    /// delta header の奇数 ID リストの wire bytes (要素は zigzag vi64)
    ///
    /// §10.3 / §18: リスト長は参照状態の trunSampleCount で決まるため、decode では
    /// 要素を確保せず wire bytes のまま保持し、apply で長さを境界してから復号する。
    SignedListBytes(Vec<u8>),
    /// delta header の deltaDeletedLocmafIDs (ID 27) の wire bytes
    ///
    /// 要素は zigzag ではない符号なし vi64。参照状態の長さに縛られないため、apply で
    /// 要素を確保せずに先頭から適用する。
    UnsignedListBytes(Vec<u8>),
    /// ID 9 の生バイト列
    Bytes(Vec<u8>),
}

impl LocmafObject {
    /// LOCMAF Object payload をデコードする
    ///
    /// draft-einarsson-moq-locmaf-02 §7.1 の要素列を解析する。full header のリストは
    /// trunSampleCount から期待要素数を決めて照合してから要素を確保する。delta header の
    /// リスト長は参照状態が決まるため、要素を復号せず wire bytes のまま保持し、
    /// [`LocmafGroupState::apply`] で境界してから復号する (§10.3, §18)。box_name ごとの
    /// ISO BMFF 構造検証は行わない (モジュールの境界を参照)。
    ///
    /// # Errors
    ///
    /// - 入力が途中で終わっている: [`LocmafError::UnexpectedEof`]
    /// - 未知の先頭 element_type、rawBoxes が先頭以外、header の欠如:
    ///   [`LocmafError::UnknownElementType`] / [`LocmafError::InvalidElementOrder`] /
    ///   [`LocmafError::UnexpectedEof`]
    /// - rawBoxes の boxes が空: [`LocmafError::RawBoxesEmpty`]
    /// - genBox の box_size が 4 未満、32 bit 超、残りバイト超、uuid の usertype 欠如:
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::BoxSizeOverflow`]
    /// - 同じ field ID の重複: [`LocmafError::DuplicateFieldId`]
    /// - header kind に対して現れてはならない field: [`LocmafError::InvalidHeaderKind`]
    /// - full header の必須 field (ID 14 / ID 10) の欠如:
    ///   [`LocmafError::MissingRequiredField`]
    /// - mfhdSequenceNumber (ID 18) が 32 bit を超える:
    ///   [`LocmafError::InvalidSequenceNumber`]
    /// - full header の field 値が対象の型・範囲に収まらない、リスト長が
    ///   trunSampleCount と一致しない: [`LocmafError::InvalidFieldValue`] /
    ///   [`LocmafError::InvalidListLength`]
    /// - sample 数が実装上の防御的上限 (65,536) を超える:
    ///   [`LocmafError::InvalidSampleCount`]
    pub fn decode(payload: &[u8]) -> Result<Self, LocmafError> {
        let (first_element_type, first_len) =
            varint::decode(payload).map_err(|_| LocmafError::UnexpectedEof)?;
        if first_element_type == ELEMENT_TYPE_RAW_BOXES {
            // rawBoxes は Object の先頭にだけ現れ、残り全部が boxes である (§9.2)
            let boxes = &payload[first_len..];
            validate_raw_boxes(boxes)?;
            return Ok(Self {
                body: ObjectBody::RawBoxes(boxes.to_vec()),
            });
        }

        let mut gen_boxes = Vec::new();
        let mut pos = 0;
        loop {
            let (element_type, len) =
                varint::decode(&payload[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
            pos += len;
            match element_type {
                ELEMENT_TYPE_GEN_BOX => {
                    gen_boxes.push(parse_gen_box(payload, &mut pos)?);
                }
                ELEMENT_TYPE_FULL_HEADER | ELEMENT_TYPE_DELTA_HEADER => {
                    let kind = if element_type == ELEMENT_TYPE_FULL_HEADER {
                        LocmafHeaderKind::Full
                    } else {
                        LocmafHeaderKind::Delta
                    };
                    let (properties_length, len) =
                        varint::decode(&payload[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
                    pos += len;
                    let properties_length =
                        varint::checked_len(properties_length, payload.len() - pos)
                            .map_err(|_| LocmafError::UnexpectedEof)?;
                    let block = &payload[pos..pos + properties_length];
                    pos += properties_length;
                    let fields = parse_header_fields(block, kind)?;
                    validate_header_fields(&fields, kind)?;
                    return Ok(Self {
                        body: ObjectBody::Chunk {
                            gen_boxes,
                            header: Header { kind, fields },
                            mdat_payload: payload[pos..].to_vec(),
                        },
                    });
                }
                ELEMENT_TYPE_RAW_BOXES => {
                    // rawBoxes は単独の要素であり、先頭以外には現れない (§9.2)
                    return Err(LocmafError::InvalidElementOrder);
                }
                other => return Err(LocmafError::UnknownElementType(other)),
            }
        }
    }

    /// rawBoxes Object を組み立てる
    ///
    /// `boxes` は 1 つ以上の完全な ISO BMFF box を連結したものでなければならない
    /// (draft-einarsson-moq-locmaf-02 §9.1)。各 box のサイズを検証する。
    ///
    /// # Errors
    ///
    /// - `boxes` が空: [`LocmafError::RawBoxesEmpty`]
    /// - box の size が 8 未満、ISO の size escape (0 / 1)、残りバイト超:
    ///   [`LocmafError::InvalidBoxSize`]
    /// - uuid box が 16 バイトの usertype を持たない: [`LocmafError::InvalidBoxSize`]
    pub fn new_raw_boxes(boxes: Vec<u8>) -> Result<Self, LocmafError> {
        validate_raw_boxes(&boxes)?;
        Ok(Self {
            body: ObjectBody::RawBoxes(boxes),
        })
    }

    /// rawBoxes Object なら boxes の bytes を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §9.4: rawBoxes の正規形は運ばれた bytes そのものである。
    pub fn raw_boxes(&self) -> Option<&[u8]> {
        match &self.body {
            ObjectBody::RawBoxes(boxes) => Some(boxes),
            ObjectBody::Chunk { .. } => None,
        }
    }

    /// moof を持つ Object の header 種別を返す
    ///
    /// rawBoxes Object の場合は `None` を返す。
    pub fn header_kind(&self) -> Option<LocmafHeaderKind> {
        match &self.body {
            ObjectBody::Chunk { header, .. } => Some(header.kind),
            ObjectBody::RawBoxes(_) => None,
        }
    }

    /// moof より前の genBox 列を返す
    ///
    /// rawBoxes Object の場合は空スライスを返す。
    pub fn gen_boxes(&self) -> &[LocmafGenBox] {
        match &self.body {
            ObjectBody::Chunk { gen_boxes, .. } => gen_boxes,
            ObjectBody::RawBoxes(_) => &[],
        }
    }

    /// mdat の生 payload を返す
    ///
    /// rawBoxes Object の場合は空スライスを返す (§9.2: rawBoxes は mdat を持たない)。
    pub fn mdat_payload(&self) -> &[u8] {
        match &self.body {
            ObjectBody::Chunk { mdat_payload, .. } => mdat_payload,
            ObjectBody::RawBoxes(_) => &[],
        }
    }
}

/// genBox 要素を読み取る
///
/// draft-einarsson-moq-locmaf-02 §8.1: `element_type | box_size | box_name | payload`。
/// box_size は box_name と payload の長さの合計である。
fn parse_gen_box(payload: &[u8], pos: &mut usize) -> Result<LocmafGenBox, LocmafError> {
    let (box_size, len) =
        varint::decode(&payload[*pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
    *pos += len;
    if box_size < 4 {
        return Err(LocmafError::InvalidBoxSize);
    }
    // 再構成する ISO box の長さ 4 + box_size が 32 bit に収まること (§8.3)
    if box_size > MAX_GEN_BOX_SIZE {
        return Err(LocmafError::BoxSizeOverflow);
    }
    let box_size = varint::checked_len(box_size, payload.len() - *pos)
        .map_err(|_| LocmafError::UnexpectedEof)?;
    let box_name: [u8; 4] = payload[*pos..*pos + 4]
        .try_into()
        .map_err(|_| LocmafError::InvalidBoxSize)?;
    *pos += 4;
    let payload_len = box_size - 4;
    validate_gen_box_payload(&box_name, payload_len)?;
    let box_payload = payload[*pos..*pos + payload_len].to_vec();
    *pos += payload_len;
    Ok(LocmafGenBox {
        box_name,
        payload: box_payload,
    })
}

/// full header のリスト長を決める境界
///
/// draft-einarsson-moq-locmaf-02 §10.3 / §18: リストの要素数は trunSampleCount と
/// sencSubsampleCount の合計から決まる。リストの要素を確保する前にこの境界へ照合する。
struct FullHeaderListBounds {
    /// trunSampleSizes (ID 1) の要素数 (n == 0 のときは 0)
    sample_sizes: usize,
    /// trunSampleDurations (3)、trunSampleCompositionTimeOffsets (5)、
    /// trunSampleFlags (7)、sencSubsampleCount (11) の要素数
    per_sample: usize,
    /// sencBytesOfClearData (13)、sencBytesOfProtectedData (15) の要素数
    subsample_total: usize,
}

/// full header の property block からリスト長の境界を求める
///
/// field の framing と重複・種別制約だけを検証し、リストの要素は確保しない。
/// trunSampleCount (ID 14) と sencSubsampleCount (ID 11) の値から、各リストの
/// 期待要素数を決める (§10.3, §11.2, §18)。
fn full_header_list_bounds(block: &[u8]) -> Result<FullHeaderListBounds, LocmafError> {
    let mut seen = HashSet::new();
    let mut pos = 0usize;
    let mut sample_count_raw = None;
    let mut sample_sizes_present = false;
    let mut subsample_count = None;
    while pos < block.len() {
        let (id, len) = varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        if !seen.insert(id) {
            return Err(LocmafError::DuplicateFieldId(id));
        }
        // full header の種別制約 (§7.3, §10.1)
        if id == FIELD_MFHD_SEQUENCE_NUMBER_STEP || id == FIELD_DELTA_DELETED_LOCMAF_IDS {
            return Err(LocmafError::InvalidHeaderKind(id));
        }
        if id % 2 == 0 {
            let (raw, len) =
                varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
            pos += len;
            if id == FIELD_TRUN_SAMPLE_COUNT {
                sample_count_raw = Some(raw);
            }
            continue;
        }
        let (byte_length, len) =
            varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        let byte_length = varint::checked_len(byte_length, block.len() - pos)
            .map_err(|_| LocmafError::UnexpectedEof)?;
        let bytes = &block[pos..pos + byte_length];
        pos += byte_length;
        match id {
            FIELD_TRUN_SAMPLE_SIZES => sample_sizes_present = true,
            FIELD_SENC_SUBSAMPLE_COUNT => subsample_count = Some(bytes),
            _ => {}
        }
    }
    let sample_count_raw =
        sample_count_raw.ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
    let sample_count = u32::try_from(sample_count_raw)
        .map_err(|_| LocmafError::InvalidFieldValue(FIELD_TRUN_SAMPLE_COUNT))?;
    if sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }
    let n = sample_count as usize;
    if n == 0 && sample_sizes_present {
        // n == 0 では ID 1 自体が malformed である (§10.3, §11.2)
        return Err(LocmafError::InvalidListLength);
    }
    let mut subsample_total = 0u64;
    if let Some(bytes) = subsample_count {
        let mut rest = bytes;
        let mut count = 0usize;
        while !rest.is_empty() {
            let (raw, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
            let value = u16::try_from(raw)
                .map_err(|_| LocmafError::InvalidFieldValue(FIELD_SENC_SUBSAMPLE_COUNT))?;
            subsample_total = subsample_total.saturating_add(u64::from(value));
            count += 1;
            rest = &rest[len..];
        }
        if count != n {
            return Err(LocmafError::InvalidListLength);
        }
    }
    if subsample_total > MAX_SUBSAMPLE_TOTAL as u64 {
        // 1 sample あたり 42 個を超える場合、aux_size が 8 bit に収まらない (§15.8)
        return Err(LocmafError::InvalidCenc);
    }
    Ok(FullHeaderListBounds {
        sample_sizes: if n == 0 { 0 } else { n - 1 },
        per_sample: n,
        subsample_total: subsample_total as usize,
    })
}

/// full header のリスト field の期待要素数を返す
fn expected_full_list_len(id: u64, bounds: &FullHeaderListBounds) -> Option<usize> {
    match id {
        FIELD_TRUN_SAMPLE_SIZES => Some(bounds.sample_sizes),
        FIELD_TRUN_SAMPLE_DURATIONS
        | FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS
        | FIELD_TRUN_SAMPLE_FLAGS
        | FIELD_SENC_SUBSAMPLE_COUNT => Some(bounds.per_sample),
        FIELD_SENC_BYTES_OF_CLEAR_DATA | FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
            Some(bounds.subsample_total)
        }
        _ => None,
    }
}

/// full header のリスト要素の幅を、要素を確保せずに検証する
///
/// full_state_from_fields の型変換と同じ幅を、リスト長の検証より先に確かめる。
fn validate_full_list_values(id: u64, bytes: &[u8]) -> Result<(), LocmafError> {
    let mut rest = bytes;
    while !rest.is_empty() {
        let (raw, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
        rest = &rest[len..];
        let valid = match id {
            FIELD_TRUN_SAMPLE_SIZES
            | FIELD_TRUN_SAMPLE_DURATIONS
            | FIELD_TRUN_SAMPLE_FLAGS
            | FIELD_SENC_BYTES_OF_PROTECTED_DATA => u32::try_from(raw).is_ok(),
            FIELD_SENC_SUBSAMPLE_COUNT | FIELD_SENC_BYTES_OF_CLEAR_DATA => {
                u16::try_from(raw).is_ok()
            }
            FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => i32::try_from(zigzag_decode(raw)).is_ok(),
            _ => true,
        };
        if !valid {
            return Err(LocmafError::InvalidFieldValue(id));
        }
    }
    Ok(())
}

/// 長さ付きの vi64 列の要素数を数える
///
/// リストの要素を確保する前に、wire の要素数が期待値と一致するかを確かめるために使う。
fn count_vi64_elements(bytes: &[u8]) -> Result<usize, LocmafError> {
    let mut rest = bytes;
    let mut count = 0usize;
    while !rest.is_empty() {
        let (_, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
        count += 1;
        rest = &rest[len..];
    }
    Ok(count)
}

/// property block を解析する
///
/// draft-einarsson-moq-locmaf-02 §7.3: field ID の偶奇で値の framing が決まる。未知の
/// field ID は framing に従って読み飛ばし、保持しない。同じ field ID の重複は拒否する。
/// full / delta の種別に対して現れてはならない field ID も拒否する。
///
/// full header のリストは trunSampleCount から決まる期待要素数を先に照合してから
/// 確保する (§10.3, §18)。delta header のリストは参照状態が必要なため、要素を
/// 復号せず wire bytes のまま保持し、[`LocmafGroupState::apply`] で境界してから復号する。
fn parse_header_fields(
    block: &[u8],
    kind: LocmafHeaderKind,
) -> Result<Vec<HeaderField>, LocmafError> {
    // full header は trunSampleCount が同じ block にあるため、リストの要素を
    // 確保する前に境界を決められる (§10.3, §18)
    let full_bounds = match kind {
        LocmafHeaderKind::Full => Some(full_header_list_bounds(block)?),
        LocmafHeaderKind::Delta => None,
    };
    let mut fields = Vec::new();
    let mut seen = HashSet::new();
    let mut pos = 0;
    while pos < block.len() {
        let (id, len) = varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        if !seen.insert(id) {
            return Err(LocmafError::DuplicateFieldId(id));
        }
        // full / delta の種別制約 (§7.3, §10.1)
        match kind {
            LocmafHeaderKind::Full
                if id == FIELD_MFHD_SEQUENCE_NUMBER_STEP
                    || id == FIELD_DELTA_DELETED_LOCMAF_IDS =>
            {
                return Err(LocmafError::InvalidHeaderKind(id));
            }
            LocmafHeaderKind::Delta
                if id == FIELD_TFDT_BASE_MEDIA_DECODE_TIME || id == FIELD_MFHD_SEQUENCE_NUMBER =>
            {
                return Err(LocmafError::InvalidHeaderKind(id));
            }
            _ => {}
        }
        if id % 2 == 0 {
            let (raw, len) =
                varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
            pos += len;
            if !is_known_even_field(id) {
                // 未知の偶数 ID はスカラー 1 個として読み飛ばす (§7.3)
                continue;
            }
            let value = match kind {
                LocmafHeaderKind::Full => FieldValue::Scalar(raw),
                LocmafHeaderKind::Delta => FieldValue::SignedScalar(zigzag_decode(raw)),
            };
            fields.push(HeaderField { id, value });
            continue;
        }

        let (byte_length, len) =
            varint::decode(&block[pos..]).map_err(|_| LocmafError::UnexpectedEof)?;
        pos += len;
        let byte_length = varint::checked_len(byte_length, block.len() - pos)
            .map_err(|_| LocmafError::UnexpectedEof)?;
        let bytes = &block[pos..pos + byte_length];
        pos += byte_length;
        if !is_known_odd_field(id) {
            // 未知の奇数 ID は長さ付きバイト列として読み飛ばす (§7.3)
            continue;
        }
        let value = match (kind, id) {
            (_, FIELD_SENC_INITIALIZATION_VECTOR) => FieldValue::Bytes(bytes.to_vec()),
            (LocmafHeaderKind::Full, _) => {
                // full_state_from_fields と同じ幅の検証を、リスト長の検証より先に
                // 行う (要素を確保せずに走査する)
                validate_full_list_values(id, bytes)?;
                let expected = full_bounds
                    .as_ref()
                    .and_then(|bounds| expected_full_list_len(id, bounds))
                    .ok_or(LocmafError::InvalidFieldValue(id))?;
                if count_vi64_elements(bytes)? != expected {
                    return Err(LocmafError::InvalidListLength);
                }
                match id {
                    // ID 5 は full / delta のどちらでも zigzag vi64 (§7.3)
                    FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
                        FieldValue::SignedList(decode_signed_list(bytes)?)
                    }
                    // それ以外の既知リストは full では絶対値 (§7.3)
                    _ => FieldValue::UnsignedList(decode_unsigned_list(bytes)?),
                }
            }
            (LocmafHeaderKind::Delta, FIELD_DELTA_DELETED_LOCMAF_IDS) => {
                // ID 27 の要素は zigzag ではない符号なし vi64 (§10.5)
                FieldValue::UnsignedListBytes(bytes.to_vec())
            }
            // delta header のリストは参照状態の trunSampleCount で長さを決めるまで
            // 復号しない (§10.3, §18)
            (LocmafHeaderKind::Delta, _) => FieldValue::SignedListBytes(bytes.to_vec()),
        };
        fields.push(HeaderField { id, value });
    }
    // 正規形は ID 昇順である (§15.9)。decode でも昇順に整えておく。
    fields.sort_by_key(|field| field.id);
    Ok(fields)
}

/// 本実装が解釈する偶数 ID の field か
fn is_known_even_field(id: u64) -> bool {
    matches!(
        id,
        FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX
            | FIELD_TFHD_DEFAULT_SAMPLE_DURATION
            | FIELD_TFHD_DEFAULT_SAMPLE_SIZE
            | FIELD_TFHD_DEFAULT_SAMPLE_FLAGS
            | FIELD_TFDT_BASE_MEDIA_DECODE_TIME
            | FIELD_TRUN_FIRST_SAMPLE_FLAGS
            | FIELD_TRUN_SAMPLE_COUNT
            | FIELD_SENC_PER_SAMPLE_IV_SIZE
            | FIELD_MFHD_SEQUENCE_NUMBER
            | FIELD_MFHD_SEQUENCE_NUMBER_STEP
    )
}

/// 本実装が解釈する奇数 ID の field か
fn is_known_odd_field(id: u64) -> bool {
    matches!(
        id,
        FIELD_TRUN_SAMPLE_SIZES
            | FIELD_TRUN_SAMPLE_DURATIONS
            | FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS
            | FIELD_TRUN_SAMPLE_FLAGS
            | FIELD_SENC_INITIALIZATION_VECTOR
            | FIELD_SENC_SUBSAMPLE_COUNT
            | FIELD_SENC_BYTES_OF_CLEAR_DATA
            | FIELD_SENC_BYTES_OF_PROTECTED_DATA
            | FIELD_DELTA_DELETED_LOCMAF_IDS
    )
}

/// 解析した header field を kind に応じて検証する
///
/// full header は必須 field とリスト長を含めて完全に検証できる。delta header は参照状態が
/// 無いとリスト長を決められないため、ここでは値の型だけを確認する。
fn validate_header_fields(
    fields: &[HeaderField],
    kind: LocmafHeaderKind,
) -> Result<(), LocmafError> {
    match kind {
        LocmafHeaderKind::Full => {
            // full header の必須 field (ID 14, ID 10) とリスト長を検証する
            full_state_from_fields(fields)?;
            Ok(())
        }
        LocmafHeaderKind::Delta => {
            for field in fields {
                let expected = match field.id {
                    FIELD_SENC_INITIALIZATION_VECTOR => matches!(field.value, FieldValue::Bytes(_)),
                    FIELD_DELTA_DELETED_LOCMAF_IDS => {
                        matches!(field.value, FieldValue::UnsignedListBytes(_))
                    }
                    id if id % 2 == 0 => matches!(field.value, FieldValue::SignedScalar(_)),
                    _ => matches!(field.value, FieldValue::SignedListBytes(_)),
                };
                if !expected {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
            }
            Ok(())
        }
    }
}

/// genBox の payload が LOCMAF の payload 構造を満たすか検証する
///
/// draft-einarsson-moq-locmaf-02 §8.1: uuid box の 16 バイト usertype は payload の先頭に
/// 置かなければならない。それ以外の box の構造は ISO BMFF の責務であり、本モジュールでは
/// 検証しない。
fn validate_gen_box_payload(box_name: &[u8; 4], payload_len: usize) -> Result<(), LocmafError> {
    if box_name == b"uuid" && payload_len < 16 {
        return Err(LocmafError::InvalidBoxSize);
    }
    Ok(())
}

/// rawBoxes の boxes が完全な ISO BMFF box の列か検証する
///
/// draft-einarsson-moq-locmaf-02 §9.1 / §18: 各 box の size は 8 以上で、ISO の size escape
/// (0 = ファイル末尾まで、1 = 64 bit largesize) を使わず、サイズの合計が boxes の長さと
/// ちょうど一致しなければならない。
fn validate_raw_boxes(boxes: &[u8]) -> Result<(), LocmafError> {
    if boxes.is_empty() {
        return Err(LocmafError::RawBoxesEmpty);
    }
    let mut pos = 0;
    while pos < boxes.len() {
        if boxes.len() - pos < 8 {
            return Err(LocmafError::InvalidBoxSize);
        }
        let size = u32::from_be_bytes(
            boxes[pos..pos + 4]
                .try_into()
                .map_err(|_| LocmafError::InvalidBoxSize)?,
        );
        if size == 0 || size == 1 {
            return Err(LocmafError::InvalidBoxSize);
        }
        let size = size as usize;
        if size < 8 || size > boxes.len() - pos {
            return Err(LocmafError::InvalidBoxSize);
        }
        let box_name: [u8; 4] = boxes[pos + 4..pos + 8]
            .try_into()
            .map_err(|_| LocmafError::InvalidBoxSize)?;
        // uuid box は box header 8 バイト + usertype 16 バイトを最低限持つ
        // (§9.1, §18, ISO/IEC 14496-12 の uuid box)
        if &box_name == b"uuid" && size < 24 {
            return Err(LocmafError::InvalidBoxSize);
        }
        pos += size;
    }
    Ok(())
}

// ─── in-group 参照状態と delta の適用 ───────────────────────────────────────

/// 1 つの chunk で表現された field の絶対値
///
/// delta header の参照状態である。effective 値ではなく「前の chunk が表現した field」を
/// 保持する (draft-einarsson-moq-locmaf-02 §12.1)。field が無い場合は、その field の
/// 解釈ごとの既定値 (trex 由来など) にフォールバックする。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StateFields {
    /// ID 1: trunSampleSizes (先頭 n-1 sample 分)
    sample_sizes: Option<Vec<u32>>,
    /// ID 2: tfhdSampleDescriptionIndex
    sample_description_index: Option<u32>,
    /// ID 3: trunSampleDurations
    sample_durations: Option<Vec<u32>>,
    /// ID 4: tfhdDefaultSampleDuration
    default_sample_duration: Option<u32>,
    /// ID 5: trunSampleCompositionTimeOffsets
    composition_time_offsets: Option<Vec<i32>>,
    /// ID 6: tfhdDefaultSampleSize
    default_sample_size: Option<u32>,
    /// ID 7: trunSampleFlags
    sample_flags: Option<Vec<u32>>,
    /// ID 8: tfhdDefaultSampleFlags
    default_sample_flags: Option<u32>,
    /// ID 9: sencInitializationVector
    initialization_vector: Option<Vec<u8>>,
    /// ID 11: sencSubsampleCount
    subsample_count: Option<Vec<u16>>,
    /// ID 12: trunFirstSampleFlags
    first_sample_flags: Option<u32>,
    /// ID 13: sencBytesOfClearData
    bytes_of_clear_data: Option<Vec<u16>>,
    /// ID 14: trunSampleCount
    sample_count: Option<u32>,
    /// ID 15: sencBytesOfProtectedData
    bytes_of_protected_data: Option<Vec<u32>>,
    /// ID 16: sencPerSampleIVSize
    per_sample_iv_size: Option<u8>,
}

/// full header から復元した参照状態
#[derive(Debug, Clone, PartialEq, Eq)]
struct FullState {
    /// 表現された field
    fields: StateFields,
    /// ID 10 の値
    base_media_decode_time: u64,
    /// ID 18 の値 (無ければ 0)
    sequence_number: u32,
}

impl StateFields {
    /// delta の削除 marker で指定された field を落とす
    fn clear(&mut self, id: u64) {
        match id {
            FIELD_TRUN_SAMPLE_SIZES => self.sample_sizes = None,
            FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX => self.sample_description_index = None,
            FIELD_TRUN_SAMPLE_DURATIONS => self.sample_durations = None,
            FIELD_TFHD_DEFAULT_SAMPLE_DURATION => self.default_sample_duration = None,
            FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => self.composition_time_offsets = None,
            FIELD_TFHD_DEFAULT_SAMPLE_SIZE => self.default_sample_size = None,
            FIELD_TRUN_SAMPLE_FLAGS => self.sample_flags = None,
            FIELD_TFHD_DEFAULT_SAMPLE_FLAGS => self.default_sample_flags = None,
            FIELD_SENC_INITIALIZATION_VECTOR => self.initialization_vector = None,
            FIELD_SENC_SUBSAMPLE_COUNT => self.subsample_count = None,
            FIELD_TRUN_FIRST_SAMPLE_FLAGS => self.first_sample_flags = None,
            FIELD_SENC_BYTES_OF_CLEAR_DATA => self.bytes_of_clear_data = None,
            FIELD_SENC_BYTES_OF_PROTECTED_DATA => self.bytes_of_protected_data = None,
            FIELD_SENC_PER_SAMPLE_IV_SIZE => self.per_sample_iv_size = None,
            // ID 14 (sample count) は既定値が無く削除できないため、削除 marker の適用時に
            // apply_delta_fields が拒否する。ここでは未知 ID と ID 14 を無視する。
            _ => {}
        }
    }

    /// CENC の field を 1 つでも表現しているか
    fn has_cenc_fields(&self) -> bool {
        self.initialization_vector.is_some()
            || self.subsample_count.is_some()
            || self.bytes_of_clear_data.is_some()
            || self.bytes_of_protected_data.is_some()
            || self.per_sample_iv_size.is_some()
    }

    /// sample_count と各リストの長さが整合するか検証する
    fn validate_list_lengths(&self, sample_count: u32) -> Result<(), LocmafError> {
        let n = sample_count as usize;
        for list in [
            self.sample_durations.as_ref().map(Vec::len),
            self.composition_time_offsets.as_ref().map(Vec::len),
            self.sample_flags.as_ref().map(Vec::len),
            self.subsample_count.as_ref().map(Vec::len),
        ]
        .into_iter()
        .flatten()
        {
            if list != n {
                return Err(LocmafError::InvalidListLength);
            }
        }
        if let Some(sizes) = &self.sample_sizes {
            // draft-einarsson-moq-locmaf-02 §10.3 / §11.2: ID 1 は n-1 個で、
            // n == 0 のときは現れない
            if n == 0 || sizes.len() != n - 1 {
                return Err(LocmafError::InvalidListLength);
            }
        }
        let total = self.subsample_total()?;
        for list_len in [
            self.bytes_of_clear_data.as_ref().map(Vec::len),
            self.bytes_of_protected_data.as_ref().map(Vec::len),
        ] {
            match list_len {
                Some(len) if len == total => {}
                Some(_) => return Err(LocmafError::InvalidListLength),
                None if total != 0 => return Err(LocmafError::InvalidListLength),
                None => {}
            }
        }
        Ok(())
    }

    /// sub-sample 数の合計を返す
    fn subsample_total(&self) -> Result<usize, LocmafError> {
        let mut total = 0usize;
        if let Some(counts) = &self.subsample_count {
            for count in counts {
                total = total
                    .checked_add(*count as usize)
                    .ok_or(LocmafError::InvalidListLength)?;
            }
        }
        Ok(total)
    }

    /// effective な sample duration 列を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: field 3、field 4、trex の順にフォールバックする。
    fn effective_durations(
        &self,
        sample_count: u32,
        trex: &LocmafTrexDefaults,
    ) -> Result<Vec<u32>, LocmafError> {
        let n = sample_count as usize;
        if let Some(durations) = &self.sample_durations {
            if durations.len() != n {
                return Err(LocmafError::InvalidListLength);
            }
            return Ok(durations.clone());
        }
        let duration = self
            .default_sample_duration
            .unwrap_or(trex.default_sample_duration);
        Ok(vec![duration; n])
    }

    /// effective な sample flags 列を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: field 7、field 12 (i == 0)、field 8、trex の
    /// 順にフォールバックする。
    fn effective_flags(
        &self,
        sample_count: u32,
        trex: &LocmafTrexDefaults,
    ) -> Result<Vec<u32>, LocmafError> {
        let n = sample_count as usize;
        if let Some(flags) = &self.sample_flags {
            if flags.len() != n {
                return Err(LocmafError::InvalidListLength);
            }
            return Ok(flags.clone());
        }
        let default = self
            .default_sample_flags
            .unwrap_or(trex.default_sample_flags);
        let mut flags = vec![default; n];
        if let Some(first) = self.first_sample_flags
            && !flags.is_empty()
        {
            flags[0] = first;
        }
        Ok(flags)
    }

    /// effective な composition time offset 列を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: field 5 が無い場合は全て 0 である。
    fn effective_composition_time_offsets(
        &self,
        sample_count: u32,
    ) -> Result<Vec<i32>, LocmafError> {
        let n = sample_count as usize;
        if let Some(offsets) = &self.composition_time_offsets {
            if offsets.len() != n {
                return Err(LocmafError::InvalidListLength);
            }
            return Ok(offsets.clone());
        }
        Ok(vec![0; n])
    }
}

/// full header の field を絶対値の参照状態に変換する
///
/// draft-einarsson-moq-locmaf-02 §11: full header は絶対値を運び、ID 14 (trunSampleCount)
/// と ID 10 (tfdtBaseMediaDecodeTime) を必ず持つ。リスト長は ID 14 から決まる。
fn full_state_from_fields(fields: &[HeaderField]) -> Result<FullState, LocmafError> {
    let mut state = StateFields::default();
    let mut base_media_decode_time = None;
    let mut sequence_number = None;
    for field in fields {
        match field.id {
            FIELD_TRUN_SAMPLE_SIZES => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.sample_sizes = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX => {
                state.sample_description_index = Some(scalar_u32(field)?);
            }
            FIELD_TRUN_SAMPLE_DURATIONS => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.sample_durations = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_TFHD_DEFAULT_SAMPLE_DURATION => {
                state.default_sample_duration = Some(scalar_u32(field)?);
            }
            FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
                let FieldValue::SignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.composition_time_offsets = Some(signed_list_i32(values, field.id)?);
            }
            FIELD_TFHD_DEFAULT_SAMPLE_SIZE => {
                state.default_sample_size = Some(scalar_u32(field)?);
            }
            FIELD_TRUN_SAMPLE_FLAGS => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.sample_flags = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_TFHD_DEFAULT_SAMPLE_FLAGS => {
                state.default_sample_flags = Some(scalar_u32(field)?);
            }
            FIELD_SENC_INITIALIZATION_VECTOR => {
                let FieldValue::Bytes(bytes) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.initialization_vector = Some(bytes.clone());
            }
            FIELD_TFDT_BASE_MEDIA_DECODE_TIME => {
                base_media_decode_time = Some(scalar_u64(field)?);
            }
            FIELD_SENC_SUBSAMPLE_COUNT => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.subsample_count = Some(unsigned_list_u16(values, field.id)?);
            }
            FIELD_TRUN_FIRST_SAMPLE_FLAGS => {
                state.first_sample_flags = Some(scalar_u32(field)?);
            }
            FIELD_SENC_BYTES_OF_CLEAR_DATA => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.bytes_of_clear_data = Some(unsigned_list_u16(values, field.id)?);
            }
            FIELD_TRUN_SAMPLE_COUNT => {
                state.sample_count = Some(scalar_u32(field)?);
            }
            FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
                let FieldValue::UnsignedList(values) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.bytes_of_protected_data = Some(unsigned_list_u32(values, field.id)?);
            }
            FIELD_SENC_PER_SAMPLE_IV_SIZE => {
                let FieldValue::Scalar(value) = &field.value else {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                };
                state.per_sample_iv_size = Some(
                    u8::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(field.id))?,
                );
            }
            FIELD_MFHD_SEQUENCE_NUMBER => {
                // draft-einarsson-moq-locmaf-02 §10.1: 0xFFFFFFFF を超える値は拒否する
                sequence_number =
                    Some(scalar_u32(field).map_err(|_| LocmafError::InvalidSequenceNumber)?);
            }
            FIELD_MFHD_SEQUENCE_NUMBER_STEP | FIELD_DELTA_DELETED_LOCMAF_IDS => {
                return Err(LocmafError::InvalidHeaderKind(field.id));
            }
            // 未知 ID は decode で保持していない
            _ => return Err(LocmafError::InvalidFieldValue(field.id)),
        }
    }

    let sample_count = state
        .sample_count
        .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
    if sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }
    let base_media_decode_time = base_media_decode_time.ok_or(
        LocmafError::MissingRequiredField(FIELD_TFDT_BASE_MEDIA_DECODE_TIME),
    )?;
    state.validate_list_lengths(sample_count)?;
    Ok(FullState {
        fields: state,
        base_media_decode_time,
        sequence_number: sequence_number.unwrap_or(0),
    })
}

/// 偶数 ID の scalar 値を u32 として取り出す
fn scalar_u32(field: &HeaderField) -> Result<u32, LocmafError> {
    let FieldValue::Scalar(value) = &field.value else {
        return Err(LocmafError::InvalidFieldValue(field.id));
    };
    u32::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(field.id))
}

/// 偶数 ID の scalar 値を u64 として取り出す
fn scalar_u64(field: &HeaderField) -> Result<u64, LocmafError> {
    match &field.value {
        FieldValue::Scalar(value) => Ok(*value),
        _ => Err(LocmafError::InvalidFieldValue(field.id)),
    }
}

/// 符号なし vi64 列を u32 の列に変換する
fn unsigned_list_u32(values: &[u64], id: u64) -> Result<Vec<u32>, LocmafError> {
    values
        .iter()
        .map(|value| u32::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(id)))
        .collect()
}

/// 符号なし vi64 列を u16 の列に変換する
fn unsigned_list_u16(values: &[u64], id: u64) -> Result<Vec<u16>, LocmafError> {
    values
        .iter()
        .map(|value| u16::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(id)))
        .collect()
}

/// 符号付き vi64 列を i32 の列に変換する
fn signed_list_i32(values: &[i64], id: u64) -> Result<Vec<i32>, LocmafError> {
    values
        .iter()
        .map(|value| i32::try_from(*value).map_err(|_| LocmafError::InvalidFieldValue(id)))
        .collect()
}

/// 削除 marker に列挙された 1 つの field ID を参照状態へ適用する
fn apply_deleted_field_id(
    state: &mut StateFields,
    step: &mut i32,
    id: u64,
) -> Result<(), LocmafError> {
    match id {
        // sample count には既定値が無いため削除できない
        FIELD_TRUN_SAMPLE_COUNT => Err(LocmafError::InvalidFieldValue(FIELD_TRUN_SAMPLE_COUNT)),
        // step は削除 marker で 0 にできる (§12.3)
        FIELD_MFHD_SEQUENCE_NUMBER_STEP => {
            *step = 0;
            Ok(())
        }
        // ID 10 / 18 は delta の表現対象ではなく、ID 27 自身も状態に無い
        FIELD_TFDT_BASE_MEDIA_DECODE_TIME
        | FIELD_MFHD_SEQUENCE_NUMBER
        | FIELD_DELTA_DELETED_LOCMAF_IDS => Ok(()),
        other => {
            state.clear(other);
            Ok(())
        }
    }
}

/// delta header の削除と差分を参照状態に適用する
///
/// draft-einarsson-moq-locmaf-02 §12.4: 削除を差分より先に適用する。リストの長さは
/// 新しい trunSampleCount から決まり、長くなった部分は絶対値、短くなった部分は切り捨てる
/// (§12.1.1)。
fn apply_delta_fields(
    state: &mut StateFields,
    fields: &[HeaderField],
    step: &mut i32,
) -> Result<(), LocmafError> {
    // 1. 削除 marker を差分より先に適用する (§12.4)
    if let Some(field) = fields
        .iter()
        .find(|field| field.id == FIELD_DELTA_DELETED_LOCMAF_IDS)
    {
        match &field.value {
            FieldValue::UnsignedList(ids) => {
                for id in ids {
                    apply_deleted_field_id(state, step, *id)?;
                }
            }
            FieldValue::UnsignedListBytes(bytes) => {
                // 削除対象の一覧を確保せず、wire の先頭から順に適用する
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (id, len) = varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
                    rest = &rest[len..];
                    apply_deleted_field_id(state, step, id)?;
                }
            }
            _ => return Err(LocmafError::InvalidFieldValue(field.id)),
        }
    }

    // 2. スカラーの差分を適用する
    for field in fields {
        if field.id % 2 != 0 {
            continue;
        }
        let FieldValue::SignedScalar(delta) = &field.value else {
            return Err(LocmafError::InvalidFieldValue(field.id));
        };
        apply_scalar_delta(state, field.id, *delta, step)?;
    }

    let sample_count = state
        .sample_count
        .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
    if sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }

    // 3. per-sample リストを依存順に適用する。ID 11 が ID 13 / 15 の長さを決める。
    for id in [
        FIELD_TRUN_SAMPLE_SIZES,
        FIELD_TRUN_SAMPLE_DURATIONS,
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
        FIELD_TRUN_SAMPLE_FLAGS,
        FIELD_SENC_SUBSAMPLE_COUNT,
    ] {
        // ID 1 だけは n-1 個で、n == 0 のときは現れない (§10.3, §11.2)
        if id == FIELD_TRUN_SAMPLE_SIZES {
            if sample_count == 0 {
                // n == 0 では ID 1 自体が malformed である。運ばれていない場合は、
                // 参照状態に残った ID 1 を切り捨てる (§12.1.1: current shorter なら
                // receiver は len(current) に切り詰める)。
                if fields
                    .iter()
                    .any(|field| field.id == FIELD_TRUN_SAMPLE_SIZES)
                {
                    return Err(LocmafError::InvalidSampleCount);
                }
                truncate_state_list(state, FIELD_TRUN_SAMPLE_SIZES, 0);
                continue;
            }
            apply_list_delta(state, fields, id, sample_count as usize - 1)?;
        } else {
            apply_list_delta(state, fields, id, sample_count as usize)?;
        }
    }
    let subsample_total = state.subsample_total()?;
    if subsample_total > MAX_SUBSAMPLE_TOTAL {
        // §15.8: 1 sample あたり 42 個を超えると、per_sample_IV_size >= 0 のもとで
        // aux_size = per_sample_IV_size + 2 + 6 * count が 255 を超える。
        // 13 / 15 のリストを確保する前に、malformed な総数をここで拒否する。
        return Err(LocmafError::InvalidCenc);
    }
    for id in [
        FIELD_SENC_BYTES_OF_CLEAR_DATA,
        FIELD_SENC_BYTES_OF_PROTECTED_DATA,
    ] {
        apply_list_delta(state, fields, id, subsample_total)?;
    }

    // 4. 生バイト列は上書きする (§12.1)
    if let Some(field) = fields
        .iter()
        .find(|field| field.id == FIELD_SENC_INITIALIZATION_VECTOR)
    {
        let FieldValue::Bytes(bytes) = &field.value else {
            return Err(LocmafError::InvalidFieldValue(field.id));
        };
        state.initialization_vector = Some(bytes.clone());
    }

    // 5. 適用後のリスト長を検証する
    state.validate_list_lengths(sample_count)?;
    Ok(())
}

/// 偶数 ID のスカラー差分を適用する
fn apply_scalar_delta(
    state: &mut StateFields,
    id: u64,
    delta: i64,
    step: &mut i32,
) -> Result<(), LocmafError> {
    match id {
        FIELD_MFHD_SEQUENCE_NUMBER_STEP => {
            let value = (*step as i64)
                .checked_add(delta)
                .ok_or(LocmafError::InvalidSequenceNumberStep)?;
            *step = i32::try_from(value).map_err(|_| LocmafError::InvalidSequenceNumberStep)?;
        }
        FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX => {
            apply_u32_delta(&mut state.sample_description_index, delta, id)?;
        }
        FIELD_TFHD_DEFAULT_SAMPLE_DURATION => {
            apply_u32_delta(&mut state.default_sample_duration, delta, id)?;
        }
        FIELD_TFHD_DEFAULT_SAMPLE_SIZE => {
            apply_u32_delta(&mut state.default_sample_size, delta, id)?;
        }
        FIELD_TFHD_DEFAULT_SAMPLE_FLAGS => {
            apply_u32_delta(&mut state.default_sample_flags, delta, id)?;
        }
        FIELD_TRUN_FIRST_SAMPLE_FLAGS => {
            apply_u32_delta(&mut state.first_sample_flags, delta, id)?;
        }
        FIELD_TRUN_SAMPLE_COUNT => {
            apply_u32_delta(&mut state.sample_count, delta, id)?;
        }
        FIELD_SENC_PER_SAMPLE_IV_SIZE => {
            let base = state.per_sample_iv_size.unwrap_or(0) as i64;
            let value = base
                .checked_add(delta)
                .ok_or(LocmafError::InvalidFieldValue(id))?;
            state.per_sample_iv_size =
                Some(u8::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
        }
        // ID 10 / 18 は delta に現れ得ない (parse で拒否済み)
        _ => {}
    }
    Ok(())
}

/// Option<u32> に差分を加える
///
/// field が無い場合の前回値は 0 である (draft-einarsson-moq-locmaf-02 §12.1)。
fn apply_u32_delta(current: &mut Option<u32>, delta: i64, id: u64) -> Result<(), LocmafError> {
    let base = current.unwrap_or(0) as i64;
    let value = base
        .checked_add(delta)
        .ok_or(LocmafError::InvalidFieldValue(id))?;
    *current = Some(u32::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    Ok(())
}

/// 参照状態のリストを新しい長さへ切り詰める
///
/// draft-einarsson-moq-locmaf-02 §12.1.1: current shorter の位置には bytes が運ばれない
/// ため、delta にそのリストが無くても継承したリストを len(current) に切り詰める。
/// ID 1 は n <= 1 で表現しないため、期待長 0 のときは field 自体を落とす (§10.3, §11.2)。
fn truncate_state_list(state: &mut StateFields, id: u64, expected_len: usize) {
    match id {
        FIELD_TRUN_SAMPLE_SIZES => {
            if expected_len == 0 {
                state.sample_sizes = None;
            } else if let Some(list) = &mut state.sample_sizes {
                list.truncate(expected_len);
            }
        }
        FIELD_TRUN_SAMPLE_DURATIONS => {
            if let Some(list) = &mut state.sample_durations {
                list.truncate(expected_len);
            }
        }
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
            if let Some(list) = &mut state.composition_time_offsets {
                list.truncate(expected_len);
            }
        }
        FIELD_TRUN_SAMPLE_FLAGS => {
            if let Some(list) = &mut state.sample_flags {
                list.truncate(expected_len);
            }
        }
        FIELD_SENC_SUBSAMPLE_COUNT => {
            if let Some(list) = &mut state.subsample_count {
                list.truncate(expected_len);
            }
        }
        FIELD_SENC_BYTES_OF_CLEAR_DATA => {
            if let Some(list) = &mut state.bytes_of_clear_data {
                list.truncate(expected_len);
            }
        }
        FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
            if let Some(list) = &mut state.bytes_of_protected_data {
                list.truncate(expected_len);
            }
        }
        _ => {}
    }
}

/// 奇数 ID のリスト差分を適用する
///
/// 新しいリスト長は `expected_len` で決まる。wire の要素数が `expected_len` と一致しない
/// 場合は malformed である。差分は前回値との和で、前回値が無い要素は絶対値として扱う。
fn apply_list_delta(
    state: &mut StateFields,
    fields: &[HeaderField],
    id: u64,
    expected_len: usize,
) -> Result<(), LocmafError> {
    let Some(field) = fields.iter().find(|field| field.id == id) else {
        // draft-einarsson-moq-locmaf-02 §12.1.1: リストが短くなったとき、current shorter の
        // 位置には bytes が運ばれない。field が delta に無くても、継承したリストを
        // 新しい長さへ切り詰める。長さが足りない場合は validate_list_lengths が拒否する。
        truncate_state_list(state, id, expected_len);
        return Ok(());
    };
    match &field.value {
        FieldValue::SignedList(values) => {
            if values.len() != expected_len {
                return Err(LocmafError::InvalidListLength);
            }
            apply_list_delta_values(state, id, values)
        }
        FieldValue::SignedListBytes(bytes) => {
            // §18: 要素を確保する前に wire の要素数を期待長へ照合する
            if count_vi64_elements(bytes)? != expected_len {
                return Err(LocmafError::InvalidListLength);
            }
            let values = decode_signed_list(bytes)?;
            apply_list_delta_values(state, id, &values)
        }
        _ => Err(LocmafError::InvalidFieldValue(id)),
    }
}

/// 復号済みの差分リストを参照状態へ適用する
fn apply_list_delta_values(
    state: &mut StateFields,
    id: u64,
    values: &[i64],
) -> Result<(), LocmafError> {
    match id {
        FIELD_TRUN_SAMPLE_SIZES => {
            state.sample_sizes = Some(delta_list_u32(&state.sample_sizes, values, id)?);
        }
        FIELD_TRUN_SAMPLE_DURATIONS => {
            state.sample_durations = Some(delta_list_u32(&state.sample_durations, values, id)?);
        }
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS => {
            state.composition_time_offsets =
                Some(delta_list_i32(&state.composition_time_offsets, values, id)?);
        }
        FIELD_TRUN_SAMPLE_FLAGS => {
            state.sample_flags = Some(delta_list_u32(&state.sample_flags, values, id)?);
        }
        FIELD_SENC_SUBSAMPLE_COUNT => {
            state.subsample_count = Some(delta_list_u16(&state.subsample_count, values, id)?);
        }
        FIELD_SENC_BYTES_OF_CLEAR_DATA => {
            state.bytes_of_clear_data =
                Some(delta_list_u16(&state.bytes_of_clear_data, values, id)?);
        }
        FIELD_SENC_BYTES_OF_PROTECTED_DATA => {
            state.bytes_of_protected_data =
                Some(delta_list_u32(&state.bytes_of_protected_data, values, id)?);
        }
        _ => return Err(LocmafError::InvalidFieldValue(id)),
    }
    Ok(())
}

/// u32 のリストに差分を適用する
fn delta_list_u32(
    previous: &Option<Vec<u32>>,
    values: &[i64],
    id: u64,
) -> Result<Vec<u32>, LocmafError> {
    let previous = previous.as_deref().unwrap_or(&[]);
    let mut result = Vec::new();
    for (index, delta) in values.iter().enumerate() {
        let base = previous.get(index).copied().unwrap_or(0) as i128;
        let value = base + *delta as i128;
        result.push(u32::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    }
    Ok(result)
}

/// u16 のリストに差分を適用する
fn delta_list_u16(
    previous: &Option<Vec<u16>>,
    values: &[i64],
    id: u64,
) -> Result<Vec<u16>, LocmafError> {
    let previous = previous.as_deref().unwrap_or(&[]);
    let mut result = Vec::new();
    for (index, delta) in values.iter().enumerate() {
        let base = previous.get(index).copied().unwrap_or(0) as i128;
        let value = base + *delta as i128;
        result.push(u16::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    }
    Ok(result)
}

/// i32 のリストに差分を適用する
fn delta_list_i32(
    previous: &Option<Vec<i32>>,
    values: &[i64],
    id: u64,
) -> Result<Vec<i32>, LocmafError> {
    let previous = previous.as_deref().unwrap_or(&[]);
    let mut result = Vec::new();
    for (index, delta) in values.iter().enumerate() {
        let base = previous.get(index).copied().unwrap_or(0) as i128;
        let value = base + *delta as i128;
        result.push(i32::try_from(value).map_err(|_| LocmafError::InvalidFieldValue(id))?);
    }
    Ok(result)
}

// ─── in-group の参照状態と decode ───────────────────────────────────────────

/// in-group の full / delta 参照状態
///
/// draft-einarsson-moq-locmaf-02 §3 / §7.1 / §12: 1 つの MOQT group の中で、full header が
/// 参照を確立し、delta header が直前の chunk との差分を運ぶ。rawBoxes Object と full
/// header は参照を reset する。呼び出し側は group ごとに本型を作り、Object を到着順に
/// [`LocmafGroupState::apply`] へ渡す。
///
/// Object 欠落の検出は session / application の責務である。欠落を検出したら
/// [`LocmafGroupState::reset`] を呼び、次の full header または rawBoxes から再開する。
#[derive(Debug, Clone)]
pub struct LocmafGroupState {
    /// 再構成の既定値
    track_defaults: LocmafTrackDefaults,
    /// in-group の参照状態 (full header または delta の適用結果)
    reference: Option<StateFields>,
    /// 直前の chunk の sequence number
    sequence_number: u32,
    /// 現在の sequence number step
    step: i32,
    /// 直前の chunk の baseMediaDecodeTime
    base_media_decode_time: u64,
    /// 直前の chunk の effective な sample duration 列
    previous_durations: Vec<u32>,
}

impl LocmafGroupState {
    /// 再構成の既定値から空の group state を作る
    pub fn new(track_defaults: LocmafTrackDefaults) -> Self {
        Self {
            track_defaults,
            reference: None,
            sequence_number: 0,
            step: 0,
            base_media_decode_time: 0,
            previous_durations: Vec::new(),
        }
    }

    /// in-group の参照状態を捨てる
    ///
    /// Object 欠落を検出した場合や、新しい group を開始する場合に呼ぶ (§3)。
    pub fn reset(&mut self) {
        self.reference = None;
        self.sequence_number = 0;
        self.step = 0;
        self.base_media_decode_time = 0;
        self.previous_durations.clear();
    }

    /// delta header を適用できる参照状態があるか
    pub fn has_reference(&self) -> bool {
        self.reference.is_some()
    }

    /// LOCMAF Object を参照状態に適用し、effective 値の chunk を返す
    ///
    /// rawBoxes Object は参照状態を reset し、`Ok(None)` を返す (§9.3)。full header は
    /// 参照を置き換え、delta header は参照との差分を適用する (§12)。参照の無い delta
    /// header は [`LocmafError::DeltaWithoutReference`] で拒否する。
    ///
    /// # Errors
    ///
    /// - Object の要素列・field・リスト長が仕様に反する
    /// - 保護されていない track に CENC の field が現れた
    /// - sample 数が実装上の防御的上限 (65,536) を超えた
    /// - delta の参照状態が無い
    pub fn apply(&mut self, object: &LocmafObject) -> Result<Option<LocmafChunk>, LocmafError> {
        let (gen_boxes, header, mdat_payload) = match &object.body {
            ObjectBody::RawBoxes(_) => {
                // rawBoxes Object は in-group の delta state を reset する (§9.3)
                self.reset();
                return Ok(None);
            }
            ObjectBody::Chunk {
                gen_boxes,
                header,
                mdat_payload,
            } => (gen_boxes, header, mdat_payload),
        };

        match header.kind {
            LocmafHeaderKind::Full => {
                let full = full_state_from_fields(&header.fields)?;
                let sample_count = full
                    .fields
                    .sample_count
                    .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;
                let chunk = build_chunk(
                    &full.fields,
                    sample_count,
                    full.base_media_decode_time,
                    full.sequence_number,
                    gen_boxes,
                    mdat_payload,
                    &self.track_defaults,
                )?;
                self.reference = Some(full.fields);
                self.sequence_number = full.sequence_number;
                self.step = 0;
                self.base_media_decode_time = full.base_media_decode_time;
                self.previous_durations = chunk.sample_durations.clone();
                Ok(Some(chunk))
            }
            LocmafHeaderKind::Delta => {
                let mut fields = self
                    .reference
                    .clone()
                    .ok_or(LocmafError::DeltaWithoutReference)?;
                let mut step = self.step;
                apply_delta_fields(&mut fields, &header.fields, &mut step)?;
                let sample_count = fields
                    .sample_count
                    .ok_or(LocmafError::MissingRequiredField(FIELD_TRUN_SAMPLE_COUNT))?;

                // draft-einarsson-moq-locmaf-02 §12.2: 直前の chunk の effective な sample
                // duration の合計を BMDT に足す
                let mut duration_sum = 0u64;
                for duration in &self.previous_durations {
                    duration_sum = duration_sum
                        .checked_add(*duration as u64)
                        .ok_or(LocmafError::ChunkMismatch)?;
                }
                let base_media_decode_time = self
                    .base_media_decode_time
                    .checked_add(duration_sum)
                    .ok_or(LocmafError::ChunkMismatch)?;
                // draft-einarsson-moq-locmaf-02 §12.3: 直前の値 + step (mod 2^32)
                let sequence_number = self.sequence_number.wrapping_add(step as u32);

                let chunk = build_chunk(
                    &fields,
                    sample_count,
                    base_media_decode_time,
                    sequence_number,
                    gen_boxes,
                    mdat_payload,
                    &self.track_defaults,
                )?;
                self.reference = Some(fields);
                self.sequence_number = sequence_number;
                self.step = step;
                self.base_media_decode_time = base_media_decode_time;
                self.previous_durations = chunk.sample_durations.clone();
                Ok(Some(chunk))
            }
        }
    }
}

/// effective 値から [`LocmafChunk`] を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §11.2 / §12.2 / §12.3 / §15.1 の派生をまとめて行い、
/// 最後に [`LocmafChunk`] の相互整合を検証する。
fn build_chunk(
    fields: &StateFields,
    sample_count: u32,
    base_media_decode_time: u64,
    sequence_number: u32,
    gen_boxes: &[LocmafGenBox],
    mdat_payload: &[u8],
    track_defaults: &LocmafTrackDefaults,
) -> Result<LocmafChunk, LocmafError> {
    let sample_durations = fields.effective_durations(sample_count, &track_defaults.trex)?;
    let sample_flags = fields.effective_flags(sample_count, &track_defaults.trex)?;
    let composition_time_offsets = fields.effective_composition_time_offsets(sample_count)?;
    let sample_sizes = derive_sample_sizes(
        fields,
        sample_count,
        mdat_payload.len(),
        &track_defaults.trex,
    )?;
    let sample_description_index = fields
        .sample_description_index
        .unwrap_or(track_defaults.trex.default_sample_description_index);
    let cenc = resolve_cenc(fields, sample_count, track_defaults)?;
    let chunk = LocmafChunk {
        sample_count,
        base_media_decode_time,
        sequence_number,
        sample_description_index,
        sample_durations,
        sample_sizes,
        sample_flags,
        composition_time_offsets,
        cenc,
        gen_boxes: gen_boxes.to_vec(),
        mdat_payload: mdat_payload.to_vec(),
    };
    validate_chunk(&chunk, track_defaults)?;
    Ok(chunk)
}

/// sample size を mdat payload の長さから導出する
///
/// draft-einarsson-moq-locmaf-02 §11.2 の分岐をそのまま実装する。ID 1 が無い場合の
/// 最終 sample size は mdat payload の長さから決まり、n == 1 では trex の既定値を参照しない。
fn derive_sample_sizes(
    fields: &StateFields,
    sample_count: u32,
    mdat_payload_len: usize,
    trex: &LocmafTrexDefaults,
) -> Result<Vec<u32>, LocmafError> {
    let n = sample_count as usize;
    let payload_len = mdat_payload_len as u64;
    if payload_len > MAX_MDAT_PAYLOAD {
        return Err(LocmafError::MdatTooLarge);
    }
    if n == 0 {
        // draft-einarsson-moq-locmaf-02 §11.2: n == 0 なら mdat payload も空でなければ
        // ならず、trunSampleSizes を持てない
        if fields.sample_sizes.is_some() {
            return Err(LocmafError::InvalidSampleCount);
        }
        if payload_len != 0 {
            return Err(LocmafError::InvalidSampleSize);
        }
        return Ok(Vec::new());
    }

    if n == 1 {
        // draft-einarsson-moq-locmaf-02 §11.2 の「n == 1 では ID 1 / ID 6 を省略する」は
        // encoder に対する MUST であり、同じ節の受信側 MUST reject 一覧には含まれない。
        // 受信側は、値が P と矛盾しない decode 等価な冗長 field を受理する。ID 1 が
        // present な場合は §11.2 の MUST NOT consult に従い ID 6 を参照しない。
        if let Some(listed) = &fields.sample_sizes {
            if !listed.is_empty() {
                return Err(LocmafError::InvalidListLength);
            }
            // §11.2: ID 1 が present なら、その chunk では ID 6 などの他の size 源を
            // 参照してはならない (MUST NOT)。n == 1 の ID 1 は空リストなので size は P。
        } else if let Some(size) = fields.default_sample_size
            && u64::from(size) != payload_len
        {
            return Err(LocmafError::InvalidSampleSize);
        }
        let size = u32::try_from(payload_len).map_err(|_| LocmafError::InvalidSampleSize)?;
        return Ok(vec![size]);
    }

    if let Some(listed) = &fields.sample_sizes {
        if listed.len() != n - 1 {
            return Err(LocmafError::InvalidListLength);
        }
        let mut sum = 0u64;
        for size in listed {
            sum = sum
                .checked_add(*size as u64)
                .ok_or(LocmafError::InvalidSampleSize)?;
        }
        if sum > payload_len {
            return Err(LocmafError::InvalidSampleSize);
        }
        let last = payload_len - sum;
        let last = u32::try_from(last).map_err(|_| LocmafError::InvalidSampleSize)?;
        let mut sizes = listed.clone();
        sizes.push(last);
        return Ok(sizes);
    }

    if let Some(size) = fields.default_sample_size {
        let expected = (n as u64)
            .checked_mul(size as u64)
            .ok_or(LocmafError::InvalidSampleSize)?;
        if expected != payload_len {
            return Err(LocmafError::InvalidSampleSize);
        }
        return Ok(vec![size; n]);
    }

    if trex.default_sample_size != 0 {
        let size = trex.default_sample_size;
        let expected = (n as u64)
            .checked_mul(size as u64)
            .ok_or(LocmafError::InvalidSampleSize)?;
        if expected != payload_len {
            return Err(LocmafError::InvalidSampleSize);
        }
        return Ok(vec![size; n]);
    }

    if payload_len == 0 {
        // 0 サイズの sample を n 個運ぶ event track など (§11.2)
        return Ok(vec![0; n]);
    }

    Err(LocmafError::InvalidSampleSize)
}

/// 参照状態から effective な CENC 情報を解決する
///
/// draft-einarsson-moq-locmaf-02 §15.8: per-sample IV サイズは ID 16、無ければ tenc の
/// 既定値を使う。保護されていない track に CENC の field が現れた場合は拒否する (§10.4)。
/// n == 0 の chunk は per-sample の補助情報を持たず、`None` を返す。
fn resolve_cenc(
    fields: &StateFields,
    sample_count: u32,
    track_defaults: &LocmafTrackDefaults,
) -> Result<Option<LocmafCenc>, LocmafError> {
    if !fields.has_cenc_fields() {
        // CENC field を持たない chunk は、保護されていない track と、per-sample IV を
        // 必要としない protected track (cbcs の constant IV) では正当である。
        // draft-einarsson-moq-locmaf-02 §13.1: per-sample IV を持つ scheme (cenc / cbc1 /
        // cens) は every chunk で sencInitializationVector (ID 9) を運ぶ。tenc の既定 IV
        // サイズが 0 より大きいのに CENC field が 1 つも無い chunk は malformed である。
        let Some(tenc) = track_defaults
            .tenc
            .as_ref()
            .filter(|tenc| tenc.default_is_protected)
        else {
            return Ok(None);
        };
        if sample_count > 0 && tenc.default_per_sample_iv_size > 0 {
            return Err(LocmafError::InvalidCenc);
        }
        return Ok(None);
    }
    let tenc = track_defaults.protected_tenc()?;
    let per_sample_iv_size = fields
        .per_sample_iv_size
        .unwrap_or(tenc.default_per_sample_iv_size);
    let initialization_vectors = fields.initialization_vector.clone().unwrap_or_default();
    let expected_iv_len = (sample_count as usize)
        .checked_mul(per_sample_iv_size as usize)
        .ok_or(LocmafError::InvalidCenc)?;
    if initialization_vectors.len() != expected_iv_len {
        return Err(LocmafError::InvalidCenc);
    }
    if sample_count == 0 {
        // per-sample の値が無いため、再構成対象の CENC box は無い
        return Ok(None);
    }
    let map_present = fields.subsample_count.is_some()
        || fields.bytes_of_clear_data.is_some()
        || fields.bytes_of_protected_data.is_some();
    let subsample_map = if map_present {
        let counts = fields.subsample_count.clone().unwrap_or_default();
        if counts.len() != sample_count as usize {
            return Err(LocmafError::InvalidCenc);
        }
        let total = fields.subsample_total()?;
        let bytes_of_clear_data = fields.bytes_of_clear_data.clone().unwrap_or_default();
        let bytes_of_protected_data = fields.bytes_of_protected_data.clone().unwrap_or_default();
        if bytes_of_clear_data.len() != total || bytes_of_protected_data.len() != total {
            return Err(LocmafError::InvalidCenc);
        }
        Some(LocmafSubsampleMap {
            counts,
            bytes_of_clear_data,
            bytes_of_protected_data,
        })
    } else {
        None
    };
    // per_sample_iv_size == 0 で subsample map も無い場合、tenc の既定値も 0 なら
    // 明示的な上書きは情報を持たないため、CENC 情報なしとして扱う。
    if per_sample_iv_size == 0 && subsample_map.is_none() && tenc.default_per_sample_iv_size == 0 {
        return Ok(None);
    }
    // tenc の既定値と異なる明示的な 0 は「per-sample 補助情報なし」を表し、再構成時に
    // CENC box を出さない。
    Ok(Some(LocmafCenc {
        per_sample_iv_size,
        initialization_vectors,
        subsample_map,
    }))
}

// ─── encode ────────────────────────────────────────────────────────────────

impl LocmafObject {
    /// LOCMAF Object payload をエンコードする
    ///
    /// rawBoxes Object は [`ELEMENT_TYPE_RAW_BOXES`] と boxes の bytes をそのまま書き出す
    /// (§9.4)。moof を持つ Object は genBox 列、locmafHeader、mdat payload の順に書き出す。
    /// property block の field ID は昇順、vi64 は最短形になる (§15.9)。
    ///
    /// [`LocmafObject::decode`] で解釈しなかった未知の field ID は出力に含まれない。
    /// field ID の昇順化、`properties_length` と vi64 の最短形への再計算も行うため、
    /// decode した Object を encode した bytes は入力と一致しないことがある。
    ///
    /// # Errors
    ///
    /// - rawBoxes の boxes が不正: [`LocmafError::RawBoxesEmpty`] /
    ///   [`LocmafError::InvalidBoxSize`]
    /// - genBox の box_size が 32 bit を超える、再構成した box のサイズが 32 bit を超える:
    ///   [`LocmafError::BoxSizeOverflow`]
    /// - header kind に対して現れてはならない field、field ID と値の種類の不一致:
    ///   [`LocmafError::InvalidHeaderKind`] / [`LocmafError::InvalidFieldValue`]
    pub fn encode(&self) -> Result<Vec<u8>, LocmafError> {
        let mut buf = Vec::new();
        match &self.body {
            ObjectBody::RawBoxes(boxes) => {
                validate_raw_boxes(boxes)?;
                varint::encode(ELEMENT_TYPE_RAW_BOXES, &mut buf);
                buf.extend_from_slice(boxes);
            }
            ObjectBody::Chunk {
                gen_boxes,
                header,
                mdat_payload,
            } => {
                for gen_box in gen_boxes {
                    encode_gen_box(gen_box, &mut buf)?;
                }
                encode_header(header, &mut buf)?;
                buf.extend_from_slice(mdat_payload);
            }
        }
        Ok(buf)
    }
}

/// genBox 要素を書き出す
fn encode_gen_box(gen_box: &LocmafGenBox, buf: &mut Vec<u8>) -> Result<(), LocmafError> {
    // 上限・uuid usertype・payload 長の検証を 1 箇所に集約する
    gen_box.reconstructed_len()?;
    let box_size = 4u64
        .checked_add(gen_box.payload.len() as u64)
        .ok_or(LocmafError::BoxSizeOverflow)?;
    varint::encode(ELEMENT_TYPE_GEN_BOX, buf);
    varint::encode(box_size, buf);
    buf.extend_from_slice(&gen_box.box_name);
    buf.extend_from_slice(&gen_box.payload);
    Ok(())
}

/// locmafHeader 要素を書き出す
fn encode_header(header: &Header, buf: &mut Vec<u8>) -> Result<(), LocmafError> {
    let element_type = match header.kind {
        LocmafHeaderKind::Full => ELEMENT_TYPE_FULL_HEADER,
        LocmafHeaderKind::Delta => ELEMENT_TYPE_DELTA_HEADER,
    };
    varint::encode(element_type, buf);

    // 正規形は field ID の昇順である (§15.9)
    let mut fields: Vec<&HeaderField> = header.fields.iter().collect();
    fields.sort_by_key(|field| field.id);

    let mut block = Vec::new();
    for field in fields {
        // full / delta の種別制約 (§7.3)
        match header.kind {
            LocmafHeaderKind::Full
                if field.id == FIELD_MFHD_SEQUENCE_NUMBER_STEP
                    || field.id == FIELD_DELTA_DELETED_LOCMAF_IDS =>
            {
                return Err(LocmafError::InvalidHeaderKind(field.id));
            }
            LocmafHeaderKind::Delta
                if field.id == FIELD_TFDT_BASE_MEDIA_DECODE_TIME
                    || field.id == FIELD_MFHD_SEQUENCE_NUMBER =>
            {
                return Err(LocmafError::InvalidHeaderKind(field.id));
            }
            _ => {}
        }
        varint::encode(field.id, &mut block);
        if field.id % 2 == 0 {
            let value = match (header.kind, &field.value) {
                (LocmafHeaderKind::Full, FieldValue::Scalar(value)) => *value,
                (LocmafHeaderKind::Delta, FieldValue::SignedScalar(value)) => zigzag_encode(*value),
                _ => return Err(LocmafError::InvalidFieldValue(field.id)),
            };
            varint::encode(value, &mut block);
            continue;
        }
        let (length, bytes) = match &field.value {
            FieldValue::Bytes(bytes) => {
                if field.id != FIELD_SENC_INITIALIZATION_VECTOR {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                let mut encoded = Vec::new();
                encoded.extend_from_slice(bytes);
                (encoded.len(), encoded)
            }
            FieldValue::UnsignedList(values) => {
                if field.id == FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                let mut encoded = Vec::new();
                for value in values {
                    varint::encode(*value, &mut encoded);
                }
                (encoded.len(), encoded)
            }
            FieldValue::SignedList(values) => {
                if field.id == FIELD_SENC_INITIALIZATION_VECTOR {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                let mut encoded = Vec::new();
                for value in values {
                    varint::encode(zigzag_encode(*value), &mut encoded);
                }
                (encoded.len(), encoded)
            }
            FieldValue::UnsignedListBytes(bytes) => {
                if field.id != FIELD_DELTA_DELETED_LOCMAF_IDS
                    || header.kind != LocmafHeaderKind::Delta
                {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                // 非最小の vi64 を最短形へ正規化して書き直す
                let mut encoded = Vec::new();
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (value, len) =
                        varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
                    varint::encode(value, &mut encoded);
                    rest = &rest[len..];
                }
                (encoded.len(), encoded)
            }
            FieldValue::SignedListBytes(bytes) => {
                if field.id == FIELD_SENC_INITIALIZATION_VECTOR
                    || header.kind != LocmafHeaderKind::Delta
                {
                    return Err(LocmafError::InvalidFieldValue(field.id));
                }
                // 非最小の vi64 を最短形へ正規化して書き直す
                let mut encoded = Vec::new();
                let mut rest = bytes.as_slice();
                while !rest.is_empty() {
                    let (raw, len) =
                        varint::decode(rest).map_err(|_| LocmafError::UnexpectedEof)?;
                    varint::encode(zigzag_encode(zigzag_decode(raw)), &mut encoded);
                    rest = &rest[len..];
                }
                (encoded.len(), encoded)
            }
            FieldValue::Scalar(_) | FieldValue::SignedScalar(_) => {
                return Err(LocmafError::InvalidFieldValue(field.id));
            }
        };
        varint::encode(length as u64, &mut block);
        block.extend_from_slice(&bytes);
    }

    varint::encode(block.len() as u64, buf);
    buf.extend_from_slice(&block);
    Ok(())
}

impl LocmafGroupState {
    /// effective 値の chunk から full header の Object を組み立てる
    ///
    /// draft-einarsson-moq-locmaf-02 §11.1 の emission rule に従って必要最小限の field を
    /// 出し、参照状態をこの chunk で置き換える。group の先頭、rawBoxes の直後、timeline の
    /// 不連続では呼び出し側が本メソッドを選ぶ (§7.1, §12.2)。
    ///
    /// # Errors
    ///
    /// - chunk のフィールドが相互に矛盾する、sample size の合計が mdat payload と
    ///   一致しない、sample 数が実装上限を超える: [`LocmafError::InvalidSampleSize`] /
    ///   [`LocmafError::InvalidSampleCount`] / [`LocmafError::ChunkMismatch`]
    /// - CENC の幅や合計が範囲外、protected track で per-sample IV が必要なのに CENC
    ///   情報が無い: [`LocmafError::InvalidCenc`]
    /// - 再構成対象の CENC field が保護されていない track にある:
    ///   [`LocmafError::CencOnUnprotectedTrack`]
    /// - genBox のサイズが不正、box または mdat が 32 bit のサイズに収まらない:
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::BoxSizeOverflow`] /
    ///   [`LocmafError::MdatTooLarge`]
    pub fn encode_full(&mut self, chunk: &LocmafChunk) -> Result<LocmafObject, LocmafError> {
        validate_chunk(chunk, &self.track_defaults)?;
        let fields = canonical_full_fields(chunk, &self.track_defaults)?;
        let full = full_state_from_fields(&fields)?;
        let header = Header {
            kind: LocmafHeaderKind::Full,
            fields,
        };
        self.reference = Some(full.fields);
        self.sequence_number = chunk.sequence_number;
        self.step = 0;
        self.base_media_decode_time = chunk.base_media_decode_time;
        self.previous_durations = chunk.sample_durations.clone();
        Ok(LocmafObject {
            body: ObjectBody::Chunk {
                gen_boxes: chunk.gen_boxes.clone(),
                header,
                mdat_payload: chunk.mdat_payload.clone(),
            },
        })
    }

    /// effective 値の chunk から delta header の Object を組み立てる
    ///
    /// draft-einarsson-moq-locmaf-02 §12 / §15.9: 参照状態から変わった field だけを出し、
    /// 参照状態から消えた field は `deltaDeletedLocmafIDs` で削除する。
    ///
    /// # Errors
    ///
    /// - 参照状態が無い: [`LocmafError::DeltaWithoutReference`]
    /// - chunk の BMDT が §12.2 の導出値と一致しない (full header を使うべき):
    ///   [`LocmafError::ChunkMismatch`]
    /// - chunk のフィールドが相互に矛盾する、sample 数が実装上限を超える:
    ///   [`LocmafError::InvalidSampleSize`] / [`LocmafError::InvalidSampleCount`]
    /// - CENC の幅や合計が範囲外、protected track で per-sample IV が必要なのに CENC
    ///   情報が無い: [`LocmafError::InvalidCenc`]
    /// - 再構成対象の CENC field が保護されていない track にある:
    ///   [`LocmafError::CencOnUnprotectedTrack`]
    /// - genBox のサイズが不正、box または mdat が 32 bit のサイズに収まらない:
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::BoxSizeOverflow`] /
    ///   [`LocmafError::MdatTooLarge`]
    pub fn encode_delta(&mut self, chunk: &LocmafChunk) -> Result<LocmafObject, LocmafError> {
        validate_chunk(chunk, &self.track_defaults)?;
        let old = self
            .reference
            .clone()
            .ok_or(LocmafError::DeltaWithoutReference)?;
        let fields = canonical_full_fields(chunk, &self.track_defaults)?;
        let new = full_state_from_fields(&fields)?.fields;
        // draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
        // duration の合計から導出される。ずれた chunk は full header で出す MUST があるため、
        // delta として受け付けない。
        let mut duration_sum = 0u64;
        for duration in &self.previous_durations {
            duration_sum = duration_sum
                .checked_add(*duration as u64)
                .ok_or(LocmafError::ChunkMismatch)?;
        }
        let derived_decode_time = self
            .base_media_decode_time
            .checked_add(duration_sum)
            .ok_or(LocmafError::ChunkMismatch)?;
        if derived_decode_time != chunk.base_media_decode_time {
            return Err(LocmafError::ChunkMismatch);
        }
        // draft-einarsson-moq-locmaf-02 §12.3: sequence number の差を step にする
        let step = chunk.sequence_number.wrapping_sub(self.sequence_number) as i32;
        let delta_fields = delta_fields_from_states(&old, &new, step, self.step);
        let header = Header {
            kind: LocmafHeaderKind::Delta,
            fields: delta_fields,
        };
        self.reference = Some(new);
        self.sequence_number = chunk.sequence_number;
        self.step = step;
        self.base_media_decode_time = chunk.base_media_decode_time;
        self.previous_durations = chunk.sample_durations.clone();
        Ok(LocmafObject {
            body: ObjectBody::Chunk {
                gen_boxes: chunk.gen_boxes.clone(),
                header,
                mdat_payload: chunk.mdat_payload.clone(),
            },
        })
    }
}

/// full header の canonical な field 列を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §11.1 の emission rule を実装する。effective 値から
/// 必要最小限の field を出し、field ID の昇順に並べる (§15.9)。
///
/// 呼び出し側が [`validate_chunk`] を通した chunk を渡す前提である。encoder の入口で
/// 1 回だけ検証する。
fn canonical_full_fields(
    chunk: &LocmafChunk,
    track_defaults: &LocmafTrackDefaults,
) -> Result<Vec<HeaderField>, LocmafError> {
    let n = chunk.sample_count as usize;
    let trex = &track_defaults.trex;
    let mut fields = Vec::new();

    // §11.1: trunSampleCount と tfdtBaseMediaDecodeTime は必ず出す
    push_scalar_field(
        &mut fields,
        FIELD_TRUN_SAMPLE_COUNT,
        chunk.sample_count as u64,
    );
    push_scalar_field(
        &mut fields,
        FIELD_TFDT_BASE_MEDIA_DECODE_TIME,
        chunk.base_media_decode_time,
    );
    // §11.1: sequence number は 0 でなければ出す
    if chunk.sequence_number != 0 {
        push_scalar_field(
            &mut fields,
            FIELD_MFHD_SEQUENCE_NUMBER,
            chunk.sequence_number as u64,
        );
    }
    // §11.1: sample description index は trex の既定値と異なるときだけ出す。
    // n == 0 でも effective 値として表現するが、§15.6 の「n == 0 では optional tfhd
    // default を出さない」に従い、再構成の tfhd には出さない (§15.4 との解釈)。
    if chunk.sample_description_index != trex.default_sample_description_index {
        push_scalar_field(
            &mut fields,
            FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX,
            chunk.sample_description_index as u64,
        );
    }

    if n > 0 {
        // §11.1: duration は全て同じなら tfhd の既定値、違えば per-sample リスト
        let uniform_duration = chunk
            .sample_durations
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
        if uniform_duration {
            let duration = chunk.sample_durations[0];
            if duration != trex.default_sample_duration {
                push_scalar_field(
                    &mut fields,
                    FIELD_TFHD_DEFAULT_SAMPLE_DURATION,
                    duration as u64,
                );
            }
        } else {
            push_unsigned_list_field(
                &mut fields,
                FIELD_TRUN_SAMPLE_DURATIONS,
                chunk.sample_durations.iter().map(|value| *value as u64),
            );
        }

        // §11.1 / §11.2: size は n > 1 のときだけ field を持つ
        if n > 1 {
            let uniform_size = chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]);
            if uniform_size {
                let size = chunk.sample_sizes[0];
                if size != trex.default_sample_size {
                    push_scalar_field(&mut fields, FIELD_TFHD_DEFAULT_SAMPLE_SIZE, size as u64);
                }
            } else {
                // 最後の sample size は mdat payload 長から導出するため n-1 個を運ぶ
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_TRUN_SAMPLE_SIZES,
                    chunk.sample_sizes[..n - 1]
                        .iter()
                        .map(|value| *value as u64),
                );
            }
        }

        // §11.1: flags は全 sample 同一、または先頭だけ異なる形に集約する
        let uniform_flags = chunk.sample_flags.windows(2).all(|pair| pair[0] == pair[1]);
        if uniform_flags {
            if chunk.sample_flags[0] != trex.default_sample_flags {
                push_scalar_field(
                    &mut fields,
                    FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
                    chunk.sample_flags[0] as u64,
                );
            }
        } else if n > 1
            && chunk.sample_flags[0] != chunk.sample_flags[1]
            && chunk.sample_flags[1..]
                .windows(2)
                .all(|pair| pair[0] == pair[1])
        {
            push_scalar_field(
                &mut fields,
                FIELD_TRUN_FIRST_SAMPLE_FLAGS,
                chunk.sample_flags[0] as u64,
            );
            if chunk.sample_flags[1] != trex.default_sample_flags {
                push_scalar_field(
                    &mut fields,
                    FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
                    chunk.sample_flags[1] as u64,
                );
            }
        } else {
            push_unsigned_list_field(
                &mut fields,
                FIELD_TRUN_SAMPLE_FLAGS,
                chunk.sample_flags.iter().map(|value| *value as u64),
            );
        }

        // §11.1: composition time offset は 0 でないものがあるときだけ出す
        if chunk
            .composition_time_offsets
            .iter()
            .any(|offset| *offset != 0)
        {
            fields.push(HeaderField {
                id: FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
                value: FieldValue::SignedList(
                    chunk
                        .composition_time_offsets
                        .iter()
                        .map(|value| *value as i64)
                        .collect(),
                ),
            });
        }

        // §11.1: CENC は senc が存在するときだけ field を出す
        if let Some(cenc) = &chunk.cenc {
            let tenc = track_defaults.protected_tenc()?;
            if cenc.per_sample_iv_size != tenc.default_per_sample_iv_size {
                push_scalar_field(
                    &mut fields,
                    FIELD_SENC_PER_SAMPLE_IV_SIZE,
                    cenc.per_sample_iv_size as u64,
                );
            }
            if cenc.per_sample_iv_size > 0 {
                fields.push(HeaderField {
                    id: FIELD_SENC_INITIALIZATION_VECTOR,
                    value: FieldValue::Bytes(cenc.initialization_vectors.clone()),
                });
            }
            if let Some(map) = &cenc.subsample_map {
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_SENC_SUBSAMPLE_COUNT,
                    map.counts.iter().map(|value| *value as u64),
                );
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_SENC_BYTES_OF_CLEAR_DATA,
                    map.bytes_of_clear_data.iter().map(|value| *value as u64),
                );
                push_unsigned_list_field(
                    &mut fields,
                    FIELD_SENC_BYTES_OF_PROTECTED_DATA,
                    map.bytes_of_protected_data
                        .iter()
                        .map(|value| *value as u64),
                );
            }
        }
    }

    fields.sort_by_key(|field| field.id);
    Ok(fields)
}

/// 偶数 ID の scalar field を追加する
fn push_scalar_field(fields: &mut Vec<HeaderField>, id: u64, value: u64) {
    fields.push(HeaderField {
        id,
        value: FieldValue::Scalar(value),
    });
}

/// 奇数 ID の符号なしリスト field を追加する
fn push_unsigned_list_field(
    fields: &mut Vec<HeaderField>,
    id: u64,
    values: impl IntoIterator<Item = u64>,
) {
    fields.push(HeaderField {
        id,
        value: FieldValue::UnsignedList(values.into_iter().collect()),
    });
}

/// delta header に入れる field を 2 つの参照状態の差分から組み立てる
///
/// draft-einarsson-moq-locmaf-02 §12 / §15.9: 変化した field だけを出し、消えた field は
/// `deltaDeletedLocmafIDs` に列挙する。リストは長さが変わっただけでも changed として出す。
fn delta_fields_from_states(
    old: &StateFields,
    new: &StateFields,
    new_step: i32,
    old_step: i32,
) -> Vec<HeaderField> {
    let mut fields = Vec::new();
    let mut deleted = Vec::new();

    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_SAMPLE_DESCRIPTION_INDEX,
        new.sample_description_index,
        old.sample_description_index,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_DEFAULT_SAMPLE_DURATION,
        new.default_sample_duration,
        old.default_sample_duration,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_DEFAULT_SAMPLE_SIZE,
        new.default_sample_size,
        old.default_sample_size,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TFHD_DEFAULT_SAMPLE_FLAGS,
        new.default_sample_flags,
        old.default_sample_flags,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_FIRST_SAMPLE_FLAGS,
        new.first_sample_flags,
        old.first_sample_flags,
    );
    push_scalar_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_COUNT,
        new.sample_count,
        old.sample_count,
    );
    push_scalar_u8_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_PER_SAMPLE_IV_SIZE,
        new.per_sample_iv_size,
        old.per_sample_iv_size,
    );

    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_SIZES,
        &new.sample_sizes,
        &old.sample_sizes,
    );
    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_DURATIONS,
        &new.sample_durations,
        &old.sample_durations,
    );
    push_i32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_COMPOSITION_TIME_OFFSETS,
        &new.composition_time_offsets,
        &old.composition_time_offsets,
    );
    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_TRUN_SAMPLE_FLAGS,
        &new.sample_flags,
        &old.sample_flags,
    );
    push_bytes_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_INITIALIZATION_VECTOR,
        &new.initialization_vector,
        &old.initialization_vector,
    );
    push_u16_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_SUBSAMPLE_COUNT,
        &new.subsample_count,
        &old.subsample_count,
    );
    push_u16_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_BYTES_OF_CLEAR_DATA,
        &new.bytes_of_clear_data,
        &old.bytes_of_clear_data,
    );
    push_u32_list_delta(
        &mut fields,
        &mut deleted,
        FIELD_SENC_BYTES_OF_PROTECTED_DATA,
        &new.bytes_of_protected_data,
        &old.bytes_of_protected_data,
    );

    // §12.3: step は ID 20 の差分だけで変え、削除 marker には入れない (§15.9)
    if new_step != old_step {
        fields.push(HeaderField {
            id: FIELD_MFHD_SEQUENCE_NUMBER_STEP,
            value: FieldValue::SignedScalar(new_step as i64 - old_step as i64),
        });
    }

    if !deleted.is_empty() {
        deleted.sort_unstable();
        let mut bytes = Vec::new();
        for id in &deleted {
            varint::encode(*id, &mut bytes);
        }
        fields.push(HeaderField {
            id: FIELD_DELTA_DELETED_LOCMAF_IDS,
            value: FieldValue::UnsignedListBytes(bytes),
        });
    }
    fields.sort_by_key(|field| field.id);
    fields
}

/// Option<u32> の scalar 差分を組み立てる
fn push_scalar_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: Option<u32>,
    old: Option<u32>,
) {
    match (new, old) {
        (Some(new), old) if old != Some(new) => fields.push(HeaderField {
            id,
            value: FieldValue::SignedScalar(new as i64 - old.unwrap_or(0) as i64),
        }),
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<u8> の scalar 差分を組み立てる
fn push_scalar_u8_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: Option<u8>,
    old: Option<u8>,
) {
    match (new, old) {
        (Some(new), old) if old != Some(new) => fields.push(HeaderField {
            id,
            value: FieldValue::SignedScalar(new as i64 - old.unwrap_or(0) as i64),
        }),
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<u32>> のリスト差分を組み立てる
fn push_u32_list_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<u32>>,
    old: &Option<Vec<u32>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => {
            let mut bytes = Vec::new();
            for (index, value) in new.iter().enumerate() {
                let previous = old.and_then(|list| list.get(index)).copied().unwrap_or(0);
                varint::encode(zigzag_encode(*value as i64 - previous as i64), &mut bytes);
            }
            fields.push(HeaderField {
                id,
                value: FieldValue::SignedListBytes(bytes),
            });
        }
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<u16>> のリスト差分を組み立てる
fn push_u16_list_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<u16>>,
    old: &Option<Vec<u16>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => {
            let mut bytes = Vec::new();
            for (index, value) in new.iter().enumerate() {
                let previous = old.and_then(|list| list.get(index)).copied().unwrap_or(0);
                varint::encode(zigzag_encode(*value as i64 - previous as i64), &mut bytes);
            }
            fields.push(HeaderField {
                id,
                value: FieldValue::SignedListBytes(bytes),
            });
        }
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<i32>> のリスト差分を組み立てる
fn push_i32_list_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<i32>>,
    old: &Option<Vec<i32>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => {
            let mut bytes = Vec::new();
            for (index, value) in new.iter().enumerate() {
                let previous = old.and_then(|list| list.get(index)).copied().unwrap_or(0);
                varint::encode(zigzag_encode(*value as i64 - previous as i64), &mut bytes);
            }
            fields.push(HeaderField {
                id,
                value: FieldValue::SignedListBytes(bytes),
            });
        }
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

/// Option<Vec<u8>> の生バイト列差分を組み立てる
fn push_bytes_delta(
    fields: &mut Vec<HeaderField>,
    deleted: &mut Vec<u64>,
    id: u64,
    new: &Option<Vec<u8>>,
    old: &Option<Vec<u8>>,
) {
    match (new.as_deref(), old.as_deref()) {
        (Some(new), old) if old != Some(new) => fields.push(HeaderField {
            id,
            value: FieldValue::Bytes(new.to_vec()),
        }),
        (None, Some(_)) => deleted.push(id),
        _ => {}
    }
}

// ─── 正規化再構成 ──────────────────────────────────────────────────────────

impl LocmafChunk {
    /// 正規形の CMAF chunk を組み立てる
    ///
    /// draft-einarsson-moq-locmaf-02 §15: genBox 列、moof、mdat の順に並べ、moof の中は
    /// mfhd → traf、traf の中は tfhd → tfdt → trun → saiz → saio → senc の順にする。
    /// 出力は effective 値だけで決まり、同じ値からは常に同じ bytes になる。
    ///
    /// # Errors
    ///
    /// - [`LocmafChunk`] の各フィールドが相互に矛盾する、sample size の合計が mdat
    ///   payload の長さと一致しない、sample 数が実装上の防御的上限 (65,536) を超える:
    ///   [`LocmafError::ChunkMismatch`] / [`LocmafError::InvalidSampleSize`] /
    ///   [`LocmafError::InvalidSampleCount`]
    /// - CENC の幅や合計が仕様の範囲を外れる、protected track で per-sample IV が必要な
    ///   のに CENC 情報が無い: [`LocmafError::InvalidCenc`]
    /// - 保護されていない track に CENC 情報がある:
    ///   [`LocmafError::CencOnUnprotectedTrack`]
    /// - 再構成した box が 32 bit のサイズに収まらない、genBox のサイズが不正、mdat
    ///   payload が 32 bit のサイズに収まらない: [`LocmafError::BoxSizeOverflow`] /
    ///   [`LocmafError::InvalidBoxSize`] / [`LocmafError::MdatTooLarge`]
    ///
    /// 生成する bytes は LOCMAF の bounds を満たすが、box_name ごとの ISO BMFF の構造は
    /// 検証していない。draft-einarsson-moq-locmaf-02 §18 に従い、media pipeline に渡す前に
    /// 呼び出し側が box の構造を検証すること。
    pub fn reconstruct(
        &self,
        track_defaults: &LocmafTrackDefaults,
    ) -> Result<Vec<u8>, LocmafError> {
        validate_chunk(self, track_defaults)?;
        let n = self.sample_count as usize;

        let mut output = Vec::new();
        for gen_box in &self.gen_boxes {
            output.extend_from_slice(&make_box(gen_box.box_name, &gen_box.payload)?);
        }

        // 15.3 mfhd: version=0, flags=0
        let mut mfhd_payload = Vec::new();
        mfhd_payload.extend_from_slice(&0u32.to_be_bytes());
        mfhd_payload.extend_from_slice(&self.sequence_number.to_be_bytes());
        let mfhd_box = make_box(*b"mfhd", &mfhd_payload)?;

        // 15.4 tfhd: version=0, default-base-is-moof を立てる
        let tfhd_payload = build_tfhd_payload(self, track_defaults);
        let tfhd_box = make_box(*b"tfhd", &tfhd_payload)?;

        // 15.5 tfdt: version=1 (64 bit BMDT), flags=0
        let mut tfdt_payload = Vec::new();
        tfdt_payload.extend_from_slice(&(1u32 << 24).to_be_bytes());
        tfdt_payload.extend_from_slice(&self.base_media_decode_time.to_be_bytes());
        let tfdt_box = make_box(*b"tfdt", &tfdt_payload)?;

        // 15.6 trun: version は composition time offset と track の種別から決まる
        let trun_version = self.canonical_trun_version(track_defaults);
        let trun_payload = build_trun_payload(self, trun_version);
        let trun_box = make_box(*b"trun", &trun_payload)?;

        // traf の先頭から trun までの位置を控え、data_offset を後で埋める
        let mut traf_children = Vec::new();
        traf_children.extend_from_slice(&tfhd_box);
        traf_children.extend_from_slice(&tfdt_box);
        let trun_start = traf_children.len();
        traf_children.extend_from_slice(&trun_box);

        // 15.8 CENC: saiz → saio → senc の順に append する。per-sample の補助情報が
        // 無い (per_sample_iv_size == 0 かつ subsample map なし) 場合は 3 box を出さない。
        if let Some(cenc) = &self.cenc
            && (cenc.per_sample_iv_size > 0 || cenc.subsample_map.is_some())
        {
            let saiz_payload = build_saiz_payload(cenc, n)?;
            let saiz_box = make_box(*b"saiz", &saiz_payload)?;
            append_cenc_boxes(&mut traf_children, cenc, n, &mfhd_box, &saiz_box)?;
        }

        let traf_box = make_box(*b"traf", &traf_children)?;
        let mut moof_payload = Vec::new();
        moof_payload.extend_from_slice(&mfhd_box);
        moof_payload.extend_from_slice(&traf_box);
        let mut moof = make_box(*b"moof", &moof_payload)?;

        // 15.7 data_offset = moof_size + 8。moof のサイズは固定なので値を後から埋める。
        let data_offset = (moof.len() as u64)
            .checked_add(8)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        if data_offset > u64::from(u32::MAX) {
            return Err(LocmafError::BoxSizeOverflow);
        }
        let data_offset_pos = 8usize
            .checked_add(mfhd_box.len())
            .and_then(|value| value.checked_add(8))
            .and_then(|value| value.checked_add(trun_start))
            .and_then(|value| value.checked_add(16))
            .ok_or(LocmafError::BoxSizeOverflow)?;
        let data_offset_bytes = (data_offset as u32).to_be_bytes();
        let end = data_offset_pos
            .checked_add(4)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        let slot = moof
            .get_mut(data_offset_pos..end)
            .ok_or(LocmafError::BoxSizeOverflow)?;
        slot.copy_from_slice(&data_offset_bytes);

        output.extend_from_slice(&moof);

        // 15.7 mdat のヘッダは uint32be(8 + len(P)) | 'mdat'
        output.extend_from_slice(&make_box(*b"mdat", &self.mdat_payload)?);
        Ok(output)
    }

    /// canonical trun の version を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §15.6: 負の composition time offset があれば 1、
    /// 無くても hdlr が `vide` で elst を持たない track なら 1、それ以外は 0。
    fn canonical_trun_version(&self, track_defaults: &LocmafTrackDefaults) -> u32 {
        if self
            .composition_time_offsets
            .iter()
            .any(|offset| *offset < 0)
        {
            return 1;
        }
        if track_defaults.is_video() && !track_defaults.has_edit_list {
            return 1;
        }
        0
    }
}

/// CENC の saiz / saio / senc を traf に追加する
fn append_cenc_boxes(
    traf_children: &mut Vec<u8>,
    cenc: &LocmafCenc,
    sample_count: usize,
    mfhd_box: &[u8],
    saiz_box: &[u8],
) -> Result<(), LocmafError> {
    // saiz は呼び出し側が作った box を使う
    traf_children.extend_from_slice(saiz_box);

    // saio の offset は moof 内の senc の先頭 + 16 (§15.8)
    let senc_offset_in_moof = 8usize
        .checked_add(mfhd_box.len())
        .and_then(|value| value.checked_add(traf_children.len()))
        .and_then(|value| value.checked_add(SAIO_LEN))
        .and_then(|value| value.checked_add(8))
        .ok_or(LocmafError::BoxSizeOverflow)?;
    let saio_offset = senc_offset_in_moof
        .checked_add(SENC_AUX_OFFSET_FROM_BOX_START as usize)
        .ok_or(LocmafError::BoxSizeOverflow)?;
    let saio_offset = u32::try_from(saio_offset).map_err(|_| LocmafError::BoxSizeOverflow)?;
    let mut saio_payload = Vec::new();
    saio_payload.extend_from_slice(&0u32.to_be_bytes());
    saio_payload.extend_from_slice(&1u32.to_be_bytes());
    saio_payload.extend_from_slice(&saio_offset.to_be_bytes());
    let saio_box = make_box(*b"saio", &saio_payload)?;
    traf_children.extend_from_slice(&saio_box);

    // senc
    let senc_payload = build_senc_payload(cenc, sample_count)?;
    let senc_box = make_box(*b"senc", &senc_payload)?;
    traf_children.extend_from_slice(&senc_box);
    Ok(())
}

/// tfhd の payload を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.4: default-base-is-moof を立て、base-data-offset は
/// 立てない。各 optional default は effective 値が必要とするときだけ出す。n == 0 の
/// event-only chunk は optional default を出さない (§15.6)。
fn build_tfhd_payload(chunk: &LocmafChunk, track_defaults: &LocmafTrackDefaults) -> Vec<u8> {
    let n = chunk.sample_count as usize;
    let trex = &track_defaults.trex;
    let mut flags = TFHD_DEFAULT_BASE_IS_MOOF;
    let mut optional = Vec::new();
    // §15.6: n == 0 の chunk は optional な tfhd default を出さない。§15.4 の
    // sample-description-index の条件より優先し、n == 0 では ID 2 を再構成しない。
    if n > 0 {
        if chunk.sample_description_index != trex.default_sample_description_index {
            flags |= TFHD_SAMPLE_DESCRIPTION_INDEX_PRESENT;
            optional.extend_from_slice(&chunk.sample_description_index.to_be_bytes());
        }
        let uniform_duration = chunk
            .sample_durations
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
        if uniform_duration && chunk.sample_durations[0] != trex.default_sample_duration {
            flags |= TFHD_DEFAULT_SAMPLE_DURATION_PRESENT;
            optional.extend_from_slice(&chunk.sample_durations[0].to_be_bytes());
        }
        let uniform_size = chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]);
        if uniform_size && chunk.sample_sizes[0] != trex.default_sample_size {
            flags |= TFHD_DEFAULT_SAMPLE_SIZE_PRESENT;
            optional.extend_from_slice(&chunk.sample_sizes[0].to_be_bytes());
        }
        if let Some(covered) = covered_sample_flags(chunk)
            && covered != trex.default_sample_flags
        {
            flags |= TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT;
            optional.extend_from_slice(&covered.to_be_bytes());
        }
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(&flags.to_be_bytes());
    payload.extend_from_slice(&track_defaults.track_id.to_be_bytes());
    payload.extend_from_slice(&optional);
    payload
}

/// tfhd の default が覆う sample flags を返す
///
/// 全 sample が同じならその値、先頭だけ異なり残りが同じなら残りの値。それ以外は `None`。
fn covered_sample_flags(chunk: &LocmafChunk) -> Option<u32> {
    let n = chunk.sample_count as usize;
    if n == 0 {
        return None;
    }
    if chunk.sample_flags.windows(2).all(|pair| pair[0] == pair[1]) {
        return Some(chunk.sample_flags[0]);
    }
    if n > 1
        && chunk.sample_flags[0] != chunk.sample_flags[1]
        && chunk.sample_flags[1..]
            .windows(2)
            .all(|pair| pair[0] == pair[1])
    {
        return Some(chunk.sample_flags[1]);
    }
    None
}

/// trun の payload を組み立てる
///
/// data_offset は呼び出し側が moof のサイズを確定した後に埋めるため 0 で置く。
fn build_trun_payload(chunk: &LocmafChunk, version: u32) -> Vec<u8> {
    let n = chunk.sample_count as usize;
    let mut flags = TRUN_DATA_OFFSET_PRESENT;
    let first_sample_flags = n > 1
        && chunk.sample_flags[0] != chunk.sample_flags[1]
        && chunk.sample_flags[1..]
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
    let sample_duration = n > 1
        && !chunk
            .sample_durations
            .windows(2)
            .all(|pair| pair[0] == pair[1]);
    let sample_size = n > 1 && !chunk.sample_sizes.windows(2).all(|pair| pair[0] == pair[1]);
    let sample_flags = if first_sample_flags {
        false
    } else {
        n > 1 && !chunk.sample_flags.windows(2).all(|pair| pair[0] == pair[1])
    };
    let composition_time_offsets = n > 0
        && chunk
            .composition_time_offsets
            .iter()
            .any(|offset| *offset != 0);
    if first_sample_flags {
        flags |= TRUN_FIRST_SAMPLE_FLAGS_PRESENT;
    }
    if sample_duration {
        flags |= TRUN_SAMPLE_DURATION_PRESENT;
    }
    if sample_size {
        flags |= TRUN_SAMPLE_SIZE_PRESENT;
    }
    if sample_flags {
        flags |= TRUN_SAMPLE_FLAGS_PRESENT;
    }
    if composition_time_offsets {
        flags |= TRUN_SAMPLE_CTO_PRESENT;
    }

    let mut payload = Vec::new();
    payload.extend_from_slice(&(((version & 0xFF) << 24) | flags).to_be_bytes());
    payload.extend_from_slice(&(n as u32).to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    if first_sample_flags {
        payload.extend_from_slice(&chunk.sample_flags[0].to_be_bytes());
    }
    for index in 0..n {
        if sample_duration {
            payload.extend_from_slice(&chunk.sample_durations[index].to_be_bytes());
        }
        if sample_size {
            payload.extend_from_slice(&chunk.sample_sizes[index].to_be_bytes());
        }
        if sample_flags {
            payload.extend_from_slice(&chunk.sample_flags[index].to_be_bytes());
        }
        if composition_time_offsets {
            // version 0 では unsigned、version 1 では signed の 32 bit として同じ bit 列
            payload
                .extend_from_slice(&(chunk.composition_time_offsets[index] as u32).to_be_bytes());
        }
    }
    payload
}

/// saiz の payload を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.8: 各 sample の aux_size が全て同じなら
/// default_sample_info_size に集約し、違えば 8 bit の sample_info_size 配列を出す。
fn build_saiz_payload(cenc: &LocmafCenc, sample_count: usize) -> Result<Vec<u8>, LocmafError> {
    let aux_sizes = aux_info_sizes(cenc, sample_count)?;
    let default = aux_sizes
        .first()
        .copied()
        .filter(|first| aux_sizes.iter().all(|size| size == first));
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&[default.unwrap_or(0)]);
    payload.extend_from_slice(&(sample_count as u32).to_be_bytes());
    if default.is_none() {
        payload.extend_from_slice(&aux_sizes);
    }
    Ok(payload)
}

/// 各 sample の saiz の aux_size を返す
fn aux_info_sizes(cenc: &LocmafCenc, sample_count: usize) -> Result<Vec<u8>, LocmafError> {
    let mut sizes = Vec::new();
    match &cenc.subsample_map {
        Some(map) => {
            for index in 0..sample_count {
                let count = *map.counts.get(index).ok_or(LocmafError::InvalidCenc)? as u32;
                let aux = cenc.per_sample_iv_size as u32 + 2 + 6 * count;
                sizes.push(u8::try_from(aux).map_err(|_| LocmafError::InvalidCenc)?);
            }
        }
        None => {
            for _ in 0..sample_count {
                sizes.push(cenc.per_sample_iv_size);
            }
        }
    }
    Ok(sizes)
}

/// senc の payload を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.8: flags は subsample map を持つ場合だけ
/// senc_use_subsamples を立てる。saiz / saio は運ばないため、ここで運び直さない。
fn build_senc_payload(cenc: &LocmafCenc, sample_count: usize) -> Result<Vec<u8>, LocmafError> {
    let flags = if cenc.subsample_map.is_some() {
        SENC_USE_SUBSAMPLES
    } else {
        0
    };
    let mut payload = Vec::new();
    payload.extend_from_slice(&flags.to_be_bytes());
    payload.extend_from_slice(&(sample_count as u32).to_be_bytes());
    let iv_size = cenc.per_sample_iv_size as usize;
    let mut flat_index = 0usize;
    for index in 0..sample_count {
        if iv_size > 0 {
            let start = index.checked_mul(iv_size).ok_or(LocmafError::InvalidCenc)?;
            let end = start.checked_add(iv_size).ok_or(LocmafError::InvalidCenc)?;
            payload.extend_from_slice(
                cenc.initialization_vectors
                    .get(start..end)
                    .ok_or(LocmafError::InvalidCenc)?,
            );
        }
        if let Some(map) = &cenc.subsample_map {
            let count = *map.counts.get(index).ok_or(LocmafError::InvalidCenc)?;
            payload.extend_from_slice(&count.to_be_bytes());
            for _ in 0..count {
                let clear = *map
                    .bytes_of_clear_data
                    .get(flat_index)
                    .ok_or(LocmafError::InvalidCenc)?;
                let protected = *map
                    .bytes_of_protected_data
                    .get(flat_index)
                    .ok_or(LocmafError::InvalidCenc)?;
                payload.extend_from_slice(&clear.to_be_bytes());
                payload.extend_from_slice(&protected.to_be_bytes());
                flat_index += 1;
            }
        }
    }
    Ok(payload)
}

/// ISO BMFF の box を組み立てる
fn make_box(box_name: [u8; 4], payload: &[u8]) -> Result<Vec<u8>, LocmafError> {
    let box_size = 8u64
        .checked_add(payload.len() as u64)
        .ok_or(LocmafError::BoxSizeOverflow)?;
    if box_size > MAX_BOX_SIZE {
        return Err(LocmafError::BoxSizeOverflow);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(&(box_size as u32).to_be_bytes());
    buf.extend_from_slice(&box_name);
    buf.extend_from_slice(payload);
    Ok(buf)
}

/// [`LocmafChunk`] の各フィールドが相互に整合するか検証する
///
/// draft-einarsson-moq-locmaf-02 §18: 再構成した box を media pipeline に渡す前に、
/// リスト長、sample size、CENC の幅と合計、mdat 長などの bounds と well-formedness を
/// 検証する。
fn validate_chunk(
    chunk: &LocmafChunk,
    track_defaults: &LocmafTrackDefaults,
) -> Result<(), LocmafError> {
    if chunk.sample_count > MAX_SAMPLES_PER_CHUNK {
        return Err(LocmafError::InvalidSampleCount);
    }
    let n = chunk.sample_count as usize;
    if chunk.sample_durations.len() != n
        || chunk.sample_sizes.len() != n
        || chunk.sample_flags.len() != n
        || chunk.composition_time_offsets.len() != n
    {
        return Err(LocmafError::ChunkMismatch);
    }
    if chunk.mdat_payload.len() as u64 > MAX_MDAT_PAYLOAD {
        return Err(LocmafError::MdatTooLarge);
    }
    for gen_box in &chunk.gen_boxes {
        gen_box.reconstructed_len()?;
    }
    if n == 0 {
        if !chunk.mdat_payload.is_empty() {
            return Err(LocmafError::InvalidSampleSize);
        }
    } else {
        let mut sum = 0u64;
        for size in &chunk.sample_sizes {
            sum = sum
                .checked_add(*size as u64)
                .ok_or(LocmafError::InvalidSampleSize)?;
        }
        if sum != chunk.mdat_payload.len() as u64 {
            return Err(LocmafError::InvalidSampleSize);
        }
    }

    let Some(cenc) = &chunk.cenc else {
        // 保護された track で per-sample IV が必要な場合、CENC 情報を持たない chunk は
        // 再構成できない (§13.1, §15.8)。cbcs のように tenc の既定 IV サイズが 0 の
        // track だけが補助情報なしの chunk を許す。
        if chunk.sample_count > 0
            && track_defaults.is_protected()
            && track_defaults.protected_tenc()?.default_per_sample_iv_size > 0
        {
            return Err(LocmafError::InvalidCenc);
        }
        return Ok(());
    };
    // 保護されていない track の CENC field は拒否する (§10.4)
    if !track_defaults.is_protected() {
        return Err(LocmafError::CencOnUnprotectedTrack);
    }
    if n == 0 {
        return Err(LocmafError::InvalidCenc);
    }
    if cenc.per_sample_iv_size == 0
        && cenc.subsample_map.is_none()
        && track_defaults.protected_tenc()?.default_per_sample_iv_size == 0
    {
        // tenc の既定 IV サイズが 0 のときの明示的な 0 は冗長であり、decode 経路では
        // None に正規化される。手組みの chunk では None を使うよう拒否する。
        return Err(LocmafError::InvalidCenc);
    }
    let expected_iv_len = n
        .checked_mul(cenc.per_sample_iv_size as usize)
        .ok_or(LocmafError::InvalidCenc)?;
    if cenc.initialization_vectors.len() != expected_iv_len {
        return Err(LocmafError::InvalidCenc);
    }
    if let Some(map) = &cenc.subsample_map {
        if map.counts.len() != n {
            return Err(LocmafError::InvalidCenc);
        }
        let mut total = 0usize;
        for count in &map.counts {
            total = total
                .checked_add(*count as usize)
                .ok_or(LocmafError::InvalidCenc)?;
        }
        if map.bytes_of_clear_data.len() != total || map.bytes_of_protected_data.len() != total {
            return Err(LocmafError::InvalidCenc);
        }
        let mut flat_index = 0usize;
        for index in 0..n {
            let count = map.counts[index] as usize;
            let aux_size = cenc.per_sample_iv_size as u32 + 2 + 6 * count as u32;
            if aux_size > 255 {
                return Err(LocmafError::InvalidCenc);
            }
            if count > 0 {
                let mut sum = 0u64;
                for _ in 0..count {
                    sum = sum
                        .checked_add(map.bytes_of_clear_data[flat_index] as u64)
                        .and_then(|value| {
                            value.checked_add(map.bytes_of_protected_data[flat_index] as u64)
                        })
                        .ok_or(LocmafError::InvalidCenc)?;
                    flat_index += 1;
                }
                if sum != chunk.sample_sizes[index] as u64 {
                    return Err(LocmafError::InvalidCenc);
                }
            }
        }
    }
    Ok(())
}
