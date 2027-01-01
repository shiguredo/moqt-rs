//! subscriber の全体パイプライン
//!
//! 接続 → SETUP → カタログ購読 (FILL_PARAMETERS 付き SUBSCRIBE) → ビデオ / オーディオ SUBSCRIBE
//! → データストリーム受信
//! → デコード (AV1 / H.264 / H.265 / VP8 / VP9 / Opus / AAC-LC) → フレーム送出の流れを、
//! `shiguredo_moqt::session::core::Session` を駆動する
//! [`tokio_moq::moqt_client::MoqtClient`] と結線する。
//!
//! `--mp4` 指定時は受信したエンコード済みサンプルを `mp4` モジュールの writer へ渡して
//! MP4 ファイルへ保存する。`--mp4` と `--no-play` を併用した場合はデコードをスキップして
//! 保存だけを行う。

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::group_switch::{GroupSwitchHandle, SharedGroupSwitchGate};
use base64ct::{Base64, Encoding};
use bytes::Bytes;
use moq_cenc::cenc::{SampleEncryption as CencSampleEncryption, TrackEncryption, decrypt_sample};
use moq_cenc::key::ClearKey;
use shiguredo_moqt::error::{MessageError, STREAM_CANCELLED};
use shiguredo_moqt::locmaf::LOCMAF_VERSION;
use shiguredo_moqt::moqt_uri::{ServerUrl, same_origin, same_session_url};
use shiguredo_moqt::msf::{CMSF_CLEARKEY_SYSTEM_ID, CMSF_COMMON_SYSTEM_ID};
// LOC の Video Config プロパティ ID を Track Property から読むために使う。
use shiguredo_moqt::loc::{PROP_AUDIO_CONFIG, PROP_VIDEO_CONFIG};
// テストのフィクスチャ (URL のパース) だけで使う
use shiguredo_moqt::loc::LocProperties;
#[cfg(test)]
use shiguredo_moqt::moqt_uri::parse_url;
// 抽出関数は LocProperties の accessor 経由で値を読むため、pipeline 本体ではプロパティ ID と
// 値型を使わない。テストのフィクスチャ構築だけで使う。
use shiguredo_moqt::loc::TimestampKind;
#[cfg(test)]
use shiguredo_moqt::loc::{
    LocPropertyValue, PROP_AUDIO_LEVEL, PROP_TIMESCALE, PROP_TIMESTAMP, PROP_VIDEO_FRAME_MARKING,
};
use shiguredo_moqt::message_parameter::{
    AuthorizationToken, audio_subscribe_parameters, catalog_subscribe_parameters,
    fetch_range_parameters, plan_fetch_range, video_subscribe_parameters, with_rendezvous_timeout,
};
use shiguredo_moqt::msf::delivery_order::{
    AudioDeliveryAdmission, AudioDeliveryCounters, AudioDeliveryOrder, VideoDeliveryOrder,
};
use shiguredo_moqt::msf::receiver::{
    MsfCatalogApplyOutcome, MsfCatalogObject, MsfCatalogReceiver, track_names,
};
use shiguredo_moqt::msf::selection::{
    SubscribedTrackLatency, TrackRole, catalog_target_latency_ms, locmaf_init_ref_is_inline,
    resolve_track_namespace, select_sap_type_timeline_track, select_track_candidates,
};
use shiguredo_moqt::pending_subgroup_buffer::{
    DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS, PendingNotifyReason, PendingSubgroupBuffer,
};
use shiguredo_moqt::playout::catch_up::{AudioReceiveCatchUp, AudioReceiveCatchUpObservation};
use shiguredo_moqt::session::types::{
    DatagramAcceptance, RequestStreamEnd, SessionError, TrackDataAcceptance,
};
use shiguredo_moqt::stream::datagram::ObjectDatagram;
use shiguredo_moqt::stream::subgroup::SubgroupHeader;
use shiguredo_moqt::video_decode_order::{
    VideoDecodeOrder, VideoObjectAdmission, VideoObjectPosition, VideoObjectSkipReason,
    prior_object_id_gap_of,
};
use shiguredo_moqt::video_object_reorder::{
    VideoObjectReorderBuffer, VideoObjectReorderResult, VideoObjectToReorder,
};
use shiguredo_moqt::{
    message::ControlMessage, message::Publish, message::common::Location,
    message::common::TrackNamespace, message_parameter::MessageParameters, msf::CmsfSapTypeRecord,
    msf::CmsfSapTypeTimeline, msf::CmsfSapTypeTimelineOutcome, msf::MSF_CATALOG_TRACK_NAME,
    msf::MsfCatalog, msf::MsfCompression, msf::MsfInitData, msf::MsfInitDataKind,
    msf::MsfPackaging, msf::MsfTrack, msf::StreamMapping, msf::decode_event_timeline,
    name::serialize_namespace, name::serialize_track_name, session::types::DataStreamId,
    session::types::RequestKind, session::types::SessionEvent, session::types::TerminationReason,
    stream::decoder::DecodedFetchEntry, stream::decoder::DecodedSubgroupObject,
    stream::decoder::FetchStreamDecoder, stream::decoder::SubgroupStreamDecoder,
    stream::fetch::FetchHeader, track_properties::TrackProperties,
};
use shiguredo_mp4::boxes::SampleEncryptionInfo;

