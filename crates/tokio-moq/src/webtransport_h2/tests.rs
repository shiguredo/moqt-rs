use super::*;

use crate::webtransport::{
    MAX_BUFFERED_DATAGRAMS, MAX_BUFFERED_STREAMS, WT_BUFFERED_STREAM_REJECTED,
};

/// Extended CONNECT の必須フィールドが設定される
#[test]
fn build_connect_headers_sets_extended_connect_fields() {
    let headers =
        build_connect_headers("relay.example.com:4443", "/path?x=1").expect("構築に成功すること");
    let value = |name: &[u8]| {
        headers
            .iter()
            .find(|h| h.name() == name)
            .map(HeaderField::value)
    };
    assert_eq!(value(b":method"), Some(b"CONNECT".as_slice()));
    assert_eq!(value(b":protocol"), Some(WEBTRANSPORT_PROTOCOL));
    assert_eq!(value(b":scheme"), Some(b"https".as_slice()));
    assert_eq!(
        value(b":authority"),
        Some(b"relay.example.com:4443".as_slice())
    );
    assert_eq!(value(b":path"), Some(b"/path?x=1".as_slice()));
}

/// MOQT のプロトコル識別子を WT-Available-Protocols で通知する
#[test]
fn build_connect_headers_offers_moqt_protocol() {
    let headers = build_connect_headers("example.com", "/").expect("構築に成功すること");
    let available = headers
        .iter()
        .find(|h| h.name() == b"wt-available-protocols")
        .map(HeaderField::value)
        .expect("WT-Available-Protocols が設定されること");
    // RFC 8941 の sf-string を 1 要素の List として送る。draft-23 の識別子は moqt-23 である
    assert_eq!(available, br#""moqt-23""#);
}

/// 2xx 応答の WT-Protocol が moqt-23 なら受理する
#[test]
fn verify_wt_protocol_accepts_moqt_23() {
    let headers = vec![HeaderField::from_static(b"wt-protocol", b"\"moqt-23\"")];
    verify_wt_protocol(&headers).expect("moqt-23 は受理されること");
}

/// WT-Protocol のパラメータは無視する (RFC 8941 / draft §3.3)
#[test]
fn verify_wt_protocol_ignores_parameters() {
    let headers = vec![HeaderField::from_static(b"wt-protocol", b"\"moqt-23\";x=1")];
    verify_wt_protocol(&headers).expect("パラメータ付きでも受理されること");
}

/// WT-Protocol が無い / 別の値 / List / 非 String は交渉失敗にする
#[test]
fn verify_wt_protocol_rejects_invalid_selection() {
    for value in [
        // draft 22 の識別子 (draft-22 の相手を draft-23 として受け入れない)
        &b"\"moqt-22\""[..],
        // List (Item of String ではない)
        &b"\"moqt-23\", \"moqt-22\""[..],
        // 非 String
        &b"token"[..],
    ] {
        let headers = vec![HeaderField::new(b"wt-protocol", value).expect("構築に成功すること")];
        let error = verify_wt_protocol(&headers).expect_err("拒否されること");
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "エラー: {error:?}"
        );
    }
    let error = verify_wt_protocol(&[]).expect_err("WT-Protocol 無しは拒否されること");
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "エラー: {error:?}"
    );
}

/// SETTINGS に WebTransport の初期フロー制御値を設定する
#[test]
fn build_limits_advertises_webtransport_settings() {
    let limits = build_limits(&WtConfig::default()).expect("構築に成功すること");
    assert!(limits.enable_connect_protocol());
    assert!(limits.wt_enabled());
    let config = WtConfig::default();
    assert_eq!(
        limits.wt_initial_max_data(),
        Some(config.initial_max_data as u32)
    );
    assert_eq!(
        limits.wt_initial_max_streams_uni(),
        Some(config.initial_max_streams_uni as u32)
    );
}

/// build_limits が WtConfig の 6 つの初期値を SETTINGS へ写す
///
/// draft-ietf-webtrans-http2-16 §4.3.1 / §11.2: `SETTINGS_WT_INITIAL_MAX_*` は
/// session data / stream data (uni / bidi local / bidi remote) / streams (uni / bidi) に
/// 対応する。フィールドの取り違えを検出するため、すべて異なる値で検証する。
#[test]
fn build_limits_maps_each_webtransport_setting() {
    let config = WtConfig {
        initial_max_data: 2_000_001,
        initial_max_stream_data_uni: 2_000_002,
        initial_max_stream_data_bidi_local: 2_000_003,
        initial_max_stream_data_bidi_remote: 2_000_004,
        initial_max_streams_uni: 2_000_005,
        initial_max_streams_bidi: 2_000_006,
    };
    let limits = build_limits(&config).expect("構築に成功すること");
    assert_eq!(limits.wt_initial_max_data(), Some(2_000_001));
    assert_eq!(limits.wt_initial_max_stream_data_uni(), Some(2_000_002));
    assert_eq!(
        limits.wt_initial_max_stream_data_bidi_local(),
        Some(2_000_003)
    );
    assert_eq!(
        limits.wt_initial_max_stream_data_bidi_remote(),
        Some(2_000_004)
    );
    assert_eq!(limits.wt_initial_max_streams_uni(), Some(2_000_005));
    assert_eq!(limits.wt_initial_max_streams_bidi(), Some(2_000_006));
}

/// 既定のフロー制御窓が制御メッセージ 1 通分を運べること
///
/// draft-ietf-moq-transport-23 §15.5 (Resource Exhaustion): 制御メッセージ全体を
/// バッファする端点は、ストリームごとに 1 メッセージ分のフロー制御を peer へ与えないと
/// deadlock する。既定の `WtConfig` の単方向ストリーム窓が、既定の
/// `MAX_CONTROL_MESSAGE_SIZE` (65535 バイト) とヘッダ (Type + Length の最大 18 バイト) を
/// 満たすことを固定する。QUIC 直接接続と QMux は 16 MiB の窓を使うため、最も狭い
/// WebTransport over HTTP/2 で検証する。
#[test]
fn wt_config_stream_window_covers_control_message_limit() {
    // Type と Length はそれぞれ最大 9 バイトの vi64 である
    const CONTROL_MESSAGE_HEADER_MAX: u64 = 18;
    let config = WtConfig::default();
    assert!(
        config.initial_max_stream_data_uni
            >= shiguredo_moqt::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE
                + CONTROL_MESSAGE_HEADER_MAX,
        "単方向ストリーム窓が制御メッセージ 1 通分に足りない: {}",
        config.initial_max_stream_data_uni
    );
}

/// ClientConfig のビルダーが値を設定する
#[test]
fn client_config_builders_set_fields() {
    let addr: SocketAddr = "127.0.0.1:4443".parse().expect("解釈に成功すること");
    let config = ClientConfig::new(addr, "relay.example.com")
        .authority("relay.example.com:4443")
        .ca_cert("PEM")
        .insecure()
        .receive_datagrams();
    assert_eq!(config.remote_addr, addr);
    assert_eq!(config.server_name, "relay.example.com");
    assert_eq!(config.authority, "relay.example.com:4443");
    assert_eq!(config.ca_cert_pem.as_deref(), Some("PEM"));
    assert!(config.disable_cert_validation);
    assert!(config.receive_datagrams);
    // Debug は PEM の中身を出さない
    let debug = format!("{config:?}");
    assert!(debug.contains("<PEM>"), "デバッグ情報 {debug}");
    assert!(!debug.contains("PEM,"), "デバッグ情報 {debug}");
}

/// 既定では authority を server_name と同じ値にする
#[test]
fn client_config_defaults_authority_to_server_name() {
    let addr: SocketAddr = "127.0.0.1:4443".parse().expect("解釈に成功すること");
    let config = ClientConfig::new(addr, "relay.example.com");
    assert_eq!(config.authority, "relay.example.com");
    assert!(!config.disable_cert_validation);
    assert!(!config.receive_datagrams);
}

/// セッションエラーの種類が HTTP/2 のエラーコードへ対応付く
#[test]
fn wt_http2_error_code_maps_session_errors() {
    assert_eq!(
        wt_http2_error_code(WtErrorKind::StreamStateError),
        Some(ErrorCode::WtStreamStateError)
    );
    assert_eq!(
        wt_http2_error_code(WtErrorKind::FlowControlError),
        Some(ErrorCode::WtFlowControlError)
    );
    assert_eq!(
        wt_http2_error_code(WtErrorKind::SessionStateError),
        Some(ErrorCode::WtError)
    );
}

/// RecvChunk の Debug は payload を出さない
#[test]
fn recv_chunk_debug_shows_length_only() {
    let chunk = RecvChunk::Data(vec![0x01, 0x02, 0x03]);
    assert_eq!(format!("{chunk:?}"), "Data(3 bytes)");
    let chunk = RecvChunk::End(RequestStreamEnd::Fin);
    assert_eq!(format!("{chunk:?}"), "End(Fin)");
}

/// 台帳に無い終端は `StreamClosed` のままにすること
///
/// peer の STOP_SENDING で終端したストリームだけを `StreamReset` にする
/// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
/// FIN / reset 済みのストリームまで `StreamReset` にすると、セッション終了と区別できない
/// 失敗が pipeline の致命判定から外れてしまう。
#[test]
fn stream_end_error_keeps_stream_closed_without_the_ledger() {
    assert!(
        matches!(stream_end_error(None), TransportError::StreamClosed),
        "台帳に無い終端は StreamClosed にすること"
    );
    assert!(
        matches!(
            stream_end_error(Some(0x1)),
            TransportError::StreamReset { error_code } if error_code == 0x1
        ),
        "台帳のエラーコードで StreamReset にすること"
    );
}

// -----------------------------------------------------------------------
// 実サーバーとの結合テスト
// -----------------------------------------------------------------------

/// テストサーバーの TLS 設定 (localhost の自己署名証明書)
fn test_server_tls() -> tokio_rustls::TlsAcceptor {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("自己署名証明書の生成に成功すること");
    let cert = certified.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der())
        .expect("秘密鍵の変換に成功すること");
    let mut config = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("既定の TLS プロトコルバージョンを構成できること")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("TLS サーバー設定の構築に成功すること");
    config.alpn_protocols = vec![H2_ALPN.to_vec()];
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

/// サーバー側の WT 出力を HTTP/2 の DATA として送る
async fn pump_server_output<S>(
    io: &mut H2Io<S>,
    wt: &mut WtSession,
    connect_stream: StreamId,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while let Some(out) = wt.poll_output() {
        for chunk in out.chunks(WT_SEND_CHUNK_SIZE) {
            io.conn
                .send_data(connect_stream, chunk.to_vec(), false)
                .map_err(|e| format!("failed to send server DATA: {e}"))?;
        }
    }
    io.flush()
        .await
        .map_err(|e| format!("failed to flush server output: {e}"))
}

/// CONNECT リクエストを受理して WebTransport セッションを確立する
///
/// `:protocol` を検証して 200 + `wt-protocol` で応答し、`WtSession::server` を構築する
/// (§3.1 / §3.2 / §3.3)。`wt_config` は SETTINGS で広告済みのローカル設定であり、
/// 実際に広告した値を SETTINGS から重ねる (§4.3.1)。ピア設定は Initial Value (全て 0) から
/// 始めてピアの SETTINGS を重ねる (§11.2)。
async fn accept_wt_connect<S>(
    io: &mut H2Io<S>,
    wt_config: &WtConfig,
    stream_id: StreamId,
    headers: &[HeaderField],
) -> std::result::Result<WtSession, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let protocol = headers
        .iter()
        .find(|h| h.name() == b":protocol")
        .map(HeaderField::value);
    if protocol != Some(WEBTRANSPORT_PROTOCOL) {
        return Err(format!("unexpected :protocol: {protocol:?}"));
    }
    let wt_protocol =
        shiguredo_http2::webtransport::serialize_wt_protocol(crate::MOQT_PROTOCOL.as_bytes())
            .map_err(|e| format!("failed to serialize wt-protocol: {e}"))?;
    let response = vec![
        HeaderField::from_static(b":status", b"200"),
        HeaderField::new(b"wt-protocol", wt_protocol)
            .map_err(|e| format!("failed to build wt-protocol: {e}"))?,
    ];
    io.conn
        .send_response(stream_id, response, false)
        .map_err(|e| format!("failed to send 200 response: {e}"))?;
    io.flush()
        .await
        .map_err(|e| format!("failed to flush the response: {e}"))?;

    let mut local = wt_config.clone();
    local.overlay_settings(io.local_settings());
    let mut peer = WtConfig::peer_default();
    peer.overlay_settings(io.remote_settings());
    let mut session = WtSession::server(local, peer);
    session
        .initiate()
        .map_err(|e| format!("WtSession::initiate failed: {e}"))?;
    Ok(session)
}

/// テスト用の WebTransport over HTTP/2 サーバー
///
/// CONNECT に 200 + WT-Protocol で応答し、client の uni stream の "hello" を受信したら
/// 自分の uni stream で "world"、双方向ストリームで "bidi-from-server"、datagram を送る。
/// client の双方向ストリームの "req" には "res" を返す。最後に WT_CLOSE_SESSION を待つ。
async fn run_test_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;

    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;

    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    let mut received = Vec::new();
    let mut sent_world = false;
    let mut saw_close = false;
    // client が開始した双方向ストリームの ID (受信した "req" に "res" を返す)
    let mut client_bidi: Option<WtStreamId> = None;
    let mut saw_stream_reset = false;
    let mut saw_stop_sending = false;

    loop {
        let event = io
            .next_event()
            .await
            .map_err(|e| format!("server next_event failed: {e}"))?;
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                wt = Some(session);
                connect_stream = Some(stream_id);
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while let Some(event) = session.poll_event() {
                    match event {
                        WtEvent::StreamOpened {
                            stream_id,
                            bidirectional: true,
                        } => {
                            client_bidi = Some(stream_id);
                        }
                        WtEvent::StreamData {
                            stream_id,
                            data,
                            fin: _,
                        } => {
                            received.extend_from_slice(&data);
                            // FIN はデータとは別の capsule で届くため、データだけで判定する
                            if Some(stream_id) == client_bidi && data == b"req" {
                                session
                                    .send_stream_data(stream_id, b"res", true)
                                    .map_err(|e| format!("echo failed: {e}"))?;
                            }
                        }
                        WtEvent::StreamReset { .. } => saw_stream_reset = true,
                        WtEvent::StopSending { .. } => saw_stop_sending = true,
                        WtEvent::SessionClosed { .. } => saw_close = true,
                        _ => {}
                    }
                }
                if !sent_world {
                    let uni = session
                        .open_uni_stream()
                        .map_err(|e| format!("open_uni_stream failed: {e}"))?;
                    session
                        .send_stream_data(uni, b"world", true)
                        .map_err(|e| format!("send_stream_data failed: {e}"))?;
                    // STOP_SENDING を受けるまで開いたままにする uni stream
                    let extra = session
                        .open_uni_stream()
                        .map_err(|e| format!("open_uni_stream failed: {e}"))?;
                    session
                        .send_stream_data(extra, b"extra", false)
                        .map_err(|e| format!("send_stream_data failed: {e}"))?;
                    let bidi = session
                        .open_bidi_stream()
                        .map_err(|e| format!("open_bidi_stream failed: {e}"))?;
                    session
                        .send_stream_data(bidi, b"bidi-from-server", true)
                        .map_err(|e| format!("send_stream_data failed: {e}"))?;
                    session
                        .send_datagram(b"datagram")
                        .map_err(|e| format!("send_datagram failed: {e}"))?;
                    sent_world = true;
                }
                pump_server_output(&mut io, session, stream_id).await?;
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                saw_close = true;
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }

    assert_eq!(
        received, b"helloreqreset-me",
        "client のデータを受信すること"
    );
    assert!(saw_close, "WT_CLOSE_SESSION を受信すること");
    assert!(saw_stream_reset, "WT_RESET_STREAM を受信すること");
    assert!(saw_stop_sending, "WT_STOP_SENDING を受信すること");
    Ok(())
}

