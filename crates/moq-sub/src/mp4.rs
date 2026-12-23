//! 受信サンプルの MP4 録画
//!
//! MoQ で受信したエンコード済みサンプル (AV1 / H.264 / H.265 / VP8 / VP9 / Opus / AAC-LC) を
//! 再エンコードせずに MP4 ファイルへ書き出す。ファイル I/O と mux は専用 OS スレッドが所有し、
//! pipeline 側は [`RecorderSender`] でサンプルを送るだけにして、tokio ランタイムで blocking I/O
//! を行わない。
//!
//! トラックのタイムスケールはマイクロ秒 (1_000_000) 固定とし、LOC の Timestamp / Timescale
//! から変換したサンプル時刻を duration の累積で表現する。LOCMAF の track は DTS を CMAF
//! Header の timescale でマイクロ秒に換算した値をサンプル時刻として渡す。
//!
//! locmaf / cmaf の track は CMAF Header の stsd の sample entry をそのまま使う。LOC の track は
//! CMAF Header を持たないため、映像は Video Config (AV1 / H.264 / H.265) または最初の
//! キーフレームの payload (VP8 / VP9)、音声は Audio Config (OpusHead / AudioSpecificConfig)
//! または catalog の値から sample entry を組み立てる。
//!
//! CENC で保護された track を含む録画は fragmented MP4 で書く。sample 単位の暗号化情報は
//! 非 fragmented MP4 の `Mp4FileMuxer` が扱えないため、`Fmp4SegmentMuxer` に chunk 単位で
//! 渡し、`senc` / `saiz` / `saio` を moof に書く (ISO/IEC 23001-7:2023 7.2)。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::ops::Bound::{Excluded, Unbounded};

use bytes::Bytes;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use shiguredo_mp4::TrackKind;
use shiguredo_mp4::bitstream::aac::{
    AudioObjectType, AudioSpecificConfig, ChannelConfiguration, Mp4aSampleEntryConfig,
    SamplingFrequency, build_mp4a_box, parse_audio_specific_config,
};
use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};
use shiguredo_mp4::bitstream::h265::{
    H265ConstantFrameRate, H265SampleEntryConfig, build_hev1_box, build_hvc1_box,
};
use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
use shiguredo_mp4::bitstream::vp9::{
    Vp9SampleEntryConfig, build_vp09_box, parse_frame_header as parse_vp9_frame_header,
};
use shiguredo_mp4::boxes::{PsshBox, SampleEncryptionInfo, SampleEntry};
use shiguredo_mp4::descriptors::EsDescriptor;
use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Mp4FileMuxer, Sample, SegmentMuxerOptions};

use moq_codec::read_ps_nal;
use shiguredo_moqt::loc::audio_config::OpusHead;

use crate::decoder;
use crate::error::{Error, Result};

/// MP4 のトラックタイムスケール (マイクロ秒)
const TRACK_TIMESCALE: NonZeroU32 = NonZeroU32::new(1_000_000).expect("1_000_000 is non-zero");

/// 期待サンプル尺の 1.5 倍を超えて間隔が空いたサンプルを書き出さずに待つ時間 (wall-clock)
///
/// video の group は並行に処理されるため、後続 group のキーフレームが中間サンプルより先に
/// 到着し得る。そのまま「手元にある次のサンプル」を後続とみなすと duration が膨張するため、
/// 間隔が期待尺から外れたサンプルは後続の到着を待つ。この時間が経過しても到着しない場合は
/// 実際の間隔 (ギャップ) として確定する。
const REORDER_HOLD_DURATION: Duration = Duration::from_secs(1);

/// トラック開始オフセットとして許容する最大値 (マイクロ秒)
///
/// これを超える差は Timescale の混在などで時間軸が異なるとみなす。開始オフセットは 0 にし、
/// 基準時刻より前のサンプルの破棄もしない (別の時間軸として録画を続ける)。
const MAX_TRACK_START_OFFSET_US: u64 = 60_000_000;

/// catalog のフレームレートが取得できない場合の video のサンプル尺 (30 fps 相当)
const VIDEO_FALLBACK_DURATION_US: u64 = 33_333;

/// audio のサンプル尺のフォールバック (Opus の 20 ms 固定フレーム)
///
/// AAC-LC 以外の codec と、sample rate が 0 の AAC にも使う。
const AUDIO_FALLBACK_DURATION_US: u64 = 20_000;

/// AAC-LC の 1 フレームあたりのサンプル数 (チャンネル単位)
///
/// ISO/IEC 14496-3 §4.5.2.1 により AAC-LC のフレーム長は 1024 サンプル固定である。
const AAC_LC_SAMPLES_PER_FRAME: u32 = 1024;

/// 破棄を警告ログに出す上限 (これを超えたら debug に落とす)
const DROP_WARN_LIMIT: u64 = 5;

/// 録画する video トラックの情報 (catalog 由来)
#[derive(Debug, Clone)]
pub(crate) struct VideoSetup {
    /// RFC 6381 の codec 文字列 (av01 / avc1 / hvc1 / hev1 / vp8 / vp08 / vp09)
    pub codec: String,
    /// catalog のフレームレート (duration の期待値に使う)
    pub fps: f64,
    /// catalog の最大エンコード幅 (VP8 / VP9 の sample entry に使う)
    ///
    /// draft-ietf-moq-msf-02 §5.2.27 (Width) の値であり、単一のキーフレームの寸法ではなく
    /// track 全体の値である。VP8 / VP9 の sample entry の幅は track 全体を収容する必要が
    /// あるため、この値を使う。
    pub width: u32,
    /// catalog の最大エンコード高さ (draft-ietf-moq-msf-02 §5.2.28 (Height))
    pub height: u32,
    /// CMAF Header の sample entry (locmaf / cmaf の track のみ)
    ///
    /// locmaf / cmaf の track は CMAF Header の stsd に sample entry を持つため、sample ごとに
    /// 届く Video Config からではなくこの entry を使って MP4 を書く。LOC の track は
    /// `None` であり、codec に応じて Video Config または最初のキーフレームの payload から
    /// sample entry を構築する。
    pub sample_entry: Option<SampleEntry>,
}

/// 録画する audio トラックの情報 (catalog 由来)
#[derive(Debug, Clone)]
pub(crate) struct AudioSetup {
    /// サンプリングレート (Hz、catalog の samplerate)
    ///
    /// draft-ietf-moq-msf-02 §5.2.29 (Audio sample rate) の値である。
    pub sample_rate: u32,
    /// チャンネル数 (catalog の channelConfig を 1 / 2 に解決した値)
    ///
    /// draft-ietf-moq-msf-02 §5.2.30 (Channel configuration) の値である。
    pub channels: u8,
    /// RFC 6381 の codec 文字列 (opus / mp4a / mp4a.40.2 など)
    ///
    /// locmaf packaging の track は CMAF Header の sample entry を使うため、`mp4a.*` の
    /// どの値でも入り得る。
    pub codec: String,
    /// CMAF Header の sample entry (locmaf / cmaf の track のみ)
    ///
    /// locmaf / cmaf の track は stsd の sample entry (Opus / mp4a) をそのまま使う。LOC の track は
    /// `None` であり、codec に応じて OpusHead / AudioSpecificConfig / catalog の値から
    /// sample entry を構築する。
    pub sample_entry: Option<SampleEntry>,
}

/// 録画対象のトラック情報
#[derive(Debug, Clone)]
pub(crate) struct Setup {
    /// video トラック (購読していない場合は `None`)
    pub video: Option<VideoSetup>,
    /// audio トラック (購読していない場合は `None`)
    pub audio: Option<AudioSetup>,
    /// fragmented MP4 で書くか
    ///
    /// CENC で保護された track を含む録画では `true` になる。保護された sample は
    /// `senc` / `saiz` / `saio` を moof に持つ必要があり、非 fragmented MP4 の
    /// `Mp4FileMuxer` では表現できない。
    pub fragmented: bool,
    /// init segment の `moov` に書く `pssh`
    ///
    /// 録画する track の CMAF Header の `pssh` を和集合にしたものである。fragmented の
    /// ときだけ使う (保護が含まれない場合の非 fragmented の出力は変えない)。
    pub pssh_boxes: Vec<PsshBox>,
}

/// 録画する video サンプル
#[derive(Debug)]
pub(crate) struct VideoSample {
    /// サンプルの時刻 (LOC の Timestamp。locmaf / cmaf は DTS をマイクロ秒に換算した値)
    pub timestamp: Option<u64>,
    /// サンプルの時刻のタイムスケール (locmaf / cmaf はマイクロ秒の 1,000,000)
    pub timescale: Option<u64>,
    /// キーフレームかどうか
    pub keyframe: bool,
    /// キーフレームに付与される PROP_VIDEO_CONFIG
    pub config: Option<Vec<u8>>,
    /// エンコード済みペイロード
    pub data: Bytes,
}

/// 録画する audio サンプル
#[derive(Debug)]
pub(crate) struct AudioSample {
    /// サンプルの時刻 (LOC の Timestamp。locmaf / cmaf は DTS をマイクロ秒に換算した値)
    pub timestamp: Option<u64>,
    /// サンプルの時刻のタイムスケール (locmaf / cmaf はマイクロ秒の 1,000,000)
    pub timescale: Option<u64>,
    /// 先頭サンプルに付与される Audio Config の解釈結果
    pub config: AudioConfigState,
    /// エンコード済みペイロード
    pub data: Vec<u8>,
}

/// 録画する audio サンプルが運ぶ Audio Config の解釈結果
///
/// draft-ietf-moq-loc-05 §2.3.3.1 (Audio Config) は codec ごとの設定を運ぶ。Opus は
/// OpusHead (RFC 7845 §5.1)、AAC は AudioSpecificConfig (ISO/IEC 14496-3 §1.6.2.1) である。
/// 解析できなかった設定を「未観測」と取り違えると、catalog の値から設定を合成して誤った
/// sample entry を書いてしまうため、未観測 (`None`) と解析失敗 (`Invalid`) を区別する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AudioConfigState {
    /// Audio Config がまだ届いていない
    None,
    /// OpusHead として解析できた
    Opus(OpusHead),
    /// AudioSpecificConfig として解析できた
    Aac(AudioSpecificConfig),
    /// Audio Config が届いたが、codec の設定として解析できなかった
    Invalid,
}

/// 録画に関係する音声 codec の種別
///
/// Audio Config の中身は codec 依存であるため、受信側は codec の種別を知らずに解釈できない。
/// 録画対象かどうかとは別に、設定の解釈方法を決めるために使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioCodecKind {
    /// Opus (Audio Config は OpusHead、RFC 7845 §5.1)
    Opus,
    /// AAC (`mp4a` / `mp4a.*`。Audio Config は AudioSpecificConfig)
    Aac,
    /// 録画対象外の codec
    Other,
}

impl AudioCodecKind {
    /// catalog の RFC 6381 codec 文字列から種別を求める
    pub(crate) fn from_codec(codec: &str) -> Self {
        if decoder::is_opus_codec(codec) {
            Self::Opus
        } else if decoder::is_aac_codec(codec) {
            Self::Aac
        } else {
            Self::Other
        }
    }
}

/// 音声の Audio Config を codec 種別に応じて解釈する
///
/// Audio Config が無い場合は [`AudioConfigState::None`]、届いたが codec の設定として
/// 解析できない場合は [`AudioConfigState::Invalid`] を返す。
pub(crate) fn parse_audio_config(codec: AudioCodecKind, config: Option<&[u8]>) -> AudioConfigState {
    let Some(config) = config else {
        return AudioConfigState::None;
    };
    match codec {
        AudioCodecKind::Opus => match OpusHead::parse(config) {
            Some(head) => AudioConfigState::Opus(head),
            None => AudioConfigState::Invalid,
        },
        AudioCodecKind::Aac => match parse_audio_specific_config(config) {
            Ok(asc) => AudioConfigState::Aac(asc),
            Err(_) => AudioConfigState::Invalid,
        },
        // 録画対象外の codec の Audio Config は解釈しない。届いたこと自体は「未観測」では
        // ないため Invalid として扱う
        AudioCodecKind::Other => AudioConfigState::Invalid,
    }
}

/// 音声を MP4 へ録画できる codec か
///
/// Opus は OpusHead から sample entry を作る。AAC は `mp4a.40.2` (AAC-LC) が catalog で
/// 確定していれば AudioSpecificConfig が無くても catalog の値から合成できる。bare `mp4a` は
/// AAC-LC を特定しない (RFC 6381 §3.3) ため、Audio Config が AAC-LC と解析できた場合だけ
/// 録画する。`mp4a.40.5` などの AAC-LC 以外の object type は録画しない。
pub(crate) fn is_recordable_audio_codec(codec: &str) -> bool {
    decoder::is_opus_codec(codec) || codec == "mp4a" || codec == "mp4a.40.2"
}

/// fragmented MP4 で録画する 1 sample 分の情報
///
/// CENC で保護された track は sample の暗号化情報を持つ。`timestamp` / `duration` /
/// `timescale` はソースの CMAF chunk の値 (mdhd の timescale と trun の値) をそのまま使う。
#[derive(Debug, Clone)]
pub(crate) struct FragmentedSample {
    /// decode time (チャンクの timescale 単位)
    pub timestamp: u64,
    /// sample の尺 (チャンクの timescale 単位)
    pub duration: u32,
    /// キーフレームかどうか
    pub keyframe: bool,
    /// エンコード済みペイロード (保護された track では暗号化されたまま)
    pub data: FragmentedSampleData,
    /// CENC の per-sample 暗号化情報 (保護されていない track は `None`)
    pub encryption_info: Option<SampleEncryptionInfo>,
}

/// fragmented MP4 の sample payload
///
/// 映像は大きいので `Bytes` のまま保持し、音声は小さいので `Vec<u8>` で保持する。
#[derive(Debug, Clone)]
pub(crate) enum FragmentedSampleData {
    /// 映像など共有する payload
    Bytes(Bytes),
    /// 音声など小さく長く保持する payload
    Vec(Vec<u8>),
}

impl FragmentedSampleData {
    /// 書き出すバイト列を返す
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Vec(vec) => vec,
        }
    }
}

impl From<Bytes> for FragmentedSampleData {
    fn from(bytes: Bytes) -> Self {
        Self::Bytes(bytes)
    }
}

impl From<Vec<u8>> for FragmentedSampleData {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Vec(bytes)
    }
}

impl FragmentedChunk {
    /// 先頭 sample の DTS を返す
    ///
    /// 並べ替えにだけ使う。sample は空にならない前提である (受信側が空の chunk を渡さない)。
    fn first_timestamp(&self) -> u64 {
        self.samples.first().map_or(0, |sample| sample.timestamp)
    }
}

/// 録画対象のトラック種別
///
/// MP4 の [`TrackKind`] は字幕も取り得るが、本モジュールは video / audio のみを扱う。
/// 内部の状態管理を 2 値に閉じることで、字幕の分岐を書かなくて済むようにする。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum TrackId {
    /// 映像トラック
    Video,
    /// 音声トラック
    Audio,
}

impl From<TrackId> for TrackKind {
    fn from(id: TrackId) -> Self {
        match id {
            TrackId::Video => TrackKind::Video,
            TrackId::Audio => TrackKind::Audio,
        }
    }
}

/// ライタースレッドへ送るメッセージ
#[derive(Debug)]
enum Message {
    /// video サンプル
    Video(VideoSample),
    /// audio サンプル
    Audio(AudioSample),
    /// fragmented MP4 の 1 chunk
    FragmentedChunk {
        /// チャンクのトラック種別
        kind: TrackId,
        /// チャンクの timescale (mdhd の値)
        timescale: u32,
        /// チャンクに含まれる sample 列
        samples: Vec<FragmentedSample>,
    },
    /// video トラックの放棄
    ///
    /// locmaf / cmaf の composition time offset が 0 でないなど、受信した sample を MP4 の video
    /// トラックとして書き続けられない場合に送る。保留中の video サンプルを捨て、audio の
    /// 録画開始待ちを解く。
    AbandonVideo,
    /// 録画を確定して終了する
    Finish,
}

/// fragmented MP4 で書く 1 chunk
///
/// 1 chunk = 1 media segment として書き出す。`timestamp` / `duration` / `timescale` は
/// ソースの CMAF chunk の値であり、マイクロ秒への換算はしない。
#[derive(Debug)]
struct FragmentedChunk {
    /// チャンクのトラック種別
    kind: TrackId,
    /// チャンクの timescale (mdhd の値)
    timescale: u32,
    /// チャンクに含まれる sample 列
    samples: Vec<FragmentedSample>,
}

/// 最初に受け入れた video のキーフレーム
///
/// sample entry の構築には「最初に書き出したサンプル」ではなく「最初に受け入れた
/// キーフレーム」の payload と PROP_VIDEO_CONFIG を使う。基準時刻より 60 秒以上前の
/// timestamp を持つ delta は破棄されずに受理されうるため、flush の順序に依ると VP9 の
/// sample entry を delta の payload から作ってしまう ([`MAX_TRACK_START_OFFSET_US`] を参照)。
#[derive(Debug)]
struct VideoKeyframe {
    /// キーフレームに付与された PROP_VIDEO_CONFIG (avcC / hvcC / av1C の config OBUs)
    ///
    /// VP8 / VP9 は codec 固有の設定を持たないため `None` になる。
    config: Option<Vec<u8>>,
    /// キーフレームのエンコード済みペイロード
    data: Bytes,
}

/// 書き出し待ちのサンプル
#[derive(Debug)]
struct PendingSample {
    /// トラック種別
    kind: TrackId,
    /// キーフレームかどうか
    keyframe: bool,
    /// エンコード済みペイロード
    data: PendingSampleData,
    /// ライタースレッドが受け取った時刻 (後続到着の待ち時間の判定に使う)
    arrived_at: Instant,
}

/// 書き出し待ちのサンプルのペイロード
///
/// 映像は大きいので `Bytes` のまま保持し、音声は小さいので `Vec<u8>` で保持する。
#[derive(Debug)]
enum PendingSampleData {
    /// 映像など共有する payload
    Bytes(Bytes),
    /// 音声など小さく長く保持する payload
    Vec(Vec<u8>),
}

impl PendingSampleData {
    /// 書き出すバイト列を返す
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Vec(vec) => vec,
        }
    }
}

/// サンプルエントリーの構築状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryState {
    /// 未構築
    Pending,
    /// 構築済み
    Built,
    /// 構築に失敗して録画を止めた
    Failed,
}

/// トラックごとの録画状態
#[derive(Debug)]
struct Track {
    /// 直前に観測した LOC の Timescale
    timescale: Option<u64>,
    /// 書き出し済みサンプルのメディア時刻の終端。この値より前の時刻のサンプルは
    /// トラック内の昇順を保てないため破棄する (終端と同時刻のサンプルは受理する)
    last_flushed_end_us: Option<u64>,
    /// 直前に書き出したサンプルの尺 (基準時刻の加算を含まない)
    last_duration_us: Option<u64>,
    /// サンプルエントリーの構築状態
    entry_state: EntryState,
    /// 破棄したサンプル数
    dropped: u64,
}

impl Track {
    /// トラックの初期状態を作る
    fn new() -> Self {
        Self {
            timescale: None,
            last_flushed_end_us: None,
            last_duration_us: None,
            entry_state: EntryState::Pending,
            dropped: 0,
        }
    }
}

/// 録画のハンドル
///
/// drop 時にもライタースレッドを join して finalize するため、`run` の早期 return でも
/// ファイルは可能な限り確定される。
pub(crate) struct Recorder {
    /// ライタースレッドへ送る送信側
    sender: Option<mpsc::Sender<Message>>,
    /// ライタースレッド
    handle: Option<std::thread::JoinHandle<Result<()>>>,
    /// fragmented MP4 で書くか
    fragmented: bool,
}

impl Recorder {
    /// 録画を開始する
    ///
    /// ファイルは最初のサンプルを書き出す時点で作成し、既存ファイルは truncate して
    /// 上書きする。録画対象のサンプルが 1 件も無い場合はファイルを作成せず、既存ファイルも
    /// 変更しない。
    pub(crate) fn start<P: AsRef<Path>>(path: P, setup: Setup) -> Result<Self> {
        let fragmented = setup.fragmented;
        let (sender, receiver) = mpsc::channel();
        let path = path.as_ref().to_path_buf();
        tracing::info!("MP4 recording started: path={}", path.display());
        let handle = std::thread::Builder::new()
            .name("mp4-writer".to_string())
            .spawn(move || writer_thread(receiver, path, setup))
            .map_err(|e| Error::Other(format!("failed to spawn MP4 writer thread: {e}")))?;
        Ok(Self {
            sender: Some(sender),
            handle: Some(handle),
            fragmented,
        })
    }

    /// サンプル送信用のハンドルを返す
    pub(crate) fn sender(&self) -> RecorderSender {
        RecorderSender {
            sender: self
                .sender
                .as_ref()
                .expect("recorder is not finished")
                .clone(),
            fragmented: self.fragmented,
        }
    }

    /// 終了してライタースレッドを待ち合わせる
    ///
    /// 終了メッセージを送ってライタースレッドを確定させるため、`RecorderSender` の clone が
    /// 残っていても待ち続けない。録画中の I/O エラーや finalize の失敗は `Err` で返す。
    pub(crate) fn finish(mut self) -> Result<()> {
        self.send_finish();
        self.sender.take();
        self.join()
    }

    /// ライタースレッドへ終了メッセージを送る
    fn send_finish(&mut self) {
        if let Some(sender) = self.sender.as_ref() {
            let _ = sender.send(Message::Finish);
        }
    }

    /// ライタースレッドの終了を待つ
    fn join(&mut self) -> Result<()> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        match handle.join() {
            Ok(result) => result,
            Err(_) => Err(Error::Other("MP4 writer thread panicked".to_string())),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // `finish` を経由しなかった場合 (早期 return など) も finalize を試みる
        self.send_finish();
        self.sender.take();
        if let Err(e) = self.join() {
            tracing::error!("Failed to finalize MP4 recording: {e}");
        }
    }
}