use crate::audio_playout_queue::AudioFrameSender;
use crate::cli::Config;
use crate::decoder::{self, AudioDecoder, DecodedAudioFrame, DecodedVideoFrame};
use crate::error::{Error, Result};
use crate::locmaf::{
    self, CmafObjectOutcome, CmafObjectReceiver, CmafObjectSegment, CmafPrftState, CmafTrack,
    LocmafGroupReceiver, LocmafGroupReceiverSet, LocmafObjectOutcome, LocmafSample, decode_time_us,
};
use crate::mp4::{
    AudioCodecKind, AudioConfigState, AudioSample, AudioSampleData, AudioSetup, FragmentedSample,
    Recorder, RecorderSender, Setup, TrackId, VideoSample, VideoSetup, is_recordable_audio_codec,
    parse_audio_config,
};
use crate::stream_reader::{self, StreamType};

mod catalog;
mod datagram;
mod delivery;
mod events;
mod fetch;
mod media;
mod migration;
mod receive;
mod runtime;
mod session;
mod stream;
mod track;

use catalog::*;
use datagram::*;
use delivery::*;
use events::*;
use fetch::*;
use media::*;
use migration::*;
use receive::*;
use runtime::*;
use session::*;
use stream::*;
use track::*;

/// 表示待ちの映像フレーム数の上限
///
/// これを超えたら映像の group をまるごと捨てる。デコードは表示より速く進むため、
/// 上限が無いと待ちフレームが増え続けて CPU を飽和させ、同じ runtime で動く
/// QUIC エンドポイントの I/O が飢えて受信パケットが落ちる。
/// 捨てる単位を group (stream) にするのは、途中のフレームを捨てると
/// 後続のフレームが参照フレームを失って復号できないためである。
/// 録画中 (`--mp4`) は group を捨てずにデコードだけをスキップし、録画を継続する。
const MAX_DISPLAY_BACKLOG: i64 = 20;

/// 購読の Largest Object から遡って映像の FETCH で要求する Group 数
///
/// 途中参加した購読者は購読より前に publish された Object を受け取れない。SUBSCRIBE_OK が
/// 運んだ Largest Object を基準に直近の Group を FETCH で埋める
/// (draft-ietf-moq-transport-23 §3.5.1 (Dynamically Starting New Groups) が示す
/// 「SUBSCRIBE で Largest Object を観測し、Group の先頭まで FETCH で遡る」パターン)。
/// 映像はこの範囲のキーフレームから復号を始められる。音声の明示 FETCH は発行しないため、
/// この値を使うのは映像だけである。
const FETCH_RECENT_GROUPS: u64 = 4;

/// stream task の終了を待つ上限
///
/// STOP_SENDING を送っても peer が data stream を reset しない場合に、shutdown の完了
/// (録画中は finalize) に到達できなくならないようにするための保険。
const STREAM_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 移行の切替で旧 session の stream task を打ち切ってから回収するまでの上限
///
/// 切替の前に旧世代の stream task が frame / audio の sink へ書かないことを保証するため、
/// `JoinSet::abort_all` のあとに回収する。abort は await 点で効くため、block_in_place で
/// デコード中の task が戻るまでの短い猶予としてこの上限を使う。超えた場合は警告を残して
/// 切替を続ける (残った task は旧 data_plane しか触らない)。移行はまれな出来事であり、
/// この間 main ループが止まることは許容する。
const MIGRATION_STREAM_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// GOAWAY 移行の連鎖を抑える時間窓
///
/// 移行先がまた GOAWAY を返す構成では、移行を無制限に繰り返すと再接続ストームになる。
/// 直近のこの期間に [`MIGRATION_LIMIT_MAX`] 回を超える移行は拒否する。
const MIGRATION_LIMIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

