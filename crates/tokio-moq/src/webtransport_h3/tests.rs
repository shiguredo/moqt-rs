use super::*;

// HTTP/2 実装と共有する定義を明示的に import する (`super::*` には含まれない)
use crate::webtransport::{
    MAX_BUFFERED_DATAGRAMS, MAX_BUFFERED_STREAMS, SessionPolicy, WT_BUFFERED_STREAM_REJECTED,
    moqt_close_code,
};

/// WT_APPLICATION_ERROR 範囲外のプロトコルエラーコード (draft-ietf-webtrans-http3-16 §9.5)
const WT_SESSION_GONE: u64 = shiguredo_http3::webtransport::ErrorCode::SessionGone as u64;

/// 実 UDP + TLS のループバック接続を待ち受ける。
fn start_h3_loopback_server() -> (
    tobi_quic::Server,
    rustls::pki_types::CertificateDer<'static>,
) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("自己署名証明書を生成できること");
    let cert = certified.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der())
        .expect("秘密鍵を変換できること");
    let mut tls = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("既定の TLS プロトコルバージョンを構成できること")
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .expect("サーバーの TLS 設定を構築できること");
    tls.alpn_protocols = vec![H3_ALPN.to_vec()];
    let server = tobi_quic::Server::builder()
        .with_tls(
            crate::tls::wrap_quic_server_tls_config(Arc::new(tls))
                .expect("QUIC サーバーの TLS 設定を構築できること"),
        )
        .with_io(IoConfig::new(SocketAddr::from(([127, 0, 0, 1], 0))))
        .with_transport(crate::quic::tobi::build_webtransport_transport_config())
        .with_datagram(crate::quic::tobi::datagram_config())
        .with_background_driver(true)
        .start()
        .expect("QUIC サーバーが起動すること");
    (server, cert)
}

/// 実 UDP + TLS 接続上で、制御 / QPACK の送信ハンドルを保持するタスクが
/// 接続中は待機し、ピアが QUIC を閉じたときには終了することを確認する。
#[tokio::test]
async fn h3_critical_streams_are_retained_until_quic_connection_closes() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (mut server, cert) = start_h3_loopback_server();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(cert)
            .expect("クライアントにテスト用の証明書を登録できること");
        let mut client_tls =
            rustls::ClientConfig::builder_with_provider(crate::tls::crypto_provider())
                .with_safe_default_protocol_versions()
                .expect("既定の TLS プロトコルバージョンを構成できること")
                .with_root_certificates(roots)
                .with_no_client_auth();
        client_tls.alpn_protocols = vec![H3_ALPN.to_vec()];
        let client = Client::builder()
            .with_tls(
                crate::tls::wrap_quic_client_tls_config(Arc::new(client_tls))
                    .expect("QUIC クライアントの TLS 設定を構築できること"),
            )
            .with_io(IoConfig::new(SocketAddr::from(([127, 0, 0, 1], 0))))
            .with_transport(crate::quic::tobi::build_webtransport_transport_config())
            .with_background_driver(true)
            .start()
            .expect("QUIC クライアントが起動すること");
        let (connection, peer) = tokio::try_join!(
            client.connect(Connect::new(server.local_addr(), "localhost")),
            server.accept(),
        )
        .expect("QUIC 接続を確立できること");
        let mut streams = Vec::new();
        for _ in 0..3 {
            streams.push(
                connection
                    .open_send_stream_wait()
                    .await
                    .expect("単方向ストリームを開けること"),
            );
        }
        let holding =
            hold_h3_critical_streams(connection, streams.try_into().expect("3 本を保持すること"));
        tokio::pin!(holding);

        // 接続が開いたままの時点で一度 poll し、そこで解放していないことを確かめる。
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(holding.as_mut(), cx).is_pending())
            })
            .await,
            "接続中はクリティカルストリームを保持すること"
        );
        peer.close_application(H3ErrorCode::NoError as u64, &[])
            .await
            .expect("ピアが QUIC 接続を閉じられること");
        holding.await;
    })
    .await
    .expect("ピアの QUIC 終了後に保持処理が完了すること");
}

/// ハンドシェイク中の QUIC ストリームから 1 チャンク読む。
async fn recv_h3_loopback_chunk(recv: &mut tobi_quic::ReceiveStream) -> Bytes {
    let chunk = recv
        .receive_bytes(crate::qmux::READ_BUFFER_SIZE)
        .await
        .expect("QUIC ストリームを読み取れること");
    assert!(!chunk.fin, "ハンドシェイク中はストリームが閉じないこと");
    chunk.data
}

/// QUIC で届いた 1 チャンクを HTTP/3 サーバーの状態機械へ渡す。
async fn feed_h3_loopback(
    h3: &mut shiguredo_http3::ServerConnection,
    recv: &mut tobi_quic::ReceiveStream,
) -> Vec<Event> {
    let data = recv_h3_loopback_chunk(recv).await;
    h3.feed_stream(recv.id(), &data, false)
        .expect("HTTP/3 の状態機械が入力を受理すること");
    h3.drain_events()
        .expect("HTTP/3 のイベントを取得できること")
}

#[tokio::test]
async fn wt_h3_client_sends_moqt_setup_before_peer_setup() {
    use crate::moqt_client::MoqtClient;
    use shiguredo_http3::ServerConnection;
    use shiguredo_http3::webtransport::ConnectResponse;
    use shiguredo_moqt::decoder::MessageDecoder;
    use shiguredo_moqt::message::ControlMessage;
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, SessionState, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    let client_phase = std::cell::Cell::new("WebTransport の接続");
    let peer_phase = std::cell::Cell::new("QUIC の受理");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async {
            let wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            client_phase.set("MOQT SETUP の交換");
            MoqtClient::establish_wt(
                wt,
                "tokio-moq test",
                &[],
                None,
                &tokio_metrics::TaskMonitor::new(),
            )
            .await
            .expect("サーバーの SETUP を受けてセッションが確立すること")
        };
        let peer = async {
            let (handle, acceptor) = server
                .accept()
                .await
                .expect("QUIC 接続を受理できること")
                .split();
            let mut h3 = ServerConnection::new(
                H3Settings::new().enable_webtransport_server(wt_h3_settings()),
            );
            h3.set_webtransport_transport_verified(
                handle.max_datagram_size().await.is_some(),
                handle.peer_supports_reset_stream_at().await,
            )
            .expect("WebTransport の QUIC 前提条件を満たすこと");

            // 先に双方の HTTP/3 SETTINGS を交換して、正規の Extended CONNECT を受理する。
            peer_phase.set("HTTP/3 SETTINGS の交換");
            let mut h3_send = handle
                .open_send_stream_wait()
                .await
                .expect("HTTP/3 の制御ストリームを開けること");
            h3.set_control_stream_id(h3_send.id())
                .expect("制御ストリームを登録できること");
            let (settings, _) = h3
                .take_stream_data(h3_send.id())
                .expect("サーバーの SETTINGS が生成されること");
            h3_send
                .send_all(&settings)
                .await
                .expect("サーバーの SETTINGS を送れること");
            // RFC 9114 §6.2.1 / RFC 9204 §4.2 の制御ストリーム、QPACK encoder、QPACK decoder の
            // 3 本を、暗黙の開設だけでなくピアが実際に種別を読めることで確認する。
            let mut h3_recvs = Vec::new();
            let mut h3_stream_types = Vec::new();
            for _ in 0..3 {
                let mut recv = acceptor
                    .accept_receive_stream()
                    .await
                    .expect("HTTP/3 の初期ストリームを受け取れること");
                let data = recv_h3_loopback_chunk(&mut recv).await;
                let Ok(ClassifiedUniStream::Http3 { stream_type, .. }) =
                    classify_uni_stream_checked(&data)
                else {
                    panic!("HTTP/3 の初期ストリームの種別が届くこと");
                };
                h3_stream_types.push(stream_type);
                h3.feed_stream(recv.id(), &data, false)
                    .expect("HTTP/3 の初期ストリームを受理できること");
                if stream_type == 0x00 {
                    while h3.peer_settings().is_none() {
                        feed_h3_loopback(&mut h3, &mut recv).await;
                    }
                }
                h3_recvs.push(recv);
            }
            h3_stream_types.sort_unstable();
            assert_eq!(
                h3_stream_types,
                [0x00, 0x02, 0x03],
                "制御・QPACK encoder / decoder の 3 種類が届くこと"
            );
            peer_phase.set("CONNECT の受理");
            let (mut connect_send, mut connect_recv) = acceptor
                .accept_bidirectional_stream()
                .await
                .expect("CONNECT ストリームを受け取れること")
                .split();
            let session_id = connect_send.id();
            let mut fields = Vec::new();
            'headers: loop {
                for event in feed_h3_loopback(&mut h3, &mut connect_recv).await {
                    match event {
                        Event::Header { name, value, .. } => fields.push((name, value)),
                        Event::HeadersEnd { .. } => break 'headers,
                        _ => {}
                    }
                }
            }
            let fields: Vec<_> = fields
                .iter()
                .map(|(n, v)| (n.as_slice(), v.as_slice()))
                .collect();
            let request = ConnectRequest::from_headers(&fields)
                .expect("WebTransport の Extended CONNECT が届くこと");
            assert_eq!(
                request.available_protocols,
                [crate::MOQT_PROTOCOL],
                "クライアントが MOQT を提示すること"
            );
            let response = ConnectResponse::new(200)
                .with_protocol(crate::MOQT_PROTOCOL)
                .to_headers()
                .expect("成功レスポンスのヘッダーを作れること");
            h3.send_response(session_id, &response, false)
                .expect("WebTransport セッションを受理できること");
            while let Some((data, _)) = h3.take_stream_data(session_id) {
                connect_send
                    .send_all(&data)
                    .await
                    .expect("CONNECT レスポンスを送れること");
            }

            // サーバーはクライアントの MOQT SETUP が届くまで自分の制御ストリームを開かない。
            // ここでクライアントも受信を先に待つと、どちらも進まずテストがタイムアウトする。
            peer_phase.set("クライアントの MOQT SETUP の受信");
            let mut moqt = Session::new_server(Transport::WebTransport, SetupOptions::new())
                .expect("サーバーの MOQT 状態機械を作れること");
            let mut setup_recv = acceptor
                .accept_receive_stream()
                .await
                .expect("MOQT の制御ストリームを受け取れること");
            let mut decoder = MessageDecoder::new(moqt.local_max_control_message_size());
            let mut stream_type_read = false;
            loop {
                for event in feed_h3_loopback(&mut h3, &mut setup_recv).await {
                    match event {
                        Event::WebTransport(WebTransportEvent::UniStreamOpen {
                            session_id: actual,
                            ..
                        }) => {
                            assert_eq!(actual, session_id, "SETUP は確立したセッションに届くこと")
                        }
                        Event::WebTransport(WebTransportEvent::UniStreamData { data, .. }) => {
                            decoder.push(&data);
                        }
                        _ => {}
                    }
                }
                // 先頭 varint は SETUP メッセージの Type が stream type を兼ねる。
                // peek して検証するだけなので、続く try_decode_message が同じ varint を
                // SETUP の Type として読む。
                if !stream_type_read
                    && let Some(stream_type) = decoder
                        .try_peek_varint()
                        .expect("先頭 varint を peek できること")
                {
                    moqt.recv_control_stream_type(stream_type)
                        .expect("MOQT の制御ストリームであること");
                    stream_type_read = true;
                }
                if stream_type_read
                    && let Some(message) = decoder
                        .try_decode_message()
                        .expect("制御メッセージを復号できること")
                {
                    assert!(
                        matches!(message, ControlMessage::Setup(_)),
                        "先頭は MOQT SETUP であること"
                    );
                    moqt.recv_control(message)
                        .expect("クライアントの SETUP を受理できること");
                    break;
                }
            }
            assert_eq!(
                moqt.state(),
                SessionState::Established,
                "サーバー側の MOQT セッションが確立すること"
            );
            let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
                panic!("サーバーの SETUP が生成されること");
            };
            let mut setup_send = handle
                .open_send_stream_wait()
                .await
                .expect("サーバーの MOQT 制御ストリームを開けること");
            h3.register_local_wt_stream(session_id, setup_send.id())
                .expect("サーバーのストリームを WebTransport に登録できること");
            let mut data = Vec::new();
            StreamHeader::new(session_id)
                .expect("CONNECT の ID が有効であること")
                .encode_unidirectional(&mut data);
            data.extend(
                encode_control_stream_setup(&setup, moqt.peer_control_message_size_limit().bytes())
                    .expect("MOQT SETUP をエンコードできること"),
            );
            setup_send
                .send_all(&data)
                .await
                .expect("サーバーの MOQT SETUP を送れること");

            // クライアントが SETUP を処理するまでストリームを閉じない。
            peer_phase.set("サーバーの MOQT SETUP 送信済み");
            (
                handle,
                h3_send,
                h3_recvs,
                connect_send,
                connect_recv,
                setup_send,
                setup_recv,
            )
        };
        let (_client, (handle, ..)) = tokio::join!(client, peer);
        handle
            .close_application(H3ErrorCode::NoError as u64, &[])
            .await
            .expect("QUIC 接続を閉じられること");
    })
    .await;
    assert!(
        result.is_ok(),
        "双方の MOQT SETUP が完了すること。クライアント: {}、サーバー: {}",
        client_phase.get(),
        peer_phase.get()
    );
}

/// WebTransport over HTTP/3 のループバックテストで、サーバー側のハンドシェイクと
/// クライアント MOQT SETUP の受信までを済ませた状態
///
/// 既存の `wt_h3_client_sends_moqt_setup_before_peer_setup` と同じ手順で、HTTP/3 の
/// SETTINGS 交換と Extended CONNECT の受理、クライアント MOQT 制御ストリームの SETUP
/// 受信までを行う。クライアントが先に SETUP を送る既存の取り決めを保つため、
/// サーバーの MOQT 制御ストリームを開いて `setup_bytes` を送るのは、この状態を
/// 受け取った後にする。
struct H3LoopbackPeer {
    /// QUIC 接続の操作ハンドル (接続終了と STOP_SENDING の観測に使う)
    handle: tobi_quic::Connection,
    /// クライアント開始ストリームの受理 (テストから追加のストリームを受け取る)
    acceptor: tobi_quic::StreamAcceptor,
    /// HTTP/3 サーバーの状態機械
    h3: shiguredo_http3::ServerConnection,
    /// CONNECT ストリーム ID (= WebTransport セッション ID)
    session_id: u64,
    /// サーバーの MOQT SETUP をエンコードしたバイト列
    setup_bytes: Vec<u8>,
    /// クライアントの CONNECT ストリームを受信する半 (終了 capsule の観測に使う)
    connect_recv: tobi_quic::ReceiveStream,
    /// HTTP/3 の制御ストリーム (テスト終了まで開いたままにする)
    _h3_send: tobi_quic::SendStream,
    /// HTTP/3 の初期ストリームの受信半 (テスト終了まで開いたままにする)
    _h3_recvs: Vec<tobi_quic::ReceiveStream>,
    /// クライアントの MOQT 制御ストリームの受信半 (テスト終了まで開いたままにする)
    _setup_recv: tobi_quic::ReceiveStream,
    /// CONNECT ストリームの送信半 (テスト終了まで開いたままにする)
    _connect_send: tobi_quic::SendStream,
}

/// サーバー側で HTTP/3 のハンドシェイクとクライアント MOQT SETUP の受信までを進める
///
/// 制御ストリームより先にデータストリームを送るテストが、実 QUIC / HTTP/3 の接続を
/// 手動で立ち上げるための補助である。クライアントの MOQT 制御ストリームは必ず
/// サーバーの制御ストリームより先に読む。
async fn accept_wt_h3_loopback_peer(server: &mut tobi_quic::Server) -> H3LoopbackPeer {
    use shiguredo_http3::ServerConnection;
    use shiguredo_http3::webtransport::ConnectResponse;
    use shiguredo_moqt::decoder::MessageDecoder;
    use shiguredo_moqt::message::ControlMessage;
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, SessionState, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    let (handle, acceptor) = server
        .accept()
        .await
        .expect("QUIC 接続を受理できること")
        .split();
    let mut h3 =
        ServerConnection::new(H3Settings::new().enable_webtransport_server(wt_h3_settings()));
    h3.set_webtransport_transport_verified(
        handle.max_datagram_size().await.is_some(),
        handle.peer_supports_reset_stream_at().await,
    )
    .expect("WebTransport の QUIC 前提条件を満たすこと");

    // 双方の HTTP/3 SETTINGS を交換する。クライアントから制御・QPACK encoder / decoder の
    // 3 本の単方向ストリームが届くので、種別を確認して h3 層へ渡す。
    let mut h3_send = handle
        .open_send_stream_wait()
        .await
        .expect("HTTP/3 の制御ストリームを開けること");
    h3.set_control_stream_id(h3_send.id())
        .expect("制御ストリームを登録できること");
    let (settings, _) = h3
        .take_stream_data(h3_send.id())
        .expect("サーバーの SETTINGS が生成されること");
    h3_send
        .send_all(&settings)
        .await
        .expect("サーバーの SETTINGS を送れること");
    let mut h3_recvs = Vec::new();
    let mut h3_stream_types = Vec::new();
    for _ in 0..3 {
        let mut recv = acceptor
            .accept_receive_stream()
            .await
            .expect("HTTP/3 の初期ストリームを受け取れること");
        let data = recv_h3_loopback_chunk(&mut recv).await;
        let Ok(ClassifiedUniStream::Http3 { stream_type, .. }) = classify_uni_stream_checked(&data)
        else {
            panic!("HTTP/3 の初期ストリームの種別が届くこと");
        };
        h3_stream_types.push(stream_type);
        h3.feed_stream(recv.id(), &data, false)
            .expect("HTTP/3 の初期ストリームを受理できること");
        if stream_type == 0x00 {
            while h3.peer_settings().is_none() {
                feed_h3_loopback(&mut h3, &mut recv).await;
            }
        }
        h3_recvs.push(recv);
    }
    h3_stream_types.sort_unstable();
    assert_eq!(
        h3_stream_types,
        [0x00, 0x02, 0x03],
        "制御・QPACK encoder / decoder の 3 種類が届くこと"
    );

    // Extended CONNECT を受理し、クライアントが MOQT を提示していることを確認して 200 を返す。
    let (mut connect_send, mut connect_recv) = acceptor
        .accept_bidirectional_stream()
        .await
        .expect("CONNECT ストリームを受け取れること")
        .split();
    let session_id = connect_send.id();
    let mut fields = Vec::new();
    'headers: loop {
        for event in feed_h3_loopback(&mut h3, &mut connect_recv).await {
            match event {
                Event::Header { name, value, .. } => fields.push((name, value)),
                Event::HeadersEnd { .. } => break 'headers,
                _ => {}
            }
        }
    }
    let fields: Vec<_> = fields
        .iter()
        .map(|(n, v)| (n.as_slice(), v.as_slice()))
        .collect();
    let request =
        ConnectRequest::from_headers(&fields).expect("WebTransport の Extended CONNECT が届くこと");
    assert_eq!(
        request.available_protocols,
        [crate::MOQT_PROTOCOL],
        "クライアントが MOQT を提示すること"
    );
    let response = ConnectResponse::new(200)
        .with_protocol(crate::MOQT_PROTOCOL)
        .to_headers()
        .expect("成功レスポンスのヘッダーを作れること");
    h3.send_response(session_id, &response, false)
        .expect("WebTransport セッションを受理できること");
    while let Some((data, _)) = h3.take_stream_data(session_id) {
        connect_send
            .send_all(&data)
            .await
            .expect("CONNECT レスポンスを送れること");
    }

    // クライアントが先に送る MOQT SETUP を制御ストリームから受信する。
    let mut moqt = Session::new_server(Transport::WebTransport, SetupOptions::new())
        .expect("サーバーの MOQT 状態機械を作れること");
    let mut setup_recv = acceptor
        .accept_receive_stream()
        .await
        .expect("MOQT の制御ストリームを受け取れること");
    let mut decoder = MessageDecoder::new(moqt.local_max_control_message_size());
    let mut stream_type_read = false;
    loop {
        for event in feed_h3_loopback(&mut h3, &mut setup_recv).await {
            match event {
                Event::WebTransport(WebTransportEvent::UniStreamOpen {
                    session_id: actual,
                    ..
                }) => assert_eq!(actual, session_id, "SETUP は確立したセッションに届くこと"),
                Event::WebTransport(WebTransportEvent::UniStreamData { data, .. }) => {
                    decoder.push(&data);
                }
                _ => {}
            }
        }
        // 先頭 varint は SETUP メッセージの Type が stream type を兼ねる。
        // peek して検証するだけなので、続く try_decode_message が同じ varint を
        // SETUP の Type として読む。
        if !stream_type_read
            && let Some(stream_type) = decoder
                .try_peek_varint()
                .expect("先頭 varint を peek できること")
        {
            moqt.recv_control_stream_type(stream_type)
                .expect("MOQT の制御ストリームであること");
            stream_type_read = true;
        }
        if stream_type_read
            && let Some(message) = decoder
                .try_decode_message()
                .expect("制御メッセージを復号できること")
        {
            assert!(
                matches!(message, ControlMessage::Setup(_)),
                "先頭は MOQT SETUP であること"
            );
            moqt.recv_control(message)
                .expect("クライアントの SETUP を受理できること");
            break;
        }
    }
    assert_eq!(
        moqt.state(),
        SessionState::Established,
        "サーバー側の MOQT セッションが確立すること"
    );
    let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
        panic!("サーバーの SETUP が生成されること");
    };
    let setup_bytes =
        encode_control_stream_setup(&setup, moqt.peer_control_message_size_limit().bytes())
            .expect("MOQT SETUP をエンコードできること");

    H3LoopbackPeer {
        handle,
        acceptor,
        h3,
        session_id,
        setup_bytes,
        connect_recv,
        _h3_send: h3_send,
        _h3_recvs: h3_recvs,
        _setup_recv: setup_recv,
        _connect_send: connect_send,
    }
}