/// TCP+TLS+HTTP/2 の実サーバーと WebTransport セッションを確立し、
/// ストリームと datagram を往復してクローズする
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_session_roundtrip_over_real_tls() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let server = tokio::spawn(run_test_server(listener, test_server_tls()));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let config = ClientConfig::new(addr, "localhost")
            .authority(format!("localhost:{}", addr.port()))
            .insecure()
            .receive_datagrams();
        let mut session = WtH2Client::connect(config, "/test")
            .await
            .expect("WebTransport セッションの確立に成功すること");

        // client → server (単方向 stream)
        let mut send = session
            .open_uni_stream()
            .await
            .expect("open_uni_stream に成功すること");
        send.send(b"hello").await.expect("send に成功すること");
        send.finish().await.expect("finish に成功すること");

        // client → server (双方向ストリーム) と server からの応答
        let (mut req_send, mut req_recv) = session
            .open_bi_stream()
            .await
            .expect("open_bi_stream に成功すること");
        req_send.send(b"req").await.expect("send に成功すること");
        req_send.finish().await.expect("finish に成功すること");
        // 送信方向を閉じたストリームへの FIN は拒否されること。bidi は自側の FIN 後も
        // `WtSession` に残るため、ストリームの不在だけでなく送信可否も見る必要がある
        // (`finish` が `Ok` を返すと、アプリは FIN が届いていないストリームを終端済みとして
        // Session へ通知してしまう)。
        match req_send.finish().await {
            Err(TransportError::StreamClosed) => {}
            other => panic!("FIN 済みストリームへの FIN は StreamClosed になること: {other:?}"),
        }
        match req_send.reset(0x1, None).await {
            Err(TransportError::StreamClosed) => {}
            other => {
                panic!("FIN 済みストリームへの reset は StreamClosed になること: {other:?}")
            }
        }
        let mut response = Vec::new();
        loop {
            match req_recv
                .recv_chunk()
                .await
                .expect("recv_chunk に成功すること")
            {
                RecvChunk::Data(data) => response.extend_from_slice(&data),
                RecvChunk::End(RequestStreamEnd::Fin) => break,
                RecvChunk::End(end) => panic!("想定外の終端: {end:?}"),
            }
        }
        assert_eq!(response, b"res", "双方向ストリームの応答を受信すること");

        // server → client (単方向 stream)
        let mut recv = session
            .accept_uni_stream()
            .await
            .expect("accept_uni_stream に成功すること");
        let mut received = Vec::new();
        loop {
            match recv.recv_chunk().await.expect("recv_chunk に成功すること") {
                RecvChunk::Data(data) => received.extend_from_slice(&data),
                RecvChunk::End(RequestStreamEnd::Fin) => break,
                RecvChunk::End(end) => panic!("想定外の終端: {end:?}"),
            }
        }
        assert_eq!(received, b"world", "server のデータを受信すること");

        // server → client (双方向ストリーム)
        let mut bi_rx = session
            .take_bi_receiver()
            .expect("bi receiver を取り出せること");
        let (_bi_send, mut bi_recv) = bi_rx
            .recv()
            .await
            .expect("server 起動の双方向ストリームを受信できること");
        let mut received = Vec::new();
        loop {
            match bi_recv
                .recv_chunk()
                .await
                .expect("recv_chunk に成功すること")
            {
                RecvChunk::Data(data) => received.extend_from_slice(&data),
                RecvChunk::End(RequestStreamEnd::Fin) => break,
                RecvChunk::End(end) => panic!("想定外の終端: {end:?}"),
            }
        }
        assert_eq!(
            received, b"bidi-from-server",
            "server 起動の双方向ストリームのデータを受信すること"
        );

        // client → server (stream の reset)
        let mut reset_send = session
            .open_uni_stream()
            .await
            .expect("open_uni_stream に成功すること");
        reset_send
            .send(b"reset-me")
            .await
            .expect("send に成功すること");
        let error = reset_send
            .reset(0x1, Some(1))
            .await
            .expect_err("WtH2 では Reliable Size 付き reset を拒否すること");
        assert!(
            matches!(error, TransportError::Unsupported(_)),
            "Unsupported になること: {error:?}"
        );
        reset_send
            .reset(0x1, None)
            .await
            .expect("reset に成功すること");

        // server → client (uni stream) への STOP_SENDING
        let mut extra = session
            .accept_uni_stream()
            .await
            .expect("accept_uni_stream に成功すること");
        match extra.recv_chunk().await.expect("recv_chunk に成功すること") {
            RecvChunk::Data(data) => assert_eq!(data, b"extra", "extra のデータを受信すること"),
            RecvChunk::End(end) => panic!("想定外の終端: {end:?}"),
        }
        extra
            .stop_sending(0x2)
            .expect("stop_sending に成功すること");

        // server → client (datagram 送信)
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let datagrams = session
                .take_buffered_datagrams()
                .expect("take_buffered_datagrams に成功すること");
            if !datagrams.is_empty() {
                assert_eq!(
                    datagrams[0], b"datagram",
                    "server の datagram を受信すること"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "datagram が届くこと"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        session
            .close(0, "done")
            .await
            .expect("close に成功すること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");

    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// CONNECT を受理し、サーバー側の TLS exporter 出力を oneshot で返すテストサーバー
///
/// draft-ietf-webtrans-http2-16 §5.3 のラベルと WebTransport Exporter Context で
/// サーバー側の `tokio_rustls::server::TlsStream` から exporter を実行する。
async fn run_exporter_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    output_tx: tokio::sync::oneshot::Sender<Vec<u8>>,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;
    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;
    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    let mut sent_output = false;
    let mut output_tx = Some(output_tx);
    loop {
        let event = io
            .next_event()
            .await
            .map_err(|e| format!("server next_event failed: {e}"))?;
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                wt = Some(session);
                connect_stream = Some(stream_id);
                let exporter_context =
                    shiguredo_http2::webtransport::exporter::serialize_exporter_context(
                        u64::from(stream_id.as_u32()),
                        b"test-label",
                        b"test-context",
                    )
                    .map_err(|e| format!("serialize_exporter_context failed: {e}"))?;
                let mut output = vec![0u8; 32];
                io.stream
                    .get_ref()
                    .1
                    .export_keying_material(
                        &mut output[..],
                        b"EXPORTER-WebTransport",
                        Some(&exporter_context),
                    )
                    .map_err(|e| format!("server TLS exporter failed: {e}"))?;
                if let Some(tx) = output_tx.take() {
                    let _ = tx.send(output);
                }
                sent_output = true;
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while session.poll_event().is_some() {}
                pump_server_output(&mut io, session, stream_id).await?;
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }
    assert!(sent_output, "サーバーが exporter 出力を計算すること");
    Ok(())
}

/// 実 HTTP/2 ループバックで両端が同じ exporter 出力を得ること
///
/// draft-ietf-webtrans-overview-14 §4.1 の「export keying material」と
/// draft-ietf-webtrans-http2-16 §5.3 のラベル / コンテキストに従い、クライアントと
/// サーバーが同じ label / context で同じ出力を得ることを確認する。異なる label と
/// context では出力が変わり、255 バイトを超える入力や空の出力は拒否される。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_export_keying_material_matches_peer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (output_tx, output_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(run_exporter_server(listener, test_server_tls(), output_tx));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let config = ClientConfig::new(addr, "localhost")
            .authority(format!("localhost:{}", addr.port()))
            .insecure();
        let mut session = WtH2Client::connect(config, "/test")
            .await
            .expect("WebTransport セッションの確立に成功すること");

        let mut output = vec![0u8; 32];
        session
            .export_keying_material(b"test-label", b"test-context", &mut output)
            .await
            .expect("TLS exporter で鍵素材を導出できること");
        let server_output = output_rx
            .await
            .expect("サーバーが exporter 出力を計算できること");
        assert_eq!(
            output, server_output,
            "両端が同じ label / context で同じ exporter 出力を得ること"
        );

        // 異なる label / context では異なる出力になる
        let mut other_label = vec![0u8; 32];
        session
            .export_keying_material(b"other-label", b"test-context", &mut other_label)
            .await
            .expect("異なる label で exporter を導出できること");
        assert_ne!(
            output, other_label,
            "異なる label では異なる exporter 出力になること"
        );
        let mut other_context = vec![0u8; 32];
        session
            .export_keying_material(b"test-label", b"other-context", &mut other_context)
            .await
            .expect("異なる context で exporter を導出できること");
        assert_ne!(
            output, other_context,
            "異なる context では異なる exporter 出力になること"
        );

        // 255 バイトを超える label / context と空の出力は拒否する
        let error = session
            .export_keying_material(&[0u8; 256], b"test-context", &mut other_label)
            .await
            .expect_err("256 バイトの label は拒否されること");
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "label 長超過は InvalidState になること: {error:?}"
        );
        let error = session
            .export_keying_material(b"test-label", &[0u8; 256], &mut other_label)
            .await
            .expect_err("256 バイトの context は拒否されること");
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "context 長超過は InvalidState になること: {error:?}"
        );
        let error = session
            .export_keying_material(b"test-label", b"test-context", &mut [])
            .await
            .expect_err("空の出力は拒否されること");
        assert!(
            matches!(error, TransportError::InvalidState(_)),
            "空の出力は InvalidState になること: {error:?}"
        );

        session
            .close(0, "done")
            .await
            .expect("close に成功すること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// CONNECT stream の clean 終了で peer close が既定値 (code 0 / 空理由) で記録されること
///
/// draft-ietf-webtrans-http2-16 §3.4: 「A WebTransport session over HTTP/2 is terminated
/// when either endpoint closes the stream associated with the CONNECT request that
/// initiated the session.」§6.12: WT_CLOSE_SESSION が無い場合の既定値は 0 と空文字列。
/// ローカル close と接続エラーでは記録せず、既存の WT_CLOSE_SESSION の値は上書きしない。
#[test]
fn record_clean_peer_close_sets_defaults_and_preserves_existing() {
    let peer_close = StdMutex::new(None);
    record_clean_peer_close(WtSessionState::Active, &peer_close);
    let close = peer_close
        .lock()
        .expect("peer close 情報の mutex が poison されていないこと")
        .clone()
        .expect("clean 終了で peer close が記録されること");
    assert_eq!(close.code, 0, "既定の終了コードは 0 であること");
    assert_eq!(close.reason, "", "既定の理由は空文字列であること");

    // 既に WT_CLOSE_SESSION で記録済みのコードと理由を保持する
    let peer_close = StdMutex::new(Some(PeerSessionClose {
        code: 0x1234,
        reason: "bye".to_string(),
    }));
    record_clean_peer_close(WtSessionState::Active, &peer_close);
    let close = peer_close
        .lock()
        .expect("peer close 情報の mutex が poison されていないこと")
        .clone()
        .expect("既存の peer close が残ること");
    assert_eq!(close.code, 0x1234, "既存の終了コードを上書きしないこと");
    assert_eq!(close.reason, "bye", "既存の理由を上書きしないこと");

    // drain 中の clean 終了は記録する
    let peer_close = StdMutex::new(None);
    record_clean_peer_close(WtSessionState::Draining, &peer_close);
    assert!(
        peer_close
            .lock()
            .expect("peer close 情報の mutex が poison されていないこと")
            .is_some(),
        "drain 中の clean 終了も記録すること"
    );

    // ローカル close と接続エラーでは記録しない
    for state in [
        WtSessionState::ClosedLocally,
        WtSessionState::ConnectionFailed,
    ] {
        let peer_close = StdMutex::new(None);
        record_clean_peer_close(state, &peer_close);
        assert!(
            peer_close
                .lock()
                .expect("peer close 情報の mutex が poison されていないこと")
                .is_none(),
            "{state:?} では clean 終了を記録しないこと"
        );
    }
}

/// CONNECT を受理し、close 信号を受けてから WT_CLOSE_SESSION の有無にかかわらず
/// CONNECT stream を FIN で閉じるテストサーバー
///
/// `close_capsule` が `Some((code, reason))` の場合は WT_CLOSE_SESSION capsule を
/// 送ってから CONNECT stream を FIN で閉じる。`None` の場合は WT_CLOSE_SESSION を
/// 送らずに FIN だけで閉じる (clean close)。
async fn run_peer_close_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    close_capsule: Option<(u32, &'static str)>,
    close_rx: tokio::sync::oneshot::Receiver<()>,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;
    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;
    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    let mut sent_close = false;
    let mut close_rx = Some(close_rx);
    loop {
        let event = if let Some(rx) = close_rx.as_mut() {
            tokio::select! {
                _ = rx => {
                    close_rx = None;
                    if let (Some(session), Some(stream_id)) =
                        (wt.as_mut(), connect_stream)
                    {
                        if let Some((code, reason)) = close_capsule {
                            session
                                .close(code, reason)
                                .map_err(|e| format!("WT_CLOSE_SESSION failed: {e}"))?;
                            pump_server_output(&mut io, session, stream_id).await?;
                        }
                        // WT_CLOSE_SESSION の有無にかかわらず CONNECT stream を FIN で閉じる
                        io.conn
                            .send_data(stream_id, Vec::new(), true)
                            .map_err(|e| format!("failed to close CONNECT stream: {e}"))?;
                        io.flush()
                            .await
                            .map_err(|e| format!("failed to flush CONNECT close: {e}"))?;
                        sent_close = true;
                    }
                    continue;
                }
                event = io.next_event() => event,
            }
        } else {
            io.next_event().await
        };
        let event = match event {
            Ok(event) => event,
            Err(e) => {
                if sent_close {
                    break;
                }
                return Err(format!("server next_event failed: {e}"));
            }
        };
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                wt = Some(session);
                connect_stream = Some(stream_id);
                // MOQT client の確立テストでも使えるようサーバーの制御ストリームを送る
                let session = wt.as_mut().ok_or("session is not established")?;
                send_server_control_setup(&mut io, session, stream_id).await?;
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while session.poll_event().is_some() {}
                pump_server_output(&mut io, session, stream_id).await?;
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }
    assert!(sent_close, "close 信号を受けて CONNECT stream を閉じること");
    Ok(())
}

/// H2 の clean close で peer_session_close が code 0 / 空理由になること
///
/// ピアが WT_CLOSE_SESSION を送らず CONNECT stream を FIN で閉じた場合に、
/// WtH2Session::peer_session_close が既定値の code 0 / 空理由を返すことを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_clean_close_records_default_peer_close() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (close_tx, close_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(run_peer_close_server(
        listener,
        test_server_tls(),
        None,
        close_rx,
    ));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let session = connect_wt_h2_session(addr).await;
        let _ = close_tx.send(());
        let mut state = session.session_state_receiver();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while *state.borrow() != WtSessionState::ClosedByPeer {
                if state.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .expect("clean close を観測できること");
        let close = session
            .peer_session_close()
            .expect("clean close で peer close が記録されること");
        assert_eq!(close.code, 0, "既定の終了コードが 0 であること");
        assert_eq!(close.reason, "", "既定の理由が空文字列であること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// H2 の WT_CLOSE_SESSION で記録した code / reason が FIN で上書きされないこと
///
/// draft-ietf-webtrans-http2-16 §6.12 の WT_CLOSE_SESSION が運んだコードと理由を
/// 保持し、その後の CONNECT stream の終了で既定値に戻さないことを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_close_session_capsule_code_is_preserved() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (close_tx, close_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(run_peer_close_server(
        listener,
        test_server_tls(),
        Some((0x1234, "bye")),
        close_rx,
    ));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let session = connect_wt_h2_session(addr).await;
        let _ = close_tx.send(());
        let mut state = session.session_state_receiver();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while *state.borrow() != WtSessionState::ClosedByPeer {
                if state.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .expect("WT_CLOSE_SESSION による終了を観測できること");
        let close = session
            .peer_session_close()
            .expect("WT_CLOSE_SESSION の peer close が記録されていること");
        assert_eq!(
            close.code, 0x1234,
            "WT_CLOSE_SESSION のコードが保持されること"
        );
        assert_eq!(
            close.reason, "bye",
            "WT_CLOSE_SESSION の理由が保持されること"
        );
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// H2 の clean close で MoqtClient が PeerClosed を通知すること
///
/// ピアが CONNECT stream を FIN で閉じると、WtH2Session の peer_session_close が
/// 既定値 (code 0 / 空理由) を返し、MoqtClient のドライバが MOQT Session へ
/// PeerClosed を通知することを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_clean_close_notifies_moqt_client_peer_closed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (close_tx, close_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(run_peer_close_server(
        listener,
        test_server_tls(),
        None,
        close_rx,
    ));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let session = connect_wt_h2_session(addr).await;
        let (mut client, _acceptor) = crate::moqt_client::MoqtClient::establish_wt_h2(
            session,
            "tokio-moq test",
            &[],
            None,
            &tokio_metrics::TaskMonitor::new(),
        )
        .await
        .expect("MOQT セッションを確立できること");
        let _ = close_tx.send(());
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let Some(event) = client.next_event().await.expect("イベントを取得できること")
                else {
                    panic!("イベントが終端しないこと");
                };
                if let crate::moqt_client::ClientEvent::Session(
                    shiguredo_moqt::session::types::SessionEvent::PeerClosed(error),
                ) = event
                {
                    break error;
                }
            }
        })
        .await
        .expect("PeerClosed イベントが届くこと");
        assert_eq!(event.code, 0, "clean close の終了コードが 0 であること");
        assert_eq!(event.reason, "", "clean close の理由が空文字列であること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// datagram を上限より多く送ってから CONNECT ストリームを閉じるテストサーバー
async fn run_datagram_buffer_limit_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;
    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;
    loop {
        let event = io
            .next_event()
            .await
            .map_err(|e| format!("server next_event failed: {e}"))?;
        if let Event::HeadersReceived {
            stream_id, headers, ..
        } = event
        {
            let mut session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
            for _ in 0..(MAX_BUFFERED_DATAGRAMS + 4) {
                session
                    .send_datagram(b"d")
                    .map_err(|e| format!("send_datagram failed: {e}"))?;
            }
            pump_server_output(&mut io, &mut session, stream_id).await?;
            // セッション終了を CONNECT ストリームの END_STREAM で伝える
            io.conn
                .send_data(stream_id, Vec::new(), true)
                .map_err(|e| format!("failed to close CONNECT stream: {e}"))?;
            io.flush()
                .await
                .map_err(|e| format!("failed to flush CONNECT close: {e}"))?;
            return Ok(());
        }
    }
}