/// サンプル送信用のハンドル
///
/// clone して複数の stream task から使う。
#[derive(Clone)]
pub(crate) struct RecorderSender {
    /// ライタースレッドへ送るチャネル
    sender: mpsc::Sender<Message>,
    /// fragmented MP4 で書くか
    fragmented: bool,
}

impl RecorderSender {
    /// fragmented MP4 で書くか
    ///
    /// `true` の場合、LOCMAF の track は [`Self::fragmented_chunk`] で chunk 単位に
    /// 送る。`false` の場合は従来と同じ sample 単位の経路を使う。
    pub(crate) fn is_fragmented(&self) -> bool {
        self.fragmented
    }

    /// video サンプルを送る
    pub(crate) fn video(&self, sample: VideoSample) {
        self.send(Message::Video(sample));
    }

    /// audio サンプルを送る
    pub(crate) fn audio(&self, sample: AudioSample) {
        self.send(Message::Audio(sample));
    }

    /// fragmented MP4 の 1 chunk を送る
    ///
    /// 録画する track に CENC で保護されたものが含まれる場合だけ使う。`samples` は
    /// ソースの CMAF chunk の sample 列であり、`timescale` はその chunk の timescale で
    /// ある。
    pub(crate) fn fragmented_chunk(
        &self,
        kind: TrackId,
        timescale: u32,
        samples: Vec<FragmentedSample>,
    ) {
        self.send(Message::FragmentedChunk {
            kind,
            timescale,
            samples,
        });
    }

    /// video トラックの放棄を伝える
    ///
    /// 以後の video サンプルは破棄され、audio の録画開始待ちが解ける。録画済みの video
    /// サンプルはそのまま残る。
    pub(crate) fn abandon_video(&self) {
        self.send(Message::AbandonVideo);
    }

    /// メッセージを送る
    ///
    /// チャネルは無制限のため、ライタースレッドが遅れても送信側は待たない。録画は
    /// best-effort であり、ライタースレッドの終了後に届いたサンプルは破棄する。
    fn send(&self, message: Message) {
        let _ = self.sender.send(message);
    }
}

/// ライタースレッドの本体
fn writer_thread(receiver: mpsc::Receiver<Message>, path: PathBuf, setup: Setup) -> Result<()> {
    if setup.fragmented {
        return fragmented_writer_thread(receiver, path, setup);
    }
    let mut writer = Writer::new(path, setup);
    for message in receiver {
        match message {
            Message::Finish => break,
            Message::Video(sample) => writer.handle_video(sample),
            Message::Audio(sample) => writer.handle_audio(sample),
            // fragmented 経路のメッセージは非 fragmented の録画では使わない
            Message::FragmentedChunk { .. } => {}
            Message::AbandonVideo => writer.handle_abandon_video(),
        }
    }
    writer.finish()
}

/// fragmented MP4 のライタースレッドの本体
///
/// CENC で保護された track を含む録画だけがこの経路を通る。録画する track は LOCMAF に
/// 限るため、非 fragmented 経路の [`VideoSample`] / [`AudioSample`] は届かない
/// (届いても無視する)。
fn fragmented_writer_thread(
    receiver: mpsc::Receiver<Message>,
    path: PathBuf,
    setup: Setup,
) -> Result<()> {
    let mut writer = FragmentedWriter::new(path, setup);
    for message in receiver {
        match message {
            Message::Finish => break,
            Message::FragmentedChunk {
                kind,
                timescale,
                samples,
            } => writer.handle_chunk(FragmentedChunk {
                kind,
                timescale,
                samples,
            }),
            Message::AbandonVideo => writer.handle_abandon_video(),
            // 録画対象は LOCMAF の track に限るため、非 fragmented 経路の sample は無視する
            Message::Video(_) | Message::Audio(_) => {}
        }
    }
    writer.finish()
}
/// 最初の chunk が揃うまでに保持する chunk 数の上限
///
/// 録画対象の track の最初の chunk が届かないまま保持し続けるとメモリを消費し尽くす。
/// 設計上、全 track の最初の chunk が揃うまでファイルは書かないため、上限に達したら
/// 録画を失敗させる (届かなかった track を黙って落として欠落した録画を作らない)。
const MAX_PENDING_CHUNKS: usize = 4096;

/// fragmented MP4 への書き出し状態
///
/// 1 chunk = 1 media segment として書き出す。`Fmp4SegmentMuxer` は
/// `create_media_segment_metadata` で track と sample entry を登録してからでないと
/// `init_segment_bytes` が `EmptyTracks` を返すため、録画する全 track の最初の chunk の
/// metadata を作ってから init segment を書く。
struct FragmentedWriter {
    /// 出力ファイルパス
    path: PathBuf,
    /// 録画対象のトラック情報
    setup: Setup,
    /// muxer (最初の chunk が揃ってから作る)
    muxer: Option<Fmp4SegmentMuxer>,
    /// 出力ファイル
    file: Option<BufWriter<File>>,
    /// 録画を諦めた原因 (I/O エラーなど)
    failed: Option<String>,
    /// 録画を開始したか (init segment を書いたか)
    started: bool,
    /// 映像トラックの最初の chunk を見たか
    video_first_seen: bool,
    /// 音声トラックの最初の chunk を見たか
    audio_first_seen: bool,
    /// 映像トラックを放棄したか
    video_abandoned: bool,
    /// 最初の chunk が揃うまでに届いた chunk (到着順)
    pending: Vec<FragmentedChunk>,
    /// 映像トラックの最後に書いた chunk の終端 (チャンクの timescale 単位)
    video_last_end: Option<u64>,
    /// 音声トラックの最後に書いた chunk の終端 (チャンクの timescale 単位)
    audio_last_end: Option<u64>,
    /// 書き出した chunk 数
    written_chunks: u64,
    /// 書き出した sample 数
    written_samples: u64,
}

impl FragmentedWriter {
    /// 空の状態を作る
    fn new(path: PathBuf, setup: Setup) -> Self {
        Self {
            path,
            setup,
            muxer: None,
            file: None,
            failed: None,
            started: false,
            video_first_seen: false,
            audio_first_seen: false,
            video_abandoned: false,
            pending: Vec::new(),
            video_last_end: None,
            audio_last_end: None,
            written_chunks: 0,
            written_samples: 0,
        }
    }

    /// chunk を受け入れる
    fn handle_chunk(&mut self, chunk: FragmentedChunk) {
        if self.failed.is_some() || chunk.samples.is_empty() {
            return;
        }
        if !self.is_recorded_track(chunk.kind) || self.is_abandoned(chunk.kind) {
            return;
        }
        if self.started {
            let result = self.append_chunk(&chunk);
            self.run_step(result);
            return;
        }
        // 録画する全 track の最初の chunk が揃うまで、届いた chunk を到着順に保持する。
        // init segment は track と sample entry を登録した後にしか作れないためである
        match chunk.kind {
            TrackId::Video => self.video_first_seen = true,
            TrackId::Audio => self.audio_first_seen = true,
        }
        self.pending.push(chunk);
        // 最初の chunk が揃わないまま保持し続けるとメモリを消費し尽くすため、上限を設ける。
        // 全 track の最初の chunk が揃うまでファイルを書かない設計のため、上限に達したら
        // 録画を失敗させる。
        if !self.all_first_chunks_ready() && self.pending.len() > MAX_PENDING_CHUNKS {
            self.failed = Some(format!(
                "the first chunk of every recorded track did not arrive within {MAX_PENDING_CHUNKS} chunks"
            ));
            tracing::error!(
                "Fragmented MP4 recording failed because the first chunk of every recorded track did not arrive: path={}",
                self.path.display()
            );
            return;
        }
        if self.all_first_chunks_ready() {
            let result = self.start_recording();
            self.run_step(result);
        }
    }

    /// video トラックの放棄を処理する
    ///
    /// locmaf / cmaf の composition time offset が 0 でない場合に呼ぶ。init segment を書く前なら
    /// 映像を録画対象から外し、書いた後なら以後の映像 chunk を捨てる (fragmented MP4 の
    /// init segment から track を後付けで外すことはできない)。
    fn handle_abandon_video(&mut self) {
        if self.failed.is_some() || self.setup.video.is_none() || self.video_abandoned {
            return;
        }
        self.video_abandoned = true;
        self.pending.retain(|chunk| chunk.kind != TrackId::Video);
        if self.started {
            tracing::warn!(
                "Stopping fragmented MP4 recording for the video track; the init segment keeps the track"
            );
            return;
        }
        if self.setup.audio.is_none() {
            tracing::warn!("Stopping fragmented MP4 recording for the video track");
            return;
        }
        tracing::warn!(
            "Stopping fragmented MP4 recording for the video track; continuing with audio only"
        );
        // 映像を待っていた音声の録画を始められるようにする
        if self.all_first_chunks_ready() {
            let result = self.start_recording();
            self.run_step(result);
        }
    }

    /// 処理結果を反映する
    fn run_step(&mut self, result: Result<()>) {
        if let Err(e) = result {
            tracing::error!(
                "Failed to write fragmented MP4 file: path={} error={e}",
                self.path.display()
            );
            self.failed = Some(e.to_string());
        }
    }

    /// 録画する track か
    fn is_recorded_track(&self, kind: TrackId) -> bool {
        match kind {
            TrackId::Video => self.setup.video.is_some(),
            TrackId::Audio => self.setup.audio.is_some(),
        }
    }

    /// 放棄済みの track か
    fn is_abandoned(&self, kind: TrackId) -> bool {
        match kind {
            TrackId::Video => self.video_abandoned,
            TrackId::Audio => false,
        }
    }

    /// 録画する全 track の最初の chunk が揃ったか
    fn all_first_chunks_ready(&self) -> bool {
        let video_ready =
            self.setup.video.is_none() || self.video_abandoned || self.video_first_seen;
        let audio_ready = self.setup.audio.is_none() || self.audio_first_seen;
        video_ready && audio_ready
    }

    /// 保持していた chunk から init segment と最初の media segment を書き出す
    fn start_recording(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            // 録画対象の track が全て放棄された (書き出す chunk が無い)
            return Ok(());
        }
        // 録画する各 track の最初の chunk の先頭 sample の DTS をマイクロ秒に換算し、
        // 最小値を基準時刻にする。基準時刻より遅れて始まる track は、最初の sample の
        // duration を差の分だけ伸ばして track 間の相対時刻を保つ (既存の Mp4FileMuxer
        // 経路と同じ規則)
        let base_dts_us = self.base_dts_us()?;
        let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
            pssh_boxes: self.setup.pssh_boxes.clone(),
            ..Default::default()
        })
        .map_err(|e| Error::Other(format!("failed to create fMP4 muxer: {e}")))?;
        let mut segments = Vec::new();
        let mut first_of_track: BTreeMap<TrackId, bool> = BTreeMap::new();
        // 保持した chunk を track ごとに DTS の昇順へ並べ替える。到着順のまま書くと、
        // 同じ track の chunk が逆順で届いたときに tfdt がソースの DTS と逆転する。
        // 並べ替えは track 内だけに閉じ、track をまたぐ順序は到着順を保つ
        let mut pending = std::mem::take(&mut self.pending);
        pending.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .then_with(|| a.first_timestamp().cmp(&b.first_timestamp()))
        });
        for chunk in &pending {
            let first = !first_of_track.get(&chunk.kind).copied().unwrap_or(false);
            first_of_track.insert(chunk.kind, true);
            let offset_units = if first {
                self.start_offset_units(chunk, base_dts_us)?
            } else {
                0
            };
            let entry = self.sample_entry(chunk.kind)?;
            let samples = build_fragmented_samples(chunk, entry, first, offset_units)?;
            let metadata = muxer.create_media_segment_metadata(&samples).map_err(|e| {
                Error::Other(format!("failed to create a fragmented MP4 segment: {e}"))
            })?;
            segments.push((metadata, chunk_payload(chunk)));
        }
        let init = muxer.init_segment_bytes().map_err(|e| {
            Error::Other(format!(
                "failed to create a fragmented MP4 init segment: {e}"
            ))
        })?;
        let mut file = self.create_file(&init)?;
        for (metadata, payload) in segments {
            file.write_all(&metadata)?;
            file.write_all(&payload)?;
        }
        for chunk in &pending {
            self.record_written(chunk);
        }
        self.muxer = Some(muxer);
        self.file = Some(file);
        self.started = true;
        tracing::info!("Fragmented MP4 file created: path={}", self.path.display());
        Ok(())
    }

    /// 録画の基準時刻 (マイクロ秒) を求める
    ///
    /// 録画する各 track の最初の chunk の先頭 sample の DTS の最小値を使う。保持している
    /// chunk のうち、track ごとに最初に現れたものを対象にする。
    fn base_dts_us(&self) -> Result<u64> {
        let mut seen: BTreeMap<TrackId, bool> = BTreeMap::new();
        let mut base: Option<u64> = None;
        for chunk in &self.pending {
            if seen.insert(chunk.kind, true).is_some() {
                continue;
            }
            let Some(first) = chunk.samples.first() else {
                continue;
            };
            let dts_us = decode_timestamp_us(first.timestamp, chunk.timescale)?;
            base = Some(base.map_or(dts_us, |value| value.min(dts_us)));
        }
        base.ok_or_else(|| Error::Other("no fragmented MP4 chunks to record".to_string()))
    }

    /// 最初の chunk の先頭 sample の duration に加える値を返す
    ///
    /// 差を track の timescale に換算する中間計算は u128 で行う。換算値が u32 に収まらない
    /// 場合と、差が [`MAX_TRACK_START_OFFSET_US`] を超える場合は、時間軸が異なる入力と
    /// みなして 0 にする (既存の Mp4FileMuxer 経路と同じ扱い)。
    fn start_offset_units(&self, chunk: &FragmentedChunk, base_dts_us: u64) -> Result<u32> {
        let Some(first) = chunk.samples.first() else {
            return Ok(0);
        };
        let dts_us = decode_timestamp_us(first.timestamp, chunk.timescale)?;
        let diff_us = dts_us.saturating_sub(base_dts_us);
        if diff_us == 0 {
            return Ok(0);
        }
        if diff_us > MAX_TRACK_START_OFFSET_US {
            tracing::warn!(
                "Track start offset is too large, starting the track at 0: kind={:?}, offset_us={diff_us}",
                chunk.kind
            );
            return Ok(0);
        }
        let units = u128::from(diff_us) * u128::from(chunk.timescale) / 1_000_000;
        match u32::try_from(units) {
            Ok(value) => Ok(value),
            Err(_) => {
                tracing::warn!(
                    "Track start offset does not fit in u32, starting the track at 0: kind={:?}, offset_us={diff_us}",
                    chunk.kind
                );
                Ok(0)
            }
        }
    }

    /// 最初の chunk 以降の chunk を 1 media segment として書く
    fn append_chunk(&mut self, chunk: &FragmentedChunk) -> Result<()> {
        let Some(samples_first) = chunk.samples.first() else {
            return Ok(());
        };
        // 既に書いた範囲より前から始まる chunk は、トラック内の decode 順を保てないため
        // 捨てる (並行して処理される Group の到着順が入れ替わった場合)
        let last_end = self.last_end(chunk.kind);
        if let Some(last_end) = last_end
            && samples_first.timestamp < last_end
        {
            tracing::warn!(
                "Discarding a fragmented MP4 chunk that arrived after the track timeline was written: kind={:?}, timestamp={}, last_end={last_end}",
                chunk.kind,
                samples_first.timestamp
            );
            return Ok(());
        }
        let entry = self.sample_entry(chunk.kind)?;
        let samples = build_fragmented_samples(chunk, entry, false, 0)?;
        let muxer = self
            .muxer
            .as_mut()
            .expect("muxer is created when recording starts");
        let metadata = muxer
            .create_media_segment_metadata(&samples)
            .map_err(|e| Error::Other(format!("failed to create a fragmented MP4 segment: {e}")))?;
        let payload = chunk_payload(chunk);
        let file = self
            .file
            .as_mut()
            .expect("file is created when recording starts");
        file.write_all(&metadata)?;
        file.write_all(&payload)?;
        self.record_written(chunk);
        Ok(())
    }

    /// トラックの最後に書いた chunk の終端を返す
    fn last_end(&self, kind: TrackId) -> Option<u64> {
        match kind {
            TrackId::Video => self.video_last_end,
            TrackId::Audio => self.audio_last_end,
        }
    }

    /// 書き出した chunk の情報を記録する
    fn record_written(&mut self, chunk: &FragmentedChunk) {
        let Some(last) = chunk.samples.last() else {
            return;
        };
        let end = last.timestamp.saturating_add(u64::from(last.duration));
        match chunk.kind {
            TrackId::Video => self.video_last_end = Some(end),
            TrackId::Audio => self.audio_last_end = Some(end),
        }
        self.written_chunks += 1;
        self.written_samples += chunk.samples.len() as u64;
    }

    /// 出力ファイルを作り、init segment を書く
    fn create_file(&self, init: &[u8]) -> Result<BufWriter<File>> {
        let file = File::create(&self.path).map_err(|e| {
            Error::Other(format!(
                "failed to create MP4 file: path={}: {e}",
                self.path.display()
            ))
        })?;
        let mut file = BufWriter::new(file);
        if let Err(e) = file.write_all(init).and_then(|()| file.flush()) {
            // 書き出しに失敗したファイルを残さない
            drop(file);
            if let Err(remove_error) = std::fs::remove_file(&self.path) {
                tracing::warn!(
                    "Failed to remove incomplete MP4 file: path={} error={remove_error}",
                    self.path.display()
                );
            }
            return Err(e.into());
        }
        Ok(file)
    }

    /// 録画する track の sample entry を返す
    fn sample_entry(&self, kind: TrackId) -> Result<&SampleEntry> {
        let entry = match kind {
            TrackId::Video => self
                .setup
                .video
                .as_ref()
                .and_then(|video| video.sample_entry.as_ref()),
            TrackId::Audio => self
                .setup
                .audio
                .as_ref()
                .and_then(|audio| audio.sample_entry.as_ref()),
        };
        entry.ok_or_else(|| {
            Error::Other(
                "the fragmented MP4 recording track does not have a CMAF Header sample entry"
                    .to_string(),
            )
        })
    }

    /// ファイルを確定する
    fn finish(&mut self) -> Result<()> {
        if self.failed.is_none() && !self.started {
            tracing::warn!(
                "No fragmented MP4 segments were recorded (the first chunk of every track did not arrive); the file was not created: path={}",
                self.path.display()
            );
        }
        let flush_result = match self.file.as_mut() {
            Some(file) => file.flush().map_err(|e| {
                Error::Other(format!(
                    "failed to finalize fragmented MP4 file: path={}: {e}",
                    self.path.display()
                ))
            }),
            None => Ok(()),
        };
        let failed = self.failed.take();
        if let Some(cause) = failed {
            return Err(Error::Other(format!(
                "fragmented MP4 recording failed: path={} cause={cause}",
                self.path.display()
            )));
        }
        flush_result?;
        if self.started {
            tracing::info!(
                "Fragmented MP4 file finalized: path={} chunks={} samples={}",
                self.path.display(),
                self.written_chunks,
                self.written_samples
            );
        }
        Ok(())
    }
}

/// chunk の sample 列から `mux::Sample` を組み立てる
///
/// `data_offset` はその segment の mdat payload 先頭からの相対位置であり、chunk 内で
/// 0 から詰め直す。`sample_entry` はその track の最初の sample にだけ載せる。
fn build_fragmented_samples(
    chunk: &FragmentedChunk,
    sample_entry: &SampleEntry,
    first_chunk: bool,
    start_offset_units: u32,
) -> Result<Vec<Sample>> {
    let timescale = NonZeroU32::new(chunk.timescale)
        .ok_or_else(|| Error::Other("the CMAF chunk has a zero timescale".to_string()))?;
    let mut samples = Vec::new();
    let mut data_offset = 0u64;
    for (index, sample) in chunk.samples.iter().enumerate() {
        let mut duration = sample.duration;
        if first_chunk && index == 0 {
            duration = match duration.checked_add(start_offset_units) {
                Some(value) => value,
                None => {
                    tracing::warn!(
                        "The first sample duration overflows u32 with the track start offset; starting the track at 0: kind={:?}",
                        chunk.kind
                    );
                    sample.duration
                }
            };
        }
        samples.push(Sample {
            track_kind: chunk.kind.into(),
            sample_entry: (first_chunk && index == 0).then(|| sample_entry.clone()),
            keyframe: sample.keyframe,
            timescale,
            duration,
            // composition time offset は 0 でない track を録画対象にしないため常に `None`
            composition_time_offset: None,
            data_offset,
            data_size: sample.data.as_slice().len(),
            encryption_info: sample.encryption_info.clone(),
        });
        data_offset = data_offset
            .checked_add(sample.data.as_slice().len() as u64)
            .ok_or_else(|| Error::Other("the fragmented MP4 payload overflows u64".to_string()))?;
    }
    Ok(samples)
}

/// chunk の payload (sample のデータを chunk 順に連結したもの) を返す
fn chunk_payload(chunk: &FragmentedChunk) -> Vec<u8> {
    let mut payload = Vec::new();
    for sample in &chunk.samples {
        payload.extend_from_slice(sample.data.as_slice());
    }
    payload
}

/// decode time をマイクロ秒へ換算する
///
/// timescale が 0 の場合は換算できないためエラーにする (mdhd.timescale は 0 にならない)。
fn decode_timestamp_us(timestamp: u64, timescale: u32) -> Result<u64> {
    if timescale == 0 {
        return Err(Error::Other(
            "the CMAF chunk has a zero timescale".to_string(),
        ));
    }
    let micros = u128::from(timestamp) * 1_000_000 / u128::from(timescale);
    Ok(u64::try_from(micros).unwrap_or(u64::MAX))
}

