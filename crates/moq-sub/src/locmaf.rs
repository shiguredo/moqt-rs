//! moq-sub の CMAF Header 解析と LOCMAF / cmaf の受信
//!
//! draft-einarsson-moq-locmaf-02 と draft-ietf-moq-cmsf-02 の CMAF Header の解析と、
//! Object から sample を取り出す処理を担う。MOQT の受信やデコードは呼び出し側 (pipeline) が
//! 行い、本モジュールは Sans I/O の純粋な処理と、初期化済み demuxer の保持だけを行う。
//!
//! - CMAF Header (ftyp + moov) から [`CmafTrack`] を組み立てる (§4.1 / §6)
//! - LOCMAF Object を [`LocmafGroupReceiver`] で CMAF chunk に戻し、
//!   `Fmp4SegmentDemuxer` で sample を取り出す (§7 / §9 / §15)
//! - cmaf の Object payload を [`parse_cmaf_object_bytes`] で moof + mdat の組に分割し、
//!   `Fmp4SegmentDemuxer` で sample を取り出す (CMSF-02 §3.3 / §3.4)。moof より前の
//!   prft を解析し、media time と壁時計の対応を組ごとに返す (ISO/IEC 14496-12:2022 §8.16.5)。
//!   moof より前の Event Message Box (`emsg`) も解析する (ISO/IEC 23009-1:2022)
//! - prft の対応で sample の時刻を壁時計へ換算する ([`CmafPrftState`])
//! - decode time をマイクロ秒へ換算する (§16)
//! - CENC の per-sample 情報 (`senc`) と track の既定値 (`tenc`) を保護された track から
//!   取り出し、録画経路へ渡す (§13 / §15.8)
//!
//! 仕様は draft 由来であり、将来の改訂で変更される可能性がある。

use std::fmt;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use moq_codec::emsg::EventMessage;
use moq_codec::prft::{self, ProducerReferenceTime};
use shiguredo_moqt::loc::audio_config::OpusHead;
use shiguredo_moqt::locmaf::{
    LocmafGroupState, LocmafObject, LocmafTencDefaults, LocmafTrackDefaults, LocmafTrexDefaults,
};
use shiguredo_moqt::msf::selection::TrackRole;
use shiguredo_mp4::boxes::{
    AvccBox, EdtsBox, EncvBox, HvccBox, MdatBox, MoofBox, MoovBox, MvexBox, PsshBox,
    SampleEncryptionInfo, SampleEntry, SinfBox, TencBox, TrakBox, UnknownBox,
};
use shiguredo_mp4::demux::Fmp4SegmentDemuxer;
use shiguredo_mp4::{BoxHeader, BoxType, Decode, Encode, TrackKind};

/// CMAF Header の解析、LOCMAF Object の再構成、または cmaf Object の分割で発生するエラー
///
/// メッセージは英語で保持し、呼び出し側がそのままログや起動の失敗に使えるようにする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CmafTrackError {
    /// エラーの内容
    message: String,
}

impl CmafTrackError {
    /// メッセージからエラーを作る
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CmafTrackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CmafTrackError {}

/// CMAF の track 1 本 (locmaf / cmaf) を再構成するための情報
///
/// draft-einarsson-moq-locmaf-02 §6 / draft-ietf-moq-cmsf-02 §3.1: CMAF Header から取り出した
/// 再構成の既定値、初期化済みの demuxer、sample entry、デコーダに渡す codec 設定を保持する。
/// stream ごとの task は [`Fmp4SegmentDemuxer`] を clone して使い、デコード順に sample を
/// 取り出す。
#[derive(Debug, Clone)]
pub(crate) struct CmafTrack {
    /// CMAF Header から作った再構成の既定値
    track_defaults: LocmafTrackDefaults,
    /// 初期化済みの demuxer (clone して group ごとに使う)
    demuxer: Fmp4SegmentDemuxer,
    /// stsd の sample entry
    sample_entry: SampleEntry,
    /// H.264 / H.265 のデコーダに渡す avcC / hvcC のレコード本体
    ///
    /// 保護された `encv` では `frma` が指す元の codec の avcC / hvcC を子ボックスから
    /// 取り出す。AV1 は payload 内の Sequence Header OBU で初期化し、VP8 / VP9 は設定を
    /// 持たないため `None` になる。
    video_config: Option<Vec<u8>>,
    /// 保護された映像 sample entry から avcC / hvcC を取り出せなかったか
    ///
    /// `hev1` はパラメータセットを in-band のみで運べるため、保護された sample entry に
    /// avcC / hvcC が無い入力は仕様上許容される。この場合も録画は続けられるため起動は
    /// 失敗させず、復号して再生するときだけ codec 設定を要求する。
    video_config_unavailable: bool,
    /// Opus の track の dOps から組み立てた OpusHead
    opus_head: Option<OpusHead>,
    /// CMAF Header の pssh
    ///
    /// draft-einarsson-moq-locmaf-02 §13.2: `pssh` は CMAF Header にそのまま入る。
    /// 保護された track を録画するときは、init segment へ同じ box を引き継ぐ。
    pssh_boxes: Vec<PsshBox>,
}

impl CmafTrack {
    /// 再構成の既定値を返す
    pub(crate) fn track_defaults(&self) -> &LocmafTrackDefaults {
        &self.track_defaults
    }

    /// stsd の sample entry を返す
    pub(crate) fn sample_entry(&self) -> &SampleEntry {
        &self.sample_entry
    }

    /// デコーダに渡す codec 設定を返す
    pub(crate) fn video_config(&self) -> Option<&[u8]> {
        self.video_config.as_deref()
    }

    /// 保護された映像 sample entry から avcC / hvcC を取り出せなかったかを返す
    ///
    /// `true` の track はデコーダを初期化できないため復号して再生しない。録画は
    /// 暗号化された sample と sample entry をそのまま引き継ぐため続けられる
    /// (draft-ietf-moq-cmsf-02 §5.3)。
    pub(crate) fn lacks_video_decoder_config(&self) -> bool {
        self.video_config_unavailable
    }

    /// Opus の dOps から作った OpusHead を返す
    pub(crate) fn opus_head(&self) -> Option<&OpusHead> {
        self.opus_head.as_ref()
    }

    /// CENC で保護された track か
    pub(crate) fn is_protected(&self) -> bool {
        self.track_defaults
            .tenc
            .as_ref()
            .is_some_and(|tenc| tenc.default_is_protected)
    }

    /// CMAF Header の pssh を返す
    pub(crate) fn pssh_boxes(&self) -> &[PsshBox] {
        &self.pssh_boxes
    }

    /// group の再構成状態を新しく作る
    fn new_group_receiver(self: &std::sync::Arc<Self>) -> LocmafGroupReceiver {
        LocmafGroupReceiver {
            track: std::sync::Arc::clone(self),
            demuxer: self.demuxer.clone(),
            state: LocmafGroupState::new(self.track_defaults.clone()),
            last_object_id: None,
        }
    }

    /// 初期化済み demuxer の複製を返す
    ///
    /// `Fmp4SegmentDemuxer` は `handle_init_segment` を 2 回呼べないため、stream や datagram の
    /// 受信ごとに clone して使う。
    pub(crate) fn new_demuxer(&self) -> Fmp4SegmentDemuxer {
        self.demuxer.clone()
    }

    /// CMAF Header の media trak の track_ID を返す
    pub(crate) fn track_id(&self) -> u32 {
        self.track_defaults.track_id
    }

    /// mdhd の timescale を返す
    ///
    /// [`decode_cmaf_init_segment`] は `mdhd.timescale` が 0 でないことを確かめてから
    /// [`LocmafTrackDefaults`] へ写すため、この値は 0 にならない。
    pub(crate) fn timescale(&self) -> NonZeroU32 {
        NonZeroU32::new(self.track_defaults.timescale)
            .expect("the mdhd timescale of a decoded CMAF Header is non-zero")
    }
}

/// locmaf / cmaf の track が対応外になったことを共有する状態
///
/// composition time offset (B フレーム) は本実装の対応範囲外である。1 つの track を複数の
/// 受信経路 (live の subgroup stream、FETCH 応答、datagram) が読むため、「対応外になった」
/// ことを track ごとに 1 つだけ共有し、英語のエラーと録画器への通知を 1 回に絞る。
#[derive(Debug)]
pub(crate) struct LocmafUnsupportedTrack {
    /// 対応外として記録済みかどうか
    marked: AtomicBool,
}

impl LocmafUnsupportedTrack {
    /// 対応外としてまだ記録されていない状態を作る
    pub(crate) fn new() -> Self {
        Self {
            marked: AtomicBool::new(false),
        }
    }

    /// 対応外として記録し、最初の呼び出しだけ `true` を返す
    pub(crate) fn mark(&self) -> bool {
        !self.marked.swap(true, Ordering::AcqRel)
    }

    /// 対応外として記録済みかを返す
    pub(crate) fn is_marked(&self) -> bool {
        self.marked.load(Ordering::Acquire)
    }
}

/// CMAF Header (ftyp + moov) から LOCMAF の track 情報を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §4.1 / §6 の前提を検査する。次のいずれかを満たさない場合は
/// エラーを返し、呼び出し側は起動を失敗させる。
///
/// - `ftyp` + `moov` のバイト列から `moov` を取り出せる
/// - `moov` の `trak` が 1 つだけで、handler type が `role` と一致する
/// - `mvex` の `trex` が 1 つだけで、track_ID が `tkhd` と一致する
/// - `stsd` の entry が 1 つだけで、`codec` の種類と一致する
/// - 保護されていない `avc1` は avcC に SPS / PPS が、`hev1` / `hvc1` は hvcC に
///   VPS / SPS / PPS がある
/// - 保護された `encv` も `frma` が指す元の codec と同じ子ボックスを持つが、avcC / hvcC が
///   無い入力は仕様上許容される (`hev1` はパラメータセットを in-band のみで運べる。
///   ISO/IEC 14496-15:2022 §8.4.1)。この場合は起動を失敗させず、`video_config` を `None`
///   にして復号して再生するときだけ codec 設定を要求する
///
/// `codec` は catalog の RFC 6381 表記である。デコーダを catalog の codec から作るため、
/// sample entry の種類が catalog の codec と食い違う track は受け付けない。
///
/// 保護された track (`Encv` / `Enca`) は `sinf` の `schm` と `schi.tenc` から
/// [`LocmafTrackDefaults::tenc`] を組み立てる。`frma` が指す元の sample entry の 4CC で
/// catalog の codec と照合する (draft-ietf-moq-cmsf-02 §5.3)。
pub(crate) fn decode_cmaf_init_segment(
    bytes: &[u8],
    role: TrackRole,
    codec: &str,
) -> Result<CmafTrack, CmafTrackError> {
    // `MoovBox::decode` は入力の先頭が moov であることを要求するため、トップレベルの box を
    // 走査して ftyp などを読み飛ばし、moov のスライスだけを渡す (draft-einarsson-moq-locmaf-02 §6)
    let moov_range = find_moov_range(bytes)?;
    let (moov, _) = MoovBox::decode(&bytes[moov_range]).map_err(|e| {
        CmafTrackError::new(format!("failed to decode the CMAF Header's moov box: {e}"))
    })?;

    // draft-einarsson-moq-locmaf-02 §4.1: moov は単一の trak を持たなければならない
    if moov.trak_boxes.len() != 1 {
        return Err(CmafTrackError::new(format!(
            "CMAF Header must contain exactly one trak box, found {}",
            moov.trak_boxes.len()
        )));
    }
    let trak = &moov.trak_boxes[0];
    let track_id = trak.tkhd_box.track_id;
    let handler_type = trak.mdia_box.hdlr_box.handler_type;
    let expected_handler = match role {
        TrackRole::Video => *b"vide",
        TrackRole::Audio => *b"soun",
    };
    if handler_type != expected_handler {
        return Err(CmafTrackError::new(format!(
            "CMAF Header trak {track_id} has handler type '{}', but the catalog role requires '{}'",
            String::from_utf8_lossy(&handler_type),
            String::from_utf8_lossy(&expected_handler),
        )));
    }

    let sample_entries = &trak.mdia_box.minf_box.stbl_box.stsd_box.entries;
    if sample_entries.len() != 1 {
        return Err(CmafTrackError::new(format!(
            "CMAF Header stsd box must contain exactly one sample entry for trak {track_id}, found {}",
            sample_entries.len()
        )));
    }
    let sample_entry = sample_entries[0].clone();
    let configuration = extract_codec_configuration(&sample_entry, role, codec, track_id)?;
    let tenc = build_tenc_defaults(track_id, &sample_entry)?;
    // 保護された track の pssh は、録画する init segment へ引き継ぐ (§13.2)。
    // pssh は保護されていない track にも置けるため、保護の有無に関わらず保持する
    let pssh_boxes = moov.pssh_boxes.clone();

    let mvex = moov.mvex_box.as_ref().ok_or_else(|| {
        CmafTrackError::new("CMAF Header does not contain a mvex box".to_string())
    })?;
    let trex = single_trex(mvex, track_id)?;
    // mdhd.timescale は NonZeroU32 のため 0 にはならない
    let timescale = trak.mdia_box.mdhd_box.timescale.get();
    let track_defaults = LocmafTrackDefaults {
        track_id,
        timescale,
        handler_type,
        // draft-einarsson-moq-locmaf-02 §15.6: elst の有無だけが canonical trun の version を
        // 決める。edts があっても elst を持たないことがあるため、edts の有無では判定しない
        has_edit_list: has_edit_list(trak),
        trex: LocmafTrexDefaults {
            default_sample_description_index: trex.default_sample_description_index,
            default_sample_duration: trex.default_sample_duration,
            default_sample_size: trex.default_sample_size,
            default_sample_flags: trex.default_sample_flags.get(),
        },
        tenc,
    };

    // demuxer は CMAF Header 全体 (ftyp + moov) で 1 度だけ初期化し、clone して group ごとに使う
    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(bytes)
        .map_err(|e| CmafTrackError::new(format!("failed to initialize the fMP4 demuxer: {e}")))?;
    {
        let tracks = demuxer
            .tracks()
            .map_err(|e| CmafTrackError::new(format!("failed to read the fMP4 tracks: {e}")))?;
        let expected_kind = match role {
            TrackRole::Video => TrackKind::Video,
            TrackRole::Audio => TrackKind::Audio,
        };
        if tracks.len() != 1 || tracks[0].track_id != track_id || tracks[0].kind != expected_kind {
            return Err(CmafTrackError::new(format!(
                "the fMP4 demuxer did not accept the CMAF Header as a single track with track_id {track_id}"
            )));
        }
    }

    Ok(CmafTrack {
        track_defaults,
        demuxer,
        sample_entry,
        video_config: configuration.video_config,
        video_config_unavailable: configuration.video_config_unavailable,
        opus_head: configuration.opus_head,
        pssh_boxes,
    })
}

/// CMAF Header のバイト列から moov の範囲を返す
///
/// トップレベルの box を `BoxHeader` で走査し、最初に見つかった `moov` を返す。box の
/// サイズが入力を超える場合や、`moov` が無い場合はエラーにする。
fn find_moov_range(bytes: &[u8]) -> Result<std::ops::Range<usize>, CmafTrackError> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        let (header, header_len) = BoxHeader::decode(rest).map_err(|e| {
            CmafTrackError::new(format!(
                "failed to read a top-level box in the CMAF Header: {e}"
            ))
        })?;
        let size = usize::try_from(header.box_size.get()).map_err(|_| {
            CmafTrackError::new("a box size in the CMAF Header exceeds usize::MAX".to_string())
        })?;
        if size < header_len {
            return Err(CmafTrackError::new(
                "a box size in the CMAF Header is smaller than its box header".to_string(),
            ));
        }
        let end = offset.checked_add(size).ok_or_else(|| {
            CmafTrackError::new("a box offset in the CMAF Header overflows".to_string())
        })?;
        if end > bytes.len() {
            return Err(CmafTrackError::new(
                "a box size in the CMAF Header exceeds the input length".to_string(),
            ));
        }
        if header.box_type == MoovBox::TYPE {
            return Ok(offset..end);
        }
        offset = end;
    }
    Err(CmafTrackError::new(
        "CMAF Header does not contain a moov box".to_string(),
    ))
}

/// `edts` が `elst` を持つかを返す
///
/// draft-einarsson-moq-locmaf-02 §15.6 は EditListBox の有無だけを見る。`edts` があっても
/// `elst` を持たないことがあるため、`edts` の有無では判定しない。
fn has_edit_list(trak: &TrakBox) -> bool {
    trak.edts_box
        .as_ref()
        .is_some_and(|edts: &EdtsBox| edts.elst_box.is_some())
}

/// mvex の trex が 1 つだけで、track_ID が一致することを確かめて返す
fn single_trex(
    mvex: &MvexBox,
    track_id: u32,
) -> Result<&shiguredo_mp4::boxes::TrexBox, CmafTrackError> {
    if mvex.trex_boxes.len() != 1 {
        return Err(CmafTrackError::new(format!(
            "CMAF Header mvex box must contain exactly one trex box, found {}",
            mvex.trex_boxes.len()
        )));
    }
    let trex = &mvex.trex_boxes[0];
    if trex.track_id != track_id {
        return Err(CmafTrackError::new(format!(
            "CMAF Header trex track_id {} does not match trak track_id {track_id}",
            trex.track_id
        )));
    }
    Ok(trex)
}

/// デコーダに渡す codec 設定
///
/// 保護された映像 sample entry から avcC / hvcC を取り出せない場合も録画を続けられるように、
/// 「codec 固有の設定を持たない」と「設定を取り出せなかった」を区別する。
struct CodecConfiguration {
    /// avcC / hvcC のレコード本体
    video_config: Option<Vec<u8>>,
    /// 保護された映像 sample entry から avcC / hvcC を取り出せなかったか
    video_config_unavailable: bool,
    /// Opus の dOps から組み立てた OpusHead
    opus_head: Option<OpusHead>,
}

impl CodecConfiguration {
    /// avcC / hvcC のレコード本体だけを持つ設定を作る
    fn video(video_config: Option<Vec<u8>>) -> Self {
        Self {
            video_config,
            video_config_unavailable: false,
            opus_head: None,
        }
    }

    /// 保護された映像 sample entry から codec 設定を取り出せなかったことを表す設定を作る
    fn video_unavailable() -> Self {
        Self {
            video_config: None,
            video_config_unavailable: true,
            opus_head: None,
        }
    }

    /// OpusHead だけを持つ設定を作る
    fn opus(opus_head: OpusHead) -> Self {
        Self {
            video_config: None,
            video_config_unavailable: false,
            opus_head: Some(opus_head),
        }
    }

    /// codec 固有の設定を持たない設定を作る
    fn none() -> Self {
        Self {
            video_config: None,
            video_config_unavailable: false,
            opus_head: None,
        }
    }
}

/// sample entry の種類を検査し、デコーダに渡す codec 設定を取り出す
fn extract_codec_configuration(
    sample_entry: &SampleEntry,
    role: TrackRole,
    codec: &str,
    track_id: u32,
) -> Result<CodecConfiguration, CmafTrackError> {
    match role {
        TrackRole::Video => extract_video_codec_configuration(sample_entry, codec, track_id),
        TrackRole::Audio => extract_audio_codec_configuration(sample_entry, codec, track_id),
    }
}

/// 映像の sample entry の種類を検査し、デコーダに渡す codec 設定を取り出す
///
/// 保護されていない `avc1` / `hev1` / `hvc1` はパラメータセットを必須とする。保護された
/// `encv` の扱いは [`protected_video_codec_configuration`] を参照する。
fn extract_video_codec_configuration(
    sample_entry: &SampleEntry,
    codec: &str,
    track_id: u32,
) -> Result<CodecConfiguration, CmafTrackError> {
    match sample_entry {
        SampleEntry::Avc1(entry) => {
            if !codec.starts_with("avc1") {
                return Err(codec_mismatch(track_id, "avc1", codec));
            }
            Ok(CodecConfiguration::video(Some(avcc_record(
                &entry.avcc_box,
                track_id,
                "the avcC box",
            )?)))
        }
        SampleEntry::Hvc1(entry) => {
            if !codec.starts_with("hvc1") {
                return Err(codec_mismatch(track_id, "hvc1", codec));
            }
            Ok(CodecConfiguration::video(Some(hvcc_record(
                &entry.hvcc_box,
                track_id,
            )?)))
        }
        SampleEntry::Hev1(entry) => {
            if !codec.starts_with("hev1") {
                return Err(codec_mismatch(track_id, "hev1", codec));
            }
            Ok(CodecConfiguration::video(Some(hvcc_record(
                &entry.hvcc_box,
                track_id,
            )?)))
        }
        SampleEntry::Av01(_) => {
            if !codec.starts_with("av01") {
                return Err(codec_mismatch(track_id, "av01", codec));
            }
            // AV1 のデコーダは payload 内の Sequence Header OBU で初期化する
            Ok(CodecConfiguration::none())
        }
        SampleEntry::Vp08(_) => {
            // 登録名 (`vp8`) と ISO BMFF の fourcc 由来 (`vp08.*`) の両方を受ける
            if codec != "vp8" && codec != "vp08" && !codec.starts_with("vp08.") {
                return Err(codec_mismatch(track_id, "vp08", codec));
            }
            Ok(CodecConfiguration::none())
        }
        SampleEntry::Vp09(_) => {
            if codec != "vp09" && !codec.starts_with("vp09.") {
                return Err(codec_mismatch(track_id, "vp09", codec));
            }
            Ok(CodecConfiguration::none())
        }
        SampleEntry::Encv(entry) => {
            // 保護された sample entry は内側の codec を `frma` から判定する
            // (ISO/IEC 14496-12:2022 §8.12.1 / §8.12.3 (frma) /
            // draft-ietf-moq-cmsf-02 §5.3)。
            let inner = protected_inner_codec(TrackRole::Video, &entry.sinf_box, track_id)?;
            if !catalog_codec_matches(&inner, codec) {
                return Err(codec_mismatch(
                    track_id,
                    &String::from_utf8_lossy(&inner),
                    codec,
                ));
            }
            protected_video_codec_configuration(entry, &inner, track_id)
        }
        other => Err(CmafTrackError::new(format!(
            "unsupported video sample entry '{}' for trak {track_id}",
            sample_entry_name(other)
        ))),
    }
}

