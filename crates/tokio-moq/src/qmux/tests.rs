//! qmux の単体テスト

use bytes::Bytes;
use shiguredo_moqt::error::STREAM_CANCELLED;
use shiguredo_moqt::message::ControlMessage;
use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::message_parameter::MessageParameters;
use shiguredo_moqt::session::types::SessionState;
use shiguredo_moqt::track_properties::TrackProperties;

use super::*;
use crate::moqt_client::MoqtClient;
use crate::peer_harness::{QmuxTestPeerServer, TestPeer};
use crate::transport::{RecvChunk, StreamAcceptor, StreamHandle};

/// moq-pub の `--datagram-max-size` の既定値 (テストで往復させる大きさ)
const DEFAULT_DATAGRAM_MAX_SIZE: usize = 1160;

/// QMux のテスト peer と client を接続し、SETUP 交換まで進める
///
/// TCP + TLS + QMux のテスト peer を立て、`connect` と
/// [`MoqtClient::establish_qmux`] でクライアントを確立する。戻り値は peer、client、
/// data stream のアクセプター、client の QMux ハンドルである。
async fn connect_pair() -> (TestPeer, MoqtClient, StreamAcceptor, Arc<QmuxHandle>) {
    let mut server = QmuxTestPeerServer::start()
        .await
        .expect("サーバーを起動できること");
    let addr = server.local_addr();

    let connect = tokio::spawn(async move {
        let task_monitor = tokio_metrics::TaskMonitor::new();
        let session = connect(addr, "localhost", None, true, &task_monitor).await?;
        let handle = Arc::clone(&session.handle);
        let (client, acceptor) = MoqtClient::establish_qmux(
            session,
            "/",
            "localhost",
            "test-peer",
            &[],
            None,
            &task_monitor,
        )
        .await?;
        Ok::<_, TransportError>((client, acceptor, handle))
    });
    // 接続を先に待つ。TCP の接続は待ち受けより先に完了してよい
    let mut peer = server.accept().await.expect("接続を受理できること");
    peer.establish().await.expect("SETUP を交換できること");

    let (client, acceptor, handle) = connect
        .await
        .expect("接続タスクが終了すること")
        .expect("client を確立できること");
    assert_eq!(
        peer.session_state(),
        SessionState::Established,
        "peer 側 session が Established になること"
    );
    (peer, client, acceptor, handle)
}

/// QMux のテスト peer と client を接続し、client の SETUP 交換と acceptor の取得を開始する
async fn connect_handshake_with_acceptor() -> (
    TestPeer,
    tokio::task::JoinHandle<Result<(MoqtClient, StreamAcceptor)>>,
) {
    let mut server = QmuxTestPeerServer::start()
        .await
        .expect("サーバーを起動できること");
    let addr = server.local_addr();

    let connect = tokio::spawn(async move {
        let task_monitor = tokio_metrics::TaskMonitor::new();
        let session = connect(addr, "localhost", None, true, &task_monitor).await?;
        MoqtClient::establish_qmux(
            session,
            "/",
            "localhost",
            "test-peer",
            &[],
            None,
            &task_monitor,
        )
        .await
    });
    let peer = server.accept().await.expect("接続を受理できること");
    (peer, connect)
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
            RecvChunk::Data(data) => bytes.extend_from_slice(&data),
            RecvChunk::End(_) => return bytes,
        }
    }
}

/// 制御ストリームより先に到着した既知のデータストリームを保持し、SETUP 後に処理する
///
/// QMux 経路でも FETCH_HEADER と SUBGROUP を制御ストリームより先に送り、PADDING は
/// STOP_SENDING で cancel されることを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_data_streams_before_control_stream_are_buffered_until_setup() {
    let (mut peer, establish) = connect_handshake_with_acceptor().await;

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

    peer.establish().await.expect("SETUP を交換できること");
    let (_client, mut acceptor) = establish
        .await
        .expect("接続タスクが終了すること")
        .expect("client を確立できること");

    assert_eq!(
        peer.recv_stop_sending(padding_stream_id).await,
        shiguredo_moqt::error::STREAM_CANCELLED,
        "PADDING は STREAM_CANCELLED で cancel されること"
    );
    drop(padding);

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
}

