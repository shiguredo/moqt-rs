//! publisher の全体パイプライン
//!
//! カメラ/マイクキャプチャ → 映像/音声エンコード → MOQT 送信の流れを、
//! sans-I/O な `shiguredo_moqt::session::core::Session` を駆動する
//! [`tokio_moq::moqt_client::MoqtClient`] と結線する。
//!
//! # サブモジュール構成
//!
//! - `common`: 全体で共有する Track Properties と診断
//! - `catalog`: MSF カタログの状態・構築・送信・送り直し
//! - `cmaf`: CMAF / LOCMAF 入力の保持・暗号化・配信
//! - `session`: publisher session の接続・PUBLISH・終了処理
//! - `setup`: 起動時の入力・エンコーダ・接続・ループ状態の構築
//! - `video`: 映像入力のエンコードと MOQT 送信
//! - `audio`: 音声入力のエンコードと MOQT 送信
//! - `timing`: キャプチャ時刻の換算・残差・時間軸
//! - `events`: main ループのイベント処理とデータストリーム reset
//! - `migration`: GOAWAY による session 移行
//! - `request_migration`: GOAWAY による request 単位移行 (side session)
//! - `peer`: 受信 SUBSCRIBE / SUBSCRIBE_TRACKS の購読状態と peer 要求への応答
//! - `fetch`: FETCH と fill fetch stream への応答
//! - `errors`: エラー分類とログ出力
//! - `tests`: 単体テストと統合テスト

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use shiguredo_audio_device::AudioFrameOwned;
use shiguredo_moqt::fetch_cache::{FetchPlan, FetchResponseEntry, MediaCache};
use shiguredo_moqt::moqt_uri::{ServerUrl, same_session_url};
use shiguredo_moqt::{
    audio_clock::{AudioTimestampClock, AudioTimestampOffsetStats},
    error::{
        REQUEST_DOES_NOT_EXIST, REQUEST_INVALID_FILTER, REQUEST_INVALID_RANGE,
        REQUEST_NOT_SUPPORTED,
    },
    loc::LocProperties,
    locmaf::{
        LocmafCenc, LocmafChunk, LocmafError, LocmafGroupState, LocmafObject, LocmafTencDefaults,
        LocmafTrackDefaults, LocmafTrexDefaults,
    },
    media_clock::WallClockMapper,
    message::ControlMessage,
    message::Fetch,
    message::common::Location,
    message::common::TrackNamespace,
    message_parameter::{
        LocationFilter, LocationFilterContext, MessageParameter, MessageParameterValue,
        MessageParameters, PARAM_SUBSCRIBE_TRACKS_ID,
    },
    msf::CMSF_SAP_TYPE_EVENT_TYPE,
    msf::CmsfContentProtection,
    msf::CmsfSapTypeRecord,
    msf::MSF_CATALOG_TRACK_NAME,
    msf::MsfCatalogDocument,
    msf::MsfCompression,
    msf::MsfDependency,
    msf::MsfEventTimeline,
    msf::MsfPackaging,
    msf::MsfTrack,
    msf::StreamMapping,
    msf::encode_event_timeline,
    msf::serialize_catalog_namespace,
    name::serialize_namespace,
    session::types::DataStreamId,
    session::types::SessionEvent,
    stream::encoder::FetchObjectInput,
    stream::subgroup::SubgroupIdMode,
    track_properties::{
        PROP_DYNAMIC_GROUPS, PROP_MAX_CACHE_DURATION, TrackProperties, TrackProperty,
        TrackPropertyValue,
    },
};
// テストのフィクスチャ (URL のパース) だけで使う
use moq_cenc::cenc::{self, SampleEncryption, TrackEncryption};
use moq_cenc::key::ClearKey;
use moq_cenc::nal::{self, NalCodec};
#[cfg(test)]
use shiguredo_moqt::moqt_uri::parse_url;
#[cfg(test)]
use shiguredo_moqt::msf::catalog_builder::build_catalog_json;
use shiguredo_moqt::msf::catalog_builder::{
    AudioTrackParams, CATALOG_PUBLISHER_PRIORITY, CatalogEmsgParams, CatalogSyncParams,
    EventTimelineTrackParams, VideoTrackParams, build_catalog_json_with_emsg,
    build_catalog_json_with_event_timelines_and_emsg,
};
use shiguredo_moqt::msf::group::{
    GopTracker, accepts_new_group_request, catalog_max_duration_ms, keyframe_interval_frames,
};
use shiguredo_mp4::boxes::{PsshBox, SampleEncryptionInfo, SampleEntry, Subsample};
use shiguredo_video_device::VideoFrameOwned;
use tokio::sync::{mpsc, oneshot, watch};

