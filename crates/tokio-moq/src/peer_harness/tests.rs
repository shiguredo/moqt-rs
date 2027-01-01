use std::future::Future;
use std::time::{Duration, Instant};

use bytes::Bytes;
use shiguredo_moqt::c4m::cat::MOQT_AUTH_TOKEN_TYPE_CAT;
use shiguredo_moqt::error::{
    REQUEST_DOES_NOT_EXIST, SESSION_CLOSED_CONTROL_STREAM, SESSION_CONTROL_MESSAGE_TIMEOUT,
    SESSION_FIELD_LENGTH_EXCEEDED, SESSION_INVALID_FIELD, SESSION_INVALID_PATH,
    SESSION_INVALID_REQUEST_ID, SESSION_INVALID_STREAM_HEADER, SESSION_MALFORMED_AUTH_TOKEN,
    SESSION_MALFORMED_KEY_VALUE, SESSION_ROLE_VIOLATION, SESSION_UNEXPECTED_MESSAGE,
};
use shiguredo_moqt::message::RequestOk;
use shiguredo_moqt::message::Subscribe;
use shiguredo_moqt::message::SubscribeNamespace;
use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::message_parameter::{
    AuthorizationToken, MessageParameter, MessageParameterValue, MessageParameters, PARAM_EXPIRES,
    PARAM_SUBSCRIBE_TRACKS_ID,
};
use shiguredo_moqt::parameter::{SetupOption, SetupOptionValue};
use shiguredo_moqt::session::types::{RequestKind, SendRequestError};
use shiguredo_moqt::track_properties::{PROP_DYNAMIC_GROUPS, TrackProperty, TrackPropertyValue};

use super::*;
use crate::error::SendPublishTrackError;
use crate::moqt_client::{ClientEvent, MoqtClient};

/// 基盤を使うテストの上限時間 (ハングを失敗として観測する)
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// テスト本体を上限時間で実行する
///
/// 実 relay を必要としないため `#[ignore]` は付けず、`cargo test --workspace` で実行する。
async fn run_with_timeout(future: impl Future<Output = ()>) {
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("上限時間以内に完了すること");
}

/// future を 1 回だけ poll する
///
/// 待ち手の登録だけを行い、起こされても再 poll しない状態を作るために使う。
/// 起こされないよう noop waker を渡す。
fn poll_once<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    future.poll(&mut context)
}

/// peer と client を接続し、SETUP 交換まで進める
///
/// client の接続とハンドシェイクは peer のハンドシェイクと並行して進める (どちらも相手の
/// SETUP を待つため、直列に await すると停止する)。
async fn connect_pair() -> (TestPeer, MoqtClient) {
    let (peer, client, _acceptor) = connect_pair_with_acceptor().await;
    (peer, client)
}

/// peer と client を接続し、SETUP 交換まで進める (client の StreamAcceptor も返す)
///
/// peer が開く uni stream (FETCH 応答など) を client 側で読むテストが使う。
async fn connect_pair_with_acceptor() -> (TestPeer, MoqtClient, crate::transport::StreamAcceptor) {
    connect_pair_with_acceptor_and_tokens(&[]).await
}

/// 認可トークン付きで peer と client を接続し、SETUP 交換まで進める
async fn connect_pair_with_acceptor_and_tokens(
    tokens: &[Vec<u8>],
) -> (TestPeer, MoqtClient, crate::transport::StreamAcceptor) {
    // server はこの関数を抜けるまで保持する。待ち受けを意図せず閉じないことを
    // コードで示しておく
    let mut server = TestPeerServer::start()
        .await
        .expect("サーバーを起動できること");
    let addr = server.local_addr();

    // 接続と受理は並行に進める。tobi-quic のサーバーは `accept()` の poll で
    // ハンドシェイクを進めるため、client の `connect()` を先に待つと停止する
    let multipath = crate::multipath::MultipathOptions::default();
    let (connection, peer) = tokio::join!(
        crate::quic::connect(addr, "localhost", None, true, &multipath),
        server.accept(),
    );
    let (connection, stop_sending_rx) = connection.expect("接続できること");
    let mut peer = peer.expect("接続を受理できること");

    let task_monitor = tokio_metrics::TaskMonitor::new();
    let tokens = tokens.to_vec();
    let establish = tokio::spawn(async move {
        MoqtClient::establish_quic(
            connection,
            stop_sending_rx,
            "/",
            "localhost",
            "test-peer",
            &tokens,
            None,
            &task_monitor,
        )
        .await
    });

    peer.establish().await.expect("SETUP を交換できること");
    let (client, acceptor) = establish
        .await
        .expect("establish タスクが終了すること")
        .expect("client を確立できること");
    assert_eq!(
        peer.session_state(),
        SessionState::Established,
        "peer 側 session が Established になること"
    );
    (peer, client, acceptor)
}

/// 認可トークン付きで peer と client を接続する
async fn connect_pair_with_tokens(tokens: &[Vec<u8>]) -> (TestPeer, MoqtClient) {
    let (peer, client, _acceptor) = connect_pair_with_acceptor_and_tokens(tokens).await;
    (peer, client)
}

/// 未知の request id は `subscription_cleanup_ready` で `None` を返すこと
///
/// アプリが終端済み subscription の cleanup 状態を [`MoqtClient::subscription_cleanup_ready`]
/// で問うた後、Session が回収済み (`Session::forget_subscription` 済み) の request id と
/// 存在しない request id のどちらも `None` になる受け取り方を固定する。
#[tokio::test(flavor = "multi_thread")]
async fn subscription_cleanup_ready_returns_none_for_unknown_request() {
    run_with_timeout(async {
        let (_peer, client) = connect_pair().await;
        // 購読していない session なので、どの request id も未知である。Session 側の
        // request id は 0 始まりの採番のため、測定には想定外の大きな値も含める
        assert_eq!(
            client.subscription_cleanup_ready(u64::MAX),
            None,
            "未知の request id は None を返すこと"
        );
    })
    .await;
}

/// 受理待ちをキャンセルしても、その後に届いた uni stream を失わないこと
///
/// example の main loop は `tokio::select!` で受理待ちの future を頻繁に破棄する。
/// tobi-quic の受理待ちがキャンセル安全でないと、キャンセル直後に到着した stream が
/// 失われ、次の accept が返らない。キャンセル → 到着 → 再 accept の順で固定する。
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_uni_stream_accept_does_not_lose_the_stream() {
    run_with_timeout(async {
        let (mut peer, _client, mut acceptor) = connect_pair_with_acceptor().await;

        // ドライバへ受理待ちを登録させたうえで future を破棄する。この時点では
        // stream が無いため、accept は時間切れになる
        let cancelled =
            tokio::time::timeout(Duration::from_millis(100), acceptor.accept_recv_stream()).await;
        assert!(
            cancelled.is_err(),
            "stream が無い間は accept が時間切れになること"
        );

        // キャンセル後に peer が uni stream を開く
        let mut send = peer
            .open_uni_send_stream()
            .await
            .expect("uni stream を開けること");
        send.send(b"cancelled-accept".to_vec())
            .await
            .expect("stream にデータを書けること");
        send.finish().await.expect("stream を FIN で閉じられること");

        // キャンセル後に到着した stream を次の accept で取得できる
        let received = tokio::time::timeout(Duration::from_secs(5), acceptor.accept_recv_stream())
            .await
            .expect("キャンセル後に届いた uni stream を受理できること")
            .expect("accept がエラーにならないこと");
        assert!(
            received.is_some(),
            "キャンセル後に届いた uni stream が失われないこと"
        );
    })
    .await;
}

/// 受理待ちが保留のまま破棄されても、引き渡し済みの stream を失わないこと
///
/// 受理待ちの future を 1 回だけ poll して待ち手として登録し、ドライバが stream を
/// 引き渡したあとに値を受け取らず破棄する。oneshot で直接渡していると、oneshot に
/// 格納されたストリームごと破棄され、以降のデータも読めなくなる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_pending_accept_does_not_lose_the_delivered_stream() {
    run_with_timeout(async {
        let (mut peer, _client, mut acceptor) = connect_pair_with_acceptor().await;

        // 受理待ちを 1 回だけ poll して待ち手として登録し、保留のまま保持する
        let mut accept = Box::pin(acceptor.accept_recv_stream());
        assert!(
            poll_once(accept.as_mut()).is_pending(),
            "stream が無い間は受理待ちが完了しないこと"
        );

        // peer が uni stream を開く。ドライバは登録済みの待ち手へ引き渡す
        let mut send = peer
            .open_uni_send_stream()
            .await
            .expect("uni stream を開けること");
        send.send(b"pending-accept".to_vec())
            .await
            .expect("stream にデータを書けること");
        send.finish().await.expect("stream を FIN で閉じられること");

        // 引き渡しが起きるまで待ってから、値を受け取らずに受理待ちを破棄する
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(accept);

        // 失われていなければ、次の受理で取り出せる
        let received = tokio::time::timeout(Duration::from_secs(5), acceptor.accept_recv_stream())
            .await
            .expect("引き渡し済みの stream が失われていないこと")
            .expect("受理がエラーにならないこと");
        assert!(received.is_some(), "受理した stream を取り出せること");
    })
    .await;
}

/// peer が CONNECTION_CLOSE で終了したら、終了コード付きの PeerClosed を観測する
///
/// native QUIC は `CONNECTION_CLOSE` の reason phrase を公開 API から取得できないため、
/// 理由は空文字列になる。peer 起点の終了が自側起点の `CloseSession` と取り違えられず、
/// transport へ終了コードを送り返さないことをイベントの variant で確認する。
#[tokio::test(flavor = "multi_thread")]
async fn peer_connection_close_is_reported_as_peer_closed() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        peer.close(SESSION_CONTROL_MESSAGE_TIMEOUT)
            .await
            .expect("peer が終了コード付きで接続を閉じられること");

        let event = client.next_event().await.expect("イベントを取得できること");
        let Some(ClientEvent::Session(SessionEvent::PeerClosed(error))) = event else {
            panic!("peer 起点のセッション終了が届くこと: {event:?}");
        };
        assert_eq!(
            error.code, SESSION_CONTROL_MESSAGE_TIMEOUT,
            "peer が載せた終了コードがそのまま観測できること"
        );
        assert_eq!(
            error.reason, "",
            "native QUIC は理由を取得できないため空文字列になること"
        );
    })
    .await;
}

/// データ受信側が積んだセッション終了イベントは、待機中の `next_event` を起こす
#[tokio::test(flavor = "current_thread")]
async fn data_stream_error_wakes_pending_next_event() {
    use std::future::poll_fn;
    use std::pin::pin;

    use shiguredo_moqt::session::types::DataStreamId;

    use crate::transport::RecvChunk;

    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair_with_acceptor().await;
        let data_plane = client.data_plane();

        // `next_event` が実際に Pending を返したあとでデータを送る。同じ Future を独立したタスクで
        // 待ち続けるため、peer やデータ受信側の I/O を待つタスクの起床では再 poll されない。
        let (waiting, wait_until_pending) = tokio::sync::oneshot::channel();
        let event_task = tokio::spawn(async move {
            let event = {
                let mut event = pin!(client.next_event());
                let mut waiting = Some(waiting);
                poll_fn(|cx| {
                    let progress = event.as_mut().poll(cx);
                    if let Some(waiting) = waiting.take() {
                        assert!(progress.is_pending(), "最初は制御イベントがないこと");
                        waiting.send(()).expect("待機開始を通知できること");
                    }
                    progress
                })
                .await
            };
            // peer が終了コードを受け取る前に client を破棄しない。
            (event, client)
        });
        wait_until_pending.await.expect("待機開始を観測できること");

        // 未知の stream type (0x00) を実際の QUIC uni stream で受信し、データ側から Session に通知する。
        // 制御メッセージを追加したり、tick で待機中の処理を進めたりはしない。
        let mut send = peer
            .open_uni_send_stream()
            .await
            .expect("peer が単方向ストリームを開けること");
        send.send([0x00].to_vec())
            .await
            .expect("peer が stream type を送れること");
        send.finish()
            .await
            .expect("peer がストリームを閉じられること");
        let mut recv = acceptor
            .accept_recv_stream()
            .await
            .expect("単方向ストリームを受理できること")
            .expect("単方向ストリームが届くこと");
        let RecvChunk::Data(data) = recv.receive_chunk().await.expect("先頭データを読めること")
        else {
            panic!("stream type がデータとして届くこと");
        };
        let (stream_type, _) =
            shiguredo_moqt::varint::decode(&data).expect("stream type の可変長整数を読めること");
        data_plane
            .recv_data_stream_type(DataStreamId(recv.stream_id()), stream_type)
            .expect_err("未知の stream type を拒否すること");

        // 待機中の同じ `next_event` が起きてアプリへ通知し、peer にも終了コードが届く。
        let (event, _client) = event_task.await.expect("イベント待機タスクが終了すること");
        let event = event.expect("イベントを取得できること");
        let Some(ClientEvent::Session(SessionEvent::CloseSession(error))) = event else {
            panic!("データ側の違反によるセッション終了が届くこと: {event:?}");
        };
        assert_eq!(
            error.code, SESSION_INVALID_STREAM_HEADER,
            "終了コードが一致すること"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("peer が終了コードを受信できること"),
            SESSION_INVALID_STREAM_HEADER,
            "ワイヤ上の終了コードも一致すること",
        );
    })
    .await;
}

/// peer が SETUP を送ってハンドシェイクが完了し、peer 起点 request stream の先頭に
/// 送ったメッセージを example が受理する
///
/// 実行ファイル (moq-pub / moq-sub) を起動せず、example の I/O 層 (`MoqtClient`) を
/// in-process の peer と接続して検証する。実 relay は使わない。
#[tokio::test(flavor = "multi_thread")]
async fn peer_request_stream_start_message_is_accepted() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // peer 起点の request stream の先頭に SUBSCRIBE を送る
        let request_id = peer.next_request_id().expect("Request ID を採番できること");
        let message = ControlMessage::Subscribe(Subscribe {
            request_id,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("名前空間を作れること"),
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        });
        peer.send_request_start(message)
            .await
            .expect("request stream を開けること");

        // example が request として受理する
        let event = client.next_event().await.expect("イベントを取得できること");
        match event {
            Some(ClientEvent::Request(request)) => {
                assert_eq!(request.request_id, request_id, "Request ID が一致すること");
                match request.message {
                    ControlMessage::Subscribe(subscribe) => {
                        assert_eq!(
                            subscribe.track_namespace,
                            TrackNamespace::new(vec![b"live".to_vec()])
                                .expect("名前空間を作れること"),
                            "名前空間が一致すること"
                        );
                        assert_eq!(
                            subscribe.track_name,
                            b"video".to_vec(),
                            "トラック名が一致すること"
                        );
                    }
                    other => panic!("SUBSCRIBE として受理されること: {other:?}"),
                }
            }
            other => panic!("peer 起点の request が受理されること: {other:?}"),
        }
    })
    .await;
}

