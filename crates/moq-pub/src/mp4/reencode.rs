//! MP4 ファイルの再エンコード配信のリーダー
//!
//! MP4 の映像 / 音声トラックをデコードし、パイプラインへ PCM と生フレームを供給する。
//! 実時間ペーシングは行わず、パイプラインのチャネルが満杯の場合は送信側で待機する
//! (バックプレッシャー)。実時間より遅れて配信されることを許容する。
//!
//! 映像はデコード順 (DTS) でデコーダへ入力し、表示順 (PTS) でパイプラインへ供給する。
//! B フレームを含む MP4 を許容するため、デコード結果は PTS の小さい順に取り出す。
//! ループの周期は映像と音声のトラック尺の最大値とし、各トラックは周期の先頭から再開する。

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use shiguredo_audio_device::{AudioFormat, AudioFrameOwned};
use shiguredo_mp4::Decode;
use shiguredo_mp4::TrackKind;
use shiguredo_mp4::boxes::{ElstEntry, MoovBox, SampleEntry, UnknownBox};
use shiguredo_mp4::demux::Mp4FileDemuxer;
use shiguredo_video_device::{PixelFormat as VideoPixelFormat, VideoFrameOwned};
use tokio::sync::mpsc;

use moq_codec::DecodedVideoFrame;
use moq_codec::av1::Av1Decoder;
#[cfg(target_os = "macos")]
use moq_codec::h264::H264Decoder;
#[cfg(target_os = "macos")]
use moq_codec::h265::H265Decoder;
use moq_codec::opus::OpusDecoder;

use crate::decoder::{VideoDecoder, interleave_uv};
use crate::error::{Error, Result};
use crate::pipeline::{AudioInput, VideoInput};

use super::{
    Mp4VideoCodec, ReaderGuard, av1_payload_with_sequence_header, average_fps,
    send_with_backpressure, video_codec_and_config,
};

/// 音声のサンプリングレート (Hz)
const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 音声のチャンネル数 (mono)
const AUDIO_CHANNELS: u8 = 1;
/// 1 フレームあたりのサンプル数 (20 ms)
const AUDIO_SAMPLES_PER_FRAME: usize = 960;

/// 再エンコード配信に使う映像トラック情報
#[derive(Debug)]
pub struct VideoInfo {
    /// 映像幅 (px)
    pub width: u32,
    /// 映像高さ (px)
    pub height: u32,
    /// 平均フレームレート (四捨五入)
    pub fps: u32,
    /// タイムスケール (1 秒あたりの timestamp 単位数)
    pub timescale: u64,
}

/// 再エンコード配信に使う音声トラック情報
#[derive(Debug)]
pub struct AudioInfo {
    /// タイムスケール (1 秒あたりの timestamp 単位数)
    pub timescale: u64,
}

/// 映像トラックの内部情報
struct VideoTrack {
    track_id: u32,
    codec: Mp4VideoCodec,
    /// デコーダ設定 (avcC / hvcC のレコード本体、AV1 は config OBUs)
    config: Vec<u8>,
    /// 映像幅 (px)
    width: u32,
    /// 映像高さ (px)
    height: u32,
    /// 平均フレームレート (四捨五入)
    fps: u32,
    timescale: u64,
    /// トラックの尺 (DTS 順の最終サンプルと表示終端の大きい方)
    duration: u64,
    /// 1 周分の表示順 PTS 列 (昇順)
    display_pts: Vec<u64>,
}

/// 音声トラックの内部情報 (Opus のみ)
struct AudioTrack {
    track_id: u32,
    timescale: u64,
    /// トラックの尺 (最終サンプルの timestamp + duration)
    duration: u64,
    /// 先頭で読み飛ばすサンプル数 (RFC 7845 §4.2 Pre-skip)
    pre_skip: u32,
}

/// demux した 1 サンプル分の供給データ
struct ReencodeSample {
    /// 映像トラックのサンプルかどうか
    is_video: bool,
    /// サンプルのタイムスタンプ (DTS、トラックの timescale 単位)
    timestamp: u64,
    /// コンポジション時間オフセット (トラックの timescale 単位)
    composition_time_offset: Option<i64>,
    /// キーフレームかどうか
    keyframe: bool,
    /// 圧縮済みビットストリーム
    data: Vec<u8>,
}

/// デコード入力の PTS を表示順で出力フレームへ対応付ける待ち行列
///
/// B フレームを含む MP4 はデコード順 (DTS) と表示順 (PTS) が異なるため、デコード入力の
/// PTS を登録しておき、デコーダが表示順に出力するフレームへ最小値から順に割り当てる。
struct PtsQueue {
    heap: BinaryHeap<Reverse<u64>>,
}

impl PtsQueue {
    /// PTS 待ち行列を作る
    fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
        }
    }

    /// 入力サンプルの PTS を登録する
    ///
    /// 0 フレームを返した入力の PTS も登録し、次に出力されたフレームへ引き継ぐ。
    fn push_input(&mut self, pts: u64) {
        self.heap.push(Reverse(pts));
    }

    /// 出力フレーム 1 個分の PTS を表示順 (最小値) で取り出す
    fn take_output(&mut self) -> Option<u64> {
        self.heap.pop().map(|Reverse(pts)| pts)
    }

    /// 次に取り出される PTS を確認する (取り出さない)
    ///
    /// デコーダがサンプルの供給なしにフレームを吐き出したとき (遅延フレームの吐き出し) に、
    /// そのフレームへ対応付ける PTS を決めるために使う。
    fn peek_output(&self) -> Option<u64> {
        self.heap.peek().map(|Reverse(pts)| *pts)
    }

    /// 指定した PTS が行列の先頭にあれば取り出す
    ///
    /// 表示順の保証は [`peek_output`](Self::peek_output) で確認したときに限る。
    fn take_specific_output(&mut self, pts: u64) -> Option<u64> {
        if self.peek_output() == Some(pts) {
            self.take_output()
        } else {
            None
        }
    }

    /// 登録済みの PTS をすべて破棄する (周回の先頭で呼ぶ)
    fn clear(&mut self) {
        self.heap.clear();
    }
}