/// サーバーから WebTransport の単方向ストリームを 1 本開き、ストリームヘッダーと
/// ペイロードを同じ書き込みで送る
///
/// 返した送信ハンドルを drop するとストリームが終端するため、クライアントが読み終わるまで
/// 保持する。FIN を送るかどうかは呼び出し側が決める。
async fn send_wt_h3_uni_stream(
    handle: &tobi_quic::Connection,
    h3: &mut shiguredo_http3::ServerConnection,
    session_id: u64,
    payload: &[u8],
) -> tobi_quic::SendStream {
    let mut send = handle
        .open_send_stream_wait()
        .await
        .expect("単方向ストリームを開けること");
    h3.register_local_wt_stream(session_id, send.id())
        .expect("ローカルの WebTransport ストリームを登録できること");
    let mut data = Vec::new();
    StreamHeader::new(session_id)
        .expect("CONNECT の ID が有効であること")
        .encode_unidirectional(&mut data);
    data.extend_from_slice(payload);
    send.send_all(&data)
        .await
        .expect("WebTransport の単方向ストリームを送れること");
    send
}

/// クライアントが送った CONNECT ストリームを読み、`WT_CLOSE_SESSION` の終了コードと理由を返す
///
/// クライアントが WebTransport セッションを閉じると CONNECT ストリームの DATA フレームに
/// `WT_CLOSE_SESSION` capsule を書いて FIN する。FIN とデータが同じ読み取りで届くことが
/// あるため、FIN を h3 層へ渡しながら `SessionClosed` イベントを待つ。
async fn recv_wt_close_session(
    h3: &mut shiguredo_http3::ServerConnection,
    recv: &mut tobi_quic::ReceiveStream,
) -> (u32, String) {
    loop {
        let chunk = recv
            .receive_bytes(crate::qmux::READ_BUFFER_SIZE)
            .await
            .expect("CONNECT ストリームを読み取れること");
        let feed_result = h3.feed_stream(recv.id(), &chunk.data, chunk.fin);
        let events = h3
            .drain_events()
            .expect("HTTP/3 のイベントを取得できること");
        for event in events {
            if let Event::WebTransport(WebTransportEvent::SessionClosed {
                close_error_code,
                close_message,
                ..
            }) = event
            {
                return (close_error_code, close_message);
            }
        }
        feed_result.expect("HTTP/3 の状態機械が CONNECT ストリームの入力を受理すること");
        assert!(
            !chunk.fin,
            "CONNECT ストリームの FIN までに WT_CLOSE_SESSION が届くこと"
        );
    }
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

/// 受信ストリームが reset されるまで読み、終了コードと Reliable Size を返す
///
/// tobi-quic は `RESET_STREAM_AT` を受信した場合だけ `reliable_size` を `Some` にし、
/// `RESET_STREAM` の場合は `None` にする。自動 reset がどちらを使ったかを区別できる。
async fn recv_until_reset(recv: &mut tobi_quic::ReceiveStream) -> (u64, Option<u64>, Vec<u8>) {
    let mut data = Vec::new();
    loop {
        match recv.receive_bytes(crate::qmux::READ_BUFFER_SIZE).await {
            Ok(chunk) => {
                data.extend_from_slice(&chunk.data);
                assert!(!chunk.fin, "reset より前に FIN が届かないこと");
            }
            Err(tobi_quic::Error::Stream(tobi_quic::StreamError::Reset {
                error_code,
                reliable_size,
                ..
            })) => return (error_code, reliable_size, data),
            Err(error) => panic!("reset を待っていたが別のエラーになった: {error}"),
        }
    }
}

/// FETCH_HEADER ストリームの先頭に置くバイト列を作る
///
/// 型 varint (0x05) と Request ID (0x01)、後続バイトを同じ書き込みに含める。
fn fetch_header_stream_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut bytes);
    shiguredo_moqt::varint::encode(0x01, &mut bytes);
    bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
    bytes
}

/// SUBGROUP ストリームの先頭に置くバイト列を作る
///
/// 型 varint (0x10) と後続バイトを同じ書き込みに含める。
fn subgroup_stream_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    shiguredo_moqt::varint::encode(0x10, &mut bytes);
    bytes.extend_from_slice(b"subgroup-body");
    bytes
}

/// PADDING ストリームの先頭に置くバイト列を作る
fn padding_stream_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    shiguredo_moqt::varint::encode(shiguredo_moqt::stream::PADDING_STREAM_TYPE, &mut bytes);
    bytes.push(0x00);
    bytes
}

/// 未知の単方向ストリーム型 (制御でも既知のデータストリームでもない 0x2F01) のバイト列を作る
fn unknown_stream_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    shiguredo_moqt::varint::encode(0x2F01, &mut bytes);
    bytes.push(0x00);
    bytes
}

/// 制御ストリームより先に到着した FETCH_HEADER / SUBGROUP を SETUP まで保持する
///
/// draft-ietf-moq-transport-23 §6.3 (Session Initialization) は Object を含む単方向
/// ストリームが制御ストリームより先に到着し得るとし、実装は SETUP 完了までデータを
/// バッファできると定める。§6.4.1 (Unidirectional Streams) が `INVALID_STREAM_HEADER`
/// を要求するのは未知のストリーム型の場合であり、既知のデータストリームが先に届いても
/// セッションを閉じないこと、型 varint と同じチャンクで届いた後続バイトを欠落させずに
/// 到着順で `StreamAcceptor::accept_recv_stream` から取り出せることを、実 QUIC /
/// HTTP/3 / WebTransport で確認する。
#[tokio::test]
async fn wt_h3_early_data_streams_before_control_stream_are_held_until_setup() {
    use crate::moqt_client::MoqtClient;

    let client_phase = std::cell::Cell::new("WebTransport の接続");
    let peer_phase = std::cell::Cell::new("QUIC の受理");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async {
            let wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            client_phase.set("MOQT SETUP の交換");
            MoqtClient::establish_wt(
                wt,
                "tokio-moq test",
                &[],
                None,
                &tokio_metrics::TaskMonitor::new(),
            )
            .await
            .expect("データストリームが先に届いてもセッションが確立すること")
        };
        let peer = async {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;

            // 制御ストリームを開く前に、型 varint と後続バイトを同じ書き込みで送る。
            // FETCH_HEADER は Request ID と後続バイトを型 varint に続ける。
            peer_phase.set("FETCH_HEADER の送信");
            let fetch_bytes = fetch_header_stream_bytes();
            let mut fetch_send =
                send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, &fetch_bytes)
                    .await;
            fetch_send
                .finish()
                .await
                .expect("FETCH_HEADER ストリームを終端できること");

            peer_phase.set("SUBGROUP の送信");
            let subgroup_bytes = subgroup_stream_bytes();
            let mut subgroup_send =
                send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, &subgroup_bytes)
                    .await;
            subgroup_send
                .finish()
                .await
                .expect("SUBGROUP ストリームを終端できること");

            peer_phase.set("MOQT SETUP の送信");
            let setup_bytes = peer.setup_bytes.clone();
            let control_send =
                send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, &setup_bytes)
                    .await;
            (peer, control_send, fetch_send, subgroup_send)
        };
        let (client, (peer, _control_send, _fetch_send, _subgroup_send)) =
            tokio::join!(client, peer);
        let (_client, mut acceptor) = client;
        client_phase.set("保持したストリームの取得");

        // 保持したストリームは到着順に返り、型 varint より後ろのバイトも欠落しない。
        let mut fetch = acceptor
            .accept_recv_stream()
            .await
            .expect("FETCH_HEADER ストリームを受理できること")
            .expect("FETCH_HEADER ストリームが保持されていること");
        assert_eq!(
            recv_stream_bytes(&mut fetch).await,
            fetch_header_stream_bytes(),
            "FETCH_HEADER の型 varint と後続バイトが欠落せず、到着順の先頭で返ること"
        );

        let mut subgroup = acceptor
            .accept_recv_stream()
            .await
            .expect("SUBGROUP ストリームを受理できること")
            .expect("SUBGROUP ストリームが保持されていること");
        assert_eq!(
            recv_stream_bytes(&mut subgroup).await,
            subgroup_stream_bytes(),
            "SUBGROUP の型 varint と後続バイトが欠落せず、到着順の次で返ること"
        );

        peer.handle
            .close_application(H3ErrorCode::NoError as u64, &[])
            .await
            .expect("QUIC 接続を閉じられること");
    })
    .await;
    assert!(
        result.is_ok(),
        "先行データストリームがあっても双方の MOQT SETUP が完了すること。クライアント: {}、サーバー: {}",
        client_phase.get(),
        peer_phase.get()
    );
}

/// 制御ストリームより先に届いた PADDING は保持せず `STREAM_CANCELLED` で cancel する
///
/// draft-ietf-moq-transport-23 §11.5.1 (Padding Streams) は受信側が PADDING のデータを
/// すべて破棄し、送受信のどちらの端点もいつでも cancel できると定める。§6.3 のとおり
/// セッションを閉じずに制御ストリームの受理を続け、PADDING を `StreamAcceptor` に保持せず、
/// peer が STOP_SENDING を `STREAM_CANCELLED` (0x1) に対応するコードで観測できることを、
/// 実 QUIC / HTTP/3 / WebTransport で確認する。
#[tokio::test]
async fn wt_h3_early_padding_stream_is_cancelled_before_control_stream() {
    use crate::moqt_client::MoqtClient;
    use shiguredo_moqt::error::STREAM_CANCELLED;

    let client_phase = std::cell::Cell::new("WebTransport の接続");
    let peer_phase = std::cell::Cell::new("QUIC の受理");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async {
            let wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            client_phase.set("MOQT SETUP の交換");
            MoqtClient::establish_wt(
                wt,
                "tokio-moq test",
                &[],
                None,
                &tokio_metrics::TaskMonitor::new(),
            )
            .await
            .expect("PADDING を cancel してセッションが確立すること")
        };
        let peer = async {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;

            // 制御ストリームより先に PADDING を送る。クライアントが cancel するまで
            // 送信ハンドルは drop しない (FIN を送らない)。
            peer_phase.set("PADDING の送信");
            let padding_bytes = padding_stream_bytes();
            let padding_send = send_wt_h3_uni_stream(
                &peer.handle,
                &mut peer.h3,
                peer.session_id,
                &padding_bytes,
            )
            .await;
            let padding_stream_id = padding_send.id();

            // PADDING が処理されたことを STOP_SENDING で確認してから制御ストリームを
            // 開く。これにより PADDING が制御ストリームより先に受理される順序を固定する。
            peer_phase.set("PADDING の STOP_SENDING の観測");
            let (observed_stream_id, wire_error_code) = peer
                .handle
                .accept_stop_sending()
                .await
                .expect("PADDING の STOP_SENDING を観測できること");
            assert_eq!(
                observed_stream_id, padding_stream_id,
                "PADDING ストリームが STOP_SENDING の対象になること"
            );
            // クライアントが送る wire のコードは WebTransport over HTTP/3 §4.4 の remap 後
            // であり、受信側で MOQT のコードへ戻して STREAM_CANCELLED と照合する。
            assert_eq!(
                wt_stop_sending_error_code(wire_error_code),
                Some(STREAM_CANCELLED),
                "STOP_SENDING のエラーコードが STREAM_CANCELLED (0x1) に戻ること (wire コード {wire_error_code:#x})"
            );

            peer_phase.set("MOQT SETUP の送信");
            let setup_bytes = peer.setup_bytes.clone();
            let control_send = send_wt_h3_uni_stream(
                &peer.handle,
                &mut peer.h3,
                peer.session_id,
                &setup_bytes,
            )
            .await;

            // PADDING が保持されていないことを確かめるため、SETUP 後に新しい
            // FETCH_HEADER ストリームを送る。保持されていれば最初の accept で PADDING が
            // 返り、この FETCH_HEADER と一致しない。
            peer_phase.set("SETUP 後の FETCH_HEADER の送信");
            let fetch_bytes = fetch_header_stream_bytes();
            let mut fetch_send = send_wt_h3_uni_stream(
                &peer.handle,
                &mut peer.h3,
                peer.session_id,
                &fetch_bytes,
            )
            .await;
            fetch_send
                .finish()
                .await
                .expect("FETCH_HEADER ストリームを終端できること");
            (
                peer,
                control_send,
                padding_send,
                fetch_send,
            )
        };
        let (client, (peer, _control_send, _padding_send, _fetch_send)) =
            tokio::join!(client, peer);
        let (_client, mut acceptor) = client;
        client_phase.set("保持されていない PADDING の確認");

        let mut fetch = acceptor
            .accept_recv_stream()
            .await
            .expect("FETCH_HEADER ストリームを受理できること")
            .expect("SETUP 後の FETCH_HEADER が受理できること");
        assert_eq!(
            recv_stream_bytes(&mut fetch).await,
            fetch_header_stream_bytes(),
            "PADDING を保持せず、SETUP 後の FETCH_HEADER が最初に返ること"
        );

        peer.handle
            .close_application(H3ErrorCode::NoError as u64, &[])
            .await
            .expect("QUIC 接続を閉じられること");
    })
    .await;
    assert!(
        result.is_ok(),
        "PADDING を cancel して双方の MOQT SETUP が完了すること。クライアント: {}、サーバー: {}",
        client_phase.get(),
        peer_phase.get()
    );
}

/// 制御ストリームより先に届いた未知のストリーム型は `INVALID_STREAM_HEADER` で閉じる
///
/// draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams) は未知の単方向ストリーム型を
/// 受信した peer が `INVALID_STREAM_HEADER` (0x200) でセッションを閉じることを MUST と
/// 定める。制御ストリームを開く前に未知の型 (0x2F01) を送り、クライアントの
/// `establish_wt` が未知のストリーム型として失敗し、peer が `SessionClosed` で
/// `INVALID_STREAM_HEADER` と終了理由を観測することを、実 QUIC / HTTP/3 /
/// WebTransport で確認する。
#[tokio::test]
async fn wt_h3_unknown_stream_type_before_control_stream_closes_with_invalid_stream_header() {
    use crate::moqt_client::MoqtClient;
    use shiguredo_moqt::error::SESSION_INVALID_STREAM_HEADER;

    let client_phase = std::cell::Cell::new("WebTransport の接続");
    let peer_phase = std::cell::Cell::new("QUIC の受理");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async {
            let wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            client_phase.set("未知のストリーム型の受信");
            let result = MoqtClient::establish_wt(
                wt,
                "tokio-moq test",
                &[],
                None,
                &tokio_metrics::TaskMonitor::new(),
            )
            .await;
            let Err(error) = result else {
                panic!("未知のストリーム型を受けたらセッション確立が失敗すること");
            };
            error
        };
        let peer = async {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;

            // 制御ストリームは開かず、未知のストリーム型だけを送る。
            peer_phase.set("未知のストリーム型の送信");
            let unknown_bytes = unknown_stream_bytes();
            let unknown_send =
                send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, &unknown_bytes)
                    .await;

            peer_phase.set("クライアントの INVALID_STREAM_HEADER 終了の観測");
            let (close_error_code, close_message) =
                recv_wt_close_session(&mut peer.h3, &mut peer.connect_recv).await;
            (peer, unknown_send, close_error_code, close_message)
        };
        let (client_error, (peer, _unknown_send, close_error_code, close_message)) =
            tokio::join!(client, peer);
        client_phase.set("終了コードと理由の確認");
        assert_eq!(
            u64::from(close_error_code),
            SESSION_INVALID_STREAM_HEADER,
            "クライアントが INVALID_STREAM_HEADER (0x200) でセッションを閉じること"
        );
        assert!(
            close_message.contains("unknown unidirectional stream type 0x2f01"),
            "peer が観測した終了理由が未知のストリーム型であること: {close_message:?}"
        );
        assert!(
            matches!(&client_error, TransportError::Internal(_)),
            "未知のストリーム型でセッション確立が失敗すること: {client_error:?}"
        );
        assert!(
            client_error
                .to_string()
                .contains("unknown unidirectional stream type 0x2f01"),
            "失敗理由が未知のストリーム型であること: {client_error}"
        );

        // クライアントが接続を閉じるため、サーバーからは close を送らず終了を待つ。
        let _ = peer.handle.closed().await;
    })
    .await;
    assert!(
        result.is_ok(),
        "未知のストリーム型でクライアントが INVALID_STREAM_HEADER で閉じること。クライアント: {}、サーバー: {}",
        client_phase.get(),
        peer_phase.get()
    );
}

/// サーバー開始 bidi の不正 signal は H3_STREAM_CREATION_ERROR で接続を閉じる
///
/// draft-ietf-webtrans-http3-17 §4.3 はサーバー開始の双方向ストリームを signal 0x41 +
/// session ID で始まると定める。RFC 9114 §6.1 は拡張が定義しないサーバー開始の双方向
/// ストリームを H3_STREAM_CREATION_ERROR で接続エラーにすることを MUST とする。
/// 実 QUIC / HTTP/3 / WebTransport で、0x41 でない signal を受けたクライアントが
/// H3_STREAM_CREATION_ERROR (0x103) で接続を閉じることを確認する。
#[tokio::test]
async fn wt_h3_invalid_bidi_signal_closes_with_stream_creation_error() {
    use crate::moqt_client::MoqtClient;

    let client_phase = std::cell::Cell::new("WebTransport の接続");
    let peer_phase = std::cell::Cell::new("QUIC の受理");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let (established_tx, established_rx) = tokio::sync::oneshot::channel();
        let client_phase_ref = &client_phase;
        let client = async move {
            let wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            client_phase_ref.set("MOQT SETUP の交換");
            let client = MoqtClient::establish_wt(
                wt,
                "tokio-moq test",
                &[],
                None,
                &tokio_metrics::TaskMonitor::new(),
            )
            .await
            .expect("サーバーの SETUP を受けてセッションが確立すること");
            let _ = established_tx.send(());
            client
        };
        let peer_phase_ref = &peer_phase;
        let peer = async move {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;

            peer_phase_ref.set("サーバーの MOQT SETUP の送信");
            let setup_bytes = peer.setup_bytes.clone();
            let setup_send =
                send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, &setup_bytes)
                    .await;

            established_rx
                .await
                .expect("クライアントの MOQT SETUP 完了を受け取れること");

            peer_phase_ref.set("不正 signal の双方向ストリームの送信");
            let stream = peer
                .handle
                .open_bidirectional_stream_wait()
                .await
                .expect("サーバーが双方向ストリームを開けること");
            let (mut send, _recv) = stream.split();
            send.send_all(&[0x00])
                .await
                .expect("0x41 でない signal を送れること");

            peer_phase_ref.set("クライアントの H3_STREAM_CREATION_ERROR 終了の観測");
            let close =
                tokio::time::timeout(std::time::Duration::from_secs(5), peer.handle.closed())
                    .await
                    .expect("クライアントが接続を閉じること")
                    .expect("QUIC 接続の終了理由を観測できること");
            let code = match close {
                tobi_quic::ConnectionError::Application { code, .. } => code,
                other => panic!("アプリケーションエラーで閉じること: {other:?}"),
            };
            (peer, setup_send, send, code)
        };
        let (_client, (peer, _setup_send, _bidi_send, code)) = tokio::join!(client, peer);
        assert_eq!(
            code,
            H3ErrorCode::StreamCreationError.code(),
            "不正 signal の双方向ストリームは H3_STREAM_CREATION_ERROR (0x103) で閉じること"
        );
        let _ = peer;
    })
    .await;
    assert!(
        result.is_ok(),
        "不正 signal の双方向ストリームでクライアントが H3_STREAM_CREATION_ERROR で閉じること。クライアント: {}、サーバー: {}",
        client_phase.get(),
        peer_phase.get()
    );
}