/// client の main ループを error まで回す
///
/// `pump_once` は Session の失敗を drain したうえで `TransportError::Internal` を返すため、
/// その error を受け取るまで `next_event` を呼び続ける。
async fn next_event_until_error(client: &mut MoqtClient) -> TransportError {
    loop {
        match client.next_event().await {
            Ok(_) => continue,
            Err(e) => return e,
        }
    }
}

/// 確立後に届いた 2 通目の SETUP で UNEXPECTED_MESSAGE の終了コードを送ること
///
/// draft-ietf-moq-transport-23 §6.3 (Session initialization) は「各 peer は SETUP で始まる
/// control stream を 1 本だけ開く」とし、§9.1 (SETUP) も SETUP を control stream の最初の
/// メッセージとする。確立後に届いた 2 通目の SETUP は Session が UNEXPECTED_MESSAGE で
/// 閉じる (§12.2 (Session Termination Codes))。`pump_once` は Session が積んだ
/// `CloseSession` を drain してから error を返す。
#[tokio::test(flavor = "multi_thread")]
async fn established_duplicate_setup_closes_with_unexpected_message() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // 既存の control stream に 2 通目の SETUP を書く (先頭メッセージではないため
        // この Type は stream type を兼ねない)
        peer.send_control_message(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .await
        .expect("control stream を書けること");

        let error = next_event_until_error(&mut client).await;
        let message = match &error {
            TransportError::Internal(message) => message.clone(),
            other => panic!("TransportError::Internal を期待したが {other:?} だった"),
        };
        assert!(
            message.contains("recv_control"),
            "recv_control 経路の error であること: {message}"
        );
        assert!(
            message.contains("duplicate SETUP"),
            "duplicate SETUP の error であること: {message}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_UNEXPECTED_MESSAGE,
            "duplicate SETUP は UNEXPECTED_MESSAGE (0x303) であること"
        );
    })
    .await;
}

/// 確立後の request stream で Session が失敗したときも終了コードを送ること
///
/// draft-ietf-moq-transport-23 §9 Table 5 は "Messages marked \"First\" MUST be the first
/// message on a new request stream." と定める。確立後の request stream に 2 通目の
/// SUBSCRIBE が届くと Session は UNEXPECTED_MESSAGE で閉じる。`pump_once` は
/// `recv_stream_message` の失敗で `CloseSession` を drain してから error を返す。
#[tokio::test(flavor = "multi_thread")]
async fn established_request_stream_error_closes_with_unexpected_message() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // peer が request stream を開き、SUBSCRIBE を先頭メッセージとして送る
        let request_id = peer.next_request_id().expect("Request ID を採番できること");
        peer.send_request_start(ControlMessage::Subscribe(Subscribe {
            request_id,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("名前空間を作れること"),
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        }))
        .await
        .expect("request stream を開けること");

        // アプリへ要求が渡るまで main ループを回す
        loop {
            match client.next_event().await.expect("イベントを取得できること") {
                Some(ClientEvent::Request(request)) => {
                    assert_eq!(request.request_id, request_id, "Request ID が一致すること");
                    break;
                }
                Some(_) => continue,
                None => panic!("request が配送されること"),
            }
        }

        // 同じ request stream に 2 通目の SUBSCRIBE を書く (Table 5 の "First" 違反)
        let second_request_id = peer.next_request_id().expect("Request ID を採番できること");
        peer.send_opened_request_message(
            request_id,
            ControlMessage::Subscribe(Subscribe {
                request_id: second_request_id,
                track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("名前空間を作れること"),
                track_name: b"video".to_vec(),
                parameters: MessageParameters::new(),
            }),
        )
        .await
        .expect("request stream に書けること");

        let error = next_event_until_error(&mut client).await;
        let message = match &error {
            TransportError::Internal(message) => message.clone(),
            other => panic!("TransportError::Internal を期待したが {other:?} だった"),
        };
        assert!(
            message.contains("recv_stream_message"),
            "recv_stream_message 経路の error であること: {message}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_UNEXPECTED_MESSAGE,
            "request stream の \"First\" 違反は UNEXPECTED_MESSAGE (0x303) であること"
        );
    })
    .await;
}

/// client が開いた request stream の先頭メッセージを peer が受理し、応答で要求が完了する
///
/// example から送った PUBLISH が request stream の先頭メッセージとして届き、
/// `Session::recv_request` へ渡せることを確認する。peer の REQUEST_OK で
/// `MoqtClient::publish_track` が解決することも併せて確認する。
#[tokio::test(flavor = "multi_thread")]
async fn client_request_stream_start_message_is_accepted_by_peer() {
    run_with_timeout(async {
        let (mut peer, client) = connect_pair().await;

        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let expected_namespace = namespace.clone();
        // client の PUBLISH 送信と peer の受理は並行して進める
        let publish = tokio::spawn(async move {
            let mut client = client;
            client
                .publish_track(namespace, b"video".to_vec(), 7, TrackProperties::new())
                .await
        });

        // peer が request stream の先頭メッセージとして受理する
        let message = peer
            .recv_request_start()
            .await
            .expect("request stream を受理できること");
        let request_id = match message {
            ControlMessage::Publish(publish) => {
                assert_eq!(
                    publish.track_namespace, expected_namespace,
                    "名前空間が一致すること"
                );
                assert_eq!(
                    publish.track_name,
                    b"video".to_vec(),
                    "トラック名が一致すること"
                );
                assert_eq!(publish.track_alias, 7, "Track Alias が一致すること");
                publish.request_id
            }
            other => panic!("PUBLISH として受理されること: {other:?}"),
        };

        // 応答を返すと client の publish_track が解決する
        peer.send_request_ok(request_id)
            .await
            .expect("応答を送れること");
        let published = publish
            .await
            .expect("publish タスクが終了すること")
            .expect("PUBLISH を送れること");
        assert_eq!(
            published, request_id,
            "publish_track が返した Request ID が一致すること"
        );
    })
    .await;
}

/// PUBLISH に載せた Track Properties が peer へ届くこと
///
/// moq-pub は映像トラックの PUBLISH で `DYNAMIC_GROUPS=1` を告知し、購読者からの
/// `NEW_GROUP_REQUEST` (draft-ietf-moq-transport-23 §9.19.19) に応じて新しい Group を
/// 開始する。告知は PUBLISH の Track Properties (§8.4 / §10.6) で行う。
#[tokio::test(flavor = "multi_thread")]
async fn client_publish_track_properties_are_sent_to_peer() {
    run_with_timeout(async {
        let (mut peer, client) = connect_pair().await;

        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let mut properties = TrackProperties::new();
        properties.push(TrackProperty {
            prop_type: PROP_DYNAMIC_GROUPS,
            value: TrackPropertyValue::VarInt(1),
        });
        let publish = tokio::spawn(async move {
            let mut client = client;
            client
                .publish_track(namespace, b"video".to_vec(), 7, properties)
                .await
        });

        let message = peer
            .recv_request_start()
            .await
            .expect("request stream を受理できること");
        let request_id = match message {
            ControlMessage::Publish(publish) => {
                assert_eq!(
                    publish.track_properties.dynamic_groups(),
                    Some(1),
                    "PUBLISH に DYNAMIC_GROUPS=1 が載ること"
                );
                publish.request_id
            }
            other => panic!("PUBLISH として受理されること: {other:?}"),
        };

        peer.send_request_ok(request_id)
            .await
            .expect("応答を送れること");
        publish
            .await
            .expect("publish タスクが終了すること")
            .expect("PUBLISH を送れること");
    })
    .await;
}

/// peer が §6.3 の 7 種類でないメッセージを先頭に送るとセッションが終了する
///
/// 未知の type ID は decode 失敗の経路 (`BidiMessage::PeerRequestError`) を通るため、
/// decode できる型を送って example の種別判定を確かめる。
#[tokio::test(flavor = "multi_thread")]
async fn start_message_outside_allowed_types_closes_session() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // REQUEST_OK は §6.3 の 7 種類に含まれない (request stream の先頭に置けない)
        let message = ControlMessage::RequestOk(RequestOk {
            parameters: MessageParameters::new(),
            track_properties: TrackProperties::new(),
        });
        peer.send_request_start(message)
            .await
            .expect("request stream を開けること");

        // example は UNEXPECTED_MESSAGE でセッションを閉じる
        let event = client.next_event().await.expect("イベントを取得できること");
        match event {
            Some(ClientEvent::Session(SessionEvent::CloseSession(error))) => {
                assert_eq!(
                    error.code, SESSION_UNEXPECTED_MESSAGE,
                    "UNEXPECTED_MESSAGE で閉じること"
                );
            }
            other => panic!("CloseSession が届くこと: {other:?}"),
        }
    })
    .await;
}

/// peer が送った namespace 系 request はアプリへ渡される
///
/// draft-ietf-moq-transport-23 §6.3 (Session initialization): SUBSCRIBE_NAMESPACE などの
/// namespace 系 request も bidi request stream の先頭に置ける。I/O 層が拒否せず、
/// アプリが応答できるように `ClientEvent::Request` で配送することを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn namespace_request_start_message_is_delivered_to_application() {
    run_with_timeout(async {
        let (mut peer, client) = connect_pair().await;

        let request_id = peer.next_request_id().expect("Request ID を採番できること");
        let message = ControlMessage::SubscribeNamespace(SubscribeNamespace {
            request_id,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("名前空間を作れること"),
            parameters: MessageParameters::new(),
        });
        peer.send_request_start(message)
            .await
            .expect("request stream を開けること");

        // アプリへ要求が渡る
        let mut client = client;
        match client.next_event().await.expect("イベントを取得できること") {
            Some(ClientEvent::Request(request)) => {
                assert_eq!(request.request_id, request_id, "request がアプリへ渡ること");
                assert_eq!(
                    request.message,
                    ControlMessage::SubscribeNamespace(SubscribeNamespace {
                        request_id,
                        track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                            .expect("名前空間を作れること"),
                        parameters: MessageParameters::new(),
                    }),
                    "受信したメッセージが元の SUBSCRIBE_NAMESPACE と一致すること"
                );
            }
            other => panic!("Request が届くこと: {other:?}"),
        }

        peer.finish_request_stream(request_id)
            .await
            .expect("request stream を終端できること");
    })
    .await;
}

/// namespace request の STOP_SENDING が Session に届き、request を終端する
///
/// PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の 3 種で、peer からの
/// STOP_SENDING が `SessionDriver::handle_stop_sending` を経由して Session の request
/// state を `Terminated` にすることを確認する。STOP_SENDING 起因の RequestTerminated は
/// アプリへ配送されない既存方針のため、テスト用の状態参照 helper で確認する。
/// STOP_SENDING → RESET_STREAM と RESET_STREAM → STOP_SENDING の両順序で、二重通知でも
/// セッションが閉じないことを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn namespace_request_stop_sending_terminates_request() {
    run_with_timeout(async {
        for reset_first in [false, true] {
            for kind in 0..3 {
                let (mut peer, mut client) = connect_pair().await;
                let namespace =
                    || TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
                let (resolved, request_id) = tokio::join!(
                    async {
                        match kind {
                            0 => {
                                client
                                    .publish_namespace(namespace(), MessageParameters::new())
                                    .await
                            }
                            1 => {
                                client
                                    .subscribe_namespace(namespace(), MessageParameters::new())
                                    .await
                            }
                            _ => {
                                client
                                    .subscribe_tracks(namespace(), MessageParameters::new())
                                    .await
                            }
                        }
                    },
                    async {
                        let message = peer
                            .recv_request_start()
                            .await
                            .expect("namespace request を受理できること");
                        let request_id = match message {
                            ControlMessage::PublishNamespace(message) => message.request_id,
                            ControlMessage::SubscribeNamespace(message) => message.request_id,
                            ControlMessage::SubscribeTracks(message) => message.request_id,
                            other => {
                                panic!("namespace request が期待されたが {other:?} が届いた")
                            }
                        };
                        peer.send_request_ok(request_id)
                            .await
                            .expect("namespace request に REQUEST_OK を返せること");
                        request_id
                    }
                );
                let resolved = resolved.expect("namespace request が確立できること");
                assert_eq!(
                    resolved, request_id,
                    "client が返した Request ID と peer が受理した Request ID が一致すること"
                );

                if reset_first {
                    peer.reset_accepted_request(request_id, 0x1)
                        .await
                        .expect("peer が RESET_STREAM を送れること");
                } else {
                    peer.stop_sending_accepted_request(request_id, 0x1)
                        .await
                        .expect("peer が STOP_SENDING を送れること");
                }
                client
                    .pump_once_for_test()
                    .await
                    .expect("1 回目の終端通知を処理できること");
                let state = match kind {
                    0 => client.publish_namespace_request_state(request_id),
                    1 => client.namespace_subscription_state(request_id),
                    _ => client.track_subscription_state(request_id),
                };
                assert_eq!(
                    state,
                    Some(shiguredo_moqt::session::types::NamespaceRequestState::Terminated),
                    "1 回目の終端通知で namespace request が Terminated になること"
                );
                assert_eq!(
                    client.session_state_for_test(),
                    SessionState::Established,
                    "1 回目の終端通知でセッションを閉じないこと"
                );

                if reset_first {
                    peer.stop_sending_accepted_request(request_id, 0x1)
                        .await
                        .expect("peer が STOP_SENDING を送れること");
                } else {
                    peer.reset_accepted_request(request_id, 0x1)
                        .await
                        .expect("peer が RESET_STREAM を送れること");
                }
                client
                    .pump_once_for_test()
                    .await
                    .expect("2 回目の終端通知を処理できること");
                let state = match kind {
                    0 => client.publish_namespace_request_state(request_id),
                    1 => client.namespace_subscription_state(request_id),
                    _ => client.track_subscription_state(request_id),
                };
                assert_eq!(
                    state,
                    Some(shiguredo_moqt::session::types::NamespaceRequestState::Terminated),
                    "2 回目の終端通知でも namespace request が Terminated のままであること"
                );
                assert_eq!(
                    client.session_state_for_test(),
                    SessionState::Established,
                    "STOP_SENDING と RESET_STREAM の二重通知でセッションを閉じないこと"
                );
            }
        }
    })
    .await;
}