/// 受信 datagram のバッファは上限で打ち切り、超過分を破棄する
///
/// draft-ietf-webtrans-http2-16 §5.1 / §6.11 はバッファできない datagram の破棄を許す。
/// 実装では H3 と同じ防御的上限を設け、上限内の datagram は受信順に保持する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_datagram_buffer_is_capped_and_excess_is_dropped() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let server = tokio::spawn(run_datagram_buffer_limit_server(
        listener,
        test_server_tls(),
    ));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let config = ClientConfig::new(addr, "localhost")
            .authority(format!("localhost:{}", addr.port()))
            .insecure()
            .receive_datagrams();
        let session = WtH2Client::connect(config, "/test")
            .await
            .expect("WebTransport セッションの確立に成功すること");
        let mut state = session.session_state_receiver();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while *state.borrow() != WtSessionState::ClosedByPeer {
                if state.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .expect("サーバーの終了を観測できること");
        let datagrams = session
            .take_buffered_datagrams()
            .expect("バッファされた datagram を取り出せること");
        assert_eq!(
            datagrams.len(),
            MAX_BUFFERED_DATAGRAMS,
            "バッファ上限を超えた分を破棄すること"
        );
        assert!(
            datagrams.iter().all(|datagram| datagram == b"d"),
            "上限内の datagram を保持すること"
        );
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 上限を超える数のストリームを開いてデータを送るテストサーバー
///
/// クライアントが受信チャネルを取り出さないため、上限を超えた単方向・双方向ストリームは
/// クライアントの driver が WT_STOP_SENDING / WT_RESET_STREAM で拒否する。サーバーは
/// その capsule を観測してから CONNECT ストリームを閉じる。
async fn run_stream_buffer_limit_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;
    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;
    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    let mut saw_stop_sending: Option<u64> = None;
    let mut saw_stream_reset: Option<u64> = None;
    loop {
        let event = io
            .next_event()
            .await
            .map_err(|e| format!("server next_event failed: {e}"))?;
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                wt = Some(session);
                connect_stream = Some(stream_id);
                let session = wt.as_mut().ok_or("session is not established")?;
                for _ in 0..MAX_BUFFERED_STREAMS {
                    let uni = session
                        .open_uni_stream()
                        .map_err(|e| format!("open_uni_stream failed: {e}"))?;
                    session
                        .send_stream_data(uni, b"queued", false)
                        .map_err(|e| format!("send_stream_data failed: {e}"))?;
                }
                let rejected_uni = session
                    .open_uni_stream()
                    .map_err(|e| format!("open_uni_stream failed: {e}"))?;
                session
                    .send_stream_data(rejected_uni, b"rejected", false)
                    .map_err(|e| format!("send_stream_data failed: {e}"))?;
                for _ in 0..MAX_BUFFERED_STREAMS {
                    let bidi = session
                        .open_bidi_stream()
                        .map_err(|e| format!("open_bidi_stream failed: {e}"))?;
                    session
                        .send_stream_data(bidi, b"queued", false)
                        .map_err(|e| format!("send_stream_data failed: {e}"))?;
                }
                let rejected_bidi = session
                    .open_bidi_stream()
                    .map_err(|e| format!("open_bidi_stream failed: {e}"))?;
                session
                    .send_stream_data(rejected_bidi, b"rejected", false)
                    .map_err(|e| format!("send_stream_data failed: {e}"))?;
                pump_server_output(&mut io, session, stream_id).await?;
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while let Some(event) = session.poll_event() {
                    match event {
                        WtEvent::StopSending { error_code, .. } => {
                            saw_stop_sending = Some(error_code);
                        }
                        WtEvent::StreamReset { error_code, .. } => {
                            saw_stream_reset = Some(error_code);
                        }
                        _ => {}
                    }
                }
                if saw_stop_sending.is_some() && saw_stream_reset.is_some() {
                    // クライアントが拒否を観測したので、CONNECT ストリームを閉じて終える
                    io.conn
                        .send_data(stream_id, Vec::new(), true)
                        .map_err(|e| format!("failed to close CONNECT stream: {e}"))?;
                    io.flush()
                        .await
                        .map_err(|e| format!("failed to flush CONNECT close: {e}"))?;
                    break;
                }
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        saw_stop_sending,
        Some(WT_BUFFERED_STREAM_REJECTED),
        "WT_STOP_SENDING のコードが WT_BUFFERED_STREAM_REJECTED であること"
    );
    assert_eq!(
        saw_stream_reset,
        Some(WT_BUFFERED_STREAM_REJECTED),
        "WT_RESET_STREAM のコードが WT_BUFFERED_STREAM_REJECTED であること"
    );
    Ok(())
}

/// バッファ上限を超えたストリームを WT_BUFFERED_STREAM_REJECTED で拒否する
///
/// draft-ietf-webtrans-http2-16 には draft-ietf-webtrans-http3-17 §4.6 に相当する節も
/// WT_BUFFERED_STREAM_REJECTED の登録も無い。本実装は防御的上限として同じ 32 ビットの値を
/// §6.3 の WT_STOP_SENDING と §6.2 の WT_RESET_STREAM で通知する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_rejects_buffered_streams_when_channel_is_full() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let server = tokio::spawn(run_stream_buffer_limit_server(listener, test_server_tls()));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let config = ClientConfig::new(addr, "localhost")
            .authority(format!("localhost:{}", addr.port()))
            .insecure();
        let session = WtH2Client::connect(config, "/test")
            .await
            .expect("WebTransport セッションの確立に成功すること");
        // uni_rx / bi_rx を取り出さず、上限までチャネルへ滞留させる
        let mut state = session.session_state_receiver();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while *state.borrow() != WtSessionState::ClosedByPeer {
                if state.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .expect("サーバーの終了を観測できること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// STOP_SENDING のテストで client の単方向送信ストリームへ広告する送信ウィンドウ (bytes)
///
/// これより大きいデータを送ると未送信分が driver の `pending_sends` に残り、
/// STOP_SENDING による未送信データの失敗を再現できる。
const SMALL_UNI_SEND_WINDOW: u64 = 8;

/// client のストリームへ WT_STOP_SENDING を送るテストサーバー
///
/// CONNECT に 200 + WT-Protocol で応答し、client の単方向送信ストリームの送信ウィンドウを
/// `SMALL_UNI_SEND_WINDOW` だけ広告する。client から最初のデータを受信したらそのストリームへ
/// WT_STOP_SENDING を送り、その後で自分の単方向ストリームに "alive" を送る (cancel 後も
/// セッションが継続し他のストリームが使えることを client が確認するため)。cancel 後に
/// client が新しいストリームへ送ったデータを回収し、最後に WT_CLOSE_SESSION を待つ。
async fn run_stop_sending_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    error_code: u64,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;

    // client の送信ウィンドウを小さく広告し、STOP_SENDING の時点で未送信データが
    // driver に残るようにする
    let wt_config = WtConfig {
        initial_max_stream_data_uni: SMALL_UNI_SEND_WINDOW,
        ..WtConfig::default()
    };
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;

    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    // client が開始した単方向ストリームの ID
    let mut client_uni: Option<WtStreamId> = None;
    // cancel 後に client が新しいストリームへ送ったデータ
    let mut after_cancel = Vec::new();
    let mut sent_stop_sending = false;
    let mut saw_close = false;

    loop {
        let event = io
            .next_event()
            .await
            .map_err(|e| format!("server next_event failed: {e}"))?;
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                wt = Some(session);
                connect_stream = Some(stream_id);
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while let Some(event) = session.poll_event() {
                    match event {
                        WtEvent::StreamOpened {
                            stream_id,
                            bidirectional: false,
                        } => {
                            // 最初の単方向ストリームを STOP_SENDING の対象にする
                            client_uni.get_or_insert(stream_id);
                        }
                        // client がデータを送れた = 送信ウィンドウの分だけ送信済みであり、
                        // 残りは driver の `pending_sends` に残っている
                        WtEvent::StreamData {
                            stream_id,
                            ref data,
                            fin: _,
                        } if Some(stream_id) == client_uni
                            && !data.is_empty()
                            && !sent_stop_sending =>
                        {
                            session
                                .stop_sending(stream_id, error_code)
                                .map_err(|e| format!("stop_sending failed: {e}"))?;
                            sent_stop_sending = true;
                            let uni = session
                                .open_uni_stream()
                                .map_err(|e| format!("open_uni_stream failed: {e}"))?;
                            session
                                .send_stream_data(uni, b"alive", true)
                                .map_err(|e| format!("send_stream_data failed: {e}"))?;
                        }
                        // cancel 後に client が新しいストリームへ送ったデータ
                        WtEvent::StreamData {
                            stream_id,
                            ref data,
                            ..
                        } if sent_stop_sending
                            && Some(stream_id) != client_uni
                            && !data.is_empty() =>
                        {
                            after_cancel.extend_from_slice(data);
                        }
                        WtEvent::SessionClosed { .. } => saw_close = true,
                        _ => {}
                    }
                }
                pump_server_output(&mut io, session, stream_id).await?;
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                saw_close = true;
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }

    assert!(
        sent_stop_sending,
        "client のストリームへ WT_STOP_SENDING を送ること"
    );
    assert_eq!(
        after_cancel, b"ok",
        "cancel 後も client が新しいストリームへ送信できること"
    );
    assert!(saw_close, "WT_CLOSE_SESSION を受信すること");
    Ok(())
}

/// 送信結果が該当ストリームの終端 (`StreamReset`) であることを確認する
///
/// peer の cancel は該当ストリームだけの終端であり、セッション終了
/// (`ConnectionClosed` など) と区別できる必要がある。
fn assert_stream_reset(result: Result<()>, error_code: u64, what: &str) {
    match result {
        Err(TransportError::StreamReset { error_code: actual }) => assert_eq!(
            actual, error_code,
            "{what} が peer のエラーコードで失敗すること"
        ),
        other => panic!("{what} が StreamReset になること: {other:?}"),
    }
}

/// peer の STOP_SENDING が該当ストリームだけを終端し、セッションは継続すること
///
/// driver は受信した WT_STOP_SENDING を台帳 (ストリーム ID → エラーコード) に記録し、
/// 未送信データの失敗と以降の送信の拒否を `StreamReset` にする。これによりアプリは
/// セッション終了と該当ストリームの終端を区別できる (draft-ietf-moq-transport-23
/// §6.4.2.3 (Request Cancellation and Rejection))。併せて観測チャネルで MOQT 層へ
/// cancel が伝わることを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_stop_sending_terminates_only_the_stream() {
    // cancel に載せるのは §12.5 (Stream Reset Error Codes) のコードである
    let error_code = shiguredo_moqt::error::STREAM_CANCELLED;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let server = tokio::spawn(run_stop_sending_server(
        listener,
        test_server_tls(),
        error_code,
    ));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let config = ClientConfig::new(addr, "localhost")
            .authority(format!("localhost:{}", addr.port()))
            .insecure();
        let mut session = WtH2Client::connect(config, "/test")
            .await
            .expect("WebTransport セッションの確立に成功すること");
        let mut stop_sending_rx = session
            .take_stop_sending_receiver()
            .expect("STOP_SENDING の観測 receiver を取り出せること");
        // 取り出しは 1 回だけである (2 回目以降は None)
        assert!(
            session.take_stop_sending_receiver().is_none(),
            "観測 receiver は 1 回だけ取り出せること"
        );

        // 送信ウィンドウ (SMALL_UNI_SEND_WINDOW) より大きいデータを送る。未送信分は
        // driver の `pending_sends` に残り、送信は STOP_SENDING が届くまで完了しない。
        // テスト本体を止めないよう送信は task に逃がす
        let mut send = session
            .open_uni_stream()
            .await
            .expect("open_uni_stream に成功すること");
        let stream_id = send.stream_id();
        let payload = vec![0xabu8; 64];
        let send_task = tokio::spawn(async move {
            let result = send.send(&payload).await;
            (send, result)
        });

        // MOQT 層は観測した cancel を subscription / fetch の状態遷移に使う
        let observed = stop_sending_rx
            .recv()
            .await
            .expect("STOP_SENDING の観測が届くこと");
        assert_eq!(
            observed.stream_id, stream_id,
            "cancel されたストリームの観測が届くこと"
        );
        assert_eq!(
            observed.error_code, error_code,
            "capsule が運んだ MOQT のコードがそのまま届くこと"
        );

        // 未送信データは該当ストリームの終端として失敗すること
        let (mut send, result) = send_task.await.expect("送信タスクの join に成功すること");
        assert_stream_reset(result, error_code, "未送信データの失敗");

        // cancel 後の送信は該当ストリームの終端として拒否されること
        let result = send.send(b"more").await;
        assert_stream_reset(result, error_code, "cancel 後の送信");

        // cancel 後の FIN / reset も該当ストリームの終端として拒否されること。
        // driver が拒否した場合は wt-h3 / QUIC が reset を報告する場合と同じ状態遷移になる
        // (FIN / RESET が無言で捨てられて成功として戻ると、アプリが Session へ終端を通知して
        // しまう)。
        let result = send.finish().await;
        assert_stream_reset(result, error_code, "cancel 後の FIN");
        let result = send.reset(error_code, None).await;
        assert_stream_reset(result, error_code, "cancel 後の reset");

        // cancel 後も新しいストリームへは送信できること (セッションは継続する)
        let mut resumed = session
            .open_uni_stream()
            .await
            .expect("open_uni_stream に成功すること");
        resumed
            .send(b"ok")
            .await
            .expect("cancel 後も新しいストリームへ送信できること");

        // セッションは継続し、他のストリームは使えること
        let mut recv = session
            .accept_uni_stream()
            .await
            .expect("accept_uni_stream に成功すること");
        let mut received = Vec::new();
        loop {
            match recv.recv_chunk().await.expect("recv_chunk に成功すること") {
                RecvChunk::Data(data) => received.extend_from_slice(&data),
                RecvChunk::End(RequestStreamEnd::Fin) => break,
                RecvChunk::End(end) => panic!("想定外の終端: {end:?}"),
            }
        }
        assert_eq!(
            received, b"alive",
            "cancel 後も他のストリームを受信できること"
        );

        session
            .close(0, "done")
            .await
            .expect("close に成功すること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");

    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

// -----------------------------------------------------------------------
// MOQT クライアント確立時の単方向ストリーム分類
// -----------------------------------------------------------------------

/// 制御ストリームより前に送る単方向ストリームのシナリオ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EarlyUniStreamScenario {
    /// FETCH_HEADER と SUBGROUP の既知データストリームを 2 本送る
    KnownDataStreams,
    /// PADDING ストリームを送り、client の STOP_SENDING を待ってから制御ストリームを送る
    PaddingBeforeControl,
    /// 未知のストリーム型を送る (制御ストリームは送らない)
    UnknownStreamType,
}