use crate::audio_capture;
use crate::capture;
use crate::cli::{Config, DrmSystem, Packaging, VideoCodec};
use crate::cmaf::{CmafAudioReader, CmafVideoReader, LocmafInput};
use crate::cmaf_packaging::{self, CMAF_TRACK_ID, ChunkWriter};
use crate::datagram_writer::DatagramWriter;
use crate::drm::{self, DrmOptions};
use crate::locmaf_packaging::{self, LocmafWriter};
use shiguredo_moqt::playout::publish_catch_up::{
    AudioPublishCatchUp, AudioPublishCatchUpChunk, AudioPublishCatchUpFrame,
    AudioPublishCatchUpSendComplete, AudioPublishCatchUpSendStart, AudioPublishCatchUpStats,
};
use shiguredo_moqt::playout::splice_fade::{AudioSpliceEdge, fade_splice_edge_i16};

use crate::encoder::audio::AudioEncoder;
use crate::encoder::{self, EncodedFrame};
use crate::error::{Error, Result};
use crate::fake_audio_capture;
use crate::fake_capture;
use crate::group_id;
use crate::mp4;
use crate::stream_writer::SubgroupWriter;
use tokio_moq::error::TransportError;
use tokio_moq::error::TransportErrorKind;
use tokio_moq::error::log_failure;
use tokio_moq::error::session_error_code;
use tokio_moq::moqt_client::{
    ClientEvent, DataPlaneHandle, FetchResponseWriter, IncomingRequest, MoqtClient,
    ObjectFilterOutcome,
};
use tokio_moq::transport::{self, StreamHandle};
use tokio_moq::webtransport::WtSessionState;
use tokio_moq::{
    ConnectParams, MigrationDeadline, MigrationLimiter, MigrationScope, RetryPolicy, Transport,
    connect_with_retry,
};

// 責務ごとのサブモジュール。各サブモジュールは `use super::*;` でパイプライン内の項目を
// 参照し、ルートは各モジュールの項目をグロブインポートで束ねる。項目名は分割前と同じく
// 一意であり、サブモジュール間で共有する。
mod audio;
mod catalog;
mod cmaf;
mod common;
mod errors;
mod events;
mod fetch;
mod migration;
mod peer;
mod request_migration;
mod sap_timeline;
mod session;
mod setup;
mod timing;
mod video;

use audio::*;
use catalog::*;
use cmaf::*;
use common::*;
use errors::*;
use events::*;
use fetch::*;
use migration::*;
use peer::*;
use request_migration::*;
use sap_timeline::*;
use session::*;
use setup::*;
use timing::*;
use video::*;

#[cfg(test)]
mod locmaf_tests;
#[cfg(test)]
mod tests;