/// 制御ストリームより前の未知のストリーム型で INVALID_STREAM_HEADER を送る
///
/// draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams): 未知のストリーム型は
/// INVALID_STREAM_HEADER (0x200) でセッションを閉じる (MUST)。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_unknown_stream_type_before_control_stream_closes_with_invalid_stream_header() {
    let (mut peer, establish) = connect_handshake_with_acceptor().await;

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

    let error = establish
        .await
        .expect("接続タスクが終了すること")
        .err()
        .expect("未知のストリーム型で確立が失敗すること");
    assert!(
        error
            .to_string()
            .contains("unknown unidirectional stream type"),
        "失敗理由が未知のストリーム型であること: {error}"
    );
    match peer.wait_qmux_closed().await.expect("QMux 接続であること") {
        shiguredo_qmux::event::CloseReason::Peer {
            application,
            error_code,
            ..
        } => {
            assert!(application, "アプリケーションエラーとして観測されること");
            assert_eq!(
                error_code,
                shiguredo_moqt::error::SESSION_INVALID_STREAM_HEADER,
                "未知のストリーム型は INVALID_STREAM_HEADER (0x200) であること"
            );
        }
        other => panic!("Peer として観測されること: {other:?}"),
    }
}

/// DATAGRAM フレームの大きさが Type と Length を含む
///
/// qmux-rs の `Connection::send_datagram` は `1 + length_size + payload_len` を
/// ピアの `max_datagram_frame_size` と `max_record_size` の両方と比較する。
/// moq-pub の `--datagram-max-size` の既定 1160 は Length が 2 バイトになるため、
/// フレーム全体は 1163 バイトになる。Length の符号化長は RFC 9000 Section 16 の
/// 可変長整数であり、境界は qmux-rs の `VarInt::encoded_size` に従う。
#[test]
fn datagram_frame_size_includes_header() {
    assert_eq!(
        datagram_frame_size(1160),
        Some(1163),
        "既定の 1160 は 1163 になること"
    );
    assert_eq!(
        datagram_frame_size(64),
        Some(67),
        "Length が 2 バイトになる下限"
    );
    assert_eq!(
        datagram_frame_size(63),
        Some(65),
        "Length が 1 バイトの上限"
    );
    assert_eq!(
        datagram_frame_size(16379),
        Some(16382),
        "Record に収まる最大"
    );
}

/// ピアの上限に対する判定が両方の上限を見る
///
/// qmux-rs は DATAGRAM フレーム全体の大きさをピアの `max_datagram_frame_size` と
/// `max_record_size` の両方と比較し、超過時は送信を拒否する。どちらの上限に当たったかで
/// 対処が変わるため、警告の判定も両方を見る必要がある。
#[test]
fn datagram_limit_violation_checks_both_limits() {
    let mut peer = shiguredo_qmux::transport_params::TransportParameters::default();

    // 既定 (max_datagram_frame_size なし) は DATAGRAM 非対応として扱う
    assert_eq!(
        datagram_limit_violation(&peer, 1160),
        Some(DatagramLimit::Unsupported),
        "DATAGRAM 非対応のピアは警告すること"
    );
    // 値 0 も DATAGRAM 非対応である (RFC 9221 Section 3)
    peer.max_datagram_frame_size = Some(0);
    assert_eq!(
        datagram_limit_violation(&peer, 1160),
        Some(DatagramLimit::Unsupported),
        "値 0 のピアは警告すること"
    );

    // max_datagram_frame_size に収まらない場合はその上限を報告する
    peer.max_datagram_frame_size = Some(1162);
    assert_eq!(
        datagram_limit_violation(&peer, 1160),
        Some(DatagramLimit::FrameSize {
            peer_max: 1162,
            frame_size: 1163,
        }),
        "1 バイト足りない場合も警告すること"
    );

    // max_datagram_frame_size に収まっていても max_record_size に収まらない場合は
    // その上限を報告する (既定の Record は 16382)。20000 は Length が 4 バイトに
    // なるためフレーム全体は 20005 バイトである
    peer.max_datagram_frame_size = Some(65535);
    peer.max_record_size = shiguredo_qmux::record::DEFAULT_MAX_RECORD_SIZE;
    assert_eq!(
        datagram_limit_violation(&peer, 20000),
        Some(DatagramLimit::RecordSize {
            peer_max: shiguredo_qmux::record::DEFAULT_MAX_RECORD_SIZE,
            frame_size: 20005,
        }),
        "Record の上限に当たる場合も警告すること"
    );

    // 両方の上限に収まる場合は警告しない
    peer.max_datagram_frame_size = Some(65535);
    peer.max_record_size = 65535;
    assert_eq!(
        datagram_limit_violation(&peer, 20000),
        None,
        "収まる場合は警告しないこと"
    );
    assert_eq!(
        datagram_limit_violation(&peer, 1160),
        None,
        "既定の 1160 は収まること"
    );
}