/// MP4 ファイルへの書き出し状態
struct Writer {
    /// 出力ファイルパス
    path: PathBuf,
    /// 録画対象のトラック情報
    setup: Setup,
    /// muxer (ファイル作成時に作る)
    muxer: Option<Mp4FileMuxer>,
    /// 出力ファイル
    file: Option<BufWriter<File>>,
    /// 次にサンプルデータを書くファイル位置
    next_position: u64,
    /// 録画を諦めた原因 (I/O エラーなど)
    failed: Option<String>,
    /// video トラックで最初のキーフレームを受け入れたか
    video_started: bool,
    /// 最初に受け入れた video のキーフレーム (LOC の track のみ)
    ///
    /// sample entry は最初に flush したサンプルではなく、このキーフレームから構築する
    /// (混合した time base の入力でも VP9 の entry を delta から作らないため)。
    /// entry を構築したら保持をやめる。
    video_keyframe: Option<VideoKeyframe>,
    /// video トラックの状態
    video: Track,
    /// audio トラックの状態
    audio: Track,
    /// audio トラックで直近に観測した Audio Config の解釈結果
    ///
    /// video のキーフレーム待ちで先頭の audio サンプルを破棄しても `dOps` に反映できるように
    /// 保持する。解析に失敗した設定も [`AudioConfigState::Invalid`] として保持し、
    /// 「未観測」と取り違えない。
    audio_config: AudioConfigState,
    /// 書き出し待ちのサンプル (キーは `(pts_us, 到着順)`)
    pending: BTreeMap<(u64, u64), PendingSample>,
    /// 録画の基準時刻 (マイクロ秒)
    base_pts_us: Option<u64>,
    /// 到着順の連番
    seq: u64,
    /// 書き出したサンプル数
    written_samples: u64,
}

impl Writer {
    /// 空の状態を作る
    fn new(path: PathBuf, setup: Setup) -> Self {
        if let Some(video) = setup.video.as_ref() {
            tracing::info!(
                "MP4 recording video track: codec={}, fps={}, width={}, height={}",
                video.codec,
                video.fps,
                video.width,
                video.height,
            );
        }
        if let Some(audio) = setup.audio.as_ref() {
            tracing::info!(
                "MP4 recording audio track: codec={}, sample_rate={}, channels={}",
                audio.codec,
                audio.sample_rate,
                audio.channels,
            );
        }
        Self {
            path,
            setup,
            muxer: None,
            file: None,
            next_position: 0,
            failed: None,
            video_started: false,
            video_keyframe: None,
            video: Track::new(),
            audio: Track::new(),
            audio_config: AudioConfigState::None,
            pending: BTreeMap::new(),
            base_pts_us: None,
            seq: 0,
            written_samples: 0,
        }
    }

    /// video メッセージを処理する
    fn handle_video(&mut self, sample: VideoSample) {
        if self.failed.is_some() {
            return;
        }
        let result = self.accept_video(sample);
        self.run_step(result);
    }

    /// audio メッセージを処理する
    fn handle_audio(&mut self, sample: AudioSample) {
        if self.failed.is_some() {
            return;
        }
        let result = self.accept_audio(sample);
        self.run_step(result);
    }

    /// video トラックの放棄を処理する
    ///
    /// locmaf / cmaf の track が対応外になったときに呼ぶ。保留中の video サンプルを捨て、audio の
    /// 録画開始待ちを解く。以後の video サンプルは [`Self::accept_video`] が破棄する。
    fn handle_abandon_video(&mut self) {
        if self.failed.is_some() || self.setup.video.is_none() {
            return;
        }
        self.video.entry_state = EntryState::Failed;
        self.video_keyframe = None;
        // video を待たずに audio の録画を始められるようにする
        self.video_started = true;
        self.pending
            .retain(|_, sample| sample.kind != TrackId::Video);
        tracing::warn!("Stopping MP4 recording for the video track; continuing with audio only");
        // 保留していた audio を書き出せる状態にする
        let result = self.flush_ready(false);
        self.run_step(result);
    }

    /// 処理結果を反映する
    fn run_step(&mut self, result: Result<()>) {
        if let Err(e) = result {
            tracing::error!(
                "Failed to write MP4 file: path={} error={e}",
                self.path.display()
            );
            self.failed = Some(e.to_string());
        }
    }

    /// video サンプルを受け入れる
    fn accept_video(&mut self, sample: VideoSample) -> Result<()> {
        if self.setup.video.is_none() || self.video.entry_state == EntryState::Failed {
            return Ok(());
        }
        let Some(pts_us) = to_microseconds(
            &mut self.video.timescale,
            sample.timestamp,
            sample.timescale,
        ) else {
            self.drop_sample(TrackId::Video, "timestamp is not present");
            return Ok(());
        };
        if !self.video_started {
            // 復号できないサンプルからトラックを始めないよう、キーフレームまで待つ。
            // LOC の track は codec に応じて sample entry の材料が異なる。AV1 / H.264 /
            // H.265 は PROP_VIDEO_CONFIG を待つ。VP8 / VP9 は codec 固有の設定を持たず、
            // VP9 はキーフレームの payload から sample entry を作れるため、キーフレームだけで
            // 始められる。CMAF Header の sample entry を持つ locmaf / cmaf の track も同じである
            let has_sample_entry = self
                .setup
                .video
                .as_ref()
                .is_some_and(|video| video.sample_entry.is_some());
            let buildable_without_config = self
                .setup
                .video
                .as_ref()
                .is_some_and(|video| is_vp8_codec(&video.codec) || is_vp9_codec(&video.codec));
            if !sample.keyframe
                || (!has_sample_entry && !buildable_without_config && sample.config.is_none())
            {
                self.drop_sample(TrackId::Video, "waiting for the first keyframe");
                return Ok(());
            }
            self.video_started = true;
            if self.base_pts_us.is_none() {
                self.base_pts_us = Some(pts_us);
            }
            // LOC の track は最初に受け入れたキーフレームを sample entry の構築に使う。
            // locmaf / cmaf の track は CMAF Header の sample entry を使うため保持しない
            if !has_sample_entry {
                self.video_keyframe = Some(VideoKeyframe {
                    config: sample.config.clone(),
                    data: sample.data.clone(),
                });
            }
        }
        self.insert(
            TrackId::Video,
            pts_us,
            sample.keyframe,
            PendingSampleData::Bytes(sample.data),
        );
        self.flush_ready(false)
    }

    /// audio サンプルを受け入れる
    fn accept_audio(&mut self, sample: AudioSample) -> Result<()> {
        if self.setup.audio.is_none() || self.audio.entry_state == EntryState::Failed {
            return Ok(());
        }
        // Audio Config は先頭のサンプルにしか付かないため、録画の可否に関わらず保持する。
        // 解析に失敗した設定も保持し、「未観測」と取り違えない
        match sample.config {
            AudioConfigState::None => {}
            config => self.audio_config = config,
        }
        // video を購読している場合は、録画の基準を最初のキーフレームに合わせるため
        // それ以前の audio は録画しない
        if self.setup.video.is_some() && !self.video_started {
            self.drop_sample(TrackId::Audio, "waiting for the first video keyframe");
            return Ok(());
        }
        let Some(pts_us) = to_microseconds(
            &mut self.audio.timescale,
            sample.timestamp,
            sample.timescale,
        ) else {
            self.drop_sample(TrackId::Audio, "timestamp is not present");
            return Ok(());
        };
        self.insert(
            TrackId::Audio,
            pts_us,
            true,
            PendingSampleData::Vec(sample.data),
        );
        self.flush_ready(false)
    }

    /// サンプルを破棄して記録する
    fn drop_sample(&mut self, kind: TrackId, reason: &str) {
        let track = self.track_mut(kind);
        track.dropped += 1;
        if track.dropped <= DROP_WARN_LIMIT {
            tracing::warn!("Discarding MP4 sample ({kind:?}): {reason}");
        } else {
            tracing::debug!("Discarding MP4 sample ({kind:?}): {reason}");
        }
    }

    /// reorder buffer にサンプルを追加する
    fn insert(&mut self, kind: TrackId, pts_us: u64, keyframe: bool, data: PendingSampleData) {
        // 書き出し済みのサンプルが覆う区間に入るサンプルは、トラック内の昇順を保てないため
        // 破棄する。その区間は直前のサンプルの duration が吸収する。
        if let Some(end) = self.track(kind).last_flushed_end_us
            && pts_us < end
        {
            self.drop_sample(kind, "arrived after the track timeline was written");
            return;
        }
        // 基準時刻より前のサンプルは MP4 のタイムラインに置けないため破棄する。
        // ただし時間軸が大きく異なる場合 (Timescale の混在など) は別の時間軸とみなして録画する。
        if let Some(base) = self.base_pts_us
            && pts_us < base
            && base - pts_us <= MAX_TRACK_START_OFFSET_US
        {
            self.drop_sample(kind, "timestamp is before the recording base");
            return;
        }
        self.seq += 1;
        self.pending.insert(
            (pts_us, self.seq),
            PendingSample {
                kind,
                keyframe,
                data,
                arrived_at: Instant::now(),
            },
        );
    }

    /// 書き出せるサンプルを timestamp 昇順で書き出す
    ///
    /// 先頭サンプルの後続が未到着の場合は書き出しを保留し、もう一方のトラックの先頭を
    /// 書き出す (片方のトラックの停止で他方が詰まらないようにする)。`finishing` では
    /// 残りを直前の duration (無ければフォールバック) で書き出す。
    fn flush_ready(&mut self, finishing: bool) -> Result<()> {
        while let Some((key, kind)) = self.front() {
            if self.try_flush(kind, key, finishing)? {
                continue;
            }
            let other = match kind {
                TrackId::Video => TrackId::Audio,
                TrackId::Audio => TrackId::Video,
            };
            let Some(other_key) = self.front_of(other) else {
                break;
            };
            if !self.try_flush(other, other_key, finishing)? {
                break;
            }
        }
        Ok(())
    }

    /// 書き出し待ちのうち最も古いサンプルを返す
    fn front(&self) -> Option<((u64, u64), TrackId)> {
        self.pending
            .first_key_value()
            .map(|(&key, sample)| (key, sample.kind))
    }

    /// 指定トラックの書き出し待ちのうち最も古いサンプルのキーを返す
    fn front_of(&self, kind: TrackId) -> Option<(u64, u64)> {
        self.pending
            .iter()
            .find(|(_, sample)| sample.kind == kind)
            .map(|(&key, _)| key)
    }

    /// 先頭サンプルを書き出せる場合は書き出す
    ///
    /// 書き出した場合は `true`、後続の到着を待つ場合は `false` を返す。
    fn try_flush(&mut self, kind: TrackId, key: (u64, u64), finishing: bool) -> Result<bool> {
        let Some(front_waiting) = self
            .pending
            .get(&key)
            .map(|sample| sample.arrived_at.elapsed())
        else {
            return Ok(false);
        };
        let next_key = self
            .pending
            .range((Excluded(key), Unbounded))
            .find(|(_, sample)| sample.kind == kind)
            .map(|(&key, _)| key);
        // ギャップを確定するまでの待ち時間は「先頭と後続の到着の遅い方」からの経過時間にする。
        // 後続が到着した直後に中間サンプルが届く場合に、先頭の到着からの経過時間だけで
        // ギャップを確定してしまわないようにするためである。
        let waiting = match next_key {
            Some(next_key) => {
                let next_waiting = self
                    .pending
                    .get(&next_key)
                    .map(|sample| sample.arrived_at.elapsed())
                    .unwrap_or(front_waiting);
                front_waiting.min(next_waiting)
            }
            None => front_waiting,
        };
        let next_pts = next_key.map(|key| key.0);
        let expected_us = self.expected_duration_us(kind);
        let Some(content_duration_us) = content_duration_us(
            next_pts,
            key.0,
            expected_us,
            self.track(kind).last_duration_us,
            waiting,
            finishing,
        ) else {
            return Ok(false);
        };
        let Some(sample) = self.pending.remove(&key) else {
            return Ok(false);
        };

        // 最初に書き出すサンプルの時刻を録画の基準時刻にする (video を購読している
        // 場合は最初のキーフレーム受理時に設定済み)
        if self.base_pts_us.is_none() {
            self.base_pts_us = Some(key.0);
        }

        // 遅れて始まるトラックは、最初のサンプルの duration に基準時刻との差を
        // 加算して 2 番目以降を基準時刻に揃える (先頭サンプルだけは早く提示される)
        let first = self.track(kind).last_flushed_end_us.is_none();
        let offset_us = if first {
            let base = self.base_pts_us.unwrap_or(key.0);
            let diff = key.0.saturating_sub(base);
            if diff <= MAX_TRACK_START_OFFSET_US {
                diff
            } else {
                tracing::warn!(
                    "Track start offset is too large, starting the track at 0: kind={kind:?}, offset_us={diff}"
                );
                0
            }
        } else {
            0
        };

        let duration_us = content_duration_us.saturating_add(offset_us);
        {
            let track = self.track_mut(kind);
            // 破棄境界はソースのメディア時刻で持つ。先頭サンプルの offset は「トラック開始が
            // 遅れた分」でありソース時刻側の key.0 に既に含まれているため、ここでは content だけを
            // 足す (offset を足すと、遅れて始まるトラックの正当なサンプルを誤って破棄する)
            track.last_flushed_end_us = Some(key.0.saturating_add(content_duration_us));
            track.last_duration_us = Some(content_duration_us);
        }
        match self.append_sample(kind, &sample, duration_us) {
            Ok(()) => {}
            Err(AppendError::Track(e)) => {
                // サンプルエントリーが作れないトラックは録画を止める (再生は継続する)
                tracing::warn!("Stopping MP4 recording for track {kind:?}: {e}");
                self.track_mut(kind).entry_state = EntryState::Failed;
                self.pending.retain(|_, sample| sample.kind != kind);
            }
            Err(AppendError::Fatal(e)) => return Err(e),
        }
        Ok(true)
    }

    /// 1 サンプルを muxer へ追加する
    fn append_sample(
        &mut self,
        kind: TrackId,
        sample: &PendingSample,
        duration_us: u64,
    ) -> std::result::Result<(), AppendError> {
        let entry = if self.track(kind).entry_state == EntryState::Pending {
            let entry = self.build_entry(kind).map_err(AppendError::Track)?;
            self.track_mut(kind).entry_state = EntryState::Built;
            // sample entry を構築したら、保持していたキーフレームの payload を解放する
            if kind == TrackId::Video {
                self.video_keyframe = None;
            }
            Some(entry)
        } else {
            None
        };
        self.ensure_file().map_err(AppendError::Fatal)?;
        // 1 サンプルの duration が u32 を超えるのは異常な gap のみなので飽和させる
        let duration = u32::try_from(duration_us.min(u64::from(u32::MAX)))
            .expect("duration is clamped to u32::MAX");
        let file = self.file.as_mut().expect("file is opened by ensure_file");
        let data = sample.data.as_slice();
        file.write_all(data)
            .map_err(|e| AppendError::Fatal(e.into()))?;
        let mp4_sample = Sample {
            track_kind: kind.into(),
            sample_entry: entry,
            keyframe: sample.keyframe,
            timescale: TRACK_TIMESCALE,
            duration,
            composition_time_offset: None,
            data_offset: self.next_position,
            data_size: data.len(),
            encryption_info: None,
        };
        self.muxer
            .as_mut()
            .expect("muxer is created by ensure_file")
            .append_sample(&mp4_sample)
            .map_err(|e| {
                AppendError::Fatal(Error::Other(format!("failed to append MP4 sample: {e}")))
            })?;
        self.next_position += data.len() as u64;
        self.written_samples += 1;
        Ok(())
    }

    /// サンプルエントリーを構築する
    fn build_entry(&self, kind: TrackId) -> Result<SampleEntry> {
        match kind {
            TrackId::Video => {
                let Some(video) = self.setup.video.as_ref() else {
                    return Err(Error::Other(
                        "video track is not configured for MP4 recording".to_string(),
                    ));
                };
                // locmaf / cmaf の track は CMAF Header の sample entry をそのまま使う
                if let Some(entry) = video.sample_entry.as_ref() {
                    return Ok(entry.clone());
                }
                let Some(keyframe) = self.video_keyframe.as_ref() else {
                    return Err(Error::Other(
                        "video keyframe is not available for the video sample entry".to_string(),
                    ));
                };
                build_video_entry(video, keyframe.config.as_deref(), &keyframe.data)
            }
            TrackId::Audio => {
                let Some(audio) = self.setup.audio.as_ref() else {
                    return Err(Error::Other(
                        "audio track is not configured for MP4 recording".to_string(),
                    ));
                };
                // locmaf / cmaf の track は CMAF Header の sample entry をそのまま使う
                if let Some(entry) = audio.sample_entry.as_ref() {
                    return Ok(entry.clone());
                }
                build_audio_entry(audio, &self.audio_config)
            }
        }
    }

    /// 出力ファイルを (未作成なら) 作成する
    fn ensure_file(&mut self) -> Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let muxer = Mp4FileMuxer::new()
            .map_err(|e| Error::Other(format!("failed to create MP4 muxer: {e}")))?;
        let initial_bytes = muxer.initial_boxes_bytes();
        let file = File::create(&self.path).map_err(|e| {
            Error::Other(format!(
                "failed to create MP4 file: path={}: {e}",
                self.path.display()
            ))
        })?;
        let mut file = BufWriter::new(file);
        let write_result = file.write_all(initial_bytes).and_then(|()| file.flush());
        if let Err(e) = write_result {
            // 書き出しに失敗したファイルを残さない
            drop(file);
            if let Err(remove_error) = std::fs::remove_file(&self.path) {
                tracing::warn!(
                    "Failed to remove incomplete MP4 file: path={} error={remove_error}",
                    self.path.display()
                );
            }
            return Err(e.into());
        }
        self.next_position = initial_bytes.len() as u64;
        self.muxer = Some(muxer);
        self.file = Some(file);
        tracing::info!("MP4 file created: path={}", self.path.display());
        Ok(())
    }

    /// トラックの参照を返す
    fn track(&self, kind: TrackId) -> &Track {
        match kind {
            TrackId::Video => &self.video,
            TrackId::Audio => &self.audio,
        }
    }

    /// トラックの可変参照を返す
    fn track_mut(&mut self, kind: TrackId) -> &mut Track {
        match kind {
            TrackId::Video => &mut self.video,
            TrackId::Audio => &mut self.audio,
        }
    }

    /// サンプルの期待尺を返す (後続到着の待ち判定と最後のサンプルの duration に使う)
    fn expected_duration_us(&self, kind: TrackId) -> u64 {
        match kind {
            TrackId::Video => match self.setup.video.as_ref() {
                Some(video) if video.fps > 0.0 => (1_000_000.0 / video.fps).round().max(1.0) as u64,
                _ => VIDEO_FALLBACK_DURATION_US,
            },
            // AAC-LC の 1 フレームは 1024 サンプルである。Opus の 20 ms 固定を使うと
            // 48 kHz で約 1.33 ms ずれるため、loc packaging では codec に応じた期待尺にする。
            // sample rate が 0 のときはゼロ除算を避けて Opus と同じ 20 ms にフォールバックする。
            //
            // locmaf packaging の track は CMAF Header の sample entry をそのまま使うため、
            // 1 フレームのサンプル数を catalog の codec 文字列だけでは決められない
            // (HE-AAC は 2048 サンプル)。そのため `sample_entry` を持つ track は従来の
            // 20 ms のままにする
            TrackId::Audio => match self.setup.audio.as_ref() {
                Some(audio)
                    if audio.sample_entry.is_none()
                        && decoder::is_aac_codec(&audio.codec)
                        && audio.sample_rate > 0 =>
                {
                    u64::from(AAC_LC_SAMPLES_PER_FRAME) * 1_000_000 / u64::from(audio.sample_rate)
                }
                _ => AUDIO_FALLBACK_DURATION_US,
            },
        }
    }

    /// 残りのサンプルを書き出してファイルを確定する
    fn finish(&mut self) -> Result<()> {
        if self.failed.is_none() {
            // 最終 flush のエラーも salvage 経路 (書き出し済みサンプルでの finalize) に
            // 合流させる
            if let Err(e) = self.flush_ready(true) {
                tracing::error!(
                    "Failed to flush MP4 samples: path={} error={e}",
                    self.path.display()
                );
                self.failed = Some(e.to_string());
            }
        } else {
            // I/O エラー後は未書き出しのサンプルを捨て、書き出し済みのサンプルで
            // finalize を試みる (moov が無いと再生できないため)
            if !self.pending.is_empty() {
                tracing::warn!(
                    "Discarding unwritten MP4 samples after an error: path={} count={}",
                    self.path.display(),
                    self.pending.len()
                );
            }
        }
        if self.video.dropped > DROP_WARN_LIMIT {
            tracing::debug!("Dropped video samples: {}", self.video.dropped);
        }
        if self.audio.dropped > DROP_WARN_LIMIT {
            tracing::debug!("Dropped audio samples: {}", self.audio.dropped);
        }

        let finalize_result = if self.muxer.is_none() {
            // サンプルが 1 件も書き出されなかった場合のみ「ファイルを作らない」を通知する
            // (録画開始前のエラーでは self.failed に原因が残っている)
            if self.failed.is_none() {
                tracing::warn!(
                    "No MP4 samples were recorded; the file was not created: path={}",
                    self.path.display()
                );
            }
            Ok(())
        } else {
            self.finalize_file()
        };
        match (self.failed.take(), finalize_result) {
            (Some(cause), Ok(())) => Err(Error::Other(format!(
                "MP4 recording failed: path={} cause={cause}",
                self.path.display()
            ))),
            (Some(cause), Err(e)) => Err(Error::Other(format!(
                "MP4 recording failed: path={} cause={cause} finalize_error={e}",
                self.path.display()
            ))),
            (None, result) => result,
        }
    }

    /// muxer の結果をファイルへ書き戻して確定する
    fn finalize_file(&mut self) -> Result<()> {
        let path = self.path.clone();
        let io_error = |e: std::io::Error| {
            Error::Other(format!(
                "failed to finalize MP4 file: path={}: {e}",
                path.display()
            ))
        };
        let finalized = self
            .muxer
            .as_mut()
            .expect("muxer is created by ensure_file")
            .finalize()
            .map_err(|e| {
                Error::Other(format!(
                    "failed to finalize MP4 file: path={}: {e}",
                    path.display()
                ))
            })?;
        let file = self.file.as_mut().expect("file is created by ensure_file");
        for (offset, bytes) in finalized.offset_and_bytes_pairs() {
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            file.write_all(bytes).map_err(io_error)?;
        }
        file.flush().map_err(io_error)?;
        tracing::info!(
            "MP4 file finalized: path={} samples={}",
            path.display(),
            self.written_samples
        );
        Ok(())
    }
}