/// 保護された映像 sample entry (`encv`) の内側 codec の設定を取り出す
///
/// 保護された sample entry の子ボックスの並びは保護されていない sample entry と同じであり、
/// avcC / hvcC は `unknown_boxes` に入る (ISO/IEC 14496-12:2022 §8.12.1 /
/// draft-ietf-moq-cmsf-02 §5.3)。`hev1` はパラメータセットを in-band のみで運べるため、
/// avcC / hvcC が無い入力やパラメータセットを持たない入力は仕様上許容される
/// (ISO/IEC 14496-15:2022 §8.4.1)。この場合は起動を失敗させず、復号して再生するときだけ
/// codec 設定を要求する ([`CmafTrack::lacks_video_decoder_config`] を参照)。
///
/// AV1 は payload 内の Sequence Header OBU で初期化し、VP8 / VP9 は codec 固有の設定を
/// 持たないため、保護されていない track と同じく `None` を返す。
fn protected_video_codec_configuration(
    entry: &EncvBox,
    inner: &[u8; 4],
    track_id: u32,
) -> Result<CodecConfiguration, CmafTrackError> {
    match inner {
        b"avc1" => {
            let Some(bytes) =
                protected_codec_config_box(&entry.unknown_boxes, AvccBox::TYPE, track_id, "avcC")?
            else {
                return Ok(CodecConfiguration::video_unavailable());
            };
            let (avcc_box, _) = AvccBox::decode(&bytes).map_err(|e| {
                CmafTrackError::new(format!(
                    "failed to decode the avcC box of the protected sample entry for trak {track_id}: {e}"
                ))
            })?;
            if avcc_box.sps_list.is_empty() || avcc_box.pps_list.is_empty() {
                return Ok(CodecConfiguration::video_unavailable());
            }
            Ok(CodecConfiguration::video(Some(avcc_record(
                &avcc_box,
                track_id,
                "the avcC box of the protected sample entry",
            )?)))
        }
        b"hvc1" | b"hev1" => {
            let Some(bytes) =
                protected_codec_config_box(&entry.unknown_boxes, HvccBox::TYPE, track_id, "hvcC")?
            else {
                return Ok(CodecConfiguration::video_unavailable());
            };
            let (hvcc_box, _) = HvccBox::decode(&bytes).map_err(|e| {
                CmafTrackError::new(format!(
                    "failed to decode the hvcC box of the protected sample entry for trak {track_id}: {e}"
                ))
            })?;
            if !has_hevc_parameter_sets(&hvcc_box) {
                return Ok(CodecConfiguration::video_unavailable());
            }
            Ok(CodecConfiguration::video(Some(hvcc_record(
                &hvcc_box, track_id,
            )?)))
        }
        _ => Ok(CodecConfiguration::none()),
    }
}

/// 音声の sample entry の種類を検査し、デコーダに渡す codec 設定を取り出す
///
/// 音声のデコーダは catalog の samplerate と channelConfig から作るため、codec 固有の設定は
/// 返さない。Opus は OpusHead を返し、呼び出し側が catalog の値と照合する。
fn extract_audio_codec_configuration(
    sample_entry: &SampleEntry,
    codec: &str,
    track_id: u32,
) -> Result<CodecConfiguration, CmafTrackError> {
    match sample_entry {
        SampleEntry::Opus(entry) => {
            if !codec.starts_with("opus") {
                return Err(codec_mismatch(track_id, "Opus", codec));
            }
            let dops = &entry.dops_box;
            Ok(CodecConfiguration::opus(OpusHead {
                channel_count: dops.output_channel_count,
                pre_skip: dops.pre_skip,
                input_sample_rate: dops.input_sample_rate,
                output_gain: dops.output_gain,
            }))
        }
        SampleEntry::Mp4a(_) => {
            if codec != "mp4a" && !codec.starts_with("mp4a.") {
                return Err(codec_mismatch(track_id, "mp4a", codec));
            }
            Ok(CodecConfiguration::none())
        }
        SampleEntry::Enca(entry) => {
            // 保護された音声 track も内側の codec を `frma` から判定する。音声のデコーダは
            // catalog の samplerate と channelConfig から作るため (`AudioDecoder::build`)、
            // 内側の dOps / esds から OpusHead や AudioSpecificConfig を組み立てる必要が
            // 無い。保護されていない Opus は dOps から OpusHead を組み立てて catalog の値と
            // 照合するが、保護された track ではその照合を行わない
            let inner = protected_inner_codec(TrackRole::Audio, &entry.sinf_box, track_id)?;
            if !catalog_codec_matches(&inner, codec) {
                return Err(codec_mismatch(
                    track_id,
                    &String::from_utf8_lossy(&inner),
                    codec,
                ));
            }
            Ok(CodecConfiguration::none())
        }
        other => Err(CmafTrackError::new(format!(
            "unsupported audio sample entry '{}' for trak {track_id}",
            sample_entry_name(other)
        ))),
    }
}

/// 保護された sample entry の `frma` が指す元の codec の 4CC を返す
///
/// draft-ietf-moq-cmsf-02 §5.3 / ISO/IEC 14496-12:2022 §8.12.1 / §8.12.3 (frma):
/// 保護された sample entry は `sinf` の `frma` に保護される前の sample entry の 4CC を
/// 持つ。role に対応しない 4CC は受け付けない。
fn protected_inner_codec(
    role: TrackRole,
    sinf_box: &SinfBox,
    track_id: u32,
) -> Result<[u8; 4], CmafTrackError> {
    let data_format = sinf_box.frma_box.data_format;
    let supported = match role {
        TrackRole::Video => matches!(
            &data_format,
            b"avc1" | b"hvc1" | b"hev1" | b"av01" | b"vp08" | b"vp09"
        ),
        TrackRole::Audio => matches!(&data_format, b"Opus" | b"mp4a"),
    };
    if !supported {
        return Err(CmafTrackError::new(format!(
            "protected sample entry of trak {track_id} has an unsupported inner codec '{}'",
            String::from_utf8_lossy(&data_format)
        )));
    }
    Ok(data_format)
}

/// `frma` の 4CC が catalog の codec と一致するかを返す
///
/// VP8 は登録名 `vp8` と ISO BMFF の fourcc 由来 (`vp08`) の両方を受ける
/// (WEBCODECS-CODEC-REGISTRY §4)。moq-pub は catalog に登録名 `vp8` を載せるが `frma` は
/// `vp08` のままであるため、この 2 つの表記を同一視する。
fn catalog_codec_matches(inner: &[u8; 4], codec: &str) -> bool {
    match inner {
        b"avc1" => codec.starts_with("avc1"),
        b"hvc1" => codec.starts_with("hvc1"),
        b"hev1" => codec.starts_with("hev1"),
        b"av01" => codec.starts_with("av01"),
        b"vp08" => codec == "vp8" || codec == "vp08" || codec.starts_with("vp08."),
        b"vp09" => codec == "vp09" || codec.starts_with("vp09."),
        // ISO BMFF の fourcc は `Opus`、登録名は `opus` である。大小を問わず受ける
        b"Opus" => codec
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("opus")),
        b"mp4a" => codec == "mp4a" || codec.starts_with("mp4a."),
        _ => false,
    }
}

/// 保護された sample entry の `sinf` から tenc の既定値を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §13.1 / §15.8: 保護スキームは `tenc.default_isProtected`
/// と `schm.scheme_type` で示し、どちらも CMAF Header に置く。per-sample の情報だけを
/// locmafHeader で運ぶため、track の静的の既定値はここで写す。
///
/// 平文の sample entry と、`tenc.default_isProtected` が 0 の sample entry は `None` を
/// 返す。保護の有無はカタログの `contentProtectionRefIDs` と突き合わせて呼び出し側が
/// 判定する (draft-ietf-moq-cmsf-02 §5.2.2 / §5.3)。
///
/// # Errors
///
/// - 保護された sample entry に `schm` / `schi` / `tenc` が無い
/// - `default_per_sample_iv_size` が 0 / 8 / 16 以外
/// - `cenc` と per-sample IV、`cbcs` と constant IV の組み合わせが崩れている
fn build_tenc_defaults(
    track_id: u32,
    sample_entry: &SampleEntry,
) -> Result<Option<LocmafTencDefaults>, CmafTrackError> {
    let sinf_box = match sample_entry {
        SampleEntry::Encv(entry) => &entry.sinf_box,
        SampleEntry::Enca(entry) => &entry.sinf_box,
        _ => return Ok(None),
    };
    let schm_box = sinf_box.schm_box.as_ref().ok_or_else(|| {
        CmafTrackError::new(format!(
            "CMAF Header trak {track_id} uses a protected sample entry without a schm box"
        ))
    })?;
    let tenc_box = sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .ok_or_else(|| {
            CmafTrackError::new(format!(
                "CMAF Header trak {track_id} uses a protected sample entry without a tenc box"
            ))
        })?;
    if tenc_box.default_is_protected != 1 {
        // 保護されていない track は従来と同じく tenc を持たない扱いにする。カタログが
        // 保護を示している場合の食い違いは呼び出し側が検出する
        return Ok(None);
    }
    check_tenc_scheme(track_id, schm_box.scheme_type, tenc_box)?;
    Ok(Some(tenc_defaults(tenc_box, schm_box.scheme_type)))
}

/// 保護スキームと tenc の IV の組み合わせを検査する
///
/// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は constant IV とパターンを CMAF Header に
/// 置き、per-sample IV を持たない。`cenc` は per-sample IV を毎 chunk 運び、constant IV を
/// 持たない。この組み合わせが崩れた入力は再構成できないため拒否する。
fn check_tenc_scheme(
    track_id: u32,
    scheme_type: [u8; 4],
    tenc_box: &TencBox,
) -> Result<(), CmafTrackError> {
    let iv_size = tenc_box.default_per_sample_iv_size;
    // `TencBox` のデコードは 0 / 8 / 16 以外を拒否するが、手組みの値もここで弾く
    if !matches!(iv_size, 0 | 8 | 16) {
        return Err(CmafTrackError::new(format!(
            "CMAF Header trak {track_id} has an unsupported tenc default_per_sample_iv_size {iv_size}; expected 0, 8, or 16"
        )));
    }
    if scheme_type == *b"cbcs" && iv_size != 0 {
        return Err(CmafTrackError::new(format!(
            "CMAF Header trak {track_id} uses the cbcs scheme with per-sample IVs; cbcs requires a constant IV"
        )));
    }
    if scheme_type == *b"cenc" && iv_size == 0 {
        return Err(CmafTrackError::new(format!(
            "CMAF Header trak {track_id} uses the cenc scheme without per-sample IVs; cenc requires a per-sample IV"
        )));
    }
    Ok(())
}

/// tenc と schm の値を [`LocmafTencDefaults`] へ写す
fn tenc_defaults(tenc_box: &TencBox, scheme_type: [u8; 4]) -> LocmafTencDefaults {
    LocmafTencDefaults {
        default_is_protected: true,
        default_per_sample_iv_size: tenc_box.default_per_sample_iv_size,
        // constant IV を使わない track では None であり、空のベクタに正規化する (§13.1)
        default_constant_iv: tenc_box.default_constant_iv.clone().unwrap_or_default(),
        default_kid: tenc_box.default_kid,
        scheme_type,
        // tenc version 0 は pattern を持たないため 0 に正規化する
        default_crypt_byte_block: tenc_box
            .default_crypt_byte_block
            .map(|value| value.get())
            .unwrap_or(0),
        default_skip_byte_block: tenc_box
            .default_skip_byte_block
            .map(|value| value.get())
            .unwrap_or(0),
    }
}

/// catalog の codec と sample entry の種類が一致しないときのエラーを作る
fn codec_mismatch(track_id: u32, sample_entry: &str, catalog_codec: &str) -> CmafTrackError {
    CmafTrackError::new(format!(
        "CMAF Header sample entry '{sample_entry}' for trak {track_id} does not match the catalog codec '{catalog_codec}'"
    ))
}

/// hvcC が VPS / SPS / PPS を持つかを返す
///
/// ITU-T H.265 §7.4.2.2 の Table 7-1: 32 = VPS, 33 = SPS, 34 = PPS
fn has_hevc_parameter_sets(hvcc: &HvccBox) -> bool {
    let has = |nal_unit_type: u8| {
        hvcc.nalu_arrays
            .iter()
            .any(|array| array.nal_unit_type.get() == nal_unit_type && !array.nalus.is_empty())
    };
    has(32) && has(33) && has(34)
}

/// hvcC が VPS / SPS / PPS を持つことを確かめる
fn check_hevc_parameter_sets(hvcc: &HvccBox, track_id: u32) -> Result<(), CmafTrackError> {
    if !has_hevc_parameter_sets(hvcc) {
        return Err(CmafTrackError::new(format!(
            "the hvcC box for trak {track_id} does not contain VPS, SPS and PPS"
        )));
    }
    Ok(())
}

/// avcC を検査し、デコーダへ渡すレコード本体を返す
///
/// SPS / PPS を持たない avcC ではデコーダを初期化できないため拒否する。`origin` は
/// エラーメッセージに出す box の出所であり、保護されていない sample entry では
/// "the avcC box"、`encv` の子ボックスでは "the avcC box of the protected sample entry"
/// を渡す。
fn avcc_record(avcc_box: &AvccBox, track_id: u32, origin: &str) -> Result<Vec<u8>, CmafTrackError> {
    if avcc_box.sps_list.is_empty() || avcc_box.pps_list.is_empty() {
        return Err(CmafTrackError::new(format!(
            "{origin} for trak {track_id} does not contain SPS and PPS"
        )));
    }
    encoded_box_body(avcc_box)
}

/// hvcC を検査し、デコーダへ渡すレコード本体を返す
///
/// VPS / SPS / PPS を持たない hvcC ではデコーダを初期化できないため拒否する。
fn hvcc_record(hvcc_box: &HvccBox, track_id: u32) -> Result<Vec<u8>, CmafTrackError> {
    check_hevc_parameter_sets(hvcc_box, track_id)?;
    encoded_box_body(hvcc_box)
}

/// `unknown_boxes` にある指定の box を box header 付きのバイト列として返す
///
/// 保護された sample entry (`encv`) は codec 設定の box を `unknown_boxes` に保持する。
/// `AvccBox::decode` などは box header を含むバイト列を要求するため、decode 済みの
/// [`UnknownBox`] をそのまま encode して戻す (decode した box は宣言サイズと実サイズが
/// 一致しているため encode できる)。box が無い場合は `None` を返す。保護された `encv` は
/// avcC / hvcC を持たない入力を許容する (呼び出し側が復号の可否と合わせて判定する)。
fn protected_codec_config_box(
    boxes: &[UnknownBox],
    box_type: BoxType,
    track_id: u32,
    name: &str,
) -> Result<Option<Vec<u8>>, CmafTrackError> {
    let Some(unknown) = boxes.iter().find(|unknown| unknown.box_type == box_type) else {
        return Ok(None);
    };
    let bytes = unknown.encode_to_vec().map_err(|e| {
        CmafTrackError::new(format!(
            "failed to encode the {name} box of the protected sample entry for trak {track_id}: {e}"
        ))
    })?;
    Ok(Some(bytes))
}

/// box を encode し、box header を除いたレコード本体を返す
///
/// avcC / hvcC は 8 バイトの box header とレコード本体からなる。デコーダが要求するのは
/// レコード本体だけである。
fn encoded_box_body<T: Encode>(value: &T) -> Result<Vec<u8>, CmafTrackError> {
    let bytes = value.encode_to_vec().map_err(|e| {
        CmafTrackError::new(format!("failed to encode a codec configuration box: {e}"))
    })?;
    bytes
        .get(BoxHeader::MIN_SIZE..)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| {
            CmafTrackError::new(
                "a codec configuration box is shorter than its box header".to_string(),
            )
        })
}

/// sample entry の種類名を返す
fn sample_entry_name(entry: &SampleEntry) -> String {
    match entry {
        SampleEntry::Avc1(_) => "avc1".to_string(),
        SampleEntry::Hev1(_) => "hev1".to_string(),
        SampleEntry::Hvc1(_) => "hvc1".to_string(),
        SampleEntry::Vp08(_) => "vp08".to_string(),
        SampleEntry::Vp09(_) => "vp09".to_string(),
        SampleEntry::Av01(_) => "av01".to_string(),
        SampleEntry::Opus(_) => "Opus".to_string(),
        SampleEntry::Mp4a(_) => "mp4a".to_string(),
        SampleEntry::Flac(_) => "fLaC".to_string(),
        SampleEntry::Stpp(_) => "stpp".to_string(),
        SampleEntry::Wvtt(_) => "wvtt".to_string(),
        SampleEntry::Tx3g(_) => "tx3g".to_string(),
        SampleEntry::Encv(_) => "encv".to_string(),
        SampleEntry::Enca(_) => "enca".to_string(),
        SampleEntry::Unknown(entry) => String::from_utf8_lossy(entry.box_type.as_bytes()).into(),
    }
}

/// CMAF chunk (LOCMAF の再構成結果、または cmaf の Object) から demux した sample
///
/// `Fmp4SegmentDemuxer` の sample は入力の chunk を借用するため、呼び出し側へ渡す前に
/// 所有する `Bytes` の範囲として切り出す。入力または再構成した `Bytes` の割り当てを
/// 共有するため、長く保持する場合は必要に応じて独立した領域へ写すこと。時刻はトラックの timescale
/// 単位の decode time である。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocmafSample {
    /// サンプルデータ (mdat payload の該当範囲)
    ///
    /// 入力または再構成した `Bytes` の割り当てを共有する。長く保持すると元の割り当て
    /// 全体が残るため、小さい payload を長く保持する場合は必要に応じて写すこと。
    pub(crate) data: Bytes,
    /// decode time (トラックの timescale 単位)
    pub(crate) decode_time: u64,
    /// サンプルの尺 (トラックの timescale 単位)
    pub(crate) duration: u32,
    /// キーフレームかどうか
    pub(crate) keyframe: bool,
    /// composition time offset (トラックの timescale 単位)
    pub(crate) composition_time_offset: Option<i64>,
    /// CENC の per-sample 暗号化情報
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: 再構成した `senc` / `saiz` / `saio` を
    /// `Fmp4SegmentDemuxer` が解釈した結果をそのまま保持する。保護されていない track は
    /// `None`、保護された track は全 sample が `Some` になる。`cbcs` の full-sample
    /// 暗号化 + constant IV のように per-sample の補助情報が無い場合は、全フィールドが空の
    /// `Some` になる。
    pub(crate) encryption_info: Option<SampleEncryptionInfo>,
    /// prft で換算した壁時計の時刻 (Unix epoch マイクロ秒)
    ///
    /// cmaf の sample で、prft の対応をまだ読んでいない track では `None` になり、
    /// メディア時刻として扱う。LOCMAF の sample は常に `None` である。
    pub(crate) wall_clock_us: Option<i64>,
}

/// 1 つの Object を処理した結果
///
/// LOCMAF の再構成の結果を表す。cmaf の分割・検証は [`CmafObjectOutcome`] を返す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocmafObjectOutcome {
    /// demux した sample 列 (event-only の chunk では空)
    Samples(Vec<LocmafSample>),
    /// Object を捨てた (理由はログに残している)
    Dropped,
    /// 0 でない composition time offset を検出した
    ///
    /// composition time offset (B フレーム) は本実装の対応範囲外である。呼び出し側は track を
    /// 対応外にし、以後の Object をすべて破棄する。
    UnsupportedCompositionOffset,
}

/// cmaf の Object に含まれる 1 組の CMAF Chunk (moof + mdat) と、その前の box の解析結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CmafObjectSegment {
    /// demux した sample 列
    pub(crate) samples: Vec<LocmafSample>,
    /// moof より前の prft の解析結果
    pub(crate) prft: CmafSegmentPrft,
    /// moof より前の Event Message Box (`emsg`) の解析結果 (出現順)
    ///
    /// 不正な emsg は解析時に警告を残して取り除く。media の sample の復号・録画・時刻付け
    /// には影響させない。
    pub(crate) event_messages: Vec<EventMessage>,
}

/// 1 組の moof より前にあった prft の解析結果
///
/// ISO/IEC 14496-12:2022 §8.16.5.1: prft は次の moof を参照し、styp / sidx などの後、
/// その moof の前に置かれる。1 組の CMAF Chunk につき prft は高々 1 つである
/// (draft-einarsson-moq-locmaf-02 §2)。防御的に複数あった場合は最後の受理できるものを使う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CmafSegmentPrft {
    /// prft が無い
    None,
    /// 受理できる prft
    ///
    /// flags が live capture の時刻を表し、reference_track_ID が media trak と一致する。
    Correspondence(ProducerReferenceTime),
    /// 不正な prft (理由を英語で保持する)
    ///
    /// 呼び出し側は英語の debug ログを出し、prft が無いものとして扱う。media の復号には
    /// 影響しないため、Object の破棄や track の対応外にはしない。
    Invalid(String),
}