/// 広告する DATAGRAM の上限が既定の Record に収まる
///
/// `max_datagram_frame_size` を `max_record_size` の既定 (16382) に合わせているため、
/// 上限いっぱいの DATAGRAM は payload 16379 バイトになる。
#[test]
fn advertised_datagram_limit_fits_in_a_record() {
    assert_eq!(
        datagram_frame_size(16379),
        Some(MAX_DATAGRAM_FRAME_SIZE),
        "Record の上限と同じフレームは payload 16379 になること"
    );
}

/// ピアの上限から送信可能な最大 datagram サイズ (MOQT メッセージ長) を求める
///
/// draft-ietf-webtrans-overview-14 §4.2 の「get maximum datagram size」に対応する。
/// QMux の `send_datagram` は DATAGRAM フレーム全体をピアの `max_datagram_frame_size` と
/// `max_record_size` の両方と比較するため、小さい方の上限からフレームのヘッダーを
/// 引いた最大 payload 長を返す。
#[test]
fn max_datagram_size_follows_peer_limits() {
    let mut peer = shiguredo_qmux::transport_params::TransportParameters::default();
    // DATAGRAM 非対応 (パラメータなし / 値 0) は None
    assert_eq!(max_datagram_payload(&peer), None);
    peer.max_datagram_frame_size = Some(0);
    assert_eq!(max_datagram_payload(&peer), None);

    // max_datagram_frame_size が小さい場合はその上限に収まる payload 長
    peer.max_datagram_frame_size = Some(1162);
    assert_eq!(max_datagram_payload(&peer), Some(1159));
    assert_eq!(
        datagram_frame_size(1159),
        Some(1162),
        "返した payload 長が上限ちょうどになること"
    );
    assert!(
        datagram_frame_size(1160).is_some_and(|size| size > 1162),
        "1 バイト大きくすると上限を超えること"
    );

    // max_record_size が小さい場合は Record の上限に収まる payload 長
    peer.max_datagram_frame_size = Some(65535);
    peer.max_record_size = shiguredo_qmux::record::DEFAULT_MAX_RECORD_SIZE;
    assert_eq!(max_datagram_payload(&peer), Some(16379));
    assert_eq!(
        datagram_frame_size(16379),
        Some(shiguredo_qmux::record::DEFAULT_MAX_RECORD_SIZE),
        "Record の上限ちょうどになること"
    );

    // 両方の上限が大きい場合は小さい方 (ここでは両方 65535) に収まる payload 長
    peer.max_record_size = 65535;
    assert_eq!(max_datagram_payload(&peer), Some(65530));
    assert_eq!(datagram_frame_size(65530), Some(65535));
    assert!(
        datagram_frame_size(65531).is_some_and(|size| size > 65535),
        "1 バイト大きくすると上限を超えること"
    );

    // フレームの最小構成 (Type 1 + Length 1) の境界
    assert_eq!(max_payload_for_datagram_frame(1), None);
    assert_eq!(max_payload_for_datagram_frame(2), Some(0));
    assert_eq!(max_payload_for_datagram_frame(3), Some(1));
}

