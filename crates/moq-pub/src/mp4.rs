//! MP4 ファイルの映像トラックを読み出すリーダー
//!
//! エンコード済みサンプルを再エンコードせずに配信するパススルー送信で使う。
//! ファイル全体をメモリに読み込んで `shiguredo_mp4` の `Mp4FileDemuxer` で demux し、
//! MSF catalog に必要な情報 (codec 文字列 / 解像度 / フレームレート / ビットレート) と
//! `PROP_VIDEO_CONFIG` 用の設定データを取り出す。
//! サンプルの供給は専用スレッドで行い、MP4 のタイムスタンプに従って実時間でペーシングする。
//!
//! B フレーム (composition time offset が非ゼロのサンプル) を含む MP4 は、パススルー配信では
//! 拒否する。サンプルをデコード順のまま送るため、表示順とのずれを表現できない。
//!
//! 再エンコード配信 (`reencode` サブモジュール) では同じ demux 処理を使い、映像 / 音声を
//! デコードしてからパイプラインへ供給する。B フレームはデコード順に入力して表示順 (PTS) で
//! 供給する。

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use shiguredo_mp4::Decode;
use shiguredo_mp4::Encode;
use shiguredo_mp4::TrackKind;
use shiguredo_mp4::boxes::{HvccBox, SampleEntry};
use shiguredo_mp4::codec_string;
use shiguredo_mp4::demux::{Input, Mp4FileDemuxer};
use tokio::sync::mpsc;

use crate::encoder::EncodedFrame;
use crate::error::{Error, Result};
use crate::fake_capture::sleep_interruptibly;
use crate::pipeline::VideoInput;

pub(crate) mod reencode;

/// MP4 ファイルを読み込んで demux を初期化する
///
/// ファイル全体をメモリに読み込んで `Mp4FileDemuxer` に渡す。正常なファイルなら
/// 追加の入力は要求されない。
fn read_mp4_file(path: &Path) -> Result<(Vec<u8>, Mp4FileDemuxer)> {
    let data = std::fs::read(path)
        .map_err(|e| Error::Other(format!("failed to read MP4 file '{}': {e}", path.display())))?;
    let mut demuxer = Mp4FileDemuxer::new();
    demuxer.handle_input(Input {
        position: 0,
        data: &data,
    });
    if let Some(required) = demuxer.required_input() {
        return Err(Error::Other(format!(
            "failed to read MP4 file '{}': need more data at position {}",
            path.display(),
            required.position,
        )));
    }
    Ok((data, demuxer))
}

/// パススルー配信に必要な映像トラック情報
#[derive(Debug)]
pub struct VideoTrackInfo {
    /// RFC 6381 形式の codec 文字列 (例: `avc1.640028`)
    pub codec: String,
    /// 映像幅 (px)
    pub width: u32,
    /// 映像高さ (px)
    pub height: u32,
    /// 平均フレームレート (四捨五入)
    pub fps: u32,
    /// 最大ビットレート (kbps、切り上げ)
    pub bitrate_kbps: u32,
    /// タイムスケール (1 秒あたりの timestamp 単位数)
    pub timescale: u64,
}

/// 入力 MP4 の映像コーデック
///
/// パススルー配信と再エンコード配信で共有する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mp4VideoCodec {
    /// AV1 形式
    Av1,
    /// H.264 形式
    H264,
    /// H.265 形式
    H265,
}

/// MP4 全体を走査して集計するサンプルのメタデータ
///
/// 1 周分の尺・平均フレームレート・最大ビットレートの算出に使う。
pub(crate) struct SampleMeta {
    /// サンプルのタイムスタンプ (トラックの timescale 単位)
    pub(crate) timestamp: u64,
    /// サンプルの尺 (トラックの timescale 単位)
    pub(crate) duration: u32,
    /// サンプルデータのサイズ (バイト)
    pub(crate) size: u64,
}

/// demux した 1 サンプル分の供給データ
struct VideoSample {
    /// キーフレームかどうか
    keyframe: bool,
    /// サンプルのタイムスタンプ (トラックの timescale 単位)
    timestamp: u64,
    /// 圧縮済みビットストリーム
    data: Vec<u8>,
}

