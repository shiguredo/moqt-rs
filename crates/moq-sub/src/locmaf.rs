//! moq-sub の LOCMAF 受信
//!
//! draft-einarsson-moq-locmaf-02 の CMAF Header の解析と、LOCMAF Object から CMAF chunk を
//! 再構成して sample を取り出す処理を担う。MOQT の受信やデコードは呼び出し側 (pipeline) が
//! 行い、本モジュールは Sans I/O の純粋な処理と、初期化済み demuxer の保持だけを行う。
//!
//! - CMAF Header (ftyp + moov) から [`LocmafTrack`] を組み立てる (§4.1 / §6)
//! - LOCMAF Object を [`LocmafGroupReceiver`] で CMAF chunk に戻し、
//!   `Fmp4SegmentDemuxer` で sample を取り出す (§7 / §9 / §15)
//! - decode time をマイクロ秒へ換算する (§16)
//!
//! 仕様は draft 由来であり、将来の改訂で変更される可能性がある。

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use shiguredo_moqt::loc::audio_config::OpusHead;
use shiguredo_moqt::locmaf::{
    LocmafGroupState, LocmafObject, LocmafTrackDefaults, LocmafTrexDefaults,
};
use shiguredo_moqt::msf::selection::TrackRole;
use shiguredo_mp4::boxes::{EdtsBox, HvccBox, MoovBox, MvexBox, SampleEntry, TrakBox};
use shiguredo_mp4::demux::Fmp4SegmentDemuxer;
use shiguredo_mp4::{BoxHeader, Decode, Encode, TrackKind};

/// CMAF Header の解析、または LOCMAF Object の再構成で発生するエラー
///
/// メッセージは英語で保持し、呼び出し側がそのままログや起動の失敗に使えるようにする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocmafTrackError {
    /// エラーの内容
    message: String,
}

impl LocmafTrackError {
    /// メッセージからエラーを作る
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for LocmafTrackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LocmafTrackError {}

/// LOCMAF の track 1 本を再構成するための情報
///
/// draft-einarsson-moq-locmaf-02 §6: CMAF Header から取り出した再構成の既定値、初期化済みの
/// demuxer、sample entry、デコーダに渡す codec 設定を保持する。stream ごとの task は
/// [`Fmp4SegmentDemuxer`] を clone して使い、デコード順に sample を取り出す。
#[derive(Debug, Clone)]
pub(crate) struct LocmafTrack {
    /// CMAF Header から作った再構成の既定値
    track_defaults: LocmafTrackDefaults,
    /// 初期化済みの demuxer (clone して group ごとに使う)
    demuxer: Fmp4SegmentDemuxer,
    /// stsd の sample entry
    sample_entry: SampleEntry,
    /// H.264 / H.265 のデコーダに渡す avcC / hvcC のレコード本体
    ///
    /// AV1 は payload 内の Sequence Header OBU で初期化し、VP8 / VP9 は設定を持たないため
    /// `None` になる。
    video_config: Option<Vec<u8>>,
    /// Opus の track の dOps から組み立てた OpusHead
    opus_head: Option<OpusHead>,
}

impl LocmafTrack {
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