/// QMux 経由で SETUP を交換し、PUBLISH と SUBSCRIBE が成立する
///
/// TCP + TLS + QMux のテスト peer (`QmuxTestPeerServer`) を立て、実 relay なしで
/// client のハンドシェイクと request stream (双方向) の往復を検証する。
/// QMux は QUIC version 1 のストリームを多重化するため、request stream は双方向になる。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_client_establishes_publish_and_subscribe() {
    let (mut peer, client, _acceptor, _handle) = connect_pair().await;
    let mut client = client;

    let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");
    let subscribe_namespace = namespace.clone();
    // PUBLISH と SUBSCRIBE は peer の応答と並行して進める
    let client_task = tokio::spawn(async move {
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
        subscribed.track_alias, 11,
        "SUBSCRIBE_OK の track alias が一致すること"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn qmux_fetch_resumes_after_cancellation_while_opening_request_stream() {
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::task::Poll;
    use std::time::Duration;

    use shiguredo_moqt::error::REQUEST_DOES_NOT_EXIST;
    use shiguredo_moqt::session::types::{RequestStreamEnd, SessionEvent};

    use crate::moqt_client::ClientEvent;
    use crate::peer_harness::RequestStreamRead;

    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut peer, mut client, _, _) = connect_pair().await;
        let namespace = TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること");

        // 同一スレッド上の QMux driver は、この 1 回の poll の間に実行されない。
        // FETCH を Session に登録した後、双方向ストリームを開く応答を待っているところで破棄する。
        {
            let mut fetch = pin!(client.fetch(
                namespace.clone(),
                b"first".to_vec(),
                MessageParameters::new(),
            ));
            let first_poll = poll_fn(|cx| Poll::Ready(fetch.as_mut().poll(cx))).await;
            assert!(first_poll.is_pending(), "ストリームの生成を待つこと");
        }

        // FETCH を発行し直さず、通常のイベント待ちだけで最初の要求が届き、応答を受け取れる。
        let (event, first_id) = tokio::join!(client.next_event(), async {
            let message = peer
                .recv_request_start()
                .await
                .expect("キャンセル前の FETCH を受理できること");
            let ControlMessage::Fetch(fetch) = message else {
                panic!("FETCH が届くこと: {message:?}");
            };
            assert_eq!(
                fetch.track_name.as_slice(),
                b"first",
                "最初の FETCH が届くこと"
            );
            peer.send_request_error(fetch.request_id, REQUEST_DOES_NOT_EXIST, 0, "unknown track")
                .await
                .expect("最初の FETCH に応答できること");
            fetch.request_id
        });
        assert!(
            matches!(
                event.expect("イベントを取得できること"),
                Some(ClientEvent::Session(SessionEvent::RequestErrorReceived {
                    request_id,
                    ..
                })) if request_id == first_id
            ),
            "キャンセル前の FETCH の応答がアプリに届くこと",
        );

        // peer が応答を FIN した後、client の送信方向も FIN するまで駆動する。
        // 次に読めるのが FIN なら、同じストリームには FETCH が重複していない。
        tokio::select! {
            end = peer.recv_request_stream_message(first_id) => {
                let end = end.expect("最初の要求ストリームの終端を読めること");
                assert!(
                    matches!(end, RequestStreamRead::Closed(RequestStreamEnd::Fin)),
                    "同じストリームには重複メッセージではなく FIN が届くこと: {end:?}",
                );
            }
            event = client.next_event() => {
                panic!("FIN の処理中に新たなアプリ向けイベントは届かないこと: {event:?}");
            }
        }

        // 同じ接続上の次の要求を目印にし、別ストリームに最初の FETCH が重複しないことを確認する。
        let second_id = client
            .fetch(namespace, b"second".to_vec(), MessageParameters::new())
            .await
            .expect("次の FETCH を発行できること");
        let message = peer
            .recv_request_start()
            .await
            .expect("次の FETCH を受理できること");
        let ControlMessage::Fetch(fetch) = message else {
            panic!("次の FETCH が届くこと: {message:?}");
        };
        assert_eq!(
            fetch.track_name.as_slice(),
            b"second",
            "次の FETCH が先に届くこと"
        );
        assert_eq!(
            fetch.request_id, second_id,
            "次の FETCH の Request ID が一致すること"
        );
    })
    .await
    .expect("実ピアとの FETCH の往復が制限時間内に完了すること");
}