/// `publish_namespace` が SETUP と同じ認可トークンを PUBLISH_NAMESPACE に載せること
///
/// draft-ietf-moq-msf-02 §11.5.3 は original publisher の PUBLISH_NAMESPACE への
/// AUTHORIZATION_TOKEN 付与を MUST とする。
#[tokio::test(flavor = "multi_thread")]
async fn publish_namespace_attaches_authorization_tokens() {
    run_with_timeout(async {
        let tokens = vec![vec![0xff, 0x00]];
        let (mut peer, mut client) = connect_pair_with_tokens(&tokens).await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH_NAMESPACE を受理できること");
            let request_id = match message {
                ControlMessage::PublishNamespace(publish) => {
                    let token_parameters: Vec<_> = publish
                        .parameters
                        .as_slice()
                        .iter()
                        .filter_map(|parameter| match &parameter.value {
                            MessageParameterValue::AuthorizationToken(
                                AuthorizationToken::UseValue {
                                    token_type,
                                    token_value,
                                },
                            ) => Some((*token_type, token_value.clone())),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(
                        token_parameters,
                        vec![(MOQT_AUTH_TOKEN_TYPE_CAT, vec![0xff, 0x00])],
                        "SETUP と同じ AUTHORIZATION_TOKEN が載ること"
                    );
                    publish.request_id
                }
                other => panic!("PUBLISH_NAMESPACE として受理されること: {other:?}"),
            };
            peer.send_request_ok(request_id)
                .await
                .expect("REQUEST_OK を返せること");
            request_id
        };
        let (result, request_id) = tokio::join!(
            client.publish_namespace(namespace, MessageParameters::new()),
            peer_task
        );
        assert_eq!(
            result.expect("PUBLISH_NAMESPACE が成立すること"),
            request_id
        );
    })
    .await;
}

/// 要求ごとに指定した認可トークンだけを制御メッセージへ載せ、URL 由来の cat_tokens を
/// 自動付与しないこと
#[tokio::test(flavor = "multi_thread")]
async fn explicit_auth_tokens_override_url_cat_tokens() {
    fn authorization_tokens(parameters: &MessageParameters) -> Vec<AuthorizationToken> {
        parameters
            .authorization_tokens()
            .into_iter()
            .cloned()
            .collect()
    }

    run_with_timeout(async {
        let url_tokens = vec![vec![0xaa, 0xbb]];
        let explicit_tokens = vec![AuthorizationToken::cat_use_value(&[0xcc, 0xdd])];
        let (mut peer, mut client) = connect_pair_with_tokens(&url_tokens).await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");

        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("明示トークン付き SUBSCRIBE を受理できること");
            let ControlMessage::Subscribe(subscribe) = message else {
                panic!("SUBSCRIBE として受理されること: {message:?}");
            };
            assert_eq!(
                authorization_tokens(&subscribe.parameters),
                vec![AuthorizationToken::cat_use_value(&[0xcc, 0xdd])],
                "明示したトークンだけを SUBSCRIBE に載せること"
            );
            let mut ok_parameters = MessageParameters::new();
            ok_parameters.set_largest_object(0, 0);
            peer.send_subscribe_ok(
                subscribe.request_id,
                7,
                ok_parameters,
                TrackProperties::new(),
            )
            .await
            .expect("SUBSCRIBE_OK を返せること");
            peer.note_published_object(subscribe.request_id, 0, 0)
                .expect("FETCH の前提になる publish 済み Location を記録できること");

            let message = peer
                .recv_request_stream_message(subscribe.request_id)
                .await
                .expect("明示トークン付き REQUEST_UPDATE を読めること");
            let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = message else {
                panic!("REQUEST_UPDATE が届くこと: {message:?}");
            };
            assert_eq!(
                authorization_tokens(&update.parameters),
                vec![AuthorizationToken::cat_use_value(&[0xcc, 0xdd])],
                "明示したトークンだけを REQUEST_UPDATE に載せること"
            );

            let message = peer
                .recv_request_start()
                .await
                .expect("明示トークン付き FETCH を受理できること");
            let ControlMessage::Fetch(fetch) = message else {
                panic!("FETCH として受理されること: {message:?}");
            };
            assert_eq!(
                authorization_tokens(&fetch.parameters),
                vec![AuthorizationToken::cat_use_value(&[0xcc, 0xdd])],
                "明示したトークンだけを FETCH に載せること"
            );

            let message = peer
                .recv_request_start()
                .await
                .expect("空トークンの SUBSCRIBE を受理できること");
            let ControlMessage::Subscribe(empty) = message else {
                panic!("SUBSCRIBE として受理されること: {message:?}");
            };
            assert!(
                authorization_tokens(&empty.parameters).is_empty(),
                "空のトークン集合では URL の cat_tokens も載せないこと"
            );
            peer.send_subscribe_ok(
                empty.request_id,
                8,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .await
            .expect("SUBSCRIBE_OK を返せること");

            let message = peer
                .recv_request_start()
                .await
                .expect("既存 API の SUBSCRIBE を受理できること");
            let ControlMessage::Subscribe(url) = message else {
                panic!("SUBSCRIBE として受理されること: {message:?}");
            };
            assert_eq!(
                authorization_tokens(&url.parameters),
                vec![AuthorizationToken::cat_use_value(&[0xaa, 0xbb])],
                "既存 API は URL の cat_tokens を使うこと"
            );
            peer.send_subscribe_ok(
                url.request_id,
                9,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .await
            .expect("SUBSCRIBE_OK を返せること");
        };

        let client_task = async {
            let subscribe = client
                .subscribe_track_with_parameters_and_auth_tokens(
                    namespace.clone(),
                    b"video".to_vec(),
                    MessageParameters::new(),
                    &explicit_tokens,
                )
                .await
                .expect("明示トークン付き SUBSCRIBE が成立すること");
            client
                .send_request_update_with_parameters_and_auth_tokens(
                    subscribe.request_id,
                    MessageParameters::new(),
                    &explicit_tokens,
                )
                .await
                .expect("明示トークン付き REQUEST_UPDATE を送れること");
            client
                .fetch_with_parameters_and_auth_tokens(
                    namespace.clone(),
                    b"video".to_vec(),
                    shiguredo_moqt::message_parameter::fetch_range_parameters(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                    ),
                    &explicit_tokens,
                )
                .await
                .expect("明示トークン付き FETCH を送れること");
            client
                .subscribe_track_with_parameters_and_auth_tokens(
                    namespace.clone(),
                    b"audio".to_vec(),
                    MessageParameters::new(),
                    &[],
                )
                .await
                .expect("空トークンの SUBSCRIBE が成立すること");
            client
                .subscribe_track_with_parameters(
                    namespace,
                    b"video".to_vec(),
                    MessageParameters::new(),
                )
                .await
                .expect("既存 API の SUBSCRIBE が成立すること");
        };

        tokio::join!(client_task, peer_task);
    })
    .await;
}

/// peer が parity 違反の request を先頭に送るとセッションが終了する
///
/// 本実装が扱う 4 種類の request でも Session がエラーを返す場合は、終了コード付きで
/// セッションを閉じることを確かめる (draft-ietf-moq-transport-23 §6.4.2.1 (Request ID))。
#[tokio::test(flavor = "multi_thread")]
async fn request_start_message_with_invalid_parity_closes_session() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // server 役の peer が client の parity (偶数) を使うと §6.4.2.1 違反になる
        let message = ControlMessage::Subscribe(Subscribe {
            request_id: 0,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("名前空間を作れること"),
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        });
        peer.send_request_start(message)
            .await
            .expect("request stream を開けること");

        let event = client.next_event().await.expect("イベントを取得できること");
        match event {
            Some(ClientEvent::Session(SessionEvent::CloseSession(error))) => {
                assert_eq!(
                    error.code, SESSION_INVALID_REQUEST_ID,
                    "INVALID_REQUEST_ID で閉じること"
                );
            }
            other => panic!("CloseSession が届くこと: {other:?}"),
        }
    })
    .await;
}

/// 生の Setup Options を載せた SETUP を control stream の先頭に書くバイト列
///
/// `ControlMessage::Setup` は `SetupOptions` の型付き API しか受け付けないため、型では
/// 表現できない不正な Setup Options は、SETUP メッセージの Type (0x2F00、control stream の
/// stream type を兼ねる) + vi64 長 + body を生バイト列で書き出す。body は
/// draft-ietf-moq-transport-23 §9.1 (SETUP) の「カウントプレフィックスなしのデルタ
/// エンコードされた KVP」である。
fn setup_head(body: Vec<u8>) -> Vec<u8> {
    let mut buf = Vec::new();
    // SETUP メッセージの Type (制御ストリームの stream type を兼ねる)
    shiguredo_moqt::varint::encode(shiguredo_moqt::stream::SETUP_STREAM_TYPE, &mut buf);
    shiguredo_moqt::varint::encode(body.len() as u64, &mut buf);
    buf.extend_from_slice(&body);
    buf
}

/// peer と client を接続し、client の SETUP 交換を開始した状態にする
///
/// [`connect_pair`] と違い peer 側の SETUP 送信はテストが決める。client の establish は
/// 相手の SETUP を待つため、タスクとして起動して返す。
async fn connect_handshake() -> (TestPeer, tokio::task::JoinHandle<Result<MoqtClient>>) {
    let (peer, establish) = connect_handshake_with_acceptor().await;
    let establish = tokio::spawn(async move {
        establish
            .await
            .expect("establish タスクが終了すること")
            .map(|(client, _acceptor)| client)
    });
    (peer, establish)
}

/// peer と client を接続し、client の SETUP 交換と acceptor の取得を開始した状態にする
///
/// 制御ストリームより先にデータストリームを送り、SETUP 後の acceptor から保持した
/// ストリームを取り出すテストが使う。
async fn connect_handshake_with_acceptor() -> (
    TestPeer,
    tokio::task::JoinHandle<Result<(MoqtClient, crate::transport::StreamAcceptor)>>,
) {
    let mut server = TestPeerServer::start()
        .await
        .expect("サーバーを起動できること");
    let addr = server.local_addr();

    // 接続と受理は並行に進める。tobi-quic のサーバーは `accept()` の poll で
    // ハンドシェイクを進めるため、client の `connect()` を先に待つと停止する
    let multipath = crate::multipath::MultipathOptions::default();
    let (connection, peer) = tokio::join!(
        crate::quic::connect(addr, "localhost", None, true, &multipath),
        server.accept(),
    );
    let (connection, stop_sending_rx) = connection.expect("接続できること");
    let peer = peer.expect("接続を受理できること");

    let task_monitor = tokio_metrics::TaskMonitor::new();
    let establish = tokio::spawn(async move {
        MoqtClient::establish_quic(
            connection,
            stop_sending_rx,
            "/",
            "localhost",
            "test-peer",
            &[],
            None,
            &task_monitor,
        )
        .await
    });
    (peer, establish)
}

/// 受信ストリームを終端まで読み、バイト列を返す
async fn recv_stream_bytes(stream: &mut crate::transport::RecvStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        match stream
            .receive_chunk()
            .await
            .expect("受信ストリームを読めること")
        {
            crate::transport::RecvChunk::Data(data) => bytes.extend_from_slice(&data),
            crate::transport::RecvChunk::End(_) => return bytes,
        }
    }
}

/// 制御ストリームより先に到着した既知のデータストリームを保持し、SETUP 後に処理する
///
/// FETCH_HEADER と SUBGROUP を制御ストリームより先に送り、型 varint と後続バイトが
/// 同じ書き込みで届いても欠落しないこと、PADDING は保持せず STOP_SENDING すること、
/// 保持したストリームが到着順に返ることを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn data_streams_before_control_stream_are_buffered_until_setup() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake_with_acceptor().await;

        // PADDING ストリームは保持せず STOP_SENDING される
        let mut padding = peer
            .open_uni_send_stream()
            .await
            .expect("PADDING ストリームを開けること");
        let padding_stream_id = padding.stream_id();
        let mut padding_bytes = Vec::new();
        shiguredo_moqt::varint::encode(
            shiguredo_moqt::stream::PADDING_STREAM_TYPE,
            &mut padding_bytes,
        );
        padding_bytes.push(0);
        padding
            .send(padding_bytes)
            .await
            .expect("PADDING データを送れること");

        // FETCH_HEADER は型 varint と Request ID 以降を同じ書き込みで送る
        let mut fetch_stream = peer
            .open_uni_send_stream()
            .await
            .expect("FETCH_HEADER ストリームを開けること");
        let mut fetch_bytes = Vec::new();
        shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut fetch_bytes);
        fetch_bytes.extend_from_slice(&[0x01, 0xAA, 0xBB]);
        fetch_stream
            .send(fetch_bytes.clone())
            .await
            .expect("FETCH_HEADER の先頭を送れること");
        fetch_stream
            .finish()
            .await
            .expect("FETCH_HEADER ストリームを終端できること");

        // SUBGROUP は型 varint とヘッダの後続バイトを同じ書き込みで送る
        let mut subgroup_stream = peer
            .open_uni_send_stream()
            .await
            .expect("SUBGROUP ストリームを開けること");
        let mut subgroup_bytes = Vec::new();
        shiguredo_moqt::varint::encode(0x10, &mut subgroup_bytes);
        subgroup_bytes.extend_from_slice(b"subgroup-body");
        subgroup_stream
            .send(subgroup_bytes.clone())
            .await
            .expect("SUBGROUP の先頭を送れること");
        subgroup_stream
            .finish()
            .await
            .expect("SUBGROUP ストリームを終端できること");

        // データストリームを送った後に制御ストリームを開いて SETUP を交換する
        peer.establish().await.expect("SETUP を交換できること");
        let (_client, mut acceptor) = establish
            .await
            .expect("establish タスクが終了すること")
            .expect("client を確立できること");

        assert_eq!(
            peer.recv_stop_sending(padding_stream_id).await,
            shiguredo_moqt::error::STREAM_CANCELLED,
            "PADDING は STREAM_CANCELLED で cancel されること"
        );
        drop(padding);

        // 保持したストリームは到着順に返り、型 varint より後ろのバイトも欠落しない
        let mut fetch = acceptor
            .accept_recv_stream()
            .await
            .expect("FETCH_HEADER ストリームを受理できること")
            .expect("FETCH_HEADER ストリームが保持されていること");
        assert_eq!(
            recv_stream_bytes(&mut fetch).await,
            fetch_bytes,
            "FETCH_HEADER の型と後続バイトが欠落しないこと"
        );
        let mut subgroup = acceptor
            .accept_recv_stream()
            .await
            .expect("SUBGROUP ストリームを受理できること")
            .expect("SUBGROUP ストリームが保持されていること");
        assert_eq!(
            recv_stream_bytes(&mut subgroup).await,
            subgroup_bytes,
            "SUBGROUP の型と後続バイトが欠落しないこと"
        );
    })
    .await;
}