/// サンプル追加時のエラー
enum AppendError {
    /// そのトラックのみ録画を止める
    Track(Error),
    /// 録画全体を止める
    Fatal(Error),
}

/// 先頭サンプルの duration を決める
///
/// `None` は「後続サンプルの到着を待つ」を意味する。
///
/// - 後続サンプルとの差が期待尺の 1.5 倍以内なら、その差を尺にする
/// - 差が大きい場合は並行処理による到着順の入れ替わりとみなして待ち、`waiting` が
///   [`REORDER_HOLD_DURATION`] を超えたら実際のギャップとして確定する
/// - 同一 timestamp のサンプルは差分が 0 になるため、直前の尺 (無ければ期待尺) を使う
/// - 後続サンプルが無い場合は、実際の停止区間を失わないよう終了時まで待つ
fn content_duration_us(
    next_pts: Option<u64>,
    pts_us: u64,
    expected_us: u64,
    last_duration_us: Option<u64>,
    waiting: Duration,
    finishing: bool,
) -> Option<u64> {
    let reuse_us = last_duration_us
        .map(|duration| duration.min(expected_us))
        .unwrap_or(expected_us);
    match next_pts {
        Some(next) if next > pts_us => {
            let gap_us = next - pts_us;
            if finishing
                || gap_us <= expected_us.saturating_add(expected_us / 2)
                || waiting >= REORDER_HOLD_DURATION
            {
                Some(gap_us)
            } else {
                None
            }
        }
        Some(_) => Some(reuse_us),
        None => {
            // 後続が来ないまま確定すると実際の停止区間がタイムラインから消えるため、
            // 終了時まで保持する (各トラックの最後尾 1 サンプルだけが保持される)
            if finishing { Some(reuse_us) } else { None }
        }
    }
}

/// LOC の Timestamp / Timescale をマイクロ秒へ変換する
///
/// - `timescale` が観測されていれば `timestamp * 1_000_000 / timescale`
/// - 観測済みの timescale があり、このサンプルが timescale を持たない場合はそれを使う
/// - 一度も timescale を観測していない場合は draft-ietf-moq-loc-05 §2.3.1.1 の既定に従い
///   Unix エポックからのマイクロ秒として扱う
///
/// `timestamp` が無い場合は `None` を返す。
fn to_microseconds(
    track_timescale: &mut Option<u64>,
    timestamp: Option<u64>,
    sample_timescale: Option<u64>,
) -> Option<u64> {
    let timestamp = timestamp?;
    if let Some(timescale) = sample_timescale
        && timescale > 0
    {
        *track_timescale = Some(timescale);
    }
    match *track_timescale {
        Some(timescale) if timescale > 0 => {
            let micros = u128::from(timestamp) * 1_000_000 / u128::from(timescale);
            Some(u64::try_from(micros).unwrap_or(u64::MAX))
        }
        _ => Some(timestamp),
    }
}

/// video のサンプルエントリーを構築する
///
/// AV1 / H.264 / H.265 は PROP_VIDEO_CONFIG の extradata (av1C / avcC / hvcC) から構築する。
/// VP8 / VP9 は codec 固有の設定を持たず (draft-ietf-moq-loc-05 §2.1.2 の Video Config に
/// avcC / hvcC に相当するデータが無い)、VP8 は catalog の幅・高さだけ、VP9 は最初の
/// キーフレームの payload (uncompressed header) から profile / bit depth / chroma を求めて
/// 構築する。
///
/// 受信ペイロードは length-prefixed NAL (AVCC / HVCC) を前提とする。draft-ietf-moq-loc-05
/// §2.1.3 は payload が canonical (length prefix) と Annex B のどちらでもよいとし、長さ値 1 を
/// 開始コードとして解釈する SHOULD を定めるが、moq-pub は length-prefixed で送るため
/// Annex B からの変換は行わない。
fn build_video_entry(
    video: &VideoSetup,
    config: Option<&[u8]>,
    payload: &[u8],
) -> Result<SampleEntry> {
    if is_vp8_codec(&video.codec) {
        build_vp08_entry(video)
    } else if is_vp9_codec(&video.codec) {
        build_vp09_entry(video, payload)
    } else if video.codec.starts_with("av01") {
        let config = require_video_config(&video.codec, config)?;
        let entry = build_av01_box_from_config_obus(
            config,
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .map_err(|e| Error::Other(format!("failed to build av01 sample entry: {e}")))?;
        Ok(SampleEntry::Av01(entry))
    } else if video.codec.starts_with("avc1") {
        let config = require_video_config(&video.codec, config)?;
        let record = parse_avc_decoder_config_record(config)?;
        let entry = build_avc1_box(
            &record.sps_list,
            &record.pps_list,
            &H264SampleEntryConfig {
                length_size: record.length_size,
            },
        )
        .map_err(|e| Error::Other(format!("failed to build avc1 sample entry: {e}")))?;
        Ok(SampleEntry::Avc1(entry))
    } else if video.codec.starts_with("hvc1") || video.codec.starts_with("hev1") {
        let config = require_video_config(&video.codec, config)?;
        let record = parse_hevc_decoder_config_record(config)?;
        let h265_config = H265SampleEntryConfig {
            length_size: record.length_size,
            avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
            constant_frame_rate: H265ConstantFrameRate::Unknown,
        };
        if video.codec.starts_with("hvc1") {
            let entry = build_hvc1_box(
                &record.vps_list,
                &record.sps_list,
                &record.pps_list,
                &h265_config,
            )
            .map_err(|e| Error::Other(format!("failed to build hvc1 sample entry: {e}")))?;
            Ok(SampleEntry::Hvc1(entry))
        } else {
            let entry = build_hev1_box(
                &record.vps_list,
                &record.sps_list,
                &record.pps_list,
                &h265_config,
            )
            .map_err(|e| Error::Other(format!("failed to build hev1 sample entry: {e}")))?;
            Ok(SampleEntry::Hev1(entry))
        }
    } else {
        Err(Error::Other(format!(
            "unsupported video codec for MP4 recording: {}",
            video.codec
        )))
    }
}

/// codec 文字列が VP8 を表すか
///
/// catalog の登録名は `vp8` であり、ISO BMFF の sample entry 名 `vp08` とその後続を付けた
/// 表記も復号側 ([`crate::decoder::is_supported_video_codec`]) と同じく VP8 として扱う。
fn is_vp8_codec(codec: &str) -> bool {
    codec == "vp8" || codec == "vp08" || codec.starts_with("vp08.")
}

/// codec 文字列が VP9 を表すか
///
/// VP9 は `vp09` 単独か `vp09.<profile>.<level>.<bit depth>` である
/// (WebCodecs Codec Registry §4 (Video Codec Registry))。
fn is_vp9_codec(codec: &str) -> bool {
    codec == "vp09" || codec.starts_with("vp09.")
}

/// 既存 codec の sample entry に必要な PROP_VIDEO_CONFIG を取り出す
fn require_video_config<'a>(codec: &str, config: Option<&'a [u8]>) -> Result<&'a [u8]> {
    config.ok_or_else(|| {
        Error::Other(format!(
            "video sample does not carry PROP_VIDEO_CONFIG (codec: {codec})"
        ))
    })
}

/// sample entry に書く幅・高さを catalog の値から求める
///
/// Visual Sample Entry の幅・高さは 16 ビットである (ISO/IEC 14496-12 §12.1.3)。
/// 収まらない値や 0 は有効な sample entry にならないため、その track の録画を止める。
fn sample_entry_dimensions(video: &VideoSetup) -> Result<(u16, u16)> {
    if video.width == 0 || video.height == 0 {
        return Err(Error::Other(format!(
            "video dimensions are not available for the sample entry: codec={}, width={}, height={}",
            video.codec, video.width, video.height
        )));
    }
    let width = u16::try_from(video.width).map_err(|_| {
        Error::Other(format!(
            "video width does not fit in the mp4 visual sample entry: codec={}, width={}",
            video.codec, video.width
        ))
    })?;
    let height = u16::try_from(video.height).map_err(|_| {
        Error::Other(format!(
            "video height does not fit in the mp4 visual sample entry: codec={}, height={}",
            video.codec, video.height
        ))
    })?;
    Ok((width, height))
}

/// VP8 のサンプルエントリーを構築する
///
/// VP8 のキーフレームヘッダー (RFC 6386 §9.1) には色特性が含まれないため、色特性は
/// Unspecified (ISO/IEC 23001-8 の Table 2 / 3 / 4 の値 2) とし、video_full_range_flag は
/// false にする。幅・高さは catalog の値を使う。profile / level / bit depth /
/// chroma_subsampling は VP Codec ISO Media File Format Binding により固定である。
fn build_vp08_entry(video: &VideoSetup) -> Result<SampleEntry> {
    let (width, height) = sample_entry_dimensions(video)?;
    Ok(SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
        video_full_range_flag: false,
        colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
        transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
        matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
        width,
        height,
    })))
}

/// VP9 のサンプルエントリーを最初のキーフレームの payload から構築する
///
/// profile / bit depth / chroma_subsampling / video_full_range_flag は uncompressed header
/// (VP9 Bitstream and Decoding Process Specification §6.2) から写す。level は単一の
/// キーフレームから確定できず、catalog の codec 文字列の level を転記すると実ストリームと
/// 食い違う可能性があるため Undefined (0) にする。色特性は VP8 と同じく Unspecified にする。
fn build_vp09_entry(video: &VideoSetup, payload: &[u8]) -> Result<SampleEntry> {
    let (width, height) = sample_entry_dimensions(video)?;
    let header = parse_vp9_frame_header(payload)
        .map_err(|e| Error::Other(format!("failed to parse the VP9 keyframe header: {e}")))?;
    let entry = build_vp09_box(
        &header,
        &Vp9SampleEntryConfig {
            level: Vp9SampleEntryConfig::LEVEL_UNDEFINED,
            colour_primaries: Vp9SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
            transfer_characteristics: Vp9SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
            matrix_coefficients: Vp9SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
            width,
            height,
        },
    )
    .map_err(|e| Error::Other(format!("failed to build vp09 sample entry: {e}")))?;
    Ok(SampleEntry::Vp09(entry))
}

/// audio のサンプルエントリーを構築する
///
/// Opus は OpusHead が観測されていればその値を優先し、無ければ catalog の値を使って `dOps` を
/// 構築する。AAC は AudioSpecificConfig から `mp4a` と `esds` を構築する。`mp4a.40.2` で
/// Audio Config が無い場合は catalog の samplerate / channelConfig から AAC-LC の
/// AudioSpecificConfig を合成する。bare `mp4a` は AAC-LC を特定しない (RFC 6381 §3.3) ため、
/// Audio Config が AAC-LC と解析できた場合だけ構築する。
///
/// 解析に失敗した Audio Config ([`AudioConfigState::Invalid`]) は「未観測」と区別し、
/// catalog の値からの合成にフォールバックせず録画を止める。
fn build_audio_entry(audio: &AudioSetup, config: &AudioConfigState) -> Result<SampleEntry> {
    if decoder::is_opus_codec(&audio.codec) {
        // OpusHead の解析に失敗した場合は、従来どおり catalog の値で dOps を構築する
        // (再生も catalog の値で続く)
        let head = match config {
            AudioConfigState::Opus(head) => Some(head),
            _ => None,
        };
        return Ok(build_opus_entry(audio.sample_rate, audio.channels, head));
    }
    if audio.codec == "mp4a.40.2" {
        let asc = match config {
            AudioConfigState::Aac(asc) => asc.clone(),
            AudioConfigState::None => synthesize_aac_lc_config(audio)?,
            AudioConfigState::Opus(_) | AudioConfigState::Invalid => {
                return Err(Error::Other(
                    "Audio Config (AudioSpecificConfig) cannot be parsed; stopping AAC audio recording"
                        .to_string(),
                ));
            }
        };
        return build_mp4a_entry(audio, &asc);
    }
    if audio.codec == "mp4a" {
        let asc = match config {
            AudioConfigState::Aac(asc) => asc,
            AudioConfigState::None => {
                return Err(Error::Other(
                    "no Audio Config (AudioSpecificConfig) for mp4a; audio is not recorded"
                        .to_string(),
                ));
            }
            AudioConfigState::Opus(_) | AudioConfigState::Invalid => {
                return Err(Error::Other(
                    "Audio Config (AudioSpecificConfig) cannot be parsed; audio is not recorded"
                        .to_string(),
                ));
            }
        };
        return build_mp4a_entry(audio, asc);
    }
    Err(Error::Other(format!(
        "unsupported audio codec for MP4 recording: {}",
        audio.codec
    )))
}

/// Opus のサンプルエントリーを構築する
///
/// OpusHead が観測されていればその値を優先し、無ければ catalog の値を使って `dOps` を
/// 構築する。
fn build_opus_entry(sample_rate: u32, channels: u8, head: Option<&OpusHead>) -> SampleEntry {
    let (channels, pre_skip, input_sample_rate, output_gain) = match head {
        Some(head) => {
            let channels = if matches!(head.channel_count, 1 | 2) {
                head.channel_count
            } else {
                tracing::warn!(
                    "Unsupported OpusHead channel count {}; falling back to catalog channels {}",
                    head.channel_count,
                    channels
                );
                channels
            };
            (
                channels,
                head.pre_skip,
                head.input_sample_rate,
                head.output_gain,
            )
        }
        None => (channels, 0, sample_rate, 0),
    };
    let channel_count = if channels == 2 {
        ChannelCount::Stereo
    } else {
        if channels != 1 {
            tracing::warn!("Unsupported channel count {channels}; falling back to mono");
        }
        ChannelCount::Mono
    };
    SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
        channel_count,
        pre_skip,
        input_sample_rate,
        output_gain,
    }))
}

/// catalog の samplerate / channelConfig から AAC-LC の AudioSpecificConfig を合成する
///
/// `mp4a.40.2` は AAC-LC が確定しているため (RFC 6381 §3.3)、Audio Config が無くても
/// catalog の値から ASC を組み立てられる。channelConfig は購読時に 1 / 2 に検証済みである。
/// samplerate が 0、または [`SamplingFrequency::from_hz`] が受け付けない値の場合は
/// エラーにして録画を止める。
fn synthesize_aac_lc_config(audio: &AudioSetup) -> Result<AudioSpecificConfig> {
    let sampling_frequency = SamplingFrequency::from_hz(audio.sample_rate).map_err(|e| {
        Error::Other(format!(
            "cannot build the AAC-LC AudioSpecificConfig from catalog sample rate {}: {e}",
            audio.sample_rate
        ))
    })?;
    let channel_configuration = match audio.channels {
        1 => ChannelConfiguration::Mono,
        2 => ChannelConfiguration::Stereo,
        other => {
            return Err(Error::Other(format!(
                "cannot build the AAC-LC AudioSpecificConfig from catalog channel count {other}"
            )));
        }
    };
    Ok(AudioSpecificConfig {
        audio_object_type: AudioObjectType::AacLc,
        sampling_frequency,
        channel_configuration,
    })
}

/// AAC のサンプルエントリーを構築する
///
/// `esds` の ES_Descriptor / DecoderConfigDescriptor / DecoderSpecificInfo は
/// [`build_mp4a_box`] が組み立てる。es_id は最小値、buffer_size_db は 0 にする。録画の
/// セットアップは catalog の bitrate / avgBitrate を運んでおらず、esds のビットレートは
/// 情報提供用であるため、ビットレートは 0 (不明) にする。
fn build_mp4a_entry(audio: &AudioSetup, asc: &AudioSpecificConfig) -> Result<SampleEntry> {
    for warning in aac_audio_config_mismatch_warnings(asc, audio.sample_rate, audio.channels) {
        tracing::warn!("{warning}");
    }
    let entry = build_mp4a_box(
        asc,
        &Mp4aSampleEntryConfig {
            es_id: EsDescriptor::MIN_ES_ID,
            buffer_size_db: 0,
            max_bitrate: 0,
            avg_bitrate: 0,
        },
    )
    .map_err(|e| Error::Other(format!("failed to build mp4a sample entry: {e}")))?;
    Ok(SampleEntry::Mp4a(entry))
}

/// AAC-LC の AudioSpecificConfig と catalog の samplerate / channelConfig の不一致を
/// 警告メッセージにする
///
/// 録画の sample entry は Audio Config (AudioSpecificConfig) を正とし、再生のデコーダは
/// catalog の値で作り続ける。食い違うと sample entry と catalog の宣言が食い違うため、
/// sample entry の構築時に 1 回だけ警告で知らせる。戻り値の各要素は呼び出し側が警告ログとして
/// 出力する。
fn aac_audio_config_mismatch_warnings(
    asc: &AudioSpecificConfig,
    catalog_sample_rate: u32,
    catalog_channels: u8,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let sample_rate = asc.sampling_frequency.hz();
    if sample_rate != catalog_sample_rate {
        warnings.push(format!(
            "Audio Config (AudioSpecificConfig) sample rate {sample_rate} does not match catalog sample rate {catalog_sample_rate} (MP4 recording uses the Audio Config; playback continues with the catalog value)"
        ));
    }
    let channels = asc.channel_configuration.channel_count();
    if channels != u16::from(catalog_channels) {
        warnings.push(format!(
            "Audio Config (AudioSpecificConfig) channel configuration {channels} does not match catalog channelConfig {catalog_channels} (MP4 recording uses the Audio Config; playback continues with the catalog value)"
        ));
    }
    warnings
}

/// AVCDecoderConfigurationRecord (ISO/IEC 14496-15 §5.2.4.1.1)
///
/// PROP_VIDEO_CONFIG に載るのはボックスヘッダを含まないレコード本体である。
struct AvcDecoderConfigRecord {
    /// NAL 長フィールド幅
    length_size: LengthSize,
    /// SPS NAL のリスト
    sps_list: Vec<Vec<u8>>,
    /// PPS NAL のリスト
    pps_list: Vec<Vec<u8>>,
}

/// AVCDecoderConfigurationRecord をパースする
fn parse_avc_decoder_config_record(buf: &[u8]) -> Result<AvcDecoderConfigRecord> {
    /// SPS 数と PPS 数のフィールドまでを読める最小サイズ
    const AVC_CONFIG_MIN_LEN: usize = 7;

    if buf.len() < AVC_CONFIG_MIN_LEN {
        return Err(Error::Other(format!(
            "AVCDecoderConfigurationRecord is too short: {}",
            buf.len()
        )));
    }
    if buf[0] != 1 {
        return Err(Error::Other(format!(
            "unsupported AVCDecoderConfigurationRecord configurationVersion: {}",
            buf[0]
        )));
    }
    let length_size = LengthSize::from_length_size_minus_one(buf[4] & 0x03).map_err(|e| {
        Error::Other(format!(
            "invalid AVCDecoderConfigurationRecord lengthSize: {e}"
        ))
    })?;
    let num_sps = usize::from(buf[5] & 0x1F);
    if num_sps == 0 {
        return Err(Error::Other(
            "AVCDecoderConfigurationRecord has no SPS".to_string(),
        ));
    }
    let mut pos = 6;
    let mut sps_list = Vec::new();
    for _ in 0..num_sps {
        sps_list.push(read_ps_nal(buf, &mut pos, "AVCDecoderConfigurationRecord")?);
    }
    if pos >= buf.len() {
        return Err(Error::Other(
            "AVCDecoderConfigurationRecord is truncated before the PPS count".to_string(),
        ));
    }
    let num_pps = usize::from(buf[pos]);
    pos += 1;
    if num_pps == 0 {
        return Err(Error::Other(
            "AVCDecoderConfigurationRecord has no PPS".to_string(),
        ));
    }
    let mut pps_list = Vec::new();
    for _ in 0..num_pps {
        pps_list.push(read_ps_nal(buf, &mut pos, "AVCDecoderConfigurationRecord")?);
    }
    Ok(AvcDecoderConfigRecord {
        length_size,
        sps_list,
        pps_list,
    })
}

/// HEVCDecoderConfigurationRecord (ISO/IEC 14496-15 §8.3.3.1.2)
///
/// PROP_VIDEO_CONFIG に載るのはボックスヘッダを含まないレコード本体である。
struct HevcDecoderConfigRecord {
    /// NAL 長フィールド幅
    length_size: LengthSize,
    /// VPS NAL のリスト
    vps_list: Vec<Vec<u8>>,
    /// SPS NAL のリスト
    sps_list: Vec<Vec<u8>>,
    /// PPS NAL のリスト
    pps_list: Vec<Vec<u8>>,
}