/// 映像 (subgroup stream) と音声 (datagram) の双方が QMux 経由で届く
///
/// QMux はストリームと DATAGRAM を 1 本のバイトストリームへ多重化するため、両方が
/// 同じ接続で往復できることを実行で固定する。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_carries_subgroup_stream_and_datagram() {
    let (mut peer, _client, mut acceptor, handle) = connect_pair().await;
    let handle = StreamHandle::Qmux(handle);

    // 映像: peer が uni stream を開いて subgroup のバイト列を送る
    let mut send = peer.open_uni_send_stream().await.expect("開けること");
    send.send(b"subgroup".to_vec())
        .await
        .expect("送信できること");
    send.finish().await.expect("終端できること");
    let mut recv = acceptor
        .accept_recv_stream()
        .await
        .expect("受理できること")
        .expect("ストリームがあること");
    match recv.receive_chunk().await.expect("受信できること") {
        RecvChunk::Data(data) => {
            assert_eq!(&data[..], b"subgroup", "subgroup のバイト列が届くこと")
        }
        RecvChunk::End(end) => panic!("データとして受信されること: {end:?}"),
    }

    // 音声: peer から client へ datagram が届く
    peer.send_datagram(b"audio")
        .await
        .expect("datagram を送れること");
    let datagrams = handle
        .recv_datagrams()
        .await
        .expect("datagram を受信できること");
    assert_eq!(
        datagrams,
        vec![Bytes::from_static(b"audio")],
        "送った datagram がそのまま届くこと"
    );

    // 音声: client から peer へ datagram が届く
    handle
        .send_datagram(Bytes::from_static(b"audio-up"))
        .await
        .expect("datagram を送れること");
    let datagrams = peer
        .recv_datagrams()
        .await
        .expect("peer が datagram を受信できること");
    assert_eq!(
        datagrams,
        vec![Bytes::from_static(b"audio-up")],
        "逆向きの datagram も届くこと"
    );

    // 音声: moq-pub の `--datagram-max-size` の既定 1160 の OBJECT_DATAGRAM が往復する。
    // DATAGRAM フレーム全体は 1163 バイトになり、広告した `max_datagram_frame_size`
    // (Record の上限と同じ 16382) に収まる
    let audio_object = vec![0x5a_u8; DEFAULT_DATAGRAM_MAX_SIZE];
    handle
        .send_datagram(Bytes::from(audio_object))
        .await
        .expect("既定の上限の datagram を送れること");
    let datagrams = peer
        .recv_datagrams()
        .await
        .expect("peer が datagram を受信できること");
    assert_eq!(
        datagrams.first().map(Bytes::len),
        Some(DEFAULT_DATAGRAM_MAX_SIZE),
        "既定の上限の datagram が欠落せず届くこと"
    );
}

/// ピアの STOP_SENDING が接続単位の観測と送信ストリームの終端の双方に現れる
///
/// QMux の STOP_SENDING は接続単位の `Connection::recv_stop_sending` で通知される
/// (`SendStream::stopped` は送信と同時に await できない)。設計はこの通知を
/// `spawn_stop_sending` が [`StopSendingObserved`] へ詰め替えて `StopSendingReceiver` へ
/// 流し、`MoqtClient::handle_stop_sending` が QUIC 経路と同じ処理を行う経路を採る。
/// ここでは MoqtClient を介さず QMux 接続を直接使って、その経路と、通知済みのストリームの
/// 送信 API が終端を返すことの両方を確認する。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_peer_stop_sending_ends_the_send_stream() {
    let mut server = QmuxTestPeerServer::start()
        .await
        .expect("サーバーを起動できること");
    let addr = server.local_addr();
    let connect = tokio::spawn(async move {
        let task_monitor = tokio_metrics::TaskMonitor::new();
        connect(addr, "localhost", None, true, &task_monitor).await
    });
    let mut peer = server.accept().await.expect("接続を受理できること");
    let session = connect
        .await
        .expect("接続タスクが終了すること")
        .expect("接続できること");
    let QmuxSession {
        handle,
        mut stop_sending_rx,
        ..
    } = session;
    let handle = StreamHandle::Qmux(handle);

    // client が uni stream を開いて送り、peer が受理して STOP_SENDING を送る
    let mut send = handle.open_send_stream().await.expect("開けること");
    let stream_id = send.stream_id();
    send.send(b"first".to_vec()).await.expect("送信できること");
    let mut recv = peer.accept_recv_stream().await.expect("受理できること");
    recv.stop_sending(STREAM_CANCELLED)
        .await
        .expect("STOP_SENDING を送れること");

    // 接続単位の通知が観測タスクから届く
    let observed = stop_sending_rx.recv().await.expect("観測できること");
    assert_eq!(
        observed.stream_id, stream_id,
        "送信したストリームの ID が届くこと"
    );
    assert_eq!(
        observed.error_code, STREAM_CANCELLED,
        "peer が載せたコードがそのまま届くこと"
    );

    // 通知済みのストリームの送信 API は終端を返す (QUIC 経路の StreamReset と同じ扱い)
    let err = send
        .send(b"second".to_vec())
        .await
        .expect_err("終端として観測されること");
    match err {
        TransportError::StreamReset { error_code } => assert_eq!(
            error_code, STREAM_CANCELLED,
            "peer が載せたコードがそのまま観測されること"
        ),
        other => panic!("StreamReset として観測されること: {other}"),
    }
}