/// MP4 ファイルの映像トラックのリーダー
pub struct Mp4VideoReader {
    /// ファイル全体 (サンプルはこのバッファ内のオフセットを指す)
    data: Vec<u8>,
    /// ファイル全体を入力済みの demuxer
    demuxer: Mp4FileDemuxer,
    /// 配信する映像トラックの Track ID
    track_id: u32,
    /// 映像コーデック
    codec: Mp4VideoCodec,
    /// catalog 用のトラック情報
    info: VideoTrackInfo,
    /// `PROP_VIDEO_CONFIG` に載せる設定データ (avcC / hvcC のレコード本体、AV1 は Sequence Header OBU)
    video_config: Vec<u8>,
    /// 映像トラックの sample entry
    ///
    /// cmaf packaging では、この entry から init segment を作る。パススルー配信では元の
    /// MP4 の entry をそのまま使う。
    sample_entry: SampleEntry,
    /// 1 周分のメディア尺 (最終サンプルの timestamp + duration)
    loop_duration: u64,
    /// 周回を重ねた分のタイムスタンプ加算値
    loop_offset: u64,
    /// 現在の周回のペーシング基準時刻
    loop_start: Instant,
    /// 周回の先頭で最初のキーフレームまで読み飛ばすかどうか
    need_keyframe: bool,
}