/// テストサーバーが client から観測したもの
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EarlyUniStreamObservation {
    /// PADDING ストリームへの STOP_SENDING の Application Error Code
    StopSending { error_code: u64 },
    /// client のセッション終了 (WT_CLOSE_SESSION) の Application Error Code
    SessionClosed { error_code: u32 },
}

/// 制御ストリームより前に送る FETCH_HEADER ストリームのバイト列
///
/// 型 varint (0x05) と Request ID (0x01)、後続バイト (0xAA 0xBB) を同じ WT_STREAM
/// capsule で送る。型判定で読み取ったチャンクに後続バイトが含まれても欠落しないことを
/// 確認するためである。
fn early_fetch_header_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut bytes);
    bytes.extend_from_slice(&[0x01, 0xAA, 0xBB]);
    bytes
}

/// 制御ストリームより前に送る SUBGROUP ストリームのバイト列
///
/// 型 varint (0x10) と後続バイトを同じ WT_STREAM capsule で送る。
fn early_subgroup_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    shiguredo_moqt::varint::encode(0x10, &mut bytes);
    bytes.extend_from_slice(b"subgroup-body");
    bytes
}

/// サーバー側の制御ストリーム SETUP をエンコードする
///
/// WebTransport 使用時は PATH / AUTHORITY を送信してはならない
/// (draft-ietf-moq-transport-23 §9.1.1 / §9.1.2)。SETUP 本文が空にならないよう
/// MOQT_IMPLEMENTATION を 1 つだけ載せる。これにより型 varint と同じチャンクで届いた
/// SETUP 本文が欠落なく読めることも確認できる。
fn server_setup_bytes() -> std::result::Result<Vec<u8>, String> {
    use shiguredo_moqt::message::{ControlMessage, Setup};
    use shiguredo_moqt::parameter::{
        DEFAULT_MAX_CONTROL_MESSAGE_SIZE, SETUP_OPTION_MOQT_IMPLEMENTATION, SetupOption,
        SetupOptionValue, SetupOptions,
    };
    let mut options = SetupOptions::new();
    options.push(SetupOption {
        option_type: SETUP_OPTION_MOQT_IMPLEMENTATION,
        value: SetupOptionValue::Bytes(b"tokio-moq test server".to_vec()),
    });
    let setup = ControlMessage::Setup(Setup { options });
    shiguredo_moqt::stream::encode_control_stream_setup(&setup, DEFAULT_MAX_CONTROL_MESSAGE_SIZE)
        .map_err(|e| format!("failed to encode the server SETUP: {e}"))
}

/// サーバー側の制御ストリームを開いて SETUP を送る
async fn send_server_control_setup<S>(
    io: &mut H2Io<S>,
    wt: &mut WtSession,
    connect_stream: StreamId,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let control = wt
        .open_uni_stream()
        .map_err(|e| format!("failed to open the server control stream: {e}"))?;
    let setup = server_setup_bytes()?;
    wt.send_stream_data(control, &setup, false)
        .map_err(|e| format!("failed to send the server SETUP: {e}"))?;
    pump_server_output(io, wt, connect_stream).await
}

