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
//! # モジュール構成
//!
//! 公開型と定数の定義は本モジュールに置き、公開パスを変えない。実装は責務ごとに次の
//! 非公開サブモジュールへ分ける。`pub use` による re-export は行わない。
//!
//! - `object`: LOCMAF Object payload の要素列と locmafHeader の decode 検証
//! - `state`: in-group の full / delta 参照状態への差分適用
//! - `group`: `LocmafGroupState::apply` と effective 値の chunk の導出
//! - `encode`: LOCMAF Object と full / delta header の encode
//! - `reconstruct`: 正規形 CMAF chunk の再構成
//!
//! この仕様は draft 由来であり、将来の改訂で変更される可能性がある。

// 実装は責務ごとの非公開サブモジュールへ分ける。公開型の定義は本モジュールに残し、
// `pub use` による re-export は行わない。
mod encode;
mod group;
mod object;
mod reconstruct;
mod state;

use crate::varint;
use alloc::vec::Vec;
use bytes::Bytes;
use core::ops::Range;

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
    ///
    /// `Bytes` をそのまま保持する。スライスを渡すと元の割り当て全体が残る。
    pub payload: Bytes,
}

impl LocmafGenBox {
    /// box 名と payload から genBox を作る
    ///
    /// `payload` は `Bytes` をそのまま保持する。スライスを渡すと元の割り当て全体が残る。
    pub fn new(box_name: [u8; 4], payload: impl Into<Bytes>) -> Self {
        Self {
            box_name,
            payload: payload.into(),
        }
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
    ///
    /// `Bytes` をそのまま保持する。スライスを渡すと元の割り当て全体が残る。
    pub mdat_payload: Bytes,
}

impl LocmafChunk {
    /// sample の mdat payload 内におけるバイト範囲を返す
    ///
    /// frame interface (§16) が mdat payload を sample 単位に切り出すために使う。
    /// `index` が sample 数を超える場合は `None` を返す。計算量は `O(index)` であり、
    /// 全 sample を順に処理すると `O(N²)` になる。全 sample を走査する場合は
    /// [`LocmafChunk::sample_byte_ranges`] を使う。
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

    /// 全 sample の mdat payload 内におけるバイト範囲を先頭から順に返す
    ///
    /// [`LocmafChunk::sample_byte_range`] を全 sample に対して呼ぶと、1 sample ごとに
    /// 先頭から size を足すため全体が `O(N²)` になる。本メソッドは累積の位置を保ちながら
    /// 進むため、全体が `O(N)`、1 sample あたり `O(1)` である。frame interface (§16) が
    /// 全 sample を走査するときは本メソッドを使う。
    ///
    /// 範囲を表せない sample (sample_sizes が sample_count に足りない、または size の
    /// 累積が usize を超える) に達したら、そこで終了する。個別の sample の結果だけが
    /// 必要な場合は [`LocmafChunk::sample_byte_range`] を使う。
    pub fn sample_byte_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let sizes = self.sample_sizes.as_slice();
        let sample_count = self.sample_count as usize;
        let mut index = 0usize;
        let mut next_start: Option<usize> = Some(0);
        core::iter::from_fn(move || {
            if index >= sample_count {
                return None;
            }
            let size = *sizes.get(index)? as usize;
            let start = next_start?;
            let end = start.checked_add(size)?;
            next_start = Some(end);
            index += 1;
            Some(start..end)
        })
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
    /// 全 sample を走査する場合は [`LocmafChunk::sample_subsample_ranges`] を使う。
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

    /// 全 sample の sub-sample 情報が占める flatten 済みリストの範囲を先頭から順に返す
    ///
    /// [`LocmafChunk::sample_subsample_range`] を全 sample に対して呼ぶと、1 sample ごとに
    /// 先頭から count を足すため全体が `O(N²)` になる。本メソッドは累積の位置を保ちながら
    /// 進むため、全体が `O(N)`、1 sample あたり `O(1)` である。frame interface (§16) が
    /// 全 sample を走査するときは本メソッドを使う。
    ///
    /// CENC 情報または sub-sample map が無い場合は空になる。範囲を表せない sample
    /// (counts の累積が usize を超える) に達したら、そこで終了する。個別の sample の
    /// 結果だけが必要な場合は [`LocmafChunk::sample_subsample_range`] を使う。
    pub fn sample_subsample_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let counts = self
            .cenc
            .as_ref()
            .and_then(|cenc| cenc.subsample_map.as_ref())
            .map_or(&[][..], |map| map.counts.as_slice());
        let mut index = 0usize;
        let mut next_start: Option<usize> = Some(0);
        core::iter::from_fn(move || {
            let count = *counts.get(index)? as usize;
            let start = next_start?;
            let end = start.checked_add(count)?;
            next_start = Some(end);
            index += 1;
            Some(start..end)
        })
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
        mdat_payload: Bytes,
    },
    /// rawBoxes の形
    RawBoxes(Bytes),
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