/// [`MIGRATION_LIMIT_WINDOW`] の中で許す移行回数
const MIGRATION_LIMIT_MAX: usize = 5;

/// 移行の購読張り直しに失敗したときの再試行で、最初に待つ時間
const MIGRATION_RETRY_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// 移行の購読張り直しに失敗したときの再試行で待つ時間の上限
///
/// 期限が長い場合でも、失敗した移行先へ間隔を空けずに接続し直さないようにする。
const MIGRATION_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(1000);

/// 移行の 1 回の購読張り直しに与える時間の上限
///
/// 残り時間の全部を 1 回の試行に使うと、張り直しがタイムアウトした時点で期限も尽きて
/// 再試行できなくなる。張り直しは SUBSCRIBE の応答待ちだけであり数秒で終わるため、
/// 1 回の試行に上限を設けて再試行の余地を残す。
const MIGRATION_RESUBSCRIBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// catalog の更新を stream task から main ループへ渡すチャネルの容量
///
/// catalog は 1 Group あたり数 Object であり、容量が小さいと埋まった時点で
/// stream task が待つ (送信側の backpressure)。数 Object ぶんの余裕を持たせる。
const CATALOG_CHANNEL_SIZE: usize = 8;

/// request 単位移行タスクが main ループへイベントを渡すチャネルの容量
///
/// 流れるのは移行の結果と、移行後に side session で観測した session イベントだけであり、
/// まとめて届くことはない。詰まった場合は side session の受信を止めて main ループの処理を
/// 待つため、小さな容量で十分である。
const REQUEST_MIGRATION_EVENT_CHANNEL_SIZE: usize = 32;

/// 同一 URL の side session へ再発行の要求を送るチャネルの容量
///
/// side session は同じ URL を指す request の移行を相乗りさせるため、要求が続けて届く
/// ことがある。処理は 1 件ずつであり、詰まった場合は main ループが送信で待つ。少数の
/// 余裕を持たせる。
const SIDE_SESSION_COMMAND_CHANNEL_SIZE: usize = 8;

/// 同時に処理する data stream 数の上限
///
/// 音声は 1 object = 1 stream、映像は 1 group = 1 stream で届く。制限しないと
/// デコードが CPU を使い切り、同じ runtime で動く QUIC エンドポイントの I/O が
/// 飢えて受信パケットが落ちる。
const MAX_CONCURRENT_STREAMS: usize = 4;
use shiguredo_moqt::error::{PublishDoneKind, normalize_publish_done_code, publish_done_kind};
use tokio_moq::MigrationDeadline;
use tokio_moq::MigrationLimiter;
use tokio_moq::MigrationScope;
use tokio_moq::RetryPolicy;
use tokio_moq::Transport;
use tokio_moq::error::TransportError;
use tokio_moq::error::TransportErrorKind;
use tokio_moq::error::log_failure;
use tokio_moq::error::session_error_code;
use tokio_moq::moqt_client::{
    ClientEvent, DataPlaneHandle, FetchHeaderRegistration, FetchHeaderResolution, MoqtClient,
    StreamRead, SubscribeResult,
};
use tokio_moq::multipath::MultipathOptions;
use tokio_moq::transport;
use tokio_moq::webtransport::WtSessionState;