/// MOQT クライアント確立中の単方向ストリーム分類を検証するテストサーバー
///
/// WebTransport CONNECT を受理した直後、制御ストリームより前にシナリオの単方向ストリームを
/// 送る。PADDING シナリオでは client の STOP_SENDING を観測してから制御ストリームを送り、
/// さらに PADDING が保持されていないことを client が確認できるよう制御ストリームの後に
/// SUBGROUP ストリームを送る。未知ストリーム型シナリオでは制御ストリームを送らず、
/// client のセッション終了を待つ。
async fn run_early_uni_stream_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    scenario: EarlyUniStreamScenario,
    mut observed: Option<oneshot::Sender<EarlyUniStreamObservation>>,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;

    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;

    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    // PADDING シナリオで開いた PADDING ストリームの ID
    let mut padding_stream: Option<WtStreamId> = None;
    // PADDING シナリオで client の STOP_SENDING を観測した後に制御ストリームを送ったか
    let mut sent_control = false;
    // client が WT_CLOSE_SESSION を送って終了したか
    let mut client_closed = false;

    loop {
        let event = match io.next_event().await {
            Ok(event) => event,
            Err(e) => {
                // client の終了処理後に接続が閉じた場合は正常終了とする
                if client_closed {
                    break;
                }
                return Err(format!("server next_event failed: {e}"));
            }
        };
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let mut session =
                    accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                connect_stream = Some(stream_id);
                match scenario {
                    EarlyUniStreamScenario::KnownDataStreams => {
                        let fetch = session
                            .open_uni_stream()
                            .map_err(|e| format!("failed to open the FETCH_HEADER stream: {e}"))?;
                        // 型 varint と後続バイトを同じ WT_STREAM capsule で送る
                        session
                            .send_stream_data(fetch, &early_fetch_header_bytes(), true)
                            .map_err(|e| format!("failed to send the FETCH_HEADER stream: {e}"))?;
                        let subgroup = session
                            .open_uni_stream()
                            .map_err(|e| format!("failed to open the SUBGROUP stream: {e}"))?;
                        session
                            .send_stream_data(subgroup, &early_subgroup_bytes(), true)
                            .map_err(|e| format!("failed to send the SUBGROUP stream: {e}"))?;
                        send_server_control_setup(&mut io, &mut session, stream_id).await?;
                        sent_control = true;
                    }
                    EarlyUniStreamScenario::PaddingBeforeControl => {
                        let padding = session
                            .open_uni_stream()
                            .map_err(|e| format!("failed to open the PADDING stream: {e}"))?;
                        padding_stream = Some(padding);
                        let mut padding_bytes = Vec::new();
                        shiguredo_moqt::varint::encode(
                            shiguredo_moqt::stream::PADDING_STREAM_TYPE,
                            &mut padding_bytes,
                        );
                        // PADDING ストリームのデータは受信側が破棄する (§11.5.1)
                        padding_bytes.push(0);
                        session
                            .send_stream_data(padding, &padding_bytes, false)
                            .map_err(|e| format!("failed to send the PADDING stream: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                    }
                    EarlyUniStreamScenario::UnknownStreamType => {
                        let unknown = session
                            .open_uni_stream()
                            .map_err(|e| format!("failed to open the unknown stream: {e}"))?;
                        let mut unknown_bytes = Vec::new();
                        shiguredo_moqt::varint::encode(0x2F01, &mut unknown_bytes);
                        session
                            .send_stream_data(unknown, &unknown_bytes, true)
                            .map_err(|e| format!("failed to send the unknown stream: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                    }
                }
                wt = Some(session);
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                let mut padding_stopped = false;
                while let Some(event) = session.poll_event() {
                    match event {
                        WtEvent::StopSending {
                            stream_id,
                            error_code,
                        } => {
                            if Some(stream_id) != padding_stream {
                                return Err(format!(
                                    "STOP_SENDING arrived for an unexpected stream: {stream_id}"
                                ));
                            }
                            // PADDING は client から STREAM_CANCELLED で cancel される
                            // (draft-ietf-moq-transport-23 §11.5.1)
                            padding_stopped = true;
                            if let Some(observed) = observed.take() {
                                let _ = observed
                                    .send(EarlyUniStreamObservation::StopSending { error_code });
                            }
                        }
                        WtEvent::SessionClosed { error_code, .. } => {
                            client_closed = true;
                            if scenario == EarlyUniStreamScenario::UnknownStreamType
                                && let Some(observed) = observed.take()
                            {
                                let _ = observed
                                    .send(EarlyUniStreamObservation::SessionClosed { error_code });
                            }
                        }
                        _ => {}
                    }
                }
                // PADDING の STOP_SENDING を観測してから制御ストリームを送る。client が
                // PADDING を保持していないことを確認できるよう、制御ストリームの後に
                // SUBGROUP ストリームを送る
                if padding_stopped
                    && !client_closed
                    && scenario == EarlyUniStreamScenario::PaddingBeforeControl
                    && !sent_control
                {
                    send_server_control_setup(&mut io, session, stream_id).await?;
                    let subgroup = session
                        .open_uni_stream()
                        .map_err(|e| format!("failed to open the SUBGROUP stream: {e}"))?;
                    session
                        .send_stream_data(subgroup, &early_subgroup_bytes(), true)
                        .map_err(|e| format!("failed to send the SUBGROUP stream: {e}"))?;
                    pump_server_output(&mut io, session, stream_id).await?;
                    sent_control = true;
                }
                if client_closed {
                    break;
                }
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }

    if scenario == EarlyUniStreamScenario::PaddingBeforeControl && !sent_control {
        return Err("the server control stream was not sent after STOP_SENDING".to_string());
    }
    Ok(())
}

/// 制御ストリームより前の単方向ストリームを検証するテストサーバーを起動する
async fn spawn_early_uni_stream_server(
    scenario: EarlyUniStreamScenario,
) -> (
    SocketAddr,
    oneshot::Receiver<EarlyUniStreamObservation>,
    tokio::task::JoinHandle<std::result::Result<(), String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (observed_tx, observed_rx) = oneshot::channel();
    let server = tokio::spawn(run_early_uni_stream_server(
        listener,
        test_server_tls(),
        scenario,
        Some(observed_tx),
    ));
    (addr, observed_rx, server)
}

/// テストサーバーへ WebTransport over HTTP/2 で接続する
async fn connect_wt_h2_session(addr: SocketAddr) -> WtH2Session {
    let config = ClientConfig::new(addr, "localhost")
        .authority(format!("localhost:{}", addr.port()))
        .insecure();
    WtH2Client::connect(config, "/test")
        .await
        .expect("WebTransport セッションの確立に成功すること")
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

/// 制御ストリームより先に到着した既知のデータストリームを保持し、SETUP 後に到着順で返す
///
/// draft-ietf-moq-transport-23 §6.3 (Session initialization): Object を含む単方向ストリームは
/// 制御ストリームより先に到着し得る。§6.4.1 (Unidirectional Streams): 既知のストリーム型は
/// セッションを閉じずに SETUP 完了まで保持する。FETCH_HEADER と SUBGROUP を制御ストリームより
/// 先に送り、型 varint と後続バイトが同じ WT_STREAM capsule で届いても欠落せず、保持した
/// ストリームが到着順に返ることを確認する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_known_data_streams_before_control_stream_are_buffered_until_setup() {
    let (addr, _observed, server) =
        spawn_early_uni_stream_server(EarlyUniStreamScenario::KnownDataStreams).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let session = connect_wt_h2_session(addr).await;
        let (mut client, mut acceptor) = crate::moqt_client::MoqtClient::establish_wt_h2(
            session,
            "tokio-moq test",
            &[],
            None,
            &tokio_metrics::TaskMonitor::new(),
        )
        .await
        .expect("制御ストリームより前のデータストリームがあっても確立できること");

        // 保持したストリームは到着順 (FETCH_HEADER → SUBGROUP) に返り、型 varint と
        // 後続バイトが欠落しない
        let mut fetch = acceptor
            .accept_recv_stream()
            .await
            .expect("FETCH_HEADER ストリームを受理できること")
            .expect("FETCH_HEADER ストリームが保持されていること");
        assert_eq!(
            recv_stream_bytes(&mut fetch).await,
            early_fetch_header_bytes(),
            "FETCH_HEADER の型 varint と Request ID 以降のバイトが欠落しないこと"
        );
        let mut subgroup = acceptor
            .accept_recv_stream()
            .await
            .expect("SUBGROUP ストリームを受理できること")
            .expect("SUBGROUP ストリームが保持されていること");
        assert_eq!(
            recv_stream_bytes(&mut subgroup).await,
            early_subgroup_bytes(),
            "SUBGROUP の型 varint と後続バイトが欠落しないこと"
        );

        client.close(0, "done").await.expect("close に成功すること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");

    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 制御ストリームより先に到着した PADDING ストリームを保持せず STOP_SENDING する
///
/// draft-ietf-moq-transport-23 §11.5.1 (Padding Streams): 受信側は PADDING ストリームの
/// データをすべて破棄しなければならず、送受信のどちらの端点もいつでも cancel できる。
/// client は PADDING を保持せず STREAM_CANCELLED (0x1) で STOP_SENDING し、セッションを
/// 閉じずに制御ストリームを受理する。PADDING が保持されていないことは、制御ストリームの
/// 後に送った SUBGROUP ストリームが最初に受理されることで確認する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_padding_before_control_stream_is_cancelled_with_stream_cancelled() {
    let (addr, observed, server) =
        spawn_early_uni_stream_server(EarlyUniStreamScenario::PaddingBeforeControl).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let session = connect_wt_h2_session(addr).await;
        let (mut client, mut acceptor) = crate::moqt_client::MoqtClient::establish_wt_h2(
            session,
            "tokio-moq test",
            &[],
            None,
            &tokio_metrics::TaskMonitor::new(),
        )
        .await
        .expect("PADDING ストリームが先に到着しても確立できること");

        let observation = observed.await.expect("STOP_SENDING の観測が届くこと");
        assert_eq!(
            observation,
            EarlyUniStreamObservation::StopSending {
                error_code: shiguredo_moqt::error::STREAM_CANCELLED,
            },
            "PADDING は STREAM_CANCELLED (0x1) で cancel されること"
        );

        // PADDING は保持されないため、制御ストリームの後に送った SUBGROUP ストリームが
        // 最初に受理される
        let mut subgroup = acceptor
            .accept_recv_stream()
            .await
            .expect("SUBGROUP ストリームを受理できること")
            .expect("SUBGROUP ストリームが届いていること");
        assert_eq!(
            recv_stream_bytes(&mut subgroup).await,
            early_subgroup_bytes(),
            "保持されていない PADDING ではなく SUBGROUP が最初に返ること"
        );

        client.close(0, "done").await.expect("close に成功すること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");

    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 制御ストリームより先に到着した未知のストリーム型は INVALID_STREAM_HEADER で閉じる
///
/// draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams): 未知の単方向ストリーム型を
/// 受信した端点は INVALID_STREAM_HEADER (0x200) でセッションを閉じる (MUST)。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_unknown_stream_type_before_control_stream_closes_with_invalid_stream_header() {
    let (addr, observed, server) =
        spawn_early_uni_stream_server(EarlyUniStreamScenario::UnknownStreamType).await;

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let session = connect_wt_h2_session(addr).await;
        let error = crate::moqt_client::MoqtClient::establish_wt_h2(
            session,
            "tokio-moq test",
            &[],
            None,
            &tokio_metrics::TaskMonitor::new(),
        )
        .await
        .err()
        .expect("未知のストリーム型で確立が失敗すること");
        assert!(
            matches!(&error, TransportError::Internal(_)),
            "未知のストリーム型でセッション確立が失敗すること: {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("unknown unidirectional stream type"),
            "失敗理由が未知のストリーム型であること: {error}"
        );

        let observation = observed.await.expect("セッション終了の観測が届くこと");
        assert_eq!(
            observation,
            EarlyUniStreamObservation::SessionClosed {
                error_code: u32::try_from(shiguredo_moqt::error::SESSION_INVALID_STREAM_HEADER)
                    .expect("INVALID_STREAM_HEADER は 32 ビットに収まること"),
            },
            "未知のストリーム型は INVALID_STREAM_HEADER (0x200) で閉じること"
        );
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");

    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// CONNECT への応答だけを行うテストサーバー
///
/// `enable_webtransport` が false のときは SETTINGS で WebTransport の対応を宣言しない。
/// `status` が 200 以外のときはその status を END_STREAM 付きで返す。
/// `wt_protocol` が None のときは 200 でも WT-Protocol を付けない。Some の場合はその値を
/// `WT-Protocol` として返す (候補に無い値も返せるようにして、交渉失敗の経路を検証する)。
async fn run_connect_only_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    enable_webtransport: bool,
    status: u16,
    wt_protocol: Option<&'static str>,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;
    let limits = if enable_webtransport {
        build_limits(&WtConfig::default()).map_err(|e| format!("limits failed: {e}"))?
    } else {
        Limits::builder()
            .enable_connect_protocol(true)
            .build()
            .map_err(|e| format!("limits failed: {e}"))?
    };
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;

    loop {
        match io.next_event().await {
            Ok(Event::HeadersReceived { stream_id, .. }) => {
                let mut response = vec![
                    HeaderField::new(b":status", status.to_string())
                        .map_err(|e| format!("failed to build :status: {e}"))?,
                ];
                if status == 200
                    && let Some(protocol) = wt_protocol
                {
                    let wt_protocol =
                        shiguredo_http2::webtransport::serialize_wt_protocol(protocol.as_bytes())
                            .map_err(|e| format!("failed to serialize wt-protocol: {e}"))?;
                    response.push(
                        HeaderField::new(b"wt-protocol", wt_protocol)
                            .map_err(|e| format!("failed to build wt-protocol: {e}"))?,
                    );
                }
                io.conn
                    .send_response(stream_id, response, status != 200)
                    .map_err(|e| format!("failed to send the response: {e}"))?;
                io.flush()
                    .await
                    .map_err(|e| format!("failed to flush the response: {e}"))?;
                return Ok(());
            }
            Ok(_) => {}
            // client がエラーで切断した場合は正常終了として扱う
            Err(_) => return Ok(()),
        }
    }
}

/// テストサーバーを起動して待ち受けアドレスを返す
async fn spawn_connect_only_server(
    enable_webtransport: bool,
    status: u16,
    wt_protocol: Option<&'static str>,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<std::result::Result<(), String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let server = tokio::spawn(run_connect_only_server(
        listener,
        test_server_tls(),
        enable_webtransport,
        status,
        wt_protocol,
    ));
    (addr, server)
}

/// connect のエラーを取り出す (WtH2Session は Debug ではないため expect_err を使わない)
fn expect_connect_error(
    result: std::result::Result<WtH2Session, TransportError>,
) -> TransportError {
    match result {
        Ok(_) => panic!("接続が拒否されること"),
        Err(e) => e,
    }
}

/// 2xx 以外の応答は ConnectFailed に status を保持して返す
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_connect_reports_rejection_status() {
    let (addr, server) = spawn_connect_only_server(true, 403, None).await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    assert!(
        matches!(error, TransportError::ConnectFailed { status: Some(403) }),
        "エラー: {error:?}"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// SETTINGS で WebTransport の対応を宣言しないサーバーとは接続できない
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_requires_webtransport_settings() {
    let (addr, server) = spawn_connect_only_server(false, 200, Some(crate::MOQT_PROTOCOL)).await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "エラー: {error:?}"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 2xx でも WT-Protocol が無い応答はプロトコル交渉の失敗にする (draft §3.3)
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_requires_wt_protocol_selection() {
    let (addr, server) = spawn_connect_only_server(true, 200, None).await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "エラー: {error:?}"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}
/// draft 22 の識別子を選ぶ応答はプロトコル交渉の失敗にする
///
/// draft の識別子は `moqt-` に draft 番号を付けた値であり (draft-ietf-moq-transport-23
/// §6.2)、`WT-Available-Protocols` には `moqt-23` だけを載せている。draft-22 の相手が
/// `moqt-22` を選んでも、その値を draft-23 のセッションとして受け入れない
/// (draft-ietf-webtrans-http2-16 §3.3)。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_rejects_a_draft_22_selection() {
    let (addr, server) = spawn_connect_only_server(true, 200, Some("moqt-22")).await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    match &error {
        TransportError::InvalidState(message) => assert!(
            message.contains("does not select moqt-23"),
            "交渉失敗の error であること: {message}"
        ),
        other => panic!("TransportError::InvalidState を期待したが {other:?} だった"),
    }
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

// -----------------------------------------------------------------------
// SETTINGS_WT_ENABLED の codepoint を生フレームで検証する
// -----------------------------------------------------------------------

/// 生 SETTINGS サーバーが観測したクライアントの振る舞い
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawSettingsObservation {
    /// CONNECT の HEADERS を受信した
    Headers,
    /// GOAWAY を受信した (接続エラーコード)
    Goaway(ErrorCode),
    /// クライアントが接続を閉じた
    Closed,
}

/// 任意の SETTINGS を送る実 HTTP/2 サーバー
///
/// `H2Io::server` は `Limits` で表現できる SETTINGS しか送れないため、生のフレームを
/// 書いて `0x2b60` / `0x2b67=0` / `0x2b67=2` を作る。モックではなく、自己署名証明書を
/// 使う実 TLS の peer である。
async fn run_raw_settings_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    settings: Vec<(u16, u32)>,
    observed: oneshot::Sender<RawSettingsObservation>,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let mut stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;

    // クライアントの接続プリフェイス (24 バイト) と最初の SETTINGS を読む。
    // 最初の SETTINGS はクライアント自身の広告であり、新 codepoint を含み
    // 旧 codepoint を含まないことを wire で固定する (draft-16 §3.1 / §9.1)
    let mut preface = [0u8; 24];
    stream
        .read_exact(&mut preface)
        .await
        .map_err(|e| format!("failed to read the client preface: {e}"))?;
    let (client_frame_type, client_settings) = read_raw_frame(&mut stream).await?;
    if client_frame_type != 0x04 {
        return Err(format!(
            "expected the client SETTINGS frame, got frame type {client_frame_type:#x}"
        ));
    }
    let mut advertises_new_codepoint = false;
    let mut advertises_old_codepoint = false;
    if client_settings.len() % 6 != 0 {
        return Err(format!(
            "the client SETTINGS payload length must be a multiple of 6: {}",
            client_settings.len()
        ));
    }
    for setting in client_settings.chunks_exact(6) {
        let id = u16::from_be_bytes([setting[0], setting[1]]);
        let value = u32::from_be_bytes([setting[2], setting[3], setting[4], setting[5]]);
        if id == SETTINGS_WT_ENABLED_DRAFT16 && value == 1 {
            advertises_new_codepoint = true;
        }
        if id == SETTINGS_WT_ENABLED_DRAFT15 {
            advertises_old_codepoint = true;
        }
    }
    if !advertises_new_codepoint || advertises_old_codepoint {
        return Err(format!(
            "the client must advertise 0x2b67=1 and must not advertise 0x2b60 (new={advertises_new_codepoint}, old={advertises_old_codepoint})"
        ));
    }

    // 任意の SETTINGS を送る (RFC 9113 §6.5)
    let mut payload = Vec::with_capacity(settings.len() * 6);
    for (id, value) in settings {
        payload.extend_from_slice(&id.to_be_bytes());
        payload.extend_from_slice(&value.to_be_bytes());
    }
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    frame.push(0x04);
    frame.push(0x00);
    frame.extend_from_slice(&0u32.to_be_bytes());
    frame.extend_from_slice(&payload);
    stream
        .write_all(&frame)
        .await
        .map_err(|e| format!("failed to send the server SETTINGS: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("failed to flush the server SETTINGS: {e}"))?;

    // RFC 9113 §6.5.3: SETTINGS を処理したら ACK を返す MUST。
    // このサーバーはクライアントの SETTINGS を解析済みなので ACK を送る
    let ack = [0u8, 0, 0, 0x04, 0x01, 0, 0, 0, 0];
    stream
        .write_all(&ack)
        .await
        .map_err(|e| format!("failed to send the SETTINGS ACK: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("failed to flush the SETTINGS ACK: {e}"))?;

    // クライアントの次のフレームを観測する。SETTINGS ACK や WINDOW_UPDATE は読み飛ばす
    let observation = loop {
        let Some((frame_type, payload)) = read_raw_frame_or_closed(&mut stream).await? else {
            break RawSettingsObservation::Closed;
        };
        match frame_type {
            // HEADERS フレーム
            0x01 => break RawSettingsObservation::Headers,
            // GOAWAY: last-stream-id (4 バイト) + error code (4 バイト)
            0x07 => {
                let code = payload
                    .get(4..8)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(u32::from_be_bytes)
                    .map(ErrorCode::from_u32)
                    .ok_or_else(|| "GOAWAY payload is too short".to_string())?;
                break RawSettingsObservation::Goaway(code);
            }
            _ => continue,
        }
    };
    let _ = observed.send(observation);
    Ok(())
}

/// 生の HTTP/2 フレームを 1 つ読む
async fn read_raw_frame<S>(stream: &mut S) -> std::result::Result<(u8, Vec<u8>), String>
where
    S: AsyncRead + Unpin,
{
    read_raw_frame_or_closed(stream)
        .await?
        .ok_or_else(|| "the connection was closed while reading a frame".to_string())
}

/// 生の HTTP/2 フレームを 1 つ読む。接続が閉じた場合は `None`
async fn read_raw_frame_or_closed<S>(
    stream: &mut S,
) -> std::result::Result<Option<(u8, Vec<u8>)>, String>
where
    S: AsyncRead + Unpin,
{
    let mut header = [0u8; 9];
    match stream.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(format!("failed to read a frame header: {e}")),
    }
    let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|e| format!("failed to read a frame payload: {e}"))?;
    Ok(Some((header[3], payload)))
}

/// 生 SETTINGS サーバーを起動し、待ち受けアドレスと観測結果の receiver を返す
async fn spawn_raw_settings_server(
    settings: Vec<(u16, u32)>,
) -> (
    SocketAddr,
    oneshot::Receiver<RawSettingsObservation>,
    tokio::task::JoinHandle<std::result::Result<(), String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (observed_tx, observed_rx) = oneshot::channel();
    let server = tokio::spawn(run_raw_settings_server(
        listener,
        test_server_tls(),
        settings,
        observed_tx,
    ));
    (addr, observed_rx, server)
}

/// テストサーバーの観測結果をタイムアウト付きで受け取る
async fn recv_observation(
    observed: oneshot::Receiver<RawSettingsObservation>,
) -> RawSettingsObservation {
    tokio::time::timeout(std::time::Duration::from_secs(5), observed)
        .await
        .expect("観測結果の待機がタイムアウトしないこと")
        .expect("観測結果が届くこと")
}

/// SETTINGS_ENABLE_CONNECT_PROTOCOL の設定 (RFC 8441)
const SETTINGS_ENABLE_CONNECT_PROTOCOL: u16 = 0x08;
/// draft-16 の SETTINGS_WT_ENABLED
const SETTINGS_WT_ENABLED_DRAFT16: u16 = 0x2b67;
/// draft-15 の SETTINGS_WT_ENABLED
const SETTINGS_WT_ENABLED_DRAFT15: u16 = 0x2b60;

/// 0x2b67=1 と ENABLE_CONNECT_PROTOCOL を広告する peer と CONNECT を開始する
///
/// draft-ietf-webtrans-http2-16 §3.1: サーバーが `SETTINGS_ENABLE_CONNECT_PROTOCOL=1` と
/// `SETTINGS_WT_ENABLED=1` (`0x2b67`) を広告したら、クライアントは CONNECT を開始できる。
/// サーバーは SETTINGS の後に応答を返さず接続を閉じるため、client の connect は
/// `ConnectionClosed` で失敗する。ここでは CONNECT の HEADERS が wire に載ったことを
/// 観測する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_accepts_draft_16_settings_codepoint() {
    let (addr, observed, server) = spawn_raw_settings_server(vec![
        (SETTINGS_ENABLE_CONNECT_PROTOCOL, 1),
        (SETTINGS_WT_ENABLED_DRAFT16, 1),
    ])
    .await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        WtH2Client::connect(config, "/test"),
    )
    .await
    .expect("タイムアウトしないこと");
    match result {
        // サーバーが応答を返さず接続を閉じるため、EOF の観測方法に依存して
        // ConnectionClosed または下位トランスポートエラーになる
        Err(TransportError::ConnectionClosed) | Err(TransportError::Transport(_)) => {}
        Err(error) => panic!("ConnectionClosed で失敗すること: {error}"),
        Ok(_) => panic!("server が応答しないため接続は失敗すること"),
    }
    assert_eq!(
        recv_observation(observed).await,
        RawSettingsObservation::Headers,
        "新 codepoint の peer とは CONNECT を開始すること"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 旧 codepoint だけを広告する peer とは CONNECT を開始しない
///
/// draft-ietf-webtrans-http2-16 §3.1: 旧 draft-15 の `0x2b60` は新しい SETTINGS では
/// ないため、依存は未知の SETTINGS として無視する。`ENABLE_CONNECT_PROTOCOL=1` を
/// 併せて広告しても `wt_enabled` は偽のままであり、CONNECT を開始しない。
/// サーバーは HEADERS も GOAWAY も受信せず、接続が閉じたことだけを観測する。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_rejects_old_settings_codepoint() {
    let (addr, observed, server) = spawn_raw_settings_server(vec![
        (SETTINGS_ENABLE_CONNECT_PROTOCOL, 1),
        (SETTINGS_WT_ENABLED_DRAFT15, 1),
    ])
    .await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "エラー: {error:?}"
    );
    assert_eq!(
        recv_observation(observed).await,
        RawSettingsObservation::Closed,
        "旧 codepoint の peer には CONNECT を送らないこと"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 0x2b67=0 を広告する peer とは CONNECT を開始しない
///
/// draft-ietf-webtrans-http2-16 §3.1: `SETTINGS_WT_ENABLED` の既定値は 0 であり、
/// 0 は WebTransport 非対応を意味する。`ENABLE_CONNECT_PROTOCOL=1` があっても
/// CONNECT を開始しない。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_rejects_zero_wt_enabled_value() {
    let (addr, observed, server) = spawn_raw_settings_server(vec![
        (SETTINGS_ENABLE_CONNECT_PROTOCOL, 1),
        (SETTINGS_WT_ENABLED_DRAFT16, 0),
    ])
    .await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    assert!(
        matches!(error, TransportError::InvalidState(_)),
        "エラー: {error:?}"
    );
    assert_eq!(
        recv_observation(observed).await,
        RawSettingsObservation::Closed,
        "0x2b67=0 の peer には CONNECT を送らないこと"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 0x2b67 が 1 を超える場合は PROTOCOL_ERROR の GOAWAY を送る
///
/// draft-ietf-webtrans-http2-16 §3.1: クライアントは 1 を超える
/// `SETTINGS_WT_ENABLED` を `PROTOCOL_ERROR` の connection error として扱う MUST。
/// connection error は GOAWAY で peer に伝える (RFC 9113 §5.4.1)。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_rejects_non_boolean_wt_enabled_value() {
    let (addr, observed, server) = spawn_raw_settings_server(vec![
        (SETTINGS_ENABLE_CONNECT_PROTOCOL, 1),
        (SETTINGS_WT_ENABLED_DRAFT16, 2),
    ])
    .await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let error = expect_connect_error(
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            WtH2Client::connect(config, "/test"),
        )
        .await
        .expect("タイムアウトしないこと"),
    );
    match &error {
        TransportError::Http2(error) => assert_eq!(
            error.kind(),
            shiguredo_http2::ErrorKind::ConnectionError(ErrorCode::ProtocolError),
            "エラー: {error:?}"
        ),
        other => panic!("TransportError::Http2 を期待したが {other:?} だった"),
    }
    assert_eq!(
        recv_observation(observed).await,
        RawSettingsObservation::Goaway(ErrorCode::ProtocolError),
        "PROTOCOL_ERROR の GOAWAY を送ること"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

// -----------------------------------------------------------------------
// WT_MAX_* capsule の厳密増加を実 peer で検証する
//
// draft-ietf-webtrans-http2-16 §6.5〜§6.7 は、前回受理した値または SETTINGS の
// 初期値を増加させない WT_MAX_DATA / WT_MAX_STREAM_DATA / WT_MAX_STREAMS を
// WT_FLOW_CONTROL_ERROR にする MUST を定める。初期値は §4.3 / §11.2 による。
// -----------------------------------------------------------------------

/// WT_MAX_* の厳密増加のテストで使う広告値・更新値・送信値
///
/// `initial` は SETTINGS で広告する初期値、`raw` は生 capsule で送る非増加値、
/// `increase` は `WtSession::send_max_*` で送る増加値である。初期値は依存の
/// 既定値 (session data 1 MiB / stream data 256 KiB / streams 100) より大きい値を
/// 使い、`build_limits` の対応が壊れた場合に「増加」になってテストが落ちるようにする。
#[derive(Debug, Clone, Copy)]
enum FlowControlProbe {
    /// WT_MAX_DATA を初期値と同じ値または小さい値で送る
    MaxData { initial: u64, raw: u64 },
    /// WT_MAX_DATA を増加させた後に同値・小さい値を送る
    MaxDataUpdated {
        initial: u64,
        increase: u64,
        raw: u64,
    },
    /// WT_MAX_DATA を増加させ、client がデータを送れることを確認する
    MaxDataIncrease { initial: u64, increase: u64 },
    /// 単方向ストリームの WT_MAX_STREAM_DATA を初期値と同じ値で送る
    StreamDataUni { initial: u64, raw: u64 },
    /// client 開始 bidi の WT_MAX_STREAM_DATA を初期値と同じ値で送る
    StreamDataBidiRemote { initial: u64, raw: u64 },
    /// server 開始 bidi の WT_MAX_STREAM_DATA を初期値と同じ値で送る
    StreamDataBidiLocal { initial: u64, raw: u64 },
    /// 単方向ストリームの WT_MAX_STREAM_DATA を増加させた後に同値・小さい値を送る
    StreamDataUpdatedUni {
        initial: u64,
        increase: u64,
        raw: u64,
    },
    /// server 開始 bidi の WT_MAX_STREAM_DATA を増加させ、client の送信を確認する
    StreamDataIncreaseBidiLocal { initial: u64, increase: u64 },
    /// WT_MAX_STREAMS を単方向で初期値と同じ値で送る
    StreamsUni { initial: u64, raw: u64 },
    /// WT_MAX_STREAMS を双方向で初期値と同じ値で送る
    StreamsBidi { initial: u64, raw: u64 },
    /// WT_MAX_STREAMS を単方向で増加させた後に同値・小さい値を送る
    StreamsUpdatedUni {
        initial: u64,
        increase: u64,
        raw: u64,
    },
    /// WT_MAX_STREAMS を単方向で増加させ、client のストリーム開設を確認する
    StreamsIncreaseUni { initial: u64, increase: u64 },
    /// WT_MAX_STREAMS を双方向で増加させ、client のストリーム開設を確認する
    StreamsIncreaseBidi { initial: u64, increase: u64 },
}

/// WT_MAX_* のテストサーバーが観測した結果
#[derive(Debug, PartialEq, Eq)]
enum FlowControlObservation {
    /// client が CONNECT stream を reset した
    Reset(ErrorCode),
    /// client からデータを受信した (増加値の受理)
    Data(Vec<u8>),
    /// client が開いたストリーム数を観測した
    Streams(usize),
    /// client が接続を閉じた
    Closed,
}

/// WT_MAX_* のテストで使う `WtConfig`
fn flow_control_config(probe: FlowControlProbe) -> WtConfig {
    let mut config = WtConfig::default();
    match probe {
        FlowControlProbe::MaxData { initial, .. }
        | FlowControlProbe::MaxDataUpdated { initial, .. }
        | FlowControlProbe::MaxDataIncrease { initial, .. } => {
            config.initial_max_data = initial;
        }
        FlowControlProbe::StreamDataUni { initial, .. }
        | FlowControlProbe::StreamDataUpdatedUni { initial, .. } => {
            config.initial_max_stream_data_uni = initial;
        }
        FlowControlProbe::StreamDataBidiRemote { initial, .. } => {
            config.initial_max_stream_data_bidi_remote = initial;
        }
        FlowControlProbe::StreamDataBidiLocal { initial, .. }
        | FlowControlProbe::StreamDataIncreaseBidiLocal { initial, .. } => {
            config.initial_max_stream_data_bidi_local = initial;
            config.initial_max_streams_bidi = 1;
        }
        FlowControlProbe::StreamsUni { initial, .. }
        | FlowControlProbe::StreamsUpdatedUni { initial, .. }
        | FlowControlProbe::StreamsIncreaseUni { initial, .. } => {
            config.initial_max_streams_uni = initial;
        }
        FlowControlProbe::StreamsBidi { initial, .. }
        | FlowControlProbe::StreamsIncreaseBidi { initial, .. } => {
            config.initial_max_streams_bidi = initial;
        }
    }
    config
}

/// Capsule を wire のバイト列にする
fn encoded_capsule(capsule: shiguredo_http2::webtransport::Capsule) -> Vec<u8> {
    let mut encoder = shiguredo_http2::webtransport::CapsuleEncoder::new();
    encoder.encode(&capsule);
    encoder.take()
}

/// CONNECT stream に capsule を直接送る
///
/// `WtSession::send_max_data` / `send_max_stream_data` / `send_max_streams` は送信側でも
/// 非増加を拒否するため、拒否ケースの capsule は `CapsuleEncoder` で符号化して直接送る
/// (draft-ietf-webtrans-http2-16 §6.5 / §6.6 / §6.7)。
async fn send_raw_capsule<S>(
    io: &mut H2Io<S>,
    connect_stream: StreamId,
    capsule: shiguredo_http2::webtransport::Capsule,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    io.conn
        .send_data(connect_stream, encoded_capsule(capsule), false)
        .map_err(|e| format!("failed to send a raw capsule: {e}"))?;
    io.flush()
        .await
        .map_err(|e| format!("failed to flush a raw capsule: {e}"))
}

const CREDIT_TEST_RESET: u64 = 0x41;
const CREDIT_TEST_CONSUMED: &[u8] = b"consumed";

/// アプリが読み始めるまで、HTTP/2 の窓だけが更新されることを確認する。
async fn expect_http2_window_update<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut H2Io<S>,
    connect_stream: StreamId,
) -> std::result::Result<(), String> {
    loop {
        match io.next_event().await.map_err(|e| e.to_string())? {
            Event::WindowUpdateReceived { stream_id, .. } if stream_id == connect_stream => {
                return Ok(());
            }
            Event::DataReceived { stream_id, .. } if stream_id == connect_stream => {
                return Err("読み取り前に WebTransport の広告を受信した".into());
            }
            _ => {}
        }
    }
}

/// 実 TLS 上でクライアントの受信窓を使い切り、読み取り・破棄で広告された上限を検証する。
async fn run_receive_credit_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    credit_exhausted: oneshot::Sender<()>,
    reset_and_drop: bool,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener.accept().await.map_err(|e| e.to_string())?;
    let stream = tls.accept(tcp).await.map_err(|e| e.to_string())?;
    let config = WtConfig::default();
    let limits = build_limits(&config).map_err(|e| e.to_string())?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface().await.map_err(|e| e.to_string())?;
    let (mut wt, connect_stream) = loop {
        if let Event::HeadersReceived {
            stream_id, headers, ..
        } = io.next_event().await.map_err(|e| e.to_string())?
        {
            break (
                accept_wt_connect(&mut io, &config, stream_id, &headers).await?,
                stream_id,
            );
        }
    };
    let initial_session = wt.flow_control().send_available();
    let mut sent = 0;
    let mut first_stream = None;
    let mut initial_stream = 0;
    while sent < initial_session {
        let id = wt.open_uni_stream().map_err(|e| e.to_string())?;
        let stream_credit = wt
            .stream(id)
            .expect("ストリームが開いていること")
            .send_available();
        if first_stream.is_none() {
            first_stream = Some(id);
            initial_stream = stream_credit;
        }
        let mut remaining = stream_credit.min(initial_session - sent);
        while remaining > 0 {
            // WT の窓全部を先に送る。HTTP/2 の窓とは別なので、各送信の WINDOW_UPDATE を待つ。
            let len = remaining.min(8192);
            wt.send_stream_data(id, &vec![0x5a; len as usize], false)
                .map_err(|e| e.to_string())?;
            pump_server_output(&mut io, &mut wt, connect_stream).await?;
            expect_http2_window_update(&mut io, connect_stream).await?;
            remaining -= len;
            sent += len;
        }
    }
    assert_eq!(wt.flow_control().send_available(), 0);
    let first_stream = first_stream.expect("単方向ストリームを開けること");
    if reset_and_drop {
        // 読む前に 1 本目を reset する。残ったデータを読み取っても、閉じた窓は増やさない。
        wt.reset_stream(first_stream, CREDIT_TEST_RESET)
            .map_err(|e| e.to_string())?;
        pump_server_output(&mut io, &mut wt, connect_stream).await?;
        expect_http2_window_update(&mut io, connect_stream).await?;
    }
    credit_exhausted
        .send(())
        .expect("クライアントが枯渇の通知を待っていること");
    let mut session_maxima = Vec::new();
    let mut stream_maxima = Vec::new();
    let mut decoder = shiguredo_http2::webtransport::CapsuleDecoder::new();
    'consume: loop {
        let Event::DataReceived {
            stream_id, data, ..
        } = io.next_event().await.map_err(|e| e.to_string())?
        else {
            continue;
        };
        if stream_id != connect_stream {
            continue;
        }
        decoder.feed(&data).map_err(|e| e.to_string())?;
        while let Some(capsule) = decoder.decode().map_err(|e| e.to_string())? {
            use shiguredo_http2::webtransport::Capsule;
            match capsule {
                Capsule::WtMaxData { maximum } => session_maxima.push(maximum),
                Capsule::WtMaxStreamData { stream_id, maximum } => {
                    assert!(
                        !reset_and_drop,
                        "reset または破棄したストリームの窓は補充しないこと"
                    );
                    if stream_id == first_stream {
                        stream_maxima.push(maximum);
                    }
                }
                Capsule::Datagram { data } => {
                    assert_eq!(data, CREDIT_TEST_CONSUMED);
                    break 'consume;
                }
                _ => {}
            }
        }
    }
    assert_eq!(session_maxima, [initial_session + initial_session / 2]);
    if !reset_and_drop {
        assert_eq!(
            stream_maxima,
            [initial_stream + initial_stream / 2, initial_stream * 2]
        );
    }
    Ok(())
}

async fn assert_receive_credit_replenishment(reset_and_drop: bool) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("テストサーバーを起動できること");
        let addr = listener.local_addr().expect("待受アドレスを取得できること");
        let (credit_exhausted, exhausted) = oneshot::channel();
        let server = run_receive_credit_server(
            listener,
            test_server_tls(),
            credit_exhausted,
            reset_and_drop,
        );
        let client = async {
            let mut client =
                WtH2Client::connect(ClientConfig::new(addr, "localhost").insecure(), "/")
                    .await
                    .expect("WebTransport を確立できること");
            // サーバーが初期上限まで送信し、それ以上送らない状態を作ってから読み取る。
            exhausted
                .await
                .expect("サーバーが初期クレジットを使い切ること");
            let config = WtConfig::default();
            let mut remaining = config.initial_max_data / 2;
            while remaining > 0 {
                let mut stream = client
                    .accept_uni_stream()
                    .await
                    .expect("ストリームを受理できること");
                let mut stream_remaining = config.initial_max_stream_data_uni.min(remaining);
                if reset_and_drop && remaining < config.initial_max_data / 2 {
                    // 2 本目は受理しただけで破棄し、未読バイトをセッション窓に戻す。
                    drop(stream);
                    remaining -= stream_remaining;
                    continue;
                }
                // draft-ietf-webtrans-http2-16 §6.2: WT_RESET_STREAM の Reliable Size は
                // 送信側がそのストリームで送った総バイト数と一致する (MUST) ため、
                // 受信したバイト数の累計と比較する。
                let mut received_on_stream = 0u64;
                while stream_remaining > 0 {
                    let RecvChunk::Data(data) =
                        stream.recv_chunk().await.expect("データを読めること")
                    else {
                        panic!("サーバーがまだストリームを閉じないこと");
                    };
                    assert!(data.iter().all(|&byte| byte == 0x5a));
                    stream_remaining -= data.len() as u64;
                    remaining -= data.len() as u64;
                    received_on_stream += data.len() as u64;
                }
                if reset_and_drop {
                    // 1 本目では受信済みデータに続いてピアの reset が届く。
                    assert_eq!(
                        stream.recv_chunk().await.expect("reset を受信できること"),
                        RecvChunk::End(RequestStreamEnd::Reset {
                            error_code: Some(CREDIT_TEST_RESET),
                            reliable_size: Some(received_on_stream),
                        })
                    );
                }
            }
            // 同じコマンドキューにマーカーを積み、ピアがここまでの広告をすべて見るようにする。
            client
                .send_datagram(CREDIT_TEST_CONSUMED)
                .await
                .expect("マーカーを送信できること");
            client
        };
        let (server_result, _client) = tokio::join!(server, client);
        server_result.expect("消費分だけ両方のクレジットが増えること");
    })
    .await
    .expect("クレジット待ちで止まらないこと");
}

#[tokio::test]
async fn wt_h2_replenishes_credit_only_after_reading() {
    assert_receive_credit_replenishment(false).await;
}

#[tokio::test]
async fn wt_h2_replenishes_only_session_credit_after_reset_or_drop() {
    assert_receive_credit_replenishment(true).await;
}

/// WT_MAX_* の厳密増加を検証するテストサーバー
///
/// 広告値を `WtConfig` に設定し、client に同値・小さい値の capsule を送る。
/// 増加値のケースでは `WtSession::send_max_*` で増加を送り、client の送信や
/// ストリーム開設を待つ。
async fn run_flow_control_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
    probe: FlowControlProbe,
    mut observed: Option<oneshot::Sender<FlowControlObservation>>,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;

    let wt_config = flow_control_config(probe);
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;

    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    let mut target_stream: Option<WtStreamId> = None;
    let mut target_is_local_bidi = false;
    let mut received = Vec::new();
    let mut opened_streams = 0usize;
    loop {
        let event = match io.next_event().await {
            Ok(event) => event,
            Err(e) => {
                // 観測結果を送り終えた後の接続終了は正常終了として扱う。テストは
                // 観測受信後に session を drop して接続を閉じるため、EOF が届く
                // (CONNECT stream に END_STREAM は送られないため EOF で届く)
                if observed.is_none() {
                    return Ok(());
                }
                return Err(format!("server next_event failed: {e}"));
            }
        };
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let mut session =
                    accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                // CONNECT 直後に送れる capsule と、server 開始 bidi を準備する
                match probe {
                    FlowControlProbe::MaxData { raw, .. } => {
                        send_raw_capsule(
                            &mut io,
                            stream_id,
                            shiguredo_http2::webtransport::Capsule::WtMaxData { maximum: raw },
                        )
                        .await?;
                    }
                    FlowControlProbe::MaxDataUpdated { increase, raw, .. } => {
                        session
                            .send_max_data(increase)
                            .map_err(|e| format!("send_max_data failed: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                        send_raw_capsule(
                            &mut io,
                            stream_id,
                            shiguredo_http2::webtransport::Capsule::WtMaxData { maximum: raw },
                        )
                        .await?;
                    }
                    FlowControlProbe::MaxDataIncrease { increase, .. } => {
                        session
                            .send_max_data(increase)
                            .map_err(|e| format!("send_max_data failed: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                    }
                    FlowControlProbe::StreamsUni { raw, .. } => {
                        send_raw_capsule(
                            &mut io,
                            stream_id,
                            shiguredo_http2::webtransport::Capsule::WtMaxStreams {
                                maximum: raw,
                                bidirectional: false,
                            },
                        )
                        .await?;
                    }
                    FlowControlProbe::StreamsBidi { raw, .. } => {
                        send_raw_capsule(
                            &mut io,
                            stream_id,
                            shiguredo_http2::webtransport::Capsule::WtMaxStreams {
                                maximum: raw,
                                bidirectional: true,
                            },
                        )
                        .await?;
                    }
                    FlowControlProbe::StreamsUpdatedUni { increase, raw, .. } => {
                        session
                            .send_max_streams(increase, false)
                            .map_err(|e| format!("send_max_streams failed: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                        send_raw_capsule(
                            &mut io,
                            stream_id,
                            shiguredo_http2::webtransport::Capsule::WtMaxStreams {
                                maximum: raw,
                                bidirectional: false,
                            },
                        )
                        .await?;
                    }
                    FlowControlProbe::StreamsIncreaseUni { increase, .. } => {
                        session
                            .send_max_streams(increase, false)
                            .map_err(|e| format!("send_max_streams failed: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                    }
                    FlowControlProbe::StreamsIncreaseBidi { increase, .. } => {
                        session
                            .send_max_streams(increase, true)
                            .map_err(|e| format!("send_max_streams failed: {e}"))?;
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                    }
                    FlowControlProbe::StreamDataBidiLocal { .. }
                    | FlowControlProbe::StreamDataIncreaseBidiLocal { .. } => {
                        let wt_stream_id = session
                            .open_bidi_stream()
                            .map_err(|e| format!("open_bidi_stream failed: {e}"))?;
                        session
                            .send_stream_data(wt_stream_id, b"hi", false)
                            .map_err(|e| format!("send_stream_data failed: {e}"))?;
                        if let FlowControlProbe::StreamDataIncreaseBidiLocal { increase, .. } =
                            probe
                        {
                            session
                                .send_max_stream_data(wt_stream_id, increase)
                                .map_err(|e| format!("send_max_stream_data failed: {e}"))?;
                        }
                        pump_server_output(&mut io, &mut session, stream_id).await?;
                        target_stream = Some(wt_stream_id);
                        target_is_local_bidi = true;
                    }
                    _ => {}
                }
                wt = Some(session);
                connect_stream = Some(stream_id);
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while let Some(event) = session.poll_event() {
                    match event {
                        WtEvent::StreamOpened {
                            stream_id,
                            bidirectional,
                        } => {
                            opened_streams += 1;
                            match probe {
                                FlowControlProbe::StreamDataUni { raw, .. }
                                    if !bidirectional && target_stream.is_none() =>
                                {
                                    target_stream = Some(stream_id);
                                    send_raw_capsule(
                                        &mut io,
                                        connect_stream
                                            .ok_or("connect stream is not established")?,
                                        shiguredo_http2::webtransport::Capsule::WtMaxStreamData {
                                            stream_id,
                                            maximum: raw,
                                        },
                                    )
                                    .await?;
                                }
                                FlowControlProbe::StreamDataBidiRemote { raw, .. }
                                    if bidirectional && target_stream.is_none() =>
                                {
                                    target_stream = Some(stream_id);
                                    send_raw_capsule(
                                        &mut io,
                                        connect_stream
                                            .ok_or("connect stream is not established")?,
                                        shiguredo_http2::webtransport::Capsule::WtMaxStreamData {
                                            stream_id,
                                            maximum: raw,
                                        },
                                    )
                                    .await?;
                                }
                                FlowControlProbe::StreamDataUpdatedUni {
                                    increase, raw, ..
                                } if !bidirectional && target_stream.is_none() => {
                                    target_stream = Some(stream_id);
                                    session
                                        .send_max_stream_data(stream_id, increase)
                                        .map_err(|e| format!("send_max_stream_data failed: {e}"))?;
                                    pump_server_output(
                                        &mut io,
                                        session,
                                        connect_stream
                                            .ok_or("connect stream is not established")?,
                                    )
                                    .await?;
                                    send_raw_capsule(
                                        &mut io,
                                        connect_stream
                                            .ok_or("connect stream is not established")?,
                                        shiguredo_http2::webtransport::Capsule::WtMaxStreamData {
                                            stream_id,
                                            maximum: raw,
                                        },
                                    )
                                    .await?;
                                }
                                FlowControlProbe::StreamsIncreaseUni { .. }
                                | FlowControlProbe::StreamsIncreaseBidi { .. }
                                    if opened_streams >= 2 =>
                                {
                                    // 観測結果の送信は 1 回だけ (2 本目の開設観測は
                                    // poll_event 内と pump 後の 2 箇所で評価される)。
                                    // 接続は自発的に閉じない (テスト側の session drop で閉じる)
                                    if let Some(observed) = observed.take() {
                                        let _ = observed.send(FlowControlObservation::Streams(2));
                                    }
                                }
                                _ => {}
                            }
                        }
                        WtEvent::StreamData { data, .. } => {
                            received.extend_from_slice(&data);
                        }
                        _ => {}
                    }
                }
                pump_server_output(&mut io, session, stream_id).await?;
                if matches!(
                    probe,
                    FlowControlProbe::StreamsIncreaseUni { .. }
                        | FlowControlProbe::StreamsIncreaseBidi { .. }
                ) && opened_streams >= 2
                {
                    // 観測結果の送信は 1 回だけ (take で 2 回目の送信を防ぐ)
                    if let Some(observed) = observed.take() {
                        let _ = observed.send(FlowControlObservation::Streams(2));
                    }
                }
                if !received.is_empty() {
                    match probe {
                        FlowControlProbe::MaxDataIncrease { .. } => {
                            // 受信データ観測で観測結果を送り、接続は自発的に閉じない
                            // (テスト側の session drop で閉じる)。take で 2 回目の送信を防ぐ。
                            // ループを続けるため received は move せず clone を送る
                            if let Some(observed) = observed.take() {
                                let _ =
                                    observed.send(FlowControlObservation::Data(received.clone()));
                            }
                        }
                        FlowControlProbe::StreamDataIncreaseBidiLocal { .. } => {
                            // 受信データ観測で観測結果を送り、接続は自発的に閉じない
                            // (テスト側の session drop で閉じる)。take で 2 回目の送信を防ぐ。
                            // ループを続けるため received は move せず clone を送る
                            if let Some(observed) = observed.take() {
                                let _ =
                                    observed.send(FlowControlObservation::Data(received.clone()));
                            }
                        }
                        FlowControlProbe::StreamDataBidiLocal { raw, .. }
                            if target_is_local_bidi =>
                        {
                            let target = target_stream.ok_or("target stream is missing")?;
                            send_raw_capsule(
                                &mut io,
                                stream_id,
                                shiguredo_http2::webtransport::Capsule::WtMaxStreamData {
                                    stream_id: target,
                                    maximum: raw,
                                },
                            )
                            .await?;
                        }
                        _ => {}
                    }
                }
                if end_stream {
                    break;
                }
            }
            Event::StreamReset {
                stream_id,
                error_code,
                ..
            } if Some(stream_id) == connect_stream => {
                if let Some(observed) = observed.take() {
                    let _ = observed.send(FlowControlObservation::Reset(error_code));
                }
                return Ok(());
            }
            Event::StreamClosed { stream_id } if Some(stream_id) == connect_stream => {
                if let Some(observed) = observed.take() {
                    let _ = observed.send(FlowControlObservation::Closed);
                }
                return Ok(());
            }
            Event::ConnectionError { .. } => {
                if let Some(observed) = observed.take() {
                    let _ = observed.send(FlowControlObservation::Closed);
                }
                return Ok(());
            }
            _ => {}
        }
    }

    if let Some(observed) = observed.take() {
        let _ = observed.send(FlowControlObservation::Closed);
    }
    Ok(())
}

/// WT_MAX_* のテストサーバーを起動する
async fn spawn_flow_control_server(
    probe: FlowControlProbe,
) -> (
    SocketAddr,
    oneshot::Receiver<FlowControlObservation>,
    tokio::task::JoinHandle<std::result::Result<(), String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let (observed_tx, observed_rx) = oneshot::channel();
    let server = tokio::spawn(run_flow_control_server(
        listener,
        test_server_tls(),
        probe,
        Some(observed_tx),
    ));
    (addr, observed_rx, server)
}

/// client 側の準備 (ストリームの開設と送信)
async fn prepare_flow_control_client(session: &mut WtH2Session, probe: FlowControlProbe) {
    let timeout = std::time::Duration::from_secs(5);
    match probe {
        FlowControlProbe::MaxDataIncrease { .. } => {
            let mut send = tokio::time::timeout(timeout, session.open_uni_stream())
                .await
                .expect("open_uni_stream の待機がタイムアウトしないこと")
                .expect("open_uni_stream に成功すること");
            tokio::time::timeout(timeout, send.send(b"hello"))
                .await
                .expect("send の待機がタイムアウトしないこと")
                .expect("send に成功すること");
            tokio::time::timeout(timeout, send.finish())
                .await
                .expect("finish の待機がタイムアウトしないこと")
                .expect("finish に成功すること");
        }
        FlowControlProbe::StreamDataUni { .. } | FlowControlProbe::StreamDataUpdatedUni { .. } => {
            let mut send = tokio::time::timeout(timeout, session.open_uni_stream())
                .await
                .expect("open_uni_stream の待機がタイムアウトしないこと")
                .expect("open_uni_stream に成功すること");
            tokio::time::timeout(timeout, send.send(b"x"))
                .await
                .expect("send の待機がタイムアウトしないこと")
                .expect("send に成功すること");
        }
        FlowControlProbe::StreamDataBidiRemote { .. } => {
            let (mut send, _recv) = tokio::time::timeout(timeout, session.open_bi_stream())
                .await
                .expect("open_bi_stream の待機がタイムアウトしないこと")
                .expect("open_bi_stream に成功すること");
            tokio::time::timeout(timeout, send.send(b"x"))
                .await
                .expect("send の待機がタイムアウトしないこと")
                .expect("send に成功すること");
        }
        FlowControlProbe::StreamDataBidiLocal { .. }
        | FlowControlProbe::StreamDataIncreaseBidiLocal { .. } => {
            let mut bi_rx = session
                .take_bi_receiver()
                .expect("bi receiver を取り出せること");
            let (mut send, _recv) = tokio::time::timeout(timeout, bi_rx.recv())
                .await
                .expect("server 開始 bidi の受信がタイムアウトしないこと")
                .expect("server 開始 bidi を受信できること");
            tokio::time::timeout(timeout, send.send(b"x"))
                .await
                .expect("send の待機がタイムアウトしないこと")
                .expect("send に成功すること");
        }
        FlowControlProbe::StreamsIncreaseUni { .. }
        | FlowControlProbe::StreamsIncreaseBidi { .. } => {
            let deadline = tokio::time::Instant::now() + timeout;
            let mut opened = 0;
            while opened < 2 {
                let bidirectional = matches!(probe, FlowControlProbe::StreamsIncreaseBidi { .. });
                let result = tokio::time::timeout(std::time::Duration::from_millis(200), async {
                    if bidirectional {
                        session.open_bi_stream().await.map(|(send, _recv)| send)
                    } else {
                        session.open_uni_stream().await
                    }
                })
                .await;
                match result {
                    Ok(Ok(mut send)) => {
                        tokio::time::timeout(timeout, send.send(b"x"))
                            .await
                            .expect("send の待機がタイムアウトしないこと")
                            .expect("send に成功すること");
                        opened += 1;
                    }
                    _ => {
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "WT_MAX_STREAMS の増加が反映されること"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
            }
        }
        _ => {}
    }
}

/// 拒否ケースの WT_MAX_* を実 peer で検証する
async fn assert_flow_control_reset(probe: FlowControlProbe) {
    let (addr, observed, server) = spawn_flow_control_server(probe).await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let mut session = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        WtH2Client::connect(config, "/test"),
    )
    .await
    .expect("タイムアウトしないこと")
    .expect("接続に成功すること");
    prepare_flow_control_client(&mut session, probe).await;
    let observation = tokio::time::timeout(std::time::Duration::from_secs(10), observed)
        .await
        .expect("観測結果の待機がタイムアウトしないこと")
        .expect("観測結果が届くこと");
    assert_eq!(
        observation,
        FlowControlObservation::Reset(ErrorCode::WtFlowControlError),
        "同値・小さい値の WT_MAX_* は WT_FLOW_CONTROL_ERROR で CONNECT stream を reset すること"
    );
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// 増加値の受理を実 peer で検証する
async fn assert_flow_control_observation(
    probe: FlowControlProbe,
    expected: FlowControlObservation,
) {
    let (addr, observed, server) = spawn_flow_control_server(probe).await;
    let config = ClientConfig::new(addr, "localhost").insecure();
    let mut session = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        WtH2Client::connect(config, "/test"),
    )
    .await
    .expect("タイムアウトしないこと")
    .expect("接続に成功すること");
    prepare_flow_control_client(&mut session, probe).await;
    let observation = tokio::time::timeout(std::time::Duration::from_secs(10), observed)
        .await
        .expect("観測結果の待機がタイムアウトしないこと")
        .expect("観測結果が届くこと");
    assert_eq!(observation, expected, "増加値が受理されること");
    // server は観測結果の送信後に接続を自発的に閉じないため、session を drop して
    // 接続を閉じる。drop は io の TCP 閉鎖 (EOF) として server へ届き、server task は
    // 観測済みの接続終了を正常終了として扱う。session drop を server.await の前に
    // 行わないと server task の終了待ちと session drop の依存が逆になり解決しない
    drop(session);
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}

/// SETTINGS 由来の初期値と同値の WT_MAX_DATA を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_max_data_at_settings_value() {
    assert_flow_control_reset(FlowControlProbe::MaxData {
        initial: 2 * 1024 * 1024,
        raw: 2 * 1024 * 1024,
    })
    .await;
}

/// SETTINGS 由来の初期値より小さい WT_MAX_DATA を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_smaller_max_data() {
    assert_flow_control_reset(FlowControlProbe::MaxData {
        initial: 2 * 1024 * 1024,
        raw: 1024 * 1024 + 1,
    })
    .await;
}

/// 更新済みの WT_MAX_DATA と同値の値を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_updated_max_data() {
    assert_flow_control_reset(FlowControlProbe::MaxDataUpdated {
        initial: 2 * 1024 * 1024,
        increase: 3 * 1024 * 1024,
        raw: 3 * 1024 * 1024,
    })
    .await;
}

/// 更新済みの WT_MAX_DATA より小さい値を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_smaller_updated_max_data() {
    assert_flow_control_reset(FlowControlProbe::MaxDataUpdated {
        initial: 2 * 1024 * 1024,
        increase: 3 * 1024 * 1024,
        raw: 3 * 1024 * 1024 - 1,
    })
    .await;
}

/// 単方向ストリームの初期値と同値の WT_MAX_STREAM_DATA を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_uni_max_stream_data() {
    assert_flow_control_reset(FlowControlProbe::StreamDataUni {
        initial: 512 * 1024,
        raw: 512 * 1024,
    })
    .await;
}

/// client 開始 bidi の初期値と同値の WT_MAX_STREAM_DATA を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_bidi_remote_max_stream_data() {
    assert_flow_control_reset(FlowControlProbe::StreamDataBidiRemote {
        initial: 512 * 1024,
        raw: 512 * 1024,
    })
    .await;
}

/// server 開始 bidi の初期値と同値の WT_MAX_STREAM_DATA を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_bidi_local_max_stream_data() {
    assert_flow_control_reset(FlowControlProbe::StreamDataBidiLocal {
        initial: 512 * 1024,
        raw: 512 * 1024,
    })
    .await;
}

/// 更新済みの WT_MAX_STREAM_DATA と同値の値を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_updated_max_stream_data() {
    assert_flow_control_reset(FlowControlProbe::StreamDataUpdatedUni {
        initial: 512 * 1024,
        increase: 1024 * 1024,
        raw: 1024 * 1024,
    })
    .await;
}