/// 保持したデータストリームの後に未知のストリーム型が到着しても INVALID_STREAM_HEADER で閉じる
///
/// 制御ストリーム前に既知のデータストリームを受理していても、未知の型は
/// §6.4.1 に従ってセッションを閉じる。
#[tokio::test(flavor = "multi_thread")]
async fn unknown_stream_after_known_data_stream_closes_with_invalid_stream_header() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        let mut known = peer
            .open_uni_send_stream()
            .await
            .expect("既知のデータストリームを開けること");
        let mut known_bytes = Vec::new();
        shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut known_bytes);
        known_bytes.push(0x01);
        known
            .send(known_bytes)
            .await
            .expect("既知のデータストリームを送れること");

        let mut unknown = peer
            .open_uni_send_stream()
            .await
            .expect("未知のストリームを開けること");
        let mut unknown_bytes = Vec::new();
        shiguredo_moqt::varint::encode(0x2F01, &mut unknown_bytes);
        unknown
            .send(unknown_bytes)
            .await
            .expect("未知のストリーム型を送れること");

        establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("未知のストリーム型で確立が失敗すること");
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_INVALID_STREAM_HEADER,
            "未知のストリーム型は INVALID_STREAM_HEADER (0x200) であること"
        );
    })
    .await;
}

/// 初回 SETUP のトークン構造の decode 失敗で MALFORMED_AUTH_TOKEN を送ること
///
/// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) は Token 構造を
/// decode できない場合に MALFORMED_AUTH_TOKEN で閉じることを MUST で要求する。
/// AUTHORIZATION_TOKEN (0x03) の値に未知の Alias Type (0x04) を置くと
/// `AuthorizationToken::decode` が `MalformedAuthToken` を返す。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_unknown_token_alias_closes_with_malformed_auth_token() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // Setup Options: option type 0x03 (delta 3)、値長 1、値 = 未知の Alias Type (0x04)
        peer.send_control_stream_head(setup_head(vec![0x03, 0x01, 0x04]))
            .await
            .expect("control stream を書けること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("SETUP の decode 失敗で確立が失敗すること");
        assert!(
            matches!(error, TransportError::Moqt(_)),
            "decode 失敗として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_MALFORMED_AUTH_TOKEN,
            "トークン構造の不正は MALFORMED_AUTH_TOKEN (0x16) であること"
        );
    })
    .await;
}

/// 初回 SETUP の Setup Options で KVP の宣言長が残りを超えると
/// MALFORMED_KEY_VALUE を送ること
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): "If a receiver understands a
/// Type, and the following Value or Length/Value does not match the serialization defined by
/// that Type, the receiver MUST close the session with error code
/// MALFORMED_KEY_VALUE." Type を理解している (option type 0x03) が、宣言長 10 に対して
/// 値が 3 バイトしかない。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_kvp_length_exceeding_options_closes_with_key_value_formatting_error() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // Setup Options: option type 0x03 (delta 3)、値長 10、値は 3 バイトしかない
        peer.send_control_stream_head(setup_head(vec![0x03, 0x0A, 0x01, 0x02, 0x03]))
            .await
            .expect("control stream を書けること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("SETUP の decode 失敗で確立が失敗すること");
        assert!(
            matches!(error, TransportError::Moqt(_)),
            "decode 失敗として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_MALFORMED_KEY_VALUE,
            "KVP の宣言長超過は MALFORMED_KEY_VALUE (0x6) であること"
        );
    })
    .await;
}

/// 初回 SETUP のトークン重複で MALFORMED_AUTH_TOKEN を送ること
///
/// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) は Authorization Token の
/// 繰り返しを "(Token Type, Token Value) が alias 解決後に一意である限り" 許し、整形式だが
/// 不正な Token を "MUST reject that message with an MALFORMED_AUTH_TOKEN error" とする。
/// SETUP は Request ID を持たずメッセージ単位の reject ができないため、§12.2
/// (Session Termination Codes) の MALFORMED_AUTH_TOKEN (0x16) でセッションを閉じる。
/// `SetupOptions::encode` は重複を拒否するため、生の Setup Options で 2 つ目を書く。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_duplicate_tokens_closes_with_malformed_auth_token() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // REGISTER (0x01) の AUTHORIZATION_TOKEN を 2 つ書き、(Token Type, Token Value) を
        // 重複させる (alias だけが異なる)。§12.2 の MALFORMED_AUTH_TOKEN は
        // "registration 中の不正な直列化" を指すため、REGISTER で組む
        let token_a: Vec<u8> = [&[0x01, 0x01, 0x00][..], b"test"].concat();
        let token_b: Vec<u8> = [&[0x01, 0x02, 0x00][..], b"test"].concat();
        let mut body = vec![0x03, token_a.len() as u8];
        body.extend_from_slice(&token_a);
        // 2 つ目は option type のデルタ 0
        body.push(0x00);
        body.push(token_b.len() as u8);
        body.extend_from_slice(&token_b);
        peer.send_control_stream_head(setup_head(body))
            .await
            .expect("control stream を書けること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("SETUP の decode 失敗で確立が失敗すること");
        assert!(
            matches!(
                error,
                TransportError::Moqt(shiguredo_moqt::error::MessageError::MalformedAuthToken(_))
            ),
            "トークン重複として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_MALFORMED_AUTH_TOKEN,
            "トークン重複は MALFORMED_AUTH_TOKEN (0x16) であること"
        );
    })
    .await;
}

/// server 役の SETUP が PATH を持つと INVALID_PATH を送ること
///
/// draft-ietf-moq-transport-23 §9.1.2 (PATH) は server が PATH を送ることを MUST NOT と
/// する。session 層の検証失敗であるため、`Session` が積んだ終了コードを送る。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_path_from_server_closes_with_invalid_path() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        let mut options = SetupOptions::new();
        options.push(SetupOption {
            option_type: shiguredo_moqt::parameter::SETUP_OPTION_PATH,
            value: SetupOptionValue::Bytes(b"/evil".to_vec()),
        });
        peer.send_setup(&options).await.expect("SETUP を送れること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("session 層の検証失敗で確立が失敗すること");
        assert!(
            matches!(error, TransportError::Internal(_)),
            "session 層の失敗として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_INVALID_PATH,
            "server の PATH は INVALID_PATH (0x8) であること"
        );
    })
    .await;
}

/// peer の MAX_CONTROL_MESSAGE_SIZE が 65535 以上なら SETUP 交換が成立すること
///
/// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE): 値は varint で、
/// 65535 以上でなければならない。wire 上の Setup Option を client が decode して受理し、
/// ハンドシェイクを完了することを通しで固定する。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_max_control_message_size_establishes() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        let mut options = SetupOptions::new();
        options.push(SetupOption {
            option_type: shiguredo_moqt::parameter::SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE,
            value: SetupOptionValue::VarInt(1_000_000),
        });
        peer.send_setup(&options).await.expect("SETUP を送れること");

        let _client = establish
            .await
            .expect("establish タスクが終了すること")
            .expect("MAX_CONTROL_MESSAGE_SIZE を持つ SETUP で確立できること");
    })
    .await;
}

/// peer の MAX_CONTROL_MESSAGE_SIZE が 65535 未満なら INVALID_FIELD を送ること
///
/// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE) は 65535 以上を MUST と
/// する。値が許容範囲外の制御メッセージフィールドに該当するため、§12.2 (Session
/// Termination Codes) の INVALID_FIELD (0x301) で閉じる。`SetupOptions::encode` は
/// 最小値を検証するため、生の Setup Options を書いて再現する。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_small_max_control_message_size_closes_with_invalid_field() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // delta type = 0x09、Length = 3、値 = 65534 (最小値の 1 バイト下)
        let mut body = vec![shiguredo_moqt::parameter::SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE as u8];
        body.push(0x03); // 65534 の vi64 は 3 バイト
        shiguredo_moqt::varint::encode(65_534, &mut body);
        peer.send_control_stream_head(setup_head(body))
            .await
            .expect("control stream を書けること");

        establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("最小値未満の MAX_CONTROL_MESSAGE_SIZE で確立が失敗すること");
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_INVALID_FIELD,
            "最小値未満は INVALID_FIELD (0x301) であること"
        );
    })
    .await;
}

/// 受信上限を超える制御メッセージの宣言は、本文を待たず FIELD_LENGTH_EXCEEDED になること
///
/// draft-ietf-moq-transport-23 §9 (Control Messages): 自側の MAX_CONTROL_MESSAGE_SIZE を
/// 超える Length の宣言は FIELD_LENGTH_EXCEEDED で閉じる (MUST)。client は既定値 65535 を
/// 受信上限に使うため、65536 を宣言した SETUP のヘッダだけを送り、本文を送らなくても
/// セッションが閉じることを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn oversized_control_message_declaration_closes_with_field_length_exceeded() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // SETUP の Type (stream type を兼ねる) と Length のみを書く
        let mut head = Vec::new();
        shiguredo_moqt::varint::encode(shiguredo_moqt::stream::SETUP_STREAM_TYPE, &mut head);
        shiguredo_moqt::varint::encode(65_536, &mut head);
        peer.send_control_stream_head(head)
            .await
            .expect("control stream を書けること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("上限超過の宣言で確立が失敗すること");
        assert!(
            matches!(
                error,
                TransportError::Moqt(shiguredo_moqt::error::MessageError::FieldLengthExceeded(_))
            ),
            "FieldLengthExceeded として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_FIELD_LENGTH_EXCEEDED,
            "上限超過は FIELD_LENGTH_EXCEEDED (0x401) であること"
        );
    })
    .await;
}

/// control stream の stream type が不一致だと INVALID_STREAM_HEADER を送ること
///
/// draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams) は control stream の先頭を
/// `SETUP_STREAM_TYPE` (0x2F00) に限り、未知の stream type の受信でセッションを閉じる。
/// 終了コードは §12.2 (Session Termination Codes) の INVALID_STREAM_HEADER (0x200) である。
#[tokio::test(flavor = "multi_thread")]
async fn control_stream_with_wrong_stream_type_closes_with_invalid_stream_header() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // 誤った先頭 varint (control stream は SETUP の Type である 0x2F00)
        let mut head = Vec::new();
        shiguredo_moqt::varint::encode(0x2F01, &mut head);
        peer.send_control_stream_head(head)
            .await
            .expect("control stream を書けること");

        establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("stream type の不一致で確立が失敗すること");
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_INVALID_STREAM_HEADER,
            "stream type の不一致は INVALID_STREAM_HEADER (0x200) であること"
        );
    })
    .await;
}

/// SETUP の前に control stream が終端すると CLOSED_CONTROL_STREAM を送ること
///
/// draft-ietf-moq-transport-23 §6.3 (Session initialization) は control stream を
/// セッション中に閉じることを禁じる。
#[tokio::test(flavor = "multi_thread")]
async fn control_stream_finished_before_setup_closes_with_closed_control_stream() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // 何も書かずに control stream を終端する (client は先頭 varint を peek できない)
        peer.send_control_stream_head(Vec::new())
            .await
            .expect("control stream を開けること");
        peer.finish_control_stream()
            .await
            .expect("control stream を終端できること");

        establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("SETUP 前の終端で確立が失敗すること");
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_CLOSED_CONTROL_STREAM,
            "SETUP 前の終端は CLOSED_CONTROL_STREAM (0x306) であること"
        );
    })
    .await;
}

/// 初回 SETUP の decode 失敗で写像が ROLE_VIOLATION を選ぶこと
///
/// draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN) は SETUP の Token に DELETE /
/// USE_ALIAS を許さず、受信側は ROLE_VIOLATION でセッションを閉じる (原文の MUST は
/// server が受信する場合について述べているが、library は役割によらず同じ検証をする)。
/// SETUP の decode 失敗なので写像 (`session_error_code`) を通り、
/// §12.2 (Session Termination Codes) の ROLE_VIOLATION (0x304) で閉じる。
#[tokio::test(flavor = "multi_thread")]
async fn initial_setup_with_delete_token_closes_with_role_violation() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // Setup Options: option type 0x03 (delta 3)、値長 2、値 = DELETE (0x00) + alias 1
        peer.send_control_stream_head(setup_head(vec![0x03, 0x02, 0x00, 0x01]))
            .await
            .expect("control stream を書けること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("SETUP の decode 失敗で確立が失敗すること");
        assert!(
            matches!(error, TransportError::Moqt(_)),
            "decode 失敗として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_ROLE_VIOLATION,
            "DELETE トークンは ROLE_VIOLATION (0x304) であること"
        );
    })
    .await;
}

