//! MOQT peer (サーバー役) の in-process 試験基盤
//!
//! example の I/O 経路 (ハンドシェイク、peer 起点 request stream への送信、client 起点 request
//! stream の受理) を実行で検証するためのテスト専用モジュールである。ビルドで選んだ QUIC
//! tobi-quic のサーバーを 127.0.0.1 で立て、sans-I/O な `Session` を `Session::new_server`
//! で駆動する。モック /
//! スタブは使わない。
//!
//! ライブラリと example の公開 API だけを使う (`MoqtClient` の private な内部状態には依存
//! しない)。`test-support` feature を有効にしたビルドでは他クレート (`crates/moq-pub` /
//! `crates/moq-sub`) の `#[cfg(test)] mod tests` から参照できる。feature を有効にしない
//! ビルドでは、この crate 自身のテストからのみ使う。
//!
//! `test-support` feature で他クレートへ公開するのは、example の公開 API だけを使った検証に
//! 必要な API である (接続確立、request stream の受理と応答、peer 起点 request stream への
//! 送信、応答の読み出し、uni data stream の内容と終端の読み出し、request stream GOAWAY /
//! PUBLISH_DONE の送信、peer 起点 request stream の FIN / reset と追加メッセージの送信、client 起点
//! request stream の受理と FIN / RESET_STREAM / STOP_SENDING による終端、datagram の送受信、
//! 終了コードの観測など)。次の能力はこの crate のテストからのみ使う
//! (`#[cfg(test)] pub(crate)`)。
//!
//! - SETUP の差し替え (`send_setup` / `send_control_stream_head` / `finish_control_stream`)
//! - 確立済み control stream への追加 control message の送信 (`send_control_message`)
//! - FETCH_OK の応答書き出し (`send_fetch_ok`)、Session の状態取得 (`session_state`)
//! - QMux 接続のテストサーバー (`QmuxTestPeerServer`) と QMux の close 観測
//!   (`wait_qmux_closed`)
//! - peer が受信した STOP_SENDING の観測 (`recv_stop_sending`)
//!
//! 対象は QUIC 直接接続 (`MoqtClient::establish_quic`) と QMux (`MoqtClient::establish_qmux`)
//! である。QMux は TCP + TLS を待ち受ける `QmuxTestPeerServer` を使う。WebTransport over
//! HTTP/3 / HTTP/2 のハーネスは必要になった時点で別途追加する。
//!
//! 提供するのは SETUP 交換 (送る SETUP の差し替え、SETUP を送らない control stream の終端を
//! 含む)、確立済み control stream への追加 control message の送信、peer 起点 request stream への
//! メッセージ送信、peer 起点 request stream に届く応答の読み出し、peer が開いた request stream への
//! 追加メッセージの送信、client 起点 request stream の受理と REQUEST_OK / SUBSCRIBE_OK /
//! PUBLISH_DONE / REQUEST_ERROR / FETCH_OK による応答、client 起点 request stream への
//! request stream GOAWAY の送信、
//! client 起点 request stream の後続メッセージ / 終端の読み出し、client が開いた uni data
//! stream の内容と終端種別 (FIN / RESET_STREAM) の読み出し、client が送る終了コード
//! (CONNECTION_CLOSE) の観測である。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use shiguredo_moqt::message::ControlMessage;
#[cfg(test)]
use shiguredo_moqt::message::Setup;
#[cfg(test)]
use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::message_parameter::MessageParameters;
use shiguredo_moqt::parameter::{DEFAULT_MAX_CONTROL_MESSAGE_SIZE, SetupOptions};
use shiguredo_moqt::session::core::Session;
#[cfg(test)]
use shiguredo_moqt::session::types::SessionState;
use shiguredo_moqt::session::types::{RequestStreamEnd, SessionEvent, Transport as MoqtTransport};
use shiguredo_moqt::stream::encode_control_stream_setup;
use shiguredo_moqt::track_properties::TrackProperties;

use crate::error::{Result, TransportError};
use crate::moqt_client::{ControlStream, StreamRead};
use crate::transport::{BidiStreamAcceptor, SendStream, StreamAcceptor, StreamHandle};

/// テスト用 peer が使う制御メッセージ長の上限 (バイト)
///
/// 本ハーネスは自側で `MAX_CONTROL_MESSAGE_SIZE` を広告しないため、wire 上の既定値
/// (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE)) を使う。client も同じ
/// 既定値を受信上限に使うため、両方向で一致する。
const MAX_CONTROL_MESSAGE_SIZE: u64 = DEFAULT_MAX_CONTROL_MESSAGE_SIZE;

/// FETCH の初回成功応答に載せるパラメータを組み立てる
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): FETCH_OK が運べるのは EXPIRES と
/// LARGEST_OBJECT である。要求が End を省略している場合の応答範囲の終端は Largest Object
/// なので (§3.2 (Fetch) / §9.19.9 (LOCATION FILTER Parameter))、把握している値を
/// LARGEST_OBJECT として渡す。
#[cfg(test)]
fn fetch_ok_parameters(largest_object: Option<Location>) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    if let Some(largest) = largest_object {
        parameters.set_largest_object(largest.group_id, largest.object_id);
    }
    parameters
}

// 以下の 3 つは `moqt_client` の対応する private 関数と同じ処理を含む。テスト専用の都合で
// 通常ビルド対象の可視性を広げないため (`shiguredo-rust` の「テストのために private な API を
// 無理矢理公開しないこと」)、あえて重複させている。`request_stream_id` は Table 5 の
// request stream 先頭に置ける 7 種類すべての Request ID を扱う。

/// 初期イベントとして積まれた SETUP を取り出す
///
/// `Session::new_server` は生成時に SETUP を `SessionEvent::SendControl` として積む
/// (draft-ietf-moq-transport-23 §9.1 (SETUP))。
fn pop_send_control(session: &mut Session) -> Result<ControlMessage> {
    match session.poll_event() {
        Some(SessionEvent::SendControl(message)) => Ok(message),
        other => Err(TransportError::Internal(format!(
            "expected SendControl as initial event, got {other:?}"
        ))),
    }
}

/// 新規制御ストリームの先頭に SETUP を書き出す
///
/// 制御ストリームの先頭 varint は SETUP メッセージの Type (0x2F00) が stream type を兼ねる
/// (draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams) / §9.1 (SETUP))。
/// `encode_control_stream_setup` は SETUP の Type から始まるバイト列を返す。
/// ストリームを開くのは呼び出し側である。
async fn send_control_stream_setup(
    control_send: &mut SendStream,
    setup: &ControlMessage,
) -> Result<()> {
    control_send
        .send(encode_control_stream_setup(
            setup,
            MAX_CONTROL_MESSAGE_SIZE,
        )?)
        .await?;
    Ok(())
}