/// 単方向の初期値と同値の WT_MAX_STREAMS を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_uni_max_streams() {
    assert_flow_control_reset(FlowControlProbe::StreamsUni {
        initial: 200,
        raw: 200,
    })
    .await;
}

/// 双方向の初期値と同値の WT_MAX_STREAMS を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_bidi_max_streams() {
    assert_flow_control_reset(FlowControlProbe::StreamsBidi {
        initial: 200,
        raw: 200,
    })
    .await;
}

/// 更新済みの WT_MAX_STREAMS と同値の値を拒否する
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_rejects_equal_updated_max_streams() {
    assert_flow_control_reset(FlowControlProbe::StreamsUpdatedUni {
        initial: 200,
        increase: 300,
        raw: 300,
    })
    .await;
}

/// 増加した WT_MAX_DATA を受理し、その範囲で client が送信できる
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_accepts_increased_max_data() {
    assert_flow_control_observation(
        FlowControlProbe::MaxDataIncrease {
            initial: 0,
            increase: 100,
        },
        FlowControlObservation::Data(b"hello".to_vec()),
    )
    .await;
}

/// 増加した WT_MAX_STREAMS を受理し、client がストリームを開ける
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_accepts_increased_max_streams() {
    assert_flow_control_observation(
        FlowControlProbe::StreamsIncreaseUni {
            initial: 0,
            increase: 2,
        },
        FlowControlObservation::Streams(2),
    )
    .await;
}