/// SETUP の Type だけを書いて control stream を終端すると CLOSED_CONTROL_STREAM を送ること
///
/// SETUP の Type (0x2F00) は control stream の stream type を兼ねるため、先頭 varint は
/// 正当だが SETUP の Length と本文を送らずに終端する場合であり、`finish_handshake` の
/// 「control stream closed before SETUP」経路を通る (先頭 varint を読む前に終端する
/// [`control_stream_finished_before_setup_closes_with_closed_control_stream`] とは別の経路)。
/// draft-ietf-moq-transport-23 §6.3 (Session initialization) は control stream を
/// セッション中に閉じることを禁じ、§12.2 (Session Termination Codes) の
/// CLOSED_CONTROL_STREAM (0x306) で閉じる。
#[tokio::test(flavor = "multi_thread")]
async fn control_stream_finished_after_stream_type_closes_with_closed_control_stream() {
    run_with_timeout(async {
        let (mut peer, establish) = connect_handshake().await;

        // 正当な SETUP の Type だけを書いて Length と本文を送らずに終端する
        let mut head = Vec::new();
        shiguredo_moqt::varint::encode(shiguredo_moqt::stream::SETUP_STREAM_TYPE, &mut head);
        peer.send_control_stream_head(head)
            .await
            .expect("control stream を書けること");
        peer.finish_control_stream()
            .await
            .expect("control stream を終端できること");

        let error = establish
            .await
            .expect("establish タスクが終了すること")
            .err()
            .expect("SETUP 前の終端で確立が失敗すること");
        assert!(
            error.to_string().contains("closed before SETUP"),
            "SETUP 前の終端として返ること: {error}"
        );
        assert_eq!(
            peer.recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            SESSION_CLOSED_CONTROL_STREAM,
            "SETUP 前の終端は CLOSED_CONTROL_STREAM (0x306) であること"
        );
    })
    .await;
}
/// 共通の接続経路で確立した session で PUBLISH と SUBSCRIBE が成立すること
///
/// GOAWAY の移行先もこの経路 ([`crate::connect`]) で接続するため、経路そのものが
/// 動くことを固定する。PUBLISH は PUBLISH_OK、SUBSCRIBE は track alias を運ぶ
/// SUBSCRIBE_OK で解決する。
#[tokio::test(flavor = "multi_thread")]
async fn shared_connect_path_establishes_publish_and_subscribe() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("サーバーを起動できること");
        let addr = server.local_addr();
        let url = shiguredo_moqt::moqt_uri::parse_url(&format!("moqt://{addr}/"))
            .expect("URL をパースできること");

        let task_monitor = tokio_metrics::TaskMonitor::new();
        let connect_url = url.clone();
        let connect_monitor = task_monitor.clone();
        let connect = tokio::spawn(async move {
            crate::connect(
                &crate::ConnectParams {
                    url: &connect_url,
                    transport: crate::Transport::Quic,
                    cert: None,
                    // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                    insecure: true,
                    impl_name: "test-peer",
                    max_filter_ranges: None,
                    receive_datagrams: false,
                    // QMux 経路は使わない (QUIC 直接接続の試験基盤)
                    datagram_max_size: None,
                    multipath: crate::multipath::MultipathOptions::default(),
                    happy_eyeballs: happy_eyeballs::Config::default(),
                },
                &connect_monitor,
            )
            .await
        });

        let mut peer = server.accept().await.expect("接続を受理できること");
        peer.establish().await.expect("SETUP を交換できること");
        let (client, _acceptor) = connect
            .await
            .expect("接続タスクが終了すること")
            .expect("共通の接続経路で接続できること");

        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let subscribe_namespace = namespace.clone();
        // PUBLISH と SUBSCRIBE は peer の応答と並行して進める
        let client_task = tokio::spawn(async move {
            let mut client = client;
            let publish_request_id = client
                .publish_track(namespace, b"video".to_vec(), 7, TrackProperties::new())
                .await?;
            let subscribe = client
                .subscribe_track(subscribe_namespace, b"video".to_vec())
                .await?;
            Ok::<_, TransportError>((publish_request_id, subscribe))
        });

        let publish = peer
            .recv_request_start()
            .await
            .expect("PUBLISH を受理できること");
        let publish_request_id = match publish {
            ControlMessage::Publish(publish) => publish.request_id,
            other => panic!("PUBLISH として受理されること: {other:?}"),
        };
        peer.send_request_ok(publish_request_id)
            .await
            .expect("PUBLISH_OK を返せること");

        let subscribe = peer
            .recv_request_start()
            .await
            .expect("SUBSCRIBE を受理できること");
        let subscribe_request_id = match subscribe {
            ControlMessage::Subscribe(subscribe) => subscribe.request_id,
            other => panic!("SUBSCRIBE として受理されること: {other:?}"),
        };
        // peer が決める track alias で SUBSCRIBE_OK を返す
        peer.send_subscribe_ok(
            subscribe_request_id,
            11,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .await
        .expect("SUBSCRIBE_OK を返せること");

        let (published, subscribed) = client_task
            .await
            .expect("client タスクが終了すること")
            .expect("PUBLISH と SUBSCRIBE が成立すること");
        assert_eq!(
            published, publish_request_id,
            "PUBLISH の Request ID が一致すること"
        );
        assert_eq!(
            subscribed.request_id, subscribe_request_id,
            "SUBSCRIBE の Request ID が一致すること"
        );
        assert_eq!(subscribed.track_alias, 11, "track alias が一致すること");
    })
    .await;
}
/// 移行先の New Session URI から決めた URL へ共通の接続経路で接続し、PUBLISH が成立すること
///
/// GOAWAY の New Session URI を [`crate::migration_target`] で解釈した結果を、そのまま
/// [`crate::connect`] に渡せることを固定する。実際の移行では example がこの 2 つを順に呼ぶ。
#[tokio::test(flavor = "multi_thread")]
async fn migration_target_url_is_connectable() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("サーバーを起動できること");
        let addr = server.local_addr();

        // GOAWAY が運ぶ New Session URI と同じ形の URI から移行先を決める
        let current = shiguredo_moqt::moqt_uri::parse_url("moqt://relay.example:443/live")
            .expect("現在の URL をパースできること");
        let uri = format!("moqt://{addr}/live");
        let target = crate::migration_target(uri.as_bytes(), None, &current)
            .expect("判断に失敗しないこと")
            .expect("移行先があること");

        let task_monitor = tokio_metrics::TaskMonitor::new();
        let connect_monitor = task_monitor.clone();
        let connect = tokio::spawn(async move {
            crate::connect(
                &crate::ConnectParams {
                    url: &target.url,
                    transport: crate::Transport::Quic,
                    cert: None,
                    // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                    insecure: true,
                    impl_name: "test-peer",
                    max_filter_ranges: None,
                    receive_datagrams: false,
                    // QMux 経路は使わない (QUIC 直接接続の試験基盤)
                    datagram_max_size: None,
                    multipath: crate::multipath::MultipathOptions::default(),
                    happy_eyeballs: happy_eyeballs::Config::default(),
                },
                &connect_monitor,
            )
            .await
        });

        let mut peer = server.accept().await.expect("接続を受理できること");
        peer.establish().await.expect("SETUP を交換できること");
        let (mut client, _acceptor) = connect
            .await
            .expect("接続タスクが終了すること")
            .expect("移行先へ接続できること");

        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let publish_task = tokio::spawn(async move {
            client
                .publish_track(namespace, b"video".to_vec(), 3, TrackProperties::new())
                .await
        });
        let publish = peer
            .recv_request_start()
            .await
            .expect("PUBLISH を受理できること");
        let publish_request_id = match publish {
            ControlMessage::Publish(publish) => publish.request_id,
            other => panic!("PUBLISH として受理されること: {other:?}"),
        };
        peer.send_request_ok(publish_request_id)
            .await
            .expect("PUBLISH_OK を返せること");
        assert_eq!(
            publish_task
                .await
                .expect("タスクが終了すること")
                .expect("PUBLISH が成立すること"),
            publish_request_id,
            "移行先の session で PUBLISH が成立すること"
        );
    })
    .await;
}
/// GOAWAY の New Session URI へ移行する流れを、実 relay なしで固定する
///
/// example が実装する手順 (GOAWAY 受信 → [`crate::migration_target`] で移行先を決定 →
/// [`crate::connect`] で新 session を確立 → 購読を張り直す → 旧 session を `close(0, "")`)
/// を、同じ API を同じ順に呼んで通す。旧 session が NO_ERROR で閉じられることも確認する。
#[tokio::test(flavor = "multi_thread")]
async fn goaway_migration_switches_to_the_new_session() {
    run_with_timeout(async {
        let task_monitor = tokio_metrics::TaskMonitor::new();

        // 移行元 (server A) へ接続する
        let mut server_a = TestPeerServer::start()
            .await
            .expect("サーバーを起動できること");
        let addr_a = server_a.local_addr();
        let url_a = shiguredo_moqt::moqt_uri::parse_url(&format!("moqt://{addr_a}/"))
            .expect("移行元の URL をパースできること");
        let connect_url = url_a.clone();
        let connect_monitor = task_monitor.clone();
        let connect_a = tokio::spawn(async move {
            crate::connect(
                &crate::ConnectParams {
                    url: &connect_url,
                    transport: crate::Transport::Quic,
                    cert: None,
                    // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                    insecure: true,
                    impl_name: "test-peer",
                    max_filter_ranges: None,
                    receive_datagrams: false,
                    // QMux 経路は使わない (QUIC 直接接続の試験基盤)
                    datagram_max_size: None,
                    multipath: crate::multipath::MultipathOptions::default(),
                    happy_eyeballs: happy_eyeballs::Config::default(),
                },
                &connect_monitor,
            )
            .await
        });
        let mut peer_a = server_a.accept().await.expect("接続を受理できること");
        peer_a.establish().await.expect("SETUP を交換できること");
        let (mut client, _acceptor) = connect_a
            .await
            .expect("接続タスクが終了すること")
            .expect("移行元へ接続できること");

        // 移行元で購読を確立する
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        // 購読の送信と peer の応答は並行して進める (client は移行の判定でも使うため
        // タスクへ move せず、join で同時に進める)
        let subscribe_namespace = namespace.clone();
        let (subscribed, _request_id) = tokio::join!(
            client.subscribe_track(subscribe_namespace, b"video".to_vec()),
            async {
                let message = peer_a
                    .recv_request_start()
                    .await
                    .expect("SUBSCRIBE を受理できること");
                let request_id = match message {
                    ControlMessage::Subscribe(subscribe) => subscribe.request_id,
                    other => panic!("SUBSCRIBE として受理されること: {other:?}"),
                };
                peer_a
                    .send_subscribe_ok(
                        request_id,
                        5,
                        MessageParameters::new(),
                        TrackProperties::new(),
                    )
                    .await
                    .expect("SUBSCRIBE_OK を返せること");
                request_id
            }
        );
        let subscribed = subscribed.expect("移行元で購読が成立すること");
        assert_eq!(subscribed.track_alias, 5, "移行元の alias が一致すること");

        // 移行先 (server B) の URI を載せた GOAWAY を server A から送る
        let mut server_b = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let addr_b = server_b.local_addr();
        let migration_uri = format!("moqt://{addr_b}/");
        peer_a
            .send_goaway(migration_uri.clone().into_bytes(), 0)
            .await
            .expect("GOAWAY を送れること");

        // client が GOAWAY を受信し、移行先を決める
        let event = client.next_event().await.expect("イベントを取得できること");
        let (new_session_uri, on_request_stream) = match event {
            Some(ClientEvent::Session(SessionEvent::GoawayReceived {
                new_session_uri,
                on_request_stream,
                ..
            })) => (new_session_uri, on_request_stream),
            other => panic!("GOAWAY として受理されること: {other:?}"),
        };
        assert!(
            on_request_stream.is_none(),
            "control stream の GOAWAY であること"
        );
        let target = crate::migration_target(&new_session_uri, on_request_stream, &url_a)
            .expect("移行先を決められること")
            .expect("移行先があること");
        assert_eq!(target.scope, crate::MigrationScope::Session);
        assert_eq!(
            target.url.authority,
            format!("127.0.0.1:{}", addr_b.port()),
            "GOAWAY の URI が移行先になること"
        );
        let target = target.url;

        // 移行先へ接続して購読を張り直す。実際の example は期限付きの再試行経路で
        // 接続するため、テストでも同じ connect_with_retry を使う
        let target_monitor = task_monitor.clone();
        let deadline = crate::MigrationDeadline::after_goaway(Instant::now(), 5000);
        let connect_b = tokio::spawn(async move {
            crate::connect_with_retry(
                &crate::ConnectParams {
                    url: &target,
                    transport: crate::Transport::Quic,
                    cert: None,
                    // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                    insecure: true,
                    impl_name: "test-peer",
                    max_filter_ranges: None,
                    receive_datagrams: false,
                    // QMux 経路は使わない (QUIC 直接接続の試験基盤)
                    datagram_max_size: None,
                    multipath: crate::multipath::MultipathOptions::default(),
                    happy_eyeballs: happy_eyeballs::Config::default(),
                },
                deadline,
                crate::RetryPolicy::default(),
                &target_monitor,
            )
            .await
        });
        let mut peer_b = server_b.accept().await.expect("移行先で受理できること");
        peer_b
            .establish()
            .await
            .expect("移行先で SETUP を交換できること");
        let (mut migrated, _acceptor) = connect_b
            .await
            .expect("接続タスクが終了すること")
            .expect("移行先へ接続できること");
        let resubscribe =
            tokio::spawn(
                async move { migrated.subscribe_track(namespace, b"video".to_vec()).await },
            );
        let message = peer_b
            .recv_request_start()
            .await
            .expect("移行先で SUBSCRIBE を受理できること");
        let request_id = match message {
            ControlMessage::Subscribe(subscribe) => subscribe.request_id,
            other => panic!("SUBSCRIBE として受理されること: {other:?}"),
        };
        peer_b
            .send_subscribe_ok(
                request_id,
                9,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .await
            .expect("移行先で SUBSCRIBE_OK を返せること");
        let resubscribed = resubscribe
            .await
            .expect("タスクが終了すること")
            .expect("移行先で購読が成立すること");
        assert_eq!(resubscribed.track_alias, 9, "移行先の alias が一致すること");

        // 旧 session は移行対象を終了させてから NO_ERROR で閉じる
        client.set_control_message_timeout_ms(Some(30_000));
        client
            .stop_sending(subscribed.request_id)
            .await
            .expect("旧 session の購読を終了できること");
        client
            .close(0, "")
            .await
            .expect("旧 session を閉じられること");
        assert_eq!(
            peer_a
                .recv_close_code()
                .await
                .expect("終了コードを観測できること"),
            0,
            "旧 session は NO_ERROR (0x0) で閉じられること"
        );
    })
    .await;
}
/// peer から届いた FETCH に、複数 Object と End of Unknown Range を 1 本の応答で返す
///
/// publisher 側の応答経路 (`send_fetch_ok` → `open_fetch_response` → writer) を固定する。
/// 保持した複数の Object と End of Range を 1 本の uni stream に並べて書けること、
/// peer 側の [`FetchStreamDecoder`] が同じ内容を読めることを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn fetch_response_writer_writes_objects_and_end_of_range() {
    use shiguredo_moqt::message::Fetch;
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::MessageParameters;
    use shiguredo_moqt::stream::decoder::{DecodedFetchEntry, FetchStreamDecoder};
    use shiguredo_moqt::stream::encoder::FetchObjectInput;

    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // peer (relay) が publisher へ FETCH を送る
        let request_id = peer.next_request_id().expect("Request ID を採番できること");
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id,
            track_namespace: namespace,
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        }))
        .await
        .expect("FETCH を送れること");

        // client が request として受理する
        let event = client.next_event().await.expect("イベントを取得できること");
        let delivered_request_id = match event {
            Some(ClientEvent::Request(request)) => {
                assert!(
                    matches!(request.message, ControlMessage::Fetch(_)),
                    "FETCH として受理されること"
                );
                request.request_id
            }
            other => panic!("FETCH がアプリへ届くこと: {other:?}"),
        };
        assert_eq!(
            delivered_request_id, request_id,
            "Request ID が一致すること"
        );

        // FETCH_OK を返し、保持している Object と End of Unknown Range を 1 本に書く
        client
            .send_fetch_ok(
                request_id,
                fetch_ok_parameters(Some(Location {
                    group_id: 3,
                    object_id: 1,
                })),
                TrackProperties::new(),
            )
            .await
            .expect("FETCH_OK を返せること");
        let mut writer = client
            .open_fetch_response(request_id)
            .await
            .expect("FETCH 応答 stream を開けること");
        // Properties Length = 0 を含む生バイト列 (draft-ietf-moq-transport-23 §11.1.2)
        let properties: Vec<u8> = vec![0x00];
        writer
            .write_object(
                &FetchObjectInput {
                    group_id: 1,
                    subgroup_id: 0,
                    object_id: 0,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 4,
                },
                b"abcd",
                Some(&properties),
            )
            .await
            .expect("1 件目の Object を書けること");
        // 保持していない範囲を End of Unknown Range で示す
        writer
            .write_end_of_unknown_range(Location {
                group_id: 2,
                object_id: 5,
            })
            .await
            .expect("End of Unknown Range を書けること");
        writer
            .write_object(
                &FetchObjectInput {
                    group_id: 3,
                    subgroup_id: 0,
                    object_id: 1,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 2,
                },
                b"xy",
                Some(&properties),
            )
            .await
            .expect("2 件目の Object を書けること");
        writer.finish().await.expect("応答を FIN で閉じられること");

        // peer が応答 stream を読み、FETCH_HEADER と entry を decode する
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("FETCH 応答 stream を読めること");
        let mut decoder = FetchStreamDecoder::new();
        decoder.push(&bytes);
        let header = decoder
            .try_decode_header()
            .expect("FETCH_HEADER を decode できること")
            .expect("FETCH_HEADER があること");
        assert_eq!(header.request_id, request_id, "FETCH_HEADER の Request ID");

        let mut decoded = Vec::new();
        while let Some(entry) = decoder
            .try_decode_entry()
            .expect("entry を decode できること")
        {
            let payload = match &entry {
                DecodedFetchEntry::Object(object) if object.payload_length > 0 => {
                    decoder.try_read_payload().expect("payload を読めること")
                }
                _ => Bytes::new(),
            };
            decoded.push((entry, payload));
        }
        assert_eq!(decoded.len(), 3, "Object / End of Range / Object の 3 件");
        match (&decoded[0].0, &decoded[0].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 1);
                assert_eq!(object.object_id, 0);
                assert_eq!(&payload[..], b"abcd", "1 件目の payload");
            }
            other => panic!("1 件目が Object であること: {other:?}"),
        }
        match &decoded[1].0 {
            DecodedFetchEntry::EndOfUnknownRange {
                group_id,
                object_id,
            } => {
                assert_eq!(*group_id, 2);
                assert_eq!(*object_id, 5);
            }
            other => panic!("2 件目が End of Unknown Range であること: {other:?}"),
        }
        match (&decoded[2].0, &decoded[2].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 3);
                assert_eq!(object.object_id, 1);
                assert_eq!(&payload[..], b"xy", "2 件目の payload");
            }
            other => panic!("3 件目が Object であること: {other:?}"),
        }
    })
    .await;
}