/// パイプラインへ渡す映像入力
///
/// カメラ / 疑似キャプチャは生フレームを渡し、MP4 パススルーはエンコード済みサンプルを、
/// MP4 再エンコードは入力のメディア時刻付きの生フレームを渡す。
pub(crate) enum VideoInput {
    /// キャプチャした生フレーム (エンコード前)
    Raw(VideoFrameOwned),
    /// エンコード済みサンプル (MP4 パススルー)
    Encoded(EncodedFrame),
    /// デコード済みの生フレーム (MP4 再エンコード)
    Reencode {
        /// 生フレーム
        frame: VideoFrameOwned,
        /// 入力トラックの timescale 単位のタイムスタンプ (PTS)
        timestamp: u64,
    },
    /// CMAF chunk (LOCMAF packaging)
    ///
    /// 入力の fMP4 を LOCMAF の Object として送る。エンコーダは通さない。
    Locmaf(LocmafInput),
}

/// パイプラインへ渡す音声入力
///
/// カメラ / 疑似キャプチャは生フレームを渡し、MP4 再エンコードは入力のメディア時刻付きの
/// PCM フレームを渡す。
pub(crate) enum AudioInput {
    /// キャプチャした音声フレーム
    Raw(AudioFrameOwned),
    /// デコード済みの PCM フレーム (MP4 再エンコード)
    Reencode {
        /// PCM フレーム
        frame: AudioFrameOwned,
        /// 入力トラックの timescale 単位のタイムスタンプ
        timestamp: u64,
    },
    /// CMAF chunk (LOCMAF packaging)
    ///
    /// 入力の fMP4 を LOCMAF の Object として送る。音声エンコーダを通さず、LOC property も
    /// 載せない。
    Locmaf(LocmafInput),
}

/// 動的 Track の Object 配送方式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackDelivery {
    /// Subgroup stream で送る
    Subgroup,
    /// Object Datagram で送る
    Datagram,
}

/// アプリが供給する動的 Track の Object
pub struct TrackObject {
    /// Group ID
    pub group_id: u64,
    /// Object ID
    pub object_id: u64,
    /// Object の payload
    pub payload: Vec<u8>,
    /// Object Properties
    pub properties: LocProperties,
}

/// 接続中に追加する Track の指定
pub struct TrackSpec {
    /// Track Name
    pub track_name: Vec<u8>,
    /// PUBLISH に載せる Track Properties
    pub track_properties: TrackProperties,
    /// catalog に載せる Track 定義
    pub msf_track: MsfTrack,
    /// Object の配送方式
    pub delivery: TrackDelivery,
    /// アプリが供給する Object の受信口
    pub objects: tokio::sync::mpsc::Receiver<TrackObject>,
}

/// パイプラインへ送る Track 制御コマンド
pub enum TrackCommand {
    /// Track を追加する
    Add(Box<TrackSpec>),
    /// 動的 Track を終了する (Track Name)
    End(Vec<u8>),
}

/// セッション内の Track Alias を採番する allocator
///
/// 固定 Track の alias (0〜3) の次から採番し、解放された alias を再利用する。
/// 動的 Track の PUBLISH、受信 SUBSCRIBE の SUBSCRIBE_OK、SUBSCRIBE_TRACKS 由来の
/// PUBLISH で 1 つを共有し、同時に存在する異なる Track で alias が重複しないようにする
/// (draft-ietf-moq-transport-23 §3.1.3 (Track Alias))。
pub(super) struct TrackAliasAllocator {
    /// まだ一度も使っていない次の alias
    next: u64,
    /// 解放されて再利用を待つ alias
    released: Vec<u64>,
}

impl TrackAliasAllocator {
    /// 指定した alias から採番を始める allocator を作る
    pub(super) fn new(next: u64) -> Self {
        Self {
            next,
            released: Vec::new(),
        }
    }

    /// 未使用の alias を 1 つ採番する
    pub(super) fn allocate(&mut self) -> u64 {
        if let Some(alias) = self.released.pop() {
            return alias;
        }
        let alias = self.next;
        self.next = alias
            .checked_add(1)
            .expect("track alias counter overflowed");
        alias
    }