/// データストリーム受信ループに必要な main ループの状態
///
/// 接続の確立・カタログの取得・購読・録画器とチャネルの準備が済んだ後に作る。受信ループは
/// この状態をすべて受け取り、select! の各分岐で更新する。setup の各段階を関数へ分けるときも
/// この型を返す段階ごとの構造体の集まりとして扱えるよう、状態を 1 か所にまとめている。
struct PipelineState {
    /// 接続先 URL (session 移行で移行先に差し替わる)
    url: ServerUrl,
    /// 接続経路
    transport: Transport,
    /// TLS の CA 証明書パス
    cert: Option<String>,
    /// 証明書検証をスキップするか
    insecure: bool,
    /// Multipath QUIC の設定
    multipath: MultipathOptions,
    /// SUBSCRIBE_TRACKS を送るか
    subscribe_tracks: bool,
    /// 起動時に取得した catalog がすでに isComplete=true だったか
    catalog_complete: bool,
    /// 生成するタスクのメトリクスを収集する monitor
    task_monitor: tokio_metrics::TaskMonitor,
    /// graceful shutdown の契機を受信する monitor
    shutdown_monitor: tokio_utils::ShutdownMonitor,
    /// 再生側の終了を伝える受信器
    player_stop: tokio::sync::oneshot::Receiver<()>,
    /// デコード済み映像フレームの送り先
    frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    audio_tx: AudioFrameSender,
    /// 表示待ちの映像フレーム数
    display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 再生するか
    playback: bool,
    /// パイプラインの設定 (handoff 時の再初期化で使う)
    config: Config,
    /// catalog から解決した映像トラック情報
    video_info: Option<VideoTrackInfo>,
    /// catalog から解決した音声トラック情報
    audio_info: Option<AudioTrackInfo>,
    /// 現在の session を駆動するクライアント
    client: MoqtClient,
    /// 現在の session の data stream の受信口
    recv_acceptor: transport::StreamAcceptor,
    /// SUBSCRIBE_TRACKS に使う namespace prefix
    subscribe_tracks_namespace: TrackNamespace,
    /// 受信 stream を Session へ登録するためのハンドル
    data_plane: DataPlaneHandle,
    /// 現在受信前提の購読の request id
    active_requests: HashSet<u64>,
    /// PUBLISH_DONE の終端待ち
    publish_done_pending: HashMap<u64, (TrackKind, PublishDoneKind)>,
    /// 恒久的に終了した track
    permanently_ended_tracks: HashSet<TrackKind>,
    /// 移行待ち (GOING_AWAY) の track
    migration_pending_tracks: HashSet<TrackKind>,
    /// 映像トラックを購読するか
    subscribe_video: bool,
    /// 音声トラックを購読するか
    subscribe_audio: bool,
    /// 適用済みのカタログ状態 (購読で届く更新の適用に引き継ぐ)
    catalog_state: MsfCatalogReceiver,
    /// Track Alias から購読エントリを引く表
    track_map: std::sync::Arc<std::sync::RwLock<HashMap<u64, TrackSubscription>>>,
    /// 自側が発行した FETCH の配送先
    fetch_targets: SharedFetchTargets,
    /// 再発行に使うメディア FETCH の要求内容
    fetch_requests: HashMap<u64, FetchRequestTarget>,
    /// 映像の codec (catalog の値)
    video_codec: Option<String>,
    /// stream task が handoff 後に読み直すメディアの共有状態
    stream_media: std::sync::Arc<std::sync::RwLock<StreamMediaSnapshot>>,
    /// datagram 受信タスクが使うメディアの共有状態
    datagram_media: std::sync::Arc<std::sync::RwLock<DatagramMediaSnapshot>>,
    /// 映像購読の request id
    video_request_id: Option<u64>,
    /// 音声購読の request id
    audio_request_id: Option<u64>,
    /// 映像購読の track alias
    video_alias: Option<u64>,
    /// 音声購読の track alias
    audio_alias: Option<u64>,
    /// SAP Type timeline 購読の request id
    sap_timeline_request_id: Option<u64>,
    /// SAP Type timeline 購読の track alias
    sap_timeline_alias: Option<u64>,
    /// 映像の復号順の判定 (購読で 1 つ共有する)
    video_decode_order: std::sync::Arc<tokio::sync::Mutex<VideoDecodeOrder>>,
    /// Group の切り替え gate (購読で 1 つ共有する)
    group_switch: std::sync::Arc<SharedGroupSwitchGate>,
    /// object モードの並べ替えと復号器の共有状態
    object_mode_video: std::sync::Arc<ObjectModeVideo>,
    /// 音声のサンプルレートとチャンネル数 (catalog の値)
    audio_params: Option<(u32, u8)>,
    /// 音声の codec (catalog の値)
    audio_codec: Option<String>,
    /// 購読した映像 track の packaging と CMAF Header の情報
    video: Option<MediaTrackSetup>,
    /// 購読した音声 track の packaging と CMAF Header の情報
    audio: Option<MediaTrackSetup>,
    /// SAP Type timeline の受信状態
    sap_timeline_state: std::sync::Arc<std::sync::Mutex<SapTimelineState>>,
    /// SUBSCRIBE_TRACKS で購読する track の一覧
    subscribed_tracks: Vec<(TrackNamespace, Vec<u8>)>,
    /// SUBSCRIBE_TRACKS の request id
    tracks_request_id: Option<u64>,
    /// PUBLISH 起点の購読の Request ID ごとの状態
    publish_subscriptions: HashMap<u64, PublishSubscription>,
    /// 旧 PUBLISH の drain 完了を待っている新しい PUBLISH (役割ごと)
    handoff_pending: HashMap<TrackKind, PendingPublishHandoff>,
    /// 移行後に新しい PUBLISH を handoff で待つ役割
    handoff_roles: HashSet<TrackKind>,
    /// 直近に適用した PUBLISH 由来 media の Track Properties (役割ごと)
    ///
    /// session 移行では旧 PUBLISH 購読を破棄するため、移行先の新しい PUBLISH で
    /// Track Properties が変わったかを判定するために保持する。
    applied_publish_properties: HashMap<TrackKind, TrackProperties>,
    /// 再生に使う PUBLISH 購読の対象 (選択した video / audio)
    publish_targets: Vec<PublishPlaybackTarget>,
    /// SUBSCRIBE へフォールバックした役割
    ///
    /// フォールバック後に同じ役割へ PUBLISH が届いても再生には使わず、読み捨てる。
    fallback_tracks: HashSet<TrackKind>,
    /// SUBSCRIBE_TRACKS の PUBLISH 待ちの間に受け取った未処理の client イベント
    pending_client_events: std::collections::VecDeque<ClientEvent>,
    /// 再購読 / 再発行の計画
    resubscribe_plan: ResubscribePlan,
    /// catalog 購読の request id
    catalog_request_id: Option<u64>,
    /// catalog 購読の track alias
    catalog_alias: Option<u64>,
    /// catalog の圧縮方式
    catalog_compression: Option<MsfCompression>,
    /// 音声デコーダ (購読で 1 つ共有する)
    audio_decoder: Option<std::sync::Arc<tokio::sync::Mutex<AudioDecoder>>>,
    /// 録画先の録画器 (`--mp4` 指定時のみ)
    recorder: Option<Recorder>,
    /// 録画器への送り口 (`--mp4` 指定時のみ)
    recorder_sender: Option<RecorderSender>,
    /// 現在の session の世代
    session_generation: u64,
    /// Audio Config の処理を試みた session の世代
    audio_config_validated_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// 受信側の音声の追いつき (購読で 1 つ共有する)
    audio_catch_up: std::sync::Arc<std::sync::Mutex<AudioReceiveCatchUp>>,
    /// 音声の購読境界と送出順の判定
    audio_delivery_order: std::sync::Arc<std::sync::Mutex<AudioDeliveryOrder>>,
    /// 映像の購読境界と送出順の判定
    video_delivery_order: std::sync::Arc<std::sync::Mutex<VideoDeliveryOrder>>,
    /// パイプライン開始時刻
    start: Instant,
    /// 100 ms 周期の tick
    tick_interval: tokio::time::Interval,
    /// 受信した data stream の通し番号
    total_streams: u64,
    /// stream task の join 集合
    join_set: tokio::task::JoinSet<()>,
    /// data stream の同時処理枠
    stream_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Track Alias 未確立の Subgroup の保留バッファ
    pending_subgroups: SharedPendingSubgroupBuffer,
    /// 処理枠が空くのを待つ data stream
    pending_streams: std::collections::VecDeque<transport::RecvStream>,
    /// 書式違反によるセッション終了の依頼
    termination_tx: tokio::sync::mpsc::Sender<SessionError>,
    /// 書式違反によるセッション終了の依頼の受信
    termination_rx: tokio::sync::mpsc::Receiver<SessionError>,
    /// catalog Object を main ループへ渡すチャネル
    catalog_tx: tokio::sync::mpsc::Sender<MsfCatalogObject>,
    /// catalog Object の受信
    catalog_rx: tokio::sync::mpsc::Receiver<MsfCatalogObject>,
    /// track ごとに最後に受信した Object の位置
    last_received_locations: std::sync::Arc<std::sync::Mutex<LastReceivedLocations>>,
    /// datagram 受信タスクへ session を差し替える通知
    datagram_session_tx: tokio::sync::watch::Sender<DatagramSession>,
    /// datagram 受信タスク
    datagram_task: tokio::task::JoinHandle<()>,
    /// peer が購読 / session を終了させたか
    peer_ended: bool,
    /// GOAWAY を受信したか
    goaway_received: bool,
    /// 自側でセッションを閉じたか
    session_terminated: bool,
    /// パイプラインを異常終了させるエラー
    fatal_error: Option<Error>,
    /// 前回ログを出した音声配送の累計
    logged_audio_delivery_counters: AudioDeliveryCounters,
    /// 前回ログを出した映像境界の累計
    logged_video_boundary_objects: u64,
    /// session 移行の結果の受信器
    migration_rx: Option<tokio::sync::oneshot::Receiver<MigrationResult>>,
    /// session 移行が進行中か
    migration_in_progress: bool,
    /// session 移行タスク
    migration_task: Option<tokio::task::JoinHandle<()>>,
    /// 移行開始時点の受信位置
    migration_boundary_snapshot: Option<LastReceivedLocations>,
    /// 移行の回数を抑える limiter
    migration_limiter: MigrationLimiter,
    /// 旧 session を閉じるタスク
    old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// URL ごとの side session の slot
    request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 起動した side session のタスク
    request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// side session からの移行結果の送信
    request_migration_tx: tokio::sync::mpsc::Sender<RequestMigrationEvent>,
    /// side session からの移行結果の受信
    request_migration_rx: tokio::sync::mpsc::Receiver<RequestMigrationEvent>,
    /// WebTransport の drain 状態の受信器
    wt_session_state_rx: Option<tokio::sync::watch::Receiver<WtSessionState>>,
}