    /// Opus の dOps から作った OpusHead を返す
    pub(crate) fn opus_head(&self) -> Option<&OpusHead> {
        self.opus_head.as_ref()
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
}

/// LOCMAF の track が対応外になったことを共有する状態
///
/// composition time offset (B フレーム) は本実装の対応範囲外である。1 つの track を複数の
/// stream task (live の subgroup stream と FETCH 応答) が読むため、「対応外になった」ことを
/// track ごとに 1 つだけ共有し、英語のエラーと録画器への通知を 1 回に絞る。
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
/// - `avc1` は avcC に SPS / PPS が、`hev1` / `hvc1` は hvcC に VPS / SPS / PPS がある
///
/// `codec` は catalog の RFC 6381 表記である。デコーダを catalog の codec から作るため、
/// sample entry の種類が catalog の codec と食い違う track は受け付けない。
pub(crate) fn decode_init_segment(
    bytes: &[u8],
    role: TrackRole,
    codec: &str,
) -> Result<LocmafTrack, LocmafTrackError> {
    // `MoovBox::decode` は入力の先頭が moov であることを要求するため、トップレベルの box を
    // 走査して ftyp などを読み飛ばし、moov のスライスだけを渡す (draft-einarsson-moq-locmaf-02 §6)
    let moov_range = find_moov_range(bytes)?;
    let (moov, _) = MoovBox::decode(&bytes[moov_range]).map_err(|e| {
        LocmafTrackError::new(format!("failed to decode the CMAF Header's moov box: {e}"))
    })?;

    // draft-einarsson-moq-locmaf-02 §4.1: moov は単一の trak を持たなければならない
    if moov.trak_boxes.len() != 1 {
        return Err(LocmafTrackError::new(format!(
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
        return Err(LocmafTrackError::new(format!(
            "CMAF Header trak {track_id} has handler type '{}', but the catalog role requires '{}'",
            String::from_utf8_lossy(&handler_type),
            String::from_utf8_lossy(&expected_handler),
        )));
    }

    let sample_entries = &trak.mdia_box.minf_box.stbl_box.stsd_box.entries;
    if sample_entries.len() != 1 {
        return Err(LocmafTrackError::new(format!(
            "CMAF Header stsd box must contain exactly one sample entry for trak {track_id}, found {}",
            sample_entries.len()
        )));
    }
    let sample_entry = sample_entries[0].clone();
    let (video_config, opus_head) =
        extract_codec_configuration(&sample_entry, role, codec, track_id)?;

    let mvex = moov.mvex_box.as_ref().ok_or_else(|| {
        LocmafTrackError::new("CMAF Header does not contain a mvex box".to_string())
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
        // CENC は本実装の対象外であり、保護された track は購読対象から外している
        tenc: None,
    };

    // demuxer は CMAF Header 全体 (ftyp + moov) で 1 度だけ初期化し、clone して group ごとに使う
    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer.handle_init_segment(bytes).map_err(|e| {
        LocmafTrackError::new(format!("failed to initialize the fMP4 demuxer: {e}"))
    })?;
    {
        let tracks = demuxer
            .tracks()
            .map_err(|e| LocmafTrackError::new(format!("failed to read the fMP4 tracks: {e}")))?;
        let expected_kind = match role {
            TrackRole::Video => TrackKind::Video,
            TrackRole::Audio => TrackKind::Audio,
        };
        if tracks.len() != 1 || tracks[0].track_id != track_id || tracks[0].kind != expected_kind {
            return Err(LocmafTrackError::new(format!(
                "the fMP4 demuxer did not accept the CMAF Header as a single track with track_id {track_id}"
            )));
        }
    }

    Ok(LocmafTrack {
        track_defaults,
        demuxer,
        sample_entry,
        video_config,
        opus_head,
    })
}

/// CMAF Header のバイト列から moov の範囲を返す
///
/// トップレベルの box を `BoxHeader` で走査し、最初に見つかった `moov` を返す。box の
/// サイズが入力を超える場合や、`moov` が無い場合はエラーにする。
fn find_moov_range(bytes: &[u8]) -> Result<std::ops::Range<usize>, LocmafTrackError> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        let (header, header_len) = BoxHeader::decode(rest).map_err(|e| {
            LocmafTrackError::new(format!(
                "failed to read a top-level box in the CMAF Header: {e}"
            ))
        })?;
        let size = usize::try_from(header.box_size.get()).map_err(|_| {
            LocmafTrackError::new("a box size in the CMAF Header exceeds usize::MAX".to_string())
        })?;
        if size < header_len {
            return Err(LocmafTrackError::new(
                "a box size in the CMAF Header is smaller than its box header".to_string(),
            ));
        }
        let end = offset.checked_add(size).ok_or_else(|| {
            LocmafTrackError::new("a box offset in the CMAF Header overflows".to_string())
        })?;
        if end > bytes.len() {
            return Err(LocmafTrackError::new(
                "a box size in the CMAF Header exceeds the input length".to_string(),
            ));
        }
        if header.box_type == MoovBox::TYPE {
            return Ok(offset..end);
        }
        offset = end;
    }
    Err(LocmafTrackError::new(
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
) -> Result<&shiguredo_mp4::boxes::TrexBox, LocmafTrackError> {
    if mvex.trex_boxes.len() != 1 {
        return Err(LocmafTrackError::new(format!(
            "CMAF Header mvex box must contain exactly one trex box, found {}",
            mvex.trex_boxes.len()
        )));
    }
    let trex = &mvex.trex_boxes[0];
    if trex.track_id != track_id {
        return Err(LocmafTrackError::new(format!(
            "CMAF Header trex track_id {} does not match trak track_id {track_id}",
            trex.track_id
        )));
    }
    Ok(trex)
}

/// sample entry から sample entry の種類の検査と、デコーダに渡す codec 設定の取り出しを行う
///
/// 戻り値は (H.264 / H.265 のレコード本体, OpusHead) である。
fn extract_codec_configuration(
    sample_entry: &SampleEntry,
    role: TrackRole,
    codec: &str,
    track_id: u32,
) -> Result<(Option<Vec<u8>>, Option<OpusHead>), LocmafTrackError> {
    match role {
        TrackRole::Video => match sample_entry {
            SampleEntry::Avc1(entry) => {
                if !codec.starts_with("avc1") {
                    return Err(codec_mismatch(track_id, "avc1", codec));
                }
                if entry.avcc_box.sps_list.is_empty() || entry.avcc_box.pps_list.is_empty() {
                    return Err(LocmafTrackError::new(format!(
                        "the avcC box for trak {track_id} does not contain SPS and PPS"
                    )));
                }
                Ok((Some(encoded_box_body(&entry.avcc_box)?), None))
            }
            SampleEntry::Hvc1(entry) => {
                if !codec.starts_with("hvc1") {
                    return Err(codec_mismatch(track_id, "hvc1", codec));
                }
                check_hevc_parameter_sets(&entry.hvcc_box, track_id)?;
                Ok((Some(encoded_box_body(&entry.hvcc_box)?), None))
            }
            SampleEntry::Hev1(entry) => {
                if !codec.starts_with("hev1") {
                    return Err(codec_mismatch(track_id, "hev1", codec));
                }
                check_hevc_parameter_sets(&entry.hvcc_box, track_id)?;
                Ok((Some(encoded_box_body(&entry.hvcc_box)?), None))
            }
            SampleEntry::Av01(_) => {
                if !codec.starts_with("av01") {
                    return Err(codec_mismatch(track_id, "av01", codec));
                }
                // AV1 のデコーダは payload 内の Sequence Header OBU で初期化する
                Ok((None, None))
            }
            SampleEntry::Vp08(_) => {
                // 登録名 (`vp8`) と ISO BMFF の fourcc 由来 (`vp08.*`) の両方を受ける
                if codec != "vp8" && codec != "vp08" && !codec.starts_with("vp08.") {
                    return Err(codec_mismatch(track_id, "vp08", codec));
                }
                Ok((None, None))
            }
            SampleEntry::Vp09(_) => {
                if codec != "vp09" && !codec.starts_with("vp09.") {
                    return Err(codec_mismatch(track_id, "vp09", codec));
                }
                Ok((None, None))
            }
            other => Err(LocmafTrackError::new(format!(
                "unsupported video sample entry '{}' for trak {track_id}",
                sample_entry_name(other)
            ))),
        },
        TrackRole::Audio => match sample_entry {
            SampleEntry::Opus(entry) => {
                if !codec.starts_with("opus") {
                    return Err(codec_mismatch(track_id, "Opus", codec));
                }
                let dops = &entry.dops_box;
                let opus_head = OpusHead {
                    channel_count: dops.output_channel_count,
                    pre_skip: dops.pre_skip,
                    input_sample_rate: dops.input_sample_rate,
                    output_gain: dops.output_gain,
                };
                Ok((None, Some(opus_head)))
            }
            SampleEntry::Mp4a(_) => {
                if codec != "mp4a" && !codec.starts_with("mp4a.") {
                    return Err(codec_mismatch(track_id, "mp4a", codec));
                }
                Ok((None, None))
            }
            other => Err(LocmafTrackError::new(format!(
                "unsupported audio sample entry '{}' for trak {track_id}",
                sample_entry_name(other)
            ))),
        },
    }
}

/// catalog の codec と sample entry の種類が一致しないときのエラーを作る
fn codec_mismatch(track_id: u32, sample_entry: &str, catalog_codec: &str) -> LocmafTrackError {
    LocmafTrackError::new(format!(
        "CMAF Header sample entry '{sample_entry}' for trak {track_id} does not match the catalog codec '{catalog_codec}'"
    ))
}

/// hvcC が VPS / SPS / PPS を持つことを確かめる
fn check_hevc_parameter_sets(hvcc: &HvccBox, track_id: u32) -> Result<(), LocmafTrackError> {
    let has = |nal_unit_type: u8| {
        hvcc.nalu_arrays
            .iter()
            .any(|array| array.nal_unit_type.get() == nal_unit_type && !array.nalus.is_empty())
    };
    // ITU-T H.265 §7.4.2.2 の Table 7-1: 32 = VPS, 33 = SPS, 34 = PPS
    if !has(32) || !has(33) || !has(34) {
        return Err(LocmafTrackError::new(format!(
            "the hvcC box for trak {track_id} does not contain VPS, SPS and PPS"
        )));
    }
    Ok(())
}

/// box を encode し、box header を除いたレコード本体を返す
///
/// avcC / hvcC は 8 バイトの box header とレコード本体からなる。デコーダが要求するのは
/// レコード本体だけである。
fn encoded_box_body<T: Encode>(value: &T) -> Result<Vec<u8>, LocmafTrackError> {
    let bytes = value.encode_to_vec().map_err(|e| {
        LocmafTrackError::new(format!("failed to encode a codec configuration box: {e}"))
    })?;
    bytes
        .get(BoxHeader::MIN_SIZE..)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| {
            LocmafTrackError::new(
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

/// 再構成した CMAF chunk から demux した sample
///
/// `Fmp4SegmentDemuxer` の sample は入力の chunk を借用するため、呼び出し側へ渡す前に
/// 所有する値へ写す。時刻はトラックの timescale 単位の decode time である。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocmafSample {
    /// サンプルデータ (mdat payload の該当範囲)
    pub(crate) data: Vec<u8>,
    /// decode time (トラックの timescale 単位)
    pub(crate) decode_time: u64,
    /// サンプルの尺 (トラックの timescale 単位)
    pub(crate) duration: u32,
    /// キーフレームかどうか
    pub(crate) keyframe: bool,
    /// composition time offset (トラックの timescale 単位)
    pub(crate) composition_time_offset: Option<i64>,
}

/// 1 つの LOCMAF Object を再構成した結果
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

/// group 内の full / delta の参照状態と、再構成済み chunk の demux を担う
///
/// draft-einarsson-moq-locmaf-02 §3 / §7 / §12: 1 つの MOQT group の Object は 1 本の
/// subgroup に順に載り、直前の chunk を参照する delta を持つ。そのため group ごとに 1 つ
/// 作り、Object ID の飛びを検出したら [`LocmafGroupState::reset`] する。
pub(crate) struct LocmafGroupReceiver {
    /// track の情報
    track: std::sync::Arc<LocmafTrack>,
    /// 初期化済みの demuxer (group ごとに clone する)
    demuxer: Fmp4SegmentDemuxer,
    /// in-group の delta 参照状態
    state: LocmafGroupState,
    /// 直前に受け取った Object ID (連続性の判定に使う)
    last_object_id: Option<u64>,
}

impl LocmafGroupReceiver {
    /// group の受信状態を作る
    pub(crate) fn new(track: std::sync::Arc<LocmafTrack>) -> Self {
        track.new_group_receiver()
    }

    /// この group が使う track の情報を返す
    pub(crate) fn track(&self) -> &LocmafTrack {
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

    /// LOCMAF Object を受け取り、demux した sample を返す
    ///
    /// Object ID が 1 ずつ増えない場合は、Object 欠落とみなして in-group の参照状態を捨てる
    /// (§3)。捨てた後に delta だけが届いた場合は参照が無いため適用せず、次の full chunk
    /// または rawBoxes Object から再開する。
    pub(crate) fn accept_object(&mut self, object_id: u64, payload: &[u8]) -> LocmafObjectOutcome {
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

        let object = match LocmafObject::decode(payload) {
            Ok(object) => object,
            Err(e) => {
                tracing::warn!("Failed to decode a LOCMAF object: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
        };
        if let Some(raw_boxes) = object.raw_boxes() {
            // rawBoxes Object は CMAF chunk そのものであり、再構成を要さない (§9.4)。
            // `apply` は参照状態を reset する (§9.3)
            if let Err(e) = self.state.apply(&object) {
                // rawBoxes では通常起きないが、状態機械の不整合を黙って隠さない
                tracing::warn!("Failed to apply a rawBoxes LOCMAF object: {e}");
                self.state.reset();
                return LocmafObjectOutcome::Dropped;
            }
            return self.demux_chunk(raw_boxes);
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
        self.demux_chunk(&reconstructed)
    }

    /// CMAF chunk を demux して所有する sample 列を返す
    fn demux_chunk(&mut self, chunk: &[u8]) -> LocmafObjectOutcome {
        let demuxed = match self.demuxer.handle_media_segment(chunk) {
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
                data: chunk[start..end].to_vec(),
                decode_time: sample.timestamp,
                duration: sample.duration,
                keyframe: sample.keyframe,
                composition_time_offset: sample.composition_time_offset,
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
    track: std::sync::Arc<LocmafTrack>,
    /// 現在の Group ID とその受信状態
    current: Option<(u64, LocmafGroupReceiver)>,
}

impl LocmafGroupReceiverSet {
    /// 空の状態を作る
    pub(crate) fn new(track: std::sync::Arc<LocmafTrack>) -> Self {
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

    use shiguredo_moqt::locmaf::{LocmafChunk, LocmafGroupState};
    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
    use shiguredo_mp4::boxes::{
        AudioSampleEntryFields, Avc1Box, DopsBox, HvccBox, HvccNalUintArray, OpusBox,
        VisualSampleEntryFields,
    };
    use shiguredo_mp4::mux::{
        EditList, Fmp4SegmentMuxer, Sample, SegmentMuxerOptions, TrackMetadata,
    };
    use shiguredo_mp4::{FixedPointNumber, TrackKind, Uint};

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

    /// テストで使う LOCMAF の track を作る
    pub(crate) fn build_track(chunks: &[(bool, &[u8])]) -> (LocmafTrack, Vec<Vec<u8>>) {
        let (init, chunk_bytes) = build_init_and_chunks(chunks);
        let track = decode_init_segment(&init, TrackRole::Video, TEST_CODEC)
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
        track: &LocmafTrack,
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
                mdat_payload: data.to_vec(),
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
        track: &LocmafTrack,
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
            mdat_payload: data.to_vec(),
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
        let track = decode_init_segment(&init, TrackRole::Video, TEST_CODEC)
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
        let track = decode_init_segment(&init, TrackRole::Video, "avc1.640028")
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
        let track = decode_init_segment(&init, TrackRole::Video, "hvc1.1.6.L120")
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
        let track = decode_init_segment(&init, TrackRole::Audio, "opus")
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
        let track = decode_init_segment(&with_edit_list, TrackRole::Video, TEST_CODEC)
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
        let track = decode_init_segment(&without_elst, TrackRole::Video, TEST_CODEC)
            .expect("edts のみの CMAF Header を解析できること");
        assert!(
            !track.track_defaults.has_edit_list,
            "edts があっても elst が無ければ false"
        );

        // どちらもなし
        let track = decode_init_segment(&plain, TrackRole::Video, TEST_CODEC)
            .expect("elst を持たない CMAF Header を解析できること");
        assert!(!track.track_defaults.has_edit_list);
    }

    /// moov を持たない入力は拒否すること
    #[test]
    fn init_segment_without_moov_is_rejected() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let range = find_moov_range(&init).expect("moov の範囲を求めること");
        let ftyp_only = &init[..range.start];
        let error = decode_init_segment(ftyp_only, TrackRole::Video, TEST_CODEC)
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
        let error = decode_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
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
        let error = decode_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
            .expect_err("trex が複数の入力を拒否すること");
        assert!(error.to_string().contains("exactly one trex"), "{error}");

        let mismatched = rewrite_moov(&init, |moov| {
            moov.mvex_box.as_mut().expect("mvex").trex_boxes[0].track_id = 99;
        });
        let error = decode_init_segment(&mismatched, TrackRole::Video, TEST_CODEC)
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
        let error = decode_init_segment(&duplicated, TrackRole::Video, TEST_CODEC)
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
        let error = decode_init_segment(&audio_handler, TrackRole::Video, TEST_CODEC)
            .expect_err("role と handler が一致しない入力を拒否すること");
        assert!(error.to_string().contains("handler type"), "{error}");
    }

    /// catalog の codec と sample entry の種類が一致しなければ拒否すること
    #[test]
    fn init_segment_requires_the_catalog_codec_to_match_the_sample_entry() {
        let (init, _) = build_init_and_chunks(&[(true, KEYFRAME)]);
        let error = decode_init_segment(&init, TrackRole::Video, "vp09.00.10.08")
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
        let error = decode_init_segment(&without_sps, TrackRole::Video, "avc1.640028")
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
        let error = decode_init_segment(&without_arrays, TrackRole::Video, "hvc1.1.6.L120")
            .expect_err("パラメータセットの無い hvcC を拒否すること");
        assert!(error.to_string().contains("VPS"), "{error}");
    }
}