    /// 使わなくなった alias を再利用できるようにする
    ///
    /// 呼び出し側は、その alias を使っていた購読がセッションから終端済みであることを
    /// 確認してから呼ぶこと。二重解放は同じ alias を重複して保持しないよう無視する。
    pub(super) fn release(&mut self, alias: u64) {
        if !self.released.contains(&alias) {
            self.released.push(alias);
        }
    }
}

/// カタログトラックの Track Alias
const CATALOG_TRACK_ALIAS: u64 = 0;

/// 映像トラックの Track Alias
const VIDEO_TRACK_ALIAS: u64 = 1;

/// 音声トラックの Track Alias
const AUDIO_TRACK_ALIAS: u64 = 2;

/// SAP Type timeline トラックの Track Alias
const SAP_TIMELINE_TRACK_ALIAS: u64 = 3;

/// デフォルトの Publisher Priority
const DEFAULT_PUBLISHER_PRIORITY: u8 = 128;

/// PUBLISH_DONE の Status Code: GOING_AWAY (draft-ietf-moq-transport-23 §16.12.3 (PUBLISH_DONE Codes))
/// シャットダウン時は GOAWAY 送出に先立ち各 subscription を GOING_AWAY で終了する。
const PUBLISH_DONE_GOING_AWAY: u64 = 0x4;

/// PUBLISH_DONE の Status Code: TRACK_ENDED (draft-ietf-moq-transport-23 §16.12.3 (PUBLISH_DONE Codes))
const PUBLISH_DONE_TRACK_ENDED: u64 = 0x2;

/// 音声サンプリングレート (Hz)
const AUDIO_SAMPLE_RATE: u32 = 48_000;

/// 音声チャンネル数 (mono)
const AUDIO_CHANNELS: u8 = 1;

/// MSF channelConfig (mono)
///
/// draft-ietf-moq-msf-02 §5.2.30 (Channel configuration) では string 表現。一次資料の例では "2" を使用。
const AUDIO_CHANNEL_CONFIG: &str = "1";

/// 音声トラック名
pub(crate) const AUDIO_TRACK_NAME: &str = "audio";

/// SAP Type timeline トラック名
pub(crate) const SAP_TIMELINE_TRACK_NAME: &str = "sap-timeline";

/// カタログのレンダーグループ
///
/// 音声と映像を同時に再生させるため、両トラックに同じ値を載せる
/// (draft-ietf-moq-msf-02 §5.2.12 (Render group))。
const CATALOG_RENDER_GROUP: u64 = 1;

/// カタログを送り直す間隔
///
/// draft-ietf-moq-msf-02 §5 (Catalog) は、配信網の cache から落ちうる時間が過ぎたときに
/// カタログを publish し直すことを SHOULD とする。後から購読を始めた相手は relay の cache に
/// 残っているカタログを FETCH で取得するため、cache から落ちる前に新しい Group で送り直す。
/// relay の cache が既定で保持する時間 (10 分程度) より十分短く、かつ送り直しの負荷が
/// 問題にならない 30 秒にする。
const CATALOG_REPUBLISH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// 音声の配信の遅れの内訳をログへ出す間隔 (ミリ秒)
const AUDIO_STATS_INTERVAL_MS: u64 = 10_000;

/// 制御メッセージの応答を待つ上限 (ミリ秒)
///
/// draft-ietf-moq-transport-23 §9 (Control Messages): PUBLISH などの制御メッセージを送った
/// 後、peer の応答をこの時間待つ。応答を返さない peer に移行処理が引きずられないよう、
/// 移行先の session にも同じ値を設定する。
const CONTROL_MESSAGE_TIMEOUT_MS: u64 = 30_000;

/// data stream の進捗を待つ上限 (ミリ秒)
///
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の DATA_STREAM_TIMEOUT に
/// 対応する。subgroup stream の書き込みが止まったままにならないよう設定する。
const DATA_STREAM_TIMEOUT_MS: u64 = 30_000;