/// パイプラインとプレイヤー (呼び出し側) の間で受け渡す入出力
///
/// デコード済みフレームの送り先と、再生側と共有する状態をまとめる。再生しない呼び出し側は
/// 受け取ったフレームを破棄すればよい。
pub struct PipelineIo {
    /// デコード済み映像フレームの送り先
    pub frame_tx: std::sync::mpsc::Sender<DecodedVideoFrame>,
    /// デコード済み音声フレームの送り先
    ///
    /// CLI は再生専用の有界キューを使う。すべての復号出力が必要なら通常のチャネルを渡せる。
    pub audio_tx: AudioFrameSender,
    /// 表示待ちの映像フレーム数
    ///
    /// 閾値を超えると古い group を捨てる。録画中は読み切って保存するため捨てない。
    pub display_backlog: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// カタログの `targetLatency` を渡すセル
    ///
    /// 値があるときだけ格納する (対象は実際に購読する track の `renderGroup` に属する
    /// track。§5.2.8)。購読する group が複数あるときは最大値をすべての購読 track に掛ける。
    pub target_latency_ms: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// 映像トラックを購読しているかをプレイヤーへ渡すセル
    ///
    /// カタログを読み終えて購読の有無が決まった時点で格納する。プレイヤーは音声だけの購読で
    /// 到着基準の再生の遅れに下限を足し、目標の時刻を守らない並べ方にする。カタログを読む
    /// 前の初期値は呼び出し側が決める (映像があるものとして扱う)。
    pub video_subscribed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 再生側の終了を伝える受信器
    ///
    /// sender が drop されるとパイプラインは停止する。
    pub player_stop: tokio::sync::oneshot::Receiver<()>,
}