/// peer から届いた FETCH に、End of Group / End of Track を書いた応答を返す
///
/// publisher 側の writer が marker を送出できること
/// (draft-ietf-moq-transport-23 §11.4.2.2 (Prior Object Fields)) と、peer 側の
/// [`FetchStreamDecoder`] が marker の前後の Group を解決することを、実際の uni stream で
/// 固定する。marker が後続 ID フィールドを書かないため、次の entry が marker の直後から
/// 読めることも確認する。
#[tokio::test(flavor = "multi_thread")]
async fn fetch_response_writer_writes_end_of_group_and_track() {
    use shiguredo_moqt::message::Fetch;
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::MessageParameters;
    use shiguredo_moqt::stream::decoder::{DecodedFetchEntry, FetchStreamDecoder};
    use shiguredo_moqt::stream::encoder::FetchObjectInput;

    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // peer (relay) が publisher へ FETCH を送る
        let request_id = peer.next_request_id().expect("Request ID を採番できること");
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id,
            track_namespace: namespace,
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        }))
        .await
        .expect("FETCH を送れること");

        // client が request として受理する
        match client.next_event().await.expect("イベントを取得できること") {
            Some(ClientEvent::Request(request)) => assert!(
                matches!(request.message, ControlMessage::Fetch(_)),
                "FETCH として受理されること"
            ),
            other => panic!("FETCH がアプリへ届くこと: {other:?}"),
        }

        // LARGEST_OBJECT は marker が示す最終 Object に合わせる
        client
            .send_fetch_ok(
                request_id,
                fetch_ok_parameters(Some(Location {
                    group_id: 2,
                    object_id: 0,
                })),
                TrackProperties::new(),
            )
            .await
            .expect("FETCH_OK を返せること");
        let mut writer = client
            .open_fetch_response(request_id)
            .await
            .expect("FETCH 応答 stream を開けること");
        let properties: Vec<u8> = vec![0x00];
        writer
            .write_object(
                &FetchObjectInput {
                    group_id: 1,
                    subgroup_id: 0,
                    object_id: 0,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 2,
                },
                b"ab",
                Some(&properties),
            )
            .await
            .expect("1 件目の Object を書けること");
        // 1 件目の Object が Group 1 の最終 Object であることを示す
        writer
            .write_end_of_group()
            .await
            .expect("End of Group を書けること");
        writer
            .write_object(
                &FetchObjectInput {
                    group_id: 2,
                    subgroup_id: 0,
                    object_id: 0,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 2,
                },
                b"cd",
                Some(&properties),
            )
            .await
            .expect("2 件目の Object を書けること");
        // 2 件目の Object が Track の最終 Object であることを示す
        writer
            .write_end_of_track()
            .await
            .expect("End of Track を書けること");
        writer.finish().await.expect("応答を FIN で閉じられること");

        // peer が応答 stream を読み、FETCH_HEADER と entry を decode する
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("FETCH 応答 stream を読めること");
        let mut decoder = FetchStreamDecoder::new();
        decoder.push(&bytes);
        let header = decoder
            .try_decode_header()
            .expect("FETCH_HEADER を decode できること")
            .expect("FETCH_HEADER があること");
        assert_eq!(header.request_id, request_id, "FETCH_HEADER の Request ID");

        let mut decoded = Vec::new();
        while let Some(entry) = decoder
            .try_decode_entry()
            .expect("entry を decode できること")
        {
            let payload = match &entry {
                DecodedFetchEntry::Object(object) if object.payload_length > 0 => {
                    decoder.try_read_payload().expect("payload を読めること")
                }
                _ => Bytes::new(),
            };
            decoded.push((entry, payload));
        }
        assert_eq!(
            decoded.len(),
            4,
            "Object / End of Group / Object / End of Track の 4 件"
        );
        match (&decoded[0].0, &decoded[0].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 1);
                assert_eq!(object.object_id, 0);
                assert_eq!(&payload[..], b"ab", "1 件目の payload");
            }
            other => panic!("1 件目が Object であること: {other:?}"),
        }
        match &decoded[1].0 {
            DecodedFetchEntry::EndOfGroup { group_id } => {
                assert_eq!(*group_id, 1, "Group 1 の終端であること");
            }
            other => panic!("2 件目が End of Group であること: {other:?}"),
        }
        match (&decoded[2].0, &decoded[2].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 2, "marker の次の Group が復元されること");
                assert_eq!(object.object_id, 0);
                assert_eq!(&payload[..], b"cd", "2 件目の payload");
            }
            other => panic!("3 件目が Object であること: {other:?}"),
        }
        match &decoded[3].0 {
            DecodedFetchEntry::EndOfTrack { group_id } => {
                assert_eq!(*group_id, 2, "Group 2 で Track が終端されること");
            }
            other => panic!("4 件目が End of Track であること: {other:?}"),
        }
        decoder
            .finish()
            .expect("entry 境界で終端した応答は finish で受容されること");
    })
    .await;
}

/// peer から届いた FETCH に、Object と End of Gone Range を 1 本の応答で返す
///
/// publisher 側の writer が End of Gone Range (draft-ietf-moq-transport-23 §11.4.1
/// Table 8 の 0x40C) を送出できることと、peer 側の [`FetchStreamDecoder`] が Gone を
/// 通常の Object と同じストリームで読めることを、実際の uni stream で固定する。
/// Gone は存在しないと確定した Non-Existent とは別の状態であるため
/// (同 §2.1.2 (Object States))、復号結果が
/// [`DecodedFetchEntry::EndOfGoneRange`] になることを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn fetch_response_writer_writes_end_of_gone_range() {
    use shiguredo_moqt::message::Fetch;
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::MessageParameters;
    use shiguredo_moqt::stream::decoder::{DecodedFetchEntry, FetchStreamDecoder};
    use shiguredo_moqt::stream::encoder::FetchObjectInput;

    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;

        // peer (relay) が publisher へ FETCH を送る
        let request_id = peer.next_request_id().expect("Request ID を採番できること");
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id,
            track_namespace: namespace,
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        }))
        .await
        .expect("FETCH を送れること");

        // client が request として受理する
        match client.next_event().await.expect("イベントを取得できること") {
            Some(ClientEvent::Request(request)) => assert!(
                matches!(request.message, ControlMessage::Fetch(_)),
                "FETCH として受理されること"
            ),
            other => panic!("FETCH がアプリへ届くこと: {other:?}"),
        }

        client
            .send_fetch_ok(
                request_id,
                fetch_ok_parameters(Some(Location {
                    group_id: 3,
                    object_id: 6,
                })),
                TrackProperties::new(),
            )
            .await
            .expect("FETCH_OK を返せること");
        let mut writer = client
            .open_fetch_response(request_id)
            .await
            .expect("FETCH 応答 stream を開けること");
        let properties: Vec<u8> = vec![0x00];
        writer
            .write_object(
                &FetchObjectInput {
                    group_id: 1,
                    subgroup_id: 0,
                    object_id: 0,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 2,
                },
                b"ab",
                Some(&properties),
            )
            .await
            .expect("1 件目の Object を書けること");
        // 元の publisher が再配送できない範囲を End of Gone Range で示す
        writer
            .write_end_of_gone_range(Location {
                group_id: 3,
                object_id: 5,
            })
            .await
            .expect("End of Gone Range を書けること");
        writer
            .write_object(
                &FetchObjectInput {
                    group_id: 3,
                    subgroup_id: 0,
                    object_id: 6,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 2,
                },
                b"cd",
                Some(&properties),
            )
            .await
            .expect("2 件目の Object を書けること");
        writer.finish().await.expect("応答を FIN で閉じられること");

        // peer が応答 stream を読み、FETCH_HEADER と entry を decode する
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("FETCH 応答 stream を読めること");
        // End of Gone Range の Serialization Flags (0x40C) が wire に載ること
        assert!(
            bytes.windows(2).any(|window| window == [0x84, 0x0C]),
            "End of Gone Range の Serialization Flags (0x40C) が送出されること: {bytes:?}"
        );
        let mut decoder = FetchStreamDecoder::new();
        decoder.push(&bytes);
        let header = decoder
            .try_decode_header()
            .expect("FETCH_HEADER を decode できること")
            .expect("FETCH_HEADER があること");
        assert_eq!(header.request_id, request_id, "FETCH_HEADER の Request ID");

        let mut decoded = Vec::new();
        while let Some(entry) = decoder
            .try_decode_entry()
            .expect("entry を decode できること")
        {
            let payload = match &entry {
                DecodedFetchEntry::Object(object) if object.payload_length > 0 => {
                    decoder.try_read_payload().expect("payload を読めること")
                }
                _ => Bytes::new(),
            };
            decoded.push((entry, payload));
        }
        assert_eq!(
            decoded.len(),
            3,
            "Object / End of Gone Range / Object の 3 件"
        );
        match (&decoded[0].0, &decoded[0].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 1);
                assert_eq!(object.object_id, 0);
                assert_eq!(&payload[..], b"ab", "1 件目の payload");
            }
            other => panic!("1 件目が Object であること: {other:?}"),
        }
        match &decoded[1].0 {
            DecodedFetchEntry::EndOfGoneRange {
                group_id,
                object_id,
            } => {
                assert_eq!(*group_id, 3, "Gone の終端 Group が解決されること");
                assert_eq!(*object_id, 5, "Gone の終端 Object が解決されること");
            }
            other => panic!("2 件目が End of Gone Range であること: {other:?}"),
        }
        match (&decoded[2].0, &decoded[2].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 3);
                assert_eq!(object.object_id, 6, "Gone の直後の Object が受理されること");
                assert_eq!(&payload[..], b"cd", "2 件目の payload");
            }
            other => panic!("3 件目が Object であること: {other:?}"),
        }
        decoder
            .finish()
            .expect("entry 境界で終端した応答は finish で受容されること");
    })
    .await;
}

