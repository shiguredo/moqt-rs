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
mod tests;