/// HEVCDecoderConfigurationRecord をパースする
fn parse_hevc_decoder_config_record(buf: &[u8]) -> Result<HevcDecoderConfigRecord> {
    /// numOfArrays までを含むレコードの最小サイズ
    const HEVC_CONFIG_MIN_LEN: usize = 23;

    if buf.len() < HEVC_CONFIG_MIN_LEN {
        return Err(Error::Other(format!(
            "HEVCDecoderConfigurationRecord is too short: {}",
            buf.len()
        )));
    }
    if buf[0] != 1 {
        return Err(Error::Other(format!(
            "unsupported HEVCDecoderConfigurationRecord configurationVersion: {}",
            buf[0]
        )));
    }
    let length_size = LengthSize::from_length_size_minus_one(buf[21] & 0x03).map_err(|e| {
        Error::Other(format!(
            "invalid HEVCDecoderConfigurationRecord lengthSize: {e}"
        ))
    })?;
    let num_arrays = usize::from(buf[22]);
    let mut pos = HEVC_CONFIG_MIN_LEN;
    let mut vps_list = Vec::new();
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();
    for _ in 0..num_arrays {
        if buf.len() < pos + 1 {
            return Err(Error::Other(
                "HEVCDecoderConfigurationRecord is truncated at an array header".to_string(),
            ));
        }
        let nal_type = buf[pos] & 0x3F;
        pos += 1;
        if buf.len() < pos + 2 {
            return Err(Error::Other(
                "HEVCDecoderConfigurationRecord is truncated at an array count".to_string(),
            ));
        }
        let count = usize::from(u16::from_be_bytes([buf[pos], buf[pos + 1]]));
        pos += 2;
        for _ in 0..count {
            let nal = read_ps_nal(buf, &mut pos, "HEVCDecoderConfigurationRecord")?;
            match nal_type {
                // ITU-T H.265 §7.4.2.2 の Table 7-1
                32 => vps_list.push(nal),
                33 => sps_list.push(nal),
                34 => pps_list.push(nal),
                _ => {}
            }
        }
    }
    if vps_list.is_empty() || sps_list.is_empty() || pps_list.is_empty() {
        return Err(Error::Other(
            "HEVCDecoderConfigurationRecord must contain VPS, SPS and PPS".to_string(),
        ));
    }
    Ok(HevcDecoderConfigRecord {
        length_size,
        vps_list,
        sps_list,
        pps_list,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shiguredo_mp4::bitstream::h264::{
        H264NalUnitType, collect_nal_units, parse_annexb_nal_units,
    };
    use shiguredo_mp4::demux::{Input, Mp4FileDemuxer};

    /// shiguredo_mp4 のテストデータ (`tests/testdata/h264-sps-pps-annexb.bin`) の
    /// SPS / PPS (Annex B、SPS 1 個 + PPS 1 個)
    const H264_SPS_PPS_ANNEXB: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11,
        0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96, 0x00,
        0x00, 0x00, 0x01, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0,
    ];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/black-av1-config-obus.bin`) の
    /// AV1 の config OBUs (Sequence Header OBU)
    const AV1_CONFIG_OBUS: &[u8] = &[
        0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
    ];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の VPS
    /// (start code を除いた NAL)
    const H265_VPS: &[u8] = &[
        0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x5A, 0x95, 0x98, 0x09,
    ];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の SPS
    const H265_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x5A, 0xA0, 0x05, 0x02, 0x01, 0xE1, 0x65, 0x95, 0x9A, 0x49, 0x32, 0xBC, 0x05,
        0xA0, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
    ];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/h265-vps-sps-pps-annexb.bin`) の PPS
    const H265_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/black-vp8-keyframe.vp8`, 320x240) の
    /// libvpx が生成した VP8 のキーフレーム
    const VP8_KEYFRAME: &[u8] = &[
        0x30, 0x12, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85,
        0x88, 0x85, 0x84, 0x88, 0x02, 0x02, 0x00, 0x06, 0x16, 0x04, 0xF7, 0x06, 0x81, 0x64, 0x9F,
        0x6B, 0xDB, 0x9B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7A, 0xF4, 0x00, 0xFE, 0xFF, 0xAB, 0x50, 0x80,
    ];

    /// shiguredo_mp4 のテストデータ (`tests/testdata/black-vp9-keyframe.vp9`) の
    /// libvpx-vp9 が生成した VP9 のキーフレーム
    const VP9_KEYFRAME: &[u8] = &[
        0x82, 0x49, 0x83, 0x42, 0x00, 0x13, 0xF0, 0x0E, 0xF6, 0x00, 0x38, 0x24, 0x1C, 0x18, 0x8A,
        0x00, 0x00, 0x50, 0x61, 0xF6, 0x30, 0x00, 0x00, 0x67, 0x08, 0xBA, 0x12, 0x77, 0x71, 0x6A,
        0x6E, 0xBB, 0x7D, 0x35, 0xCA, 0x73, 0x80,
    ];

    /// 48 kHz モノラルの AAC-LC の AudioSpecificConfig
    ///
    /// audioObjectType = 2 (AAC-LC) / samplingFrequencyIndex = 3 (48 kHz) /
    /// channelConfiguration = 1 (mono) であり、ISO/IEC 14496-3 §1.6.2.1 の正規形である。
    const AAC_LC_48K_MONO_ASC: &[u8] = &[0x11, 0x88];

    /// テスト用の出力パスを作る
    ///
    /// 前回クラッシュの残骸で偽陽性にならないよう、使用前に削除する。
    fn temp_path(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("moq-sub-mp4-{}-{name}.mp4", std::process::id()));
        std::fs::remove_file(&path).ok();
        path
    }

    /// テスト用の映像セットアップを作る
    fn video_setup(codec: &str, width: u32, height: u32) -> VideoSetup {
        VideoSetup {
            codec: codec.to_string(),
            fps: 30.0,
            width,
            height,
            sample_entry: None,
        }
    }

    /// テスト用の音声セットアップを作る
    fn audio_setup(codec: &str, sample_rate: u32, channels: u8) -> AudioSetup {
        AudioSetup {
            sample_rate,
            channels,
            codec: codec.to_string(),
            sample_entry: None,
        }
    }

    /// MP4 を読み戻してトラック数と (トラック種別, timestamp, duration) を返す
    fn read_samples(path: &Path) -> (usize, Vec<(TrackKind, u64, u32)>) {
        let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
        let mut demuxer = Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let track_count = demuxer
            .tracks()
            .expect("トラック情報を取得できること")
            .len();
        let mut samples = Vec::new();
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            samples.push((sample.track.kind, sample.timestamp, sample.duration));
        }
        (track_count, samples)
    }

    /// テスト用の AVCDecoderConfigurationRecord を組み立てる
    fn build_test_avc_record(
        sps_list: &[&[u8]],
        pps_list: &[&[u8]],
        length_size_minus_one: u8,
    ) -> Vec<u8> {
        let mut buf = vec![
            1,
            0x64,
            0x00,
            0x1E,
            0xFC | length_size_minus_one,
            0xE0 | sps_list.len() as u8,
        ];
        for sps in sps_list {
            buf.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            buf.extend_from_slice(sps);
        }
        buf.push(pps_list.len() as u8);
        for pps in pps_list {
            buf.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            buf.extend_from_slice(pps);
        }
        buf
    }

    /// テスト用の HEVCDecoderConfigurationRecord を組み立てる
    fn build_test_hvcc_record(
        vps_list: &[&[u8]],
        sps_list: &[&[u8]],
        pps_list: &[&[u8]],
        length_size_minus_one: u8,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.push(1);
        buf.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00]);
        buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        buf.push(0x5A);
        buf.extend_from_slice(&[0xF0, 0x00]);
        buf.push(0xFC);
        buf.push(0xFD);
        buf.push(0xF8);
        buf.push(0xF8);
        buf.extend_from_slice(&[0x00, 0x00]);
        buf.push((3 << 3) | length_size_minus_one);
        buf.push(3);
        for (nal_type, nals) in [(32u8, vps_list), (33, sps_list), (34, pps_list)] {
            buf.push(0x80 | nal_type);
            buf.extend_from_slice(&(nals.len() as u16).to_be_bytes());
            for nal in nals {
                buf.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                buf.extend_from_slice(nal);
            }
        }
        buf
    }

    /// テスト用: MP4 の最初の sample が持つ sample entry を取り出す
    fn first_sample_entry(path: &Path) -> SampleEntry {
        let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
        let mut demuxer = Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        let sample = demuxer
            .next_sample()
            .expect("サンプルを読めること")
            .expect("サンプルがあること");
        sample
            .sample_entry
            .expect("最初の sample が sample entry を持つこと")
            .clone()
    }

    /// テスト用: 指定したトラックの最初の sample が持つ sample entry を取り出す
    fn first_sample_entry_of(path: &Path, kind: TrackKind) -> SampleEntry {
        let bytes = std::fs::read(path).expect("MP4 ファイルを読めること");
        let mut demuxer = Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        demuxer.tracks().expect("トラック情報を取得できること");
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            if sample.track.kind == kind {
                return sample
                    .sample_entry
                    .expect("対象トラックの最初の sample が sample entry を持つこと")
                    .clone();
            }
        }
        panic!("対象トラックの sample があること");
    }

    /// テスト用: VP9 の sample entry を作る
    fn vp09_entry() -> SampleEntry {
        use shiguredo_mp4::Uint;
        use shiguredo_mp4::boxes::{VisualSampleEntryFields, Vp09Box, VpccBox};

        let visual = VisualSampleEntryFields {
            data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            width: 64,
            height: 48,
            horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
            vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
            frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
            compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
            depth: VisualSampleEntryFields::DEFAULT_DEPTH,
        };
        SampleEntry::Vp09(Vp09Box {
            visual,
            vpcc_box: VpccBox {
                profile: 0,
                level: 10,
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

    /// テスト用: VP8 の sample entry を作る
    fn vp8_entry() -> shiguredo_mp4::boxes::Vp08Box {
        use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};

        build_vp08_box(&Vp8SampleEntryConfig {
            video_full_range_flag: false,
            colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_BT709,
            transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_BT709,
            matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_BT709,
            width: 64,
            height: 48,
        })
    }

    /// テスト用: AAC の sample entry を作る
    fn aac_entry() -> SampleEntry {
        use shiguredo_mp4::bitstream::aac::{
            AudioObjectType, AudioSpecificConfig, ChannelConfiguration, Mp4aSampleEntryConfig,
            SamplingFrequency, build_mp4a_box,
        };

        let asc = AudioSpecificConfig {
            audio_object_type: AudioObjectType::AacLc,
            sampling_frequency: SamplingFrequency::from_hz(48_000)
                .expect("48 kHz は ASC で表現できること"),
            channel_configuration: ChannelConfiguration::Mono,
        };
        SampleEntry::Mp4a(
            build_mp4a_box(
                &asc,
                &Mp4aSampleEntryConfig {
                    es_id: 1,
                    buffer_size_db: 0,
                    max_bitrate: 128_000,
                    avg_bitrate: 128_000,
                },
            )
            .expect("mp4a の sample entry を組み立てられること"),
        )
    }

    /// テスト用の audio セットアップを返す
    fn test_audio_setup() -> Setup {
        Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: None,
            }),
        }
    }

    /// timestamp が None なら変換しない
    #[test]
    fn to_microseconds_returns_none_without_timestamp() {
        let mut timescale = None;
        assert_eq!(to_microseconds(&mut timescale, None, None), None);
    }

    /// timescale があればマイクロ秒へ変換し、以降は観測値を再利用する
    #[test]
    fn to_microseconds_uses_observed_timescale() {
        let mut timescale = None;
        assert_eq!(
            to_microseconds(&mut timescale, Some(48_000), Some(48_000)),
            Some(1_000_000),
            "timescale 48000 の 48000 は 1 秒"
        );
        assert_eq!(
            to_microseconds(&mut timescale, Some(960), None),
            Some(20_000),
            "timescale を持たないサンプルは直前に観測した値を使う"
        );
    }

    /// timescale を一度も観測していなければ epoch マイクロ秒として扱う
    #[test]
    fn to_microseconds_falls_back_to_epoch_microseconds() {
        let mut timescale = None;
        assert_eq!(
            to_microseconds(&mut timescale, Some(1_700_000_000_000_000), None),
            Some(1_700_000_000_000_000),
            "LOC-05 §2.3.1.1 の既定 (Unix エポックからのマイクロ秒)"
        );
    }

    /// timescale 0 は不正なため既定 (epoch マイクロ秒) にフォールバックする
    #[test]
    fn to_microseconds_ignores_zero_timescale() {
        let mut timescale = None;
        assert_eq!(
            to_microseconds(&mut timescale, Some(1_000), Some(0)),
            Some(1_000),
            "timescale 0 は観測値として採用しない"
        );
        assert_eq!(timescale, None, "timescale 0 では状態を更新しない");
    }

    /// 巨大な timestamp でも飽和して panic しない
    #[test]
    fn to_microseconds_saturates_on_huge_timestamp() {
        let mut timescale = Some(1);
        assert_eq!(
            to_microseconds(&mut timescale, Some(u64::MAX), Some(1)),
            Some(u64::MAX),
            "u64 に収まらない値は飽和する"
        );
    }

    /// 期待尺以内のギャップはそのまま尺になる
    #[test]
    fn content_duration_uses_gap_within_expected_duration() {
        assert_eq!(
            content_duration_us(Some(20_000), 0, 20_000, None, Duration::ZERO, false),
            Some(20_000),
            "期待尺と同じギャップは確定する"
        );
    }

    /// 期待尺を大きく超えるギャップは後続の到着を待つ (到着順の入れ替わり対策)
    #[test]
    fn content_duration_waits_for_far_successor() {
        assert_eq!(
            content_duration_us(Some(2_000_000), 0, 33_333, None, Duration::ZERO, false),
            None,
            "遠い未来のサンプルは後続とみなさない"
        );
        assert_eq!(
            content_duration_us(
                Some(2_000_000),
                0,
                33_333,
                None,
                REORDER_HOLD_DURATION,
                false
            ),
            Some(2_000_000),
            "保持時間を超えたら実際のギャップとして確定する"
        );
        assert_eq!(
            content_duration_us(Some(2_000_000), 0, 33_333, None, Duration::ZERO, true),
            Some(2_000_000),
            "終了時はギャップをそのまま使う"
        );
        // 期待尺の 1.5 倍の境界 (ちょうどは確定、1 マイクロ秒超は待つ)
        assert_eq!(
            content_duration_us(Some(30_000), 0, 20_000, None, Duration::ZERO, false),
            Some(30_000),
            "期待尺の 1.5 倍ちょうどは確定する"
        );
        assert_eq!(
            content_duration_us(Some(30_001), 0, 20_000, None, Duration::ZERO, false),
            None,
            "期待尺の 1.5 倍を 1 マイクロ秒超えたら待つ"
        );
    }

    /// 同一 timestamp と後続なしは直前の尺 (無ければ期待尺) を使う
    #[test]
    fn content_duration_reuses_last_duration() {
        assert_eq!(
            content_duration_us(Some(0), 0, 20_000, Some(20_000), Duration::ZERO, false),
            Some(20_000),
            "差分 0 は直前の尺を使う"
        );
        assert_eq!(
            content_duration_us(None, 0, 20_000, Some(20_000), Duration::ZERO, true),
            Some(20_000),
            "終了時は直前の尺を使う"
        );
        assert_eq!(
            content_duration_us(None, 0, 20_000, None, Duration::ZERO, false),
            None,
            "後続が無ければ終了時まで待つ"
        );
        assert_eq!(
            content_duration_us(None, 0, 20_000, None, REORDER_HOLD_DURATION, false),
            None,
            "後続が無い場合は保持時間を超えても停止区間を失わないよう待つ"
        );
    }

    /// 直前の尺が期待尺より長い場合は期待尺に丸める (ギャップの再利用を防ぐ)
    #[test]
    fn content_duration_clamps_reused_duration() {
        assert_eq!(
            content_duration_us(None, 0, 20_000, Some(5_000_000), Duration::ZERO, true),
            Some(20_000),
            "直前の尺がギャップで膨張していても最後のサンプルには使わない"
        );
    }

    /// AVCDecoderConfigurationRecord から SPS / PPS / 長さフィールド幅を取り出せる
    #[test]
    fn parse_avc_decoder_config_record_extracts_parameter_sets() {
        let nals = parse_annexb_nal_units(H264_SPS_PPS_ANNEXB).expect("Annex B をパースできること");
        let sps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Sps);
        let pps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Pps);
        let record = build_test_avc_record(&sps_list, &pps_list, 3);

        let parsed = parse_avc_decoder_config_record(&record).expect("レコードをパースできること");
        assert_eq!(
            parsed.length_size,
            LengthSize::FourBytes,
            "長さフィールド幅"
        );
        assert_eq!(parsed.sps_list, sps_list, "SPS リスト");
        assert_eq!(parsed.pps_list, pps_list, "PPS リスト");
    }

    /// 切り詰められた AVCDecoderConfigurationRecord はエラーになる
    #[test]
    fn parse_avc_decoder_config_record_rejects_truncated_input() {
        assert!(
            parse_avc_decoder_config_record(&[]).is_err(),
            "空入力はエラー"
        );
        // SPS の宣言長が実データを超える
        let mut record = vec![1, 0x64, 0x00, 0x1E, 0xFF, 0xE1];
        record.extend_from_slice(&[0xFF, 0xFF]);
        assert!(
            parse_avc_decoder_config_record(&record).is_err(),
            "SPS の切り詰めはエラー"
        );
    }

    /// AVCDecoderConfigurationRecord の不正なフィールドはエラーになる
    #[test]
    fn parse_avc_decoder_config_record_rejects_invalid_fields() {
        let mut wrong_version = build_test_avc_record(&[&[0x67, 0x00]], &[&[0x68, 0x00]], 3);
        wrong_version[0] = 2;
        assert!(
            parse_avc_decoder_config_record(&wrong_version).is_err(),
            "configurationVersion 2 はエラー"
        );
        // lengthSizeMinusOne = 2 は ISO/IEC 14496-15 で予約
        let reserved_length = build_test_avc_record(&[&[0x67, 0x00]], &[&[0x68, 0x00]], 2);
        assert!(
            parse_avc_decoder_config_record(&reserved_length).is_err(),
            "予約値の lengthSize はエラー"
        );
        let no_sps = build_test_avc_record(&[], &[&[0x68, 0x00]], 3);
        assert!(
            parse_avc_decoder_config_record(&no_sps).is_err(),
            "SPS が無ければエラー"
        );
        let no_pps = build_test_avc_record(&[&[0x67, 0x00]], &[], 3);
        assert!(
            parse_avc_decoder_config_record(&no_pps).is_err(),
            "PPS が無ければエラー"
        );
    }

    /// HEVCDecoderConfigurationRecord から VPS / SPS / PPS を取り出せる
    #[test]
    fn parse_hevc_decoder_config_record_extracts_parameter_sets() {
        let vps = [0x40u8, 0x01];
        let sps = [0x42u8, 0x01, 0x02];
        let pps = [0x44u8, 0x01];
        let record = build_test_hvcc_record(&[&vps], &[&sps], &[&pps], 3);

        let parsed = parse_hevc_decoder_config_record(&record).expect("レコードをパースできること");
        assert_eq!(
            parsed.length_size,
            LengthSize::FourBytes,
            "長さフィールド幅"
        );
        assert_eq!(parsed.vps_list, vec![vps.to_vec()], "VPS リスト");
        assert_eq!(parsed.sps_list, vec![sps.to_vec()], "SPS リスト");
        assert_eq!(parsed.pps_list, vec![pps.to_vec()], "PPS リスト");
    }

    /// PPS を欠く HEVCDecoderConfigurationRecord はエラーになる
    #[test]
    fn parse_hevc_decoder_config_record_requires_all_parameter_sets() {
        let vps = [0x40u8, 0x01];
        let sps = [0x42u8, 0x01];
        let record = build_test_hvcc_record(&[&vps], &[&sps], &[], 3);
        assert!(
            parse_hevc_decoder_config_record(&record).is_err(),
            "PPS が無ければエラー"
        );
    }

    /// 切り詰められた HEVCDecoderConfigurationRecord はエラーになる
    #[test]
    fn parse_hevc_decoder_config_record_rejects_truncated_input() {
        let vps = [0x40u8, 0x01];
        let sps = [0x42u8, 0x01];
        let pps = [0x44u8, 0x01];
        let record = build_test_hvcc_record(&[&vps], &[&sps], &[&pps], 3);
        assert!(
            parse_hevc_decoder_config_record(&record[..22]).is_err(),
            "ヘッダの切り詰めはエラー"
        );
        // array の個数を 4 に偽装してデータを欠けさせる
        let mut truncated = record.clone();
        truncated[22] = 4;
        assert!(
            parse_hevc_decoder_config_record(&truncated).is_err(),
            "array の切り詰めはエラー"
        );
    }

    /// OpusHead の値が dOps に写る
    #[test]
    fn build_audio_entry_uses_opus_head_values() {
        let head = OpusHead {
            channel_count: 1,
            pre_skip: 312,
            input_sample_rate: 48_000,
            output_gain: -512,
        };
        let entry = build_audio_entry(
            &audio_setup("opus", 48_000, 2),
            &AudioConfigState::Opus(head),
        )
        .expect("Opus の sample entry を構築できること");
        let SampleEntry::Opus(opus) = entry else {
            panic!("Opus sample entry になること");
        };
        assert_eq!(opus.audio.channelcount, 1, "チャンネル数 (Channel Count)");
        assert_eq!(opus.dops_box.output_channel_count, 1, "dOps のチャンネル数");
        assert_eq!(opus.dops_box.pre_skip, 312, "Pre-skip (事前スキップ)");
        assert_eq!(
            opus.dops_box.input_sample_rate, 48_000,
            "入力サンプルレート"
        );
        assert_eq!(opus.dops_box.output_gain, -512, "出力ゲイン");
    }

    /// OpusHead が無ければ catalog の値を使う
    #[test]
    fn build_audio_entry_falls_back_to_catalog_values() {
        let entry = build_audio_entry(&audio_setup("opus", 48_000, 2), &AudioConfigState::None)
            .expect("catalog の値から Opus の sample entry を構築できること");
        let SampleEntry::Opus(opus) = entry else {
            panic!("Opus sample entry になること");
        };
        assert_eq!(opus.audio.channelcount, 2, "catalog のチャンネル数");
        assert_eq!(opus.dops_box.pre_skip, 0, "Pre-skip は 0");
        assert_eq!(
            opus.dops_box.input_sample_rate, 48_000,
            "Input Sample Rate は catalog の値"
        );
        assert_eq!(opus.dops_box.output_gain, 0, "Output Gain は 0");
    }

    /// OpusHead のチャンネル数が未対応なら catalog の値にフォールバックする
    #[test]
    fn build_audio_entry_falls_back_on_unsupported_opus_channels() {
        let head = OpusHead {
            channel_count: 3,
            pre_skip: 0,
            input_sample_rate: 48_000,
            output_gain: 0,
        };
        let entry = build_audio_entry(
            &audio_setup("opus", 48_000, 2),
            &AudioConfigState::Opus(head),
        )
        .expect("Opus の sample entry を構築できること");
        let SampleEntry::Opus(opus) = entry else {
            panic!("Opus sample entry になること");
        };
        assert_eq!(
            opus.audio.channelcount, 2,
            "未対応の Channel Count は catalog の値を使う"
        );
    }

    /// AV1 の config OBUs から av01 sample entry を構築できる
    #[test]
    fn build_video_entry_builds_av01_box() {
        let entry = build_video_entry(
            &video_setup("av01.0.08M.08", 640, 360),
            Some(AV1_CONFIG_OBUS),
            &[],
        )
        .expect("av01 を構築できること");
        let SampleEntry::Av01(av01) = entry else {
            panic!("Av01 sample entry になること");
        };
        assert_eq!(
            av01.av1c_box.config_obus, AV1_CONFIG_OBUS,
            "config OBUs が保持されること"
        );
        assert!(
            av01.visual.width > 0 && av01.visual.height > 0,
            "Sequence Header から解像度が導出されること"
        );
    }

    /// H.264 の avcC から avc1 sample entry を構築できる
    #[test]
    fn build_video_entry_builds_avc1_box() {
        let nals = parse_annexb_nal_units(H264_SPS_PPS_ANNEXB).expect("Annex B をパースできること");
        let sps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Sps);
        let pps_list = collect_nal_units(nals.iter().copied(), H264NalUnitType::Pps);
        let record = build_test_avc_record(&sps_list, &pps_list, 3);

        let entry = build_video_entry(&video_setup("avc1.64001E", 640, 360), Some(&record), &[])
            .expect("avc1 を構築できること");
        let SampleEntry::Avc1(avc1) = entry else {
            panic!("Avc1 sample entry になること");
        };
        assert_eq!(avc1.avcc_box.sps_list, sps_list, "SPS リスト");
        assert_eq!(avc1.avcc_box.pps_list, pps_list, "PPS リスト");
        assert_eq!(
            avc1.visual.width, 640,
            "SPS から解像度が導出されること (fixture は 640x360)"
        );
    }

    /// H.265 の hvcC から hvc1 / hev1 sample entry を構築できる
    #[test]
    fn build_video_entry_builds_hvc_boxes() {
        let record = build_test_hvcc_record(&[H265_VPS], &[H265_SPS], &[H265_PPS], 3);

        let entry = build_video_entry(
            &video_setup("hvc1.1.6.L93.B0", 640, 360),
            Some(&record),
            &[],
        )
        .expect("hvc1 を構築できること");
        let SampleEntry::Hvc1(hvc1) = entry else {
            panic!("Hvc1 sample entry になること");
        };
        assert_eq!(
            hvc1.hvcc_box.nalu_arrays.len(),
            3,
            "VPS / SPS / PPS の 3 配列"
        );
        assert!(
            hvc1.visual.width > 0 && hvc1.visual.height > 0,
            "SPS から解像度が導出されること"
        );

        let entry = build_video_entry(
            &video_setup("hev1.1.6.L93.B0", 640, 360),
            Some(&record),
            &[],
        )
        .expect("hev1 を構築できること");
        let SampleEntry::Hev1(hev1) = entry else {
            panic!("Hev1 sample entry になること");
        };
        assert!(
            hev1.visual.width > 0 && hev1.visual.height > 0,
            "SPS から解像度が導出されること"
        );
    }

    /// 小数の framerate を保持し、期待尺を丸めて計算すること
    #[test]
    fn expected_duration_keeps_fractional_fps() {
        let path = temp_path("fractional-fps");
        let writer = Writer::new(
            path,
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(VideoSetup {
                    codec: "av01.0.08M.08".to_string(),
                    fps: 29.97,
                    width: 640,
                    height: 360,
                    sample_entry: None,
                }),
                audio: None,
            },
        );
        assert_eq!(
            writer.expected_duration_us(TrackId::Video),
            33_367,
            "29.97 fps の期待尺を f64 のまま計算すること"
        );
    }

    /// 未対応の video codec はエラーになる
    ///
    /// VP8 / VP9 は録画に対応したため、未対応の例には別の codec 文字列を使う。
    #[test]
    fn build_video_entry_rejects_unsupported_codec() {
        assert!(
            build_video_entry(&video_setup("mp4v.20.9", 320, 240), None, &[0x00]).is_err(),
            "未対応 codec はエラー"
        );
    }

    /// VP8 の sample entry は catalog の幅・高さと固定の vpcC を持つ
    ///
    /// VP8 のキーフレームヘッダー (RFC 6386 §9.1) から色特性は得られないため、色特性は
    /// Unspecified になる。profile / level / bit depth / chroma_subsampling は VP Codec ISO
    /// Media File Format Binding の VP8 の固定値になる。
    #[test]
    fn build_video_entry_builds_vp08_box() {
        // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
        let entry = build_video_entry(&video_setup("vp8", 640, 360), None, VP8_KEYFRAME)
            .expect("VP8 の sample entry を構築できること");
        let SampleEntry::Vp08(vp08) = entry else {
            panic!("Vp08 sample entry になること");
        };
        assert_eq!(vp08.vpcc_box.profile, 0, "VP8 の profile は 0");
        assert_eq!(vp08.vpcc_box.level, 0, "VP8 の level は 0 (Undefined)");
        assert_eq!(vp08.vpcc_box.bit_depth.get(), 8, "bit depth は 8");
        assert_eq!(
            vp08.vpcc_box.chroma_subsampling.get(),
            1,
            "chroma_subsampling は 4:2:0 colocated"
        );
        assert_eq!(
            vp08.vpcc_box.video_full_range_flag.get(),
            0,
            "video_full_range_flag は false"
        );
        assert_eq!(
            vp08.vpcc_box.colour_primaries,
            Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
            "色特性は Unspecified"
        );
        assert_eq!(vp08.visual.width, 640, "catalog の幅を使うこと");
        assert_eq!(vp08.visual.height, 360, "catalog の高さを使うこと");
    }

    /// VP9 の sample entry はキーフレームの uncompressed header と catalog の寸法から作る
    ///
    /// profile / bit depth / chroma_subsampling / video_full_range_flag は
    /// VP9 Bitstream and Decoding Process Specification §6.2 の uncompressed header から写し、
    /// level は単一のキーフレームから確定できないため Undefined (0) になる。
    #[test]
    fn build_video_entry_builds_vp09_box() {
        let header = shiguredo_mp4::bitstream::vp9::parse_frame_header(VP9_KEYFRAME)
            .expect("テストデータの VP9 キーフレームを解析できること");
        // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
        let entry = build_video_entry(&video_setup("vp09.00.40.08", 640, 360), None, VP9_KEYFRAME)
            .expect("VP9 の sample entry を構築できること");
        let SampleEntry::Vp09(vp09) = entry else {
            panic!("Vp09 sample entry になること");
        };
        assert_eq!(vp09.vpcc_box.profile, header.profile, "profile");
        assert_eq!(vp09.vpcc_box.level, 0, "level は Undefined (0)");
        assert_eq!(vp09.vpcc_box.bit_depth.get(), header.bit_depth, "bit depth");
        let expected_chroma = match (header.subsampling_x, header.subsampling_y) {
            (1, 1) => 1,
            (1, 0) => 2,
            (0, 0) => 3,
            _ => panic!("VP9 の 4:4:0 は vpcC で表せないこと"),
        };
        assert_eq!(
            vp09.vpcc_box.chroma_subsampling.get(),
            expected_chroma,
            "chroma_subsampling"
        );
        assert_eq!(
            vp09.vpcc_box.video_full_range_flag.get(),
            header.color_range,
            "video_full_range_flag"
        );
        assert_eq!(vp09.visual.width, 640, "catalog の幅を使うこと");
        assert_eq!(vp09.visual.height, 360, "catalog の高さを使うこと");
    }

    /// 幅・高さが 0 または 16 ビットに収まらない場合はエラーになる
    ///
    /// Visual Sample Entry の幅・高さは 16 ビットである (ISO/IEC 14496-12 §12.1.3)。
    #[test]
    fn build_video_entry_rejects_unusable_dimensions() {
        for (width, height) in [(0, 240), (320, 0), (70_000, 240), (320, 70_000)] {
            assert!(
                build_video_entry(&video_setup("vp8", width, height), None, VP8_KEYFRAME).is_err(),
                "使えない幅・高さはエラーになること: {width}x{height}"
            );
        }
    }

    /// VP8 の映像を Video Config なしで録画できる
    #[test]
    fn recorder_writes_vp08_sample_entry() {
        let path = temp_path("vp08-entry");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
                video: Some(video_setup("vp8", 640, 360)),
                audio: None,
            },
        )
        .expect("録画を開始できること");
        recorder.sender().video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: VP8_KEYFRAME.to_vec().into(),
        });
        recorder.finish().expect("MP4 を finalize できること");

        let entry = first_sample_entry_of(&path, TrackKind::Video);
        let SampleEntry::Vp08(vp08) = entry else {
            panic!("VP8 の sample entry が書かれること");
        };
        assert_eq!(vp08.vpcc_box.profile, 0, "profile 0");
        assert_eq!(vp08.vpcc_box.level, 0, "level 0");
        assert_eq!(vp08.vpcc_box.bit_depth.get(), 8, "bit depth 8");
        assert_eq!(
            vp08.vpcc_box.chroma_subsampling.get(),
            1,
            "chroma_subsampling 1"
        );
        assert_eq!(vp08.visual.width, 640, "catalog の幅を使うこと");
        assert_eq!(vp08.visual.height, 360, "catalog の高さを使うこと");
        std::fs::remove_file(&path).ok();
    }

    /// mixed time base でも AV1 の Video Config を最初のキーフレームから保つこと
    ///
    /// Video Config は先頭のサンプルにしか付かない。録画の基準時刻より前の delta が先に
    /// flush されても、sample entry は最初に受け入れたキーフレームの Video Config から
    /// 構築する必要がある。
    #[test]
    fn recorder_keeps_the_av1_config_from_the_first_keyframe_with_mixed_time_base() {
        let path = temp_path("av1-mixed-time-base");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("av01.0.08M.08", 640, 360)),
                audio: None,
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        sender.video(VideoSample {
            timestamp: Some(90_000_000),
            timescale: Some(1_000_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: false,
            config: None,
            data: vec![0x22; 4].into(),
        });
        recorder.finish().expect("MP4 を finalize できること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 1, "映像トラックが作られること");
        assert_eq!(samples.len(), 2, "2 sample が書き出されること");
        let entry = first_sample_entry_of(&path, TrackKind::Video);
        let SampleEntry::Av01(av01) = entry else {
            panic!("av01 の sample entry が書かれること");
        };
        assert_eq!(
            av01.av1c_box.config_obus, AV1_CONFIG_OBUS,
            "キーフレームの Video Config を使うこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// VP9 の映像を Video Config なしで録画できる
    #[test]
    fn recorder_writes_vp09_sample_entry() {
        let path = temp_path("vp09-entry");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                // catalog の寸法はキーフレームの寸法 (320x240) と変え、どちらを使うかを区別する
                video: Some(video_setup("vp09.00.40.08", 640, 360)),
                audio: None,
            },
        )
        .expect("録画を開始できること");
        recorder.sender().video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: VP9_KEYFRAME.to_vec().into(),
        });
        recorder.finish().expect("MP4 を finalize できること");

        let header = shiguredo_mp4::bitstream::vp9::parse_frame_header(VP9_KEYFRAME)
            .expect("テストデータの VP9 キーフレームを解析できること");
        let entry = first_sample_entry_of(&path, TrackKind::Video);
        let SampleEntry::Vp09(vp09) = entry else {
            panic!("VP9 の sample entry が書かれること");
        };
        assert_eq!(vp09.vpcc_box.profile, header.profile, "keyframe の profile");
        assert_eq!(vp09.vpcc_box.level, 0, "level は Undefined (0)");
        assert_eq!(
            vp09.vpcc_box.bit_depth.get(),
            header.bit_depth,
            "keyframe の bit depth"
        );
        assert_eq!(
            vp09.vpcc_box.video_full_range_flag.get(),
            header.color_range,
            "keyframe の video_full_range_flag"
        );
        let expected_chroma = match (header.subsampling_x, header.subsampling_y) {
            (1, 1) => 1,
            (1, 0) => 2,
            (0, 0) => 3,
            _ => panic!("VP9 の 4:4:0 は vpcC で表せないこと"),
        };
        assert_eq!(
            vp09.vpcc_box.chroma_subsampling.get(),
            expected_chroma,
            "keyframe の chroma_subsampling"
        );
        // 幅・高さは catalog の値を使う (キーフレームの寸法ではない)
        assert_eq!(vp09.visual.width, 640, "catalog の幅を使うこと");
        assert_eq!(vp09.visual.height, 360, "catalog の高さを使うこと");
        std::fs::remove_file(&path).ok();
    }

    /// Video Config を持たない VP8 の映像と Opus の音声を同時に録画できる
    ///
    /// 映像のキーフレームを待つ間に音声が録画されない状態にならないこと (音声は映像の
    /// 開始後に破棄されずに書かれること) も確かめる。
    #[test]
    fn recorder_records_vp8_video_and_opus_audio_without_video_config() {
        let path = temp_path("vp8-opus");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("vp8", 320, 240)),
                audio: Some(audio_setup("opus", 48_000, 1)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: VP8_KEYFRAME.to_vec().into(),
        });
        for timestamp in [0u64, 20_000] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 2, "映像と音声の 2 トラックを録画すること");
        assert_eq!(
            samples
                .iter()
                .filter(|(kind, _, _)| *kind == TrackKind::Audio)
                .count(),
            2,
            "音声のサンプルが録画されること"
        );
        assert!(
            matches!(
                first_sample_entry_of(&path, TrackKind::Video),
                SampleEntry::Vp08(_)
            ),
            "VP8 の sample entry が書かれること"
        );
        assert!(
            matches!(
                first_sample_entry_of(&path, TrackKind::Audio),
                SampleEntry::Opus(_)
            ),
            "Opus の sample entry が書かれること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Video Config を持たない VP9 の映像と Audio Config を持たない AAC-LC の音声を
    /// 同時に録画できる
    ///
    /// どちらの sample entry も最初のキーフレーム (映像) と catalog の値 (音声) から作れる
    /// ため、映像の開始待ちで音声が録画されない状態にならないこと。
    #[test]
    fn recorder_records_vp9_video_and_aac_audio_without_configs() {
        let path = temp_path("vp9-aac");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("vp09.00.40.08", 320, 240)),
                audio: Some(audio_setup("mp4a.40.2", 48_000, 1)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: VP9_KEYFRAME.to_vec().into(),
        });
        for timestamp in [0u64, 960] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 2, "映像と音声の 2 トラックを録画すること");
        assert_eq!(
            samples
                .iter()
                .filter(|(kind, _, _)| *kind == TrackKind::Audio)
                .count(),
            2,
            "音声のサンプルが録画されること"
        );
        assert!(
            matches!(
                first_sample_entry_of(&path, TrackKind::Video),
                SampleEntry::Vp09(_)
            ),
            "VP9 の sample entry が書かれること"
        );
        assert!(
            matches!(
                first_sample_entry_of(&path, TrackKind::Audio),
                SampleEntry::Mp4a(_)
            ),
            "AAC-LC の sample entry が書かれること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 音声が映像のキーフレームより先に届いても、キーフレーム到着後の音声を録画できる
    ///
    /// 映像の録画開始 (最初のキーフレーム) を待つ間の音声は、映像とタイムラインを揃えるため
    /// 破棄する。キーフレームの到着後に届いた音声は破棄されず、映像と同時に録画できること。
    #[test]
    fn recorder_records_audio_that_arrives_before_the_video_keyframe() {
        let path = temp_path("audio-first");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("vp09.00.40.08", 640, 360)),
                audio: Some(audio_setup("opus", 48_000, 1)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        // 映像のキーフレームより前の音声は破棄される
        for timestamp in [0u64, 960] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 16],
            });
        }
        // キーフレームが届いて映像の録画が始まる
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: VP9_KEYFRAME.to_vec().into(),
        });
        // キーフレーム到着後の音声は映像と一緒に録画される
        for timestamp in [1_920u64, 2_880, 3_840] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xBB; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 2, "映像と音声の 2 トラックを録画すること");
        assert_eq!(
            samples
                .iter()
                .filter(|(kind, _, _)| *kind == TrackKind::Audio)
                .count(),
            3,
            "キーフレーム到着後の音声が録画されること"
        );
        assert!(
            matches!(
                first_sample_entry_of(&path, TrackKind::Video),
                SampleEntry::Vp09(_)
            ),
            "VP9 の sample entry が書かれること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 基準時刻より 60 秒以上前の delta が先に書き出されても VP9 の entry は keyframe から作る
    ///
    /// `MAX_TRACK_START_OFFSET_US` を超える差は受理されるため、flush の順序に依ると最初の
    /// 映像サンプルが delta になりうる。sample entry は最初に受け入れたキーフレームの payload
    /// から構築されること。
    #[test]
    fn recorder_builds_vp09_entry_from_the_first_keyframe_with_mixed_time_base() {
        let path = temp_path("vp09-mixed-time-base");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("vp09.00.40.08", 320, 240)),
                audio: None,
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        // キーフレーム (録画の基準時刻) を先に受け入れる
        sender.video(VideoSample {
            timestamp: Some(90_000_000),
            timescale: Some(1_000_000),
            keyframe: true,
            config: None,
            data: VP9_KEYFRAME.to_vec().into(),
        });
        // 基準時刻より 90 秒前の delta は破棄されずに受理され、先に flush されうる
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: false,
            config: None,
            data: vec![0x00; 8].into(),
        });
        recorder.finish().expect("MP4 を finalize できること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 1, "映像トラックが作られること");
        assert_eq!(samples.len(), 2, "2 sample が書き出されること");
        assert_eq!(
            samples[0].1, 0,
            "delta が先に書かれること (mixed time base の並べ替え)"
        );
        let header = shiguredo_mp4::bitstream::vp9::parse_frame_header(VP9_KEYFRAME)
            .expect("テストデータの VP9 キーフレームを解析できること");
        let entry = first_sample_entry_of(&path, TrackKind::Video);
        let SampleEntry::Vp09(vp09) = entry else {
            panic!("VP9 の sample entry が書かれること");
        };
        assert_eq!(
            vp09.vpcc_box.profile, header.profile,
            "先に flush された delta ではなくキーフレームの profile を使うこと"
        );
        assert_eq!(
            vp09.vpcc_box.bit_depth.get(),
            header.bit_depth,
            "先に flush された delta ではなくキーフレームの bit depth を使うこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Audio Config を持たない音声でも catalog から mp4a の entry を作って録画できる
    ///
    /// `mp4a.40.2` は AAC-LC が確定しているため、catalog の samplerate / channelConfig から
    /// AudioSpecificConfig を合成できる (RFC 6381 §3.3)。
    #[test]
    fn recorder_writes_mp4a_entry_from_catalog_values() {
        let path = temp_path("mp4a-catalog");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(audio_setup("mp4a.40.2", 48_000, 1)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        for timestamp in [0u64, 960] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        let entry = first_sample_entry_of(&path, TrackKind::Audio);
        let SampleEntry::Mp4a(mp4a) = entry else {
            panic!("mp4a の sample entry が書かれること");
        };
        assert_eq!(mp4a.audio.channelcount, 1, "catalog の 1 チャンネル");
        assert_eq!(mp4a.audio.samplerate.integer, 48_000, "catalog の 48 kHz");
        let asc = mp4a
            .esds_box
            .es
            .dec_config_descr
            .dec_specific_info
            .as_ref()
            .expect("DecoderSpecificInfo を持つこと");
        assert_eq!(
            asc.payload, AAC_LC_48K_MONO_ASC,
            "catalog から合成した AAC-LC の ASC が DecoderSpecificInfo に入ること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Audio Config の ASC を sample entry の正とする
    ///
    /// ASC のサンプリング周波数・チャンネル数が catalog と食い違っても、録画の sample entry は
    /// ASC から作り、警告メッセージは `aac_audio_config_mismatch_warnings` が返す。
    #[test]
    fn recorder_writes_mp4a_entry_from_audio_config() {
        let path = temp_path("mp4a-asc");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(audio_setup("mp4a.40.2", 44_100, 2)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        for (index, timestamp) in [0u64, 960].into_iter().enumerate() {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: if index == 0 {
                    AudioConfigState::Aac(
                        parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
                            .expect("テストデータの ASC を解析できること"),
                    )
                } else {
                    AudioConfigState::None
                },
                data: vec![0xAA; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        let entry = first_sample_entry_of(&path, TrackKind::Audio);
        let SampleEntry::Mp4a(mp4a) = entry else {
            panic!("mp4a の sample entry が書かれること");
        };
        assert_eq!(
            mp4a.audio.channelcount, 1,
            "catalog の 2 ではなく ASC の 1 チャンネルになること"
        );
        assert_eq!(
            mp4a.audio.samplerate.integer, 48_000,
            "catalog の 44.1 kHz ではなく ASC の 48 kHz になること"
        );
        let asc = mp4a
            .esds_box
            .es
            .dec_config_descr
            .dec_specific_info
            .as_ref()
            .expect("DecoderSpecificInfo を持つこと");
        assert_eq!(
            asc.payload,
            shiguredo_mp4::bitstream::aac::encode_audio_specific_config(
                &parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
                    .expect("テストデータの ASC を解析できること")
            ),
            "ASC の正規形が DecoderSpecificInfo に入ること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 映像の開始待ちで破棄した音声の ASC も sample entry に使われる
    #[test]
    fn recorder_keeps_aac_config_from_dropped_audio() {
        let path = temp_path("aac-config-retained");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("av01.0.08M.08", 640, 360)),
                // ASC は 48 kHz モノラル、catalog は 44.1 kHz ステレオである
                audio: Some(audio_setup("mp4a.40.2", 44_100, 2)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        // 映像のキーフレームより前の音声 (ASC 付き) は破棄されるが、設定は保持される
        sender.audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(48_000),
            config: AudioConfigState::Aac(
                parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
                    .expect("テストデータの ASC を解析できること"),
            ),
            data: vec![0xAA; 16],
        });
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        for timestamp in [960u64, 1_920] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xBB; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        // 破棄された先頭の音声は書かれず、後続の 2 sample だけが残る
        let (_, samples) = read_samples(&path);
        let audio_samples = samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .count();
        assert_eq!(audio_samples, 2, "破棄された先頭の音声を書かないこと");
        let entry = first_sample_entry_of(&path, TrackKind::Audio);
        let SampleEntry::Mp4a(mp4a) = entry else {
            panic!("mp4a の sample entry が書かれること");
        };
        assert_eq!(
            mp4a.audio.channelcount, 1,
            "破棄した音声が運んだ ASC の 1 チャンネルになること"
        );
        assert_eq!(
            mp4a.audio.samplerate.integer, 48_000,
            "破棄した音声が運んだ ASC の 48 kHz になること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// ASC の解析に失敗したら音声の録画を止め、映像の録画は続ける
    ///
    /// 解析失敗の警告は録画器が track の録画を止めるときに 1 回だけ出す
    /// (`Writer::try_flush`)。entry 構築の失敗後は `EntryState::Failed` になり、以後の
    /// 音声サンプルは受理しない。
    #[test]
    fn recorder_stops_audio_after_an_invalid_aac_config() {
        let path = temp_path("aac-invalid");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: Some(video_setup("av01.0.08M.08", 640, 360)),
                audio: Some(audio_setup("mp4a.40.2", 48_000, 1)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        sender.video(VideoSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            keyframe: true,
            config: Some(AV1_CONFIG_OBUS.to_vec()),
            data: vec![0x11; 4].into(),
        });
        // 解析できない Audio Config は Invalid として渡る
        sender.audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(48_000),
            config: AudioConfigState::Invalid,
            data: vec![0xAA; 16],
        });
        for timestamp in [960u64, 1_920] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xBB; 16],
            });
        }
        recorder.finish().expect("MP4 を finalize できること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 1, "音声トラックは作られないこと");
        assert!(
            samples.iter().all(|(kind, _, _)| *kind == TrackKind::Video),
            "映像の録画は続くこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// bare `mp4a` で Audio Config が無ければ音声を録画しない
    ///
    /// bare `mp4a` は AAC-LC を特定しない (RFC 6381 §3.3) ため、Audio Config が AAC-LC と
    /// 解析できた場合だけ録画する。
    #[test]
    fn recorder_does_not_record_bare_mp4a_without_an_audio_config() {
        let path = temp_path("mp4a-bare");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(audio_setup("mp4a", 48_000, 1)),
            },
        )
        .expect("録画を開始できること");
        let sender = recorder.sender();
        for timestamp in [0u64, 960] {
            sender.audio(AudioSample {
                timestamp: Some(timestamp),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 16],
            });
        }
        recorder.finish().expect("finalize に成功すること");
        assert!(
            !path.exists(),
            "録画する sample が無いためファイルを作らないこと"
        );
    }

    /// ASC と catalog の samplerate / channelConfig の不一致を警告メッセージにする
    #[test]
    fn aac_audio_config_mismatch_warnings_reports_differences() {
        let asc = parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
            .expect("テストデータの ASC を解析できること");
        assert!(
            aac_audio_config_mismatch_warnings(&asc, 48_000, 1).is_empty(),
            "整合する場合は警告が 0 件であること"
        );
        let warnings = aac_audio_config_mismatch_warnings(&asc, 44_100, 2);
        assert_eq!(
            warnings.len(),
            2,
            "サンプリング周波数とチャンネル数の両方の不一致で警告が 2 件であること"
        );
        assert!(
            warnings[0].contains("48000")
                && warnings[0].contains("44100")
                && warnings[0].contains("playback continues with the catalog value"),
            "警告に ASC と catalog の両方の値と再生非影響の旨が含まれること: {}",
            warnings[0],
        );
        assert!(
            warnings[1].contains("channel configuration 1")
                && warnings[1].contains("channelConfig 2"),
            "警告に ASC と catalog のチャンネル数が含まれること: {}",
            warnings[1],
        );
    }

    /// 録画できる音声 codec の判定
    ///
    /// Opus と AAC-LC (`mp4a.40.2`)、および ASC を見て判定する bare `mp4a` が対象になる。
    /// AAC-LC 以外の `mp4a.*` は対象外である。
    #[test]
    fn is_recordable_audio_codec_accepts_opus_and_aac_lc() {
        for codec in ["opus", "mp4a", "mp4a.40.2"] {
            assert!(
                is_recordable_audio_codec(codec),
                "録画対象の codec であること: {codec}"
            );
        }
        for codec in ["mp4a.40.5", "mp4a.40.29", "aac", "unknown"] {
            assert!(
                !is_recordable_audio_codec(codec),
                "録画対象外の codec であること: {codec}"
            );
        }
    }

    /// Audio Config の解釈は「未観測」と「解析失敗」を区別する
    #[test]
    fn parse_audio_config_distinguishes_missing_and_invalid() {
        assert_eq!(
            parse_audio_config(AudioCodecKind::Opus, None),
            AudioConfigState::None,
            "Audio Config が無い場合は未観測"
        );
        assert_eq!(
            parse_audio_config(AudioCodecKind::Opus, Some(&[0x00])),
            AudioConfigState::Invalid,
            "OpusHead として解析できない場合は Invalid"
        );
        assert!(
            matches!(
                parse_audio_config(AudioCodecKind::Aac, Some(AAC_LC_48K_MONO_ASC)),
                AudioConfigState::Aac(_)
            ),
            "AAC-LC の ASC は解析できること"
        );
        assert_eq!(
            parse_audio_config(AudioCodecKind::Aac, Some(&[0x11])),
            AudioConfigState::Invalid,
            "切り詰められた ASC は Invalid"
        );
        assert_eq!(
            parse_audio_config(AudioCodecKind::Other, Some(&[0x00])),
            AudioConfigState::Invalid,
            "録画対象外の codec の Audio Config は解釈しない"
        );
    }

    /// 音声の期待尺は Opus が 20 ms、AAC-LC が 1024 / sample rate になる
    #[test]
    fn expected_duration_uses_the_aac_lc_frame_length() {
        let setup = |codec: &str, sample_rate: u32| Setup {
            fragmented: false,
            pssh_boxes: Vec::new(),
            video: None,
            audio: Some(audio_setup(codec, sample_rate, 1)),
        };
        let opus = Writer::new(temp_path("opus-duration"), setup("opus", 48_000));
        assert_eq!(
            opus.expected_duration_us(TrackId::Audio),
            20_000,
            "Opus は 20 ms"
        );
        let aac = Writer::new(temp_path("aac-duration"), setup("mp4a.40.2", 48_000));
        assert_eq!(
            aac.expected_duration_us(TrackId::Audio),
            1_024u64 * 1_000_000 / 48_000,
            "AAC-LC は 1024 / sample rate"
        );
        let aac_zero = Writer::new(temp_path("aac-duration-zero"), setup("mp4a.40.2", 0));
        assert_eq!(
            aac_zero.expected_duration_us(TrackId::Audio),
            20_000,
            "sample rate 0 ではゼロ除算せず 20 ms にフォールバックする"
        );
    }

    /// bare `mp4a` は ASC が AAC-LC と解析できた場合だけ entry を作る
    #[test]
    fn build_audio_entry_requires_aac_lc_for_bare_mp4a() {
        let asc = parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
            .expect("テストデータの ASC を解析できること");
        let bare = audio_setup("mp4a", 48_000, 1);
        let error = build_audio_entry(&bare, &AudioConfigState::None)
            .expect_err("ASC が無い bare mp4a は録画しないこと");
        assert!(
            error
                .to_string()
                .contains("no Audio Config (AudioSpecificConfig) for mp4a"),
            "ASC が無い理由を英語で示すこと: {error}"
        );
        let error = build_audio_entry(&bare, &AudioConfigState::Invalid)
            .expect_err("ASC が不正な bare mp4a は録画しないこと");
        assert!(
            error
                .to_string()
                .contains("Audio Config (AudioSpecificConfig) cannot be parsed"),
            "ASC が解析できない理由を英語で示すこと: {error}"
        );
        assert!(
            build_audio_entry(&bare, &AudioConfigState::Aac(asc.clone())).is_ok(),
            "ASC が AAC-LC と解析できた bare mp4a は録画できること"
        );
        let lc = audio_setup("mp4a.40.2", 48_000, 1);
        assert!(
            build_audio_entry(&lc, &AudioConfigState::None).is_ok(),
            "mp4a.40.2 は catalog から ASC を合成できること"
        );
        let error = build_audio_entry(&lc, &AudioConfigState::Invalid)
            .expect_err("mp4a.40.2 でも ASC が不正なら録画しないこと");
        assert!(
            error
                .to_string()
                .contains("Audio Config (AudioSpecificConfig) cannot be parsed"),
            "ASC が解析できない理由を英語で示すこと: {error}"
        );
        let other = audio_setup("mp4a.40.5", 48_000, 1);
        let error = build_audio_entry(&other, &AudioConfigState::Aac(asc))
            .expect_err("AAC-LC 以外の object type は録画しないこと");
        assert!(
            error
                .to_string()
                .contains("unsupported audio codec for MP4 recording: mp4a.40.5"),
            "録画対象外の codec である理由を英語で示すこと: {error}"
        );
        assert!(
            matches!(
                build_audio_entry(&audio_setup("opus", 48_000, 1), &AudioConfigState::Invalid),
                Ok(SampleEntry::Opus(_))
            ),
            "Opus は解析に失敗しても catalog の値で dOps を構築すること"
        );
    }

    /// video のキーフレームが来るまでファイルを作らない
    #[test]
    fn recorder_does_not_create_file_without_video_keyframe() {
        let path = temp_path("no-keyframe");
        {
            let mut writer = Writer::new(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "av01.0.08M.08".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: None,
                },
            );
            // キーフレームでないサンプルは録画を開始しない
            writer.handle_video(VideoSample {
                timestamp: Some(0),
                timescale: Some(90_000),
                keyframe: false,
                config: None,
                data: vec![0x33; 4].into(),
            });
            writer.finish().expect("finalize に成功すること");
        }
        assert!(
            !path.exists(),
            "キーフレームが無ければファイルを作らないこと"
        );
    }

    /// audio のみの録画で到着順が前後しても timestamp 昇順に書き出される
    #[test]
    fn recorder_writes_audio_samples_in_timestamp_order() {
        let path = temp_path("audio-order");
        {
            let mut writer = Writer::new(path.clone(), test_audio_setup());
            // 意図的に到着順を入れ替える (960 -> 0 -> 1920)
            for timestamp in [960u64, 0, 1920] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(48_000),
                    config: AudioConfigState::None,
                    data: vec![0xAA; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 1, "audio トラックのみ");
        assert_eq!(
            samples,
            vec![
                (TrackKind::Audio, 0, 20_000),
                (TrackKind::Audio, 20_000, 20_000),
                (TrackKind::Audio, 40_000, 20_000),
            ],
            "到着順ではなく timestamp 昇順で書き出されること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 遠い未来のサンプルが先着しても duration が膨張しない
    ///
    /// 後続 GOP のキーフレームが中間サンプルより先に到着する状況を模す。
    #[test]
    fn recorder_does_not_inflate_duration_for_far_successor() {
        let path = temp_path("far-successor");
        {
            let mut writer = Writer::new(path.clone(), test_audio_setup());
            // 0 -> 2 秒 -> 20 ms の順で到着する
            for timestamp in [0u64, 2_000_000, 20_000] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(1_000_000),
                    config: AudioConfigState::None,
                    data: vec![0xAA; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (_, samples) = read_samples(&path);
        assert_eq!(
            samples,
            vec![
                (TrackKind::Audio, 0, 20_000),
                (TrackKind::Audio, 20_000, 1_980_000),
                (TrackKind::Audio, 2_000_000, 20_000),
            ],
            "遅れて届いたサンプルでタイムラインが膨張しないこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 同一 timestamp のサンプルを 2 件とも書き出せる
    #[test]
    fn recorder_writes_duplicate_timestamps() {
        let path = temp_path("duplicate-timestamps");
        {
            let mut writer = Writer::new(path.clone(), test_audio_setup());
            for timestamp in [0u64, 0, 960] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(48_000),
                    config: AudioConfigState::None,
                    data: vec![0xAA; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (_, samples) = read_samples(&path);
        assert_eq!(
            samples,
            vec![
                (TrackKind::Audio, 0, 20_000),
                (TrackKind::Audio, 20_000, 20_000),
                (TrackKind::Audio, 40_000, 20_000),
            ],
            "同一 timestamp で停止せず、直前の尺で書き出されること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 書き出し済みの時刻以前に到着したサンプルは破棄される
    #[test]
    fn recorder_discards_samples_written_after_timeline() {
        let path = temp_path("late-arrival");
        {
            let mut writer = Writer::new(path.clone(), test_audio_setup());
            // 0 / 20 ms / 40 ms を順に受け取り、0 と 20 ms を書き出させる
            for timestamp in [0u64, 20_000, 40_000] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(1_000_000),
                    config: AudioConfigState::None,
                    data: vec![0xAA; 4],
                });
            }
            // 20 ms は書き出し済みのため、10 ms のサンプルは昇順を保てず破棄される
            writer.handle_audio(AudioSample {
                timestamp: Some(10_000),
                timescale: Some(1_000_000),
                config: AudioConfigState::None,
                data: vec![0xCC; 4],
            });
            writer.finish().expect("finalize に成功すること");
        }

        let (_, samples) = read_samples(&path);
        assert_eq!(
            samples
                .iter()
                .map(|(_, timestamp, _)| *timestamp)
                .collect::<Vec<_>>(),
            vec![0, 20_000, 40_000],
            "書き出し済みの時刻以前のサンプルは含まれないこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// video のキーフレームを基準に audio の先頭オフセットを加算する
    #[test]
    fn recorder_aligns_tracks_to_the_first_video_keyframe() {
        let path = temp_path("track-offset");
        {
            let mut writer = Writer::new(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "av01.0.08M.08".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: None,
                    }),
                },
            );
            // video のキーフレームより前の audio は録画しない
            writer.handle_audio(AudioSample {
                timestamp: Some(0),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0x00; 4],
            });
            // video のキーフレーム (timescale 90000 の 90000 = 1 秒) が基準になる
            writer.handle_video(VideoSample {
                timestamp: Some(90_000),
                timescale: Some(90_000),
                keyframe: true,
                config: Some(AV1_CONFIG_OBUS.to_vec()),
                data: vec![0x11; 4].into(),
            });
            // 基準の 20 ms 後に始まる audio は先頭にオフセットが加算される
            for timestamp in [48_960u64, 49_920] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(48_000),
                    config: AudioConfigState::None,
                    data: vec![0x22; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 2, "video と audio の 2 トラック");
        let video: Vec<_> = samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Video)
            .collect();
        let audio: Vec<_> = samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .collect();
        assert_eq!(video.len(), 1, "video はキーフレームの 1 サンプル");
        assert_eq!(
            video[0].1, 0,
            "video トラックの先頭サンプルはトラック内の 0 から始まる"
        );
        assert_eq!(video[0].2, 33_333, "最後の video は fps 由来の期待尺");
        assert_eq!(audio.len(), 2, "基準より前の audio は録画されない");
        assert_eq!(
            audio[0].1, 0,
            "audio トラックの先頭もトラック内の 0 から始まる"
        );
        assert_eq!(
            audio[0].2, 40_000,
            "audio の先頭 duration には基準時刻との差 20 ms が加算される"
        );
        assert_eq!(audio[1].1, 40_000, "audio の 2 番目");
        assert_eq!(audio[1].2, 20_000, "最後の audio は直前の duration");
        std::fs::remove_file(&path).ok();
    }

    /// video の sample entry 構築に失敗しても audio の録画は継続する
    #[test]
    fn recorder_isolates_failed_video_entry() {
        let path = temp_path("entry-failure");
        {
            let mut writer = Writer::new(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "avc1.64001E".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: None,
                    }),
                },
            );
            // 不正な avcC (configurationVersion が 2) を持つキーフレーム
            writer.handle_video(VideoSample {
                timestamp: Some(0),
                timescale: Some(90_000),
                keyframe: true,
                config: Some(vec![2, 0x64, 0x00, 0x1E, 0xFF, 0xE1, 0x00]),
                data: vec![0x11; 4].into(),
            });
            for timestamp in [0u64, 960] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(48_000),
                    config: AudioConfigState::None,
                    data: vec![0x22; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 1, "video トラックは作られない");
        assert_eq!(samples.len(), 2, "audio は録画が継続すること");
        assert!(
            samples.iter().all(|(kind, _, _)| *kind == TrackKind::Audio),
            "残るのは audio トラックのみ"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Timescale が混在するトラックでも片方が全滅せず録画される
    ///
    /// LOC-05 §2.3.1.1 は Timescale が無い場合を epoch マイクロ秒と定めるため、
    /// media time のトラックと epoch マイクロ秒のトラックが混在し得る。
    #[test]
    fn recorder_keeps_tracks_with_mixed_time_bases() {
        let path = temp_path("mixed-time-bases");
        {
            let mut writer = Writer::new(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "av01.0.08M.08".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: None,
                    }),
                },
            );
            // video は media time (timescale 90000)、audio は Timescale なし (epoch マイクロ秒)
            writer.handle_video(VideoSample {
                timestamp: Some(90_000),
                timescale: Some(90_000),
                keyframe: true,
                config: Some(AV1_CONFIG_OBUS.to_vec()),
                data: vec![0x11; 4].into(),
            });
            for timestamp in [1_700_000_000_000_000u64, 1_700_000_001_000_000] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: None,
                    config: AudioConfigState::None,
                    data: vec![0x22; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 2, "video と audio の両トラックが残ること");
        assert_eq!(
            samples
                .iter()
                .filter(|(kind, _, _)| *kind == TrackKind::Audio)
                .count(),
            2,
            "audio が全滅しないこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 書き出し済みサンプルの終端と同時刻のサンプルは受理される
    #[test]
    fn recorder_accepts_sample_at_flushed_timeline_end() {
        let path = temp_path("timeline-end");
        {
            let mut writer = Writer::new(path.clone(), test_audio_setup());
            // 0 と 20 ms を順に受け取り、0 を 20 ms で書き出す (終端は 20 ms)
            writer.handle_audio(AudioSample {
                timestamp: Some(0),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xAA; 4],
            });
            writer.handle_audio(AudioSample {
                timestamp: Some(960),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xBB; 4],
            });
            // 書き出し済み終端 (20 ms) と同時刻のサンプルは遅着でも受理される
            writer.handle_audio(AudioSample {
                timestamp: Some(960),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xCC; 4],
            });
            writer.finish().expect("finalize に成功すること");
        }

        let (_, samples) = read_samples(&path);
        assert_eq!(
            samples,
            vec![
                (TrackKind::Audio, 0, 20_000),
                (TrackKind::Audio, 20_000, 20_000),
                (TrackKind::Audio, 40_000, 20_000),
            ],
            "終端と同時刻のサンプルが書き出されること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// video のキーフレーム待ちで破棄した audio の OpusHead が dOps に反映される
    #[test]
    fn recorder_keeps_opus_head_from_dropped_audio() {
        let path = temp_path("opus-head-retained");
        {
            let mut writer = Writer::new(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "av01.0.08M.08".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: None,
                    }),
                },
            );
            // video のキーフレームより前の audio (OpusHead 付き) は破棄されるが、head は保持される
            writer.handle_audio(AudioSample {
                timestamp: Some(0),
                timescale: Some(48_000),
                config: AudioConfigState::Opus(OpusHead {
                    channel_count: 1,
                    pre_skip: 312,
                    input_sample_rate: 48_000,
                    output_gain: 0,
                }),
                data: vec![0xAA; 4],
            });
            writer.handle_video(VideoSample {
                timestamp: Some(0),
                timescale: Some(90_000),
                keyframe: true,
                config: Some(AV1_CONFIG_OBUS.to_vec()),
                data: vec![0x11; 4].into(),
            });
            writer.handle_audio(AudioSample {
                timestamp: Some(960),
                timescale: Some(48_000),
                config: AudioConfigState::None,
                data: vec![0xBB; 4],
            });
            writer.finish().expect("finalize に成功すること");
        }

        let bytes = std::fs::read(&path).expect("MP4 ファイルを読めること");
        let mut demuxer = Mp4FileDemuxer::new();
        while let Some(required) = demuxer.required_input() {
            let position = required.position as usize;
            demuxer.handle_input(Input {
                position: required.position,
                data: &bytes[position..],
            });
        }
        demuxer.tracks().expect("トラック情報を取得できること");
        let mut audio_entry = None;
        while let Some(sample) = demuxer.next_sample().expect("サンプルを読めること") {
            if sample.track.kind == TrackKind::Audio && audio_entry.is_none() {
                audio_entry = sample.sample_entry.cloned();
            }
        }
        let Some(SampleEntry::Opus(opus)) = audio_entry else {
            panic!("audio の Opus sample entry が取得できること");
        };
        assert_eq!(
            opus.dops_box.pre_skip, 312,
            "破棄した audio の OpusHead の Pre-skip が dOps に反映されること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 遅れて始まるトラックのサンプルが offset 込みの境界で誤破棄されない
    #[test]
    fn recorder_keeps_samples_after_late_track_start() {
        let path = temp_path("late-track-start");
        {
            let mut writer = Writer::new(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: "av01.0.08M.08".to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: None,
                    }),
                    audio: Some(AudioSetup {
                        sample_rate: 48_000,
                        channels: 1,
                        codec: "opus".to_string(),
                        sample_entry: None,
                    }),
                },
            );
            // video のキーフレームが録画の基準になる
            writer.handle_video(VideoSample {
                timestamp: Some(0),
                timescale: Some(90_000),
                keyframe: true,
                config: Some(AV1_CONFIG_OBUS.to_vec()),
                data: vec![0x11; 4].into(),
            });
            // audio は 40 ms 遅れて始まり、60 ms / 80 ms と続く (1920 / 2880 / 3840 ticks)
            for timestamp in [1_920u64, 2_880, 3_840] {
                writer.handle_audio(AudioSample {
                    timestamp: Some(timestamp),
                    timescale: Some(48_000),
                    config: AudioConfigState::None,
                    data: vec![0x22; 4],
                });
            }
            writer.finish().expect("finalize に成功すること");
        }

        let (_, samples) = read_samples(&path);
        let audio: Vec<_> = samples
            .iter()
            .filter(|(kind, _, _)| *kind == TrackKind::Audio)
            .collect();
        assert_eq!(
            audio.len(),
            3,
            "遅れて始まるトラックのサンプルが誤って破棄されないこと"
        );
        assert_eq!(
            audio[0].2, 60_000,
            "先頭サンプルだけに基準時刻との差 (40 ms) が加算される"
        );
        assert_eq!(audio[1].2, 20_000, "2 番目以降は差分がそのまま尺になる");
        std::fs::remove_file(&path).ok();
    }

    /// 録画対象サンプルが 1 件も無い場合はファイルを作らない
    #[test]
    fn recorder_does_not_create_file_without_samples() {
        let path = temp_path("no-samples");
        {
            let mut writer = Writer::new(path.clone(), test_audio_setup());
            writer.finish().expect("finalize に成功すること");
        }
        assert!(!path.exists(), "サンプルが無ければファイルを作らないこと");
    }

    /// ファイル作成に失敗した場合はエラーを返す
    #[test]
    fn recorder_reports_file_creation_failure() {
        // 存在しないディレクトリの下を出力先にする
        let path = std::env::temp_dir()
            .join(format!("moq-sub-mp4-{}-missing-dir", std::process::id()))
            .join("out.mp4");
        std::fs::remove_dir_all(path.parent().expect("親ディレクトリが存在すること")).ok();
        let mut writer = Writer::new(path.clone(), test_audio_setup());
        writer.handle_audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 4],
        });
        let result = writer.finish();
        assert!(
            result.is_err(),
            "ファイル作成に失敗したら finalize でエラーを返すこと"
        );
        assert!(!path.exists(), "ファイルは作られないこと");
    }

    /// RecorderSender の clone が生きていても finish が返る
    #[test]
    fn recorder_finishes_while_sender_clone_is_alive() {
        let path = temp_path("finish-with-clone");
        let recorder = Recorder::start(path.clone(), test_audio_setup())
            .expect("ライタースレッドを起動できること");
        let sender = recorder.sender();
        sender.audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: vec![0xAA; 4],
        });
        // sender を drop せずに finish する
        recorder.finish().expect("finalize に成功すること");

        let (track_count, samples) = read_samples(&path);
        assert_eq!(track_count, 1, "audio トラックが確定すること");
        assert_eq!(samples.len(), 1, "サンプルが書き出されること");
        drop(sender);
        std::fs::remove_file(&path).ok();
    }

    /// LOCMAF の video track は CMAF Header の sample entry をそのまま書くこと
    ///
    /// LOCMAF の track は CMAF Header の stsd の sample entry をそのまま使う。LOC の track は
    /// codec に応じて builder で sample entry を組み立てるが、LOCMAF の track ではその経路を
    /// 通らない。
    #[test]
    fn locmaf_video_sample_entries_are_written_as_is() {
        let entries = [
            ("vp8", SampleEntry::Vp08(vp8_entry())),
            ("vp9", vp09_entry()),
        ];
        for (name, entry) in entries {
            let path = temp_path(&format!("locmaf-{name}"));
            let recorder = Recorder::start(
                path.clone(),
                Setup {
                    fragmented: false,
                    pssh_boxes: Vec::new(),
                    video: Some(VideoSetup {
                        codec: name.to_string(),
                        fps: 30.0,
                        width: 640,
                        height: 360,
                        sample_entry: Some(entry.clone()),
                    }),
                    audio: None,
                },
            )
            .expect("ライタースレッドを起動できること");
            recorder.sender().video(VideoSample {
                timestamp: Some(0),
                timescale: Some(1_000_000),
                keyframe: true,
                config: None,
                data: vec![0xAA; 4].into(),
            });
            recorder.finish().expect("finalize に成功すること");
            assert_eq!(
                first_sample_entry(&path),
                entry,
                "CMAF Header の {name} sample entry をそのまま書くこと"
            );
            std::fs::remove_file(&path).ok();
        }
    }

    /// LOCMAF の audio track は AAC の sample entry もそのまま書くこと
    ///
    /// LOCMAF の track は CMAF Header の stsd の sample entry をそのまま使う。LOC の track は
    /// OpusHead / AudioSpecificConfig / catalog の値から builder で組み立てるが、LOCMAF の
    /// track ではその経路を通らない。
    #[test]
    fn locmaf_audio_sample_entries_are_written_as_is() {
        let entry = aac_entry();
        let path = temp_path("locmaf-aac");
        let recorder = Recorder::start(
            path.clone(),
            Setup {
                fragmented: false,
                pssh_boxes: Vec::new(),
                video: None,
                audio: Some(AudioSetup {
                    sample_rate: 48_000,
                    channels: 1,
                    codec: "mp4a".to_string(),
                    sample_entry: Some(entry.clone()),
                }),
            },
        )
        .expect("ライタースレッドを起動できること");
        recorder.sender().audio(AudioSample {
            timestamp: Some(0),
            timescale: Some(1_000_000),
            config: AudioConfigState::None,
            data: vec![0xBB; 4],
        });
        recorder.finish().expect("finalize に成功すること");
        assert_eq!(
            first_sample_entry(&path),
            entry,
            "CMAF Header の AAC sample entry をそのまま書くこと"
        );
        std::fs::remove_file(&path).ok();
    }
}

#[cfg(test)]
mod fragmented_writer_tests {
    use std::path::PathBuf;

    use shiguredo_mp4::TrackKind;
    use shiguredo_mp4::boxes::{PsshBox, SampleEncryptionInfo, SampleEntry};

    use super::*;
    use crate::locmaf::test_support::{
        SAMPLE_DURATION, TEST_KID, TIMESCALE, WIDEVINE_SYSTEM_ID, opus_sample_entry,
        protected_opus_sample_entry, protected_vp8_sample_entry, read_fmp4_file, subsample,
        tenc_box, test_pssh,
    };

    /// テストで使う音声の timescale (48 kHz)
    const AUDIO_TIMESCALE: u32 = 48_000;
    /// テストで使う音声の 1 sample の尺 (20 ms)
    const AUDIO_DURATION: u32 = 960;

    /// テストごとに一意な出力パスを作る
    fn output_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "moq-sub-fragmented-{name}-{}.mp4",
            std::process::id()
        ))
    }

    /// per-sample IV と sub-sample map を持つ sample を作る
    fn encrypted_sample(
        timestamp: u64,
        duration: u32,
        data: &[u8],
        iv: Vec<u8>,
        subsamples: Vec<shiguredo_mp4::boxes::Subsample>,
    ) -> FragmentedSample {
        FragmentedSample {
            timestamp,
            duration,
            keyframe: true,
            data: data.to_vec().into(),
            encryption_info: Some(SampleEncryptionInfo {
                iv,
                subsamples,
                kid: None,
                constant_iv: None,
            }),
        }
    }

    /// 保護された映像トラックのセットアップを作る
    fn protected_video_setup(pssh_boxes: Vec<PsshBox>) -> Setup {
        Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            audio: None,
            fragmented: true,
            pssh_boxes,
        }
    }

    /// 保護された録画が CENC のメタデータと pssh を書き出すこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13: 保護された track は per-sample の `senc` / `saiz` /
    /// `saio` を moof に持ち、`tenc` と `pssh` は init segment に入る。
    #[test]
    fn fragmented_recording_writes_cenc_metadata_and_pssh() {
        let path = output_path("cenc");
        std::fs::remove_file(&path).ok();
        let pssh = test_pssh(WIDEVINE_SYSTEM_ID, b"widevine");
        let recorder = Recorder::start(path.clone(), protected_video_setup(vec![pssh.clone()]))
            .expect("録画を開始できること");
        let sender = recorder.sender();
        assert!(sender.is_fragmented(), "fragmented MP4 で書くこと");
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![encrypted_sample(
                0,
                SAMPLE_DURATION,
                b"keyframe",
                vec![1; 8],
                vec![subsample(2, 6)],
            )],
        );
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![encrypted_sample(
                u64::from(SAMPLE_DURATION),
                SAMPLE_DURATION,
                b"delta",
                vec![2; 8],
                vec![subsample(1, 4)],
            )],
        );
        recorder.finish().expect("録画を確定できること");

        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Video],
            "映像だけを書くこと"
        );
        assert_eq!(
            recorded.pssh_boxes,
            vec![pssh],
            "init segment に CMAF Header の pssh を引き継ぐこと"
        );
        assert_eq!(recorded.samples.len(), 2, "2 sample を書くこと");
        assert_eq!(
            recorded.samples[0].timestamp, 0,
            "ソースの DTS をそのまま書くこと"
        );
        assert_eq!(
            recorded.samples[1].timestamp,
            u64::from(SAMPLE_DURATION),
            "2 つ目の DTS を duration の累積で書くこと"
        );
        assert_eq!(recorded.samples[0].data, b"keyframe");
        assert_eq!(recorded.samples[1].data, b"delta");
        assert_eq!(
            recorded.samples[0].encryption_info,
            Some(SampleEncryptionInfo {
                iv: vec![1; 8],
                subsamples: vec![subsample(2, 6)],
                kid: None,
                constant_iv: None,
            }),
            "per-sample の IV と sub-sample map を読み戻せること"
        );
        assert_eq!(
            recorded.samples[1].encryption_info,
            Some(SampleEncryptionInfo {
                iv: vec![2; 8],
                subsamples: vec![subsample(1, 4)],
                kid: None,
                constant_iv: None,
            }),
            "2 つ目の sample の暗号化情報も読み戻せること"
        );
        // sample entry は最初の sample にだけ載る
        let entry = recorded.samples[0]
            .sample_entry
            .as_ref()
            .expect("最初の sample は CMAF Header の sample entry を持つこと");
        let SampleEntry::Encv(encv_box) = entry else {
            panic!("保護された映像の sample entry は encv であること: {entry:?}");
        };
        let tenc = encv_box
            .sinf_box
            .schi_box
            .as_ref()
            .and_then(|schi_box| schi_box.tenc_box.as_ref())
            .expect("tenc を持つこと");
        assert_eq!(tenc.default_is_protected, 1, "保護された track であること");
        assert_eq!(tenc.default_kid, TEST_KID, "KID が入力と同じであること");
        assert!(
            recorded.samples[1].sample_entry.is_none(),
            "2 つ目以降の sample は sample entry を持たないこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 録画する全 track の最初の chunk が揃うまでファイルを作らないこと
    ///
    /// fragmented MP4 の init segment は全 track の sample entry が揃ってから書く。
    #[test]
    fn fragmented_recording_waits_for_every_first_chunk() {
        let path = output_path("waiting");
        std::fs::remove_file(&path).ok();
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: Some(protected_opus_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        // 音声の最初の chunk だけを送り、映像の最初の chunk を送らない
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![encrypted_sample(
                0,
                AUDIO_DURATION,
                b"audio",
                vec![3; 8],
                Vec::new(),
            )],
        );
        recorder.finish().expect("録画を確定できること");
        assert!(
            !path.exists(),
            "全 track の最初の chunk が揃うまでファイルを作らないこと"
        );
    }

    /// 最初の chunk が届かないまま上限に達したら録画を失敗させること
    ///
    /// 全 track の最初の chunk が揃うまでファイルを書かない設計のため、揃わないまま
    /// 保持し続けるとメモリを消費し尽くす。上限に達したら、欠落した track を持つ録画を
    /// 黙って作らずに失敗させる。
    #[test]
    fn fragmented_recording_fails_when_a_first_chunk_never_arrives() {
        let path = output_path("pending-cap");
        std::fs::remove_file(&path).ok();
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: Some(protected_opus_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        // 映像だけを上限を超えて送り、音声の最初の chunk を送らない
        for index in 0..=super::MAX_PENDING_CHUNKS {
            sender.fragmented_chunk(
                TrackId::Video,
                90_000,
                vec![encrypted_sample(
                    3_000 * u64::from(index as u32),
                    3_000,
                    b"video",
                    vec![1; 8],
                    Vec::new(),
                )],
            );
        }
        assert!(
            recorder.finish().is_err(),
            "最初の chunk が揃わないまま上限に達したら録画を失敗させること"
        );
        assert!(
            !path.exists(),
            "欠落した track を持つ録画ファイルを作らないこと"
        );
    }

    /// 遅れて始まる track の最初の sample の尺に開始の差を加えること
    ///
    /// 既存の `Mp4FileMuxer` 経路と同じ規則で A/V の開始時刻を揃える。`Fmp4SegmentMuxer` は
    /// tfdt を 0 から始めるため、最初の sample の duration を差の分だけ伸ばして相対時刻を
    /// 保つ。
    #[test]
    fn fragmented_recording_aligns_the_first_duration_of_a_late_track() {
        let path = output_path("align");
        std::fs::remove_file(&path).ok();
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: Some(protected_opus_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        // 音声は 0 から、映像は 1 秒 (90 kHz の 90,000) から始まる
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![encrypted_sample(
                0,
                AUDIO_DURATION,
                b"audio",
                vec![3; 8],
                Vec::new(),
            )],
        );
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![encrypted_sample(
                u64::from(TIMESCALE),
                SAMPLE_DURATION,
                b"video",
                vec![4; 8],
                Vec::new(),
            )],
        );
        recorder.finish().expect("録画を確定できること");

        let recorded = read_fmp4_file(&path);
        let audio = recorded
            .samples
            .iter()
            .find(|sample| sample.kind == TrackKind::Audio)
            .expect("音声の sample を読めること");
        let video = recorded
            .samples
            .iter()
            .find(|sample| sample.kind == TrackKind::Video)
            .expect("映像の sample を読めること");
        assert_eq!(
            audio.duration, AUDIO_DURATION,
            "基準時刻の音声は尺を変えないこと"
        );
        assert_eq!(
            video.duration,
            SAMPLE_DURATION + TIMESCALE,
            "1 秒遅れて始まる映像の最初の尺に開始の差を加えること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 最初の chunk が届く前に放棄した映像を録画対象から外すこと
    ///
    /// 0 でない composition time offset を持つ track は録画しない。映像の最初の chunk が
    /// 届かない間は音声を保持し、放棄されたら音声だけで録画を始める。
    #[test]
    fn fragmented_recording_drops_an_abandoned_video_track() {
        let path = output_path("abandon");
        std::fs::remove_file(&path).ok();
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: Some(protected_opus_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![encrypted_sample(
                0,
                AUDIO_DURATION,
                b"audio",
                vec![5; 8],
                Vec::new(),
            )],
        );
        sender.abandon_video();
        recorder.finish().expect("録画を確定できること");

        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.tracks,
            vec![TrackKind::Audio],
            "放棄した映像を録画対象から外すこと"
        );
        assert_eq!(recorded.samples.len(), 1, "音声だけを書くこと");
        assert_eq!(recorded.samples[0].data, b"audio");
        std::fs::remove_file(&path).ok();
    }

    /// cbcs の constant IV と full-sample 暗号化を fragmented MP4 に書くこと
    ///
    /// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は per-sample IV を持たず、constant IV と
    /// パターンを tenc に持つ。sub-sample map が無い sample は暗号化情報の全フィールドが空に
    /// なり、読み戻しても同じ値になる。
    #[test]
    fn fragmented_recording_writes_cbcs_constant_iv_without_subsamples() {
        let path = output_path("cbcs-full");
        std::fs::remove_file(&path).ok();
        let constant_iv = vec![0x55; 16];
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cbcs",
                    tenc_box(0, Some(constant_iv.clone()), Some((1, 9))),
                )),
            }),
            audio: None,
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: SAMPLE_DURATION,
                keyframe: true,
                data: b"keyframe".to_vec().into(),
                encryption_info: Some(SampleEncryptionInfo {
                    iv: Vec::new(),
                    subsamples: Vec::new(),
                    kid: None,
                    constant_iv: None,
                }),
            }],
        );
        recorder.finish().expect("録画を確定できること");

        let recorded = read_fmp4_file(&path);
        assert_eq!(recorded.samples.len(), 1, "1 sample を書くこと");
        assert_eq!(
            recorded.samples[0].encryption_info,
            Some(SampleEncryptionInfo {
                iv: Vec::new(),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }),
            "補助情報の無い sample は全フィールドが空の暗号化情報として読み戻すこと"
        );
        let entry = recorded.samples[0]
            .sample_entry
            .as_ref()
            .expect("最初の sample は sample entry を持つこと");
        let SampleEntry::Encv(encv_box) = entry else {
            panic!("保護された映像の sample entry は encv であること: {entry:?}");
        };
        let tenc = encv_box
            .sinf_box
            .schi_box
            .as_ref()
            .and_then(|schi_box| schi_box.tenc_box.as_ref())
            .expect("tenc を持つこと");
        assert_eq!(
            tenc.default_per_sample_iv_size, 0,
            "constant IV の track は per-sample IV を持たないこと"
        );
        assert_eq!(
            tenc.default_constant_iv.as_deref(),
            Some(constant_iv.as_slice()),
            "constant IV を引き継ぐこと"
        );
        assert_eq!(
            tenc.default_crypt_byte_block.map(|value| value.get()),
            Some(1),
            "パターン値を引き継ぐこと"
        );
        assert_eq!(
            tenc.default_skip_byte_block.map(|value| value.get()),
            Some(9),
            "パターン値を引き継ぐこと"
        );
        std::fs::remove_file(&path).ok();
    }

    /// cbcs の constant IV と sub-sample map を fragmented MP4 に書くこと
    ///
    /// draft-einarsson-moq-locmaf-02 §15.8: per-sample IV が無く sub-sample map がある場合も
    /// `senc` / `saiz` / `saio` を書き、読み戻した暗号化情報に sub-sample map が残る。
    #[test]
    fn fragmented_recording_writes_cbcs_subsamples() {
        let path = output_path("cbcs-subsamples");
        std::fs::remove_file(&path).ok();
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cbcs",
                    tenc_box(0, Some(vec![0x66; 16]), Some((1, 9))),
                )),
            }),
            audio: None,
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: SAMPLE_DURATION,
                keyframe: true,
                data: b"keyframe".to_vec().into(),
                encryption_info: Some(SampleEncryptionInfo {
                    iv: Vec::new(),
                    subsamples: vec![subsample(2, 6)],
                    kid: None,
                    constant_iv: None,
                }),
            }],
        );
        recorder.finish().expect("録画を確定できること");

        let recorded = read_fmp4_file(&path);
        assert_eq!(
            recorded.samples[0].encryption_info,
            Some(SampleEncryptionInfo {
                iv: Vec::new(),
                subsamples: vec![subsample(2, 6)],
                kid: None,
                constant_iv: None,
            }),
            "sub-sample map が入力と同じであること"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 保護されていない track を保護された track と一緒に fragmented MP4 で書くこと
    ///
    /// 保護の有無で録画対象を変えない。保護されていない track の sample は
    /// `encryption_info` を持たないまま書く。
    #[test]
    fn fragmented_recording_mixes_protected_and_clear_tracks() {
        let path = output_path("mixed");
        std::fs::remove_file(&path).ok();
        let setup = Setup {
            video: Some(VideoSetup {
                codec: "vp8".to_string(),
                fps: 30.0,
                width: 640,
                height: 360,
                sample_entry: Some(protected_vp8_sample_entry(
                    *b"cenc",
                    tenc_box(8, None, None),
                )),
            }),
            audio: Some(AudioSetup {
                sample_rate: 48_000,
                channels: 1,
                codec: "opus".to_string(),
                sample_entry: Some(opus_sample_entry()),
            }),
            fragmented: true,
            pssh_boxes: Vec::new(),
        };
        let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
        let sender = recorder.sender();
        sender.fragmented_chunk(
            TrackId::Video,
            TIMESCALE,
            vec![encrypted_sample(
                0,
                SAMPLE_DURATION,
                b"video",
                vec![6; 8],
                Vec::new(),
            )],
        );
        sender.fragmented_chunk(
            TrackId::Audio,
            AUDIO_TIMESCALE,
            vec![FragmentedSample {
                timestamp: 0,
                duration: AUDIO_DURATION,
                keyframe: true,
                data: b"audio".to_vec().into(),
                encryption_info: None,
            }],
        );
        recorder.finish().expect("録画を確定できること");

        let recorded = read_fmp4_file(&path);
        assert_eq!(recorded.tracks.len(), 2, "映像と音声の 2 track を書くこと");
        let video = recorded
            .samples
            .iter()
            .find(|sample| sample.kind == TrackKind::Video)
            .expect("映像の sample を読めること");
        let audio = recorded
            .samples
            .iter()
            .find(|sample| sample.kind == TrackKind::Audio)
            .expect("音声の sample を読めること");
        assert!(
            video.encryption_info.is_some(),
            "保護された映像は暗号化情報を持つこと"
        );
        assert!(
            audio.encryption_info.is_none(),
            "保護されていない音声は暗号化情報を持たないこと"
        );
        assert_eq!(audio.data, b"audio");
        let entry = audio
            .sample_entry
            .as_ref()
            .expect("音声の sample entry を持つこと");
        assert!(
            matches!(entry, SampleEntry::Opus(_)),
            "音声は CMAF Header の平文 sample entry を使うこと"
        );
        std::fs::remove_file(&path).ok();
    }
}
