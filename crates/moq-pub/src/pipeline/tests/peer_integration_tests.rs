//! peer_harness を使った publisher パイプラインの統合テスト
//!
//! in-process の実 QUIC peer (`TestPeerServer` / `TestPeer`) と接続し、
//! `serve_peer_request` / `serve_fetch_entries` / `run` の統合経路を実行で検証する。
//! モックやスタブは使わない。すべての待ち合わせに上限を設け、`sleep` で時間を待たずに
//! イベントで進める。`run` を駆動するテストは `ShutdownController` で終了させ、
//! 終了結果まで確認する。
//!
//! 各テストは `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]` を使う。
//! 統合テストは実 QUIC 接続と複数のタスク (run 本体、peer harness、タイマー) を動かす
//! ため、テストごとに独立した runtime を作る。worker thread を 2 本に固定するのは、
//! 並列実行時に runtime ごとの thread が CPU を過分割され、受信待ちがタイムアウトするのを
//! 避けるためである。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::future::Future;
use std::io::{Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use shiguredo_moqt::c4m::cat::MOQT_AUTH_TOKEN_TYPE_CAT;
use shiguredo_moqt::error::{
    REQUEST_DOES_NOT_EXIST, REQUEST_INVALID_FILTER, REQUEST_NOT_SUPPORTED, STREAM_CANCELLED,
    STREAM_INTERNAL_ERROR,
};
use shiguredo_moqt::locmaf::{LocmafHeaderKind, LocmafTrexDefaults};
use shiguredo_moqt::message::{
    ControlMessage, Publish, RequestError, RequestOk, RequestUpdate, Subscribe, SubscribeOk,
    SubscribeTracks,
};
use shiguredo_moqt::message_parameter::{
    LocationFilter, MessageParameter, MessageParameterValue, PARAM_FILL_PARAMETERS,
    PARAM_GROUP_ORDER, PARAM_LOCATION_FILTER, PARAM_NEW_GROUP_REQUEST, PARAM_PAUSED,
    PARAM_SUBGROUP_FILTER, PARAM_SUBSCRIBE_TRACKS_ID, PARAM_SUBSCRIBER_PRIORITY,
    PARAM_TRACK_NAMESPACE_PREFIX, PARAM_TRACK_PROPERTY_FILTER,
};
use shiguredo_moqt::msf::{CmsfDrmUrl, MsfCatalogDocument, MsfCompression};
use shiguredo_moqt::session::types::RequestStreamEnd;
use shiguredo_moqt::stream::datagram::ObjectDatagram;
use shiguredo_moqt::stream::decoder::{
    DecodedFetchEntry, DecodedSubgroupObject, FetchStreamDecoder, SubgroupStreamDecoder,
};
use shiguredo_moqt::track_properties::{
    PROP_DYNAMIC_GROUPS, PROP_MAX_CACHE_DURATION, TrackProperty, TrackPropertyValue,
};
use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
use shiguredo_mp4::boxes::{
    Brand, EncaBox, EncvBox, FrmaBox, PsshBox, SampleEncryptionInfo, SampleEntry, SchiBox, SchmBox,
    SinfBox, StypBox, TencBox, UnknownBox, VisualSampleEntryFields,
};
use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Mp4FileMuxer, Sample, SegmentMuxerOptions};
use shiguredo_mp4::{Decode, Encode, TrackKind};
use tokio_moq::peer_harness::{RequestStreamRead, TestPeer, TestPeerServer};
use tokio_moq::transport::{RecvChunk, RecvStream};

use super::*;

// `--gop-duration` の既定値はテスト用カタログの宣言値に使う
use crate::cli::DEFAULT_GOP_DURATION_MS;

/// 統合テスト全体の上限時間 (ハングを失敗として観測する)
const TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// 1 つの待ち合わせの上限時間
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// 統合テスト用の小さな映像設定
///
/// 解像度と Group 長を小さくし、run を駆動するテストを短時間で決定的にする。
const TEST_VIDEO_ARGS: &[&str] = &[
    "--fake-capture-device",
    "--width",
    "64",
    "--height",
    "64",
    "--fps",
    "30",
    "--bitrate",
    "200",
    "--gop-duration",
    "200",
];

/// 統合テスト用の音声設定
///
/// 音声は既定で datagram 配送だが、peer harness は Object を decode しないため、
/// `--audio-subgroup` で subgroup 配送に切り替えて Properties を Subgroup の
/// デコーダで確認する。
const TEST_AUDIO_ARGS: &[&str] = &["--fake-capture-device", "--no-video", "--audio-subgroup"];

/// テスト用の AV1 の Sequence Header OBU
///
/// shiguredo_mp4 のテストデータ (`black-av1-config-obus.bin`) と同じバイト列である。
const AV1_CONFIG_OBUS: &[u8] = &[
    0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
];

/// テスト用 peer へ接続する設定を、接続先 URL を指定して組み立てる
///
/// テスト用 peer は自己署名証明書を使うため、システムルートストアでは検証できない。
/// `--insecure` を明示して証明書検証をスキップする。
fn peer_config_for_url(url: &str, extra: &[&str]) -> Config {
    let mut args = vec!["--insecure"];
    args.extend_from_slice(extra);
    config_for_url(url, &args)
}

/// `--namespace moq-example` と `--insecure` を含むテスト用の設定を組み立てる
fn peer_config(extra: &[&str]) -> Config {
    peer_config_for_url("moqt://127.0.0.1:4443", extra)
}

/// テスト本体を上限時間で実行する
///
/// Windows の映像キャプチャは COM の初期化スレッドに縛られて `!Send` であり、
/// `run` の future も `!Send` になる。テストでは `spawn_local` で `run` を起動する
/// ため、テスト本体を `LocalSet` 上で実行する。本番の `run` は直接 `.await` するので
/// `Send` を要求しない。
async fn run_with_timeout(future: impl Future<Output = ()>) {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(tokio::time::timeout(TEST_TIMEOUT, future))
        .await
        .expect("統合テストが上限時間以内に完了すること");
}

/// 1 つの待ち合わせを上限時間で実行する
async fn wait_for<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(STEP_TIMEOUT, future)
        .await
        .expect("待ち合わせが上限時間以内に完了すること")
}

/// テストから run の警告ログを待つための tracing layer
///
/// run は非同期タスクとして動くため、thread-local の subscriber ではイベントを
/// 取りこぼす。テストプロセスで 1 度だけグローバルに設定し、待ちたいテストだけが
/// [`subscribe_run_logs`] で受信する。並列実行する他のテストのログで受信バッファが
/// 溢れないよう、pipeline の WARN 以上だけを通す。
struct RunLogLayer {
    /// 受信したログメッセージの配信
    tx: tokio::sync::broadcast::Sender<String>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RunLogLayer {
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        // run の警告だけでなく、CLI の解析時に出る警告も購読できるようにする。
        // INFO は派生 PUBLISH の確立を同期する 1 種類だけを on_event で通す
        (metadata.target().starts_with("moq_pub::pipeline")
            || metadata.target().starts_with("moq_pub::cli"))
            && matches!(
                *metadata.level(),
                tracing::Level::ERROR | tracing::Level::WARN | tracing::Level::INFO
            )
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        #[derive(Default)]
        struct MessageVisitor {
            message: String,
        }

        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                }
            }

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.message = value.to_string();
                }
            }
        }

        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        if *event.metadata().level() == tracing::Level::INFO
            && !visitor.message.contains("Established a derived publish")
        {
            return;
        }
        let _ = self.tx.send(visitor.message);
    }
}

/// DRM の警告を見るテストを直列化するためのロック
///
/// ログはテストバイナリ全体で共有されるため、DRM の警告を見るテスト同士が並ぶと
/// 他のテストの警告を拾う。ロックで 1 つずつ実行する。
static DRM_LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// run / CLI の警告ログ購読を作る
///
/// テストプロセスで 1 度だけ購読を設定する。全テストのログが流れるため、待つ側は
/// 目的のメッセージだけを選ぶ。run を起動する前に呼ぶこと (購読開始より前のログは
/// 届かない)。
fn subscribe_run_logs() -> tokio::sync::broadcast::Receiver<String> {
    use std::sync::OnceLock;

    use tracing_subscriber::layer::SubscriberExt;

    static LOG_BUS: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
    let tx = LOG_BUS.get_or_init(|| {
        // WARN 以上に絞っているため、並列テストの分を保持できる容量で足りる
        let (tx, _) = tokio::sync::broadcast::channel(1_024);
        let subscriber = tracing_subscriber::registry().with(RunLogLayer { tx: tx.clone() });
        tracing::subscriber::set_global_default(subscriber)
            .expect("テスト用の tracing subscriber を設定できること");
        tx
    });
    tx.subscribe()
}

/// 指定した文字列を含む警告ログが届くまで待つ (上限付き)
///
/// ログメッセージは run の内部状態の契約としてテストが待つ。文言を変えるときは
/// 実装側のコメントとテストの needle を同時に更新すること。
async fn wait_for_log(receiver: &mut tokio::sync::broadcast::Receiver<String>, needle: &str) {
    let wait = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            match receiver.recv().await {
                Ok(message) if message.contains(needle) => return,
                Ok(_) => continue,
                // 容量超過で取りこぼした場合は次のメッセージを待つ。WARN 以上に
                // 絞っているため通常は起きない
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("ログ購読が閉じないこと")
                }
            }
        }
    })
    .await;
    assert!(wait.is_ok(), "上限時間内にログ {needle:?} が届くこと");
}

/// 同期処理が現在のスレッドへ出すログを集める
///
/// `prepare_inputs` は非同期タスクを起こさずに警告を出すため、スレッドローカルの
/// subscriber で決定的に集められる。プロセス全体で共有する subscriber を使うと、
/// 並列に走る他のテストの警告が混ざって警告の回数を数えられない。
fn capture_sync_logs(f: impl FnOnce()) -> Vec<String> {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct SharedLogs(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SharedLogs {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            #[derive(Default)]
            struct MessageVisitor(String);

            impl tracing::field::Visit for MessageVisitor {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }

                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "message" {
                        self.0 = value.to_string();
                    }
                }
            }

            let mut visitor = MessageVisitor::default();
            event.record(&mut visitor);
            self.0
                .lock()
                .expect("ログの記録を壊さないこと")
                .push(visitor.0);
        }
    }

    let logs = SharedLogs::default();
    let subscriber = tracing_subscriber::registry().with(logs.clone());
    tracing::subscriber::with_default(subscriber, f);
    logs.0.lock().expect("ログの記録を壊さないこと").clone()
}

/// テスト用の QUIC peer サーバーを起動する
async fn start_peer_server() -> TestPeerServer {
    wait_for(TestPeerServer::start())
        .await
        .expect("テスト用 peer サーバーを起動できること")
}

/// run が張った接続を受理し、SETUP を交換する
async fn accept_publisher(server: &mut TestPeerServer) -> TestPeer {
    let mut peer = wait_for(server.accept())
        .await
        .expect("publisher の接続を受理できること");
    wait_for(peer.establish())
        .await
        .expect("SETUP を交換できること");
    peer
}

/// peer サーバーへ publisher として接続し、SETUP まで進める
///
/// 接続先は `server` のアドレスを使う。`config.url` は要求の照合 (namespace / track 名)
/// にだけ使い、接続先としては使わない。
async fn connect_client(server: &mut TestPeerServer, config: &Config) -> (TestPeer, MoqtClient) {
    let task_monitor = tokio_metrics::TaskMonitor::new();
    let url = parse_url(&format!("moqt://{}", server.local_addr()))
        .expect("テスト用 peer サーバーの URL をパースできること");
    let params = publisher_connect_params(config, &url);
    let (connected, peer) = tokio::join!(
        wait_for(tokio_moq::connect(&params, &task_monitor)),
        accept_publisher(server),
    );
    let (client, _acceptor) = connected.expect("client を確立できること");
    (peer, client)
}

/// peer が受理した PUBLISH を読み、(request_id, PUBLISH) を返す
///
/// REQUEST_OK は返さない。呼び出し側が `send_request_ok` を呼ぶ。
async fn recv_publish(peer: &mut TestPeer) -> (u64, Publish) {
    let message = wait_for(peer.recv_request_start())
        .await
        .expect("request stream を受理できること");
    let ControlMessage::Publish(publish) = message else {
        panic!("PUBLISH として受理されること: {message:?}");
    };
    let request_id = publish.request_id;
    (request_id, publish)
}

/// peer が受理した PUBLISH を読み、REQUEST_OK を返して (request_id, PUBLISH) を返す
async fn accept_publish(peer: &mut TestPeer) -> (u64, Publish) {
    let (request_id, publish) = recv_publish(peer).await;
    wait_for(peer.send_request_ok(request_id))
        .await
        .expect("PUBLISH に REQUEST_OK を返せること");
    (request_id, publish)
}

/// peer が受理した PUBLISH_NAMESPACE を読み、REQUEST_OK を返して request id を返す
async fn accept_publish_namespace(peer: &mut TestPeer) -> u64 {
    let message = wait_for(peer.recv_request_start())
        .await
        .expect("request stream を受理できること");
    let ControlMessage::PublishNamespace(publish) = message else {
        panic!("PUBLISH_NAMESPACE として受理されること: {message:?}");
    };
    assert_eq!(
        publish.track_namespace,
        namespace(&["moq", "example"]),
        "設定した namespace を告知すること"
    );
    let request_id = publish.request_id;
    wait_for(peer.send_request_ok(request_id))
        .await
        .expect("PUBLISH_NAMESPACE に REQUEST_OK を返せること");
    request_id
}

/// 起動時に発行される PUBLISH のうち `expected_tracks` の本数と、その後の
/// PUBLISH_NAMESPACE を受理し、track 名から request id を引ける表を返す
///
/// 読み終えた時点で `expected_tracks` の全 track が届いていることを assert する。
/// `--no-announce-namespace` の設定では PUBLISH_NAMESPACE が届かないため使えない。
async fn accept_initial_publishes(
    peer: &mut TestPeer,
    expected_tracks: &[&[u8]],
) -> HashMap<Vec<u8>, u64> {
    accept_initial_publishes_with_namespace(peer, expected_tracks)
        .await
        .0
}

/// 起動時に発行される PUBLISH と PUBLISH_NAMESPACE を受理し、両方の request id を返す
async fn accept_initial_publishes_with_namespace(
    peer: &mut TestPeer,
    expected_tracks: &[&[u8]],
) -> (HashMap<Vec<u8>, u64>, u64) {
    let mut request_ids = HashMap::new();
    for _ in 0..expected_tracks.len() {
        let (request_id, publish) = accept_publish(peer).await;
        request_ids.insert(publish.track_name, request_id);
    }
    for track in expected_tracks {
        assert!(
            request_ids.contains_key(*track),
            "PUBLISH が届くこと: track={}",
            String::from_utf8_lossy(track)
        );
    }
    // すべての PUBLISH の後に PUBLISH_NAMESPACE が届く
    let namespace_request_id = accept_publish_namespace(peer).await;
    (request_ids, namespace_request_id)
}

/// peer から次に届いた request を取り出す
async fn next_request(client: &mut MoqtClient) -> IncomingRequest {
    loop {
        match wait_for(client.next_event())
            .await
            .expect("イベントを取得できること")
        {
            Some(ClientEvent::Request(request)) => return request,
            Some(_) => continue,
            None => panic!("request が届く前に session が終了しました"),
        }
    }
}

/// peer から request stream を開いてメッセージを送り、アプリが受け取った request を返す
async fn start_peer_request(
    peer: &mut TestPeer,
    client: &mut MoqtClient,
    message: ControlMessage,
) -> IncomingRequest {
    wait_for(peer.send_request_start(message))
        .await
        .expect("request stream を開けること");
    next_request(client).await
}

/// 1 つのパラメータだけを持つ Message Parameters を組み立てる
fn one_parameter(parameter: MessageParameter) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(parameter);
    parameters
}

/// LOCATION_FILTER だけを持つ Message Parameters を組み立てる
fn location_filter_parameters(filter: LocationFilter) -> MessageParameters {
    one_parameter(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(filter),
    })
}

/// GROUP_ORDER だけを持つ Message Parameters を組み立てる
fn group_order_parameters(order: u8) -> MessageParameters {
    one_parameter(MessageParameter {
        param_type: PARAM_GROUP_ORDER,
        value: MessageParameterValue::Uint8(order),
    })
}

/// FILL_PARAMETERS 1 件だけを持つ Message Parameters を組み立てる
fn fill_parameters(inner: MessageParameters) -> MessageParameters {
    one_parameter(MessageParameter {
        param_type: PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(inner),
    })
}

/// 内側に LOCATION_FILTER 1 件だけを持つ FILL_PARAMETERS を組み立てる
fn fill_location_filter_parameters(filter: LocationFilter) -> MessageParameters {
    fill_parameters(location_filter_parameters(filter))
}

/// 外側パラメータに、指定の LOCATION_FILTER を内側に持つ FILL_PARAMETERS を追加する
fn with_fill_location_filter(
    mut outer: MessageParameters,
    inner_filter: LocationFilter,
) -> MessageParameters {
    outer.merge_from(&fill_location_filter_parameters(inner_filter));
    outer
}

/// PAUSED だけを持つ Message Parameters を組み立てる
fn paused_parameters(paused: u8) -> MessageParameters {
    one_parameter(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(paused),
    })
}

/// NEW_GROUP_REQUEST だけを持つ Message Parameters を組み立てる
fn new_group_request_parameters(next_group_id: u64) -> MessageParameters {
    one_parameter(MessageParameter {
        param_type: PARAM_NEW_GROUP_REQUEST,
        value: MessageParameterValue::VarInt(next_group_id),
    })
}

/// SUBGROUP_FILTER だけを持つ Message Parameters を組み立てる
///
/// 値は SetID (8 bits) 0 だけで Range を持たない (SetID は
/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters) と
/// §9.19.10 (SUBGROUP FILTER Parameter)、Range の符号化は §8.6 (Range Filter Structure))。
/// moq-pub は SETUP で MAX_FILTER_RANGES=16 を広告するため、Range を 1 つ持つ
/// インスタンスは Session に受理され、アプリの `has_range_filters` 判定へ届く。
/// Range 0 のインスタンスも受理される。
fn subgroup_filter_parameters() -> MessageParameters {
    one_parameter(MessageParameter {
        param_type: PARAM_SUBGROUP_FILTER,
        value: MessageParameterValue::LengthPrefixed(vec![0x00]),
    })
}

/// テスト用のカタログ組み立て入力を作る
///
/// `ServeState` は `serve_peer_request` にカタログの公開状態を渡すだけであり、
/// `CatalogContext` の中身は使わない。`test_catalog_json` と同じ track を持つ
/// 最小の context を作る。
fn test_catalog_context() -> CatalogContext {
    CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: "video".to_string(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(crate::cli::DEFAULT_TARGET_LATENCY_MS),
        },
        video: Some(CatalogVideoTrack {
            packaging: MsfPackaging::Loc,
            init_segment: None,
            codec: "av01.0.08M.08".to_string(),
            width: 64,
            height: 64,
            fps: Some(30),
            bitrate: 200,
            max_group_duration_ms: Some(u64::from(DEFAULT_GOP_DURATION_MS)),
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        }),
        audio: None,
        content_protections: Vec::new(),
    }
}

/// テスト用のカタログ JSON を組み立てる
///
/// catalog の FETCH 応答は中身を解釈せずバイト列のまま返すため、実装が組み立てる
/// MSF カタログと同じ経路 (`build_catalog_json`) で作る。
fn test_catalog_json() -> Vec<u8> {
    build_catalog_json(
        Some(&VideoTrackParams {
            track_name: "video",
            namespace: "moq-example",
            packaging: MsfPackaging::Loc,
            init_segment: None,
            codec: "av01.0.08M.08",
            width: 64,
            height: 64,
            fps: Some(30),
            bitrate: 200,
            max_group_duration_ms: Some(u64::from(DEFAULT_GOP_DURATION_MS)),
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: true,
            content_protection_ref_ids: None,
        }),
        None,
        CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(crate::cli::DEFAULT_TARGET_LATENCY_MS),
        },
        &[],
        &[],
    )
    .expect("テスト用のカタログを組み立てられること")
}

/// `serve_peer_request` を呼ぶための publisher 側の状態
///
/// main ループが持つ値 (カタログの JSON と Location、GOP 追跡、保持、次に使う
/// Track Alias) と同じものをテストから組み立てる。
struct ServeState {
    /// 現在 publish しているカタログの JSON
    catalog_json: Vec<u8>,
    /// カタログ Object の Location
    catalog_location: Location,
    /// 映像 Group の追跡
    gop_tracker: GopTracker,
    /// 直前に開始した映像 Group の ID
    started_video_group_id: Option<u64>,
    /// publish 済みメディアの保持
    media_cache: MediaCache,
    /// 受信 SUBSCRIBE に割り当てる Track Alias の allocator
    track_aliases: TrackAliasAllocator,
}

impl ServeState {
    /// 設定から空の状態を作る
    fn new(config: &Config) -> Self {
        Self {
            catalog_json: test_catalog_json(),
            catalog_location: Location {
                group_id: 5,
                object_id: 0,
            },
            gop_tracker: GopTracker::new(config.gop_duration_ms),
            started_video_group_id: None,
            media_cache: MediaCache::new(config.cache_duration_ms),
            track_aliases: TrackAliasAllocator::new(AUDIO_TRACK_ALIAS + 1),
        }
    }

    /// `serve_peer_request` を状態を引き継いで呼ぶ
    async fn serve(
        &mut self,
        client: &mut MoqtClient,
        config: &Config,
        request: IncomingRequest,
    ) -> Result<Option<AcceptedPeerSubscribe>> {
        let catalog = self.catalog_state();
        serve_peer_request(
            client,
            request,
            config,
            &catalog,
            &mut self.gop_tracker,
            self.started_video_group_id,
            &mut self.media_cache,
            &mut self.track_aliases,
            &[],
        )
        .await
    }

    /// `serve` が `serve_peer_request` へ渡すのと同じカタログ状態を組み立てる
    fn catalog_state(&self) -> CatalogState {
        CatalogState {
            context: test_catalog_context(),
            publication: CatalogPublication::initial(
                5,
                self.catalog_json.clone(),
                self.catalog_location,
            ),
            dynamic_tracks: Vec::new(),
        }
    }
}

/// SUBSCRIBE を送り、`serve_peer_request` の結果と応答を返す
async fn serve_subscribe(
    peer: &mut TestPeer,
    client: &mut MoqtClient,
    state: &mut ServeState,
    config: &Config,
    track_namespace: &TrackNamespace,
    track_name: &[u8],
    parameters: MessageParameters,
) -> (Option<AcceptedPeerSubscribe>, ControlMessage) {
    let request_id = peer
        .next_request_id()
        .expect("peer 側の Request ID を採番できること");
    let request = start_peer_request(
        peer,
        client,
        ControlMessage::Subscribe(Subscribe {
            request_id,
            track_namespace: track_namespace.clone(),
            track_name: track_name.to_vec(),
            parameters,
        }),
    )
    .await;
    assert_eq!(
        request.request_id, request_id,
        "アプリへ届いた Request ID が一致すること"
    );
    let accepted = state
        .serve(client, config, request)
        .await
        .expect("SUBSCRIBE に応答できること");
    let response = wait_for(peer.recv_response(request_id))
        .await
        .expect("SUBSCRIBE の応答を読めること");
    (accepted, response)
}

/// FETCH を送り、application 側の request id、`serve_peer_request` の結果、応答を返す
async fn serve_fetch(
    peer: &mut TestPeer,
    client: &mut MoqtClient,
    state: &mut ServeState,
    config: &Config,
    track_namespace: &TrackNamespace,
    track_name: &[u8],
    parameters: MessageParameters,
) -> (u64, Option<AcceptedPeerSubscribe>, ControlMessage) {
    let request_id = peer
        .next_request_id()
        .expect("peer 側の Request ID を採番できること");
    let request = start_peer_request(
        peer,
        client,
        ControlMessage::Fetch(Fetch {
            request_id,
            track_namespace: track_namespace.clone(),
            track_name: track_name.to_vec(),
            parameters,
        }),
    )
    .await;
    let accepted = state
        .serve(client, config, request)
        .await
        .expect("FETCH に応答できること");
    let response = wait_for(peer.recv_response(request_id))
        .await
        .expect("FETCH の応答を読めること");
    (request_id, accepted, response)
}

/// SUBSCRIBE_OK として応答を読めたことを確認して中身を返す
fn expect_subscribe_ok(response: ControlMessage) -> SubscribeOk {
    match response {
        ControlMessage::SubscribeOk(ok) => ok,
        other => panic!("SUBSCRIBE_OK が届くこと: {other:?}"),
    }
}

/// FETCH_OK として応答を読めたことを確認して中身を返す
fn expect_request_ok(response: ControlMessage) -> RequestOk {
    match response {
        ControlMessage::RequestOk(ok) => ok,
        other => panic!("FETCH_OK が届くこと: {other:?}"),
    }
}

/// REQUEST_ERROR として応答を読めたことを確認して中身を返す
fn expect_request_error(response: ControlMessage) -> RequestError {
    match response {
        ControlMessage::RequestError(error) => error,
        other => panic!("REQUEST_ERROR が届くこと: {other:?}"),
    }
}

/// 映像の Subgroup stream を開く
async fn open_video_writer(
    client: &MoqtClient,
    accepted: &AcceptedPeerSubscribe,
    group_id: u64,
) -> SubgroupWriter {
    let handle = client.handle();
    let data_plane = client.data_plane();
    SubgroupWriter::new(
        &handle,
        &data_plane,
        accepted.request_id,
        accepted.alias,
        group_id,
        SubgroupIdMode::Zero,
        0,
        DEFAULT_PUBLISHER_PRIORITY,
        true,
        client.subscription_filter_start(accepted.request_id),
    )
    .await
    .expect("Subgroup stream を開けること")
}

/// peer が受け取った uni stream を 1 本読み、Subgroup の track alias / group id と
/// Object の一覧を返す
async fn recv_subgroup(peer: &mut TestPeer) -> (u64, u64, Vec<DecodedSubgroupObject>) {
    let bytes = wait_for(peer.recv_uni_data_stream())
        .await
        .expect("uni stream を終端まで読めること");
    let mut decoder = SubgroupStreamDecoder::new();
    decoder.push(&bytes);
    let header = decoder
        .try_decode_header()
        .expect("SUBGROUP_HEADER を decode できること")
        .expect("SUBGROUP_HEADER があること");
    let mut objects = Vec::new();
    while let Some(object) = decoder
        .try_decode_object()
        .expect("SUBGROUP_OBJECT を decode できること")
    {
        if object.payload_length > 0 {
            let payload = decoder
                .try_read_payload()
                .expect("Object の payload を読めること");
            assert_eq!(
                payload.len() as u64,
                object.payload_length,
                "payload の長さが宣言と一致すること"
            );
        }
        objects.push(object);
    }
    decoder
        .finish()
        .expect("FIN までに全 Object を読み切ること");
    (header.track_alias, header.group_id, objects)
}

/// peer が受け取った uni stream を 1 本読み、Subgroup の識別子と Object の payload を返す
///
/// LOCMAF の検証のように payload のバイト列そのものを見るテストで使う。
async fn recv_subgroup_with_payloads(
    peer: &mut TestPeer,
) -> (u64, u64, Option<u64>, Vec<(DecodedSubgroupObject, Bytes)>) {
    let bytes = wait_for(peer.recv_uni_data_stream())
        .await
        .expect("uni stream を終端まで読めること");
    let mut decoder = SubgroupStreamDecoder::new();
    decoder.push(&bytes);
    let header = decoder
        .try_decode_header()
        .expect("SUBGROUP_HEADER を decode できること")
        .expect("SUBGROUP_HEADER があること");
    let mut objects = Vec::new();
    while let Some(object) = decoder
        .try_decode_object()
        .expect("SUBGROUP_OBJECT を decode できること")
    {
        let payload = if object.payload_length > 0 {
            decoder
                .try_read_payload()
                .expect("Object の payload を読めること")
        } else {
            Bytes::new()
        };
        objects.push((object, payload));
    }
    decoder
        .finish()
        .expect("FIN までに全 Object を読み切ること");
    // FirstObjectId は先頭 Object の Object ID で解決される。Subgroup ID を確認する
    // テストで payload も必要とするため、Object を読み終えてから解決する。
    let subgroup_id = match header.subgroup_id {
        SubgroupIdMode::Zero => Some(0),
        SubgroupIdMode::Explicit(id) => Some(id),
        SubgroupIdMode::FirstObjectId => objects.first().map(|(object, _)| object.object_id),
    };
    (header.track_alias, header.group_id, subgroup_id, objects)
}

/// 次の Subgroup stream を読み、ヘッダの識別子と Object の一覧を返す
///
/// `subgroup_id` はデコードした Subgroup ID である (`FirstObjectId` は最初の
/// Object ID で解決される)。object モードで Subgroup ごとに 1 Object が載り、
/// Subgroup ID が衝突しないことを確かめるために使う。
async fn recv_subgroup_with_subgroup_id(
    peer: &mut TestPeer,
) -> (u64, u64, Option<u64>, Vec<DecodedSubgroupObject>) {
    let bytes = wait_for(peer.recv_uni_data_stream())
        .await
        .expect("uni stream を終端まで読めること");
    let mut decoder = SubgroupStreamDecoder::new();
    decoder.push(&bytes);
    let header = decoder
        .try_decode_header()
        .expect("SUBGROUP_HEADER を decode できること")
        .expect("SUBGROUP_HEADER があること");
    let mut objects = Vec::new();
    while let Some(object) = decoder
        .try_decode_object()
        .expect("SUBGROUP_OBJECT を decode できること")
    {
        if object.payload_length > 0 {
            let payload = decoder
                .try_read_payload()
                .expect("Object の payload を読めること");
            assert_eq!(
                payload.len() as u64,
                object.payload_length,
                "payload の長さが宣言と一致すること"
            );
        }
        objects.push(object);
    }
    decoder
        .finish()
        .expect("FIN までに全 Object を読み切ること");
    let subgroup_id = match header.subgroup_id {
        SubgroupIdMode::Zero => Some(0),
        SubgroupIdMode::Explicit(id) => Some(id),
        SubgroupIdMode::FirstObjectId => objects.first().map(|object| object.object_id),
    };
    (header.track_alias, header.group_id, subgroup_id, objects)
}

/// 映像の Subgroup が届くまで uni stream を読み、その Object 一覧を返す
async fn recv_video_subgroup(peer: &mut TestPeer) -> (u64, Vec<DecodedSubgroupObject>) {
    loop {
        let (track_alias, group_id, objects) = recv_subgroup(peer).await;
        if track_alias == VIDEO_TRACK_ALIAS {
            return (group_id, objects);
        }
    }
}

/// 音声の Subgroup が届くまで uni stream を読み、その Object 一覧を返す
///
/// catalog の Subgroup は読み捨てる。
async fn recv_audio_subgroup(peer: &mut TestPeer) -> Vec<DecodedSubgroupObject> {
    loop {
        let (track_alias, _, objects) = recv_subgroup(peer).await;
        if track_alias == AUDIO_TRACK_ALIAS {
            return objects;
        }
    }
}

/// peer が受理した Subgroup stream を、FIN を待たずに読み進めるための状態
///
/// `recv_subgroup` は stream を終端まで読み切るため、送信側が stream を開いたままの
/// 状態で Object を受けたり、STOP_SENDING を送ったりするテストでは使えない。
/// Header を decode した時点で受理を止め、必要な Object だけを読み進める。
struct OpenSubgroupStream {
    /// 受信ストリーム
    stream: RecvStream,
    /// 受信バイト列のデコーダ
    decoder: SubgroupStreamDecoder,
    /// SUBGROUP_HEADER の Track Alias
    track_alias: u64,
    /// SUBGROUP_HEADER の Group ID
    group_id: u64,
    /// 終端を観測したときの種別
    end: Option<RequestStreamEnd>,
}

impl OpenSubgroupStream {
    /// peer が受理した uni stream を 1 本受け取り、SUBGROUP_HEADER まで decode する
    async fn accept(peer: &mut TestPeer) -> Self {
        let mut stream = wait_for(peer.accept_recv_stream())
            .await
            .expect("uni stream を受理できること");
        let mut decoder = SubgroupStreamDecoder::new();
        loop {
            if let Some(header) = decoder
                .try_decode_header()
                .expect("SUBGROUP_HEADER を decode できること")
            {
                return Self {
                    stream,
                    decoder,
                    track_alias: header.track_alias,
                    group_id: header.group_id,
                    end: None,
                };
            }
            match wait_for(stream.receive_chunk())
                .await
                .expect("uni stream を読めること")
            {
                RecvChunk::Data(data) => decoder.push(&data),
                RecvChunk::End(end) => {
                    panic!("SUBGROUP_HEADER の前に stream が終端しました: {end:?}")
                }
            }
        }
    }

    /// 次の Object と payload を読み、stream が終端したら `None` を返す
    async fn read_object(&mut self) -> Option<(DecodedSubgroupObject, Bytes)> {
        loop {
            if let Some(object) = self
                .decoder
                .try_decode_object()
                .expect("SUBGROUP_OBJECT を decode できること")
            {
                let payload = if object.payload_length > 0 {
                    loop {
                        if let Some(payload) = self.decoder.try_read_payload() {
                            break payload;
                        }
                        match wait_for(self.stream.receive_chunk())
                            .await
                            .expect("Object の payload を読めること")
                        {
                            RecvChunk::Data(data) => self.decoder.push(&data),
                            RecvChunk::End(end) => {
                                panic!("payload の途中で stream が終端しました: {end:?}")
                            }
                        }
                    }
                } else {
                    Bytes::new()
                };
                return Some((object, payload));
            }
            match wait_for(self.stream.receive_chunk())
                .await
                .expect("uni stream を読めること")
            {
                RecvChunk::Data(data) => self.decoder.push(&data),
                RecvChunk::End(end) => {
                    self.end = Some(end);
                    self.decoder
                        .finish()
                        .expect("終端までに全 Object を読み切ること");
                    return None;
                }
            }
        }
    }

    /// 残りの Object を stream の終端まで読み切る
    async fn read_to_end(&mut self) -> Vec<(DecodedSubgroupObject, Bytes)> {
        let mut objects = Vec::new();
        while let Some(object) = self.read_object().await {
            objects.push(object);
        }
        objects
    }

    /// peer から STOP_SENDING を送る
    async fn stop_sending(&mut self, error_code: u64) {
        wait_for(self.stream.stop_sending(error_code))
            .await
            .expect("STOP_SENDING を送れること");
    }
}

/// 指定した Track Alias の Subgroup stream が揃うまで peer の uni stream を受理する
///
/// 対象の stream は `expected_aliases` の順に返す。対象外の stream は読み進めずに
/// 第 2 要素で返す (テスト終了まで受信側を保持する)。
async fn accept_subgroup_streams_for_aliases(
    peer: &mut TestPeer,
    expected_aliases: &[u64],
) -> (Vec<OpenSubgroupStream>, Vec<OpenSubgroupStream>) {
    let mut found: Vec<Option<OpenSubgroupStream>> =
        (0..expected_aliases.len()).map(|_| None).collect();
    let mut others = Vec::new();
    while found.iter().any(|stream| stream.is_none()) {
        let stream = OpenSubgroupStream::accept(peer).await;
        if let Some(index) = expected_aliases
            .iter()
            .position(|alias| *alias == stream.track_alias)
            && found[index].is_none()
        {
            found[index] = Some(stream);
            continue;
        }
        others.push(stream);
    }
    let streams = found
        .into_iter()
        .map(|stream| stream.expect("対象の Track Alias の stream が揃うこと"))
        .collect();
    (streams, others)
}

/// 指定した Track Alias の Subgroup stream が届くまで読み、Object と payload を返す
async fn recv_subgroup_with_payloads_for_alias(
    peer: &mut TestPeer,
    expected_alias: u64,
) -> (u64, Option<u64>, Vec<(DecodedSubgroupObject, Bytes)>) {
    loop {
        let (track_alias, group_id, subgroup_id, objects) = recv_subgroup_with_payloads(peer).await;
        if track_alias == expected_alias {
            return (group_id, subgroup_id, objects);
        }
    }
}

/// 指定した Track Alias のカタログ Object を読み、Group ID と JSON を返す
async fn recv_catalog_object(peer: &mut TestPeer, alias: u64) -> (u64, Bytes) {
    let (group_id, subgroup_id, objects) = recv_subgroup_with_payloads_for_alias(peer, alias).await;
    assert_eq!(subgroup_id, Some(0), "カタログは Subgroup 0 に置かれること");
    assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
    let (object, payload) = &objects[0];
    assert_eq!(object.object_id, 0, "カタログは Object ID 0 に置かれること");
    (group_id, payload.clone())
}

/// カタログ JSON を decode して Track 名の一覧を返す
fn catalog_track_names(json: &[u8]) -> Vec<String> {
    let document = MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("カタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = document else {
        panic!("完全カタログが届くこと");
    };
    catalog
        .tracks
        .iter()
        .map(|track| track.name.clone())
        .collect()
}

/// 指定した Track が載った catalog Object が届くまで読み、Group ID と JSON を返す
///
/// 起動直後の catalog や別の更新で送られた catalog を読み飛ばし、対象の Track を
/// 含む catalog を待つ。動的 Track は PUBLISH_OK を処理して Established になってから
/// catalog に載るため、購読の前にこの関数で更新を確認する。
async fn recv_catalog_with_track(
    peer: &mut TestPeer,
    alias: u64,
    track_name: &str,
) -> (u64, Bytes) {
    loop {
        let (group_id, json) = recv_catalog_object(peer, alias).await;
        if catalog_track_names(&json)
            .iter()
            .any(|name| name == track_name)
        {
            return (group_id, json);
        }
    }
}
/// peer から SUBSCRIBE を送り、SUBSCRIBE_OK の Track Alias を返す
async fn peer_subscribe(
    peer: &mut TestPeer,
    track_namespace: &TrackNamespace,
    track_name: &[u8],
) -> (u64, u64) {
    let request_id = peer
        .next_request_id()
        .expect("SUBSCRIBE の Request ID を採番できること");
    wait_for(
        peer.send_request_start(ControlMessage::Subscribe(Subscribe {
            request_id,
            track_namespace: track_namespace.clone(),
            track_name: track_name.to_vec(),
            parameters: MessageParameters::new(),
        })),
    )
    .await
    .expect("SUBSCRIBE を送れること");
    let ok = expect_subscribe_ok(
        wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_OK を読めること"),
    );
    (request_id, ok.track_alias)
}

/// テスト用の動的 Track の指定を組み立てる
fn dynamic_track_spec(
    name: &str,
    delivery: TrackDelivery,
    objects: tokio::sync::mpsc::Receiver<TrackObject>,
) -> TrackSpec {
    TrackSpec {
        track_name: name.as_bytes().to_vec(),
        track_properties: TrackProperties::new(),
        msf_track: MsfTrack::new(name.to_string(), MsfPackaging::Loc, true),
        delivery,
        objects,
    }
}

/// 動的 Track を追加し、PUBLISH を受理して Request ID と PUBLISH と Object の送信口を返す
async fn add_dynamic_track(
    peer: &mut TestPeer,
    commands: &tokio::sync::mpsc::Sender<TrackCommand>,
    name: &str,
    delivery: TrackDelivery,
) -> (u64, Publish, tokio::sync::mpsc::Sender<TrackObject>) {
    let (objects_tx, objects_rx) = tokio::sync::mpsc::channel(16);
    let spec = dynamic_track_spec(name, delivery, objects_rx);
    commands
        .send(TrackCommand::Add(Box::new(spec)))
        .await
        .expect("Track 追加コマンドを送れること");
    let (request_id, publish) = recv_publish(peer).await;
    assert_eq!(
        publish.track_name,
        name.as_bytes(),
        "動的 Track の PUBLISH が届くこと: track={name}"
    );
    (request_id, publish, objects_tx)
}

/// 動的 Track の Object を、空の LOC Properties で送る
async fn send_track_object(
    objects: &tokio::sync::mpsc::Sender<TrackObject>,
    group_id: u64,
    object_id: u64,
    payload: &[u8],
) {
    objects
        .send(TrackObject {
            group_id,
            object_id,
            payload: payload.to_vec(),
            properties: LocProperties::new(),
        })
        .await
        .expect("TrackObject を送れること");
}

/// FETCH 応答 stream を読み、FETCH_HEADER と entry の一覧を返す
fn decode_fetch_stream(bytes: &[u8], expected_request_id: u64) -> Vec<(DecodedFetchEntry, Bytes)> {
    let mut decoder = FetchStreamDecoder::new();
    decoder.push(bytes);
    let header = decoder
        .try_decode_header()
        .expect("FETCH_HEADER を decode できること")
        .expect("FETCH_HEADER があること");
    assert_eq!(
        header.request_id, expected_request_id,
        "FETCH_HEADER の Request ID が一致すること"
    );
    let mut entries = Vec::new();
    while let Some(entry) = decoder
        .try_decode_entry()
        .expect("FETCH entry を decode できること")
    {
        let payload = match &entry {
            DecodedFetchEntry::Object(object) if object.payload_length > 0 => decoder
                .try_read_payload()
                .expect("Object の payload を読めること"),
            _ => Bytes::new(),
        };
        entries.push((entry, payload));
    }
    decoder.finish().expect("応答が FIN で終端すること");
    entries
}

/// FETCH 応答 stream を decode する
///
/// 受信した uni stream が指定の Request ID の FETCH 応答でない場合は `None` を返す。
/// 配信中の映像 stream が混ざる位置から読む用途に使う。
fn match_fetch_stream(
    bytes: &[u8],
    expected_request_id: u64,
) -> Option<Vec<(DecodedFetchEntry, Bytes)>> {
    let mut decoder = FetchStreamDecoder::new();
    decoder.push(bytes);
    let header = decoder.try_decode_header().ok()??;
    if header.request_id != expected_request_id {
        return None;
    }
    let mut entries = Vec::new();
    while let Some(entry) = decoder.try_decode_entry().ok()? {
        let payload = match &entry {
            DecodedFetchEntry::Object(object) if object.payload_length > 0 => {
                decoder.try_read_payload()?
            }
            _ => Bytes::new(),
        };
        entries.push((entry, payload));
    }
    decoder.finish().ok()?;
    Some(entries)
}

/// テストで PUBLISH を発行し、peer に受理させて Request ID を返す
async fn publish_track_for_test(
    peer: &mut TestPeer,
    client: &mut MoqtClient,
    config: &Config,
    track_name: &[u8],
    track_alias: u64,
) -> u64 {
    let (result, (request_id, publish)) = tokio::join!(
        client.publish_track(
            config.namespace.clone(),
            track_name.to_vec(),
            track_alias,
            TrackProperties::new(),
        ),
        accept_publish(peer),
    );
    let publish_request_id = result.expect("テスト用の PUBLISH を発行できること");
    assert_eq!(
        publish_request_id, request_id,
        "PUBLISH の Request ID が一致すること"
    );
    assert_eq!(
        publish.track_name, track_name,
        "PUBLISH の track 名が一致すること"
    );
    publish_request_id
}

/// PUBLISH 済み track に実 transport 上で Subgroup Object を書き、peer の stream を読み捨てる
///
/// Session の `publisher_track_largest` を観測させるための経路であり、
/// 検証対象の fill fetch stream と混ざらないよう peer 側で読み切る。
async fn write_published_subgroup_for_test(
    peer: &mut TestPeer,
    client: &MoqtClient,
    publish_request_id: u64,
    track_alias: u64,
    group_id: u64,
    has_properties: bool,
    objects: &[(&[u8], &LocProperties)],
) {
    let handle = client.handle();
    let data_plane = client.data_plane();
    let mut writer = SubgroupWriter::new(
        &handle,
        &data_plane,
        publish_request_id,
        track_alias,
        group_id,
        SubgroupIdMode::Zero,
        0,
        DEFAULT_PUBLISHER_PRIORITY,
        has_properties,
        None,
    )
    .await
    .expect("テスト用の Subgroup stream を開けること");
    for (payload, properties) in objects {
        let outcome = wait_for(writer.write_object(&Bytes::copy_from_slice(payload), properties))
            .await
            .expect("テスト用の Subgroup Object を書けること");
        assert_eq!(
            outcome,
            ObjectFilterOutcome::Pass,
            "フィルタの無い PUBLISH では全 Object を送ること"
        );
    }
    wait_for(writer.finish(None))
        .await
        .expect("テスト用の Subgroup stream を終端できること");
    let (_, stream_end) = wait_for(peer.recv_uni_data_stream_end())
        .await
        .expect("テストで publish した Subgroup stream を peer が読めること");
    assert_eq!(
        stream_end,
        RequestStreamEnd::Fin,
        "テストで publish した Subgroup stream が FIN で閉じること"
    );
}

/// 次の `OpenFillFetchStream` イベントの Request ID と fill range を返す
async fn next_open_fill_fetch_stream(
    client: &mut MoqtClient,
) -> (u64, u64, Location, Location, bool) {
    loop {
        match wait_for(client.next_event())
            .await
            .expect("Session のイベントを取得できること")
        {
            Some(ClientEvent::Session(SessionEvent::OpenFillFetchStream {
                request_id,
                subscription_request_id,
                start,
                end,
                has_range_filters,
                ..
            })) => {
                return (
                    request_id,
                    subscription_request_id,
                    start,
                    end,
                    has_range_filters,
                );
            }
            Some(_) => continue,
            None => panic!("OpenFillFetchStream が届く前に session が終了しました"),
        }
    }
}

/// FILL_PARAMETERS 付き SUBSCRIBE を受理させ、fill fetch stream の応答を読む
///
/// 戻り値は (fill の Request ID, fill range の開始・終端, 応答 stream のバイト列,
/// 応答 stream の終端種別) である。
async fn subscribe_fill_and_receive(
    peer: &mut TestPeer,
    client: &mut MoqtClient,
    state: &mut ServeState,
    config: &Config,
    track_name: &[u8],
    parameters: MessageParameters,
) -> (u64, Location, Location, Vec<u8>, RequestStreamEnd) {
    let (accepted, response) = serve_subscribe(
        peer,
        client,
        state,
        config,
        &config.namespace,
        track_name,
        parameters,
    )
    .await;
    let accepted = accepted.expect("FILL_PARAMETERS 付き SUBSCRIBE は受理されること");
    expect_subscribe_ok(response);

    let (request_id, subscription_request_id, start, end, has_range_filters) =
        next_open_fill_fetch_stream(client).await;
    assert_eq!(
        subscription_request_id, accepted.request_id,
        "fill 対象の subscription Request ID が一致すること"
    );
    assert_eq!(
        request_id, accepted.request_id,
        "SUBSCRIBE 起源の fill は購読の Request ID を FETCH_HEADER に載せること"
    );
    let catalog = state.catalog_state();
    wait_for(serve_fill_fetch_stream(
        client,
        config,
        &catalog,
        &mut state.media_cache,
        FillFetchRequest {
            request_id,
            subscription_request_id,
            start,
            end,
            has_range_filters,
        },
    ))
    .await;
    let (bytes, stream_end) = wait_for(peer.recv_uni_data_stream_end())
        .await
        .expect("fill fetch stream を peer が読めること");
    (request_id, start, end, bytes, stream_end)
}

/// Object の LOC Properties を decode する
fn decode_loc_properties(object: &DecodedSubgroupObject) -> LocProperties {
    let bytes = object
        .properties_bytes
        .as_deref()
        .expect("Object に Properties が付与されること");
    let (properties, consumed) =
        LocProperties::decode(bytes).expect("LOC Properties を decode できること");
    assert_eq!(
        consumed,
        bytes.len(),
        "Properties 全体を読み切って decode すること"
    );
    properties
}

/// Object の TIMESTAMP を返す
fn object_timestamp(object: &DecodedSubgroupObject) -> u64 {
    decode_loc_properties(object)
        .timestamp()
        .expect("TIMESTAMP が付与されること")
}

/// 現在時刻を Unix epoch からのマイクロ秒で返す
fn epoch_us_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Unix epoch より後であること")
        .as_micros() as u64
}

/// 到達できない移行先に使う未使用の UDP ポートをテスト終了まで占有する guard
///
/// bind した socket を保持し続けることで、選んだポートが他のテストに再利用されるのを
/// 防ぐ (bind してから connect するまでの間に奪われる TOCTOU を避ける)。socket からは
/// 受信を読まないため、このポートへの QUIC 接続は確立しない。
struct ReservedUdpPort {
    /// ポートを占有する socket
    socket: std::net::UdpSocket,
}

impl ReservedUdpPort {
    /// 127.0.0.1 の空きポートを 1 つ占有する
    fn new() -> Self {
        Self {
            socket: std::net::UdpSocket::bind("127.0.0.1:0")
                .expect("空いている UDP ポートを bind できること"),
        }
    }

    /// 占有しているポート番号
    fn port(&self) -> u16 {
        self.socket
            .local_addr()
            .expect("ローカルアドレスを取得できること")
            .port()
    }
}

/// 起動した publisher パイプラインの生存管理
struct RunningPublisher {
    /// graceful shutdown を起動する
    shutdown: tokio_utils::ShutdownController,
    /// パイプラインのタスク
    task: tokio::task::JoinHandle<Result<()>>,
}

impl RunningPublisher {
    /// `run` をバックグラウンドで起動する
    fn start(config: Config) -> Self {
        let shutdown = tokio_utils::ShutdownController::new();
        let monitor = shutdown.subscribe();
        let (_track_commands_tx, track_commands_rx) = tokio::sync::mpsc::channel(16);
        let task = tokio::task::spawn_local(run(
            config,
            tokio_metrics::TaskMonitor::new(),
            monitor,
            track_commands_rx,
        ));
        Self { shutdown, task }
    }

    /// Track 制御チャネルを返して `run` をバックグラウンドで起動する
    fn start_with_commands(config: Config) -> (Self, tokio::sync::mpsc::Sender<TrackCommand>) {
        let shutdown = tokio_utils::ShutdownController::new();
        let monitor = shutdown.subscribe();
        let (track_commands_tx, track_commands_rx) = tokio::sync::mpsc::channel(16);
        let task = tokio::task::spawn_local(run(
            config,
            tokio_metrics::TaskMonitor::new(),
            monitor,
            track_commands_rx,
        ));
        (Self { shutdown, task }, track_commands_tx)
    }

    /// shutdown を送り、パイプラインの終了結果を返す
    ///
    /// `ShutdownController::shutdown` は monitor が drop されるまで待つため、
    /// `run` が終了しなければ上限時間に達してテストが失敗する。
    async fn stop(self) -> Result<()> {
        wait_for(self.shutdown.shutdown()).await;
        wait_for(self.task)
            .await
            .expect("run のタスクが panic しないこと")
    }
}

/// テスト用の一時 MP4 ファイル (drop で削除する)
struct TempMp4 {
    /// ファイルのパス
    path: PathBuf,
}

impl TempMp4 {
    /// テストごとに一意なパスを確保する (既存の残骸は削除する)
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "moq-pub-pipeline-{}-{name}.mp4",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();
        Self { path }
    }

    /// ファイルのパス
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempMp4 {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// テスト用の MP4 fixture を書き出す
///
/// 映像トラック 1 本だけを持つファイルを作る。`samples` は
/// (キーフレームかどうか, 尺, データ) であり、尺は入力トラックの timescale 単位である。
fn write_mp4_fixture(path: &Path, timescale: u32, samples: &[(bool, u32, &[u8])]) {
    write_av1_mp4_fixture(path, AV1_CONFIG_OBUS, timescale, samples);
}

/// テスト用の AV1 の MP4 fixture を、指定した Sequence Header で書き出す
///
/// sample entry の `av01` に `config_obus` を入れ、渡された sample を入力の timescale と
/// 尺で並べる。sample entry と bitstream の Sequence Header を一致させる必要があるテストで
/// 使う。
fn write_av1_mp4_fixture(
    path: &Path,
    config_obus: &[u8],
    timescale: u32,
    samples: &[(bool, u32, &[u8])],
) {
    let entry = SampleEntry::Av01(
        build_av01_box_from_config_obus(
            config_obus,
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .expect("AV1 サンプルエントリーを構築できること"),
    );
    let mut muxer = Mp4FileMuxer::new().expect("MP4 muxer を作成できること");
    let initial_bytes = muxer.initial_boxes_bytes().to_vec();
    let mut file = File::create(path).expect("MP4 ファイルを作成できること");
    file.write_all(&initial_bytes)
        .expect("初期ボックスを書き込めること");
    let mut position = initial_bytes.len() as u64;
    for (index, (keyframe, duration, data)) in samples.iter().enumerate() {
        file.write_all(data)
            .expect("サンプルデータを書き込めること");
        muxer
            .append_sample(&Sample {
                track_kind: TrackKind::Video,
                sample_entry: (index == 0).then(|| entry.clone()),
                keyframe: *keyframe,
                timescale: NonZeroU32::new(timescale).expect("timescale は非ゼロであること"),
                duration: *duration,
                composition_time_offset: None,
                data_offset: position,
                data_size: data.len(),
                encryption_info: None,
            })
            .expect("サンプルを追加できること");
        position += data.len() as u64;
    }
    let finalized = muxer.finalize().expect("MP4 をファイナライズできること");
    for (offset, bytes) in finalized.offset_and_bytes_pairs() {
        file.seek(SeekFrom::Start(offset))
            .expect("ファイナライズ後の位置へ移動できること");
        file.write_all(bytes)
            .expect("ファイナライズ後のボックスを書き込めること");
    }
    file.flush().expect("MP4 ファイルを書き込めること");
}

/// テスト用の fMP4 (CMAF) fixture を書き出し、そのバイト列を返す
///
/// CMAF segment を 2 つ持ち、各 segment は 2 つの chunk (1 chunk = 1 sample) からなる。
/// segment の先頭 chunk の先頭 sample だけをキーフレームにする。
fn write_cmaf_fixture(path: &Path) -> Vec<u8> {
    /// 各 chunk の sample データ (キーフレーム, 差分, キーフレーム, 差分)
    const SAMPLE_DATA: &[&[u8]] = &[b"key0", b"delta0", b"key1", b"delta1"];
    write_cmaf_fixture_with(path, SAMPLE_DATA, 2)
}

/// テスト用の fMP4 (CMAF) fixture を、sample データと 1 segment あたりの chunk 数を
/// 指定して書き出す
fn write_cmaf_fixture_with(
    path: &Path,
    sample_data: &[&[u8]],
    chunks_per_segment: usize,
) -> Vec<u8> {
    /// 入力のタイムスケール (90 kHz)
    const TIMESCALE: u32 = 90_000;
    /// 1 sample の尺 (30 fps)
    const SAMPLE_DURATION: u32 = 3_000;

    let entry = SampleEntry::Av01(
        build_av01_box_from_config_obus(
            AV1_CONFIG_OBUS,
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .expect("AV1 サンプルエントリーを構築できること"),
    );
    let styp = StypBox {
        major_brand: Brand::new(*b"cmfs"),
        minor_version: 0,
        compatible_brands: vec![Brand::new(*b"cmfs")],
    }
    .encode_to_vec()
    .expect("styp をエンコードできること");
    let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
    let mut media = Vec::new();
    let mut first_sample = true;
    for chunk_data in sample_data.chunks(chunks_per_segment) {
        media.extend_from_slice(&styp);
        for (chunk, data) in chunk_data.iter().enumerate() {
            let sample = Sample {
                track_kind: TrackKind::Video,
                sample_entry: first_sample.then(|| entry.clone()),
                keyframe: chunk == 0,
                timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: None,
            };
            let metadata = muxer
                .create_media_segment_metadata(&[sample])
                .expect("メディアセグメントを組み立てられること");
            media.extend_from_slice(&metadata);
            media.extend_from_slice(data);
            first_sample = false;
        }
    }
    let init = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    let mut file_bytes = init;
    file_bytes.extend_from_slice(&media);
    std::fs::write(path, &file_bytes).expect("CMAF ファイルを書き込めること");
    file_bytes
}

/// テスト用の保護された fMP4 (CMAF) fixture を書き出す
///
/// `tenc` と `schm` は sample entry の `sinf` から init segment に書かれ、
/// moov の `pssh` は `SegmentMuxerOptions::pssh_boxes` から書かれる
/// (ISO/IEC 23001-7:2023 6 / 8.1)。sample は per-sample IV (8 バイト) を持つ
/// cenc の chunk 1 つである。
fn write_protected_cmaf_fixture(path: &Path) -> Vec<u8> {
    write_protected_cmaf_fixture_with_system(path, WIDEVINE_SYSTEM_ID)
}

/// テストで使う Widevine の system ID
///
/// draft-ietf-moq-cmsf-02 (Content Protection) §5.2.1.4.1 Table 12 の値である。
const WIDEVINE_SYSTEM_ID: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];

/// テストで使う FairPlay の system ID
///
/// draft-ietf-moq-cmsf-02 (Content Protection) §5.2.1.4.1 Table 12 の値である。
const FAIRPLAY_SYSTEM_ID: [u8; 16] = [
    0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c, 0xa2,
];

/// テスト用の保護された fMP4 (CMAF) fixture を、pssh の system ID を指定して
/// 書き出す
fn write_protected_cmaf_fixture_with_system(path: &Path, pssh_system_id: [u8; 16]) -> Vec<u8> {
    write_protected_cmaf_fixture_with_pssh_boxes(
        path,
        vec![PsshBox {
            version: 0,
            system_id: pssh_system_id,
            kids: Vec::new(),
            // テストは再エンコード結果だけを見るため、data は system に依存しない
            data: b"drm-init-data".to_vec(),
        }],
    )
}

/// テスト用の保護された fMP4 (CMAF) fixture を、pssh を持たずに書き出す
///
/// FairPlay は pssh を Optional とするため、certURL だけで Content Protection を
/// 宣言できることの入力になる (draft-ietf-moq-cmsf-02 §5.2.1.4.5)。
fn write_protected_cmaf_fixture_without_pssh(path: &Path) -> Vec<u8> {
    write_protected_cmaf_fixture_with_pssh_boxes(path, Vec::new())
}

/// テスト用の保護された fMP4 (CMAF) fixture を、pssh の並びを指定して書き出す
fn write_protected_cmaf_fixture_with_pssh_boxes(path: &Path, pssh_boxes: Vec<PsshBox>) -> Vec<u8> {
    /// 入力のタイムスケール (90 kHz)
    const TIMESCALE: u32 = 90_000;
    /// 1 sample の尺 (30 fps)
    const SAMPLE_DURATION: u32 = 3_000;
    /// テストで使う KID
    const KID: [u8; 16] = [0x11; 16];

    let av01_box = build_av01_box_from_config_obus(
        AV1_CONFIG_OBUS,
        &Av1SampleEntryConfig {
            initial_presentation_delay_minus_one: None,
        },
    )
    .expect("AV1 サンプルエントリーを構築できること");
    // codec 文字列の検出は frma が指す codec の設定 box を Encv の未知の box から
    // 探すため (ISO/IEC 14496-12 8.12.1)、av1C をそのまま入れる
    let av1c_bytes = av01_box
        .av1c_box
        .encode_to_vec()
        .expect("av1C box をエンコードできること");
    let (av1c_box, _) = UnknownBox::decode(&av1c_bytes).expect("av1C box を読めること");
    let entry = SampleEntry::Encv(EncvBox {
        visual: VisualSampleEntryFields {
            data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            width: 64,
            height: 64,
            horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
            vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
            frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
            compressorname: [0; 32],
            depth: VisualSampleEntryFields::DEFAULT_DEPTH,
        },
        sinf_box: SinfBox {
            frma_box: FrmaBox {
                data_format: *b"av01",
            },
            schm_box: Some(SchmBox {
                scheme_type: *b"cenc",
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(TencBox {
                    default_is_protected: 1,
                    default_per_sample_iv_size: 8,
                    default_kid: KID,
                    default_constant_iv: None,
                    default_crypt_byte_block: None,
                    default_skip_byte_block: None,
                }),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        },
        unknown_boxes: vec![av1c_box],
    });
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes,
        ..Default::default()
    })
    .expect("pssh 付きの fMP4 muxer を作成できること");
    let data = b"protected";
    let sample = Sample {
        track_kind: TrackKind::Video,
        sample_entry: Some(entry),
        keyframe: true,
        timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
        duration: SAMPLE_DURATION,
        composition_time_offset: None,
        data_offset: 0,
        data_size: data.len(),
        encryption_info: Some(SampleEncryptionInfo {
            iv: vec![0; 8],
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }),
    };
    let metadata = muxer
        .create_media_segment_metadata(&[sample])
        .expect("保護されたメディアセグメントを組み立てられること");
    let mut file_bytes = muxer
        .init_segment_bytes()
        .expect("保護された初期化セグメントを組み立てられること");
    file_bytes.extend_from_slice(&metadata);
    file_bytes.extend_from_slice(data);
    std::fs::write(path, &file_bytes).expect("保護された CMAF ファイルを書き込めること");
    file_bytes
}

/// テスト用の保護された音声 fMP4 (CMAF) fixture を書き出す
///
/// 実 Opus の sample entry を `Enca` で保護し、`sinf` / `schm` / `schi` / `tenc` と
/// Widevine の pssh を持つ init segment を `Fmp4SegmentMuxer` で組み立てる。sample は
/// per-sample IV (8 バイト) を持つ cenc の 2 chunk である。
fn write_protected_cmaf_audio_fixture(path: &Path) {
    /// 入力のタイムスケール (48 kHz)
    const TIMESCALE: u32 = 48_000;
    /// 1 sample の尺 (Opus の 20 ms)
    const SAMPLE_DURATION: u32 = 960;
    /// テストで使う KID
    const KID: [u8; 16] = [0x22; 16];
    /// テストで使う Widevine の system ID
    ///
    /// draft-ietf-moq-cmsf-02 (Content Protection) §5.2.1.4.1 Table 12 の値である。
    const WIDEVINE_SYSTEM_ID: [u8; 16] = [
        0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21,
        0xed,
    ];

    let opus_box = build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 312,
        input_sample_rate: TIMESCALE,
        output_gain: 0,
    });
    // 保護された sample entry の内側のコーデックの設定 box は `unknown_boxes` に置く
    let dops_bytes = opus_box
        .dops_box
        .encode_to_vec()
        .expect("dOps box をエンコードできること");
    let (dops_box, _) = UnknownBox::decode(&dops_bytes).expect("dOps box を読めること");
    let entry = SampleEntry::Enca(EncaBox {
        audio: opus_box.audio,
        sinf_box: SinfBox {
            frma_box: FrmaBox {
                data_format: *b"Opus",
            },
            schm_box: Some(SchmBox {
                scheme_type: *b"cenc",
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(TencBox {
                    default_is_protected: 1,
                    default_per_sample_iv_size: 8,
                    default_kid: KID,
                    default_constant_iv: None,
                    default_crypt_byte_block: None,
                    default_skip_byte_block: None,
                }),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        },
        unknown_boxes: vec![dops_box],
    });
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes: vec![PsshBox {
            version: 0,
            system_id: WIDEVINE_SYSTEM_ID,
            kids: Vec::new(),
            data: b"widevine".to_vec(),
        }],
        ..Default::default()
    })
    .expect("pssh 付きの fMP4 muxer を作成できること");
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut media = Vec::new();
    for (index, (keyframe, data)) in [(true, b"opus0".as_slice()), (false, b"opus1".as_slice())]
        .into_iter()
        .enumerate()
    {
        let sample = Sample {
            track_kind: TrackKind::Audio,
            sample_entry: (index == 0).then(|| entry.clone()),
            keyframe,
            timescale,
            duration: SAMPLE_DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: Some(SampleEncryptionInfo {
                iv: vec![index as u8 + 1; 8],
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }),
        };
        let metadata = muxer
            .create_media_segment_metadata(&[sample])
            .expect("保護された音声のメディアセグメントを組み立てられること");
        media.extend_from_slice(&metadata);
        media.extend_from_slice(data);
    }
    let mut file_bytes = muxer
        .init_segment_bytes()
        .expect("保護された音声の初期化セグメントを組み立てられること");
    file_bytes.extend_from_slice(&media);
    std::fs::write(path, &file_bytes).expect("保護された音声の CMAF ファイルを書き込めること");
}

/// 指定した番号の moof の直後に free box を挿入し、moof と mdat の間に box が
/// ある入力を返す
fn insert_between_box(file: &mut Vec<u8>, moof_index: usize) {
    /// moof の FourCC
    const MOOF: &[u8; 4] = b"moof";
    let position = file
        .windows(MOOF.len())
        .enumerate()
        .filter(|(_, window)| *window == MOOF)
        .nth(moof_index)
        .map(|(position, _)| position)
        .expect("fixture に moof があること");
    let start = position - 4;
    let size = u32::from_be_bytes(
        file[start..position]
            .try_into()
            .expect("moof のサイズフィールド"),
    ) as usize;
    let end = start + size;
    let payload = b"between";
    let box_size = u32::try_from(8 + payload.len()).expect("free box のサイズ");
    let mut free = Vec::new();
    free.extend_from_slice(&box_size.to_be_bytes());
    free.extend_from_slice(b"free");
    free.extend_from_slice(payload);
    file.splice(end..end, free);
}

/// video / audio / catalog の SUBSCRIBE が SUBSCRIBE_OK になり、
/// 未知の track が REQUEST_ERROR (REQUEST_DOES_NOT_EXIST) になること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_serves_known_tracks_and_rejects_unknown_tracks() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);

        for (expected_alias, (track_name, expected_track)) in (AUDIO_TRACK_ALIAS + 1..).zip([
            (b"video".as_slice(), PublishedTrack::Video),
            (AUDIO_TRACK_NAME.as_bytes(), PublishedTrack::Audio),
            (MSF_CATALOG_TRACK_NAME, PublishedTrack::Catalog),
        ]) {
            let (accepted, response) = serve_subscribe(
                &mut peer,
                &mut client,
                &mut state,
                &config,
                &config.namespace,
                track_name,
                MessageParameters::new(),
            )
            .await;
            let accepted = accepted.expect("配信中の track の SUBSCRIBE は受理されること");
            assert_eq!(
                accepted.track,
                expected_track,
                "track の種別が一致すること: track={}",
                String::from_utf8_lossy(track_name)
            );
            assert_eq!(
                accepted.alias, expected_alias,
                "受信 SUBSCRIBE ごとに一意な Track Alias を採番すること"
            );
            assert_eq!(
                expect_subscribe_ok(response).track_alias,
                accepted.alias,
                "SUBSCRIBE_OK の Track Alias が受理結果と一致すること"
            );
        }

        // 配信していない track 名は REQUEST_ERROR (REQUEST_DOES_NOT_EXIST) で拒否する
        let (accepted, response) = serve_subscribe(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            b"unknown",
            MessageParameters::new(),
        )
        .await;
        assert!(accepted.is_none(), "未知の track は受理しないこと");
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_DOES_NOT_EXIST,
            "DOES_NOT_EXIST で拒否すること"
        );
    })
    .await;
}

/// 移行先の session に切り替えたとき namespace request id が新しい値になること
///
/// 新旧の session で request id の採番が同じになる場合があるため、切り替え処理を
/// 直接呼び、旧値と異なる新しい値へ差し替わることを確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_with_migrated_session_updates_namespace_request_id() {
    run_with_timeout(async {
        let mut server_old = start_peer_server().await;
        let mut server_new = start_peer_server().await;
        let url_old = format!("moqt://{}", server_old.local_addr());
        let url_new = format!("moqt://{}", server_new.local_addr());
        let mut config = peer_config_for_url(&url_old, &["--no-audio"]);
        let (_peer_old, mut old_client) = connect_client(&mut server_old, &config).await;
        let (_peer_new, new_client) = connect_client(&mut server_new, &config).await;

        let mut data_plane = old_client.data_plane();
        let mut handle = old_client.handle();
        let mut wt_session_state_rx = old_client.wt_session_state();
        let mut catalog = CatalogState::deferred(CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: 0,
                target_latency_ms: 0,
            },
            video: None,
            audio: None,
            content_protections: Vec::new(),
        });
        let mut gop_tracker = GopTracker::new(2_000);
        let mut task_monitor = tokio_metrics::TaskMonitor::new();
        let mut current_video_writer = None;
        let mut current_audio_writer = None;
        let mut current_sap_timeline_writer = None;
        let mut locmaf_audio_group_state = None;
        let mut peer_subscriptions = Vec::new();
        let mut subscribe_tracks_state = SubscribeTracksState::default();
        let mut session_ended = false;
        let mut migration_task = None;
        let (_request_migration_tx, mut request_migration_rx) =
            tokio::sync::mpsc::channel::<RequestMigrationEvent>(1);
        let mut request_migration_tasks = Vec::new();
        let mut request_migration_sessions = HashMap::new();
        let mut migrating_tracks = Vec::new();
        let mut video_publish_target = None;
        let mut audio_publish_target = None;
        let mut sap_timeline_publish_target = None;
        let mut catalog_publish_target = None;
        let mut old_session_closers = Vec::new();
        let mut catalog_request_id = 2;
        let mut namespace_request_id = Some(4);
        let mut audio_request_id = None;
        let mut video_request_id = Some(0);
        let mut sap_timeline_request_id = None;
        let mut migration_rx = None;
        let mut audio_config_sent = false;
        let mut dynamic_tracks: Vec<DynamicTrack> = Vec::new();
        let mut track_aliases = TrackAliasAllocator::new(AUDIO_TRACK_ALIAS + 1);
        let mut context = MigrationResultContext {
            task_monitor: &mut task_monitor,
            config: &mut config,
            handle: &mut handle,
            catalog: &mut catalog,
            current_video_writer: &mut current_video_writer,
            current_audio_writer: &mut current_audio_writer,
            current_sap_timeline_writer: &mut current_sap_timeline_writer,
            locmaf_audio_group_state: &mut locmaf_audio_group_state,
            peer_subscriptions: &mut peer_subscriptions,
            subscribe_tracks_state: &mut subscribe_tracks_state,
            gop_tracker: &mut gop_tracker,
            session_ended: &mut session_ended,
            migration_task: &mut migration_task,
            request_migration_rx: &mut request_migration_rx,
            request_migration_tasks: &mut request_migration_tasks,
            request_migration_sessions: &mut request_migration_sessions,
            migrating_tracks: &mut migrating_tracks,
            video_publish_target: &mut video_publish_target,
            audio_publish_target: &mut audio_publish_target,
            sap_timeline_publish_target: &mut sap_timeline_publish_target,
            catalog_publish_target: &mut catalog_publish_target,
            old_session_closers: &mut old_session_closers,
            wt_session_state_rx: &mut wt_session_state_rx,
            catalog_request_id: &mut catalog_request_id,
            namespace_request_id: &mut namespace_request_id,
            audio_request_id: &mut audio_request_id,
            video_request_id: &mut video_request_id,
            sap_timeline_request_id: &mut sap_timeline_request_id,
            data_plane: &mut data_plane,
            client: &mut old_client,
            migration_rx: &mut migration_rx,
            audio_config_sent: &mut audio_config_sent,
            dynamic_tracks: &mut dynamic_tracks,
            track_aliases: &mut track_aliases,
        };
        let new_data_plane = new_client.data_plane();
        let migrated = MigratedSession {
            url: parse_url(&url_new).expect("移行先 URL をパースできること"),
            session: PublisherSession {
                client: new_client,
                data_plane: new_data_plane,
                video_request_id: None,
                audio_request_id: None,
                sap_timeline_request_id: None,
                catalog_request_id: 2,
                namespace_request_id: Some(99),
            },
        };
        let _old_session = replace_with_migrated_session(
            &mut context,
            migrated,
            MigratedTracks {
                video: false,
                audio: false,
                sap_timeline: false,
                catalog: false,
            },
        );
        assert_eq!(
            namespace_request_id,
            Some(99),
            "namespace request id が移行先の値に差し替わること"
        );
    })
    .await;
}

/// 空 prefix の SUBSCRIBE_TRACKS を受理し、PUBLISH_OK を待ってから派生 PUBLISH を配信すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_accepts_empty_prefix_and_waits_for_publish_ok() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        let subscribe_tracks_parameters = one_parameter(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(1),
        });
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: subscribe_tracks_parameters,
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }

        // PUBLISH_OK を返すまで派生 PUBLISH の Object は届かない
        let (video_request_id, video) = recv_publish(&mut peer).await;
        assert_eq!(video.track_name, b"video");
        assert_eq!(
            video.parameters.subscribe_tracks_id(),
            Some(request_id),
            "派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        assert_eq!(
            video.parameters.subscriber_priority(),
            Some(1),
            "SUBSCRIBE_TRACKS の initial subscription parameters を引き継ぐこと"
        );
        assert_ne!(
            video.track_alias, VIDEO_TRACK_ALIAS,
            "派生 PUBLISH は新しい Track Alias を使うこと"
        );
        let derived_alias = video.track_alias;
        // 既存の PUBLISH の Object は届き得るため、派生 PUBLISH の alias だけを拒否する。
        // 途中で読み取りを打ち切ると stream の受信が詰まるため、2 本読み切ってから OK を返す
        for _ in 0..2 {
            let (track_alias, _, _) = wait_for(recv_subgroup(&mut peer)).await;
            assert_ne!(
                track_alias, derived_alias,
                "PUBLISH_OK を返すまで派生 PUBLISH の Object が届かないこと"
            );
        }
        wait_for(peer.send_request_ok(video_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        let (catalog_request_id, catalog) = recv_publish(&mut peer).await;
        assert_eq!(catalog.track_name, MSF_CATALOG_TRACK_NAME.to_vec());
        assert_eq!(
            catalog.parameters.subscribe_tracks_id(),
            Some(request_id),
            "カタログの派生 PUBLISH にも SUBSCRIBE_TRACKS_ID が載ること"
        );
        assert_eq!(
            catalog.parameters.subscriber_priority(),
            Some(1),
            "カタログの派生 PUBLISH にも initial subscription parameters を引き継ぐこと"
        );
        wait_for(peer.send_request_ok(catalog_request_id))
            .await
            .expect("カタログの派生 PUBLISH に PUBLISH_OK を返せること");
        let catalog_alias = catalog.track_alias;

        // PUBLISH_OK の後は派生 PUBLISH の alias へ Object が届く
        let mut saw_video = false;
        let mut saw_catalog = false;
        wait_for(async {
            loop {
                let (track_alias, _, _) = recv_subgroup(&mut peer).await;
                if track_alias == derived_alias {
                    saw_video = true;
                }
                if track_alias == catalog_alias {
                    saw_catalog = true;
                }
                if saw_video && saw_catalog {
                    return;
                }
            }
        })
        .await;

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// MAX_CACHE_DURATION に対する TRACK_PROPERTY_FILTER を組み立てる
///
/// Range Filter の wire 形式 (SetID, Property Type, Start, [End]) で、Start=0 から
/// End までの範囲を作る。End が None の場合は上限なしとする。
fn max_cache_duration_filter_parameter(end: Option<u8>) -> MessageParameter {
    let mut bytes = vec![0, PROP_MAX_CACHE_DURATION as u8, 0];
    if let Some(end) = end {
        bytes.push(end);
    }
    MessageParameter {
        param_type: PARAM_TRACK_PROPERTY_FILTER,
        value: MessageParameterValue::LengthPrefixed(bytes),
    }
}

/// OBJECTID_FILTER を 1 range で組み立てる
///
/// Start は 0 固定で、End が None の場合は上限なしとする。
fn object_id_filter_parameter_with_end(end: Option<u8>) -> MessageParameter {
    let mut bytes = vec![0, 0];
    if let Some(end) = end {
        bytes.push(end);
    }
    MessageParameter {
        param_type: shiguredo_moqt::message_parameter::PARAM_OBJECTID_FILTER,
        value: MessageParameterValue::LengthPrefixed(bytes),
    }
}

/// OBJECTID_FILTER を上限なしの 1 range で組み立てる
fn object_id_filter_parameter() -> MessageParameter {
    object_id_filter_parameter_with_end(None)
}

/// MAX_CACHE_DURATION を持つ Track Properties を作る
fn max_cache_duration_properties() -> TrackProperties {
    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: PROP_MAX_CACHE_DURATION,
        value: TrackPropertyValue::VarInt(60_000),
    });
    properties
}

/// SUBSCRIBE_TRACKS を送り、固定 Track の派生 PUBLISH を PUBLISH_OK まで受理する
async fn subscribe_tracks_and_accept_derived(
    peer: &mut TestPeer,
    prefix: TrackNamespace,
) -> (u64, HashMap<Vec<u8>, (u64, u64)>) {
    let request_id = peer
        .next_request_id()
        .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
    wait_for(
        peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
            request_id,
            track_namespace: prefix,
            parameters: MessageParameters::new(),
        })),
    )
    .await
    .expect("SUBSCRIBE_TRACKS を送れること");
    match wait_for(peer.recv_response(request_id))
        .await
        .expect("SUBSCRIBE_TRACKS の応答を読めること")
    {
        ControlMessage::RequestOk(_) => {}
        other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
    }
    let mut request_ids = HashMap::new();
    for _ in 0..2 {
        let (derived_request_id, publish) = accept_publish(peer).await;
        assert_eq!(
            publish.parameters.subscribe_tracks_id(),
            Some(request_id),
            "派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        request_ids.insert(
            publish.track_name,
            (derived_request_id, publish.track_alias),
        );
    }
    assert!(
        request_ids.contains_key(b"video".as_slice()),
        "映像の派生 PUBLISH が届くこと"
    );
    assert!(
        request_ids.contains_key(MSF_CATALOG_TRACK_NAME),
        "カタログの派生 PUBLISH が届くこと"
    );
    (request_id, request_ids)
}

/// SUBSCRIBE_TRACKS の受理後に追加した動的 Track が Established になったら、
/// 一致する要求へ派生 PUBLISH を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_publishes_a_dynamic_track_added_later() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, _) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");

        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.track_name, b"camera",
            "追加した動的 Track の派生 PUBLISH が届くこと"
        );
        assert_eq!(
            derived.parameters.subscribe_tracks_id(),
            Some(subscribe_tracks_request_id),
            "動的 Track の派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        assert_ne!(
            derived_request_id, dynamic_request_id,
            "派生 PUBLISH は動的 Track の PUBLISH と別の Request ID を持つこと"
        );
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        // 同じ prefix のまま更新しても、既に PUBLISH した Track を再送しない
        let update_request_id = peer
            .next_request_id()
            .expect("prefix 更新の Request ID を採番できること");
        let same_prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        wait_for(peer.send_opened_request_message(
            subscribe_tracks_request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_NAMESPACE_PREFIX,
                    value: MessageParameterValue::TrackNamespacePrefix(same_prefix),
                }),
            }),
        ))
        .await
        .expect("prefix 更新を送れること");
        let _ = wait_for(peer.recv_response(subscribe_tracks_request_id))
            .await
            .expect("prefix 更新の応答を読めること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "既に PUBLISH した Track を同じ SUBSCRIBE_TRACKS へ再 PUBLISH しないこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 動的 Track の Track Properties が派生 PUBLISH に引き継がれること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_inherits_dynamic_track_properties() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, _) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (objects_tx, objects_rx) = tokio::sync::mpsc::channel(16);
        let mut spec = dynamic_track_spec("camera", TrackDelivery::Subgroup, objects_rx);
        spec.track_properties.push(TrackProperty {
            prop_type: PROP_DYNAMIC_GROUPS,
            value: TrackPropertyValue::VarInt(1),
        });
        commands
            .send(TrackCommand::Add(Box::new(spec)))
            .await
            .expect("Track 追加コマンドを送れること");
        let (dynamic_request_id, dynamic_publish) = recv_publish(&mut peer).await;
        assert_eq!(
            dynamic_publish.track_name, b"camera",
            "動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");

        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.parameters.subscribe_tracks_id(),
            Some(subscribe_tracks_request_id),
            "動的 Track の派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        assert_eq!(
            derived.track_properties.as_slice(),
            dynamic_publish.track_properties.as_slice(),
            "動的 Track の Track Properties が派生 PUBLISH に引き継がれること"
        );
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        drop(objects_tx);
        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 終了した動的 Track を同じ名前で再追加したら、同じ SUBSCRIBE_TRACKS へ再び派生 PUBLISH を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_republishes_a_readded_dynamic_track() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, _) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (first_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(first_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (first_derived_request_id, _derived) = recv_publish(&mut peer).await;
        wait_for(peer.send_request_ok(first_derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        for request_id in [first_request_id, first_derived_request_id] {
            match wait_for(peer.recv_request_stream_message(request_id))
                .await
                .expect("PUBLISH_DONE を読めること")
            {
                RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                    assert_eq!(
                        done.status_code, PUBLISH_DONE_TRACK_ENDED,
                        "Track 終了は TRACK_ENDED の PUBLISH_DONE で通知されること"
                    );
                }
                other => panic!("PUBLISH_DONE が届くこと: request_id={request_id}, {other:?}"),
            }
        }

        let (second_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(second_request_id))
            .await
            .expect("再追加した動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (second_derived_request_id, second_derived) = recv_publish(&mut peer).await;
        assert_eq!(
            second_derived.track_name, b"camera",
            "再追加した動的 Track の派生 PUBLISH が届くこと"
        );
        assert_eq!(
            second_derived.parameters.subscribe_tracks_id(),
            Some(subscribe_tracks_request_id),
            "再追加した動的 Track の派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        wait_for(peer.send_request_ok(second_derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// Pending の動的 Track へは派生 PUBLISH を送らず、Established 後に送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_waits_for_publish_ok_before_sending_a_dynamic_publish() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, _) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        // PUBLISH_OK を返さず Pending のまま prefix 更新を送る
        let update_request_id = peer
            .next_request_id()
            .expect("prefix 更新の Request ID を採番できること");
        let same_prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        wait_for(peer.send_opened_request_message(
            subscribe_tracks_request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_NAMESPACE_PREFIX,
                    value: MessageParameterValue::TrackNamespacePrefix(same_prefix),
                }),
            }),
        ))
        .await
        .expect("prefix 更新を送れること");
        let _ = wait_for(peer.recv_response(subscribe_tracks_request_id))
            .await
            .expect("prefix 更新の応答を読めること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "Pending の動的 Track へ派生 PUBLISH を送らないこと"
        );

        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.track_name, b"camera",
            "Established 後に動的 Track の派生 PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// prefix 更新で新しく一致した Track へ派生 PUBLISH を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_publishes_a_track_newly_matched_by_prefix_update() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, derived_requests) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;
        let video_alias = derived_requests[b"video".as_slice()].1;

        // prefix を一致しない状態へ更新する
        let unmatched = TrackNamespace::new(vec![
            b"moq".to_vec(),
            b"example".to_vec(),
            b"extra".to_vec(),
        ])
        .expect("prefix を作れること");
        let update_request_id = peer
            .next_request_id()
            .expect("prefix 更新の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            subscribe_tracks_request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_NAMESPACE_PREFIX,
                    value: MessageParameterValue::TrackNamespacePrefix(unmatched),
                }),
            }),
        ))
        .await
        .expect("prefix 更新を送れること");
        let _ = wait_for(peer.recv_response(subscribe_tracks_request_id))
            .await
            .expect("prefix 更新の応答を読めること");

        let (sensor_request_id, _publish, _sensor_objects_tx) =
            add_dynamic_track(&mut peer, &commands, "sensor", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(sensor_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "prefix が一致しない間は派生 PUBLISH を送らないこと"
        );

        // prefix を一致する状態へ戻すと、保留していた Track の派生 PUBLISH が届く
        let matched = TrackNamespace::new(vec![b"moq".to_vec(), b"example".to_vec()])
            .expect("prefix を作れること");
        let update_request_id_2 = peer
            .next_request_id()
            .expect("prefix 更新の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            subscribe_tracks_request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id_2,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_NAMESPACE_PREFIX,
                    value: MessageParameterValue::TrackNamespacePrefix(matched),
                }),
            }),
        ))
        .await
        .expect("prefix 更新を送れること");
        let _ = wait_for(peer.recv_response(subscribe_tracks_request_id))
            .await
            .expect("prefix 更新の応答を読めること");
        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.track_name, b"sensor",
            "prefix 更新で一致した動的 Track の派生 PUBLISH が届くこと"
        );
        assert_eq!(
            derived.parameters.subscribe_tracks_id(),
            Some(subscribe_tracks_request_id),
            "prefix 更新後の派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[video_alias]).await;
        let _ = streams[0]
            .read_object()
            .await
            .expect("prefix 更新後も既存の派生 PUBLISH 購読へ Object が届くこと");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// PAUSED=1 の更新後に追加した Track の派生 PUBLISH に PAUSED=1 が載ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_inherits_paused_for_a_dynamic_track_added_later() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, derived_requests) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;
        let video_alias = derived_requests[b"video".as_slice()].1;

        let update_request_id = peer
            .next_request_id()
            .expect("PAUSED 更新の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            subscribe_tracks_request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: paused_parameters(1),
            }),
        ))
        .await
        .expect("PAUSED 更新を送れること");
        let _ = wait_for(peer.recv_response(subscribe_tracks_request_id))
            .await
            .expect("PAUSED 更新の応答を読めること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "PAUSED の更新で既存の派生 PUBLISH 購読の送出対象が変わらないこと"
        );
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[video_alias]).await;
        let _ = streams[0]
            .read_object()
            .await
            .expect("PAUSED 更新後も既存の派生 PUBLISH 購読へ Object が届くこと");

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");

        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.track_name, b"camera",
            "PAUSED 更新後に追加した動的 Track の派生 PUBLISH が届くこと"
        );
        assert_eq!(
            derived.parameters.paused(),
            Some(1),
            "累積 PAUSED=1 が派生 PUBLISH の初期購読パラメータに載ること"
        );
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// SUBSCRIBE_TRACKS の要求終了後に追加した Track へ派生 PUBLISH を送らないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_stops_new_publishes_after_termination() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, derived_requests) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;
        let video_alias = derived_requests[b"video".as_slice()].1;
        wait_for(peer.reset_opened_request(subscribe_tracks_request_id, 0x1))
            .await
            .expect("SUBSCRIBE_TRACKS の request stream を RESET_STREAM で終端できること");
        wait_for_log(
            &mut run_logs,
            &format!("Terminated SUBSCRIBE_TRACKS: request_id={subscribe_tracks_request_id}"),
        )
        .await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[video_alias]).await;
        let _ = streams[0]
            .read_object()
            .await
            .expect("SUBSCRIBE_TRACKS 終了後も既存の派生 PUBLISH 購読へ Object が届くこと");

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "終了した SUBSCRIBE_TRACKS へ新しい派生 PUBLISH を送らないこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 動的 Track の終了で、PUBLISH_OK 前の派生 PUBLISH 購読にも PUBLISH_DONE を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_sends_publish_done_for_pending_derived_publish_on_track_end() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let (subscribe_tracks_request_id, _) =
            subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.parameters.subscribe_tracks_id(),
            Some(subscribe_tracks_request_id),
            "動的 Track の派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        // PUBLISH_OK を返さず Pending(Publisher) のまま Track を終了する

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        for request_id in [dynamic_request_id, derived_request_id] {
            match wait_for(peer.recv_request_stream_message(request_id))
                .await
                .expect("PUBLISH_DONE を読めること")
            {
                RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                    assert_eq!(
                        done.status_code, PUBLISH_DONE_TRACK_ENDED,
                        "Track 終了は TRACK_ENDED の PUBLISH_DONE で通知されること"
                    );
                }
                other => panic!("PUBLISH_DONE が届くこと: request_id={request_id}, {other:?}"),
            }
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 動的 Track の request GOAWAY で Pending の派生 PUBLISH に GOING_AWAY が届くこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_sends_going_away_to_a_pending_derived_publish() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let _ = subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (derived_request_id, _derived) = recv_publish(&mut peer).await;
        // PUBLISH_OK を返さず Pending(Publisher) のまま request GOAWAY を送る
        wait_for(peer.send_goaway_on_request_stream(dynamic_request_id, Vec::new(), 0))
            .await
            .expect("動的 Track の request stream に GOAWAY を送れること");
        for request_id in [dynamic_request_id, derived_request_id] {
            match wait_for(peer.recv_request_stream_message(request_id))
                .await
                .expect("PUBLISH_DONE を読めること")
            {
                RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                    assert_eq!(
                        done.status_code, PUBLISH_DONE_GOING_AWAY,
                        "request GOAWAY は GOING_AWAY の PUBLISH_DONE で通知されること"
                    );
                }
                other => panic!("PUBLISH_DONE が届くこと: request_id={request_id}, {other:?}"),
            }
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 確立済みの動的 Track 由来派生 PUBLISH が Track 終了で FIN と PUBLISH_DONE を受けること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_ends_an_established_derived_publish_with_track_ended() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let prefix = TrackNamespace::new(vec![b"moq".to_vec()]).expect("prefix を作れること");
        let _ = subscribe_tracks_and_accept_derived(&mut peer, prefix).await;

        let (dynamic_request_id, _publish, objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        let derived_alias = derived.track_alias;
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");
        wait_for_log(
            &mut run_logs,
            &format!("Established a derived publish: request_id={derived_request_id}"),
        )
        .await;

        send_track_object(&objects_tx, 0, 0, b"first").await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[derived_alias]).await;
        let stream = &mut streams[0];
        let (object, payload) = stream
            .read_object()
            .await
            .expect("派生 PUBLISH へ Object が届くこと");
        assert_eq!(object.object_id, 0, "Object ID が一致すること");
        assert_eq!(
            &payload[..],
            b"first".as_slice(),
            "Object の payload が一致すること"
        );

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        let remaining = stream.read_to_end().await;
        assert!(
            remaining.is_empty(),
            "Track 終了後に追加の Object が届かないこと"
        );
        assert_eq!(
            stream.end,
            Some(RequestStreamEnd::Fin),
            "Track 終了で派生 PUBLISH の Subgroup stream が FIN で閉じること"
        );
        for request_id in [dynamic_request_id, derived_request_id] {
            match wait_for(peer.recv_request_stream_message(request_id))
                .await
                .expect("PUBLISH_DONE を読めること")
            {
                RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                    assert_eq!(
                        done.status_code, PUBLISH_DONE_TRACK_ENDED,
                        "Track 終了は TRACK_ENDED の PUBLISH_DONE で通知されること"
                    );
                }
                other => panic!("PUBLISH_DONE が届くこと: request_id={request_id}, {other:?}"),
            }
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// SUBSCRIBE_TRACKS の派生音声 PUBLISH が最初の Object に Audio Config を載せること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_sends_audio_publish_with_audio_config() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let publisher = RunningPublisher::start(peer_config_for_url(&url, TEST_AUDIO_ARGS));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }

        let (audio_request_id, audio) = recv_publish(&mut peer).await;
        assert_eq!(audio.track_name, AUDIO_TRACK_NAME.as_bytes().to_vec());
        assert_eq!(
            audio.parameters.subscribe_tracks_id(),
            Some(request_id),
            "音声の派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        let derived_alias = audio.track_alias;
        wait_for(peer.send_request_ok(audio_request_id))
            .await
            .expect("音声の派生 PUBLISH に PUBLISH_OK を返せること");

        let (catalog_request_id, _) = accept_publish(&mut peer).await;
        assert_ne!(catalog_request_id, audio_request_id);

        let mut found = false;
        for _ in 0..20 {
            let (track_alias, _, objects) = recv_subgroup(&mut peer).await;
            if track_alias != derived_alias {
                continue;
            }
            let Some(object) = objects.first() else {
                continue;
            };
            if decode_loc_properties(object).audio_config().is_some() {
                found = true;
                break;
            }
        }
        assert!(
            found,
            "派生音声 PUBLISH の最初の Object に PROP_AUDIO_CONFIG が載ること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// SUBSCRIBE_TRACKS の派生 SAP Type timeline PUBLISH が送られること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_sends_sap_timeline_publish() {
    run_with_timeout(async {
        const MP4_TIMESCALE: u32 = 90_000;
        const SAMPLE_DURATION: u32 = 3_000;
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
        ];
        let fixture = TempMp4::new("subscribe-tracks-sap");
        write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 MP4 のパスが UTF-8 であること");
        let config = peer_config_for_url(
            &url,
            &[
                "--input-mp4",
                fixture_path,
                "--packaging",
                "cmaf",
                "--sap-timeline",
            ],
        );
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[
                b"video".as_slice(),
                SAP_TIMELINE_TRACK_NAME.as_bytes(),
                MSF_CATALOG_TRACK_NAME,
            ],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }

        for expected_track in [
            b"video".to_vec(),
            SAP_TIMELINE_TRACK_NAME.as_bytes().to_vec(),
            MSF_CATALOG_TRACK_NAME.to_vec(),
        ] {
            let (publish_request_id, publish) = recv_publish(&mut peer).await;
            assert_eq!(
                publish.track_name, expected_track,
                "派生 PUBLISH が published track の順に届くこと"
            );
            assert_eq!(
                publish.parameters.subscribe_tracks_id(),
                Some(request_id),
                "SAP Type timeline を含む派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
            );
            wait_for(peer.send_request_ok(publish_request_id))
                .await
                .expect("派生 PUBLISH に PUBLISH_OK を返せること");
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// TRACK_PROPERTY_FILTER を通過する固定 Track にだけ派生 PUBLISH を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_track_property_filter_selects_passing_tracks() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        assert_eq!(
            peer.peer_max_filter_ranges(),
            Some(16),
            "moq-pub の SETUP に MAX_FILTER_RANGES=16 が載ること"
        );
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: one_parameter(max_cache_duration_filter_parameter(None)),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }

        let (derived_request_id, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"video",
            "MAX_CACHE_DURATION を持つ映像だけに派生 PUBLISH が届くこと"
        );
        assert_eq!(
            publish.parameters.subscribe_tracks_id(),
            Some(request_id),
            "派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "MAX_CACHE_DURATION を持たないカタログには派生 PUBLISH を送らないこと"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_response(request_id))
                .await
                .is_err(),
            "フィルタを通過しないカタログには PUBLISH_SKIPPED を送らないこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// TRACK_PROPERTY_FILTER を通過する動的 Track が Established になったら派生 PUBLISH を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_track_property_filter_selects_a_passing_dynamic_track() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: one_parameter(max_cache_duration_filter_parameter(Some(0))),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "フィルタ不通過の固定 Track へ派生 PUBLISH を送らないこと"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_response(request_id))
                .await
                .is_err(),
            "フィルタ不通過の固定 Track に PUBLISH_SKIPPED を送らないこと"
        );

        let (objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        let mut spec = dynamic_track_spec("camera", TrackDelivery::Subgroup, objects_rx);
        spec.track_properties = TrackProperties::new();
        spec.track_properties.push(TrackProperty {
            prop_type: PROP_MAX_CACHE_DURATION,
            value: TrackPropertyValue::VarInt(0),
        });
        commands
            .send(TrackCommand::Add(Box::new(spec)))
            .await
            .expect("動的 Track を追加できること");
        let (dynamic_request_id, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"camera",
            "動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");

        let (derived_request_id, derived) = recv_publish(&mut peer).await;
        assert_eq!(
            derived.track_name, b"camera",
            "フィルタを通過した動的 Track の派生 PUBLISH が届くこと"
        );
        assert_eq!(
            derived.parameters.subscribe_tracks_id(),
            Some(request_id),
            "派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        let derived_alias = derived.track_alias;
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        // フィルタを削除しても、既に PUBLISH した動的 Track は再 PUBLISH しない
        let update_request_id = peer
            .next_request_id()
            .expect("フィルタ削除の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_PROPERTY_FILTER,
                    value: MessageParameterValue::LengthPrefixed(Vec::new()),
                }),
            }),
        ))
        .await
        .expect("フィルタ削除の REQUEST_UPDATE を送れること");
        let _ = wait_for(peer.recv_response(request_id))
            .await
            .expect("フィルタ削除の応答を読めること");
        let mut re_published_camera = false;
        loop {
            let Ok(Ok(message)) =
                tokio::time::timeout(Duration::from_millis(200), peer.recv_request_start()).await
            else {
                break;
            };
            if let ControlMessage::Publish(publish) = message {
                if publish.track_name == b"camera" {
                    re_published_camera = true;
                }
                wait_for(peer.send_request_ok(publish.request_id))
                    .await
                    .expect("派生 PUBLISH に PUBLISH_OK を返せること");
            }
        }
        assert!(
            !re_published_camera,
            "既に PUBLISH した動的 Track をフィルタ削除で再 PUBLISH しないこと"
        );

        // フィルタ削除後も、既存の派生 PUBLISH 購読は維持されて Object を受け取る
        send_track_object(&objects_tx, 0, 0, b"after-filter").await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[derived_alias]).await;
        let (object, payload) = streams[0]
            .read_object()
            .await
            .expect("既存の派生 PUBLISH 購読に Object が届くこと");
        assert_eq!(object.object_id, 0, "Object ID が一致すること");
        assert_eq!(
            &payload[..],
            b"after-filter".as_slice(),
            "フィルタ削除後も既存の派生 PUBLISH 購読へ Object が届くこと"
        );
        drop(objects_tx);
        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// TRACK_PROPERTY_FILTER の Length 0 削除で、既存の未 PUBLISH Track を再評価して送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_track_property_filter_update_republishes_newly_passing_track() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        let _ = recv_catalog_object(&mut peer, CATALOG_TRACK_ALIAS).await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: one_parameter(max_cache_duration_filter_parameter(Some(0))),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "MAX_CACHE_DURATION が範囲外の間は派生 PUBLISH を送らないこと"
        );

        let (objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        let mut spec = dynamic_track_spec("camera", TrackDelivery::Subgroup, objects_rx);
        spec.track_properties = max_cache_duration_properties();
        commands
            .send(TrackCommand::Add(Box::new(spec)))
            .await
            .expect("動的 Track を追加できること");
        let (dynamic_request_id, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"camera",
            "動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "camera").await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "フィルタ不通過の動的 Track へ派生 PUBLISH を送らないこと"
        );

        let update_request_id = peer
            .next_request_id()
            .expect("フィルタ更新の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_PROPERTY_FILTER,
                    value: MessageParameterValue::LengthPrefixed(Vec::new()),
                }),
            }),
        ))
        .await
        .expect("フィルタ削除の REQUEST_UPDATE を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("フィルタ更新の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("フィルタ更新が REQUEST_OK で受理されること: {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_response(request_id))
                .await
                .is_err(),
            "フィルタ更新後も通過しない Track には PUBLISH_SKIPPED を送らないこと"
        );

        let mut found_camera = false;
        loop {
            let Ok(Ok(message)) =
                tokio::time::timeout(Duration::from_millis(200), peer.recv_request_start()).await
            else {
                break;
            };
            if let ControlMessage::Publish(publish) = message {
                if publish.track_name == b"camera" {
                    found_camera = true;
                }
                wait_for(peer.send_request_ok(publish.request_id))
                    .await
                    .expect("派生 PUBLISH に PUBLISH_OK を返せること");
            }
        }
        assert!(
            found_camera,
            "Length 0 のフィルタ削除で、既存の未 PUBLISH の動的 Track に PUBLISH が届くこと"
        );

        // フィルタ削除後に追加した動的 Track もフィルタなしとして PUBLISH される
        let (mic_objects_tx, mic_objects_rx) = tokio::sync::mpsc::channel(4);
        commands
            .send(TrackCommand::Add(Box::new(dynamic_track_spec(
                "mic",
                TrackDelivery::Subgroup,
                mic_objects_rx,
            ))))
            .await
            .expect("フィルタ削除後に動的 Track を追加できること");
        let (mic_request_id, mic_publish) = recv_publish(&mut peer).await;
        assert_eq!(
            mic_publish.track_name, b"mic",
            "動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(mic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (mic_derived_id, mic_derived) = recv_publish(&mut peer).await;
        assert_eq!(
            mic_derived.track_name, b"mic",
            "フィルタ削除後に追加した動的 Track の派生 PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(mic_derived_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        drop(mic_objects_tx);
        drop(objects_tx);
        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// core が自動拒否した SUBSCRIBE_TRACKS にアプリが追加で応答しないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_core_rejected_filter_does_not_send_extra_response() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        // MAX_FILTER_RANGES=16 を超える 17 range の TRACK_PROPERTY_FILTER は
        // core が INVALID_FILTER で自動拒否する
        let mut filter_bytes = vec![0, 0];
        for _ in 0..17 {
            filter_bytes.extend_from_slice(&[0, 0]);
        }
        let filter_parameters = one_parameter(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(filter_bytes),
        });
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: filter_parameters,
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        let error = expect_request_error(
            wait_for(peer.recv_response(request_id))
                .await
                .expect("core の REQUEST_ERROR を読めること"),
        );
        assert_eq!(
            error.error_code, REQUEST_INVALID_FILTER,
            "フィルタ付き SUBSCRIBE_TRACKS は INVALID_FILTER で拒否されること"
        );
        let extra =
            tokio::time::timeout(Duration::from_millis(100), peer.recv_response(request_id)).await;
        assert!(
            extra.is_err() || extra.expect("timeout でない場合は結果があること").is_err(),
            "アプリが追加の応答を送らないこと"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "拒否された要求では派生 PUBLISH を送らないこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// SUBSCRIBE_TRACKS の prefix が config.namespace の先頭と一致しないとき拒否すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_rejects_unknown_namespace_prefix() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(vec![b"other".to_vec()])
                    .expect("別 namespace を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        let error = expect_request_error(
            wait_for(peer.recv_response(request_id))
                .await
                .expect("SUBSCRIBE_TRACKS の応答を読めること"),
        );
        assert_eq!(
            error.error_code, REQUEST_DOES_NOT_EXIST,
            "一致しない prefix は DOES_NOT_EXIST で拒否すること"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "拒否した要求では派生 PUBLISH を送らないこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 派生 PUBLISH が REQUEST_ERROR で拒否されても既存の SUBSCRIBE 配信が続くこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_rejected_publish_keeps_existing_subscription() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // 既存の SUBSCRIBE で映像購読を確立する
        let subscribe_request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                request_id: subscribe_request_id,
                track_namespace: TrackNamespace::new(vec![b"moq".to_vec(), b"example".to_vec()])
                    .expect("namespace を作れること"),
                track_name: b"video".to_vec(),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE を送れること");
        let initial_alias = expect_subscribe_ok(
            wait_for(peer.recv_response(subscribe_request_id))
                .await
                .expect("SUBSCRIBE の応答を読めること"),
        )
        .track_alias;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        let (video_request_id, video) = recv_publish(&mut peer).await;
        assert_eq!(
            video.parameters.subscribe_tracks_id(),
            Some(request_id),
            "派生 PUBLISH に SUBSCRIBE_TRACKS_ID が載ること"
        );
        let derived_alias = video.track_alias;
        wait_for(peer.send_request_error(video_request_id, REQUEST_DOES_NOT_EXIST, 0, "rejected"))
            .await
            .expect("派生 PUBLISH に REQUEST_ERROR を返せること");

        // カタログの派生 PUBLISH は引き続き受理できる
        let (catalog_request_id, _) = accept_publish(&mut peer).await;
        assert_ne!(catalog_request_id, video_request_id);

        // 既存の SUBSCRIBE の alias へ映像が届き、拒否した派生 alias へは届かない
        wait_for(async {
            loop {
                let (track_alias, _, _) = recv_subgroup(&mut peer).await;
                assert_ne!(
                    track_alias, derived_alias,
                    "拒否した派生 PUBLISH の alias へ Object を送らないこと"
                );
                if track_alias == initial_alias {
                    return;
                }
            }
        })
        .await;

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 停止時に PUBLISH_OK 待ちの派生 PUBLISH へ PUBLISH_DONE を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_pending_publish_gets_publish_done_on_shutdown() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        let (video_request_id, _) = recv_publish(&mut peer).await;

        let peer_task = async {
            match wait_for(peer.recv_request_stream_message(video_request_id))
                .await
                .expect("PUBLISH_OK 待ちの PUBLISH 終端を読めること")
            {
                RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
                other => panic!("PUBLISH_DONE が届くこと: {other:?}"),
            }
        };
        let (result, ()) = tokio::join!(publisher.stop(), peer_task);
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 確立済み派生 PUBLISH の request stream が peer に終端されたとき購読を止めること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_peer_termination_stops_derived_publish() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let mut run_logs = subscribe_run_logs();
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        let (video_request_id, _) = recv_publish(&mut peer).await;
        wait_for(peer.send_request_ok(video_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");
        wait_for(peer.reset_accepted_request(video_request_id, 0x1))
            .await
            .expect("派生 PUBLISH の request stream に RESET_STREAM を送れること");
        wait_for_log(
            &mut run_logs,
            &format!("Peer terminated a subscription: request_id={video_request_id}"),
        )
        .await;

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 記録前の PUBLISH 失敗では PUBLISH_SKIPPED を送り、suffix を config.namespace から prefix を除いた値にすること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_sends_publish_skipped_with_namespace_suffix() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // control GOAWAY で session の移行を開始し、移行先の接続だけを確立して
        // PUBLISH_OK を待たせる。旧 session は残り、peer GOAWAY の状態になる
        wait_for(peer.send_goaway(url_b.into_bytes(), 5_000))
            .await
            .expect("control stream に GOAWAY を送れること");
        let _peer_b = accept_publisher(&mut server_b).await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(vec![b"moq".to_vec()])
                    .expect("prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }

        let skipped = wait_for(peer.recv_response(request_id))
            .await
            .expect("PUBLISH_SKIPPED を読めること");
        let ControlMessage::PublishSkipped(skipped) = skipped else {
            panic!("PUBLISH_SKIPPED が届くこと: {skipped:?}");
        };
        assert_eq!(
            skipped.track_namespace_suffix,
            namespace(&["example"]),
            "PUBLISH_SKIPPED の suffix が config.namespace から prefix を除いた残りになること"
        );
        assert_eq!(skipped.track_name, b"video");

        let skipped = wait_for(peer.recv_response(request_id))
            .await
            .expect("2 件目の PUBLISH_SKIPPED を読めること");
        let ControlMessage::PublishSkipped(skipped) = skipped else {
            panic!("2 件目の PUBLISH_SKIPPED が届くこと: {skipped:?}");
        };
        assert_eq!(
            skipped.track_namespace_suffix,
            namespace(&["example"]),
            "カタログの PUBLISH_SKIPPED にも同じ suffix が載ること"
        );
        assert_eq!(skipped.track_name, MSF_CATALOG_TRACK_NAME.to_vec());

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 配信中の track と同じ track 名で別の Track Namespace を指す SUBSCRIBE / FETCH が
/// REQUEST_ERROR (REQUEST_DOES_NOT_EXIST) になること
///
/// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): Track は Track Namespace と
/// Track Name の組で識別する。track 名だけで判定すると、別 namespace の要求に
/// 自分の namespace のコンテンツを返してしまう。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_for_another_namespace_are_rejected() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        let other_namespace = namespace(&["other", "example"]);

        // FETCH を先に検証する。SUBSCRIBE を先に送ると、Session が受信 SUBSCRIBE を
        // publisher 役の購読として索引するため、同じ track への後続 FETCH が
        // 「publish 実績の無い track」として Session に INVALID_RANGE で拒否され、
        // アプリの照合経路へ届かない
        let (_, accepted, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &other_namespace,
            b"video",
            MessageParameters::new(),
        )
        .await;
        assert!(accepted.is_none(), "別 namespace の FETCH は受理しないこと");
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_DOES_NOT_EXIST,
            "別 namespace の FETCH は DOES_NOT_EXIST で拒否すること"
        );

        let (accepted, response) = serve_subscribe(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &other_namespace,
            b"video",
            MessageParameters::new(),
        )
        .await;
        assert!(
            accepted.is_none(),
            "別 namespace の SUBSCRIBE は受理しないこと"
        );
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_DOES_NOT_EXIST,
            "別 namespace の SUBSCRIBE は DOES_NOT_EXIST で拒否すること"
        );
    })
    .await;
}

/// NEW_GROUP_REQUEST がエンコーダ経路 (live capture) の映像で受理されること
///
/// `serve_peer_request` は SUBSCRIBE の `NEW_GROUP_REQUEST`
/// (draft-ietf-moq-transport-23 §9.19.19) を、キーフレームを強制できる経路の映像
/// トラックで `GopTracker::request_new_group` へ配線する。受理されたかどうかは、
/// 直前の Group が最小長に達した後の入力フレームでキーフレーム要求が出るかで観測する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_group_request_is_accepted_for_live_video() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        state.started_video_group_id = Some(1);
        let _ = state.gop_tracker.observe_keyframe(0);
        let (accepted, response) = serve_subscribe(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            new_group_request_parameters(0),
        )
        .await;
        assert_eq!(
            accepted
                .expect("エンコーダ経路の映像 SUBSCRIBE は受理されること")
                .track,
            PublishedTrack::Video,
            "映像トラックとして受理されること"
        );
        assert_eq!(
            expect_subscribe_ok(response)
                .track_properties
                .dynamic_groups(),
            Some(1),
            "エンコーダ経路の映像は DYNAMIC_GROUPS=1 を告知すること"
        );
        // 直前の Group が最小長 (300 ms) に達したフレームでキーフレームを要求する
        assert!(
            state.gop_tracker.request_keyframe_if_due(300_000),
            "NEW_GROUP_REQUEST がキーフレーム要求として受理されること"
        );
    })
    .await;
}

/// NEW_GROUP_REQUEST が MP4 パススルーの映像では受理されないこと
///
/// MP4 / CMAF のパススルーはキーフレームを要求できないため、`NEW_GROUP_REQUEST` を
/// `GopTracker` へ配線しない。このテストは `serve_peer_request` だけを呼ぶため、
/// MP4 ファイルは開かない (パスは入力モードの判定にだけ使う)。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_group_request_is_not_accepted_for_mp4_passthrough() {
    run_with_timeout(async {
        let config = peer_config(&["--input-mp4", "input.mp4"]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        state.started_video_group_id = Some(1);
        let _ = state.gop_tracker.observe_keyframe(0);
        let (accepted, response) = serve_subscribe(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            new_group_request_parameters(0),
        )
        .await;
        assert_eq!(
            accepted
                .expect("MP4 パススルーの映像 SUBSCRIBE も受理されること")
                .track,
            PublishedTrack::Video
        );
        assert_eq!(
            expect_subscribe_ok(response)
                .track_properties
                .dynamic_groups(),
            None,
            "MP4 パススルーは DYNAMIC_GROUPS を告知しないこと"
        );
        assert!(
            !state.gop_tracker.request_keyframe_if_due(300_000),
            "MP4 パススルーでは NEW_GROUP_REQUEST を受け付けないこと"
        );
    })
    .await;
}

/// フィルタ付き / PAUSED=1 の SUBSCRIBE が受理され、Object がフィルタされること
///
/// draft-ietf-moq-transport-23 §3.3.3 (Combining Filters) は publisher に
/// 「すべてのフィルタを通過した Object だけを送る」MUST を課す。受信 SUBSCRIBE は
/// 明示的に拒否せず、`SubgroupWriter::write_object` の送信時評価で Object を
/// スキップする設計である。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filtered_and_paused_subscriptions_are_accepted_and_objects_are_filtered() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);

        // タイムスタンプ 1 つを持つ Object Properties
        let mut object_properties = LocProperties::new();
        object_properties.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1),
        });

        // (1) Location Filter: Start = {100, 1}。Object 0 は送らず Object 1 は送る
        let (accepted, response) = serve_subscribe(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            location_filter_parameters(LocationFilter::AbsoluteStart {
                start: Location {
                    group_id: 100,
                    object_id: 1,
                },
            }),
        )
        .await;
        let accepted = accepted.expect("フィルタ付き SUBSCRIBE は受理されること");
        expect_subscribe_ok(response);
        let mut writer = open_video_writer(&client, &accepted, 100).await;
        assert_eq!(
            wait_for(writer.write_object(&Bytes::from_static(b"filtered-out"), &object_properties))
                .await
                .expect("Object の送信判定ができること"),
            ObjectFilterOutcome::Skip,
            "Start Location より前の Object は送らないこと"
        );
        assert_eq!(
            wait_for(writer.write_object(&Bytes::from_static(b"kept"), &object_properties))
                .await
                .expect("Object の送信判定ができること"),
            ObjectFilterOutcome::Pass,
            "Start Location 以降の Object は送ること"
        );
        wait_for(writer.finish(client.subscription_filter_start(accepted.request_id)))
            .await
            .expect("Subgroup を終端できること");

        // peer が読む stream には Object 1 だけが載る (Object 0 はフィルタされた)
        let (track_alias, _, objects) = recv_subgroup(&mut peer).await;
        assert_eq!(
            track_alias, accepted.alias,
            "フィルタ付き購読の Track Alias で届くこと"
        );
        assert_eq!(objects.len(), 1, "フィルタを通過した Object だけが載ること");
        assert_eq!(
            objects[0].object_id, 1,
            "Start Location の Object ID が載ること"
        );

        // (2) PAUSED=1: 購読は受理されるが、どの Object も送らない
        let (accepted, response) = serve_subscribe(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            paused_parameters(1),
        )
        .await;
        let accepted = accepted.expect("PAUSED=1 の SUBSCRIBE は受理されること");
        expect_subscribe_ok(response);
        let mut writer = open_video_writer(&client, &accepted, 101).await;
        assert_eq!(
            wait_for(writer.write_object(&Bytes::from_static(b"paused"), &object_properties))
                .await
                .expect("Object の送信判定ができること"),
            ObjectFilterOutcome::Skip,
            "PAUSED=1 の購読には Object を送らないこと"
        );
        // 配送した Object が無いため、ストリームは RESET で閉じる (§11.3.2)。
        // writer の戻り値だけでなく、peer が受理した stream の終端種別を観測する
        wait_for(writer.finish(client.subscription_filter_start(accepted.request_id)))
            .await
            .expect("PAUSED 購読の Subgroup を終端できること");
        let mut paused_stream = wait_for(peer.accept_recv_stream())
            .await
            .expect("PAUSED 購読の uni stream を受理できること");
        match wait_for(paused_stream.receive_chunk())
            .await
            .expect("PAUSED 購読の uni stream を読めること")
        {
            RecvChunk::End(RequestStreamEnd::Reset { .. }) => {}
            RecvChunk::End(other) => {
                panic!("PAUSED の購読は RESET で閉じること: {other:?}")
            }
            RecvChunk::Data(_) => {
                panic!("PAUSED の購読では Object を送らないため data が届かないこと")
            }
        }
    })
    .await;
}

/// catalog の FETCH が Object / Empty / InvalidRange の各応答になること
///
/// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.2.1 (Fetch Object Delivery) /
/// §3.3.1 (Location Filters) の応答を、実 QUIC 上の request stream と応答 stream で固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_fetch_serves_object_empty_and_invalid_range() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        let catalog_location = state.catalog_location;
        let catalog_json = state.catalog_json.clone();

        // Object: catalog の Location を含む range
        let (request_id, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            MSF_CATALOG_TRACK_NAME,
            location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: 0,
                    object_id: 0,
                },
                end_group_delta: catalog_location.group_id,
                end_object: catalog_location.object_id,
            }),
        )
        .await;
        assert_eq!(
            expect_request_ok(response).parameters.largest_object(),
            Some((catalog_location.group_id, catalog_location.object_id)),
            "範囲内の Largest Object を LARGEST_OBJECT に載せること"
        );
        let entries = decode_fetch_stream(
            &wait_for(peer.recv_uni_data_stream())
                .await
                .expect("FETCH 応答 stream を読めること"),
            request_id,
        );
        assert_eq!(entries.len(), 1, "catalog の Object 1 件が載ること");
        assert_eq!(
            &entries[0].1[..],
            catalog_json.as_slice(),
            "publish しているカタログ JSON がそのまま返ること"
        );

        // Empty: catalog より前の range。FETCH_OK と FETCH_HEADER だけを返す
        let (request_id, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            MSF_CATALOG_TRACK_NAME,
            location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: 0,
                    object_id: 0,
                },
                end_group_delta: catalog_location.group_id - 1,
                end_object: u64::MAX,
            }),
        )
        .await;
        assert_eq!(
            expect_request_ok(response).parameters.largest_object(),
            None,
            "範囲外の Largest Object は載せないこと"
        );
        let entries = decode_fetch_stream(
            &wait_for(peer.recv_uni_data_stream())
                .await
                .expect("空の FETCH 応答 stream を読めること"),
            request_id,
        );
        assert!(entries.is_empty(), "Object を 1 件も載せないこと");

        // InvalidRange: Start がカタログの Location より後
        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            MSF_CATALOG_TRACK_NAME,
            location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: catalog_location.group_id + 1,
                    object_id: 0,
                },
                end_group_delta: 0,
                end_object: 0,
            }),
        )
        .await;
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_INVALID_RANGE,
            "範囲外の catalog FETCH は INVALID_RANGE で拒否すること"
        );
    })
    .await;
}

/// media の FETCH が unknown track / 未 cache の配信中 track / empty range /
/// descending group order / range filter の各応答になること
///
/// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.2.1 (Fetch Object Delivery) /
/// §3.3.2 (Range Filters) / §9.19.8 (GROUP ORDER Parameter) に基づく。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_fetch_serves_empty_range_and_rejects_unknown_and_unsupported_requests() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);

        // (1) 配信していない track 名: REQUEST_DOES_NOT_EXIST
        //
        // 配信中の track で 1 件も cache に入っていない場合を REQUEST_INVALID_RANGE に
        // する変更は別途対応の範囲であるため、ここでは未配信の track 名だけを検証する。
        // 未 cache の配信中 track のテストは、その変更の実装後に追加する。
        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            b"unknown",
            MessageParameters::new(),
        )
        .await;
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_DOES_NOT_EXIST,
            "配信していない track への FETCH は DOES_NOT_EXIST で拒否すること"
        );

        // (2) 配信中だが cache に Object を 1 件も入れていない track: INVALID_RANGE
        //
        // draft-ietf-moq-transport-23 §3.2 (Fetch) は、Object が publish されて
        // いない track への FETCH に INVALID_RANGE を返す MUST を課す。
        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            MessageParameters::new(),
        )
        .await;
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_INVALID_RANGE,
            "cache に Object が無い配信中 track への FETCH は INVALID_RANGE で拒否すること"
        );

        // (3) 同じ状態で GROUP_ORDER = Descending でも、Object が無いことを優先する
        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            group_order_parameters(0x02),
        )
        .await;
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_INVALID_RANGE,
            "Object が無い track では GROUP_ORDER より INVALID_RANGE を優先すること"
        );

        // 以降のケースで使う保持を 1 件だけ入れる。first_published は {10, 0} になる
        let mut cached_properties = LocProperties::new();
        cached_properties.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1),
        });
        state
            .media_cache
            .insert(
                &config.namespace,
                config.track_name.as_bytes(),
                Location {
                    group_id: 10,
                    object_id: 0,
                },
                &cached_properties,
                Bytes::from_static(b"cached"),
            )
            .expect("Object を保持できること");

        // (4) 保持より前の range: FETCH_OK と FETCH_HEADER だけを返す
        let (request_id, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: 0,
                    object_id: 0,
                },
                end_group_delta: 9,
                end_object: 10,
            }),
        )
        .await;
        expect_request_ok(response);
        let entries = decode_fetch_stream(
            &wait_for(peer.recv_uni_data_stream())
                .await
                .expect("空の FETCH 応答 stream を読めること"),
            request_id,
        );
        assert!(entries.is_empty(), "empty range では Object を載せないこと");

        // (5) GROUP_ORDER = Descending: 昇順の保持範囲を返さず REQUEST_NOT_SUPPORTED
        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            group_order_parameters(0x02),
        )
        .await;
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_NOT_SUPPORTED,
            "降順の GROUP_ORDER は NOT_SUPPORTED で拒否すること"
        );

        // (6) Range Filter 付き: フィルタ評価を持たないため REQUEST_NOT_SUPPORTED
        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            config.track_name.as_bytes(),
            subgroup_filter_parameters(),
        )
        .await;
        assert_eq!(
            expect_request_error(response).error_code,
            REQUEST_NOT_SUPPORTED,
            "range filter 付きの FETCH は NOT_SUPPORTED で拒否すること"
        );
    })
    .await;
}

/// `serve_fetch_entries` が End of Non-Existent Range / End of Unknown Range /
/// Object を正しい順序で書き、FIN で閉じること
///
/// End of Range は「直前に書いた entry の Location から自分の Location までの区間」を
/// 表す位置依存の表記である (draft-ietf-moq-transport-23 §11.4.2 (End of Range)) ため、
/// 並びを wire 上で固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_fetch_entries_writes_end_of_range_in_order_and_closes_with_fin() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);

        let end_location = Location {
            group_id: 2,
            object_id: 0,
        };
        let request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        let request = start_peer_request(
            &mut peer,
            &mut client,
            ControlMessage::Fetch(Fetch {
                request_id,
                track_namespace: config.namespace.clone(),
                track_name: b"video".to_vec(),
                parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                    start: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    end_group_delta: end_location.group_id,
                    end_object: end_location.object_id,
                }),
            }),
        )
        .await;
        let request_id = request.request_id;

        let object = CachedObject {
            location: end_location,
            has_properties: true,
            properties_data: vec![0x00],
            payload: b"entry".to_vec().into(),
        };
        let entries = [
            FetchResponseEntry::NonExistent(Location {
                group_id: 0,
                object_id: u64::MAX,
            }),
            FetchResponseEntry::Unknown(Location {
                group_id: 1,
                object_id: 0,
            }),
            FetchResponseEntry::Object(&object),
        ];
        wait_for(serve_fetch_entries(
            &mut client,
            request_id,
            b"video",
            end_location,
            Some(end_location),
            &entries,
        ))
        .await
        .expect("FETCH 応答を書けること");
        expect_request_ok(
            wait_for(peer.recv_response(request_id))
                .await
                .expect("FETCH_OK を読めること"),
        );
        let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
            .await
            .expect("FETCH 応答 stream を読めること");
        assert_eq!(
            end,
            RequestStreamEnd::Fin,
            "FETCH 応答 stream が FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert_eq!(
            entries.len(),
            3,
            "End of Non-Existent Range / End of Unknown Range / Object の 3 件"
        );
        match &entries[0].0 {
            DecodedFetchEntry::EndOfNonExistentRange {
                group_id,
                object_id,
            } => assert_eq!(
                (*group_id, *object_id),
                (0, u64::MAX),
                "存在しない範囲の終端が先頭に載ること"
            ),
            other => panic!("1 件目が End of Non-Existent Range であること: {other:?}"),
        }
        match &entries[1].0 {
            DecodedFetchEntry::EndOfUnknownRange {
                group_id,
                object_id,
            } => assert_eq!(
                (*group_id, *object_id),
                (1, 0),
                "不明な範囲の終端が 2 件目に載ること"
            ),
            other => panic!("2 件目が End of Unknown Range であること: {other:?}"),
        }
        match &entries[2] {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(
                    (object.group_id, object.object_id),
                    (2, 0),
                    "保持している Object が最後に載ること"
                );
                assert_eq!(&payload[..], b"entry".as_slice(), "payload が一致すること");
            }
            other => panic!("3 件目が Object であること: {other:?}"),
        }
    })
    .await;
}

/// Properties を持たない Object (LOCMAF) の FETCH 応答が Properties Length を載せないこと
///
/// draft-einarsson-moq-locmaf-02 §7: LOCMAF の Object payload は genBox / locmafHeader /
/// mdat だけで、Properties フィールドを運ばない。FETCH 応答でも保持した
/// `has_properties` に従い、Properties の無い Object として書く。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_fetch_entries_keeps_objects_without_properties() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);

        let location = Location {
            group_id: 2,
            object_id: 0,
        };
        let request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        let request = start_peer_request(
            &mut peer,
            &mut client,
            ControlMessage::Fetch(Fetch {
                request_id,
                track_namespace: config.namespace.clone(),
                track_name: b"video".to_vec(),
                parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                    start: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    end_group_delta: location.group_id,
                    end_object: location.object_id,
                }),
            }),
        )
        .await;
        let request_id = request.request_id;

        let object = CachedObject {
            location,
            has_properties: false,
            properties_data: Vec::new(),
            payload: b"locmaf-object".to_vec().into(),
        };
        wait_for(serve_fetch_entries(
            &mut client,
            request_id,
            b"video",
            location,
            Some(location),
            &[FetchResponseEntry::Object(&object)],
        ))
        .await
        .expect("FETCH 応答を書けること");
        expect_request_ok(
            wait_for(peer.recv_response(request_id))
                .await
                .expect("FETCH_OK を読めること"),
        );
        let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
            .await
            .expect("FETCH 応答 stream を読めること");
        assert_eq!(
            end,
            RequestStreamEnd::Fin,
            "FETCH 応答 stream が FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert_eq!(entries.len(), 1, "Object 1 件が載ること");
        match &entries[0] {
            (DecodedFetchEntry::Object(object), payload) => {
                assert!(
                    object.properties_bytes.is_none(),
                    "Properties を持たない Object は Properties フィールドも載せないこと"
                );
                assert_eq!(
                    &payload[..],
                    b"locmaf-object",
                    "payload が保持したバイト列と同じであること"
                );
            }
            other => panic!("Object 以外の entry が載らないこと: {other:?}"),
        }
    })
    .await;
}

/// TRACK_PROPERTY_FILTER 不通過の PUBLISH は LocalFilterMismatch として区別されること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_publish_track_reports_local_filter_mismatch() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: config.namespace.clone(),
                parameters: one_parameter(max_cache_duration_filter_parameter(Some(0))),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        loop {
            match wait_for(client.next_event())
                .await
                .expect("SUBSCRIBE_TRACKS の受理イベントを取得できること")
            {
                Some(ClientEvent::Session(SessionEvent::SubscribeTracksReceived { .. })) => break,
                Some(_) => continue,
                None => panic!("SUBSCRIBE_TRACKS の受理前に session が終了しました"),
            }
        }

        let parameters = one_parameter(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(request_id),
        });
        let mut properties = TrackProperties::new();
        properties.push(TrackProperty {
            prop_type: PROP_MAX_CACHE_DURATION,
            value: TrackPropertyValue::VarInt(60_000),
        });
        let result = client
            .send_publish_track(
                config.namespace.clone(),
                b"camera".to_vec(),
                42,
                parameters,
                properties,
            )
            .await;
        match result {
            Err(tokio_moq::error::SendPublishTrackError::SendRequest(
                shiguredo_moqt::session::types::SendRequestError::LocalFilterMismatch,
            )) => {}
            other => panic!("LocalFilterMismatch が返ること: {other:?}"),
        }
    })
    .await;
}

/// フィルタ更新と PUBLISH_OK が競合しても LocalFilterMismatch で PUBLISH_SKIPPED を送らず、
/// その後フィルタを緩めると再び PUBLISH が送られること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_filter_mismatch_does_not_send_publish_skipped_and_retries_after_relax() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: one_parameter(max_cache_duration_filter_parameter(None)),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        // 初期フィルタを通過する固定 Track (MAX_CACHE_DURATION を持つ映像) の
        // 派生 PUBLISH を確立する
        let (derived_request_id, _) = recv_publish(&mut peer).await;
        wait_for(peer.send_request_ok(derived_request_id))
            .await
            .expect("固定 Track の派生 PUBLISH に PUBLISH_OK を返せること");

        let (objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        let mut spec = dynamic_track_spec("camera", TrackDelivery::Subgroup, objects_rx);
        spec.track_properties = max_cache_duration_properties();
        commands
            .send(TrackCommand::Add(Box::new(spec)))
            .await
            .expect("動的 Track を追加できること");
        let (dynamic_request_id, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"camera",
            "動的 Track の PUBLISH が届くこと"
        );

        // PUBLISH_OK とフィルタ更新を同時に送る。Session がフィルタを先に更新してから
        // アプリが古いフィルタで派生 PUBLISH を試みる競合が起きても、PUBLISH_SKIPPED を
        // 送らずに要求の状態を更新しないことを確かめる
        let tighten_id = peer
            .next_request_id()
            .expect("フィルタ更新の Request ID を採番できること");
        wait_for(peer.send_request_ok_and_opened_request_message(
            dynamic_request_id,
            request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: tighten_id,
                parameters: one_parameter(max_cache_duration_filter_parameter(Some(0))),
            }),
        ))
        .await
        .expect("PUBLISH_OK とフィルタ更新を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("フィルタ更新の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("フィルタ更新が REQUEST_OK で受理されること: {other:?}"),
        }
        // 競合の結果として PUBLISH が届いた場合は受理する。LocalFilterMismatch で
        // PUBLISH を送らなかった場合も含め、PUBLISH_SKIPPED は届かないことを確かめる
        let mut camera_published = false;
        loop {
            let Ok(Ok(message)) =
                tokio::time::timeout(Duration::from_millis(200), peer.recv_request_start()).await
            else {
                break;
            };
            if let ControlMessage::Publish(publish) = message {
                if publish.track_name == b"camera" {
                    camera_published = true;
                }
                wait_for(peer.send_request_ok(publish.request_id))
                    .await
                    .expect("派生 PUBLISH に PUBLISH_OK を返せること");
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_response(request_id))
                .await
                .is_err(),
            "LocalFilterMismatch でも PUBLISH_SKIPPED を送らないこと"
        );

        // フィルタ不通過のまま追加した別の動的 Track を用意する
        let (second_objects_tx, second_objects_rx) = tokio::sync::mpsc::channel(4);
        let mut second_spec =
            dynamic_track_spec("camera2", TrackDelivery::Subgroup, second_objects_rx);
        second_spec.track_properties = max_cache_duration_properties();
        commands
            .send(TrackCommand::Add(Box::new(second_spec)))
            .await
            .expect("2 つ目の動的 Track を追加できること");
        let (second_request_id, second_publish) = recv_publish(&mut peer).await;
        assert_eq!(
            second_publish.track_name, b"camera2",
            "2 つ目の動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(second_request_id))
            .await
            .expect("2 つ目の動的 Track の PUBLISH に PUBLISH_OK を返せること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "フィルタ不通過の 2 つ目の動的 Track へ派生 PUBLISH を送らないこと"
        );

        // フィルタを緩めると、未 PUBLISH の動的 Track に再び PUBLISH が送られる
        let relax_id = peer
            .next_request_id()
            .expect("フィルタ削除の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: relax_id,
                parameters: one_parameter(MessageParameter {
                    param_type: PARAM_TRACK_PROPERTY_FILTER,
                    value: MessageParameterValue::LengthPrefixed(Vec::new()),
                }),
            }),
        ))
        .await
        .expect("フィルタ削除の REQUEST_UPDATE を送れること");
        match wait_for(peer.recv_response(request_id))
            .await
            .expect("フィルタ削除の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("フィルタ削除が REQUEST_OK で受理されること: {other:?}"),
        }
        // フィルタ削除では、未 PUBLISH のカタログと動的 Track に派生 PUBLISH が送られる。
        // 既に PUBLISH した camera は再送されず、LocalFilterMismatch で未送信だった場合は
        // ここで再び PUBLISH される
        let mut camera2_published = false;
        let mut camera_after_relax = false;
        loop {
            let (derived_request_id, derived) = recv_publish(&mut peer).await;
            wait_for(peer.send_request_ok(derived_request_id))
                .await
                .expect("派生 PUBLISH に PUBLISH_OK を返せること");
            if derived.track_name == b"camera2" {
                camera2_published = true;
            }
            if derived.track_name == b"camera" {
                camera_after_relax = true;
            }
            if camera2_published && (camera_published || camera_after_relax) {
                break;
            }
        }
        assert!(
            !(camera_published && camera_after_relax),
            "既に PUBLISH した camera をフィルタ削除で再 PUBLISH しないこと"
        );
        if !camera_published {
            assert!(
                camera_after_relax,
                "LocalFilterMismatch で未送信だった camera がフィルタ削除後に PUBLISH されること"
            );
        }
        drop(second_objects_tx);
        drop(objects_tx);
        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 受信 SUBSCRIBE と REQUEST_UPDATE の OBJECTID_FILTER が Object を選別すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn received_subscribe_and_update_evaluate_object_id_filter() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let (publish_request_id, publish, objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        let publish_alias = publish.track_alias;
        wait_for(peer.send_request_ok(publish_request_id))
            .await
            .expect("PUBLISH_OK を返せること");
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "camera").await;

        let subscribe_request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                request_id: subscribe_request_id,
                track_namespace: namespace.clone(),
                track_name: b"camera".to_vec(),
                parameters: one_parameter(object_id_filter_parameter_with_end(Some(0))),
            })),
        )
        .await
        .expect("OBJECTID_FILTER 付き SUBSCRIBE を送れること");
        let subscribe_alias = expect_subscribe_ok(
            wait_for(peer.recv_response(subscribe_request_id))
                .await
                .expect("SUBSCRIBE_OK を読めること"),
        )
        .track_alias;
        assert_ne!(
            publish_alias, subscribe_alias,
            "PUBLISH と SUBSCRIBE の alias が異なること"
        );

        send_track_object(&objects_tx, 0, 0, b"zero").await;
        send_track_object(&objects_tx, 0, 1, b"one").await;
        send_track_object(&objects_tx, 0, 2, b"two").await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[publish_alias, subscribe_alias]).await;
        let subscribe_stream = &mut streams[1];
        let (first, _) = subscribe_stream
            .read_object()
            .await
            .expect("OBJECTID_FILTER を通過する Object 0 が届くこと");
        assert_eq!(first.object_id, 0, "通過する Object は Object 0 であること");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), subscribe_stream.read_object())
                .await
                .is_err(),
            "OBJECTID_FILTER を通過しない Object 1 は届かないこと"
        );

        let update_request_id = peer
            .next_request_id()
            .expect("REQUEST_UPDATE の Request ID を採番できること");
        wait_for(peer.send_opened_request_message(
            subscribe_request_id,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: update_request_id,
                parameters: one_parameter(object_id_filter_parameter_with_end(Some(1))),
            }),
        ))
        .await
        .expect("OBJECTID_FILTER 更新を送れること");
        let _ = wait_for(peer.recv_response(subscribe_request_id))
            .await
            .expect("REQUEST_UPDATE の応答を読めること");

        send_track_object(&objects_tx, 1, 0, b"zero").await;
        send_track_object(&objects_tx, 1, 1, b"one").await;
        send_track_object(&objects_tx, 1, 2, b"two").await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[publish_alias, subscribe_alias]).await;
        let subscribe_stream = &mut streams[1];
        let (first, _) = subscribe_stream
            .read_object()
            .await
            .expect("更新後に Object 0 が届くこと");
        assert_eq!(first.object_id, 0, "更新後に Object 0 が届くこと");
        let (second, _) = subscribe_stream
            .read_object()
            .await
            .expect("更新後に Object 1 が届くこと");
        assert_eq!(second.object_id, 1, "更新後に Object 1 が届くこと");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), subscribe_stream.read_object())
                .await
                .is_err(),
            "更新後も OBJECTID_FILTER を通過しない Object 2 は届かないこと"
        );

        drop(objects_tx);
        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// Range Filter 付きの catalog fill fetch は reset で拒否すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_fill_fetch_with_range_filter_is_rejected() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        let catalog_location = state.catalog_location;
        let catalog_json = state.catalog_json.clone();
        let catalog_request_id = publish_track_for_test(
            &mut peer,
            &mut client,
            &config,
            MSF_CATALOG_TRACK_NAME,
            CATALOG_TRACK_ALIAS,
        )
        .await;
        let no_properties = LocProperties::new();
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            catalog_request_id,
            CATALOG_TRACK_ALIAS,
            catalog_location.group_id,
            false,
            &[(catalog_json.as_slice(), &no_properties)],
        )
        .await;

        let mut inner =
            location_filter_parameters(LocationFilter::RelativeGroup { start_group: 1 });
        inner.push(object_id_filter_parameter());
        let mut parameters = location_filter_parameters(LocationFilter::NextObject);
        parameters.merge_from(&fill_parameters(inner));
        let (request_id, _, _, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            MSF_CATALOG_TRACK_NAME,
            parameters,
        )
        .await;
        let entries = decode_fetch_stream(&bytes, request_id);
        assert!(
            entries.is_empty(),
            "Range Filter 付きの catalog fill fetch は Object entry を送らないこと"
        );
        assert!(
            matches!(stream_end, RequestStreamEnd::Reset { .. }),
            "Range Filter 付きの catalog fill fetch は reset で拒否されること: {stream_end:?}"
        );
    })
    .await;
}

/// Range Filter 付きの catalog FETCH は FETCH_OK を送る前に拒否すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_fetch_with_range_filter_is_not_supported() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);

        let (_, _, response) = serve_fetch(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            &config.namespace,
            MSF_CATALOG_TRACK_NAME,
            one_parameter(object_id_filter_parameter()),
        )
        .await;
        let error = expect_request_error(response);
        assert_eq!(
            error.error_code, REQUEST_NOT_SUPPORTED,
            "Range Filter 付きの catalog FETCH は NOT_SUPPORTED で拒否されること"
        );
    })
    .await;
}

/// Range Filter 付きの fill fetch は reset で拒否すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fill_fetch_with_range_filter_is_rejected() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        let video_request_id =
            publish_track_for_test(&mut peer, &mut client, &config, b"video", VIDEO_TRACK_ALIAS)
                .await;
        let properties = LocProperties::new();
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            video_request_id,
            VIDEO_TRACK_ALIAS,
            0,
            true,
            &[(b"video-0".as_slice(), &properties)],
        )
        .await;

        let mut inner =
            location_filter_parameters(LocationFilter::RelativeGroup { start_group: 1 });
        inner.push(object_id_filter_parameter());
        let mut parameters = location_filter_parameters(LocationFilter::NextObject);
        parameters.merge_from(&fill_parameters(inner));
        let (request_id, _, _, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            b"video",
            parameters,
        )
        .await;
        let entries = decode_fetch_stream(&bytes, request_id);
        assert!(
            entries.is_empty(),
            "Range Filter 付きの media fill fetch は Object entry を送らないこと"
        );
        assert!(
            matches!(stream_end, RequestStreamEnd::Reset { .. }),
            "Range Filter 付きの fill fetch は reset で拒否されること: {stream_end:?}"
        );
    })
    .await;
}

/// 映像 / 音声の fill fetch が現在 Group の Object を返して FIN で閉じること
///
/// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.4.1 / §9.19.15:
/// SUBSCRIBE の外側 LOCATION_FILTER が Next Object でも、FILL_PARAMETERS 内側の
/// LOCATION_FILTER が RelativeGroup StartGroup=1 なら現在 Group の先頭から Largest
/// Object までが fill range になる。LOC の映像 Object は Properties 付き、LOCMAF の
/// 音声 Object は Properties なし (保持した形のまま) で返る。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_fill_fetch_serves_video_and_audio_objects() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);

        // 映像と音声の PUBLISH を受理させる
        let video_request_id = publish_track_for_test(
            &mut peer,
            &mut client,
            &config,
            b"video",
            VIDEO_TRACK_ALIAS,
        )
        .await;
        let audio_request_id = publish_track_for_test(
            &mut peer,
            &mut client,
            &config,
            AUDIO_TRACK_NAME.as_bytes(),
            AUDIO_TRACK_ALIAS,
        )
        .await;

        // 映像: 古い Group 9 と現在 Group 10 の Object を LOC Properties 付きで publish する
        let mut video_properties = LocProperties::new();
        video_properties.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1_000),
        });
        let video_properties_data = video_properties
            .encode()
            .expect("テスト用の LOC Properties を encode できること");
        let old_payload = b"old-group";
        let video0 = b"video-0";
        let video1 = b"video-1";
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            video_request_id,
            VIDEO_TRACK_ALIAS,
            9,
            true,
            &[(old_payload.as_slice(), &video_properties)],
        )
        .await;
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            video_request_id,
            VIDEO_TRACK_ALIAS,
            10,
            true,
            &[
                (video0.as_slice(), &video_properties),
                (video1.as_slice(), &video_properties),
            ],
        )
        .await;
        for (location, payload) in [
            (
                Location {
                    group_id: 9,
                    object_id: 0,
                },
                old_payload.as_slice(),
            ),
            (
                Location {
                    group_id: 10,
                    object_id: 0,
                },
                video0.as_slice(),
            ),
            (
                Location {
                    group_id: 10,
                    object_id: 1,
                },
                video1.as_slice(),
            ),
        ] {
            state
                .media_cache
                .insert(
                    &config.namespace,
                    b"video",
                    location,
                    &video_properties,
                    Bytes::copy_from_slice(payload),
                )
                .expect("映像 Object を保持できること");
        }

        // 音声: LOCMAF 相当 (Properties フィールドなし) の Object を Group 20 で publish する
        let audio_properties = LocProperties::new();
        let audio0 = b"audio-0";
        let audio1 = b"audio-1";
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            audio_request_id,
            AUDIO_TRACK_ALIAS,
            20,
            false,
            &[
                (audio0.as_slice(), &audio_properties),
                (audio1.as_slice(), &audio_properties),
            ],
        )
        .await;
        for (location, payload) in [
            (
                Location {
                    group_id: 20,
                    object_id: 0,
                },
                audio0.as_slice(),
            ),
            (
                Location {
                    group_id: 20,
                    object_id: 1,
                },
                audio1.as_slice(),
            ),
        ] {
            state.media_cache.insert_without_properties(
                &config.namespace,
                AUDIO_TRACK_NAME.as_bytes(),
                location,
                Bytes::copy_from_slice(payload),
            );
        }

        // 映像の fill: 外側は Next Object、内側は Relative Start Group=1 (現在 Group)
        let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            b"video",
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::RelativeGroup { start_group: 1 },
            ),
        )
        .await;
        assert_eq!(
            (start, end),
            (
                Location {
                    group_id: 10,
                    object_id: 0,
                },
                Location {
                    group_id: 10,
                    object_id: 1,
                },
            ),
            "fill range が現在 Group の先頭から Largest Object までになること"
        );
        assert_eq!(
            stream_end,
            RequestStreamEnd::Fin,
            "fill fetch stream が FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert_eq!(entries.len(), 2, "現在 Group の Object 2 件だけが載ること");
        for (index, (expected_payload, expected_object_id)) in
            [(video0.as_slice(), 0u64), (video1.as_slice(), 1u64)]
                .into_iter()
                .enumerate()
        {
            match &entries[index] {
                (DecodedFetchEntry::Object(object), payload) => {
                    assert_eq!(
                        (object.group_id, object.object_id),
                        (10, expected_object_id),
                        "現在 Group の Object だけが載ること"
                    );
                    assert_eq!(
                        object.properties_bytes.as_deref(),
                        Some(&video_properties_data[..]),
                        "LOC の Object は Properties 付きで書くこと"
                    );
                    assert_eq!(
                        &payload[..],
                        expected_payload,
                        "保持した payload と同じであること"
                    );
                }
                other => panic!("Object の entry であること: {other:?}"),
            }
        }

        // 音声の fill: 同じく現在 Group の先頭から Largest Object まで
        let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            AUDIO_TRACK_NAME.as_bytes(),
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::RelativeGroup { start_group: 1 },
            ),
        )
        .await;
        assert_eq!(
            (start, end),
            (
                Location {
                    group_id: 20,
                    object_id: 0,
                },
                Location {
                    group_id: 20,
                    object_id: 1,
                },
            ),
            "音声の fill range が現在 Group の先頭から Largest Object までになること"
        );
        assert_eq!(
            stream_end,
            RequestStreamEnd::Fin,
            "音声の fill fetch stream が FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert_eq!(entries.len(), 2, "音声の Object 2 件が載ること");
        for (index, (expected_payload, expected_object_id)) in
            [(audio0.as_slice(), 0u64), (audio1.as_slice(), 1u64)]
                .into_iter()
                .enumerate()
        {
            match &entries[index] {
                (DecodedFetchEntry::Object(object), payload) => {
                    assert_eq!(
                        (object.group_id, object.object_id),
                        (20, expected_object_id),
                        "音声の Object が載ること"
                    );
                    assert!(
                        object.properties_bytes.is_none(),
                        "Properties を持たない LOCMAF の Object は Properties フィールドも載せないこと"
                    );
                    assert_eq!(
                        &payload[..],
                        expected_payload,
                        "音声の payload が一致すること"
                    );
                }
                other => panic!("Object の entry であること: {other:?}"),
            }
        }
    })
    .await;
}

/// カタログの fill fetch が従来どおりカタログ Object を返し、範囲外は reset すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_fill_fetch_serves_catalog_and_rejects_out_of_range() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);
        let catalog_location = state.catalog_location;
        let catalog_json = state.catalog_json.clone();

        // カタログ track を publish し、現在のカタログ Object を Session に観測させる
        let catalog_request_id = publish_track_for_test(
            &mut peer,
            &mut client,
            &config,
            MSF_CATALOG_TRACK_NAME,
            CATALOG_TRACK_ALIAS,
        )
        .await;
        let no_properties = LocProperties::new();
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            catalog_request_id,
            CATALOG_TRACK_ALIAS,
            catalog_location.group_id,
            false,
            &[(catalog_json.as_slice(), &no_properties)],
        )
        .await;

        // カタログの Location を含む fill: 従来どおりカタログ Object 1 件を返す
        let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            MSF_CATALOG_TRACK_NAME,
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::RelativeGroup { start_group: 1 },
            ),
        )
        .await;
        assert_eq!(
            (start, end),
            (catalog_location, catalog_location),
            "fill range がカタログの Location を含むこと"
        );
        assert_eq!(
            stream_end,
            RequestStreamEnd::Fin,
            "カタログ fill が FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert_eq!(entries.len(), 1, "カタログ Object 1 件が載ること");
        match &entries[0] {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(
                    (object.group_id, object.object_id),
                    (catalog_location.group_id, catalog_location.object_id),
                    "カタログの Location に載ること"
                );
                assert!(
                    object.properties_bytes.is_none(),
                    "カタログ Object は Properties なしで書くこと"
                );
                assert_eq!(
                    &payload[..],
                    catalog_json.as_slice(),
                    "カタログ JSON がそのまま返ること"
                );
            }
            other => panic!("Object の entry であること: {other:?}"),
        }

        // カタログの Location を含まない fill: 応答できないため reset する
        let (_, _, _, _, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            MSF_CATALOG_TRACK_NAME,
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::AbsoluteRangeWithEnd {
                    start: Location {
                        group_id: catalog_location.group_id - 1,
                        object_id: 0,
                    },
                    end_group_delta: 0,
                    end_object: 0,
                },
            ),
        )
        .await;
        assert!(
            matches!(
                stream_end,
                RequestStreamEnd::Reset {
                    error_code: Some(STREAM_INTERNAL_ERROR),
                    ..
                }
            ),
            "範囲外のカタログ fill は INTERNAL_ERROR で reset すること: {stream_end:?}"
        );
    })
    .await;
}

/// media の fill fetch が plan の各判定に従って reset / 空応答 / Unknown になること
///
/// - NoPublishedObjects: cache に Object が無い -> reset (FETCH の INVALID_RANGE 相当)
/// - UnsupportedGroupOrder: 降順 GROUP_ORDER -> reset (FETCH の NOT_SUPPORTED 相当)
/// - EmptyRange: 保持より前の範囲 -> FETCH_HEADER だけを書いて FIN
/// - AllUnknown: evict 済み範囲 -> End of Unknown Range を書いて FIN
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_fill_fetch_handles_rejected_empty_and_unknown_ranges() {
    run_with_timeout(async {
        let config = peer_config(&[]);
        let mut server = start_peer_server().await;
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        drop(server);
        let mut state = ServeState::new(&config);

        let video_request_id =
            publish_track_for_test(&mut peer, &mut client, &config, b"video", VIDEO_TRACK_ALIAS)
                .await;
        let mut video_properties = LocProperties::new();
        video_properties.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1),
        });
        let payload = b"video-0";
        write_published_subgroup_for_test(
            &mut peer,
            &client,
            video_request_id,
            VIDEO_TRACK_ALIAS,
            10,
            true,
            &[(&payload[..], &video_properties)],
        )
        .await;

        // (1) NoPublishedObjects: Session は Largest Object を観測しているが cache は空
        let (_, _, _, _, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            b"video",
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::RelativeGroup { start_group: 1 },
            ),
        )
        .await;
        assert!(
            matches!(
                stream_end,
                RequestStreamEnd::Reset {
                    error_code: Some(STREAM_INTERNAL_ERROR),
                    ..
                }
            ),
            "cache に Object が無い fill は reset すること: {stream_end:?}"
        );

        // 以降のケース用に Object を保持する
        state
            .media_cache
            .insert(
                &config.namespace,
                b"video",
                Location {
                    group_id: 10,
                    object_id: 0,
                },
                &video_properties,
                Bytes::copy_from_slice(payload),
            )
            .expect("映像 Object を保持できること");

        // (2) UnsupportedGroupOrder: 購読の GROUP_ORDER が Descending
        let (_, _, _, _, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            b"video",
            with_fill_location_filter(
                group_order_parameters(0x02),
                LocationFilter::RelativeGroup { start_group: 1 },
            ),
        )
        .await;
        assert!(
            matches!(
                stream_end,
                RequestStreamEnd::Reset {
                    error_code: Some(STREAM_INTERNAL_ERROR),
                    ..
                }
            ),
            "降順 GROUP_ORDER の fill は reset すること: {stream_end:?}"
        );

        // (3) EmptyRange: 保持より前の範囲 -> FETCH_HEADER だけ書いて FIN
        let (request_id, start, end, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            b"video",
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::AbsoluteRangeWithEnd {
                    start: Location {
                        group_id: 4,
                        object_id: 0,
                    },
                    end_group_delta: 1,
                    end_object: 0,
                },
            ),
        )
        .await;
        assert_eq!(
            (start, end),
            (
                Location {
                    group_id: 4,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
            "要求した range が fill range になること"
        );
        assert_eq!(
            stream_end,
            RequestStreamEnd::Fin,
            "空 range の fill は FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert!(
            entries.is_empty(),
            "空 range では Object も End of Range も載せないこと"
        );

        // (4) AllUnknown: 期限切れで evict 後の範囲 -> End of Unknown Range を書いて FIN
        state.media_cache.tick(u64::MAX);
        let (request_id, _, _, bytes, stream_end) = subscribe_fill_and_receive(
            &mut peer,
            &mut client,
            &mut state,
            &config,
            b"video",
            with_fill_location_filter(
                location_filter_parameters(LocationFilter::NextObject),
                LocationFilter::RelativeGroup { start_group: 1 },
            ),
        )
        .await;
        assert_eq!(
            stream_end,
            RequestStreamEnd::Fin,
            "AllUnknown の fill は FIN で閉じること"
        );
        let entries = decode_fetch_stream(&bytes, request_id);
        assert_eq!(entries.len(), 1, "End of Unknown Range が 1 件載ること");
        match &entries[0].0 {
            DecodedFetchEntry::EndOfUnknownRange {
                group_id,
                object_id,
            } => {
                assert_eq!(
                    (*group_id, *object_id),
                    (10, 0),
                    "要求 range の終端が End of Unknown Range になること"
                );
            }
            other => panic!("End of Unknown Range であること: {other:?}"),
        }
    })
    .await;
}

/// `run` を `--input-mp4` で起動し、映像の全 Object に PROP_TIMESCALE が付き、
/// PTS の間隔が入力トラックの timescale 単位のサンプル尺と一致すること
///
/// MP4 パススルーは入力サンプルの PTS をそのまま TIMESTAMP に載せ、入力トラックの
/// timescale を PROP_TIMESCALE に載せる。実際に配信された Subgroup stream の
/// Properties のバイト列で固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_mp4_passthrough_publishes_timescale_and_pts_intervals() {
    run_with_timeout(async {
        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺 (MP4_TIMESCALE 単位)
        const SAMPLE_DURATION: u32 = 3_000;
        /// 入力 MP4 の映像サンプル数
        const SAMPLE_COUNT: usize = 4;

        let fixture = TempMp4::new("timescale");
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
            (false, SAMPLE_DURATION, &[0x32, 0x02]),
        ];
        write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 MP4 のパスが UTF-8 であること");
        let config = peer_config_for_url(&url, &["--input-mp4", fixture_path]);
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        let request_ids =
            accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;
        assert!(
            !request_ids.contains_key(AUDIO_TRACK_NAME.as_bytes()),
            "MP4 パススルーは音声を PUBLISH しないこと"
        );

        // 最初の映像 Group (1 キーフレーム間隔) を読む
        let (group_id, objects) = recv_video_subgroup(&mut peer).await;
        assert_eq!(
            objects.len(),
            SAMPLE_COUNT,
            "1 つの Group に全サンプルが載ること: group={group_id}"
        );
        let mut timestamps = Vec::new();
        for object in &objects {
            let properties = decode_loc_properties(object);
            assert_eq!(
                properties.timescale(),
                Some(u64::from(MP4_TIMESCALE)),
                "映像の全 Object に入力トラックの timescale を載せること: object={}",
                object.object_id
            );
            timestamps.push(
                properties
                    .timestamp()
                    .expect("映像の全 Object に TIMESTAMP が載ること"),
            );
        }
        assert_eq!(
            timestamps,
            (0..SAMPLE_COUNT)
                .map(|index| u64::from(SAMPLE_DURATION) * index as u64)
                .collect::<Vec<_>>(),
            "PTS が入力サンプルのタイムスタンプそのものであること"
        );
        for pair in timestamps.windows(2) {
            assert_eq!(
                pair[1] - pair[0],
                u64::from(SAMPLE_DURATION),
                "PTS の間隔が入力トラックの timescale 単位のサンプル尺と一致すること"
            );
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// PUBLISH_NAMESPACE がすべての PUBLISH の後に送られること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_all_tracks_announces_namespace_after_tracks() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(&url, &["--no-audio"]);
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        let namespace = config.namespace.clone();

        let peer_task = async {
            let (video_request_id, video) = accept_publish(&mut peer).await;
            assert_eq!(
                video.track_name,
                b"video".to_vec(),
                "最初に映像 PUBLISH が届くこと"
            );
            let (catalog_request_id, catalog) = accept_publish(&mut peer).await;
            assert_eq!(
                catalog.track_name,
                MSF_CATALOG_TRACK_NAME.to_vec(),
                "次にカタログ PUBLISH が届くこと"
            );
            let namespace_request_id = accept_publish_namespace(&mut peer).await;
            (
                peer,
                (video_request_id, catalog_request_id, namespace_request_id),
            )
        };
        let (published, (peer, ids)) = tokio::join!(
            publish_all_tracks(&mut client, &config, &namespace),
            peer_task
        );
        let _peer = peer;
        let (video_request_id, catalog_request_id, namespace_request_id) = ids;
        let published = published.expect("すべての PUBLISH と PUBLISH_NAMESPACE が成立すること");
        assert_eq!(published.video, Some(video_request_id));
        assert_eq!(published.audio, None);
        assert_eq!(published.sap_timeline, None);
        assert_eq!(published.catalog, catalog_request_id);
        assert_eq!(
            published.namespace,
            Some(namespace_request_id),
            "PUBLISH の後に PUBLISH_NAMESPACE が送られること"
        );
    })
    .await;
}

/// catalog の REQUEST_OK を待たずに PUBLISH_NAMESPACE を送らないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_all_tracks_waits_for_publish_ok_before_namespace() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(&url, &["--no-audio"]);
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        let namespace = config.namespace.clone();

        let peer_task = async {
            let _ = accept_publish(&mut peer).await;
            let (catalog_request_id, _) = recv_publish(&mut peer).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                    .await
                    .is_err(),
                "catalog の PUBLISH_OK を返すまで PUBLISH_NAMESPACE が届かないこと"
            );
            wait_for(peer.send_request_ok(catalog_request_id))
                .await
                .expect("カタログ PUBLISH に REQUEST_OK を返せること");
            let namespace_request_id = accept_publish_namespace(&mut peer).await;
            (peer, namespace_request_id)
        };
        let (published, (peer, namespace_request_id)) = tokio::join!(
            publish_all_tracks(&mut client, &config, &namespace),
            peer_task
        );
        let _peer = peer;
        let published = published.expect("すべての PUBLISH が成立すること");
        assert_eq!(published.namespace, Some(namespace_request_id));
    })
    .await;
}

/// PUBLISH_NAMESPACE の応答待ちの間に REQUEST_UPDATE へ応答すること
///
/// relay は PUBLISH を受理すると、その購読を更新する REQUEST_UPDATE を送ることがある。
/// relay が REQUEST_UPDATE の応答を待ってから PUBLISH_NAMESPACE を受理する場合でも、
/// 起動が止まらないことを確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_all_tracks_acks_request_update_while_waiting_for_namespace() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(&url, &["--no-audio"]);
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        configure_publisher_session(&mut client);
        let namespace = config.namespace.clone();

        let peer_task = async {
            let (video_request_id, _) = accept_publish(&mut peer).await;
            let update_request_id = peer
                .next_request_id()
                .expect("REQUEST_UPDATE の Request ID を採番できること");
            wait_for(peer.send_accepted_request_message(
                video_request_id,
                ControlMessage::RequestUpdate(RequestUpdate {
                    request_id: update_request_id,
                    parameters: MessageParameters::new(),
                }),
            ))
            .await
            .expect("REQUEST_UPDATE を送れること");

            let (catalog_request_id, _) = accept_publish(&mut peer).await;
            let message = wait_for(peer.recv_request_start())
                .await
                .expect("request stream を受理できること");
            let ControlMessage::PublishNamespace(publish) = message else {
                panic!("PUBLISH_NAMESPACE として受理されること: {message:?}");
            };
            let namespace_request_id = publish.request_id;

            // relay が REQUEST_UPDATE の応答を待ってから PUBLISH_NAMESPACE を受理する状況を作る
            match wait_for(peer.recv_request_stream_message(video_request_id))
                .await
                .expect("REQUEST_UPDATE の応答を読めること")
            {
                RequestStreamRead::Message(ControlMessage::RequestOk(_)) => {}
                other => panic!("REQUEST_UPDATE が REQUEST_OK で受理されること: {other:?}"),
            }
            wait_for(peer.send_request_ok(namespace_request_id))
                .await
                .expect("PUBLISH_NAMESPACE に REQUEST_OK を返せること");
            (
                peer,
                (video_request_id, catalog_request_id, namespace_request_id),
            )
        };

        let (published, (peer, (video_request_id, catalog_request_id, namespace_request_id))) =
            tokio::join!(
                publish_all_tracks(&mut client, &config, &namespace),
                peer_task
            );
        let _peer = peer;
        let published = published.expect("すべての PUBLISH と PUBLISH_NAMESPACE が成立すること");
        assert_eq!(published.video, Some(video_request_id));
        assert_eq!(published.audio, None);
        assert_eq!(published.catalog, catalog_request_id);
        assert_eq!(published.namespace, Some(namespace_request_id));
    })
    .await;
}

/// PUBLISH_NAMESPACE に SETUP と同じ AUTHORIZATION_TOKEN が付与されること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn establish_publisher_session_announces_namespace_with_authorization_token() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!(
            "moqt://{}#msf:moq-example--video&cat=AA",
            server.local_addr()
        );
        let config = peer_config_for_url(&url, &["--no-audio"]);
        let task_monitor = tokio_metrics::TaskMonitor::new();

        let peer_task = async {
            let mut peer = accept_publisher(&mut server).await;
            let (_, video) = accept_publish(&mut peer).await;
            assert_eq!(video.track_name, b"video".to_vec());
            let (_, catalog) = accept_publish(&mut peer).await;
            assert_eq!(catalog.track_name, MSF_CATALOG_TRACK_NAME.to_vec());
            let message = wait_for(peer.recv_request_start())
                .await
                .expect("PUBLISH_NAMESPACE を受理できること");
            let ControlMessage::PublishNamespace(publish) = message else {
                panic!("PUBLISH_NAMESPACE が届くこと: {message:?}");
            };
            let token_values: Vec<_> = publish
                .parameters
                .as_slice()
                .iter()
                .filter_map(|parameter| match &parameter.value {
                    MessageParameterValue::AuthorizationToken(
                        shiguredo_moqt::message_parameter::AuthorizationToken::UseValue {
                            token_type,
                            token_value,
                        },
                    ) => Some((*token_type, token_value.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                token_values,
                vec![(MOQT_AUTH_TOKEN_TYPE_CAT, vec![0x00])],
                "SETUP と同じ AUTHORIZATION_TOKEN が PUBLISH_NAMESPACE に載ること"
            );
            let request_id = publish.request_id;
            wait_for(peer.send_request_ok(request_id))
                .await
                .expect("PUBLISH_NAMESPACE に REQUEST_OK を返せること");
            (peer, request_id)
        };
        let (session, (peer, namespace_request_id)) = tokio::join!(
            establish_publisher_session(&config, &config.url, &config.namespace, &task_monitor),
            peer_task
        );
        let _peer = peer;
        let session = session.expect("publisher session を確立できること");
        assert_eq!(
            session.namespace_request_id,
            Some(namespace_request_id),
            "PUBLISH_NAMESPACE の request id を保持すること"
        );
    })
    .await;
}

/// `--no-announce-namespace` では PUBLISH_NAMESPACE を送らないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_all_tracks_skips_namespace_when_disabled() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(&url, &["--no-audio", "--no-announce-namespace"]);
        let (mut peer, mut client) = connect_client(&mut server, &config).await;
        let namespace = config.namespace.clone();

        let peer_task = async {
            let (_, video) = accept_publish(&mut peer).await;
            assert_eq!(video.track_name, b"video".to_vec());
            let (_, catalog) = accept_publish(&mut peer).await;
            assert_eq!(catalog.track_name, MSF_CATALOG_TRACK_NAME.to_vec());
            peer
        };
        let (published, peer) = tokio::join!(
            publish_all_tracks(&mut client, &config, &namespace),
            peer_task
        );
        let _peer = peer;
        let published = published.expect("PUBLISH が成立すること");
        assert_eq!(
            published.namespace, None,
            "無効時は PUBLISH_NAMESPACE の request id を返さないこと"
        );
    })
    .await;
}

/// 初回接続で PUBLISH_NAMESPACE が拒否されたら session を閉じて失敗すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn establish_publisher_session_closes_on_namespace_rejection() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(&url, &["--no-audio"]);
        let task_monitor = tokio_metrics::TaskMonitor::new();

        let peer_task = async {
            let mut peer = accept_publisher(&mut server).await;
            let _ = accept_publish(&mut peer).await;
            let _ = accept_publish(&mut peer).await;
            let message = wait_for(peer.recv_request_start())
                .await
                .expect("PUBLISH_NAMESPACE を受理できること");
            let ControlMessage::PublishNamespace(publish) = message else {
                panic!("PUBLISH_NAMESPACE が届くこと: {message:?}");
            };
            wait_for(peer.send_request_error(
                publish.request_id,
                REQUEST_DOES_NOT_EXIST,
                0,
                "namespace rejected for test",
            ))
            .await
            .expect("PUBLISH_NAMESPACE に REQUEST_ERROR を返せること");
            wait_for(peer.recv_close_code())
                .await
                .expect("拒否後に session が閉じること")
        };
        let (session, close_code) = tokio::join!(
            establish_publisher_session(&config, &config.url, &config.namespace, &task_monitor),
            peer_task
        );
        assert!(
            session.is_err(),
            "PUBLISH_NAMESPACE が拒否されたら接続開始が失敗すること"
        );
        assert_eq!(close_code, 0, "NO_ERROR で session を閉じること");
    })
    .await;
}

/// 停止時に PUBLISH_NAMESPACE を撤回し、PUBLISH_DONE を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finish_publish_streams_withdraws_namespace_and_sends_publish_done() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(&url, &["--no-audio"]);
        let task_monitor = tokio_metrics::TaskMonitor::new();

        let peer_task = async {
            let mut peer = accept_publisher(&mut server).await;
            let (video_request_id, _) = accept_publish(&mut peer).await;
            let (catalog_request_id, _) = accept_publish(&mut peer).await;
            let namespace_request_id = accept_publish_namespace(&mut peer).await;
            (peer, video_request_id, catalog_request_id, namespace_request_id)
        };
        let (session, (mut peer, video_request_id, catalog_request_id, namespace_request_id)) =
            tokio::join!(
                establish_publisher_session(
                    &config,
                    &config.url,
                    &config.namespace,
                    &task_monitor
                ),
                peer_task
            );
        let mut session = session.expect("publisher session を確立できること");

        let video_publish_target: Option<PublishTarget> = None;
        let audio_publish_target: Option<PublishTarget> = None;
        let sap_timeline_publish_target: Option<PublishTarget> = None;
        let catalog_publish_target: Option<PublishTarget> = None;
        let mut video_writer = None;
        let mut audio_writer = None;
        let mut sap_timeline_writer = None;
        finish_publish_streams(FinishStreamsContext {
            client: &mut session.client,
            video_request_id: Some(video_request_id),
            video_publish_target: &video_publish_target,
            audio_request_id: None,
            audio_publish_target: &audio_publish_target,
            sap_timeline_request_id: None,
            sap_timeline_publish_target: &sap_timeline_publish_target,
            catalog_publish_target: &catalog_publish_target,
            catalog_request_id,
            namespace_request_id: Some(namespace_request_id),
            session_ended: false,
            current_video_writer: &mut video_writer,
            current_audio_writer: &mut audio_writer,
            current_sap_timeline_writer: &mut sap_timeline_writer,
        })
        .await;

        // PUBLISH_NAMESPACE の request stream が RESET_STREAM で撤回される
        match wait_for(peer.recv_request_stream_message(namespace_request_id))
            .await
            .expect("PUBLISH_NAMESPACE の終端を読めること")
        {
            RequestStreamRead::Closed(RequestStreamEnd::Reset {
                error_code: Some(STREAM_CANCELLED),
                ..
            }) => {}
            other => panic!("PUBLISH_NAMESPACE が撤回されること: {other:?}"),
        }
        // 各 PUBLISH の PUBLISH_DONE も届く
        match wait_for(peer.recv_request_stream_message(video_request_id))
            .await
            .expect("映像 PUBLISH の PUBLISH_DONE を読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("映像 PUBLISH_DONE が届くこと: {other:?}"),
        }
        match wait_for(peer.recv_request_stream_message(catalog_request_id))
            .await
            .expect("カタログ PUBLISH の PUBLISH_DONE を読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("カタログ PUBLISH_DONE が届くこと: {other:?}"),
        }
    })
    .await;
}

/// PUBLISH_NAMESPACE の request id を指す同一 session の GOAWAY を無視すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_scoped_goaway_for_namespace_is_ignored_on_current_session() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let mut run_logs = subscribe_run_logs();
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let (_, namespace_request_id) = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        wait_for(peer.send_goaway_on_request_stream(namespace_request_id, Vec::new(), 0))
            .await
            .expect("request stream に GOAWAY を送れること");
        wait_for_log(
            &mut run_logs,
            &format!(
                "Received a request-scoped GOAWAY for a request that is not a published track: request_id={namespace_request_id}"
            ),
        )
        .await;

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// PUBLISH_NAMESPACE の request id を指す移行先 URI 付き GOAWAY を無視すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_scoped_goaway_for_namespace_is_ignored_with_new_uri() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let mut run_logs = subscribe_run_logs();
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let (_, namespace_request_id) = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        wait_for(peer.send_goaway_on_request_stream(
            namespace_request_id,
            b"moqt://127.0.0.1:1".to_vec(),
            0,
        ))
        .await
        .expect("request stream に GOAWAY を送れること");
        wait_for_log(
            &mut run_logs,
            "Ignoring a request-scoped GOAWAY with a new session URI for a request that is not a published track",
        )
        .await;

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// session 移行時に PUBLISH_OK 待ちの派生 PUBLISH へ PUBLISH_DONE を送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_goaway_migration_finishes_pending_derived_publish() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url_a, &args));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_a,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let request_id = peer_a
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer_a.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer_a.recv_response(request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        let (video_request_id, _) = recv_publish(&mut peer_a).await;

        wait_for(peer_a.send_goaway(url_b.into_bytes(), 5_000))
            .await
            .expect("control stream に GOAWAY を送れること");
        let mut peer_b = accept_publisher(&mut server_b).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_b,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        match wait_for(peer_a.recv_request_stream_message(video_request_id))
            .await
            .expect("PUBLISH_OK 待ちの PUBLISH 終端を読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("PUBLISH_DONE が届くこと: {other:?}"),
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// control GOAWAY の session 移行後に、新しい session の SUBSCRIBE_TRACKS へ追随すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_tracks_follows_a_new_session_after_control_goaway() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url_a, &args));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_a,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let old_prefix = TrackNamespace::new(Vec::new()).expect("空 prefix を作れること");
        let _ = subscribe_tracks_and_accept_derived(&mut peer_a, old_prefix).await;

        wait_for(peer_a.send_goaway(url_b.into_bytes(), 5_000))
            .await
            .expect("control stream に GOAWAY を送れること");
        let mut peer_b = accept_publisher(&mut server_b).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_b,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let new_prefix = TrackNamespace::new(Vec::new()).expect("空 prefix を作れること");
        let _ = subscribe_tracks_and_accept_derived(&mut peer_b, new_prefix).await;

        let (dynamic_request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer_b, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer_b.send_request_ok(dynamic_request_id))
            .await
            .expect("動的 Track の PUBLISH に PUBLISH_OK を返せること");
        let (derived_request_id, derived) = recv_publish(&mut peer_b).await;
        assert_eq!(
            derived.track_name, b"camera",
            "移行後に再追加した動的 Track の派生 PUBLISH が届くこと"
        );
        wait_for(peer_b.send_request_ok(derived_request_id))
            .await
            .expect("派生 PUBLISH に PUBLISH_OK を返せること");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// control GOAWAY の session 移行後も PUBLISH の後に PUBLISH_NAMESPACE を再告知すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_goaway_migration_reannounces_namespace() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let mut server_b = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url_a, &args));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_a,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        wait_for(peer_a.send_goaway(url_b.into_bytes(), 5_000))
            .await
            .expect("control stream に GOAWAY を送れること");

        let mut peer_b = accept_publisher(&mut server_b).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_b,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // 停止時の PUBLISH_NAMESPACE 撤回は、接続を閉じない finish_publish_streams の
        // 単体テストで検証する。GOAWAY を送った publisher は peer が request stream の
        // RESET_STREAM を読む前に接続を閉じることがあり、接続終了後に stream の終端を
        // 読む判定はレースになる。移行先の request id の差し替えは
        // replace_with_migrated_session_updates_namespace_request_id で検証する。
        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// `--packaging cmaf --stream-mapping object` が 1 Object ごとに Subgroup を分けること
///
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): `object` の cmaf track は各 MOQT Object を
/// それぞれの MOQT Subgroup に載せ、Subgroup ID を Object ID と等しくしなければならない。
/// 1 Object は 1 CMAF chunk (moof + mdat) であり、Group 内で Object ID が 0 から増える。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_with_object_stream_mapping_sends_one_object_per_subgroup() {
    run_with_timeout(async {
        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺
        const SAMPLE_DURATION: u32 = 3_000;

        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
        ];
        let fixture = TempMp4::new("cmaf-object-mapping");
        write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 MP4 のパスが UTF-8 であること");
        let config = peer_config_for_url(
            &url,
            &[
                "--input-mp4",
                fixture_path,
                "--packaging",
                "cmaf",
                "--stream-mapping",
                "object",
            ],
        );
        assert_eq!(
            config.stream_mapping,
            StreamMapping::Object,
            "cmaf の object モードが設定に反映されること"
        );
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME]).await;

        let mut catalog_json = None;
        // (group_id, object_id, payload) の列
        let mut received_objects = Vec::new();
        while catalog_json.is_none() || received_objects.len() < samples.len() {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                CATALOG_TRACK_ALIAS => {
                    assert_eq!(subgroup_id, Some(0), "カタログは Subgroup 0 に置かれること");
                    assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                    catalog_json = Some(objects[0].1.clone());
                }
                VIDEO_TRACK_ALIAS => {
                    assert_eq!(
                        objects.len(),
                        1,
                        "object モードでは 1 Subgroup に 1 Object だけが載ること: group={group_id}, objects={objects:?}"
                    );
                    let object_id = objects[0].0.object_id;
                    assert_eq!(
                        subgroup_id,
                        Some(object_id),
                        "Subgroup ID が Object ID と等しいこと: group={group_id}, object_id={object_id}"
                    );
                    received_objects.push((group_id, object_id, objects[0].1.clone()));
                }
                other => panic!("配信していない track alias の stream が届いた: {other}"),
            }
        }

        let catalog_json = catalog_json.expect("カタログの Object を受信できること");
        let document = MsfCatalogDocument::decode(&catalog_json, MsfCompression::None)
            .expect("cmaf のカタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = &document else {
            panic!("publisher は完全カタログを送ること");
        };
        let track = &catalog.tracks[0];
        assert_eq!(track.packaging, MsfPackaging::Cmaf);
        assert_eq!(
            track.packaging_metadata.as_deref(),
            Some("streamMapping=object"),
            "cmaf の映像 track が streamMapping=object を通知すること"
        );

        let first_group_id = received_objects[0].0;
        assert!(
            received_objects
                .iter()
                .all(|(group_id, _, _)| *group_id == first_group_id),
            "object モードでも Group 内の全 Object が同じ Group ID に載ること: received={received_objects:?}"
        );
        assert_eq!(
            received_objects
                .iter()
                .map(|(_, object_id, _)| *object_id)
                .collect::<Vec<_>>(),
            (0..samples.len() as u64).collect::<Vec<_>>(),
            "Object ID が Group 内で 0 から 1 ずつ増えること"
        );
        for (_, object_id, payload) in &received_objects {
            assert!(
                payload.windows(4).any(|window| window == b"moof")
                    && payload.windows(4).any(|window| window == b"mdat"),
                "cmaf の Object {object_id} が moof と mdat を含むこと"
            );
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// `--emsg-scheme-uri` が cmaf の映像 track に Event Message を宣言し、キーフレーム
/// Object の chunk の先頭に Event Message box を載せること
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): cmaf の Event Message box は chunk の
/// 先頭に置き、catalog の `emsg` で `schemeIdUri` と `value` を宣言する。group と object の
/// 両方の streamMapping で、Group 先頭 Object (キーフレーム) にだけ emsg が載り、id が
/// track 内で 0 から単調増加することを実 stream で確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_with_emsg_declares_and_emits_event_messages() {
    run_with_timeout(async {
        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺
        const SAMPLE_DURATION: u32 = 3_000;
        /// Event Message box の message_data
        const EMSG_DATA: &[u8] = &[0x01, 0x02, 0x03, 0x04];

        // 5 sample で 2 Group になり、キーフレームは timestamp 0 と 9000 の 2 つである
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
            (true, SAMPLE_DURATION, &[0x32, 0x02]),
            (false, SAMPLE_DURATION, &[0x32, 0x03]),
        ];

        for stream_mapping in [None, Some("object")] {
            let fixture = TempMp4::new(&format!(
                "cmaf-emsg-{}",
                stream_mapping.unwrap_or("group")
            ));
            write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

            let mut server = start_peer_server().await;
            let url = format!("moqt://{}", server.local_addr());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 MP4 のパスが UTF-8 であること");
            let mut extra = vec![
                "--input-mp4",
                fixture_path,
                "--packaging",
                "cmaf",
                "--emsg-scheme-uri",
                "urn:example:emsg",
                "--emsg-value",
                "event-1",
                "--emsg-data-base64",
                "AQIDBA==",
            ];
            if let Some(mapping) = stream_mapping {
                extra.extend_from_slice(&["--stream-mapping", mapping]);
            }
            let config = peer_config_for_url(&url, &extra);
            assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
            assert_eq!(
                config.emsg_scheme_uri.as_deref(),
                Some("urn:example:emsg"),
                "Event Message の設定が CLI から渡ること"
            );
            let publisher = RunningPublisher::start(config);
            let mut peer = accept_publisher(&mut server).await;
            accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;

            let mut catalog_json = None;
            // (group_id, object_id, payload) の列
            let mut received_objects = Vec::new();
            while catalog_json.is_none() || received_objects.len() < samples.len() {
                let (track_alias, group_id, subgroup_id, objects) =
                    recv_subgroup_with_payloads(&mut peer).await;
                match track_alias {
                    CATALOG_TRACK_ALIAS => {
                        assert_eq!(
                            subgroup_id,
                            Some(0),
                            "カタログは Subgroup 0 に置かれること: mapping={stream_mapping:?}"
                        );
                        assert_eq!(
                            objects.len(),
                            1,
                            "カタログは 1 Object であること: mapping={stream_mapping:?}"
                        );
                        catalog_json = Some(objects[0].1.clone());
                    }
                    VIDEO_TRACK_ALIAS => {
                        if stream_mapping == Some("object") {
                            assert_eq!(
                                objects.len(),
                                1,
                                "object モードでは 1 Subgroup に 1 Object だけが載ること: group={group_id}, objects={objects:?}"
                            );
                            assert_eq!(
                                subgroup_id,
                                Some(objects[0].0.object_id),
                                "object モードでは Subgroup ID が Object ID と等しいこと: group={group_id}"
                            );
                        } else {
                            assert_eq!(
                                subgroup_id,
                                Some(0),
                                "group モードでは Subgroup 0 に載ること: group={group_id}"
                            );
                        }
                        for (object, payload) in objects {
                            received_objects.push((group_id, object.object_id, payload));
                        }
                    }
                    other => {
                        panic!("配信していない track alias の stream が届いた: {other}")
                    }
                }
            }

            // カタログの映像 track に emsg が宣言されている
            let catalog_json = catalog_json.expect("カタログの Object を受信できること");
            let document = MsfCatalogDocument::decode(&catalog_json, MsfCompression::None)
                .expect("cmaf のカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("publisher は完全カタログを送ること");
            };
            let track = &catalog.tracks[0];
            assert_eq!(track.packaging, MsfPackaging::Cmaf);
            assert_eq!(
                track.emsg,
                Some(vec![shiguredo_moqt::msf::CmsfEmsg {
                    scheme_id_uri: "urn:example:emsg".to_string(),
                    value: Some("event-1".to_string()),
                }]),
                "映像 track に emsg が宣言されること: mapping={stream_mapping:?}"
            );

            // Group と Object ID の順に並べ、キーフレーム Object にだけ emsg が載ることと
            // その内容を確かめる
            received_objects.sort_by_key(|(group_id, object_id, _)| (*group_id, *object_id));
            assert_eq!(
                received_objects.len(),
                samples.len(),
                "すべての映像 Object を受信できること: mapping={stream_mapping:?}"
            );
            let mut keyframe_events = Vec::new();
            for (group_id, object_id, payload) in &received_objects {
                let (emsg, rest) = if payload.get(4..8) == Some(b"emsg".as_slice()) {
                    let (emsg, size) = moq_codec::emsg::EventMessage::decode_box(payload)
                        .expect("payload の先頭の emsg を decode できること");
                    (Some(emsg), &payload[size..])
                } else {
                    (None, &payload[..])
                };
                assert_eq!(
                    rest.get(4..8),
                    Some(b"moof".as_slice()),
                    "emsg の有無にかかわらず、その後ろに moof が続くこと: group={group_id}, object={object_id}, mapping={stream_mapping:?}"
                );
                // emsg がある Object はキーフレーム Object である
                if let Some(event) = emsg {
                    assert_eq!(
                        event.flags, 0,
                        "emsg の flags が 0 であること: group={group_id}, object={object_id}"
                    );
                    assert_eq!(
                        event.event_duration, 0,
                        "emsg の event_duration が 0 であること: group={group_id}, object={object_id}"
                    );
                    assert_eq!(
                        event.timescale, MP4_TIMESCALE,
                        "emsg の timescale が track の timescale であること: group={group_id}, object={object_id}"
                    );
                    assert_eq!(
                        event.scheme_id_uri, "urn:example:emsg",
                        "emsg の scheme_id_uri が CLI の指定と一致すること"
                    );
                    assert_eq!(
                        event.value, "event-1",
                        "emsg の value が CLI の指定と一致すること"
                    );
                    assert_eq!(
                        event.message_data, EMSG_DATA,
                        "emsg の message_data が CLI の Base64 と一致すること"
                    );
                    keyframe_events.push((*group_id, *object_id, event));
                }
            }
            assert_eq!(
                keyframe_events.len(),
                2,
                "キーフレーム Object の数だけ emsg が載ること: mapping={stream_mapping:?}"
            );
            let expected_presentation_times = [0, u64::from(SAMPLE_DURATION) * 3];
            for (index, ((group_id, object_id, event), expected_time)) in keyframe_events
                .iter()
                .zip(expected_presentation_times)
                .enumerate()
            {
                assert_eq!(
                    event.id, index as u32,
                    "emsg の id が track 内で 0 から単調増加すること: group={group_id}, object={object_id}, mapping={stream_mapping:?}"
                );
                assert_eq!(
                    event.presentation_time,
                    moq_codec::emsg::EventMessagePresentationTime::Absolute(expected_time),
                    "emsg の presentation_time がキーフレーム Object の timestamp であること: group={group_id}, object={object_id}, mapping={stream_mapping:?}"
                );
            }

            let result = publisher.stop().await;
            assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
        }
    })
    .await;
}

/// `--sap-timeline` が SAP Type timeline track をカタログに追加し、映像 Object と同じ
/// Group ID / Object ID の timeline Object を PUBLISH / SUBSCRIBE / FETCH で配ること
///
/// draft-ietf-moq-msf-02 §8.3 / draft-ietf-moq-cmsf-02 §3.8.2 / §3.8.3:
/// timeline の Group 先頭 Object は independent timeline、以降は incremental update で、
/// record の Group ID / Object ID は対応する media Object と一致する。group mapping と
/// object mapping + ClearKey の両方で、カタログ・PUBLISH・受信 SUBSCRIBE・FETCH の
/// payload を実際の stream から確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_with_sap_timeline_publishes_catalog_objects_and_fetches() {
    run_with_timeout(async {
        use shiguredo_moqt::msf::{
            CMSF_SAP_TYPE_EVENT_TYPE, CmsfEmsg, CmsfSapTypeRecord, MsfDependency,
            decode_event_timeline,
        };

        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺
        const SAMPLE_DURATION: u32 = 3_000;
        /// CLI に渡す ClearKey
        const CLEAR_KEY: &str =
            "42424242-4242-4242-4242-424242424242:24242424242424242424242424242424";

        // ClearKey の subsample 解析が通る AV1 bitstream を生成する。5 sample で
        // 2 Group になり、最初の Group は timestamp 0 / 3000 / 6000 の 3 Object である。
        // MP4 入力は周回するため、SUBSCRIBE の受信確認に次の Group も使える
        let mut encoder = crate::encoder::av1::Av1Encoder::new(64, 48, 30, 500, 30)
            .expect("AV1 エンコーダを作成できること");
        let keyframe_flags = [true, false, false, true, false];
        let mut encoded_samples = Vec::new();
        let mut config_obus = None;
        for (index, keyframe) in keyframe_flags.iter().enumerate() {
            let frames = encoder
                .encode(
                    &crate::encoder::test_frame(64, 48),
                    u64::try_from(index).expect("sample index が u64 に収まること") * 33_333,
                    *keyframe,
                )
                .expect("AV1 フレームをエンコードできること");
            let frame = frames
                .into_iter()
                .next()
                .expect("エンコードしたフレームが出力されること");
            assert_eq!(
                frame.is_keyframe, *keyframe,
                "要求したキーフレーム位置でエンコードされること: index={index}"
            );
            if index == 0 {
                config_obus = Some(
                    frame
                        .video_config
                        .clone()
                        .expect("最初のキーフレームが Sequence Header を持つこと"),
                );
            }
            encoded_samples.push(frame.data);
        }
        let config_obus = config_obus.expect("Sequence Header を持つこと");
        let samples: Vec<(bool, u32, &[u8])> = keyframe_flags
            .iter()
            .zip(encoded_samples.iter())
            .map(|(keyframe, data)| (*keyframe, SAMPLE_DURATION, &data[..]))
            .collect();

        // group mapping + EMSG と object mapping + ClearKey の両方を確認する
        for (label, stream_mapping, clear_key, emsg) in [
            ("group-emsg", None, false, true),
            ("object-clearkey", Some("object"), true, false),
        ] {
            let fixture = TempMp4::new(&format!("cmaf-sap-{label}"));
            write_av1_mp4_fixture(fixture.path(), &config_obus, MP4_TIMESCALE, &samples);

            let mut server = start_peer_server().await;
            let url = format!("moqt://{}", server.local_addr());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 MP4 のパスが UTF-8 であること");
            let mut extra = vec![
                "--input-mp4",
                fixture_path,
                "--packaging",
                "cmaf",
                "--sap-timeline",
            ];
            if let Some(mapping) = stream_mapping {
                extra.extend_from_slice(&["--stream-mapping", mapping]);
            }
            if clear_key {
                extra.extend_from_slice(&["--clear-key", CLEAR_KEY]);
            }
            if emsg {
                extra.extend_from_slice(&["--emsg-scheme-uri", "urn:example:emsg"]);
            }
            let config = peer_config_for_url(&url, &extra);
            assert!(config.sap_timeline, "SAP Type timeline が有効であること");
            let namespace = config.namespace.clone();
            let publisher = RunningPublisher::start(config);
            let mut peer = accept_publisher(&mut server).await;
            accept_initial_publishes(
                &mut peer,
                &[
                    b"video".as_slice(),
                    SAP_TIMELINE_TRACK_NAME.as_bytes(),
                    MSF_CATALOG_TRACK_NAME,
                ],
            )
            .await;
            // 最初のカタログ・映像 Group・timeline Group を読む
            let mut catalog_json = None;
            let mut publish_video_groups: HashMap<u64, Vec<(u64, Vec<u8>)>> = HashMap::new();
            let mut publish_timeline_groups: HashMap<u64, Vec<(u64, Vec<u8>)>> = HashMap::new();
            let first_group_id = loop {
                let (track_alias, group_id, subgroup_id, objects) =
                    recv_subgroup_with_payloads(&mut peer).await;
                match track_alias {
                    CATALOG_TRACK_ALIAS => {
                        assert_eq!(
                            subgroup_id,
                            Some(0),
                            "カタログは Subgroup 0 に置かれること: label={label}"
                        );
                        assert_eq!(objects.len(), 1, "カタログは 1 Object であること: label={label}");
                        catalog_json = Some(objects[0].1.clone());
                    }
                    VIDEO_TRACK_ALIAS => {
                        if stream_mapping == Some("object") {
                            assert_eq!(
                                objects.len(),
                                1,
                                "object モードでは映像の 1 Subgroup に 1 Object だけが載ること: label={label}"
                            );
                            assert_eq!(
                                subgroup_id,
                                Some(objects[0].0.object_id),
                                "object モードでは映像の Subgroup ID が Object ID と等しいこと: label={label}"
                            );
                        } else {
                            assert_eq!(
                                subgroup_id,
                                Some(0),
                                "group モードでは映像を Subgroup 0 に載せること: label={label}"
                            );
                        }
                        let entry = publish_video_groups.entry(group_id).or_default();
                        for (object, payload) in objects {
                            entry.push((object.object_id, payload.to_vec()));
                        }
                    }
                    SAP_TIMELINE_TRACK_ALIAS => {
                        assert_eq!(
                            subgroup_id,
                            Some(0),
                            "SAP Type timeline は streamMapping にかかわらず Subgroup 0 に置くこと: label={label}"
                        );
                        let entry = publish_timeline_groups.entry(group_id).or_default();
                        for (object, payload) in objects {
                            entry.push((object.object_id, payload.to_vec()));
                        }
                    }
                    other => panic!(
                        "配信していない track alias の stream が届いた: alias={other}, label={label}"
                    ),
                }
                // 最初の Group は 3 Object あり、timeline も同じ 3 Object を持つ
                if catalog_json.is_some()
                    && let Some((&group_id, _)) =
                        publish_video_groups.iter().find(|(group_id, video_objects)| {
                            video_objects.len() == 3
                                && publish_timeline_groups
                                    .get(group_id)
                                    .is_some_and(|timeline| timeline.len() == 3)
                        })
                {
                    break group_id;
                }
            };
            assert_eq!(
                first_group_id,
                *publish_video_groups
                    .keys()
                    .min()
                    .expect("映像 Group が 1 つ以上あること"),
                "最初に観測した映像 Group を検証すること: label={label}"
            );

            let catalog_json = catalog_json.expect("カタログを受信できること");
            let document = MsfCatalogDocument::decode(&catalog_json, MsfCompression::None)
                .expect("SAP Type timeline 付きのカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("publisher は完全カタログを送ること");
            };
            assert_eq!(
                catalog.tracks.len(),
                2,
                "映像と SAP Type timeline の 2 track をカタログに載せること: label={label}"
            );
            let video_track = catalog
                .tracks
                .iter()
                .find(|track| track.name == "video")
                .expect("映像 track を持つこと");
            let timeline_track = catalog
                .tracks
                .iter()
                .find(|track| track.name == SAP_TIMELINE_TRACK_NAME)
                .expect("SAP Type timeline track を持つこと");
            assert_eq!(
                timeline_track.packaging,
                MsfPackaging::EventTimeline,
                "SAP Type timeline track の packaging が eventtimeline であること: label={label}"
            );
            assert_eq!(
                timeline_track.event_type.as_deref(),
                Some(CMSF_SAP_TYPE_EVENT_TYPE),
                "eventType が SAP Type timeline であること: label={label}"
            );
            assert_eq!(
                timeline_track.depends,
                vec![MsfDependency::TrackName("video".to_string())],
                "depends が映像 track 名であること: label={label}"
            );
            assert!(timeline_track.is_live, "live 配信の track であること");
            assert_eq!(
                timeline_track.namespace, video_track.namespace,
                "映像と同じ namespace を持つこと: label={label}"
            );
            if emsg {
                assert_eq!(
                    video_track.emsg,
                    Some(vec![CmsfEmsg {
                        scheme_id_uri: "urn:example:emsg".to_string(),
                        value: None,
                    }]),
                    "emsg 宣言と SAP Type timeline を同時に載せられること: label={label}"
                );
            } else {
                assert_eq!(
                    video_track.emsg, None,
                    "emsg を指定しないときは宣言しないこと: label={label}"
                );
            }

            // 最初の Group の timeline Object と media Object が同じ Object ID で、
            // record の Group ID / Object ID / SAP type / time_ms が一致すること
            let mut video_objects = publish_video_groups
                .get(&first_group_id)
                .expect("最初の Group の映像 Object を持つこと")
                .clone();
            video_objects.sort_by_key(|(object_id, _)| *object_id);
            let mut timeline_objects = publish_timeline_groups
                .get(&first_group_id)
                .expect("最初の Group の timeline Object を持つこと")
                .clone();
            timeline_objects.sort_by_key(|(object_id, _)| *object_id);
            assert_eq!(
                timeline_objects
                    .iter()
                    .map(|(object_id, _)| *object_id)
                    .collect::<Vec<_>>(),
                video_objects
                    .iter()
                    .map(|(object_id, _)| *object_id)
                    .collect::<Vec<_>>(),
                "timeline Object の Object ID が media Object と一致すること: label={label}"
            );
            assert_eq!(
                timeline_objects
                    .iter()
                    .map(|(object_id, _)| *object_id)
                    .collect::<Vec<_>>(),
                vec![0, 1, 2],
                "最初の Group は Object ID 0 から 3 Object を持つこと: label={label}"
            );
            let expected_time_ms = [0i64, 33, 66];
            for ((object_id, payload), expected_ms) in
                timeline_objects.iter().zip(expected_time_ms)
            {
                let timeline = decode_event_timeline(payload, MsfCompression::None)
                    .expect("SAP Type timeline payload を decode できること");
                let records = Vec::<CmsfSapTypeRecord>::try_from(&timeline)
                    .expect("SAP Type timeline の record に変換できること");
                assert_eq!(
                    records.len(),
                    1,
                    "1 つの timeline Object に 1 record を載せること: object={object_id}, label={label}"
                );
                let record = &records[0];
                assert_eq!(
                    record.group_id, first_group_id,
                    "record の Group ID が media Object と一致すること: label={label}"
                );
                assert_eq!(
                    record.object_id, *object_id,
                    "record の Object ID が timeline Object と一致すること: label={label}"
                );
                assert_eq!(
                    record.sap_type,
                    if *object_id == 0 { 1 } else { 0 },
                    "Group 先頭 Object は SAP type 1、それ以外は 0 であること: object={object_id}, label={label}"
                );
                assert_eq!(
                    record.time_ms, expected_ms,
                    "record の time_ms が media Object の PTS のミリ秒 floor であること: object={object_id}, label={label}"
                );
            }

            // 受信 SUBSCRIBE で SAP Type timeline track を購読し、次の Group から届く
            // timeline Object が PUBLISH と同じ bytes であることを確認する
            let subscribe_request_id = peer
                .next_request_id()
                .expect("peer 側の Request ID を採番できること");
            wait_for(
                peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                    request_id: subscribe_request_id,
                    track_namespace: namespace.clone(),
                    track_name: SAP_TIMELINE_TRACK_NAME.as_bytes().to_vec(),
                    parameters: MessageParameters::new(),
                })),
            )
            .await
            .expect("SAP Type timeline の SUBSCRIBE を送信できること");
            let subscribe_ok = expect_subscribe_ok(
                wait_for(peer.recv_response(subscribe_request_id))
                    .await
                    .expect("SUBSCRIBE_OK を読めること"),
            );
            assert!(
                subscribe_ok.track_alias > SAP_TIMELINE_TRACK_ALIAS,
                "受信 SUBSCRIBE の Track Alias が PUBLISH の固定値を避けること: label={label}"
            );

            let mut peer_timeline_groups: HashMap<u64, Vec<(u64, Vec<u8>)>> = HashMap::new();
            let matched_group = loop {
                let (track_alias, group_id, subgroup_id, objects) =
                    recv_subgroup_with_payloads(&mut peer).await;
                match track_alias {
                    CATALOG_TRACK_ALIAS | VIDEO_TRACK_ALIAS => {}
                    SAP_TIMELINE_TRACK_ALIAS => {
                        assert_eq!(
                            subgroup_id,
                            Some(0),
                            "PUBLISH の timeline stream は Subgroup 0 に置かれること: label={label}"
                        );
                        let entry = publish_timeline_groups.entry(group_id).or_default();
                        for (object, payload) in objects {
                            entry.push((object.object_id, payload.to_vec()));
                        }
                    }
                    alias if alias == subscribe_ok.track_alias => {
                        assert_eq!(
                            subgroup_id,
                            Some(0),
                            "受信 SUBSCRIBE の timeline stream も Subgroup 0 に置かれること: label={label}"
                        );
                        let entry = peer_timeline_groups.entry(group_id).or_default();
                        for (object, payload) in objects {
                            entry.push((object.object_id, payload.to_vec()));
                        }
                    }
                    other => panic!(
                        "配信していない track alias の stream が届いた: alias={other}, label={label}"
                    ),
                }
                if let Some((&group_id, _)) =
                    peer_timeline_groups.iter().find(|(group_id, peer_objects)| {
                        publish_timeline_groups
                            .get(group_id)
                            .is_some_and(|publish_objects| {
                                let mut peer_sorted = (*peer_objects).clone();
                                let mut publish_sorted = publish_objects.clone();
                                peer_sorted.sort_by_key(|(object_id, _)| *object_id);
                                publish_sorted.sort_by_key(|(object_id, _)| *object_id);
                                !peer_sorted.is_empty() && peer_sorted == publish_sorted
                            })
                    })
                {
                    break group_id;
                }
            };
            assert_ne!(
                matched_group, first_group_id,
                "Group の途中で受理した購読には次の Group から届くこと: label={label}"
            );
            let mut peer_timeline_objects = peer_timeline_groups
                .get(&matched_group)
                .expect("購読で受けた timeline Group があること")
                .clone();
            peer_timeline_objects.sort_by_key(|(object_id, _)| *object_id);
            for (object_id, payload) in &peer_timeline_objects {
                let timeline = decode_event_timeline(payload, MsfCompression::None)
                    .expect("購読で受けた timeline payload を decode できること");
                let records = Vec::<CmsfSapTypeRecord>::try_from(&timeline)
                    .expect("購読で受けた timeline の record に変換できること");
                if *object_id == 0 {
                    // Group 先頭 Object の independent timeline は、アクセス可能な過去 Group の
                    // record も含む (draft-ietf-moq-cmsf-02 §3.8.3)
                    assert!(
                        records.len() > 1,
                        "independent timeline に過去 Group の record を含むこと: records={records:?}, label={label}"
                    );
                    let last = records
                        .last()
                        .expect("independent timeline に record があること");
                    assert_eq!(
                        (last.group_id, last.object_id),
                        (matched_group, 0),
                        "independent timeline の末尾が現在の Object であること: label={label}"
                    );
                    assert_eq!(
                        last.sap_type, 1,
                        "Group 先頭 Object の SAP type が 1 であること: label={label}"
                    );
                    assert!(
                        records.iter().any(|record| record.group_id == first_group_id),
                        "cache_duration 内の最初の Group の record を含むこと: label={label}"
                    );
                    assert!(
                        records.windows(2).all(|pair| {
                            (pair[0].group_id, pair[0].object_id)
                                < (pair[1].group_id, pair[1].object_id)
                        }),
                        "record が Location の昇順であること: label={label}"
                    );
                } else {
                    assert_eq!(
                        records.len(),
                        1,
                        "incremental update は 1 record であること: object={object_id}, label={label}"
                    );
                    assert_eq!(
                        (records[0].group_id, records[0].object_id),
                        (matched_group, *object_id),
                        "incremental の record の Location が timeline Object と一致すること: label={label}"
                    );
                    assert_eq!(
                        records[0].sap_type, 0,
                        "Group 先頭以外の record の SAP type が 0 であること: label={label}"
                    );
                }
            }

            // FETCH で最初の Group の timeline Object を取得し、PUBLISH と同じ bytes を
            // 返すことを確認する
            let fetch_request_id = peer
                .next_request_id()
                .expect("peer 側の Request ID を採番できること");
            wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
                request_id: fetch_request_id,
                track_namespace: namespace.clone(),
                track_name: SAP_TIMELINE_TRACK_NAME.as_bytes().to_vec(),
                parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                    start: Location {
                        group_id: first_group_id,
                        object_id: 0,
                    },
                    end_group_delta: 0,
                    end_object: 2,
                }),
            })))
            .await
            .expect("SAP Type timeline の FETCH を送信できること");
            expect_request_ok(
                wait_for(peer.recv_response(fetch_request_id))
                    .await
                    .expect("FETCH_OK を読めること"),
            );
            let mut fetched = None;
            for _ in 0..32 {
                let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                    .await
                    .expect("FETCH 応答 stream を読めること");
                if end != RequestStreamEnd::Fin {
                    continue;
                }
                if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                    fetched = Some(entries);
                    break;
                }
            }
            let entries = fetched.expect("SAP Type timeline の FETCH 応答を受け取れること");
            let fetched_payloads = entries
                .iter()
                .map(|(entry, payload)| match entry {
                    DecodedFetchEntry::Object(_) => payload.to_vec(),
                    other => panic!("FETCH 応答は Object だけであること: {other:?}"),
                })
                .collect::<Vec<_>>();
            assert_eq!(
                fetched_payloads,
                timeline_objects
                    .iter()
                    .map(|(_, payload)| payload.to_vec())
                    .collect::<Vec<_>>(),
                "FETCH が PUBLISH と同じ timeline Object を返すこと: label={label}"
            );

            let result = publisher.stop().await;
            assert!(
                result.is_ok(),
                "publisher が正常終了すること: label={label}, result={result:?}"
            );
        }
    })
    .await;
}

/// SAP Type timeline track の request-scoped GOAWAY が side session へ PUBLISH を移し、
/// 次の Group から timeline Object の配信を続けること
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream の GOAWAY で指定 URI の
/// session へ当該 PUBLISH だけを再発行する。timeline は Group の途中から再開できないため、
/// 次の Group の先頭 Object から新しい session で送る。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sap_timeline_request_migration_continues_on_side_session() {
    run_with_timeout(async {
        use shiguredo_moqt::msf::{CmsfSapTypeRecord, decode_event_timeline};

        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺
        const SAMPLE_DURATION: u32 = 3_000;

        // 5 sample で 2 Group になり、最初の Group は 3 Object である。MP4 入力は
        // 周回し、移行後も次の Group が繰り返し届く
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
            (true, SAMPLE_DURATION, &[0x32, 0x02]),
            (false, SAMPLE_DURATION, &[0x32, 0x03]),
        ];
        let fixture = TempMp4::new("cmaf-sap-migration");
        write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 MP4 のパスが UTF-8 であること");
        let config = peer_config_for_url(
            &url_a,
            &[
                "--input-mp4",
                fixture_path,
                "--packaging",
                "cmaf",
                "--sap-timeline",
            ],
        );
        let publisher = RunningPublisher::start(config);
        let mut peer_a = accept_publisher(&mut server_a).await;
        let mut request_ids = accept_initial_publishes(
            &mut peer_a,
            &[
                b"video".as_slice(),
                SAP_TIMELINE_TRACK_NAME.as_bytes(),
                MSF_CATALOG_TRACK_NAME,
            ],
        )
        .await;
        let sap_request_id = request_ids
            .remove(SAP_TIMELINE_TRACK_NAME.as_bytes())
            .expect("SAP Type timeline の request id があること");

        // 移行前に最初の timeline Group を受け取り、旧 session が配信中であることを
        // 確認してから GOAWAY を送る (video stream も読んで送信の詰まりを防ぐ)
        let mut received_timeline = false;
        for _ in 0..8 {
            let (track_alias, _, _, objects) =
                wait_for(recv_subgroup_with_payloads(&mut peer_a)).await;
            if track_alias == SAP_TIMELINE_TRACK_ALIAS {
                assert!(
                    !objects.is_empty(),
                    "移行前の timeline Group に Object があること"
                );
                received_timeline = true;
                break;
            }
        }
        assert!(
            received_timeline,
            "移行前に SAP Type timeline の stream が届くこと"
        );

        wait_for(peer_a.send_goaway_on_request_stream(sap_request_id, url_b.into_bytes(), 5_000))
            .await
            .expect("SAP Type timeline の request stream に GOAWAY を送れること");

        // 新しい session で SAP Type timeline の PUBLISH が再発行される
        let mut peer_b = accept_publisher(&mut server_b).await;
        let (new_request_id, publish) = accept_publish(&mut peer_b).await;
        assert_eq!(
            publish.track_name,
            SAP_TIMELINE_TRACK_NAME.as_bytes().to_vec(),
            "新しい session へ SAP Type timeline の PUBLISH が移行すること"
        );
        assert_eq!(
            publish.track_alias, SAP_TIMELINE_TRACK_ALIAS,
            "移行しても同じ Track Alias を使うこと"
        );
        assert_ne!(
            new_request_id, sap_request_id,
            "再発行された PUBLISH は新しい request id を持つこと"
        );
        match wait_for(peer_a.recv_request_stream_message(sap_request_id))
            .await
            .expect("旧 request stream の後続メッセージを読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
        }

        // 新しい session で次の Group の timeline Object が届く
        let (track_alias, group_id, subgroup_id, objects) =
            wait_for(recv_subgroup_with_payloads(&mut peer_b)).await;
        assert_eq!(
            track_alias, SAP_TIMELINE_TRACK_ALIAS,
            "移行後も SAP Type timeline の Track Alias で届くこと"
        );
        assert_eq!(
            subgroup_id,
            Some(0),
            "移行後の timeline stream も Subgroup 0 に置かれること"
        );
        assert!(
            !objects.is_empty(),
            "移行後の timeline Group に Object があること"
        );
        let (object, payload) = &objects[0];
        assert_eq!(
            object.object_id, 0,
            "移行後の最初の timeline stream は Group の先頭 Object から始まること"
        );
        let timeline = decode_event_timeline(payload, MsfCompression::None)
            .expect("移行後の timeline payload を decode できること");
        let records = Vec::<CmsfSapTypeRecord>::try_from(&timeline)
            .expect("移行後の timeline の record に変換できること");
        assert!(
            records.len() > 1,
            "移行後の independent timeline に移行前の record も含むこと: records={records:?}"
        );
        let last = records
            .last()
            .expect("移行後の timeline に record があること");
        assert_eq!(
            (last.group_id, last.object_id, last.sap_type),
            (group_id, 0, 1),
            "先頭 Object の末尾の record が移行後の Group と一致し SAP type 1 であること"
        );
        assert!(
            records.iter().any(|record| record.group_id < group_id),
            "移行前の Group の record を含むこと"
        );

        // 旧 session では映像の配信が続く
        let mut video_continued = false;
        for _ in 0..8 {
            let (track_alias, _, _, objects) =
                wait_for(recv_subgroup_with_payloads(&mut peer_a)).await;
            if track_alias == VIDEO_TRACK_ALIAS && !objects.is_empty() {
                video_continued = true;
                break;
            }
        }
        assert!(
            video_continued,
            "SAP Type timeline の移行後も旧 session で映像が続くこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// `--packaging cmaf --clear-key` が保護された cmaf のカタログ・init segment・Object を
/// 配信すること
///
/// `--input-mp4` パススルーの AV1 サンプルを ClearKey で暗号化する。カタログの
/// `contentProtections` と `contentProtectionRefIDs`、inline init segment の PSSH と
/// `encv` sample entry、各 Object の `senc` / `saiz` / `saio` を実 stream で確かめ、
/// 受信した暗号文を moq-cenc で復号すると入力サンプルに戻ることを確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_with_clear_key_encrypts_catalog_init_and_objects() {
    run_with_timeout(async {
        use moq_cenc::cenc::{SampleEncryption, TrackEncryption};
        use moq_cenc::key::ClearKey;

        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺
        const SAMPLE_DURATION: u32 = 3_000;
        /// ClearKey の KID
        const KID: [u8; 16] = [0x42; 16];
        /// ClearKey の鍵
        const KEY: [u8; 16] = [0x24; 16];
        /// CLI に渡す ClearKey
        const CLEAR_KEY: &str =
            "42424242-4242-4242-4242-424242424242:24242424242424242424242424242424";
        /// ClearKey の PSSH box に載る Common SystemID
        const COMMON_SYSTEM_ID: [u8; 16] = [
            0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2,
            0xfb, 0x4b,
        ];

        let mut encoder = crate::encoder::av1::Av1Encoder::new(64, 48, 30, 500, 30)
            .expect("AV1 エンコーダを作成できること");
        let keyframe = encoder
            .encode(&crate::encoder::test_frame(64, 48), 0, true)
            .expect("キーフレームをエンコードできること")
            .into_iter()
            .next()
            .expect("キーフレームが出力されること");
        let inter = encoder
            .encode(&crate::encoder::test_frame(64, 48), 33_333, false)
            .expect("inter frame をエンコードできること")
            .into_iter()
            .next()
            .expect("inter frame が出力されること");
        let config_obus = keyframe
            .video_config
            .as_ref()
            .expect("キーフレームが Sequence Header を持つこと");
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, &keyframe.data[..]),
            (false, SAMPLE_DURATION, &inter.data[..]),
        ];
        let fixture = TempMp4::new("cmaf-encryption");
        write_av1_mp4_fixture(fixture.path(), config_obus, MP4_TIMESCALE, &samples);

        for (stream_mapping, expected_metadata) in [
            ("group", "streamMapping=group"),
            ("object", "streamMapping=object"),
        ] {
            let mut server = start_peer_server().await;
            let url = format!("moqt://{}", server.local_addr());
            let fixture_path = fixture
                .path()
                .to_str()
                .expect("一時 MP4 のパスが UTF-8 であること");
            let config = peer_config_for_url(
                &url,
                &[
                    "--input-mp4",
                    fixture_path,
                    "--packaging",
                    "cmaf",
                    "--stream-mapping",
                    stream_mapping,
                    "--clear-key",
                    CLEAR_KEY,
                ],
            );
            assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
            assert_eq!(
                config.stream_mapping,
                if stream_mapping == "object" {
                    StreamMapping::Object
                } else {
                    StreamMapping::Group
                },
                "streamMapping が設定に反映されること: {stream_mapping}"
            );
            assert!(
                config.clear_key.is_some(),
                "ClearKey の暗号化設定が読み込まれること"
            );
            let publisher = RunningPublisher::start(config);
            let mut peer = accept_publisher(&mut server).await;
            accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;

            let mut catalog_json = None;
            let mut video_objects = Vec::new();
            while catalog_json.is_none() || video_objects.len() < samples.len() {
                let (track_alias, group_id, subgroup_id, objects) =
                    recv_subgroup_with_payloads(&mut peer).await;
                match track_alias {
                    CATALOG_TRACK_ALIAS => {
                        assert_eq!(subgroup_id, Some(0), "カタログは Subgroup 0 に置かれること");
                        assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                        catalog_json = Some(objects[0].1.clone());
                    }
                    VIDEO_TRACK_ALIAS => {
                        if stream_mapping == "object" {
                            assert_eq!(
                                objects.len(),
                                1,
                                "object モードでは 1 Subgroup に 1 Object だけが載ること"
                            );
                            assert_eq!(
                                subgroup_id,
                                Some(objects[0].0.object_id),
                                "Subgroup ID が Object ID と等しいこと: object={}",
                                objects[0].0.object_id
                            );
                        } else {
                            assert_eq!(
                                subgroup_id,
                                Some(0),
                                "group モードでは Subgroup 0 に置かれること"
                            );
                        }
                        for (object, payload) in objects {
                            video_objects.push((group_id, object, payload));
                        }
                    }
                    other => panic!("配信していない track alias の stream が届いた: {other}"),
                }
            }
            let catalog_json = catalog_json.expect("カタログの Object を受信できること");

            let document = MsfCatalogDocument::decode(&catalog_json, MsfCompression::None)
                .expect("cmaf のカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("publisher は完全カタログを送ること");
            };
            assert_eq!(
                catalog.content_protections.len(),
                1,
                "映像 track の ClearKey entry を 1 つ持つこと"
            );
            let entry = &catalog.content_protections[0];
            assert_eq!(
                entry.scheme,
                shiguredo_moqt::msf::CmsfScheme::Cenc,
                "scheme が cenc であること"
            );
            assert_eq!(
                entry.default_kids,
                vec!["42424242-4242-4242-4242-424242424242".to_string()],
                "KID が defaultKID に載ること"
            );
            assert_eq!(
                entry.drm_system.system_id, "e2719d58-a985-b3c9-781a-b030af78d30e",
                "systemID が DASH-IF Clear Key の値であること"
            );
            assert!(
                entry.drm_system.pssh.is_some(),
                "ClearKey の pssh がカタログに載ること"
            );
            let track = &catalog.tracks[0];
            assert_eq!(
                track.packaging,
                MsfPackaging::Cmaf,
                "cmaf packaging であること"
            );
            assert_eq!(
                track.packaging_metadata.as_deref(),
                Some(expected_metadata),
                "選択した streamMapping を通知すること: {stream_mapping}"
            );
            assert_eq!(
                track.content_protection_ref_ids,
                Some(vec!["cp-0".to_string()]),
                "映像 track が ClearKey entry を参照すること"
            );

            let init_segment = cmaf_init_segment_from_catalog(&catalog_json);
            let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
            demuxer
                .handle_init_segment(&init_segment)
                .expect("catalog の init segment を demux できること");
            assert!(
                demuxer
                    .pssh_boxes()
                    .iter()
                    .any(|pssh| pssh.system_id == COMMON_SYSTEM_ID),
                "init segment に Common SystemID の ClearKey PSSH が載ること"
            );

            assert_eq!(
                video_objects.len(),
                samples.len(),
                "最初の Group に全サンプルが載ること: mapping={stream_mapping}"
            );
            let first_group_id = video_objects
                .first()
                .map(|(group_id, _, _)| *group_id)
                .expect("映像 Object があること");
            assert!(
                video_objects
                    .iter()
                    .all(|(group_id, _, _)| *group_id == first_group_id),
                "Group 内の全 Object が同じ Group ID に載ること: mapping={stream_mapping}"
            );
            video_objects.sort_by_key(|(_, object, _)| object.object_id);
            let track_encryption =
                TrackEncryption::cenc(KID, 8).expect("8 バイト IV の tenc を作れること");
            let key = ClearKey::new(KID, KEY);
            for (index, ((_, object, payload), (keyframe, _, expected_data))) in
                video_objects.iter().zip(samples.iter()).enumerate()
            {
                assert_eq!(
                    object.object_id, index as u64,
                    "Object ID が Group 内で 0 から 1 ずつ増えること"
                );
                assert!(
                    object.properties_bytes.is_none(),
                    "cmaf の Object は Properties Length を載せないこと: object={index}"
                );
                let demuxed = demuxer
                    .handle_media_segment(payload)
                    .expect("cmaf の Object を demux できること");
                assert_eq!(
                    demuxed.len(),
                    1,
                    "1 Object = 1 sample であること: object={index}"
                );
                let sample = &demuxed[0];
                assert_eq!(
                    sample.timestamp,
                    u64::from(SAMPLE_DURATION) * index as u64,
                    "tfdt が入力サンプルの PTS であること: object={index}"
                );
                assert_eq!(
                    sample.duration, SAMPLE_DURATION,
                    "duration が入力サンプルの尺であること: object={index}"
                );
                assert_eq!(
                    sample.keyframe, *keyframe,
                    "keyframe が入力サンプルと一致すること: object={index}"
                );
                if index == 0 {
                    assert!(
                        matches!(sample.sample_entry, Some(SampleEntry::Encv(_))),
                        "init segment の sample entry が encv であること"
                    );
                }
                let encryption_info = sample
                    .encryption_info
                    .as_ref()
                    .unwrap_or_else(|| panic!("object={index}: demux で SAI を取り出せること"));
                let start = usize::try_from(sample.data_offset).unwrap_or_else(|e| {
                    panic!("object={index}: data_offset が usize に収まること: {e}")
                });
                let ciphertext = &payload[start..start + sample.data_size];
                let decrypted = moq_cenc::cenc::decrypt_sample(
                    &key,
                    &track_encryption,
                    &SampleEncryption {
                        iv: encryption_info.iv.clone(),
                        subsamples: encryption_info.subsamples.clone(),
                    },
                    ciphertext,
                )
                .unwrap_or_else(|e| panic!("object={index}: 暗号文を復号できること: {e}"));
                assert_eq!(
                    decrypted.as_slice(),
                    *expected_data,
                    "復号すると入力サンプルに戻ること: object={index}"
                );
            }

            let result = publisher.stop().await;
            assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
        }
    })
    .await;
}

/// `--stream-mapping object` で映像が Object ごとに独立した Subgroup に載ること
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping): object モードでは
/// 各 Object をそれぞれの Subgroup に載せる。Subgroup ID は `FirstObjectId` で
/// 最初の Object ID から決まるため、Group 内で衝突しない。MP4 パススルーの
/// 経路 (`current_video_writer` を使う送信経路) で成立することを実 stream で固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_mp4_passthrough_with_object_stream_mapping_sends_one_object_per_subgroup() {
    run_with_timeout(async {
        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺 (MP4_TIMESCALE 単位)
        const SAMPLE_DURATION: u32 = 3_000;
        /// 入力 MP4 の映像サンプル数 (最初の 1 つがキーフレーム)
        const SAMPLE_COUNT: usize = 4;

        let fixture = TempMp4::new("object-mapping");
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
            (false, SAMPLE_DURATION, &[0x32, 0x02]),
        ];
        write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 MP4 のパスが UTF-8 であること");
        let config = peer_config_for_url(
            &url,
            &["--input-mp4", fixture_path, "--stream-mapping", "object"],
        );
        assert_eq!(
            config.stream_mapping,
            StreamMapping::Object,
            "object モードが設定に反映されること"
        );

        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let mut received = Vec::new();
        while received.len() < SAMPLE_COUNT {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_subgroup_id(&mut peer).await;
            if track_alias != VIDEO_TRACK_ALIAS {
                // catalog の Subgroup は読み捨てる
                continue;
            }
            assert_eq!(
                objects.len(),
                1,
                "object モードでは 1 Subgroup に 1 Object だけが載ること: group={group_id}, objects={objects:?}"
            );
            let object_id = objects[0].object_id;
            assert_eq!(
                subgroup_id,
                Some(object_id),
                "Subgroup ID が最初の Object ID で解決され、Object ID ごとに一意であること: object_id={object_id}"
            );
            received.push((group_id, object_id));
        }

        let first_group_id = received[0].0;
        assert!(
            received.iter().all(|(group_id, _)| *group_id == first_group_id),
            "object モードでも Group 内の全 Object が同じ Group ID に載ること: received={received:?}"
        );
        assert_eq!(
            received
                .iter()
                .map(|(_, object_id)| *object_id)
                .collect::<Vec<_>>(),
            (0..SAMPLE_COUNT as u64).collect::<Vec<_>>(),
            "Object ID が Group 内で 0 から 1 ずつ増えること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// cmaf のカタログから inline の init segment を取り出す
///
/// cmaf の track は initRef で inline の initDataList entry を指す
/// (draft-ietf-moq-cmsf-02 §3.1)。カタログの JSON を decode して entry の Base64 を
/// 戻し、demuxer に渡せる生の CMAF Header (ftyp + moov) にする。
fn cmaf_init_segment_from_catalog(catalog_json: &[u8]) -> Vec<u8> {
    use base64ct::{Base64, Encoding};
    use shiguredo_moqt::msf::MsfInitDataKind;

    let document = MsfCatalogDocument::decode(catalog_json, MsfCompression::None)
        .expect("cmaf のカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = document else {
        panic!("publisher は完全カタログを送ること");
    };
    assert_eq!(catalog.tracks.len(), 1, "track を 1 本だけ持つこと");
    let entry_id = catalog.tracks[0]
        .init_ref
        .as_deref()
        .expect("cmaf の track は initRef を必須とすること");
    let entry = catalog
        .init_data_list
        .iter()
        .find(|entry| entry.id == entry_id)
        .expect("initRef が指す entry があること");
    assert_eq!(
        entry.kind,
        MsfInitDataKind::Inline,
        "cmaf の initDataList entry は inline であること"
    );
    Base64::decode_vec(&entry.data).expect("inline の data を Base64 で戻せること")
}

/// cmaf の Object 1 つを demux し、送信側が決めた値と一致することを確かめる
///
/// trun に duration / size / flags / data_offset が書かれていることを、
/// `Fmp4SegmentDemuxer` が返す sample の値で固定する。tfdt は送信側が決めた値
/// (`expected_timestamp`) と一致しなければならない。
fn assert_cmaf_chunk_matches(
    demuxer: &mut shiguredo_mp4::demux::Fmp4SegmentDemuxer,
    object: &DecodedSubgroupObject,
    payload: &[u8],
    expected_timestamp: u64,
    expected_duration: u32,
    expected_keyframe: bool,
    expected_data: &[u8],
) {
    assert!(
        object.properties_bytes.is_none(),
        "cmaf の Object は Properties Length を載せないこと: object={}",
        object.object_id
    );
    assert_eq!(
        payload.get(4..8),
        Some(b"moof".as_slice()),
        "Object の payload は moof から始まること: object={}",
        object.object_id
    );
    let samples = demuxer
        .handle_media_segment(payload)
        .expect("moof + mdat を demux できること");
    assert_eq!(
        samples.len(),
        1,
        "1 sample 分の chunk であること: object={}",
        object.object_id
    );
    let sample = &samples[0];
    assert_eq!(
        sample.timestamp, expected_timestamp,
        "demux した時刻が送信側の tfdt と一致すること: object={}",
        object.object_id
    );
    assert_eq!(
        sample.duration, expected_duration,
        "trun の duration が名目値であること: object={}",
        object.object_id
    );
    assert_eq!(
        sample.keyframe, expected_keyframe,
        "trun の flags から keyframe を判定できること: object={}",
        object.object_id
    );
    assert_eq!(
        sample.data_size,
        expected_data.len(),
        "trun の size が sample のサイズと一致すること: object={}",
        object.object_id
    );
    let start = usize::try_from(sample.data_offset).expect("data_offset が usize に収まること");
    assert_eq!(
        &payload[start..start + sample.data_size],
        expected_data,
        "mdat の payload が送信した sample と一致すること: object={}",
        object.object_id
    );
}

/// live capture の cmaf の Object payload から prft を取り出し、moof + mdat を返す
///
/// ISO/IEC 14496-12:2022 §8.16.5.1: prft は次の moof の直前に置く。live capture の
/// Object だけが prft を持ち、`--input-mp4` / `--input-mp4-reencode` の Object は
/// moof から始まる。
fn split_live_capture_prft(payload: &[u8]) -> (&[u8], moq_codec::prft::ProducerReferenceTime) {
    assert_eq!(
        payload.get(4..8),
        Some(b"prft".as_slice()),
        "live capture の Object の payload は prft から始まること"
    );
    let (prft, size) =
        moq_codec::prft::ProducerReferenceTime::decode(payload).expect("prft を解析できること");
    (&payload[size..], prft)
}

/// live capture の prft が tfdt と一致することを確かめる
fn assert_prft_matches_tfdt(
    prft: &moq_codec::prft::ProducerReferenceTime,
    tfdt: u64,
    track_id: u32,
) {
    assert_eq!(
        prft.reference_track_id, track_id,
        "prft の reference_track_ID が track_ID と一致すること"
    );
    assert!(
        moq_codec::prft::is_live_capture_flags(prft.flags),
        "prft の flags が live capture の値であること"
    );
    assert_eq!(
        prft.media_time, tfdt,
        "prft の media_time が tfdt と一致すること"
    );
    assert_eq!(
        moq_codec::prft::ntp_timestamp_to_unix_us(prft.ntp_timestamp),
        i64::try_from(tfdt).expect("tfdt は i64 に収まること"),
        "prft の ntp_timestamp をマイクロ秒へ戻すと tfdt と一致すること"
    );
}

/// `--packaging cmaf` が、カタログに inline の init segment を載せ、1 sample の
/// moof + mdat を Subgroup 0 で送り、tfdt と timescale を入力 MP4 の時間軸に
/// 載せること
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization headers) / §3.3 (Object Packaging):
/// cmaf の Object は 1 sample 分の CMAF chunk (moof + mdat) であり、CMAF Header は
/// カタログの inline entry で運ぶ。tfdt は LOC 経路の Timestamp そのものを使う。
/// `--input-mp4` のパススルーでは入力トラックの timescale とサンプルの PTS を
/// そのまま使うため、送信側の期待値が固定できる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_publishes_single_sample_chunks_in_input_timescale() {
    run_with_timeout(async {
        /// 入力 MP4 の映像トラックのタイムスケール
        const MP4_TIMESCALE: u32 = 90_000;
        /// 入力 MP4 の 1 サンプル分の尺 (MP4_TIMESCALE 単位)
        const SAMPLE_DURATION: u32 = 3_000;

        // キーフレームで Group を区切るため、5 sample で 2 Group になる。
        // 最初の sample は AV1 の Sequence Header OBU を含むキーフレームにする
        let samples: Vec<(bool, u32, &[u8])> = vec![
            (true, SAMPLE_DURATION, AV1_CONFIG_OBUS),
            (false, SAMPLE_DURATION, &[0x32, 0x00]),
            (false, SAMPLE_DURATION, &[0x32, 0x01]),
            (true, SAMPLE_DURATION, &[0x32, 0x02]),
            (false, SAMPLE_DURATION, &[0x32, 0x03]),
        ];
        let fixture = TempMp4::new("cmaf-packaging");
        write_mp4_fixture(fixture.path(), MP4_TIMESCALE, &samples);

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 MP4 のパスが UTF-8 であること");
        let config =
            peer_config_for_url(&url, &["--input-mp4", fixture_path, "--packaging", "cmaf"]);
        assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
        let namespace = config.namespace.clone();
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME]).await;

        // カタログと最初の映像 Group を読む。カタログは最初の映像 Object より先に
        // 送られる (draft-ietf-moq-msf-02 §11.3) が、stream の到着順は保証しないため
        // 両方が揃うまで読む
        let mut catalog_json = None;
        let mut first_group = None;
        while catalog_json.is_none() || first_group.is_none() {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                CATALOG_TRACK_ALIAS => {
                    assert_eq!(subgroup_id, Some(0), "カタログは Subgroup 0 に置かれること");
                    assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                    catalog_json = Some(objects[0].1.clone());
                }
                VIDEO_TRACK_ALIAS => {
                    assert!(
                        first_group.is_none(),
                        "最初の映像 Group を 2 度読まないこと"
                    );
                    first_group = Some((group_id, subgroup_id, objects));
                }
                other => panic!("配信していない track alias の stream が届いた: {other}"),
            }
        }
        let catalog_json = catalog_json.expect("カタログの Object を受信できること");
        let (first_group_id, subgroup_id, objects) =
            first_group.expect("最初の映像 Group を受信できること");

        // カタログの内容: packaging が cmaf で、inline の init segment を持ち、
        // 既定の group の streamMapping を映像 track にだけ持ち、object-property の
        // entry を持たない
        let document = MsfCatalogDocument::decode(&catalog_json, MsfCompression::None)
            .expect("cmaf のカタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = &document else {
            panic!("publisher は完全カタログを送ること");
        };
        let track = &catalog.tracks[0];
        assert_eq!(track.packaging, MsfPackaging::Cmaf);
        assert_eq!(
            track.packaging_metadata.as_deref(),
            Some("streamMapping=group"),
            "cmaf の映像 track は既定の group の streamMapping を載せること"
        );
        assert!(
            track.content_protection_ref_ids.is_none(),
            "保護されていない cmaf の track は contentProtectionRefIDs を持たないこと"
        );
        assert!(
            catalog
                .init_data_list
                .iter()
                .all(|entry| entry.kind == shiguredo_moqt::msf::MsfInitDataKind::Inline),
            "initDataList は inline の entry だけを持つこと"
        );
        let init_segment = cmaf_init_segment_from_catalog(&catalog_json);

        // 最初の Group はキーフレームから次のキーフレームまでであり、
        // 1 Object = 1 sample の moof + mdat が Subgroup 0 に載る
        assert_eq!(
            subgroup_id,
            Some(0),
            "cmaf の Object は Subgroup 0 に置かれること"
        );
        assert_eq!(
            objects.len(),
            3,
            "最初の Group はキーフレームから次のキーフレームまでであること: group={first_group_id}"
        );

        let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init_segment)
            .expect("カタログの init segment を demux できること");
        let tracks = demuxer.tracks().expect("初期化した track 情報を取れること");
        assert_eq!(tracks.len(), 1, "init segment は 1 track を持つこと");
        assert_eq!(
            tracks[0].timescale.get(),
            MP4_TIMESCALE,
            "timescale が入力トラックの timescale であること"
        );

        // 最初の Group の tfdt は入力サンプルの PTS そのものであり、
        // keyframe は Group の先頭だけになる
        let first_group_payloads: Vec<Vec<u8>> = objects
            .iter()
            .map(|(_, payload)| payload.to_vec())
            .collect();
        for (index, ((object, payload), (timestamp, keyframe, data))) in objects
            .iter()
            .zip([
                (0u64, true, AV1_CONFIG_OBUS.to_vec()),
                (u64::from(SAMPLE_DURATION), false, vec![0x32, 0x00]),
                (u64::from(SAMPLE_DURATION) * 2, false, vec![0x32, 0x01]),
            ])
            .enumerate()
        {
            assert_eq!(
                object.object_id, index as u64,
                "Object ID が Group 内で 0 から 1 ずつ増えること"
            );
            assert_cmaf_chunk_matches(
                &mut demuxer,
                object,
                payload,
                timestamp,
                SAMPLE_DURATION,
                keyframe,
                &data,
            );
        }

        // 受信 SUBSCRIBE の購読者にも同じ Group を送ること。購読は次の Group から
        // 届くため、PUBLISH と購読の両方で同じ Group ID の payload を集める
        let subscribe_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                request_id: subscribe_request_id,
                track_namespace: namespace.clone(),
                track_name: b"video".to_vec(),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE を送信できること");
        expect_subscribe_ok(
            wait_for(peer.recv_response(subscribe_request_id))
                .await
                .expect("SUBSCRIBE_OK を読めること"),
        );

        let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut matched = None;
        while matched.is_none() {
            let (track_alias, group_id, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
            let payloads: Vec<Vec<u8>> = objects
                .iter()
                .map(|(_, payload)| payload.to_vec())
                .collect();
            match track_alias {
                CATALOG_TRACK_ALIAS => continue,
                VIDEO_TRACK_ALIAS => {
                    publish_groups.insert(group_id, payloads);
                }
                _ => {
                    peer_groups.insert(group_id, payloads);
                }
            }
            matched = publish_groups
                .iter()
                .find_map(|(group_id, publish_payloads)| {
                    peer_groups.get(group_id).map(|peer_payloads| {
                        (*group_id, publish_payloads.clone(), peer_payloads.clone())
                    })
                });
        }
        let (matched_group_id, publish_payloads, peer_payloads) =
            matched.expect("同じ Group ID の PUBLISH と購読の stream が揃うこと");
        assert_eq!(
            publish_payloads, peer_payloads,
            "PUBLISH と受信 SUBSCRIBE の購読で同じ bytes を送ること: group={matched_group_id}"
        );

        // FETCH (`media_cache`) でも同じ bytes を返すこと
        //
        // media_cache は PUBLISH の filter を通過した Object だけを保持し、
        // `serve_fetch_entries` は保持した Object の has_properties をそのまま使う。
        // cmaf の Object は Properties を載せないため、FETCH の entry にも
        // Properties Length が載らない。
        let fetch_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        let end_object = u64::try_from(first_group_payloads.len() - 1)
            .expect("Group の Object 数が u64 に収まること");
        wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id: fetch_request_id,
            track_namespace: namespace.clone(),
            track_name: b"video".to_vec(),
            parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: first_group_id,
                    object_id: 0,
                },
                end_group_delta: 0,
                end_object,
            }),
        })))
        .await
        .expect("FETCH を送信できること");
        expect_request_ok(
            wait_for(peer.recv_response(fetch_request_id))
                .await
                .expect("FETCH_OK を読めること"),
        );
        // 配信中の映像 stream が混ざり得るため、FETCH 応答の Request ID が一致する
        // stream を見つけるまで読み進める
        let mut fetched = None;
        for _ in 0..16 {
            let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                .await
                .expect("FETCH 応答 stream を読めること");
            if end != RequestStreamEnd::Fin {
                continue;
            }
            if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                fetched = Some(entries);
                break;
            }
        }
        let entries = fetched.expect("FETCH 応答を受け取れること");
        let fetched_payloads: Vec<Vec<u8>> = entries
            .iter()
            .map(|(entry, payload)| match entry {
                DecodedFetchEntry::Object(object) => {
                    assert!(
                        object.properties_bytes.is_none(),
                        "cmaf の Object は FETCH 応答でも Properties Length を載せないこと"
                    );
                    payload.to_vec()
                }
                other => panic!("FETCH 応答は Object だけであること: {other:?}"),
            })
            .collect();
        assert_eq!(
            fetched_payloads, first_group_payloads,
            "FETCH 応答が PUBLISH と同じ bytes を返すこと: group={first_group_id}"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// `--packaging cmaf` の live capture の映像が、カタログ公開後に保持した最初の
/// キーフレームから送出され、timescale が 1,000,000 で tfdt が Unix epoch マイクロ秒に
/// なること
///
/// エンコーダ経路の映像は、カタログ確定まで保持した sample を送出するときに
/// キーフレームの sample entry を組み直す。保持した時点の Video Config を捨てると
/// AV1 の sample entry を組み立てられず、最初の Group を送出できない。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_flushes_buffered_video_frames_from_live_capture() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.extend_from_slice(&["--no-audio", "--packaging", "cmaf"]);
        let config = peer_config_for_url(&url, &args);
        assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
        let expected_duration =
            cmaf_packaging::video_sample_duration(1_000_000, config.fps);
        let namespace = config.namespace.clone();
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
            .await;

        // カタログと最初の映像 Group を読む
        let mut catalog_json = None;
        let mut first_group = None;
        while catalog_json.is_none() || first_group.is_none() {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                CATALOG_TRACK_ALIAS => {
                    assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                    catalog_json = Some(objects[0].1.clone());
                }
                VIDEO_TRACK_ALIAS => {
                    assert!(
                        first_group.is_none(),
                        "最初の映像 Group を 2 度読まないこと"
                    );
                    first_group = Some((group_id, subgroup_id, objects));
                }
                other => panic!("配信していない track alias の stream が届いた: {other}"),
            }
        }
        let catalog_json = catalog_json.expect("カタログの Object を受信できること");
        let (group_id, subgroup_id, objects) =
            first_group.expect("最初の映像 Group を受信できること");
        assert_eq!(
            subgroup_id,
            Some(0),
            "cmaf の Object は Subgroup 0 に置かれること"
        );
        assert!(
            !objects.is_empty(),
            "カタログ公開後に保持したキーフレームから Group が始まること: group={group_id}"
        );

        let init_segment = cmaf_init_segment_from_catalog(&catalog_json);
        let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init_segment)
            .expect("カタログの init segment を demux できること");
        let tracks = demuxer.tracks().expect("初期化した track 情報を取れること");
        assert_eq!(
            tracks[0].timescale.get(),
            1_000_000,
            "live capture の timescale は 1,000,000 であること"
        );

        let now_us = epoch_us_now();
        let mut previous_tfdt = None;
        for (index, (object, payload)) in objects.iter().enumerate() {
            let (chunk_body, prft) = split_live_capture_prft(payload);
            assert_eq!(
                chunk_body.get(4..8),
                Some(b"moof".as_slice()),
                "prft の直後に moof が続くこと: object={}",
                object.object_id
            );
            let samples = demuxer
                .handle_media_segment(payload)
                .expect("moof + mdat を demux できること");
            assert_eq!(
                samples.len(),
                1,
                "1 Object = 1 sample であること: object={}",
                object.object_id
            );
            let sample = &samples[0];
            assert_prft_matches_tfdt(
                &prft,
                sample.timestamp,
                cmaf_packaging::CMAF_TRACK_ID,
            );
            assert_eq!(
                sample.duration, expected_duration,
                "trun の duration が fps から求めた名目値であること"
            );
            if index == 0 {
                assert!(
                    sample.keyframe,
                    "Group の先頭の Object はキーフレームであること"
                );
                // live capture の tfdt は capture の Unix epoch マイクロ秒である
                assert!(
                    sample.timestamp.abs_diff(now_us) < 10_000_000,
                    "tfdt が Unix epoch マイクロ秒であること: tfdt={}, now={now_us}",
                    sample.timestamp
                );
            } else {
                assert!(
                    !sample.keyframe,
                    "Group の途中の Object はキーフレームでないこと: object={}",
                    object.object_id
                );
            }
            if let Some(previous) = previous_tfdt {
                assert!(
                    sample.timestamp > previous,
                    "tfdt が Group の並びで逆行しないこと: previous={previous}, tfdt={}",
                    sample.timestamp
                );
            }
            previous_tfdt = Some(sample.timestamp);
        }

        // FETCH (media_cache) でも prft を含む同じ bytes を返すこと
        let first_group_payloads: Vec<Vec<u8>> = objects
            .iter()
            .map(|(_, payload)| payload.to_vec())
            .collect();
        let fetch_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        let end_object = u64::try_from(first_group_payloads.len() - 1)
            .expect("Group の Object 数が u64 に収まること");
        wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id: fetch_request_id,
            track_namespace: namespace.clone(),
            track_name: b"video".to_vec(),
            parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id,
                    object_id: 0,
                },
                end_group_delta: 0,
                end_object,
            }),
        })))
        .await
        .expect("FETCH を送信できること");
        expect_request_ok(
            wait_for(peer.recv_response(fetch_request_id))
                .await
                .expect("FETCH_OK を読めること"),
        );
        let mut fetched = None;
        for _ in 0..16 {
            let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                .await
                .expect("FETCH 応答 stream を読めること");
            if end != RequestStreamEnd::Fin {
                continue;
            }
            if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                fetched = Some(entries);
                break;
            }
        }
        let entries = fetched.expect("FETCH 応答を受け取れること");
        let fetched_payloads: Vec<Vec<u8>> = entries
            .iter()
            .map(|(entry, payload)| match entry {
                DecodedFetchEntry::Object(object) => {
                    assert!(
                        object.properties_bytes.is_none(),
                        "cmaf の Object は FETCH 応答でも Properties Length を載せないこと"
                    );
                    payload.to_vec()
                }
                other => panic!("FETCH 応答は Object だけであること: {other:?}"),
            })
            .collect();
        assert_eq!(
            fetched_payloads, first_group_payloads,
            "FETCH 応答が prft を含む PUBLISH と同じ bytes を返すこと: group={group_id}"
        );

        // 受信 SUBSCRIBE の購読者にも同じ Group を同じ bytes で送ること。prft を
        // 含む payload が経路ごとに組み直されていないことを確かめる
        let subscribe_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        wait_for(peer.send_request_start(ControlMessage::Subscribe(Subscribe {
            request_id: subscribe_request_id,
            track_namespace: namespace.clone(),
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        })))
        .await
        .expect("SUBSCRIBE を送信できること");
        expect_subscribe_ok(
            wait_for(peer.recv_response(subscribe_request_id))
                .await
                .expect("SUBSCRIBE_OK を読めること"),
        );
        let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut matched = None;
        while matched.is_none() {
            let (track_alias, group_id, _, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            let payloads: Vec<Vec<u8>> = objects
                .iter()
                .map(|(_, payload)| payload.to_vec())
                .collect();
            match track_alias {
                CATALOG_TRACK_ALIAS => continue,
                VIDEO_TRACK_ALIAS => {
                    publish_groups.insert(group_id, payloads);
                }
                _ => {
                    peer_groups.insert(group_id, payloads);
                }
            }
            matched = publish_groups.iter().find_map(|(group_id, publish_payloads)| {
                peer_groups.get(group_id).map(|peer_payloads| {
                    (
                        *group_id,
                        publish_payloads.clone(),
                        peer_payloads.clone(),
                    )
                })
            });
        }
        let (matched_group_id, publish_payloads, peer_payloads) =
            matched.expect("同じ Group ID の PUBLISH と購読の stream が揃うこと");
        assert_eq!(
            publish_payloads, peer_payloads,
            "PUBLISH と受信 SUBSCRIBE の購読で prft を含む同じ bytes を送ること: group={matched_group_id}"
        );
        for payload in &publish_payloads {
            assert_eq!(
                payload.get(4..8),
                Some(b"prft".as_slice()),
                "購読へ送る Object も prft から始まること"
            );
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// `--packaging cmaf` の音声が datagram ではなく Subgroup 0 で送られ、1 sample の
/// moof + mdat と Unix epoch マイクロ秒の tfdt を持つこと
///
/// draft-ietf-moq-msf-02 §6: packaging が定めない限り Object は Subgroup 0 に置く。
/// cmaf の音声は `--audio-subgroup` を指定しなくても subgroup 配送になる。
/// live capture の timescale は 1,000,000 であり、tfdt は capture の Unix epoch
/// マイクロ秒になる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_packaging_sends_audio_in_subgroups() {
    run_with_timeout(async {
        /// live capture の音声の timescale (Unix epoch マイクロ秒)
        const AUDIO_TIMESCALE: u32 = 1_000_000;
        /// Opus の 20 ms を timescale 単位にした値
        const SAMPLE_DURATION: u32 = 20_000;

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let config = peer_config_for_url(
            &url,
            &["--no-video", "--fake-capture-device", "--packaging", "cmaf"],
        );
        assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
        assert!(
            !config.audio_datagram,
            "cmaf の音声は datagram を使わないこと"
        );
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(
            &mut peer,
            &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // カタログと音声の Subgroup を読む。音声は 1 フレーム = 1 Object = 1 Group
        let mut catalog_json = None;
        let mut audio_streams = Vec::new();
        while catalog_json.is_none() || audio_streams.len() < 3 {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                CATALOG_TRACK_ALIAS => {
                    assert_eq!(objects.len(), 1, "カタログは 1 Object であること");
                    catalog_json = Some(objects[0].1.clone());
                }
                AUDIO_TRACK_ALIAS => {
                    assert_eq!(
                        subgroup_id,
                        Some(0),
                        "cmaf の音声 Object は Subgroup 0 に置かれること"
                    );
                    assert_eq!(
                        objects.len(),
                        1,
                        "1 フレーム = 1 Object = 1 Group であること: group={group_id}"
                    );
                    assert_eq!(
                        objects[0].0.object_id, 0,
                        "音声の Group は Object ID 0 を持つこと"
                    );
                    assert!(
                        objects[0].0.properties_bytes.is_none(),
                        "cmaf の音声 Object は Properties Length を載せないこと"
                    );
                    audio_streams.push((group_id, objects[0].1.clone()));
                }
                other => panic!("配信していない track alias の stream が届いた: {other}"),
            }
        }
        let catalog_json = catalog_json.expect("カタログの Object を受信できること");
        let init_segment = cmaf_init_segment_from_catalog(&catalog_json);

        let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init_segment)
            .expect("カタログの init segment を demux できること");
        let tracks = demuxer.tracks().expect("初期化した track 情報を取れること");
        assert_eq!(tracks.len(), 1, "音声の track を 1 本だけ持つこと");
        assert_eq!(
            tracks[0].timescale.get(),
            AUDIO_TIMESCALE,
            "live capture の音声の timescale は 1,000,000 であること"
        );

        let now_us = epoch_us_now();
        let mut previous_tfdt = None;
        for (group_id, payload) in &audio_streams {
            // live capture の音声 Object は prft + moof + mdat であること
            let (chunk_body, prft) = split_live_capture_prft(payload);
            assert_eq!(
                chunk_body.get(4..8),
                Some(b"moof".as_slice()),
                "prft の直後に音声の moof が続くこと: group={group_id}"
            );
            let samples = demuxer
                .handle_media_segment(payload)
                .expect("音声の moof + mdat を demux できること");
            assert_eq!(samples.len(), 1, "1 Object = 1 sample であること");
            let sample = &samples[0];
            assert_prft_matches_tfdt(&prft, sample.timestamp, cmaf_packaging::CMAF_TRACK_ID);
            assert!(sample.keyframe, "音声の sample は sync sample であること");
            assert_eq!(
                sample.duration, SAMPLE_DURATION,
                "trun の duration が Opus の 20 ms であること"
            );
            // live capture の tfdt は capture の Unix epoch マイクロ秒である。
            // テスト実行時刻から大きく離れていないことを確かめる
            assert!(
                sample.timestamp.abs_diff(now_us) < 10_000_000,
                "tfdt が Unix epoch マイクロ秒であること: tfdt={}, now={now_us}",
                sample.timestamp
            );
            if let Some(previous) = previous_tfdt {
                assert!(
                    sample.timestamp > previous,
                    "tfdt が Group の並びで逆行しないこと: previous={previous}, tfdt={}",
                    sample.timestamp
                );
            }
            previous_tfdt = Some(sample.timestamp);
            // trun の size と data_offset が mdat の payload を指すこと
            let start =
                usize::try_from(sample.data_offset).expect("data_offset が usize に収まること");
            assert_eq!(
                sample.data_size,
                payload.len() - start,
                "trun の size が mdat の payload のサイズと一致すること"
            );
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// CMAF 入力のカタログが Content Protection と refID を渡すこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections) / §5.2.2 (Content Protection
/// Reference IDs): 保護された CMAF 入力を配信するときは、CMAF Header の pssh から
/// 作った entry を root に載せ、track が refID で参照する。平文の入力ではどちらも
/// 持たない。
#[test]
fn prepare_catalog_tracks_passes_protected_cmaf_content_protections() {
    let fixture = TempMp4::new("cmaf-protected");
    write_protected_cmaf_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let config = peer_config(&["--input-cmaf", fixture_path]);
    let inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_audio_reader: None,
        cmaf_reader: Some(
            CmafVideoReader::open(fixture.path(), DrmOptions::default())
                .expect("保護された CMAF を開けること"),
        ),
    };
    // CMAF 入力はエンコーダを使わないため、カタログに使う値だけを埋める
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };

    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        1,
        "pssh ごとに 1 つの Content Protection を持つこと"
    );
    assert_eq!(
        tracks.content_protections[0].ref_id, "cp-0",
        "refID が規則どおりであること"
    );
    let catalog_video = tracks.video.as_ref().expect("映像トラックを持つこと");
    assert_eq!(
        catalog_video.content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "track が Content Protection を参照すること"
    );

    // 平文の CMAF 入力は Content Protection を持たない
    let plain_fixture = TempMp4::new("cmaf-clear");
    write_cmaf_fixture(plain_fixture.path());
    let plain_path = plain_fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let plain_config = peer_config(&["--input-cmaf", plain_path]);
    let plain_inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_audio_reader: None,
        cmaf_reader: Some(
            CmafVideoReader::open(plain_fixture.path(), DrmOptions::default())
                .expect("平文の CMAF を開けること"),
        ),
    };
    // 生成した Content Protection をカタログ JSON に通し、入力由来の UUID が
    // MsfCatalog の検証と decode / encode の往復を通ることを固定する
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: None,
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("カタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &document else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        catalog.content_protections.len(),
        1,
        "root の contentProtections が 1 要素であること"
    );
    assert_eq!(
        catalog.content_protections[0].drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
        "Widevine の systemID が UUID 表記で載ること"
    );
    assert_eq!(
        catalog.content_protections[0].default_kids,
        vec!["11111111-1111-1111-1111-111111111111".to_string()],
        "tenc の KID が UUID 表記で載ること"
    );
    assert_eq!(
        catalog.content_protections[0].scheme.as_str(),
        "cenc",
        "schm の scheme_type が scheme に載ること"
    );
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "track が contentProtectionRefIDs を持つこと"
    );
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );

    let plain_tracks = prepare_catalog_tracks(&plain_config, &plain_inputs, &video, &audio)
        .expect("平文のカタログのトラックを組み立てられること");
    assert!(
        plain_tracks.content_protections.is_empty(),
        "平文の配信は Content Protection を持たないこと"
    );
    assert!(
        plain_tracks
            .video
            .as_ref()
            .expect("映像トラックを持つこと")
            .content_protection_ref_ids
            .is_none(),
        "平文の track は refID を持たないこと"
    );
}

/// `--input-cmaf` の DRM オプションがカタログの Content Protection に配線されること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.2 (Content Protection
/// Reference IDs): `--drm-system` で選んだシステムの entry に `--drm-la-url` を載せ、
/// track がその entry を参照する。DRM の値は `CatalogContext` に保持され、GOAWAY
/// 移行後のカタログ再構築でも同じ値を使う。保護されていない track ではオプションを
/// 無視し、entry も `contentProtectionRefIDs` も作らない。
#[test]
fn prepare_inputs_wires_the_drm_options_to_the_catalog() {
    let fixture = TempMp4::new("cmaf-drm-options");
    write_protected_cmaf_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-system",
        "widevine",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let inputs =
        prepare_inputs(&mut config).expect("保護された CMAF と DRM オプションを扱えること");
    // CMAF 入力はエンコーダを使わないため、カタログに使う値だけを埋める
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };
    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        1,
        "pssh ごとに 1 つの Content Protection を持つこと"
    );
    assert_eq!(
        tracks.content_protections[0].drm_system.la_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/license".to_string(),
            kind: None,
        }),
        "選択した Widevine の entry に laURL を載せること"
    );

    // CatalogContext に渡した値を JSON にすると、GOAWAY 移行後の再構築と同じ経路で
    // laURL が url だけの JSON になる
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: None,
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("カタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &document else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        catalog.content_protections[0].drm_system.la_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/license".to_string(),
            kind: None,
        }),
        "laURL がカタログの decode を往復すること"
    );
    assert_eq!(
        catalog.content_protections[0].drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
        "systemID が decode を往復すること"
    );
    assert_eq!(
        catalog.content_protections[0].default_kids,
        vec!["11111111-1111-1111-1111-111111111111".to_string()],
        "defaultKID が decode を往復すること"
    );
    assert_eq!(
        catalog.content_protections[0].scheme.as_str(),
        "cenc",
        "scheme が decode を往復すること"
    );
    assert!(
        catalog.content_protections[0].drm_system.pssh.is_some(),
        "pssh が decode を往復すること"
    );
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "track の contentProtectionRefIDs が decode を往復すること"
    );
    let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
    assert!(
        text.contains(r#""laURL":{"url":"https://example.com/license"}"#),
        "laURL の JSON が url だけを持つこと: {text}"
    );
    assert!(
        !text.contains(r#""laURL":{"url":"https://example.com/license","type""#),
        "laURL に type が入らないこと: {text}"
    );

    // 保護されていない track では DRM オプションを無視する
    let plain_fixture = TempMp4::new("cmaf-drm-plain");
    write_cmaf_fixture(plain_fixture.path());
    let plain_path = plain_fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut plain_config = peer_config(&[
        "--input-cmaf",
        plain_path,
        "--drm-system",
        "clearkey",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let plain_inputs =
        prepare_inputs(&mut plain_config).expect("平文の CMAF と DRM オプションを扱えること");
    let plain_tracks = prepare_catalog_tracks(&plain_config, &plain_inputs, &video, &audio)
        .expect("平文のカタログのトラックを組み立てられること");
    assert!(
        plain_tracks.content_protections.is_empty(),
        "保護されていない track では Content Protection を作らないこと"
    );
    assert!(
        plain_tracks
            .video
            .as_ref()
            .expect("映像トラックを持つこと")
            .content_protection_ref_ids
            .is_none(),
        "保護されていない track は refID を持たないこと"
    );
}

/// `--drm-cert-url` が FairPlay の Content Protection をカタログへ配線されること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL) / §5.2.1.4.5 (PSSH): 入力の
/// FairPlay の pssh は Base64 のまま残し、`--drm-cert-url` を `certURL` に載せる。
/// track はその entry の refID を参照し、catalog の decode / encode を往復する。
#[test]
fn prepare_inputs_wires_the_fairplay_certificate_url_to_the_catalog() {
    let fixture = TempMp4::new("cmaf-fairplay-cert");
    write_protected_cmaf_fixture_with_system(fixture.path(), FAIRPLAY_SYSTEM_ID);
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let inputs = prepare_inputs(&mut config).expect("FairPlay の pssh と証明書 URL を扱えること");
    // CMAF 入力はエンコーダを使わないため、カタログに使う値だけを埋める
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };
    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        1,
        "FairPlay の entry を 1 つだけ作ること"
    );
    let entry = &tracks.content_protections[0];
    assert_eq!(
        entry.drm_system.system_id, "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
        "systemID が FairPlay の値であること"
    );
    assert_eq!(
        entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/fairplay/cert".to_string(),
            kind: None,
        }),
        "certURL が url だけを持つこと"
    );
    assert!(
        entry.drm_system.pssh.is_some(),
        "入力の FairPlay の pssh を残すこと"
    );
    assert!(
        entry.drm_system.la_url.is_none(),
        "laURL の指定が無ければ載せないこと"
    );

    // CatalogContext に渡した値をカタログ JSON にし、decode / encode を往復する
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: None,
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("カタログ JSON を組み立てられること");
    let text = String::from_utf8(json).expect("カタログ JSON が UTF-8 であること");
    assert!(
        text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert"}"#),
        "certURL の JSON が url だけを持つこと: {text}"
    );
    assert!(
        !text.contains(r#""certURL":{"url":"https://example.com/fairplay/cert","type""#),
        "certURL に type が入らないこと: {text}"
    );
    let document = MsfCatalogDocument::decode(text.as_bytes(), MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &document else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        catalog.content_protections[0].drm_system.system_id, "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
        "systemID が decode を往復すること"
    );
    assert_eq!(
        catalog.content_protections[0].drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/fairplay/cert".to_string(),
            kind: None,
        }),
        "certURL が decode を往復すること"
    );
    assert!(
        catalog.content_protections[0].drm_system.pssh.is_some(),
        "pssh が decode を往復すること"
    );
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "track の contentProtectionRefIDs が decode を往復すること"
    );
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );
}

/// FairPlay の pssh が無く `--drm-cert-url` だけの入力でも catalog を publish できること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): FairPlay の pssh は Optional であるため、
/// `certURL` だけで宣言できる。pssh を持たない保護 track の従来のエラーにならない。
#[test]
fn prepare_inputs_declares_fairplay_without_pssh() {
    let fixture = TempMp4::new("cmaf-fairplay-no-pssh");
    write_protected_cmaf_fixture_without_pssh(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let inputs =
        prepare_inputs(&mut config).expect("pssh の無い保護 track を FairPlay として扱えること");
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };
    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        1,
        "FairPlay の entry を 1 つだけ作ること"
    );
    let entry = &tracks.content_protections[0];
    assert_eq!(
        entry.drm_system.system_id, "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
        "systemID が FairPlay の値であること"
    );
    assert_eq!(
        entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/fairplay/cert".to_string(),
            kind: None,
        }),
        "certURL を載せること"
    );
    assert!(
        entry.drm_system.pssh.is_none(),
        "pssh を持たない entry であること"
    );

    // カタログの decode は FairPlay の certURL を必須とするため、往復できること
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: None,
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("カタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );
}

/// FairPlay 以外の pssh だけの入力に `--drm-cert-url` を指定すると、FairPlay の
/// entry を別に足すこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL) / §5.2.1.4.5 (PSSH): pssh が
/// Widevine だけでも、certURL だけで FairPlay を宣言できる。Widevine の entry には
/// certURL を載せず、track は両方の entry を参照する。
#[test]
fn prepare_inputs_adds_fairplay_alongside_widevine() {
    let fixture = TempMp4::new("cmaf-fairplay-widevine");
    write_protected_cmaf_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-system",
        "widevine",
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let inputs = prepare_inputs(&mut config)
        .expect("Widevine と FairPlay の Content Protection を扱えること");
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };
    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        2,
        "Widevine と FairPlay の 2 entry を作ること"
    );
    let widevine_entry = tracks
        .content_protections
        .iter()
        .find(|entry| entry.drm_system.system_id == "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed")
        .expect("Widevine の entry を持つこと");
    assert!(
        widevine_entry.drm_system.cert_url.is_none(),
        "Widevine に certURL を載せないこと"
    );
    assert!(
        widevine_entry.drm_system.pssh.is_some(),
        "Widevine の pssh を残すこと"
    );
    let fairplay_entry = tracks
        .content_protections
        .iter()
        .find(|entry| entry.drm_system.system_id == "94ce86fb-07ff-4f43-adb8-93d2fa968ca2")
        .expect("FairPlay の entry を持つこと");
    assert_eq!(
        fairplay_entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/fairplay/cert".to_string(),
            kind: None,
        }),
        "FairPlay に certURL を載せること"
    );
    assert_eq!(
        tracks
            .video
            .as_ref()
            .expect("映像トラックを持つこと")
            .content_protection_ref_ids
            .as_deref(),
        Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
        "track が両方の entry を参照すること"
    );

    // カタログの decode / encode を往復する
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: None,
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("カタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );
}

/// 映像と音声の両方に `--drm-cert-url` と `--drm-la-url` を指定したとき、FairPlay を
/// システム数に数えずに Widevine の entry へ laURL を載せること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL) / §5.2.1.4.3 (Certificate URL):
/// FairPlay は laURL の適用先にしない。映像が FairPlay と Widevine、音声が Widevine でも
/// 適用先の Widevine は 1 つであるため、`--drm-system` を省略して成功する。
/// `--drm-cert-url` は映像 track にだけ適用する。
#[test]
fn prepare_inputs_assigns_the_urls_across_the_video_and_audio_tracks() {
    let video_fixture = TempMp4::new("cmaf-fairplay-widevine-av-video");
    write_protected_cmaf_fixture_with_pssh_boxes(
        video_fixture.path(),
        vec![
            PsshBox {
                version: 0,
                system_id: FAIRPLAY_SYSTEM_ID,
                kids: Vec::new(),
                data: b"fairplay".to_vec(),
            },
            PsshBox {
                version: 0,
                system_id: WIDEVINE_SYSTEM_ID,
                kids: Vec::new(),
                data: b"widevine".to_vec(),
            },
        ],
    );
    let audio_fixture = TempMp4::new("cmaf-fairplay-widevine-av-audio");
    write_protected_cmaf_audio_fixture(audio_fixture.path());
    let video_path = video_fixture
        .path()
        .to_str()
        .expect("一時映像 CMAF のパスが UTF-8 であること");
    let audio_path = audio_fixture
        .path()
        .to_str()
        .expect("一時音声 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        video_path,
        "--input-cmaf-audio",
        audio_path,
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let inputs = prepare_inputs(&mut config)
        .expect("FairPlay を数えなければ映像と音声の URL を割り当てられること");
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };
    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");

    assert_eq!(
        tracks.content_protections.len(),
        3,
        "映像 2 entry と音声 1 entry を連結すること"
    );
    let fairplay_entry = tracks
        .content_protections
        .iter()
        .find(|entry| entry.drm_system.system_id == "94ce86fb-07ff-4f43-adb8-93d2fa968ca2")
        .expect("FairPlay の entry を持つこと");
    assert_eq!(
        fairplay_entry.drm_system.cert_url,
        Some(CmsfDrmUrl {
            url: "https://example.com/fairplay/cert".to_string(),
            kind: None,
        }),
        "FairPlay に certURL を載せること"
    );
    assert!(
        fairplay_entry.drm_system.la_url.is_none(),
        "FairPlay に laURL を載せないこと"
    );
    for widevine_entry in tracks
        .content_protections
        .iter()
        .filter(|entry| entry.drm_system.system_id == "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed")
    {
        assert_eq!(
            widevine_entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: "https://example.com/license".to_string(),
                kind: None,
            }),
            "Widevine の entry に laURL を載せること"
        );
        assert!(
            widevine_entry.drm_system.cert_url.is_none(),
            "Widevine に certURL を載せないこと"
        );
    }
    assert_eq!(
        tracks
            .video
            .as_ref()
            .expect("映像トラックを持つこと")
            .content_protection_ref_ids
            .as_deref(),
        Some(&["cp-0".to_string(), "cp-1".to_string()][..]),
        "映像 track が映像の 2 entry を参照すること"
    );
    assert_eq!(
        tracks
            .audio
            .as_ref()
            .expect("音声トラックを持つこと")
            .content_protection_ref_ids
            .as_deref(),
        Some(&["cp-audio-0".to_string()][..]),
        "音声 track が音声の entry を参照すること"
    );
    assert!(
        tracks
            .content_protections
            .iter()
            .filter(|entry| entry.ref_id.starts_with("cp-audio-"))
            .all(|entry| entry.drm_system.cert_url.is_none()),
        "音声 track に FairPlay の entry を作らないこと"
    );

    // カタログの decode / encode を往復する
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: tracks.audio.take(),
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("映像と音声のカタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );
}

/// 保護されていない入力に `--drm-cert-url` だけを指定すると、Content Protection を
/// 作らずに無視すること
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されて
/// いない track に `contentProtectionRefIDs` を載せてはならない。警告は
/// [`drm_options_on_a_plain_cmaf_input_warn_once`] とは別に、映像と音声を見た後で
/// 1 回だけ出す。
#[test]
fn prepare_inputs_ignores_the_certificate_url_on_a_plain_track() {
    let fixture = TempMp4::new("cmaf-cert-plain");
    write_cmaf_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let inputs =
        prepare_inputs(&mut config).expect("保護されていない CMAF と証明書 URL を扱えること");
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 64,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };
    let tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("平文のカタログのトラックを組み立てられること");
    assert!(
        tracks.content_protections.is_empty(),
        "contentProtections を作らないこと"
    );
    assert!(
        tracks
            .video
            .as_ref()
            .expect("映像トラックを持つこと")
            .content_protection_ref_ids
            .is_none(),
        "contentProtectionRefIDs を作らないこと"
    );
}

/// `--input-cmaf-audio` の入力をカタログの音声トラックへ渡すこと
///
/// draft-einarsson-moq-locmaf-02 §5 / §6: locmaf の track は packagingMetadata に
/// version を持ち、CMAF Header を inline の initDataList entry として initRef から指す。
/// codec / samplerate / channelConfig / bitrate は CMAF Header の sample entry と
/// 入力の全 sample から取る。オーディオの設定は Object property で送らない。
#[test]
fn prepare_catalog_tracks_uses_the_cmaf_audio_track() {
    let fixture = TempMp4::new("cmaf-audio-catalog");
    write_cmaf_audio_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let config = peer_config(&["--input-cmaf-audio", fixture_path]);
    let inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_reader: None,
        cmaf_audio_reader: Some(
            CmafAudioReader::open(fixture.path(), DrmOptions::default())
                .expect("音声の CMAF を開けること"),
        ),
    };
    // CMAF 音声入力はエンコーダを使わないため、カタログに使う値だけを埋める
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 0,
        encode_height: 0,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };

    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("カタログのトラックを組み立てられること");
    assert!(
        tracks.video.is_none(),
        "音声だけの入力は映像トラックを載せないこと"
    );
    let catalog_audio = tracks.audio.as_ref().expect("音声トラックを載せること");
    assert_eq!(
        catalog_audio.packaging,
        MsfPackaging::Locmaf,
        "LOCMAF packaging で配信すること"
    );
    assert!(
        catalog_audio.init_segment.is_some(),
        "CMAF Header を init segment として保持すること"
    );
    assert_eq!(
        catalog_audio.codec, "opus",
        "sample entry の codec を使うこと"
    );
    assert_eq!(
        catalog_audio.samplerate, 48_000,
        "sample entry の samplerate を使うこと"
    );
    assert_eq!(
        catalog_audio.channel_config, "1",
        "sample entry の channelcount を channelConfig にすること"
    );
    assert!(
        catalog_audio.bitrate > 0,
        "入力の全 sample から求めた bitrate を使うこと: {}",
        catalog_audio.bitrate
    );
    assert!(
        !catalog_audio.audio_config_in_objects,
        "Audio Config を Object property で送らないこと"
    );
    assert!(
        catalog_audio.content_protection_ref_ids.is_none(),
        "保護されていない音声 track は contentProtectionRefIDs を持たないこと"
    );

    // 生成した track をカタログ JSON に通し、映像なしの音声だけのカタログとして
    // decode / encode の往復を通ることを固定する
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: tracks.audio,
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("音声だけのカタログを組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &document else {
        panic!("完全カタログであること");
    };
    assert_eq!(catalog.tracks.len(), 1, "音声 track を 1 本だけ持つこと");
    assert_eq!(
        catalog.tracks[0].name, AUDIO_TRACK_NAME,
        "音声の track 名は固定であること"
    );
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );
}

/// `--input-cmaf-audio` の保護された音声 track が Content Protection をカタログへ
/// 渡すこと
///
/// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections) / §5.2.2 (Content Protection
/// Reference IDs): 保護された音声 track は、CMAF Header の pssh から組み立てた entry を
/// root に載せ、`contentProtectionRefIDs` で参照する。refID は映像と衝突しない
/// `cp-audio-` prefix を使う。
#[test]
fn prepare_catalog_tracks_uses_the_protected_cmaf_audio_track() {
    let fixture = TempMp4::new("cmaf-audio-protected");
    write_protected_cmaf_audio_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&["--input-cmaf-audio", fixture_path]);
    let inputs = prepare_inputs(&mut config).expect("保護された音声の CMAF を準備できること");
    // CMAF 音声入力はエンコーダを使わないため、カタログに使う値だけを埋める
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 0,
        encode_height: 0,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };

    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("保護された音声のカタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        1,
        "pssh ごとに 1 つの Content Protection を持つこと"
    );
    let entry = &tracks.content_protections[0];
    assert_eq!(
        entry.ref_id, "cp-audio-0",
        "音声の refID が映像と衝突しない prefix であること"
    );
    assert_eq!(
        entry.default_kids,
        vec!["22222222-2222-2222-2222-222222222222".to_string()],
        "defaultKID が tenc の KID の UUID 表記であること"
    );
    assert_eq!(
        entry.scheme.as_str(),
        "cenc",
        "schm の scheme_type が scheme に載ること"
    );
    assert_eq!(
        entry.drm_system.system_id, "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
        "systemID が pssh の system ID の UUID 表記であること"
    );
    // pssh は入力の PSSH box を再エンコードした Base64 である
    use base64ct::{Base64, Encoding};

    let pssh_base64 = entry
        .drm_system
        .pssh
        .as_deref()
        .expect("保護された音声 track は pssh を持つこと");
    let pssh_bytes = Base64::decode_vec(pssh_base64).expect("カタログの pssh が Base64 であること");
    let (decoded_pssh, _) = shiguredo_mp4::boxes::PsshBox::decode(&pssh_bytes)
        .expect("カタログの pssh が PSSH box として decode できること");
    assert_eq!(
        decoded_pssh,
        PsshBox {
            version: 0,
            system_id: [
                0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d,
                0x21, 0xed
            ],
            kids: Vec::new(),
            data: b"widevine".to_vec(),
        },
        "カタログの pssh が入力の PSSH box と同じであること"
    );
    let catalog_audio = tracks.audio.as_ref().expect("音声トラックを持つこと");
    assert_eq!(
        catalog_audio.content_protection_ref_ids.as_deref(),
        Some(&["cp-audio-0".to_string()][..]),
        "音声 track が自分の entry を参照すること"
    );

    // カタログ JSON の decode / encode で往復できることを固定する
    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: tracks.audio.take(),
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("保護された音声のカタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &document else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        catalog.content_protections.len(),
        1,
        "root の contentProtections が 1 要素であること"
    );
    assert_eq!(
        catalog.tracks[0].content_protection_ref_ids.as_deref(),
        Some(&["cp-audio-0".to_string()][..]),
        "音声 track の contentProtectionRefIDs が decode を往復すること"
    );
    let encoded = document
        .encode(MsfCompression::None)
        .expect("生成したカタログを encode できること");
    assert_eq!(
        MsfCatalogDocument::decode(&encoded, MsfCompression::None)
            .expect("encode 結果を decode できること"),
        document,
        "生成したカタログが往復すること"
    );
}

/// 映像と音声の両方が保護されているカタログで、refID が衝突せず各 track が自分の
/// entry だけを参照すること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.1 (Reference ID) / §5.2.2 (Content Protection
/// Reference IDs): refID はカタログ内で一意であり、track は自分の entry だけを参照する。
/// 映像と音声が同じ DRM システムなら、同じ laURL を両方の entry に載せられる。
#[test]
fn prepare_catalog_tracks_keeps_video_and_audio_ref_ids_apart() {
    let video_fixture = TempMp4::new("cmaf-protected-av-video");
    write_protected_cmaf_fixture(video_fixture.path());
    let audio_fixture = TempMp4::new("cmaf-protected-av-audio");
    write_protected_cmaf_audio_fixture(audio_fixture.path());
    let video_path = video_fixture
        .path()
        .to_str()
        .expect("一時映像 CMAF のパスが UTF-8 であること");
    let audio_path = audio_fixture
        .path()
        .to_str()
        .expect("一時音声 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        video_path,
        "--input-cmaf-audio",
        audio_path,
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let inputs = prepare_inputs(&mut config).expect("保護された A/V の CMAF を準備できること");
    let video = PreparedVideoEncoder {
        encoder: None,
        timescale: None,
        reencode_timescale: None,
        encode_width: 0,
        encode_height: 0,
        encode_fps: 0,
    };
    let audio = PreparedAudioEncoder {
        encoder: None,
        samples_per_frame: None,
        timescale: None,
        config_bytes: None,
    };

    let mut tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
        .expect("保護された映像と音声のカタログのトラックを組み立てられること");
    assert_eq!(
        tracks.content_protections.len(),
        2,
        "映像と音声の entry が並ぶこと"
    );
    assert_eq!(
        tracks.content_protections[0].ref_id, "cp-0",
        "映像の refID が規則どおりであること"
    );
    assert_eq!(
        tracks.content_protections[1].ref_id, "cp-audio-0",
        "音声の refID が映像と衝突しないこと"
    );
    for entry in &tracks.content_protections {
        assert_eq!(
            entry.drm_system.la_url,
            Some(CmsfDrmUrl {
                url: "https://example.com/license".to_string(),
                kind: None,
            }),
            "同じ Widevine の両方の entry に laURL を載せること"
        );
    }
    let catalog_video = tracks.video.as_ref().expect("映像トラックを持つこと");
    assert_eq!(
        catalog_video.content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "映像 track が自分の entry だけを参照すること"
    );
    let catalog_audio = tracks.audio.as_ref().expect("音声トラックを持つこと");
    assert_eq!(
        catalog_audio.content_protection_ref_ids.as_deref(),
        Some(&["cp-audio-0".to_string()][..]),
        "音声 track が自分の entry だけを参照すること"
    );

    let context = CatalogContext {
        namespace_text: "moq-example".to_string(),
        track_name: config.track_name.clone(),
        sync: CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: u64::from(config.target_latency_ms),
        },
        video: tracks.video.take(),
        audio: tracks.audio.take(),
        content_protections: tracks.content_protections.clone(),
    };
    let json = context
        .json(&[])
        .expect("保護された映像と音声のカタログ JSON を組み立てられること");
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("生成したカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = &document else {
        panic!("完全カタログであること");
    };
    assert_eq!(
        catalog.content_protections.len(),
        2,
        "root の contentProtections が映像と音声を持つこと"
    );
    let video_track = catalog
        .tracks
        .iter()
        .find(|track| track.role.as_deref() == Some("video"))
        .expect("映像 track を持つこと");
    assert_eq!(
        video_track.content_protection_ref_ids.as_deref(),
        Some(&["cp-0".to_string()][..]),
        "映像 track の contentProtectionRefIDs が往復すること"
    );
    let audio_track = catalog
        .tracks
        .iter()
        .find(|track| track.role.as_deref() == Some("audio"))
        .expect("音声 track を持つこと");
    assert_eq!(
        audio_track.content_protection_ref_ids.as_deref(),
        Some(&["cp-audio-0".to_string()][..]),
        "音声 track の contentProtectionRefIDs が往復すること"
    );
}

/// 映像と音声の DRM システムが異なるとき、`--drm-system` 未指定の `--drm-la-url` を
/// カタログ連結時に英語のエラーにすること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.2 (License URL): laURL は 1 つの DRM システムに
/// 対するライセンスサーバーである。両方の入力は単独では laURL を載せられる組み合わせ
/// であり、連結時のシステム数の検査だけがエラーの理由になる。
#[test]
fn prepare_inputs_rejects_different_drm_systems_with_a_license_url() {
    /// ClearKey の PSSH に載せる W3C Common SystemID
    /// (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4)
    const COMMON_SYSTEM_ID: [u8; 16] = [
        0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb,
        0x4b,
    ];

    let video_fixture = TempMp4::new("cmaf-protected-mixed-video");
    write_protected_cmaf_fixture_with_system(video_fixture.path(), COMMON_SYSTEM_ID);
    let audio_fixture = TempMp4::new("cmaf-protected-mixed-audio");
    write_protected_cmaf_audio_fixture(audio_fixture.path());
    let video_path = video_fixture
        .path()
        .to_str()
        .expect("一時映像 CMAF のパスが UTF-8 であること");
    let audio_path = audio_fixture
        .path()
        .to_str()
        .expect("一時音声 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        video_path,
        "--input-cmaf-audio",
        audio_path,
        "--drm-la-url",
        "https://example.com/license",
    ]);
    // 入力だけで決まる不正のため、relay へ接続する前の入力の準備で検出する
    let Err(error) = prepare_inputs(&mut config) else {
        panic!("DRM システムの異なる A/V に --drm-la-url を指定したらエラーになること");
    };
    let message = format!("{error}");
    assert!(
        message.contains("--drm-system"),
        "エラーが --drm-system の指定を促すこと: {message}"
    );
}
/// テスト用の Opus の音声 fMP4 (CMAF) fixture を書き出し、そのバイト列を返す
///
/// 実 Opus の sample entry を持ち、segment を 2 つ、各 segment を 2 つの chunk
/// (1 chunk = 1 sample、Opus の 20 ms) で構成する。`styp` を付けるため
/// 1 segment = 1 MOQT group になる。
fn write_cmaf_audio_fixture(path: &Path) -> Vec<u8> {
    /// 各 chunk の sample データ (segment ごとにキーフレームから始まる)
    const SAMPLE_DATA: &[&[u8]] = &[b"opus0", b"opus1", b"opus2", b"opus3"];
    write_cmaf_audio_fixture_with(path, SAMPLE_DATA, 2)
}

/// テスト用の音声 fMP4 (CMAF) fixture を、sample データと 1 segment あたりの
/// chunk 数を指定して書き出す
fn write_cmaf_audio_fixture_with(
    path: &Path,
    sample_data: &[&[u8]],
    chunks_per_segment: usize,
) -> Vec<u8> {
    use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};

    /// 入力のタイムスケール (48 kHz)
    const TIMESCALE: u32 = 48_000;
    /// 1 sample の尺 (Opus の 20 ms)
    const SAMPLE_DURATION: u32 = 960;

    let entry = SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
        channel_count: ChannelCount::Mono,
        pre_skip: 312,
        input_sample_rate: TIMESCALE,
        output_gain: 0,
    }));
    let styp = StypBox {
        major_brand: Brand::new(*b"cmfs"),
        minor_version: 0,
        compatible_brands: vec![Brand::new(*b"cmfs")],
    }
    .encode_to_vec()
    .expect("styp をエンコードできること");
    let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
    let mut media = Vec::new();
    let mut first_sample = true;
    for chunk_data in sample_data.chunks(chunks_per_segment) {
        media.extend_from_slice(&styp);
        for (chunk, data) in chunk_data.iter().enumerate() {
            let sample = Sample {
                track_kind: TrackKind::Audio,
                sample_entry: first_sample.then(|| entry.clone()),
                keyframe: chunk == 0,
                timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset: 0,
                data_size: data.len(),
                encryption_info: None,
            };
            let metadata = muxer
                .create_media_segment_metadata(&[sample])
                .expect("メディアセグメントを組み立てられること");
            media.extend_from_slice(&metadata);
            media.extend_from_slice(data);
            first_sample = false;
        }
    }
    let init = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    let mut file_bytes = init;
    file_bytes.extend_from_slice(&media);
    std::fs::write(path, &file_bytes).expect("音声 CMAF ファイルを書き込めること");
    file_bytes
}

/// `--input-cmaf-audio` で音声の LOCMAF Object が配信されること
///
/// draft-einarsson-moq-locmaf-02 §3: 1 MOQT group = 1 CMAF segment、1 MOQT Object =
/// 1 CMAF chunk であり、group の全 Object を単一の subgroup (Subgroup ID 0) に載せる。
/// §7.1: group の最初の moof を持つ Object は full header、以降は delta header である。
/// LOCMAF の Object payload は genBox / locmafHeader / mdat だけであり、Properties を
/// 運ばない。音声だけを配信するため、映像の PUBLISH も映像キャプチャも行わない。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_audio_input_publishes_locmaf_audio_objects() {
    run_with_timeout(async {
        /// 入力のタイムスケール (48 kHz)
        const AUDIO_TIMESCALE: u32 = 48_000;
        /// 1 sample の尺 (Opus の 20 ms)
        const AUDIO_SAMPLE_DURATION: u32 = 960;

        let fixture = TempMp4::new("cmaf-audio");
        write_cmaf_audio_fixture(fixture.path());
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 CMAF のパスが UTF-8 であること");
        let config = peer_config_for_url(&url, &["--input-cmaf-audio", fixture_path]);
        // 音声だけを配信し、映像キャプチャと映像エンコーダを開かず、datagram も使わない
        assert!(!config.video_enabled, "音声だけを配信すること");
        assert!(config.audio_enabled, "音声トラックを広告すること");
        assert!(!config.audio_datagram, "LOCMAF の音声は subgroup 配送であること");
        let namespace = config.namespace.clone();

        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        // 映像を配信しないため、PUBLISH は audio と catalog の 2 本になる
        let request_ids = accept_initial_publishes(
            &mut peer,
            &[b"audio".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        assert!(
            !request_ids.contains_key(b"video".as_slice()),
            "映像の PUBLISH を発行しないこと"
        );

        // catalog が LOCMAF の音声 track の signaling を持つこと
        let mut catalog = None;
        let (group_id, subgroup_id, objects) = loop {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                CATALOG_TRACK_ALIAS => {
                    assert_eq!(objects.len(), 1, "catalog は 1 Object であること");
                    catalog = Some(objects[0].1.clone());
                }
                AUDIO_TRACK_ALIAS => break (group_id, subgroup_id, objects),
                other => panic!("配信していない track alias の stream が届いた: {other}"),
            }
        };
        let catalog = catalog.expect("catalog の Object を受信できること");
        let text = std::str::from_utf8(&catalog).expect("catalog は UTF-8 の JSON であること");
        assert!(
            text.contains(r#""packaging":"locmaf""#),
            "catalog の packaging が locmaf であること: {text}"
        );
        assert!(
            text.contains(r#""packagingMetadata":"version=0.4""#),
            "catalog の packagingMetadata が version=0.4 であること: {text}"
        );
        assert!(
            text.contains(r#""type":"inline""#),
            "CMAF Header が inline の initDataList entry で運ばれること: {text}"
        );
        assert!(
            text.contains(r#""codec":"opus""#),
            "audio の codec が sample entry から決まること: {text}"
        );
        assert!(
            text.contains(r#""samplerate":48000"#),
            "sample entry の samplerate が載ること: {text}"
        );
        assert!(
            text.contains(r#""channelConfig":"1""#),
            "sample entry の channelcount が載ること: {text}"
        );
        assert!(
            !text.contains("streamMapping"),
            "LOCMAF は streamMapping を定義しないこと: {text}"
        );
        assert!(
            !text.contains("object-property"),
            "Audio Config を Object property で送らないこと: {text}"
        );

        // 1 group = 1 CMAF segment の 2 chunk が、Subgroup 0 に Object ID 0 から順に載る
        assert_eq!(
            subgroup_id,
            Some(0),
            "LOCMAF の group は単一の Subgroup 0 に載せること"
        );
        assert_eq!(
            objects.len(),
            2,
            "1 segment の 2 chunk が 2 Object として届くこと: group_id={group_id}"
        );
        for (index, (object, payload)) in objects.iter().enumerate() {
            assert_eq!(
                object.object_id, index as u64,
                "Object ID が group 内で 0 から 1 ずつ増えること"
            );
            assert!(
                object.properties_bytes.is_none(),
                "LOCMAF の Object は Properties を載せないこと"
            );
            let decoded =
                LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
            let expected_kind = if index == 0 {
                LocmafHeaderKind::Full
            } else {
                LocmafHeaderKind::Delta
            };
            assert_eq!(
                decoded.header_kind(),
                Some(expected_kind),
                "group の最初は full header、以降は delta header であること"
            );
        }

        // 2 番目の segment (group) の先頭 Object が full header に戻ること
        let second_group = loop {
            let (track_alias, group_id, _, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == AUDIO_TRACK_ALIAS {
                break (group_id, objects);
            }
        };
        assert_eq!(
            second_group.1.len(),
            2,
            "2 番目の segment の 2 chunk が 2 Object として届くこと: group_id={}",
            second_group.0
        );
        let decoded = LocmafObject::decode(&second_group.1[0].1)
            .expect("2 番目の group の Object をデコードできること");
        assert_eq!(
            decoded.header_kind(),
            Some(LocmafHeaderKind::Full),
            "segment が変わったら先頭 Object は full header に戻ること"
        );

        // 受信 SUBSCRIBE の購読者にも PUBLISH と同じ bytes を送ること
        //
        // draft-ietf-moq-transport-23 §3.1: publisher は一致する購読ごとに Object を
        // 1 回送る。同じ Location の payload を経路ごとに組み立て直すと、同じ Object の
        // bytes が変わり Malformed 条件に触れるため、同じ payload を共有する。
        let subscribe_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        wait_for(peer.send_request_start(ControlMessage::Subscribe(Subscribe {
            request_id: subscribe_request_id,
            track_namespace: namespace.clone(),
            track_name: AUDIO_TRACK_NAME.as_bytes().to_vec(),
            parameters: MessageParameters::new(),
        })))
        .await
        .expect("SUBSCRIBE を送信できること");
        expect_subscribe_ok(
            wait_for(peer.recv_response(subscribe_request_id))
                .await
                .expect("SUBSCRIBE_OK を読めること"),
        );

        let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut matched = None;
        while matched.is_none() {
            let (track_alias, group_id, _, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == CATALOG_TRACK_ALIAS {
                continue;
            }
            let payloads: Vec<Vec<u8>> = objects
                .iter()
                .map(|(_, payload)| payload.to_vec())
                .collect();
            if track_alias == AUDIO_TRACK_ALIAS {
                publish_groups.insert(group_id, payloads);
            } else {
                assert_eq!(
                    payloads.len(),
                    2,
                    "受信 SUBSCRIBE は group 単位の writer で同じ group の全 Object を 1 本の \
                     subgroup stream に載せること: group={group_id}"
                );
                peer_groups.insert(group_id, payloads);
            }
            matched = publish_groups.iter().find_map(|(group_id, publish_payloads)| {
                peer_groups
                    .get(group_id)
                    .map(|peer_payloads| (*group_id, publish_payloads.clone(), peer_payloads.clone()))
            });
        }
        let (matched_group_id, publish_payloads, peer_payloads) =
            matched.expect("同じ group の PUBLISH と購読の stream が揃うこと");
        assert_eq!(
            publish_payloads, peer_payloads,
            "受信 SUBSCRIBE と PUBLISH で同じ Location の bytes が一致すること: group={matched_group_id}"
        );

        // media_cache (FETCH 応答) でも同じ bytes を返し、Properties を載せないこと
        //
        // draft-einarsson-moq-locmaf-02 §7: LOCMAF の Object は Properties を運ばない。
        // FETCH 応答は保持した Object の `has_properties` に従う。
        let first_group_id = matched_group_id.min(
            *publish_groups
                .keys()
                .min()
                .expect("PUBLISH の group があること"),
        );
        let first_group_payloads = publish_groups
            .get(&first_group_id)
            .expect("FETCH に使う group の payload があること")
            .clone();
        let fetch_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id: fetch_request_id,
            track_namespace: namespace.clone(),
            track_name: AUDIO_TRACK_NAME.as_bytes().to_vec(),
            parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: first_group_id,
                    object_id: 0,
                },
                // 対象 group の 2 chunk 分 (Object ID 0 から 1 まで) を要求する
                end_group_delta: 0,
                end_object: 1,
            }),
        })))
        .await
        .expect("FETCH を送信できること");
        expect_request_ok(
            wait_for(peer.recv_response(fetch_request_id))
                .await
                .expect("FETCH_OK を読めること"),
        );
        // 配信中の audio / catalog の Subgroup stream も届くため、FETCH 応答の
        // stream (先頭が FETCH_HEADER の type) が見つかるまで読み飛ばす
        let mut fetch_stream = None;
        for _ in 0..32 {
            let bytes = wait_for(peer.recv_uni_data_stream())
                .await
                .expect("uni stream を読めること");
            if bytes.first() == Some(&0x05) {
                fetch_stream = Some(bytes);
                break;
            }
        }
        let entries = decode_fetch_stream(
            &fetch_stream.expect("FETCH 応答 stream が届くこと"),
            fetch_request_id,
        );
        let mut fetched = Vec::new();
        for (entry, payload) in &entries {
            match entry {
                DecodedFetchEntry::Object(object) => {
                    assert_eq!(
                        (object.group_id, object.object_id),
                        (first_group_id, fetched.len() as u64),
                        "保持した Object が Location の順に並ぶこと"
                    );
                    assert!(
                        object.properties_bytes.is_none(),
                        "FETCH 応答も Properties を載せないこと"
                    );
                    fetched.push(payload.to_vec());
                }
                other => panic!("FETCH 応答に Object 以外の entry が届いた: {other:?}"),
            }
        }
        assert_eq!(
            fetched, first_group_payloads,
            "FETCH 応答が PUBLISH と同じ Location の bytes を返すこと"
        );

        // 音声のタイムスケールと sample の尺が入力のままであること
        let decoded = LocmafObject::decode(&first_group_payloads[0])
            .expect("LOCMAF Object をデコードできること");
        let mut state = LocmafGroupState::new(
            LocmafTrackDefaults {
                track_id: 1,
                timescale: AUDIO_TIMESCALE,
                handler_type: *b"soun",
                has_edit_list: false,
                trex: LocmafTrexDefaults {
                    default_sample_description_index: 1,
                    default_sample_duration: AUDIO_SAMPLE_DURATION,
                    default_sample_size: 5,
                    default_sample_flags: 0,
                },
                tenc: None,
            },
        );
        let chunk = state
            .apply(&decoded)
            .expect("full header を適用できること")
            .expect("moof を持つ Object であること");
        assert_eq!(
            chunk.sample_count, 1,
            "1 chunk = 1 sample であること"
        );
        assert_eq!(
            chunk.sample_durations,
            vec![AUDIO_SAMPLE_DURATION],
            "入力の sample の尺を保つこと"
        );
        // 周回するたびに BMDT が 1 周分 (2 segment × 2 sample) だけ進む
        let loop_duration = u64::from(AUDIO_SAMPLE_DURATION) * 4;
        assert_eq!(
            chunk.base_media_decode_time % loop_duration,
            0,
            "BMDT が入力の sample の尺の倍数であること: {}",
            chunk.base_media_decode_time
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// ライブ LOCMAF の音声 Group が Object ごとに進まないこと
///
/// draft-einarsson-moq-locmaf-02 §3: LOCMAF の Group の全 Object を単一の Subgroup に
/// 載せる MUST があり、Group の最初の moof を持つ Object は full LOCMAF chunk で
/// なければならない。1 sample = 1 Group で送ると 50 本/秒の Subgroup を開閉し、
/// delta header が一度も使われない。映像を配信しないライブ配信では `--gop-duration`
/// の時間窓で Group を区切る。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_live_locmaf_audio_keeps_a_window_in_one_subgroup() {
    run_with_timeout(async {
        /// 音声 Group の長さ (ms)。1 sample が 20 ms なので 1 Group に約 10 Object 載る
        const GOP_DURATION_MS: u32 = 200;
        /// 観測する音声 Group の数
        const GROUPS: usize = 4;

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        // 映像を配信せず、音声だけをライブ LOCMAF で送る
        let config = peer_config_for_url(
            &url,
            &[
                "--fake-capture-device",
                "--no-video",
                "--packaging",
                "locmaf",
                "--gop-duration",
                &GOP_DURATION_MS.to_string(),
            ],
        );
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(
            &mut peer,
            &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // 音声の Group を順に読み、Group ごとの Object 数と header の種類を確かめる
        let mut groups = Vec::new();
        while groups.len() < GROUPS {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            if track_alias != AUDIO_TRACK_ALIAS {
                continue;
            }
            assert_eq!(
                subgroup_id,
                Some(0),
                "LOCMAF の Group は単一の Subgroup 0 に載せること: group={group_id}"
            );
            groups.push((group_id, objects));
        }

        let mut multi_object_groups = 0;
        for (index, (group_id, objects)) in groups.iter().enumerate() {
            assert!(
                !objects.is_empty(),
                "音声の Group は Object を 1 つ以上持つこと: group={group_id}"
            );
            // Group の先頭 Object は full header である (§3 / §7.1)
            let first =
                LocmafObject::decode(&objects[0].1).expect("LOCMAF Object をデコードできること");
            assert_eq!(
                first.header_kind(),
                Some(LocmafHeaderKind::Full),
                "Group の先頭 Object は full header であること: group={group_id}"
            );
            if objects.len() > 1 {
                multi_object_groups += 1;
                // 2 番目以降は delta header になることが多いが、捕獲時刻が揺れて
                // BMDT が不連続になった場合は full header で再アンカーする (§12.2)。
                // どちらも仕様に適合するため、ここでは全 Object がデコードできること
                // だけを確認し、delta の生成は時刻を制御できる単体テストで固定する
                for (_, payload) in &objects[1..] {
                    let object =
                        LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
                    assert!(
                        matches!(
                            object.header_kind(),
                            Some(LocmafHeaderKind::Full) | Some(LocmafHeaderKind::Delta)
                        ),
                        "2 番目以降は full か delta のどちらかであること: group={group_id}"
                    );
                }
            }
            // Group ID は Group を跨ぐときにだけ進む (§3)
            if index > 0 {
                assert!(
                    groups[index - 1].0 < *group_id,
                    "音声の Group ID が単調に増えること: previous={}, current={group_id}",
                    groups[index - 1].0
                );
            }
        }
        // 最初の Group はカタログ確定までに保持した sample だけで短いことがある。
        // 残りの Group が複数の Object を 1 本の Subgroup に載せていることを確かめる
        assert!(
            multi_object_groups >= GROUPS - 1,
            "音声の Group が Object ごとに進まないこと: multi_object_groups={multi_object_groups}"
        );

        publisher
            .stop()
            .await
            .expect("publisher がエラーなく停止すること");
    })
    .await;
}

/// ライブ LOCMAF の音声 Group が映像のキーフレーム境界に揃うこと
///
/// draft-einarsson-moq-locmaf-02 §3: 「Audio MOQT groups typically have the same
/// duration as the video MOQT groups with which they will be muxed, to enable joint
/// tune-in.」映像の Group はキーフレームで始まるため、音声の Group も同じ境界で
/// 進める。音声が Object ごとに Group を進めると、音声の Group 数が映像より桁違いに
/// 多くなる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_live_locmaf_audio_groups_follow_the_video_keyframes() {
    run_with_timeout(async {
        /// 観測する Group の数
        const GROUPS: usize = 4;

        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.extend_from_slice(&["--packaging", "locmaf"]);
        let config = peer_config_for_url(&url, &args);
        assert!(config.video_enabled, "映像を配信すること");
        assert!(config.audio_enabled, "音声を配信すること");
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(
            &mut peer,
            &[
                b"video".as_slice(),
                AUDIO_TRACK_NAME.as_bytes(),
                MSF_CATALOG_TRACK_NAME,
            ],
        )
        .await;

        // 映像と音声の Group を数える
        let mut video_groups = 0;
        let mut audio_groups = 0;
        while video_groups < GROUPS || audio_groups < GROUPS {
            let (track_alias, _, _, _) = recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                VIDEO_TRACK_ALIAS => video_groups += 1,
                AUDIO_TRACK_ALIAS => audio_groups += 1,
                _ => {}
            }
        }
        assert!(
            video_groups >= GROUPS,
            "映像の Group を {GROUPS} 個観測できること: video_groups={video_groups}"
        );
        assert!(
            audio_groups >= GROUPS,
            "音声の Group を {GROUPS} 個観測できること: audio_groups={audio_groups}"
        );
        // Group の開始の位相が音声 Object 1 つ分ずれることがあるため、その分だけ
        // 差を許す。Object ごとに Group を進める実装ではこの差に収まらない
        assert!(
            video_groups.abs_diff(audio_groups) <= 2,
            "音声の Group 数が映像と同じ間隔で進むこと: video_groups={video_groups}, audio_groups={audio_groups}"
        );

        publisher
            .stop()
            .await
            .expect("publisher がエラーなく停止すること");
    })
    .await;
}

/// `--input-cmaf-audio` の rawBoxes Object の直後は full header に戻ること
///
/// draft-einarsson-moq-locmaf-02 §8.4 / §9.3: moof と mdat の間に box を持つ chunk は
/// rawBoxes で運び、rawBoxes の Object は in-group の参照状態を捨てる。次の moof を
/// 持つ Object は full header でなければならない。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_audio_input_sends_raw_boxes_objects() {
    run_with_timeout(async {
        /// 3 chunk (1 chunk = 1 sample) の segment
        const SAMPLE_DATA: &[&[u8]] = &[b"opus0", b"opus1", b"opus2"];
        let fixture = TempMp4::new("cmaf-audio-raw");
        let mut file_bytes =
            write_cmaf_audio_fixture_with(fixture.path(), SAMPLE_DATA, SAMPLE_DATA.len());
        // group の 2 番目の chunk を rawBoxes にする。group の先頭ではないため、
        // rawBoxes の直後に full header へ戻るかどうかを検証できる
        insert_between_box(&mut file_bytes, 1);
        std::fs::write(fixture.path(), &file_bytes).expect("CMAF を書き込めること");
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 CMAF のパスが UTF-8 であること");
        let config = peer_config_for_url(&url, &["--input-cmaf-audio", fixture_path]);
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(&mut peer, &[b"audio".as_slice(), MSF_CATALOG_TRACK_NAME]).await;

        let (group_id, objects) = loop {
            let (track_alias, group_id, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == AUDIO_TRACK_ALIAS {
                break (group_id, objects);
            }
        };
        assert_eq!(
            objects.len(),
            3,
            "1 segment の 3 chunk が 3 Object として届くこと: group_id={group_id}"
        );
        let first =
            LocmafObject::decode(&objects[0].1).expect("LOCMAF Object をデコードできること");
        assert_eq!(
            first.header_kind(),
            Some(LocmafHeaderKind::Full),
            "group の最初の Object は full header であること"
        );
        let second =
            LocmafObject::decode(&objects[1].1).expect("LOCMAF Object をデコードできること");
        assert!(
            second.header_kind().is_none(),
            "moof と mdat の間に box を持つ chunk は rawBoxes Object になること"
        );
        let third =
            LocmafObject::decode(&objects[2].1).expect("LOCMAF Object をデコードできること");
        assert_eq!(
            third.header_kind(),
            Some(LocmafHeaderKind::Full),
            "rawBoxes の直後の Object は full header であること"
        );
        publisher
            .stop()
            .await
            .expect("publisher がエラーなく停止すること");
    })
    .await;
}

/// BMDT が導出値と合わない音声 chunk が full header で送られること
///
/// draft-einarsson-moq-locmaf-02 §12.2: delta の BMDT は前の chunk の effective な
/// sample duration の合計から導出される。ずれた chunk は full header で出さなければ
/// ならない。実際の fMP4 の 2 番目の moof の tfdt を進めて、ずれを作る。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_audio_input_sends_a_full_header_after_a_timeline_jump() {
    run_with_timeout(async {
        /// 1 sample の尺 (Opus の 20 ms)
        const AUDIO_SAMPLE_DURATION: u32 = 960;

        let fixture = TempMp4::new("cmaf-audio-jump");
        let mut file_bytes =
            write_cmaf_audio_fixture_with(fixture.path(), &[b"opus0", b"opus1"], 2);
        // 2 番目の chunk の tfdt を 1 sample 分余計に進める。前の chunk の尺から
        // 導出される BMDT (960) と合わなくなる
        set_moof_tfdt(&mut file_bytes, 1, u64::from(AUDIO_SAMPLE_DURATION) * 3);
        std::fs::write(fixture.path(), &file_bytes).expect("CMAF を書き込めること");
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 CMAF のパスが UTF-8 であること");
        let config = peer_config_for_url(&url, &["--input-cmaf-audio", fixture_path]);
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(&mut peer, &[b"audio".as_slice(), MSF_CATALOG_TRACK_NAME]).await;

        let objects = loop {
            let (track_alias, _, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == AUDIO_TRACK_ALIAS {
                break objects;
            }
        };
        assert_eq!(
            objects.len(),
            2,
            "segment の 2 chunk が 2 Object として届くこと"
        );
        let first =
            LocmafObject::decode(&objects[0].1).expect("LOCMAF Object をデコードできること");
        assert_eq!(
            first.header_kind(),
            Some(LocmafHeaderKind::Full),
            "group の最初の Object は full header であること"
        );
        let second =
            LocmafObject::decode(&objects[1].1).expect("LOCMAF Object をデコードできること");
        assert_eq!(
            second.header_kind(),
            Some(LocmafHeaderKind::Full),
            "BMDT がずれた chunk は full header で送ること"
        );
        publisher
            .stop()
            .await
            .expect("publisher がエラーなく停止すること");
    })
    .await;
}

/// 指定した番号の moof の tfdt を書き換える
///
/// `Fmp4SegmentMuxer` は version 0 (32 bit) の tfdt を書き出すため、同じ幅のまま値を
/// 書き換えれば moof のサイズは変わらない。`timescale` は値を 32 bit に収めるための
/// 上限計算に使う。
fn set_moof_tfdt(file: &mut [u8], moof_index: usize, value: u64) {
    /// moof の FourCC
    const MOOF: &[u8; 4] = b"moof";
    let position = file
        .windows(MOOF.len())
        .enumerate()
        .filter(|(_, window)| *window == MOOF)
        .nth(moof_index)
        .map(|(position, _)| position)
        .expect("fixture に指定した番号の moof があること");
    let start = position - 4;
    let size = u32::from_be_bytes(
        file[start..position]
            .try_into()
            .expect("moof のサイズフィールド"),
    ) as usize;
    let end = start + size;
    let (mut moof, _) = shiguredo_mp4::boxes::MoofBox::decode(&file[start..end])
        .expect("moof をデコードできること");
    let tfdt = moof.traf_boxes[0]
        .tfdt_box
        .as_mut()
        .expect("moof が tfdt を持つこと");
    assert_eq!(
        tfdt.version, 0,
        "muxer は version 0 の tfdt を書き出すこと (幅が変わらないこと)"
    );
    assert!(
        value < u64::from(u32::MAX),
        "32 bit の tfdt に収まる値であること: {value}"
    );
    tfdt.base_media_decode_time = value;
    let bytes = moof.encode_to_vec().expect("moof をエンコードできること");
    assert_eq!(
        bytes.len(),
        size,
        "tfdt の書き換えで moof のサイズが変わらないこと"
    );
    file[start..end].copy_from_slice(&bytes);
}

/// 映像が平文で音声だけ保護されている場合、`--drm-cert-url` を無視した警告を出すこと
///
/// `--drm-cert-url` は映像 track にだけ適用する。映像が保護されていない以上、
/// 証明書 URL を使う先が無いため、音声が保護されていても警告する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cert_url_on_a_plain_video_track_warns_once() {
    let _guard = DRM_LOG_LOCK.lock().await;
    let mut logs = subscribe_run_logs();
    let video_fixture = TempMp4::new("cmaf-cert-plain-video");
    write_cmaf_fixture(video_fixture.path());
    let audio_fixture = TempMp4::new("cmaf-cert-protected-audio");
    write_protected_cmaf_audio_fixture(audio_fixture.path());
    let video_path = video_fixture
        .path()
        .to_str()
        .expect("一時映像 CMAF のパスが UTF-8 であること");
    let audio_path = audio_fixture
        .path()
        .to_str()
        .expect("一時音声 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        video_path,
        "--input-cmaf-audio",
        audio_path,
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    prepare_inputs(&mut config).expect("入力を準備できること");
    wait_for_log(&mut logs, "Ignoring --drm-cert-url").await;
}

/// 保護された映像と平文の音声を併用したときは DRM の警告を出さないこと
///
/// DRM のオプションは保護された track に使われる。片方でも保護されていれば
/// 「保護されていないので無視した」と伝えるのは誤りである
/// (draft-ietf-moq-cmsf-02 §5.2.2 は保護されていない track に refID を載せない)。
#[test]
fn drm_options_with_a_protected_track_do_not_warn() {
    let video_fixture = TempMp4::new("cmaf-drm-protected-video");
    write_protected_cmaf_fixture(video_fixture.path());
    let audio_fixture = TempMp4::new("cmaf-drm-plain-audio");
    write_cmaf_audio_fixture(audio_fixture.path());
    let video_path = video_fixture
        .path()
        .to_str()
        .expect("一時映像 CMAF のパスが UTF-8 であること");
    let audio_path = audio_fixture
        .path()
        .to_str()
        .expect("一時音声 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        video_path,
        "--input-cmaf-audio",
        audio_path,
        "--drm-system",
        "widevine",
    ]);
    let logs = capture_sync_logs(|| {
        prepare_inputs(&mut config).expect("入力を準備できること");
    });
    // 保護された映像があるため、オプションを無視したという警告は出ない
    assert!(
        !logs.iter().any(|message| message.contains("not protected")),
        "保護された track があるときは無視した警告を出さないこと: {logs:?}"
    );
}

/// 保護されていない入力に DRM オプションを指定すると警告が 1 回だけ出ること
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されて
/// いない track に `contentProtectionRefIDs` を載せてはならない。オプションは無視し、
/// そのことを 1 回だけ英語で知らせる (映像と音声で二重に警告しない)。
#[test]
fn drm_options_on_a_plain_cmaf_input_warn_once() {
    let fixture = TempMp4::new("cmaf-drm-plain");
    write_cmaf_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-system",
        "clearkey",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let logs = capture_sync_logs(|| {
        prepare_inputs(&mut config).expect("入力を準備できること");
    });
    let warnings = logs
        .iter()
        .filter(|message| message.contains("not protected"))
        .count();
    assert_eq!(warnings, 1, "警告は 1 回だけ出ること: {logs:?}");
}

/// 保護されていない入力に `--drm-cert-url` だけを指定しても警告が 1 回だけ出ること
///
/// draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 暗号化されて
/// いない track に `contentProtectionRefIDs` を載せてはならない。FairPlay の
/// 証明書 URL だけを指定した場合も entry を作らず、1 回だけ英語で知らせる。
#[test]
fn cert_url_on_a_plain_cmaf_input_warns_once() {
    let fixture = TempMp4::new("cmaf-cert-plain-log");
    write_cmaf_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&[
        "--input-cmaf",
        fixture_path,
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let logs = capture_sync_logs(|| {
        prepare_inputs(&mut config).expect("入力を準備できること");
    });
    let warnings = logs
        .iter()
        .filter(|message| message.contains("not protected"))
        .count();
    assert_eq!(warnings, 1, "警告は 1 回だけ出ること: {logs:?}");
}

/// CMAF 音声の入力では音声エンコーダを作らないこと
///
/// 音声は入力の sample をそのまま運ぶため、エンコーダもフレーム単位の設定も要らない。
/// (draft-einarsson-moq-locmaf-02 §6 の CMAF Header をそのまま使う)
#[test]
fn cmaf_audio_input_does_not_build_an_audio_encoder() {
    let fixture = TempMp4::new("cmaf-audio-encoder");
    write_cmaf_audio_fixture(fixture.path());
    let fixture_path = fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let config = peer_config(&["--input-cmaf-audio", fixture_path]);
    let inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_reader: None,
        cmaf_audio_reader: Some(
            CmafAudioReader::open(fixture.path(), DrmOptions::default())
                .expect("音声の CMAF を開けること"),
        ),
    };
    let audio = prepare_audio_encoder(&config, &inputs).expect("音声の入力を準備できること");
    assert!(
        audio.encoder.is_none(),
        "CMAF 音声の入力では音声エンコーダを作らないこと"
    );
    assert!(
        audio.samples_per_frame.is_none(),
        "CMAF 音声の入力ではフレーム単位の設定を作らないこと"
    );
}

/// `--input-cmaf-audio` で無視されるオプションが警告されること
///
/// 入力から決まるオプションは黙って捨てず、英語の警告ログで知らせる。音声だけを
/// 配信するときの映像エンコーダ向けオプションも同じ扱いにする。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cmaf_audio_ignored_options_are_warned() {
    let mut run_logs = subscribe_run_logs();
    let args = [
        "--url",
        "moqt://127.0.0.1:4443",
        "--namespace",
        "moq-example",
        "--input-cmaf-audio",
        "audio.mp4",
        "--audio-subgroup",
        "--audio-bitrate",
        "96",
        "--audio-device-id",
        "device",
        "--audio-redundancy",
        "2",
        "--datagram-max-size",
        "1200",
        "--device-id",
        "camera",
        "--fake-capture-device",
        "--video-codec",
        "h264",
        "--width",
        "640",
        "--height",
        "480",
        "--fps",
        "60",
        "--bitrate",
        "5000",
        "--gop-duration",
        "1000",
    ];
    let config = crate::cli::parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(!config.video_enabled, "映像トラックは配信しないこと");

    for needle in [
        "--audio-bitrate is ignored when --input-cmaf-audio is set",
        "--audio-device-id is ignored when --input-cmaf-audio is set",
        "--audio-redundancy is ignored when --input-cmaf-audio is set",
        "--datagram-max-size is ignored when --input-cmaf-audio is set",
        "--device-id is ignored when --input-cmaf-audio is set",
        "--fake-capture-device is ignored when --input-cmaf-audio is set",
        "--video-codec is ignored when only --input-cmaf-audio is set",
        "--width / --height / --fps are ignored when only --input-cmaf-audio is set",
        "--bitrate is ignored when only --input-cmaf-audio is set",
        "--gop-duration is ignored when only --input-cmaf-audio is set",
    ] {
        wait_for_log(&mut run_logs, needle).await;
    }
}

/// `--packaging cmaf` で datagram 専用のオプションが警告されて無視されること
///
/// cmaf の音声は `--audio-subgroup` の指定が無くても Subgroup 0 で送る
/// (draft-ietf-moq-msf-02 §6)。datagram の上限と冗長化は意味を持たないため、
/// 黙って捨てずに英語の警告ログで知らせる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cmaf_ignored_datagram_options_are_warned() {
    let mut run_logs = subscribe_run_logs();
    let config = crate::cli::parse_args(&[
        "--url",
        "moqt://127.0.0.1:4443",
        "--namespace",
        "moq-example",
        "--packaging",
        "cmaf",
        "--datagram-max-size",
        "1200",
        "--audio-redundancy",
        "2",
    ])
    .expect("オプションの解析に成功すること")
    .expect("設定が返ること");
    assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
    assert!(
        !config.audio_datagram,
        "cmaf の音声は datagram 配送にしないこと"
    );

    for needle in [
        "--datagram-max-size is ignored because the audio track is not sent as datagrams",
        "--audio-redundancy is ignored because the audio track is not sent as datagrams",
    ] {
        wait_for_log(&mut run_logs, needle).await;
    }
}

/// 映像と音声の fMP4 の先頭 tfdt の差が 1 秒以上なら警告すること
///
/// `--input-cmaf` と `--input-cmaf-audio` は別ファイルであり、同じ時間原点 (先頭
/// tfdt) と同じ timescale を持ち、同じ周回長で先頭へ戻ることを前提にする。満たさない
/// 入力の A/V 同期は保証しないため、入力の責任で揃えることを促す警告を出す。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepare_inputs_warns_when_the_av_origins_differ() {
    /// 1 秒を 48 kHz の timescale で表した値
    const ONE_SECOND: u64 = 48_000;

    let video_fixture = TempMp4::new("cmaf-av-video");
    write_cmaf_fixture(video_fixture.path());
    let audio_fixture = TempMp4::new("cmaf-av-audio");
    // sample を 1 つだけにして、先頭 tfdt を進めても時刻が単調のままにする
    let mut audio_bytes = write_cmaf_audio_fixture_with(audio_fixture.path(), &[b"opus0"], 1);
    // 音声の先頭 tfdt を 1 秒進め、映像 (tfdt = 0) との差を作る
    set_moof_tfdt(&mut audio_bytes, 0, ONE_SECOND);
    std::fs::write(audio_fixture.path(), &audio_bytes).expect("音声 CMAF を書き込めること");

    let video_path = video_fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let audio_path = audio_fixture
        .path()
        .to_str()
        .expect("一時 CMAF のパスが UTF-8 であること");
    let mut config = peer_config(&["--input-cmaf", video_path, "--input-cmaf-audio", audio_path]);

    // 警告は `prepare_inputs` が入力の検証時点で出す。購読は run の起動前に作る
    let mut run_logs = subscribe_run_logs();
    let inputs = prepare_inputs(&mut config).expect("入力ソースを開けること");
    assert!(
        inputs.cmaf_reader.is_some() && inputs.cmaf_audio_reader.is_some(),
        "映像と音声の両方のリーダーを開くこと"
    );
    assert!(
        config.video_enabled && config.audio_enabled,
        "映像と音声の両方を配信すること"
    );
    wait_for_log(&mut run_logs, "A/V sync is not guaranteed").await;
}

/// `run` を `--input-cmaf` で起動し、LOCMAF packaging の Object が配信されること
///
/// draft-einarsson-moq-locmaf-02 §3: 1 MOQT group = 1 CMAF segment、1 MOQT Object =
/// 1 CMAF chunk であり、group の全 Object を単一の subgroup (Subgroup ID 0) に載せる。
/// §7.1: group の最初の moof を持つ Object は full header、以降は delta header である。
/// LOCMAF の Object payload は genBox / locmafHeader / mdat だけであり、Properties を
/// 運ばない。catalog は LOCMAF の catalog signaling を持つ。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_input_publishes_locmaf_objects() {
    run_with_timeout(async {
        /// 入力のタイムスケール (90 kHz)
        const TIMESCALE: u32 = 90_000;
        /// 1 chunk 分の sample データ (fixture と同じ並び)
        const SAMPLE_DATA: &[&[u8]] = &[b"key0", b"delta0", b"key1", b"delta1"];

        let fixture = TempMp4::new("cmaf");
        let file_bytes = write_cmaf_fixture(fixture.path());
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 CMAF のパスが UTF-8 であること");
        let config = peer_config_for_url(&url, &["--input-cmaf", fixture_path]);
        assert!(!config.audio_enabled, "CMAF 入力は音声を配信しないこと");
        let namespace = config.namespace.clone();

        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        // 音声を配信しないため、PUBLISH は video と catalog の 2 本になる
        accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME]).await;

        let mut catalog = None;
        let (group_id, subgroup_id, objects) = loop {
            let (track_alias, group_id, subgroup_id, objects) =
                recv_subgroup_with_payloads(&mut peer).await;
            match track_alias {
                CATALOG_TRACK_ALIAS => {
                    assert_eq!(objects.len(), 1, "catalog は 1 Object であること");
                    catalog = Some(objects[0].1.clone());
                }
                VIDEO_TRACK_ALIAS => break (group_id, subgroup_id, objects),
                other => panic!("配信していない track alias の stream が届いた: {other}"),
            }
        };

        // catalog が LOCMAF の signaling を持つこと
        let catalog = catalog.expect("catalog の Object を受信できること");
        let text = std::str::from_utf8(&catalog).expect("catalog は UTF-8 の JSON であること");
        assert!(
            text.contains(r#""packaging":"locmaf""#),
            "catalog の packaging が locmaf であること: {text}"
        );
        assert!(
            text.contains(r#""packagingMetadata":"version=0.4""#),
            "catalog の packagingMetadata が version=0.4 であること: {text}"
        );
        assert!(
            text.contains(r#""type":"inline""#),
            "CMAF Header が inline の initDataList entry で運ばれること: {text}"
        );
        assert!(
            !text.contains("streamMapping"),
            "LOCMAF は streamMapping を定義しないこと: {text}"
        );

        // 1 group = 1 CMAF segment の 2 chunk が、Subgroup 0 に Object ID 0 から順に載る
        assert_eq!(
            subgroup_id,
            Some(0),
            "LOCMAF の group は単一の Subgroup 0 に載せること"
        );
        assert_eq!(
            objects.len(),
            2,
            "1 segment の 2 chunk が 2 Object として届くこと: group_id={group_id}"
        );
        for (index, (object, payload)) in objects.iter().enumerate() {
            assert_eq!(
                object.object_id, index as u64,
                "Object ID が group 内で 0 から 1 ずつ増えること"
            );
            assert!(
                object.properties_bytes.is_none(),
                "LOCMAF の Object は Properties を載せないこと"
            );
            let decoded =
                LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
            let expected_kind = if index == 0 {
                LocmafHeaderKind::Full
            } else {
                LocmafHeaderKind::Delta
            };
            assert_eq!(
                decoded.header_kind(),
                Some(expected_kind),
                "group の最初は full header、以降は delta header であること"
            );
        }

        // 2 番目の segment (group) の先頭 Object が full header に戻ること
        // (segment の境界で参照状態を捨てる実配管の検証)
        let second_group = loop {
            let (track_alias, group_id, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == VIDEO_TRACK_ALIAS {
                break (group_id, objects);
            }
        };
        assert_eq!(
            second_group.1.len(),
            2,
            "2 番目の segment の 2 chunk が 2 Object として届くこと: group_id={}",
            second_group.0
        );
        let decoded = LocmafObject::decode(&second_group.1[0].1)
            .expect("2 番目の group の Object をデコードできること");
        assert_eq!(
            decoded.header_kind(),
            Some(LocmafHeaderKind::Full),
            "segment が変わったら先頭 Object は full header に戻ること"
        );
        let decoded = LocmafObject::decode(&second_group.1[1].1)
            .expect("2 番目の group の Object をデコードできること");
        assert_eq!(
            decoded.header_kind(),
            Some(LocmafHeaderKind::Delta),
            "同じ segment の 2 番目の Object は delta header であること"
        );

        // 受信 SUBSCRIBE の購読者にも PUBLISH と同じ bytes を送ること
        //
        // draft-ietf-moq-transport-23 §3.1: publisher は一致する購読ごとに Object を
        // 1 回送る。同じ Location の payload を経路ごとに組み立て直すと、同じ Object の
        // bytes が変わり Malformed 条件に触れるため、同じ payload を共有する。
        let subscribe_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::Subscribe(Subscribe {
                request_id: subscribe_request_id,
                track_namespace: namespace.clone(),
                track_name: b"video".to_vec(),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE を送信できること");
        expect_subscribe_ok(
            wait_for(peer.recv_response(subscribe_request_id))
                .await
                .expect("SUBSCRIBE_OK を読めること"),
        );

        let mut publish_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut peer_groups: HashMap<u64, Vec<Vec<u8>>> = HashMap::new();
        let mut matched = None;
        while matched.is_none() {
            let (track_alias, group_id, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == CATALOG_TRACK_ALIAS {
                continue;
            }
            let payloads: Vec<Vec<u8>> = objects
                .iter()
                .map(|(_, payload)| payload.to_vec())
                .collect();
            if track_alias == VIDEO_TRACK_ALIAS {
                publish_groups.insert(group_id, payloads);
            } else {
                peer_groups.insert(group_id, payloads);
            }
            matched = publish_groups
                .iter()
                .find_map(|(group_id, publish_payloads)| {
                    peer_groups.get(group_id).map(|peer_payloads| {
                        (*group_id, publish_payloads.clone(), peer_payloads.clone())
                    })
                });
        }
        let (matched_group_id, publish_payloads, peer_payloads) =
            matched.expect("同じ group の PUBLISH と購読の stream が揃うこと");
        assert_eq!(
            publish_payloads, peer_payloads,
            "PUBLISH と受信 SUBSCRIBE の購読で同じ bytes を送ること: group_id={matched_group_id}"
        );

        // FETCH 応答でも PUBLISH と同じ bytes を返すこと
        //
        // draft-ietf-moq-transport-23 §11.4 (Fetch): FETCH の応答は保持している
        // Object の payload をそのまま運ぶ。Properties を持たない LOCMAF の Object は
        // Properties Length も載せない。
        let fetch_request_id = peer
            .next_request_id()
            .expect("peer 側の Request ID を採番できること");
        let end_object = u64::try_from(publish_payloads.len() - 1)
            .expect("group の Object 数が u64 に収まること");
        wait_for(peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id: fetch_request_id,
            track_namespace: namespace.clone(),
            track_name: b"video".to_vec(),
            parameters: location_filter_parameters(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: matched_group_id,
                    object_id: 0,
                },
                end_group_delta: 0,
                end_object,
            }),
        })))
        .await
        .expect("FETCH を送信できること");
        expect_request_ok(
            wait_for(peer.recv_response(fetch_request_id))
                .await
                .expect("FETCH_OK を読めること"),
        );
        // 配信中の映像 stream が混ざり得るため、FETCH 応答の Request ID が一致する
        // stream を見つけるまで読み進める
        let mut fetched = None;
        for _ in 0..16 {
            let (bytes, end) = wait_for(peer.recv_uni_data_stream_end())
                .await
                .expect("FETCH 応答 stream を読めること");
            if end != RequestStreamEnd::Fin {
                continue;
            }
            if let Some(entries) = match_fetch_stream(&bytes, fetch_request_id) {
                fetched = Some(entries);
                break;
            }
        }
        let entries = fetched.expect("FETCH 応答を受け取れること");
        let fetched_payloads: Vec<Vec<u8>> = entries
            .iter()
            .map(|(entry, payload)| match entry {
                DecodedFetchEntry::Object(object) => {
                    assert!(
                        object.properties_bytes.is_none(),
                        "LOCMAF の Object は FETCH 応答でも Properties を載せないこと"
                    );
                    payload.to_vec()
                }
                other => panic!("FETCH 応答は Object だけであること: {other:?}"),
            })
            .collect();
        assert_eq!(
            fetched_payloads, publish_payloads,
            "FETCH 応答が PUBLISH と同じ bytes を返すこと: group_id={matched_group_id}"
        );

        // 再構成した sample が入力の sample と一致すること
        let init_end = {
            let ftyp_size =
                u32::from_be_bytes(file_bytes[..4].try_into().expect("ftyp の size")) as usize;
            let moov_size = u32::from_be_bytes(
                file_bytes[ftyp_size..ftyp_size + 4]
                    .try_into()
                    .expect("moov の size"),
            ) as usize;
            ftyp_size + moov_size
        };
        let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&file_bytes[..init_end])
            .expect("CMAF Header を demuxer に渡せること");
        let defaults = LocmafTrackDefaults {
            track_id: 1,
            timescale: TIMESCALE,
            handler_type: *b"vide",
            has_edit_list: false,
            trex: LocmafTrexDefaults {
                default_sample_description_index: 1,
                default_sample_duration: 0,
                default_sample_size: 0,
                default_sample_flags: 0,
            },
            tenc: None,
        };
        let mut state = LocmafGroupState::new(defaults.clone());
        for (index, (_, payload)) in objects.iter().enumerate() {
            let decoded =
                LocmafObject::decode(payload).expect("LOCMAF Object をデコードできること");
            let chunk = state
                .apply(&decoded)
                .expect("Object を参照状態へ適用できること")
                .expect("moof を持つ Object であること");
            let bytes = chunk
                .reconstruct(&defaults)
                .expect("CMAF chunk を再構成できること");
            let samples = demuxer
                .handle_media_segment(&bytes)
                .expect("再構成した chunk を demux できること");
            assert_eq!(samples.len(), 1, "1 chunk = 1 sample であること");
            let sample = &samples[0];
            let offset = sample.data_offset as usize;
            assert_eq!(
                &bytes[offset..offset + sample.data_size],
                SAMPLE_DATA[index],
                "入力の sample データが再構成できること"
            );
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// moof と mdat の間の box を持つ chunk が rawBoxes Object として届き、
/// その直後の Object が full header に戻ること
///
/// draft-einarsson-moq-locmaf-02 §8.4: moof と mdat の間に box がある CMAF chunk は、
/// box を移さずに rawBoxes Object として運ぶ。§9.3: rawBoxes は in-group の参照状態を
/// 捨てるため、次の moof を持つ Object は full header になる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cmaf_input_sends_raw_boxes_objects() {
    run_with_timeout(async {
        /// 3 chunk (1 chunk = 1 sample) の segment
        const SAMPLE_DATA: &[&[u8]] = &[b"key0", b"delta0", b"key1"];
        let fixture = TempMp4::new("cmaf-raw");
        let mut file_bytes =
            write_cmaf_fixture_with(fixture.path(), SAMPLE_DATA, SAMPLE_DATA.len());
        // group の 2 番目の chunk を rawBoxes にする。group の先頭ではないため、
        // rawBoxes の直後に full header へ戻るかどうかを検証できる
        insert_between_box(&mut file_bytes, 1);
        std::fs::write(fixture.path(), &file_bytes).expect("CMAF を書き込めること");
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let fixture_path = fixture
            .path()
            .to_str()
            .expect("一時 CMAF のパスが UTF-8 であること");
        let config = peer_config_for_url(&url, &["--input-cmaf", fixture_path]);
        let publisher = RunningPublisher::start(config);
        let mut peer = accept_publisher(&mut server).await;
        accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME]).await;

        let (group_id, objects) = loop {
            let (track_alias, group_id, _, objects) = recv_subgroup_with_payloads(&mut peer).await;
            if track_alias == VIDEO_TRACK_ALIAS {
                break (group_id, objects);
            }
        };
        assert_eq!(
            objects.len(),
            3,
            "1 segment の 3 chunk が 3 Object として届くこと: group_id={group_id}"
        );
        let first =
            LocmafObject::decode(&objects[0].1).expect("LOCMAF Object をデコードできること");
        assert_eq!(
            first.header_kind(),
            Some(LocmafHeaderKind::Full),
            "group の最初の Object は full header であること"
        );
        let second =
            LocmafObject::decode(&objects[1].1).expect("LOCMAF Object をデコードできること");
        assert!(
            second.header_kind().is_none(),
            "moof と mdat の間に box を持つ chunk は rawBoxes Object になること"
        );
        let third =
            LocmafObject::decode(&objects[2].1).expect("LOCMAF Object をデコードできること");
        assert_eq!(
            third.header_kind(),
            Some(LocmafHeaderKind::Full),
            "rawBoxes の直後の Object は full header であること"
        );
        publisher
            .stop()
            .await
            .expect("publisher がエラーなく停止すること");
    })
    .await;
}

/// request stream GOAWAY の非空 URI が現在の URL と同じとき、現在の session に
/// PUBLISH が再発行されること
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): URI が現在の session を指す場合、
/// 当該 request を現在の session で再発行する。旧 request は PUBLISH_DONE で終端する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_stream_goaway_republishes_on_the_current_session() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let mut request_ids =
            accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;
        let catalog_request_id = request_ids
            .remove(MSF_CATALOG_TRACK_NAME)
            .expect("カタログの request id があること");

        // 非空 URI が現在の URL と同じ場合の GOAWAY
        wait_for(peer.send_goaway_on_request_stream(catalog_request_id, url.into_bytes(), 5_000))
            .await
            .expect("request stream に GOAWAY を送れること");

        // 同じ session に新しい PUBLISH が届く
        let (new_request_id, publish) = accept_publish(&mut peer).await;
        assert_eq!(
            publish.track_name,
            MSF_CATALOG_TRACK_NAME.to_vec(),
            "カタログの PUBLISH が再発行されること"
        );
        assert_eq!(
            publish.track_alias, CATALOG_TRACK_ALIAS,
            "同じ track は同じ Track Alias を使い続けること"
        );
        assert_ne!(
            new_request_id, catalog_request_id,
            "再発行された PUBLISH は新しい request id を持つこと"
        );

        // 旧 request は PUBLISH_DONE で終端される
        match wait_for(peer.recv_request_stream_message(catalog_request_id))
            .await
            .expect("旧 request stream の後続メッセージを読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                assert_eq!(
                    done.status_code, PUBLISH_DONE_GOING_AWAY,
                    "旧 request は GOING_AWAY の PUBLISH_DONE で終端すること"
                );
            }
            other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// request stream GOAWAY の非空 URI が別 URL のとき、新しい session に PUBLISH が
/// 移行し、旧 session の他の track の送信が続くこと
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): 指定 URI の session で当該 request を
/// 再発行する。移行した track は新 session へ送り、他の track は旧 session へ送り続ける。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_stream_goaway_migrates_the_track_and_the_old_session_keeps_streaming() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url_a, &args));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let mut request_ids =
            accept_initial_publishes(&mut peer_a, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;
        let catalog_request_id = request_ids
            .remove(MSF_CATALOG_TRACK_NAME)
            .expect("カタログの request id があること");
        // 移行前の映像 Group を 1 本読み、カタログの Subgroup を読み捨てておく
        let _ = recv_video_subgroup(&mut peer_a).await;

        let migration_started_us = epoch_us_now();
        wait_for(peer_a.send_goaway_on_request_stream(
            catalog_request_id,
            url_b.into_bytes(),
            5_000,
        ))
        .await
        .expect("request stream に GOAWAY を送れること");

        // 新しい session でカタログの PUBLISH が再発行される
        let mut peer_b = accept_publisher(&mut server_b).await;
        let (_, publish) = accept_publish(&mut peer_b).await;
        assert_eq!(
            publish.track_name,
            MSF_CATALOG_TRACK_NAME.to_vec(),
            "新しい session へカタログの PUBLISH が移行すること"
        );
        assert_eq!(
            publish.track_alias, CATALOG_TRACK_ALIAS,
            "移行しても同じ Track Alias を使うこと"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer_b.recv_request_start())
                .await
                .is_err(),
            "side session では PUBLISH_NAMESPACE を送らないこと"
        );
        // 新しい session でもカタログの Object が送り直される
        let (catalog_alias, _, catalog_objects) = recv_subgroup(&mut peer_b).await;
        assert_eq!(
            catalog_alias, CATALOG_TRACK_ALIAS,
            "新しい session でカタログの Object が届くこと"
        );
        assert_eq!(
            catalog_objects.len(),
            1,
            "カタログの Object は 1 件であること"
        );

        // 旧 session のカタログ request は PUBLISH_DONE で終端される
        match wait_for(peer_a.recv_request_stream_message(catalog_request_id))
            .await
            .expect("旧 request stream の後続メッセージを読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
        }

        // 旧 session では映像の配信が続く。移行後に開始した Group の Object の
        // TIMESTAMP が移行開始時刻より後になることまで待つ
        let mut continued = false;
        for _ in 0..6 {
            let (_, objects) = recv_video_subgroup(&mut peer_a).await;
            for object in &objects {
                if object.payload_length > 0 && object_timestamp(object) > migration_started_us {
                    continued = true;
                }
            }
            if continued {
                break;
            }
        }
        assert!(
            continued,
            "移行後も旧 session の映像 Object が送られ続けること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 同一の移行先 URL を指す複数の request が 1 つの新しい session を共有すること
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、request stream 上の GOAWAY を
/// 受けた側に移行を SHOULD で求める。同じ URI を指す複数の PUBLISH を 1 本の side
/// session にまとめるのは、それを受けた本 example の設計判断であり、仕様が要求する
/// ものではない。テストは移行先の接続を 1 本だけ受理し、その 1 本で 2 本の PUBLISH を
/// 受理できることを確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_scoped_migrations_to_the_same_url_share_one_side_session() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let publisher = RunningPublisher::start(peer_config_for_url(&url_a, &args));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let request_ids =
            accept_initial_publishes(&mut peer_a, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;
        let video_request_id = request_ids[b"video".as_slice()];
        let catalog_request_id = request_ids[MSF_CATALOG_TRACK_NAME];

        // 同じ移行先 URL を指す GOAWAY を 2 本の request stream に送る
        wait_for(peer_a.send_goaway_on_request_stream(
            catalog_request_id,
            url_b.clone().into_bytes(),
            5_000,
        ))
        .await
        .expect("カタログの request stream に GOAWAY を送れること");
        wait_for(peer_a.send_goaway_on_request_stream(video_request_id, url_b.into_bytes(), 5_000))
            .await
            .expect("映像の request stream に GOAWAY を送れること");

        // 移行先の接続は 1 本だけ受理する。2 本目の接続が張られていれば、その
        // PUBLISH はこの peer へ届かないため、下の 2 本の受理が上限時間で失敗する
        let mut peer_b = accept_publisher(&mut server_b).await;
        let (_, first) = accept_publish(&mut peer_b).await;
        let (_, second) = accept_publish(&mut peer_b).await;
        let mut tracks = vec![first.track_name, second.track_name];
        tracks.sort();
        let mut expected = vec![b"video".to_vec(), MSF_CATALOG_TRACK_NAME.to_vec()];
        expected.sort();
        assert_eq!(
            tracks, expected,
            "同じ新しい session で映像とカタログの PUBLISH を受理すること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 移行期限切れで「Failed to migrate the ... PUBLISH to another session」の警告を
/// 出して移行を諦め、main ループが終了し、`run` が終了して NO_ERROR (0) の
/// CONNECTION_CLOSE を送ること
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の Timeout までに移行先を確立できなければ、
/// 移行を諦めて既存の終了経路へ進む。このとき `run` は正常終了し、旧 session は
/// NO_ERROR で閉じる。テストはログを購読し、期限切れの警告が届いたことと
/// CONNECTION_CLOSE のコードの両方を確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_scoped_migration_deadline_closes_the_session_with_no_error() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        // 警告ログは run の起動後に出るため、起動前に購読を始める
        let mut run_logs = subscribe_run_logs();
        let publisher = RunningPublisher::start(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let request_ids =
            accept_initial_publishes(&mut peer, &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME])
                .await;
        let catalog_request_id = request_ids[MSF_CATALOG_TRACK_NAME];

        // 到達できない移行先を、切れる期限 (200 ms) 付きで指定する。guard は
        // テスト終了まで保持し、ポートが他のテストに再利用されないようにする
        let reserved_port = ReservedUdpPort::new();
        let unreachable = format!("moqt://127.0.0.1:{}", reserved_port.port());
        // 警告ログの URL は移行先 (unreachable) のものを秘匿表示したものである
        let migration_log =
            format!("Failed to migrate the Catalog PUBLISH to another session: url={unreachable}");
        wait_for(peer.send_goaway_on_request_stream(
            catalog_request_id,
            unreachable.into_bytes(),
            200,
        ))
        .await
        .expect("request stream に GOAWAY を送れること");

        // 移行期限切れの警告が届くまで待つ。needle は実装の文言に合わせる
        wait_for_log(&mut run_logs, &migration_log).await;

        // main ループが終了し、NO_ERROR (0) の CONNECTION_CLOSE が届く
        assert_eq!(
            wait_for(peer.recv_close_code())
                .await
                .expect("終了コードを観測できること"),
            0,
            "移行期限切れの終了は NO_ERROR (0x0) で閉じること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 音声の request stream GOAWAY で別 URL の session へ移行した後、最初の音声 Object に
/// PROP_AUDIO_CONFIG が載ること
///
/// Audio Config は最初にフィルタを通過した Object にだけ載せるため、購読が変わった
/// 直後は載せ直す必要がある。harness は Object を decode しない
/// ため、Subgroup Object の Properties のバイト列を LOC デコーダで確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_config_is_sent_again_on_the_first_audio_object_after_migration() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let publisher = RunningPublisher::start(peer_config_for_url(&url_a, TEST_AUDIO_ARGS));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let request_ids = accept_initial_publishes(
            &mut peer_a,
            &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        let audio_request_id = request_ids[AUDIO_TRACK_NAME.as_bytes()];

        // 移行前に最初の音声 Object が旧 session に届き、Audio Config が載っている
        // ことを確認する。Audio Config は最初の Object にだけ載るため、この確認を
        // しないと移行後の再送を「最初の Object に載せ直した」ことと区別できない
        let initial_objects = recv_audio_subgroup(&mut peer_a).await;
        let initial_object = initial_objects
            .first()
            .expect("旧 session の最初の音声 Object があること");
        assert!(
            decode_loc_properties(initial_object)
                .audio_config()
                .is_some(),
            "移行前の最初の音声 Object に Audio Config が載ること"
        );

        // 音声の request stream に別 URL の GOAWAY を送り、音声だけを移行する
        wait_for(peer_a.send_goaway_on_request_stream(audio_request_id, url_b.into_bytes(), 5_000))
            .await
            .expect("音声の request stream に GOAWAY を送れること");

        let mut peer_b = accept_publisher(&mut server_b).await;
        let (_, publish) = accept_publish(&mut peer_b).await;
        assert_eq!(
            publish.track_name,
            AUDIO_TRACK_NAME.as_bytes().to_vec(),
            "新しい session へ音声の PUBLISH が移行すること"
        );
        assert_eq!(
            publish.track_alias, AUDIO_TRACK_ALIAS,
            "音声の Track Alias が一致すること"
        );

        // 旧 session の音声 request は PUBLISH_DONE で終端される
        match wait_for(peer_a.recv_request_stream_message(audio_request_id))
            .await
            .expect("旧 request stream の後続メッセージを読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
        }

        // 移行後の最初の音声 Object を新しい session で受け取り、Properties を確認する
        let (track_alias, _, objects) = recv_subgroup(&mut peer_b).await;
        assert_eq!(
            track_alias, AUDIO_TRACK_ALIAS,
            "音声の Track Alias で Subgroup が届くこと"
        );
        let object = objects
            .first()
            .expect("移行後の最初の音声 Object があること");
        assert!(
            object.payload_length > 0,
            "音声 Object は payload を持つこと"
        );
        let properties = decode_loc_properties(object);
        let audio_config = properties
            .audio_config()
            .expect("移行後の最初の音声 Object に PROP_AUDIO_CONFIG が載ること");
        assert!(
            audio_config.starts_with(b"OpusHead"),
            "Audio Config が Opus の OpusHead であること: {audio_config:?}"
        );
        assert!(
            properties.timestamp().is_some(),
            "音声 Object に TIMESTAMP が載ること"
        );
        assert_eq!(
            properties.timescale(),
            None,
            "live capture の音声は TIMESTAMP を epoch マイクロ秒で送るため Timescale を載せないこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 現在の URL を指す request stream GOAWAY で音声を再発行した後、最初の音声 Object に
/// PROP_AUDIO_CONFIG が載ること
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): 非空 URI が現在の URL と同じ場合は、
/// 現在の session で当該 request を再発行する (side session は作られない)。購読が
/// 新しい request に変わるため、Audio Config を最初の Object に載せ直す必要がある。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_config_is_sent_again_after_republishing_on_the_current_session() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let publisher = RunningPublisher::start(peer_config_for_url(&url, TEST_AUDIO_ARGS));
        let mut peer = accept_publisher(&mut server).await;
        let request_ids = accept_initial_publishes(
            &mut peer,
            &[AUDIO_TRACK_NAME.as_bytes(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        let audio_request_id = request_ids[AUDIO_TRACK_NAME.as_bytes()];

        // 再発行前に最初の音声 Object を受け取り、Audio Config が載っていること
        // (audio_config_sent が真になること) を確認する
        let initial_objects = recv_audio_subgroup(&mut peer).await;
        let initial_object = initial_objects
            .first()
            .expect("再発行前の最初の音声 Object があること");
        assert!(
            decode_loc_properties(initial_object)
                .audio_config()
                .is_some(),
            "再発行前の最初の音声 Object に Audio Config が載ること"
        );

        // 非空 URI が現在の URL と同じ request stream GOAWAY
        wait_for(peer.send_goaway_on_request_stream(audio_request_id, url.into_bytes(), 5_000))
            .await
            .expect("request stream に GOAWAY を送れること");

        // 現在の session で音声の PUBLISH が再発行される
        let (new_request_id, publish) = accept_publish(&mut peer).await;
        assert_eq!(
            publish.track_name,
            AUDIO_TRACK_NAME.as_bytes().to_vec(),
            "現在の session で音声の PUBLISH が再発行されること"
        );
        assert_eq!(
            publish.track_alias, AUDIO_TRACK_ALIAS,
            "同じ track は同じ Track Alias を使い続けること"
        );
        assert_ne!(
            new_request_id, audio_request_id,
            "再発行された PUBLISH は新しい request id を持つこと"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "同一 session の再発行では PUBLISH_NAMESPACE を送らないこと"
        );
        // 旧 request は PUBLISH_DONE で終端される
        match wait_for(peer.recv_request_stream_message(audio_request_id))
            .await
            .expect("旧 request stream の後続メッセージを読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(_)) => {}
            other => panic!("旧 request に PUBLISH_DONE が届くこと: {other:?}"),
        }

        // 再発行後の音声 Object を読み、Audio Config が載る Object が現れることまで
        // 待つ。Audio Config は購読が変わった後の最初の Pass にだけ載るため、古い
        // 購読の Object には載らない。ここで見つかる Object が再発行後の最初の
        // Object である (古い購読の Object を読み捨てても検出できる)。
        let mut found = false;
        for _ in 0..20 {
            let objects = recv_audio_subgroup(&mut peer).await;
            let Some(object) = objects.first() else {
                continue;
            };
            if decode_loc_properties(object).audio_config().is_some() {
                found = true;
                break;
            }
        }
        assert!(
            found,
            "再発行後の最初の音声 Object に PROP_AUDIO_CONFIG が載ること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 接続中に追加した動的 Track が Established のときだけ受信 SUBSCRIBE の対象になること
#[tokio::test]
async fn published_track_with_dynamic_accepts_only_established_tracks() {
    let config = peer_config(TEST_VIDEO_ARGS);
    let namespace = config.namespace.clone();
    let mut track = DynamicTrack {
        track_name: b"camera".to_vec(),
        request_id: 9,
        alias: 10,
        state: DynamicTrackState::Pending,
        msf_track: MsfTrack::new("camera".to_string(), MsfPackaging::Loc, true),
        delivery: TrackDelivery::Subgroup,
        publish_properties: TrackProperties::new(),
        generation: 1,
        task: tokio::spawn(async {}),
    };
    assert_eq!(
        published_track_with_dynamic(&config, &namespace, b"camera", std::slice::from_ref(&track)),
        None,
        "Pending の動的 Track は受信 SUBSCRIBE の対象にならないこと"
    );
    track.state = DynamicTrackState::Established;
    assert_eq!(
        published_track_with_dynamic(&config, &namespace, b"camera", std::slice::from_ref(&track)),
        Some(PublishedTrack::Dynamic),
        "Established の動的 Track は受信 SUBSCRIBE の対象になること"
    );
}

/// 動的 Track を catalog に追加・削除すると、公開中の JSON も作り直されること
#[test]
fn catalog_state_appends_dynamic_tracks() {
    let mut catalog = CatalogState {
        context: test_catalog_context(),
        publication: CatalogPublication::initial(
            5,
            test_catalog_json(),
            Location {
                group_id: 5,
                object_id: 0,
            },
        ),
        dynamic_tracks: Vec::new(),
    };
    catalog.add_dynamic_track(MsfTrack::new("camera".to_string(), MsfPackaging::Loc, true));
    catalog
        .refresh_published_json(&[], None, false)
        .expect("動的 Track を含むカタログを組み立てられること");
    let json = catalog.json().expect("公開中のカタログがあること").to_vec();
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("組み立てたカタログを読み直せること");
    let MsfCatalogDocument::Full(full) = document else {
        panic!("カタログが full document であること");
    };
    assert!(
        full.tracks.iter().any(|track| track.name == "camera"),
        "動的 Track が公開中の catalog に含まれること"
    );
    catalog.remove_dynamic_track(b"camera");
    catalog
        .refresh_published_json(&[], None, false)
        .expect("動的 Track を削除したカタログを組み立てられること");
    let json = catalog.json().expect("公開中のカタログがあること").to_vec();
    let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
        .expect("組み立てたカタログを読み直せること");
    let MsfCatalogDocument::Full(full) = document else {
        panic!("カタログが full document であること");
    };
    assert!(
        !full.tracks.iter().any(|track| track.name == "camera"),
        "削除した動的 Track が公開中の catalog から消えること"
    );
}

/// 接続中に動的 Track を追加し、PUBLISH_OK のあと終了コマンドで PUBLISH_DONE(TRACK_ENDED) を
/// 送ること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_track_add_and_end_sends_publish_done() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        let _ = recv_catalog_object(&mut peer, CATALOG_TRACK_ALIAS).await;

        let (objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        let msf_track = MsfTrack::new("camera".to_string(), MsfPackaging::Loc, true);
        commands
            .send(TrackCommand::Add(Box::new(TrackSpec {
                track_name: b"camera".to_vec(),
                track_properties: TrackProperties::new(),
                msf_track,
                delivery: TrackDelivery::Subgroup,
                objects: objects_rx,
            })))
            .await
            .expect("Track 追加コマンドを送れること");

        let (request_id, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"camera",
            "動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_ok(request_id))
            .await
            .expect("PUBLISH_OK を返せること");
        // PUBLISH_OK の処理で catalog が再公開されたことを確認してから終了コマンドを送る
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "camera").await;

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        match wait_for(peer.recv_request_stream_message(request_id))
            .await
            .expect("PUBLISH_DONE を読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                assert_eq!(
                    done.status_code, PUBLISH_DONE_TRACK_ENDED,
                    "Track 終了は TRACK_ENDED の PUBLISH_DONE で通知されること"
                );
            }
            other => panic!("動的 Track の PUBLISH_DONE が届くこと: {other:?}"),
        }
        drop(objects_tx);
        publisher.stop().await.expect("run が正常終了すること");
    })
    .await;
}

/// REQUEST_ERROR を受けた Pending の動的 Track が除去され、catalog に追加されないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_error_removes_pending_dynamic_track_without_catalog_update() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let (_objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        commands
            .send(TrackCommand::Add(Box::new(dynamic_track_spec(
                "camera",
                TrackDelivery::Subgroup,
                objects_rx,
            ))))
            .await
            .expect("Track 追加コマンドを送れること");
        let (request_id, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"camera",
            "動的 Track の PUBLISH が届くこと"
        );
        wait_for(peer.send_request_error(request_id, REQUEST_DOES_NOT_EXIST, 0, "rejected"))
            .await
            .expect("PUBLISH に REQUEST_ERROR を返せること");

        // catalog に追加されていないことを、公開中の catalog JSON を decode して確認する
        let (_, catalog_alias) =
            peer_subscribe(&mut peer, &namespace, MSF_CATALOG_TRACK_NAME).await;
        let (_, catalog_json) = recv_catalog_object(&mut peer, catalog_alias).await;
        let names = catalog_track_names(&catalog_json);
        assert!(
            !names.iter().any(|name| name == "camera"),
            "REQUEST_ERROR を受けた動的 Track が catalog に追加されないこと: {names:?}"
        );

        // Pending の entry が除去されていれば、同じ Track 名を再追加できる
        let (_objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        commands
            .send(TrackCommand::Add(Box::new(dynamic_track_spec(
                "camera",
                TrackDelivery::Subgroup,
                objects_rx,
            ))))
            .await
            .expect("同じ Track 名の追加コマンドを送れること");
        let (_, publish) = recv_publish(&mut peer).await;
        assert_eq!(
            publish.track_name, b"camera",
            "Pending が除去された後は同じ Track 名を再追加できること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// send_publish_track が Err を返した場合に動的 Track が registry に登録されないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_publish_track_error_does_not_register_dynamic_track() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let mut run_logs = subscribe_run_logs();
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // 空の Track Name は Session が PUBLISH を送出せずに拒否する
        let (_objects_tx, objects_rx) = tokio::sync::mpsc::channel(4);
        let mut msf_track = MsfTrack::new(String::new(), MsfPackaging::Loc, true);
        msf_track.codec = Some("vp8".to_string());
        commands
            .send(TrackCommand::Add(Box::new(TrackSpec {
                track_name: Vec::new(),
                track_properties: TrackProperties::new(),
                msf_track,
                delivery: TrackDelivery::Subgroup,
                objects: objects_rx,
            })))
            .await
            .expect("Track 追加コマンドを送れること");
        wait_for_log(
            &mut run_logs,
            "Rejecting a dynamic track with an invalid Track Name: track=",
        )
        .await;

        // registry に登録されていなければ、終了コマンドは対象外として無視される
        commands
            .send(TrackCommand::End(Vec::new()))
            .await
            .expect("Track 終了コマンドを送れること");
        wait_for_log(
            &mut run_logs,
            "Ignoring an end command for a track that is not dynamic: track=",
        )
        .await;

        // 失敗した追加の後も正常な動的 Track を追加できる
        let (request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(request_id))
            .await
            .expect("PUBLISH_OK を返せること");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// FIN / RESET_STREAM / STOP_SENDING で Pending の動的 Track と Track Alias が解放されること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminated_pending_dynamic_track_releases_entry_and_alias() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let mut run_logs = subscribe_run_logs();
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let mut expected_alias = None;
        for mechanism in ["fin", "reset", "stop"] {
            let (request_id, publish, _objects_tx) =
                add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
            let alias = publish.track_alias;
            if let Some(expected) = expected_alias {
                assert_eq!(
                    alias, expected,
                    "解放された Track Alias が再利用されること: mechanism={mechanism}"
                );
            } else {
                expected_alias = Some(alias);
            }
            match mechanism {
                "fin" => wait_for(peer.finish_accepted_request(request_id))
                    .await
                    .expect("PUBLISH の request stream を FIN で終端できること"),
                "reset" => wait_for(peer.reset_accepted_request(request_id, 0x1))
                    .await
                    .expect("PUBLISH の request stream を RESET_STREAM で終端できること"),
                _ => wait_for(peer.stop_sending_accepted_request(request_id, 0x1))
                    .await
                    .expect("PUBLISH の request stream に STOP_SENDING を送れること"),
            }
            wait_for_log(
                &mut run_logs,
                &format!(
                    "Released a pending dynamic track after its request ended: request_id={request_id}, alias={alias}"
                ),
            )
            .await;
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// catalog の再公開で動的 Track が新しい Group の Object ID 0 に載り、終了で消えること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_republish_adds_and_removes_dynamic_track() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url, &args));
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        let (initial_group_id, initial_json) =
            recv_catalog_object(&mut peer, CATALOG_TRACK_ALIAS).await;
        assert!(
            !catalog_track_names(&initial_json)
                .iter()
                .any(|name| name == "camera"),
            "起動時の catalog に動的 Track が含まれないこと"
        );

        let (request_id, _publish, _objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(request_id))
            .await
            .expect("PUBLISH_OK を返せること");
        let (added_group_id, added_json) =
            recv_catalog_object(&mut peer, CATALOG_TRACK_ALIAS).await;
        assert!(
            added_group_id > initial_group_id,
            "追加後の catalog が新しい Group に置かれること: initial={initial_group_id}, added={added_group_id}"
        );
        assert!(
            catalog_track_names(&added_json)
                .iter()
                .any(|name| name == "camera"),
            "追加した動的 Track が catalog に含まれること"
        );

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        let (ended_group_id, ended_json) =
            recv_catalog_object(&mut peer, CATALOG_TRACK_ALIAS).await;
        assert!(
            ended_group_id > added_group_id,
            "終了後の catalog がさらに新しい Group に置かれること: added={added_group_id}, ended={ended_group_id}"
        );
        assert!(
            !catalog_track_names(&ended_json)
                .iter()
                .any(|name| name == "camera"),
            "終了した動的 Track が catalog から消えること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 動的 Track の Object が publisher 自身の PUBLISH 購読と受信 SUBSCRIBE の両方へ届くこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_track_objects_reach_publish_and_subscribe_subscriptions() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let (publish_request_id, publish, objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        let publish_alias = publish.track_alias;
        wait_for(peer.send_request_ok(publish_request_id))
            .await
            .expect("PUBLISH_OK を返せること");
        // PUBLISH_OK の処理で catalog が再公開されるまで待ち、Established になってから購読する
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "camera").await;
        let (_subscribe_request_id, subscribe_alias) =
            peer_subscribe(&mut peer, &namespace, b"camera").await;
        assert_ne!(
            publish_alias, subscribe_alias,
            "PUBLISH と受信 SUBSCRIBE で Track Alias が重複しないこと"
        );

        send_track_object(&objects_tx, 0, 5, b"first").await;
        send_track_object(&objects_tx, 0, 7, b"second").await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[publish_alias, subscribe_alias]).await;
        for (index, stream) in streams.iter_mut().enumerate() {
            assert_eq!(
                stream.group_id, 0,
                "Object の Group ID が一致すること: stream={index}"
            );
            let (first, first_payload) = stream
                .read_object()
                .await
                .expect("1 つ目の Object が届くこと");
            assert_eq!(
                first.object_id, 5,
                "アプリが指定した Object ID で届くこと: stream={index}"
            );
            assert_eq!(
                &first_payload[..],
                b"first".as_slice(),
                "1 つ目の payload が一致すること: stream={index}"
            );
            let (second, second_payload) = stream
                .read_object()
                .await
                .expect("2 つ目の Object が届くこと");
            assert_eq!(
                second.object_id, 7,
                "連続しない Object ID もアプリの指定どおりに届くこと: stream={index}"
            );
            assert_eq!(
                &second_payload[..],
                b"second".as_slice(),
                "2 つ目の payload が一致すること: stream={index}"
            );
        }

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        for (index, stream) in streams.iter_mut().enumerate() {
            let remaining = stream.read_to_end().await;
            assert!(
                remaining.is_empty(),
                "終了後に追加の Object が届かないこと: stream={index}"
            );
            assert_eq!(
                stream.end,
                Some(RequestStreamEnd::Fin),
                "終了で Subgroup stream が FIN で閉じること: stream={index}"
            );
        }

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 動的 Track の終了で open な stream と datagram を止めた後に PUBLISH_DONE(TRACK_ENDED) を
/// 各購読へ送り、catalog から Track を削除すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_dynamic_track_closes_streams_and_sends_track_ended() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        // Subgroup 配送の動的 Track を追加し、PUBLISH と受信 SUBSCRIBE の両方を確立する
        let (camera_publish_request_id, camera_publish, camera_objects) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        let camera_publish_alias = camera_publish.track_alias;
        wait_for(peer.send_request_ok(camera_publish_request_id))
            .await
            .expect("camera の PUBLISH_OK を返せること");
        // PUBLISH_OK の処理で catalog が再公開されるまで待ち、Established になってから購読する
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "camera").await;
        let (camera_subscribe_request_id, camera_subscribe_alias) =
            peer_subscribe(&mut peer, &namespace, b"camera").await;

        // Datagram 配送の動的 Track も追加し、PUBLISH と受信 SUBSCRIBE の両方を確立する
        let (sensor_publish_request_id, sensor_publish, sensor_objects) =
            add_dynamic_track(&mut peer, &commands, "sensor", TrackDelivery::Datagram).await;
        let sensor_publish_alias = sensor_publish.track_alias;
        wait_for(peer.send_request_ok(sensor_publish_request_id))
            .await
            .expect("sensor の PUBLISH_OK を返せること");
        // PUBLISH_OK の処理で catalog が再公開されるまで待ち、Established になってから購読する
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "sensor").await;
        let (sensor_subscribe_request_id, sensor_subscribe_alias) =
            peer_subscribe(&mut peer, &namespace, b"sensor").await;

        // camera の Object を送り、開いたままの Subgroup stream を受理する
        send_track_object(&camera_objects, 0, 0, b"camera-object").await;
        let (mut camera_streams, _camera_others) = accept_subgroup_streams_for_aliases(
            &mut peer,
            &[camera_publish_alias, camera_subscribe_alias],
        )
        .await;
        for stream in &mut camera_streams {
            let (object, payload) = stream
                .read_object()
                .await
                .expect("camera の Object が届くこと");
            assert_eq!(object.object_id, 0, "camera の Object ID が 0 であること");
            assert_eq!(
                &payload[..],
                b"camera-object".as_slice(),
                "camera の payload が一致すること"
            );
        }

        // sensor の Object を送り、両購読の Track Alias へ datagram が届くことを確認する
        send_track_object(&sensor_objects, 0, 0, b"sensor-object").await;
        let mut sensor_datagrams = HashMap::new();
        while sensor_datagrams.len() < 2 {
            let datagrams = wait_for(peer.recv_datagrams())
                .await
                .expect("datagram を受信できること");
            for datagram in datagrams {
                let (header, consumed) = ObjectDatagram::decode(&datagram)
                    .expect("OBJECT_DATAGRAM を decode できること");
                let payload = datagram[consumed..].to_vec();
                sensor_datagrams.insert(
                    header.track_alias,
                    (header.group_id, header.object_id, payload),
                );
            }
        }
        for alias in [sensor_publish_alias, sensor_subscribe_alias] {
            let (group_id, object_id, payload) = sensor_datagrams
                .remove(&alias)
                .expect("両購読へ sensor の datagram が届くこと");
            assert_eq!(group_id, 0, "sensor の Group ID が 0 であること");
            assert_eq!(object_id, 0, "sensor の Object ID が 0 であること");
            assert_eq!(
                payload, b"sensor-object",
                "sensor の payload が一致すること"
            );
        }

        // 両方の動的 Track を終了する
        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("camera の終了コマンドを送れること");
        commands
            .send(TrackCommand::End(b"sensor".to_vec()))
            .await
            .expect("sensor の終了コマンドを送れること");

        // open な stream が FIN で閉じてから、各購読の Request ID へ TRACK_ENDED が届く
        for stream in &mut camera_streams {
            let remaining = stream.read_to_end().await;
            assert!(
                remaining.is_empty(),
                "camera の終了後に追加の Object が届かないこと"
            );
            assert_eq!(
                stream.end,
                Some(RequestStreamEnd::Fin),
                "camera の Subgroup stream が FIN で閉じること"
            );
        }
        for request_id in [camera_publish_request_id, sensor_publish_request_id] {
            match wait_for(peer.recv_request_stream_message(request_id))
                .await
                .expect("PUBLISH_DONE を読めること")
            {
                RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                    assert_eq!(
                        done.status_code, PUBLISH_DONE_TRACK_ENDED,
                        "PUBLISH 購読に TRACK_ENDED が届くこと: request_id={request_id}"
                    );
                }
                other => panic!("PUBLISH_DONE が届くこと: request_id={request_id}, {other:?}"),
            }
        }
        for request_id in [camera_subscribe_request_id, sensor_subscribe_request_id] {
            match wait_for(peer.recv_response(request_id))
                .await
                .expect("PUBLISH_DONE を読めること")
            {
                ControlMessage::PublishDone(done) => {
                    assert_eq!(
                        done.status_code, PUBLISH_DONE_TRACK_ENDED,
                        "受信 SUBSCRIBE に TRACK_ENDED が届くこと: request_id={request_id}"
                    );
                }
                other => panic!("PUBLISH_DONE が届くこと: request_id={request_id}, {other:?}"),
            }
        }

        // 終了後は Object の送信口が閉じ、datagram を送り続けない
        assert!(
            camera_objects
                .send(TrackObject {
                    group_id: 0,
                    object_id: 1,
                    payload: b"after".to_vec(),
                    properties: LocProperties::new(),
                })
                .await
                .is_err(),
            "camera の終了後は Object を送れないこと"
        );
        assert!(
            sensor_objects
                .send(TrackObject {
                    group_id: 0,
                    object_id: 1,
                    payload: b"after".to_vec(),
                    properties: LocProperties::new(),
                })
                .await
                .is_err(),
            "sensor の終了後は Object を送れないこと"
        );

        // catalog から両方の Track が消えている
        let (_, catalog_alias) =
            peer_subscribe(&mut peer, &namespace, MSF_CATALOG_TRACK_NAME).await;
        let (_, catalog_json) = recv_catalog_object(&mut peer, catalog_alias).await;
        let names = catalog_track_names(&catalog_json);
        assert!(
            !names.iter().any(|name| name == "camera"),
            "終了した camera が catalog から消えること: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name == "sensor"),
            "終了した sensor が catalog から消えること: {names:?}"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 固定 Track の終了コマンドが拒否され、固定 Track の PUBLISH と配信が非退行であること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_fixed_track_is_rejected_and_fixed_delivery_continues() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let mut run_logs = subscribe_run_logs();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        commands
            .send(TrackCommand::End(b"video".to_vec()))
            .await
            .expect("固定 Track の終了コマンドを送れること");
        wait_for_log(
            &mut run_logs,
            "Ignoring an end command for a track that is not dynamic: track=video",
        )
        .await;
        commands
            .send(TrackCommand::End(MSF_CATALOG_TRACK_NAME.to_vec()))
            .await
            .expect("カタログの終了コマンドを送れること");
        wait_for_log(
            &mut run_logs,
            "Ignoring an end command for a track that is not dynamic: track=catalog",
        )
        .await;

        // 固定 Track の PUBLISH は継続し、映像が届く
        let (_, _, video_objects) =
            recv_subgroup_with_payloads_for_alias(&mut peer, VIDEO_TRACK_ALIAS).await;
        assert!(
            !video_objects.is_empty(),
            "終了コマンドを拒否した後も映像 Object が届くこと"
        );
        // 受信 SUBSCRIBE にも引き続き応答し、映像を配信する
        let (_, subscribe_alias) = peer_subscribe(&mut peer, &namespace, b"video").await;
        let (_, _, subscribe_objects) =
            recv_subgroup_with_payloads_for_alias(&mut peer, subscribe_alias).await;
        assert!(
            !subscribe_objects.is_empty(),
            "固定 Track への受信 SUBSCRIBE に映像 Object が届くこと"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// control GOAWAY の session 移行で固定 Track を再 PUBLISH し、動的 Track を GOING_AWAY で
/// 終了して registry から除去すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_goaway_migration_drops_dynamic_track_and_republishes_fixed_tracks() {
    run_with_timeout(async {
        let mut server_a = start_peer_server().await;
        let url_a = format!("moqt://{}", server_a.local_addr());
        let mut server_b = start_peer_server().await;
        let url_b = format!("moqt://{}", server_b.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let (publisher, commands) =
            RunningPublisher::start_with_commands(peer_config_for_url(&url_a, &args));
        let mut peer_a = accept_publisher(&mut server_a).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_a,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let (camera_request_id, _camera_publish, _camera_objects) =
            add_dynamic_track(&mut peer_a, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer_a.send_request_ok(camera_request_id))
            .await
            .expect("camera の PUBLISH_OK を返せること");

        wait_for(peer_a.send_goaway(url_b.into_bytes(), 5_000))
            .await
            .expect("control stream に GOAWAY を送れること");

        // 新しい session では固定 Track だけが再 PUBLISH される
        let mut peer_b = accept_publisher(&mut server_b).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer_b,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer_b.recv_request_start())
                .await
                .is_err(),
            "動的 Track が新しい session で再 PUBLISH されないこと"
        );

        // 旧 session の動的 Track は PUBLISH_DONE(GOING_AWAY) で終了する
        match wait_for(peer_a.recv_request_stream_message(camera_request_id))
            .await
            .expect("PUBLISH_DONE を読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                assert_eq!(
                    done.status_code, PUBLISH_DONE_GOING_AWAY,
                    "動的 Track が GOING_AWAY で終了すること"
                );
            }
            other => panic!("PUBLISH_DONE が届くこと: {other:?}"),
        }

        // 新しい session の catalog から動的 Track が消えている
        let (_, catalog_json) = recv_catalog_object(&mut peer_b, CATALOG_TRACK_ALIAS).await;
        assert!(
            !catalog_track_names(&catalog_json)
                .iter()
                .any(|name| name == "camera"),
            "移行後の catalog に動的 Track が含まれないこと"
        );

        // registry から除去されているため、同じ Track 名を再追加できる
        let (new_request_id, _publish, _objects) =
            add_dynamic_track(&mut peer_b, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer_b.send_request_ok(new_request_id))
            .await
            .expect("再追加した PUBLISH に PUBLISH_OK を返せること");

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// request 単位 GOAWAY が動的 Track の PUBLISH を指した場合に GOING_AWAY で終了し、
/// 再発行されないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_goaway_ends_dynamic_track_without_republishing() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let mut run_logs = subscribe_run_logs();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let (camera_request_id, _camera_publish, _camera_objects) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        wait_for(peer.send_request_ok(camera_request_id))
            .await
            .expect("camera の PUBLISH_OK を返せること");

        wait_for(peer.send_goaway_on_request_stream(camera_request_id, Vec::new(), 0))
            .await
            .expect("request stream に GOAWAY を送れること");
        match wait_for(peer.recv_request_stream_message(camera_request_id))
            .await
            .expect("PUBLISH_DONE を読めること")
        {
            RequestStreamRead::Message(ControlMessage::PublishDone(done)) => {
                assert_eq!(
                    done.status_code, PUBLISH_DONE_GOING_AWAY,
                    "動的 Track が GOING_AWAY で終了すること"
                );
            }
            other => panic!("PUBLISH_DONE が届くこと: {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv_request_start())
                .await
                .is_err(),
            "動的 Track が再 PUBLISH されないこと"
        );

        commands
            .send(TrackCommand::End(b"camera".to_vec()))
            .await
            .expect("Track 終了コマンドを送れること");
        wait_for_log(
            &mut run_logs,
            "Ignoring an end command for a track that is not dynamic: track=camera",
        )
        .await;

        let (_, catalog_alias) =
            peer_subscribe(&mut peer, &namespace, MSF_CATALOG_TRACK_NAME).await;
        let (_, catalog_json) = recv_catalog_object(&mut peer, catalog_alias).await;
        assert!(
            !catalog_track_names(&catalog_json)
                .iter()
                .any(|name| name == "camera"),
            "request GOAWAY で終了した動的 Track が catalog から消えること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// 固定 Track、動的 Track、受信 SUBSCRIBE、SUBSCRIBE_TRACKS 由来 PUBLISH の Track Alias が
/// 重複しないこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn track_aliases_are_unique_across_publish_and_subscribe_sources() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--audio-subgroup");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;

        let mut aliases = Vec::new();
        let mut fixed_tracks = Vec::new();
        for _ in 0..3 {
            let (_, publish) = accept_publish(&mut peer).await;
            fixed_tracks.push(publish.track_name.clone());
            aliases.push((publish.track_name, publish.track_alias));
        }
        for expected in [
            b"video".as_slice(),
            AUDIO_TRACK_NAME.as_bytes(),
            MSF_CATALOG_TRACK_NAME,
        ] {
            assert!(
                fixed_tracks.iter().any(|name| name == expected),
                "固定 Track の PUBLISH が届くこと: track={}",
                String::from_utf8_lossy(expected)
            );
        }
        let _ = accept_publish_namespace(&mut peer).await;

        let (camera_request_id, camera_publish, _camera_objects) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        aliases.push((b"camera".to_vec(), camera_publish.track_alias));
        wait_for(peer.send_request_ok(camera_request_id))
            .await
            .expect("camera の PUBLISH_OK を返せること");
        // PUBLISH_OK の処理で catalog が再公開されるまで待ち、Established になってから購読する
        let _ = recv_catalog_object(&mut peer, CATALOG_TRACK_ALIAS).await;

        let (_, subscribe_alias) = peer_subscribe(&mut peer, &namespace, b"camera").await;
        aliases.push((b"camera-subscribe".to_vec(), subscribe_alias));

        let subscribe_tracks_request_id = peer
            .next_request_id()
            .expect("SUBSCRIBE_TRACKS の Request ID を採番できること");
        wait_for(
            peer.send_request_start(ControlMessage::SubscribeTracks(SubscribeTracks {
                request_id: subscribe_tracks_request_id,
                track_namespace: TrackNamespace::new(Vec::new()).expect("空 prefix を作れること"),
                parameters: MessageParameters::new(),
            })),
        )
        .await
        .expect("SUBSCRIBE_TRACKS を送れること");
        match wait_for(peer.recv_response(subscribe_tracks_request_id))
            .await
            .expect("SUBSCRIBE_TRACKS の応答を読めること")
        {
            ControlMessage::RequestOk(_) => {}
            other => panic!("SUBSCRIBE_TRACKS が受理されること: {other:?}"),
        }
        for _ in 0..3 {
            let (_, publish) = recv_publish(&mut peer).await;
            aliases.push((publish.track_name, publish.track_alias));
        }

        let mut seen = HashSet::new();
        for (source, alias) in &aliases {
            assert!(
                seen.insert(*alias),
                "Track Alias が重複しないこと: source={}, alias={alias}",
                String::from_utf8_lossy(source)
            );
        }
        assert_eq!(
            aliases.len(),
            8,
            "固定 3、動的 PUBLISH、受信 SUBSCRIBE、派生 PUBLISH 3 の全 8 件の alias を確認すること"
        );

        let result = publisher.stop().await;
        assert!(result.is_ok(), "publisher が正常終了すること: {result:?}");
    })
    .await;
}

/// peer の STOP_SENDING 後も publisher が生存し、他購読へ配送を続けること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_sending_on_dynamic_subscription_keeps_publisher_and_other_subscription_alive() {
    run_with_timeout(async {
        let mut server = start_peer_server().await;
        let url = format!("moqt://{}", server.local_addr());
        let mut args = TEST_VIDEO_ARGS.to_vec();
        args.push("--no-audio");
        let config = peer_config_for_url(&url, &args);
        let namespace = config.namespace.clone();
        let mut run_logs = subscribe_run_logs();
        let (publisher, commands) = RunningPublisher::start_with_commands(config);
        let mut peer = accept_publisher(&mut server).await;
        let _ = accept_initial_publishes_with_namespace(
            &mut peer,
            &[b"video".as_slice(), MSF_CATALOG_TRACK_NAME],
        )
        .await;

        let (publish_request_id, publish, objects_tx) =
            add_dynamic_track(&mut peer, &commands, "camera", TrackDelivery::Subgroup).await;
        let publish_alias = publish.track_alias;
        wait_for(peer.send_request_ok(publish_request_id))
            .await
            .expect("camera の PUBLISH_OK を返せること");
        // PUBLISH_OK の処理で catalog が再公開されるまで待ち、Established になってから購読する
        let _ = recv_catalog_with_track(&mut peer, CATALOG_TRACK_ALIAS, "camera").await;
        let (_, subscribe_alias) = peer_subscribe(&mut peer, &namespace, b"camera").await;

        send_track_object(&objects_tx, 0, 0, b"first").await;
        let (mut streams, _others) =
            accept_subgroup_streams_for_aliases(&mut peer, &[publish_alias, subscribe_alias]).await;
        let mut publish_stream = streams.remove(0);
        let mut subscribe_stream = streams.remove(0);
        let (object, payload) = publish_stream
            .read_object()
            .await
            .expect("PUBLISH 購読の Object があること");
        assert_eq!(
            object.object_id, 0,
            "PUBLISH 購読の Object ID が 0 であること"
        );
        assert_eq!(
            &payload[..],
            b"first".as_slice(),
            "PUBLISH 購読の payload が一致すること"
        );
        let (object, payload) = subscribe_stream
            .read_object()
            .await
            .expect("受信 SUBSCRIBE の Object があること");
        assert_eq!(
            object.object_id, 0,
            "受信 SUBSCRIBE の Object ID が 0 であること"
        );
        assert_eq!(
            &payload[..],
            b"first".as_slice(),
            "受信 SUBSCRIBE の payload が一致すること"
        );

        // PUBLISH 購読の stream に STOP_SENDING を送る
        publish_stream.stop_sending(0x1).await;

        // STOP_SENDING 後も他購読へ配送が続き、publisher が生存する
        for object_id in 1..=3u64 {
            let payload = format!("object-{object_id}");
            send_track_object(&objects_tx, 0, object_id, payload.as_bytes()).await;
            let (object, received) = subscribe_stream
                .read_object()
                .await
                .expect("STOP_SENDING 後も他購読へ Object が届くこと");
            assert_eq!(
                object.object_id, object_id,
                "他購読へ次の Object ID が届くこと"
            );
            assert_eq!(
                received,
                payload.as_bytes(),
                "他購読へ同じ payload が届くこと"
            );
        }
        wait_for_log(
            &mut run_logs,
            &format!("The peer reset a dynamic track stream: request_id={publish_request_id}"),
        )
        .await;

        let result = publisher.stop().await;
        assert!(
            result.is_ok(),
            "STOP_SENDING 後も publisher が正常終了すること: {result:?}"
        );
    })
    .await;
}