/// 増加した WT_MAX_STREAMS を双方向で受理し、client がストリームを開ける
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_accepts_increased_bidi_max_streams() {
    assert_flow_control_observation(
        FlowControlProbe::StreamsIncreaseBidi {
            initial: 0,
            increase: 2,
        },
        FlowControlObservation::Streams(2),
    )
    .await;
}

/// 増加した WT_MAX_STREAM_DATA を受理し、その範囲で client が送信できる
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_flow_control_accepts_increased_max_stream_data() {
    assert_flow_control_observation(
        FlowControlProbe::StreamDataIncreaseBidiLocal {
            initial: 0,
            increase: 16,
        },
        FlowControlObservation::Data(b"x".to_vec()),
    )
    .await;
}

/// 32 ビット超の Application Error Code は送信前に拒否する
///
/// draft-ietf-webtrans-http2-16 §6.2 / §6.3 は WT_RESET_STREAM / WT_STOP_SENDING の
/// Application Error Code を 0x00000000-0xffffffff に限る。
#[test]
fn wt_application_error_code_rejects_values_beyond_32_bits() {
    for code in [u64::from(u32::MAX) + 1, u64::MAX] {
        let error = validate_wt_application_error_code(code).expect_err("エラーになること");
        assert!(
            matches!(error, TransportError::Internal(_)),
            "内部エラーとして返ること: {error:?}"
        );
        assert!(
            error.to_string().contains(&format!("{code:#x}")),
            "元のコードがエラーメッセージに含まれること: {error}"
        );
    }
    validate_wt_application_error_code(u64::from(u32::MAX)).expect("32 ビット上限は受理すること");
}