/// WebTransport H3 の自動 reset は RESET_STREAM_AT を使い、Reliable Size はヘッダー長 +
/// アプリ指定 offset になる
///
/// draft-ietf-webtrans-http3-17 §4.4: 「WebTransport implementations MUST use the
/// RESET_STREAM_AT frame ... when resetting a WebTransport data stream, with a Reliable Size set
/// to the size of the WebTransport header on that stream plus any offset provided by the
/// application」。
/// STOP_SENDING 応答、未終端ストリームの drop、明示 reset の 3 経路を実 QUIC / HTTP/3 /
/// WebTransport で確認する。
#[tokio::test]
async fn wt_h3_auto_reset_uses_reset_stream_at_with_header_prefix() {
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");

            // accept_wt_h3_loopback_peer はクライアントの MOQT SETUP を待つため、
            // WtSession を MOQT に引き渡さず、制御ストリームへ SETUP だけを送る。
            let mut moqt = Session::new_client(Transport::WebTransport, SetupOptions::new())
                .expect("クライアントの MOQT 状態機械を作れること");
            let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
                panic!("クライアントの SETUP が生成されること");
            };
            let setup_bytes = encode_control_stream_setup(
                &setup,
                moqt.peer_control_message_size_limit().bytes(),
            )
            .expect("MOQT SETUP をエンコードできること");
            let mut control = wt
                .open_uni_stream()
                .await
                .expect("MOQT 制御ストリームを開けること");
            control
                .send(Bytes::from(setup_bytes))
                .await
                .expect("クライアントの MOQT SETUP を送れること");

            // STOP_SENDING 応答で自動 reset されるストリーム
            let stop_sending_stream = wt
                .open_uni_stream()
                .await
                .expect("STOP_SENDING 用のストリームを開けること");
            // drop で自動 reset されるストリーム
            let dropped_stream = wt
                .open_uni_stream()
                .await
                .expect("drop 用のストリームを開けること");
            drop(dropped_stream);
            // 明示 reset のストリーム
            let mut explicit_stream = wt
                .open_uni_stream()
                .await
                .expect("明示 reset 用のストリームを開けること");
            explicit_stream
                .send(Bytes::from_static(b"abcd"))
                .await
                .expect("明示 reset 用のデータを送れること");
            explicit_stream
                .reset(0x1, Some(2))
                .await
                .expect("明示 reset を送れること");
            // drop で自動 reset される双方向ストリーム (open_bi_stream 経路)
            let bidi_stream = wt
                .open_bi_stream()
                .await
                .expect("双方向ストリームを開けること");
            let (bidi_send, bidi_recv) = bidi_stream.into_parts();
            drop(bidi_send);
            (
                wt,
                control,
                stop_sending_stream,
                explicit_stream,
                bidi_recv,
            )
        };
        let peer = async move {
            let peer = accept_wt_h3_loopback_peer(&mut server).await;
            let mut expected_header = Vec::new();
            StreamHeader::new(peer.session_id)
                .expect("CONNECT の ID が有効であること")
                .encode_unidirectional(&mut expected_header);
            let expected_header_len = expected_header.len() as u64;
            let mut expected_bidi_header = Vec::new();
            StreamHeader::new(peer.session_id)
                .expect("CONNECT の ID が有効であること")
                .encode_bidirectional(&mut expected_bidi_header);
            let expected_bidi_header_len = expected_bidi_header.len() as u64;

            // 1 本目: STOP_SENDING 応答による自動 reset
            let mut stop_recv = peer
                .acceptor
                .accept_receive_stream()
                .await
                .expect("STOP_SENDING 用のストリームを受理できること");
            stop_recv
                .stop_sending(0x1)
                .await
                .expect("STOP_SENDING を送れること");
            let (_code, reliable_size, data) = recv_until_reset(&mut stop_recv).await;
            assert_eq!(
                reliable_size,
                Some(expected_header_len),
                "STOP_SENDING 応答の RESET_STREAM_AT が WebTransport ヘッダー長を Reliable Size にすること"
            );
            assert!(
                data.starts_with(&expected_header),
                "reset 前に WebTransport ヘッダーが届くこと"
            );

            // 2 本目: drop による自動 reset
            let mut drop_recv = peer
                .acceptor
                .accept_receive_stream()
                .await
                .expect("drop 用のストリームを受理できること");
            let (_code, reliable_size, data) = recv_until_reset(&mut drop_recv).await;
            assert_eq!(
                reliable_size,
                Some(expected_header_len),
                "drop 時の RESET_STREAM_AT が WebTransport ヘッダー長を Reliable Size にすること"
            );
            assert!(
                data.starts_with(&expected_header),
                "reset 前に WebTransport ヘッダーが届くこと"
            );

            // 3 本目: 明示 reset はヘッダー長 + アプリ指定 offset になる
            let mut explicit_recv = peer
                .acceptor
                .accept_receive_stream()
                .await
                .expect("明示 reset 用のストリームを受理できること");
            let (_code, reliable_size, data) = recv_until_reset(&mut explicit_recv).await;
            assert_eq!(
                reliable_size,
                Some(expected_header_len + 2),
                "明示 reset の Reliable Size がヘッダー長 + offset になること"
            );
            assert!(
                data.starts_with(&expected_header),
                "reset 前に WebTransport ヘッダーが届くこと"
            );

            // 4 本目: 双方向ストリームの drop による自動 reset
            let bidi_stream = peer
                .acceptor
                .accept_bidirectional_stream()
                .await
                .expect("双方向ストリームを受理できること");
            let (_bidi_send, mut bidi_recv) = bidi_stream.split();
            let (_code, reliable_size, data) = recv_until_reset(&mut bidi_recv).await;
            assert_eq!(
                reliable_size,
                Some(expected_bidi_header_len),
                "双方向ストリームの drop 時の RESET_STREAM_AT が WebTransport ヘッダー長を Reliable Size にすること"
            );
            assert!(
                data.starts_with(&expected_bidi_header),
                "reset 前に WebTransport の双方向ヘッダーが届くこと"
            );
            peer
        };
        let (_client, _peer) = tokio::join!(client, peer);
    })
    .await;
    assert!(
        result.is_ok(),
        "STOP_SENDING 応答、drop、明示 reset が RESET_STREAM_AT を使うこと"
    );
}

/// バッファ上限を超えた単方向ストリームを WT_BUFFERED_STREAM_REJECTED で拒否する
///
/// draft-ietf-webtrans-http3-17 §4.6: 「When the number of buffered streams is exceeded, a
/// stream MUST be closed by sending a RESET_STREAM and/or STOP_SENDING with the
/// WT_BUFFERED_STREAM_REJECTED error code.」
/// クライアントは uni_rx を取り出さず、上限までチャネルへ滞留させる。上限を超えた
/// ストリームが STOP_SENDING で拒否されることをサーバー側で観測する。
#[tokio::test]
async fn wt_h3_rejects_buffered_uni_streams_when_channel_is_full() {
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            // accept_wt_h3_loopback_peer はクライアントの MOQT SETUP を待つため、
            // WtSession を MOQT に引き渡さず、制御ストリームへ SETUP だけを送る。
            let mut moqt = Session::new_client(Transport::WebTransport, SetupOptions::new())
                .expect("クライアントの MOQT 状態機械を作れること");
            let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
                panic!("クライアントの SETUP が生成されること");
            };
            let setup_bytes =
                encode_control_stream_setup(&setup, moqt.peer_control_message_size_limit().bytes())
                    .expect("MOQT SETUP をエンコードできること");
            let mut control = wt
                .open_uni_stream()
                .await
                .expect("MOQT 制御ストリームを開けること");
            control
                .send(Bytes::from(setup_bytes))
                .await
                .expect("クライアントの MOQT SETUP を送れること");
            // uni_rx を取り出さないため、ストリームは上限までチャネルへ滞留する
            let _ = done_rx.await;
            (wt, control)
        };
        let peer = async move {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;
            let mut sends = Vec::new();
            for _ in 0..MAX_BUFFERED_STREAMS {
                sends.push(
                    send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, b"queued")
                        .await,
                );
            }
            let rejected =
                send_wt_h3_uni_stream(&peer.handle, &mut peer.h3, peer.session_id, b"rejected")
                    .await;
            let rejected_id = rejected.id();
            let (observed_id, error_code) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                peer.handle.accept_stop_sending(),
            )
            .await
            .expect("STOP_SENDING が届くこと")
            .expect("STOP_SENDING を観測できること");
            assert_eq!(
                observed_id, rejected_id,
                "上限を超えたストリームが STOP_SENDING の対象になること"
            );
            assert_eq!(
                error_code, WT_BUFFERED_STREAM_REJECTED,
                "WT_BUFFERED_STREAM_REJECTED で拒否すること"
            );
            let _ = done_tx.send(());
            (peer, sends, rejected)
        };
        let (_client, (peer, _sends, _rejected)) = tokio::join!(client, peer);
        let _ = peer;
    })
    .await;
    assert!(
        result.is_ok(),
        "上限を超えた単方向ストリームが WT_BUFFERED_STREAM_REJECTED で拒否されること"
    );
}

/// バッファ上限を超えた双方向ストリームを WT_BUFFERED_STREAM_REJECTED で拒否する
///
/// draft-ietf-webtrans-http3-17 §4.6 の MUST に従い、双方向ストリームは受信方向を
/// STOP_SENDING、送信方向を RESET_STREAM (RESET_STREAM_AT 対応時は Reliable Size 0) で
/// 閉じる。クライアントは bi_rx を取り出さず、上限までチャネルへ滞留させる。
#[tokio::test]
async fn wt_h3_rejects_buffered_bidi_streams_when_channel_is_full() {
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            let mut moqt = Session::new_client(Transport::WebTransport, SetupOptions::new())
                .expect("クライアントの MOQT 状態機械を作れること");
            let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
                panic!("クライアントの SETUP が生成されること");
            };
            let setup_bytes =
                encode_control_stream_setup(&setup, moqt.peer_control_message_size_limit().bytes())
                    .expect("MOQT SETUP をエンコードできること");
            let mut control = wt
                .open_uni_stream()
                .await
                .expect("MOQT 制御ストリームを開けること");
            control
                .send(Bytes::from(setup_bytes))
                .await
                .expect("クライアントの MOQT SETUP を送れること");
            // bi_rx を取り出さないため、ストリームは上限までチャネルへ滞留する
            let _ = done_rx.await;
            (wt, control)
        };
        let peer = async move {
            let peer = accept_wt_h3_loopback_peer(&mut server).await;
            let mut header = Vec::new();
            StreamHeader::new(peer.session_id)
                .expect("CONNECT の ID が有効であること")
                .encode_bidirectional(&mut header);
            let mut sends = Vec::new();
            let mut recvs = Vec::new();
            for _ in 0..MAX_BUFFERED_STREAMS {
                let stream = peer
                    .handle
                    .open_bidirectional_stream_wait()
                    .await
                    .expect("サーバーが双方向ストリームを開けること");
                let (mut send, recv) = stream.split();
                let mut data = header.clone();
                data.extend_from_slice(b"queued");
                send.send_all(&data)
                    .await
                    .expect("WebTransport の双方向ストリームを送れること");
                sends.push(send);
                recvs.push(recv);
            }
            let stream = peer
                .handle
                .open_bidirectional_stream_wait()
                .await
                .expect("サーバーが上限超過の双方向ストリームを開けること");
            let (mut rejected_send, mut rejected_recv) = stream.split();
            let mut data = header.clone();
            data.extend_from_slice(b"rejected");
            rejected_send
                .send_all(&data)
                .await
                .expect("上限超過の双方向ストリームを送れること");
            let rejected_id = rejected_send.id();
            let (observed_id, error_code) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                peer.handle.accept_stop_sending(),
            )
            .await
            .expect("STOP_SENDING が届くこと")
            .expect("STOP_SENDING を観測できること");
            assert_eq!(
                observed_id, rejected_id,
                "上限を超えた双方向ストリームが STOP_SENDING の対象になること"
            );
            assert_eq!(
                error_code, WT_BUFFERED_STREAM_REJECTED,
                "受信方向を WT_BUFFERED_STREAM_REJECTED で拒否すること"
            );
            let (reset_code, reliable_size, _data) = recv_until_reset(&mut rejected_recv).await;
            assert_eq!(
                reset_code, WT_BUFFERED_STREAM_REJECTED,
                "送信方向を WT_BUFFERED_STREAM_REJECTED で reset すること"
            );
            assert_eq!(
                reliable_size,
                Some(0),
                "RESET_STREAM_AT の Reliable Size がヘッダーを含まない 0 になること"
            );
            let _ = done_tx.send(());
            (peer, sends, recvs, rejected_send)
        };
        let (_client, (peer, _sends, _recvs, _rejected_send)) = tokio::join!(client, peer);
        let _ = peer;
    })
    .await;
    assert!(
        result.is_ok(),
        "上限を超えた双方向ストリームが WT_BUFFERED_STREAM_REJECTED で拒否されること"
    );
}

/// 予約コードポイント (0x1f * N + 0x21) のうち WT_APPLICATION_ERROR 範囲に入る最初の値
///
/// draft-ietf-webtrans-http3-16 §4.4 は予約コードポイントをアプリケーションエラーコードの
/// remap 対象外とする。`ApplicationErrorCode::to_http3_code` は `n / 0x1e` の加算で
/// 予約コードポイントを飛ばすため、変換結果がこの値になることはない。
fn first_reserved_code_point_in_range() -> u64 {
    let base = ApplicationErrorCode::FIRST - 0x21;
    base.next_multiple_of(0x1f) + 0x21
}

/// `tracing::warn!` のメッセージを記録するテスト用サブスクライバ
///
/// 観測専用であり、変換関数の処理や戻り値には関与しない (テスト対象を置き換えない)。
/// 記録した warn はスレッドごとに分けて取り出すため、他のテストと並行して実行しても
/// 干渉しない。
struct WarnRecorder;

/// 記録した warn (どのスレッドが記録したかとメッセージ)
static WARN_MESSAGES: StdMutex<Vec<(std::thread::ThreadId, String)>> = StdMutex::new(Vec::new());

impl tracing::Subscriber for WarnRecorder {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut collector = MessageCollector::default();
        event.record(&mut collector);
        WARN_MESSAGES
            .lock()
            .expect("warn のメッセージを記録できること")
            .push((std::thread::current().id(), collector.message));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// `tracing` のイベントから `message` フィールドを取り出す
#[derive(Default)]
struct MessageCollector {
    message: String,
}

impl tracing::field::Visit for MessageCollector {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

/// 記録用のサブスクライバをプロセスに 1 度だけ設置する
///
/// `tracing` は callsite ごとの interest をプロセス全体でキャッシュする。購読者が居ない
/// スレッドが同じ callsite に到達するとその callsite の interest が `never` になり、
/// 以降その callsite のイベントは配送されない。スコープ付きサブスクライバ
/// (`tracing::subscriber::with_default`) では、並行実行される他のテストが同じ callsite を
/// 通るたびにこの状態が作り直されるため、warn を取りこぼして実行のたびに結果が変わる。
/// プロセスに 1 度だけグローバルなサブスクライバを設置し、interest が `never` に
/// ならないようにする。
fn install_warn_recorder() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // 既にグローバルなサブスクライバがある場合は記録できないため、そのまま進める
        let _ = tracing::subscriber::set_global_default(WarnRecorder);
    });
}

/// 現在のスレッドが記録した warn を取り出す
fn take_recorded_warns() -> Vec<String> {
    let thread_id = std::thread::current().id();
    let mut recorded = WARN_MESSAGES
        .lock()
        .expect("warn のメッセージを取得できること");
    let mut taken = Vec::new();
    recorded.retain(|(id, message)| {
        if *id == thread_id {
            taken.push(message.clone());
            false
        } else {
            true
        }
    });
    taken
}

/// warn を記録するサブスクライバを設置して関数を実行し、結果と記録内容を返す
fn with_warn_recorder<T>(f: impl FnOnce() -> T) -> (T, usize, Vec<String>) {
    install_warn_recorder();
    // 呼び出し前に残った記録を捨て、この実行で出た warn だけを対象にする
    let _ = take_recorded_warns();
    let returned = f();
    let messages = take_recorded_warns();
    (returned, messages.len(), messages)
}

/// 1024 バイト以下はそのまま返す
#[test]
fn truncate_close_session_message_keeps_short_message() {
    assert_eq!(truncate_close_session_message("ok"), "ok");
    assert_eq!(
        truncate_close_session_message(&"a".repeat(1024)).len(),
        1024
    );
}

/// ASCII のみで 1024 を超える場合はちょうど 1024 バイトに切る
#[test]
fn truncate_close_session_message_cuts_ascii_at_limit() {
    let message = "a".repeat(1025);
    let truncated = truncate_close_session_message(&message);
    assert_eq!(truncated.len(), 1024);
    assert!(truncated.is_char_boundary(truncated.len()));
}

/// 1024 バイト境界がマルチバイト文字の途中になる場合は文字境界まで戻す
///
/// draft-ietf-webtrans-http3-16 §6: truncate は UTF-8 character boundary で行う MUST。
#[test]
fn truncate_close_session_message_respects_utf8_boundary() {
    // 'あ' は 3 バイト。1022 バイトの ASCII の直後に置くと 1024 が文字の途中になる
    let mut message = "a".repeat(1022);
    message.push('あ'); // bytes 1022..1025
    message.push('あ');
    let truncated = truncate_close_session_message(&message);
    assert_eq!(truncated.len(), 1022);
    assert!(truncated.is_char_boundary(truncated.len()));
    assert!(!truncated.contains('あ'));
}

// -----------------------------------------------------------------------
// h3 層が返す接続エラーの切り分け (RFC 9114 §8 / §6.2.1 / RFC 9297 §2.1)
// -----------------------------------------------------------------------

/// テストが h3 層へ流す制御ストリームの ID (server-initiated unidirectional)
///
/// クライアントが開始する単方向ストリームは 0x02、サーバーが開始するものは 0x03 である
/// (RFC 9000 §2.1)。
const SERVER_CONTROL_STREAM_ID: u64 = 3;

/// テストが使う WebTransport セッション ID
///
/// session ID はセッションを確立した CONNECT stream の ID である (draft-ietf-webtrans-http3-16
/// §4.5)。0x00 は client-initiated bidirectional stream の最小の ID である。
const TEST_SESSION_ID: u64 = 0;

/// テストが使うローカル設定を作る
///
/// `is_wt_fully_negotiated()` はローカルとピアの双方が WebTransport と H3 Datagram を
/// 有効にしていることを要求するため、本番と同じ `enable_webtransport_client` を使う。
fn test_local_settings() -> H3Settings {
    H3Settings::default().enable_webtransport_client(wt_h3_settings())
}

/// テストが peer (サーバー) として流す SETTINGS を作る
///
/// サーバーは `ENABLE_CONNECT_PROTOCOL` を広告し、draft-17 の
/// `SETTINGS_WT_ENABLED` (`0x20b8933b`) も広告する (draft-ietf-webtrans-http3-17
/// §3.1 / §7.1)。h3 層と同じ `enable_webtransport_server` で構築する。
fn test_peer_settings() -> H3Settings {
    H3Settings::default().enable_webtransport_server(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1)),
    )
}

/// 旧 codepoint (draft-15 / 16) だけを広告する peer の SETTINGS
fn test_peer_settings_legacy_codepoint() -> H3Settings {
    H3Settings::default().enable_webtransport_server(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled(shiguredo_http3::VarInt::from_static(1)),
    )
}

/// 旧 codepoint と新 codepoint の両方を広告する peer の SETTINGS
fn test_peer_settings_both() -> H3Settings {
    H3Settings::default().enable_webtransport_server(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled(shiguredo_http3::VarInt::from_static(1))
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1)),
    )
}