/// パイプラインを実行する
///
/// `config` は接続先・トランスポート・購読するトラック・録画と再生の指定を持つ。
/// `io` はデコード済みフレームの送り先と、プレイヤーと共有する状態である。
/// `task_monitor` は生成されるタスクのメトリクスを収集する。
/// `shutdown_monitor` は graceful shutdown の契機を受信する。
pub async fn run(
    config: Config,
    io: PipelineIo,
    task_monitor: tokio_metrics::TaskMonitor,
    shutdown_monitor: tokio_utils::ShutdownMonitor,
) -> Result<()> {
    // 再生を行わない場合はデコードをスキップし、録画だけを行う
    let playback = !config.no_play;
    // catalog の namespace は catalog 購読へ move するが、購読の確立後も `config` を
    // 参照するため、ここでは複製を渡す
    let namespace = config.namespace.clone();
    let session = connect_and_subscribe_catalog(
        &config,
        namespace,
        &task_monitor,
        &io.target_latency_ms,
        &io.video_subscribed,
    )
    .await?;
    let PipelineIo {
        frame_tx,
        audio_tx,
        display_backlog,
        player_stop,
        ..
    } = io;
    let state = prepare_runtime(
        session,
        RuntimeSetup {
            config: &config,
            playback,
            task_monitor: &task_monitor,
            frame_tx,
            audio_tx,
            display_backlog,
            shutdown_monitor,
            player_stop,
        },
    )
    .await?;
    run_data_stream_loop(state).await
}

#[cfg(test)]
mod tests;