impl ReencodeSample {
    /// 表示時刻 (PTS、トラックの timescale 単位) を返す
    ///
    /// `edit_media_time` は映像トラックの編集リストの開始オフセット (media timescale 単位)
    /// で、映像だけに適用する (音声は Opus pre-skip の読み飛ばしで同等の補正が済んでいる)。
    /// PTS の算出は `timestamp + composition_time_offset` であるため、オフセットは
    /// 合成後の値から差し引く。DTS (`timestamp`) 側から差し引くと B フレームの
    /// composition time offset が残り、先頭フレームの PTS が 0 にならない。
    /// 負になる場合は 0 に丸める。
    fn pts(&self, edit_media_time: u64) -> u64 {
        let pts = self
            .timestamp
            .saturating_add_signed(self.composition_time_offset.unwrap_or(0));
        if self.is_video {
            pts.saturating_sub(edit_media_time)
        } else {
            pts
        }
    }
}

/// MP4 の `moov` から映像トラックの編集リストの開始オフセットを取り出す
///
/// ISO/IEC 14496-12 の `elst` は「トラックのメディアのどこから再生を始めるか」を
/// `media_time` (media timescale 単位) で表す。`media_time` が 0 でない映像トラック
/// (例: B フレームを持つ H.264 / H.265 の先頭 composition time offset) では、PTS から
/// この値を差し引かないと映像だけが遅れて提示され A/V がずれる。
///
/// 次の場合は 0 を返す (補正しない)。
/// - `moov` / 映像トラック / `edts` / `elst` が無い
/// - 先頭エントリーの `media_time` が負 (メディア無しの空白を表す) または 0
///
/// 複数エントリーの編集リストと `media_rate` が 1.0 でないエントリーは、この example が
/// 扱わない複雑な編集であるため警告する (先頭エントリーの `media_time` だけを適用する)。
fn read_video_edit_media_time(data: &[u8], track_id: u32, path: &Path) -> Result<u64> {
    let Some(moov) = find_moov_box(data) else {
        return Ok(0);
    };
    let Some(trak) = moov
        .trak_boxes
        .iter()
        .find(|trak| trak.tkhd_box.track_id == track_id)
    else {
        return Ok(0);
    };
    let Some(elst) = trak
        .edts_box
        .as_ref()
        .and_then(|edts| edts.elst_box.as_ref())
    else {
        return Ok(0);
    };
    if elst.entries.len() > 1 {
        tracing::warn!(
            "MP4 file '{}' has {} edit list entries for the video track; applying only the first entry",
            path.display(),
            elst.entries.len()
        );
    }
    Ok(edit_media_time_from_entries(&elst.entries))
}

/// 編集リストのエントリー列から PTS の補正値を決める
///
/// 先頭エントリーの `media_time` だけを使う。負値は「メディア無し (空白)」、
/// 0 は先頭からの再生を表すため補正しない。複数エントリーの編集リストは
/// [`read_video_edit_media_time`] が警告する。
fn edit_media_time_from_entries(entries: &[ElstEntry]) -> u64 {
    match entries.first() {
        Some(entry) if entry.media_time > 0 => entry.media_time as u64,
        _ => 0,
    }
}

/// トップレベルのボックスを走査して `moov` を取り出す
///
/// `Mp4FileDemuxer` は編集リストを公開しないため、ファイル全体から `moov` を直接
/// デコードする。ISO/IEC 14496-12 4.2 の可変長サイズ (size == 0) はファイル末尾の
/// トップレベルボックスに限り有効である。
fn find_moov_box(data: &[u8]) -> Option<MoovBox> {
    let mut offset = 0_usize;
    while offset + 8 <= data.len() {
        let (unknown, consumed) = UnknownBox::decode_top_level(&data[offset..]).ok()?;
        if unknown.box_type == MoovBox::TYPE {
            return MoovBox::decode(&data[offset..]).ok().map(|(moov, _)| moov);
        }
        if consumed == 0 {
            return None;
        }
        offset += consumed;
    }
    None
}

/// タイムスタンプとコンポジション時間オフセットから PTS を求める (編集リスト適用前)
///
/// PTS が負になる場合は 0 に丸める。
fn compute_pts(timestamp: u64, composition_time_offset: Option<i64>) -> u64 {
    let pts = (timestamp as i64).saturating_add(composition_time_offset.unwrap_or(0));
    pts.max(0) as u64
}

/// 編集リストの開始オフセットを差し引いた PTS を求める (映像トラック用)
///
/// 編集リストの `media_time` は「トラックのメディアのどこから再生を始めるか」を
/// media timescale 単位で表す。映像の PTS から差し引くことで、先頭フレームの PTS が 0 になり、
/// 音声 (Opus の pre-skip 済み) と同じ開始位置に揃う。
fn shift_pts_by_edit_list(pts: u64, edit_media_time: u64) -> u64 {
    pts.saturating_sub(edit_media_time)
}

/// 周回オフセットを反映した表示順 PTS 列を作る
fn display_pts_with_offset(display_pts: &[u64], loop_offset: u64) -> Vec<u64> {
    display_pts
        .iter()
        .map(|pts| pts.saturating_add(loop_offset))
        .collect()
}