/// cmaf の Object 1 つを分割し、demux した結果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CmafObjectOutcome {
    /// moof + mdat の組ごとの sample 列 (event-only の chunk では sample が空)
    Segments(Vec<CmafObjectSegment>),
    /// Object を捨てた (理由はログに残している)
    Dropped,
    /// 0 でない composition time offset を検出した
    UnsupportedCompositionOffset,
}

/// cmaf の prft が伝える media time と壁時計の対応を track ごとに共有する状態
///
/// ISO/IEC 14496-12:2022 §8.16.5.3: prft は media time と UTC の対応を伝える。cmaf の
/// Object は moof の前の prft を持つことがあり、moq-sub はその対応で sample の時刻を
/// 壁時計の時刻へ換算する。映像は Group ごとに別の stream task が並行に動き、音声も
/// subgroup stream と datagram の両方から届くため、状態は track ごとに 1 つ作って
/// `Arc` で共有する。
///
/// 状態を 1 つのタスクへ所有させてチャネルで操作を依頼する構成は採らない。組の読み出し・
/// 更新・換算は sample 列を受け取った同じ同期区間の中で行う短い処理であり、チャネルに
/// すると chunk 1 つごとに往復が増えて受信経路が応答待ちになる。ロックは組ごとの換算の
/// 間だけ持ち、await をまたがない。
#[derive(Debug)]
pub(crate) struct CmafPrftState {
    /// 保持している対応
    ///
    /// `media_time` が最も大きい prft を保持する。後から届く古い Object (FETCH の応答や
    /// 重複した Object) の prft で、保持している対応が古いものに戻らないようにするためである。
    correspondence: std::sync::Mutex<Option<ProducerReferenceTime>>,
}

impl CmafPrftState {
    /// 対応をまだ持たない状態を作る
    pub(crate) fn new() -> Self {
        Self {
            correspondence: std::sync::Mutex::new(None),
        }
    }

    /// 組ごとの prft を sample の時刻へ適用する
    ///
    /// `segments` を組の順に処理する。prft のある組はその対応で換算し、保持している対応より
    /// `media_time` が大きいときだけ状態を更新する (古い prft でもその組の換算には使う)。
    /// prft のない組と不正な prft の組は、その時点の状態で換算する。対応を持つ前の組は
    /// メディア時刻のまま (`wall_clock_us` が `None`) になる。1 回でも対応を読んだ track は、
    /// 以後の組がすべて壁時計になるため、壁時計からメディア時刻に戻ることはない。
    pub(crate) fn apply(&self, segments: &mut [CmafObjectSegment], timescale: NonZeroU32) {
        // 読んだ対応と換算に使う対応が入れ替わらないよう、組の処理が終わるまでロックを持つ
        let mut correspondence = self
            .correspondence
            .lock()
            .expect("the cmaf prft state lock is not poisoned");
        for segment in segments {
            let segment_correspondence = match &segment.prft {
                CmafSegmentPrft::Correspondence(prft) => {
                    // 新しい対応だけを保持する。古い prft はその組の換算にだけ使う
                    if correspondence
                        .as_ref()
                        .is_none_or(|held| prft.media_time > held.media_time)
                    {
                        *correspondence = Some(*prft);
                    }
                    Some(*prft)
                }
                CmafSegmentPrft::Invalid(reason) => {
                    // 不正な prft は media の復号に影響しないため、Object を破棄せず
                    // prft が無いものとして扱う
                    tracing::debug!("Ignoring an invalid cmaf prft: {reason}");
                    *correspondence
                }
                CmafSegmentPrft::None => *correspondence,
            };
            if let Some(prft) = segment_correspondence {
                for sample in &mut segment.samples {
                    sample.wall_clock_us = Some(prft.wall_clock_us(sample.decode_time, timescale));
                }
            }
        }
    }
}

/// group 内の full / delta の参照状態と、再構成済み chunk の demux を担う
///
/// draft-einarsson-moq-locmaf-02 §3 / §7 / §12: 1 つの MOQT group の Object は 1 本の
/// subgroup に順に載り、直前の chunk を参照する delta を持つ。そのため group ごとに 1 つ
/// 作り、Object ID の飛びを検出したら [`LocmafGroupState::reset`] する。
pub(crate) struct LocmafGroupReceiver {
    /// track の情報
    track: std::sync::Arc<CmafTrack>,
    /// 初期化済みの demuxer (group ごとに clone する)
    demuxer: Fmp4SegmentDemuxer,
    /// in-group の delta 参照状態
    state: LocmafGroupState,
    /// 直前に受け取った Object ID (連続性の判定に使う)
    last_object_id: Option<u64>,
}

impl LocmafGroupReceiver {
    /// group の受信状態を作る
    pub(crate) fn new(track: std::sync::Arc<CmafTrack>) -> Self {
        track.new_group_receiver()
    }

    /// この group が使う track の情報を返す
    pub(crate) fn track(&self) -> &CmafTrack {
        &self.track
    }

    /// in-group の参照状態を捨てる
    ///
    /// 配送しない Object (フィルタで落ちた Object など) を読んだ場合に呼ぶ。次の full chunk
    /// または rawBoxes Object から再開する (§3)。
    pub(crate) fn reset(&mut self) {
        self.state.reset();
        self.last_object_id = None;
    }

    /// スライスで受け取った LOCMAF Object を受け取り、demux した sample を返す
    ///
    /// テスト用のラッパーであり、入力をコピーして [`Self::accept_object_bytes`] へ渡す。
    #[cfg(test)]
    pub(crate) fn accept_object(&mut self, object_id: u64, payload: &[u8]) -> LocmafObjectOutcome {
        self.accept_object_bytes(object_id, Bytes::copy_from_slice(payload))
    }