/// peer の制御ストリームとして流すバイト列を作る
///
/// 制御ストリームはストリームタイプ 0x00 で始まり、最初のフレームが SETTINGS でなければ
/// ならない (RFC 9114 §6.2.1)。フレームは依存 crate の公開エンコーダで組み立てる
/// (テストのために wire 表現を手書きしない)。
fn peer_control_stream_bytes(settings: &H3Settings) -> Vec<u8> {
    let mut data = vec![0x00];
    data.extend_from_slice(&frame_bytes(&shiguredo_http3::Frame::Settings(
        shiguredo_http3::frame::SettingsPayload::from_settings(settings),
    )));
    data
}

/// SETTINGS 以外のフレーム 1 つだけを流す制御ストリームのバイト列を作る
///
/// RFC 9114 §6.2.1: 制御ストリームの最初のフレームが SETTINGS 以外なら
/// H3_MISSING_SETTINGS の接続エラーである。GOAWAY は制御ストリームで送受信できる
/// フレームであり (RFC 9114 §7.2.6)、形式が不正なフレームと区別できる。
fn control_stream_with_non_settings_frame() -> Vec<u8> {
    let mut data = vec![0x00];
    data.extend_from_slice(&frame_bytes(&shiguredo_http3::Frame::Goaway(
        shiguredo_http3::frame::GoawayPayload::new(shiguredo_http3::VarInt::from_static(0)),
    )));
    data
}

/// `ClientConnectionState` の h3 層へ入力を流した結果だけを取り出す
///
/// WT_CLOSE_SESSION 受信後の追加データだけを `H3_MESSAGE_ERROR` reset の対象にする
///
/// draft-ietf-webtrans-http3-16 §6 (Session Termination) の MUST は、セッション終了を
/// 検知した後 (WT_CLOSE_SESSION 受信後) の追加データに対するものなので、セッションが
/// 終了していない malformed capsule のエラーは対象にしない。
/// 他の `StreamError` と接続エラーも対象にしない。
#[test]
fn close_session_extra_data_error_is_detected_by_state_and_error() {
    let message_error = TransportError::Http3(shiguredo_http3::Error::StreamError(
        H3ErrorCode::MessageError,
    ));
    assert!(
        is_close_session_extra_data_error(&message_error, WtSessionState::ClosedByPeer),
        "終了済みセッションの MessageError は対象になること"
    );
    assert!(
        is_close_session_extra_data_error(&message_error, WtSessionState::ClosedLocally),
        "自側で閉じた後も対象になること"
    );
    assert!(
        !is_close_session_extra_data_error(&message_error, WtSessionState::Active),
        "セッションが終了していない malformed capsule は対象にしないこと"
    );
    assert!(
        !is_close_session_extra_data_error(&message_error, WtSessionState::Draining),
        "drain 中はセッション終了ではないため対象にしないこと"
    );

    // 他のストリームエラーは reset しない
    for error in [
        TransportError::Http3(shiguredo_http3::Error::StreamError(
            H3ErrorCode::FrameUnexpected,
        )),
        TransportError::Http3(shiguredo_http3::Error::StreamNotFound(0)),
    ] {
        assert!(
            !is_close_session_extra_data_error(&error, WtSessionState::ClosedByPeer),
            "他のストリームエラーは対象にしないこと: {error:?}"
        );
    }

    // セッションが終了していない間は、同じ MessageError でも reset の対象にしない
    // (接続エラーの扱いは `process_h3_outcome` の経路が担う)
    assert!(
        !is_close_session_extra_data_error(&message_error, WtSessionState::Active),
        "セッションが Active の間は対象外であること"
    );
}

/// `feed_stream_and_drain` はイベントも返すため、切り分けの対象である結果だけを見る。
fn feed_error(
    state: &mut ClientConnectionState,
    stream_id: u64,
    data: &[u8],
    fin: bool,
) -> shiguredo_http3::Error {
    state
        .feed_stream_and_drain(stream_id, data, fin)
        .result
        .expect_err("接続エラーになること")
}

/// datagram を h3 層へ流した結果だけを取り出す
fn feed_datagram_error(state: &mut ClientConnectionState, data: &[u8]) -> shiguredo_http3::Error {
    state
        .feed_datagram(data)
        .result
        .expect_err("接続エラーになること")
}

/// フレームを wire のバイト列にする
fn frame_bytes(frame: &shiguredo_http3::Frame) -> Vec<u8> {
    let mut buf = vec![
        0u8;
        shiguredo_http3::frame::encoded_frame_len(frame).expect("長さが求まること")
    ];
    let written = shiguredo_http3::frame::encode_frame(&mut buf, frame).expect("符号化できること");
    buf.truncate(written);
    buf
}

/// draft-17 の peer と交渉済みの h3 接続状態を作る
///
/// `feed_datagram` は WebTransport の交渉が完了するまで入力を `Ok(())` で捨てるため、
/// peer の SETTINGS を流して交渉を完了させてから datagram のテストへ進む。
///
/// QUIC transport parameter の検証結果は h3 層が「検証済み」とみなす値
/// (datagram あり / RESET_STREAM_AT 対応) を注入する。draft-17 は `reset_stream_at` を
/// 必須とする (draft-ietf-webtrans-http3-17 §3.1) ため、これが偽だと
/// `is_wt_fully_negotiated()` が偽になり `feed_datagram` が入力を捨ててしまう。
/// 本番ではピアの transport parameter を検証した結果を渡す。ここでは交渉を完了させるため
/// 検証済みの値を注入する。
fn negotiated_connection_state() -> ClientConnectionState {
    negotiated_connection_state_with(&test_peer_settings())
}

/// 指定した peer SETTINGS を流し込んだ h3 接続状態を作る (共通版が無い設定も渡せる)
fn negotiated_connection_state_with(peer_settings: &H3Settings) -> ClientConnectionState {
    let mut state = ClientConnectionState::new(test_local_settings());
    state
        .h3_conn
        .set_webtransport_transport_verified(true, true)
        .expect("transport parameter の注入に成功すること");
    state
        .h3_conn
        .feed_stream(
            SERVER_CONTROL_STREAM_ID,
            &peer_control_stream_bytes(peer_settings),
            false,
        )
        .expect("peer の SETTINGS を流せること");
    assert!(
        state.h3_conn.peer_settings().is_some(),
        "peer の SETTINGS を受信した状態になること"
    );
    state
}

/// CONNECT を確立したクライアント状態とサーバー接続を作る
fn established_connect_state() -> (
    ClientConnectionState,
    shiguredo_http3::ServerConnection,
    u64,
) {
    let mut state = negotiated_connection_state();
    let mut server = shiguredo_http3::ServerConnection::new(test_peer_settings());
    server
        .set_webtransport_transport_verified(true, true)
        .expect("サーバーの transport parameter を設定できること");
    server
        .init_h3_streams(3, 7, 11)
        .expect("サーバーの h3 ストリームを初期化できること");
    let client_init = state
        .h3_conn
        .init_h3_streams(2, 6, 10)
        .expect("クライアントの h3 ストリームを初期化できること");
    server
        .feed_stream(2, &client_init.control_data, false)
        .expect("クライアントの SETTINGS を交換できること");

    let request = ConnectRequest::new("https", "example.com", "/")
        .available_protocols(vec![crate::MOQT_PROTOCOL.to_string()])
        .to_headers()
        .expect("CONNECT のヘッダーを生成できること");
    let session_id = state
        .h3_conn
        .send_request(&request, false)
        .expect("CONNECT を送信できること");
    while let Some((data, fin)) = state.h3_conn.take_stream_data(session_id) {
        server
            .feed_stream(session_id, &data, fin)
            .expect("サーバーが CONNECT を受信できること");
    }
    let response = shiguredo_http3::webtransport::connect::ConnectResponse::new(200)
        .with_protocol(crate::MOQT_PROTOCOL)
        .to_headers()
        .expect("CONNECT 応答のヘッダーを生成できること");
    server
        .send_response(session_id, &response, false)
        .expect("サーバーが CONNECT を受理できること");
    let (session_state, _session_receiver) = watch::channel(WtSessionState::Active);
    let peer_close = Arc::new(StdMutex::new(None));
    let mut observation = ConnectObservation::default();
    while let Some((data, fin)) = server.take_stream_data(session_id) {
        let outcome = state.feed_stream_and_drain(session_id, &data, fin);
        outcome.result.expect("CONNECT 応答を受信できること");
        observation.observe_events(&outcome.events);
        let _ = process_h3_events(outcome.events, &session_state, &peer_close, None);
    }
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Established,
        "プロトコル交渉を含めてセッションが確立すること"
    );
    (state, server, session_id)
}

/// 制御ストリームの WT_STREAM は H3_FRAME_UNEXPECTED の接続エラーになる
///
/// draft-ietf-webtrans-http3-17 §4.3: WT_STREAM (`0x41`) は双方向ストリームの
/// initiator が送る最初のバイト列でだけ認められる。制御ストリームでは
/// `H3_FRAME_UNEXPECTED` の接続エラーにする。
#[test]
fn wt_stream_on_control_stream_is_frame_unexpected() {
    let mut state = negotiated_connection_state();
    let error = feed_error(&mut state, SERVER_CONTROL_STREAM_ID, &[0x40, 0x41], false);
    assert_eq!(
        error,
        shiguredo_http3::Error::ConnectionError(H3ErrorCode::FrameUnexpected),
        "制御ストリームの WT_STREAM が H3_FRAME_UNEXPECTED になること"
    );
    assert_eq!(
        connection_error_code(&error),
        Some(H3ErrorCode::FrameUnexpected.code()),
        "接続終了コードが H3_FRAME_UNEXPECTED のままであること"
    );
}

/// 分割された WT_STREAM も可変長整数の確定後に拒否する
#[test]
fn split_wt_stream_on_control_stream_is_frame_unexpected() {
    let mut state = negotiated_connection_state();
    state
        .feed_stream_and_drain(SERVER_CONTROL_STREAM_ID, &[0x40], false)
        .result
        .expect("可変長整数の途中までは接続エラーにならないこと");
    let error = feed_error(&mut state, SERVER_CONTROL_STREAM_ID, &[0x41], false);
    assert_eq!(
        error,
        shiguredo_http3::Error::ConnectionError(H3ErrorCode::FrameUnexpected),
        "分割された WT_STREAM が H3_FRAME_UNEXPECTED になること"
    );
    assert_eq!(
        connection_error_code(&error),
        Some(H3ErrorCode::FrameUnexpected.code()),
        "接続終了コードが H3_FRAME_UNEXPECTED のままであること"
    );
}

/// 受信タスクが先にイベントを処理しても、datagram は終了後まで取り出せる
///
/// 実際の h3 クライアントとサーバーで SETTINGS と CONNECT を交換する。受信側の
/// イベント処理を購読側の取り出しより先に進め、音声が全件失われる順序を再現する。
#[test]
fn background_event_processing_keeps_received_datagrams_until_consumed() {
    let (mut state, mut server, session_id) = established_connect_state();
    let (session_state, session_receiver) = watch::channel(WtSessionState::Active);
    let peer_close = Arc::new(StdMutex::new(None));

    // 空の payload も含め、受信順と一度だけ取り出す性質を確認する。
    let payloads = vec![vec![0xaa, 0xbb], vec![], vec![0xcc]];
    for payload in &payloads {
        let datagram = server
            .send_datagram(session_id, payload)
            .expect("サーバーが datagram を生成できること");
        let outcome = state.feed_datagram(&datagram);
        outcome.result.expect("datagram を受信できること");
        let _ = process_h3_events(outcome.events, &session_state, &peer_close, None);
    }

    // 購読側が取り出す前に終了イベントを処理しても、直前までの受信分は捨てない。
    server
        .send_body(session_id, &[], true)
        .expect("CONNECT の FIN を送信できること");
    while let Some((data, fin)) = server.take_stream_data(session_id) {
        let outcome = state.feed_stream_and_drain(session_id, &data, fin);
        outcome.result.expect("CONNECT の FIN を受信できること");
        let _ = process_h3_events(outcome.events, &session_state, &peer_close, None);
    }
    assert_eq!(
        *session_receiver.borrow(),
        WtSessionState::ClosedByPeer,
        "FIN による終了もイベント処理へ伝わること"
    );
    assert_eq!(
        state.take_datagrams(),
        payloads,
        "イベント処理後も全 payload を受信順で取り出せること"
    );
    assert!(
        state.take_datagrams().is_empty(),
        "一度取り出した datagram を重複して配送しないこと"
    );
}

/// 受信 datagram のバッファは上限で打ち切り、超過分を破棄する
///
/// draft-ietf-webtrans-http3-17 §4.6: 「When the number of buffered datagrams is exceeded, a
/// datagram MUST be dropped.」受信ループが取り出さない間もメモリを抑える防御的上限である。
#[test]
fn buffered_datagrams_are_capped_and_excess_is_dropped() {
    let (mut state, server, session_id) = established_connect_state();
    let total = MAX_BUFFERED_DATAGRAMS + 4;
    for index in 0..total {
        let payload = vec![index as u8];
        let datagram = server
            .send_datagram(session_id, &payload)
            .expect("サーバーが datagram を生成できること");
        let outcome = state.feed_datagram(&datagram);
        outcome.result.expect("datagram を受信できること");
    }
    let datagrams = state.take_datagrams();
    assert_eq!(
        datagrams.len(),
        MAX_BUFFERED_DATAGRAMS,
        "バッファ上限を超えた分を破棄すること"
    );
    assert_eq!(
        datagrams.first().map(Vec::as_slice),
        Some(&[0_u8][..]),
        "上限内は受信順の先頭から保持すること"
    );
    assert_eq!(
        datagrams.last().map(Vec::as_slice),
        Some(&[(MAX_BUFFERED_DATAGRAMS - 1) as u8][..]),
        "上限ちょうどまで保持すること"
    );
    assert_eq!(
        state.dropped_datagrams,
        (total - MAX_BUFFERED_DATAGRAMS) as u64,
        "破棄した件数を記録すること"
    );
}

/// h3 層の接続エラーだけが接続を閉じる判断になる (RFC 9114 §8)
///
/// 接続エラーは「接続を直ちに閉じる」(§5.3)、ストリームエラーは「そのストリームだけを
/// 終了する」である。本実装は variant で切り分け、接続エラーの場合だけ接続を閉じる。
#[test]
fn connection_error_code_only_matches_connection_errors() {
    // 接続を閉じる判断になるエラーと、その HTTP/3 エラーコード
    for code in [
        H3ErrorCode::MissingSettings,
        H3ErrorCode::StreamCreationError,
        H3ErrorCode::ClosedCriticalStream,
        H3ErrorCode::H3DatagramError,
    ] {
        let error = shiguredo_http3::Error::ConnectionError(code);
        assert_eq!(
            connection_error_code(&error),
            Some(code.code()),
            "{code} は接続エラーとして切り分けられること"
        );
    }

    // 接続を閉じないエラー (ストリームエラーなど)
    for error in [
        shiguredo_http3::Error::StreamError(H3ErrorCode::MessageError),
        shiguredo_http3::Error::StreamError(H3ErrorCode::FrameUnexpected),
        shiguredo_http3::Error::StreamNotFound(0),
        shiguredo_http3::Error::StreamClosed(0),
        shiguredo_http3::Error::WtSessionDraining(TEST_SESSION_ID),
    ] {
        assert_eq!(
            connection_error_code(&error),
            None,
            "{error} は接続エラーではないこと"
        );
    }
}

/// 接続エラーのエラーコードは仕様側の登録値である (RFC 9114 §8.1)
///
/// 本実装は数値を再定義せず依存 crate の `ErrorCode` を使う。ここでは切り分けが
/// 参照する値そのものを固定する。
#[test]
fn connection_error_codes_match_registered_values() {
    assert_eq!(H3ErrorCode::MissingSettings.code(), 0x10a);
    assert_eq!(H3ErrorCode::StreamCreationError.code(), 0x103);
    assert_eq!(H3ErrorCode::ClosedCriticalStream.code(), 0x104);
    assert_eq!(H3ErrorCode::H3DatagramError.code(), 0x33);
}

/// Quarter Stream ID が上限を超える datagram は接続エラーになる (RFC 9297 §2.1)
///
/// "Receipt of an HTTP/3 Datagram that includes a larger value MUST be treated as an
/// HTTP/3 connection error of type H3_DATAGRAM_ERROR (0x33)." を固定する。
/// 交渉済みの状態を作ってから流す (未交渉の間 `feed_datagram` は入力を捨てる)。
#[test]
fn feed_datagram_reports_connection_error_for_oversized_quarter_stream_id() {
    let mut state = negotiated_connection_state();

    // 8 バイト長の varint で Quarter Stream ID の最大値 (2^62-1) を表す。これは上限の
    // 2^60-1 を超える (上限は Quarter Stream ID を 4 倍した CONNECT stream ID が
    // QUIC のストリーム ID の上限 2^62-1 に収まるように決まっている)
    let oversized = [0xff_u8; 8];
    let error = feed_datagram_error(&mut state, &oversized);
    assert_eq!(
        error,
        shiguredo_http3::Error::ConnectionError(H3ErrorCode::H3DatagramError),
        "上限を超える Quarter Stream ID が H3_DATAGRAM_ERROR になること"
    );
    assert_eq!(
        connection_error_code(&error),
        Some(0x33),
        "接続を閉じるコードが H3_DATAGRAM_ERROR であること"
    );
}

/// Quarter Stream ID を解析できない短い datagram も接続エラーになる (RFC 9297 §2.1)
///
/// "Receipt of a QUIC DATAGRAM frame whose payload is too short to allow parsing the
/// Quarter Stream ID field MUST be treated as an HTTP/3 connection error of type
/// H3_DATAGRAM_ERROR (0x33)." を固定する。
#[test]
fn feed_datagram_reports_connection_error_for_truncated_payload() {
    let mut state = negotiated_connection_state();

    let error = feed_datagram_error(&mut state, &[]);
    assert_eq!(
        error,
        shiguredo_http3::Error::ConnectionError(H3ErrorCode::H3DatagramError),
        "Quarter Stream ID を解析できない datagram が H3_DATAGRAM_ERROR になること"
    );
}

/// SETTINGS 以外のフレームで始まる制御ストリームは接続エラーになる (RFC 9114 §6.2.1)
///
/// "If the first frame of the control stream is any other frame type, this MUST be
/// treated as a connection error of type H3_MISSING_SETTINGS." を固定する。
/// この経路は交渉済みの状態を必要としない。
#[test]
fn feed_stream_reports_connection_error_for_control_stream_without_settings() {
    let mut state = ClientConnectionState::new(test_local_settings());

    let error = feed_error(
        &mut state,
        SERVER_CONTROL_STREAM_ID,
        &control_stream_with_non_settings_frame(),
        false,
    );
    assert_eq!(
        error,
        shiguredo_http3::Error::ConnectionError(H3ErrorCode::MissingSettings),
        "SETTINGS 以外で始まる制御ストリームが H3_MISSING_SETTINGS になること"
    );
    assert_eq!(
        connection_error_code(&error),
        Some(0x10a),
        "接続を閉じるコードが H3_MISSING_SETTINGS であること"
    );
}

/// 交渉済みの接続では SETTINGS で始まる制御ストリームを受け付ける
///
/// 上のテストが「SETTINGS 以外だから失敗した」ことを確かめる対照である。SETTINGS を
/// 流した後に GOAWAY を流しても接続エラーにならない (RFC 9114 §7.2.6)。
#[test]
fn feed_stream_accepts_control_stream_starting_with_settings() {
    let mut state = negotiated_connection_state();

    let goaway = frame_bytes(&shiguredo_http3::Frame::Goaway(
        shiguredo_http3::frame::GoawayPayload::new(shiguredo_http3::VarInt::from_static(0)),
    ));
    let outcome = state.feed_stream_and_drain(SERVER_CONTROL_STREAM_ID, &goaway, false);
    outcome
        .result
        .expect("SETTINGS の後に届いた GOAWAY を受け付けること");
    assert!(
        outcome
            .events
            .iter()
            .any(|event| matches!(event, Event::GoawayReceived { .. })),
        "SETTINGS で始まる制御ストリームでは GOAWAY がイベントとして発行されること"
    );
}

/// 接続を閉じるコードは 実装側で再定義しない
///
/// 接続エラーの数値は依存 crate の `ErrorCode` から得る (h3 層が返す値と一致する)。
#[test]
fn connection_error_close_code_uses_the_h3_registry() {
    for code in [
        H3ErrorCode::MissingSettings,
        H3ErrorCode::StreamCreationError,
        H3ErrorCode::ClosedCriticalStream,
        H3ErrorCode::H3DatagramError,
    ] {
        let error = shiguredo_http3::Error::ConnectionError(code);
        let error_code = connection_error_code(&error).expect("接続エラーであること");
        assert_eq!(
            H3ErrorCode::from_code(error_code),
            Some(code),
            "{code} の数値が登録値から往復して戻ること"
        );
        // QUIC の application error code は可変長整数であり、HTTP/3 のコードは収まる
        assert!(
            error_code < (1 << 62),
            "QUIC の application error code として扱えること: {error_code:#x}"
        );
    }
}