impl Mp4VideoReader {
    /// MP4 ファイルを開いて映像トラックを検証する
    ///
    /// ファイル全体をメモリに読み込んで demux し、配信に必要なメタデータを集計する。
    /// 次の場合はエラーになる。
    ///
    /// - 映像トラックが無い、または映像サンプルが 1 つも無い
    /// - 対応していない映像コーデック (AV1 / H.264 / H.265 以外)
    /// - B フレームを含む (composition time offset が非ゼロのサンプルがある)
    /// - 映像トラックにキーフレームが 1 つも無い
    /// - av1C の config OBUs にも最初のキーフレームにも AV1 の Sequence Header が無い
    /// - 設定データに必要なパラメータセット (SPS / PPS / VPS) が無い
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_options(path, false)
    }

    /// cmaf packaging 用に MP4 ファイルを開く
    ///
    /// cmaf の init segment には track の sample entry を 1 つだけ載せられるため、
    /// sample entry が 2 種類以上ある MP4 は開いた時点で拒否する。
    pub fn open_for_cmaf<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_options(path, true)
    }

    /// MP4 ファイルを開いて映像トラックを検証する
    ///
    /// `require_single_sample_entry` が真なら、sample entry が 2 種類以上ある MP4 を
    /// エラーにする。
    fn open_with_options<P: AsRef<Path>>(
        path: P,
        require_single_sample_entry: bool,
    ) -> Result<Self> {
        let path = path.as_ref();
        let (data, mut demuxer) = read_mp4_file(path)?;

        let (track_id, timescale) = {
            let tracks = demuxer.tracks().map_err(|e| {
                Error::Other(format!("failed to read MP4 file '{}': {e}", path.display()))
            })?;
            let track = tracks
                .iter()
                .find(|t| t.kind == TrackKind::Video)
                .ok_or_else(|| {
                    Error::Other(format!("MP4 file '{}' has no video track", path.display()))
                })?;
            (track.track_id, u64::from(track.timescale.get()))
        };

        // 全サンプルを走査して、catalog 用の値の算出と検証を行う
        let mut metas: Vec<SampleMeta> = Vec::new();
        let mut sample_entry: Option<SampleEntry> = None;
        let mut first_keyframe_index: Option<usize> = None;
        // 最初のキーフレームのファイル内位置 (AV1 の Sequence Header を
        // payload から取り出すために使う)
        let mut first_keyframe_range: Option<(usize, usize)> = None;
        while let Some(sample) = demuxer
            .next_sample()
            .map_err(|e| Error::Other(format!("failed to read MP4 sample: {e}")))?
        {
            if sample.track.track_id != track_id {
                continue;
            }
            // B フレームがあると、デコード順のサンプルをそのまま送るパススルーでは表示順を
            // 再現できない (composition time offset が非ゼロのサンプルが B フレーム)
            if sample
                .composition_time_offset
                .is_some_and(|offset| offset != 0)
            {
                return Err(Error::Other(format!(
                    "MP4 file '{}' contains B frames; they are not supported by passthrough publishing",
                    path.display()
                )));
            }
            if let Some(entry) = sample.sample_entry {
                match sample_entry.as_ref() {
                    None => sample_entry = Some(SampleEntry::clone(entry)),
                    Some(first) => {
                        if first != entry {
                            if require_single_sample_entry {
                                return Err(Error::Other(format!(
                                    "MP4 file '{}' has more than one video sample entry; cmaf packaging requires a single sample entry per track",
                                    path.display()
                                )));
                            }
                            tracing::warn!(
                                "MP4 file '{}' has more than one video sample entry; passthrough publishing uses the first one",
                                path.display()
                            );
                        }
                    }
                }
            }
            if sample.keyframe && first_keyframe_index.is_none() {
                first_keyframe_index = Some(metas.len());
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
            if sample.keyframe && first_keyframe_range.is_none() {
                first_keyframe_range = Some((offset, end));
            }
            metas.push(SampleMeta {
                timestamp: sample.timestamp,
                duration: sample.duration,
                size: sample.data_size as u64,
            });
        }

        if metas.is_empty() {
            return Err(Error::Other(format!(
                "MP4 file '{}' has no video samples",
                path.display()
            )));
        }
        let Some(entry) = sample_entry else {
            return Err(Error::Other(format!(
                "MP4 file '{}' has no video sample entry",
                path.display()
            )));
        };
        let Some(first_keyframe_index) = first_keyframe_index else {
            return Err(Error::Other(format!(
                "MP4 file '{}' has no keyframe in the video track",
                path.display()
            )));
        };
        // metas が空でないことは上で確認済み
        let last = metas
            .last()
            .expect("metas must not be empty; checked above");
        let loop_duration = last
            .timestamp
            .checked_add(u64::from(last.duration))
            .ok_or_else(|| Error::Other("MP4 duration is out of range".to_string()))?;

        let codec = codec_string::from_sample_entry(&entry).map_err(|e| {
            Error::Other(format!(
                "failed to detect the codec of MP4 file '{}': {e}",
                path.display()
            ))
        })?;
        let Some((video_codec, mut video_config)) = video_codec_and_config(&entry)
            .map_err(|e| Error::Other(format!("MP4 file '{}': {e}", path.display())))?
        else {
            return Err(Error::Other(format!(
                "unsupported video codec in MP4 file '{}': {codec} (supported: AV1 / H.264 / H.265)",
                path.display()
            )));
        };
        // AV1 の Video Config はカメラ経路と同じく Sequence Header OBU だけを送る。
        // av1C の config OBUs に Sequence Header が無い適合ファイルもあるため、最初の
        // キーフレームの payload から取り出して使う (AV1 Codec ISO Media File Format
        // Binding v1.3.0 §2.4 は同期サンプルに Sequence Header OBU を要求する)
        if video_codec == Mp4VideoCodec::Av1 {
            let sequence_header = first_keyframe_range
                .and_then(|(offset, end)| {
                    crate::encoder::av1::extract_av1_sequence_header(&data[offset..end])
                })
                .or_else(|| crate::encoder::av1::extract_av1_sequence_header(&video_config))
                .ok_or_else(|| {
                    Error::Other(format!(
                        "MP4 file '{}' has no AV1 Sequence Header in the av1C box or the first keyframe",
                        path.display()
                    ))
                })?;
            video_config = sequence_header;
        }
        let (width, height) = entry.video_resolution().ok_or_else(|| {
            Error::Other(format!(
                "MP4 file '{}' has no video resolution",
                path.display()
            ))
        })?;

        let sample_count = metas.len() as u64;
        let fps = average_fps(sample_count, loop_duration, timescale)?;
        let bitrate_kbps = max_bitrate_kbps(&metas, timescale, loop_duration)?;

        if first_keyframe_index > 0 {
            tracing::warn!(
                "MP4 file '{}' has {} sample(s) before the first keyframe; they are skipped while publishing",
                path.display(),
                first_keyframe_index,
            );
        }
        if metas.iter().any(|m| m.duration != metas[0].duration) {
            tracing::warn!(
                "MP4 file '{}' has variable frame durations; the catalog framerate is the average {} fps",
                path.display(),
                fps,
            );
        }
        tracing::info!(
            "MP4 loaded: path={} codec={} size={}x{} fps={} bitrate={}kbps timescale={} samples={}",
            path.display(),
            codec,
            width,
            height,
            fps,
            bitrate_kbps,
            timescale,
            sample_count,
        );

        demuxer.seek(Duration::ZERO).map_err(|e| {
            Error::Other(format!("failed to seek MP4 file '{}': {e}", path.display()))
        })?;

        Ok(Self {
            data,
            demuxer,
            track_id,
            codec: video_codec,
            info: VideoTrackInfo {
                codec,
                width: u32::from(width),
                height: u32::from(height),
                fps,
                bitrate_kbps,
                timescale,
            },
            video_config,
            sample_entry: entry,
            loop_duration,
            loop_offset: 0,
            loop_start: Instant::now(),
            need_keyframe: true,
        })
    }

    /// catalog 用の映像トラック情報を返す
    pub fn info(&self) -> &VideoTrackInfo {
        &self.info
    }

    /// 映像トラックの sample entry を返す
    ///
    /// cmaf packaging の init segment を作るために使う。
    pub fn sample_entry(&self) -> &SampleEntry {
        &self.sample_entry
    }

    /// 実時間ペーシングでフレームを供給する専用スレッドを開始する
    ///
    /// 戻り値を drop すると停止要求を出してスレッドを join する。
    pub fn start(self, sender: mpsc::Sender<VideoInput>) -> Result<ReaderGuard> {
        tracing::info!(
            "MP4 passthrough reader starting: codec={} size={}x{} fps={}",
            self.info.codec,
            self.info.width,
            self.info.height,
            self.info.fps,
        );
        let mut reader = self;
        // ペーシングの起点はスレッド開始時刻にする (catalog 送信などで open から時間が
        // 経過していても、開始直後に追い上げ送信しないようにするため)
        reader.loop_start = Instant::now();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("mp4-reader".to_string())
            .spawn(move || run_reader(reader, stop_thread, sender))
            .map_err(|e| Error::Other(format!("failed to spawn MP4 reader thread: {e}")))?;

        Ok(ReaderGuard::new(stop, handle))
    }

    /// 次の映像フレームを実時間ペーシングで返す
    ///
    /// 停止要求を受けた場合は `Ok(None)` を返す。末尾に達したら先頭に戻り、1 周分の
    /// メディア尺をタイムスタンプに加算して単調増加させる。各周回は最初のキーフレームから
    /// 開始し、それより前のサンプルは読み飛ばす (group はキーフレームでしか開始できない)。
    fn next_frame_paced(&mut self, stop: &AtomicBool) -> Result<Option<EncodedFrame>> {
        loop {
            let Some(sample) = self.next_video_sample()? else {
                // 1 周分のメディア尺 (最終サンプルの尺を含む) が経過するまで待ってから
                // 次の周回へ入る。待たずに再開すると、周回ごとに最終サンプルの尺だけ
                // 実時間より速く進んでしまう。
                let loop_end = self.pacing_deadline(self.loop_duration)?;
                let now = Instant::now();
                if loop_end > now {
                    if sleep_interruptibly(stop, loop_end - now) {
                        return Ok(None);
                    }
                    // ペーシングの基準を 1 周分だけ進め、周回をまたいでも平均速度を保つ
                    self.loop_start = loop_end;
                } else {
                    // 送信が遅れて周回の終端を過ぎている場合は、追い上げ送信を避けるため
                    // 基準を現在時刻に戻す
                    self.loop_start = now;
                }
                self.rewind()?;
                continue;
            };
            let deadline = self.pacing_deadline(sample.timestamp)?;
            let now = Instant::now();
            if deadline > now && sleep_interruptibly(stop, deadline - now) {
                return Ok(None);
            }

            let timestamp = sample
                .timestamp
                .checked_add(self.loop_offset)
                .ok_or_else(|| Error::Other("MP4 timestamp is out of range".to_string()))?;
            let data = if sample.keyframe && self.codec == Mp4VideoCodec::Av1 {
                av1_payload_with_sequence_header(&self.video_config, sample.data)
            } else {
                sample.data
            };
            let video_config = if sample.keyframe {
                Some(self.video_config.clone())
            } else {
                None
            };
            return Ok(Some(EncodedFrame {
                data: data.into(),
                is_keyframe: sample.keyframe,
                timestamp,
                video_config,
            }));
        }
    }

    /// メディア時刻に対応するペーシング期限を返す
    fn pacing_deadline(&self, media_time: u64) -> Result<Instant> {
        self.loop_start
            .checked_add(media_time_to_duration(media_time, self.info.timescale))
            .ok_or_else(|| Error::Other("MP4 pacing deadline is out of range".to_string()))
    }

    /// 先頭のキーフレームまで読み飛ばして次の映像サンプルを返す
    ///
    /// 末尾に達した場合は `Ok(None)` を返す。
    fn next_video_sample(&mut self) -> Result<Option<VideoSample>> {
        loop {
            let Some(sample) = self
                .demuxer
                .next_sample()
                .map_err(|e| Error::Other(format!("failed to read MP4 sample: {e}")))?
            else {
                return Ok(None);
            };
            if sample.track.track_id != self.track_id {
                continue;
            }
            if self.need_keyframe && !sample.keyframe {
                continue;
            }
            self.need_keyframe = false;

            let offset = sample.data_offset as usize;
            let end = offset
                .checked_add(sample.data_size)
                .ok_or_else(|| Error::Other("MP4 sample offset is out of range".to_string()))?;
            let data = self
                .data
                .get(offset..end)
                .ok_or_else(|| Error::Other("MP4 sample offset is out of range".to_string()))?
                .to_vec();
            return Ok(Some(VideoSample {
                keyframe: sample.keyframe,
                timestamp: sample.timestamp,
                data,
            }));
        }
    }

    /// 次の周回の先頭に戻る
    ///
    /// ペーシングの基準時刻 (`loop_start`) は呼び出し側が周回の境界で進める。
    fn rewind(&mut self) -> Result<()> {
        self.loop_offset = self
            .loop_offset
            .checked_add(self.loop_duration)
            .ok_or_else(|| Error::Other("MP4 loop offset is out of range".to_string()))?;
        self.demuxer
            .seek(Duration::ZERO)
            .map_err(|e| Error::Other(format!("failed to seek MP4 file: {e}")))?;
        self.need_keyframe = true;
        Ok(())
    }
}

