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
/// CMSF-02 §3.3: cmaf の Object は単一の track だけを運び、moof は mfhd と traf を
/// 持たなければならない ("The Movie Fragment Box (moof) MUST contain a Movie Fragment
/// Header Box (mfhd) and a Track Fragment Box (traf) whose Track Fragment Header Box
/// (tfhd) has a track_ID matching that of a Track Box (trak) in the CMAF header.")。
/// `Fmp4SegmentDemuxer` は init segment で読み飛ばしたトラックの traf を黙って捨てるため、
/// track の一致は moof を直接読んで確かめる。mfhd は `MoofBox::decode` が必須フィールド
/// として要求する。traf が 0 個の moof は track を運ばないため拒否し、traf が複数ある場合は
/// すべての track_ID が一致することを求める (1 つの moof に同じトラックの traf を複数置く
/// ことを ISO/IEC 14496-12 が認めているため、traf の数そのものは問わない)。
fn check_segment_track_ids(
    segment: &[u8],
    moof_offset: usize,
    expected_track_id: u32,
) -> Result<(), CmafTrackError> {
    let (moof, _) = MoofBox::decode(&segment[moof_offset..])
        .map_err(|e| CmafTrackError::new(format!("failed to decode a cmaf moof box: {e}")))?;
    if moof.traf_boxes.is_empty() {
        return Err(CmafTrackError::new(
            "a cmaf object has a moof box without any traf box".to_string(),
        ));
    }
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
mod tests;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod receive_tests;

#[cfg(test)]
mod cmaf_object_tests;

#[cfg(test)]
mod protected_tests;