    /// `Bytes` を受け取り、payload のコピーを作らずに LOCMAF Object を受け取る
    ///
    /// Object ID が 1 ずつ増えない場合は、Object 欠落とみなして in-group の参照状態を捨てる
    /// (§3)。捨てた後に delta だけが届いた場合は参照が無いため適用せず、次の full chunk
    /// または rawBoxes Object から再開する。
    /// rawBoxes の Object と sample は `payload` の範囲を共有する。moof を持つ Object の
    /// sample は再構成したバッファを共有する。
    pub(crate) fn accept_object_bytes(
        &mut self,
        object_id: u64,
        payload: Bytes,
    ) -> LocmafObjectOutcome {
        if let Some(last_object_id) = self.last_object_id
            && object_id != last_object_id.saturating_add(1)
        {
            // LOCMAF では Object ID の飛びがそのまま欠落であり、gap による意図的なスキップは
            // 扱わない (§3)
            tracing::warn!(
                "LOCMAF object ID gap detected; discarding the in-group delta state: expected={}, received={object_id}",
                last_object_id.saturating_add(1)
            );
            self.state.reset();
        }
        self.last_object_id = Some(object_id);

        let object = match LocmafObject::decode_bytes(payload) {
            Ok(object) => object,
            Err(e) => {
                tracing::warn!("Failed to decode a LOCMAF object: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
        };
        if let Some(raw_boxes) = object.raw_boxes_bytes() {
            // rawBoxes Object は CMAF chunk そのものであり、再構成を要さない (§9.4)。
            // `apply` は参照状態を reset する (§9.3)
            if let Err(e) = self.state.apply(&object) {
                // rawBoxes では通常起きないが、状態機械の不整合を黙って隠さない
                tracing::warn!("Failed to apply a rawBoxes LOCMAF object: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
            return self.demux_chunk(raw_boxes.clone());
        }

        let chunk = match self.state.apply(&object) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                // rawBoxes 以外で `None` は仕様上起きない
                tracing::warn!("A LOCMAF object yielded no chunk; discarding it");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
            Err(e) => {
                tracing::warn!("Failed to apply a LOCMAF object: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
        };

        // 表示時刻は DTS を使うため composition time offset は不要である (§16)
        let reconstructed = match chunk.reconstruct(&self.track.track_defaults) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!("Failed to reconstruct a LOCMAF chunk: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
        };
        self.demux_chunk(Bytes::from(reconstructed))
    }

    /// CMAF chunk を demux して所有する sample 列を返す
    fn demux_chunk(&mut self, chunk: Bytes) -> LocmafObjectOutcome {
        let demuxed = match self.demuxer.handle_media_segment(&chunk) {
            Ok(samples) => samples,
            Err(e) => {
                tracing::warn!("Failed to demux a LOCMAF chunk: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
        };
        let mut samples = Vec::new();
        for sample in &demuxed {
            let start = match usize::try_from(sample.data_offset) {
                Ok(start) => start,
                Err(_) => {
                    tracing::warn!("A demuxed LOCMAF sample offset exceeds usize::MAX");
                    self.state.reset();
                    return LocmafObjectOutcome::Dropped;
                }
            };
            let end = match start.checked_add(sample.data_size) {
                Some(end) if end <= chunk.len() => end,
                _ => {
                    tracing::warn!("A demuxed LOCMAF sample range exceeds the chunk length");
                    self.state.reset();
                    return LocmafObjectOutcome::Dropped;
                }
            };
            samples.push(LocmafSample {
                data: chunk.slice(start..end),
                decode_time: sample.timestamp,
                duration: sample.duration,
                keyframe: sample.keyframe,
                composition_time_offset: sample.composition_time_offset,
                encryption_info: sample.encryption_info.clone(),
                // LOCMAF の時刻はメディア時刻であり、prft を持たない
                wall_clock_us: None,
            });
        }
        // composition time offset (B フレーム) は本実装の対応範囲外である。0 でない sample を
        // 検出したら、その track を対応外として呼び出し側に伝える。rawBoxes Object も
        // 同じ demux を通るため、ここで一元的に検査する
        if samples.iter().any(|sample| {
            sample
                .composition_time_offset
                .is_some_and(|offset| offset != 0)
        }) {
            return LocmafObjectOutcome::UnsupportedCompositionOffset;
        }
        LocmafObjectOutcome::Samples(samples)
    }
}

/// FETCH 応答のように 1 本の stream で複数の Group を運ぶ経路のための group 受信状態
///
/// draft-ietf-moq-transport-23 §11.4 の FETCH 応答は Group ID を跨いで Object を運ぶ。
/// LOCMAF の delta は同じ group の直前の chunk だけを参照するため、Group ID が変わったら
/// 前の group の参照状態を捨て、新しい group の状態で最初から始める (§3)。
pub(crate) struct LocmafGroupReceiverSet {
    /// track の情報
    track: std::sync::Arc<CmafTrack>,
    /// 現在の Group ID とその受信状態
    current: Option<(u64, LocmafGroupReceiver)>,
}

impl LocmafGroupReceiverSet {
    /// 空の状態を作る
    pub(crate) fn new(track: std::sync::Arc<CmafTrack>) -> Self {
        Self {
            track,
            current: None,
        }
    }

    /// 指定の Group ID の受信状態を返す
    ///
    /// Group ID が変わったら前の状態を捨てる。Group 内の最初の moof を持つ Object は full
    /// header でなければならず (§7.1)、前の group の参照状態を引き継ぐことはない。
    pub(crate) fn receiver_for(&mut self, group_id: u64) -> &mut LocmafGroupReceiver {
        let replace = self
            .current
            .as_ref()
            .is_none_or(|(current_group_id, _)| *current_group_id != group_id);
        if replace {
            self.current = Some((group_id, self.track.new_group_receiver()));
        }
        &mut self
            .current
            .as_mut()
            .expect("a receiver is inserted when it is missing")
            .1
    }

    /// 現在の group の参照状態を捨てる
    ///
    /// Object Status のみの Object など、delta の参照連鎖を途切れさせる Object を読んだ
    /// 場合に呼ぶ。次の Object は full chunk または rawBoxes Object でなければならない。
    pub(crate) fn reset(&mut self) {
        self.current = None;
    }
}

/// cmaf の track で 1 本の受信経路が使う Object の解析状態
///
/// draft-ietf-moq-cmsf-02 §3.3: cmaf の Object payload は CMAF chunk (moof + mdat) の列である。
/// LOCMAF と違い Object 間の参照状態を持たないため、初期化済みの demuxer だけを保持する。
/// stream や datagram の受信ごとに 1 つ作り、[`Self::accept_object_bytes`] へ Object を順に渡す。
pub(crate) struct CmafObjectReceiver {
    /// track の情報
    track: std::sync::Arc<CmafTrack>,
    /// 初期化済みの demuxer
    demuxer: Fmp4SegmentDemuxer,
}

impl CmafObjectReceiver {
    /// track の情報から受信状態を作る
    pub(crate) fn new(track: std::sync::Arc<CmafTrack>) -> Self {
        let demuxer = track.new_demuxer();
        Self { track, demuxer }
    }

    /// この受信経路が使う track の情報を返す
    pub(crate) fn track(&self) -> &CmafTrack {
        &self.track
    }

    #[cfg(test)]
    pub(crate) fn accept_object(&mut self, object_id: u64, payload: &[u8]) -> CmafObjectOutcome {
        self.accept_object_bytes(object_id, &Bytes::copy_from_slice(payload))
    }

    /// `Bytes` を受け取り、payload のコピーを作らずに cmaf の Object を受け取る
    ///
    /// 戻り値は [`CmafObjectOutcome`] の 3 通りである。`object_id` は Group 内の
    /// Object ID であり、Group の先頭 Object (Object ID 0) の keyframe 検査に使う
    /// (draft-ietf-moq-cmsf-02 §3.4)。`payload` の範囲は demux した sample に共有される。
    pub(crate) fn accept_object_bytes(
        &mut self,
        object_id: u64,
        payload: &Bytes,
    ) -> CmafObjectOutcome {
        parse_cmaf_object_bytes(&self.track, &mut self.demuxer, object_id, payload)
    }
}

/// cmaf の Object payload を moof + mdat の組へ分割し、demux した sample を返す
///
/// draft-ietf-moq-cmsf-02 §3.3 は 1 Object に複数の CMAF Chunk を許すが、
/// [`Fmp4SegmentDemuxer::handle_media_segment`] は 1 回の呼び出しで 1 組しか処理できない。
/// そのためトップレベルの box の境界で分割し、組ごとに demux する。`moof` の前にある box
/// (`prft` など) は、直後の組に含めて渡す。
///
/// 次の検査に反した Object は破棄し、英語の警告を残す (`Dropped`)。
///
/// - moof + mdat の組を 1 つ以上含む
/// - すべての traf の track_ID が、CMAF Header の media trak と一致する
/// - Group の先頭 Object (Object ID 0) の先頭 sample が keyframe である (§3.4)
///
/// 0 でない composition time offset を検出した場合は、その track を対応外にするため
/// `UnsupportedCompositionOffset` を返す。B フレームは CMSF の違反ではないため、Object を
/// 破棄するだけの `Dropped` とは分ける。
///
/// demux した sample は入力の `Bytes` の範囲として切り出す。入力の `Bytes` の割り当てを
/// 共有するため、長く保持する場合は必要に応じて独立した領域へ写すこと。
///
/// 戻り値の組ごとに、moof より前の prft の解析結果を [`CmafSegmentPrft`] として返す。
/// 対応の参照も時刻の換算もしない (呼び出し側が [`CmafPrftState`] で行う)。
///
/// 戻り値の組ごとに、moof より前の Event Message Box (`emsg`) の解析結果も
/// [`CmafObjectSegment::event_messages`] として返す。1 つの組に複数の emsg を置ける。
/// 不正な emsg はその box だけ警告を残して読み飛ばし、media の受理と sample の復号は止めない。
///
/// `Bytes` を受け取り、payload のコピーを作らずに cmaf の Object を解析する
fn parse_cmaf_object_bytes(
    track: &CmafTrack,
    demuxer: &mut Fmp4SegmentDemuxer,
    object_id: u64,
    payload: &Bytes,
) -> CmafObjectOutcome {
    let segments = match split_media_segments(payload) {
        Ok(segments) => segments,
        Err(e) => {
            tracing::warn!("Failed to split a cmaf object into CMAF chunks: {e}");
            return CmafObjectOutcome::Dropped;
        }
    };
    if segments.is_empty() {
        tracing::warn!("Discarding a cmaf object that contains no moof + mdat pair");
        return CmafObjectOutcome::Dropped;
    }

    let mut segments_out = Vec::new();
    for segment_range in &segments {
        let segment = payload.slice(segment_range.clone());
        let moof_offset = match find_moof_offset(&segment) {
            Ok(offset) => offset,
            Err(e) => {
                tracing::warn!("Discarding a cmaf object: {e}");
                return CmafObjectOutcome::Dropped;
            }
        };
        // demuxer は init segment で読み飛ばしたトラックの traf を、エラーにせず無視する。
        // そのため demux の結果だけでは「1 つの Object が単一の track だけを運ぶ」ことを
        // 確かめられない。moof の traf の track_ID を直接照合する (CMSF-02 §3.3)
        if let Err(e) = check_segment_track_ids(&segment, moof_offset, track.track_id()) {
            tracing::warn!("Discarding a cmaf object: {e}");
            return CmafObjectOutcome::Dropped;
        }
        // prft は次の moof を参照する (ISO/IEC 14496-12:2022 §8.16.5.1)。moof より前の
        // box を走査し、この組の sample に対応づける
        let prft = parse_segment_prft(&segment, moof_offset, track.track_id());
        // emsg も moof より前の box が、この組のイベントを運ぶ。不正な box はその box だけ
        // 読み飛ばし、media の受理と sample の復号は止めない
        let event_messages = parse_segment_event_messages(&segment, moof_offset);
        let demuxed = match demuxer.handle_media_segment(&segment) {
            Ok(samples) => samples,
            Err(e) => {
                tracing::warn!("Failed to demux a cmaf chunk: {e}");
                return CmafObjectOutcome::Dropped;
            }
        };
        let mut samples = Vec::new();
        for sample in &demuxed {
            let start = match usize::try_from(sample.data_offset) {
                Ok(start) => start,
                Err(_) => {
                    tracing::warn!("A demuxed cmaf sample offset exceeds usize::MAX");
                    return CmafObjectOutcome::Dropped;
                }
            };
            let end = match start.checked_add(sample.data_size) {
                Some(end) if end <= segment.len() => end,
                _ => {
                    tracing::warn!("A demuxed cmaf sample range exceeds the chunk length");
                    return CmafObjectOutcome::Dropped;
                }
            };
            samples.push(LocmafSample {
                data: segment.slice(start..end),
                decode_time: sample.timestamp,
                duration: sample.duration,
                keyframe: sample.keyframe,
                composition_time_offset: sample.composition_time_offset,
                encryption_info: sample.encryption_info.clone(),
                // prft の対応による換算は呼び出し側が行う
                wall_clock_us: None,
            });
        }
        segments_out.push(CmafObjectSegment {
            samples,
            prft,
            event_messages,
        });
    }

    // composition time offset (B フレーム) は本実装の対応範囲外である。0 でない sample を
    // 検出したら track を対応外にする (Object 単位の破棄ではない)
    if segments_out.iter().any(|segment| {
        segment.samples.iter().any(|sample| {
            sample
                .composition_time_offset
                .is_some_and(|offset| offset != 0)
        })
    }) {
        return CmafObjectOutcome::UnsupportedCompositionOffset;
    }
    // Group の先頭 Object はキーフレームから始まらなければならない (CMSF-02 §3.4)。
    // 2 つ目以降の Object は sample の keyframe をそのまま使う
    if object_id == 0
        && !segments_out
            .first()
            .and_then(|segment| segment.samples.first())
            .is_some_and(|sample| sample.keyframe)
    {
        tracing::warn!(
            "Discarding a cmaf object: the first sample of a group-leading object is not a keyframe"
        );
        return CmafObjectOutcome::Dropped;
    }
    CmafObjectOutcome::Segments(segments_out)
}

/// 1 組の moof より前にある prft を解析する
///
/// 1 組の CMAF Chunk につき prft は高々 1 つである (draft-einarsson-moq-locmaf-02 §2)。
/// 防御的に複数ある場合は、受理できるもののうち最後のものを使う。次の prft は不正として
/// 返す (呼び出し側が英語の debug ログを出し、prft が無いものとして扱う)。
///
/// - 長さや version が ISO/IEC 14496-12:2022 §8.16.5 の構造に合わない
/// - reference_track_ID が、init segment の media trak の track_ID と一致しない。cmaf の
///   Object は単一の track だけを運ぶため (draft-ietf-moq-cmsf-02 §3.3)、他の track を指す
///   prft はこの組の sample の対応を表さない
/// - flags が live capture の時刻を表す値ではない (§8.16.5.1)。prft は「この track の tfdt は
///   壁時計である」という印として使うため、UTC に揃わない時刻を運ぶ prft は印にならない
fn parse_segment_prft(
    segment: &[u8],
    moof_offset: usize,
    expected_track_id: u32,
) -> CmafSegmentPrft {
    let mut correspondence = None;
    let mut invalid_reason = None;
    let mut offset = 0usize;
    while offset < moof_offset {
        let (header, header_len) = match BoxHeader::decode(&segment[offset..moof_offset]) {
            Ok(decoded) => decoded,
            Err(e) => {
                return CmafSegmentPrft::Invalid(format!(
                    "failed to read a top-level box before a cmaf moof box: {e}"
                ));
            }
        };
        let size = match usize::try_from(header.box_size.get()) {
            Ok(size) => size,
            Err(_) => {
                return CmafSegmentPrft::Invalid(
                    "a box size before a cmaf moof box exceeds usize::MAX".to_string(),
                );
            }
        };
        if size < header_len {
            return CmafSegmentPrft::Invalid(
                "a box size before a cmaf moof box is smaller than its box header".to_string(),
            );
        }
        let Some(end) = offset.checked_add(size) else {
            return CmafSegmentPrft::Invalid(
                "a box offset before a cmaf moof box overflows".to_string(),
            );
        };
        if end > moof_offset {
            return CmafSegmentPrft::Invalid(
                "a box size before a cmaf moof box exceeds the moof offset".to_string(),
            );
        }
        if header.box_type == BoxType::Normal(*b"prft") {
            match ProducerReferenceTime::decode(&segment[offset..end]) {
                Ok((prft, _)) => {
                    if prft.reference_track_id != expected_track_id {
                        invalid_reason = Some(format!(
                            "the prft references track_ID {}, but the CMAF Header declares track_ID {expected_track_id}",
                            prft.reference_track_id
                        ));
                    } else if !prft::is_live_capture_flags(prft.flags) {
                        invalid_reason = Some(format!(
                            "the prft flags {} do not mark a live-captured timestamp",
                            prft.flags
                        ));
                    } else {
                        correspondence = Some(prft);
                    }
                }
                Err(e) => {
                    invalid_reason = Some(format!("failed to decode a prft box: {e}"));
                }
            }
        }
        offset = end;
    }
    if let Some(prft) = correspondence {
        return CmafSegmentPrft::Correspondence(prft);
    }
    match invalid_reason {
        Some(reason) => CmafSegmentPrft::Invalid(reason),
        None => CmafSegmentPrft::None,
    }
}

/// 1 組の moof より前にある Event Message Box (`emsg`) を解析する
///
/// ISO/IEC 23009-1:2022 の Event Message Box を [`EventMessage::decode_box`] で解析し、
/// 出現順に返す。1 つの組に複数の `emsg` を置ける。次の場合はその box を解析できず、
/// 呼び出し側が英語の警告を残して media の受理を続ける。
///
/// - `emsg` の decode に失敗した (version 不正、NUL 終端や UTF-8 不正、固定フィールドの
///   途中切れ、box size が FullBox header より小さいなど)
/// - moof より前のトップレベル box の header や size が読めない
///
/// `emsg` の box の枠が正しく読める場合は、その box の decode に失敗しても警告を残して
/// 次の box を読み続ける。トップレベル box の枠が壊れている場合 (header や size が不正、
/// size が moof の位置を超える) は、後続の box も位置を決められないため走査を打ち切る。
/// この場合は media 側の分割も同じ枠を使うため Object は従来どおり破棄される。
fn parse_segment_event_messages(segment: &[u8], moof_offset: usize) -> Vec<EventMessage> {
    let mut event_messages = Vec::new();
    let mut offset = 0usize;
    while offset < moof_offset {
        let (header, header_len) = match BoxHeader::decode(&segment[offset..moof_offset]) {
            Ok(decoded) => decoded,
            Err(e) => {
                tracing::warn!(
                    "Failed to read a top-level box before a cmaf moof box while looking for emsg boxes: {e}"
                );
                break;
            }
        };
        let size = match usize::try_from(header.box_size.get()) {
            Ok(size) => size,
            Err(_) => {
                tracing::warn!(
                    "A top-level box size before a cmaf moof box exceeds usize::MAX while looking for emsg boxes"
                );
                break;
            }
        };
        if size < header_len {
            tracing::warn!(
                "A top-level box size before a cmaf moof box is smaller than its box header while looking for emsg boxes (box_size={}, header_len={})",
                size,
                header_len
            );
            break;
        }
        let Some(end) = offset.checked_add(size) else {
            tracing::warn!(
                "A top-level box offset before a cmaf moof box overflows while looking for emsg boxes"
            );
            break;
        };
        if end > moof_offset {
            tracing::warn!(
                "A top-level box size before a cmaf moof box exceeds the moof offset while looking for emsg boxes (offset={}, box_size={}, moof_offset={})",
                offset,
                size,
                moof_offset
            );
            break;
        }
        if header.box_type == BoxType::Normal(*b"emsg") {
            match EventMessage::decode_box(&segment[offset..end]) {
                Ok((message, consumed)) => {
                    if consumed == size {
                        event_messages.push(message);
                    } else {
                        tracing::warn!(
                            "Discarding an emsg box whose decoded size does not match its box size (decoded={}, box_size={})",
                            consumed,
                            size
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Discarding a malformed emsg box in a cmaf object (offset={}, size={}): {e}",
                        offset,
                        size
                    );
                }
            }
        }
        offset = end;
    }
    event_messages
}

/// cmaf の Object payload を moof + mdat の組ごとの範囲に分割する
///
/// 戻り値の各範囲は、直前の組の `mdat` の直後から次の `mdat` の末尾までである。組の先頭に
/// ある `prft` / `styp` / `sidx` / `free` などの box は、demuxer が読み飛ばすため範囲に含める
/// (ISO/IEC 14496-12 4.2.2)。`moof` の後ろに `mdat` が無い入力はエラーにする。
fn split_media_segments(payload: &[u8]) -> Result<Vec<std::ops::Range<usize>>, CmafTrackError> {
    let mut segments = Vec::new();
    let mut offset = 0usize;
    let mut segment_start = 0usize;
    let mut moof_seen = false;
    while offset < payload.len() {
        let (header, header_len) = BoxHeader::decode(&payload[offset..]).map_err(|e| {
            CmafTrackError::new(format!(
                "failed to read a top-level box in a cmaf object: {e}"
            ))
        })?;
        let size = usize::try_from(header.box_size.get()).map_err(|_| {
            CmafTrackError::new("a box size in a cmaf object exceeds usize::MAX".to_string())
        })?;
        if size < header_len {
            return Err(CmafTrackError::new(
                "a box size in a cmaf object is smaller than its box header".to_string(),
            ));
        }
        let end = offset.checked_add(size).ok_or_else(|| {
            CmafTrackError::new("a box offset in a cmaf object overflows".to_string())
        })?;
        if end > payload.len() {
            return Err(CmafTrackError::new(
                "a box size in a cmaf object exceeds the input length".to_string(),
            ));
        }
        if header.box_type == MoofBox::TYPE {
            if moof_seen {
                return Err(CmafTrackError::new(
                    "a cmaf object has a moof box without a following mdat box".to_string(),
                ));
            }
            moof_seen = true;
        } else if header.box_type == MdatBox::TYPE && moof_seen {
            segments.push(segment_start..end);
            segment_start = end;
            moof_seen = false;
        }
        offset = end;
    }
    if moof_seen {
        return Err(CmafTrackError::new(
            "a cmaf object ends with a moof box without an mdat box".to_string(),
        ));
    }
    Ok(segments)
}

/// 1 組の CMAF chunk の traf がすべて同じ track_ID を指すことを確かめる
///
/// CMSF-02 §3.3: cmaf の Object は単一の track だけを運ぶ。`Fmp4SegmentDemuxer` は init
/// segment で読み飛ばしたトラックの traf を黙って捨てるため、track の一致は moof を直接
/// 読んで確かめる。traf の数は問わない (1 つの moof に同じトラックの traf を複数置くことを
/// ISO/IEC 14496-12 が認めているため)。
fn check_segment_track_ids(
    segment: &[u8],
    moof_offset: usize,
    expected_track_id: u32,
) -> Result<(), CmafTrackError> {
    let (moof, _) = MoofBox::decode(&segment[moof_offset..])
        .map_err(|e| CmafTrackError::new(format!("failed to decode a cmaf moof box: {e}")))?;
    for traf in &moof.traf_boxes {
        if traf.tfhd_box.track_id != expected_track_id {
            return Err(CmafTrackError::new(format!(
                "a cmaf object has a traf for track_ID {}, but the CMAF Header declares track_ID {expected_track_id}",
                traf.tfhd_box.track_id
            )));
        }
    }
    Ok(())
}

/// CMAF chunk の中から最初の moof の位置を返す
fn find_moof_offset(segment: &[u8]) -> Result<usize, CmafTrackError> {
    let mut offset = 0usize;
    while offset < segment.len() {
        let (header, header_len) = BoxHeader::decode(&segment[offset..]).map_err(|e| {
            CmafTrackError::new(format!(
                "failed to read a top-level box in a cmaf chunk: {e}"
            ))
        })?;
        if header.box_type == MoofBox::TYPE {
            return Ok(offset);
        }
        let size = usize::try_from(header.box_size.get()).map_err(|_| {
            CmafTrackError::new("a box size in a cmaf chunk exceeds usize::MAX".to_string())
        })?;
        if size < header_len {
            return Err(CmafTrackError::new(
                "a box size in a cmaf chunk is smaller than its box header".to_string(),
            ));
        }
        let end = offset.checked_add(size).ok_or_else(|| {
            CmafTrackError::new("a box offset in a cmaf chunk overflows".to_string())
        })?;
        if end > segment.len() {
            return Err(CmafTrackError::new(
                "a box size in a cmaf chunk exceeds the chunk length".to_string(),
            ));
        }
        offset = end;
    }
    Err(CmafTrackError::new(
        "a cmaf chunk does not contain a moof box".to_string(),
    ))
}

/// decode time をマイクロ秒へ換算する
///
/// draft-einarsson-moq-locmaf-02 §16 (Frame Interface) に従い sample の decode time を
/// 時刻として使う。マイクロ秒への換算は本実装の規約である
/// ([`shiguredo_moqt::loc::timestamp_us`] と同じ)。live capture の tfdt は Unix epoch
/// マイクロ秒 (約 1.8e15) であり、timescale が 1,000,000 のときに `u64` の乗算では桁が
/// あふれるため、`u128` で中間計算する。換算結果が `i64::MAX` を超える場合は飽和させる。
pub(crate) fn decode_time_us(decode_time: u64, timescale: u32) -> i64 {
    if timescale == 0 {
        // mdhd.timescale は仕様上 0 にならない。防御的に最大値へ飽和させる
        return i64::MAX;
    }
    let micros = u128::from(decode_time) * 1_000_000 / u128::from(timescale);
    i64::try_from(micros).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// decode time のマイクロ秒換算が桁あふれしないこと
    ///
    /// live capture の tfdt は Unix epoch マイクロ秒であり、timescale 1,000,000 では
    /// u64 の乗算が桁あふれする。
    #[test]
    fn decode_time_conversion_does_not_overflow() {
        assert_eq!(
            decode_time_us(1_800_000_000_000_000, 1_000_000),
            1_800_000_000_000_000
        );
        assert_eq!(decode_time_us(90_000, 90_000), 1_000_000);
        assert_eq!(decode_time_us(3_000, 90_000), 33_333);
        assert_eq!(decode_time_us(0, 90_000), 0);
        assert_eq!(decode_time_us(u64::MAX, 1), i64::MAX);
        assert_eq!(decode_time_us(1, 0), i64::MAX);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::num::NonZeroU32;

    use shiguredo_moqt::locmaf::{LocmafCenc, LocmafChunk, LocmafGroupState, LocmafSubsampleMap};
    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
    use shiguredo_mp4::boxes::{
        AudioSampleEntryFields, Avc1Box, DopsBox, EncaBox, EncvBox, FrmaBox, HvccBox,
        HvccNalUintArray, OpusBox, PsshBox, SampleEncryptionInfo, SchiBox, SchmBox, SinfBox,
        Subsample, TencBox, UnknownBox, VisualSampleEntryFields,
    };
    use shiguredo_mp4::demux::{DemuxError, Fmp4FileDemuxer, Input};
    use shiguredo_mp4::mux::{
        EditList, Fmp4SegmentMuxer, Sample, SegmentMuxerOptions, TrackMetadata,
    };
    use shiguredo_mp4::{Encode, FixedPointNumber, TrackKind, Uint};

    /// テストで使うタイムスケール (90 kHz)
    pub(crate) const TIMESCALE: u32 = 90_000;
    /// テストで使う 1 sample の尺 (90 kHz で 1/30 秒)
    pub(crate) const SAMPLE_DURATION: u32 = 3_000;
    /// テストで使う catalog の codec 文字列
    pub(crate) const TEST_CODEC: &str = "vp8";

    /// テストで使う VP8 の sample entry を作る
    pub(crate) fn vp8_sample_entry() -> SampleEntry {
        SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
            video_full_range_flag: false,
            colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_BT709,
            transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_BT709,
            matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_BT709,
            width: 64,
            height: 48,
        }))
    }

    /// テストで使う映像 sample entry の共通フィールド
    pub(crate) fn visual_fields(width: u16, height: u16) -> VisualSampleEntryFields {
        VisualSampleEntryFields {
            data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            width,
            height,
            horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
            vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
            frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
            compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
            depth: VisualSampleEntryFields::DEFAULT_DEPTH,
        }
    }

    /// SPS / PPS を持つ avc1 の sample entry を作る
    pub(crate) fn avc1_sample_entry() -> SampleEntry {
        let avcc_box = shiguredo_mp4::boxes::AvccBox {
            avc_profile_indication: 100,
            profile_compatibility: 0,
            avc_level_indication: 40,
            length_size_minus_one: Uint::new(3),
            sps_list: vec![vec![0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40]],
            pps_list: vec![vec![0x68, 0xEE, 0x3C, 0x80]],
            chroma_format: Some(Uint::new(1)),
            bit_depth_luma_minus8: Some(Uint::new(0)),
            bit_depth_chroma_minus8: Some(Uint::new(0)),
            sps_ext_list: Vec::new(),
        };
        SampleEntry::Avc1(Avc1Box {
            visual: visual_fields(64, 48),
            avcc_box,
            unknown_boxes: Vec::new(),
        })
    }

    /// VPS / SPS / PPS を持つ hvc1 の sample entry を作る
    pub(crate) fn hvc1_sample_entry() -> SampleEntry {
        let hvcc_box = HvccBox {
            general_profile_space: Uint::new(0),
            general_tier_flag: Uint::new(0),
            general_profile_idc: Uint::new(1),
            general_profile_compatibility_flags: 0,
            general_constraint_indicator_flags: Uint::new(0),
            general_level_idc: 120,
            min_spatial_segmentation_idc: Uint::new(0),
            parallelism_type: Uint::new(0),
            chroma_format_idc: Uint::new(1),
            bit_depth_luma_minus8: Uint::new(0),
            bit_depth_chroma_minus8: Uint::new(0),
            avg_frame_rate: 0,
            constant_frame_rate: Uint::new(0),
            num_temporal_layers: Uint::new(1),
            temporal_id_nested: Uint::new(1),
            length_size_minus_one: Uint::new(3),
            nalu_arrays: vec![
                HvccNalUintArray {
                    array_completeness: Uint::new(1),
                    nal_unit_type: Uint::new(32),
                    nalus: vec![vec![0x40, 0x01]],
                },
                HvccNalUintArray {
                    array_completeness: Uint::new(1),
                    nal_unit_type: Uint::new(33),
                    nalus: vec![vec![0x42, 0x01]],
                },
                HvccNalUintArray {
                    array_completeness: Uint::new(1),
                    nal_unit_type: Uint::new(34),
                    nalus: vec![vec![0x44, 0x01]],
                },
            ],
        };
        SampleEntry::Hvc1(shiguredo_mp4::boxes::Hvc1Box {
            visual: visual_fields(64, 48),
            hvcc_box,
            unknown_boxes: Vec::new(),
        })
    }

    /// テストで使う Opus の sample entry を作る
    pub(crate) fn opus_sample_entry() -> SampleEntry {
        SampleEntry::Opus(OpusBox {
            audio: AudioSampleEntryFields {
                data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
                channelcount: 1,
                samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
                samplerate: FixedPointNumber::new(48, 0),
            },
            dops_box: DopsBox {
                output_channel_count: 1,
                pre_skip: 312,
                input_sample_rate: 48_000,
                output_gain: 0,
            },
            unknown_boxes: Vec::new(),
        })
    }

    /// テストで使う KID
    pub(crate) const TEST_KID: [u8; 16] = [0x11; 16];

    /// テストで使う Widevine の system ID
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID) の Table 12 の値である。
    pub(crate) const WIDEVINE_SYSTEM_ID: [u8; 16] = [
        0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21,
        0xed,
    ];

    /// テストで使う PlayReady の system ID
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID) の Table 12 の値である。
    pub(crate) const PLAYREADY_SYSTEM_ID: [u8; 16] = [
        0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f,
        0x95,
    ];

    /// テストで使う pssh を作る
    pub(crate) fn test_pssh(system_id: [u8; 16], data: &[u8]) -> PsshBox {
        PsshBox {
            version: 0,
            system_id,
            kids: Vec::new(),
            data: data.to_vec(),
        }
    }

    /// テストで使う tenc を作る
    ///
    /// `pattern` は `(default_crypt_byte_block, default_skip_byte_block)` である。`cbcs` は
    /// パターンを必須とし、`cenc` は持たない (draft-einarsson-moq-locmaf-02 §13.1)。
    pub(crate) fn tenc_box(
        default_per_sample_iv_size: u8,
        default_constant_iv: Option<Vec<u8>>,
        pattern: Option<(u8, u8)>,
    ) -> TencBox {
        TencBox {
            default_is_protected: 1,
            default_per_sample_iv_size,
            default_kid: TEST_KID,
            default_constant_iv,
            default_crypt_byte_block: pattern.map(|(crypt, _)| Uint::new(crypt)),
            default_skip_byte_block: pattern.map(|(_, skip)| Uint::new(skip)),
        }
    }

    /// テストで使う `sinf` を作る
    pub(crate) fn sinf_box(frma: [u8; 4], scheme_type: [u8; 4], tenc_box: TencBox) -> SinfBox {
        SinfBox {
            frma_box: FrmaBox { data_format: frma },
            schm_box: Some(SchmBox {
                scheme_type,
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(tenc_box),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        }
    }

    /// テストで使う保護された VP8 の sample entry を作る
    pub(crate) fn protected_vp8_sample_entry(
        scheme_type: [u8; 4],
        tenc_box: TencBox,
    ) -> SampleEntry {
        SampleEntry::Encv(EncvBox {
            visual: visual_fields(64, 48),
            sinf_box: sinf_box(*b"vp08", scheme_type, tenc_box),
            unknown_boxes: Vec::new(),
        })
    }

    /// テストで使う保護された Opus の sample entry を作る
    pub(crate) fn protected_opus_sample_entry(
        scheme_type: [u8; 4],
        tenc_box: TencBox,
    ) -> SampleEntry {
        SampleEntry::Enca(EncaBox {
            audio: AudioSampleEntryFields {
                data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
                channelcount: 1,
                samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
                samplerate: FixedPointNumber::new(48, 0),
            },
            sinf_box: sinf_box(*b"Opus", scheme_type, tenc_box),
            unknown_boxes: Vec::new(),
        })
    }

    /// encode した box を `encv` の子ボックス (`unknown_boxes`) にする
    pub(crate) fn unknown_box<T: Encode>(value: &T) -> UnknownBox {
        let bytes = value
            .encode_to_vec()
            .expect("子ボックスにする box を encode できること");
        let (unknown, used) = UnknownBox::decode(&bytes)
            .expect("encode した box を UnknownBox として decode できること");
        assert_eq!(used, bytes.len(), "box 全体を消費すること");
        unknown
    }

    /// テストで使う保護された avc1 の sample entry を作る
    ///
    /// 保護された sample entry は内側の codec の設定を子ボックスに持つ
    /// (ISO/IEC 14496-12 8.12.1 / draft-ietf-moq-cmsf-02 §5.3)。
    pub(crate) fn protected_avc1_sample_entry(
        scheme_type: [u8; 4],
        tenc_box: TencBox,
    ) -> SampleEntry {
        let SampleEntry::Avc1(plain) = avc1_sample_entry() else {
            unreachable!("avc1_sample_entry は avc1 を返す");
        };
        SampleEntry::Encv(EncvBox {
            visual: plain.visual,
            sinf_box: sinf_box(*b"avc1", scheme_type, tenc_box),
            unknown_boxes: vec![unknown_box(&plain.avcc_box)],
        })
    }

    /// テストで使う保護された hvc1 の sample entry を作る
    pub(crate) fn protected_hvc1_sample_entry(
        scheme_type: [u8; 4],
        tenc_box: TencBox,
    ) -> SampleEntry {
        let SampleEntry::Hvc1(plain) = hvc1_sample_entry() else {
            unreachable!("hvc1_sample_entry は hvc1 を返す");
        };
        SampleEntry::Encv(EncvBox {
            visual: plain.visual,
            sinf_box: sinf_box(*b"hvc1", scheme_type, tenc_box),
            unknown_boxes: vec![unknown_box(&plain.hvcc_box)],
        })
    }

    /// 指定の暗号化情報で保護された fMP4 を組み立てる
    ///
    /// 戻り値は (init segment, chunk ごとの bytes) である。`chunks` と `encryption_infos`
    /// の長さは一致していなければならない。
    pub(crate) fn build_init_and_chunks_with_encryption(
        kind: TrackKind,
        entry: &SampleEntry,
        pssh_boxes: Vec<PsshBox>,
        chunks: &[(bool, &[u8])],
        encryption_infos: &[SampleEncryptionInfo],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        assert_eq!(
            chunks.len(),
            encryption_infos.len(),
            "chunk と暗号化情報の数が一致すること"
        );
        let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            pssh_boxes,
            ..Default::default()
        })
        .expect("保護された fMP4 の muxer を作成できること");
        let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
        let mut media = Vec::new();
        let mut chunk_bytes = Vec::new();
        for (index, (keyframe, data)) in chunks.iter().enumerate() {
            let sample = Sample {
                track_kind: kind,
                sample_entry: (index == 0).then(|| entry.clone()),
                keyframe: *keyframe,
                timescale,
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: Some(encryption_infos[index].clone()),
            };
            let moof = muxer
                .create_media_segment_metadata(&[sample])
                .expect("保護されたメディアセグメントを組み立てられること");
            let start = media.len();
            media.extend_from_slice(&moof);
            media.extend_from_slice(data);
            chunk_bytes.push(media[start..].to_vec());
        }
        let init = muxer
            .init_segment_bytes()
            .expect("保護された初期化セグメントを組み立てられること");
        (init, chunk_bytes)
    }

    /// テストで使う保護された LOCMAF の track を作る
    ///
    /// 戻り値は (track, chunk ごとの再構成 bytes, 入力の暗号化情報) である。
    pub(crate) fn build_protected_track(
        role: TrackRole,
        kind: TrackKind,
        codec: &str,
        entry: &SampleEntry,
        pssh_boxes: Vec<PsshBox>,
        chunks: &[(bool, &[u8])],
        encryption_infos: &[SampleEncryptionInfo],
    ) -> (CmafTrack, Vec<Vec<u8>>, Vec<SampleEncryptionInfo>) {
        let (init, chunk_bytes) = build_init_and_chunks_with_encryption(
            kind,
            entry,
            pssh_boxes,
            chunks,
            encryption_infos,
        );
        let track = decode_cmaf_init_segment(&init, role, codec)
            .expect("保護された CMAF Header を解析できること");
        (track, chunk_bytes, encryption_infos.to_vec())
    }

    /// 入力の暗号化情報から LOCMAF の CENC 情報を組み立てる
    ///
    /// per-sample の補助情報が無い (constant IV による full-sample 暗号化) 場合は `None` を
    /// 返す。これは `LocmafChunk::reconstruct` が senc / saiz / saio を出さない状態に対応する。
    pub(crate) fn locmaf_cenc_from_encryption_infos(
        encryption_infos: &[SampleEncryptionInfo],
    ) -> Option<LocmafCenc> {
        let per_sample_iv_size = encryption_infos.first().map_or(0, |info| info.iv.len());
        if per_sample_iv_size == 0
            && encryption_infos
                .iter()
                .all(|info| info.subsamples.is_empty())
        {
            return None;
        }
        let mut initialization_vectors = Vec::new();
        let mut counts = Vec::new();
        let mut bytes_of_clear_data = Vec::new();
        let mut bytes_of_protected_data = Vec::new();
        for info in encryption_infos {
            initialization_vectors.extend_from_slice(&info.iv);
            counts.push(
                u16::try_from(info.subsamples.len()).expect("subsample 数が u16 に収まること"),
            );
            for subsample in &info.subsamples {
                bytes_of_clear_data.push(subsample.bytes_of_clear_data);
                bytes_of_protected_data.push(subsample.bytes_of_protected_data);
            }
        }
        let subsample_map = counts
            .iter()
            .any(|count| *count > 0)
            .then_some(LocmafSubsampleMap {
                counts,
                bytes_of_clear_data,
                bytes_of_protected_data,
            });
        Some(LocmafCenc {
            per_sample_iv_size: u8::try_from(per_sample_iv_size)
                .expect("IV サイズが u8 に収まること"),
            initialization_vectors,
            subsample_map,
        })
    }

    /// テストで使う sub-sample を作る
    pub(crate) fn subsample(clear: u16, protected: u32) -> Subsample {
        Subsample {
            bytes_of_clear_data: clear,
            bytes_of_protected_data: protected,
        }
    }

    /// CENC 情報を持つ LOCMAF Object の payload 列を作る
    ///
    /// `locmaf_payloads` と同じく先頭を full header、以降を delta header にする。`cencs`
    /// は chunk ごとの CENC 情報であり、長さは `chunks` と一致していなければならない。
    pub(crate) fn protected_locmaf_payloads(
        track: &CmafTrack,
        chunks: &[(bool, &[u8])],
        cencs: &[Option<LocmafCenc>],
    ) -> Vec<Vec<u8>> {
        assert_eq!(
            chunks.len(),
            cencs.len(),
            "chunk と CENC 情報の数が一致すること"
        );
        let mut state = LocmafGroupState::new(track.track_defaults.clone());
        let mut payloads = Vec::new();
        for (index, (keyframe, data)) in chunks.iter().enumerate() {
            let chunk = LocmafChunk {
                sample_count: 1,
                base_media_decode_time: u64::from(SAMPLE_DURATION) * index as u64,
                sequence_number: index as u32,
                sample_description_index: track
                    .track_defaults
                    .trex
                    .default_sample_description_index,
                sample_durations: vec![SAMPLE_DURATION],
                sample_sizes: vec![
                    u32::try_from(data.len()).expect("sample size が u32 に収まること"),
                ],
                sample_flags: vec![if *keyframe { 0 } else { 0x0001_0000 }],
                composition_time_offsets: vec![0],
                cenc: cencs[index].clone(),
                gen_boxes: Vec::new(),
                mdat_payload: data.to_vec().into(),
            };
            let object = if index == 0 {
                state
                    .encode_full(&chunk)
                    .expect("full header を組み立てられること")
            } else {
                match state.encode_delta(&chunk) {
                    Ok(object) => object,
                    Err(_) => state
                        .encode_full(&chunk)
                        .expect("full header を組み立てられること"),
                }
            };
            payloads.push(object.encode().expect("LOCMAF Object を encode できること"));
        }
        payloads
    }

    /// 録画した fMP4 を読み戻した 1 sample
    pub(crate) struct ReadFmp4Sample {
        /// トラック種別
        pub(crate) kind: TrackKind,
        /// decode time (トラックの timescale 単位)
        pub(crate) timestamp: u64,
        /// 尺 (トラックの timescale 単位)
        pub(crate) duration: u32,
        /// エンコード済みペイロード
        pub(crate) data: Vec<u8>,
        /// CENC の per-sample 情報
        pub(crate) encryption_info: Option<SampleEncryptionInfo>,
        /// その sample の sample entry
        pub(crate) sample_entry: Option<SampleEntry>,
    }

    /// 録画した fMP4 を読み戻した結果
    pub(crate) struct ReadFmp4File {
        /// init segment の pssh
        pub(crate) pssh_boxes: Vec<PsshBox>,
        /// トラック種別 (init segment の順)
        pub(crate) tracks: Vec<TrackKind>,
        /// サンプル列
        pub(crate) samples: Vec<ReadFmp4Sample>,
    }

    /// fMP4 のファイルを要求された範囲ごとに demuxer へ渡す
    fn feed_fmp4(demuxer: &mut Fmp4FileDemuxer, bytes: &[u8]) {
        while let Some(required) = demuxer.required_input() {
            let start = required.position as usize;
            let end = required
                .size
                .map(|size| start.saturating_add(size))
                .unwrap_or(bytes.len())
                .min(bytes.len());
            demuxer.handle_input(Input {
                position: required.position,
                data: bytes.get(start..end).unwrap_or(&[]),
            });
        }
    }

    /// 録画した fMP4 を `Fmp4FileDemuxer` で読み戻す
    pub(crate) fn read_fmp4_file(path: &std::path::Path) -> ReadFmp4File {
        let bytes = std::fs::read(path).expect("録画した fMP4 を読めること");
        let mut demuxer = Fmp4FileDemuxer::new();
        feed_fmp4(&mut demuxer, &bytes);
        let tracks = demuxer
            .tracks()
            .expect("fMP4 のトラックを読めること")
            .iter()
            .map(|track| track.kind)
            .collect::<Vec<_>>();
        let pssh_boxes = demuxer.pssh_boxes().to_vec();
        let mut samples = Vec::new();
        loop {
            match demuxer.next_sample() {
                Ok(Some(sample)) => {
                    let start = sample.data_offset as usize;
                    let end = start
                        .checked_add(sample.data_size)
                        .expect("sample の範囲が usize に収まること");
                    samples.push(ReadFmp4Sample {
                        kind: sample.track.kind,
                        timestamp: sample.timestamp,
                        duration: sample.duration,
                        data: bytes
                            .get(start..end)
                            .expect("sample の範囲がファイル内にあること")
                            .to_vec(),
                        encryption_info: sample.encryption_info.clone(),
                        sample_entry: sample.sample_entry.cloned(),
                    });
                }
                Ok(None) => break,
                Err(DemuxError::InputRequired(_)) => feed_fmp4(&mut demuxer, &bytes),
                Err(e) => panic!("録画した fMP4 を demux できること: {e}"),
            }
        }
        ReadFmp4File {
            pssh_boxes,
            tracks,
            samples,
        }
    }

    /// 1 chunk = 1 sample の fMP4 を組み立て、(init segment, chunk ごとの bytes) を返す
    ///
    /// `chunks` の各要素は (キーフレームか, sample のデータ) である。init segment は
    /// `Fmp4SegmentMuxer` が sample entry から組み立てた本物である。
    pub(crate) fn build_init_and_chunks(chunks: &[(bool, &[u8])]) -> (Vec<u8>, Vec<Vec<u8>>) {
        build_init_and_chunks_with_entry(&vp8_sample_entry(), chunks)
    }

    /// 指定の sample entry で fMP4 を組み立てる
    pub(crate) fn build_init_and_chunks_with_entry(
        entry: &SampleEntry,
        chunks: &[(bool, &[u8])],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        build_init_and_chunks_with_kind(TrackKind::Video, entry, chunks)
    }

    /// 指定の track 種別と sample entry で fMP4 を組み立てる
    pub(crate) fn build_init_and_chunks_with_kind(
        kind: TrackKind,
        entry: &SampleEntry,
        chunks: &[(bool, &[u8])],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        build_init_and_chunks_with_muxer(
            Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること"),
            kind,
            entry,
            chunks,
        )
    }

    /// 指定の muxer と sample entry で fMP4 を組み立てる
    pub(crate) fn build_init_and_chunks_with_muxer(
        mut muxer: Fmp4SegmentMuxer,
        kind: TrackKind,
        entry: &SampleEntry,
        chunks: &[(bool, &[u8])],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
        let mut media = Vec::new();
        let mut chunk_bytes = Vec::new();
        for (index, (keyframe, data)) in chunks.iter().enumerate() {
            let sample = Sample {
                track_kind: kind,
                sample_entry: (index == 0).then(|| entry.clone()),
                keyframe: *keyframe,
                timescale,
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: None,
            };
            let moof = muxer
                .create_media_segment_metadata(&[sample])
                .expect("メディアセグメントを組み立てられること");
            let start = media.len();
            media.extend_from_slice(&moof);
            media.extend_from_slice(data);
            chunk_bytes.push(media[start..].to_vec());
        }
        let init = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        (init, chunk_bytes)
    }

    /// 1 chunk に複数 sample を持つ fMP4 を組み立てる
    ///
    /// 戻り値は (init segment, chunk ごとの bytes) である。`chunks` の 1 要素が 1 chunk
    /// (moof + mdat) であり、その中の (キーフレームか, sample のデータ) が 1 つの moof の
    /// trun に並ぶ。cmaf の 1 Object に複数の sample が載る場合を再現するために使う。
    pub(crate) fn build_init_and_multi_sample_chunks(
        kind: TrackKind,
        entry: &SampleEntry,
        chunks: &[&[(bool, &[u8])]],
    ) -> (Vec<u8>, Vec<Vec<u8>>) {
        let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
        let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
        let mut media = Vec::new();
        let mut chunk_bytes = Vec::new();
        let mut first_sample = true;
        for chunk in chunks {
            let mut samples = Vec::new();
            // `Fmp4SegmentMuxer` は同じ呼び出しの sample が mdat payload の中で連続することを
            // 要求するため、data_offset を累積で渡す
            let mut data_offset = 0u64;
            for (keyframe, data) in *chunk {
                samples.push(Sample {
                    track_kind: kind,
                    sample_entry: first_sample.then(|| entry.clone()),
                    keyframe: *keyframe,
                    timescale,
                    duration: SAMPLE_DURATION,
                    composition_time_offset: None,
                    data_offset,
                    data_size: data.len(),
                    encryption_info: None,
                });
                data_offset += data.len() as u64;
                first_sample = false;
            }
            let moof = muxer
                .create_media_segment_metadata(&samples)
                .expect("複数 sample のメディアセグメントを組み立てられること");
            let start = media.len();
            media.extend_from_slice(&moof);
            for (_, data) in *chunk {
                media.extend_from_slice(data);
            }
            chunk_bytes.push(media[start..].to_vec());
        }
        let init = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        (init, chunk_bytes)
    }

    /// 指定の composition time offset を持つ sample で 1 chunk を組み立てる
    ///
    /// 戻り値は (init segment, chunk の bytes) である。B フレーム (0 でない composition
    /// time offset) を cmaf の Object に載せる場合を再現するために使う。
    pub(crate) fn build_init_and_chunk_with_composition_offset(
        kind: TrackKind,
        entry: &SampleEntry,
        keyframe: bool,
        data: &[u8],
        composition_time_offset: Option<i64>,
    ) -> (Vec<u8>, Vec<u8>) {
        let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
        let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
        let moof = muxer
            .create_media_segment_metadata(&[Sample {
                track_kind: kind,
                sample_entry: Some(entry.clone()),
                keyframe,
                timescale,
                duration: SAMPLE_DURATION,
                composition_time_offset,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: None,
            }])
            .expect("composition time offset 付きのメディアセグメントを組み立てられること");
        let init = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        let mut chunk = moof;
        chunk.extend_from_slice(data);
        (init, chunk)
    }

    /// トップレベルの box を走査し、先頭の moof の範囲を返す
    pub(crate) fn moof_range(chunk: &[u8]) -> std::ops::Range<usize> {
        let offset = find_moof_offset(chunk).expect("chunk に moof があること");
        let (header, _) =
            BoxHeader::decode(&chunk[offset..]).expect("moof の box header を読めること");
        let size =
            usize::try_from(header.box_size.get()).expect("moof のサイズが usize に収まること");
        offset..offset + size
    }

    /// chunk の moof を書き換える
    ///
    /// `edit` は decode した moof を変更する。cmaf の検証 (traf の track_ID) に反する入力を
    /// 組み立てるために使う。
    pub(crate) fn rewrite_chunk_moof(chunk: &[u8], edit: impl FnOnce(&mut MoofBox)) -> Vec<u8> {
        let range = moof_range(chunk);
        let (mut moof, _) =
            MoofBox::decode(&chunk[range.clone()]).expect("moof をデコードできること");
        edit(&mut moof);
        let mut rewritten = chunk[..range.start].to_vec();
        rewritten.extend(moof.encode_to_vec().expect("moof をエンコードできること"));
        rewritten.extend_from_slice(&chunk[range.end..]);
        rewritten
    }

    /// テストで使う `free` box を作る
    ///
    /// demuxer が moof の前に読み飛ばす box の代表として使う。
    pub(crate) fn free_box() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&8u32.to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes
    }

    /// テストで使う live capture の `prft` box を作る
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5: size + 'prft' + version/flags + reference_track_ID +
    /// ntp_timestamp + media_time の 32 バイトである。media_time は track の timescale 単位で
    /// あり、live capture では Unix epoch マイクロ秒である。moq-codec の組み立てを使い、
    /// 送信側と受信側で同じ構造の box を確かめる。
    pub(crate) fn capture_prft_box(track_id: u32, media_time_us: u64) -> Vec<u8> {
        moq_codec::prft::ProducerReferenceTime::for_live_capture(track_id, media_time_us)
            .expect("live capture の prft を組み立てられること")
            .encode()
            .to_vec()
    }

    /// テストで使う live capture の `prft` box を、NTP の時刻と media_time を別々に指定して作る
    ///
    /// live capture の track では media_time と ntp_timestamp が同じ時刻になるが、テストでは
    /// 任意の track で media_time と NTP の時刻の対応を確かめるために別々に指定する。
    pub(crate) fn capture_prft_box_with(track_id: u32, ntp_us: i64, media_time: u64) -> Vec<u8> {
        ProducerReferenceTime {
            flags: prft::LIVE_CAPTURE_FLAGS,
            reference_track_id: track_id,
            ntp_timestamp: prft::unix_us_to_ntp_timestamp(ntp_us),
            media_time,
        }
        .encode()
        .to_vec()
    }

    /// テストで使う `prft` box を作る (media_time は 0)
    ///
    /// demuxer が moof の前の prft を読み飛ばすことと、分割が prft を次の組に含めることを
    /// 確かめるために使う。
    pub(crate) fn prft_box(track_id: u32) -> Vec<u8> {
        capture_prft_box(track_id, 0)
    }

    /// テスト用: cmaf の Object の分割結果から sample 列を平らに取り出す
    pub(crate) fn cmaf_samples(outcome: CmafObjectOutcome) -> Vec<LocmafSample> {
        match outcome {
            CmafObjectOutcome::Segments(segments) => segments
                .into_iter()
                .flat_map(|segment| segment.samples)
                .collect(),
            other => panic!("cmaf の Object から sample を取り出せること: {other:?}"),
        }
    }

    /// テストで使う LOCMAF の track を作る
    pub(crate) fn build_track(chunks: &[(bool, &[u8])]) -> (CmafTrack, Vec<Vec<u8>>) {
        let (init, chunk_bytes) = build_init_and_chunks(chunks);
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("テスト用の LOCMAF track を組み立てられること");
        (track, chunk_bytes)
    }

    /// 壊れた Object を破棄して状態を捨て、次の full header から再開すること
    ///
    /// draft-einarsson-moq-locmaf-02 §3: Object を復号できなかった場合は、その group の
    /// 参照状態を捨てる。捨てた後の delta header は適用してはならない。
    #[test]
    fn a_broken_object_drops_the_reference_state() {
        let chunks: [(bool, &[u8]); 3] =
            [(true, b"keyframe"), (false, b"delta"), (false, b"delta2")];
        let (track, _) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let mut receiver = LocmafGroupReceiver::new(std::sync::Arc::new(track));

        let first = receiver.accept_object(0, &payloads[0]);
        assert!(
            matches!(first, LocmafObjectOutcome::Samples(_)),
            "full header の Object から sample を取り出せること"
        );
        let second = receiver.accept_object(1, &payloads[1]);
        assert!(
            matches!(second, LocmafObjectOutcome::Samples(_)),
            "delta header の Object から sample を取り出せること"
        );

        // 壊れた Object は破棄され、参照状態が捨てられる
        let broken = receiver.accept_object(2, b"not a locmaf object");
        assert!(
            matches!(broken, LocmafObjectOutcome::Dropped),
            "復号できない Object は破棄すること: {broken:?}"
        );
        // 参照状態を捨てた後の delta header は適用しない
        let delta_after_reset = receiver.accept_object(3, &payloads[2]);
        assert!(
            matches!(delta_after_reset, LocmafObjectOutcome::Dropped),
            "参照状態を捨てた後の delta header は破棄すること: {delta_after_reset:?}"
        );
    }

    /// 対応外の記録が 1 回だけ成功すること
    ///
    /// 対応外になった track の警告は 1 回だけ出し、以降の Object は読み捨てる。
    #[test]
    fn unsupported_track_is_marked_once() {
        let unsupported = LocmafUnsupportedTrack::new();
        assert!(!unsupported.is_marked(), "最初は記録されていないこと");
        assert!(unsupported.mark(), "最初の記録は成功すること");
        assert!(!unsupported.mark(), "2 回目以降の記録は失敗すること");
        assert!(unsupported.is_marked(), "記録済みであること");
    }

    /// テストで使う LOCMAF Object の payload 列を作る
    ///
    /// 先頭を full header、以降を delta header にする。`composition_time_offsets` を渡すと
    /// 各 chunk の composition time offset を指定できる (長さが足りない分は 0)。
    pub(crate) fn locmaf_payloads(
        track: &CmafTrack,
        chunks: &[(bool, &[u8])],
        composition_time_offsets: &[i32],
    ) -> Vec<Vec<u8>> {
        let mut state = LocmafGroupState::new(track.track_defaults.clone());
        let mut payloads = Vec::new();
        for (index, (keyframe, data)) in chunks.iter().enumerate() {
            let chunk = LocmafChunk {
                sample_count: 1,
                base_media_decode_time: u64::from(SAMPLE_DURATION) * index as u64,
                sequence_number: index as u32,
                sample_description_index: track
                    .track_defaults
                    .trex
                    .default_sample_description_index,
                sample_durations: vec![SAMPLE_DURATION],
                sample_sizes: vec![
                    u32::try_from(data.len()).expect("sample size が u32 に収まること"),
                ],
                // ISO/IEC 14496-12 の sample_is_non_sync_sample (bit 16) を立てる
                sample_flags: vec![if *keyframe { 0 } else { 0x0001_0000 }],
                composition_time_offsets: vec![
                    composition_time_offsets.get(index).copied().unwrap_or(0),
                ],
                cenc: None,
                gen_boxes: Vec::new(),
                mdat_payload: data.to_vec().into(),
            };
            let object = if index == 0 {
                state
                    .encode_full(&chunk)
                    .expect("full header を組み立てられること")
            } else {
                match state.encode_delta(&chunk) {
                    Ok(object) => object,
                    Err(_) => state
                        .encode_full(&chunk)
                        .expect("full header を組み立てられること"),
                }
            };
            payloads.push(object.encode().expect("LOCMAF Object を encode できること"));
        }
        payloads
    }

    /// LOCMAF の rawBoxes Object の payload を作る
    pub(crate) fn raw_boxes_payload(chunk: &[u8]) -> Vec<u8> {
        LocmafObject::new_raw_boxes(chunk.to_vec())
            .expect("rawBoxes Object を組み立てられること")
            .encode()
            .expect("rawBoxes Object を encode できること")
    }

    /// 任意の DTS を持つ full header の LOCMAF Object を作る
    pub(crate) fn full_object_payload(
        track: &CmafTrack,
        data: &[u8],
        base_media_decode_time: u64,
        composition_time_offset: i32,
    ) -> Vec<u8> {
        let mut state = LocmafGroupState::new(track.track_defaults.clone());
        let chunk = LocmafChunk {
            sample_count: 1,
            base_media_decode_time,
            sequence_number: 0,
            sample_description_index: track.track_defaults.trex.default_sample_description_index,
            sample_durations: vec![SAMPLE_DURATION],
            sample_sizes: vec![u32::try_from(data.len()).expect("sample size が u32 に収まること")],
            sample_flags: vec![0],
            composition_time_offsets: vec![composition_time_offset],
            cenc: None,
            gen_boxes: Vec::new(),
            mdat_payload: data.to_vec().into(),
        };
        state
            .encode_full(&chunk)
            .expect("full header を組み立てられること")
            .encode()
            .expect("LOCMAF Object を encode できること")
    }

    /// init segment の moov を書き換えた init segment を作る
    pub(crate) fn rewrite_moov(init: &[u8], edit: impl FnOnce(&mut MoovBox)) -> Vec<u8> {
        let range = find_moov_range(init).expect("init segment に moov があること");
        let (mut moov, _) =
            MoovBox::decode(&init[range.clone()]).expect("moov をデコードできること");
        edit(&mut moov);
        let mut rewritten = init[..range.start].to_vec();
        rewritten.extend(moov.encode_to_vec().expect("moov をエンコードできること"));
        rewritten
    }

    /// elst を持つ init segment を組み立てる muxer を作る
    pub(crate) fn muxer_with_edit_list() -> Fmp4SegmentMuxer {
        Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            video_track: TrackMetadata {
                edit_list: Some(EditList {
                    movie_timescale: NonZeroU32::new(1_000).expect("movie_timescale は非ゼロ"),
                    media_timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロ"),
                    elst_box: shiguredo_mp4::boxes::ElstBox {
                        entries: vec![shiguredo_mp4::boxes::ElstEntry {
                            edit_duration: 0,
                            media_time: 0,
                            media_rate: FixedPointNumber::new(1, 0),
                        }],
                    },
                }),
                ..Default::default()
            },
            ..Default::default()
        })
        .expect("編集リスト付きの muxer を作成できること")
    }
}

#[cfg(test)]
mod receive_tests {
    use std::sync::Arc;