/// MOQT の登録コードを remap すると往復して元の値に戻る (draft-ietf-webtrans-http3-16 §4.4)
#[test]
fn moqt_to_wt_code_round_trips_registered_codes() {
    for moqt_code in [0x0, 0x1, 0x12] {
        let http3_code = moqt_to_wt_code(moqt_code).expect("remap に成功すること");
        assert!(
            ApplicationErrorCode::is_application_error(http3_code),
            "{moqt_code:#x} の remap 結果 {http3_code:#x} が WT_APPLICATION_ERROR の範囲に入ること"
        );
        assert_eq!(
            wt_to_moqt_code(http3_code),
            Some(moqt_code as u32),
            "{moqt_code:#x} が往復して戻ること"
        );
    }
}

/// §4.4 のアンカー (0x00000000 / 0xffffffff の対応) をリテラルで固定する
#[test]
fn code_conversion_matches_specification_anchors() {
    assert_eq!(
        moqt_to_wt_code(0x00000000).expect("remap に成功すること"),
        0x52e4a40fa8db,
        "0x00000000 が WT_APPLICATION_ERROR の先頭に対応すること"
    );
    assert_eq!(
        moqt_to_wt_code(0xffffffff).expect("remap に成功すること"),
        0x52e5ac983162,
        "0xffffffff が WT_APPLICATION_ERROR の末尾に対応すること"
    );
    assert_eq!(
        wt_to_moqt_code(0x52e4a40fa8db),
        Some(0x00000000),
        "WT_APPLICATION_ERROR の先頭が 0x00000000 に戻ること"
    );
    assert_eq!(
        wt_to_moqt_code(0x52e5ac983162),
        Some(0xffffffff),
        "WT_APPLICATION_ERROR の末尾が 0xffffffff に戻ること"
    );
}

/// §4.4 の変換の境界値を remap しても往復して元の値に戻る
#[test]
fn moqt_to_wt_code_round_trips_boundary_codes() {
    for moqt_code in [0x1e_u64, 0x1f, u64::from(u32::MAX)] {
        let http3_code = moqt_to_wt_code(moqt_code).expect("remap に成功すること");
        assert!(
            ApplicationErrorCode::is_application_error(http3_code),
            "{moqt_code:#x} の remap 結果 {http3_code:#x} が WT_APPLICATION_ERROR の範囲に入ること"
        );
        assert_ne!(
            (http3_code - 0x21) % 0x1f,
            0,
            "{moqt_code:#x} の remap 結果が予約コードポイントにならないこと"
        );
        assert_eq!(
            wt_to_moqt_code(http3_code),
            Some(moqt_code as u32),
            "{moqt_code:#x} が往復して戻ること"
        );
    }
}

/// remap の結果は予約コードポイントにならない
#[test]
fn moqt_to_wt_code_never_produces_reserved_code_points() {
    let reserved = first_reserved_code_point_in_range();
    assert_eq!(
        (reserved - 0x21) % 0x1f,
        0,
        "{reserved:#x} が予約コードポイントの式 (0x1f * N + 0x21) を満たすこと"
    );
    assert_eq!(
        wt_to_moqt_code(reserved),
        None,
        "予約コードポイント {reserved:#x} は remap できないこと"
    );
    // 予約コードポイントは 0x1f 個ごとに 1 点現れるため、写像の 1 周期より広い範囲を全数確認する
    for moqt_code in 0..=0x1000_u64 {
        let http3_code = moqt_to_wt_code(moqt_code).expect("remap に成功すること");
        let nearest_reserved = ((http3_code - 0x21) / 0x1f) * 0x1f + 0x21;
        assert_ne!(
            http3_code, nearest_reserved,
            "{moqt_code:#x} の remap 結果 {http3_code:#x} が予約コードポイントでないこと"
        );
        assert!(
            ApplicationErrorCode::is_application_error(http3_code),
            "{moqt_code:#x} の remap 結果 {http3_code:#x} が範囲内であること"
        );
    }
    assert!(
        reserved < moqt_to_wt_code(0x1000).expect("remap に成功すること"),
        "確認範囲が最初の予約コードポイント {reserved:#x} を跨いでいること"
    );
}

/// WT_APPLICATION_ERROR の範囲外のコードは remap できない (draft-ietf-webtrans-http3-16 §4.4)
#[test]
fn wt_to_moqt_code_rejects_codes_outside_application_range() {
    for http3_code in [
        // セッション終了などのプロトコルエラーコード
        WT_SESSION_GONE,
        // WebTransport 拡張ではない任意の HTTP/3 コード
        0x12345678,
        // 範囲の直前と直後
        ApplicationErrorCode::FIRST - 1,
        ApplicationErrorCode::LAST + 1,
    ] {
        assert_eq!(
            wt_to_moqt_code(http3_code),
            None,
            "{http3_code:#x} は remap できないこと"
        );
    }
}

/// 範囲内のコードは MOQT のコードに戻り、範囲外は warn を出して生値のまま返る
#[test]
fn wt_reset_error_code_returns_moqt_code_or_passes_through() {
    let http3_code = moqt_to_wt_code(0x1).expect("remap に成功すること");
    let (returned, count, messages) = with_warn_recorder(|| {
        [
            wt_reset_error_code(http3_code),
            wt_reset_error_code(WT_SESSION_GONE),
            wt_reset_error_code(0x12345678),
        ]
    });
    assert_eq!(
        returned,
        [Some(0x1), None, None],
        "remap できたコードは MOQT のコードになり、できないコードはコード無し (None) になること"
    );
    assert_eq!(
        count, 2,
        "remap できないコードごとに warn が 1 回だけ出ること (remap できたコードでは出ないこと)"
    );
    assert_eq!(
        messages,
        [WT_SESSION_GONE, 0x12345678].map(|http3_code| format!(
            "RESET_STREAM received with an HTTP/3 error code outside the WebTransport application error range: {http3_code:#x}"
        )),
        "範囲外の warn が生値を含み、予約コードポイントの文言と異なること"
    );
}

/// 予約コードポイントは範囲外と区別できる warn になる
#[test]
fn wt_reset_error_code_warns_reserved_code_points_separately() {
    let reserved = first_reserved_code_point_in_range();
    let (returned, count, messages) = with_warn_recorder(|| wt_reset_error_code(reserved));
    assert_eq!(
        returned, None,
        "予約コードポイントはコード無し (None) になること"
    );
    assert_eq!(count, 1, "予約コードポイントで warn が 1 回出ること");
    assert_eq!(
        messages,
        [format!(
            "RESET_STREAM received with a reserved HTTP/3 error code point: {reserved:#x}"
        )],
        "予約コードポイントを範囲外と表現しないこと"
    );
}

/// STOP_SENDING のコードも RESET_STREAM と同じ規則で MOQT のコードへ戻る
#[test]
fn wt_stop_sending_error_code_returns_moqt_code_or_none() {
    let http3_code = moqt_to_wt_code(0x1).expect("remap に成功すること");
    let (returned, count, messages) = with_warn_recorder(|| {
        [
            wt_stop_sending_error_code(http3_code),
            wt_stop_sending_error_code(WT_SESSION_GONE),
            wt_stop_sending_error_code(0x12345678),
        ]
    });
    assert_eq!(
        returned,
        [Some(0x1), None, None],
        "remap できたコードは MOQT のコードになり、できないコードはコード無し (None) になること"
    );
    assert_eq!(
        count, 2,
        "remap できないコードごとに warn が 1 回だけ出ること (remap できたコードでは出ないこと)"
    );
    assert_eq!(
        messages,
        [WT_SESSION_GONE, 0x12345678].map(|http3_code| format!(
            "STOP_SENDING received with an HTTP/3 error code outside the WebTransport application error range: {http3_code:#x}"
        )),
        "RESET_STREAM 用の文言を流用せず、STOP_SENDING の warn になること"
    );
}

/// STOP_SENDING の予約コードポイントは範囲外と区別できる warn になる
#[test]
fn wt_stop_sending_error_code_warns_reserved_code_points_separately() {
    let reserved = first_reserved_code_point_in_range();
    let (returned, count, messages) = with_warn_recorder(|| wt_stop_sending_error_code(reserved));
    assert_eq!(
        returned, None,
        "予約コードポイントはコード無し (None) になること"
    );
    assert_eq!(count, 1, "予約コードポイントで warn が 1 回出ること");
    assert_eq!(
        messages,
        [format!(
            "STOP_SENDING received with a reserved HTTP/3 error code point: {reserved:#x}"
        )],
        "RESET_STREAM 用の文言を流用せず、STOP_SENDING の warn になること"
    );
}

/// `recv_chunk` が組み立てる `RequestStreamEnd::Reset` に remap 後の値が入る
#[test]
fn wt_reset_stream_end_uses_remapped_code() {
    let http3_code = moqt_to_wt_code(0x12).expect("remap に成功すること");
    assert_eq!(
        wt_reset_stream_end(http3_code, None),
        RequestStreamEnd::Reset {
            error_code: Some(0x12),
            reliable_size: None,
        },
        "remap できたコードが MOQT のコードとして入ること"
    );
    assert_eq!(
        wt_reset_stream_end(WT_SESSION_GONE, None),
        RequestStreamEnd::Reset {
            error_code: None,
            reliable_size: None,
        },
        "remap できないコードはコード無し (None) になること"
    );
}

/// `RESET_STREAM_AT` の Reliable Size が `RequestStreamEnd` へ渡ること
///
/// draft-ietf-quic-reliable-stream-reset-11 §5: `RESET_STREAM_AT` を受信した場合、
/// MOQT 層は Reliable Size を使って「どこまで届いていれば再送が不要か」を判断できる。
#[test]
fn wt_reset_stream_end_keeps_reliable_size() {
    let http3_code = moqt_to_wt_code(0x12).expect("remap に成功すること");
    assert_eq!(
        wt_reset_stream_end(http3_code, Some(1024)),
        RequestStreamEnd::Reset {
            error_code: Some(0x12),
            reliable_size: Some(1024),
        },
        "RESET_STREAM_AT の Reliable Size がそのまま入ること"
    );
}

/// remap した値を wire のコードとして返す
#[test]
fn stream_application_error_remaps_moqt_codes() {
    for (moqt_code, expected) in [
        (0x0_u64, 0x52e4a40fa8db_u64),
        (0x1, 0x52e4a40fa8dc),
        (0x12, 0x52e4a40fa8ed),
        (u64::from(u32::MAX), 0x52e5ac983162),
    ] {
        let error = stream_application_error(StreamErrorCode::Application(moqt_code))
            .expect("remap に成功すること");
        assert_eq!(
            error, expected,
            "{moqt_code:#x} の wire の値が remap 後の値になること"
        );
    }
    assert!(
        stream_application_error(StreamErrorCode::Application(u64::MAX)).is_err(),
        "32 ビットを超える値は wire に載せないこと"
    );
}

/// プロトコルコードは §4.4 の remap を通さず wire の値のまま渡る
///
/// `WT_SESSION_GONE` は WebTransport / HTTP/3 のプロトコルコードであり、MOQT の
/// アプリケーションエラーコードではない (draft-ietf-webtrans-http3-16 §6)。
/// `StreamErrorCode::Application` として渡すと WT_APPLICATION_ERROR の範囲へ remap され、
/// 別のコードに化ける。
#[test]
fn stream_application_error_keeps_protocol_codes_as_is() {
    let protocol = stream_application_error(session_gone_code()).expect("varint に収まること");
    assert_eq!(
        protocol, WT_SESSION_GONE,
        "WT_SESSION_GONE が remap されずに wire へ載ること"
    );

    let application = stream_application_error(StreamErrorCode::Application(WT_SESSION_GONE))
        .expect("remap に成功すること");
    assert_ne!(
        application, WT_SESSION_GONE,
        "アプリケーションエラーコードとして渡すと remap されて別の値になること"
    );
}

/// 32 ビットに収まらない MOQT のコードは切り捨てずエラーにする
///
/// エラーメッセージの全文は実装の写しになるため固定せず、種別と元のコードだけを見る。
#[test]
fn moqt_to_wt_code_rejects_values_beyond_32_bits() {
    for moqt_code in [u64::from(u32::MAX) + 1, u64::MAX] {
        let error = moqt_to_wt_code(moqt_code).expect_err("エラーになること");
        assert!(
            matches!(error, TransportError::Internal(_)),
            "内部エラーとして返ること: {error:?}"
        );
        assert!(
            error.to_string().contains(&format!("{moqt_code:#x}")),
            "{moqt_code:#x} のエラーメッセージに元のコードが含まれること: {error}"
        );
    }
}

/// ストリームのルーティング判定 (draft-ietf-webtrans-http3-16 §4)
///
/// session ID は CONNECT ストリームの ID 由来であり、client-initiated bidirectional stream
/// に対応しない session ID を受けたエンドポイントは H3_ID_ERROR で接続を閉じなければならない。
#[test]
fn decide_route_closes_connection_for_invalid_session_id() {
    for input in [
        RouteInput::InvalidSessionId,
        RouteInput::SessionIdOutOfRange,
    ] {
        for direction in [StreamDirection::Uni, StreamDirection::Bi] {
            assert_eq!(
                decide_route(direction, input),
                RouteAction::CloseConnection(H3ErrorCode::IdError),
                "{direction:?} の {input:?} は H3_ID_ERROR で接続を閉じること"
            );
        }
    }
    // 数値は 実装側で再定義しない (spec 側の値を固定する)
    assert_eq!(H3ErrorCode::IdError.code(), 0x108);
}

/// WebTransport 以外とデコード途中の入力の扱い
#[test]
fn decide_route_continues_and_discards() {
    for direction in [StreamDirection::Uni, StreamDirection::Bi] {
        assert_eq!(
            decide_route(direction, RouteInput::BufferTooShort),
            RouteAction::Continue,
            "{direction:?} は追加受信を待つこと"
        );
        assert_eq!(
            decide_route(direction, RouteInput::Http3),
            RouteAction::ForwardToH3,
            "{direction:?} の HTTP/3 ストリームは HTTP/3 層へ渡すこと"
        );
    }
    assert_eq!(
        decide_route(StreamDirection::Uni, RouteInput::InvalidFormat),
        RouteAction::Discard,
        "単方向の形式不正は読み捨てること"
    );
}

/// サーバー開始の双方向ストリームの不正 signal は H3_STREAM_CREATION_ERROR で閉じる
///
/// draft-ietf-webtrans-http3-17 §4.3 はサーバー開始の双方向ストリームを signal 0x41 +
/// session ID で始まると定める。RFC 9114 §6.1 は拡張が定義しないサーバー開始の双方向
/// ストリームを H3_STREAM_CREATION_ERROR で接続エラーにすることを MUST とする。
#[test]
fn decide_route_closes_connection_for_invalid_bidi_signal() {
    assert_eq!(
        decide_route(StreamDirection::Bi, RouteInput::InvalidFormat),
        RouteAction::CloseConnection(H3ErrorCode::StreamCreationError),
        "双方向ストリームの signal が 0x41 でなければ H3_STREAM_CREATION_ERROR で閉じること"
    );
}

/// 自セッションのストリームは MOQT 層へ、他セッションのストリームは MOQT 層へ渡さない
#[test]
fn decide_route_handles_own_and_other_session() {
    for direction in [StreamDirection::Uni, StreamDirection::Bi] {
        assert_eq!(
            decide_route(direction, RouteInput::WebTransport { own_session: true }),
            RouteAction::ForwardToMoqt,
            "{direction:?} の自セッションのストリームは MOQT 層へ渡すこと"
        );
    }
    // 他セッション向けの単方向ストリームは MOQT 層へ渡さず読み捨てる
    assert_eq!(
        decide_route(
            StreamDirection::Uni,
            RouteInput::WebTransport { own_session: false }
        ),
        RouteAction::Discard,
        "他セッション向けの単方向ストリームを MOQT 層へ渡さないこと"
    );
    // 他セッション向けの双方向ストリームは HTTP/3 層の管轄である (従来動作)
    assert_eq!(
        decide_route(
            StreamDirection::Bi,
            RouteInput::WebTransport { own_session: false }
        ),
        RouteAction::ForwardToH3,
        "他セッション向けの双方向ストリームは HTTP/3 層へ渡すこと"
    );
}

/// セッション状態ごとの動作 (draft-ietf-webtrans-http3-16 §6 / §4.7)
///
/// §6 の終了 (peer からの終了通知 / 自発 close) は全ストリームの中断と新規拒否、
/// §4.7 の drain は新規拒否のみである。drain でストリームを中断すると
/// "an endpoint MAY continue using the session" を潰す。
/// 接続エラーで接続を閉じた場合 (`ConnectionFailed`) も既存ストリームを継続できないため、
/// 終了と同じ動作になる。
#[test]
fn session_policy_separates_termination_from_draining() {
    assert_eq!(
        session_policy(WtSessionState::Active),
        SessionPolicy {
            reject_new_streams: false,
            reject_datagrams: false,
            abort_streams: false,
        },
        "確立済みのセッションはすべての操作を許すこと"
    );
    assert_eq!(
        session_policy(WtSessionState::Draining),
        SessionPolicy {
            reject_new_streams: true,
            reject_datagrams: true,
            abort_streams: false,
        },
        "drain では新規ストリームと datagram だけを拒否し、既存ストリームは中断しないこと"
    );
    for state in [
        WtSessionState::ClosedByPeer,
        WtSessionState::ClosedLocally,
        WtSessionState::ConnectionFailed,
    ] {
        assert_eq!(
            session_policy(state),
            SessionPolicy {
                reject_new_streams: true,
                reject_datagrams: true,
                abort_streams: true,
            },
            "{state:?} (終了) では新規拒否と全ストリームの中断を行うこと"
        );
    }
}

/// h3 層の接続エラーを検知した状態は終了として扱う (RFC 9114 §8)
///
/// 接続そのものが閉じるため、既存ストリームを継続することはできない。接続エラーは
/// 状態 (`ConnectionFailed`) として表れるため、`Active` や drain 中に接続エラーだけを
/// 持つ組み合わせは作れない (状態機械が接続エラーを終了として扱う)。
///
/// 接続を閉じる `Handle` は実際の接続からしか作れないため、このテストは接続エラーの
/// 判定 (`connection_error_code`) と、`process_h3_result` が検知時に呼ぶ状態遷移
/// (`update_session_state`) を直接呼んで固定する。`process_h3_result` 自体は通らない
/// (接続クローズの配線は実機確認で確かめる)。
#[test]
fn connection_error_marks_the_session_as_failed() {
    let connection_error = shiguredo_http3::Error::ConnectionError(H3ErrorCode::MissingSettings);
    assert_eq!(
        connection_error_code(&connection_error),
        Some(H3ErrorCode::MissingSettings.code()),
        "接続エラーは接続を閉じる対象として切り分けられること"
    );

    // 接続エラーを検知した状態機械の動作は、終了と同じ (中断 + 新規拒否) になる
    let (state_tx, state_rx) = watch::channel(WtSessionState::Active);
    assert!(
        !session_policy(*state_rx.borrow()).abort_streams,
        "接続エラーを検知する前は中断しないこと"
    );
    update_session_state(&state_tx, WtSessionState::ConnectionFailed);
    assert_eq!(
        *state_rx.borrow(),
        WtSessionState::ConnectionFailed,
        "接続エラーを検知したら終了の状態になること"
    );
    assert_eq!(
        session_policy(*state_rx.borrow()),
        SessionPolicy {
            reject_new_streams: true,
            reject_datagrams: true,
            abort_streams: true,
        },
        "接続エラーを検知したら新規拒否と既存ストリームの中断を行うこと"
    );

    // ストリームエラーは接続を閉じる対象ではない (接続は生きたままである)
    let stream_error = shiguredo_http3::Error::StreamError(H3ErrorCode::MessageError);
    assert_eq!(
        connection_error_code(&stream_error),
        None,
        "ストリームエラーは接続を閉じる対象ではないこと"
    );

    // 接続エラーを検知した後は、状態を戻す遷移が無い (終了の段階を共有する)
    update_session_state(&state_tx, WtSessionState::Active);
    assert_eq!(
        *state_rx.borrow(),
        WtSessionState::ConnectionFailed,
        "接続エラーの後に状態を戻さないこと"
    );
}