/// DATA フレームに収まる DATAGRAM capsule の payload 最大長
///
/// DATAGRAM capsule は Type (0x00、1 バイト) + Length (可変長整数) + payload である
/// (draft-ietf-webtrans-http2-16 §6.11)。SETTINGS_MAX_FRAME_SIZE からこのヘッダーを
/// 引いた最大 payload 長を固定する。
#[test]
fn max_datagram_payload_for_frame_subtracts_capsule_header() {
    // Type 1 バイト + Length (payload 16381 は 2 バイト) + payload = 16384
    assert_eq!(max_datagram_payload_for_frame(16384), Some(16381));
    // payload 32763 は Length が 4 バイトになり、1 + 4 + 32763 = 32768
    assert_eq!(max_datagram_payload_for_frame(32768), Some(32763));
    // 2 バイト未満は DATAGRAM capsule を載せられない
    assert_eq!(max_datagram_payload_for_frame(0), None);
    assert_eq!(max_datagram_payload_for_frame(1), None);
    // 2 バイトなら payload 0 の capsule (Type 1 + Length 1) が収まる
    assert_eq!(max_datagram_payload_for_frame(2), Some(0));
}

/// CONNECT を受理して 200 を返し、client が閉じるまで待つテストサーバー
///
/// 既定の `SETTINGS_MAX_FRAME_SIZE` (16384) を広告する。client が
/// `max_datagram_size` を取得するためだけに使う。
async fn run_max_datagram_size_server(
    listener: tokio::net::TcpListener,
    tls: tokio_rustls::TlsAcceptor,
) -> std::result::Result<(), String> {
    let (tcp, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept failed: {e}"))?;
    let stream = tls
        .accept(tcp)
        .await
        .map_err(|e| format!("TLS accept failed: {e}"))?;
    let wt_config = WtConfig::default();
    let limits = build_limits(&wt_config).map_err(|e| format!("limits failed: {e}"))?;
    let mut io = H2Io::server(stream, limits);
    io.send_preface()
        .await
        .map_err(|e| format!("failed to send server SETTINGS: {e}"))?;
    let mut wt: Option<WtSession> = None;
    let mut connect_stream: Option<StreamId> = None;
    loop {
        let event = io
            .next_event()
            .await
            .map_err(|e| format!("server next_event failed: {e}"))?;
        match event {
            Event::HeadersReceived {
                stream_id, headers, ..
            } if connect_stream.is_none() => {
                let session = accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
                wt = Some(session);
                connect_stream = Some(stream_id);
            }
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if Some(stream_id) == connect_stream => {
                let session = wt.as_mut().ok_or("session is not established")?;
                session
                    .feed(&data)
                    .map_err(|e| format!("wt feed failed: {e}"))?;
                session
                    .process()
                    .map_err(|e| format!("wt process failed: {e}"))?;
                while session.poll_event().is_some() {}
                pump_server_output(&mut io, session, stream_id).await?;
                if end_stream {
                    break;
                }
            }
            Event::StreamReset { stream_id, .. } | Event::StreamClosed { stream_id }
                if Some(stream_id) == connect_stream =>
            {
                break;
            }
            Event::ConnectionError { .. } => break,
            _ => {}
        }
    }
    Ok(())
}

/// 実 HTTP/2 ループバックでピアの SETTINGS_MAX_FRAME_SIZE から最大 datagram サイズを導く
///
/// draft-ietf-webtrans-overview-14 §4.2 の「get maximum datagram size」に対応する。
/// HTTP/2 には最大 datagram サイズを定める仕様が無いため、ピアの
/// `SETTINGS_MAX_FRAME_SIZE` (既定 16384) から DATAGRAM capsule のヘッダー長を引いた
/// 保守的な上限を返す。
#[tokio::test(flavor = "multi_thread")]
async fn wt_h2_max_datagram_size_uses_peer_max_frame_size() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind に成功すること");
    let addr = listener
        .local_addr()
        .expect("local_addr の取得に成功すること");
    let server = tokio::spawn(run_max_datagram_size_server(listener, test_server_tls()));

    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let config = ClientConfig::new(addr, "localhost")
            .authority(format!("localhost:{}", addr.port()))
            .insecure();
        let mut session = WtH2Client::connect(config, "/test")
            .await
            .expect("WebTransport セッションの確立に成功すること");
        let max = session
            .max_datagram_size()
            .await
            .expect("最大 datagram サイズを取得できること");
        assert_eq!(
            max, 16381,
            "SETTINGS_MAX_FRAME_SIZE の既定 16384 から DATAGRAM capsule のヘッダーを引いた値になること"
        );
        session
            .close(0, "done")
            .await
            .expect("close に成功すること");
    })
    .await;
    assert!(result.is_ok(), "テストがタイムアウトしないこと: {result:?}");
    server
        .await
        .expect("サーバータスクの join に成功すること")
        .expect("サーバーがエラーなく終了すること");
}