/// 自側の close でドライバと受理タスクが終了し、下位トランスポートが解放される
///
/// shiguredo_tokio_qmux のドライバは、自側の `close` で CONNECTION_CLOSE を送って下位トランスポートの
/// 送信側を shutdown し、ピアの shutdown を linger (既定 3 秒) の上限つきで待って終了する。
/// ドライバが終了すれば [`split_connection`] が起こした受理タスクも `closed()` の観測で
/// 終了し、channel が閉じる (接続と TCP ソケットを握り続けない)。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_close_releases_the_driver_and_accept_tasks() {
    let mut server = QmuxTestPeerServer::start()
        .await
        .expect("サーバーを起動できること");
    let addr = server.local_addr();
    let connect = tokio::spawn(async move {
        let task_monitor = tokio_metrics::TaskMonitor::new();
        connect(addr, "localhost", None, true, &task_monitor).await
    });
    let peer = server.accept().await.expect("接続を受理できること");
    let session = connect
        .await
        .expect("接続タスクが終了すること")
        .expect("接続できること");
    let QmuxSession {
        handle,
        mut uni_rx,
        mut bi_rx,
        mut stop_sending_rx,
    } = session;

    // 自側から close する。ドライバは CONNECTION_CLOSE を送り、下位トランスポートの
    // 送信側を shutdown する
    handle
        .connection()
        .close(0, "test close")
        .expect("close 要求を送れること");

    // ピアは CONNECTION_CLOSE を観測して下位トランスポートを閉じるため、client の
    // ドライバは linger の上限を待たずに終了する
    let reason = tokio::time::timeout(std::time::Duration::from_secs(10), handle.closed())
        .await
        .expect("ドライバが終了すること");
    assert!(
        matches!(reason, shiguredo_qmux::event::CloseReason::Local { .. }),
        "自側の close として観測されること: {reason:?}"
    );

    // 受理タスクと STOP_SENDING の観測タスクは接続の終了で抜け、channel が閉じる
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), uni_rx.recv())
            .await
            .expect("単方向ストリームの受理タスクが終了すること")
            .is_none(),
        "単方向ストリームの受理タスクが終了すること"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), bi_rx.recv())
            .await
            .expect("双方向ストリームの受理タスクが終了すること")
            .is_none(),
        "双方向ストリームの受理タスクが終了すること"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), stop_sending_rx.recv())
            .await
            .expect("STOP_SENDING の観測タスクが終了すること")
            .is_none(),
        "STOP_SENDING の観測タスクが終了すること"
    );

    // ピアは client の CONNECTION_CLOSE を観測する
    match peer.wait_qmux_closed().await.expect("QMux 接続であること") {
        shiguredo_qmux::event::CloseReason::Peer {
            application,
            error_code,
            reason,
        } => {
            assert!(application, "アプリケーションエラーとして観測されること");
            assert_eq!(error_code, 0, "client が載せたコードがそのまま届くこと");
            assert_eq!(
                reason, "test close",
                "client が載せた理由がそのまま届くこと"
            );
        }
        other => panic!("Peer として観測されること: {other:?}"),
    }
}