/// 先頭メッセージから request stream の Request ID を取り出す
///
/// draft-ietf-moq-transport-23 §6.3 (Session initialization) は request stream の先頭に
/// 7 種類のメッセージを許す。7 種類はすべて Request ID を持ち、応答専用の型は持たないため
/// `None` になる。
fn request_stream_id(message: &ControlMessage) -> Option<u64> {
    match message {
        ControlMessage::Subscribe(m) => Some(m.request_id),
        ControlMessage::Publish(m) => Some(m.request_id),
        ControlMessage::Fetch(m) => Some(m.request_id),
        ControlMessage::TrackStatus(m) => Some(m.request_id),
        ControlMessage::PublishNamespace(m) => Some(m.request_id),
        ControlMessage::SubscribeNamespace(m) => Some(m.request_id),
        ControlMessage::SubscribeTracks(m) => Some(m.request_id),
        _ => None,
    }
}

/// client が送る終了コードの観測を待つ上限時間
///
/// テスト全体の上限 ([`tests::TEST_TIMEOUT`]) より短くし、終了コードを送らない退行を
/// 「終了コードが届かない」として切り分けられるようにする。
const CLOSE_CODE_TIMEOUT: Duration = Duration::from_secs(5);

/// client が開いた request stream から読んだ後続メッセージまたは終端
///
/// [`TestPeer::recv_request_stream_message`] が返す。REQUEST_UPDATE のような request stream の
/// 後続メッセージの受信と、request stream が FIN / RESET_STREAM で終端したことの観測に使う。
#[derive(Debug)]
pub enum RequestStreamRead {
    /// request stream の後続メッセージ
    Message(ControlMessage),
    /// request stream の終端 (FIN / RESET_STREAM)
    Closed(RequestStreamEnd),
}

/// client の接続を受理する前の in-process peer (QUIC サーバー)
pub struct TestPeerServer {
    /// 接続を受理する QUIC サーバー
    server: crate::quic::Server,
    /// 待ち受けているアドレス
    local_addr: SocketAddr,
}

impl TestPeerServer {
    /// QUIC サーバーを 127.0.0.1 で起動する
    ///
    /// サーバー証明書は自己署名を rcgen で生成し、ALPN には MOQT のプロトコル識別子を広告する。
    /// client は ALPN で [`crate::MOQT_PROTOCOL`] を要求するため、既定の `h3` のままだと
    /// ハンドシェイクが HANDSHAKE_FAILURE で失敗する。
    pub async fn start() -> Result<Self> {
        Self::start_with_alpn(&[crate::MOQT_PROTOCOL.as_bytes()]).await
    }

    /// ALPN に載せる識別子を指定して QUIC サーバーを 127.0.0.1 で起動する
    ///
    /// `alpn` が空の場合は ALPN を広告しないサーバーになる。MOQT のプロトコル識別子を
    /// 選択しない相手を client が拒否することを、実接続で確かめるために使う。
    pub async fn start_with_alpn(alpn: &[&[u8]]) -> Result<Self> {
        let certified =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).map_err(|e| {
                TransportError::Internal(format!("failed to generate certificate: {e}"))
            })?;
        // IPv4 のみを待ち受ける (client は 127.0.0.1 へ接続する)
        let tls = crate::quic::ServerTls {
            cert_der: certified.cert.der().to_vec(),
            key_der: certified.signing_key.serialize_der(),
            alpn: alpn.iter().map(|protocol| protocol.to_vec()).collect(),
        };
        let server = crate::quic::start_server(
            tls,
            "127.0.0.1:0"
                .parse()
                .expect("the wildcard address literal must parse"),
        )
        .await?;
        let local_addr = server.local_addr();

        Ok(Self { server, local_addr })
    }

    /// 待ち受けているアドレス
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// client の接続を 1 つ受理する
    pub async fn accept(&mut self) -> Result<TestPeer> {
        let connection = self.server.accept().await?;
        TestPeer::new(connection).await
    }
}

/// QMux (TCP + TLS) のテスト用サーバー
///
/// [`TestPeerServer`] の QMux 版である。UDP を使わない経路を実行で検証するために置く。
/// TCP を 127.0.0.1 で待ち受け、TLS (ALPN は [`crate::MOQT_PROTOCOL`]) で受理してから
/// `shiguredo_tokio_qmux::Connection` を作る。QMux 自体はハンドシェイクを持たないため、接続が
/// 確立した時点でクライアントの制御ストリームを受理できる。
#[cfg(test)]
pub(crate) struct QmuxTestPeerServer {
    /// client の接続を待ち受ける TCP リスナー
    listener: tokio::net::TcpListener,
    /// TLS の受理器 (server 証明書は自己署名)
    tls: tokio_rustls::TlsAcceptor,
    /// 待ち受けているアドレス
    local_addr: SocketAddr,
}