    use super::test_support::*;
    use super::*;
    use shiguredo_mp4::boxes::{EdtsBox, MoovBox};

    /// テスト用の 1 chunk 分の sample データ
    const KEYFRAME: &[u8] = b"keyframe";
    /// テスト用の delta sample データ
    const DELTA: &[u8] = b"delta";
    /// テスト用のもう 1 つの delta sample データ
    const DELTA2: &[u8] = b"delta2";

    /// full → delta の Object 列から sample を取り出せること
    ///
    /// draft-einarsson-moq-locmaf-02 §7 / §15: full header と delta header を apply し、
    /// 再構成した CMAF chunk を `Fmp4SegmentDemuxer` に渡して sample を得る。
    #[test]
    fn full_and_delta_objects_reconstruct_to_samples() {
        let chunks = [(true, KEYFRAME), (false, DELTA)];
        let (track, chunk_bytes) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        assert_eq!(chunk_bytes.len(), 2, "2 chunk の fMP4 を組み立てること");

        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));
        let first = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header から sample を取り出せること: {other:?}"),
        };
        assert_eq!(first.len(), 1, "1 chunk = 1 sample であること");
        assert_eq!(first[0].data, KEYFRAME, "mdat の sample データを写すこと");
        assert_eq!(
            first[0].decode_time, 0,
            "先頭 sample の DTS は 0 であること"
        );
        assert!(
            first[0].keyframe,
            "full chunk の先頭はキーフレームであること"
        );

        let second = match receiver.accept_object(1, &payloads[1]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("delta header から sample を取り出せること: {other:?}"),
        };
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].data, DELTA, "delta の sample データを写すこと");
        assert_eq!(
            second[0].decode_time,
            u64::from(SAMPLE_DURATION),
            "2 つ目の sample の DTS は直前の尺の分だけ進むこと"
        );
        assert!(!second[0].keyframe, "delta chunk はキーフレームでないこと");
    }

    /// rawBoxes Object の sample が入力の `Bytes` の範囲を共有すること
    #[test]
    fn raw_boxes_samples_share_input_allocation() {
        let chunks = [(true, KEYFRAME)];
        let (track, chunk_bytes) = build_track(&chunks);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        let input = Bytes::from(raw_boxes_payload(&chunk_bytes[0]));
        let start = input.as_ptr() as usize;
        let end = start + input.len();
        let samples = match receiver.accept_object_bytes(0, input) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("rawBoxes Object から sample を取り出せること: {other:?}"),
        };
        assert!(!samples.is_empty(), "rawBoxes Object は sample を返すこと");
        for sample in &samples {
            let ptr = sample.data.as_ptr() as usize;
            assert!(
                ptr >= start && ptr < end,
                "rawBoxes Object の sample が入力の Bytes の範囲を共有すること"
            );
        }
    }

    /// moof を持つ Object の sample が再構成したバッファを共有すること
    #[test]
    fn moof_samples_share_reconstructed_allocation() {
        let chunks = [(true, KEYFRAME)];
        let (track, _) = build_track(&chunks);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));
        let input = Bytes::from(full_object_payload(&track, KEYFRAME, 0, 0));
        let start = input.as_ptr() as usize;
        let end = start + input.len();
        let samples = match receiver.accept_object_bytes(0, input) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header Object から sample を取り出せること: {other:?}"),
        };
        assert!(
            !samples.is_empty(),
            "full header Object は sample を返すこと"
        );
        for sample in &samples {
            let ptr = sample.data.as_ptr() as usize;
            assert!(
                ptr < start || ptr >= end,
                "moof を持つ Object の sample は再構成したバッファを共有し、入力の範囲を指さないこと"
            );
        }
    }

    /// group をまたいだら前の group の参照状態を引き継がないこと
    #[test]
    fn group_boundary_starts_without_the_previous_reference() {
        let chunks = [(true, KEYFRAME), (false, DELTA)];
        let (track, _) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = Arc::new(track);

        // 前の group で full → delta を適用する
        let mut previous_group = LocmafGroupReceiver::new(Arc::clone(&track));
        assert!(matches!(
            previous_group.accept_object(0, &payloads[0]),
            LocmafObjectOutcome::Samples(_)
        ));
        assert!(matches!(
            previous_group.accept_object(1, &payloads[1]),
            LocmafObjectOutcome::Samples(_)
        ));

        // 次の group の最初の Object が delta なら、参照が無いため適用しない
        let mut next_group = LocmafGroupReceiver::new(Arc::clone(&track));
        assert_eq!(
            next_group.accept_object(0, &payloads[1]),
            LocmafObjectOutcome::Dropped,
            "前の group の参照状態を引き継がないこと"
        );
        // 次の full chunk から再開する
        assert!(matches!(
            next_group.accept_object(1, &payloads[0]),
            LocmafObjectOutcome::Samples(_)
        ));
    }

    /// FETCH 応答で Group ID が変わったら再構成状態を切り替えること
    #[test]
    fn group_receiver_set_switches_groups() {
        let chunks = [(true, KEYFRAME), (false, DELTA)];
        let (track, _) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = Arc::new(track);
        let mut groups = LocmafGroupReceiverSet::new(Arc::clone(&track));

        assert!(matches!(
            groups.receiver_for(10).accept_object(0, &payloads[0]),
            LocmafObjectOutcome::Samples(_)
        ));
        assert!(matches!(
            groups.receiver_for(10).accept_object(1, &payloads[1]),
            LocmafObjectOutcome::Samples(_)
        ));

        // Group 11 の最初の Object が delta なら、Group 10 の参照状態を使わない
        assert_eq!(
            groups.receiver_for(11).accept_object(0, &payloads[1]),
            LocmafObjectOutcome::Dropped,
            "Group ID が変わったら前の group の参照状態を捨てること"
        );
        assert!(matches!(
            groups
                .receiver_for(11)
                .accept_object(1, &full_object_payload(&track, KEYFRAME, 0, 0)),
            LocmafObjectOutcome::Samples(_)
        ));
    }

    /// Object ID の飛びを検出したら参照状態を捨て、次の full chunk から再開すること
    #[test]
    fn object_id_gap_resets_the_reference() {
        let chunks = [(true, KEYFRAME), (false, DELTA), (false, DELTA2)];
        let (track, _) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

        assert!(matches!(
            receiver.accept_object(0, &payloads[0]),
            LocmafObjectOutcome::Samples(_)
        ));
        // Object 1 を欠落させて Object 2 の delta を届ける
        assert_eq!(
            receiver.accept_object(2, &payloads[2]),
            LocmafObjectOutcome::Dropped,
            "Object ID の飛びを検出して delta を適用しないこと"
        );
        // reset 後の delta も適用しない
        assert_eq!(
            receiver.accept_object(3, &payloads[1]),
            LocmafObjectOutcome::Dropped,
            "reset 後の delta を適用しないこと"
        );
        // 次の full chunk から再開する
        assert!(matches!(
            receiver.accept_object(
                4,
                &full_object_payload(&track, KEYFRAME, 2 * u64::from(SAMPLE_DURATION), 0)
            ),
            LocmafObjectOutcome::Samples(_)
        ));
    }

    /// rawBoxes Object は再構成せずに demux し、参照状態を reset すること
    #[test]
    fn raw_boxes_object_is_demuxed_and_resets_the_reference() {
        let chunks = [(true, KEYFRAME), (false, DELTA), (false, DELTA2)];
        let (track, chunk_bytes) = build_track(&chunks);
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(Arc::clone(&track));

        assert!(matches!(
            receiver.accept_object(0, &payloads[0]),
            LocmafObjectOutcome::Samples(_)
        ));
        // rawBoxes Object の bytes は CMAF chunk そのものである (§9.4)
        let raw = raw_boxes_payload(&chunk_bytes[1]);
        let samples = match receiver.accept_object(1, &raw) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("rawBoxes Object から sample を取り出せること: {other:?}"),
        };
        assert_eq!(samples.len(), 1);
        assert_eq!(
            samples[0].data, DELTA,
            "rawBoxes の sample データを写すこと"
        );
        // rawBoxes は参照状態を reset するため、次の delta は適用しない (§9.3)
        assert_eq!(
            receiver.accept_object(2, &payloads[2]),
            LocmafObjectOutcome::Dropped,
            "rawBoxes Object の後の delta を適用しないこと"
        );
        assert!(matches!(
            receiver.accept_object(
                3,
                &full_object_payload(&track, KEYFRAME, 2 * u64::from(SAMPLE_DURATION), 0)
            ),
            LocmafObjectOutcome::Samples(_)
        ));
    }

    /// composition time offset が 0 でない chunk を対応外として返すこと
    #[test]
    fn non_zero_composition_time_offset_is_unsupported() {
        let chunks = [(true, KEYFRAME)];
        let (track, _) = build_track(&chunks);
        let payload = full_object_payload(&track, KEYFRAME, 0, -1);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        assert_eq!(
            receiver.accept_object(0, &payload),
            LocmafObjectOutcome::UnsupportedCompositionOffset,
            "0 でない composition time offset を検出すること"
        );
    }

    /// CMAF Header から再構成の既定値と sample entry を取り出すこと
    #[test]
    fn init_segment_yields_track_defaults_and_sample_entry() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
            .expect("CMAF Header を解析できること");
        assert_eq!(track.track_defaults.track_id, 1, "単一 trak の track_ID");
        assert_eq!(
            track.track_defaults.timescale, TIMESCALE,
            "mdhd.timescale を取り出すこと"
        );
        assert_eq!(track.track_defaults.handler_type, *b"vide");
        assert!(!track.track_defaults.has_edit_list);
        assert!(
            matches!(track.sample_entry(), SampleEntry::Vp08(_)),
            "stsd の sample entry を取り出すこと"
        );
        assert!(
            track.video_config().is_none(),
            "VP8 は codec 設定を持たない"
        );
        assert_eq!(
            track.track_defaults.trex.default_sample_description_index, 1,
            "trex の既定値を取り出すこと"
        );
    }

    /// H.264 の avcC からレコード本体を取り出すこと
    #[test]
    fn avc1_sample_entry_yields_the_avcc_record() {
        let (init, _) = build_init_and_chunks_with_entry(&avc1_sample_entry(), &[(true, KEYFRAME)]);
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "avc1.640028")
            .expect("avc1 の CMAF Header を解析できること");
        let config = track.video_config().expect("avcC のレコード本体を持つこと");
        assert_eq!(config[0], 1, "configurationVersion から始まること");
        assert!(
            config.windows(3).any(|window| window == [0x67, 0x64, 0x00]),
            "SPS をレコード本体に含むこと"
        );
    }

    /// H.265 の hvcC からレコード本体を取り出すこと
    #[test]
    fn hvc1_sample_entry_yields_the_hvcc_record() {
        let (init, _) = build_init_and_chunks_with_entry(&hvc1_sample_entry(), &[(true, KEYFRAME)]);
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120")
            .expect("hvc1 の CMAF Header を解析できること");
        let config = track.video_config().expect("hvcC のレコード本体を持つこと");
        assert_eq!(config[0], 1, "configurationVersion から始まること");
    }

    /// Opus の dOps から OpusHead を取り出すこと
    #[test]
    fn opus_sample_entry_yields_an_opus_head() {
        let (init, _) = build_init_and_chunks_with_kind(
            TrackKind::Audio,
            &opus_sample_entry(),
            &[(true, KEYFRAME)],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
            .expect("Opus の CMAF Header を解析できること");
        let head = track.opus_head().expect("dOps から OpusHead を作ること");
        assert_eq!(head.channel_count, 1);
        assert_eq!(head.input_sample_rate, 48_000);
        assert_eq!(head.pre_skip, 312);
    }

    /// `has_edit_list` が elst の有無で決まること
    #[test]
    fn has_edit_list_follows_the_elst_box() {
        // elst あり
        let (with_edit_list, _) = build_init_and_chunks_with_muxer(
            muxer_with_edit_list(),
            TrackKind::Video,
            &vp8_sample_entry(),
            &[(true, KEYFRAME)],
        );
        let track = decode_cmaf_init_segment(&with_edit_list, TrackRole::Video, TEST_CODEC)
            .expect("elst 付きの CMAF Header を解析できること");
        assert!(track.track_defaults.has_edit_list, "elst があれば true");

        // edts あり elst なし
        let (plain, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let without_elst = rewrite_moov(&plain, |moov| {
            moov.trak_boxes[0].edts_box = Some(EdtsBox {
                elst_box: None,
                unknown_boxes: Vec::new(),
            });
        });
        let track = decode_cmaf_init_segment(&without_elst, TrackRole::Video, TEST_CODEC)
            .expect("edts のみの CMAF Header を解析できること");
        assert!(
            !track.track_defaults.has_edit_list,
            "edts があっても elst が無ければ false"
        );

        // どちらもなし
        let track = decode_cmaf_init_segment(&plain, TrackRole::Video, TEST_CODEC)
            .expect("elst を持たない CMAF Header を解析できること");
        assert!(!track.track_defaults.has_edit_list);
    }

    /// moov を持たない入力は拒否すること
    #[test]
    fn init_segment_without_moov_is_rejected() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let range = find_moov_range(&init).expect("moov の範囲を求めること");
        let ftyp_only = &init[..range.start];
        let error = decode_cmaf_init_segment(ftyp_only, TrackRole::Video, TEST_CODEC)
            .expect_err("moov の無い入力を拒否すること");
        assert!(error.to_string().contains("moov"), "{error}");
    }

    /// trak が 1 つでなければ拒否すること
    #[test]
    fn init_segment_requires_a_single_trak() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let duplicated = rewrite_moov(&init, |moov: &mut MoovBox| {
            let trak = moov.trak_boxes[0].clone();
            moov.trak_boxes.push(trak);
        });
        let error = decode_cmaf_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
            .expect_err("trak が複数の入力を拒否すること");
        assert!(error.to_string().contains("exactly one trak"), "{error}");
    }

    /// trex が 1 つで track_ID が一致しなければ拒否すること
    #[test]
    fn init_segment_requires_a_single_matching_trex() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let duplicated = rewrite_moov(&init, |moov| {
            let trex = moov.mvex_box.as_ref().expect("mvex").trex_boxes[0].clone();
            moov.mvex_box.as_mut().expect("mvex").trex_boxes.push(trex);
        });
        let error = decode_cmaf_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
            .expect_err("trex が複数の入力を拒否すること");
        assert!(error.to_string().contains("exactly one trex"), "{error}");

        let mismatched = rewrite_moov(&init, |moov| {
            moov.mvex_box.as_mut().expect("mvex").trex_boxes[0].track_id = 99;
        });
        let error = decode_cmaf_init_segment(&mismatched, TrackRole::Video, TEST_CODEC)
            .expect_err("track_ID が一致しない入力を拒否すること");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    /// stsd の entry が 1 つでなければ拒否すること
    #[test]
    fn init_segment_requires_a_single_sample_entry() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let duplicated = rewrite_moov(&init, |moov| {
            let entry = moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                .clone();
            moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries
                .push(entry);
        });
        let error = decode_cmaf_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
            .expect_err("stsd の entry が複数の入力を拒否すること");
        assert!(
            error.to_string().contains("exactly one sample entry"),
            "{error}"
        );
    }

    /// handler type が role と一致しなければ拒否すること
    #[test]
    fn init_segment_requires_the_handler_to_match_the_role() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let audio_handler = rewrite_moov(&init, |moov| {
            moov.trak_boxes[0].mdia_box.hdlr_box.handler_type = *b"soun";
        });
        let error = decode_cmaf_init_segment(&audio_handler, TrackRole::Video, TEST_CODEC)
            .expect_err("role と handler が一致しない入力を拒否すること");
        assert!(error.to_string().contains("handler type"), "{error}");
    }

    /// catalog の codec と sample entry の種類が一致しなければ拒否すること
    #[test]
    fn init_segment_requires_the_catalog_codec_to_match_the_sample_entry() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let error = decode_cmaf_init_segment(&init, TrackRole::Video, "vp09.00.10.08")
            .expect_err("codec と sample entry が一致しない入力を拒否すること");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    /// avcC に SPS / PPS が無ければ拒否すること
    #[test]
    fn init_segment_rejects_avcc_without_parameter_sets() {
        let (init, _) = build_init_and_chunks_with_entry(&avc1_sample_entry(), &[(true, KEYFRAME)]);
        let without_sps = rewrite_moov(&init, |moov| {
            if let SampleEntry::Avc1(entry) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
            {
                entry.avcc_box.sps_list.clear();
            }
        });
        let error = decode_cmaf_init_segment(&without_sps, TrackRole::Video, "avc1.640028")
            .expect_err("SPS の無い avcC を拒否すること");
        assert!(error.to_string().contains("SPS"), "{error}");
    }

    /// hvcC に VPS / SPS / PPS が無ければ拒否すること
    #[test]
    fn init_segment_rejects_hvcc_without_parameter_sets() {
        let (init, _) = build_init_and_chunks_with_entry(&hvc1_sample_entry(), &[(true, KEYFRAME)]);
        let without_arrays = rewrite_moov(&init, |moov| {
            if let SampleEntry::Hvc1(entry) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
            {
                entry.hvcc_box.nalu_arrays.clear();
            }
        });
        let error = decode_cmaf_init_segment(&without_arrays, TrackRole::Video, "hvc1.1.6.L120")
            .expect_err("パラメータセットの無い hvcC を拒否すること");
        assert!(error.to_string().contains("VPS"), "{error}");
    }
}