/// GOAWAY による移行を制限する時間窓
///
/// 移行先がまた GOAWAY を返す構成では、移行を無制限に繰り返すと再接続ストームになる。
/// この時間窓の中で [`MAX_MIGRATIONS_PER_WINDOW`] 回を超える移行を拒否する。
const MIGRATION_LIMIT_WINDOW: Duration = Duration::from_secs(600);

/// 時間窓内で許す移行回数
const MAX_MIGRATIONS_PER_WINDOW: usize = 5;

/// URL ごとの side session タスクから main ループへ送るイベントのチャネル容量
///
/// side session の session イベントは 1 本の session から順に届き、Object の送信経路のように
/// まとめて届くことはない。詰まった場合は side session の受信を止めて main ループの処理を
/// 待つため、小さな容量で十分である。
const REQUEST_MIGRATION_EVENT_CHANNEL_SIZE: usize = 32;

/// URL ごとに共有する side session へ送るコマンドのチャネル容量
///
/// 移行できる track は映像 / 音声 / SAP Type timeline / カタログの 4 本だけであり、
/// 同時に溜まるコマンドもその本数に収まる。session の確立中に 2 本目以降のコマンドが
/// 届いても捨てないよう、全 track 分を格納できる容量にする。
const REQUEST_MIGRATION_COMMAND_CHANNEL_SIZE: usize = 5;

/// 移行の PUBLISH 失敗後に接続からやり直すときの初回待ち時間
const MIGRATION_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(100);

/// 移行の PUBLISH 失敗後に接続からやり直すときの待ち時間の上限
const MIGRATION_RETRY_MAX_DELAY: Duration = Duration::from_secs(1);

/// moq-pub のデータループが使う状態
struct PublisherPipelineState<'a> {
    task_monitor: &'a mut tokio_metrics::TaskMonitor,
    shutdown_monitor: &'a mut tokio_utils::ShutdownMonitor,
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    video_encoder: &'a mut Option<encoder::VideoEncoder>,
    video_timescale: &'a mut Option<u64>,
    reencode_video_timescale: &'a mut Option<u64>,
    audio_encoder: &'a mut Option<AudioEncoder>,
    audio_publish_catch_up: &'a mut AudioPublishCatchUp,
    audio_catch_up_logged_dropped_frames: &'a mut u64,
    audio_samples_per_frame: &'a mut Option<usize>,
    audio_timescale: &'a mut Option<u64>,
    audio_config: &'a mut Option<Vec<u8>>,
    handle: &'a mut StreamHandle,
    /// カタログの公開状態と組み立て入力
    catalog: &'a mut CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    cmaf: &'a mut Option<CmafPublishState>,
    video_input_rx: &'a mut tokio::sync::mpsc::Receiver<VideoInput>,
    audio_input_rx: &'a mut tokio::sync::mpsc::Receiver<AudioInput>,
    start: &'a mut Instant,
    video_group_id: &'a mut u64,
    started_video_group_id: &'a mut Option<u64>,
    audio_group_id: &'a mut u64,
    audio_frame_count: &'a mut u64,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    locmaf_group_state: &'a mut Option<LocmafGroupState>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    /// 開いている SAP Type timeline の Subgroup writer
    current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
    /// SAP Type timeline の record 履歴
    sap_timeline_records: &'a mut SapTimelineRecords,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    locmaf_audio_grouping: &'a mut LocmafAudioGrouping,
    video_object_id: &'a mut u64,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    subscribe_tracks_state: &'a mut SubscribeTracksState,
    track_aliases: &'a mut TrackAliasAllocator,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    audio_pcm_buf: &'a mut Vec<i16>,
    audio_fade_pending: &'a mut Option<(Vec<i16>, u64)>,
    audio_fade_next_head: &'a mut bool,
    video_clock: &'a mut WallClockMapper,
    audio_clock: &'a mut AudioTimestampClock,
    capture_residuals: &'a mut CaptureClockResiduals,
    audio_timeline: &'a mut AudioCaptureTimeline,
    pending_video_timestamps: &'a mut VecDeque<u64>,
    audio_stats_logged_ms: &'a mut u64,
    media_cache: &'a mut MediaCache,
    tick_interval: &'a mut tokio::time::Interval,
    catalog_republish_interval: &'a mut tokio::time::Interval,
    migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    request_migration_tx: &'a mut tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    request_migration_rx: &'a mut tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    migrating_tracks: &'a mut Vec<PublishTrack>,
    video_publish_target: &'a mut Option<PublishTarget>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    sap_timeline_publish_target: &'a mut Option<PublishTarget>,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    old_session_closers: &'a mut Vec<tokio::task::JoinHandle<()>>,
    migration_limiter: &'a mut MigrationLimiter,
    wt_session_state_rx: &'a mut Option<tokio::sync::watch::Receiver<WtSessionState>>,
    catalog_request_id: &'a mut u64,
    namespace_request_id: &'a mut Option<u64>,
    audio_request_id: &'a mut Option<u64>,
    video_request_id: &'a mut Option<u64>,
    sap_timeline_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    audio_config_sent: &'a mut bool,
    track_commands: &'a mut mpsc::Receiver<TrackCommand>,
    dynamic_tracks: &'a mut Vec<DynamicTrack>,
    track_objects_tx: &'a mut mpsc::Sender<(Vec<u8>, u64, TrackObject)>,
    track_objects_rx: &'a mut mpsc::Receiver<(Vec<u8>, u64, TrackObject)>,
    next_dynamic_generation: &'a mut u64,
}