#[cfg(test)]
impl QmuxTestPeerServer {
    /// 127.0.0.1 で待ち受けるテスト用の QMux サーバーを立てる
    pub(crate) async fn start() -> Result<Self> {
        let certified =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).map_err(|e| {
                TransportError::Internal(format!("failed to generate certificate: {e}"))
            })?;
        // ALPN は client と同じ MOQT のプロトコル識別子を広告する。QMux は ALPN を定義せず、
        // 下位トランスポートを接続そのもので区別するためである
        let mut tls_config =
            rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
                .with_safe_default_protocol_versions()
                .map_err(|e| {
                    TransportError::Internal(format!(
                        "failed to configure the TLS protocol versions: {e}"
                    ))
                })?
                .with_no_client_auth()
                .with_single_cert(
                    vec![certified.cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(
                        certified.signing_key.serialize_der().into(),
                    ),
                )
                .map_err(|e| TransportError::Internal(format!("failed to set certificate: {e}")))?;
        tls_config.alpn_protocols = vec![crate::MOQT_PROTOCOL.as_bytes().to_vec()];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| TransportError::Internal(format!("failed to bind TCP socket: {e}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| TransportError::Internal(format!("failed to get local address: {e}")))?;

        Ok(Self {
            listener,
            tls: tokio_rustls::TlsAcceptor::from(Arc::new(tls_config)),
            local_addr,
        })
    }

    /// 待ち受けているアドレス
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// client の接続を 1 つ受理し、QMux 接続を確立する
    pub(crate) async fn accept(&mut self) -> Result<TestPeer> {
        let (tcp, _) = self
            .listener
            .accept()
            .await
            .map_err(|e| TransportError::Internal(format!("failed to accept TCP: {e}")))?;
        tcp.set_nodelay(true)
            .map_err(|e| TransportError::Internal(format!("failed to set nodelay: {e}")))?;
        let tls = self
            .tls
            .accept(tcp)
            .await
            .map_err(|e| TransportError::Internal(format!("failed to accept TLS: {e}")))?;
        let connection = crate::qmux::build_server_connection(tls)
            .map_err(|e| TransportError::Internal(format!("failed to build QMux: {e}")))?;
        TestPeer::new_qmux(crate::qmux::split_connection(
            connection,
            &tokio_metrics::TaskMonitor::new(),
        ))
    }
}

/// peer から受理した request stream
///
/// 送信半と reader の両方を保持する。QUIC では送信半の drop で RESET_STREAM、受信半の
/// drop で STOP_SENDING が送られるため、保持しないと request の終端
/// (draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) /
/// §6.4.2.3 (Request Cancellation and Rejection)) が peer に観測される。テストが終わるまで
/// 保持する。
struct AcceptedRequest {
    /// 受理した request の Request ID
    request_id: u64,
    /// 応答を書く送信半
    send: SendStream,
    /// 後続メッセージを読む reader
    ///
    /// [`TestPeer::recv_request_stream_message`] が読む。drop するまで受信半も保持する。
    reader: ControlStream,
}

/// peer が開いた request stream
///
/// 送信半と reader を保持する。QUIC では drop すると送信半は RESET_STREAM、受信半は
/// STOP_SENDING として peer に観測されるため、テストが終わるまで保持する。
struct OpenedRequest {
    /// 先頭メッセージの Request ID (先頭メッセージが request でない場合は `None`)
    request_id: Option<u64>,
    /// 送信半 (drop すると RESET_STREAM が peer へ届くため保持する)
    ///
    /// `finish_request_stream` で送信方向を閉じられる。フィールド自体は寿命のために保持する。
    send: SendStream,
    /// 応答を読む reader
    reader: ControlStream,
}

/// 受理済みの in-process peer (MOQT のサーバー役)
pub struct TestPeer {
    /// sans-I/O なサーバー側 session
    session: Session,
    /// ストリームを開く側のハンドル
    handle: StreamHandle,
    /// peer 起動の双方向ストリームを受理する側
    bidi_acceptor: BidiStreamAcceptor,
    /// 単方向ストリームを受理する側
    recv_acceptor: StreamAcceptor,
    /// peer が受信した STOP_SENDING の観測
    stop_sending_rx: crate::quic::StopSendingReceiver,
    /// 自側 control stream (uni) の送信半
    ///
    /// SETUP の送信後に保持し、`send_goaway` / `send_control_message` による追加 control
    /// message の送信と `finish_control_stream` の FIN に使う。drop すると制御ストリームが
    /// 終端され、peer がセッション終了として観測するため保持する。
    control_send: Option<SendStream>,
    /// 自側 control stream (uni) の受信半
    ///
    /// フィールドは読み出さないが、この値が drop されるまで受信半を保持する。
    control_recv: Option<ControlStream>,
    /// 自側が開いた request stream
    ///
    /// 送信半の drop は RESET_STREAM、reader の drop は STOP_SENDING として peer に観測されるため保持する。
    opened_requests: Vec<OpenedRequest>,
    /// peer から受理した request stream
    accepted_requests: Vec<AcceptedRequest>,
}

impl TestPeer {
    /// 確立した QMux 接続から peer を作る
    ///
    /// QUIC 経路と違い、ストリームの受理は接続を共有した別タスクが行い、その結果が
    /// `uni_rx` / `bi_rx` に流れる ([`crate::qmux::split_connection`])。
    #[cfg(test)]
    fn new_qmux(session: crate::qmux::QmuxSession) -> Result<Self> {
        let crate::qmux::QmuxSession {
            handle,
            uni_rx,
            bi_rx,
            stop_sending_rx,
        } = session;
        let session = Session::new_server(MoqtTransport::Qmux, SetupOptions::new())?;
        Ok(Self {
            session,
            handle: StreamHandle::Qmux(handle),
            bidi_acceptor: BidiStreamAcceptor::Qmux { bi_rx },
            recv_acceptor: StreamAcceptor::Qmux { uni_rx },
            stop_sending_rx,
            control_send: None,
            control_recv: None,
            opened_requests: Vec::new(),
            accepted_requests: Vec::new(),
        })
    }

    /// 受理した QUIC 接続から peer を作る
    async fn new(connection: crate::quic::Connected) -> Result<Self> {
        // バックグラウンド駆動はテスト用サーバーの生成時に有効化済みである
        // (`start_server` が `with_background_driver(true)` を渡す)。テストは peer の
        // 受信ループを常に poll するわけではないため、これが無いと接続終了の観測
        // (`recv_close_code`) が止まる
        let stop_sending_rx = connection.spawn_stop_sending_observer();
        let (handle, acceptor) = connection.split();
        // tobi-quic の `StreamAcceptor` は単方向と双方向の両方を受け付けるため `Arc` で共有する
        let acceptor = Arc::new(acceptor);
        let session = Session::new_server(MoqtTransport::Quic, SetupOptions::new())?;
        Ok(Self {
            session,
            handle: StreamHandle::Quic(handle),
            bidi_acceptor: BidiStreamAcceptor::Quic(Arc::clone(&acceptor)),
            recv_acceptor: StreamAcceptor::Quic(acceptor),
            stop_sending_rx,
            control_send: None,
            control_recv: None,
            opened_requests: Vec::new(),
            accepted_requests: Vec::new(),
        })
    }

    /// SETUP を交換してセッションを確立する
    ///
    /// 自側の control stream (uni) を開いて SETUP を送り、client の control stream を受理して
    /// stream type を検証してから SETUP を取り込む。SETUP を送らないと client のハンドシェイクは
    /// 完了しない (`MoqtClient::establish_quic` は peer SETUP を待つ)。client の SETUP を
    /// 取り込まないと session は `Established` にならず、`Session::recv_request` が
    /// `BeforeSessionEstablished` を返す。
    pub async fn establish(&mut self) -> Result<()> {
        // 制御ストリームの先頭 varint は SETUP メッセージの Type が stream type を兼ねる
        let setup = pop_send_control(&mut self.session)?;
        let mut control_send = self.handle.open_send_stream().await?;
        send_control_stream_setup(&mut control_send, &setup).await?;

        // client の control stream を受理し、先頭 varint を peek して検証してから SETUP を取り込む
        let recv = self
            .recv_acceptor
            .accept_recv_stream()
            .await?
            .ok_or_else(|| {
                TransportError::Quic("connection closed before client control stream".into())
            })?;
        let mut control_recv = ControlStream::new(recv, MAX_CONTROL_MESSAGE_SIZE);
        let stream_type = match control_recv.read_stream_type().await? {
            StreamRead::Value(stream_type) => stream_type,
            StreamRead::Closed(end) => {
                let _ = self.session.recv_control_stream_closed(end);
                return Err(TransportError::Internal(
                    "client control stream closed before stream type".into(),
                ));
            }
        };
        self.session.recv_control_stream_type(stream_type)?;
        let peer_setup = match control_recv.recv_message().await? {
            StreamRead::Value(message) => message,
            StreamRead::Closed(end) => {
                let _ = self.session.recv_control_stream_closed(end);
                return Err(TransportError::Internal(
                    "client control stream closed before SETUP".into(),
                ));
            }
        };
        self.session.recv_control(peer_setup)?;

        self.control_send = Some(control_send);
        self.control_recv = Some(control_recv);

        // 自側 SETUP の送信と client SETUP の取り込みで Established へ遷移する
        while let Some(event) = self.session.poll_event() {
            if matches!(event, SessionEvent::Established) {
                return Ok(());
            }
        }
        Err(TransportError::Internal(
            "session did not become established".into(),
        ))
    }

    /// peer 起点の request stream を開き、先頭メッセージとして `message` を送る
    ///
    /// request stream の先頭メッセージは stream type prefix を付けない
    /// (draft-ietf-moq-transport-23 §6.3 (Session initialization))。メッセージの種類は問わない
    /// (request 以外を送って example の種別判定を検証できる)。Request ID を含む request を
    /// 送る場合は、peer 役割の parity に合わせて [`Self::next_request_id`] で採番した値を
    /// 渡すこと。
    pub async fn send_request_start(&mut self, message: ControlMessage) -> Result<()> {
        let (mut send, recv) = self.handle.open_bidi_stream().await?;
        send.send(message.encode(MAX_CONTROL_MESSAGE_SIZE)?).await?;
        self.opened_requests.push(OpenedRequest {
            request_id: request_stream_id(&message),
            send,
            reader: ControlStream::new(recv, MAX_CONTROL_MESSAGE_SIZE),
        });
        Ok(())
    }

    /// peer 起動の uni stream を 1 つ受理する
    ///
    /// 受理したストリームの受信方向から STOP_SENDING を送るテストが使う
    /// ([`Self::recv_uni_data_stream`] は終端まで読み切るため、ストリームを返さない)。
    pub async fn accept_recv_stream(&mut self) -> Result<crate::transport::RecvStream> {
        self.recv_acceptor
            .accept_recv_stream()
            .await?
            .ok_or_else(|| TransportError::Internal("data stream acceptor closed".into()))
    }

    /// datagram を 1 つ送る
    ///
    /// 音声の OBJECT_DATAGRAM が届くことを検証するテストが使う。
    pub async fn send_datagram(&self, data: &[u8]) -> Result<()> {
        self.handle
            .send_datagram(Bytes::copy_from_slice(data))
            .await
    }

    /// datagram を 1 つ以上受信する
    ///
    /// 1 件届くまで待ち、到着済みをまとめて返す (`StreamHandle::recv_datagrams` と同じ契約)。
    pub async fn recv_datagrams(&self) -> Result<Vec<Bytes>> {
        self.handle.recv_datagrams().await
    }

    /// 自側 (publisher) が track に Object を 1 つ publish したことを Session に記録する
    ///
    /// wire には送らない。FETCH を受ける publisher は、publisher 役の subscription が
    /// 存在する track について「Object を publish していない」場合に FETCH を INVALID_RANGE で
    /// 拒否する (draft-ietf-moq-transport-23 §3.2 (Fetch))。したがって FETCH を受理させる
    /// テストは、購読の確立後にこのメソッドで publish 済みの Location を記録してから
    /// [`Self::recv_request_start`] を呼ぶ。publisher 役の subscription が存在しない track の
    /// FETCH はこの判定を通らずアプリへ渡る。
    ///
    /// 記録は `Session::send_object_datagram` が行う。このハーネスは Session が積む
    /// datagram 送信イベントを transport へ書き出さないため、wire には何も送られない
    /// (tobi-quic が datagram に対応しているかどうかには依存しない)。
    ///
    /// # Errors
    ///
    /// Session が確立していない、受理していない request、publisher 役でない購読、
    /// 確立前の購読を指定した場合は [`TransportError`] になる。
    pub fn note_published_object(
        &mut self,
        request_id: u64,
        group_id: u64,
        object_id: u64,
    ) -> Result<()> {
        self.session
            .send_object_datagram(request_id, group_id, object_id, None, None, false)
            .map_err(|e| TransportError::Internal(format!("send_object_datagram: {e}")))
    }

    /// peer が開いた request stream に届いたメッセージを 1 つ読む
    ///
    /// `request_id` は [`Self::send_request_start`] に渡したメッセージの Request ID である。
    /// example が request に応答したこと (REQUEST_ERROR など) を確認するために使う。
    /// その Request ID の request stream を開いていない場合と、応答の前に終端された場合は
    /// `TransportError::Internal` を返す。
    pub async fn recv_response(&mut self, request_id: u64) -> Result<ControlMessage> {
        let request = self
            .opened_requests
            .iter_mut()
            .find(|request| request.request_id == Some(request_id))
            .ok_or_else(|| {
                TransportError::Internal(format!("request stream not found: {request_id}"))
            })?;
        match request.reader.recv_message().await? {
            StreamRead::Value(message) => Ok(message),
            StreamRead::Closed(_) => Err(TransportError::Internal(
                "request stream closed before the response".into(),
            )),
        }
    }

    /// client から request stream の先頭メッセージを受理する
    ///
    /// 受理したメッセージは `Session::recv_request` へ渡す。返り値はテストが内容を確認する
    /// ために返す。
    ///
    /// Session がメッセージ単位の拒否をした場合 (REQUEST_ERROR をイベントとして積み、
    /// `recv_request` 自体は `Ok` を返す場合) は `TransportError::Internal` を返す。
    /// 拒否された request は Session が応答を送るため、テスト側が応答してはならない。
    pub async fn recv_request_start(&mut self) -> Result<ControlMessage> {
        let (send, recv) = self
            .bidi_acceptor
            .accept_bidi_stream()
            .await?
            .ok_or_else(|| {
                TransportError::Quic("connection closed before peer request stream".into())
            })?;
        let mut reader = ControlStream::new(recv, MAX_CONTROL_MESSAGE_SIZE);
        let message = match reader.recv_message().await? {
            StreamRead::Value(message) => message,
            StreamRead::Closed(_) => {
                return Err(TransportError::Internal(
                    "peer request stream closed before first message".into(),
                ));
            }
        };
        let request_id = request_stream_id(&message).ok_or_else(|| {
            TransportError::Internal(format!(
                "peer request start message is not a request: {message:?}"
            ))
        })?;
        self.session
            .recv_request(message.clone())
            .map_err(|e| TransportError::Internal(format!("failed to accept request: {e}")))?;
        // メッセージ単位の拒否 (REQUEST_ERROR) は Session が積んで `recv_request` は Ok を
        // 返す。拒否された request は Session が応答を送るため、アプリ (テスト) が応答しては
        // ならない。追跡表に載っていなければ拒否とみなす
        let tracked = match &message {
            ControlMessage::Subscribe(subscribe) => {
                self.session.subscription(subscribe.request_id).is_some()
            }
            // PUBLISH も subscriber 役の subscription として追跡される
            ControlMessage::Publish(publish) => {
                self.session.subscription(publish.request_id).is_some()
            }
            ControlMessage::Fetch(fetch) => self.session.fetch(fetch.request_id).is_some(),
            // 他の request 種別は本ハーネスの利用側で使っていないため、従来どおり受理として扱う
            _ => true,
        };
        if !tracked {
            return Err(TransportError::Internal(format!(
                "request stream start was rejected by the session: {message:?}"
            )));
        }
        self.accepted_requests.push(AcceptedRequest {
            request_id,
            send,
            reader,
        });
        Ok(message)
    }

    /// client が開いた request stream の後続メッセージを 1 つ読む
    ///
    /// `request_id` は [`TestPeer::recv_request_start`] で受理した request の Request ID である。
    /// request stream に届く REQUEST_UPDATE などの後続メッセージを [`RequestStreamRead::Message`]
    /// として返し、FIN / RESET_STREAM による終端は [`RequestStreamRead::Closed`] として返す。
    /// request stream を受理していない場合は [`TransportError`] になる。
    pub async fn recv_request_stream_message(
        &mut self,
        request_id: u64,
    ) -> Result<RequestStreamRead> {
        let request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("request stream not found: {request_id}"))
            })?;
        match request.reader.recv_message().await? {
            StreamRead::Value(message) => Ok(RequestStreamRead::Message(message)),
            StreamRead::Closed(end) => Ok(RequestStreamRead::Closed(end)),
        }
    }

    /// 受理した request stream の送信方向へ control message を 1 つ書く
    ///
    /// SUBSCRIBE_TRACKS の応答側へ PUBLISH_SKIPPED を送るテストなど、request stream の
    /// 先頭応答のあとに追加メッセージを送るために使う。
    pub async fn send_accepted_request_message(
        &mut self,
        request_id: u64,
        message: ControlMessage,
    ) -> Result<()> {
        let request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("accepted request not found: {request_id}"))
            })?;
        request
            .send
            .send(message.encode(MAX_CONTROL_MESSAGE_SIZE)?)
            .await?;
        Ok(())
    }

    /// 受理した request stream の受信方向へ STOP_SENDING を送る
    ///
    /// peer が client の namespace request を cancel する経路をテストする。
    pub async fn stop_sending_accepted_request(
        &mut self,
        request_id: u64,
        error_code: u64,
    ) -> Result<()> {
        let request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("accepted request not found: {request_id}"))
            })?;
        request.reader.stop_sending(error_code).await
    }

    /// 受理した request stream の送信方向を FIN で終端する
    ///
    /// client が開いた request stream の送信方向を peer が FIN で閉じる経路をテストする。
    /// `request_id` は [`Self::recv_request_start`] で受理した request のものである。
    pub async fn finish_accepted_request(&mut self, request_id: u64) -> Result<()> {
        let request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("accepted request not found: {request_id}"))
            })?;
        request.send.finish().await
    }

    /// 受理した request stream の送信方向を RESET_STREAM で終端する
    ///
    /// STOP_SENDING と RESET_STREAM の二重通知をテストする。
    pub async fn reset_accepted_request(&mut self, request_id: u64, error_code: u64) -> Result<()> {
        let request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("accepted request not found: {request_id}"))
            })?;
        request.send.reset(error_code, None).await
    }

    /// 受理した request に REQUEST_OK で応答する
    ///
    /// `Session::send_request_ok` は応答を `SessionEvent::SendOnStream` として積むため、該当する
    /// request stream へ書き出す。応答を返さないと client の API (`MoqtClient::publish_track`
    /// など) は応答待ちのまま解決しない。
    pub async fn send_request_ok(&mut self, request_id: u64) -> Result<()> {
        self.session.send_request_ok(
            request_id,
            MessageParameters::new(),
            TrackProperties::new(),
        )?;
        self.flush_queued_response(request_id).await
    }

    /// PUBLISH_OK と、別の request stream 上のメッセージを同時に送る
    ///
    /// Session が PUBLISH_OK と REQUEST_UPDATE を同じ駆動で処理する状況を作るために使う。
    /// 2 つの書き込みを `try_join!` で同時に進めるため、どちらか一方だけが先に届いて
    /// アプリがイベントを処理する競合を避けやすい。
    pub async fn send_request_ok_and_opened_request_message(
        &mut self,
        ok_request_id: u64,
        opened_request_id: u64,
        message: ControlMessage,
    ) -> Result<()> {
        self.session.send_request_ok(
            ok_request_id,
            MessageParameters::new(),
            TrackProperties::new(),
        )?;
        let ok_message = loop {
            match self.session.poll_event() {
                Some(SessionEvent::SendOnStream {
                    request_id,
                    message,
                    ..
                }) if request_id == ok_request_id => break message,
                Some(SessionEvent::CloseSession(error) | SessionEvent::PeerClosed(error)) => {
                    return Err(TransportError::Internal(format!(
                        "session closed before responding to request {ok_request_id}: {error}"
                    )));
                }
                Some(_) => continue,
                None => {
                    return Err(TransportError::Internal(format!(
                        "no response queued for request {ok_request_id}"
                    )));
                }
            }
        };
        let ok_bytes = ok_message.encode(MAX_CONTROL_MESSAGE_SIZE)?;
        let update_bytes = message.encode(MAX_CONTROL_MESSAGE_SIZE)?;
        let ok_request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == ok_request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("request stream not found: {ok_request_id}"))
            })?;
        let opened = self
            .opened_requests
            .iter_mut()
            .find(|request| request.request_id == Some(opened_request_id))
            .ok_or_else(|| {
                TransportError::Internal(format!("opened request not found: {opened_request_id}"))
            })?;
        tokio::try_join!(
            ok_request.send.send(ok_bytes),
            opened.send.send(update_bytes),
        )?;
        Ok(())
    }

    /// Session が積んだ応答 (`SessionEvent::SendOnStream`) を該当する request stream へ書く
    ///
    /// 応答を返さないと client の API (`MoqtClient::publish_track` など) は応答待ちのまま
    /// 解決しない。他の request への送信イベントは待ち合わせに影響しないため読み飛ばす
    /// (複数 request へ連続して応答する場合は保持が必要になる)。
    async fn flush_queued_response(&mut self, request_id: u64) -> Result<()> {
        let (message, fin) = loop {
            match self.session.poll_event() {
                Some(SessionEvent::SendOnStream {
                    request_id: id,
                    message,
                    fin,
                }) if id == request_id => break (message, fin),
                // セッション終了は応答を送れない原因として返す (無視すると、以後の送信の失敗
                // だけが残って原因が分からなくなる)。peer 起点の終了も同じ扱いにする
                Some(SessionEvent::CloseSession(error) | SessionEvent::PeerClosed(error)) => {
                    return Err(TransportError::Internal(format!(
                        "session closed before responding to request {request_id}: {error}"
                    )));
                }
                // 他の request への送信イベントは応答の待ち合わせに影響しないため読み飛ばす
                // (複数 request へ連続して応答する場合は保持が必要になる)
                Some(_) => continue,
                None => {
                    return Err(TransportError::Internal(format!(
                        "no response queued for request {request_id}"
                    )));
                }
            }
        };
        let request = self
            .accepted_requests
            .iter_mut()
            .find(|request| request.request_id == request_id)
            .ok_or_else(|| {
                TransportError::Internal(format!("request stream not found: {request_id}"))
            })?;
        request
            .send
            .send(message.encode(MAX_CONTROL_MESSAGE_SIZE)?)
            .await?;
        if fin {
            request.send.finish().await?;
        }
        Ok(())
    }

    /// 受理した FETCH に FETCH_OK で応答する (応答パラメータを指定する版)
    ///
    /// [`TestPeer::send_request_ok`] は REQUEST_UPDATE_OK などの汎用の OK を送るため、
    /// FETCH の初回応答 (`FETCH_OK`) には使えない (Session は `send_fetch_ok` を要求する)。
    /// 本メソッドは [`TestPeer::send_request_ok`] と同じ手順で、`Session::send_fetch_ok` が
    /// 積んだ応答を該当する request stream へ書き出す。
    ///
    /// # Errors
    ///
    /// Session が確立していない、受理していない FETCH、publisher 役でない、応答範囲の
    /// 終端を確定できない場合は [`TransportError`] になる。
    pub async fn send_fetch_ok_with_parameters(
        &mut self,
        request_id: u64,
        parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> Result<()> {
        self.session
            .send_fetch_ok(request_id, parameters, track_properties)
            .map_err(|e| TransportError::Internal(format!("send_fetch_ok: {e}")))?;
        self.flush_queued_response(request_id).await
    }

    /// 受理した SUBSCRIBE に SUBSCRIBE_OK で応答する
    ///
    /// [`TestPeer::send_request_ok`] と同じ手順で応答を書き出す。SUBSCRIBE_OK は
    /// track alias に加えて応答パラメータ (`LARGEST_OBJECT` / `EXPIRES` など) と
    /// Track Properties (`DYNAMIC_GROUPS` など) を運ぶため、`parameters` と
    /// `track_properties` をテストから指定できる。
    pub async fn send_subscribe_ok(
        &mut self,
        request_id: u64,
        track_alias: u64,
        parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> Result<()> {
        self.session
            .send_subscribe_ok(request_id, track_alias, parameters, track_properties)
            .map_err(|e| TransportError::Internal(format!("send_subscribe_ok: {e}")))?;
        self.flush_queued_response(request_id).await
    }

    /// 受理した SUBSCRIBE に PUBLISH_DONE で応答する
    ///
    /// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE)。publisher 役の peer が subscription を
    /// 終端する最終メッセージであり、`stream_count` は subscription で開いた data stream の数に
    /// 一致させる (0 本なら 0)。`status_code` は PUBLISH_DONE のレジストリのコードを使うこと
    /// (LOCAL 系のコードは Session が `PUBLISH_DONE_INTERNAL_ERROR` に置き換える)。
    /// reason phrase は空文字列にする。
    ///
    /// `Session::send_publish_done` は応答を `SessionEvent::SendOnStream` として FIN 付きで積む
    /// ため、既存の応答書き出し (`flush_queued_response`) と同じ手順で該当する request stream
    /// へ書き出す。
    ///
    /// [`Self::open_uni_send_stream`] で直接開いた uni stream は Session の
    /// `published_count` に入らない。そのため、そのような stream を送った track では
    /// Session が追跡する `stream_count` と実際に開いた数が一致せず、正しい `stream_count` を
    /// このメソッドへ渡せない (Session は追跡値との一致、または 2^64 - 1 (unknown) を要求する)。
    /// stream 数を一致させたい場合は `DataPlaneHandle` 経由で Object を送る。
    ///
    /// # Errors
    ///
    /// 次の場合は [`TransportError`] になる。
    ///
    /// - Session が確立していない
    /// - 受理していない request (subscription が見つからない)
    /// - publisher 役でない subscription、または PUBLISH_DONE を送れない状態
    /// - 未終端の outgoing data stream が残っている
    /// - `stream_count` が Session の追跡値と一致しない (0 本のときは 0 に限る。
    ///   1 本以上のときは正確な値か 2^64 - 1 (unknown) のいずれか)
    pub async fn send_publish_done(
        &mut self,
        request_id: u64,
        status_code: u64,
        stream_count: u64,
    ) -> Result<()> {
        let reason = shiguredo_moqt::message::ReasonPhrase::new("")
            .map_err(|e| TransportError::Internal(format!("invalid reason phrase: {e}")))?;
        self.session
            .send_publish_done(request_id, status_code, stream_count, reason)
            .map_err(|e| TransportError::Internal(format!("send_publish_done: {e}")))?;
        self.flush_queued_response(request_id).await
    }

    /// 受理した FETCH に初回成功応答 (REQUEST_OK、別名 FETCH_OK) で応答する
    ///
    /// draft-ietf-moq-transport-23 §3.2 (Fetch): 応答範囲の終端は LARGEST_OBJECT が
    /// 要求範囲内ならその値、そうでなければ要求で明示した
    /// End Location になる。テストの要求は End を省略することが多いため、把握している
    /// Largest Object を LARGEST_OBJECT として渡せるようにする。
    #[cfg(test)]
    pub(crate) async fn send_fetch_ok(
        &mut self,
        request_id: u64,
        largest_object: Option<Location>,
    ) -> Result<()> {
        self.session
            .send_fetch_ok(
                request_id,
                fetch_ok_parameters(largest_object),
                TrackProperties::new(),
            )
            .map_err(|e| TransportError::Internal(format!("send_fetch_ok: {e}")))?;
        self.flush_queued_response(request_id).await
    }

    /// 受理した request に REQUEST_ERROR で応答する
    ///
    /// `Session::send_request_error` は応答を `SessionEvent::SendOnStream` として積むため、該当する
    /// request stream へ書き出す。`error_code` は wire に載るコードを使うこと (LOCAL 系のコードは
    /// Session が INTERNAL_ERROR に置き換える)。
    ///
    /// # Errors
    ///
    /// reason phrase が 1024 バイトを超える場合、対象 request が受理されていない場合、
    /// Session が応答を積めない場合、または応答の書き出しに失敗した場合にエラーを返す。
    pub async fn send_request_error(
        &mut self,
        request_id: u64,
        error_code: u64,
        retry_interval: u64,
        reason: &str,
    ) -> Result<()> {
        let reason = shiguredo_moqt::message::ReasonPhrase::new(reason)
            .map_err(|e| TransportError::Internal(format!("invalid reason phrase: {e}")))?;
        self.session
            .send_request_error(
                request_id,
                error_code,
                retry_interval,
                reason,
                shiguredo_moqt::message::ErrorDetails::new(),
            )
            .map_err(|e| TransportError::Internal(format!("send_request_error: {e}")))?;
        self.flush_queued_response(request_id).await
    }

    /// 自側が開く uni stream を開き、送信ハンドルを返す
    ///
    /// FETCH 応答 (draft-ietf-moq-transport-23 §11.4.1) のように、peer が自ら uni stream を
    /// 開いて書く経路をテストで再現するために使う。
    pub async fn open_uni_send_stream(&mut self) -> Result<crate::transport::SendStream> {
        self.handle.open_send_stream().await
    }

    /// 自側 control stream に GOAWAY を書く
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY)。`new_session_uri` が空でない場合は、
    /// 受け取った client がその URI へ移行する (server 役だけが非空 URI を送れる)。
    /// `timeout_ms` は sender が閉じるまでの時間で、0 は期限なしを意味する。
    pub async fn send_goaway(&mut self, new_session_uri: Vec<u8>, timeout_ms: u64) -> Result<()> {
        self.session
            .send_goaway(new_session_uri, timeout_ms)
            .map_err(|e| TransportError::Internal(format!("send_goaway: {e}")))?;
        // 制御メッセージは SendControl として積まれるため、取り出して control stream へ書く
        let message = loop {
            match self.session.poll_event() {
                Some(SessionEvent::SendControl(message)) => break message,
                Some(SessionEvent::CloseSession(error) | SessionEvent::PeerClosed(error)) => {
                    return Err(TransportError::Internal(format!(
                        "session closed before sending GOAWAY: {error}"
                    )));
                }
                // 他のイベントは GOAWAY の書き出しに影響しないため読み飛ばす
                Some(_) => continue,
                None => {
                    return Err(TransportError::Internal(
                        "no GOAWAY queued for the control stream".into(),
                    ));
                }
            }
        };
        let control_send = self
            .control_send
            .as_mut()
            .ok_or_else(|| TransportError::Internal("control stream is not opened".into()))?;
        control_send
            .send(message.encode(MAX_CONTROL_MESSAGE_SIZE)?)
            .await?;
        Ok(())
    }

    /// client が開いた request stream に request stream GOAWAY を書く
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY)。個別の request を移行させる GOAWAY であり、
    /// control stream の GOAWAY ([`TestPeer::send_goaway`]) のようにセッション全体は閉じない。
    /// request の受信側 (relay 役の peer) だけが、受理済みの request stream へ送れる。
    ///
    /// `new_session_uri` が空でない場合は、受け取った client がその URI で request を再発行する。
    /// `timeout_ms` は sender が request stream を reset するまでの時間で、0 は期限なしを意味する。
    ///
    /// `Session::send_goaway_on_request_stream` は `SessionEvent::SendOnStream` を積むため、
    /// 既存の応答書き出し (`flush_queued_response`) と同じ手順で該当する request stream へ
    /// 書き出す。
    ///
    /// # Errors
    ///
    /// 次の場合は [`TransportError`] になる。
    ///
    /// - Session が確立していない
    /// - 受理していない (Session が追跡していない) request への送信
    /// - request の sender (requester) としての送信
    /// - 同じ request stream への GOAWAY の 2 回目の送信
    /// - `new_session_uri` が 8192 バイトを超える場合
    ///
    /// `new_session_uri` の形式 (scheme や UTF-8) は Session では検証されない。移行先として
    /// 解釈するのは受信側 (`tokio_moq::migration_target`) の責務である。
    pub async fn send_goaway_on_request_stream(
        &mut self,
        request_id: u64,
        new_session_uri: Vec<u8>,
        timeout_ms: u64,
    ) -> Result<()> {
        self.session
            .send_goaway_on_request_stream(request_id, new_session_uri, timeout_ms)
            .map_err(|e| TransportError::Internal(format!("send_goaway_on_request_stream: {e}")))?;
        self.flush_queued_response(request_id).await
    }

    /// 確立済みの control stream に control message を書く
    ///
    /// 先頭メッセージではないため SETUP の Type は stream type を兼ねない。確立後に届く
    /// 2 通目の SETUP など、本来送られない control message を再現するために使う。
    /// 新しい uni stream を開く [`TestPeer::send_setup`] / [`TestPeer::send_control_stream_head`]
    /// は既存の control stream を FIN するため、この用途には使えない。
    #[cfg(test)]
    pub(crate) async fn send_control_message(&mut self, message: ControlMessage) -> Result<()> {
        let control_send = self
            .control_send
            .as_mut()
            .ok_or_else(|| TransportError::Internal("control stream is not opened".into()))?;
        control_send
            .send(message.encode(MAX_CONTROL_MESSAGE_SIZE)?)
            .await?;
        Ok(())
    }

    /// 自側が開いた request stream の送信方向を RESET_STREAM で終端する
    pub async fn reset_opened_request(&mut self, request_id: u64, error_code: u64) -> Result<()> {
        let request = self
            .opened_requests
            .iter_mut()
            .find(|request| request.request_id == Some(request_id))
            .ok_or_else(|| {
                TransportError::Internal(format!("opened request not found: {request_id}"))
            })?;
        request.send.reset(error_code, None).await
    }

    /// 自側が開いた request stream に 2 通目以降の control message を書く
    ///
    /// `Session` の状態機械を経由せず wire を直接書く。確立後の request stream に届く
    /// 不正なメッセージ (Table 5 で "First" を持つ型の 2 通目など) を再現するために使う。
    pub async fn send_opened_request_message(
        &mut self,
        request_id: u64,
        message: ControlMessage,
    ) -> Result<()> {
        let request = self
            .opened_requests
            .iter_mut()
            .find(|request| request.request_id == Some(request_id))
            .ok_or_else(|| {
                TransportError::Internal(format!("opened request not found: {request_id}"))
            })?;
        request
            .send
            .send(message.encode(MAX_CONTROL_MESSAGE_SIZE)?)
            .await?;
        Ok(())
    }

    /// peer が開いた request stream の送信方向を FIN で閉じる
    ///
    /// example が拒否した request や、SUBSCRIBE_TRACKS の要求を peer 側から
    /// 正常終了させる経路を確かめるために使う。
    pub async fn finish_request_stream(&mut self, request_id: u64) -> Result<()> {
        let request = self
            .opened_requests
            .iter_mut()
            .find(|request| request.request_id == Some(request_id))
            .ok_or_else(|| {
                TransportError::Internal(format!("request stream not found: {request_id}"))
            })?;
        request.send.finish().await?;
        Ok(())
    }

    /// client が開いた uni data stream を受理し、終端まで読む
    ///
    /// FETCH 応答や subgroup stream の内容を、client が書いたバイト列のまま取り出す。
    /// 終端種別 (FIN / RESET_STREAM) も確認する場合は
    /// [`Self::recv_uni_data_stream_end`] を使う。
    pub async fn recv_uni_data_stream(&mut self) -> Result<Vec<u8>> {
        Ok(self.recv_uni_data_stream_end().await?.0)
    }

    /// client が開いた uni data stream を受理し、終端まで読んで内容と終端種別を返す
    ///
    /// FETCH 応答や subgroup stream の内容を client が書いたバイト列のまま取り出し、
    /// 終端が FIN だったか RESET_STREAM だったかを [`RequestStreamEnd`] で返す。
    /// FIN を確認するテスト (FETCH 応答を最後まで書いて閉じたことの検証など) はこちらを使う。
    /// 終端種別を区別する必要が無い場合は [`Self::recv_uni_data_stream`] を使える。
    ///
    /// RESET_STREAM はエラーではなく [`RequestStreamEnd::Reset`] として返る。この場合、
    /// `RESET_STREAM` を受けるまでに読めたバイト列 (空のこともある) が第 1 要素になる。
    ///
    /// # Errors
    ///
    /// - 接続が終了している、または test peer の data stream acceptor が閉じている場合
    /// - 受信した stream の読み取りに失敗した場合 (RESET_STREAM 以外の transport エラー)
    ///
    /// Session の状態 (確立前など) や subscription の `stream_count` は、この読み出し API
    /// では検証しない。`stream_count` の不一致は PUBLISH_DONE を送る
    /// [`Self::send_publish_done`] の呼び出し時点で Session が検出する。
    pub async fn recv_uni_data_stream_end(&mut self) -> Result<(Vec<u8>, RequestStreamEnd)> {
        let mut stream = self
            .recv_acceptor
            .accept_recv_stream()
            .await?
            .ok_or_else(|| TransportError::Internal("data stream acceptor closed".into()))?;
        let mut buf = Vec::new();
        loop {
            match stream.receive_chunk().await? {
                crate::transport::RecvChunk::Data(data) => buf.extend_from_slice(&data),
                crate::transport::RecvChunk::End(end) => return Ok((buf, end)),
            }
        }
    }

    /// peer が受信した STOP_SENDING を待ち、指定したストリームのエラーコードを返す
    ///
    /// 接続単位で届く観測から対象ストリームのものを選ぶ。他のストリームに対する
    /// STOP_SENDING が先に届いても読み飛ばす。
    pub async fn recv_stop_sending(&mut self, stream_id: u64) -> u64 {
        loop {
            let observed = self
                .stop_sending_rx
                .recv()
                .await
                .expect("STOP_SENDING の観測が届くこと");
            if observed.stream_id == stream_id {
                return observed.error_code;
            }
        }
    }

    /// 自側の次の Request ID を採番する (server 役は奇数)
    pub fn next_request_id(&mut self) -> Result<u64> {
        Ok(self.session.next_local_request_id()?)
    }

    /// peer が SETUP で広告した MAX_FILTER_RANGES を返す
    pub fn peer_max_filter_ranges(&self) -> Option<u64> {
        self.session
            .peer_setup_options()
            .and_then(|options| options.max_filter_ranges())
    }

    /// サーバー側 session の状態
    #[cfg(test)]
    pub(crate) fn session_state(&self) -> SessionState {
        self.session.state()
    }

    /// 自側 control stream の先頭に書く完全なバイト列を送る
    ///
    /// 制御ストリームの先頭 varint は SETUP メッセージの Type (0x2F00) が stream type を兼ねる
    /// ため、SETUP を差し替えるテストは SETUP の Type から始まるバイト列
    /// (`shiguredo_moqt::stream::encode_control_stream_setup`) を作って渡す。Type を誤らせて
    /// `Session::recv_control_stream_type` の失敗を再現することもできる。
    ///
    /// 受け取った側は先頭の varint を stream type として peek するため、空のバイト列を送ると
    /// 先頭 varint を読む前に終端する (FIN は [`Self::finish_control_stream`] で送る)。
    #[cfg(test)]
    pub(crate) async fn send_control_stream_head(&mut self, head: Vec<u8>) -> Result<()> {
        let mut control_send = self.handle.open_send_stream().await?;
        if !head.is_empty() {
            control_send.send(head).await?;
        }
        self.control_send = Some(control_send);
        Ok(())
    }

    /// 自側 control stream の送信方向を FIN で終端する
    #[cfg(test)]
    pub(crate) async fn finish_control_stream(&mut self) -> Result<()> {
        let mut control_send = self
            .control_send
            .take()
            .ok_or_else(|| TransportError::Internal("control stream is not opened".into()))?;
        control_send.finish().await?;
        Ok(())
    }

    /// 自側の SETUP を指定した `SetupOptions` で送る
    ///
    /// ハーネスの session は `SetupOptions::new()` のままにする (server 役の SETUP に PATH を
    /// 渡すと `Session::new_server` が `INVALID_PATH` で拒否するため)。送る SETUP だけを
    /// 差し替えて、client の検証失敗を再現する。
    #[cfg(test)]
    pub(crate) async fn send_setup(&mut self, options: &SetupOptions) -> Result<()> {
        let setup = ControlMessage::Setup(Setup {
            options: options.clone(),
        });
        let head =
            shiguredo_moqt::stream::encode_control_stream_setup(&setup, MAX_CONTROL_MESSAGE_SIZE)?;
        self.send_control_stream_head(head).await
    }

    /// QMux 接続が閉じた理由を待つ
    ///
    /// QMux 経路以外では `None` を返す。QMux の接続終了は `Connection::closed` で観測でき、
    /// ピアが CONNECTION_CLOSE を受けた場合は `CloseReason::Peer`、下位トランスポートの
    /// 終了の場合は `CloseReason::PeerShutdown` などになる。
    #[cfg(test)]
    pub(crate) async fn wait_qmux_closed(&self) -> Option<shiguredo_qmux::event::CloseReason> {
        match &self.handle {
            StreamHandle::Qmux(handle) => Some(handle.closed().await),
            _ => None,
        }
    }

    /// peer が観測した client の終了コード (CONNECTION_CLOSE) を待つ
    ///
    /// example が終了コードを送らずに接続を切った場合と、上限時間までに届かなかった場合は
    /// `TransportError::Internal` を返す。
    pub async fn recv_close_code(&mut self) -> Result<u64> {
        let connection = match &self.handle {
            StreamHandle::Quic(connection) => connection,
            // WebTransport (h3 / h2) と QMux は接続の終了コードをこの API では観測しない
            _ => {
                return Err(TransportError::Internal(
                    "recv_close_code is only available for the QUIC transport".into(),
                ));
            }
        };
        let closed = tokio::time::timeout(CLOSE_CODE_TIMEOUT, connection.closed())
            .await
            .map_err(|_| TransportError::Internal("client did not send CONNECTION_CLOSE".into()))?;
        // 正常終了 (終了コード 0) はコード 0 として観測する
        match closed.as_ref().and_then(|reason| reason.application_code()) {
            Some(code) => Ok(code),
            None => Err(TransportError::Internal(format!(
                "client did not send an application CONNECTION_CLOSE: {closed:?}"
            ))),
        }
    }

    /// peer 側から transport を終了コード付きで閉じる
    ///
    /// client が peer 起点のセッション終了を観測する経路をテストするために使う。
    /// QUIC では `CONNECTION_CLOSE` (application error) になり、WT_CLOSE_SESSION の
    /// 理由に相当する値は送らない。
    pub async fn close(&mut self, code: u64) -> Result<()> {
        self.handle.close(code, "").await
    }
}

#[cfg(test)]
mod tests;