/// デコード済みの映像フレームを表示順 (PTS) に並べ替えて供給する
///
/// デコーダの出力順は codec によって異なる (dav1d は表示順、Video Toolbox は
/// デコード順)。1 周分の表示順 PTS 列をあらかじめ求めておき、デコード済みフレームを
/// PTS で保持して表示順に確定したものから供給する。
struct VideoReorder {
    /// 1 周分の表示順 PTS 列 (昇順)
    display_pts: Vec<u64>,
    /// 次に供給する `display_pts` の位置
    next_index: usize,
    /// デコード済みフレーム (PTS ごと。同じ PTS は到着順)
    frames: BTreeMap<u64, VecDeque<VideoFrameOwned>>,
}

impl VideoReorder {
    /// 表示順 PTS 列から並べ替えバッファを作る
    fn new(display_pts: Vec<u64>) -> Self {
        Self {
            display_pts,
            next_index: 0,
            frames: BTreeMap::new(),
        }
    }

    /// デコード済みフレームを追加し、表示順に確定したフレームを返す
    fn push(&mut self, pts: u64, frame: VideoFrameOwned) -> Vec<(u64, VideoFrameOwned)> {
        self.frames.entry(pts).or_default().push_back(frame);
        let mut ready = Vec::new();
        while let Some(&expected) = self.display_pts.get(self.next_index) {
            let Some(queue) = self.frames.get_mut(&expected) else {
                break;
            };
            let Some(frame) = queue.pop_front() else {
                break;
            };
            if queue.is_empty() {
                self.frames.remove(&expected);
            }
            ready.push((expected, frame));
            self.next_index += 1;
        }
        ready
    }

    /// 残っているフレームを表示順に取り出す (周回の末尾で呼ぶ)
    ///
    /// デコーダが出力しなかったフレームがあると後続が確定できないため、周回の末尾では
    /// 到着済みのフレームをそのまま表示順に供給する。
    fn drain(&mut self) -> Vec<(u64, VideoFrameOwned)> {
        let frames = std::mem::take(&mut self.frames);
        let mut out = Vec::new();
        for (pts, mut queue) in frames {
            for frame in queue.drain(..) {
                out.push((pts, frame));
            }
        }
        self.next_index = self.display_pts.len();
        out
    }
}

/// MP4 ファイルの再エンコード用リーダー
pub struct Mp4ReencodeReader {
    /// ファイル全体 (サンプルはこのバッファ内のオフセットを指す)
    data: Vec<u8>,
    /// ファイル全体を入力済みの demuxer
    demuxer: Mp4FileDemuxer,
    /// 映像トラック (映像を配信しない場合は None)
    video: Option<VideoTrack>,
    /// 音声トラック (音声を配信しない場合、Opus 以外の場合は None)
    audio: Option<AudioTrack>,
    /// 映像デコーダ (映像を配信しない場合は None)
    video_decoder: Option<VideoDecoder>,
    /// 音声デコーダ (音声を配信しない場合は None)
    audio_decoder: Option<OpusDecoder>,
    /// 周回の周期 (映像トラック単位)
    video_period_units: u64,
    /// 周回の周期 (音声トラック単位)
    audio_period_units: u64,
    /// 周回を重ねた分の映像タイムスタンプ加算値
    video_loop_offset: u64,
    /// 周回を重ねた分の音声タイムスタンプ加算値
    audio_loop_offset: u64,
    /// 周回の先頭で最初のキーフレームまで読み飛ばすかどうか
    need_keyframe: bool,
    /// 映像トラックの編集リストの開始オフセット (media timescale 単位)
    ///
    /// 編集リストの `media_time` は「トラックのメディアのどこから再生を始めるか」を表す。
    /// 先頭フレームの表示オフセット (B フレームの composition time offset など) が
    /// ここに入るため、映像の PTS から差し引いて音声の開始位置に揃える。
    video_edit_media_time: u64,
}