/// peer の SETTINGS を待つ間に接続エラーを観測したら、待機を終えて接続終了を返す
///
/// peer の制御ストリームが SETTINGS 以外のフレームで始まると、h3 層は `H3_MISSING_SETTINGS`
/// を返して接続を閉じ、SETTINGS は永久に届かない。受信タスクの通知だけでは待機は終わらず
/// (peer_settings() が Some にならないため)、確立待ちが 10 秒のタイムアウトまで待って
/// 接続を閉じた原因と無関係な `TransportError::Internal` で失敗する。
///
/// 待機は `ClientConnectionState` と `Notify` と状態の watch だけで構築でき、QUIC の
/// ハンドルを必要としない。
#[tokio::test]
async fn wait_for_peer_settings_ends_when_the_session_is_gone() {
    let state = Arc::new(StdMutex::new(ClientConnectionState::new(
        test_local_settings(),
    )));
    let notify = Notify::new();
    let (state_tx, mut state_rx) = watch::channel(WtSessionState::Active);
    // 接続エラーを検知した状態を先に配っておく (受信タスクが検知した直後に相当する)
    update_session_state(&state_tx, WtSessionState::ConnectionFailed);

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_for_peer_settings(&state, &notify, &mut state_rx),
    )
    .await
    .expect("SETTINGS のタイムアウトを待たずに待機が終わること");
    assert!(
        matches!(result, Err(TransportError::ConnectionClosed)),
        "接続エラーを観測したら ConnectionClosed で失敗すること: {result:?}"
    );
}

/// peer の SETTINGS を受信済みなら待たずに成功する
///
/// 上のテストの対照である。SETTINGS を受信した接続では接続を待たずに CONNECT を送れる。
#[tokio::test]
async fn wait_for_peer_settings_succeeds_after_settings_arrive() {
    let mut state = ClientConnectionState::new(test_local_settings());
    state
        .h3_conn
        .feed_stream(
            SERVER_CONTROL_STREAM_ID,
            &peer_control_stream_bytes(&test_peer_settings()),
            false,
        )
        .expect("peer の SETTINGS を流せること");
    let state = Arc::new(StdMutex::new(state));
    let notify = Notify::new();
    let (_state_tx, mut state_rx) = watch::channel(WtSessionState::Active);

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_for_peer_settings(&state, &notify, &mut state_rx),
    )
    .await
    .expect("SETTINGS を受信済みなら待たずに終わること");
    assert!(
        result.is_ok(),
        "SETTINGS を受信していれば成功すること: {result:?}"
    );
}

/// 前回接続の SETTINGS は draft-17 の現在値の比較に使われない
///
/// draft-ietf-webtrans-http3-17 §3.2: draft-17 の 0-RTT 再開では前回の
/// WebTransport SETTINGS を保持した値として使わない。前回値より小さい現在値が
/// `H3_SETTINGS_ERROR` にならず、現在値がそのまま反映されることを確認する。
#[test]
fn previous_wt_settings_are_ignored_for_draft17() {
    let mut state = ClientConnectionState::new(test_local_settings());
    state.h3_conn.set_previous_wt_settings(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1))
            .wt_initial_max_streams_uni(shiguredo_http3::VarInt::from_static(100))
            .wt_initial_max_streams_bidi(shiguredo_http3::VarInt::from_static(50))
            .wt_initial_max_data(shiguredo_http3::VarInt::from_static(1_048_576)),
    );
    let peer = H3Settings::default().enable_webtransport_server(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1))
            .wt_initial_max_streams_uni(shiguredo_http3::VarInt::from_static(10))
            .wt_initial_max_streams_bidi(shiguredo_http3::VarInt::from_static(5))
            .wt_initial_max_data(shiguredo_http3::VarInt::from_static(1024)),
    );
    let result = state.h3_conn.feed_stream(
        SERVER_CONTROL_STREAM_ID,
        &peer_control_stream_bytes(&peer),
        false,
    );
    assert!(
        result.is_ok(),
        "draft-17 では前回値との比較で H3_SETTINGS_ERROR にならないこと: {result:?}"
    );
    let current = state
        .h3_conn
        .peer_settings()
        .and_then(|settings| settings.wt_settings.as_ref())
        .expect("peer の WebTransport SETTINGS が入っていること");
    assert_eq!(
        current.wt_initial_max_streams_uni,
        shiguredo_http3::VarInt::from_static(10),
        "現在の peer SETTINGS の単方向上限定が反映されること"
    );
    assert_eq!(
        current.wt_initial_max_streams_bidi,
        shiguredo_http3::VarInt::from_static(5),
        "現在の peer SETTINGS の双方向上限定が反映されること"
    );
    assert_eq!(
        current.wt_initial_max_data,
        shiguredo_http3::VarInt::from_static(1024),
        "現在の peer SETTINGS のデータ上限が反映されること"
    );
    assert_eq!(
        state.h3_conn.negotiated_wt_draft_version(),
        Some(shiguredo_http3::webtransport::DraftVersion::Draft17)
    );
}

/// ローカルが新旧両方を広告する場合、前回値は版選択に混入しない
///
/// 前回接続が draft-17、現接続の peer が旧 codepoint だけなら、前回値が
/// peer 側の設定として混入しない限り Draft15 が選ばれる。
#[test]
fn previous_wt_settings_do_not_change_version_negotiation() {
    let local = H3Settings::default().enable_webtransport_client(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled(shiguredo_http3::VarInt::from_static(1))
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1)),
    );
    let mut state = ClientConnectionState::new(local);
    state.h3_conn.set_previous_wt_settings(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1)),
    );
    state
        .h3_conn
        .feed_stream(
            SERVER_CONTROL_STREAM_ID,
            &peer_control_stream_bytes(&test_peer_settings_legacy_codepoint()),
            false,
        )
        .expect("peer の SETTINGS を流せること");
    assert_eq!(
        state.h3_conn.negotiated_wt_draft_version(),
        Some(shiguredo_http3::webtransport::DraftVersion::Draft15),
        "前回値ではなく現在の peer SETTINGS だけで版を選ぶこと"
    );
}

/// draft-15 では前回値より小さい現在値が H3_SETTINGS_ERROR になる
///
/// draft-15 / 16 は前回接続の SETTINGS を引き継ぐため、減少は
/// `H3_SETTINGS_ERROR` になる。draft-17 の除外がこの比較まで無効化していないことを
/// 対照テストで固定する (draft-ietf-webtrans-http3-17 §3.2)。
#[test]
fn previous_wt_settings_are_compared_for_draft15() {
    let local = H3Settings::default().enable_webtransport_client(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled(shiguredo_http3::VarInt::from_static(1)),
    );
    let mut state = ClientConnectionState::new(local);
    state.h3_conn.set_previous_wt_settings(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled(shiguredo_http3::VarInt::from_static(1))
            .wt_initial_max_data(shiguredo_http3::VarInt::from_static(1_048_576)),
    );
    let peer = H3Settings::default().enable_webtransport_server(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled(shiguredo_http3::VarInt::from_static(1))
            .wt_initial_max_data(shiguredo_http3::VarInt::from_static(1024)),
    );
    let result = state.h3_conn.feed_stream(
        SERVER_CONTROL_STREAM_ID,
        &peer_control_stream_bytes(&peer),
        false,
    );
    assert!(
        matches!(
            result,
            Err(shiguredo_http3::Error::ConnectionError(
                shiguredo_http3::ErrorCode::SettingsError
            ))
        ),
        "draft-15 では前回値より小さい現在値が H3_SETTINGS_ERROR になること: {result:?}"
    );
}

/// 前回接続の SETTINGS だけでは SETTINGS 到着待ちが完了しない
#[tokio::test]
async fn wait_for_peer_settings_does_not_use_previous_settings() {
    let mut state = ClientConnectionState::new(test_local_settings());
    state.h3_conn.set_previous_wt_settings(
        shiguredo_http3::webtransport::Settings::new()
            .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1)),
    );
    let state = Arc::new(StdMutex::new(state));
    let notify = Notify::new();
    let (_state_tx, mut state_rx) = watch::channel(WtSessionState::Active);
    let pending = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        wait_for_peer_settings(&state, &notify, &mut state_rx),
    )
    .await;
    assert!(
        pending.is_err(),
        "前回値だけでは現接続の SETTINGS 到着待ちが完了しないこと"
    );

    {
        let mut s = state
            .lock()
            .expect("接続状態の mutex が poison されていないこと");
        s.h3_conn
            .feed_stream(
                SERVER_CONTROL_STREAM_ID,
                &peer_control_stream_bytes(&test_peer_settings()),
                false,
            )
            .expect("peer の SETTINGS を流せること");
    }
    notify.notify_waiters();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_for_peer_settings(&state, &notify, &mut state_rx),
    )
    .await
    .expect("SETTINGS 到着後は待たずに終わること");
    assert!(result.is_ok(), "現接続の SETTINGS で待機が完了すること");
}

/// 新旧両方の codepoint を広告する peer とは CONNECT を開始する
#[tokio::test]
async fn wait_for_peer_settings_accepts_both_codepoints() {
    let mut state = ClientConnectionState::new(test_local_settings());
    state
        .h3_conn
        .feed_stream(
            SERVER_CONTROL_STREAM_ID,
            &peer_control_stream_bytes(&test_peer_settings_both()),
            false,
        )
        .expect("peer の SETTINGS を流せること");
    let state = Arc::new(StdMutex::new(state));
    let notify = Notify::new();
    let (_state_tx, mut state_rx) = watch::channel(WtSessionState::Active);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_for_peer_settings(&state, &notify, &mut state_rx),
    )
    .await
    .expect("SETTINGS のタイムアウトを待たずに待機が終わること");
    assert!(
        result.is_ok(),
        "新旧両方の peer とは交渉できること: {result:?}"
    );
}

/// Reliable Size は WebTransport ヘッダー長だけずらして Final Size を超えない
///
/// draft-ietf-webtrans-http3-17 §4.4: Final Size は
/// `header_len + sent_data_len` であり、MOQT の Reliable Size はヘッダー長を含まない。
#[test]
fn reliable_size_is_offset_by_the_webtransport_header() {
    for header_len in 0..=9 {
        assert_eq!(
            absolute_reliable_size(header_len, 100, 42).expect("変換に成功すること"),
            header_len + 42,
            "header_len={header_len} ではヘッダー長だけ加算すること"
        );
    }
    assert_eq!(
        absolute_reliable_size(3, 0, 0).expect("offset 0 はヘッダー長になること"),
        3
    );
    assert_eq!(
        absolute_reliable_size(3, 10, 10).expect("送信済み全長まで指定できること"),
        13
    );
    assert!(
        absolute_reliable_size(0, 10, 11).is_err(),
        "送信済みデータ長を超える Reliable Size は拒否すること"
    );
    assert!(
        absolute_reliable_size(0, u64::MAX, u64::MAX).is_err(),
        "QUIC の可変長整数の上限を超える Reliable Size は拒否すること"
    );
}

/// ローカルの SETTINGS は draft-17 の codepoint だけを広告する
#[test]
fn local_settings_advertise_only_draft17() {
    let state = ClientConnectionState::new(test_local_settings());
    let settings = state.h3_conn.local_settings();
    assert!(settings.is_webtransport_enabled());
    assert_eq!(
        settings.webtransport_draft_pattern(),
        Some(shiguredo_http3::webtransport::DraftVersion::Draft17)
    );
    let wt = settings
        .wt_settings
        .as_ref()
        .expect("WebTransport の設定が入っていること");
    assert_eq!(wt.wt_enabled, shiguredo_http3::VarInt::ZERO);
    assert_eq!(
        wt.wt_enabled_draft17,
        shiguredo_http3::VarInt::from_static(1)
    );
}

/// 新 codepoint だけの peer とは Draft17 を交渉する
#[test]
fn draft17_peer_is_negotiated() {
    let state = negotiated_connection_state_with(&test_peer_settings());
    assert_eq!(
        state.h3_conn.negotiated_wt_draft_version(),
        Some(shiguredo_http3::webtransport::DraftVersion::Draft17)
    );
}

/// 新旧両方の codepoint を広告する peer とは Draft17 を交渉する
#[test]
fn both_codepoints_peer_selects_draft17() {
    let state = negotiated_connection_state_with(&test_peer_settings_both());
    assert_eq!(
        state.h3_conn.negotiated_wt_draft_version(),
        Some(shiguredo_http3::webtransport::DraftVersion::Draft17)
    );
}

/// 旧 codepoint だけの peer とは共通版が無い
#[test]
fn legacy_codepoint_only_peer_has_no_common_version() {
    let state = negotiated_connection_state_with(&test_peer_settings_legacy_codepoint());
    assert_eq!(state.h3_conn.negotiated_wt_draft_version(), None);
}

/// 共通版が無い peer とは CONNECT を開始しない
#[tokio::test]
async fn wait_for_peer_settings_rejects_peer_without_common_version() {
    let mut state = ClientConnectionState::new(test_local_settings());
    state
        .h3_conn
        .feed_stream(
            SERVER_CONTROL_STREAM_ID,
            &peer_control_stream_bytes(&test_peer_settings_legacy_codepoint()),
            false,
        )
        .expect("peer の SETTINGS を流せること");
    let state = Arc::new(StdMutex::new(state));
    let notify = Notify::new();
    let (_state_tx, mut state_rx) = watch::channel(WtSessionState::Active);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_for_peer_settings(&state, &notify, &mut state_rx),
    )
    .await
    .expect("SETTINGS のタイムアウトを待たずに待機が終わること");
    assert!(
        matches!(result, Err(TransportError::InvalidState(_))),
        "共通版が無い peer は InvalidState で失敗すること: {result:?}"
    );
}

/// 状態は終了方向にしか進まず、終了後に届いた drain で戻らない
///
/// 同じ状態の再通知でも watch の値を変えない (`send_if_modified` は変更があるときだけ
/// 通知する) ため、受け手が無駄に起きない。
#[test]
fn update_session_state_never_goes_backwards() {
    let (state_tx, state_rx) = watch::channel(WtSessionState::Active);
    assert!(
        !state_rx.has_changed().expect("sender が生きていること"),
        "初期状態は変更として通知されないこと"
    );

    update_session_state(&state_tx, WtSessionState::Draining);
    assert_eq!(*state_rx.borrow(), WtSessionState::Draining);
    assert!(
        state_rx.has_changed().expect("sender が生きていること"),
        "drain への遷移が通知されること"
    );

    update_session_state(&state_tx, WtSessionState::ClosedByPeer);
    assert_eq!(*state_rx.borrow(), WtSessionState::ClosedByPeer);

    // 終了後に遅れて届いた drain や自発 close では状態を戻さない
    update_session_state(&state_tx, WtSessionState::Draining);
    assert_eq!(
        *state_rx.borrow(),
        WtSessionState::ClosedByPeer,
        "終了後に届いた drain で戻らないこと"
    );
    update_session_state(&state_tx, WtSessionState::ClosedLocally);
    assert_eq!(
        *state_rx.borrow(),
        WtSessionState::ClosedByPeer,
        "同じ段階の終了で上書きしないこと"
    );
    update_session_state(&state_tx, WtSessionState::ConnectionFailed);
    assert_eq!(
        *state_rx.borrow(),
        WtSessionState::ClosedByPeer,
        "接続エラーで終了の段階を戻さないこと"
    );
}

/// セッション状態を終了へ遷移させると watch で観測でき、中断には WT_SESSION_GONE を渡す
///
/// ストリームを所有するタスクは watch の変化を観測して自分のストリームを中断する (§6)。
/// ストリーム自体は QUIC の I/O ハンドルを持つため、I/O を持たない範囲
/// (状態の遷移と観測、中断に使うエラーコード) を固定する。
///
/// このテストが保証するのは「終了済みの状態を観測できる」ことである。`watch::Receiver::wait_for`
/// は待機に入るときに現在値で述語を評価し、既に真であれば待たずに返るため、「遷移で待機タスクが
/// 起こされる」ことはここでは保証しない (待機タスクの登録と遷移の順序は実行に依存する)。
/// drain (§4.7) では中断しないことと、終了の種別ごとに観測できることを合わせて確認する。
#[tokio::test]
async fn session_termination_is_observable_and_aborts_with_session_gone() {
    // drain の通知だけでは中断しない。待機は終わらず、状態も drain のままである
    let (drain_tx, mut drain_rx) = watch::channel(WtSessionState::Active);
    update_session_state(&drain_tx, WtSessionState::Draining);
    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        wait_until_terminated(&mut drain_rx),
    )
    .await;
    assert!(
        waited.is_err(),
        "drain の通知では待機が終わらないこと (中断しないこと)"
    );
    assert_eq!(
        *drain_rx.borrow(),
        WtSessionState::Draining,
        "待機中に状態が変わらないこと"
    );

    // 終了へ遷移したセッションを、別タスクの待機が観測し、その状態でストリームを中断する。
    // 待機タスクの登録と遷移の順序は実行に依存するが、`wait_for` は待機に入るときに現在値で
    // 述語を評価するため、どちらの順序でも終了を観測できる
    let (state_tx, state_rx) = watch::channel(WtSessionState::Active);
    let mut waiting = state_rx.clone();
    let observer = tokio::spawn(async move {
        wait_until_terminated(&mut waiting).await;
        *waiting.borrow()
    });
    update_session_state(&state_tx, WtSessionState::ClosedByPeer);
    let observed = tokio::time::timeout(std::time::Duration::from_secs(1), observer)
        .await
        .expect("終了へ遷移したセッションの観測が終わること")
        .expect("観測タスクが panic しないこと");
    assert_eq!(
        observed,
        WtSessionState::ClosedByPeer,
        "終了へ遷移したことを待機中のタスクが観測できること"
    );
    assert!(
        session_policy(*state_tx.borrow()).abort_streams,
        "終了を観測したらストリームを中断すること"
    );

    // drain の通知を受け取った後でも、終了 (peer からの終了通知 / 自発 close / 接続エラー)
    // へ遷移すれば待機が終わり、その状態を観測できる
    for state in [
        WtSessionState::ClosedByPeer,
        WtSessionState::ClosedLocally,
        WtSessionState::ConnectionFailed,
    ] {
        let (state_tx, state_rx) = watch::channel(WtSessionState::Active);
        update_session_state(&state_tx, WtSessionState::Draining);
        update_session_state(&state_tx, state);

        // 終了してから待機を始めても、待たずに観測できる
        let mut waiting = state_rx.clone();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_until_terminated(&mut waiting),
        )
        .await
        .unwrap_or_else(|_| panic!("終了した {state:?} の観測が終わること"));
        assert_eq!(
            *waiting.borrow(),
            state,
            "観測した状態が {state:?} であること"
        );
        assert!(
            session_policy(*waiting.borrow()).abort_streams,
            "{state:?} を観測したらストリームを中断すること"
        );
    }

    // 中断に渡すコードは WT_SESSION_GONE であり、プロトコルコードの値は仕様側で固定する
    assert_eq!(
        session_gone_code(),
        StreamErrorCode::Protocol(0x170d7b68),
        "中断には WT_SESSION_GONE (0x170d7b68) を渡すこと"
    );
    let error = stream_application_error(session_gone_code()).expect("varint に収まること");
    assert_eq!(
        error, WT_SESSION_GONE,
        "WT_SESSION_GONE が remap されずに中断のコードになること"
    );
}

/// 終了を配る sender が drop されても待機中のタスクが終了として扱う
///
/// セッションを保持する側が消えた場合は状態を観測できないため、待ち続けない。
#[tokio::test]
async fn wait_until_terminated_returns_when_sender_is_dropped() {
    let (state_tx, mut state_rx) = watch::channel(WtSessionState::Active);
    drop(state_tx);
    // 終了していなくても sender が drop されていれば返る (タイムアウトしない)
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        wait_until_terminated(&mut state_rx),
    )
    .await
    .expect("sender の drop で待機が終わること");
}

