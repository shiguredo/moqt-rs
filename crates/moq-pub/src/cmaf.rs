//! fMP4 (CMAF) ファイルの走査と LOCMAF Object の組み立て
//!
//! `--input-cmaf` / `--input-cmaf-audio` で受け取る 1 つの fMP4 ファイルを、
//! CMAF Header (ftyp + moov) と CMAF segment / chunk に分解し、MOQT Object の payload になる
//! [`LocmafChunk`] を組み立てる。
//! draft-einarsson-moq-locmaf-02 §3 / §6 / §8 / §9 / §13 / §15 と、CMAF の構造
//! (ISO/IEC 14496-12 の moof / mdat) に基づく。CENC で保護された track は `tenc` の既定値を
//! CMAF Header から、per-sample の IV と subsample map を media segment から取り出す。
//! draft-einarsson-moq-locmaf-02 §4.1 / §6 は moov の trak を 1 つに制限するため、映像と音声は別々の
//! fMP4 ファイルで受け取り、走査は track 種別ごとの前提だけを変えて共通化する。
//!
//! 走査は I/O を持たない関数で行い、単体テストから fMP4 のバイト列を直接渡せるようにする。
//! ファイルの読み込みと実時間ペーシングは [`CmafVideoReader`] / [`CmafAudioReader`] が担う。

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use shiguredo_moqt::locmaf::{
    LocmafCenc, LocmafChunk, LocmafGenBox, LocmafObject, LocmafSubsampleMap, LocmafTencDefaults,
    LocmafTrackDefaults, LocmafTrexDefaults,
};
use shiguredo_moqt::msf::CmsfContentProtection;
use shiguredo_mp4::boxes::{
    DopsBox, EncaBox, FtypBox, MdatBox, MoofBox, MoovBox, PsshBox, SampleEncryptionInfo,
    SampleEntry, StypBox, TfdtBox, TrafBox, TrakBox, TrunSamples, UnknownBox,
};
use shiguredo_mp4::codec_string;
use shiguredo_mp4::demux::Fmp4SegmentDemuxer;
use shiguredo_mp4::{BoxHeader, BoxSize, BoxType, Decode, Encode, SampleFlags};
use tokio::sync::mpsc;

use crate::drm::{self, DrmOptions};
use crate::error::{Error, Result};
use crate::mp4::{SampleMeta, max_bitrate_kbps, send_with_backpressure};
use crate::pipeline::{AudioInput, VideoInput};

/// CMAF segment の先頭に置かれる box の FourCC
const STYP: BoxType = StypBox::TYPE;

/// 1 つの CMAF chunk をパイプラインへ渡す入力
///
/// draft-einarsson-moq-locmaf-02 §8 / §9: moof を持つ chunk は [`LocmafChunk`] から
/// full / delta header の Object を組み立て、moof と mdat の間に box を持つ chunk は
/// chunk 全体を rawBoxes Object として運ぶ。
pub(crate) enum LocmafInput {
    /// moof を持つ chunk
    Chunk {
        /// effective 値と mdat payload
        ///
        /// `LocmafChunk` は sample の列を所有するため、queue に載せる要素を小さくする目的で
        /// box する (channel には高々数件しか滞留しない)。
        chunk: Box<LocmafChunk>,
        /// この chunk で新しい group (CMAF segment) を開始するか
        starts_group: bool,
    },
    /// rawBoxes で運ぶ chunk (moof と mdat の間に box を持つ場合)
    RawBoxes {
        /// chunk 全体の ISO BMFF box 列
        boxes: Vec<u8>,
        /// この chunk で新しい group (CMAF segment) を開始するか
        starts_group: bool,
    },
}

impl LocmafInput {
    /// この chunk で新しい group を開始するか
    pub(crate) fn starts_group(&self) -> bool {
        match self {
            Self::Chunk { starts_group, .. } | Self::RawBoxes { starts_group, .. } => *starts_group,
        }
    }
}

/// CMAF 入力の track 種別
///
/// draft-einarsson-moq-locmaf-02 §4.1 / §6: CMAF Header の moov は trak を 1 つだけ持つ
/// ため、映像と音声は別々の fMP4 ファイルで受け取る。走査と Object の組み立ては共通であり、
/// trak の前提 (handler type と stsd の sample entry) とカタログに載せる値だけが異なる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmafKind {
    /// 映像 track (handler type は `vide`)
    Video,
    /// 音声 track (handler type は `soun`)
    Audio,
}

impl CmafKind {
    /// この種別の trak が持つ hdlr の handler type
    fn handler_type(self) -> [u8; 4] {
        match self {
            Self::Video => *b"vide",
            Self::Audio => *b"soun",
        }
    }

    /// エラーメッセージに使う track 種別の名前
    fn label(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }

    /// カタログの `contentProtections` entry の `refID` に使う prefix
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.1 (Reference ID): `refID` はカタログ内で一意でなければ
    /// ならない。映像と音声を 1 つのカタログで配信しても衝突しないよう、track 種別ごとに
    /// 別の prefix を払い出す。
    fn ref_id_prefix(self) -> &'static str {
        match self {
            Self::Video => "cp-",
            Self::Audio => "cp-audio-",
        }
    }
}

/// CMAF 入力の映像トラック情報
#[derive(Debug, Clone)]
pub(crate) struct CmafVideoInfo {
    /// RFC 6381 形式の codec 文字列 (例: `avc1.640028`)
    pub(crate) codec: String,
    /// 映像幅 (px)
    pub(crate) width: u32,
    /// 映像高さ (px)
    pub(crate) height: u32,
    /// 最大ビットレート (kbps、切り上げ)
    pub(crate) bitrate_kbps: u32,
}

/// CMAF 入力の音声トラック情報
#[derive(Debug, Clone)]
pub(crate) struct CmafAudioInfo {
    /// RFC 6381 形式の codec 文字列 (例: `opus` / `mp4a.40.2`)
    pub(crate) codec: String,
    /// サンプリングレート (Hz)
    pub(crate) samplerate: u32,
    /// チャンネル数
    pub(crate) channel_count: u16,
    /// 最大ビットレート (kbps、切り上げ)
    pub(crate) bitrate_kbps: u32,
}

/// 走査した track のカタログ用情報
///
/// `--input-cmaf` と `--input-cmaf-audio` でカタログに載せる値が異なるため、走査結果は
/// track 種別ごとの値として保持する。
#[derive(Debug, Clone)]
pub(crate) enum CmafTrackInfo {
    /// 映像トラックの情報
    Video(CmafVideoInfo),
    /// 音声トラックの情報
    Audio(CmafAudioInfo),
}

impl CmafTrackInfo {
    /// 映像トラックの情報を取り出す (音声トラックでは `None`)
    fn video(&self) -> Option<&CmafVideoInfo> {
        match self {
            Self::Video(info) => Some(info),
            Self::Audio(_) => None,
        }
    }

    /// 音声トラックの情報を取り出す (映像トラックでは `None`)
    fn audio(&self) -> Option<&CmafAudioInfo> {
        match self {
            Self::Video(_) => None,
            Self::Audio(info) => Some(info),
        }
    }
}

/// 走査した 1 つの CMAF segment
struct CmafSegmentPlan {
    /// segment 内の chunk (CMAF chunk の順)
    chunks: Vec<CmafChunkPlan>,
}

/// 走査した 1 つの CMAF chunk
struct CmafChunkPlan {
    /// moof より前の genBox 列
    gen_boxes: Vec<LocmafGenBox>,
    /// chunk 全体 (rawBoxes で運ぶ場合は moof より前の box を含む) のファイル内範囲
    byte_range: Range<usize>,
    /// moof と mdat の間に box があるため rawBoxes で運ぶか
    raw_boxes: bool,
    /// rawBoxes で運ぶ chunk の tfdt の値のファイル内範囲
    ///
    /// 周回時に BMDT を進めるため、値の位置と幅を保持する。rawBoxes でない chunk は
    /// `LocmafChunk` の BMDT を書き換えるため使わない。
    tfdt_value: Option<CmafTfdtValue>,
    /// mfhd の sequence_number
    sequence_number: u32,
    /// effective な sample_description_index
    sample_description_index: u32,
    /// chunk の CENC per-sample 情報
    ///
    /// 保護された track で、再構成に必要な CENC 情報がある場合だけ `Some` になる。
    /// 保護されていない track、および per-sample の補助情報が無い cbcs の chunk は `None`。
    cenc: Option<LocmafCenc>,
    /// sample ごとの情報
    samples: Vec<CmafSamplePlan>,
}

impl CmafChunkPlan {
    /// chunk の先頭 sample の decode time (BMDT) を返す
    fn base_media_decode_time(&self) -> u64 {
        // 走査の時点で sample が 1 つ以上あることを検証している
        self.samples
            .first()
            .expect("CMAF chunk has at least one sample")
            .timestamp
    }

    /// rawBoxes Object として運ぶ chunk 全体の bytes を返す
    ///
    /// 周回を重ねた場合は moof の tfdt の値を `loop_offset` だけ進める。rawBoxes は
    /// 他の box を byte 単位でそのまま運ぶため、box のサイズを変えずに tfdt の値だけを
    /// 書き換える。書き換えられない場合 (tfdt が見つからない、32 bit の値を超える) は
    /// エラーにする。
    fn raw_boxes_bytes(&self, data: &[u8], loop_offset: u64) -> Result<Vec<u8>> {
        let mut bytes = data
            .get(self.byte_range.clone())
            .map(<[u8]>::to_vec)
            .ok_or_else(|| {
                Error::Other("CMAF chunk range is out of the file bounds".to_string())
            })?;
        if loop_offset != 0 {
            let tfdt = self
                .tfdt_value
                .as_ref()
                .ok_or_else(|| Error::Other("CMAF rawBoxes chunk has no tfdt box".to_string()))?;
            let start = tfdt
                .value_range
                .start
                .checked_sub(self.byte_range.start)
                .ok_or_else(|| Error::Other("CMAF tfdt range is out of the chunk".to_string()))?;
            let end = tfdt
                .value_range
                .end
                .checked_sub(self.byte_range.start)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| Error::Other("CMAF tfdt range is out of the chunk".to_string()))?;
            let value = self
                .base_media_decode_time()
                .checked_add(loop_offset)
                .ok_or_else(|| {
                    Error::Other("CMAF base media decode time is out of range".to_string())
                })?;
            match tfdt.width {
                4 => {
                    let value = u32::try_from(value).map_err(|_| {
                        Error::Other("CMAF loop offset exceeds the 32-bit tfdt range".to_string())
                    })?;
                    bytes[start..end].copy_from_slice(&value.to_be_bytes());
                }
                8 => bytes[start..end].copy_from_slice(&value.to_be_bytes()),
                _ => {
                    return Err(Error::Other(
                        "CMAF tfdt value has an unsupported width".to_string(),
                    ));
                }
            }
        }
        Ok(bytes)
    }
}

/// rawBoxes で運ぶ chunk の tfdt の値の位置
struct CmafTfdtValue {
    /// 値のファイル内範囲
    value_range: Range<usize>,
    /// 値の幅 (4 または 8 バイト)
    width: u8,
}

/// 走査した 1 つの sample
struct CmafSamplePlan {
    /// decode timestamp (トラックの timescale 単位)
    timestamp: u64,
    /// サンプルの尺 (トラックの timescale 単位)
    duration: u32,
    /// サンプルデータのサイズ (バイト)
    size: u32,
    /// サンプルの sample_flags (32 bit 全体)
    flags: u32,
    /// composition time offset
    composition_time_offset: i32,
    /// ファイル内のサンプルデータ範囲
    data_range: Range<usize>,
}

/// fMP4 ファイルを走査した結果
pub(crate) struct ScannedCmaf {
    /// CMAF Header (ftyp + moov)
    init_segment: Vec<u8>,
    /// CMAF segment (MOQT group に対応する)
    segments: Vec<CmafSegmentPlan>,
    /// 再構成の既定値
    track_defaults: LocmafTrackDefaults,
    /// カタログに載せるトラック情報
    info: CmafTrackInfo,
    /// カタログ root に載せる Content Protection (平文の track では空)
    content_protections: Vec<CmsfContentProtection>,
    /// カタログの track に載せる `contentProtectionRefIDs` (平文の track では `None`)
    content_protection_ref_ids: Option<Vec<String>>,
    /// 保護されていない track に DRM オプションが指定されたか
    ///
    /// 映像と音声の両方を走査した後に 1 回だけ警告するため、呼び出し側へ返す。
    ignored_drm_options: bool,
    /// 周回 1 周分のメディア尺 (トラックの timescale 単位)
    loop_duration: u64,
    /// 最初の sample の decode timestamp (track の timescale 単位)
    ///
    /// 映像と音声を別ファイルで受け取るときの時間原点の差を測るために使う。
    first_timestamp: u64,
}

impl ScannedCmaf {
    /// CMAF Header (ftyp + moov) を返す
    fn init_segment(&self) -> &[u8] {
        &self.init_segment
    }

    /// 再構成の既定値を返す
    fn track_defaults(&self) -> &LocmafTrackDefaults {
        &self.track_defaults
    }

    /// カタログに載せるトラック情報を返す
    fn info(&self) -> &CmafTrackInfo {
        &self.info
    }

    /// カタログ root に載せる Content Protection を返す
    fn content_protections(&self) -> &[CmsfContentProtection] {
        &self.content_protections
    }

    /// カタログの track に載せる `contentProtectionRefIDs` を返す
    fn content_protection_ref_ids(&self) -> Option<&[String]> {
        self.content_protection_ref_ids.as_deref()
    }

    /// 最初の sample の decode timestamp を返す
    fn first_timestamp(&self) -> u64 {
        self.first_timestamp
    }

    /// トラックの timescale を返す
    fn timescale(&self) -> u32 {
        self.track_defaults.timescale
    }
}