/// ピアが shutdown しない場合でも close 後にドライバが終了する
///
/// shiguredo_tokio_qmux のドライバは、自側の `close` の後に下位トランスポートの送信側を shutdown し、
/// ピアの shutdown を linger (既定 3 秒) の上限つきで待つ。ピアが CONNECTION_CLOSE を
/// 読まずに shutdown もしない場合、linger が無いとドライバは終了せず、接続と TCP
/// ソケットが残る。ここでは QMux を話さず読み取りもしない peer を立て、linger の上限で
/// ドライバが終了することを固定する。協力的な peer を使う
/// [`qmux_close_releases_the_driver_and_accept_tasks`] だけでは、旧 rev でも通るため
/// この経路を固定できない。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_close_terminates_the_driver_without_peer_shutdown() {
    // QMux を話さない peer。TLS のハンドシェイクだけ応答し、その後の読み取りと
    // shutdown を行わない
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("証明書を生成できること");
    let mut tls_config = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("既定の TLS プロトコルバージョンを構成できること")
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into()),
        )
        .expect("証明書を設定できること");
    tls_config.alpn_protocols = vec![crate::MOQT_PROTOCOL.as_bytes().to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("TCP を待ち受けられること");
    let addr = listener
        .local_addr()
        .expect("待ち受けアドレスを取得できること");
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("接続を受理できること");
        tcp.set_nodelay(true).expect("Nagle を無効化できること");
        // ハンドシェイクだけ応答し、以後は読まずに shutdown もしない
        let tls = acceptor.accept(tcp).await.expect("TLS を受理できること");
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        drop(tls);
    });

    let task_monitor = tokio_metrics::TaskMonitor::new();
    let session = connect_without_peer_parameters(addr, "localhost", None, true, &task_monitor)
        .await
        .expect("接続できること");
    let QmuxSession {
        handle,
        mut uni_rx,
        mut bi_rx,
        mut stop_sending_rx,
    } = session;

    // 自側から close する。ピアは shutdown しないため、ドライバは linger の上限まで待つ
    handle
        .connection()
        .close(0, "peer does not shut down")
        .expect("close 要求を送れること");
    let started = std::time::Instant::now();
    let reason = tokio::time::timeout(std::time::Duration::from_secs(6), handle.closed())
        .await
        .expect("linger の上限でドライバが終了すること");
    assert!(
        matches!(reason, shiguredo_qmux::event::CloseReason::Local { .. }),
        "自側の close として観測されること: {reason:?}"
    );
    assert!(
        started.elapsed() >= shiguredo_tokio_qmux::DEFAULT_LINGER,
        "ピアが shutdown しない場合は linger の上限まで待つこと: {:?}",
        started.elapsed()
    );

    // 受理タスクと STOP_SENDING の観測タスクもドライバの終了で抜ける
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), uni_rx.recv())
            .await
            .expect("単方向ストリームの受理タスクが終了すること")
            .is_none(),
        "単方向ストリームの受理タスクが終了すること"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), bi_rx.recv())
            .await
            .expect("双方向ストリームの受理タスクが終了すること")
            .is_none(),
        "双方向ストリームの受理タスクが終了すること"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), stop_sending_rx.recv())
            .await
            .expect("STOP_SENDING の観測タスクが終了すること")
            .is_none(),
        "STOP_SENDING の観測タスクが終了すること"
    );

    peer.abort();
}

/// 指定した ALPN だけを広告する TCP + TLS のピアを立て、待ち受けアドレスを返す
///
/// ハンドシェイクだけ応答し、QMux を話さない。ALPN の検証 (ハンドシェイクの失敗と
/// 選択結果の確認) だけを目的とするテストが使う。`alpn_protocols` が空の場合は ALPN を
/// 広告しないピアになる。
async fn spawn_tls_peer(alpn_protocols: Vec<Vec<u8>>) -> SocketAddr {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("証明書を生成できること");
    let mut tls_config = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("既定の TLS プロトコルバージョンを構成できること")
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into()),
        )
        .expect("証明書を設定できること");
    tls_config.alpn_protocols = alpn_protocols;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("TCP を待ち受けられること");
    let addr = listener
        .local_addr()
        .expect("待ち受けアドレスを取得できること");
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("接続を受理できること");
        // ALPN が一致しない場合はハンドシェイクが失敗する。ピア側の失敗はテストの対象では
        // ないため、成立した場合だけ接続を保持する
        if let Ok(tls) = acceptor.accept(tcp).await {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            drop(tls);
        }
    });
    addr
}