/// CONNECT stream の終了イベントがセッション状態へ反映され、datagram は取り出される
///
/// h3 層は CONNECT stream の close (FIN / RESET_STREAM) で `SessionClosed` を、
/// WT_DRAIN_SESSION / GOAWAY で `SessionDraining` を発火する。どちらも捨てない。
#[test]
fn process_h3_events_terminates_session_and_keeps_datagrams() {
    let (state_tx, state_rx) = watch::channel(WtSessionState::Active);
    let peer_close = Arc::new(StdMutex::new(None));
    let datagrams = process_h3_events(
        vec![
            Event::WebTransport(WebTransportEvent::Datagram {
                session_id: 0,
                payload: vec![0xaa, 0xbb],
            }),
            Event::WebTransport(WebTransportEvent::SessionClosed {
                session_id: 0,
                reset_streams: Vec::new(),
                error_code: WT_SESSION_GONE,
                close_error_code: 0x11,
                close_message: "control message timeout".to_string(),
            }),
            // 終了後に遅れて届いた drain で状態を戻さない
            Event::WebTransport(WebTransportEvent::SessionDraining { session_id: 0 }),
        ],
        &state_tx,
        &peer_close,
        None,
    );
    assert_eq!(
        datagrams,
        vec![vec![0xaa, 0xbb]],
        "datagram の payload が取り出されること"
    );
    assert_eq!(
        *state_rx.borrow(),
        WtSessionState::ClosedByPeer,
        "SessionClosed で終了へ遷移すること"
    );
    assert_eq!(
        peer_close
            .lock()
            .expect("peer close 情報の mutex が poison されていないこと")
            .clone(),
        Some(PeerSessionClose {
            code: 0x11,
            reason: "control message timeout".to_string(),
        }),
        "WT_CLOSE_SESSION の Application Error Code と理由を記録すること"
    );
}

/// 自側の close に伴う SessionClosed を peer 起点として記録しない
///
/// h3 層は自側の WT_CLOSE_SESSION 送信では SessionClosed を発行しない想定だが、
/// 発行された場合に自側の終了コードを peer の終了コードとしてアプリへ見せない。
#[test]
fn process_h3_events_does_not_record_peer_close_when_closed_locally() {
    let (state_tx, _state_rx) = watch::channel(WtSessionState::Active);
    update_session_state(&state_tx, WtSessionState::ClosedLocally);
    let peer_close = Arc::new(StdMutex::new(None));
    let _ = process_h3_events(
        vec![Event::WebTransport(WebTransportEvent::SessionClosed {
            session_id: 0,
            reset_streams: Vec::new(),
            error_code: WT_SESSION_GONE,
            close_error_code: 0x11,
            close_message: "local close".to_string(),
        })],
        &state_tx,
        &peer_close,
        None,
    );
    assert!(
        peer_close
            .lock()
            .expect("peer close 情報の mutex が poison されていないこと")
            .is_none(),
        "自側の close では peer 起点の終了情報を記録しないこと"
    );
}

/// drain の通知ではセッションを終了させない (§4.7)
#[test]
fn process_h3_events_marks_draining_without_terminating() {
    let (state_tx, state_rx) = watch::channel(WtSessionState::Active);
    let peer_close = Arc::new(StdMutex::new(None));
    let datagrams = process_h3_events(
        vec![Event::WebTransport(WebTransportEvent::SessionDraining {
            session_id: 3,
        })],
        &state_tx,
        &peer_close,
        None,
    );
    assert!(
        datagrams.is_empty(),
        "datagram が無いバッチでは空を返すこと"
    );

    let state = *state_rx.borrow();
    assert_eq!(state, WtSessionState::Draining);
    assert!(
        !session_policy(state).abort_streams,
        "drain は終了ではないため既存ストリームを中断しないこと"
    );
}

/// 32 ビットに収まる MOQT の close code は切り捨てずにそのまま通る
///
/// 期待値は実装 (`u32::try_from`) の写しにせず、リテラルで固定する。
#[test]
fn moqt_close_code_accepts_values_within_32_bits() {
    for (code, expected) in [
        (0_u64, 0_u32),
        (0x1, 0x1),
        (0x12, 0x12),
        (u64::from(u32::MAX), u32::MAX),
    ] {
        assert_eq!(
            moqt_close_code(code),
            MoqtCloseCode::Capsule(expected),
            "{code:#x} が {expected:#x} のまま capsule で渡ること"
        );
    }
}

/// セッション終了を検知しても、同じバッチで取り出した datagram は捨てない
///
/// 終了直前の datagram を落とすと peer が送った最後の object が届かない。次回の
/// 呼び出しでは取り出せるイベントが無いため、そこで `ConnectionClosed` を返す。
#[test]
fn resolve_buffered_datagrams_keeps_datagrams_received_before_termination() {
    let datagrams = vec![vec![0xaa, 0xbb], vec![0xcc]];
    for state in [
        WtSessionState::Active,
        WtSessionState::Draining,
        WtSessionState::ClosedByPeer,
        WtSessionState::ClosedLocally,
        // 接続エラーで接続を閉じた場合も、同じバッチの datagram は捨てない
        WtSessionState::ConnectionFailed,
    ] {
        assert_eq!(
            resolve_buffered_datagrams(datagrams.clone(), state).expect("datagram を返すこと"),
            datagrams,
            "{state:?} では取り出した datagram を捨てないこと"
        );
    }

    // 取り出せる datagram が無い場合は、セッション終了を検知していれば受信ループを
    // 待たせない (drain は終了ではないため返さない。§4.7 は datagram の送受信を許す)
    for state in [
        WtSessionState::ClosedByPeer,
        WtSessionState::ClosedLocally,
        WtSessionState::ConnectionFailed,
    ] {
        assert!(
            matches!(
                resolve_buffered_datagrams(Vec::new(), state),
                Err(TransportError::ConnectionClosed)
            ),
            "{state:?} では空の場合に ConnectionClosed を返すこと"
        );
    }
    // 確立済み / drain 中は空でもエラーにしない (datagram がまだ届いていないだけ)
    for state in [WtSessionState::Active, WtSessionState::Draining] {
        assert!(
            resolve_buffered_datagrams(Vec::new(), state)
                .expect("空を返すこと")
                .is_empty(),
            "{state:?} では空のまま返すこと"
        );
    }
}

/// 32 ビットに収まらない MOQT の close code は接続レベルの close に切り替える
///
/// `WT_CLOSE_SESSION` capsule の Application Error Code は 32 ビットである (§6)。
/// `as u32` で切り捨てると別のコードに化けるため、収まらない場合は `CONNECTION_CLOSE` で
/// 元のコードを載せて接続を閉じる。varint の上限を超える値はコードを載せられないため
/// `Error::UNKNOWN` に落とす。
#[test]
fn moqt_close_code_falls_back_to_connection_close_beyond_32_bits() {
    for code in [u64::from(u32::MAX) + 1, 0x3fff_ffff_ffff_ffde] {
        assert_eq!(
            moqt_close_code(code),
            MoqtCloseCode::ConnectionClose(code),
            "{code:#x} が元のコードのまま接続レベルの close になること"
        );
    }
    for code in [(1_u64 << 62), u64::MAX] {
        assert_eq!(
            moqt_close_code(code),
            MoqtCloseCode::ConnectionCloseUnknown,
            "{code:#x} はコードを載せずに接続を閉じること"
        );
    }
}

// -----------------------------------------------------------------------
// CONNECT レスポンスの判定 (draft-ietf-webtrans-http3-16 §3.2 / §3.3)
// -----------------------------------------------------------------------

/// 判定に使う CONNECT stream の ID (= session ID)
const CONNECT_STREAM_ID: u64 = 0;

/// CONNECT レスポンスの `:status` ヘッダーのイベントを作る
fn status_header_event(status: u16) -> Event {
    Event::Header {
        stream_id: CONNECT_STREAM_ID,
        name: b":status".to_vec(),
        value: status.to_string().into_bytes(),
    }
}

/// CONNECT stream の ID (= session ID) のヘッダーブロック先頭のイベントを作る
fn headers_begin_event() -> Event {
    Event::HeadersBegin {
        stream_id: CONNECT_STREAM_ID,
    }
}

/// ヘッダー終端のイベントを作る
fn headers_end_event() -> Event {
    Event::HeadersEnd {
        stream_id: CONNECT_STREAM_ID,
    }
}

/// h3 層が 2xx 応答で発行するセッション確立のイベントを作る
///
/// フィールドは h3 層の公開 variant / 公開フィールドをそのまま使う。
fn session_established_event() -> Event {
    Event::WebTransport(WebTransportEvent::SessionEstablished {
        session_id: CONNECT_STREAM_ID,
        flow_control_enabled: false,
    })
}

/// h3 層がセッション終了で発行するイベントを作る
///
/// 交渉失敗では `error_code` が `WT_ALPN_ERROR`、それ以外の終了では h3 層が
/// 通知する終了コードが入る。
fn session_closed_event(error_code: u64) -> Event {
    Event::WebTransport(WebTransportEvent::SessionClosed {
        session_id: CONNECT_STREAM_ID,
        reset_streams: Vec::new(),
        error_code,
        close_error_code: 0,
        close_message: String::new(),
    })
}

/// h3 層が GOAWAY / `WT_DRAIN_SESSION` で発行するセッション drain のイベントを作る
fn session_draining_event() -> Event {
    Event::WebTransport(WebTransportEvent::SessionDraining {
        session_id: CONNECT_STREAM_ID,
    })
}

/// 2xx の `:status` を確認しても `SessionEstablished` を観測するまで確立しない
///
/// h3 層は `SessionEstablished` をヘッダーのイベントより先に発行するため、
/// `Event::HeadersEnd` で早期に確定させると `:status` を確認できないまま確立とみなすか、
/// 逆に `SessionEstablished` を取りこぼす。どちらの順序でも確立になることを固定する。
#[test]
fn connect_outcome_waits_for_session_established_after_two_xx_status() {
    // h3 層が実際に発行する順序 (確立の通知がヘッダーより先)
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        session_established_event(),
        headers_begin_event(),
        status_header_event(200),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Established,
        "2xx の :status と SessionEstablished を同じバッチで観測したら確立になること"
    );
    assert_eq!(observation.status, Some(200), "観測した :status が残ること");

    // ヘッダーのイベントが先に届き、確立の通知が次のバッチになる順序
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        headers_begin_event(),
        status_header_event(200),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Pending,
        "2xx の :status だけでは確立と確定しないこと (SessionEstablished を待つこと)"
    );
    observation.observe_events(&[session_established_event()]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Established,
        "SessionEstablished を観測したら確立になること"
    );
}

/// ヘッダー終端に達するまでは判定しない
///
/// `:status` は `HeadersEnd` と別のバッチで届き得るため、バッチをまたいで蓄積する。
#[test]
fn connect_outcome_accumulates_status_across_batches() {
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[status_header_event(500)]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Pending,
        "ヘッダー終端の前は判定しないこと"
    );
    observation.observe_events(&[headers_end_event()]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Failed { status: Some(500) },
        "別のバッチで届いた :status を蓄積して判定すること"
    );
}

/// 1xx 中間レスポンスは判定に使わない
///
/// h3 層は informational status でもヘッダーのイベント (`HeadersBegin` / `Header` /
/// `HeadersEnd`) を発行し、ストリーム状態を最終レスポンスの受信前へ戻して続く最終レスポンスを
/// 処理する (RFC 9114 §4.1)。1xx の `HeadersEnd` を最終レスポンスの終端として扱うと、
/// 2xx の最終レスポンスを受け取る前に接続失敗として確定してしまうため、1xx は判定に使わない。
#[test]
fn connect_outcome_ignores_informational_status() {
    // 1xx だけでは判定を確定しない
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        headers_begin_event(),
        status_header_event(103),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Pending,
        "1xx のヘッダー終端では確定しないこと"
    );
    assert_eq!(
        observation.status, None,
        "1xx を確定レスポンスの :status として蓄積しないこと"
    );
    assert!(
        !observation.headers_end,
        "1xx のヘッダー終端を最終レスポンスの終端にしないこと"
    );

    // 1xx のあとに届いた 2xx の最終レスポンスで確立する
    observation.observe_events(&[
        headers_begin_event(),
        status_header_event(200),
        headers_end_event(),
        session_established_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Established,
        "1xx のあとに届いた 2xx で確立すること"
    );

    // 1xx のあとに届いた 2xx 以外の最終レスポンスは失敗として確定する
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        headers_begin_event(),
        status_header_event(100),
        headers_end_event(),
        headers_begin_event(),
        status_header_event(503),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Failed { status: Some(503) },
        "1xx のあとに届いた 2xx 以外の最終レスポンスで失敗にすること"
    );
}

/// 2xx 以外の応答は従来どおり `ConnectFailed` の判定になる
#[test]
fn connect_outcome_keeps_connect_failed_for_non_success_status() {
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        headers_begin_event(),
        status_header_event(500),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Failed { status: Some(500) },
        "2xx 以外の :status は接続失敗になること"
    );

    // `:status` が届かない場合も接続失敗である
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[headers_end_event()]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Failed { status: None },
        ":status が無い場合は接続失敗になること"
    );

    // 呼び出し元へ返るエラーは従来どおり `ConnectFailed` である
    for status in [Some(500), None] {
        assert!(
            matches!(
                connect_error(ConnectOutcome::Failed { status }),
                Some(TransportError::ConnectFailed { status: actual }) if actual == status
            ),
            "{status:?} が ConnectFailed のまま返ること"
        );
    }
}

/// 確立前に届いたプロトコル交渉失敗の `SessionClosed` は確立にしない
///
/// draft-ietf-webtrans-http3-16 §3.3 の判定は h3 層 (`handle_wt_connect_response`) が行い、
/// 交渉に失敗すると `WT_ALPN_ERROR` の `SessionClosed` を発行して `SessionEstablished` は
/// 発行しない。h3 層は `SessionClosed` を発行したあとにもヘッダーのイベント (`:status` を含む) を
/// 発行するため、同じバッチに 2xx の `:status` と `HeadersEnd` があっても失敗として扱う。
#[test]
fn connect_outcome_reports_protocol_negotiation_failure() {
    let alpn_error = WtErrorCode::AlpnError as u64;

    // h3 層が交渉失敗時に発行するイベント列 (`SessionClosed` のあとにヘッダーが続く)
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        session_closed_event(alpn_error),
        headers_begin_event(),
        status_header_event(200),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::ProtocolNegotiationFailed {
            error_code: alpn_error
        },
        "2xx の :status が同じバッチにあっても交渉失敗として確定すること"
    );

    // ヘッダーのイベントを発行せず `SessionClosed` だけを届ける経路でも失敗になる
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[session_closed_event(alpn_error)]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::ProtocolNegotiationFailed {
            error_code: alpn_error
        },
        "ヘッダーのイベントが無くても交渉失敗として確定すること"
    );

    // 交渉失敗を観測した後に確立の通知が届いても確立にしない (防御)
    observation.observe_events(&[session_established_event()]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::ProtocolNegotiationFailed {
            error_code: alpn_error
        },
        "交渉失敗の後に SessionEstablished が届いても確立にしないこと"
    );

    // 呼び出し元へ返るエラーが交渉失敗の variant になる
    assert!(
        matches!(
            connect_error(connect_outcome(&observation)),
            Some(TransportError::ProtocolNegotiationFailed { error_code }) if error_code == alpn_error
        ),
        "交渉失敗が ProtocolNegotiationFailed として返ること"
    );
}

/// 確立前のセッション終了は交渉失敗と区別して扱う
///
/// §3.3 の交渉失敗以外の理由 (CONNECT stream の close など) で h3 層が `SessionClosed` を
/// 発行した場合もセッションを確立しないが、プロトコル交渉失敗とは別の結果にする。
/// 終了コードは h3 層のイベント処理がログに残すため、判定結果は持たない。
#[test]
fn connect_outcome_separates_other_session_closed_from_protocol_negotiation_failure() {
    let session_gone = WtErrorCode::SessionGone as u64;
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[session_closed_event(session_gone)]);
    let outcome = connect_outcome(&observation);
    assert_eq!(
        outcome,
        ConnectOutcome::ConnectionClosed,
        "交渉失敗以外の終了は接続エラーとして扱うこと"
    );

    // 呼び出し元へ返るエラーは交渉失敗ではない
    assert!(
        matches!(
            connect_error(outcome),
            Some(TransportError::ConnectionClosed)
        ),
        "交渉失敗以外の確立前終了は ConnectionClosed として返ること"
    );
}

/// `:status` が複数届いた場合は先頭だけを採用する
///
/// h3 層は `:status` を `find` で先頭だけ見るため、2 つ目以降の `:status` で上書きすると
/// h3 層の判定とずれる。h3 層は重複した `:status` を malformed (`H3_MESSAGE_ERROR`) として
/// 拒否するため通常は届かないが、届いた場合も先頭に合わせる。パースできない `:status` も
/// 先頭の値として採用し、不在と同じ `None` として扱う。
#[test]
fn connect_outcome_keeps_first_status_header() {
    // 先頭が 2xx 以外なら、後続に 2xx があっても接続失敗である
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        headers_begin_event(),
        status_header_event(500),
        status_header_event(200),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Failed { status: Some(500) },
        "先頭の :status で判定すること"
    );

    // 先頭がパースできない場合は :status 不在と同じ扱いになる
    let invalid_status = Event::Header {
        stream_id: CONNECT_STREAM_ID,
        name: b":status".to_vec(),
        value: b"abc".to_vec(),
    };
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        headers_begin_event(),
        invalid_status,
        status_header_event(200),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Failed { status: None },
        "パースできない :status を不在と同じ扱いにすること"
    );
}

/// 確立前に drain を観測したら待機を終える
///
/// h3 層は HTTP/3 GOAWAY / `WT_DRAIN_SESSION` を受けると `Pending` のセッションを
/// `Draining` へ遷移させ、`SessionDraining` を発行して `SessionEstablished` は発行しない。
/// 2xx の `:status` を受け取っていても確立しないため、drain を観測したら待機を終える (§4.7)。
#[test]
fn connect_outcome_ends_wait_when_session_drains_before_establishment() {
    // GOAWAY が先に観測され、そのあとに 2xx のレスポンスが届く順序
    let mut observation = ConnectObservation::default();
    observation.observe_events(&[
        session_draining_event(),
        headers_begin_event(),
        status_header_event(200),
        headers_end_event(),
    ]);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::SessionDraining,
        "2xx の :status を受け取っていても drain では確立しないこと"
    );
    assert!(
        matches!(
            connect_error(connect_outcome(&observation)),
            Some(TransportError::ConnectionClosed)
        ),
        "drain は既存の接続エラーとして返ること"
    );
}

/// 共有しているセッションの状態からも drain / 終了を観測する
///
/// h3 層のイベントは 1 つのタスクが drain すると他のタスクには届かない。制御ストリームを
/// 処理するルーティングタスクは GOAWAY 由来の `SessionDraining` を自分で drain して
/// セッション状態へ反映するため、イベント列を観測できない場合でも共有状態から観測して
/// 待機を終える。接続エラーで接続を閉じた場合もセッションが終了するため確立しない。
#[test]
fn connect_outcome_observes_shared_session_state() {
    // drain を共有状態から観測する
    let mut observation = ConnectObservation::default();
    observation.observe_session_state(WtSessionState::Draining);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::SessionDraining,
        "共有状態の drain でも確立しないこと"
    );

    // 終了を共有状態から観測した場合は終了コードが分からない
    for state in [
        WtSessionState::ClosedByPeer,
        WtSessionState::ClosedLocally,
        // 接続エラーで接続を閉じた場合も終了である
        WtSessionState::ConnectionFailed,
    ] {
        let mut observation = ConnectObservation::default();
        observation.observe_session_state(state);
        assert_eq!(
            connect_outcome(&observation),
            ConnectOutcome::ConnectionClosed,
            "{state:?} を観測したら確立しないこと"
        );
        assert!(
            matches!(
                connect_error(connect_outcome(&observation)),
                Some(TransportError::ConnectionClosed)
            ),
            "{state:?} は既存の接続エラーとして返ること"
        );
    }

    // 確立していなければ何も起きない (判定は保留のまま)
    let mut observation = ConnectObservation::default();
    observation.observe_session_state(WtSessionState::Active);
    assert_eq!(
        connect_outcome(&observation),
        ConnectOutcome::Pending,
        "Active の観測だけでは判定しないこと"
    );
}

/// `WT_ALPN_ERROR` で閉じるのはプロトコル交渉失敗の判定だけである
///
/// draft-ietf-webtrans-http3-16 §3.3 の MUST はアプリケーションプロトコル交渉の失敗に対する
/// ものであり、2xx 以外の応答 (§3.2) や確立前の終了 (§6) では接続を閉じない。
#[test]
fn closes_with_wt_alpn_error_only_for_protocol_negotiation_failure() {
    assert!(
        closes_with_wt_alpn_error(ConnectOutcome::ProtocolNegotiationFailed {
            error_code: WtErrorCode::AlpnError as u64
        }),
        "交渉失敗では WT_ALPN_ERROR で接続を閉じること"
    );

    for outcome in [
        ConnectOutcome::Pending,
        ConnectOutcome::Established,
        ConnectOutcome::Failed { status: Some(500) },
        ConnectOutcome::Failed { status: None },
        ConnectOutcome::ConnectionClosed,
        ConnectOutcome::SessionDraining,
    ] {
        assert!(
            !closes_with_wt_alpn_error(outcome),
            "交渉失敗以外では WT_ALPN_ERROR で接続を閉じないこと: {outcome:?}"
        );
    }
}