/// fMP4 ファイルを走査して CMAF Header と segment / chunk を取り出す
///
/// 先頭の ftyp + moov を CMAF Header とし、以降を top-level box 単位で走査する。
/// `styp` は CMAF segment の開始を表すため、`styp` を見つけたら新しい segment を開始する。
/// `styp` を持たない入力では、CMAF Header の直後から末尾までを 1 つの segment として扱う。
/// `kind` は trak の前提 (handler type と stsd の sample entry) を切り替える。走査した
/// segment / chunk の構造は track 種別に依存しない。
///
/// genBox は moof より前の top-level box である (draft-einarsson-moq-locmaf-02 §8)。
/// segment の外にある box (前 segment の最後の mdat から次の styp まで、CMAF Header の直後から
/// 最初の styp まで、最後の mdat より後) はどの segment にも属さないため運ばない (§8.4)。
///
/// # Errors
///
/// - 先頭が ftyp でない、moov が無い、CMAF Header の後に ftyp / moov が現れる
/// - moov の前提 (trak が 1 つ、handler が track 種別と一致する、stsd の entry が 1 つ、
///   trex が 1 つで track_ID が一致する) を満たさない
/// - 音声 track の stsd の entry が `Opus` / `mp4a` / その 2 つを内側に持つ `enca` 以外、
///   または samplerate / channelcount が 0
/// - 保護された sample entry の `schm` / `tenc` が無い、`tenc` の既定値が不正、
///   保護スキームが `cenc` / `cbcs` 以外である
/// - 保護された track の Content Protection を組み立てられない (DRM システムが入力と
///   `--drm-system` で決まらない、FairPlay の `pssh` を持つ入力に `--drm-cert-url` が無い、
///   `--drm-la-url` を track の中で 1 つのシステムに決められない)。映像と音声をまたぐ
///   `--drm-la-url` の適用先は連結後に決めるため、ここではエラーにしない
/// - `sgpd` / `sbgp` / `subs` を持つ、media segment のトップレベル / moof / traf に
///   `pssh` を持つ、chunk 内で KID か constant IV が変わる
/// - segment の先頭 chunk の先頭 sample がキーフレームでない
/// - moof に対応する mdat が無い、box のサイズがファイル末尾を超える
///
/// `drm` は保護された track をカタログへ載せるための設定である。平文の track では使わない。
fn scan_with_drm(data: &[u8], kind: CmafKind, drm: DrmOptions<'_>) -> Result<ScannedCmaf> {
    // ─── CMAF Header (ftyp + moov) ───────────────────────────────────────────
    let first = next_top_level_box(data, 0)?
        .ok_or_else(|| Error::Other("CMAF input is empty".to_string()))?;
    if first.box_type != FtypBox::TYPE {
        return Err(Error::Other(
            "CMAF input does not start with an ftyp box".to_string(),
        ));
    }
    let mut init_end = None;
    let mut moov_start = None;
    let mut pos = first.end;
    while let Some(top) = next_top_level_box(data, pos)? {
        match top.box_type {
            t if t == MoovBox::TYPE => {
                moov_start = Some(top.start);
                init_end = Some(top.end);
                break;
            }
            t if t == MoofBox::TYPE || t == STYP => {
                return Err(Error::Other(
                    "CMAF input has a media segment before the moov box".to_string(),
                ));
            }
            _ => pos = top.end,
        }
    }
    let moov_start = moov_start
        .ok_or_else(|| Error::Other("CMAF input does not contain a moov box".to_string()))?;
    // init_end は moov_start が見つかった時点で必ず設定される
    let init_end = init_end
        .ok_or_else(|| Error::Other("CMAF input does not contain a moov box".to_string()))?;
    let (moov, _) = MoovBox::decode(&data[moov_start..init_end])
        .map_err(|e| Error::Other(format!("failed to decode the CMAF Header: {e}")))?;
    let (track_defaults, sample_entry) = build_track_defaults(&moov, kind)?;
    // 保護された track は pssh と tenc をカタログの Content Protection として通知する
    // (draft-ietf-moq-cmsf-02 §5.2.1)。平文の track では空のままにする。
    let drm_outcome = drm::build_content_protections(
        track_defaults.tenc.as_ref(),
        &moov.pssh_boxes,
        drm,
        kind.ref_id_prefix(),
    )?;
    let content_protections = drm_outcome.content_protections;
    let content_protection_ref_ids = drm_outcome.content_protection_ref_ids;
    let ignored_drm_options = drm_outcome.ignored_options;
    let init_segment = data[..init_end].to_vec();
    // 以降の走査は CMAF Header の直後から始める
    pos = init_end;

    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(&init_segment)
        .map_err(|e| Error::Other(format!("failed to parse the CMAF Header: {e}")))?;
    {
        let tracks = demuxer
            .tracks()
            .map_err(|e| Error::Other(format!("failed to read CMAF tracks: {e}")))?;
        if tracks.len() != 1 {
            return Err(Error::Other(format!(
                "CMAF Header must contain exactly one {} track, found {}",
                kind.label(),
                tracks.len()
            )));
        }
        if tracks[0].track_id != track_defaults.track_id {
            return Err(Error::Other(format!(
                "CMAF track_id mismatch: moov has {}, demuxer has {}",
                track_defaults.track_id, tracks[0].track_id
            )));
        }
    }

    // カタログに載せる値は track 種別ごとに取り出す。ビットレートは全 sample を走査する
    // 必要があるため、segment / chunk の走査が終わるまで確定しない。
    let codec = cmaf_codec_string(kind, &sample_entry)?;
    let video_resolution = match kind {
        CmafKind::Video => Some(sample_entry.video_resolution().ok_or_else(|| {
            Error::Other("CMAF video sample entry has no resolution".to_string())
        })?),
        CmafKind::Audio => None,
    };
    let audio_fields = match kind {
        CmafKind::Video => None,
        CmafKind::Audio => Some(build_audio_fields(&sample_entry)?),
    };

    // ─── media segment / chunk ──────────────────────────────────────────────
    let mut segments: Vec<CmafSegmentPlan> = Vec::new();
    let mut current_segment: Option<CmafSegmentPlan> = None;
    // 次に現れる moof の genBox 候補 (moof より前の top-level box)
    let mut pending_gen_boxes: Vec<LocmafGenBox> = Vec::new();
    // pending_gen_boxes の先頭のファイル内位置。rawBoxes で chunk 全体を運ぶときに使う
    let mut pending_start = init_end;
    let mut sample_metas: Vec<SampleMeta> = Vec::new();
    let mut first_timestamp: Option<u64> = None;
    let mut last_end: Option<u64> = None;
    let mut last_timestamp: Option<u64> = None;

    while let Some(top) = next_top_level_box(data, pos)? {
        // draft-einarsson-moq-locmaf-02 §6: CMAF Header は moov に 1 つだけ
        if top.box_type == FtypBox::TYPE || top.box_type == MoovBox::TYPE {
            return Err(Error::Other(format!(
                "CMAF input has another ftyp / moov box after the init segment (byte offset {})",
                top.start
            )));
        }
        // draft-einarsson-moq-locmaf-02 §13.2: per-fragment の pssh は対象外であり、
        // ライセンス取得の情報はカタログの contentProtections で通知する。media segment の
        // トップレベルにある pssh は canonical な chunk の組み立てで失われるため拒否する。
        if top.box_type == PsshBox::TYPE {
            return Err(Error::Other(format!(
                "CMAF media segment has a pssh box at the top level (byte offset {}); per-fragment pssh is not supported",
                top.start
            )));
        }
        if top.box_type == STYP {
            // styp より前に集めた候補はどの segment にも属さない (§8.4)
            pending_gen_boxes.clear();
            if let Some(segment) = current_segment.take()
                && !segment.chunks.is_empty()
            {
                segments.push(segment);
            }
            current_segment = Some(CmafSegmentPlan { chunks: Vec::new() });
            // styp は新しい segment の最初の chunk の genBox になる (§8)
            pending_start = top.start;
            pending_gen_boxes.push(gen_box(data, &top)?);
            pos = top.end;
            continue;
        }
        if top.box_type == MoofBox::TYPE {
            if current_segment.is_none() {
                // styp を持たない入力は CMAF Header の直後から末尾までを 1 segment とする
                current_segment = Some(CmafSegmentPlan { chunks: Vec::new() });
            }
            let gen_boxes = std::mem::take(&mut pending_gen_boxes);
            let raw_start = pending_start;

            // moof に続く mdat を探す。間にある box は rawBoxes で運ぶ対象になる (§8.4)
            let mut child_pos = top.end;
            let mut has_between_boxes = false;
            let mdat_end = loop {
                let Some(child) = next_top_level_box(data, child_pos)? else {
                    return Err(Error::Other(format!(
                        "CMAF chunk at byte offset {} has no mdat box",
                        top.start
                    )));
                };
                match child.box_type {
                    t if t == MdatBox::TYPE => break child.end,
                    t if t == PsshBox::TYPE => {
                        return Err(Error::Other(format!(
                            "CMAF media segment has a pssh box at the top level (byte offset {}); per-fragment pssh is not supported",
                            child.start
                        )));
                    }
                    t if t == MoofBox::TYPE || t == STYP => {
                        return Err(Error::Other(format!(
                            "CMAF chunk at byte offset {} has no mdat box",
                            top.start
                        )));
                    }
                    // CMAF Header は 1 つだけであり、moof と mdat の間に現れるのも不正である
                    t if t == FtypBox::TYPE || t == MoovBox::TYPE => {
                        return Err(Error::Other(format!(
                            "CMAF input has another ftyp / moov box after the init segment (byte offset {})",
                            child.start
                        )));
                    }
                    _ => {
                        has_between_boxes = true;
                        child_pos = child.end;
                    }
                }
            };
            let moof_slice_end = mdat_end;
            let moof_slice = &data[top.start..moof_slice_end];
            let (moof, moof_size) = MoofBox::decode(moof_slice)
                .map_err(|e| Error::Other(format!("failed to decode a CMAF moof box: {e}")))?;
            // LOCMAF がモデル化しない moof / traf 内の box (sdtp / sgpd / sbgp / subs /
            // per-fragment pssh / senc など) は、canonical な moof を組み立て直す過程で
            // 失われる。draft-einarsson-moq-locmaf-02 §9 はこうした chunk を rawBoxes で
            // 運ぶと定め、§13.2 は DRM の box を持つ source に素の CMAF packaging を
            // 要求する。publisher は rawBoxes の組み立てと cmaf packaging を持たないため、
            // 起動時に拒否する。
            // 保護された track では `senc` / `saiz` / `saio` を CENC の per-sample 情報として
            // 取り込むため、それらだけは許容する。
            let protected_tenc = track_defaults
                .tenc
                .as_ref()
                .filter(|tenc| tenc.default_is_protected);
            reject_unsupported_moof_boxes(&moof, protected_tenc.is_some())?;
            // スライスの先頭がファイルの何バイト目かを渡し、tfhd.base_data_offset が
            // ファイル先頭からの絶対値である入力でもサンプル位置を正しく解決する
            let samples = demuxer
                .handle_media_segment_with_file_offset(
                    moof_slice,
                    u64::try_from(top.start).map_err(|_| {
                        Error::Other("CMAF chunk offset is out of range".to_string())
                    })?,
                )
                .map_err(|e| Error::Other(format!("failed to demux a CMAF chunk: {e}")))?;
            let (sequence_number, sample_description_index, sample_flags) =
                resolve_moof_metadata(&moof, track_defaults.track_id, &track_defaults.trex)?;
            if samples.len() != sample_flags.len() {
                return Err(Error::Other(format!(
                    "CMAF chunk has {} samples but {} sample flags",
                    samples.len(),
                    sample_flags.len()
                )));
            }
            if samples.is_empty() {
                return Err(Error::Other("CMAF chunk has no samples".to_string()));
            }
            let first_sample_is_keyframe = samples[0].keyframe;
            let cenc = match protected_tenc {
                // 保護された track では、demux した per-sample 情報を chunk 単位の CENC
                // 情報へまとめる (draft-einarsson-moq-locmaf-02 §13.1 / §15.8)。
                Some(tenc) => {
                    let mut encryption_infos = Vec::new();
                    for sample in &samples {
                        let info = sample.encryption_info.as_ref().ok_or_else(|| {
                            Error::Other(
                                "CMAF chunk of a protected track has no CENC sample information"
                                    .to_string(),
                            )
                        })?;
                        encryption_infos.push(info.clone());
                    }
                    let cenc = build_chunk_cenc(&encryption_infos, tenc)?;
                    // subsample map の clear + protected の合計は sample size と一致しなければ
                    // ならない。配信を始めてから validate_chunk で落ちるより、起動時に拒否する。
                    let sample_sizes: Vec<u32> = samples
                        .iter()
                        .map(|sample| {
                            u32::try_from(sample.data_size).map_err(|_| {
                                Error::Other("CMAF sample size exceeds 32 bits".to_string())
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    validate_subsample_totals(&cenc, &sample_sizes)?;
                    cenc
                }
                // 平文の track で traf に CENC の signaling がある入力は、暗号化された
                // payload を CENC signaling なしに配信することになるため起動時に拒否する
                // (draft-einarsson-moq-locmaf-02 §13.2)。
                None => {
                    if samples
                        .iter()
                        .any(|sample| sample.encryption_info.is_some())
                    {
                        return Err(Error::Other(
                            "CMAF chunk has CENC signaling but this publisher only supports clear samples"
                                .to_string(),
                        ));
                    }
                    None
                }
            };
            let mut sample_plans = Vec::new();
            for (sample, flags) in samples.iter().zip(sample_flags) {
                let timestamp = sample.timestamp;
                if let Some(previous) = last_timestamp
                    && timestamp < previous
                {
                    return Err(Error::Other(
                        "CMAF media timestamps are not monotonic".to_string(),
                    ));
                }
                last_timestamp = Some(timestamp);
                let offset = usize::try_from(sample.data_offset)
                    .map_err(|_| Error::Other("CMAF sample offset is out of range".to_string()))?;
                let start = top.start.checked_add(offset).ok_or_else(|| {
                    Error::Other("CMAF sample offset is out of range".to_string())
                })?;
                let end = start.checked_add(sample.data_size).ok_or_else(|| {
                    Error::Other("CMAF sample offset is out of range".to_string())
                })?;
                if end > data.len() {
                    return Err(Error::Other(
                        "CMAF sample data is out of the file bounds".to_string(),
                    ));
                }
                let size = u32::try_from(sample.data_size)
                    .map_err(|_| Error::Other("CMAF sample size exceeds 32 bits".to_string()))?;
                let composition_time_offset =
                    i32::try_from(sample.composition_time_offset.unwrap_or(0)).map_err(|_| {
                        Error::Other("CMAF composition time offset exceeds 32 bits".to_string())
                    })?;
                sample_plans.push(CmafSamplePlan {
                    timestamp,
                    duration: sample.duration,
                    size,
                    flags,
                    composition_time_offset,
                    data_range: start..end,
                });
                let sample_end = u64::from(sample.duration)
                    .checked_add(timestamp)
                    .ok_or_else(|| {
                        Error::Other("CMAF sample timestamp is out of range".to_string())
                    })?;
                last_end = Some(last_end.map_or(sample_end, |previous| previous.max(sample_end)));
                first_timestamp.get_or_insert(timestamp);
                sample_metas.push(SampleMeta {
                    timestamp,
                    duration: sample.duration,
                    size: u64::try_from(sample.data_size).map_err(|_| {
                        Error::Other("CMAF sample size is out of range".to_string())
                    })?,
                });
            }

            // 保護された chunk を rawBoxes で運ぶと、moof に残っている senc / saiz / saio も
            // そのまま wire に載る。LOCMAF §13.2 は saiz / saio を運ばず受信側が再構成すると
            // 定めているため、保護された chunk では rawBoxes に切り替えず拒否する。
            if has_between_boxes && protected_tenc.is_some() {
                return Err(Error::Other(format!(
                    "CMAF chunk at byte offset {} cannot be carried as rawBoxes because a protected chunk must not carry its CENC auxiliary boxes",
                    top.start
                )));
            }
            let byte_range = if has_between_boxes {
                // rawBoxes は moof より前の box も含めた chunk 全体を運ぶ (§8.4)
                raw_start..mdat_end
            } else {
                top.start..mdat_end
            };
            let tfdt_value = if has_between_boxes {
                let bmdt = sample_plans
                    .first()
                    .map(|sample| sample.timestamp)
                    .ok_or_else(|| Error::Other("CMAF chunk has no samples".to_string()))?;
                Some(find_tfdt_value(
                    data,
                    top.start,
                    top.start + moof_size,
                    bmdt,
                )?)
            } else {
                None
            };
            if has_between_boxes {
                // 構築した bytes が rawBoxes の制約 (32 bit の size を持つ完全な box 列) を
                // 満たすことを起動時に検証する
                LocmafObject::new_raw_boxes(
                    data.get(byte_range.clone())
                        .ok_or_else(|| {
                            Error::Other("CMAF chunk range is out of the file bounds".to_string())
                        })?
                        .to_vec(),
                )
                .map_err(|e| {
                    Error::Other(format!(
                        "CMAF chunk at byte offset {} cannot be carried as rawBoxes: {e}",
                        top.start
                    ))
                })?;
            }

            let segment = current_segment.as_mut().ok_or_else(|| {
                Error::Other("CMAF chunk is outside any media segment".to_string())
            })?;
            if segment.chunks.is_empty() && !first_sample_is_keyframe {
                return Err(Error::Other(format!(
                    "CMAF segment at byte offset {} does not start with a keyframe",
                    top.start
                )));
            }
            segment.chunks.push(CmafChunkPlan {
                gen_boxes,
                byte_range,
                raw_boxes: has_between_boxes,
                tfdt_value,
                sequence_number,
                sample_description_index,
                cenc,
                samples: sample_plans,
            });
            pos = mdat_end;
            pending_start = mdat_end;
            continue;
        }
        if top.box_type == MdatBox::TYPE {
            // moof を持たない mdat は chunk の一部ではない。直前の genBox 候補も
            // どの moof にも属さないため捨てる
            pending_gen_boxes.clear();
            pos = top.end;
            pending_start = top.end;
            continue;
        }
        // moof より前の top-level box は genBox 候補になる (§8)
        if pending_gen_boxes.is_empty() {
            pending_start = top.start;
        }
        pending_gen_boxes.push(gen_box(data, &top)?);
        pos = top.end;
    }

    // 最後の segment を閉じる。末尾に残った genBox 候補はどの moof にも属さないため捨てる (§8.4)
    if let Some(segment) = current_segment.take()
        && !segment.chunks.is_empty()
    {
        segments.push(segment);
    }
    if segments.is_empty() {
        return Err(Error::Other("CMAF input has no media segments".to_string()));
    }

    let first_timestamp = first_timestamp
        .ok_or_else(|| Error::Other("CMAF input has no media samples".to_string()))?;
    let last_end =
        last_end.ok_or_else(|| Error::Other("CMAF input has no media samples".to_string()))?;
    let loop_duration = last_end
        .checked_sub(first_timestamp)
        .ok_or_else(|| Error::Other("CMAF media timeline is not monotonic".to_string()))?;
    if loop_duration == 0 {
        return Err(Error::Other(
            "CMAF input has zero media duration".to_string(),
        ));
    }
    let bitrate_kbps = max_bitrate_kbps(
        &sample_metas,
        u64::from(track_defaults.timescale),
        loop_duration,
    )?;
    let info = match (video_resolution, audio_fields) {
        (Some((width, height)), None) => CmafTrackInfo::Video(CmafVideoInfo {
            codec,
            width: u32::from(width),
            height: u32::from(height),
            bitrate_kbps,
        }),
        (None, Some((samplerate, channel_count))) => CmafTrackInfo::Audio(CmafAudioInfo {
            codec,
            samplerate,
            channel_count,
            bitrate_kbps,
        }),
        // 上の組み立てで、映像は解像度だけ、音声は音声固有の値だけを持つ
        _ => {
            return Err(Error::Other(
                "CMAF track kind and sample entry do not match".to_string(),
            ));
        }
    };
    Ok(ScannedCmaf {
        init_segment,
        segments,
        track_defaults,
        info,
        content_protections,
        content_protection_ref_ids,
        ignored_drm_options,
        loop_duration,
        first_timestamp,
    })
}

/// rawBoxes で運ぶ moof から tfdt の値の位置を見つける
///
/// `moof_start` から `moof_end` までが moof box である。traf の中の tfdt を探し、
/// `expected` と値が一致することを確かめてから、値の範囲と幅を返す。周回時に box の
/// サイズを変えずに値だけを書き換えるために使う。
fn find_tfdt_value(
    data: &[u8],
    moof_start: usize,
    moof_end: usize,
    expected: u64,
) -> Result<CmafTfdtValue> {
    let moof_header = box_header_len(data, moof_start)?;
    let mut pos = moof_start
        .checked_add(moof_header)
        .filter(|pos| *pos <= moof_end)
        .ok_or_else(|| Error::Other("CMAF moof box is truncated".to_string()))?;
    while pos < moof_end {
        let top = next_top_level_box(data, pos)?
            .ok_or_else(|| Error::Other("CMAF moof box is truncated".to_string()))?;
        if top.end > moof_end {
            return Err(Error::Other(
                "CMAF moof child box extends past the moof".to_string(),
            ));
        }
        if top.box_type == TrafBox::TYPE {
            let traf_header = box_header_len(data, top.start)?;
            let mut child = top
                .start
                .checked_add(traf_header)
                .filter(|child| *child <= top.end)
                .ok_or_else(|| Error::Other("CMAF traf box is truncated".to_string()))?;
            while child < top.end {
                let record = next_top_level_box(data, child)?
                    .ok_or_else(|| Error::Other("CMAF traf box is truncated".to_string()))?;
                if record.end > top.end {
                    return Err(Error::Other(
                        "CMAF traf child box extends past the traf".to_string(),
                    ));
                }
                if record.box_type == TfdtBox::TYPE {
                    let header = box_header_len(data, record.start)?;
                    let payload_start = record
                        .start
                        .checked_add(header)
                        .filter(|start| *start + 8 <= record.end)
                        .ok_or_else(|| Error::Other("CMAF tfdt box is truncated".to_string()))?;
                    let version = data
                        .get(payload_start)
                        .copied()
                        .ok_or_else(|| Error::Other("CMAF tfdt box is truncated".to_string()))?;
                    // version 0 は 32 bit、version 1 は 64 bit の値を持つ
                    let value_start = payload_start + 4;
                    let (value_range, width, actual) = match version {
                        0 => {
                            let end = value_start + 4;
                            let actual = u64::from(u32::from_be_bytes(
                                data.get(value_start..end)
                                    .ok_or_else(|| {
                                        Error::Other("CMAF tfdt box is truncated".to_string())
                                    })?
                                    .try_into()
                                    .map_err(|_| {
                                        Error::Other("CMAF tfdt box is truncated".to_string())
                                    })?,
                            ));
                            (value_start..end, 4u8, actual)
                        }
                        1 => {
                            let end = value_start + 8;
                            let actual = u64::from_be_bytes(
                                data.get(value_start..end)
                                    .ok_or_else(|| {
                                        Error::Other("CMAF tfdt box is truncated".to_string())
                                    })?
                                    .try_into()
                                    .map_err(|_| {
                                        Error::Other("CMAF tfdt box is truncated".to_string())
                                    })?,
                            );
                            (value_start..end, 8u8, actual)
                        }
                        other => {
                            return Err(Error::Other(format!(
                                "CMAF tfdt box has an unsupported version {other}"
                            )));
                        }
                    };
                    if actual != expected {
                        return Err(Error::Other(format!(
                            "CMAF tfdt value {actual} does not match the first sample timestamp {expected}"
                        )));
                    }
                    return Ok(CmafTfdtValue { value_range, width });
                }
                child = record.end;
            }
        }
        pos = top.end;
    }
    Err(Error::Other(
        "CMAF rawBoxes chunk has no tfdt box".to_string(),
    ))
}

/// box のヘッダ長 (サイズフィールドの 32 bit / 64 bit) を返す
fn box_header_len(data: &[u8], pos: usize) -> Result<usize> {
    let (header, _) = BoxHeader::decode(data.get(pos..).ok_or_else(|| {
        Error::Other(format!(
            "ISO BMFF box offset {pos} is out of the file bounds"
        ))
    })?)
    .map_err(|e| {
        Error::Other(format!(
            "failed to decode an ISO BMFF box at byte offset {pos}: {e}"
        ))
    })?;
    match header.box_size {
        BoxSize::U32(_) => Ok(8),
        BoxSize::U64(_) => Ok(16),
    }
}

/// LOCMAF がモデル化しない moof / traf 内の box を拒否する
///
/// draft-einarsson-moq-locmaf-02 §9 (Verbatim chunk carriage) は、LOCMAF の field model に
/// 無い構造を持つ chunk を rawBoxes で運ぶと定める。§13.2 は `sgpd` / `sbgp` / `subs` と
/// per-fragment `pssh` を持つ source に素の CMAF packaging を使う MUST を課す。この
/// publisher はどちらも持たないため、canonical な moof を組み立て直して box を黙って
/// 落とすより、起動時に英語のエラーで拒否する。
///
/// 保護された track の `senc` / `saiz` / `saio` だけは例外である。§13.2 は `senc` の
/// per-sample IV と subsample map を locmafHeader の field で運び、`saiz` / `saio` は
/// 受信側が再構成すると定めている。demux した [`SampleEncryptionInfo`] から
/// [`LocmafCenc`] を作るため、canonical な moof から落としても情報は失われない。
fn reject_unsupported_moof_boxes(moof: &MoofBox, protected: bool) -> Result<()> {
    reject_unsupported_child_boxes(&moof.unknown_boxes, CmafBoxContainer::Moof, protected)?;
    for traf in &moof.traf_boxes {
        reject_unsupported_child_boxes(&traf.unknown_boxes, CmafBoxContainer::Traf, protected)?;
    }
    Ok(())
}

/// 未知の box を検査するコンテナ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmafBoxContainer {
    /// moof 直下
    Moof,
    /// traf 直下
    Traf,
}

impl CmafBoxContainer {
    /// エラーメッセージに使う名前
    fn name(self) -> &'static str {
        match self {
            Self::Moof => "moof",
            Self::Traf => "traf",
        }
    }
}

/// コンテナ直下の未知の box を検査する
///
/// `sgpd` / `sbgp` / `subs` / `pssh` は draft-einarsson-moq-locmaf-02 §13.2 で明示的に
/// 対象外であるため名指しで拒否する。それ以外の未知の box は、LOCMAF がモデル化しない
/// ものとして従来どおり拒否する。保護された track の `senc` / `saiz` / `saio` だけは
/// CENC の per-sample 情報として取り込むため許容する。
fn reject_unsupported_child_boxes(
    unknown_boxes: &[UnknownBox],
    container: CmafBoxContainer,
    protected: bool,
) -> Result<()> {
    for unknown_box in unknown_boxes {
        let name = unknown_box.box_type.as_bytes();
        let container_name = container.name();
        if matches!(name, b"sgpd" | b"sbgp" | b"subs" | b"pssh") {
            return Err(Error::Other(format!(
                "CMAF {container_name} has a '{}' box which LOCMAF does not support; plain CMAF packaging is required for this source",
                String::from_utf8_lossy(name)
            )));
        }
        if matches!(name, b"senc" | b"saiz" | b"saio") {
            // senc / saiz / saio は traf の子としてだけ意味を持つ
            if protected && container == CmafBoxContainer::Traf {
                continue;
            }
            if container == CmafBoxContainer::Traf {
                // 平文の track の SAI を落とすと、暗号化された payload を CENC の signaling
                // なしに配信することになるため、従来どおり起動時に拒否する。
                return Err(Error::Other(
                    "CMAF chunk has CENC signaling but this publisher only supports clear samples"
                        .to_string(),
                ));
            }
            return Err(Error::Other(format!(
                "CMAF {container_name} has a '{}' box that LOCMAF does not model",
                String::from_utf8_lossy(name)
            )));
        }
        return Err(Error::Other(format!(
            "CMAF {container_name} has a '{}' box that LOCMAF does not model",
            String::from_utf8_lossy(name)
        )));
    }
    Ok(())
}

/// sample entry からカタログに載せる codec 文字列を組み立てる
///
/// - 映像: WEBCODECS-CODEC-REGISTRY §4 は VP8 の登録名を `vp8` と定める。sample entry から
///   導いた文字列は ISO BMFF の fourcc (`vp08.00.00.08`) になるため、カタログには登録名で
///   載せる。
/// - 音声: ISO BMFF の fourcc は `Opus`、登録名は `opus` であるため小文字へ正規化する。
///   `mp4a` は `codec_string::from_sample_entry` が返す `mp4a.40.2` などをそのまま使う。
fn cmaf_codec_string(kind: CmafKind, sample_entry: &SampleEntry) -> Result<String> {
    let codec = codec_string::from_sample_entry(sample_entry)
        .map_err(|e| Error::Other(format!("failed to detect the CMAF codec: {e}")))?;
    Ok(match kind {
        CmafKind::Video if codec == "vp08" || codec.starts_with("vp08.") => "vp8".to_string(),
        CmafKind::Video => codec,
        // ISO BMFF の fourcc は `Opus`、登録名は `opus` である
        CmafKind::Audio if codec.eq_ignore_ascii_case("opus") => "opus".to_string(),
        CmafKind::Audio => codec,
    })
}

/// 音声の sample entry からカタログに載せる samplerate とチャンネル数を取り出す
///
/// draft-ietf-moq-msf-02 §5.2.29 (Sampling rate) / §5.2.30 (Channel configuration) は
/// 音声トラックのカタログにこの 2 つを要求する。samplerate は sample entry の
/// `samplerate` の整数部、channelConfig の元の値は `channelcount` の 10 進表記である。
///
/// Opus は sample entry の samplerate が 48000 固定であり (Opus in ISOBMFF の
/// バインディング)、`dOps` の `OutputChannelCount` と `channelcount` が一致していなければ
/// 受信側のデコーダ設定 (OpusHead) とカタログの値が食い違う。`refs/` に Opus-in-ISOBMFF の
/// 一次資料がないため、この一致の要求は本 publisher の実装判断であり、既存の moq-sub の
/// 録画と同じ扱いに揃えている。
///
/// 保護された音声 track (`enca`) では、内側のコーデックを `sinf.frma` で示し、`dOps` は
/// `unknown_boxes` に置かれる (ISO/IEC 14496-12 8.12.1)。そのため `frma` が `Opus` の
/// `enca` は `unknown_boxes` の `dOps` を読んで同じ一致検査をする。
fn build_audio_fields(sample_entry: &SampleEntry) -> Result<(u32, u16)> {
    let samplerate = sample_entry
        .audio_sample_rate()
        .ok_or_else(|| Error::Other("CMAF audio sample entry has no sampling rate".to_string()))?;
    if samplerate == 0 {
        return Err(Error::Other(
            "CMAF audio sample entry has a sampling rate of 0".to_string(),
        ));
    }
    let channelcount = match sample_entry {
        SampleEntry::Opus(opus_box) => {
            if u16::from(opus_box.dops_box.output_channel_count) != opus_box.audio.channelcount {
                return Err(Error::Other(format!(
                    "CMAF audio sample entry 'Opus' has channelcount {} but dOps output channel count {}",
                    opus_box.audio.channelcount, opus_box.dops_box.output_channel_count
                )));
            }
            opus_box.audio.channelcount
        }
        SampleEntry::Mp4a(mp4a_box) => mp4a_box.audio.channelcount,
        SampleEntry::Enca(enca_box) => {
            // draft-einarsson-moq-locmaf-02 §13.1 / ISO/IEC 14496-12 8.12.1: 保護された
            // sample entry の内側のコーデックは `frma` が示す。`frma` が `Opus` のときだけ
            // `dOps` の出力チャンネル数と `channelcount` の一致を要求する
            if enca_box.sinf_box.frma_box.data_format == *b"Opus" {
                let dops_box = enca_dops_box(enca_box)?;
                if u16::from(dops_box.output_channel_count) != enca_box.audio.channelcount {
                    return Err(Error::Other(format!(
                        "CMAF audio sample entry 'enca' with frma 'Opus' has channelcount {} but dOps output channel count {}",
                        enca_box.audio.channelcount, dops_box.output_channel_count
                    )));
                }
            }
            enca_box.audio.channelcount
        }
        other => {
            return Err(Error::Other(format!(
                "CMAF audio sample entry is not a supported audio sample entry: {}",
                sample_entry_name(other)
            )));
        }
    };
    if channelcount == 0 {
        return Err(Error::Other(
            "CMAF audio sample entry has a channel count of 0".to_string(),
        ));
    }
    Ok((u32::from(samplerate), channelcount))
}

/// 保護された音声 sample entry (`enca`) の `unknown_boxes` から `dOps` を読む
///
/// ISO/IEC 14496-12 8.12.1: 保護された sample entry は内側のコーデックの設定 box を
/// `unknown_boxes` に持つ。`dOps` は ISO BMFF の Opus バインディングで `channelcount` と
/// 同じ値を出力チャンネル数として持つため、カタログの channelConfig の検査に使う。
fn enca_dops_box(enca_box: &EncaBox) -> Result<DopsBox> {
    let dops = enca_box
        .unknown_boxes
        .iter()
        .find(|unknown_box| unknown_box.box_type == DopsBox::TYPE)
        .ok_or_else(|| {
            Error::Other(
                "CMAF audio sample entry 'enca' with frma 'Opus' has no dOps box".to_string(),
            )
        })?;
    let bytes = dops
        .encode_to_vec()
        .map_err(|e| Error::Other(format!("failed to encode the dOps box of 'enca': {e}")))?;
    let (dops_box, _) = DopsBox::decode(&bytes)
        .map_err(|e| Error::Other(format!("failed to decode the dOps box of 'enca': {e}")))?;
    Ok(dops_box)
}

/// sample entry の種類を返す (エラーメッセージ用)
fn sample_entry_name(sample_entry: &SampleEntry) -> String {
    match sample_entry {
        SampleEntry::Avc1(_) => "avc1".to_string(),
        SampleEntry::Hev1(_) => "hev1".to_string(),
        SampleEntry::Hvc1(_) => "hvc1".to_string(),
        SampleEntry::Av01(_) => "av01".to_string(),
        SampleEntry::Vp08(_) => "vp08".to_string(),
        SampleEntry::Vp09(_) => "vp09".to_string(),
        SampleEntry::Opus(_) => "Opus".to_string(),
        SampleEntry::Mp4a(_) => "mp4a".to_string(),
        SampleEntry::Flac(_) => "fLaC".to_string(),
        SampleEntry::Encv(_) => "encv".to_string(),
        SampleEntry::Enca(_) => "enca".to_string(),
        SampleEntry::Stpp(_) => "stpp".to_string(),
        SampleEntry::Tx3g(_) => "tx3g".to_string(),
        SampleEntry::Wvtt(_) => "wvtt".to_string(),
        SampleEntry::Unknown(_) => "unknown".to_string(),
    }
}

/// moov の単一 trak から LOCMAF の再構成既定値を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §4.1 / §6: CMAF Header の moov は単一の trak を持ち、
/// 再構成には track_ID / mdhd.timescale / trex の既定値 / hdlr の handler type /
/// elst の有無を使う。保護された track (`encv` / `enca`) は `sinf` の `schm` と
/// `schi.tenc` から CENC の既定値を組み立てる (§13.1)。
///
/// 音声 track は平文の `Opus` / `mp4a` と、内側のコーデックが `Opus` / `mp4a` の保護された
/// `enca` を受け付ける。`enca` は `sinf` に `schm` と `schi.tenc` を持ち、
/// `tenc.default_is_protected` が 1 であることを要求する (§13.1)。
fn build_track_defaults(
    moov: &MoovBox,
    kind: CmafKind,
) -> Result<(LocmafTrackDefaults, SampleEntry)> {
    if moov.trak_boxes.len() != 1 {
        return Err(Error::Other(format!(
            "CMAF Header must contain exactly one trak box, found {}",
            moov.trak_boxes.len()
        )));
    }
    let trak = &moov.trak_boxes[0];
    let track_id = trak.tkhd_box.track_id;
    let handler_type = trak.mdia_box.hdlr_box.handler_type;
    if handler_type != kind.handler_type() {
        return Err(Error::Other(format!(
            "CMAF Header trak {} has handler type '{}'; only {} tracks are supported",
            track_id,
            String::from_utf8_lossy(&handler_type),
            kind.label()
        )));
    }
    let sample_entries = &trak.mdia_box.minf_box.stbl_box.stsd_box.entries;
    if sample_entries.len() != 1 {
        return Err(Error::Other(format!(
            "CMAF Header stsd box must contain exactly one sample entry for trak {track_id}, found {}",
            sample_entries.len()
        )));
    }
    let sample_entry = sample_entries[0].clone();
    validate_sample_entry(kind, track_id, &sample_entry)?;
    let tenc = build_tenc_defaults(track_id, &sample_entry)?;
    // draft-einarsson-moq-locmaf-02 §13.2: sgpd / sbgp による chunk 内の KID 変更と subs は
    // 対象外であり、素の CMAF packaging を使う MUST がある。平文の track では sgpd / sbgp
    // が CENC と無関係な sample group (roll / rap など) にも使われ、CMAF Header は init
    // segment としてそのまま運ばれるため、保護された track だけで拒否する。
    if tenc.is_some() {
        reject_unsupported_stbl_boxes(trak, track_id)?;
    }
    let mvex = moov
        .mvex_box
        .as_ref()
        .ok_or_else(|| Error::Other("CMAF Header does not contain a mvex box".to_string()))?;
    if mvex.trex_boxes.len() != 1 {
        return Err(Error::Other(format!(
            "CMAF Header mvex box must contain exactly one trex box, found {}",
            mvex.trex_boxes.len()
        )));
    }
    let trex = &mvex.trex_boxes[0];
    if trex.track_id != track_id {
        return Err(Error::Other(format!(
            "CMAF Header trex track_id {} does not match trak track_id {}",
            trex.track_id, track_id
        )));
    }
    let has_edit_list = trak
        .edts_box
        .as_ref()
        .is_some_and(|edts| edts.elst_box.is_some());
    let track_defaults = LocmafTrackDefaults {
        track_id,
        timescale: trak.mdia_box.mdhd_box.timescale.get(),
        handler_type,
        has_edit_list,
        trex: LocmafTrexDefaults {
            default_sample_description_index: trex.default_sample_description_index,
            default_sample_duration: trex.default_sample_duration,
            default_sample_size: trex.default_sample_size,
            default_sample_flags: trex.default_sample_flags.get(),
        },
        tenc,
    };
    Ok((track_defaults, sample_entry))
}

/// track 種別と sample entry の組み合わせを検査する
///
/// 映像 track は平文の sample entry と `encv` を、音声 track は平文の `Opus` / `mp4a` と
/// 内側のコーデックがその 2 つである `enca` を受け付ける。保護された音声 track の内側の
/// コーデックは `sinf.frma` が示すため (ISO/IEC 14496-12 8.12.1 / draft-ietf-moq-cmsf-02
/// §5.3)、平文の音声 track と同じ 2 つに限る。
fn validate_sample_entry(kind: CmafKind, track_id: u32, sample_entry: &SampleEntry) -> Result<()> {
    match (kind, sample_entry) {
        (CmafKind::Video, SampleEntry::Enca(_)) => Err(Error::Other(format!(
            "CMAF Header trak {track_id} uses a protected 'enca' sample entry; only 'encv' is supported for a protected video track"
        ))),
        (CmafKind::Audio, SampleEntry::Opus(_) | SampleEntry::Mp4a(_)) => Ok(()),
        (CmafKind::Audio, SampleEntry::Enca(enca_box)) => {
            let data_format = enca_box.sinf_box.frma_box.data_format;
            if data_format == *b"Opus" || data_format == *b"mp4a" {
                Ok(())
            } else {
                Err(Error::Other(format!(
                    "CMAF Header trak {track_id} uses an 'enca' sample entry whose frma is '{}'; expected 'Opus' or 'mp4a'",
                    String::from_utf8_lossy(&data_format)
                )))
            }
        }
        (CmafKind::Audio, other) => Err(Error::Other(format!(
            "CMAF Header trak {track_id} uses an unsupported audio sample entry '{}'; expected 'Opus' or 'mp4a'",
            sample_entry_name(other)
        ))),
        (CmafKind::Video, _) => Ok(()),
    }
}

/// stbl 内の LOCMAF が扱わない CENC の box を拒否する
///
/// draft-einarsson-moq-locmaf-02 §13.2 は `sgpd` / `sbgp` による KID の変更と `subs` を
/// 対象外とし、素の CMAF packaging を使う MUST を課す。
fn reject_unsupported_stbl_boxes(trak: &TrakBox, track_id: u32) -> Result<()> {
    for unknown_box in &trak.mdia_box.minf_box.stbl_box.unknown_boxes {
        let name = unknown_box.box_type.as_bytes();
        if matches!(name, b"sgpd" | b"sbgp" | b"subs") {
            return Err(Error::Other(format!(
                "CMAF Header trak {track_id} has a '{}' box in stbl which LOCMAF does not support; plain CMAF packaging is required for this source",
                String::from_utf8_lossy(name)
            )));
        }
    }
    Ok(())
}

/// 保護された sample entry の `sinf` から CENC の既定値を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §13.1 / §13.2: 保護スキームは `tenc.default_isProtected = 1`
/// と `schm.scheme_type` で示し、どちらも CMAF Header に置く。`tenc` は CMAF Header に
/// そのまま入り、per-sample の情報だけを locmafHeader で運ぶ。平文の sample entry は
/// `None` を返し、平文の track の挙動を変えない。
///
/// `encv` と `enca` は同じ構造の `sinf` を持つため、track 種別によらず同じ写像を使う。
fn build_tenc_defaults(
    track_id: u32,
    sample_entry: &SampleEntry,
) -> Result<Option<LocmafTencDefaults>> {
    let (sinf_box, entry_name) = match sample_entry {
        SampleEntry::Encv(encv_box) => (&encv_box.sinf_box, "encv"),
        SampleEntry::Enca(enca_box) => (&enca_box.sinf_box, "enca"),
        _ => return Ok(None),
    };
    let schm_box = sinf_box.schm_box.as_ref().ok_or_else(|| {
        Error::Other(format!(
            "CMAF Header trak {track_id} uses an '{entry_name}' sample entry without a schm box"
        ))
    })?;
    let tenc_box = sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .ok_or_else(|| {
            Error::Other(format!(
                "CMAF Header trak {track_id} uses an '{entry_name}' sample entry without a tenc box"
            ))
        })?;
    // `TencBox` のデコードは 0 / 1 以外を拒否するが、手組みの値もここで弾く
    if tenc_box.default_is_protected != 1 {
        return Err(Error::Other(format!(
            "CMAF Header trak {track_id} uses an '{entry_name}' sample entry whose tenc default_is_protected is 0"
        )));
    }
    // `TencBox` のデコードは 0 / 8 / 16 以外を拒否するが、手組みの値もここで弾く
    if !matches!(tenc_box.default_per_sample_iv_size, 0 | 8 | 16) {
        return Err(Error::Other(format!(
            "CMAF Header trak {track_id} has an unsupported tenc default_per_sample_iv_size {}; expected 0, 8, or 16",
            tenc_box.default_per_sample_iv_size
        )));
    }
    // draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme) が許容するのは cenc / cbcs だけである。
    // cbc1 / cens はカタログで通知できないため、配信する前に拒否する。
    if schm_box.scheme_type != *b"cenc" && schm_box.scheme_type != *b"cbcs" {
        return Err(Error::Other(format!(
            "CMAF Header trak {track_id} uses an unsupported protection scheme '{}'; expected 'cenc' or 'cbcs'",
            String::from_utf8_lossy(&schm_box.scheme_type)
        )));
    }
    // draft-einarsson-moq-locmaf-02 §13.1: cbcs は constant IV と pattern を CMAF Header に
    // 置き、senc に per-sample IV は現れない (per_sample_IV_size は 0)。cenc は per-sample
    // IV を毎 chunk 運び、constant IV を使わない。この組み合わせが崩れた入力は、カタログの
    // scheme と locmafHeader の field が食い違うため拒否する。
    if schm_box.scheme_type == *b"cbcs" && tenc_box.default_per_sample_iv_size != 0 {
        return Err(Error::Other(format!(
            "CMAF Header trak {track_id} uses the cbcs scheme with per-sample IVs; cbcs requires a constant IV"
        )));
    }
    if schm_box.scheme_type == *b"cenc" && tenc_box.default_per_sample_iv_size == 0 {
        return Err(Error::Other(format!(
            "CMAF Header trak {track_id} uses the cenc scheme without per-sample IVs; cenc requires a per-sample IV"
        )));
    }
    Ok(Some(LocmafTencDefaults {
        default_is_protected: true,
        default_per_sample_iv_size: tenc_box.default_per_sample_iv_size,
        // constant IV を使わない track では None であり、空のベクタに正規化する (§13.1)
        default_constant_iv: tenc_box.default_constant_iv.clone().unwrap_or_default(),
        default_kid: tenc_box.default_kid,
        scheme_type: schm_box.scheme_type,
        // tenc version 0 は pattern を持たないため 0 に正規化する
        default_crypt_byte_block: tenc_box
            .default_crypt_byte_block
            .map(|value| value.get())
            .unwrap_or(0),
        default_skip_byte_block: tenc_box
            .default_skip_byte_block
            .map(|value| value.get())
            .unwrap_or(0),
    }))
}

/// moof から Object に載せる chunk メタデータを取り出す
///
/// draft-einarsson-moq-locmaf-02 §15.1: sequence number は mfhd、sample_description_index は
/// tfhd の値 (無ければ trex の既定値)、sample_flags は trun の first_sample_flags
/// (その run の先頭 sample のみ) → trun の per-sample flags → tfhd の既定値 →
/// trex の既定値の順に解決する。
fn resolve_moof_metadata(
    moof: &MoofBox,
    track_id: u32,
    trex: &LocmafTrexDefaults,
) -> Result<(u32, u32, Vec<u32>)> {
    if moof.traf_boxes.len() != 1 {
        return Err(Error::Other(format!(
            "CMAF moof box must contain exactly one traf box, found {}",
            moof.traf_boxes.len()
        )));
    }
    let traf = &moof.traf_boxes[0];
    if traf.tfhd_box.track_id != track_id {
        return Err(Error::Other(format!(
            "CMAF moof box is for track_id {}, expected {track_id}",
            traf.tfhd_box.track_id
        )));
    }
    let sample_description_index = traf
        .tfhd_box
        .sample_description_index
        .unwrap_or(trex.default_sample_description_index);
    let default_flags = traf
        .tfhd_box
        .default_sample_flags
        .map(SampleFlags::get)
        .unwrap_or(trex.default_sample_flags);
    let mut sample_flags = Vec::new();
    for trun in &traf.trun_boxes {
        match &trun.samples {
            TrunSamples::CountOnly(count) => {
                for index in 0..*count {
                    let flags = if index == 0 {
                        trun.first_sample_flags
                            .map(SampleFlags::get)
                            .unwrap_or(default_flags)
                    } else {
                        default_flags
                    };
                    sample_flags.push(flags);
                }
            }
            TrunSamples::PerSample(samples) => {
                for (index, sample) in samples.iter().enumerate() {
                    let flags = match (index == 0, trun.first_sample_flags, sample.flags) {
                        (true, Some(first), _) => first.get(),
                        (_, _, Some(flags)) => flags.get(),
                        _ => default_flags,
                    };
                    sample_flags.push(flags);
                }
            }
        }
    }
    Ok((
        moof.mfhd_box.sequence_number,
        sample_description_index,
        sample_flags,
    ))
}

/// subsample map の合計が sample size と一致することを検証する
///
/// draft-einarsson-moq-locmaf-02 §15.8: subsample map の clear + protected の合計は
/// その sample の size と一致する。`LocmafChunk` の検証 (validate_chunk) と同じ規則を
/// 起動時にも適用し、配信を始めてから落ちないようにする。
fn validate_subsample_totals(cenc: &Option<LocmafCenc>, sample_sizes: &[u32]) -> Result<()> {
    let Some(cenc) = cenc else {
        return Ok(());
    };
    let Some(map) = cenc.subsample_map.as_ref() else {
        return Ok(());
    };
    let mut clear_index = 0;
    let mut protected_index = 0;
    for (index, sample_size) in sample_sizes.iter().enumerate() {
        let count = usize::from(*map.counts.get(index).ok_or_else(|| {
            Error::Other("CMAF subsample map has fewer entries than samples".to_string())
        })?);
        let mut total = 0u64;
        for _ in 0..count {
            let clear = *map.bytes_of_clear_data.get(clear_index).ok_or_else(|| {
                Error::Other("CMAF subsample map is shorter than its counts".to_string())
            })?;
            let protected = *map
                .bytes_of_protected_data
                .get(protected_index)
                .ok_or_else(|| {
                    Error::Other("CMAF subsample map is shorter than its counts".to_string())
                })?;
            total = total
                .checked_add(u64::from(clear))
                .and_then(|value| value.checked_add(u64::from(protected)))
                .ok_or_else(|| Error::Other("CMAF subsample sizes are out of range".to_string()))?;
            clear_index += 1;
            protected_index += 1;
        }
        // draft-einarsson-moq-locmaf-02 §15.8: saiz の aux_size は 255 を超えられない
        let aux_size =
            u32::from(cenc.per_sample_iv_size) + 2 + 6 * u32::try_from(count).unwrap_or(u32::MAX);
        if aux_size > 255 {
            return Err(Error::Other(format!(
                "CMAF subsample count {count} of sample {index} makes an auxiliary sample information size of {aux_size}, which exceeds 255"
            )));
        }
        if count > 0 && total != u64::from(*sample_size) {
            return Err(Error::Other(format!(
                "CMAF subsample sizes of sample {index} sum to {total} but the sample size is {sample_size}"
            )));
        }
    }
    Ok(())
}

/// demux した per-sample の暗号化情報から chunk の CENC 情報を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §13.1 / §15.8: LOCMAF はスキームに依存せず、
/// per-sample IV と subsample map を locmafHeader の field で運ぶ。tenc には subsample
/// 暗号化の有無を示すフィールドが無いため、`senc` の subsample の有無で決める。
///
/// `LocmafChunk::cenc` は次の 3 状態を取る。
/// - per-sample IV あり: IV と (あれば) subsample map を持つ
/// - per-sample IV なしで subsample あり: `per_sample_iv_size = 0` と subsample map を持つ
/// - per-sample IV なしで subsample もなし: `None` (tenc の既定値と同じで冗長なため)
///
/// `kid` / `constant_iv` が `Some` の sample は、`seig` sample group で実効値が tenc の
/// 既定値と異なることを表す。sample group は §13.2 の対象外であるため拒否する。
fn build_chunk_cenc(
    samples: &[SampleEncryptionInfo],
    tenc: &LocmafTencDefaults,
) -> Result<Option<LocmafCenc>> {
    let per_sample_iv_size = tenc.default_per_sample_iv_size;
    let mut initialization_vectors = Vec::new();
    let mut counts = Vec::new();
    let mut bytes_of_clear_data = Vec::new();
    let mut bytes_of_protected_data = Vec::new();
    let mut has_subsample = false;
    for sample in samples {
        if sample.kid.is_some() || sample.constant_iv.is_some() {
            return Err(Error::Other(
                "CMAF chunk changes the KID or constant IV within the fragment; plain CMAF packaging is required for this source"
                    .to_string(),
            ));
        }
        if sample.iv.len() != usize::from(per_sample_iv_size) {
            return Err(Error::Other(format!(
                "CMAF sample IV size {} does not match tenc default_per_sample_iv_size {per_sample_iv_size}",
                sample.iv.len()
            )));
        }
        initialization_vectors.extend_from_slice(&sample.iv);
        let count = u16::try_from(sample.subsamples.len())
            .map_err(|_| Error::Other("CMAF sample has too many subsamples".to_string()))?;
        counts.push(count);
        for subsample in &sample.subsamples {
            bytes_of_clear_data.push(subsample.bytes_of_clear_data);
            bytes_of_protected_data.push(subsample.bytes_of_protected_data);
        }
        has_subsample |= count > 0;
    }
    if per_sample_iv_size == 0 && !has_subsample {
        // tenc の既定 IV サイズも 0 であり、明示的な上書きは情報を持たない。
        // validate_chunk はこの状態を冗長な上書きとして拒否するため None に正規化する。
        return Ok(None);
    }
    let subsample_map = has_subsample.then_some(LocmafSubsampleMap {
        counts,
        bytes_of_clear_data,
        bytes_of_protected_data,
    });
    Ok(Some(LocmafCenc {
        per_sample_iv_size,
        initialization_vectors,
        subsample_map,
    }))
}

/// 走査した chunk から [`LocmafChunk`] を組み立てる
///
/// draft-einarsson-moq-locmaf-02 §15.1: BMDT は先頭 sample の decode timestamp、
/// mdat payload は sample のデータをチャンク順に連結したものである。
fn build_locmaf_chunk(plan: &CmafChunkPlan, data: &[u8], loop_offset: u64) -> Result<LocmafChunk> {
    let mut mdat_payload = Vec::new();
    for sample in &plan.samples {
        mdat_payload.extend_from_slice(data.get(sample.data_range.clone()).ok_or_else(|| {
            Error::Other("CMAF sample data range is out of the file bounds".to_string())
        })?);
    }
    Ok(LocmafChunk {
        sample_count: u32::try_from(plan.samples.len())
            .map_err(|_| Error::Other("CMAF chunk has too many samples".to_string()))?,
        // 周回を重ねた分だけ BMDT を進める。進めないと同じ group の BMDT が毎周
        // 巻き戻り、CMAF の decode timeline が不連続になる。
        base_media_decode_time: plan
            .base_media_decode_time()
            .checked_add(loop_offset)
            .ok_or_else(|| {
                Error::Other("CMAF base media decode time is out of range".to_string())
            })?,
        sequence_number: plan.sequence_number,
        sample_description_index: plan.sample_description_index,
        sample_durations: plan.samples.iter().map(|sample| sample.duration).collect(),
        sample_sizes: plan.samples.iter().map(|sample| sample.size).collect(),
        sample_flags: plan.samples.iter().map(|sample| sample.flags).collect(),
        composition_time_offsets: plan
            .samples
            .iter()
            .map(|sample| sample.composition_time_offset)
            .collect(),
        cenc: plan.cenc.clone(),
        gen_boxes: plan.gen_boxes.clone(),
        mdat_payload: mdat_payload.into(),
    })
}

/// top-level box の位置
struct TopLevelBox {
    /// box の種別
    box_type: BoxType,
    /// box 全体の先頭 (size フィールドの位置)
    start: usize,
    /// box 全体の終端 (排他的)
    end: usize,
    /// 32 bit の size フィールドでサイズを表しているか
    ///
    /// LOCMAF の genBox は 32 bit の実サイズを持つ box だけを運べる (§8.3)。
    compact_size: bool,
}

/// ファイル先頭から `pos` にある top-level box を読む
fn next_top_level_box(data: &[u8], pos: usize) -> Result<Option<TopLevelBox>> {
    if pos == data.len() {
        return Ok(None);
    }
    if pos > data.len() {
        return Err(Error::Other(format!(
            "ISO BMFF box offset {pos} is out of the file bounds"
        )));
    }
    let (header, _) = BoxHeader::decode(&data[pos..]).map_err(|e| {
        Error::Other(format!(
            "failed to decode an ISO BMFF box at byte offset {pos}: {e}"
        ))
    })?;
    let (size, compact_size) = match header.box_size {
        // size 0 はファイル末尾までの box を表す
        BoxSize::U32(0) => (data.len() - pos, false),
        BoxSize::U32(size) => (size as usize, true),
        BoxSize::U64(0) => {
            // size=1 + largesize=0 は box の長さが 0 になり、走査が進まなくなる
            return Err(Error::Other(format!(
                "ISO BMFF box at byte offset {pos} uses size=1 with largesize=0"
            )));
        }
        BoxSize::U64(size) => (
            usize::try_from(size)
                .map_err(|_| Error::Other("ISO BMFF box size is out of range".to_string()))?,
            false,
        ),
    };
    let end = pos
        .checked_add(size)
        .filter(|end| *end <= data.len())
        .ok_or_else(|| {
            Error::Other(format!(
                "ISO BMFF box at byte offset {pos} extends past the end of the file"
            ))
        })?;
    Ok(Some(TopLevelBox {
        box_type: header.box_type,
        start: pos,
        end,
        compact_size,
    }))
}

/// top-level box を genBox に変換する
///
/// draft-einarsson-moq-locmaf-02 §8.1: payload は 8 バイトの ISO box header を除いた内容で、
/// uuid box の 16 バイト usertype は payload の先頭に含める。
fn gen_box(data: &[u8], top: &TopLevelBox) -> Result<LocmafGenBox> {
    if !top.compact_size {
        return Err(Error::Other(format!(
            "ISO BMFF box '{}' at byte offset {} cannot be carried as a LOCMAF genBox because it uses a size escape",
            String::from_utf8_lossy(top.box_type.as_bytes()),
            top.start
        )));
    }
    // 8 バイトの box header (size + box_name) を除いた内容。uuid の usertype は payload に含む
    let payload = data
        .get(top.start + 8..top.end)
        .ok_or_else(|| Error::Other("ISO BMFF box is out of the file bounds".to_string()))?;
    let box_name = match top.box_type {
        BoxType::Normal(name) => name,
        // UUID の usertype は payload の先頭 16 バイトに入るため、FourCC は 'uuid' にする
        BoxType::Uuid(_) => *b"uuid",
    };
    Ok(LocmafGenBox::new(box_name, payload.to_vec()))
}

/// fMP4 ファイルの 1 track を読み出すリーダー
///
/// ファイル全体をメモリに読み込んで走査し、CMAF segment と chunk を実時間で供給する。
/// 末尾に達したら先頭へ戻って周回し、タイムスタンプを 1 周分ずつ加算する。
/// 走査とペーシングは track 種別に依存しないため、種別ごとの薄いリーダー
/// ([`CmafVideoReader`] / [`CmafAudioReader`]) がこの値を包んで使う。
struct CmafReader {
    /// ファイル全体 (走査結果の範囲はこのバッファを指す)
    data: Vec<u8>,
    /// 走査結果
    scanned: ScannedCmaf,
    /// 次に送る segment の index
    next_segment: usize,
    /// 現在の segment で次に送る chunk の index
    next_chunk: usize,
    /// 周回を重ねた分のタイムスタンプ加算値
    loop_offset: u64,
    /// 現在の周回のペーシング基準時刻
    loop_start: Instant,
}

impl CmafReader {
    /// fMP4 ファイルを読み込んで CMAF Header / segment / chunk を検証する
    ///
    /// ファイル全体をメモリに読み込んで走査する。カタログを送る前に init segment と
    /// 最大ビットレートを確定する必要があるため、先にファイル全体を走査してから chunk を流す。
    ///
    /// # Errors
    ///
    /// - ファイルを読めない
    /// - 入力が [`scan_with_drm`] の前提を満たさない
    fn open<P: AsRef<Path>>(path: P, kind: CmafKind, drm: DrmOptions<'_>) -> Result<Self> {
        let path = path.as_ref();
        let data = std::fs::read(path).map_err(|e| {
            Error::Other(format!(
                "failed to read CMAF file '{}': {e}",
                path.display()
            ))
        })?;
        Self::from_bytes(data, kind, drm)
            .map_err(|e| Error::Other(format!("CMAF file '{}': {e}", path.display())))
    }

    /// ファイル全体のバイト列からリーダーを作る
    ///
    /// ファイルの読み込みと走査を分け、I/O を持たないテストから直接呼べるようにする。
    fn from_bytes(data: Vec<u8>, kind: CmafKind, drm: DrmOptions<'_>) -> Result<Self> {
        let scanned = scan_with_drm(&data, kind, drm)?;
        let chunk_count: usize = scanned
            .segments
            .iter()
            .map(|segment| segment.chunks.len())
            .sum();
        match scanned.info() {
            CmafTrackInfo::Video(info) => tracing::info!(
                "CMAF video track loaded: codec={} size={}x{} bitrate={}kbps segments={} chunks={}",
                info.codec,
                info.width,
                info.height,
                info.bitrate_kbps,
                scanned.segments.len(),
                chunk_count,
            ),
            CmafTrackInfo::Audio(info) => tracing::info!(
                "CMAF audio track loaded: codec={} samplerate={} channels={} bitrate={}kbps segments={} chunks={}",
                info.codec,
                info.samplerate,
                info.channel_count,
                info.bitrate_kbps,
                scanned.segments.len(),
                chunk_count,
            ),
        }
        Ok(Self {
            data,
            scanned,
            next_segment: 0,
            next_chunk: 0,
            loop_offset: 0,
            loop_start: Instant::now(),
        })
    }

    /// CMAF Header (ftyp + moov) を返す
    fn init_segment(&self) -> &[u8] {
        self.scanned.init_segment()
    }

    /// 再構成の既定値を返す
    fn track_defaults(&self) -> &LocmafTrackDefaults {
        self.scanned.track_defaults()
    }

    /// カタログ root に載せる Content Protection を返す
    fn content_protections(&self) -> &[CmsfContentProtection] {
        self.scanned.content_protections()
    }

    /// カタログの track に載せる `contentProtectionRefIDs` を返す
    fn content_protection_ref_ids(&self) -> Option<&[String]> {
        self.scanned.content_protection_ref_ids()
    }

    /// 保護されていない track に DRM オプションが指定されたかを返す
    fn drm_options_were_ignored(&self) -> bool {
        self.scanned.ignored_drm_options
    }

    /// 最初の sample の decode timestamp を返す
    ///
    /// 映像と音声を別ファイルで受け取るときに、2 つの時間原点の差を測るために使う。
    fn first_timestamp(&self) -> u64 {
        self.scanned.first_timestamp()
    }

    /// トラックの timescale を返す
    fn timescale(&self) -> u32 {
        self.scanned.timescale()
    }

    /// ペーシングの起点を現在時刻にする
    ///
    /// ペーシングの起点はスレッド開始時刻にする (カタログ送信などで open から時間が
    /// 経過していても、開始直後に追い上げ送信しないようにするため)。
    fn begin_pacing(&mut self) {
        self.loop_start = Instant::now();
    }

    /// 次の chunk を実時間ペーシングで返す
    ///
    /// 停止要求を受けた場合は `Ok(None)` を返す。末尾に達したら 1 周分のメディア尺が
    /// 経過するまで待ってから先頭に戻り、タイムスタンプを 1 周分ずつ加算する。
    fn next_input_paced(&mut self, stop: &AtomicBool) -> Result<Option<LocmafInput>> {
        loop {
            if self.next_segment >= self.scanned.segments.len() {
                // 1 周分のメディア尺が経過するまで待ってから次の周回へ入る。待たずに
                // 再開すると、周回ごとに最終 chunk の尺だけ実時間より速く進んでしまう
                let loop_end = self.pacing_deadline(self.scanned.loop_duration)?;
                let now = Instant::now();
                if loop_end > now {
                    if crate::fake_capture::sleep_interruptibly(stop, loop_end - now) {
                        return Ok(None);
                    }
                    // ペーシングの基準を 1 周分だけ進め、周回をまたいでも平均速度を保つ
                    self.loop_start = loop_end;
                } else {
                    // 送信が遅れて周回の終端を過ぎている場合は、追い上げ送信を避けるため
                    // 基準を現在時刻に戻す
                    self.loop_start = now;
                }
                self.loop_offset = self
                    .loop_offset
                    .checked_add(self.scanned.loop_duration)
                    .ok_or_else(|| Error::Other("CMAF loop offset is out of range".to_string()))?;
                self.next_segment = 0;
                self.next_chunk = 0;
                continue;
            }

            let chunk_count = self.scanned.segments[self.next_segment].chunks.len();
            // メディア時刻は最初の sample を 0 とした相対値にする。CMAF の BMDT は
            // 0 から始まらないことがあるため、先頭 sample からの経過時間でペーシングする
            let plan = &self.scanned.segments[self.next_segment].chunks[self.next_chunk];
            let relative = self.relative_media_time(plan)?;
            let deadline = self.pacing_deadline(relative)?;
            let now = Instant::now();
            if deadline > now && crate::fake_capture::sleep_interruptibly(stop, deadline - now) {
                return Ok(None);
            }

            let starts_group = self.next_chunk == 0;
            let input = if plan.raw_boxes {
                LocmafInput::RawBoxes {
                    boxes: plan.raw_boxes_bytes(&self.data, self.loop_offset)?,
                    starts_group,
                }
            } else {
                LocmafInput::Chunk {
                    chunk: Box::new(build_locmaf_chunk(plan, &self.data, self.loop_offset)?),
                    starts_group,
                }
            };
            self.next_chunk += 1;
            if self.next_chunk >= chunk_count {
                self.next_segment += 1;
                self.next_chunk = 0;
            }
            return Ok(Some(input));
        }
    }

    /// ペーシングに使うメディア時刻 (先頭 sample からの相対値) を返す
    ///
    /// 周回分の `loop_offset` は含めない。`loop_start` が周回ごとに 1 周分進むため、
    /// ここで加算すると周回を重ねるほど待ち時間が累積する。
    fn relative_media_time(&self, plan: &CmafChunkPlan) -> Result<u64> {
        plan.base_media_decode_time()
            .checked_sub(self.scanned.first_timestamp)
            .ok_or_else(|| Error::Other("CMAF media timestamp is out of range".to_string()))
    }

    /// メディア時刻に対応するペーシング期限を返す
    fn pacing_deadline(&self, media_time: u64) -> Result<Instant> {
        let micros =
            u128::from(media_time) * 1_000_000 / u128::from(self.scanned.track_defaults.timescale);
        let offset = Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX));
        self.loop_start
            .checked_add(offset)
            .ok_or_else(|| Error::Other("CMAF pacing deadline is out of range".to_string()))
    }
}