impl Mp4ReencodeReader {
    /// MP4 ファイルを開いて映像 / 音声トラックを検証する
    ///
    /// ファイル全体をメモリに読み込んで demux し、デコーダの生成と配信に必要な
    /// メタデータの算出を行う。`video_enabled` / `audio_enabled` が true のトラックが
    /// 配信対象になる。映像を配信する場合は 8-bit 4:2:0 の映像トラックが必要である。
    /// 音声を配信する場合は Opus トラックのみ対応し、それ以外のコーデックのトラックは
    /// 警告して無視する。
    pub fn open<P: AsRef<Path>>(path: P, video_enabled: bool, audio_enabled: bool) -> Result<Self> {
        let path = path.as_ref();
        let (data, mut demuxer) = super::read_mp4_file(path)?;

        let (video_track_id, video_timescale, audio_track_id, audio_timescale) = {
            let tracks = demuxer.tracks().map_err(|e| {
                Error::Other(format!("failed to read MP4 file '{}': {e}", path.display()))
            })?;
            let video_track = if video_enabled {
                Some(
                    tracks
                        .iter()
                        .find(|t| t.kind == TrackKind::Video)
                        .ok_or_else(|| {
                            Error::Other(format!(
                                "MP4 file '{}' has no video track",
                                path.display()
                            ))
                        })?,
                )
            } else {
                None
            };
            let audio_track = if audio_enabled {
                tracks.iter().find(|t| t.kind == TrackKind::Audio)
            } else {
                None
            };
            (
                video_track.map(|t| t.track_id),
                video_track.map(|t| u64::from(t.timescale.get())),
                audio_track.map(|t| t.track_id),
                audio_track.map(|t| u64::from(t.timescale.get())),
            )
        };
        if audio_enabled && audio_track_id.is_none() {
            tracing::warn!(
                "MP4 file '{}' has no audio track; publishing without audio",
                path.display()
            );
        }

        // 映像トラックの編集リスト (ISO/IEC 14496-12 の `elst`)。映像の PTS から開始
        // オフセットを差し引かないと、B フレームを含む MP4 で映像だけが `media_time` 分
        // (例: 約 66.7 ms) 遅れて提示され A/V がずれる
        let video_edit_media_time = match video_track_id {
            Some(track_id) => read_video_edit_media_time(&data, track_id, path)?,
            None => 0,
        };

        // 全サンプルを走査して、サンプルエントリーとトラックの尺を集める
        let mut video_entry: Option<SampleEntry> = None;
        let mut audio_entry: Option<SampleEntry> = None;
        let mut video_sample_count: u64 = 0;
        let mut video_duration: u64 = 0;
        let mut video_has_keyframe = false;
        let mut video_first_duration: Option<u32> = None;
        let mut video_variable_frame_rate = false;
        let mut video_pre_keyframe_samples = 0u64;
        let mut max_display_end = 0u64;
        // 表示順 PTS 列の算出と AV1 の Sequence Header 検証に使う
        let mut video_pts: Vec<u64> = Vec::new();
        let mut first_keyframe_range: Option<(usize, usize)> = None;
        let mut audio_duration: u64 = 0;
        while let Some(sample) = demuxer
            .next_sample()
            .map_err(|e| Error::Other(format!("failed to read MP4 sample: {e}")))?
        {
            let track_id = sample.track.track_id;
            let is_video = Some(track_id) == video_track_id;
            let is_audio = Some(track_id) == audio_track_id;
            if !is_video && !is_audio {
                continue;
            }
            // 再生時に読めないサンプルがあれば、開始前にエラーとして報告する
            let offset = sample.data_offset as usize;
            let Some(end) = offset
                .checked_add(sample.data_size)
                .filter(|end| *end <= data.len())
            else {
                return Err(Error::Other(format!(
                    "MP4 file '{}' has a sample outside the file bounds",
                    path.display()
                )));
            };
            if is_video {
                if video_entry.is_none() {
                    video_entry = sample.sample_entry.cloned();
                }
                if sample.keyframe {
                    video_has_keyframe = true;
                    if first_keyframe_range.is_none() {
                        first_keyframe_range = Some((offset, end));
                    }
                } else if !video_has_keyframe {
                    // 最初のキーフレームより前のサンプルは配信しないため、
                    // 表示順の対象からも除外する
                    video_pre_keyframe_samples += 1;
                    video_sample_count += 1;
                    continue;
                }
                match video_first_duration {
                    Some(first) if first != sample.duration => video_variable_frame_rate = true,
                    None => video_first_duration = Some(sample.duration),
                    _ => {}
                }
                video_sample_count += 1;
                // 表示順 PTS 列にも編集リストを反映する (start が供給する PTS と一致させる)
                let pts = shift_pts_by_edit_list(
                    compute_pts(sample.timestamp, sample.composition_time_offset),
                    video_edit_media_time,
                );
                video_pts.push(pts);
                // 表示上の終端 (PTS + 尺) を追う (B フレームでは DTS の終端より後ろになる)
                max_display_end = max_display_end.max(
                    pts.checked_add(u64::from(sample.duration))
                        .ok_or_else(|| Error::Other("MP4 duration is out of range".to_string()))?,
                );
                video_duration = sample
                    .timestamp
                    .checked_add(u64::from(sample.duration))
                    .ok_or_else(|| Error::Other("MP4 duration is out of range".to_string()))?;
            } else {
                if audio_entry.is_none() {
                    audio_entry = sample.sample_entry.cloned();
                }
                audio_duration = sample
                    .timestamp
                    .checked_add(u64::from(sample.duration))
                    .ok_or_else(|| Error::Other("MP4 duration is out of range".to_string()))?;
            }
        }

        // 映像トラック
        let (video, video_decoder) = if let Some(track_id) = video_track_id {
            let entry = video_entry.ok_or_else(|| {
                Error::Other(format!(
                    "MP4 file '{}' has no video samples",
                    path.display()
                ))
            })?;
            if !video_has_keyframe {
                return Err(Error::Other(format!(
                    "MP4 file '{}' has no keyframe in the video track",
                    path.display()
                )));
            }
            let Some((codec, mut config)) = video_codec_and_config(&entry)
                .map_err(|e| Error::Other(format!("MP4 file '{}': {e}", path.display())))?
            else {
                let codec = shiguredo_mp4::codec_string::from_sample_entry(&entry)
                    .unwrap_or_else(|_| "unknown".to_string());
                return Err(Error::Other(format!(
                    "unsupported video codec in MP4 file '{}': {codec} (supported: AV1 / H.264 / H.265)",
                    path.display()
                )));
            };
            validate_8bit_420(&entry)
                .map_err(|e| Error::Other(format!("MP4 file '{}': {e}", path.display())))?;
            let (width, height) = entry.video_resolution().ok_or_else(|| {
                Error::Other(format!(
                    "MP4 file '{}' has no video resolution",
                    path.display()
                ))
            })?;
            // 4:2:0 はクロマが 2x2 単位のため偶数解像度を要求する
            if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                return Err(Error::Other(format!(
                    "MP4 file '{}': video resolution is not even ({}x{}); 4:2:0 requires even width and height",
                    path.display(),
                    width,
                    height,
                )));
            }
            // AV1 は payload 内に Sequence Header が必要なため、av1C か最初のキーフレームの
            // どちらかに存在することを初期化時に確認する
            if codec == Mp4VideoCodec::Av1 {
                let keyframe_sequence_header = first_keyframe_range.and_then(|(offset, end)| {
                    crate::encoder::av1::extract_av1_sequence_header(&data[offset..end])
                });
                let config_sequence_header =
                    crate::encoder::av1::extract_av1_sequence_header(&config);
                let config_has_sequence_header = config_sequence_header.is_some();
                let Some(sequence_header) = keyframe_sequence_header.or(config_sequence_header)
                else {
                    return Err(Error::Other(format!(
                        "MP4 file '{}' has no AV1 Sequence Header in the av1C box or the first keyframe",
                        path.display()
                    )));
                };
                // av1C に Sequence Header が無い場合はキーフレームのものを設定に使う
                if !config_has_sequence_header {
                    config = sequence_header;
                }
            }
            if video_pre_keyframe_samples > 0 {
                tracing::warn!(
                    "MP4 file '{}' has {} sample(s) before the first keyframe; they are skipped",
                    path.display(),
                    video_pre_keyframe_samples,
                );
            }
            let timescale =
                video_timescale.expect("video timescale is captured for the video track");
            // 表示上の終端でも周回の周期が足りるようにする (B フレームでは PTS が
            // DTS より後ろになることがある)
            video_duration = video_duration.max(max_display_end);
            let fps = average_fps(video_sample_count, video_duration, timescale)?;
            if video_variable_frame_rate {
                tracing::warn!(
                    "MP4 file '{}' has variable frame durations; re-encoding at the average frame rate {} fps",
                    path.display(),
                    fps,
                );
            }
            let decoder = build_video_decoder(codec)?;
            // 表示順の PTS 列 (昇順) を求めておく
            video_pts.sort_unstable();
            tracing::info!(
                "MP4 video track: codec={:?} size={}x{} fps={} timescale={} samples={}",
                codec,
                width,
                height,
                fps,
                timescale,
                video_sample_count,
            );
            (
                Some(VideoTrack {
                    track_id,
                    codec,
                    config,
                    width: u32::from(width),
                    height: u32::from(height),
                    fps,
                    timescale,
                    duration: video_duration,
                    display_pts: video_pts,
                }),
                Some(decoder),
            )
        } else {
            (None, None)
        };