/// 二次的な feed エラー (H3_MESSAGE_ERROR) を作る
///
/// h3 層は交渉失敗で `SessionClosed` を積んだあと、終了済みセッションへの追加 DATA を
/// H3_MESSAGE_ERROR にすることがある。この二次的なエラーが交渉失敗の判定より先に
/// 返らないことを固定するために使う。
fn secondary_feed_error() -> TransportError {
    TransportError::Http3(shiguredo_http3::Error::StreamError(
        shiguredo_http3::ErrorCode::MessageError,
    ))
}

/// 交渉失敗のバッチは「クローズ → 交渉失敗のエラー返却」の順になる
///
/// draft-ietf-webtrans-http3-16 §3.3 の MUST はセッションを `WT_ALPN_ERROR` で閉じることで
/// あり、同じ feed が返した二次的なエラー (終了済みセッションへの追加 DATA に対する
/// H3_MESSAGE_ERROR など) を先に返すと MUST の通知が飛ぶ。呼び出し側はこの並びの順に
/// 実行するため、順序を入れ替えるとこのテストが落ちる。
#[test]
fn connect_actions_close_before_returning_protocol_negotiation_failure() {
    let alpn_error = WtErrorCode::AlpnError as u64;
    let outcome = ConnectOutcome::ProtocolNegotiationFailed {
        error_code: alpn_error,
    };

    // クローズは feed の結果に依存しないため、二次的なエラーの有無で並びは変わらない
    for feed_error in [Some(secondary_feed_error()), None] {
        let actions = connect_actions(outcome, feed_error);
        assert_eq!(
            actions.len(),
            2,
            "交渉失敗ではクローズとエラー返却の 2 操作になること"
        );
        assert!(
            matches!(actions[0], ConnectAction::CloseWithWtAlpnError),
            "WT_ALPN_ERROR でのクローズが先に来ること"
        );
        assert!(
            matches!(
                &actions[1],
                ConnectAction::ReturnError(TransportError::ProtocolNegotiationFailed { error_code })
                    if *error_code == alpn_error
            ),
            "返すエラーが交渉失敗の variant であること (二次的なエラーより優先される)"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                ConnectAction::ReturnError(TransportError::Http3(_))
            )),
            "二次的なエラーは伝播しないこと"
        );
    }
}

/// 2xx 以外の応答では feed のエラーが重なっても判定由来の `ConnectFailed` が優先される
///
/// 判定が確定した場合は同じ feed が返した二次的なエラーを伝播せず、捨てた事実と内容を warn に
/// 残す。交渉失敗で並びを固定するテストと対にして、`Failed` でも同じ優先順位になることを
/// 固定する。
#[test]
fn connect_actions_prefers_connect_failed_over_secondary_feed_error() {
    let status = Some(500);
    let outcome = ConnectOutcome::Failed { status };
    let (actions, count, messages) =
        with_warn_recorder(|| connect_actions(outcome, Some(secondary_feed_error())));

    assert_eq!(
        actions.len(),
        1,
        "接続失敗では feed のエラーが重なってもエラー返却の 1 操作になること"
    );
    assert!(
        matches!(
            &actions[0],
            ConnectAction::ReturnError(TransportError::ConnectFailed { status: actual })
                if *actual == status
        ),
        "判定由来の ConnectFailed が返ること: {actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, ConnectAction::ReturnError(TransportError::Http3(_)))),
        "二次的な feed のエラーは伝播しないこと"
    );
    assert_eq!(count, 1, "捨てた二次的なエラーの warn が 1 回だけ出ること");
    assert_eq!(
        messages,
        [format!(
            "Discarding the secondary feed error because the CONNECT outcome is already determined ({outcome:?}): {}",
            secondary_feed_error()
        )],
        "捨てた事実と二次的なエラーの内容が warn に残ること"
    );
}

/// 交渉失敗以外のバッチでは接続を閉じず、保留のときは feed の結果を伝播する
#[test]
fn connect_actions_never_close_for_other_outcomes() {
    // 2xx 以外の応答 / 確立前の終了 / drain は、いずれもエラー返却の 1 操作になる
    for outcome in [
        ConnectOutcome::Failed { status: Some(500) },
        ConnectOutcome::Failed { status: None },
        ConnectOutcome::ConnectionClosed,
        ConnectOutcome::SessionDraining,
    ] {
        let actions = connect_actions(outcome, None);
        assert_eq!(
            actions.len(),
            1,
            "{outcome:?} ではエラー返却の 1 操作になること"
        );
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, ConnectAction::CloseWithWtAlpnError)),
            "{outcome:?} では接続を閉じないこと"
        );
    }

    // 確立は確立の反映だけ、保留は何もしない (待機を続ける)
    let actions = connect_actions(ConnectOutcome::Established, None);
    assert_eq!(actions.len(), 1, "確立では 1 操作になること");
    assert!(
        matches!(actions[0], ConnectAction::Established),
        "確立を反映すること"
    );
    assert!(
        connect_actions(ConnectOutcome::Pending, None).is_empty(),
        "保留では何もしないこと"
    );

    // feed がエラーを返した場合は判定が確定していなければ伝播する
    for outcome in [ConnectOutcome::Pending, ConnectOutcome::Established] {
        let actions = connect_actions(outcome, Some(secondary_feed_error()));
        assert!(
            actions.iter().any(|action| matches!(
                action,
                ConnectAction::ReturnError(TransportError::Http3(_))
            )),
            "{outcome:?} では feed のエラーを伝播すること"
        );
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, ConnectAction::CloseWithWtAlpnError)),
            "{outcome:?} では接続を閉じないこと"
        );
    }
}

/// 交渉失敗の接続クローズには WT_ALPN_ERROR をそのまま載せる
///
/// draft-ietf-webtrans-http3-16 §3.3 は交渉失敗時に `WT_ALPN_ERROR` でセッションを閉じる
/// MUST を定める。数値は依存 crate の定義を使い、実装側に直書きしない (§9.5 の登録値で固定する)。
#[test]
fn wt_alpn_error_carries_the_registered_error_code() {
    assert_eq!(
        WtErrorCode::AlpnError as u64,
        0x0817b3dd,
        "WT_ALPN_ERROR が §9.5 の登録値であること"
    );
    assert_eq!(
        wt_alpn_error(),
        WtErrorCode::AlpnError as u64,
        "接続クローズに載せる値が WT_ALPN_ERROR であること"
    );
}

/// 交渉失敗の表示には §9.5 の登録値と同じ桁数の終了コードが含まれる
#[test]
fn protocol_negotiation_failed_message_includes_registered_error_code() {
    let error = TransportError::ProtocolNegotiationFailed {
        error_code: WtErrorCode::AlpnError as u64,
    };
    let message = error.to_string();
    assert!(
        message.contains(&format!("{:#010x}", WtErrorCode::AlpnError as u64)),
        "表示に §9.5 の登録値と同じ桁数の終了コードが含まれること: {message}"
    );
}

/// 実ループバック接続で WebTransport over HTTP/3 の最大 datagram サイズを取得できること
///
/// draft-ietf-webtrans-overview-14 §4.2: 「The application MUST be provided with the
/// maximum datagram size that it can send.」QUIC の DATAGRAM ペイロード上限から
/// HTTP/3 datagram のヘッダー長 (Quarter Stream ID の可変長整数) を引いた値を返す。
#[tokio::test]
async fn wt_h3_max_datagram_size_subtracts_http3_datagram_overhead() {
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            // accept_wt_h3_loopback_peer はクライアントの MOQT SETUP を待つため、
            // WtSession を MOQT に引き渡さず、制御ストリームへ SETUP だけを送る。
            let mut moqt = Session::new_client(Transport::WebTransport, SetupOptions::new())
                .expect("クライアントの MOQT 状態機械を作れること");
            let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
                panic!("クライアントの SETUP が生成されること");
            };
            let setup_bytes =
                encode_control_stream_setup(&setup, moqt.peer_control_message_size_limit().bytes())
                    .expect("MOQT SETUP をエンコードできること");
            let mut control = wt
                .open_uni_stream()
                .await
                .expect("MOQT 制御ストリームを開けること");
            control
                .send(Bytes::from(setup_bytes))
                .await
                .expect("クライアントの MOQT SETUP を送れること");

            let overhead = {
                let s = wt
                    .state
                    .lock()
                    .expect("接続状態の mutex が poison されていないこと");
                s.h3_conn
                    .send_datagram(wt.session_id, &[])
                    .expect("空の HTTP/3 datagram をエンコードできること")
                    .len()
            };
            let quic_max = wt
                .handle
                .max_datagram_size()
                .await
                .expect("QUIC の DATAGRAM ペイロード上限を取得できること");
            let max = wt
                .max_datagram_size()
                .await
                .expect("WebTransport の最大 datagram サイズを取得できること");
            assert!(overhead > 0, "HTTP/3 datagram のヘッダー長が正であること");
            assert!(
                quic_max > overhead,
                "QUIC の上限が HTTP/3 datagram のヘッダー長より大きいこと: {quic_max} <= {overhead}"
            );
            assert_eq!(
                max,
                quic_max - overhead,
                "QUIC の上限から HTTP/3 datagram のヘッダー長を引いた値になること"
            );
            (wt, control)
        };
        let peer = async move { accept_wt_h3_loopback_peer(&mut server).await };
        let (_client, _peer) = tokio::join!(client, peer);
    })
    .await;
    assert!(
        result.is_ok(),
        "WebTransport over HTTP/3 の最大 datagram サイズを取得できること"
    );
}

/// セッション終了テスト用に、MOQT SETUP を送り待機中のストリームを開く
///
/// 制御ストリーム (SETUP)、クライアント開始の単方向ストリーム、双方向ストリームを
/// 開いたまま送受信を待機させない。返り値は順に制御、単方向、双方向の送信側、双方向の
/// 受信側である。
async fn open_idle_streams_for_session_gone_test(
    wt: &mut WtSession,
) -> (WtSendStream, WtSendStream, WtSendStream, WtRecvStream) {
    use shiguredo_moqt::parameter::SetupOptions;
    use shiguredo_moqt::session::core::Session;
    use shiguredo_moqt::session::types::{SessionEvent, Transport};
    use shiguredo_moqt::stream::encode_control_stream_setup;

    // accept_wt_h3_loopback_peer はクライアントの MOQT SETUP を待つため、
    // WtSession を MOQT に引き渡さず、制御ストリームへ SETUP だけを送る。
    let mut moqt = Session::new_client(Transport::WebTransport, SetupOptions::new())
        .expect("クライアントの MOQT 状態機械を作れること");
    let Some(SessionEvent::SendControl(setup)) = moqt.poll_event() else {
        panic!("クライアントの SETUP が生成されること");
    };
    let setup_bytes =
        encode_control_stream_setup(&setup, moqt.peer_control_message_size_limit().bytes())
            .expect("MOQT SETUP をエンコードできること");
    let mut control = wt
        .open_uni_stream()
        .await
        .expect("MOQT 制御ストリームを開けること");
    control
        .send(Bytes::from(setup_bytes))
        .await
        .expect("クライアントの MOQT SETUP を送れること");
    // 送受信を待機しないストリームを開いたまま保持する
    let uni = wt
        .open_uni_stream()
        .await
        .expect("単方向ストリームを開けること");
    let bidi = wt
        .open_bi_stream()
        .await
        .expect("双方向ストリームを開けること");
    let (bidi_send, bidi_recv) = bidi.into_parts();
    (control, uni, bidi_send, bidi_recv)
}

/// クライアントが開いた待機中の単方向・双方向ストリームをサーバー側で受理する
async fn accept_idle_client_streams_for_session_gone_test(
    peer: &mut H3LoopbackPeer,
) -> (tobi_quic::ReceiveStream, tobi_quic::BidirectionalStream) {
    let uni_recv = peer
        .acceptor
        .accept_receive_stream()
        .await
        .expect("クライアント開始の単方向ストリームを受理できること");
    let bidi = peer
        .acceptor
        .accept_bidirectional_stream()
        .await
        .expect("クライアント開始の双方向ストリームを受理できること");
    (uni_recv, bidi)
}

/// 待機中だったクライアント開始ストリームが WT_SESSION_GONE で中断されたことを確認する
///
/// draft-ietf-webtrans-http3-17 §6: 「the endpoint MUST reset the send side and abort
/// reading on the receive side of all unidirectional and bidirectional streams associated
/// with the session ... using the WT_SESSION_GONE error code」。
async fn assert_idle_client_streams_aborted_with_session_gone(
    peer: &H3LoopbackPeer,
    mut uni_recv: tobi_quic::ReceiveStream,
    bidi: tobi_quic::BidirectionalStream,
) {
    let mut expected_uni_header = Vec::new();
    StreamHeader::new(peer.session_id)
        .expect("CONNECT の ID が有効であること")
        .encode_unidirectional(&mut expected_uni_header);
    let (uni_code, uni_reliable_size, uni_data) = recv_until_reset(&mut uni_recv).await;
    assert_eq!(
        uni_code, WT_SESSION_GONE,
        "待機中の単方向ストリームが WT_SESSION_GONE で reset されること"
    );
    assert_eq!(
        uni_reliable_size,
        Some(expected_uni_header.len() as u64),
        "RESET_STREAM_AT の Reliable Size が WebTransport ヘッダー長になること"
    );
    assert!(
        uni_data.starts_with(&expected_uni_header),
        "reset 前に WebTransport の単方向ヘッダーが届くこと"
    );

    let (_bidi_send, mut bidi_recv) = bidi.split();
    let bidi_id = bidi_recv.id();
    let mut expected_bidi_header = Vec::new();
    StreamHeader::new(peer.session_id)
        .expect("CONNECT の ID が有効であること")
        .encode_bidirectional(&mut expected_bidi_header);
    let (bidi_code, bidi_reliable_size, bidi_data) = recv_until_reset(&mut bidi_recv).await;
    assert_eq!(
        bidi_code, WT_SESSION_GONE,
        "待機中の双方向ストリームの送信側が WT_SESSION_GONE で reset されること"
    );
    assert_eq!(
        bidi_reliable_size,
        Some(expected_bidi_header.len() as u64),
        "RESET_STREAM_AT の Reliable Size が WebTransport ヘッダー長になること"
    );
    assert!(
        bidi_data.starts_with(&expected_bidi_header),
        "reset 前に WebTransport の双方向ヘッダーが届くこと"
    );

    // 双方向ストリームの受信側は STOP_SENDING で中断される。サーバー側の送信方向に
    // STOP_SENDING が届く。CONNECT stream 自身にも STOP_SENDING (stream id 0) が送られる
    // ため (draft-ietf-webtrans-http3-17 §6 の全ストリームが対象)、目的のストリーム ID が
    // 届くまで読み飛ばす。
    let (stop_id, stop_code) = loop {
        let (stop_id, stop_code) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            peer.handle.accept_stop_sending(),
        )
        .await
        .expect("STOP_SENDING が届くこと")
        .expect("STOP_SENDING を観測できること");
        if stop_id == bidi_id {
            break (stop_id, stop_code);
        }
        assert_eq!(
            stop_id, 0,
            "双方向ストリーム以外では CONNECT stream の STOP_SENDING だけを観測すること"
        );
        assert_eq!(
            stop_code, WT_SESSION_GONE,
            "CONNECT stream の STOP_SENDING も WT_SESSION_GONE であること"
        );
    };
    assert_eq!(
        stop_id, bidi_id,
        "待機中の双方向ストリームの受信側が STOP_SENDING の対象になること"
    );
    assert_eq!(
        stop_code, WT_SESSION_GONE,
        "STOP_SENDING が WT_SESSION_GONE で送られること"
    );
}

/// ローカル close で待機中のストリームが WT_SESSION_GONE で中断されること
///
/// ストリームを開いたまま送受信を待機させずにセッションをローカルから閉じ、
/// ピアが WT_SESSION_GONE の RESET_STREAM_AT と STOP_SENDING を観測することを確認する。
#[tokio::test]
async fn wt_h3_idle_streams_aborted_with_session_gone_on_local_close() {
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            let idle = open_idle_streams_for_session_gone_test(&mut wt).await;
            wt.close(MoqtCloseCode::Capsule(0), "bye")
                .await
                .expect("セッションをローカルから閉じられること");
            // サーバーが中断を観測するまでストリームとセッションを保持する
            let _ = done_rx.await;
            (wt, idle)
        };
        let peer = async move {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;
            let (uni_recv, bidi) =
                accept_idle_client_streams_for_session_gone_test(&mut peer).await;
            assert_idle_client_streams_aborted_with_session_gone(&peer, uni_recv, bidi).await;
            let _ = done_tx.send(());
            peer
        };
        let (_client, _peer) = tokio::join!(client, peer);
    })
    .await;
    assert!(
        result.is_ok(),
        "ローカル close で待機中のストリームが WT_SESSION_GONE で中断されること"
    );
}

/// peer からの WT_CLOSE_SESSION で待機中のストリームが WT_SESSION_GONE で中断されること
///
/// ストリームを開いたまま送受信を待機させずに peer が WT_CLOSE_SESSION を送って
/// セッションを終了し、クライアントが WT_SESSION_GONE の RESET_STREAM_AT と
/// STOP_SENDING を送ることを確認する。
#[tokio::test]
async fn wt_h3_idle_streams_aborted_with_session_gone_on_peer_close() {
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            let idle = open_idle_streams_for_session_gone_test(&mut wt).await;
            // サーバーが中断を観測するまでストリームとセッションを保持する
            let _ = done_rx.await;
            (wt, idle)
        };
        let peer = async move {
            let mut peer = accept_wt_h3_loopback_peer(&mut server).await;
            let (uni_recv, bidi) =
                accept_idle_client_streams_for_session_gone_test(&mut peer).await;

            // peer からの WT_CLOSE_SESSION を CONNECT stream に DATA フレームとして送り、
            // 直後に FIN で CONNECT stream を閉じる (draft-ietf-webtrans-http3-17 §6)。
            let capsule = shiguredo_http3::webtransport::capsule::Capsule::CloseSession {
                error_code: 0,
                message: "bye".to_string(),
            };
            let mut buf = Vec::new();
            capsule.encode_as_data_frame(&mut buf);
            peer._connect_send
                .send_all(&buf)
                .await
                .expect("WT_CLOSE_SESSION を送れること");
            peer._connect_send
                .finish()
                .await
                .expect("CONNECT stream を FIN できること");

            assert_idle_client_streams_aborted_with_session_gone(&peer, uni_recv, bidi).await;
            let _ = done_tx.send(());
            peer
        };
        let (_client, _peer) = tokio::join!(client, peer);
    })
    .await;
    assert!(
        result.is_ok(),
        "peer からの WT_CLOSE_SESSION で待機中のストリームが WT_SESSION_GONE で中断されること"
    );
}

/// WebTransport over HTTP/3 の exporter は tobi-quic が公開していないため Unsupported になること
///
/// draft-ietf-webtrans-http3-17 §4.8 は TLS keying material exporter を定めるが、
/// 依存する tobi-quic の公開 API に exporter が無く、TLS 接続を tobi-quic が所有するため
/// 実装できない。必要な上流 API は `tobi_quic::Connection` の exporter
/// (例: `export_keying_material`) である。
#[tokio::test]
async fn wt_h3_export_keying_material_is_unsupported() {
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (mut server, _cert) = start_h3_loopback_server();
        let config = ClientConfig::new(server.local_addr(), "localhost")
            .enable_webtransport(wt_h3_settings())
            .insecure();
        let client = async move {
            let mut wt = WtClient::connect(config, "/moq")
                .await
                .expect("クライアントが WebTransport に接続できること");
            let idle = open_idle_streams_for_session_gone_test(&mut wt).await;
            let handle =
                crate::transport::StreamHandle::WtH3(Arc::new(tokio::sync::Mutex::new(wt)));
            let mut output = [0u8; 16];
            let error = handle
                .export_keying_material(b"label", b"context", &mut output)
                .await
                .expect_err("WebTransport over HTTP/3 の exporter は Unsupported になること");
            assert!(
                matches!(error, TransportError::Unsupported(_)),
                "Unsupported として返ること: {error:?}"
            );
            (handle, idle)
        };
        let peer = async move { accept_wt_h3_loopback_peer(&mut server).await };
        let (_client, _peer) = tokio::join!(client, peer);
    })
    .await;
    assert!(
        result.is_ok(),
        "WebTransport over HTTP/3 の exporter が Unsupported として返ること"
    );
}