/// fMP4 ファイルの映像トラックを読み出すリーダー
///
/// `--input-cmaf` の入力を LOCMAF の Object として供給する。走査とペーシングは
/// [`CmafReader`] が担い、この型は映像トラックのカタログ情報と供給先の型を提供する。
pub(crate) struct CmafVideoReader {
    /// 走査とペーシングの本体
    reader: CmafReader,
}

impl CmafVideoReader {
    /// fMP4 ファイルを読み込んで CMAF Header / segment / chunk を検証する
    ///
    /// `drm` は保護された track をカタログへ載せるための設定である。
    ///
    /// # Errors
    ///
    /// - ファイルを読めない
    /// - 入力が [`scan_with_drm`] の前提を満たさない
    pub(crate) fn open<P: AsRef<Path>>(path: P, drm: DrmOptions<'_>) -> Result<Self> {
        Ok(Self {
            reader: CmafReader::open(path, CmafKind::Video, drm)?,
        })
    }

    /// ファイル全体のバイト列からリーダーを作る
    ///
    /// ファイルの読み込みと走査を分け、I/O を持たないテストから直接呼べるようにする。
    #[cfg(test)]
    fn from_bytes(data: Vec<u8>) -> Result<Self> {
        Ok(Self {
            reader: CmafReader::from_bytes(data, CmafKind::Video, DrmOptions::default())?,
        })
    }

    /// カタログに載せる映像トラック情報を返す
    pub(crate) fn info(&self) -> &CmafVideoInfo {
        // 走査は映像トラックとして行うため、他の種別にはならない
        self.reader
            .scanned
            .info()
            .video()
            .expect("a video CMAF reader always holds video track info")
    }

    /// CMAF Header (ftyp + moov) を返す
    pub(crate) fn init_segment(&self) -> &[u8] {
        self.reader.init_segment()
    }

    /// 再構成の既定値を返す
    pub(crate) fn track_defaults(&self) -> &LocmafTrackDefaults {
        self.reader.track_defaults()
    }

    /// カタログ root に載せる Content Protection を返す
    pub(crate) fn content_protections(&self) -> &[CmsfContentProtection] {
        self.reader.content_protections()
    }

    /// 保護されていない track に DRM オプションが指定されたかを返す
    pub(crate) fn drm_options_were_ignored(&self) -> bool {
        self.reader.drm_options_were_ignored()
    }

    /// カタログの track に載せる `contentProtectionRefIDs` を返す
    pub(crate) fn content_protection_ref_ids(&self) -> Option<&[String]> {
        self.reader.content_protection_ref_ids()
    }

    /// 最初の sample の decode timestamp を返す
    pub(crate) fn first_timestamp(&self) -> u64 {
        self.reader.first_timestamp()
    }

    /// トラックの timescale を返す
    pub(crate) fn timescale(&self) -> u32 {
        self.reader.timescale()
    }

    /// 実時間ペーシングで chunk を供給する専用スレッドを開始する
    ///
    /// 戻り値を drop すると停止要求を出してスレッドを join する。
    pub(crate) fn start(self, sender: mpsc::Sender<VideoInput>) -> Result<super::mp4::ReaderGuard> {
        let mut reader = self.reader;
        reader.begin_pacing();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("cmaf-video-reader".to_string())
            .spawn(move || run_video_reader(reader, stop_thread, sender))
            .map_err(|e| Error::Other(format!("failed to spawn CMAF reader thread: {e}")))?;
        Ok(super::mp4::ReaderGuard::new(stop, handle))
    }
}

/// fMP4 ファイルの音声トラックを読み出すリーダー
///
/// `--input-cmaf-audio` の入力を LOCMAF の Object として供給する。走査とペーシングは
/// [`CmafReader`] が担い、この型は音声トラックのカタログ情報と供給先の型を提供する。
pub(crate) struct CmafAudioReader {
    /// 走査とペーシングの本体
    reader: CmafReader,
}

impl CmafAudioReader {
    /// fMP4 ファイルを読み込んで CMAF Header / segment / chunk を検証する
    ///
    /// `drm` は保護された track をカタログへ載せるための設定である。
    ///
    /// # Errors
    ///
    /// - ファイルを読めない
    /// - 入力が [`scan_with_drm`] の前提を満たさない
    pub(crate) fn open<P: AsRef<Path>>(path: P, drm: DrmOptions<'_>) -> Result<Self> {
        Ok(Self {
            reader: CmafReader::open(path, CmafKind::Audio, drm)?,
        })
    }

    /// ファイル全体のバイト列からリーダーを作る
    ///
    /// ファイルの読み込みと走査を分け、I/O を持たないテストから直接呼べるようにする。
    #[cfg(test)]
    fn from_bytes(data: Vec<u8>, drm: DrmOptions<'_>) -> Result<Self> {
        Ok(Self {
            reader: CmafReader::from_bytes(data, CmafKind::Audio, drm)?,
        })
    }

    /// 保護されていない track に DRM オプションが指定されたかを返す
    pub(crate) fn drm_options_were_ignored(&self) -> bool {
        self.reader.drm_options_were_ignored()
    }

    /// カタログ root に載せる Content Protection を返す
    pub(crate) fn content_protections(&self) -> &[CmsfContentProtection] {
        self.reader.content_protections()
    }

    /// カタログの track に載せる `contentProtectionRefIDs` を返す
    pub(crate) fn content_protection_ref_ids(&self) -> Option<&[String]> {
        self.reader.content_protection_ref_ids()
    }

    /// カタログに載せる音声トラック情報を返す
    pub(crate) fn info(&self) -> &CmafAudioInfo {
        // 走査は音声トラックとして行うため、他の種別にはならない
        self.reader
            .scanned
            .info()
            .audio()
            .expect("an audio CMAF reader always holds audio track info")
    }

    /// CMAF Header (ftyp + moov) を返す
    pub(crate) fn init_segment(&self) -> &[u8] {
        self.reader.init_segment()
    }

    /// 再構成の既定値を返す
    pub(crate) fn track_defaults(&self) -> &LocmafTrackDefaults {
        self.reader.track_defaults()
    }

    /// 最初の sample の decode timestamp を返す
    pub(crate) fn first_timestamp(&self) -> u64 {
        self.reader.first_timestamp()
    }

    /// トラックの timescale を返す
    pub(crate) fn timescale(&self) -> u32 {
        self.reader.timescale()
    }

    /// 実時間ペーシングで chunk を供給する専用スレッドを開始する
    ///
    /// 戻り値を drop すると停止要求を出してスレッドを join する。
    pub(crate) fn start(self, sender: mpsc::Sender<AudioInput>) -> Result<super::mp4::ReaderGuard> {
        let mut reader = self.reader;
        reader.begin_pacing();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("cmaf-audio-reader".to_string())
            .spawn(move || run_audio_reader(reader, stop_thread, sender))
            .map_err(|e| Error::Other(format!("failed to spawn CMAF reader thread: {e}")))?;
        Ok(super::mp4::ReaderGuard::new(stop, handle))
    }
}