/// client が発行した FETCH の REQUEST_ERROR がアプリへ届く
///
/// `MoqtClient::fetch` の拒否は `next_event` の `SessionEvent::RequestErrorReceived` でしか
/// 観測できない。Retry Interval と Error Details (REDIRECT を含む) もこのイベントにだけ載り、
/// アプリの再試行や代替の判断材料になる (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))。
#[tokio::test(flavor = "multi_thread")]
async fn client_fetch_request_error_is_delivered_to_the_application() {
    use shiguredo_moqt::error::REQUEST_DOES_NOT_EXIST;
    use shiguredo_moqt::message_parameter::MessageParameters;

    run_with_timeout(async {
        let (mut peer, mut client, _acceptor) = connect_pair_with_acceptor().await;

        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let request_id = client
            .fetch(namespace, b"video".to_vec(), MessageParameters::new())
            .await
            .expect("FETCH を発行できること");
        peer.recv_request_start()
            .await
            .expect("FETCH を受理できること");

        // peer が DOES_NOT_EXIST と Retry Interval 付きで拒否する
        peer.send_request_error(request_id, REQUEST_DOES_NOT_EXIST, 1500, "unknown track")
            .await
            .expect("REQUEST_ERROR を返せること");

        let event = client.next_event().await.expect("イベントを取得できること");
        match event {
            Some(ClientEvent::Session(SessionEvent::RequestErrorReceived {
                request_id: received_request_id,
                error_code,
                retry_interval,
                reason,
                error_details,
            })) => {
                assert_eq!(received_request_id, request_id, "Request ID が一致すること");
                assert_eq!(
                    error_code, REQUEST_DOES_NOT_EXIST,
                    "peer が送ったエラーコードが届くこと"
                );
                assert_eq!(
                    retry_interval, 1500,
                    "peer が送った Retry Interval が届くこと"
                );
                assert_eq!(
                    reason.as_str(),
                    "unknown track",
                    "peer が送った理由句が届くこと"
                );
                assert!(
                    error_details.redirect().is_none(),
                    "REDIRECT でない拒否は移動先を持たないこと"
                );
            }
            other => panic!("FETCH の REQUEST_ERROR が届くこと: {other:?}"),
        }
    })
    .await;
}

/// SUBSCRIBE の API とイベント配送が、同じ拒否理由を失わずに返すことを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn subscribe_rejection_is_returned_and_remains_queued() {
    use shiguredo_moqt::error::REQUEST_DOES_NOT_EXIST;

    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let reason = "unknown requested track";
        let (result, request_id) = tokio::join!(
            client.subscribe_track(namespace, b"video".to_vec()),
            async {
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("SUBSCRIBE を受理できること");
                let ControlMessage::Subscribe(request) = message else {
                    panic!("受信した要求が SUBSCRIBE であること: {message:?}");
                };
                let request_id = request.request_id;
                peer.send_request_error(request_id, REQUEST_DOES_NOT_EXIST, 1500, reason)
                    .await
                    .expect("要求を拒否できること");
                request_id
            },
        );
        let Err(error) = result else {
            panic!("購読失敗を API が返すこと");
        };
        assert!(
            error.to_string().contains(reason),
            "拒否理由を API が返すこと: {error}"
        );
        let event = client.next_event().await.expect("拒否イベントを読めること");
        assert!(
            matches!(event, Some(ClientEvent::Session(SessionEvent::RequestErrorReceived {
                request_id: rejected_id, error_code: REQUEST_DOES_NOT_EXIST, retry_interval: 1500,
                reason: details, ..
            })) if rejected_id == request_id && details.as_str() == reason),
            "同じ拒否イベントを理由と再試行間隔付きで取得できること",
        );
    })
    .await;
}

/// client が FETCH を発行し、FETCH_OK と応答 stream の Object / End of Range を受け取る
///
/// subscriber 側の取得経路を固定する。`MoqtClient::fetch` → `FetchOkReceived` の配送 →
/// peer が開いた uni stream の `FetchStreamDecoder` での decode までを通す。
#[tokio::test(flavor = "multi_thread")]
async fn client_fetch_receives_fetch_ok_and_response_entries() {
    use shiguredo_moqt::message_parameter::MessageParameters;
    use shiguredo_moqt::stream::decoder::{DecodedFetchEntry, FetchStreamDecoder};
    use shiguredo_moqt::stream::encoder::{FetchObjectInput, FetchStreamEncoder};

    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair_with_acceptor().await;

        // client が FETCH を発行する
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let request_id = client
            .fetch(namespace, b"video".to_vec(), MessageParameters::new())
            .await
            .expect("FETCH を発行できること");

        // peer が受理し、FETCH_OK を返す
        let message = peer
            .recv_request_start()
            .await
            .expect("FETCH を受理できること");
        let received_request_id = match message {
            ControlMessage::Fetch(fetch) => fetch.request_id,
            other => panic!("FETCH として受理されること: {other:?}"),
        };
        assert_eq!(received_request_id, request_id, "Request ID が一致すること");
        let end_location = Location {
            group_id: 3,
            object_id: 1,
        };
        peer.send_fetch_ok(request_id, Some(end_location))
            .await
            .expect("FETCH_OK を返せること");

        // peer が応答 stream (uni) に Object と End of Unknown Range を書く
        let mut encoder = FetchStreamEncoder::new(request_id);
        let mut bytes = encoder.encode_header();
        let properties: Vec<u8> = vec![0x00];
        encoder
            .encode_object(
                &FetchObjectInput {
                    group_id: 1,
                    subgroup_id: 0,
                    object_id: 0,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 4,
                },
                Some(&properties),
                &mut bytes,
            )
            .expect("1 件目の Object を encode できること");
        bytes.extend_from_slice(b"abcd");
        encoder
            .encode_end_of_unknown_range(2, 5, &mut bytes)
            .expect("End of Unknown Range を encode できること");
        encoder
            .encode_object(
                &FetchObjectInput {
                    group_id: 3,
                    subgroup_id: 0,
                    object_id: 1,
                    publisher_priority: 128,
                    has_properties: true,
                    is_datagram_origin: false,
                    payload_length: 2,
                },
                Some(&properties),
                &mut bytes,
            )
            .expect("2 件目の Object を encode できること");
        bytes.extend_from_slice(b"xy");
        let mut stream = peer
            .open_uni_send_stream()
            .await
            .expect("uni stream を開けること");
        stream.send(bytes).await.expect("応答 stream を書けること");
        stream.finish().await.expect("応答 stream を終端できること");

        // client が FETCH_OK を受信する
        let event = client.next_event().await.expect("イベントを取得できること");
        match event {
            Some(ClientEvent::Session(SessionEvent::FetchOkReceived {
                request_id: rid,
                end_location: location,
                ..
            })) => {
                assert_eq!(rid, request_id, "FETCH_OK の Request ID");
                assert_eq!(
                    location, end_location,
                    "FETCH_OK の応答範囲の終端が LARGEST_OBJECT と一致すること"
                );
            }
            other => panic!("FETCH_OK がアプリへ届くこと: {other:?}"),
        }

        // client が応答 stream を読んで decode する
        let mut stream = acceptor
            .accept_recv_stream()
            .await
            .expect("応答 stream を受理できること")
            .expect("応答 stream があること");
        let mut buf = Vec::new();
        while let crate::transport::RecvChunk::Data(data) = stream
            .receive_chunk()
            .await
            .expect("応答 stream を読めること")
        {
            buf.extend_from_slice(&data);
        }
        let mut decoder = FetchStreamDecoder::new();
        decoder.push(&buf);
        let header = decoder
            .try_decode_header()
            .expect("FETCH_HEADER を decode できること")
            .expect("FETCH_HEADER があること");
        assert_eq!(header.request_id, request_id, "FETCH_HEADER の Request ID");
        let mut decoded = Vec::new();
        while let Some(entry) = decoder
            .try_decode_entry()
            .expect("entry を decode できること")
        {
            let payload = match &entry {
                DecodedFetchEntry::Object(object) if object.payload_length > 0 => {
                    decoder.try_read_payload().expect("payload を読めること")
                }
                _ => Bytes::new(),
            };
            decoded.push((entry, payload));
        }
        assert_eq!(decoded.len(), 3, "Object / End of Range / Object の 3 件");
        match (&decoded[0].0, &decoded[0].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 1);
                assert_eq!(object.object_id, 0);
                assert_eq!(&payload[..], b"abcd", "1 件目の payload");
            }
            other => panic!("1 件目が Object であること: {other:?}"),
        }
        match &decoded[1].0 {
            DecodedFetchEntry::EndOfUnknownRange {
                group_id,
                object_id,
            } => {
                assert_eq!(*group_id, 2);
                assert_eq!(*object_id, 5);
            }
            other => panic!("2 件目が End of Unknown Range であること: {other:?}"),
        }
        match (&decoded[2].0, &decoded[2].1) {
            (DecodedFetchEntry::Object(object), payload) => {
                assert_eq!(object.group_id, 3);
                assert_eq!(object.object_id, 1);
                assert_eq!(&payload[..], b"xy", "2 件目の payload");
            }
            other => panic!("3 件目が Object であること: {other:?}"),
        }
    })
    .await;
}

/// Session が INVALID_RANGE で拒否した FETCH はアプリへ渡らない
///
/// draft-ietf-moq-transport-23 §3.2 (Fetch) の MUST 2 条件 (Object が publish されていない /
/// Start Location が Largest Object より大きい) は Session が判定して REQUEST_ERROR を送る。
/// アプリが重ねて応答すると `send_fetch_ok` が未登録の Request ID を拒否して致命終了するため、
/// 拒否済みの FETCH を配送しないことを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn rejected_fetch_is_not_delivered_to_the_application() {
    use shiguredo_moqt::error::REQUEST_INVALID_RANGE;
    use shiguredo_moqt::message::Fetch;
    use shiguredo_moqt::message_parameter::MessageParameters;

    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");

        // まだ Object を publish していない track を PUBLISH する
        // (publish の送信と peer の応答は並行して進める)
        let publish_namespace = namespace.clone();
        let (published, _) = tokio::join!(
            client.publish_track(
                publish_namespace,
                b"video".to_vec(),
                7,
                TrackProperties::new()
            ),
            async {
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("PUBLISH を受理できること");
                let request_id = match message {
                    ControlMessage::Publish(publish) => publish.request_id,
                    other => panic!("PUBLISH として受理されること: {other:?}"),
                };
                peer.send_request_ok(request_id)
                    .await
                    .expect("PUBLISH_OK を返せること");
                request_id
            }
        );
        published.expect("PUBLISH が成立すること");

        // peer が、まだ Object が無い track へ FETCH を送る
        let fetch_request_id = peer.next_request_id().expect("Request ID を採番できること");
        peer.send_request_start(ControlMessage::Fetch(Fetch {
            request_id: fetch_request_id,
            track_namespace: namespace,
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        }))
        .await
        .expect("FETCH を送れること");

        // peer 起点 request の受理と自動応答はアプリのイベントループ
        // (`MoqtClient::next_event`) から駆動されるため、待つ間も回しておく
        let drive = tokio::spawn(async move { client.next_event().await });
        // peer は INVALID_RANGE の REQUEST_ERROR を受け取る
        let response = peer
            .recv_response(fetch_request_id)
            .await
            .expect("応答を読めること");
        match response {
            ControlMessage::RequestError(error) => {
                assert_eq!(
                    error.error_code, REQUEST_INVALID_RANGE,
                    "INVALID_RANGE で拒否されること"
                );
            }
            other => panic!("REQUEST_ERROR が届くこと: {other:?}"),
        }

        // アプリへは要求が渡らない (渡っていれば next_event が先に完了している)
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !drive.is_finished(),
            "拒否された FETCH がアプリへ渡らないこと"
        );
        drive.abort();
    })
    .await;
}

/// 応答を返さない peer でも control message timeout が発火して購読待ちが戻ること
///
/// 受信待ちで `Session::tick` が止まると、期限が来ても購読待ちが返らない。待ち経路でも
/// 時刻を進めることを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn subscribe_wait_times_out_without_peer_response() {
    run_with_timeout(async {
        let (_peer, mut client) = connect_pair().await;
        client.set_control_message_timeout_ms(Some(100));
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.subscribe_track(namespace, b"video".to_vec()),
        )
        .await
        .expect("control message timeout で 2 秒以内に購読待ちが戻ること");
        assert!(result.is_err(), "応答の無い購読は失敗すること");
    })
    .await;
}

/// 移行先への接続再試行が期限で打ち切られること
///
/// 到達不能な移行先に対して無限に再試行しないことを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn connect_with_retry_stops_at_the_migration_deadline() {
    run_with_timeout(async {
        // 未使用の UDP ポートを選ぶ (QUIC の接続先として到達不能にする)
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("UDP を bind できること");
        let port = socket
            .local_addr()
            .expect("ローカルアドレスを取得できること")
            .port();
        drop(socket);

        let url = shiguredo_moqt::moqt_uri::parse_url(&format!("moqt://127.0.0.1:{port}/"))
            .expect("URL をパースできること");
        let deadline = crate::MigrationDeadline::after_goaway(Instant::now(), 300);
        let policy = crate::RetryPolicy {
            initial_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(50),
        };
        let task_monitor = tokio_metrics::TaskMonitor::new();
        let started = Instant::now();
        let result = crate::connect_with_retry(
            &crate::ConnectParams {
                url: &url,
                transport: crate::Transport::Quic,
                cert: None,
                // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
                insecure: true,
                impl_name: "test-peer",
                max_filter_ranges: None,
                receive_datagrams: false,
                datagram_max_size: None,
                multipath: crate::multipath::MultipathOptions::default(),
                happy_eyeballs: happy_eyeballs::Config::default(),
            },
            deadline,
            policy,
            &task_monitor,
        )
        .await;
        assert!(result.is_err(), "到達不能な移行先への接続は失敗すること");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "期限で打ち切ること: {:?}",
            started.elapsed()
        );
    })
    .await;
}