        // 音声トラック (Opus のみ)
        let mut audio = None;
        let mut audio_decoder = None;
        if let Some(track_id) = audio_track_id {
            let entry = audio_entry.ok_or_else(|| {
                Error::Other(format!(
                    "MP4 file '{}' has no audio samples",
                    path.display()
                ))
            })?;
            if let SampleEntry::Opus(opus) = &entry {
                let timescale =
                    audio_timescale.expect("audio timescale is captured for the audio track");
                let pre_skip = u32::from(opus.dops_box.pre_skip);
                let decoder = OpusDecoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS)?;
                tracing::info!(
                    "MP4 audio track: codec=opus timescale={} duration={} pre_skip={}",
                    timescale,
                    audio_duration,
                    pre_skip,
                );
                audio = Some(AudioTrack {
                    track_id,
                    timescale,
                    duration: audio_duration,
                    pre_skip,
                });
                audio_decoder = Some(decoder);
            } else {
                // Opus 以外の音声は対応しない (AAC 等)
                let codec = shiguredo_mp4::codec_string::from_sample_entry(&entry)
                    .unwrap_or_else(|_| "unknown".to_string());
                tracing::warn!(
                    "MP4 file '{}' has an unsupported audio codec ({codec}); publishing without audio",
                    path.display()
                );
            }
        }

        // ループの周期は映像と音声のトラック尺の最大値にする
        let (_, video_period_units, audio_period_units) = loop_period(
            video.as_ref().map(|v| (v.duration, v.timescale)),
            audio.as_ref().map(|a| (a.duration, a.timescale)),
        );

        demuxer.seek(Duration::ZERO).map_err(|e| {
            Error::Other(format!("failed to seek MP4 file '{}': {e}", path.display()))
        })?;

        Ok(Self {
            data,
            demuxer,
            video,
            audio,
            video_decoder,
            audio_decoder,
            video_period_units,
            audio_period_units,
            video_loop_offset: 0,
            audio_loop_offset: 0,
            need_keyframe: true,
            video_edit_media_time,
        })
    }

    /// 映像トラック情報を返す (映像を配信しない場合は None)
    pub fn video_info(&self) -> Option<VideoInfo> {
        self.video.as_ref().map(|v| VideoInfo {
            width: v.width,
            height: v.height,
            fps: v.fps,
            timescale: v.timescale,
        })
    }

    /// 音声トラック情報を返す (音声を配信しない場合は None)
    pub fn audio_info(&self) -> Option<AudioInfo> {
        self.audio.as_ref().map(|a| AudioInfo {
            timescale: a.timescale,
        })
    }

    /// デコードと供給を行う専用スレッドを開始する
    ///
    /// `video_sender` / `audio_sender` は配信するトラックのチャネルのみ渡す。
    /// 戻り値を drop すると停止要求を出してスレッドを join する。
    pub fn start(
        self,
        video_sender: Option<mpsc::Sender<VideoInput>>,
        audio_sender: Option<mpsc::Sender<AudioInput>>,
    ) -> Result<ReaderGuard> {
        if video_sender.is_some() != self.video.is_some()
            || audio_sender.is_some() != self.audio.is_some()
        {
            return Err(Error::Other(
                "MP4 re-encode reader channels do not match the enabled tracks".to_string(),
            ));
        }
        tracing::info!(
            "MP4 re-encode reader starting: video={} audio={}",
            self.video.is_some(),
            self.audio.is_some(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("mp4-reencode".to_string())
            .spawn(move || run_reader(self, stop_thread, video_sender, audio_sender))
            .map_err(|e| Error::Other(format!("failed to spawn MP4 re-encode thread: {e}")))?;

        Ok(ReaderGuard::new(stop, handle))
    }

    /// 先頭のキーフレームまで読み飛ばして次のサンプルを返す
    ///
    /// 配信対象外のトラックのサンプルは読み飛ばす。末尾に達した場合は `Ok(None)` を返す。
    fn next_sample(&mut self) -> Result<Option<ReencodeSample>> {
        loop {
            let Some(sample) = self
                .demuxer
                .next_sample()
                .map_err(|e| Error::Other(format!("failed to read MP4 sample: {e}")))?
            else {
                return Ok(None);
            };
            let is_video = Some(sample.track.track_id) == self.video.as_ref().map(|v| v.track_id);
            let is_audio = Some(sample.track.track_id) == self.audio.as_ref().map(|a| a.track_id);
            if !is_video && !is_audio {
                continue;
            }
            if is_video && self.need_keyframe {
                if !sample.keyframe {
                    continue;
                }
                self.need_keyframe = false;
            }
            let offset = sample.data_offset as usize;
            let end = offset
                .checked_add(sample.data_size)
                .ok_or_else(|| Error::Other("MP4 sample offset is out of range".to_string()))?;
            let data = self
                .data
                .get(offset..end)
                .ok_or_else(|| Error::Other("MP4 sample offset is out of range".to_string()))?
                .to_vec();
            return Ok(Some(ReencodeSample {
                is_video,
                timestamp: sample.timestamp,
                composition_time_offset: sample.composition_time_offset,
                keyframe: sample.keyframe,
                data,
            }));
        }
    }

    /// 次の周回の先頭に戻る
    fn rewind(&mut self) -> Result<()> {
        if self.video.is_some() {
            self.video_loop_offset = self
                .video_loop_offset
                .checked_add(self.video_period_units)
                .ok_or_else(|| Error::Other("MP4 loop offset is out of range".to_string()))?;
        }
        if self.audio.is_some() {
            self.audio_loop_offset = self
                .audio_loop_offset
                .checked_add(self.audio_period_units)
                .ok_or_else(|| Error::Other("MP4 loop offset is out of range".to_string()))?;
        }
        self.demuxer
            .seek(Duration::ZERO)
            .map_err(|e| Error::Other(format!("failed to seek MP4 file: {e}")))?;
        self.need_keyframe = true;
        Ok(())
    }
}

/// 再エンコードのリーダースレッドの本体
fn run_reader(
    mut reader: Mp4ReencodeReader,
    stop: Arc<AtomicBool>,
    video_sender: Option<mpsc::Sender<VideoInput>>,
    audio_sender: Option<mpsc::Sender<AudioInput>>,
) -> Result<()> {
    // デコード結果を表示順に供給するための PTS 待ち行列
    let mut pts_queue = PtsQueue::new();
    // 表示順に並べ替えるバッファ (映像を配信しない場合は None)
    //
    // 期待値には周回オフセットを反映する (rewind のたびに作り直す)。
    let mut reorder = reader.video.as_ref().map(|video| {
        VideoReorder::new(display_pts_with_offset(
            &video.display_pts,
            reader.video_loop_offset,
        ))
    });
    // 20 ms 単位にバッファリングする PCM (S16 interleaved / mono)
    let mut pcm_buf: Vec<i16> = Vec::new();
    // pcm_buf の先頭のタイムスタンプ (トラックの timescale 単位)
    let mut pcm_buf_timestamp: u64 = 0;
    // pcm_buf の先頭から送信済みのサンプル数
    let mut pcm_buf_sent_samples: u64 = 0;
    // Opus の pre-skip で読み飛ばす残りサンプル数 (RFC 7845 §4.2)
    let mut audio_skip_samples = reader
        .audio
        .as_ref()
        .map(|audio| u64::from(audio.pre_skip))
        .unwrap_or(0);

    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(sample) = reader.next_sample()? else {
            // 周回の末尾: デコーダが内部に保持している遅延フレームを吐き切ってから、
            // 表示順に確定できなかったフレームを供給する。吐き切る処理を `reorder.drain()`
            // より後に置くと、吐き出したフレームは `next_index` が末尾のため積まれるだけで
            // 供給されず、その後の `VideoReorder` の作り直しで破棄される
            if let (Some(decoder), Some(sender)) =
                (reader.video_decoder.as_mut(), video_sender.as_ref())
            {
                let delayed = decoder.drain_delayed()?;
                if let Some(reorder) = reorder.as_mut() {
                    drain_delayed_frames(delayed, reorder, &mut pts_queue, sender, &stop);
                    for (timestamp, frame) in reorder.drain() {
                        let input = VideoInput::Reencode { frame, timestamp };
                        if !send_with_backpressure(sender, &stop, input) {
                            return Ok(());
                        }
                    }
                }
            } else if let Some(reorder) = reorder.as_mut()
                && let Some(sender) = video_sender.as_ref()
            {
                for (timestamp, frame) in reorder.drain() {
                    let input = VideoInput::Reencode { frame, timestamp };
                    if !send_with_backpressure(sender, &stop, input) {
                        return Ok(());
                    }
                }
            }
            // 遅延しているフレームを破棄してデコーダの内部状態を戻す
            if let Some(decoder) = reader.video_decoder.as_mut() {
                decoder.reset();
            }
            reader.rewind()?;
            // 表示順の期待値に新しい周回オフセットを反映する
            if let Some(video) = reader.video.as_ref() {
                reorder = Some(VideoReorder::new(display_pts_with_offset(
                    &video.display_pts,
                    reader.video_loop_offset,
                )));
            }
            // 端数は次の周回へ繰り越さない
            pts_queue.clear();
            pcm_buf.clear();
            pcm_buf_sent_samples = 0;
            audio_skip_samples = reader
                .audio
                .as_ref()
                .map(|audio| u64::from(audio.pre_skip))
                .unwrap_or(0);
            continue;
        };
        if sample.is_video {
            let video = reader
                .video
                .as_ref()
                .expect("video track enabled in next_sample");
            let decoder = reader
                .video_decoder
                .as_mut()
                .expect("video decoder enabled in start");
            let pts = sample
                .pts(reader.video_edit_media_time)
                .checked_add(reader.video_loop_offset)
                .ok_or_else(|| Error::Other("MP4 timestamp is out of range".to_string()))?;
            // AV1 のキーフレームは payload 側に Sequence Header が必要なため、含まれない
            // 場合だけ config OBUs を先頭に付与する
            let payload = if video.codec == Mp4VideoCodec::Av1 && sample.keyframe {
                av1_payload_with_sequence_header(&video.config, sample.data)
            } else {
                sample.data
            };
            // avcC / hvcC はキーフレームで渡す (デコーダは変化時のみ適用する)
            let video_config = if video.codec != Mp4VideoCodec::Av1 && sample.keyframe {
                Some(video.config.as_slice())
            } else {
                None
            };
            let frames = decoder.decode(&payload, video_config)?;
            // 1 サンプル = 1 フレームのため、デコード順に入力した PTS を表示順に取り出す
            // (0 フレームを返した入力の PTS も登録しておく)
            pts_queue.push_input(pts);
            let sender = video_sender
                .as_ref()
                .expect("video sender is enabled when the video track is published");
            let reorder = reorder
                .as_mut()
                .expect("video reorder is enabled when the video track is published");
            for frame in frames {
                let Some(frame_pts) = pts_queue.take_output() else {
                    tracing::warn!(
                        "MP4 decoder produced more frames than inputs; dropping the frame"
                    );
                    continue;
                };
                for (timestamp, frame) in reorder.push(frame_pts, into_video_frame(frame)) {
                    let input = VideoInput::Reencode { frame, timestamp };
                    if !send_with_backpressure(sender, &stop, input) {
                        return Ok(());
                    }
                }
            }
        } else {
            let audio = reader
                .audio
                .as_ref()
                .expect("audio track enabled in next_sample");
            let decoder = reader
                .audio_decoder
                .as_mut()
                .expect("audio decoder enabled in start");
            let decoded = decoder.decode(&sample.data)?;
            // Opus の pre-skip 分を先頭から読み飛ばす
            let pcm: Vec<i16> = if audio_skip_samples > 0 {
                let skip = (audio_skip_samples as usize).min(decoded.len());
                audio_skip_samples -= skip as u64;
                decoded[skip..].to_vec()
            } else {
                decoded
            };
            if pcm_buf.is_empty() {
                pcm_buf_timestamp = sample
                    .timestamp
                    .checked_add(reader.audio_loop_offset)
                    .ok_or_else(|| Error::Other("MP4 timestamp is out of range".to_string()))?;
                pcm_buf_sent_samples = 0;
            }
            pcm_buf.extend_from_slice(&pcm);
            while pcm_buf.len() >= AUDIO_SAMPLES_PER_FRAME {
                let chunk: Vec<i16> = pcm_buf.drain(..AUDIO_SAMPLES_PER_FRAME).collect();
                let elapsed = (u128::from(pcm_buf_sent_samples) * u128::from(audio.timescale)
                    / u128::from(AUDIO_SAMPLE_RATE)) as u64;
                let timestamp = pcm_buf_timestamp
                    .checked_add(elapsed)
                    .ok_or_else(|| Error::Other("MP4 timestamp is out of range".to_string()))?;
                let frame = build_audio_frame(&chunk, timestamp, audio.timescale);
                let sender = audio_sender
                    .as_ref()
                    .expect("audio sender is enabled when the audio track is published");
                let input = AudioInput::Reencode { frame, timestamp };
                if !send_with_backpressure(sender, &stop, input) {
                    return Ok(());
                }
                pcm_buf_sent_samples += AUDIO_SAMPLES_PER_FRAME as u64;
            }
        }
    }
}