#[cfg(test)]
mod cmaf_object_tests {
    use std::sync::Arc;

    use super::test_support::*;
    use super::*;
    use moq_codec::emsg::EventMessagePresentationTime;
    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::boxes::MoovBox;

    /// テスト用のキーフレームのデータ
    const KEYFRAME: &[u8] = b"keyframe";
    /// テスト用の delta sample のデータ
    const DELTA: &[u8] = b"delta";
    /// テスト用のもう 1 つの delta sample のデータ
    const DELTA2: &[u8] = b"delta2";

    /// テスト用の cmaf の track を作る
    fn build_cmaf_track(entry: &SampleEntry, kind: TrackKind) -> Arc<CmafTrack> {
        let (init, _) = build_init_and_chunks_with_kind(kind, entry, &[(true, KEYFRAME)]);
        Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("テスト用の cmaf の track を組み立てられること"),
        )
    }

    /// テスト用の Event Message Box (`emsg`) を作る
    fn event_message(
        scheme_id_uri: &str,
        value: &str,
        id: u32,
        presentation_time: EventMessagePresentationTime,
        message_data: &[u8],
    ) -> EventMessage {
        EventMessage {
            flags: 0,
            scheme_id_uri: scheme_id_uri.to_string(),
            value: value.to_string(),
            timescale: TIMESCALE,
            presentation_time,
            event_duration: SAMPLE_DURATION,
            id,
            message_data: message_data.to_vec(),
        }
    }

    /// 複数の CMAF Chunk を持つ Object を分割して demux できること
    ///
    /// draft-ietf-moq-cmsf-02 §3.3 は 1 Object に複数の CMAF Chunk を許す。`Fmp4SegmentDemuxer`
    /// は 1 回に 1 組しか処理できないため、呼び出し側が box の境界で分割する。
    #[test]
    fn multiple_chunks_are_split_and_demuxed() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_chunks_with_entry(
            &entry,
            &[(true, KEYFRAME), (false, DELTA), (false, DELTA2)],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        // 2 chunk を 1 Object にまとめる
        let mut payload = chunks[0].clone();
        payload.extend_from_slice(&chunks[1]);
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let samples = cmaf_samples(receiver.accept_object(0, &payload));
        assert_eq!(samples.len(), 2, "2 chunk から 2 sample を取り出すこと");
        assert_eq!(
            samples[0].data, KEYFRAME,
            "1 つ目の chunk の sample を写すこと"
        );
        assert_eq!(
            samples[1].data, DELTA,
            "2 つ目の chunk の sample を写すこと"
        );
        assert_eq!(
            samples[0].decode_time, 0,
            "先頭 sample の DTS は 0 であること"
        );
        assert_eq!(
            samples[1].decode_time,
            u64::from(SAMPLE_DURATION),
            "2 つ目の DTS は直前の sample の尺だけ進むこと"
        );
        assert!(
            samples[0].keyframe,
            "先頭の sample はキーフレームであること"
        );
        assert!(!samples[1].keyframe, "delta chunk はキーフレームでないこと");
    }

    /// cmaf の Object の sample が入力の `Bytes` の範囲を共有すること
    #[test]
    fn cmaf_samples_share_input_allocation() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let input = Bytes::from(chunks[0].clone());
        let start = input.as_ptr() as usize;
        let end = start + input.len();
        let mut receiver = CmafObjectReceiver::new(track);
        let samples = cmaf_samples(receiver.accept_object_bytes(0, &input));
        assert!(!samples.is_empty(), "cmaf Object は sample を返すこと");
        for sample in &samples {
            let ptr = sample.data.as_ptr() as usize;
            assert!(
                ptr >= start && ptr < end,
                "cmaf Object の sample が入力の Bytes の範囲を共有すること"
            );
        }
    }

    /// moof の前の prft を直後の組に対応づけて分割できること
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5.1: `prft` は次の `moof` の前に置かれる。
    /// `Fmp4SegmentDemuxer` は `moof` の前の box を種別を問わず読み飛ばすため、直後の組に
    /// 含めて渡す。分割と検証の関数は組ごとの prft を返すだけで、時刻の換算はしない。
    #[test]
    fn prft_before_moof_is_included_in_the_segment() {
        let entry = vp8_sample_entry();
        let (init, chunks) =
            build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME), (false, DELTA)]);
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        // 1 つ目の chunk の末尾に prft を置き、2 つ目の組に含める
        let mut payload = chunks[0].clone();
        payload.extend_from_slice(&prft_box(1));
        payload.extend_from_slice(&chunks[1]);
        assert_eq!(
            split_media_segments(&payload)
                .expect("prft を含む Object を分割できること")
                .len(),
            2,
            "prft は次の組に含めて 2 組に分割すること"
        );
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let segments = match receiver.accept_object(0, &payload) {
            CmafObjectOutcome::Segments(segments) => segments,
            other => panic!("prft を含む Object から sample を取り出せること: {other:?}"),
        };
        assert_eq!(segments.len(), 2, "2 組に分割すること");
        assert_eq!(
            segments[0].prft,
            CmafSegmentPrft::None,
            "1 つ目の組は prft を持たないこと"
        );
        assert!(
            matches!(segments[1].prft, CmafSegmentPrft::Correspondence(_)),
            "prft を直後の組に対応づけること"
        );
        assert_eq!(segments[0].samples.len(), 1, "1 組目は 1 sample であること");
        assert_eq!(segments[1].samples.len(), 1, "2 組目は 1 sample であること");
        assert_eq!(segments[0].samples[0].data, KEYFRAME);
        assert_eq!(segments[1].samples[0].data, DELTA);
        assert!(
            segments
                .iter()
                .flat_map(|segment| &segment.samples)
                .all(|sample| sample.wall_clock_us.is_none()),
            "分割と検証の関数は時刻の換算をしないこと"
        );
    }

    /// moof より前の emsg を組ごとに出現順で取り出すこと
    ///
    /// ISO/IEC 23009-1:2022 の Event Message Box は moof の前に置かれ、直後の CMAF Chunk の
    /// イベントを運ぶ。1 つの組に複数の emsg を置け、複数の組がある Object ではそれぞれの
    /// 組へ割り当てる。emsg が無い組は空のままにする。
    #[test]
    fn emsg_boxes_are_parsed_in_order_for_each_segment() {
        let entry = vp8_sample_entry();
        let (init, chunks) =
            build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME), (false, DELTA)]);
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let first = event_message(
            "urn:example:first",
            "",
            1,
            EventMessagePresentationTime::Delta(1_500),
            b"first-data",
        );
        let second = event_message(
            "urn:example:second",
            "value",
            2,
            EventMessagePresentationTime::Absolute(2_500),
            b"second-data",
        );
        let third = event_message(
            "urn:example:third",
            "",
            3,
            EventMessagePresentationTime::Delta(3_500),
            &[],
        );
        let mut payload = first
            .encode_box()
            .expect("1 つ目の emsg を組み立てられること");
        payload.extend_from_slice(&chunks[0]);
        payload.extend_from_slice(
            &second
                .encode_box()
                .expect("2 つ目の emsg を組み立てられること"),
        );
        payload.extend_from_slice(
            &third
                .encode_box()
                .expect("3 つ目の emsg を組み立てられること"),
        );
        payload.extend_from_slice(&chunks[1]);

        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        let segments = expect_segments(receiver.accept_object(0, &payload));
        assert_eq!(segments.len(), 2, "2 つの CMAF Chunk に分割すること");
        assert_eq!(
            segments[0].event_messages,
            vec![first],
            "1 つ目の組は直後の moof の emsg だけを持つこと"
        );
        assert_eq!(
            segments[1].event_messages,
            vec![second, third],
            "2 つ目の組は 2 つの emsg を出現順に持つこと"
        );
        assert_eq!(segments[0].samples[0].data, KEYFRAME);
        assert_eq!(segments[1].samples[0].data, DELTA);
        assert_eq!(segments[0].prft, CmafSegmentPrft::None);
        assert_eq!(segments[1].prft, CmafSegmentPrft::None);

        // emsg が無い Object では event_messages は空のままである
        let mut plain_receiver = CmafObjectReceiver::new(track);
        let plain_segments = expect_segments(plain_receiver.accept_object(0, &chunks[0]));
        assert!(
            plain_segments[0].event_messages.is_empty(),
            "emsg が無い組は event_messages を空にすること"
        );
    }

    /// 不正な emsg をその box だけ読み飛ばし、media と他の emsg を壊さないこと
    ///
    /// version 不正など decode に失敗する emsg と、box size が FullBox header より小さい
    /// emsg を正常な emsg の間に置いても、sample と後続の正常な emsg は残る。警告ログは出るが
    /// Object は受理される。
    #[test]
    fn malformed_emsg_is_skipped_without_affecting_media_or_later_events() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let first = event_message(
            "urn:example:first",
            "",
            1,
            EventMessagePresentationTime::Delta(1_500),
            b"first-data",
        );
        let last = event_message(
            "urn:example:last",
            "value",
            2,
            EventMessagePresentationTime::Absolute(2_500),
            b"last-data",
        );
        // version を 2 に壊した emsg (box の size と枠は正しい)
        let mut invalid_version = event_message(
            "urn:example:invalid",
            "",
            3,
            EventMessagePresentationTime::Delta(0),
            &[],
        )
        .encode_box()
        .expect("壊す前の emsg を組み立てられること");
        invalid_version[8] = 2;
        // size を box header と同じ 8 バイトにした emsg (FullBox header より小さい)
        let mut invalid_size = 8u32.to_be_bytes().to_vec();
        invalid_size.extend_from_slice(b"emsg");

        let mut payload = first
            .encode_box()
            .expect("1 つ目の emsg を組み立てられること");
        payload.extend_from_slice(&invalid_version);
        payload.extend_from_slice(&invalid_size);
        payload.extend_from_slice(
            &last
                .encode_box()
                .expect("2 つ目の emsg を組み立てられること"),
        );
        payload.extend_from_slice(&chunks[0]);

        let mut receiver = CmafObjectReceiver::new(track);
        let segments = expect_segments(receiver.accept_object(0, &payload));
        assert_eq!(segments[0].event_messages, vec![first, last]);
        assert_eq!(
            segments[0].samples.len(),
            1,
            "不正な emsg で sample を失わないこと"
        );
        assert_eq!(segments[0].samples[0].data, KEYFRAME);
    }

    /// moof + mdat の組を持たない Object を破棄すること
    ///
    /// CMSF-02 §3.3: cmaf の Object は 1 つ以上の CMAF Chunk を含む。空の Object と、
    /// moof だけを持つ (mdat が無い) Object はどちらも破棄する。
    #[test]
    fn object_without_a_moof_mdat_pair_is_dropped() {
        let entry = vp8_sample_entry();
        let track = build_cmaf_track(&entry, TrackKind::Video);
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        assert_eq!(
            receiver.accept_object(0, &[]),
            CmafObjectOutcome::Dropped,
            "空の Object を破棄すること"
        );
        let mut free_only = free_box();
        free_only.extend_from_slice(&free_box());
        assert_eq!(
            receiver.accept_object(0, &free_only),
            CmafObjectOutcome::Dropped,
            "moof + mdat を持たない Object を破棄すること"
        );
        let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
        let moof_without_mdat = chunks[0][..moof_range(&chunks[0]).end].to_vec();
        assert_eq!(
            receiver.accept_object(0, &moof_without_mdat),
            CmafObjectOutcome::Dropped,
            "mdat を持たない Object を破棄すること"
        );
    }

    /// media trak 以外の track_ID の traf を含む Object を破棄すること
    ///
    /// CMSF-02 §3.3: cmaf の Object は単一の track だけを運ぶ。`Fmp4SegmentDemuxer` は init
    /// segment で読み飛ばしたトラックの traf を黙って捨てるため、moof の traf を直接照合する。
    /// traf の数は問わない (同じトラックの traf を複数置ける)。
    #[test]
    fn object_with_a_traf_for_another_track_is_dropped() {
        let entry = vp8_sample_entry();
        let track = build_cmaf_track(&entry, TrackKind::Video);
        let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

        let other_track = rewrite_chunk_moof(&chunks[0], |moof| {
            moof.traf_boxes[0].tfhd_box.track_id = 99;
        });
        assert_eq!(
            receiver.accept_object(0, &other_track),
            CmafObjectOutcome::Dropped,
            "track_ID が一致しない traf を含む Object を破棄すること"
        );

        // 同じトラックの traf が複数あっても受け付ける
        let duplicated = rewrite_chunk_moof(&chunks[0], |moof| {
            let traf = moof.traf_boxes[0].clone();
            moof.traf_boxes.push(traf);
        });
        assert!(
            matches!(
                receiver.accept_object(0, &duplicated),
                CmafObjectOutcome::Segments(_)
            ),
            "同じトラックの traf が複数あっても受理すること"
        );
    }

    /// Group の先頭 Object の先頭 sample がキーフレームでなければ破棄すること
    ///
    /// CMSF-02 §3.4: Group の先頭 Object はキーフレーム (SAP type 1 / 2) から始まる。
    #[test]
    fn group_leading_object_without_a_keyframe_is_dropped() {
        let entry = vp8_sample_entry();
        let track = build_cmaf_track(&entry, TrackKind::Video);
        let (_, chunks) = build_init_and_chunks_with_entry(&entry, &[(false, DELTA)]);
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));
        assert_eq!(
            receiver.accept_object(0, &chunks[0]),
            CmafObjectOutcome::Dropped,
            "Group 先頭の非キーフレームを破棄すること"
        );
        // 2 つ目以降の Object はキーフレームでなくても受け付ける
        assert!(
            matches!(
                receiver.accept_object(1, &chunks[0]),
                CmafObjectOutcome::Segments(_)
            ),
            "2 つ目以降の Object はキーフレームでなくても受理すること"
        );
    }

    /// 0 でない composition time offset を対応外として返すこと
    ///
    /// B フレームは CMSF の違反ではないため、Object の破棄ではなく track の対応外として扱う。
    #[test]
    fn non_zero_composition_offset_is_unsupported() {
        let entry = vp8_sample_entry();
        let (init, chunk) = build_init_and_chunk_with_composition_offset(
            TrackKind::Video,
            &entry,
            true,
            KEYFRAME,
            Some(-3_000),
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let mut receiver = CmafObjectReceiver::new(track);
        assert_eq!(
            receiver.accept_object(0, &chunk),
            CmafObjectOutcome::UnsupportedCompositionOffset,
            "0 でない composition time offset を検出すること"
        );
    }

    /// 1 Object に複数の sample があるとき、sample ごとの DTS を返すこと
    ///
    /// CMSF-02 §3.3 は 1 Object に複数の sample を許す。`Fmp4SegmentMuxer` に複数の `Sample` を
    /// 渡して 1 つの moof に複数 sample を持つ Object を組み、sample ごとの decode time を
    /// 確かめる。
    #[test]
    fn an_object_with_multiple_samples_reports_each_dts() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_multi_sample_chunks(
            TrackKind::Video,
            &entry,
            &[&[(true, KEYFRAME), (false, DELTA), (false, DELTA2)]],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let mut receiver = CmafObjectReceiver::new(track);
        let samples = cmaf_samples(receiver.accept_object(0, &chunks[0]));
        assert_eq!(samples.len(), 3, "1 Object から 3 sample を取り出すこと");
        let expected: Vec<u64> = (0..3)
            .map(|index| u64::from(SAMPLE_DURATION) * index)
            .collect();
        assert_eq!(
            samples
                .iter()
                .map(|sample| sample.decode_time)
                .collect::<Vec<_>>(),
            expected,
            "sample ごとの DTS が尺の累積になること"
        );
        assert_eq!(samples[0].data, KEYFRAME);
        assert_eq!(samples[1].data, DELTA);
        assert_eq!(samples[2].data, DELTA2);
    }

    /// track の情報 (mdhd の timescale) を init segment から取ること
    #[test]
    fn track_information_comes_from_the_init_segment() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
        let rewritten = rewrite_moov(&init, |moov: &mut MoovBox| {
            moov.trak_boxes[0].mdia_box.mdhd_box.timescale =
                std::num::NonZeroU32::new(48_000).expect("timescale は非ゼロであること");
        });
        let track = Arc::new(
            decode_cmaf_init_segment(&rewritten, TrackRole::Video, TEST_CODEC)
                .expect("書き換えた CMAF Header を解析できること"),
        );
        assert_eq!(
            track.track_defaults().timescale,
            48_000,
            "mdhd の timescale を init segment から取ること"
        );
        let mut receiver = CmafObjectReceiver::new(track);
        assert!(
            matches!(
                receiver.accept_object(0, &chunks[0]),
                CmafObjectOutcome::Segments(_)
            ),
            "書き換えた init segment の track でも Object を demux できること"
        );
    }

    /// 不正な prft を「不正」として返すこと
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5: 長さと version が構造に合わない prft、
    /// reference_track_ID が media trak と一致しない prft、flags が live capture の時刻を
    /// 表さない prft は「不正」として返す。呼び出し側は prft が無いものとして扱う。
    #[test]
    fn invalid_prft_is_reported_as_invalid() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_chunks_with_entry(&entry, &[(true, KEYFRAME)]);
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

        // 正しい prft は受理できる
        let mut valid = capture_prft_box(1, 0);
        valid.extend_from_slice(&chunks[0]);
        let outcome = receiver.accept_object(0, &valid);
        match expect_first_segment_prft(&outcome) {
            CmafSegmentPrft::Correspondence(prft) => {
                assert_eq!(prft.reference_track_id, 1, "reference_track_ID を読むこと");
            }
            other => panic!("正しい prft を受理すること: {other:?}"),
        }

        // flags が live capture の値でない (24 の下位バイトを 0 にする)
        let mut wrong_flags = capture_prft_box(1, 0);
        wrong_flags[11] = 0;
        let mut payload = wrong_flags;
        payload.extend_from_slice(&chunks[0]);
        let outcome = receiver.accept_object(0, &payload);
        assert_invalid_prft(&outcome, "flags");

        // reference_track_ID が media trak と一致しない
        let mut payload = capture_prft_box(99, 0);
        payload.extend_from_slice(&chunks[0]);
        let outcome = receiver.accept_object(0, &payload);
        assert_invalid_prft(&outcome, "track_ID");

        // version が 0 と 1 以外である
        let mut wrong_version = capture_prft_box(1, 0);
        wrong_version[8] = 2;
        let mut payload = wrong_version;
        payload.extend_from_slice(&chunks[0]);
        let outcome = receiver.accept_object(0, &payload);
        assert_invalid_prft(&outcome, "version");

        // version 1 なのに 28 バイトである (長さが構造に合わない)
        let mut short = capture_prft_box(1, 0);
        short[0..4].copy_from_slice(&28u32.to_be_bytes());
        short.truncate(28);
        let mut payload = short;
        payload.extend_from_slice(&chunks[0]);
        let outcome = receiver.accept_object(0, &payload);
        assert_invalid_prft(&outcome, "32 bytes");
    }

    /// prft の対応を組の順に適用し、より新しい対応だけを保持すること
    ///
    /// prft のある組はその対応で換算し、prft のない組はその時点で保持している対応で換算する。
    /// 保持している対応より media_time が小さい prft はその組の換算にだけ使い、状態を
    /// 更新しない。不正な prft は prft が無いものとして、保持している対応で換算する。
    /// 対応を持つ前の組はメディア時刻のままになる。
    #[test]
    fn cmaf_prft_state_converts_segments_in_order_and_keeps_the_newest() {
        let entry = vp8_sample_entry();
        let (init, chunks) = build_init_and_chunks_with_entry(
            &entry,
            &[
                (true, KEYFRAME),
                (false, DELTA),
                (false, DELTA2),
                (false, b"delta3"),
                (false, b"delta4"),
                (false, b"delta5"),
                (false, b"delta6"),
            ],
        );
        let track = Arc::new(
            decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
                .expect("CMAF Header を解析できること"),
        );
        let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
        let state = CmafPrftState::new();
        let mut receiver = CmafObjectReceiver::new(Arc::clone(&track));

        // 1. prft のない組 → prft のある組。1 つ目は対応を持たないためメディア時刻のまま、
        // 2 つ目は media_time = 3,000 (DTS と同じ) の対応で壁時計になる
        let mut first = chunks[0].clone();
        first.extend_from_slice(&capture_prft_box(1, u64::from(SAMPLE_DURATION)));
        first.extend_from_slice(&chunks[1]);
        let mut segments = expect_segments(receiver.accept_object(0, &first));
        state.apply(&mut segments, timescale);
        assert_eq!(segments.len(), 2, "2 組に分割すること");
        assert_eq!(
            segments[0].samples[0].wall_clock_us, None,
            "対応を持つ前の組はメディア時刻のままであること"
        );
        assert_eq!(
            segments[1].samples[0].wall_clock_us,
            Some(i64::from(SAMPLE_DURATION)),
            "prft の media_time と同じ DTS は ntp_timestamp の時刻になること"
        );

        // 2. prft のない組は保持している対応で換算する。DTS 6,000 は media_time 3,000 から
        // 3,000 tick 進んでおり、90 kHz では 33,333 マイクロ秒になる
        let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 1, &chunks[2]);
        assert_eq!(
            wall_clock_us,
            vec![Some(i64::from(SAMPLE_DURATION) + 33_333)],
            "prft のない組を保持している対応で換算すること"
        );

        // 3. 保持している対応より media_time が小さい prft は、その組の換算にだけ使う
        let mut stale = capture_prft_box(1, 0);
        stale.extend_from_slice(&chunks[3]);
        let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 2, &stale);
        assert_eq!(
            wall_clock_us,
            vec![Some(100_000)],
            "古い prft でもその組の換算には使うこと (DTS 9,000 を media_time 0 から換算)"
        );

        // 4. 状態は media_time 3,000 の対応のままである。DTS 12,000 は 9,000 tick 進む
        let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 3, &chunks[4]);
        assert_eq!(
            wall_clock_us,
            vec![Some(i64::from(SAMPLE_DURATION) + 100_000)],
            "古い prft で保持している対応を戻さないこと"
        );

        // 5. 不正な prft は prft が無いものとして扱い、保持している対応で換算する
        let mut invalid = capture_prft_box(1, 0);
        invalid[11] = 0;
        invalid.extend_from_slice(&chunks[5]);
        let wall_clock_us = apply_prft_to_chunk(&mut receiver, &state, 4, &invalid);
        assert_eq!(
            wall_clock_us,
            vec![Some(i64::from(SAMPLE_DURATION) + 133_333)],
            "不正な prft は保持している対応で換算すること"
        );

        // 6. prft を一度も読んでいない track の組はメディア時刻のままである
        let fresh_state = CmafPrftState::new();
        let wall_clock_us = apply_prft_to_chunk(&mut receiver, &fresh_state, 5, &chunks[6]);
        assert_eq!(
            wall_clock_us,
            vec![None],
            "prft を一度も読んでいない track はメディア時刻のままであること"
        );
    }

    /// テスト用: 分割結果の先頭の組の prft を返す
    fn expect_first_segment_prft(outcome: &CmafObjectOutcome) -> &CmafSegmentPrft {
        match outcome {
            CmafObjectOutcome::Segments(segments) => &segments[0].prft,
            other => panic!("cmaf の Object を分割できること: {other:?}"),
        }
    }

    /// テスト用: 分割結果を返す
    fn expect_segments(outcome: CmafObjectOutcome) -> Vec<CmafObjectSegment> {
        match outcome {
            CmafObjectOutcome::Segments(segments) => segments,
            other => panic!("cmaf の Object を分割できること: {other:?}"),
        }
    }

    /// テスト用: prft が不正として返ることを確かめる
    fn assert_invalid_prft(outcome: &CmafObjectOutcome, expected_reason: &str) {
        match expect_first_segment_prft(outcome) {
            CmafSegmentPrft::Invalid(reason) => assert!(
                reason.contains(expected_reason),
                "不正の理由に {expected_reason} を含むこと: {reason}"
            ),
            other => panic!("不正な prft を Invalid として返すこと: {other:?}"),
        }
    }

    /// テスト用: 1 chunk の Object に prft の状態を適用し、sample ごとの壁時計を返す
    fn apply_prft_to_chunk(
        receiver: &mut CmafObjectReceiver,
        state: &CmafPrftState,
        object_id: u64,
        payload: &[u8],
    ) -> Vec<Option<i64>> {
        let mut segments = expect_segments(receiver.accept_object(object_id, payload));
        state.apply(
            &mut segments,
            NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
        );
        segments
            .into_iter()
            .flat_map(|segment| segment.samples)
            .map(|sample| sample.wall_clock_us)
            .collect()
    }
}