/// `publish_track_with_parameters` が呼び出し側のパラメータを PUBLISH に載せること
///
/// `SUBSCRIBE_TRACKS_ID` を tokio-moq が追加・変更せずに core へ渡すことを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn publish_track_with_parameters_sends_subscribe_tracks_id() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(42),
        });

        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH を受理できること");
            let request_id = match message {
                ControlMessage::Publish(publish) => {
                    assert_eq!(
                        publish.parameters.subscribe_tracks_id(),
                        Some(42),
                        "SUBSCRIBE_TRACKS_ID がそのまま載ること"
                    );
                    publish.request_id
                }
                other => panic!("PUBLISH として受理されること: {other:?}"),
            };
            peer.send_request_ok(request_id)
                .await
                .expect("PUBLISH_OK を返せること");
            request_id
        };
        let (result, request_id) = tokio::join!(
            client.publish_track_with_parameters(
                namespace,
                b"video".to_vec(),
                7,
                parameters,
                TrackProperties::new(),
            ),
            peer_task
        );
        assert_eq!(
            result.expect("PUBLISH が成立すること"),
            request_id,
            "返る Request ID が peer の受理した Request ID と一致すること"
        );
    })
    .await;
}

/// `send_publish_track` が PUBLISH_OK を待たずに返り、後から PUBLISH_OK を観測できること
#[tokio::test(flavor = "multi_thread")]
async fn send_publish_track_returns_before_publish_ok_and_delivers_request_ok() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(43),
        });

        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH を受理できること");
            match message {
                ControlMessage::Publish(publish) => {
                    assert_eq!(
                        publish.parameters.subscribe_tracks_id(),
                        Some(43),
                        "SUBSCRIBE_TRACKS_ID がそのまま載ること"
                    );
                    publish.request_id
                }
                other => panic!("PUBLISH として受理されること: {other:?}"),
            }
        };
        let (sent, request_id) = tokio::join!(
            client.send_publish_track(
                namespace,
                b"video".to_vec(),
                7,
                parameters,
                TrackProperties::new(),
            ),
            peer_task
        );
        assert_eq!(
            sent.expect("応答を待たずに PUBLISH を送れること"),
            request_id,
            "返る Request ID が peer の受理した Request ID と一致すること"
        );

        peer.send_request_ok(request_id)
            .await
            .expect("PUBLISH_OK を返せること");
        let event = loop {
            match client.next_event().await.expect("イベントを取得できること") {
                Some(ClientEvent::Session(event @ SessionEvent::RequestOkReceived { .. })) => {
                    break event;
                }
                Some(_) => continue,
                None => panic!("next_event が終了した"),
            }
        };
        match event {
            SessionEvent::RequestOkReceived {
                request_id: observed_id,
                request_kind,
                ..
            } => {
                assert_eq!(observed_id, request_id, "対象の Request ID であること");
                assert_eq!(
                    request_kind,
                    RequestKind::Publish,
                    "PUBLISH の応答であること"
                );
            }
            other => panic!("RequestOkReceived を期待したが {other:?} だった"),
        }
    })
    .await;
}

/// 応答を待つ `publish_track` の PUBLISH_OK は `next_event` へ配送しないこと
#[tokio::test(flavor = "multi_thread")]
async fn publish_track_request_ok_is_not_delivered_to_next_event() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH を受理できること");
            let request_id = match message {
                ControlMessage::Publish(publish) => publish.request_id,
                other => panic!("PUBLISH として受理されること: {other:?}"),
            };
            peer.send_request_ok(request_id)
                .await
                .expect("PUBLISH_OK を返せること");
            request_id
        };
        let (result, request_id) = tokio::join!(
            client.publish_track(namespace, b"video".to_vec(), 7, TrackProperties::new()),
            peer_task
        );
        assert_eq!(result.expect("PUBLISH が成立すること"), request_id);
        let event = tokio::time::timeout(Duration::from_millis(100), client.next_event()).await;
        assert!(
            event.is_err(),
            "publish_track の PUBLISH_OK は next_event へ配送されないこと"
        );
    })
    .await;
}

/// `publish_track_with_parameters` が PUBLISH_OK を待つこと
#[tokio::test(flavor = "multi_thread")]
async fn publish_track_with_parameters_waits_for_publish_ok() {
    run_with_timeout(async {
        let (mut peer, client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(44),
        });
        let mut publish_task = tokio::spawn(async move {
            let mut client = client;
            client
                .publish_track_with_parameters(
                    namespace,
                    b"video".to_vec(),
                    7,
                    parameters,
                    TrackProperties::new(),
                )
                .await
        });
        let message = peer
            .recv_request_start()
            .await
            .expect("PUBLISH を受理できること");
        let request_id = match message {
            ControlMessage::Publish(publish) => publish.request_id,
            other => panic!("PUBLISH として受理されること: {other:?}"),
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut publish_task)
                .await
                .is_err(),
            "PUBLISH_OK を返すまで publish_track_with_parameters は完了しないこと"
        );
        peer.send_request_ok(request_id)
            .await
            .expect("PUBLISH_OK を返せること");
        let result = publish_task
            .await
            .expect("publish タスクが終了すること")
            .expect("PUBLISH が成立すること");
        assert_eq!(result, request_id);
    })
    .await;
}

/// `send_publish_track` の REQUEST_ERROR を既存の RequestErrorReceived で観測できること
#[tokio::test(flavor = "multi_thread")]
async fn send_publish_track_request_error_is_delivered() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH を受理できること");
            match message {
                ControlMessage::Publish(publish) => publish.request_id,
                other => panic!("PUBLISH として受理されること: {other:?}"),
            }
        };
        let (sent, request_id) = tokio::join!(
            client.send_publish_track(
                namespace,
                b"video".to_vec(),
                7,
                MessageParameters::new(),
                TrackProperties::new(),
            ),
            peer_task
        );
        assert_eq!(
            sent.expect("応答を待たずに PUBLISH を送れること"),
            request_id
        );
        peer.send_request_error(request_id, REQUEST_DOES_NOT_EXIST, 0, "rejected for test")
            .await
            .expect("REQUEST_ERROR を返せること");
        let event = loop {
            match client.next_event().await.expect("イベントを取得できること") {
                Some(ClientEvent::Session(event @ SessionEvent::RequestErrorReceived { .. })) => {
                    break event;
                }
                Some(_) => continue,
                None => panic!("next_event が終了した"),
            }
        };
        match event {
            SessionEvent::RequestErrorReceived {
                request_id: observed_id,
                ..
            } => assert_eq!(observed_id, request_id),
            other => panic!("RequestErrorReceived を期待したが {other:?} だった"),
        }
    })
    .await;
}

/// 応答を待たない PUBLISH の記録前失敗を `SendRequest` として区別できること
#[tokio::test(flavor = "multi_thread")]
async fn send_publish_track_reports_send_request_error_after_goaway() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        peer.send_goaway(Vec::new(), 0)
            .await
            .expect("GOAWAY を送れること");
        // GOAWAY を Session に反映する
        let _ = client.next_event().await.expect("イベントを取得できること");
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let result = client
            .send_publish_track(
                namespace,
                b"video".to_vec(),
                7,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .await;
        assert!(
            matches!(
                result,
                Err(SendPublishTrackError::SendRequest(
                    SendRequestError::PeerGoawayReceived
                ))
            ),
            "GOAWAY 後の PUBLISH は SendRequest(PeerGoawayReceived) になること: {result:?}"
        );
    })
    .await;
}

/// 同じ Request ID の REQUEST_UPDATE_OK は PUBLISH_OK の後に配送しないこと
#[tokio::test(flavor = "multi_thread")]
async fn send_publish_track_does_not_deliver_request_update_ok() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH を受理できること");
            match message {
                ControlMessage::Publish(publish) => publish.request_id,
                other => panic!("PUBLISH として受理されること: {other:?}"),
            }
        };
        let (sent, request_id) = tokio::join!(
            client.send_publish_track(
                namespace,
                b"video".to_vec(),
                7,
                MessageParameters::new(),
                TrackProperties::new(),
            ),
            peer_task
        );
        assert_eq!(sent.expect("PUBLISH を送れること"), request_id);
        peer.send_request_ok(request_id)
            .await
            .expect("PUBLISH_OK を返せること");
        // PUBLISH_OK を 1 件観測して配送対象から外す
        loop {
            match client.next_event().await.expect("イベントを取得できること") {
                Some(ClientEvent::Session(SessionEvent::RequestOkReceived {
                    request_id: observed_id,
                    ..
                })) if observed_id == request_id => break,
                Some(_) => continue,
                None => panic!("next_event が終了した"),
            }
        }
        let update_params = MessageParameters::new();
        let (update_result, ()) = tokio::join!(
            client.send_request_update(request_id, update_params),
            async {
                let read = peer
                    .recv_request_stream_message(request_id)
                    .await
                    .expect("REQUEST_UPDATE を読めること");
                let message = match read {
                    RequestStreamRead::Message(message) => message,
                    RequestStreamRead::Closed(_) => panic!("REQUEST_UPDATE の前に閉じた"),
                };
                peer.session
                    .recv_stream_message(request_id, message)
                    .expect("REQUEST_UPDATE を Session に渡せること");
                peer.send_request_ok(request_id)
                    .await
                    .expect("REQUEST_OK を返せること");
            }
        );
        update_result.expect("REQUEST_UPDATE を送れること");
        // 同じ request stream に 2 回目の REQUEST_UPDATE を送り、REQUEST_ERROR を
        // 返させる。同一 stream の順序により、先行する REQUEST_UPDATE_OK が
        // 処理済みであることを確定できる。
        let (second_update_result, ()) = tokio::join!(
            client.send_request_update(request_id, MessageParameters::new()),
            async {
                let read = peer
                    .recv_request_stream_message(request_id)
                    .await
                    .expect("2 回目の REQUEST_UPDATE を読めること");
                let message = match read {
                    RequestStreamRead::Message(message) => message,
                    RequestStreamRead::Closed(_) => panic!("2 回目の前に閉じた"),
                };
                peer.session
                    .recv_stream_message(request_id, message)
                    .expect("2 回目の REQUEST_UPDATE を Session に渡せること");
                peer.send_request_error(
                    request_id,
                    REQUEST_DOES_NOT_EXIST,
                    0,
                    "update rejected for test",
                )
                .await
                .expect("REQUEST_ERROR を返せること");
            }
        );
        second_update_result.expect("2 回目の REQUEST_UPDATE を送れること");
        let event = client
            .next_event()
            .await
            .expect("イベントを取得できること")
            .expect("イベントがあること");
        assert!(
            matches!(
                event,
                ClientEvent::Session(SessionEvent::RequestErrorReceived { .. })
            ),
            "REQUEST_UPDATE_OK は配送されず、後続の REQUEST_ERROR が届くこと: {event:?}"
        );
    })
    .await;
}

/// `publish_track_with_parameters` が REQUEST_ERROR を受けて失敗すること
#[tokio::test(flavor = "multi_thread")]
async fn publish_track_with_parameters_returns_error_on_request_error() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let peer_task = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("PUBLISH を受理できること");
            let request_id = match message {
                ControlMessage::Publish(publish) => publish.request_id,
                other => panic!("PUBLISH として受理されること: {other:?}"),
            };
            peer.send_request_error(request_id, REQUEST_DOES_NOT_EXIST, 0, "rejected for test")
                .await
                .expect("REQUEST_ERROR を返せること");
            request_id
        };
        let (result, request_id) = tokio::join!(
            client.publish_track_with_parameters(
                namespace,
                b"video".to_vec(),
                7,
                MessageParameters::new(),
                TrackProperties::new(),
            ),
            peer_task
        );
        assert!(
            result.is_err(),
            "REQUEST_ERROR では publish_track_with_parameters が失敗すること: {request_id}"
        );
    })
    .await;
}

/// `send_publish_track` の `drain_events` 失敗が `Transport` として返ること
#[tokio::test(flavor = "multi_thread")]
async fn send_publish_track_reports_transport_error_on_encode_failure() {
    run_with_timeout(async {
        let (_peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let mut parameters = MessageParameters::new();
        // 同じパラメータ型を 2 件載せると PUBLISH の encode が失敗する。
        for _ in 0..2 {
            parameters.push(MessageParameter {
                param_type: PARAM_EXPIRES,
                value: MessageParameterValue::VarInt(1),
            });
        }
        let result = client
            .send_publish_track(
                namespace,
                b"video".to_vec(),
                7,
                parameters,
                TrackProperties::new(),
            )
            .await;
        assert!(
            matches!(result, Err(SendPublishTrackError::Transport(_))),
            "encode 失敗は Transport として返ること: {result:?}"
        );
    })
    .await;
}
/// SUBSCRIBE_TRACKS の終了後に forget_track_subscription が成功し、未知 ID では失敗すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forget_track_subscription_after_termination() {
    run_with_timeout(async {
        let (mut peer, mut client) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
        let subscribe = client.subscribe_tracks(namespace, MessageParameters::new());
        let respond = async {
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            tracks.request_id
        };
        let (request_id, accepted_id) = tokio::join!(subscribe, respond);
        let request_id = request_id.expect("SUBSCRIBE_TRACKS を発行できること");
        assert_eq!(accepted_id, request_id, "Request ID が一致すること");

        peer.reset_accepted_request(request_id, 0x1)
            .await
            .expect("SUBSCRIBE_TRACKS を RESET_STREAM で終端できること");
        let terminated = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next_event().await {
                    Ok(Some(ClientEvent::Session(SessionEvent::SubscribeTracksTerminated {
                        request_id: terminated_id,
                    }))) if terminated_id == request_id => return true,
                    Ok(_) => continue,
                    Err(e) => panic!("SUBSCRIBE_TRACKS の終了を観測できること: {e}"),
                }
            }
        })
        .await
        .expect("SUBSCRIBE_TRACKS の終了イベントが届くこと");
        assert!(terminated, "終了イベントの Request ID が一致すること");

        assert!(
            client.forget_track_subscription(request_id).is_ok(),
            "終了した SUBSCRIBE_TRACKS の状態を破棄できること"
        );
        assert!(
            client.forget_track_subscription(request_id).is_err(),
            "既に破棄した SUBSCRIBE_TRACKS の破棄は失敗すること"
        );
    })
    .await;
}