/// 入力コーデックに対応するビデオデコーダを生成する
fn build_video_decoder(codec: Mp4VideoCodec) -> Result<VideoDecoder> {
    match codec {
        Mp4VideoCodec::Av1 => Ok(VideoDecoder::Av1(Av1Decoder::new()?)),
        #[cfg(target_os = "macos")]
        Mp4VideoCodec::H264 => Ok(VideoDecoder::H264(H264Decoder::new()?)),
        #[cfg(target_os = "macos")]
        Mp4VideoCodec::H265 => Ok(VideoDecoder::H265(H265Decoder::new()?)),
        #[cfg(not(target_os = "macos"))]
        Mp4VideoCodec::H264 | Mp4VideoCodec::H265 => Err(Error::Other(
            "H.264 / H.265 input MP4 is only supported on macOS; rebuild on macOS or use an AV1 MP4"
                .to_string(),
        )),
    }
}

/// 8-bit 4:2:0 以外の映像サンプルエントリーを拒否する
fn validate_8bit_420(entry: &SampleEntry) -> Result<()> {
    let (chroma_ok, depth_ok) = match entry {
        SampleEntry::Avc1(b) => (
            match b.avcc_box.avc_profile_indication {
                // プロファイル 66 / 77 / 88 は 4:2:0 固定で avcC にクロマ情報を持たない
                66 | 77 | 88 => true,
                // それ以外は chroma_format が必須 (ISO/IEC 14496-15 §5.2.4.1.1)
                _ => b.avcc_box.chroma_format.is_some_and(|v| v.get() == 1),
            },
            b.avcc_box
                .bit_depth_luma_minus8
                .is_none_or(|v| v.get() == 0)
                && b.avcc_box
                    .bit_depth_chroma_minus8
                    .is_none_or(|v| v.get() == 0),
        ),
        SampleEntry::Hvc1(b) => (
            b.hvcc_box.chroma_format_idc.get() == 1,
            b.hvcc_box.bit_depth_luma_minus8.get() == 0
                && b.hvcc_box.bit_depth_chroma_minus8.get() == 0,
        ),
        SampleEntry::Hev1(b) => (
            b.hvcc_box.chroma_format_idc.get() == 1,
            b.hvcc_box.bit_depth_luma_minus8.get() == 0
                && b.hvcc_box.bit_depth_chroma_minus8.get() == 0,
        ),
        SampleEntry::Av01(b) => (
            b.av1c_box.monochrome.get() == 0
                && b.av1c_box.chroma_subsampling_x.get() == 1
                && b.av1c_box.chroma_subsampling_y.get() == 1,
            b.av1c_box.high_bitdepth.get() == 0,
        ),
        // ここには来ない (コーデック判定済み)
        _ => (true, true),
    };
    if !chroma_ok || !depth_ok {
        return Err(Error::Other(
            "MP4 video track is not 8-bit 4:2:0; only 8-bit 4:2:0 is supported for re-encoding"
                .to_string(),
        ));
    }
    Ok(())
}