#[cfg(test)]
mod protected_tests {
    use std::sync::Arc;

    use super::test_support::*;
    use super::*;
    use shiguredo_moqt::locmaf::LocmafCenc;
    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::Uint;
    use shiguredo_mp4::boxes::EncvBox;

    /// テスト用のキーフレームのデータ
    const KEYFRAME: &[u8] = b"keyframe";
    /// テスト用の delta sample のデータ
    const DELTA: &[u8] = b"delta";

    /// per-sample IV の初期化ベクトルを作る
    fn iv(seed: u8, size: usize) -> Vec<u8> {
        (0..size)
            .map(|index| seed.wrapping_add(index as u8))
            .collect()
    }

    /// 保護された CMAF Header から tenc の既定値を取り出せること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: 保護スキームは `tenc.default_isProtected` と
    /// `schm.scheme_type` で示し、両方を CMAF Header に置く。内側の codec は `frma` から
    /// 判定する (draft-ietf-moq-cmsf-02 §5.3)。VP8 の catalog codec は登録名 `vp8` で、
    /// `frma` は fourcc の `vp08` であるため、この 2 つの表記を同一視する。
    #[test]
    fn protected_init_segment_yields_tenc_defaults() {
        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(16, None, None));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            vec![test_pssh(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 16),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "vp8")
            .expect("保護された VP8 の CMAF Header を解析できること");
        assert!(track.is_protected(), "保護された track であること");
        assert!(
            matches!(track.sample_entry(), SampleEntry::Encv(_)),
            "stsd の保護された sample entry を取り出すこと"
        );
        assert!(
            track.video_config().is_none(),
            "VP8 は codec 固有の設定を持たないためレコードを取り出さないこと"
        );
        let tenc = track
            .track_defaults()
            .tenc
            .as_ref()
            .expect("保護された track は tenc の既定値を持つこと");
        assert!(tenc.default_is_protected, "default_isProtected を写すこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 16,
            "per-sample IV サイズを写すこと"
        );
        assert!(
            tenc.default_constant_iv.is_empty(),
            "constant IV の None を空のベクタにすること"
        );
        assert_eq!(tenc.default_kid, TEST_KID, "KID を写すこと");
        assert_eq!(tenc.scheme_type, *b"cenc", "schm の scheme_type を写すこと");
        assert_eq!(
            tenc.default_crypt_byte_block, 0,
            "パターン値の None を 0 にすること"
        );
        assert_eq!(
            tenc.default_skip_byte_block, 0,
            "パターン値の None を 0 にすること"
        );
        assert_eq!(
            track.pssh_boxes().len(),
            1,
            "CMAF Header の pssh を保持すること"
        );
        assert_eq!(
            track.pssh_boxes()[0].system_id,
            WIDEVINE_SYSTEM_ID,
            "pssh の systemID をそのまま保持すること"
        );
    }

    /// 保護された avc1 の `encv` から avcC のレコード本体を取り出せること
    ///
    /// 保護された track を復号して再生するデコーダは、保護されていない track と同じ avcC を
    /// 要求する。`encv` の子ボックスの並びは保護されていない sample entry と同じである
    /// (ISO/IEC 14496-12 8.12.1 / draft-ietf-moq-cmsf-02 §5.3)。
    #[test]
    fn protected_avc1_sample_entry_yields_the_avcc_record() {
        let entry = protected_avc1_sample_entry(*b"cenc", tenc_box(8, None, None));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "avc1.640028")
            .expect("保護された avc1 の CMAF Header を解析できること");
        assert!(track.is_protected(), "保護された track であること");
        let SampleEntry::Avc1(plain) = avc1_sample_entry() else {
            unreachable!("avc1_sample_entry は avc1 を返す");
        };
        let expected = plain
            .avcc_box
            .encode_to_vec()
            .expect("avcC を encode できること");
        assert_eq!(
            track.video_config(),
            Some(&expected[BoxHeader::MIN_SIZE..]),
            "保護されていない avc1 と同じ avcC のレコード本体を取り出すこと"
        );
    }

    /// 保護された hvc1 の `encv` から hvcC のレコード本体を取り出せること
    #[test]
    fn protected_hvc1_sample_entry_yields_the_hvcc_record() {
        let entry = protected_hvc1_sample_entry(*b"cenc", tenc_box(8, None, None));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120.90")
            .expect("保護された hvc1 の CMAF Header を解析できること");
        assert!(track.is_protected(), "保護された track であること");
        let SampleEntry::Hvc1(plain) = hvc1_sample_entry() else {
            unreachable!("hvc1_sample_entry は hvc1 を返す");
        };
        let expected = plain
            .hvcc_box
            .encode_to_vec()
            .expect("hvcC を encode できること");
        assert_eq!(
            track.video_config(),
            Some(&expected[BoxHeader::MIN_SIZE..]),
            "保護されていない hvc1 と同じ hvcC のレコード本体を取り出すこと"
        );
    }

    /// 保護された avc1 の `encv` に avcC が無い場合も録画できること
    ///
    /// `hev1` はパラメータセットを in-band のみで運べるため、保護された sample entry に
    /// avcC が無い入力は仕様上許容される。起動を失敗させず、`video_config` を `None` に
    /// して復号して再生するときだけ codec 設定を要求する。
    #[test]
    fn protected_avc1_without_avcc_is_tolerated() {
        let entry = SampleEntry::Encv(EncvBox {
            visual: visual_fields(64, 48),
            sinf_box: sinf_box(*b"avc1", *b"cenc", tenc_box(8, None, None)),
            unknown_boxes: Vec::new(),
        });
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        assert!(
            decode_cmaf_init_segment(&init, TrackRole::Video, "avc1.640028")
                .expect("avcC の無い encv も解析できること")
                .lacks_video_decoder_config(),
            "avcC を取り出せなかったことを表すこと"
        );
    }

    /// 保護された hvc1 の `encv` の hvcC が VPS / SPS / PPS を持たない場合も解析できること
    ///
    /// `hev1` はパラメータセットを in-band のみで運べるため、パラメータセットを持たない
    /// hvcC も仕様上許容される。起動を失敗させず、復号して再生するときだけ codec 設定を
    /// 要求する。
    #[test]
    fn protected_hvc1_without_parameter_sets_is_tolerated() {
        let empty_hvcc = HvccBox {
            general_profile_space: Uint::new(0),
            general_tier_flag: Uint::new(0),
            general_profile_idc: Uint::new(1),
            general_profile_compatibility_flags: 0,
            general_constraint_indicator_flags: Uint::new(0),
            general_level_idc: 120,
            min_spatial_segmentation_idc: Uint::new(0),
            parallelism_type: Uint::new(0),
            chroma_format_idc: Uint::new(1),
            bit_depth_luma_minus8: Uint::new(0),
            bit_depth_chroma_minus8: Uint::new(0),
            avg_frame_rate: 0,
            constant_frame_rate: Uint::new(0),
            num_temporal_layers: Uint::new(1),
            temporal_id_nested: Uint::new(1),
            length_size_minus_one: Uint::new(3),
            nalu_arrays: Vec::new(),
        };
        let entry = SampleEntry::Encv(EncvBox {
            visual: visual_fields(64, 48),
            sinf_box: sinf_box(*b"hvc1", *b"cenc", tenc_box(8, None, None)),
            unknown_boxes: vec![unknown_box(&empty_hvcc)],
        });
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        assert!(
            decode_cmaf_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120.90")
                .expect("パラメータセットの無い hvcC も解析できること")
                .lacks_video_decoder_config(),
            "パラメータセットを取り出せなかったことを表すこと"
        );
    }

    /// パラメータセットを in-band のみで運ぶ `hev1` の `encv` を解析できること
    ///
    /// `hev1` はパラメータセットを in-band で運べるため、`encv` が hvcC を持たなくても
    /// 仕様に適合する (ISO/IEC 14496-15:2022 §8.4.1)。録画は hvcC を使わないため、
    /// この入力を録画だけの購読で起動できるようにする。復号して再生するときだけ codec 設定を
    /// 要求する。
    #[test]
    fn protected_hev1_without_hvcc_is_tolerated_for_recording() {
        let entry = SampleEntry::Encv(EncvBox {
            visual: visual_fields(64, 48),
            sinf_box: sinf_box(*b"hev1", *b"cenc", tenc_box(8, None, None)),
            unknown_boxes: Vec::new(),
        });
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "hev1.1.6.L120.90")
            .expect("hvcC の無い hev1 の CMAF Header を解析できること");
        assert!(track.is_protected(), "保護された track であること");
        assert!(
            track.video_config().is_none(),
            "hvcC が無いためデコーダに渡す設定を持たないこと"
        );
        assert!(
            track.lacks_video_decoder_config(),
            "デコーダを初期化できないことを表すこと"
        );
        let tenc = track
            .track_defaults()
            .tenc
            .as_ref()
            .expect("保護された track は tenc の既定値を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 8,
            "録画に使う tenc の per-sample IV サイズを引き継ぐこと"
        );
    }

    /// cbcs の constant IV とパターン値を写すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は constant IV とパターンを CMAF Header に
    /// 置き、per-sample IV を持たない。
    #[test]
    fn cbcs_init_segment_maps_the_constant_iv_and_pattern() {
        let entry =
            protected_vp8_sample_entry(*b"cbcs", tenc_box(0, Some(iv(0x20, 16)), Some((1, 9))));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: Vec::new(),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Video, "vp8")
            .expect("cbcs の CMAF Header を解析できること");
        let tenc = track
            .track_defaults()
            .tenc
            .as_ref()
            .expect("cbcs の track は tenc の既定値を持つこと");
        assert_eq!(tenc.scheme_type, *b"cbcs", "schm の scheme_type を写すこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 0,
            "constant IV の track は per-sample IV を持たないこと"
        );
        assert_eq!(
            tenc.default_constant_iv,
            iv(0x20, 16),
            "constant IV を写すこと"
        );
        assert_eq!(
            tenc.default_crypt_byte_block, 1,
            "crypt_byte_block を写すこと"
        );
        assert_eq!(
            tenc.default_skip_byte_block, 9,
            "skip_byte_block を写すこと"
        );
    }

    /// 保護された音声の sample entry を受け付けること
    ///
    /// draft-ietf-moq-cmsf-02 §5.3: 保護された track の init data は `sinf` / `schm` /
    /// `schi` / `tenc` を含む。音声は `enca` になり、内側の codec は `frma` から判定する。
    #[test]
    fn protected_audio_entry_is_accepted() {
        let entry = protected_opus_sample_entry(*b"cenc", tenc_box(8, None, None));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Audio,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(2, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let track = decode_cmaf_init_segment(&init, TrackRole::Audio, "opus")
            .expect("保護された Opus の CMAF Header を解析できること");
        assert!(track.is_protected(), "保護された track であること");
        assert!(
            matches!(track.sample_entry(), SampleEntry::Enca(_)),
            "stsd の保護された音声 sample entry を取り出すこと"
        );
        assert!(
            track.opus_head().is_none(),
            "音声のデコーダは catalog の値から作るため dOps から OpusHead を組み立てないこと"
        );
        assert_eq!(
            track
                .track_defaults()
                .tenc
                .as_ref()
                .expect("tenc の既定値を持つこと")
                .default_per_sample_iv_size,
            8,
            "per-sample IV サイズを写すこと"
        );
    }

    /// `frma` の codec が catalog の codec と一致しない入力を拒否すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.3 / ISO/IEC 14496-12:2022 §8.12.1 / §8.12.3 (frma):
    /// 保護された sample entry の内側の codec は `frma` が指す。
    #[test]
    fn protected_init_segment_rejects_a_codec_mismatch() {
        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(16, None, None));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(1, 16),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let error = decode_cmaf_init_segment(&init, TrackRole::Video, "vp09.00.10.08")
            .expect_err("frma の codec と catalog の codec が一致しない入力を拒否すること");
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    /// cbcs に per-sample IV がある入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は constant IV を使い、per_sample_IV_size は
    /// 0 である。per-sample IV を持つ `cbcs` は再構成できない。
    #[test]
    fn cbcs_init_segment_rejects_per_sample_ivs() {
        let entry = protected_vp8_sample_entry(*b"cbcs", tenc_box(8, None, Some((1, 9))));
        let (init, _) = build_init_and_chunks_with_encryption(
            TrackKind::Video,
            &entry,
            Vec::new(),
            &[(true, KEYFRAME)],
            &[SampleEncryptionInfo {
                iv: iv(3, 8),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }],
        );
        let error = decode_cmaf_init_segment(&init, TrackRole::Video, "vp8")
            .expect_err("cbcs の per-sample IV を拒否すること");
        assert!(error.to_string().contains("cbcs"), "{error}");
        assert!(error.to_string().contains("per-sample IV"), "{error}");
    }

    /// per-sample IV と sub-sample map が demux した暗号化情報に現れること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: LOCMAF の field から再構成した `senc` / `saiz` /
    /// `saio` を `Fmp4SegmentDemuxer` が解釈し、`Sample::encryption_info` を返す。
    #[test]
    fn per_sample_iv_and_subsamples_are_demuxed() {
        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(8, None, None));
        let encryption_infos = vec![
            SampleEncryptionInfo {
                iv: iv(4, 8),
                subsamples: vec![subsample(2, 6)],
                kid: None,
                constant_iv: None,
            },
            SampleEncryptionInfo {
                iv: iv(5, 8),
                subsamples: vec![subsample(1, 4)],
                kid: None,
                constant_iv: None,
            },
        ];
        let chunks = [(true, KEYFRAME), (false, DELTA)];
        let (track, _, source) = build_protected_track(
            TrackRole::Video,
            TrackKind::Video,
            "vp8",
            &entry,
            Vec::new(),
            &chunks,
            &encryption_infos,
        );
        // CENC 情報は chunk 単位である。各 chunk は 1 sample なので、chunk ごとの暗号化情報
        // から組み立てる (IV の長さは sample 数 × IV サイズでなければならない)
        let cencs: Vec<Option<LocmafCenc>> = encryption_infos
            .iter()
            .map(|info| {
                Some(
                    locmaf_cenc_from_encryption_infos(std::slice::from_ref(info))
                        .expect("per-sample IV を持つ chunk は CENC 情報を持つこと"),
                )
            })
            .collect();
        let payloads = protected_locmaf_payloads(&track, &chunks, &cencs);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        let first = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header から sample を取り出せること: {other:?}"),
        };
        let second = match receiver.accept_object(1, &payloads[1]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("delta header から sample を取り出せること: {other:?}"),
        };
        assert_eq!(
            first[0].encryption_info.as_ref(),
            Some(&source[0]),
            "IV と sub-sample map を入力と同じ形で取り出すこと"
        );
        assert_eq!(
            second[0].encryption_info.as_ref(),
            Some(&source[1]),
            "delta chunk の IV と sub-sample map も取り出すこと"
        );
    }

    /// 16 バイトの per-sample IV を sub-sample map なしで取り出すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: per-sample IV を使う scheme は IV サイズを
    /// tenc の既定値 (8 または 16) で示す。sub-sample map を持たない chunk は `senc` に
    /// IV だけを持ち、`saiz` は IV サイズと同じ補助情報サイズになる。
    #[test]
    fn per_sample_iv_16_without_subsamples_is_demuxed() {
        let entry = protected_vp8_sample_entry(*b"cenc", tenc_box(16, None, None));
        let encryption_infos = vec![SampleEncryptionInfo {
            iv: iv(0x10, 16),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }];
        let chunks = [(true, KEYFRAME)];
        let (track, _, source) = build_protected_track(
            TrackRole::Video,
            TrackKind::Video,
            "vp8",
            &entry,
            Vec::new(),
            &chunks,
            &encryption_infos,
        );
        let cenc = locmaf_cenc_from_encryption_infos(&encryption_infos)
            .expect("per-sample IV を持つ chunk は CENC 情報を持つこと");
        assert_eq!(cenc.per_sample_iv_size, 16, "IV サイズを 16 にすること");
        assert!(
            cenc.subsample_map.is_none(),
            "sub-sample map を持たないこと"
        );
        let payloads = protected_locmaf_payloads(&track, &chunks, &[Some(cenc)]);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        let samples = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header から sample を取り出せること: {other:?}"),
        };
        assert_eq!(
            samples[0].encryption_info.as_ref(),
            Some(&source[0]),
            "16 バイトの IV を sub-sample map なしで取り出すこと"
        );
    }

    /// sub-sample map を持つ cbcs の暗号化情報を取り出すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は per-sample IV を持たず、sub-sample map を
    /// `senc` に持つ。この場合も `senc` / `saiz` / `saio` の 3 box を再構成する。
    #[test]
    fn cbcs_subsamples_are_demuxed_without_per_sample_ivs() {
        let entry =
            protected_vp8_sample_entry(*b"cbcs", tenc_box(0, Some(iv(0x30, 16)), Some((1, 9))));
        let encryption_infos = vec![SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: vec![subsample(2, 6)],
            kid: None,
            constant_iv: None,
        }];
        let chunks = [(true, KEYFRAME)];
        let (track, _, source) = build_protected_track(
            TrackRole::Video,
            TrackKind::Video,
            "vp8",
            &entry,
            Vec::new(),
            &chunks,
            &encryption_infos,
        );
        let cenc = locmaf_cenc_from_encryption_infos(&encryption_infos)
            .expect("sub-sample map を持つ chunk は CENC 情報を持つこと");
        assert_eq!(cenc.per_sample_iv_size, 0, "per-sample IV を持たないこと");
        let payloads = protected_locmaf_payloads(&track, &chunks, &[Some(cenc)]);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        let samples = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header から sample を取り出せること: {other:?}"),
        };
        assert_eq!(
            samples[0].encryption_info.as_ref(),
            Some(&source[0]),
            "IV が空で sub-sample map を持つ暗号化情報を取り出すこと"
        );
    }

    /// constant IV の full-sample 暗号化では全フィールドが空の暗号化情報を取り出すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: per-sample の補助情報が無い chunk は
    /// `senc` / `saiz` / `saio` を再構成しない。demux は `SampleEncryptionInfo` を
    /// `Some` (全フィールド空) で返す。
    #[test]
    fn cbcs_full_sample_samples_carry_empty_encryption_info() {
        let entry =
            protected_vp8_sample_entry(*b"cbcs", tenc_box(0, Some(iv(0x40, 16)), Some((1, 9))));
        let encryption_infos = vec![SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }];
        let chunks = [(true, KEYFRAME)];
        let (track, _, _) = build_protected_track(
            TrackRole::Video,
            TrackKind::Video,
            "vp8",
            &entry,
            Vec::new(),
            &chunks,
            &encryption_infos,
        );
        assert!(
            locmaf_cenc_from_encryption_infos(&encryption_infos).is_none(),
            "補助情報の無い chunk は CENC 情報を持たないこと"
        );
        let payloads = protected_locmaf_payloads(&track, &chunks, &[None]);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        let samples = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header から sample を取り出せること: {other:?}"),
        };
        assert_eq!(
            samples[0].encryption_info,
            Some(SampleEncryptionInfo {
                iv: Vec::new(),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }),
            "補助情報が無くても保護された track は空の暗号化情報を返すこと"
        );
    }

    /// 保護されていない track の sample は暗号化情報を持たないこと
    #[test]
    fn clear_samples_have_no_encryption_info() {
        let chunks = [(true, KEYFRAME)];
        let (track, _) = build_track(&chunks);
        assert!(!track.is_protected(), "平文の track であること");
        assert!(
            track.pssh_boxes().is_empty(),
            "平文の track は pssh を持たないこと"
        );
        let payloads = locmaf_payloads(&track, &chunks, &[]);
        let track = Arc::new(track);
        let mut receiver = LocmafGroupReceiver::new(track);
        let samples = match receiver.accept_object(0, &payloads[0]) {
            LocmafObjectOutcome::Samples(samples) => samples,
            other => panic!("full header から sample を取り出せること: {other:?}"),
        };
        assert!(
            samples[0].encryption_info.is_none(),
            "平文の sample は暗号化情報を持たないこと"
        );
    }
}