/// moq-pub のデータループを回す
/// select! の腕からループの継続・終了を返す
enum LoopFlow {
    /// ループを続ける
    Continue,
    /// main ループを抜ける
    Break,
}

struct NextEventContext<'a> {
    task_monitor: &'a mut tokio_metrics::TaskMonitor,
    config: &'a mut Config,
    namespace: &'a mut TrackNamespace,
    handle: &'a mut StreamHandle,
    catalog: &'a mut CatalogState,
    started_video_group_id: &'a mut Option<u64>,
    current_video_writer: &'a mut Option<SubgroupWriter>,
    current_audio_writer: &'a mut Option<SubgroupWriter>,
    current_sap_timeline_writer: &'a mut Option<SubgroupWriter>,
    locmaf_audio_group_state: &'a mut Option<LocmafGroupState>,
    peer_subscriptions: &'a mut Vec<PeerSubscription>,
    subscribe_tracks_state: &'a mut SubscribeTracksState,
    track_aliases: &'a mut TrackAliasAllocator,
    gop_tracker: &'a mut GopTracker,
    session_ended: &'a mut bool,
    media_cache: &'a mut MediaCache,
    migration_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    request_migration_tx: &'a mut tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    request_migration_tasks: &'a mut Vec<tokio::task::JoinHandle<()>>,
    request_migration_sessions: &'a mut HashMap<String, SideSessionSlot>,
    migrating_tracks: &'a mut Vec<PublishTrack>,
    video_publish_target: &'a mut Option<PublishTarget>,
    audio_publish_target: &'a mut Option<PublishTarget>,
    sap_timeline_publish_target: &'a mut Option<PublishTarget>,
    catalog_publish_target: &'a mut Option<PublishTarget>,
    migration_limiter: &'a mut MigrationLimiter,
    catalog_request_id: &'a mut u64,
    audio_request_id: &'a mut Option<u64>,
    video_request_id: &'a mut Option<u64>,
    sap_timeline_request_id: &'a mut Option<u64>,
    data_plane: &'a mut DataPlaneHandle,
    client: &'a mut MoqtClient,
    migration_rx: &'a mut Option<
        tokio::sync::oneshot::Receiver<std::result::Result<MigratedSession, String>>,
    >,
    audio_config_sent: &'a mut bool,
    dynamic_tracks: &'a mut Vec<DynamicTrack>,
}