/// デコーダが吐き出した遅延フレームを PTS に対応付けて並べ替えバッファへ流す
///
/// 遅延フレームの入力サンプルは前の周回で `PtsQueue` に登録済みである
/// (`push_input` は出力の有無に関わらず呼ばれる)。ここで対応付けないと、
/// 遅延フレームの PTS が失われたまま `pts_queue.clear()` で破棄される。
/// 対応付けられないフレーム (PTS が余っていない) は供給せずに破棄する。
/// 表示順に確定したフレームは [`VideoReorder::push`] の戻り値として供給する。
fn drain_delayed_frames(
    delayed: Vec<DecodedVideoFrame>,
    reorder: &mut VideoReorder,
    pts_queue: &mut PtsQueue,
    sender: &mpsc::Sender<VideoInput>,
    stop: &Arc<AtomicBool>,
) {
    for frame in delayed {
        let Some(pts) = pts_queue.peek_output() else {
            tracing::warn!("No pending PTS for a delayed decode frame; dropping the frame");
            continue;
        };
        if let Some(pts) = pts_queue.take_specific_output(pts) {
            for (timestamp, frame) in reorder.push(pts, into_video_frame(frame)) {
                let input = VideoInput::Reencode { frame, timestamp };
                if !send_with_backpressure(sender, stop, input) {
                    return;
                }
            }
        }
    }
}