/// MP4 リーダースレッドの生存管理
///
/// Drop 時に停止要求を出してスレッドを join する。実行時エラーを確認したい場合は
/// [`ReaderGuard::stop`] を呼ぶ。
pub(crate) struct ReaderGuard {
    stop_flag: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<Result<()>>>,
}

impl ReaderGuard {
    /// 停止要求つき専用スレッドの生存管理を作る
    pub(crate) fn new(
        stop_flag: Arc<AtomicBool>,
        handle: std::thread::JoinHandle<Result<()>>,
    ) -> Self {
        Self {
            stop_flag,
            handle: Some(handle),
        }
    }

    /// 停止要求を出してスレッドを join し、リーダーの実行結果を返す
    pub(crate) fn stop(mut self) -> Result<()> {
        self.stop_flag.store(true, Ordering::Release);
        match self.handle.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| Error::Other("reader thread panicked".to_string()))?,
            None => Ok(()),
        }
    }
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        // 明示的に stop() されなかった場合はここで停止する (実行結果は破棄する)
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// リーダースレッドの本体
fn run_reader(
    mut reader: Mp4VideoReader,
    stop: Arc<AtomicBool>,
    sender: mpsc::Sender<VideoInput>,
) -> Result<()> {
    loop {
        match reader.next_frame_paced(&stop) {
            Ok(Some(frame)) => {
                if !send_with_backpressure(&sender, &stop, VideoInput::Encoded(frame)) {
                    return Ok(());
                }
            }
            // 停止要求
            Ok(None) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// チャネルが満杯の場合は停止要求を見ながら再試行して送信する
///
/// `blocking_send` は停止要求を確認できないままブロックしうるため使わない
/// (Drop 時の join がハングする)。停止要求または受信側の終了で `false` を返す。
pub(crate) fn send_with_backpressure<T>(
    sender: &mpsc::Sender<T>,
    stop: &AtomicBool,
    mut value: T,
) -> bool {
    loop {
        match sender.try_send(value) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Full(returned)) => {
                value = returned;
                if sleep_interruptibly(stop, Duration::from_millis(20)) {
                    return false;
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
}

/// サンプルエントリーから入力 MP4 の映像コーデックと設定データを取り出す
///
/// 対応していないサンプルエントリーの場合は `Ok(None)` を返す。設定データに必要な
/// パラメータセットが無い場合は、受信側でトラックを構成できないためエラーにする。
/// パススルー配信 (`PROP_VIDEO_CONFIG`) と再エンコード配信 (デコーダ設定) で共有する。
///
/// - H.264: AVCDecoderConfigurationRecord 本体 (ISO/IEC 14496-15 §5.2.4.1.1)
/// - H.265: HEVCDecoderConfigurationRecord 本体 (ISO/IEC 14496-15 §8.3.3.1.2)
/// - AV1: av1C の config OBUs (`open()` がキーフレーム優先で Sequence Header OBU に置き換える)
///
/// avcC / hvcC は `Encode` がボックスヘッダを含めて出力するため、ヘッダを除いた本体を返す。
/// moq-sub の MP4 保存はこの形式を前提にサンプルエントリーを再構築する。
fn video_codec_and_config(entry: &SampleEntry) -> Result<Option<(Mp4VideoCodec, Vec<u8>)>> {
    match entry {
        SampleEntry::Avc1(b) => {
            if b.avcc_box.sps_list.is_empty() || b.avcc_box.pps_list.is_empty() {
                return Err(Error::Other(
                    "avcC box has no SPS/PPS; they are required to publish the H.264 track"
                        .to_string(),
                ));
            }
            let bytes = b
                .avcc_box
                .encode_to_vec()
                .map_err(|e| Error::Other(format!("failed to encode avcC box: {e}")))?;
            Ok(Some((Mp4VideoCodec::H264, strip_box_header(&bytes)?)))
        }
        SampleEntry::Hvc1(b) => Ok(Some(hevc_codec_config(&b.hvcc_box)?)),
        SampleEntry::Hev1(b) => Ok(Some(hevc_codec_config(&b.hvcc_box)?)),
        SampleEntry::Av01(b) => Ok(Some((Mp4VideoCodec::Av1, b.av1c_box.config_obus.clone()))),
        _ => Ok(None),
    }
}

/// hvcC から H.265 の設定データ (HEVCDecoderConfigurationRecord 本体) を組み立てる
fn hevc_codec_config(hvcc: &HvccBox) -> Result<(Mp4VideoCodec, Vec<u8>)> {
    if !has_hevc_parameter_sets(hvcc) {
        return Err(Error::Other(
            "hvcC box has no VPS/SPS/PPS; they are required to publish the H.265 track".to_string(),
        ));
    }
    let bytes = hvcc
        .encode_to_vec()
        .map_err(|e| Error::Other(format!("failed to encode hvcC box: {e}")))?;
    Ok((Mp4VideoCodec::H265, strip_box_header(&bytes)?))
}

/// hvcC に VPS / SPS / PPS が揃っているかどうか
///
/// 受信側は hvcC から 3 つすべてを取り出す前提のため、欠けている MP4 は拒否する。
/// NAL ユニット種別は ITU-T H.265 §7.4.2.2 Table 7-1 の VPS / SPS / PPS。
fn has_hevc_parameter_sets(hvcc: &HvccBox) -> bool {
    [32u8, 33, 34].iter().all(|nal_type| {
        hvcc.nalu_arrays
            .iter()
            .any(|array| array.nal_unit_type.get() == *nal_type && !array.nalus.is_empty())
    })
}

/// ボックスのバイト列からボックスヘッダを除いた本体を返す
fn strip_box_header(box_bytes: &[u8]) -> Result<Vec<u8>> {
    let (_header, header_size) = shiguredo_mp4::BoxHeader::decode(box_bytes)
        .map_err(|e| Error::Other(format!("failed to parse MP4 box header: {e}")))?;
    Ok(box_bytes[header_size..].to_vec())
}

/// AV1 のキーフレーム payload に Sequence Header を付与する
///
/// AV1 Codec ISO Media File Format Binding v1.3.0 §2.4 は同期サンプルに Sequence Header OBU を
/// 要求するが、含まれない MP4 にも対応するため、含まれないときだけ先頭に付与する。
/// moq-sub の AV1 デコーダ (dav1d) は payload 内の Sequence Header を前提とする。
fn av1_payload_with_sequence_header(sequence_header: &[u8], data: Vec<u8>) -> Vec<u8> {
    if crate::encoder::av1::extract_av1_sequence_header(&data).is_some() {
        return data;
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(sequence_header);
    payload.extend_from_slice(&data);
    payload
}

/// サンプル数と尺から平均フレームレートを求める (四捨五入)
fn average_fps(sample_count: u64, duration_units: u64, timescale: u64) -> Result<u32> {
    if duration_units == 0 {
        return Err(Error::Other(
            "MP4 video track has zero duration".to_string(),
        ));
    }
    // sample_count * timescale は u64 でオーバーフローしうるため u128 で計算する
    let numerator = u128::from(sample_count) * u128::from(timescale);
    let fps = (numerator + u128::from(duration_units) / 2) / u128::from(duration_units);
    let fps = u32::try_from(fps)
        .map_err(|_| Error::Other(format!("computed frame rate is out of range: {fps}")))?;
    if fps == 0 {
        let seconds = duration_units as f64 / timescale as f64;
        return Err(Error::Other(format!(
            "average frame rate rounds to 0 fps ({sample_count} samples over {seconds:.3} seconds); at least 1 fps is required"
        )));
    }
    Ok(fps)
}

/// サンプルの最大ビットレート (kbps) を求める
///
/// draft-ietf-moq-msf-02 §5.2.23 (Maximum Bitrate) は audio / video track への
/// 記載を MUST とするため、1 秒幅のスライディングウィンドウ内の最大バイト数から bps を
/// 算出する。ウィンドウはサンプルのタイムスタンプを右端とする半開区間 `(t - 1 秒, t]`
/// で評価する (ちょうど 1 秒前のサンプルは含めない)。全尺が 1 秒未満の場合は全尺で
/// 平均する。周回配信ではウィンドウがファイル末尾と先頭をまたぐため、先頭サンプルを
/// 1 周分ずらした列も評価する。kbps は過小報告を避けるため切り上げる。
/// サンプルは DTS 昇順であることを前提とする。
pub(crate) fn max_bitrate_kbps(
    metas: &[SampleMeta],
    timescale: u64,
    duration_units: u64,
) -> Result<u32> {
    if metas.is_empty() || duration_units == 0 {
        return Err(Error::Other(
            "cannot compute the bitrate of an empty MP4 video track".to_string(),
        ));
    }
    if duration_units < timescale {
        let total: u128 = metas.iter().map(|m| u128::from(m.size)).sum();
        let bps = total * 8 * u128::from(timescale) / u128::from(duration_units);
        return Ok(kbps_from_bps(bps));
    }

    let mut window: VecDeque<(u64, u64)> = VecDeque::new();
    let mut window_bytes: u128 = 0;
    let mut max_bytes: u128 = 0;
    let samples = metas.iter().map(|m| (m.timestamp, m.size)).chain(
        metas
            .iter()
            .map(|m| (m.timestamp.saturating_add(duration_units), m.size)),
    );
    for (timestamp, size) in samples {
        window.push_back((timestamp, size));
        window_bytes += u128::from(size);
        // ウィンドウ先頭から 1 秒以上離れたサンプルを落とす
        while let Some(&(front_timestamp, front_size)) = window.front() {
            if timestamp.saturating_sub(front_timestamp) >= timescale {
                window.pop_front();
                window_bytes -= u128::from(front_size);
            } else {
                break;
            }
        }
        max_bytes = max_bytes.max(window_bytes);
    }
    Ok(kbps_from_bps(max_bytes * 8))
}

/// bps を kbps に切り上げる (0 にはしない)
fn kbps_from_bps(bps: u128) -> u32 {
    let kbps = bps.div_ceil(1000).max(1);
    u32::try_from(kbps).unwrap_or(u32::MAX)
}

/// メディア時刻 (timescale 単位) を実時間に変換する
fn media_time_to_duration(timestamp: u64, timescale: u64) -> Duration {
    // timescale は NonZeroU32 由来のため 0 にはならない
    let micros = u128::from(timestamp) * 1_000_000 / u128::from(timescale);
    Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;