/// MOQT publisher パイプラインを起動し、終了まで駆動する
///
/// `config` の入力 (カメラ / MP4 / CMAF) を読み込み、MOQT session を確立して映像 / 音声 /
/// カタログを publish する。`shutdown_monitor` の終了要求を受けたら後始末をして返る。
///
/// # Errors
///
/// 設定検証、入力の読み込み、接続、エンコード、送出、終了処理のいずれかに失敗した場合に
/// [`Error`] を返す。
pub async fn run(
    mut config: Config,
    task_monitor: tokio_metrics::TaskMonitor,
    shutdown_monitor: tokio_utils::ShutdownMonitor,
    track_commands: tokio::sync::mpsc::Receiver<TrackCommand>,
) -> Result<()> {
    // `--clear-key` と packaging / コーデックの整合は、ファイルを開く前に確かめる
    validate_clear_key_config(&config)?;
    // `--sap-timeline` は cmaf 映像の Object 境界に対応する track を作るため、入力と
    // packaging / 映像の有無の整合もここで確かめる
    validate_sap_timeline_config(&config)?;
    // MP4 / CMAF パススルーは接続前にファイルを読み込んで検証する
    // (不正な入力を relay の接続可否に依存せず報告するため)
    let inputs = prepare_inputs(&mut config)?;
    // CMAF 入力の再構成既定値は、入力タスクへ渡す前に控える。データループは
    // ここから track ごとの `LocmafGroupState` を組み立てる
    let locmaf_track_defaults = inputs
        .cmaf_reader
        .as_ref()
        .map(|reader| reader.track_defaults().clone());
    let locmaf_audio_track_defaults = inputs
        .cmaf_audio_reader
        .as_ref()
        .map(|reader| reader.track_defaults().clone());
    // 1. 接続を確立し、namespace を準備して PUBLISH を張る
    let mut connected = connect_and_publish(&config, &task_monitor).await?;

    // 4. エンコーダを準備する。catalog の codec 文字列を encoder から取得する
    let video = prepare_video_encoder(&config, &inputs)?;

    let audio = prepare_audio_encoder(&config, &inputs)?;

    // 5. MSF カタログを準備する。cmaf は最初の sample が届くまで確定できないため、
    // 組み立て入力だけを用意してループへ渡し、確定はループの中で行う
    let catalog_tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)?;
    let catalog_context = prepare_catalog_context(&config, &mut connected, catalog_tracks);
    let catalog = if is_deferred_packaging(config.packaging) {
        CatalogState::deferred(catalog_context)
    } else {
        prepare_catalog(&config, &mut connected, catalog_context).await?
    };
    let cmaf = CmafPublishState::new(&config, &inputs, &video, &audio)?;

    // 6. 映像 / 音声入力を起動する
    //
    // 実マイクのキャプチャは、実行中のセッションを表すガードが AudioCapture を借用するため、
    // AudioCapture とガードを別々のローカル変数として保持する。宣言と逆順に drop されるので、
    // キャプチャを止めるガードの drop が AudioCapture の drop より先に起きる。
    let mut audio_capture = None;
    let (input_tasks, _audio_capture_session) =
        start_input_tasks(&config, inputs, &mut audio_capture)?;

    // 7. データループと終了処理へ引き回す状態をまとめる
    let mut setup = PublisherSetup::new(
        config,
        task_monitor,
        shutdown_monitor,
        connected,
        PreparedEncoders { video, audio },
        catalog,
        cmaf,
        input_tasks,
        locmaf_track_defaults,
        locmaf_audio_track_defaults,
        track_commands,
    )?;
    run_publisher_loop(setup.pipeline_state()).await?;
    finish_publisher(setup.finish_context()).await
}