/// デコード済み I420 フレームを packed NV12 のフレームに変換する
///
/// 既存のエンコーダは stride 付き入力を取らないため、パディングの無いバッファにする。
fn into_video_frame(frame: DecodedVideoFrame) -> VideoFrameOwned {
    let width = frame.width;
    let height = frame.height;
    let uv = interleave_uv(&frame.u, &frame.v);
    VideoFrameOwned {
        data: frame.y,
        uv_data: Some(uv),
        width,
        height,
        stride: width,
        stride_uv: width,
        pixel_format: VideoPixelFormat::Nv12,
        timestamp_us: 0,
        pixel_buffer: None,
    }
}

/// 20 ms 分の PCM からパイプラインへ渡す音声フレームを構築する
fn build_audio_frame(pcm: &[i16], timestamp: u64, timescale: u64) -> AudioFrameOwned {
    let mut data = Vec::new();
    for sample in pcm {
        data.extend_from_slice(&sample.to_le_bytes());
    }
    // timescale は NonZeroU32 由来のため 0 にはならない
    let timestamp_us = (u128::from(timestamp) * 1_000_000 / u128::from(timescale)) as i64;
    AudioFrameOwned {
        data,
        frames: AUDIO_SAMPLES_PER_FRAME as i32,
        channels: i32::from(AUDIO_CHANNELS),
        sample_rate: AUDIO_SAMPLE_RATE as i32,
        format: AudioFormat::S16,
        timestamp_us,
    }
}

/// メディア時刻 (timescale 単位) をマイクロ秒に変換する
fn duration_us(duration: u64, timescale: u64) -> u64 {
    // timescale は NonZeroU32 由来のため 0 にはならない
    (u128::from(duration) * 1_000_000 / u128::from(timescale)) as u64
}

/// マイクロ秒をトラックの timescale 単位に変換する
fn period_units(period_us: u64, timescale: u64) -> u64 {
    (u128::from(period_us) * u128::from(timescale) / 1_000_000) as u64
}

/// 映像と音声のトラック尺 (timescale 単位) から周回の周期を求める
///
/// 戻り値は (周期 (マイクロ秒), 映像トラック単位の周期, 音声トラック単位の周期)。
/// 配信しないトラックの周期は 0 になる。
fn loop_period(video: Option<(u64, u64)>, audio: Option<(u64, u64)>) -> (u64, u64, u64) {
    let mut period_us = 0u64;
    if let Some((duration, timescale)) = video {
        period_us = period_us.max(duration_us(duration, timescale));
    }
    if let Some((duration, timescale)) = audio {
        period_us = period_us.max(duration_us(duration, timescale));
    }
    let video_units = video
        .map(|(_, timescale)| period_units(period_us, timescale))
        .unwrap_or(0);
    let audio_units = audio
        .map(|(_, timescale)| period_units(period_us, timescale))
        .unwrap_or(0);
    (period_us, video_units, audio_units)
}

#[cfg(test)]
mod tests;