/// QMux のトランスポートパラメータを送らないピアは成功扱いにしない
///
/// TLS + ALPN だけを話すピアは `moqt-23` を選択できてしまう。QMux の成功判定を
/// TLS + ALPN で止めると、Auto でこのピアが勝って SETUP で失敗する。QMux の
/// パラメータを受信するまで待ち、受信できなければ再試行可能な失敗にすること。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_connect_rejects_peer_without_transport_parameters() {
    let addr = spawn_tls_peer(vec![crate::MOQT_PROTOCOL.as_bytes().to_vec()]).await;
    let started = std::time::Instant::now();
    let error = match connect(
        addr,
        "localhost",
        None,
        true,
        &tokio_metrics::TaskMonitor::new(),
    )
    .await
    {
        Ok(_) => panic!("QMux のパラメータを送らないピアとは接続できないこと"),
        Err(e) => e,
    };
    assert!(
        crate::is_retryable_connect_error(&error),
        "再試行可能な接続失敗として返ること: {error:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "1 秒の待機で打ち切ること (elapsed: {:?})",
        started.elapsed()
    );
}

/// ALPN を選択しないピアとは接続できない
///
/// RFC 7301 §3.1 はサーバーが ALPN を返さないことを許すため、rustls は ALPN 無しの
/// ハンドシェイクを成功させる。draft-ietf-quic-qmux-02 Section 8.1 は ALPN の交渉に
/// 失敗した場合はハンドシェイクを中断することを MUST とするため、選択結果を確かめる。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_connect_rejects_a_peer_without_alpn_selection() {
    let addr = spawn_tls_peer(Vec::new()).await;
    // QmuxSession は Debug ではないため expect_err を使わずに取り出す
    let error = match connect(
        addr,
        "localhost",
        None,
        true,
        &tokio_metrics::TaskMonitor::new(),
    )
    .await
    {
        Ok(_) => panic!("ALPN を選択しないピアとは接続できないこと"),
        Err(e) => e,
    };
    let message = match &error {
        TransportError::Internal(message) => message,
        other => panic!("TransportError::Internal を期待したが {other:?} だった"),
    };
    assert!(
        message.contains("did not negotiate the MOQT ALPN"),
        "ALPN 未選択の error であること: {message}"
    );
}

/// draft 22 の識別子だけを広告するピアとは接続できない
///
/// draft の ALPN は `moqt-` に draft 番号を付けた値であり (draft-ietf-moq-transport-23
/// §6.2)、draft-22 のピアは `moqt-22` しか選択できない。こちらの候補は `moqt-23` だけ
/// なので、ALPN の交渉で失敗し、draft-22 のピアを draft-23 として受け入れない。
#[tokio::test(flavor = "multi_thread")]
async fn qmux_connect_rejects_a_draft_22_peer() {
    let addr = spawn_tls_peer(vec![b"moqt-22".to_vec()]).await;
    // QmuxSession は Debug ではないため expect_err を使わずに取り出す
    let error = match connect(
        addr,
        "localhost",
        None,
        true,
        &tokio_metrics::TaskMonitor::new(),
    )
    .await
    {
        Ok(_) => panic!("draft 22 の識別子しか広告しないピアとは接続できないこと"),
        Err(e) => e,
    };
    assert!(
        matches!(error, TransportError::Transport(_)),
        "TLS ハンドシェイクの失敗として返ること: {error:?}"
    );
}

/// 設定が QUIC 直接接続の上限に相当する量を持つ
#[test]
fn config_has_flow_control_credits() {
    let config = build_config();
    assert_eq!(
        config.initial_max_streams_uni, 10_000,
        "単方向 stream の上限"
    );
    assert_eq!(
        config.initial_max_streams_bidi, 1_000,
        "双方向 stream の上限"
    );
    assert_eq!(config.initial_max_data, 64 * 1024 * 1024, "接続の窓");
    assert_eq!(
        config.max_datagram_frame_size,
        Some(MAX_DATAGRAM_FRAME_SIZE),
        "DATAGRAM を有効にすること"
    );
    // 既定のまま使う値 (max_record_size など) が 0 でないこと
    assert_eq!(
        config.max_record_size,
        shiguredo_qmux::record::DEFAULT_MAX_RECORD_SIZE,
        "Record の上限は既定値のまま使うこと"
    );
}