/// 映像リーダースレッドの本体
fn run_video_reader(
    mut reader: CmafReader,
    stop: Arc<AtomicBool>,
    sender: mpsc::Sender<VideoInput>,
) -> Result<()> {
    loop {
        match reader.next_input_paced(&stop) {
            Ok(Some(input)) => {
                if !send_with_backpressure(&sender, &stop, VideoInput::Locmaf(input)) {
                    return Ok(());
                }
            }
            // 停止要求
            Ok(None) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// 音声リーダースレッドの本体
fn run_audio_reader(
    mut reader: CmafReader,
    stop: Arc<AtomicBool>,
    sender: mpsc::Sender<AudioInput>,
) -> Result<()> {
    loop {
        match reader.next_input_paced(&stop) {
            Ok(Some(input)) => {
                if !send_with_backpressure(&sender, &stop, AudioInput::Locmaf(input)) {
                    return Ok(());
                }
            }
            // 停止要求
            Ok(None) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use shiguredo_moqt::locmaf::{LocmafGroupState, LocmafHeaderKind, LocmafObject};
    use shiguredo_moqt::msf::CmsfScheme;
    use shiguredo_mp4::Encode;
    use shiguredo_mp4::bitstream::aac::{
        AudioObjectType, AudioSpecificConfig, ChannelConfiguration, Mp4aSampleEntryConfig,
        SamplingFrequency, build_mp4a_box,
    };
    use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};
    use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
    use shiguredo_mp4::boxes::{
        AudioSampleEntryFields, DopsBox, EdtsBox, ElstBox, ElstEntry, EncaBox, EncvBox, FrmaBox,
        MfhdBox, PsshBox, SchiBox, SchmBox, SinfBox, Subsample, TencBox, TfhdBox, TrafBox, TrunBox,
        TrunSample, TrunSamples, UnknownBox, VisualSampleEntryFields, Vp08Box, VpccBox,
    };
    use shiguredo_mp4::mux::{
        EditList, Fmp4SegmentMuxer, Sample, SegmentMuxerOptions, TrackMetadata,
    };
    use shiguredo_mp4::{FixedPointNumber, SampleFlags, TrackKind, Uint};

    use super::*;

    use crate::cli::DrmSystem;

    use base64ct::{Base64, Encoding};

    /// 既定の DRM 設定 (DRM オプション未指定) で走査する
    ///
    /// 平文の track と、pssh を持つ保護 track の走査結果は DRM オプションの有無で変えない。
    /// DRM オプションを使う経路は `drm` モジュールの単体テストで固定する。
    fn scan(data: &[u8], kind: CmafKind) -> Result<ScannedCmaf> {
        scan_with_drm(data, kind, DrmOptions::default())
    }

    /// テストで使うタイムスケール (90 kHz)
    const TIMESCALE: u32 = 90_000;

    /// テストで使う 1 sample の尺 (30 fps)
    const SAMPLE_DURATION: u32 = 3_000;

    /// テストで使う音声のタイムスケール (48 kHz)
    const AUDIO_TIMESCALE: u32 = 48_000;

    /// テストで使う音声の 1 sample の尺 (Opus の 20 ms)
    const AUDIO_SAMPLE_DURATION: u32 = 960;

    /// shiguredo_mp4 のテストデータ (`tests/testdata/h264-sps-pps-annexb.bin`) の SPS
    const H264_SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00,
        0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/h264-sps-pps-annexb.bin`) の PPS
    const H264_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

    /// テストで使う Widevine の system ID
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID) Table 12 の値である。
    const WIDEVINE_SYSTEM_ID: [u8; 16] = [
        0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21,
        0xed,
    ];

    /// テストで使う PlayReady の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
    const PLAYREADY_SYSTEM_ID: [u8; 16] = [
        0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f,
        0x95,
    ];

    /// テストで使う FairPlay の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
    const FAIRPLAY_SYSTEM_ID: [u8; 16] = [
        0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c,
        0xa2,
    ];

    /// テストで使う既定の KID
    const TEST_KID: [u8; 16] = [0x11; 16];

    /// テスト用の H.264 サンプルエントリーを構築する
    fn build_test_sample_entry() -> SampleEntry {
        let entry = build_avc1_box(
            &[H264_SPS.to_vec()],
            &[H264_PPS.to_vec()],
            &H264SampleEntryConfig {
                length_size: LengthSize::from_length_size_minus_one(3)
                    .expect("length_size は有効な値であること"),
            },
        )
        .expect("H.264 サンプルエントリーを構築できること");
        SampleEntry::Avc1(entry)
    }

    /// テスト用の VP8 の sample entry を構築する
    fn build_test_vp08_entry() -> SampleEntry {
        SampleEntry::Vp08(Vp08Box {
            visual: VisualSampleEntryFields {
                data_reference_index: std::num::NonZeroU16::new(1)
                    .expect("data_reference_index は非ゼロであること"),
                width: 64,
                height: 48,
                horizresolution: FixedPointNumber::new(0x0048, 0),
                vertresolution: FixedPointNumber::new(0x0048, 0),
                frame_count: 1,
                compressorname: Default::default(),
                depth: 0x0018,
            },
            vpcc_box: VpccBox {
                profile: 0,
                level: 0,
                bit_depth: Uint::new(8),
                chroma_subsampling: Uint::new(1),
                video_full_range_flag: Uint::new(0),
                colour_primaries: 1,
                transfer_characteristics: 1,
                matrix_coefficients: 1,
                codec_initialization_data: Vec::new(),
            },
            unknown_boxes: Vec::new(),
        })
    }

    /// テスト用の Opus の sample entry を構築する
    ///
    /// `build_opus_box` は ISOBMFF の固定値 (samplerate = 48000、samplesize = 16) を入れ、
    /// `dOps` の出力チャンネル数と `channelcount` を同じ値にする。
    fn build_test_opus_entry(channel_count: ChannelCount) -> SampleEntry {
        SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
            channel_count,
            pre_skip: 312,
            input_sample_rate: AUDIO_TIMESCALE,
            output_gain: 0,
        }))
    }

    /// テスト用の mp4a (AAC-LC) の sample entry を構築する
    ///
    /// AAC-LC / 48 kHz / mono の AudioSpecificConfig から `mp4a.40.2` の codec 文字列になる
    /// sample entry を作る。
    fn build_test_mp4a_entry() -> SampleEntry {
        let asc = AudioSpecificConfig {
            audio_object_type: AudioObjectType::AacLc,
            sampling_frequency: SamplingFrequency::from_hz(AUDIO_TIMESCALE)
                .expect("テスト用のサンプリングレートが有効であること"),
            channel_configuration: ChannelConfiguration::Mono,
        };
        SampleEntry::Mp4a(
            build_mp4a_box(
                &asc,
                &Mp4aSampleEntryConfig {
                    es_id: 1,
                    buffer_size_db: 0,
                    max_bitrate: 64_000,
                    avg_bitrate: 64_000,
                },
            )
            .expect("mp4a の sample entry を構築できること"),
        )
    }

    /// VP8 の catalog codec を登録名 `vp8` に正規化すること
    ///
    /// WEBCODECS-CODEC-REGISTRY §4 (Video Codec Registry) は VP8 の登録名を `vp8` と
    /// 定める。sample entry から導いた文字列は ISO BMFF の fourcc 由来の `vp08.00.00.08`
    /// になるため、カタログには登録名で載せる。
    #[test]
    fn scan_normalizes_the_vp8_codec_name() {
        let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
        let entry = build_test_vp08_entry();
        let sample = Sample {
            track_kind: TrackKind::Video,
            sample_entry: Some(entry),
            keyframe: true,
            timescale: std::num::NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロ"),
            duration: SAMPLE_DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: 5,
            encryption_info: None,
        };
        let metadata = muxer
            .create_media_segment_metadata(&[sample])
            .expect("メディアセグメントを組み立てられること");
        let mut file = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        file.extend_from_slice(&metadata);
        file.extend_from_slice(b"vp8!!");
        let scanned = scan(&file, CmafKind::Video).expect("VP8 の CMAF を走査できること");
        assert_eq!(
            scanned.info().video().expect("映像トラックの情報").codec,
            "vp8",
            "カタログには登録名 `vp8` を載せること"
        );
    }

    /// テスト用の 1 chunk 分のサンプル
    struct TestSample {
        keyframe: bool,
        duration: u32,
        data: Vec<u8>,
    }

    /// テスト用の 1 segment
    struct TestSegment {
        /// 先頭に styp を置くか
        styp: bool,
        /// segment 内の chunk
        chunks: Vec<Vec<TestSample>>,
    }

    /// テスト用の chunk を作る
    fn sample(keyframe: bool, data: &[u8]) -> TestSample {
        TestSample {
            keyframe,
            duration: SAMPLE_DURATION,
            data: data.to_vec(),
        }
    }

    /// テスト用の segment を作る
    fn segment(styp: bool, chunks: Vec<Vec<TestSample>>) -> TestSegment {
        TestSegment { styp, chunks }
    }

    /// テストで使う styp box の bytes を作る
    fn styp_bytes() -> Vec<u8> {
        StypBox {
            major_brand: shiguredo_mp4::boxes::Brand::new(*b"cmfs"),
            minor_version: 0,
            compatible_brands: vec![shiguredo_mp4::boxes::Brand::new(*b"cmfs")],
        }
        .encode_to_vec()
        .expect("styp をエンコードできること")
    }

    /// テストで使う free box の bytes を作る
    fn free_box(payload: &[u8]) -> Vec<u8> {
        free_box_with_type(b"free", payload)
    }

    /// テストで使う任意種別の box の bytes を作る
    fn free_box_with_type(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + payload.len()).expect("box のサイズが u32 に収まること");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(box_type);
        bytes.extend_from_slice(payload);
        bytes
    }

    /// テスト用の fMP4 ファイルを組み立てる
    ///
    /// `init_segments` の各要素は (styp を置くか, chunk 列) である。chunk 列の各要素は
    /// 1 つの moof + mdat になり、1 つの CMAF chunk に対応する。
    fn build_test_cmaf(segments: &[TestSegment]) -> Vec<u8> {
        build_test_cmaf_with_muxer(
            segments,
            Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること"),
        )
    }

    /// テスト用の fMP4 ファイルを指定の muxer で組み立てる
    fn build_test_cmaf_with_muxer(
        segments: &[TestSegment],
        mut muxer: Fmp4SegmentMuxer,
    ) -> Vec<u8> {
        let entry = build_test_sample_entry();
        let mut media = Vec::new();
        let mut first_sample = true;
        for segment in segments {
            if segment.styp {
                media.extend_from_slice(&styp_bytes());
            }
            for chunk in &segment.chunks {
                let mut payload = Vec::new();
                let mut samples = Vec::new();
                for sample in chunk {
                    samples.push(Sample {
                        track_kind: TrackKind::Video,
                        sample_entry: if first_sample {
                            Some(entry.clone())
                        } else {
                            None
                        },
                        keyframe: sample.keyframe,
                        timescale: NonZeroU32::new(TIMESCALE)
                            .expect("timescale は非ゼロであること"),
                        duration: sample.duration,
                        composition_time_offset: None,
                        data_offset: payload.len() as u64,
                        data_size: sample.data.len(),
                        encryption_info: None,
                    });
                    payload.extend_from_slice(&sample.data);
                    first_sample = false;
                }
                let metadata = muxer
                    .create_media_segment_metadata(&samples)
                    .expect("メディアセグメントを組み立てられること");
                media.extend_from_slice(&metadata);
                media.extend_from_slice(&payload);
            }
        }
        let init = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        let mut file = init;
        file.extend_from_slice(&media);
        file
    }

    /// テスト用の fMP4 を 1 つの segment (2 chunk) として組み立てる
    fn build_basic_cmaf() -> Vec<u8> {
        build_test_cmaf(&[segment(
            true,
            vec![
                vec![sample(true, b"keyframe"), sample(false, b"delta")],
                vec![sample(false, b"third")],
            ],
        )])
    }

    /// テスト用の音声の sample を作る (尺は Opus の 20 ms)
    fn audio_sample(keyframe: bool, data: &[u8]) -> TestSample {
        TestSample {
            keyframe,
            duration: AUDIO_SAMPLE_DURATION,
            data: data.to_vec(),
        }
    }

    /// テスト用の音声 fMP4 を指定の sample entry と timescale で組み立てる
    fn build_test_audio_cmaf_with(
        segments: &[TestSegment],
        entry: SampleEntry,
        timescale: u32,
    ) -> Vec<u8> {
        let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
        let mut media = Vec::new();
        let mut first_sample = true;
        for segment in segments {
            if segment.styp {
                media.extend_from_slice(&styp_bytes());
            }
            for chunk in &segment.chunks {
                let mut payload = Vec::new();
                let mut samples = Vec::new();
                for sample in chunk {
                    samples.push(Sample {
                        track_kind: TrackKind::Audio,
                        sample_entry: if first_sample {
                            Some(entry.clone())
                        } else {
                            None
                        },
                        keyframe: sample.keyframe,
                        timescale: NonZeroU32::new(timescale)
                            .expect("timescale は非ゼロであること"),
                        duration: sample.duration,
                        composition_time_offset: None,
                        data_offset: payload.len() as u64,
                        data_size: sample.data.len(),
                        encryption_info: None,
                    });
                    payload.extend_from_slice(&sample.data);
                    first_sample = false;
                }
                let metadata = muxer
                    .create_media_segment_metadata(&samples)
                    .expect("メディアセグメントを組み立てられること");
                media.extend_from_slice(&metadata);
                media.extend_from_slice(&payload);
            }
        }
        let init = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        let mut file = init;
        file.extend_from_slice(&media);
        file
    }

    /// テスト用の音声 fMP4 を Opus (mono) で組み立てる
    fn build_test_opus_cmaf(segments: &[TestSegment]) -> Vec<u8> {
        build_test_audio_cmaf_with(
            segments,
            build_test_opus_entry(ChannelCount::Mono),
            AUDIO_TIMESCALE,
        )
    }

    /// テスト用の音声 fMP4 を mp4a (AAC-LC) で組み立てる
    fn build_test_mp4a_cmaf(segments: &[TestSegment]) -> Vec<u8> {
        build_test_audio_cmaf_with(segments, build_test_mp4a_entry(), AUDIO_TIMESCALE)
    }

    /// top-level box の範囲を返す
    fn top_level_ranges(data: &[u8]) -> Vec<(BoxType, Range<usize>)> {
        let mut ranges = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            let top = next_top_level_box(data, pos)
                .expect("テスト入力の box を読めること")
                .expect("テスト入力の box があること");
            ranges.push((top.box_type, top.start..top.end));
            pos = top.end;
        }
        ranges
    }

    /// 初期化セグメントの長さ (ftyp + moov) を返す
    fn init_len(data: &[u8]) -> usize {
        let ranges = top_level_ranges(data);
        ranges
            .iter()
            .find(|(box_type, _)| *box_type == MoovBox::TYPE)
            .map(|(_, range)| range.end)
            .expect("テスト入力に moov があること")
    }

    /// 初期化セグメントの moov を書き換えたファイルを作る
    fn rewrite_moov(data: &[u8], edit: impl FnOnce(&mut MoovBox)) -> Vec<u8> {
        let init_len = init_len(data);
        let ranges = top_level_ranges(data);
        let (_, moov_range) = ranges
            .iter()
            .find(|(box_type, _)| *box_type == MoovBox::TYPE)
            .expect("テスト入力に moov があること");
        let (mut moov, _) =
            MoovBox::decode(&data[moov_range.clone()]).expect("moov をデコードできること");
        edit(&mut moov);
        let mut file = data[..ranges[0].1.end].to_vec();
        file.extend_from_slice(&moov.encode_to_vec().expect("moov をエンコードできること"));
        file.extend_from_slice(&data[init_len..]);
        file
    }

    /// 初期化セグメントの moov をデコードする (エンコードはしない)
    ///
    /// `EncvBox` / `EncaBox` のエンコードは CENC の保護情報が揃っていることを要求するため、
    /// 欠如した入力は `build_track_defaults` を直接呼んで検証する。
    fn decoded_moov(data: &[u8]) -> MoovBox {
        let ranges = top_level_ranges(data);
        let (_, moov_range) = ranges
            .iter()
            .find(|(box_type, _)| *box_type == MoovBox::TYPE)
            .expect("テスト入力に moov があること");
        MoovBox::decode(&data[moov_range.clone()])
            .expect("moov をデコードできること")
            .0
    }

    /// 最初の moof を書き換えたファイルを作る
    ///
    /// moof のサイズが変わっても後続の mdat の位置は調整しない。moof / traf の未知の box は
    /// demux より前に拒否するため、この helper はその検査だけに使う。
    fn rewrite_moof(data: &[u8], edit: impl FnOnce(&mut MoofBox)) -> Vec<u8> {
        let moof_range = first_moof_range(data);
        let (mut moof, _) =
            MoofBox::decode(&data[moof_range.clone()]).expect("moof をデコードできること");
        edit(&mut moof);
        let new_moof = moof.encode_to_vec().expect("moof をエンコードできること");
        let mut file = data.to_vec();
        file.splice(moof_range, new_moof);
        file
    }

    /// `scan` が入力を受け付けないときのエラーを返す
    fn scan_error_of(data: &[u8]) -> Error {
        let Err(error) = scan(data, CmafKind::Video) else {
            panic!("不正な入力が拒否されること");
        };
        error
    }

    /// 指定位置に bytes を挿入する
    fn insert_at(data: &mut Vec<u8>, pos: usize, bytes: &[u8]) {
        data.splice(pos..pos, bytes.iter().copied());
    }

    /// 最初の moof の範囲を返す
    fn first_moof_range(data: &[u8]) -> Range<usize> {
        top_level_ranges(data)
            .into_iter()
            .find(|(box_type, _)| *box_type == MoofBox::TYPE)
            .map(|(_, range)| range)
            .expect("テスト入力に moof があること")
    }

    /// top-level box のうち free の数を返す
    fn count_free_boxes(data: &[u8]) -> usize {
        top_level_ranges(data)
            .iter()
            .filter(|(box_type, _)| *box_type == BoxType::Normal(*b"free"))
            .count()
    }

    /// elst を持つ init segment を生成する muxer を作る
    fn muxer_with_edit_list() -> Fmp4SegmentMuxer {
        Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            video_track: TrackMetadata {
                edit_list: Some(EditList {
                    movie_timescale: NonZeroU32::new(1_000).expect("movie_timescale は非ゼロ"),
                    media_timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロ"),
                    elst_box: ElstBox {
                        entries: vec![ElstEntry {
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

    /// テスト用の tenc box を作る
    fn tenc_box(
        default_is_protected: u8,
        default_per_sample_iv_size: u8,
        default_kid: [u8; 16],
        default_constant_iv: Option<Vec<u8>>,
        pattern: Option<(u8, u8)>,
    ) -> TencBox {
        TencBox {
            default_is_protected,
            default_per_sample_iv_size,
            default_kid,
            default_constant_iv,
            default_crypt_byte_block: pattern.map(|(crypt, _)| Uint::new(crypt)),
            default_skip_byte_block: pattern.map(|(_, skip)| Uint::new(skip)),
        }
    }

    /// テスト用の sinf box を作る
    fn sinf_box(scheme_type: [u8; 4], tenc: TencBox) -> SinfBox {
        sinf_box_with_frma(*b"avc1", scheme_type, tenc)
    }

    /// テスト用の sinf box を、保護される前の 4CC を指定して作る
    fn sinf_box_with_frma(frma: [u8; 4], scheme_type: [u8; 4], tenc: TencBox) -> SinfBox {
        SinfBox {
            frma_box: FrmaBox { data_format: frma },
            schm_box: Some(SchmBox {
                scheme_type,
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(tenc),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        }
    }

    /// テスト用の保護されたサンプルエントリー (encv) を作る
    ///
    /// `Encv` の `frma` が指す codec の設定 box (`avcC`) を `unknown_boxes` に入れる。
    /// codec 文字列の検出はこの box から行う (ISO/IEC 14496-12 8.12.1)。
    fn protected_sample_entry(scheme_type: [u8; 4], tenc: TencBox) -> SampleEntry {
        let avc1_box = match build_test_sample_entry() {
            SampleEntry::Avc1(avc1_box) => avc1_box,
            _ => panic!("テスト用のサンプルエントリーは avc1 であること"),
        };
        SampleEntry::Encv(EncvBox {
            visual: VisualSampleEntryFields {
                data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
                width: 320,
                height: 240,
                horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
                vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
                frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
                compressorname: [0; 32],
                depth: VisualSampleEntryFields::DEFAULT_DEPTH,
            },
            sinf_box: sinf_box(scheme_type, tenc),
            unknown_boxes: vec![unknown_box_of(&avc1_box.avcc_box)],
        })
    }

    /// テスト用の保護された音声サンプルエントリー (enca) を作る
    ///
    /// `frma` は保護される前の sample entry の 4CC である。`Opus` と `mp4a` では、内側の
    /// コーデックの設定 box (`dOps` / `esds`) を `unknown_boxes` に置く
    /// (ISO/IEC 14496-12 8.12.1)。それ以外の 4CC は設定 box を持たない。
    fn protected_audio_sample_entry(
        frma: [u8; 4],
        scheme_type: [u8; 4],
        tenc: TencBox,
    ) -> SampleEntry {
        let (audio, unknown_boxes) = match &frma {
            b"Opus" => {
                let SampleEntry::Opus(opus_box) = build_test_opus_entry(ChannelCount::Mono) else {
                    panic!("テスト用の Opus の sample entry であること");
                };
                (opus_box.audio, vec![unknown_box_of(&opus_box.dops_box)])
            }
            b"mp4a" => {
                let SampleEntry::Mp4a(mp4a_box) = build_test_mp4a_entry() else {
                    panic!("テスト用の mp4a の sample entry であること");
                };
                (mp4a_box.audio, vec![unknown_box_of(&mp4a_box.esds_box)])
            }
            _ => (
                AudioSampleEntryFields {
                    data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
                    channelcount: 1,
                    samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
                    samplerate: FixedPointNumber::new(48_000, 0),
                },
                Vec::new(),
            ),
        };
        SampleEntry::Enca(EncaBox {
            audio,
            sinf_box: sinf_box_with_frma(frma, scheme_type, tenc),
            unknown_boxes,
        })
    }

    /// エンコード済みの box を [`UnknownBox`] にする
    fn unknown_box_of<T: Encode>(value: &T) -> UnknownBox {
        let bytes = value.encode_to_vec().expect("box をエンコードできること");
        let (unknown_box, size) =
            UnknownBox::decode(&bytes).expect("エンコードした box を読めること");
        assert_eq!(size, bytes.len(), "box 全体を読むこと");
        unknown_box
    }

    /// テスト用の pssh box を作る
    fn pssh_box(system_id: [u8; 16], data: &[u8]) -> PsshBox {
        PsshBox {
            version: 0,
            system_id,
            kids: Vec::new(),
            data: data.to_vec(),
        }
    }

    /// テスト用の保護された 1 sample
    struct TestProtectedSample {
        keyframe: bool,
        data: Vec<u8>,
        encryption_info: SampleEncryptionInfo,
    }

    /// テスト用の保護された sample を作る
    fn protected_sample(
        keyframe: bool,
        data: &[u8],
        encryption_info: SampleEncryptionInfo,
    ) -> TestProtectedSample {
        TestProtectedSample {
            keyframe,
            data: data.to_vec(),
            encryption_info,
        }
    }

    /// テスト用の per-sample IV 付きの暗号化情報を作る
    fn per_sample_encryption_info(iv: &[u8], subsamples: Vec<Subsample>) -> SampleEncryptionInfo {
        SampleEncryptionInfo {
            iv: iv.to_vec(),
            subsamples,
            kid: None,
            constant_iv: None,
        }
    }

    /// テスト用の保護された CMAF (CMAF Header + 1 segment) を組み立てる
    ///
    /// `Fmp4SegmentMuxer` は `tenc` を `encryption_info` ではなく sample entry の `sinf`
    /// から init segment に書き、pssh を `SegmentMuxerOptions::pssh_boxes` から moov に書く。
    fn build_protected_cmaf(
        sample_entry: &SampleEntry,
        pssh_boxes: Vec<PsshBox>,
        chunks: &[Vec<TestProtectedSample>],
    ) -> Vec<u8> {
        let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            pssh_boxes,
            ..Default::default()
        })
        .expect("pssh 付きの fMP4 muxer を作成できること");
        let mut media = styp_bytes();
        let mut first_sample = true;
        for chunk in chunks {
            let mut payload = Vec::new();
            let mut samples = Vec::new();
            for sample in chunk {
                samples.push(Sample {
                    track_kind: TrackKind::Video,
                    sample_entry: if first_sample {
                        Some(sample_entry.clone())
                    } else {
                        None
                    },
                    keyframe: sample.keyframe,
                    timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
                    duration: SAMPLE_DURATION,
                    composition_time_offset: None,
                    data_offset: payload.len() as u64,
                    data_size: sample.data.len(),
                    encryption_info: Some(sample.encryption_info.clone()),
                });
                payload.extend_from_slice(&sample.data);
                first_sample = false;
            }
            let metadata = muxer
                .create_media_segment_metadata(&samples)
                .expect("保護されたメディアセグメントを組み立てられること");
            media.extend_from_slice(&metadata);
            media.extend_from_slice(&payload);
        }
        let init = muxer
            .init_segment_bytes()
            .expect("保護された初期化セグメントを組み立てられること");
        let mut file = init;
        file.extend_from_slice(&media);
        file
    }

    /// テスト用の保護された音声 CMAF (CMAF Header + 1 segment) を組み立てる
    ///
    /// `Fmp4SegmentMuxer` は `tenc` を sample entry の `sinf` から init segment に書き、
    /// `pssh` を `SegmentMuxerOptions::pssh_boxes` から moov に書く。sample の IV と
    /// subsample は `SampleEncryptionInfo` から `senc` に書かれる。
    fn build_protected_audio_cmaf(
        sample_entry: &SampleEntry,
        pssh_boxes: Vec<PsshBox>,
        chunks: &[Vec<TestProtectedSample>],
    ) -> Vec<u8> {
        let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            pssh_boxes,
            ..Default::default()
        })
        .expect("pssh 付きの fMP4 muxer を作成できること");
        let mut media = styp_bytes();
        let mut first_sample = true;
        for chunk in chunks {
            let mut payload = Vec::new();
            let mut samples = Vec::new();
            for sample in chunk {
                samples.push(Sample {
                    track_kind: TrackKind::Audio,
                    sample_entry: if first_sample {
                        Some(sample_entry.clone())
                    } else {
                        None
                    },
                    keyframe: sample.keyframe,
                    timescale: NonZeroU32::new(AUDIO_TIMESCALE)
                        .expect("timescale は非ゼロであること"),
                    duration: AUDIO_SAMPLE_DURATION,
                    composition_time_offset: None,
                    data_offset: payload.len() as u64,
                    data_size: sample.data.len(),
                    encryption_info: Some(sample.encryption_info.clone()),
                });
                payload.extend_from_slice(&sample.data);
                first_sample = false;
            }
            let metadata = muxer
                .create_media_segment_metadata(&samples)
                .expect("保護された音声のメディアセグメントを組み立てられること");
            media.extend_from_slice(&metadata);
            media.extend_from_slice(&payload);
        }
        let init = muxer
            .init_segment_bytes()
            .expect("保護された音声の初期化セグメントを組み立てられること");
        let mut file = init;
        file.extend_from_slice(&media);
        file
    }

    /// ftyp と moov を取り出し、segment が styp で区切られること
    #[test]
    fn scan_splits_segments_at_styp() {
        let file = build_test_cmaf(&[
            segment(
                true,
                vec![vec![sample(true, b"a")], vec![sample(false, b"b")]],
            ),
            segment(true, vec![vec![sample(true, b"c")]]),
        ]);
        let scanned = scan(&file, CmafKind::Video).expect("CMAF を走査できること");

        assert_eq!(
            scanned.info().video().expect("映像トラックの情報").codec,
            "avc1.64001e",
            "sample entry から codec 文字列を取り出すこと"
        );
        assert_eq!(scanned.segments.len(), 2, "styp ごとに segment を切ること");
        assert_eq!(
            scanned.segments[0].chunks.len(),
            2,
            "最初の segment の chunk 数が一致すること"
        );
        assert_eq!(
            scanned.segments[1].chunks.len(),
            1,
            "2 番目の segment の chunk 数が一致すること"
        );
        assert_eq!(
            scanned.segments[0].chunks[0]
                .gen_boxes
                .first()
                .map(|gen_box| gen_box.box_name),
            Some(*b"styp"),
            "styp は新しい segment の最初の chunk の genBox になること"
        );
        assert_eq!(
            scanned.segments[1].chunks[0]
                .gen_boxes
                .first()
                .map(|gen_box| gen_box.box_name),
            Some(*b"styp"),
            "segment ごとに styp を genBox として運ぶこと"
        );
        assert!(
            scanned.init_segment().starts_with(b"\x00\x00\x00"),
            "CMAF Header は ftyp から始まること"
        );
    }

    /// styp を持たない入力は 1 つの segment として扱うこと
    ///
    /// draft-einarsson-moq-locmaf-02 §3: 1 group = 1 CMAF segment である。styp が無い入力でも
    /// CMAF Header の直後から末尾までを 1 segment とみなす。
    #[test]
    fn scan_without_styp_uses_one_segment() {
        let file = build_test_cmaf(&[segment(
            false,
            vec![vec![sample(true, b"a")], vec![sample(false, b"b")]],
        )]);
        let scanned = scan(&file, CmafKind::Video).expect("styp の無い CMAF を走査できること");
        assert_eq!(scanned.segments.len(), 1, "1 segment として扱うこと");
        assert_eq!(
            scanned.segments[0].chunks.len(),
            2,
            "moof + mdat の組ごとに chunk を作ること"
        );
        assert!(
            scanned.segments[0].chunks[0].gen_boxes.is_empty(),
            "moof より前に box が無ければ genBox も無いこと"
        );
        assert!(
            scanned.segments[0].chunks[1].gen_boxes.is_empty(),
            "mdat と次の moof の間に box が無ければ genBox も無いこと"
        );
    }

    /// styp を持たない入力でも、CMAF Header の直後から最初の moof までの box を genBox にすること
    ///
    /// draft-einarsson-moq-locmaf-02 §8: moof より前の top-level box は genBox として運ぶ。
    /// §8.4: mdat の後に続く box はどの segment にも属さないため運ばない。
    #[test]
    fn scan_carries_boxes_before_the_first_moof_as_gen_boxes() {
        let mut file = build_test_cmaf(&[segment(false, vec![vec![sample(true, b"a")]])]);
        let init_len = init_len(&file);
        insert_at(&mut file, init_len, &free_box(b"before-moof"));

        let scanned = scan(&file, CmafKind::Video).expect("genBox を伴う CMAF を走査できること");
        let gen_boxes = &scanned.segments[0].chunks[0].gen_boxes;
        assert_eq!(gen_boxes.len(), 1, "moof より前の box を genBox にすること");
        assert_eq!(
            gen_boxes[0].box_name, *b"free",
            "box_name をそのまま genBox に載せること"
        );
        assert_eq!(
            &gen_boxes[0].payload[..],
            b"before-moof".as_slice(),
            "8 バイトの box header を除いた内容を payload にすること"
        );
    }

    /// segment の外にある box を genBox として運ばないこと
    ///
    /// draft-einarsson-moq-locmaf-02 §8.4: 前 segment の最後の mdat から次の styp まで、
    /// CMAF Header の直後から最初の styp まで、最後の mdat より後の box はどの segment にも
    /// 属さないため運ばない。
    #[test]
    fn scan_drops_boxes_outside_segments() {
        let mut file = build_test_cmaf(&[
            segment(
                true,
                vec![vec![sample(true, b"a")], vec![sample(false, b"b")]],
            ),
            segment(true, vec![vec![sample(true, b"c")]]),
        ]);
        // CMAF Header の直後から最初の styp まで
        let init_len = init_len(&file);
        insert_at(&mut file, init_len, &free_box(b"before-first-styp"));
        // 前 segment の最後の mdat から次の styp まで
        let second_styp_start = top_level_ranges(&file)
            .iter()
            .filter(|(box_type, _)| *box_type == STYP)
            .nth(1)
            .map(|(_, range)| range.start)
            .expect("2 番目の styp があること");
        insert_at(
            &mut file,
            second_styp_start,
            &free_box(b"before-second-styp"),
        );
        // 最後の mdat の後
        file.extend_from_slice(&free_box(b"after-last-mdat"));

        assert_eq!(
            count_free_boxes(&file),
            3,
            "3 つの free box を持つ入力であること"
        );
        let scanned =
            scan(&file, CmafKind::Video).expect("segment の外の box を無視して走査できること");
        for (segment_index, segment) in scanned.segments.iter().enumerate() {
            for (chunk_index, chunk) in segment.chunks.iter().enumerate() {
                for gen_box in &chunk.gen_boxes {
                    assert_ne!(
                        gen_box.box_name, *b"free",
                        "segment の外の box を genBox として運ばないこと \
                         (segment={segment_index}, chunk={chunk_index})"
                    );
                }
            }
        }
        assert_eq!(
            scanned.segments[0].chunks[0].gen_boxes.len(),
            1,
            "最初の chunk の genBox は styp だけであること"
        );
        assert_eq!(
            scanned.segments[0].chunks[0].gen_boxes[0].box_name, *b"styp",
            "styp は segment に属する genBox であること"
        );
        assert_eq!(
            scanned.segments[1].chunks[0].gen_boxes.len(),
            1,
            "2 番目の segment の最初の chunk の genBox は styp だけであること"
        );
    }

    /// CMAF Header の後に ftyp / moov が現れる入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §6: CMAF Header は先頭に 1 つだけ置く。
    #[test]
    fn scan_rejects_another_init_segment_after_the_header() {
        let file = build_test_cmaf(&[segment(true, vec![vec![sample(true, b"a")]])]);
        let ranges = top_level_ranges(&file);
        let ftyp = file[ranges[0].1.clone()].to_vec();
        let moov = file[ranges[1].1.clone()].to_vec();
        let init_len = init_len(&file);
        for (box_name, bytes) in [("ftyp", ftyp), ("moov", moov)] {
            let mut broken = file.clone();
            insert_at(&mut broken, init_len, &bytes);
            let Err(error) = scan(&broken, CmafKind::Video) else {
                panic!("{box_name} が init segment の後に現れる入力はエラーになること");
            };
            assert!(
                format!("{error}").contains("another ftyp / moov"),
                "{box_name} のエラーが init segment の重複を示すこと: {error}"
            );
        }
    }

    /// moof と mdat の間の ftyp / moov を拒否すること
    ///
    /// CMAF Header はファイルの先頭に 1 つだけであり、chunk の途中に現れるのも不正である。
    /// rawBoxes としてそのまま運ぶと、購読側が初期化をやり直す契機を失う。
    #[test]
    fn scan_rejects_an_init_segment_between_moof_and_mdat() {
        let file = build_test_cmaf(&[segment(true, vec![vec![sample(true, b"a")]])]);
        let ranges = top_level_ranges(&file);
        let ftyp = file[ranges[0].1.clone()].to_vec();
        let moov = file[ranges[1].1.clone()].to_vec();
        let moof_range = first_moof_range(&file);
        for (box_name, bytes) in [("ftyp", ftyp), ("moov", moov)] {
            let mut broken = file.clone();
            insert_at(&mut broken, moof_range.end, &bytes);
            let Err(error) = scan(&broken, CmafKind::Video) else {
                panic!("{box_name} が moof と mdat の間に現れる入力はエラーになること");
            };
            assert!(
                format!("{error}").contains("another ftyp / moov"),
                "{box_name} のエラーが init segment の重複を示すこと: {error}"
            );
        }
    }

    /// LOCMAF がモデル化しない box を持つ moof / traf を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §9 は field model に無い構造を持つ chunk を rawBoxes で
    /// 運ぶと定め、§13.2 は DRM の box を持つ source に素の CMAF packing を要求する。
    /// canonical な moof を組み立て直すと box が失われるため、起動時に拒否する。
    #[test]
    fn scan_rejects_a_moof_with_unmodeled_boxes() {
        let file = build_test_cmaf(&[segment(true, vec![vec![sample(true, b"a")]])]);
        let moof_range = first_moof_range(&file);
        let (mut moof, _) =
            MoofBox::decode(&file[moof_range.clone()]).expect("moof をデコードできること");
        let payload = vec![0u8];
        moof.unknown_boxes.push(UnknownBox {
            box_type: BoxType::Normal(*b"sdtp"),
            box_size: BoxSize::U32(9),
            payload,
        });
        let new_moof = moof.encode_to_vec().expect("moof をエンコードできること");
        let mut broken = file.clone();
        // moof のサイズが変わるため、moof を差し替えたうえで mdat の位置を保つよう
        // trun の data_offset を調整する。ここでは scan が moof の箱を検査するだけなので、
        // moof の差し替えのみでよい
        broken.splice(moof_range.clone(), new_moof);
        let Err(error) = scan(&broken, CmafKind::Video) else {
            panic!("LOCMAF がモデル化しない box を持つ moof はエラーになること");
        };
        assert!(
            format!("{error}").contains("LOCMAF does not model"),
            "エラーが未対応の box を示すこと: {error}"
        );
    }

    /// size=1 かつ largesize=0 の box を拒否すること
    ///
    /// この組み合わせは box の長さが 0 になり、走査が同じ位置に留まって終了しなくなる。
    /// 入力の検証で英語のエラーにして停止する。
    #[test]
    fn scan_rejects_a_zero_length_large_box() {
        let mut file = Vec::new();
        file.extend_from_slice(&1u32.to_be_bytes());
        file.extend_from_slice(b"ftyp");
        file.extend_from_slice(&0u64.to_be_bytes());
        file.extend_from_slice(b"isom");
        let Err(error) = scan(&file, CmafKind::Video) else {
            panic!("size=1 + largesize=0 の box を持つ入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("size=1 with largesize=0"),
            "エラーが不正なサイズを示すこと: {error}"
        );
    }

    /// moov の前提を満たさない入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §4.1 / §6: moov は単一の trak (handler は `vide`) を持ち、
    /// stsd の entry と trex はそれぞれ 1 つで track_ID が一致しなければならない。
    /// 音声 track は配信しないため、保護された音声 sample entry (`enca`) は対象外である。
    #[test]
    fn scan_rejects_invalid_track_layouts() {
        fn duplicate_trak(moov: &mut MoovBox) {
            let trak = moov.trak_boxes[0].clone();
            moov.trak_boxes.push(trak);
        }
        fn set_audio_handler(moov: &mut MoovBox) {
            moov.trak_boxes[0].mdia_box.hdlr_box.handler_type = *b"soun";
        }
        fn duplicate_sample_entry(moov: &mut MoovBox) {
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
        }
        fn remove_trex(moov: &mut MoovBox) {
            if let Some(mvex) = moov.mvex_box.as_mut() {
                mvex.trex_boxes.clear();
            }
        }
        fn mismatch_trex_track_id(moov: &mut MoovBox) {
            if let Some(trex) = moov
                .mvex_box
                .as_mut()
                .and_then(|mvex| mvex.trex_boxes.first_mut())
            {
                trex.track_id = trex.track_id.wrapping_add(1);
            }
        }
        fn replace_with_protected_audio_entry(moov: &mut MoovBox) {
            moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0] = protected_audio_sample_entry(
                *b"Opus",
                *b"cenc",
                tenc_box(1, 8, TEST_KID, None, None),
            );
        }

        /// moov を書き換える関数
        type MoovEdit = fn(&mut MoovBox);

        let base = build_basic_cmaf();
        let cases: &[(&str, MoovEdit)] = &[
            ("exactly one trak", duplicate_trak),
            ("handler type", set_audio_handler),
            ("exactly one sample entry", duplicate_sample_entry),
            ("exactly one trex", remove_trex),
            ("trex track_id", mismatch_trex_track_id),
            ("enca", replace_with_protected_audio_entry),
        ];
        for (keyword, edit) in cases {
            let file = rewrite_moov(&base, *edit);
            let Err(error) = scan(&file, CmafKind::Video) else {
                panic!("{keyword} の入力はエラーになること");
            };
            assert!(
                format!("{error}").contains(keyword),
                "{keyword} のエラーに理由が含まれること: {error}"
            );
        }
    }

    /// segment の先頭 chunk の先頭 sample がキーフレームでない入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §3: group の境界は random access point に一致する。
    /// CMAF は segment が SAP type 1 / 2 で始まることを前提とする。
    #[test]
    fn scan_rejects_a_segment_not_starting_with_a_keyframe() {
        let file = build_test_cmaf(&[segment(true, vec![vec![sample(false, b"a")]])]);
        let Err(error) = scan(&file, CmafKind::Video) else {
            panic!("キーフレームで始まらない segment はエラーになること");
        };
        assert!(
            format!("{error}").contains("keyframe"),
            "キーフレームに関するエラーであること: {error}"
        );
    }

    /// elst の有無から `has_edit_list` を決めること
    ///
    /// draft-einarsson-moq-locmaf-02 §6 / §15.6: 再構成の trun version は trak が
    /// EditListBox (elst) を持つかで決まる。edts があっても elst を持たないことがあるため、
    /// edts の有無ではなく elst の有無で判定する。
    #[test]
    fn scan_builds_track_defaults_from_the_cmaf_header() {
        // どちらも無い
        let file = build_basic_cmaf();
        let scanned = scan(&file, CmafKind::Video).expect("CMAF を走査できること");
        let defaults = scanned.track_defaults();
        assert_eq!(defaults.track_id, 1, "tkhd の track_ID を使うこと");
        assert_eq!(
            defaults.timescale, TIMESCALE,
            "mdhd の timescale を使うこと"
        );
        assert_eq!(
            defaults.handler_type, *b"vide",
            "hdlr の handler type を使うこと"
        );
        assert!(!defaults.has_edit_list, "elst が無いこと");
        assert_eq!(
            defaults.trex.default_sample_description_index, 1,
            "trex の既定値を使うこと"
        );
        assert!(
            defaults.tenc.is_none(),
            "平文の track は CENC の既定値を持たないこと"
        );

        // elst がある
        let file = build_test_cmaf_with_muxer(
            &[segment(true, vec![vec![sample(true, b"a")]])],
            muxer_with_edit_list(),
        );
        assert!(
            scan(&file, CmafKind::Video)
                .expect("elst 付きの CMAF を走査できること")
                .track_defaults()
                .has_edit_list,
            "elst を持つ track は has_edit_list が真になること"
        );

        // edts はあるが elst が無い
        let file = rewrite_moov(&build_basic_cmaf(), |moov| {
            moov.trak_boxes[0].edts_box = Some(EdtsBox {
                elst_box: None,
                unknown_boxes: Vec::new(),
            });
        });
        assert!(
            !scan(&file, CmafKind::Video)
                .expect("edts だけを持つ CMAF を走査できること")
                .track_defaults()
                .has_edit_list,
            "edts があっても elst が無ければ has_edit_list は偽になること"
        );
    }

    /// chunk の BMDT / sequence number / sample_description_index / sample_flags を組み立てること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: BMDT は先頭 sample の decode timestamp、
    /// sequence number は mfhd、sample_description_index は tfhd の値 (無ければ trex の既定値)、
    /// sample_flags は trun の per-sample flags から解決する。
    #[test]
    fn scan_builds_the_effective_chunk_values() {
        let file = build_basic_cmaf();
        let scanned = scan(&file, CmafKind::Video).expect("CMAF を走査できること");
        let first = &scanned.segments[0].chunks[0];
        let first_chunk =
            build_locmaf_chunk(first, &file, 0).expect("LocmafChunk を組み立てられること");
        assert_eq!(first_chunk.sample_count, 2, "sample 数を載せること");
        assert_eq!(
            first_chunk.base_media_decode_time, 0,
            "先頭 sample の decode timestamp を BMDT にすること"
        );
        assert_eq!(
            first_chunk.sequence_number, 1,
            "mfhd の sequence number を載せること"
        );
        assert_eq!(
            first_chunk.sample_description_index, 1,
            "tfhd の sample_description_index を載せること"
        );
        assert_eq!(
            first_chunk.sample_durations,
            vec![SAMPLE_DURATION, SAMPLE_DURATION],
            "sample ごとの尺を載せること"
        );
        assert_eq!(
            first_chunk.sample_sizes,
            vec![8, 5],
            "sample ごとの size を載せること"
        );
        assert_eq!(
            first_chunk.composition_time_offsets,
            vec![0, 0],
            "composition time offset を載せること"
        );
        assert_eq!(
            &first_chunk.mdat_payload[..],
            b"keyframedelta".as_slice(),
            "sample のデータをチャンク順に連結した mdat payload にすること"
        );
        assert_eq!(
            first_chunk
                .gen_boxes
                .first()
                .map(|gen_box| gen_box.box_name),
            Some(*b"styp"),
            "moof より前の styp を genBox として載せること"
        );

        // per-sample flags は moof の trun から読める値と一致すること
        let moof_range = first_moof_range(&file);
        let (moof, _) = MoofBox::decode(&file[moof_range]).expect("moof をデコードできること");
        let trun = &moof.traf_boxes[0].trun_boxes[0];
        let TrunSamples::PerSample(samples) = &trun.samples else {
            panic!("muxer は per-sample の trun を書き出すこと");
        };
        let expected_flags: Vec<u32> = samples
            .iter()
            .map(|sample| {
                sample
                    .flags
                    .expect("muxer は per-sample flags を書き出すこと")
                    .get()
            })
            .collect();
        assert_eq!(
            first_chunk.sample_flags, expected_flags,
            "sample_flags を trun の per-sample flags から解決すること"
        );

        let second = build_locmaf_chunk(&scanned.segments[0].chunks[1], &file, 0)
            .expect("LocmafChunk を組み立てられること");
        assert_eq!(
            second.base_media_decode_time,
            u64::from(SAMPLE_DURATION) * 2,
            "2 番目の chunk は前の sample の尺の合計を BMDT にすること"
        );
        assert_eq!(second.sequence_number, 2, "sequence number が進むこと");
        assert!(
            second.gen_boxes.is_empty(),
            "moof より前に box が無ければ genBox も無いこと"
        );
    }

    /// trun.first_sample_flags が先頭 sample の flags として使われること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1 の解決順は first_sample_flags → per-sample flags →
    /// tfhd の既定値 → trex の既定値である。Fmp4SegmentMuxer は first_sample_flags を生成しない
    /// ため、生成した moof の per-sample flags を first_sample_flags へ移して同じサイズのまま
    /// 書き換える。
    #[test]
    fn scan_uses_trun_first_sample_flags() {
        let mut file = build_test_cmaf(&[segment(false, vec![vec![sample(true, b"a")]])]);
        let moof_range = first_moof_range(&file);
        let (mut moof, _) =
            MoofBox::decode(&file[moof_range.clone()]).expect("moof をデコードできること");
        let trun = &mut moof.traf_boxes[0].trun_boxes[0];
        let TrunSamples::PerSample(samples) = &mut trun.samples else {
            panic!("muxer は per-sample の trun を書き出すこと");
        };
        let first_flags = samples[0]
            .flags
            .take()
            .expect("muxer は per-sample flags を書き出すこと");
        trun.first_sample_flags = Some(first_flags);
        let rewritten = moof.encode_to_vec().expect("moof をエンコードできること");
        assert_eq!(
            rewritten.len(),
            moof_range.end - moof_range.start,
            "first_sample_flags への置き換えで moof のサイズが変わらないこと"
        );
        file.splice(moof_range, rewritten);

        let scanned = scan(&file, CmafKind::Video).expect("書き換えた CMAF を走査できること");
        let chunk = build_locmaf_chunk(&scanned.segments[0].chunks[0], &file, 0)
            .expect("LocmafChunk を組み立てられること");
        assert_eq!(
            chunk.sample_flags,
            vec![first_flags.get()],
            "first_sample_flags を先頭 sample の flags にすること (trex の既定値 0 ではない)"
        );
    }

    /// moof と mdat の間の box を持つ chunk を rawBoxes で運ぶこと
    ///
    /// draft-einarsson-moq-locmaf-02 §8.4: そのような chunk は moof より前の box も含めて
    /// chunk 全体を rawBoxes で運ぶ。moof より前の box を genBox に移してはならない。
    #[test]
    fn scan_marks_boxes_between_moof_and_mdat_as_raw_boxes() {
        let mut file = build_test_cmaf(&[segment(
            true,
            vec![vec![sample(true, b"a")], vec![sample(false, b"b")]],
        )]);
        let moof_range = first_moof_range(&file);
        insert_at(&mut file, moof_range.end, &free_box(b"between"));

        let scanned =
            scan(&file, CmafKind::Video).expect("rawBoxes で運べる chunk を走査できること");
        let first = &scanned.segments[0].chunks[0];
        assert!(
            first.raw_boxes,
            "moof と mdat の間の box を持つ chunk は rawBoxes にすること"
        );
        let raw = file[first.byte_range.clone()].to_vec();
        assert!(
            raw.starts_with(&styp_bytes()),
            "rawBoxes は moof より前の box も含むこと"
        );
        assert!(
            raw.windows(8).any(|window| &window[4..8] == b"free"),
            "rawBoxes は moof と mdat の間の box を含むこと"
        );
        LocmafObject::new_raw_boxes(raw).expect("rawBoxes の制約を満たすこと");
        assert!(
            !scanned.segments[0].chunks[1].raw_boxes,
            "moof と mdat の間に box が無ければ rawBoxes にしないこと"
        );
    }

    /// 組み立てた Object を decode → apply → reconstruct → demux に通すと入力の sample と一致すること
    ///
    /// draft-einarsson-moq-locmaf-02 §15: full / delta header から正規形の CMAF chunk を再構成し、
    /// 元の sample の keyframe / timestamp / duration / size / データを復元できることを固定する。
    #[test]
    fn locmaf_objects_reconstruct_the_input_samples() {
        let file = build_test_cmaf(&[
            segment(
                true,
                vec![
                    vec![sample(true, b"aa"), sample(false, b"bb")],
                    vec![sample(false, b"cc")],
                ],
            ),
            segment(true, vec![vec![sample(true, b"dd")]]),
        ]);
        let scanned = scan(&file, CmafKind::Video).expect("CMAF を走査できること");
        let defaults = scanned.track_defaults().clone();
        let mut demuxer = Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(scanned.init_segment())
            .expect("CMAF Header を demuxer に渡せること");

        for segment in &scanned.segments {
            let mut encoder_state = LocmafGroupState::new(defaults.clone());
            let mut decoder_state = LocmafGroupState::new(defaults.clone());
            for (index, plan) in segment.chunks.iter().enumerate() {
                let chunk =
                    build_locmaf_chunk(plan, &file, 0).expect("LocmafChunk を組み立てられること");
                let object = if index == 0 {
                    encoder_state
                        .encode_full(&chunk)
                        .expect("full header を組み立てられること")
                } else {
                    encoder_state
                        .encode_delta(&chunk)
                        .expect("delta header を組み立てられること")
                };
                let expected_kind = if index == 0 {
                    LocmafHeaderKind::Full
                } else {
                    LocmafHeaderKind::Delta
                };
                assert_eq!(
                    object.header_kind(),
                    Some(expected_kind),
                    "segment の先頭は full、以降は delta header であること"
                );

                let payload = object
                    .encode()
                    .expect("Object payload をエンコードできること");
                let decoded =
                    LocmafObject::decode(&payload).expect("Object payload をデコードできること");
                let reconstructed_chunk = decoder_state
                    .apply(&decoded)
                    .expect("Object を参照状態へ適用できること")
                    .expect("moof を持つ Object であること");
                let bytes = reconstructed_chunk
                    .reconstruct(&defaults)
                    .expect("CMAF chunk を再構成できること");
                let samples = demuxer
                    .handle_media_segment(&bytes)
                    .expect("再構成した chunk を demux できること");
                assert_eq!(
                    samples.len(),
                    plan.samples.len(),
                    "再構成した chunk の sample 数が一致すること"
                );
                for (sample, expected) in samples.iter().zip(&plan.samples) {
                    assert_eq!(
                        sample.timestamp, expected.timestamp,
                        "timestamp が一致すること"
                    );
                    assert_eq!(
                        sample.duration, expected.duration,
                        "duration が一致すること"
                    );
                    assert_eq!(
                        sample.data_size, expected.size as usize,
                        "sample の size が一致すること"
                    );
                    let offset = sample.data_offset as usize;
                    assert_eq!(
                        &bytes[offset..offset + sample.data_size],
                        &file[expected.data_range.clone()],
                        "sample のデータが一致すること"
                    );
                    let depends_on = sample_flags_at(expected.flags);
                    assert_eq!(
                        sample.keyframe,
                        depends_on == 2,
                        "keyframe の判定が sample_flags (sample_depends_on) と一致すること"
                    );
                }
            }
        }
    }

    /// テストで期待する [`LocmafChunk::cenc`] の状態
    enum ExpectedCenc {
        /// per-sample IV を持つ
        PerSample {
            per_sample_iv_size: u8,
            initialization_vectors: Vec<u8>,
            subsample_map: Option<LocmafSubsampleMap>,
        },
        /// per-sample IV を持たず、subsample map だけを持つ
        SubsampleOnly(LocmafSubsampleMap),
        /// per-sample の補助情報を持たない
        None,
    }

    /// [`LocmafChunk::cenc`] が期待する状態であることを確かめる
    fn assert_cenc(expected: &ExpectedCenc, actual: Option<&LocmafCenc>) {
        match expected {
            ExpectedCenc::PerSample {
                per_sample_iv_size,
                initialization_vectors,
                subsample_map,
            } => {
                let cenc = actual.expect("per-sample IV を持つこと");
                assert_eq!(
                    cenc.per_sample_iv_size, *per_sample_iv_size,
                    "per_sample_iv_size が一致すること"
                );
                assert_eq!(
                    cenc.initialization_vectors, *initialization_vectors,
                    "initialization_vectors が一致すること"
                );
                assert_eq!(
                    cenc.subsample_map.as_ref(),
                    subsample_map.as_ref(),
                    "subsample_map が一致すること"
                );
            }
            ExpectedCenc::SubsampleOnly(subsample_map) => {
                let cenc = actual.expect("subsample map を持つこと");
                assert_eq!(cenc.per_sample_iv_size, 0, "per-sample IV を持たないこと");
                assert!(
                    cenc.initialization_vectors.is_empty(),
                    "initialization_vectors が空であること"
                );
                assert_eq!(
                    cenc.subsample_map.as_ref(),
                    Some(subsample_map),
                    "subsample_map が一致すること"
                );
            }
            ExpectedCenc::None => assert!(actual.is_none(), "CENC 情報を持たないこと"),
        }
    }

    /// 保護された cenc の入力を受け付け、tenc と CENC の情報を組み立てること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1 / §13.2: per-sample IV を使う scheme は
    /// sencInitializationVector を毎 chunk 運び、tenc の既定値と schm の scheme_type は
    /// CMAF Header に残す。pssh はカタログの Content Protection として通知する
    /// (draft-ietf-moq-cmsf-02 §5.2.1)。
    #[test]
    fn scan_accepts_a_cenc_protected_track() {
        for iv_size in [8u8, 16u8] {
            let ivs: Vec<Vec<u8>> = vec![
                (0..iv_size).collect(),
                (0..iv_size).map(|value| value + iv_size).collect(),
            ];
            let chunks = vec![vec![
                protected_sample(
                    true,
                    b"abcdefgh",
                    per_sample_encryption_info(&ivs[0], Vec::new()),
                ),
                protected_sample(
                    false,
                    b"ijklm",
                    per_sample_encryption_info(&ivs[1], Vec::new()),
                ),
            ]];
            let pssh = pssh_box(WIDEVINE_SYSTEM_ID, b"widevine");
            let expected_pssh = Base64::encode_string(
                &pssh
                    .encode_to_vec()
                    .expect("pssh box をエンコードできること"),
            );
            let file = build_protected_cmaf(
                &protected_sample_entry(*b"cenc", tenc_box(1, iv_size, TEST_KID, None, None)),
                vec![pssh],
                &chunks,
            );
            let scanned =
                scan(&file, CmafKind::Video).expect("保護された cenc の CMAF を走査できること");

            let tenc = scanned
                .track_defaults()
                .tenc
                .as_ref()
                .expect("保護された track は tenc の既定値を持つこと");
            assert!(tenc.default_is_protected, "保護された track であること");
            assert_eq!(
                tenc.default_per_sample_iv_size, iv_size,
                "tenc の per-sample IV サイズを写すこと"
            );
            assert!(
                tenc.default_constant_iv.is_empty(),
                "per-sample IV の track は constant IV を持たないこと"
            );
            assert_eq!(tenc.default_kid, TEST_KID, "tenc の KID を写すこと");
            assert_eq!(tenc.scheme_type, *b"cenc", "schm の scheme_type を写すこと");
            assert_eq!(
                (tenc.default_crypt_byte_block, tenc.default_skip_byte_block),
                (0, 0),
                "tenc version 0 の pattern を 0 に正規化すること"
            );

            let cenc = scanned.segments[0].chunks[0]
                .cenc
                .as_ref()
                .expect("chunk が CENC 情報を持つこと");
            let mut expected_ivs = Vec::new();
            for iv in &ivs {
                expected_ivs.extend_from_slice(iv);
            }
            assert_cenc(
                &ExpectedCenc::PerSample {
                    per_sample_iv_size: iv_size,
                    initialization_vectors: expected_ivs,
                    subsample_map: None,
                },
                Some(cenc),
            );

            let protections = scanned.content_protections();
            assert_eq!(protections.len(), 1, "pssh ごとに 1 entry を作ること");
            let entry = &protections[0];
            assert_eq!(entry.ref_id, "cp-0", "refID が規則どおりであること");
            assert_eq!(
                entry.default_kids,
                vec!["11111111-1111-1111-1111-111111111111".to_string()],
                "defaultKID が tenc の KID の UUID 表記であること"
            );
            assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
            assert_eq!(
                entry.drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                "systemID が pssh の system_id の UUID 表記であること"
            );
            assert_eq!(
                entry.drm_system.pssh.as_deref(),
                Some(expected_pssh.as_str()),
                "pssh が PSSH box の Base64 であること"
            );
            assert!(
                entry.drm_system.la_url.is_none() && entry.drm_system.cert_url.is_none(),
                "入力から得られない URL は載せないこと"
            );
            assert_eq!(
                scanned.content_protection_ref_ids(),
                Some(&["cp-0".to_string()][..]),
                "track が全 entry の refID を参照すること"
            );
        }
    }

    /// 保護された cbcs の入力を受け付け、constant IV と subsample map を組み立てること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: cbcs は constant IV と pattern を CMAF Header に
    /// 置き、senc には per-sample IV を現さない。subsample map は senc に現れる。
    #[test]
    fn scan_accepts_a_cbcs_protected_track_with_subsamples() {
        let constant_iv: Vec<u8> = (0x80..0x90).collect();
        let chunks = vec![
            vec![
                protected_sample(
                    true,
                    b"abcdefgh",
                    SampleEncryptionInfo {
                        iv: Vec::new(),
                        subsamples: vec![Subsample {
                            bytes_of_clear_data: 5,
                            bytes_of_protected_data: 3,
                        }],
                        kid: None,
                        constant_iv: None,
                    },
                ),
                protected_sample(
                    false,
                    b"ijklm",
                    SampleEncryptionInfo {
                        iv: Vec::new(),
                        subsamples: Vec::new(),
                        kid: None,
                        constant_iv: None,
                    },
                ),
            ],
            // 補助情報を持たない chunk は CENC 情報なしに正規化する
            vec![protected_sample(
                false,
                b"nopqr",
                SampleEncryptionInfo {
                    iv: Vec::new(),
                    subsamples: Vec::new(),
                    kid: None,
                    constant_iv: None,
                },
            )],
        ];
        let file = build_protected_cmaf(
            &protected_sample_entry(
                *b"cbcs",
                tenc_box(1, 0, TEST_KID, Some(constant_iv.clone()), Some((1, 9))),
            ),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &chunks,
        );
        let scanned =
            scan(&file, CmafKind::Video).expect("保護された cbcs の CMAF を走査できること");

        let tenc = scanned
            .track_defaults()
            .tenc
            .as_ref()
            .expect("保護された track は tenc の既定値を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 0,
            "cbcs の per-sample IV サイズは 0 であること"
        );
        assert_eq!(
            tenc.default_constant_iv, constant_iv,
            "tenc の constant IV を写すこと"
        );
        assert_eq!(
            (tenc.default_crypt_byte_block, tenc.default_skip_byte_block),
            (1, 9),
            "tenc の pattern を写すこと"
        );
        assert_eq!(tenc.scheme_type, *b"cbcs", "scheme_type が cbcs であること");
        assert_eq!(
            scanned.content_protections()[0].scheme,
            CmsfScheme::Cbcs,
            "カタログの scheme が cbcs であること"
        );

        assert_cenc(
            &ExpectedCenc::SubsampleOnly(LocmafSubsampleMap {
                counts: vec![1, 0],
                bytes_of_clear_data: vec![5],
                bytes_of_protected_data: vec![3],
            }),
            scanned.segments[0].chunks[0].cenc.as_ref(),
        );
        assert!(
            scanned.segments[0].chunks[1].cenc.is_none(),
            "補助情報を持たない chunk は CENC 情報なしに正規化されること"
        );
    }

    /// 平文の track では stbl の sgpd / sbgp を拒否しないこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13.2 の sgpd / sbgp の拒否は、chunk 内で KID が
    /// 変わる保護された track を対象にする。平文の track では roll / rap などの
    /// CENC と無関係な sample group にも使われ、CMAF Header は init segment として
    /// そのまま運ばれるため、平文の track では受理する。
    #[test]
    fn scan_accepts_plain_tracks_with_sample_groups() {
        let file = build_test_cmaf(&[segment(
            true,
            vec![vec![sample(true, b"keyframe"), sample(false, b"delta")]],
        )]);
        let file = rewrite_moov(&file, |moov| {
            moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .unknown_boxes
                .push(UnknownBox {
                    box_type: BoxType::Normal(*b"sgpd"),
                    box_size: BoxSize::U32(20),
                    payload: vec![0u8; 12],
                });
        });
        let scanned = scan(&file, CmafKind::Video).expect("平文の track の sgpd を受理すること");
        assert!(
            scanned.content_protections().is_empty(),
            "平文の track は Content Protection を持たないこと"
        );
        assert_eq!(
            scanned.content_protection_ref_ids(),
            None,
            "平文の track は contentProtectionRefIDs を持たないこと"
        );
    }

    /// 保護された chunk を rawBoxes で運ぶ入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.2: senc の per-sample 情報は locmafHeader で運び、
    /// saiz / saio は運ばない。moof と mdat の間に box がある chunk を rawBoxes で運ぶと、
    /// moof に残る senc / saiz / saio もそのまま wire に載るため、起動時に拒否する。
    #[test]
    fn scan_rejects_raw_boxes_on_a_protected_track() {
        let file = build_protected_cmaf(
            &protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );
        let moof_range = first_moof_range(&file);
        let mut broken = file.clone();
        insert_at(&mut broken, moof_range.end, &free_box(b"between"));
        let error = scan_error_of(&broken);
        assert!(
            format!("{error}").contains("cannot be carried as rawBoxes"),
            "エラーが rawBoxes の拒否を示すこと: {error}"
        );
    }

    /// subsample の合計が sample size と合わない入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: subsample map の clear + protected の合計は
    /// その sample の size と一致する。配信を始めてから落ちないよう起動時に拒否する。
    #[test]
    fn validate_subsample_totals_rejects_a_mismatch() {
        let tenc = LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: 8,
            default_constant_iv: Vec::new(),
            default_kid: TEST_KID,
            scheme_type: *b"cenc",
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
        };
        let cenc = build_chunk_cenc(
            &[per_sample_encryption_info(
                &[0; 8],
                vec![Subsample {
                    bytes_of_clear_data: 4,
                    bytes_of_protected_data: 100,
                }],
            )],
            &tenc,
        )
        .expect("CENC を組み立てられること");
        // sample の size を 8 とし、subsample の合計 104 と一致しない入力を作る
        let error = validate_subsample_totals(&cenc, &[8]).expect_err("合計の不一致を拒否すること");
        assert!(
            format!("{error}").contains("sum to"),
            "エラーが合計の不一致を示すこと: {error}"
        );
        // 合計が一致すれば受理する
        validate_subsample_totals(&cenc, &[104]).expect("合計が一致する入力を受理すること");
    }

    /// subsample 数が saiz の aux_size の上限を超える入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: saiz の aux_size は 255 を超えられない。
    #[test]
    fn validate_subsample_totals_rejects_too_many_subsamples() {
        let tenc = LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: 8,
            default_constant_iv: Vec::new(),
            default_kid: TEST_KID,
            scheme_type: *b"cenc",
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
        };
        // per_sample_iv_size 8 + 2 + 6 * 42 = 262 となり 255 を超える
        let subsamples: Vec<Subsample> = (0..42)
            .map(|_| Subsample {
                bytes_of_clear_data: 0,
                bytes_of_protected_data: 1,
            })
            .collect();
        let cenc = build_chunk_cenc(&[per_sample_encryption_info(&[0; 8], subsamples)], &tenc)
            .expect("CENC を組み立てられること");
        let error = validate_subsample_totals(&cenc, &[42])
            .expect_err("aux_size の上限を超える入力を拒否すること");
        assert!(
            format!("{error}").contains("exceeds 255"),
            "エラーが aux_size の上限を示すこと: {error}"
        );
    }

    /// pssh ごとに 1 つの Content Protection を作り、同じ system ID は先頭だけを使うこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1: root の配列の各要素は単一の DRM システムを表す。
    /// §5.2.2: track は全要素の refID を参照する。
    #[test]
    fn scan_builds_one_content_protection_per_pssh_box() {
        let widevine = pssh_box(WIDEVINE_SYSTEM_ID, b"widevine");
        let playready = pssh_box(PLAYREADY_SYSTEM_ID, b"playready");
        let expected_pssh = Base64::encode_string(
            &widevine
                .encode_to_vec()
                .expect("pssh box をエンコードできること"),
        );
        // 2 つ目の Widevine は data を変え、先頭の pssh が採用されることを区別できるようにする
        let widevine_second = pssh_box(WIDEVINE_SYSTEM_ID, b"widevine-second");
        let file = build_protected_cmaf(
            &protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![widevine.clone(), playready, widevine_second],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );
        let scanned =
            scan(&file, CmafKind::Video).expect("複数の pssh を持つ CMAF を走査できること");

        let protections = scanned.content_protections();
        assert_eq!(
            protections.len(),
            2,
            "同じ system ID の pssh は 1 つにまとめること"
        );
        assert_eq!(protections[0].ref_id, "cp-0", "先頭の refID であること");
        assert_eq!(protections[1].ref_id, "cp-1", "2 番目の refID であること");
        assert_eq!(
            protections[0].drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
            "Widevine の system ID が載ること"
        );
        assert_eq!(
            protections[1].drm_system.system_id, "9a04f079-9840-4286-ab92-e65be0885f95",
            "PlayReady の system ID が載ること"
        );
        assert_eq!(
            protections[0].drm_system.pssh.as_deref(),
            Some(expected_pssh.as_str()),
            "同じ system ID では先頭の pssh を使うこと"
        );
        assert_eq!(
            scanned.content_protection_ref_ids(),
            Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
            "track が複数の entry を参照すること"
        );
    }

    /// moov の外にあるトップレベルの pssh はカタログに使わないこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH) はカタログの `pssh` が Base64 の PSSH box
    /// であることだけを定める。入力のどの pssh を使うかは実装判断であり、ここでは CMAF Header
    /// の moov 内のものだけを使う。media segment の per-fragment pssh は
    /// draft-einarsson-moq-locmaf-02 §13.2 が対象外とするため、moov の外の pssh は entry を
    /// 作らない。
    #[test]
    fn scan_ignores_a_top_level_pssh_outside_the_moov() {
        let widevine = pssh_box(WIDEVINE_SYSTEM_ID, b"widevine");
        let file = build_protected_cmaf(
            &protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![widevine],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );
        // ftyp と moov の間にトップレベルの pssh を差し込む
        let mut moov_start = None;
        let mut pos = 0;
        while let Some(top) = next_top_level_box(&file, pos).expect("box を読めること") {
            if top.box_type == MoovBox::TYPE {
                moov_start = Some(top.start);
                break;
            }
            pos = top.end;
        }
        let moov_start = moov_start.expect("moov を持つこと");
        let top_level_pssh = pssh_box(PLAYREADY_SYSTEM_ID, b"top-level")
            .encode_to_vec()
            .expect("トップレベルの pssh をエンコードできること");
        let mut modified = file[..moov_start].to_vec();
        modified.extend_from_slice(&top_level_pssh);
        modified.extend_from_slice(&file[moov_start..]);

        let scanned =
            scan(&modified, CmafKind::Video).expect("moov の外の pssh を無視して走査できること");
        assert_eq!(
            scanned.content_protections().len(),
            1,
            "moov 内の pssh だけから entry を作ること"
        );
        assert_eq!(
            scanned.content_protections()[0].drm_system.system_id,
            "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
            "moov 内の Widevine だけを通知すること"
        );
    }

    /// 保護された chunk を LOCMAF で配信して戻すと CENC の情報が一致すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13 / §15.8: per-sample IV と subsample map を field で
    /// 運び、受信側が senc / saiz / saio を再構成する。per-sample IV あり / subsample のみ /
    /// 補助情報なしの 3 状態を固定する。
    #[test]
    fn protected_chunks_round_trip_through_locmaf() {
        struct Case {
            name: &'static str,
            sample_entry: SampleEntry,
            chunks: Vec<Vec<TestProtectedSample>>,
            expected_cenc: Vec<ExpectedCenc>,
        }

        let cenc_iv8 = protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None));
        let cenc_iv16 = protected_sample_entry(*b"cenc", tenc_box(1, 16, TEST_KID, None, None));
        let constant_iv_16: Vec<u8> = (0x80..0x90).collect();
        let cbcs_subsample = protected_sample_entry(
            *b"cbcs",
            tenc_box(1, 0, TEST_KID, Some(constant_iv_16.clone()), Some((1, 9))),
        );
        let constant_iv_8: Vec<u8> = (0x40..0x48).collect();
        let cbcs_full_sample = protected_sample_entry(
            *b"cbcs",
            tenc_box(1, 0, TEST_KID, Some(constant_iv_8), Some((1, 9))),
        );

        let cases = vec![
            Case {
                name: "cenc per-sample IV 8",
                sample_entry: cenc_iv8,
                chunks: vec![
                    vec![
                        protected_sample(
                            true,
                            b"abcdefgh",
                            per_sample_encryption_info(&[1; 8], Vec::new()),
                        ),
                        protected_sample(
                            false,
                            b"ijklm",
                            per_sample_encryption_info(&[2; 8], Vec::new()),
                        ),
                    ],
                    vec![protected_sample(
                        false,
                        b"nopqr",
                        per_sample_encryption_info(&[3; 8], Vec::new()),
                    )],
                ],
                expected_cenc: vec![
                    ExpectedCenc::PerSample {
                        per_sample_iv_size: 8,
                        initialization_vectors: [vec![1; 8], vec![2; 8]].concat(),
                        subsample_map: None,
                    },
                    ExpectedCenc::PerSample {
                        per_sample_iv_size: 8,
                        initialization_vectors: vec![3; 8],
                        subsample_map: None,
                    },
                ],
            },
            Case {
                name: "cenc per-sample IV 16",
                sample_entry: cenc_iv16,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        per_sample_encryption_info(&[0x11; 16], Vec::new()),
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        per_sample_encryption_info(&[0x22; 16], Vec::new()),
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::PerSample {
                    per_sample_iv_size: 16,
                    initialization_vectors: [vec![0x11; 16], vec![0x22; 16]].concat(),
                    subsample_map: None,
                }],
            },
            Case {
                name: "cenc per-sample IV 8 with subsamples",
                sample_entry: protected_sample_entry(
                    *b"cenc",
                    tenc_box(1, 8, TEST_KID, None, None),
                ),
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        per_sample_encryption_info(
                            &[4; 8],
                            vec![Subsample {
                                bytes_of_clear_data: 5,
                                bytes_of_protected_data: 3,
                            }],
                        ),
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        per_sample_encryption_info(&[5; 8], Vec::new()),
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::PerSample {
                    per_sample_iv_size: 8,
                    initialization_vectors: [vec![4; 8], vec![5; 8]].concat(),
                    subsample_map: Some(LocmafSubsampleMap {
                        counts: vec![1, 0],
                        bytes_of_clear_data: vec![5],
                        bytes_of_protected_data: vec![3],
                    }),
                }],
            },
            Case {
                name: "cbcs constant IV with subsamples",
                sample_entry: cbcs_subsample,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: vec![Subsample {
                                bytes_of_clear_data: 5,
                                bytes_of_protected_data: 3,
                            }],
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: Vec::new(),
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::SubsampleOnly(LocmafSubsampleMap {
                    counts: vec![1, 0],
                    bytes_of_clear_data: vec![5],
                    bytes_of_protected_data: vec![3],
                })],
            },
            Case {
                name: "cbcs constant IV without subsamples",
                sample_entry: cbcs_full_sample,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: Vec::new(),
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: Vec::new(),
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::None],
            },
        ];

        for case in cases {
            let file = build_protected_cmaf(
                &case.sample_entry,
                vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
                &case.chunks,
            );
            let scanned = scan(&file, CmafKind::Video).expect("保護された CMAF を走査できること");
            let defaults = scanned.track_defaults().clone();
            let mut demuxer = Fmp4SegmentDemuxer::new();
            demuxer
                .handle_init_segment(scanned.init_segment())
                .expect("CMAF Header を demuxer に渡せること");

            let mut encoder_state = LocmafGroupState::new(defaults.clone());
            let mut decoder_state = LocmafGroupState::new(defaults.clone());
            for (index, plan) in scanned.segments[0].chunks.iter().enumerate() {
                let chunk =
                    build_locmaf_chunk(plan, &file, 0).expect("LocmafChunk を組み立てられること");
                let object = if index == 0 {
                    encoder_state
                        .encode_full(&chunk)
                        .expect("full header を組み立てられること")
                } else {
                    encoder_state
                        .encode_delta(&chunk)
                        .expect("delta header を組み立てられること")
                };
                let payload = object
                    .encode()
                    .expect("Object payload をエンコードできること");
                let decoded =
                    LocmafObject::decode(&payload).expect("Object payload をデコードできること");
                let reconstructed_chunk = decoder_state
                    .apply(&decoded)
                    .expect("Object を参照状態へ適用できること")
                    .expect("moof を持つ Object であること");
                assert_cenc(
                    &case.expected_cenc[index],
                    reconstructed_chunk.cenc.as_ref(),
                );

                let bytes = reconstructed_chunk
                    .reconstruct(&defaults)
                    .expect("CMAF chunk を再構成できること");
                let samples = demuxer
                    .handle_media_segment(&bytes)
                    .expect("再構成した chunk を demux できること");
                assert_eq!(
                    samples.len(),
                    case.chunks[index].len(),
                    "再構成した chunk の sample 数が一致すること ({})",
                    case.name
                );
                for (sample, expected) in samples.iter().zip(&case.chunks[index]) {
                    assert_eq!(
                        sample.encryption_info.as_ref(),
                        Some(&expected.encryption_info),
                        "CENC の情報が往復で保たれること ({}, chunk={index})",
                        case.name
                    );
                    let offset = sample.data_offset as usize;
                    assert_eq!(
                        &bytes[offset..offset + sample.data_size],
                        expected.data.as_slice(),
                        "sample のデータが一致すること ({}, chunk={index})",
                        case.name
                    );
                }
            }
        }
    }

    /// 保護された track の tenc の既定値が不正な入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `tenc.default_isProtected = 1` と 0 / 8 / 16 の
    /// per-sample IV サイズ、`schm.scheme_type` が保護スキームを示す。カタログが通知できる
    /// scheme は cenc / cbcs だけである (draft-ietf-moq-cmsf-02 §5.2.1.3)。
    #[test]
    fn scan_rejects_invalid_tenc_defaults() {
        let base = build_protected_cmaf(
            &protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );

        // ファイルから作れる入力: tenc の default_is_protected = 0
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                && let Some(tenc_box) = encv_box
                    .sinf_box
                    .schi_box
                    .as_mut()
                    .and_then(|schi_box| schi_box.tenc_box.as_mut())
            {
                tenc_box.default_is_protected = 0;
            }
        });
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("default_is_protected is 0"),
            "エラーが tenc の既定値を示すこと: {error}"
        );

        // ファイルから作れる入力: schm の scheme_type が cbc1
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                && let Some(schm_box) = encv_box.sinf_box.schm_box.as_mut()
            {
                schm_box.scheme_type = *b"cbc1";
            }
        });
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("unsupported protection scheme"),
            "エラーが保護スキームを示すこと: {error}"
        );

        // cbcs なのに per-sample IV を持つ入力は、encoder が cbcs の pattern を要求して
        // 作れないため、moov をデコードしたまま書き換えて build_track_defaults に渡す
        let mut moov = decoded_moov(&base);
        if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
            && let Some(schm_box) = encv_box.sinf_box.schm_box.as_mut()
        {
            schm_box.scheme_type = *b"cbcs";
        }
        let error = build_track_defaults(&moov, CmafKind::Video)
            .expect_err("cbcs と per-sample IV の矛盾を拒否すること");
        assert!(
            format!("{error}").contains("cbcs scheme with per-sample IVs"),
            "エラーが cbcs と per-sample IV の矛盾を示すこと: {error}"
        );

        // ファイルから作れる入力: cenc なのに per-sample IV を持たない
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                && let Some(tenc_box) = encv_box
                    .sinf_box
                    .schi_box
                    .as_mut()
                    .and_then(|schi_box| schi_box.tenc_box.as_mut())
            {
                tenc_box.default_per_sample_iv_size = 0;
                tenc_box.default_constant_iv = Some(vec![0; 16]);
            }
        });
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("cenc scheme without per-sample IVs"),
            "エラーが cenc と per-sample IV の矛盾を示すこと: {error}"
        );

        // ファイルから作れない入力 (encoder が CENC の保護情報の欠如を拒否する) は、
        // moov をデコードしたまま書き換えて build_track_defaults に渡す
        let mut moov = decoded_moov(&base);
        if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
        {
            encv_box.sinf_box.schm_box = None;
            encv_box.sinf_box.schi_box = None;
        }
        let error = build_track_defaults(&moov, CmafKind::Video)
            .map(|(defaults, _)| defaults)
            .expect_err("schm の無い保護 sample entry を拒否すること");
        assert!(
            format!("{error}").contains("without a schm box"),
            "エラーが schm の欠如を示すこと: {error}"
        );

        let mut moov = decoded_moov(&base);
        if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
            && let Some(schi_box) = encv_box.sinf_box.schi_box.as_mut()
        {
            schi_box.tenc_box = None;
        }
        let error = build_track_defaults(&moov, CmafKind::Video)
            .map(|(defaults, _)| defaults)
            .expect_err("tenc の無い保護 sample entry を拒否すること");
        assert!(
            format!("{error}").contains("without a tenc box"),
            "エラーが tenc の欠如を示すこと: {error}"
        );

        let mut moov = decoded_moov(&base);
        if let SampleEntry::Encv(encv_box) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
            && let Some(tenc_box) = encv_box
                .sinf_box
                .schi_box
                .as_mut()
                .and_then(|schi_box| schi_box.tenc_box.as_mut())
        {
            tenc_box.default_per_sample_iv_size = 4;
        }
        let error = build_track_defaults(&moov, CmafKind::Video)
            .map(|(defaults, _)| defaults)
            .expect_err("per-sample IV サイズが不正な入力を拒否すること");
        assert!(
            format!("{error}").contains("default_per_sample_iv_size"),
            "エラーが IV サイズを示すこと: {error}"
        );
    }

    /// 保護された track に pssh が無い入力と、FairPlay の pssh を持つ入力を拒否すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID) / §5.2.1.4.3 (Certificate URL):
    /// systemID と pssh が無いと DRM システムを通知できない。FairPlay は certURL が
    /// REQUIRED であり、`--drm-cert-url` が無ければ入力の pssh からは補えない。
    #[test]
    fn scan_rejects_protected_tracks_without_a_usable_pssh() {
        let sample_entry = protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None));
        let chunks = [vec![protected_sample(
            true,
            b"abcdefgh",
            per_sample_encryption_info(&[0; 8], Vec::new()),
        )]];

        let file = build_protected_cmaf(&sample_entry, Vec::new(), &chunks);
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("no pssh box"),
            "エラーが pssh の欠如を示すこと: {error}"
        );

        let file = build_protected_cmaf(
            &sample_entry,
            vec![pssh_box(FAIRPLAY_SYSTEM_ID, b"fairplay")],
            &chunks,
        );
        let error = scan_error_of(&file);
        let message = format!("{error}");
        assert!(
            message.contains("FairPlay") && message.contains("--drm-cert-url"),
            "エラーが FairPlay と --drm-cert-url の指定を示すこと: {message}"
        );
    }

    /// LOCMAF の対象外である CENC の box を持つ入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.2: `sgpd` / `sbgp` による KID の変更と `subs`、
    /// per-fragment の `pssh` は対象外であり、素の CMAF packaging を使う MUST がある。
    #[test]
    fn scan_rejects_unsupported_cenc_boxes() {
        let base = build_protected_cmaf(
            &protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );

        // init segment の stbl に sgpd / sbgp / subs を持つ入力
        for box_name in [b"sgpd", b"sbgp", b"subs"] {
            let file = rewrite_moov(&base, |moov| {
                moov.trak_boxes[0]
                    .mdia_box
                    .minf_box
                    .stbl_box
                    .unknown_boxes
                    .push(make_test_unknown_box(*box_name, &[0u8; 4]));
            });
            let error = scan_error_of(&file);
            let box_name_text = String::from_utf8_lossy(box_name);
            assert!(
                format!("{error}").contains("stbl"),
                "{box_name_text} のエラーが stbl を示すこと: {error}"
            );
        }

        // media segment のトップレベルに pssh を持つ入力
        let mut file = base.clone();
        let init_len = init_len(&file);
        insert_at(
            &mut file,
            init_len,
            &pssh_box(WIDEVINE_SYSTEM_ID, b"fragment")
                .encode_to_vec()
                .expect("pssh box をエンコードできること"),
        );
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("pssh box at the top level"),
            "エラーがトップレベルの pssh を示すこと: {error}"
        );

        // moof 直下に pssh を持つ入力
        let file = rewrite_moof(&base, |moof| {
            moof.unknown_boxes
                .push(make_test_unknown_box(*b"pssh", &[0u8; 4]));
        });
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("pssh"),
            "エラーが moof の pssh を示すこと: {error}"
        );

        // traf 直下に pssh を持つ入力
        let file = rewrite_moof(&base, |moof| {
            moof.traf_boxes[0]
                .unknown_boxes
                .push(make_test_unknown_box(*b"pssh", &[0u8; 4]));
        });
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("pssh"),
            "エラーが traf の pssh を示すこと: {error}"
        );
    }

    /// chunk 内で KID か constant IV が変わる入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.2: `sgpd` / `sbgp` による KID の変更は対象外である。
    /// 入力には seig sample group の box が現れるため、起動時に拒否する。
    #[test]
    fn scan_rejects_kid_or_constant_iv_changes() {
        // per-sample IV の track で KID を切り替える入力
        let mut rotated_kid = per_sample_encryption_info(&[0; 8], Vec::new());
        rotated_kid.kid = Some([0x22; 16]);
        let file = build_protected_cmaf(
            &protected_sample_entry(*b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![
                protected_sample(
                    true,
                    b"abcdefgh",
                    per_sample_encryption_info(&[1; 8], Vec::new()),
                ),
                protected_sample(false, b"ijklm", rotated_kid),
            ]],
        );
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("sgpd") || format!("{error}").contains("sbgp"),
            "エラーが seig sample group を示すこと: {error}"
        );

        // cbcs の constant IV の track で constant IV を切り替える入力
        let file = build_protected_cmaf(
            &protected_sample_entry(
                *b"cbcs",
                tenc_box(1, 0, TEST_KID, Some(vec![0x80; 16]), Some((1, 9))),
            ),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![
                protected_sample(
                    true,
                    b"abcdefgh",
                    SampleEncryptionInfo {
                        iv: Vec::new(),
                        subsamples: Vec::new(),
                        kid: None,
                        constant_iv: None,
                    },
                ),
                protected_sample(
                    false,
                    b"ijklm",
                    SampleEncryptionInfo {
                        iv: Vec::new(),
                        subsamples: Vec::new(),
                        kid: None,
                        constant_iv: Some(vec![0x90; 16]),
                    },
                ),
            ]],
        );
        let error = scan_error_of(&file);
        assert!(
            format!("{error}").contains("sgpd") || format!("{error}").contains("sbgp"),
            "エラーが seig sample group を示すこと: {error}"
        );
    }

    /// chunk の CENC 情報の組み立てが不正な per-sample 情報を拒否すること
    ///
    /// `senc` の構造からは IV の長さが sample ごとに異なる入力を作れないため、
    /// [`SampleEncryptionInfo`] を手で組み立てて固定する。`kid` / `constant_iv` の `Some` は
    /// `seig` sample group で実効値が tenc の既定値と異なることを表す
    /// (draft-einarsson-moq-locmaf-02 §13.2)。
    #[test]
    fn build_chunk_cenc_rejects_invalid_sample_encryption_info() {
        let tenc = LocmafTencDefaults {
            default_is_protected: true,
            default_per_sample_iv_size: 8,
            default_constant_iv: Vec::new(),
            default_kid: TEST_KID,
            scheme_type: *b"cenc",
            default_crypt_byte_block: 0,
            default_skip_byte_block: 0,
        };

        // IV の長さが tenc の既定値と異なる
        let samples = vec![
            per_sample_encryption_info(&[1; 8], Vec::new()),
            per_sample_encryption_info(&[2; 7], Vec::new()),
        ];
        let error =
            build_chunk_cenc(&samples, &tenc).expect_err("IV の長さが違う入力を拒否すること");
        assert!(
            format!("{error}").contains("does not match tenc"),
            "エラーが IV の長さを示すこと: {error}"
        );

        // KID の変更
        let mut changed_kid = per_sample_encryption_info(&[1; 8], Vec::new());
        changed_kid.kid = Some([0x33; 16]);
        let error = build_chunk_cenc(&[changed_kid], &tenc)
            .expect_err("chunk 内で KID が変わる入力を拒否すること");
        assert!(
            format!("{error}").contains("KID or constant IV"),
            "エラーが KID の変更を示すこと: {error}"
        );

        // constant IV の変更
        let constant_iv_tenc = LocmafTencDefaults {
            default_per_sample_iv_size: 0,
            default_constant_iv: vec![0x80; 16],
            scheme_type: *b"cbcs",
            ..tenc
        };
        let mut changed_constant_iv = SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        };
        changed_constant_iv.constant_iv = Some(vec![0x90; 16]);
        let error = build_chunk_cenc(&[changed_constant_iv], &constant_iv_tenc)
            .expect_err("chunk 内で constant IV が変わる入力を拒否すること");
        assert!(
            format!("{error}").contains("KID or constant IV"),
            "エラーが constant IV の変更を示すこと: {error}"
        );
    }

    /// テスト用の任意種別の [`UnknownBox`] を作る
    fn make_test_unknown_box(box_name: [u8; 4], payload: &[u8]) -> UnknownBox {
        let size = u32::try_from(8 + payload.len()).expect("box のサイズが u32 に収まること");
        UnknownBox {
            box_type: BoxType::Normal(box_name),
            box_size: BoxSize::U32(size),
            payload: payload.to_vec(),
        }
    }

    /// sample_flags の解決順が仕様どおりであること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.1: sample_description_index は tfhd の値、無ければ
    /// trex の既定値。sample_flags は trun の first_sample_flags (その run の先頭 sample のみ)
    /// → trun の per-sample flags → tfhd の既定値 → trex の既定値の順に解決する。
    #[test]
    fn resolve_moof_metadata_follows_the_effective_value_order() {
        let trex = LocmafTrexDefaults {
            default_sample_description_index: 3,
            default_sample_duration: 3_000,
            default_sample_size: 5,
            default_sample_flags: 0x0200_0000,
        };
        let tfhd =
            |sample_description_index: Option<u32>, default_sample_flags: Option<u32>| TfhdBox {
                track_id: 1,
                base_data_offset: None,
                sample_description_index,
                default_sample_duration: None,
                default_sample_size: None,
                default_sample_flags: default_sample_flags.map(SampleFlags::new),
                duration_is_empty: false,
                default_base_is_moof: true,
            };
        let trun = |samples: TrunSamples, first_sample_flags: Option<u32>| TrunBox {
            data_offset: None,
            first_sample_flags: first_sample_flags.map(SampleFlags::new),
            samples,
        };
        let moof = |tfhd: TfhdBox, trun: TrunBox| MoofBox {
            mfhd_box: MfhdBox { sequence_number: 7 },
            traf_boxes: vec![TrafBox {
                tfhd_box: tfhd,
                tfdt_box: None,
                trun_boxes: vec![trun],
                unknown_boxes: Vec::new(),
            }],
            unknown_boxes: Vec::new(),
        };
        let per_sample = |flags: &[u32]| {
            TrunSamples::PerSample(
                flags
                    .iter()
                    .map(|flags| TrunSample {
                        duration: None,
                        size: None,
                        flags: Some(SampleFlags::new(*flags)),
                        composition_time_offset: None,
                    })
                    .collect(),
            )
        };

        // tfhd に sample_description_index が無ければ trex の既定値を使う。
        // CountOnly の run では先頭 sample だけ first_sample_flags を使い、残りは trex の既定値
        let (sequence_number, sample_description_index, sample_flags) = resolve_moof_metadata(
            &moof(
                tfhd(None, None),
                trun(TrunSamples::CountOnly(2), Some(0x1111_1111)),
            ),
            1,
            &trex,
        )
        .expect("moof のメタデータを解決できること");
        assert_eq!(sequence_number, 7, "mfhd の sequence number を使うこと");
        assert_eq!(
            sample_description_index, 3,
            "tfhd に値が無ければ trex の既定値を使うこと"
        );
        assert_eq!(
            sample_flags,
            vec![0x1111_1111, 0x0200_0000],
            "first_sample_flags は run の先頭 sample だけに使い、残りは trex の既定値にすること"
        );

        // per-sample flags より first_sample_flags が先
        let (_, _, sample_flags) = resolve_moof_metadata(
            &moof(
                tfhd(None, None),
                trun(per_sample(&[0x2222_2222, 0x3333_3333]), Some(0x1111_1111)),
            ),
            1,
            &trex,
        )
        .expect("moof のメタデータを解決できること");
        assert_eq!(
            sample_flags,
            vec![0x1111_1111, 0x3333_3333],
            "first_sample_flags を per-sample flags より優先すること"
        );

        // per-sample flags が無ければ tfhd の既定値
        let (_, _, sample_flags) = resolve_moof_metadata(
            &moof(
                tfhd(None, Some(0x4444_4444)),
                trun(TrunSamples::CountOnly(1), None),
            ),
            1,
            &trex,
        )
        .expect("moof のメタデータを解決できること");
        assert_eq!(
            sample_flags,
            vec![0x4444_4444],
            "per-sample flags が無ければ tfhd の既定値を使うこと"
        );

        // tfhd にも既定値が無ければ trex の既定値
        let (_, _, sample_flags) = resolve_moof_metadata(
            &moof(tfhd(None, None), trun(TrunSamples::CountOnly(1), None)),
            1,
            &trex,
        )
        .expect("moof のメタデータを解決できること");
        assert_eq!(
            sample_flags,
            vec![0x0200_0000],
            "tfhd にも既定値が無ければ trex の既定値を使うこと"
        );

        // tfhd に sample_description_index があればそちらを優先する
        let (_, sample_description_index, _) = resolve_moof_metadata(
            &moof(tfhd(Some(2), None), trun(TrunSamples::CountOnly(1), None)),
            1,
            &trex,
        )
        .expect("moof のメタデータを解決できること");
        assert_eq!(
            sample_description_index, 2,
            "tfhd の sample_description_index を優先すること"
        );

        // 別の track の traf は拒否する
        let mut wrong_track = moof(tfhd(None, None), trun(TrunSamples::CountOnly(1), None));
        wrong_track.traf_boxes[0].tfhd_box.track_id = 2;
        assert!(
            resolve_moof_metadata(&wrong_track, 1, &trex).is_err(),
            "別の track_id の traf はエラーになること"
        );
    }

    /// sample_flags の sample_depends_on を返す
    fn sample_flags_at(flags: u32) -> u32 {
        (flags >> 24) & 0b11
    }

    /// tfhd の base_data_offset がファイル先頭からの絶対値でもサンプル位置を解決できること
    ///
    /// CMAF は default-base-is-moof を使うが、他の muxer は base_data_offset を絶対値で
    /// 書くことがある。スライスのファイル先頭からの位置を demuxer に渡さないと、
    /// サンプルデータを誤った位置から切り出してしまう。
    #[test]
    fn scan_resolves_an_absolute_base_data_offset() {
        let mut file = build_test_cmaf(&[segment(
            true,
            vec![vec![sample(true, b"keyframe"), sample(false, b"delta")]],
        )]);
        let moof_range = first_moof_range(&file);
        let (mut moof, _) =
            MoofBox::decode(&file[moof_range.clone()]).expect("moof をデコードできること");
        let old_tfhd_size = moof.traf_boxes[0]
            .tfhd_box
            .encode_to_vec()
            .expect("tfhd をエンコードできること")
            .len();
        moof.traf_boxes[0].tfhd_box.base_data_offset = Some(moof_range.start as u64);
        moof.traf_boxes[0].tfhd_box.default_base_is_moof = false;
        let new_tfhd_size = moof.traf_boxes[0]
            .tfhd_box
            .encode_to_vec()
            .expect("tfhd をエンコードできること")
            .len();
        let difference = new_tfhd_size - old_tfhd_size;
        for trun in &mut moof.traf_boxes[0].trun_boxes {
            if let Some(offset) = trun.data_offset.as_mut() {
                *offset += i32::try_from(difference).expect("差分が i32 に収まること");
            }
        }
        let new_moof = moof.encode_to_vec().expect("moof をエンコードできること");
        file.splice(moof_range.clone(), new_moof);

        let scanned = scan(&file, CmafKind::Video).expect("CMAF を走査できること");
        let chunk = build_locmaf_chunk(&scanned.segments[0].chunks[0], &file, 0)
            .expect("LocmafChunk を組み立てられること");
        assert_eq!(
            &chunk.mdat_payload[..],
            b"keyframedelta".as_slice(),
            "base_data_offset が絶対値でもサンプルデータを正しく切り出すこと"
        );
    }

    /// 周回しても BMDT が 1 周分ずつ進み、decode timeline が巻き戻らないこと
    ///
    /// 末尾に達したら 1 周分のメディア尺が経過するまで待ち、次の周回の chunk の BMDT を
    /// 1 周分進める。進めないと同じ BMDT が繰り返し現れ、CMAF の decode timeline が
    /// 不連続になる。
    #[test]
    fn looping_advances_the_chunk_timestamps() {
        let file = build_test_cmaf(&[segment(
            true,
            vec![
                vec![sample(true, b"keyframe")],
                vec![sample(false, b"delta")],
            ],
        )]);
        let mut reader = CmafVideoReader::from_bytes(file).expect("リーダーを作れること");
        let stop = AtomicBool::new(false);
        let mut timestamps = Vec::new();
        for _ in 0..5 {
            let input = reader
                .reader
                .next_input_paced(&stop)
                .expect("chunk を読めること")
                .expect("停止していないこと");
            match input {
                LocmafInput::Chunk { chunk, .. } => {
                    timestamps.push(chunk.base_media_decode_time);
                }
                LocmafInput::RawBoxes { .. } => panic!("rawBoxes ではないこと"),
            }
        }
        assert_eq!(
            timestamps,
            vec![
                0,
                SAMPLE_DURATION as u64,
                2 * SAMPLE_DURATION as u64,
                3 * SAMPLE_DURATION as u64,
                4 * SAMPLE_DURATION as u64
            ],
            "周回ごとに BMDT が 1 周分ずつ進むこと"
        );
    }

    /// 周回時に rawBoxes の tfdt を box のサイズを変えずに書き換えること
    ///
    /// rawBoxes は他の box を byte 単位でそのまま運ぶため、周回時は tfdt の値だけを
    /// 進める。tfdt の位置は走査時に特定しておく。
    #[test]
    fn looping_rewrites_the_raw_boxes_tfdt_in_place() {
        let mut file = build_test_cmaf(&[segment(true, vec![vec![sample(true, b"keyframe")]])]);
        let moof_range = first_moof_range(&file);
        insert_at(&mut file, moof_range.end, &free_box(b"between"));
        let mut reader = CmafVideoReader::from_bytes(file).expect("リーダーを作れること");
        let stop = AtomicBool::new(false);
        let mut payloads = Vec::new();
        for _ in 0..2 {
            let input = reader
                .reader
                .next_input_paced(&stop)
                .expect("chunk を読めること")
                .expect("停止していないこと");
            match input {
                LocmafInput::RawBoxes { boxes, .. } => payloads.push(boxes),
                LocmafInput::Chunk { .. } => panic!("rawBoxes であること"),
            }
        }
        assert_eq!(payloads.len(), 2, "2 周分の chunk を読めること");
        assert_eq!(
            raw_boxes_tfdt(&payloads[0]),
            0,
            "1 周目の tfdt は入力のままであること"
        );
        assert_eq!(
            raw_boxes_tfdt(&payloads[1]),
            u64::from(SAMPLE_DURATION),
            "2 周目の tfdt は 1 周分進むこと"
        );
        // サイズを変えずに値だけを書き換えるため、box の並びは 1 周目と一致すること
        assert_eq!(
            payloads[0].len(),
            payloads[1].len(),
            "周回で rawBoxes のサイズが変わらないこと"
        );
    }

    /// ペーシングに使うメディア時刻に周回分の加算が入らないこと
    ///
    /// `loop_start` は周回ごとに 1 周分進むため、ここで `loop_offset` を足すと待ち時間が
    /// 周回ごとに累積する。`loop_offset` を設定した状態でも相対値が変わらないことを固定する。
    #[test]
    fn pacing_media_time_excludes_the_loop_offset() {
        let file = build_test_cmaf(&[segment(true, vec![vec![sample(true, b"keyframe")]])]);
        let mut reader = CmafVideoReader::from_bytes(file).expect("リーダーを作れること");
        let plan = &reader.reader.scanned.segments[0].chunks[0];
        assert_eq!(
            reader
                .reader
                .relative_media_time(plan)
                .expect("相対値を求めること"),
            0,
            "先頭 chunk の相対メディア時刻は 0 であること"
        );
        reader.reader.loop_offset = 10 * u64::from(SAMPLE_DURATION);
        assert_eq!(
            reader
                .reader
                .relative_media_time(plan)
                .expect("相対値を求めること"),
            0,
            "周回分の加算はペーシングの相対値に含めないこと"
        );
    }

    /// 64 bit の tfdt (version 1) を持つ rawBoxes でも周回時に値を書き換えられること
    ///
    /// tfdt の version 1 は値を 8 バイトで持つ。実在の fMP4 で一般的な形であり、
    /// rawBoxes の値の位置と幅を version に応じて扱えることを固定する。
    #[test]
    fn looping_rewrites_a_64_bit_tfdt() {
        let mut file = build_test_cmaf(&[segment(true, vec![vec![sample(true, b"keyframe")]])]);
        let moof_range = first_moof_range(&file);
        let (mut moof, _) =
            MoofBox::decode(&file[moof_range.clone()]).expect("moof をデコードできること");
        // tfdt を version 1 にする (値は 0 のまま)。サイズが 4 バイト増えるため、
        // mdat の位置を保つよう trun の data_offset を 4 バイト進める
        let tfdt = moof.traf_boxes[0]
            .tfdt_box
            .as_mut()
            .expect("tfdt を持つこと");
        tfdt.version = 1;
        for trun in &mut moof.traf_boxes[0].trun_boxes {
            if let Some(offset) = trun.data_offset.as_mut() {
                *offset += 4;
            }
        }
        let new_moof = moof.encode_to_vec().expect("moof をエンコードできること");
        // 元の moof を、4 バイト長い version 1 の moof に置き換える
        file.splice(moof_range.clone(), new_moof);
        // rawBoxes にするため free box を moof の直後に置く
        let moof_end = first_moof_range(&file).end;
        insert_at(&mut file, moof_end, &free_box(b"between"));

        let mut reader = CmafVideoReader::from_bytes(file).expect("リーダーを作れること");
        let stop = AtomicBool::new(false);
        let mut tfdt_values = Vec::new();
        for _ in 0..2 {
            let input = reader
                .reader
                .next_input_paced(&stop)
                .expect("chunk を読めること")
                .expect("停止していないこと");
            match input {
                LocmafInput::RawBoxes { boxes, .. } => {
                    tfdt_values.push(raw_boxes_tfdt(&boxes));
                }
                LocmafInput::Chunk { .. } => panic!("rawBoxes であること"),
            }
        }
        assert_eq!(
            tfdt_values,
            vec![0, u64::from(SAMPLE_DURATION)],
            "64 bit の tfdt でも周回分だけ値が進むこと"
        );
    }

    /// rawBoxes の payload から moof の tfdt を読む
    fn raw_boxes_tfdt(payload: &[u8]) -> u64 {
        let mut pos = 0;
        while let Some(top) = next_top_level_box(payload, pos).expect("box を走査できること")
        {
            if top.box_type == MoofBox::TYPE {
                let (moof, _) = MoofBox::decode(&payload[top.start..top.end])
                    .expect("moof をデコードできること");
                return moof.traf_boxes[0]
                    .tfdt_box
                    .as_ref()
                    .expect("tfdt を持つこと")
                    .base_media_decode_time;
            }
            pos = top.end;
        }
        panic!("payload に moof が無い");
    }

    /// テスト用の音声の編集リストを持つ muxer を作る
    fn muxer_with_audio_edit_list() -> Fmp4SegmentMuxer {
        Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            audio_track: TrackMetadata {
                edit_list: Some(EditList {
                    movie_timescale: NonZeroU32::new(1_000).expect("movie_timescale は非ゼロ"),
                    media_timescale: NonZeroU32::new(AUDIO_TIMESCALE)
                        .expect("media_timescale は非ゼロ"),
                    elst_box: ElstBox {
                        entries: vec![ElstEntry {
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
        .expect("音声の編集リスト付きの muxer を作成できること")
    }

    /// テスト用の音声 fMP4 を指定の muxer で組み立てる
    fn build_test_audio_cmaf_with_muxer(
        segments: &[TestSegment],
        entry: SampleEntry,
        timescale: u32,
        muxer: Fmp4SegmentMuxer,
    ) -> Vec<u8> {
        let mut muxer = muxer;
        let mut media = Vec::new();
        let mut first_sample = true;
        for segment in segments {
            if segment.styp {
                media.extend_from_slice(&styp_bytes());
            }
            for chunk in &segment.chunks {
                let mut payload = Vec::new();
                let mut samples = Vec::new();
                for sample in chunk {
                    samples.push(Sample {
                        track_kind: TrackKind::Audio,
                        sample_entry: if first_sample {
                            Some(entry.clone())
                        } else {
                            None
                        },
                        keyframe: sample.keyframe,
                        timescale: NonZeroU32::new(timescale)
                            .expect("timescale は非ゼロであること"),
                        duration: sample.duration,
                        composition_time_offset: None,
                        data_offset: payload.len() as u64,
                        data_size: sample.data.len(),
                        encryption_info: None,
                    });
                    payload.extend_from_slice(&sample.data);
                    first_sample = false;
                }
                let metadata = muxer
                    .create_media_segment_metadata(&samples)
                    .expect("メディアセグメントを組み立てられること");
                media.extend_from_slice(&metadata);
                media.extend_from_slice(&payload);
            }
        }
        let init = muxer
            .init_segment_bytes()
            .expect("初期化セグメントを組み立てられること");
        let mut file = init;
        file.extend_from_slice(&media);
        file
    }

    /// 音声 fMP4 の走査で init segment と media segment を切り出し、既定値を組み立てること
    ///
    /// draft-einarsson-moq-locmaf-02 §4.1 / §6 / §15.6: moov は単一の音声 trak を持ち、
    /// track_ID / mdhd.timescale / hdlr (`soun`) / trex の既定値 / elst の有無を
    /// 再構成の既定値にする。`styp` は CMAF segment (= MOQT group) の開始を表す。
    #[test]
    fn scan_audio_splits_segments_at_styp() {
        let file = build_test_opus_cmaf(&[
            segment(
                true,
                vec![
                    vec![audio_sample(true, b"opus0")],
                    vec![audio_sample(false, b"opus1")],
                ],
            ),
            segment(true, vec![vec![audio_sample(true, b"opus2")]]),
        ]);
        let scanned = scan(&file, CmafKind::Audio).expect("音声の CMAF を走査できること");

        // CMAF Header は先頭の ftyp + moov である
        assert_eq!(
            scanned.init_segment().len(),
            init_len(&file),
            "先頭の ftyp + moov を init segment にすること"
        );
        let defaults = scanned.track_defaults();
        assert_eq!(defaults.track_id, 1, "tkhd の track_ID を使うこと");
        assert_eq!(
            defaults.timescale, AUDIO_TIMESCALE,
            "mdhd の timescale を使うこと"
        );
        assert_eq!(
            defaults.handler_type, *b"soun",
            "音声 track の handler type は `soun` であること"
        );
        assert!(!defaults.has_edit_list, "elst が無いこと");
        assert_eq!(
            defaults.trex.default_sample_description_index, 1,
            "trex の既定値を使うこと"
        );
        assert!(
            defaults.tenc.is_none(),
            "平文の音声 track は CENC の既定値を持たないこと"
        );

        let info = scanned
            .info()
            .audio()
            .expect("音声トラックの情報を持つこと");
        assert_eq!(
            info.codec, "opus",
            "`Opus` を登録名 `opus` に正規化すること"
        );
        assert_eq!(
            info.samplerate, AUDIO_TIMESCALE,
            "sample entry の samplerate"
        );
        assert_eq!(info.channel_count, 1, "sample entry の channelcount");
        assert!(
            info.bitrate_kbps > 0,
            "全 sample から求めたビットレートを持つこと: {}",
            info.bitrate_kbps
        );

        assert_eq!(scanned.segments.len(), 2, "styp ごとに segment を切ること");
        assert_eq!(scanned.segments[0].chunks.len(), 2, "1 segment は 2 chunk");
        assert_eq!(scanned.segments[1].chunks.len(), 1, "2 segment は 1 chunk");
        assert_eq!(
            scanned.first_timestamp(),
            0,
            "先頭 sample の DTS を控えること"
        );
    }

    /// `styp` を持たない音声の入力は CMAF Header の直後から末尾までを 1 segment とすること
    #[test]
    fn scan_audio_without_styp_uses_one_segment() {
        let file = build_test_opus_cmaf(&[segment(
            false,
            vec![
                vec![audio_sample(true, b"a")],
                vec![audio_sample(false, b"b")],
            ],
        )]);
        let scanned = scan(&file, CmafKind::Audio).expect("styp の無い音声 CMAF を走査できること");
        assert_eq!(scanned.segments.len(), 1, "1 segment として扱うこと");
        assert_eq!(scanned.segments[0].chunks.len(), 2, "2 chunk を持つこと");
        assert!(
            scanned.segments[0].chunks[0].gen_boxes.is_empty(),
            "styp が無ければ genBox を持たないこと"
        );
    }

    /// mp4a (AAC-LC) の音声 track を受け付け、codec を `mp4a.40.2` にすること
    #[test]
    fn scan_audio_accepts_mp4a_and_reports_its_codec() {
        let file = build_test_mp4a_cmaf(&[segment(true, vec![vec![audio_sample(true, b"aac0")]])]);
        let scanned = scan(&file, CmafKind::Audio).expect("mp4a の CMAF を走査できること");
        let info = scanned
            .info()
            .audio()
            .expect("音声トラックの情報を持つこと");
        assert_eq!(
            info.codec, "mp4a.40.2",
            "esds の object type indication から codec を組み立てること"
        );
        assert_eq!(info.samplerate, AUDIO_TIMESCALE, "ASC のサンプリングレート");
        assert_eq!(info.channel_count, 1, "ASC のチャンネル数");
    }

    /// elst の有無から音声 track の `has_edit_list` を決めること
    ///
    /// draft-einarsson-moq-locmaf-02 §6 / §15.6: edts があっても elst を持たないことが
    /// あるため、edts の有無ではなく elst の有無で判定する。
    #[test]
    fn scan_audio_builds_has_edit_list_from_the_elst() {
        // elst がある
        let file = build_test_audio_cmaf_with_muxer(
            &[segment(true, vec![vec![audio_sample(true, b"a")]])],
            build_test_opus_entry(ChannelCount::Mono),
            AUDIO_TIMESCALE,
            muxer_with_audio_edit_list(),
        );
        assert!(
            scan(&file, CmafKind::Audio)
                .expect("elst 付きの音声 CMAF を走査できること")
                .track_defaults()
                .has_edit_list,
            "elst を持つ track は has_edit_list が真になること"
        );

        // edts はあるが elst が無い
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                moov.trak_boxes[0].edts_box = Some(EdtsBox {
                    elst_box: None,
                    unknown_boxes: Vec::new(),
                });
            },
        );
        assert!(
            !scan(&file, CmafKind::Audio)
                .expect("edts だけを持つ音声 CMAF を走査できること")
                .track_defaults()
                .has_edit_list,
            "edts があっても elst が無ければ has_edit_list は偽になること"
        );
    }

    /// 音声 track の canonical trun version が composition time offset だけで決まること
    ///
    /// draft-einarsson-moq-locmaf-02 §15.6: 映像 track は elst の有無でも version が変わるが、
    /// 音声など他の track は負の composition time offset を持つ chunk だけが version 1 になる。
    #[test]
    fn audio_trun_version_follows_the_composition_time_offsets() {
        let file = build_test_opus_cmaf(&[segment(
            true,
            vec![vec![audio_sample(true, b"a"), audio_sample(false, b"b")]],
        )]);
        let scanned = scan(&file, CmafKind::Audio).expect("音声の CMAF を走査できること");
        let defaults = scanned.track_defaults().clone();
        let chunk = build_locmaf_chunk(&scanned.segments[0].chunks[0], &file, 0)
            .expect("LocmafChunk を組み立てられること");

        // 音声は composition time offset が非負であり、elst が無くても version 0 になる
        let bytes = chunk
            .reconstruct(&defaults)
            .expect("audio chunk を再構成できること");
        assert_eq!(
            reconstructed_trun_version(&bytes),
            0,
            "負の offset が無い音声 track の trun version は 0 であること"
        );

        // elst を持っていても、音声の trun version は 0 のままである
        let elst_file = build_test_audio_cmaf_with_muxer(
            &[segment(true, vec![vec![audio_sample(true, b"a")]])],
            build_test_opus_entry(ChannelCount::Mono),
            AUDIO_TIMESCALE,
            muxer_with_audio_edit_list(),
        );
        let elst_scanned =
            scan(&elst_file, CmafKind::Audio).expect("elst 付きの音声 CMAF を走査できること");
        let elst_defaults = elst_scanned.track_defaults().clone();
        assert!(elst_defaults.has_edit_list, "elst を持つこと");
        let elst_chunk = build_locmaf_chunk(&elst_scanned.segments[0].chunks[0], &elst_file, 0)
            .expect("LocmafChunk を組み立てられること");
        let elst_bytes = elst_chunk
            .reconstruct(&elst_defaults)
            .expect("audio chunk を再構成できること");
        assert_eq!(
            reconstructed_trun_version(&elst_bytes),
            0,
            "elst を持つ音声 track でも trun version は 0 であること"
        );

        // 負の composition time offset を持つ chunk は version 1 になる
        let mut negative = chunk;
        negative.composition_time_offsets[0] = -1;
        let negative_bytes = negative
            .reconstruct(&defaults)
            .expect("負の offset を持つ audio chunk を再構成できること");
        assert_eq!(
            reconstructed_trun_version(&negative_bytes),
            1,
            "負の composition time offset を持つ音声 chunk の trun version は 1 であること"
        );
    }

    /// 再構成した CMAF chunk の trun version を返す
    ///
    /// ISO/IEC 14496-12 8.8.8: `trun` は FullBox であり、box header の直後の 1 バイトが
    /// version、続く 3 バイトが flags である。
    fn reconstructed_trun_version(bytes: &[u8]) -> u8 {
        let position = bytes
            .windows(4)
            .position(|window| window == b"trun")
            .expect("再構成した chunk に trun があること");
        bytes[position + 4]
    }

    /// 音声の full / delta header から再構成した sample が入力と一致すること
    ///
    /// draft-einarsson-moq-locmaf-02 §15: full / delta header から正規形の CMAF chunk を
    /// 再構成し、sample の timestamp / duration / size / データを復元できることを固定する。
    /// Opus と mp4a の両方で確かめる。
    #[test]
    fn locmaf_audio_objects_reconstruct_the_input_samples() {
        for file in [
            build_test_opus_cmaf(&[
                segment(
                    true,
                    vec![
                        vec![
                            audio_sample(true, b"opus-aa"),
                            audio_sample(false, b"opus-bb"),
                        ],
                        vec![audio_sample(false, b"opus-cc")],
                    ],
                ),
                segment(true, vec![vec![audio_sample(true, b"opus-dd")]]),
            ]),
            build_test_mp4a_cmaf(&[
                segment(
                    true,
                    vec![
                        vec![
                            audio_sample(true, b"aac-aa"),
                            audio_sample(false, b"aac-bb"),
                        ],
                        vec![audio_sample(false, b"aac-cc")],
                    ],
                ),
                segment(true, vec![vec![audio_sample(true, b"aac-dd")]]),
            ]),
        ] {
            let scanned = scan(&file, CmafKind::Audio).expect("音声の CMAF を走査できること");
            let defaults = scanned.track_defaults().clone();
            let mut demuxer = Fmp4SegmentDemuxer::new();
            demuxer
                .handle_init_segment(scanned.init_segment())
                .expect("CMAF Header を demuxer に渡せること");

            for segment in &scanned.segments {
                let mut encoder_state = LocmafGroupState::new(defaults.clone());
                let mut decoder_state = LocmafGroupState::new(defaults.clone());
                for (index, plan) in segment.chunks.iter().enumerate() {
                    let chunk = build_locmaf_chunk(plan, &file, 0)
                        .expect("LocmafChunk を組み立てられること");
                    let object = if index == 0 {
                        encoder_state
                            .encode_full(&chunk)
                            .expect("full header を組み立てられること")
                    } else {
                        encoder_state
                            .encode_delta(&chunk)
                            .expect("delta header を組み立てられること")
                    };
                    let expected_kind = if index == 0 {
                        LocmafHeaderKind::Full
                    } else {
                        LocmafHeaderKind::Delta
                    };
                    assert_eq!(
                        object.header_kind(),
                        Some(expected_kind),
                        "segment の先頭は full、以降は delta header であること"
                    );

                    let payload = object
                        .encode()
                        .expect("Object payload をエンコードできること");
                    let decoded = LocmafObject::decode(&payload)
                        .expect("Object payload をデコードできること");
                    let reconstructed_chunk = decoder_state
                        .apply(&decoded)
                        .expect("Object を参照状態へ適用できること")
                        .expect("moof を持つ Object であること");
                    let bytes = reconstructed_chunk
                        .reconstruct(&defaults)
                        .expect("CMAF chunk を再構成できること");
                    let samples = demuxer
                        .handle_media_segment(&bytes)
                        .expect("再構成した chunk を demux できること");
                    assert_eq!(
                        samples.len(),
                        plan.samples.len(),
                        "再構成した chunk の sample 数が一致すること"
                    );
                    for (sample, expected) in samples.iter().zip(&plan.samples) {
                        assert_eq!(
                            sample.timestamp, expected.timestamp,
                            "timestamp が一致すること"
                        );
                        assert_eq!(
                            sample.duration, expected.duration,
                            "duration が一致すること"
                        );
                        assert_eq!(
                            sample.data_size, expected.size as usize,
                            "sample の size が一致すること"
                        );
                        let offset = sample.data_offset as usize;
                        assert_eq!(
                            &bytes[offset..offset + sample.data_size],
                            &file[expected.data_range.clone()],
                            "sample のデータが一致すること"
                        );
                    }
                }
            }
        }
    }

    /// 音声の segment 先頭 chunk がキーフレームでない入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §3: group の境界は random access point に一致する。
    /// 音声も映像と同じく、segment の先頭 chunk の先頭 sample をキーフレームに限る。
    #[test]
    fn scan_audio_rejects_a_segment_that_does_not_start_with_a_keyframe() {
        let file = build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(false, b"a")]])]);
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("キーフレームで始まらない音声 segment はエラーになること");
        };
        assert!(
            format!("{error}").contains("keyframe"),
            "キーフレームに関するエラーであること: {error}"
        );
    }

    /// 音声の入力で handler が `soun` でないものを拒否すること
    #[test]
    fn scan_audio_rejects_a_handler_that_is_not_soun() {
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                moov.trak_boxes[0].mdia_box.hdlr_box.handler_type = *b"vide";
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("soun でない handler はエラーになること");
        };
        let text = format!("{error}");
        assert!(
            text.contains("handler type") && text.contains("only audio tracks are supported"),
            "音声 track だけを受け付けることが分かるエラーであること: {error}"
        );
    }

    /// 音声の入力で trak が複数あるものを拒否すること
    #[test]
    fn scan_audio_rejects_multiple_traks() {
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                let trak = moov.trak_boxes[0].clone();
                moov.trak_boxes.push(trak);
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("trak が複数ある音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("exactly one trak box"),
            "trak が 1 つであることが分かるエラーであること: {error}"
        );
    }

    /// 音声の入力で stsd の entry が複数あるものを拒否すること
    #[test]
    fn scan_audio_rejects_multiple_sample_entries() {
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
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
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("stsd の entry が複数ある音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("exactly one sample entry"),
            "stsd の entry が 1 つであることが分かるエラーであること: {error}"
        );
    }

    /// 音声の入力で trex が無いもの、track_ID が一致しないものを拒否すること
    #[test]
    fn scan_audio_rejects_broken_trex_defaults() {
        // trex が無い
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                let mvex = moov.mvex_box.as_mut().expect("mvex を持つこと");
                mvex.trex_boxes.clear();
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("trex が無い音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("exactly one trex box"),
            "trex が 1 つであることが分かるエラーであること: {error}"
        );

        // trex の track_ID が trak と一致しない
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                let mvex = moov.mvex_box.as_mut().expect("mvex を持つこと");
                mvex.trex_boxes[0].track_id = 99;
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("trex の track_ID が一致しない音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("does not match trak track_id"),
            "track_ID の不一致が分かるエラーであること: {error}"
        );
    }

    /// 音声の入力で保護された sample entry (`enca`) の cenc を受け付けること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1 / §13.2: 保護された音声 track は `enca` の
    /// `sinf` に `schm` と `schi.tenc` を持ち、per-sample IV を chunk ごとに運ぶ。内側の
    /// コーデックは `frma` が示し、平文と同じ `Opus` / `mp4a` に限る。per-sample IV の
    /// サイズは 8 と 16 の両方を受け付ける。
    #[test]
    fn scan_audio_accepts_a_cenc_protected_track() {
        for iv_size in [8u8, 16u8] {
            for (frma, expected_codec) in [(*b"Opus", "opus"), (*b"mp4a", "mp4a.40.2")] {
                let ivs: Vec<Vec<u8>> = vec![
                    (0..iv_size).collect(),
                    (0..iv_size).map(|value| value + iv_size).collect(),
                ];
                let file = build_protected_audio_cmaf(
                    &protected_audio_sample_entry(
                        frma,
                        *b"cenc",
                        tenc_box(1, iv_size, TEST_KID, None, None),
                    ),
                    vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
                    &[vec![
                        protected_sample(
                            true,
                            b"abcdefgh",
                            per_sample_encryption_info(&ivs[0], Vec::new()),
                        ),
                        protected_sample(
                            false,
                            b"ijklm",
                            per_sample_encryption_info(&ivs[1], Vec::new()),
                        ),
                    ]],
                );
                let scanned = scan(&file, CmafKind::Audio)
                    .expect("保護された音声の cenc の CMAF を走査できること");

                let tenc = scanned
                    .track_defaults()
                    .tenc
                    .as_ref()
                    .expect("保護された音声 track は tenc の既定値を持つこと");
                assert!(tenc.default_is_protected, "保護された track であること");
                assert_eq!(
                    tenc.default_per_sample_iv_size, iv_size,
                    "tenc の per-sample IV サイズを写すこと"
                );
                assert!(
                    tenc.default_constant_iv.is_empty(),
                    "per-sample IV の track は constant IV を持たないこと"
                );
                assert_eq!(tenc.default_kid, TEST_KID, "tenc の KID を写すこと");
                assert_eq!(tenc.scheme_type, *b"cenc", "schm の scheme_type を写すこと");

                let info = scanned
                    .info()
                    .audio()
                    .expect("保護された音声 track の情報を持つこと");
                assert_eq!(
                    info.codec, expected_codec,
                    "frma が指す内側のコーデックから codec を組み立てること"
                );
                assert_eq!(
                    info.samplerate, AUDIO_TIMESCALE,
                    "enca の samplerate を写すこと"
                );
                assert_eq!(info.channel_count, 1, "enca の channelcount を写すこと");

                let cenc = scanned.segments[0].chunks[0]
                    .cenc
                    .as_ref()
                    .expect("chunk が CENC 情報を持つこと");
                let mut expected_ivs = Vec::new();
                for iv in &ivs {
                    expected_ivs.extend_from_slice(iv);
                }
                assert_cenc(
                    &ExpectedCenc::PerSample {
                        per_sample_iv_size: iv_size,
                        initialization_vectors: expected_ivs,
                        subsample_map: None,
                    },
                    Some(cenc),
                );

                let protections = scanned.content_protections();
                assert_eq!(protections.len(), 1, "pssh ごとに 1 entry を作ること");
                let entry = &protections[0];
                assert_eq!(
                    entry.ref_id, "cp-audio-0",
                    "音声の refID が映像と衝突しない prefix であること"
                );
                assert_eq!(
                    entry.default_kids,
                    vec!["11111111-1111-1111-1111-111111111111".to_string()],
                    "defaultKID が tenc の KID の UUID 表記であること"
                );
                assert_eq!(entry.scheme, CmsfScheme::Cenc, "scheme が cenc であること");
                assert_eq!(
                    entry.drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                    "systemID が pssh の system_id の UUID 表記であること"
                );
                assert_eq!(
                    scanned.content_protection_ref_ids(),
                    Some(&["cp-audio-0".to_string()][..]),
                    "音声 track が全 entry の refID を参照すること"
                );
            }
        }
    }

    /// 音声の入力で保護された cbcs の sample entry を受け付けること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: cbcs は constant IV とパターンを CMAF Header に
    /// 置き、senc には per-sample IV を現さない。subsample map は senc に現れる。
    #[test]
    fn scan_audio_accepts_a_cbcs_protected_track_with_subsamples() {
        let constant_iv: Vec<u8> = (0x80..0x90).collect();
        let file = build_protected_audio_cmaf(
            &protected_audio_sample_entry(
                *b"Opus",
                *b"cbcs",
                tenc_box(1, 0, TEST_KID, Some(constant_iv.clone()), Some((1, 9))),
            ),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![
                protected_sample(
                    true,
                    b"abcdefgh",
                    SampleEncryptionInfo {
                        iv: Vec::new(),
                        subsamples: vec![Subsample {
                            bytes_of_clear_data: 5,
                            bytes_of_protected_data: 3,
                        }],
                        kid: None,
                        constant_iv: None,
                    },
                ),
                protected_sample(
                    false,
                    b"ijklm",
                    SampleEncryptionInfo {
                        iv: Vec::new(),
                        subsamples: Vec::new(),
                        kid: None,
                        constant_iv: None,
                    },
                ),
            ]],
        );
        let scanned =
            scan(&file, CmafKind::Audio).expect("保護された音声の cbcs の CMAF を走査できること");

        let tenc = scanned
            .track_defaults()
            .tenc
            .as_ref()
            .expect("保護された音声 track は tenc の既定値を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 0,
            "cbcs の per-sample IV サイズは 0 であること"
        );
        assert_eq!(
            tenc.default_constant_iv, constant_iv,
            "tenc の constant IV を写すこと"
        );
        assert_eq!(
            (tenc.default_crypt_byte_block, tenc.default_skip_byte_block),
            (1, 9),
            "tenc の pattern を写すこと"
        );
        assert_eq!(tenc.scheme_type, *b"cbcs", "scheme_type が cbcs であること");
        assert_eq!(
            scanned.content_protections()[0].scheme,
            CmsfScheme::Cbcs,
            "カタログの scheme が cbcs であること"
        );
        assert_cenc(
            &ExpectedCenc::SubsampleOnly(LocmafSubsampleMap {
                counts: vec![1, 0],
                bytes_of_clear_data: vec![5],
                bytes_of_protected_data: vec![3],
            }),
            scanned.segments[0].chunks[0].cenc.as_ref(),
        );
    }

    /// 音声の複数の pssh からシステムごとの Content Protection を作ること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): 1 つの track が複数の DRM
    /// システムを持つ場合、システムごとに 1 つの要素を作り、track は全ての `refID` を
    /// `contentProtectionRefIDs` に並べる。音声の `refID` は映像と衝突しない
    /// `cp-audio-` prefix を使う。
    #[test]
    fn scan_audio_builds_one_content_protection_per_pssh_box() {
        let file = build_protected_audio_cmaf(
            &protected_audio_sample_entry(*b"Opus", *b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![
                pssh_box(WIDEVINE_SYSTEM_ID, b"widevine"),
                pssh_box(PLAYREADY_SYSTEM_ID, b"playready"),
            ],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );
        let scanned =
            scan(&file, CmafKind::Audio).expect("複数の pssh を持つ音声の CMAF を走査できること");
        let protections = scanned.content_protections();
        assert_eq!(
            protections.len(),
            2,
            "DRM システムごとに 1 つの entry を作ること"
        );
        assert_eq!(
            protections[0].ref_id, "cp-audio-0",
            "1 番目の音声の refID であること"
        );
        assert_eq!(
            protections[1].ref_id, "cp-audio-1",
            "2 番目の音声の refID であること"
        );
        assert_eq!(
            protections[0].drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
            "1 番目の systemID が Widevine であること"
        );
        assert_eq!(
            protections[1].drm_system.system_id, "9a04f079-9840-4286-ab92-e65be0885f95",
            "2 番目の systemID が PlayReady であること"
        );
        assert_eq!(
            scanned.content_protection_ref_ids(),
            Some(&["cp-audio-0".to_string(), "cp-audio-1".to_string()][..]),
            "音声 track が全 entry の refID を参照すること"
        );
    }

    /// 保護された音声 chunk を LOCMAF で配信して戻すと CENC の情報が一致すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13 / §15.8: per-sample IV と subsample map を field で
    /// 運び、受信側が senc / saiz / saio を再構成する。per-sample IV あり / subsample のみ /
    /// 補助情報なしの 3 状態と、cenc 8 / 16 と cbcs の constant IV を固定する。音声は負の
    /// composition time offset を持たないため、再構成した trun は version 0 になる。
    #[test]
    fn protected_audio_chunks_round_trip_through_locmaf() {
        struct Case {
            name: &'static str,
            sample_entry: SampleEntry,
            chunks: Vec<Vec<TestProtectedSample>>,
            expected_cenc: Vec<ExpectedCenc>,
        }

        let cenc_iv8 =
            protected_audio_sample_entry(*b"Opus", *b"cenc", tenc_box(1, 8, TEST_KID, None, None));
        let cenc_iv16 =
            protected_audio_sample_entry(*b"mp4a", *b"cenc", tenc_box(1, 16, TEST_KID, None, None));
        let cbcs_subsample = protected_audio_sample_entry(
            *b"Opus",
            *b"cbcs",
            tenc_box(1, 0, TEST_KID, Some((0x80..0x90).collect()), Some((1, 9))),
        );
        let cbcs_full_sample = protected_audio_sample_entry(
            *b"Opus",
            *b"cbcs",
            tenc_box(1, 0, TEST_KID, Some((0x40..0x48).collect()), Some((1, 9))),
        );

        let cases = vec![
            Case {
                name: "cenc per-sample IV 8",
                sample_entry: cenc_iv8,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        per_sample_encryption_info(&[1; 8], Vec::new()),
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        per_sample_encryption_info(&[2; 8], Vec::new()),
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::PerSample {
                    per_sample_iv_size: 8,
                    initialization_vectors: [vec![1; 8], vec![2; 8]].concat(),
                    subsample_map: None,
                }],
            },
            Case {
                name: "cenc per-sample IV 16 with subsamples",
                sample_entry: cenc_iv16,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        per_sample_encryption_info(
                            &[0x11; 16],
                            vec![Subsample {
                                bytes_of_clear_data: 5,
                                bytes_of_protected_data: 3,
                            }],
                        ),
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        per_sample_encryption_info(&[0x22; 16], Vec::new()),
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::PerSample {
                    per_sample_iv_size: 16,
                    initialization_vectors: [vec![0x11; 16], vec![0x22; 16]].concat(),
                    subsample_map: Some(LocmafSubsampleMap {
                        counts: vec![1, 0],
                        bytes_of_clear_data: vec![5],
                        bytes_of_protected_data: vec![3],
                    }),
                }],
            },
            Case {
                name: "cbcs constant IV with subsamples",
                sample_entry: cbcs_subsample,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: vec![Subsample {
                                bytes_of_clear_data: 5,
                                bytes_of_protected_data: 3,
                            }],
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: Vec::new(),
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::SubsampleOnly(LocmafSubsampleMap {
                    counts: vec![1, 0],
                    bytes_of_clear_data: vec![5],
                    bytes_of_protected_data: vec![3],
                })],
            },
            Case {
                name: "cbcs constant IV without subsamples",
                sample_entry: cbcs_full_sample,
                chunks: vec![vec![
                    protected_sample(
                        true,
                        b"abcdefgh",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: Vec::new(),
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                    protected_sample(
                        false,
                        b"ijklm",
                        SampleEncryptionInfo {
                            iv: Vec::new(),
                            subsamples: Vec::new(),
                            kid: None,
                            constant_iv: None,
                        },
                    ),
                ]],
                expected_cenc: vec![ExpectedCenc::None],
            },
        ];

        for case in cases {
            let file = build_protected_audio_cmaf(
                &case.sample_entry,
                vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
                &case.chunks,
            );
            let scanned =
                scan(&file, CmafKind::Audio).expect("保護された音声の CMAF を走査できること");
            let defaults = scanned.track_defaults().clone();
            let mut demuxer = Fmp4SegmentDemuxer::new();
            demuxer
                .handle_init_segment(scanned.init_segment())
                .expect("CMAF Header を demuxer に渡せること");

            let mut encoder_state = LocmafGroupState::new(defaults.clone());
            let mut decoder_state = LocmafGroupState::new(defaults.clone());
            for (index, plan) in scanned.segments[0].chunks.iter().enumerate() {
                let chunk =
                    build_locmaf_chunk(plan, &file, 0).expect("LocmafChunk を組み立てられること");
                let object = if index == 0 {
                    encoder_state
                        .encode_full(&chunk)
                        .expect("full header を組み立てられること")
                } else {
                    encoder_state
                        .encode_delta(&chunk)
                        .expect("delta header を組み立てられること")
                };
                let payload = object
                    .encode()
                    .expect("Object payload をエンコードできること");
                let decoded =
                    LocmafObject::decode(&payload).expect("Object payload をデコードできること");
                let reconstructed_chunk = decoder_state
                    .apply(&decoded)
                    .expect("Object を参照状態へ適用できること")
                    .expect("moof を持つ Object であること");
                assert_cenc(
                    &case.expected_cenc[index],
                    reconstructed_chunk.cenc.as_ref(),
                );

                let bytes = reconstructed_chunk
                    .reconstruct(&defaults)
                    .expect("CMAF chunk を再構成できること");
                assert_eq!(
                    reconstructed_trun_version(&bytes),
                    0,
                    "負の composition time offset が無い音声の trun version は 0 であること ({})",
                    case.name
                );
                let samples = demuxer
                    .handle_media_segment(&bytes)
                    .expect("再構成した chunk を demux できること");
                assert_eq!(
                    samples.len(),
                    case.chunks[index].len(),
                    "再構成した chunk の sample 数が一致すること ({})",
                    case.name
                );
                for (sample, expected) in samples.iter().zip(&case.chunks[index]) {
                    assert_eq!(
                        sample.encryption_info.as_ref(),
                        Some(&expected.encryption_info),
                        "CENC の情報が往復で保たれること ({})",
                        case.name
                    );
                    let offset = sample.data_offset as usize;
                    assert_eq!(
                        &bytes[offset..offset + sample.data_size],
                        expected.data.as_slice(),
                        "sample のデータが一致すること ({})",
                        case.name
                    );
                }
            }
        }
    }

    /// 保護された音声 track の tenc と sample entry の不正を英語のエラーにすること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `tenc.default_isProtected = 1`、0 / 8 / 16 の
    /// per-sample IV サイズ、`schm.scheme_type` が保護スキームを示す。draft-ietf-moq-cmsf-02
    /// §5.2.1.3 が許容する scheme は cenc / cbcs だけであり、内側のコーデックは `frma` が
    /// 示す。
    #[test]
    fn scan_audio_rejects_invalid_protected_sample_entries() {
        let base = build_protected_audio_cmaf(
            &protected_audio_sample_entry(*b"Opus", *b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );

        // tenc の default_is_protected = 0
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                && let Some(tenc_box) = enca_box
                    .sinf_box
                    .schi_box
                    .as_mut()
                    .and_then(|schi_box| schi_box.tenc_box.as_mut())
            {
                tenc_box.default_is_protected = 0;
            }
        });
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("default_is_protected が 0 の音声の入力を拒否すること");
        };
        assert!(
            format!("{error}").contains("default_is_protected is 0"),
            "エラーが tenc の既定値を示すこと: {error}"
        );

        // schm の scheme_type が cbc1
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                && let Some(schm_box) = enca_box.sinf_box.schm_box.as_mut()
            {
                schm_box.scheme_type = *b"cbc1";
            }
        });
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("cbc1 の音声の入力を拒否すること");
        };
        assert!(
            format!("{error}").contains("unsupported protection scheme"),
            "エラーが保護スキームを示すこと: {error}"
        );

        // frma が Opus / mp4a 以外
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
            {
                enca_box.sinf_box.frma_box.data_format = *b"fLaC";
            }
        });
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("frma が Opus / mp4a 以外の音声の入力を拒否すること");
        };
        assert!(
            format!("{error}").contains("frma is 'fLaC'"),
            "エラーが内側のコーデックを示すこと: {error}"
        );

        // init segment の stbl に sgpd を持つ入力
        //
        // draft-einarsson-moq-locmaf-02 §13.2: sgpd / sbgp による chunk 内の KID 変更は
        // 対象外であり、素の CMAF packaging を使う MUST がある。音声でも同じ規則を使う。
        let file = rewrite_moov(&base, |moov| {
            moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .unknown_boxes
                .push(make_test_unknown_box(*b"sgpd", &[0u8; 4]));
        });
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("sgpd を持つ保護された音声の入力を拒否すること");
        };
        assert!(
            format!("{error}").contains("plain CMAF packaging is required"),
            "エラーが素の CMAF packaging を求めること: {error}"
        );

        // schm / tenc が無い入力は encoder が作れないため、moov をデコードしたまま
        // build_track_defaults に渡す (EncvBox / EncaBox の encode は CENC の保護情報を要求する)
        let mut moov = decoded_moov(&base);
        if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
        {
            enca_box.sinf_box.schm_box = None;
            enca_box.sinf_box.schi_box = None;
        }
        let error = build_track_defaults(&moov, CmafKind::Audio)
            .map(|(defaults, _)| defaults)
            .expect_err("schm の無い音声の保護 sample entry を拒否すること");
        assert!(
            format!("{error}").contains("without a schm box"),
            "エラーが schm の欠如を示すこと: {error}"
        );

        let mut moov = decoded_moov(&base);
        if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
            .mdia_box
            .minf_box
            .stbl_box
            .stsd_box
            .entries[0]
            && let Some(schi_box) = enca_box.sinf_box.schi_box.as_mut()
        {
            schi_box.tenc_box = None;
        }
        let error = build_track_defaults(&moov, CmafKind::Audio)
            .map(|(defaults, _)| defaults)
            .expect_err("tenc の無い音声の保護 sample entry を拒否すること");
        assert!(
            format!("{error}").contains("without a tenc box"),
            "エラーが tenc の欠如を示すこと: {error}"
        );

        // Opus の `enca` が `dOps` を持たない入力
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
            {
                enca_box
                    .unknown_boxes
                    .retain(|unknown_box| unknown_box.box_type != DopsBox::TYPE);
            }
        });
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("Opus の enca が dOps を持たない入力を拒否すること");
        };
        assert!(
            format!("{error}").contains("has no dOps box"),
            "エラーが dOps の欠如を示すこと: {error}"
        );

        // `dOps` の出力チャンネル数と `channelcount` が食い違う入力
        let file = rewrite_moov(&base, |moov| {
            if let SampleEntry::Enca(enca_box) = &mut moov.trak_boxes[0]
                .mdia_box
                .minf_box
                .stbl_box
                .stsd_box
                .entries[0]
                && let Some(index) = enca_box
                    .unknown_boxes
                    .iter()
                    .position(|unknown_box| unknown_box.box_type == DopsBox::TYPE)
            {
                let bytes = enca_box.unknown_boxes[index]
                    .encode_to_vec()
                    .expect("dOps box をエンコードできること");
                let (mut dops_box, _) = DopsBox::decode(&bytes).expect("dOps box を読めること");
                dops_box.output_channel_count = 2;
                enca_box.unknown_boxes[index] = unknown_box_of(&dops_box);
            }
        });
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("dOps の出力チャンネル数が食い違う入力を拒否すること");
        };
        assert!(
            format!("{error}").contains("dOps output channel count"),
            "エラーが dOps の出力チャンネル数を示すこと: {error}"
        );

        // 映像 track の stsd が `enca` の入力を拒否する
        let file = rewrite_moov(
            &build_test_cmaf(&[segment(true, vec![vec![sample(true, b"a")]])]),
            |moov| {
                moov.trak_boxes[0]
                    .mdia_box
                    .minf_box
                    .stbl_box
                    .stsd_box
                    .entries[0] = protected_audio_sample_entry(
                    *b"Opus",
                    *b"cenc",
                    tenc_box(1, 8, TEST_KID, None, None),
                );
            },
        );
        let Err(error) = scan(&file, CmafKind::Video) else {
            panic!("映像 track の enca を拒否すること");
        };
        assert!(
            format!("{error}").contains("only 'encv' is supported"),
            "エラーが映像 track の sample entry を示すこと: {error}"
        );
    }

    /// pssh を持たない保護された音声 track を、`--drm-system clearkey` のときだけ
    /// `tenc.default_kid` から合成した version 1 の PSSH box で通知すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.4: ClearKey の pssh は version 1、Common System ID、
    /// KID リストを持つ SHOULD の値である。システムを指定しない入力を ClearKey と
    /// 最初の `moof` から `senc` / `saiz` / `saio` を取り除く
    ///
    /// 保護された sample entry を持ちながら sample の暗号化情報を運ばない media segment を
    /// 作るために使う。`TrafBox` は `senc` / `saiz` / `saio` を未知の box として保持するため、
    /// moof を decode して未知の box を絞り、encode し直す。
    fn remove_senc_from_the_first_moof(file: &[u8]) -> Vec<u8> {
        let mut result = Vec::with_capacity(file.len());
        let mut pos = 0;
        let mut removed = false;
        while pos + 8 <= file.len() {
            let size = u32::from_be_bytes([file[pos], file[pos + 1], file[pos + 2], file[pos + 3]])
                as usize;
            if size < 8 || pos + size > file.len() {
                break;
            }
            let box_type = &file[pos + 4..pos + 8];
            if box_type == b"moof" && !removed {
                let (mut moof, _) = MoofBox::decode(&file[pos..pos + size])
                    .expect("テスト用の moof を decode できること");
                for traf in &mut moof.traf_boxes {
                    traf.unknown_boxes.retain(|unknown| {
                        !matches!(
                            unknown.box_type,
                            BoxType::Normal(name)
                                if name == *b"senc" || name == *b"saiz" || name == *b"saio"
                        )
                    });
                }
                let encoded = moof
                    .encode_to_vec()
                    .expect("テスト用の moof を encode できること");
                result.extend_from_slice(&encoded);
                removed = true;
            } else {
                result.extend_from_slice(&file[pos..pos + size]);
            }
            pos += size;
        }
        result.extend_from_slice(&file[pos..]);
        assert!(removed, "テスト用の入力に moof があること");
        result
    }

    /// per-sample IV の必要な保護 track で sample の暗号化情報が無い入力を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `tenc.default_per_sample_iv_size` が 8 / 16 の
    /// track は、各 sample の IV を `senc` (CMAF の sample auxiliary information) で運ぶ。
    /// `senc` を欠いた media segment は再構成できないため、入力の時点で英語のエラーにする。
    #[test]
    fn scan_audio_rejects_a_protected_chunk_without_sample_encryption() {
        let base = build_protected_audio_cmaf(
            &protected_audio_sample_entry(*b"Opus", *b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );

        let file = remove_senc_from_the_first_moof(&base);
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("per-sample IV が必要な track で senc の無い media segment はエラーになること");
        };
        assert!(
            !format!("{error}").is_empty(),
            "エラーに理由が含まれること: {error}"
        );
    }

    /// `pssh` を持たない保護音声に `--drm-system clearkey` を指定すると PSSH box を合成すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.4 (ClearKey content protection): ClearKey の `pssh` は
    /// version 1、W3C Common SystemID、KID
    /// リストを持つ SHOULD の値である。`tenc.default_kid` から合成し、システムを指定しない
    /// 入力は ClearKey と誤って通知しない。
    #[test]
    fn scan_audio_synthesizes_a_clearkey_pssh_box_when_no_pssh() {
        let file = build_protected_audio_cmaf(
            &protected_audio_sample_entry(*b"Opus", *b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            Vec::new(),
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );

        let Err(error) = scan_with_drm(&file, CmafKind::Audio, DrmOptions::default()) else {
            panic!("pssh の無い保護された音声 track はシステム未指定ではエラーになること");
        };
        assert!(
            format!("{error}").contains("no pssh box"),
            "エラーが pssh の欠如を示すこと: {error}"
        );

        let scanned = scan_with_drm(
            &file,
            CmafKind::Audio,
            DrmOptions {
                system: Some(DrmSystem::ClearKey),
                la_url: None,
                cert_url: None,
            },
        )
        .expect("ClearKey として合成した音声の Content Protection を組み立てられること");
        let entry = &scanned.content_protections()[0];
        assert_eq!(
            entry.ref_id, "cp-audio-0",
            "音声の refID が規則どおりであること"
        );
        assert_eq!(
            entry.drm_system.system_id, "e2719d58-a985-b3c9-781a-b030af78d30e",
            "カタログの systemID が DASH-IF Clear Key の値であること"
        );
        assert_eq!(
            scanned.content_protection_ref_ids(),
            Some(&["cp-audio-0".to_string()][..]),
            "音声 track が合成した entry を参照すること"
        );

        // 合成した PSSH box の形式を確かめる
        let bytes = Base64::decode_vec(
            entry
                .drm_system
                .pssh
                .as_deref()
                .expect("合成した pssh を持つこと"),
        )
        .expect("pssh が Base64 であること");
        let (pssh_box, _) = PsshBox::decode(&bytes).expect("pssh を PSSH box に戻せること");
        assert_eq!(pssh_box.version, 1, "version 1 であること");
        assert_eq!(
            pssh_box.system_id,
            [
                0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2,
                0xfb, 0x4b,
            ],
            "pssh の systemID が W3C Common SystemID であること"
        );
        assert_eq!(
            pssh_box.kids,
            vec![TEST_KID],
            "KID リストが tenc.default_kid であること"
        );
        assert!(
            pssh_box.data.is_empty(),
            "system ID と KID リストだけを持つこと"
        );
    }

    /// 音声の入力で samplerate が 0 のものを拒否すること
    #[test]
    fn scan_audio_rejects_a_sampling_rate_of_zero() {
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                let SampleEntry::Opus(opus) = &mut moov.trak_boxes[0]
                    .mdia_box
                    .minf_box
                    .stbl_box
                    .stsd_box
                    .entries[0]
                else {
                    panic!("Opus の sample entry であること");
                };
                opus.audio.samplerate = FixedPointNumber::new(0, 0);
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("samplerate が 0 の音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("sampling rate of 0"),
            "samplerate が 0 であることが分かるエラーであること: {error}"
        );
    }

    /// 音声の入力で channelcount が 0 のものを拒否すること
    #[test]
    fn scan_audio_rejects_a_channel_count_of_zero() {
        let file = rewrite_moov(
            &build_test_mp4a_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                let SampleEntry::Mp4a(mp4a) = &mut moov.trak_boxes[0]
                    .mdia_box
                    .minf_box
                    .stbl_box
                    .stsd_box
                    .entries[0]
                else {
                    panic!("mp4a の sample entry であること");
                };
                mp4a.audio.channelcount = 0;
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("channelcount が 0 の音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("channel count of 0"),
            "channelcount が 0 であることが分かるエラーであること: {error}"
        );
    }

    /// Opus の `dOps` と `channelcount` が食い違う入力を拒否すること
    ///
    /// Opus in ISOBMFF のバインディングは `OutputChannelCount` と `channelcount` を同じ値に
    /// する。食い違うと受信側の OpusHead とカタログの channelConfig が食い違うため、
    /// この publisher は起動時に拒否する (実装判断)。
    #[test]
    fn scan_audio_rejects_an_opus_channel_count_mismatch() {
        let file = rewrite_moov(
            &build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]),
            |moov| {
                let SampleEntry::Opus(opus) = &mut moov.trak_boxes[0]
                    .mdia_box
                    .minf_box
                    .stbl_box
                    .stsd_box
                    .entries[0]
                else {
                    panic!("Opus の sample entry であること");
                };
                opus.dops_box.output_channel_count = 2;
            },
        );
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("dOps と channelcount が食い違う音声の入力はエラーになること");
        };
        assert!(
            format!("{error}").contains("dOps output channel count"),
            "dOps のチャンネル数が食い違うことが分かるエラーであること: {error}"
        );
    }

    /// 音声の入力でも init segment の後の ftyp / moov を拒否すること
    ///
    /// draft-einarsson-moq-locmaf-02 §6: CMAF Header は 1 つだけである。
    #[test]
    fn scan_audio_rejects_another_init_segment_after_the_header() {
        let mut file = build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]);
        let init = file[..init_len(&file)].to_vec();
        file.extend_from_slice(&init);
        let Err(error) = scan(&file, CmafKind::Audio) else {
            panic!("init segment の後の moov はエラーになること");
        };
        assert!(
            format!("{error}").contains("another ftyp / moov box after the init segment"),
            "init segment が 1 つであることが分かるエラーであること: {error}"
        );
    }

    /// 音声の rawBoxes で運ぶ chunk を検出すること
    ///
    /// draft-einarsson-moq-locmaf-02 §8.4: moof と mdat の間に box を持つ chunk は、moof より
    /// 前の box も含めて rawBoxes で運ぶ。音声でも同じ規則を使う。
    #[test]
    fn scan_audio_marks_boxes_between_moof_and_mdat_as_raw_boxes() {
        let mut file = build_test_opus_cmaf(&[segment(
            true,
            vec![
                vec![audio_sample(true, b"a")],
                vec![audio_sample(false, b"b")],
            ],
        )]);
        let moof_range = first_moof_range(&file);
        insert_at(&mut file, moof_range.end, &free_box(b"between"));

        let scanned =
            scan(&file, CmafKind::Audio).expect("rawBoxes で運べる音声 chunk を走査できること");
        assert!(
            scanned.segments[0].chunks[0].raw_boxes,
            "moof と mdat の間の box を持つ chunk は rawBoxes にすること"
        );
        assert!(
            !scanned.segments[0].chunks[1].raw_boxes,
            "moof と mdat の間に box が無ければ rawBoxes にしないこと"
        );
    }

    /// 音声リーダーが segment (と周回) の境界で group を開始すること
    ///
    /// draft-einarsson-moq-locmaf-02 §3: 1 group = 1 CMAF segment である。周回して先頭へ
    /// 戻ったときも先頭 chunk が新しい group を開始する。
    #[test]
    fn audio_reader_starts_a_group_at_every_segment() {
        let file = build_test_opus_cmaf(&[
            segment(true, vec![vec![audio_sample(true, b"a")]]),
            segment(true, vec![vec![audio_sample(true, b"b")]]),
        ]);
        let mut reader = CmafAudioReader::from_bytes(file, DrmOptions::default())
            .expect("音声リーダーを作れること");
        let stop = AtomicBool::new(false);
        let mut starts_groups = Vec::new();
        for _ in 0..4 {
            let input = reader
                .reader
                .next_input_paced(&stop)
                .expect("音声 chunk を読めること")
                .expect("停止していないこと");
            starts_groups.push(input.starts_group());
        }
        assert_eq!(
            starts_groups,
            vec![true, true, true, true],
            "segment の境界と周回の境界で group を開始すること"
        );
    }

    /// 音声リーダーの track 情報と init segment が走査結果と一致すること
    #[test]
    fn audio_reader_exposes_track_defaults_and_init_segment() {
        let file = build_test_opus_cmaf(&[segment(true, vec![vec![audio_sample(true, b"a")]])]);
        let reader = CmafAudioReader::from_bytes(file.clone(), DrmOptions::default())
            .expect("音声リーダーを作れること");
        assert_eq!(
            reader.info().codec,
            "opus",
            "カタログに載せる codec を返すこと"
        );
        assert_eq!(
            reader.track_defaults().handler_type,
            *b"soun",
            "音声 track の handler type を返すこと"
        );
        assert_eq!(
            reader.init_segment(),
            &file[..init_len(&file)],
            "先頭の ftyp + moov を init segment として返すこと"
        );
        assert_eq!(
            reader.timescale(),
            AUDIO_TIMESCALE,
            "track の timescale を返すこと"
        );
        assert_eq!(reader.first_timestamp(), 0, "先頭 sample の DTS を返すこと");
    }

    /// 保護された音声リーダーが tenc と Content Protection を公開すること
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 / §5.2.2: 保護された音声 track はカタログ root の
    /// entry を `contentProtectionRefIDs` で参照する。配信経路は映像リーダーと同じ形の
    /// accessor から値を受け取る。
    #[test]
    fn protected_audio_reader_exposes_content_protections() {
        let file = build_protected_audio_cmaf(
            &protected_audio_sample_entry(*b"Opus", *b"cenc", tenc_box(1, 8, TEST_KID, None, None)),
            vec![pssh_box(WIDEVINE_SYSTEM_ID, b"widevine")],
            &[vec![protected_sample(
                true,
                b"abcdefgh",
                per_sample_encryption_info(&[0; 8], Vec::new()),
            )]],
        );
        let reader = CmafAudioReader::from_bytes(file, DrmOptions::default())
            .expect("音声リーダーを作れること");
        assert!(
            reader.track_defaults().tenc.is_some(),
            "保護された音声 track は tenc の既定値を持つこと"
        );
        assert_eq!(
            reader.content_protections().len(),
            1,
            "pssh ごとに 1 entry を公開すること"
        );
        assert_eq!(
            reader.content_protections()[0].ref_id,
            "cp-audio-0",
            "音声の refID が映像と衝突しない prefix であること"
        );
        assert_eq!(
            reader.content_protection_ref_ids(),
            Some(&["cp-audio-0".to_string()][..]),
            "保護された音声 track の refID を公開すること"
        );
        assert!(
            !reader.drm_options_were_ignored(),
            "保護された track では DRM オプションを無視しないこと"
        );
    }
}
