//! tobi-quic でネイティブ QUIC 接続を確立する実装

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
#[cfg(any(test, feature = "test-support"))]
use tobi_quic::Server as TobiServer;
use tobi_quic::{Client, Connect, Connection as TobiConnection, IoConfig, NewPath, PathHandle};

use super::CloseReason;
#[cfg(any(test, feature = "test-support"))]
use super::ServerTls;
use super::tobi;
pub use super::tobi::RecvStream;
use super::{ALPN, QuicError, StopSendingReceiver};
use crate::error::{Result, TransportError};
use crate::multipath::MultipathOptions;

/// 接続を確立する前の接続
///
/// `split` でストリームを開くハンドルと、ストリームを受理するハンドルに分ける。
#[derive(Debug)]
pub struct Connected {
    /// tobi-quic の接続
    inner: TobiConnection,
    /// 接続の所有者がすべて drop されたときに接続を閉じるガード
    close_guard: Arc<CloseGuard>,
}

/// tobi-quic の接続を所有者の drop 時に閉じるガード
///
/// STOP_SENDING の観測タスクは接続ハンドルを保持するため、アプリ側のハンドルを drop
/// するだけでは driver が idle timeout まで残る。最後のガードが drop された時点で
/// close を送り、driver と観測タスクを終了させる。
#[derive(Debug)]
struct CloseGuard {
    connection: TobiConnection,
}

impl CloseGuard {
    fn new(connection: TobiConnection) -> Self {
        Self { connection }
    }
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Drop の中で close を待てないため、clone したハンドルを別タスクへ渡して
        // close の完了を待つ
        let connection = self.connection.clone();
        runtime.spawn(async move {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                connection.close(0, b"closed"),
            )
            .await;
        });
    }
}

impl Connected {
    /// 接続で受信した STOP_SENDING の観測を開始する
    ///
    /// サーバー側の接続は `accept` で観測タスクを起動していないため、テストで
    /// peer が受信した STOP_SENDING を確かめるときに使う。
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn spawn_stop_sending_observer(&self) -> StopSendingReceiver {
        tobi::spawn_connection_observer(&self.inner)
    }

    /// 接続を操作ハンドルとストリーム受理ハンドルに分割する
    pub(crate) fn split(self) -> (Connection, StreamAcceptor) {
        let Self { inner, close_guard } = self;
        let (handle, acceptor) = inner.split();
        (
            Connection {
                inner: handle,
                _close_guard: Arc::clone(&close_guard),
            },
            StreamAcceptor {
                inner: Arc::new(acceptor),
                _close_guard: close_guard,
            },
        )
    }

    /// 接続元のアドレスを返す
    pub async fn remote_addr(&self) -> std::result::Result<SocketAddr, QuicError> {
        self.inner.remote_addr().await.map_err(tobi::map_error)
    }

    /// 競争に負けた接続を閉じる
    ///
    /// 接続を保持する `CloseGuard` を drop して、close と driver の終了を促す。
    pub(crate) fn close(self) {
        drop(self);
    }
}

/// ストリームを開く側の接続ハンドル
#[derive(Debug, Clone)]
pub struct Connection {
    /// tobi-quic の接続ハンドル
    inner: TobiConnection,
    /// 接続の所有者がすべて drop されたときに接続を閉じるガード
    _close_guard: Arc<CloseGuard>,
}

impl Connection {
    /// 新しい単方向ストリームを開く
    pub(crate) async fn open_send_stream_wait(&self) -> std::result::Result<SendStream, QuicError> {
        let stream = self
            .inner
            .open_send_stream_wait()
            .await
            .map_err(tobi::map_error)?;
        Ok(SendStream { inner: stream })
    }

    /// 新しい双方向ストリームを開く
    pub(crate) async fn open_bidirectional_stream_wait(
        &self,
    ) -> std::result::Result<(SendStream, RecvStream), QuicError> {
        let stream = self
            .inner
            .open_bidirectional_stream_wait()
            .await
            .map_err(tobi::map_error)?;
        let (send, recv) = stream.split();
        Ok((SendStream { inner: send }, RecvStream::new(recv)))
    }

    /// datagram を送信する
    ///
    /// 送信キューの空きができるまで待つ。待たずに捨てると、再送されない datagram が
    /// 失われる。
    pub(crate) async fn send_datagram_wait(
        &self,
        data: Bytes,
    ) -> std::result::Result<(), QuicError> {
        self.inner
            .send_datagram_wait(data)
            .await
            .map_err(tobi::map_error)
    }

    /// 送信可能な最大 DATAGRAM ペイロードサイズを返す
    ///
    /// draft-ietf-webtrans-overview-14 §4.2: 「The application MUST be provided with the
    /// maximum datagram size that it can send.」tobi-quic はピアの
    /// `max_datagram_frame_size` と PMTU から求めた DATAGRAM ペイロード上限を返す。
    /// ピアが DATAGRAM を広告していない場合や接続が終了している場合は `None`。
    pub async fn max_datagram_size(&self) -> Option<usize> {
        self.inner.max_datagram_size().await
    }

    /// datagram を 1 つ受信する
    pub(crate) async fn receive_datagram(&self) -> std::result::Result<Bytes, QuicError> {
        self.inner.receive_datagram().await.map_err(tobi::map_error)
    }

    /// peer 起点のセッション終了コード (取得できた場合のみ)
    ///
    /// tobi-quic の接続ハンドルからは peer の application error code を同期的に取得できない。
    /// tobi-quic ではストリーム受信 / 受理 API のエラー (`QuicError::PeerClosed`) が
    /// コードを運ぶため、ここでは保持しない。
    pub(crate) fn peer_session_close(&self) -> Option<u64> {
        None
    }

    /// 接続が終了するまで待ち、終了理由を返す
    pub async fn closed(&self) -> Option<CloseReason> {
        self.inner.closed().await.map(|reason| match reason {
            tobi_quic::ConnectionError::Application { code, .. } => {
                CloseReason::Application { code }
            }
            tobi_quic::ConnectionError::Closed => CloseReason::Normal,
            other => CloseReason::Other(other.to_string()),
        })
    }
}

/// 接続をアプリケーションエラーで閉じる
pub(crate) async fn close_application(connection: &Connection, code: u64) -> Result<()> {
    tobi::close_application(&connection.inner, code).await?;
    Ok(())
}

/// 送信ストリーム
#[derive(Debug)]
pub struct SendStream {
    /// tobi-quic の送信ストリーム
    ///
    /// `tobi_quic::SendStream` は `Send + Sync` であり、`&SendStream` を async ブロック
    /// 越しに保持しても `tokio::spawn` できる。
    inner: tobi_quic::SendStream,
}

impl SendStream {
    /// 所有 `Bytes` を複製せずにすべて送信する
    pub(crate) async fn send_all_bytes(
        &mut self,
        data: Bytes,
    ) -> std::result::Result<(), QuicError> {
        self.inner
            .send_all_bytes(data)
            .await
            .map_err(tobi::map_error)
    }

    /// 送信方向を終了する (FIN)
    pub(crate) async fn finish(&mut self) -> std::result::Result<(), QuicError> {
        self.inner.finish().await.map_err(tobi::map_error)
    }

    /// 所有 `Bytes` のチャンク列を複製せずにすべて送信する
    ///
    /// チャンクを連結したバッファは作らず、`Bytes` の割り当てを共有したまま送る。
    pub(crate) async fn send_all_bytes_vectored(
        &mut self,
        chunks: &[Bytes],
    ) -> std::result::Result<(), QuicError> {
        self.inner
            .send_all_bytes_vectored(chunks)
            .await
            .map_err(tobi::map_error)
    }

    /// 送信方向を reset する (RESET_STREAM)
    pub(crate) async fn reset(&mut self, error_code: u64) -> std::result::Result<(), QuicError> {
        self.inner
            .reset_stream(error_code)
            .await
            .map_err(tobi::map_error)
    }

    /// ストリーム ID を返す
    pub(crate) fn id(&self) -> u64 {
        self.inner.id()
    }
}

/// ストリームを受理する側のハンドル
///
/// tobi-quic の `StreamAcceptor` は単方向と双方向の両方を受け付けられ、受理は `&self` を
/// 取る。単方向と双方向を別のタスクから同時に待つため `Arc` で共有する。
#[derive(Debug)]
pub struct StreamAcceptor {
    /// tobi-quic のストリーム受理
    inner: Arc<tobi_quic::StreamAcceptor>,
    /// 接続の所有者がすべて drop されたときに接続を閉じるガード
    _close_guard: Arc<CloseGuard>,
}

impl StreamAcceptor {
    /// ピア起動の単方向ストリームを 1 つ受理する
    pub(crate) async fn accept_receive_stream(&self) -> std::result::Result<RecvStream, QuicError> {
        let stream = self
            .inner
            .accept_receive_stream()
            .await
            .map_err(tobi::map_error)?;
        Ok(RecvStream::new(stream))
    }

    /// ピア起動の双方向ストリームを 1 つ受理する
    pub(crate) async fn accept_bidirectional_stream(
        &self,
    ) -> std::result::Result<(SendStream, RecvStream), QuicError> {
        let stream = self
            .inner
            .accept_bidirectional_stream()
            .await
            .map_err(tobi::map_error)?;
        let (send, recv) = stream.split();
        Ok((SendStream { inner: send }, RecvStream::new(recv)))
    }
}

/// 明示パスを開くときの再試行間隔の初期値
const EXPLICIT_PATH_OPEN_RETRY_INITIAL: Duration = Duration::from_millis(50);

/// 明示パスを開くときの再試行間隔の上限
const EXPLICIT_PATH_OPEN_RETRY_MAX: Duration = Duration::from_millis(500);

/// 明示パス 1 本を開くまで待つ時間の上限
///
/// パス起動のレート制限と同時検証数の上限は、時間経過や既存パスの検証完了で
/// 解消する。無期限に待たず、接続処理を失敗させられるようにする。
const EXPLICIT_PATH_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// 明示パスの開設を待って再試行すべきエラーかを返す
///
/// draft-ietf-quic-multipath-21 §7.2 (Security Considerations) はパスの起動間隔や
/// 同時検証数の制限を「検討してよい」と助言するだけであり、1 PTO 以上空ける制限と
/// 同時検証数の上限は tobi-quic 独自の制限である。tobi-quic はこの制限に違反する
/// 開設を拒否し、上限に達した場合は既存の検証が完了すれば開設できる。どちらも待てば
/// 解消するため、同じ要求を再試行する。
fn is_retryable_explicit_path_open_error(error: &tobi_quic::Error) -> bool {
    matches!(
        error,
        tobi_quic::Error::Protocol(message)
            if message.contains("path open rate limited")
                || message.contains("concurrent path validation limit reached")
    )
}

/// 明示パスを 1 本開く
///
/// パス起動のレート制限や同時検証数の上限で拒否された場合は、待って再試行する。
async fn open_explicit_path(
    connection: &TobiConnection,
    request: NewPath,
    local: SocketAddr,
) -> Result<PathHandle> {
    let started = tokio::time::Instant::now();
    let mut retry_interval = EXPLICIT_PATH_OPEN_RETRY_INITIAL;
    loop {
        match connection.open_path(request).await {
            Ok(path) => return Ok(path),
            Err(error) if is_retryable_explicit_path_open_error(&error) => {
                if started.elapsed() >= EXPLICIT_PATH_OPEN_TIMEOUT {
                    return Err(TransportError::Quic(format!(
                        "failed to open explicit multipath path {local}: {error} (gave up after {EXPLICIT_PATH_OPEN_TIMEOUT:?})"
                    )));
                }
                tracing::debug!(
                    local = %local,
                    %error,
                    ?retry_interval,
                    "explicit multipath path open was rate limited; retrying"
                );
                tokio::time::sleep(retry_interval).await;
                retry_interval = (retry_interval * 2).min(EXPLICIT_PATH_OPEN_RETRY_MAX);
            }
            Err(error) => {
                return Err(TransportError::Quic(format!(
                    "failed to open explicit multipath path {local}: {error}"
                )));
            }
        }
    }
}

/// QUIC クライアント接続を確立する
///
/// `cert_path` が指定された場合はその CA 証明書で検証し、`insecure` が true の場合は
/// 検証をスキップする (開発用)。どちらも指定されない場合は `rustls-platform-verifier` で
/// 検証する。
///
/// `multipath.mode` が [`MultipathMode::Off`](crate::multipath::MultipathMode::Off) 以外の
/// 場合は Multipath QUIC を広告し、パスの使用方針とネットワーク監視を設定する。
pub(crate) async fn connect(
    socket_addr: SocketAddr,
    server_name: &str,
    cert_path: Option<&str>,
    insecure: bool,
    multipath: &MultipathOptions,
) -> Result<(Connected, StopSendingReceiver)> {
    let tls = crate::tls::wrap_quic_client_tls_config(crate::tls::build_quic_client_config(
        cert_path, insecure, ALPN,
    )?)?;

    // qlog は QLOGDIR が設定されているときだけ有効にする (診断用)
    let qlog_factory = crate::quic::qlog::DirFactory::from_env();

    // 初期パスのローカルアドレスを明示した場合は、リモートと同じアドレスファミリで
    // なければソケットを作れない。OS に任せる場合と同じ扱いにするため、ここで
    // リモートに合わせた既定値へフォールバックする。
    let local_bind = multipath
        .local_bind
        .unwrap_or_else(|| crate::local_bind_addr(socket_addr));
    if local_bind.is_ipv4() != socket_addr.is_ipv4() {
        return Err(TransportError::InvalidState(
            "multipath local bind address family does not match the remote address".to_string(),
        ));
    }

    // Multipath を有効にする場合だけ、Path ID の上限と keep-alive を設定した
    // transport parameter を使う。パスの使い方とインターフェースのフィルタは
    // `with_multipath` の `MultipathConfig` が上書きする。
    let transport = if multipath.mode.is_enabled() {
        tobi::build_multipath_transport_config(multipath)
    } else {
        tobi::build_transport_config()
    };
    let scheduler = tobi::multipath_scheduler_config(multipath, transport.scheduler);
    let congestion_control = tobi::multipath_congestion_control(multipath);

    // ビルダーに保持した設定は `start()` で固定順に適用されるため、呼ぶ順序に
    // 依存しない
    let mut builder = Client::builder()
        .with_tls(tls)
        .with_io(IoConfig::new(local_bind))
        .with_transport(transport)
        .with_datagram(tobi::datagram_config())
        // tobi-quic の既定はコマンド駆動であり、アプリが API を呼んでいない間は受信と
        // タイマーを処理しない。そのままでは MOQT 層が受信待ちに入っている間に ACK や
        // 再送が止まるため、接続の生成時からバックグラウンド駆動を有効にする。
        .with_background_driver(true);
    if let Some(config) = tobi::build_multipath_config(multipath) {
        builder = builder.with_multipath(config);
    }
    if let Some(scheduler) = scheduler {
        builder = builder.with_scheduler(scheduler);
    }
    if let Some(congestion_control) = congestion_control {
        builder = builder.with_congestion_control(congestion_control);
    }
    if multipath.mode.is_enabled()
        && let Some(interval) = multipath.network_monitor_interval
    {
        builder = builder.with_network_monitor(interval);
    }
    let client = match qlog_factory {
        Some(factory) => builder.with_qlog_writer_factory(factory),
        None => builder,
    };
    let client = client
        .start()
        .map_err(|e| TransportError::Quic(format!("client start failed: {e}")))?;

    let connection = client
        .connect(Connect::new(socket_addr, server_name))
        .await
        .map_err(|e| TransportError::Quic(format!("connection failed: {e}")))?;

    // tobi-quic は「ALPN 未確定 (None)」と「ドライバータスク停止などで取得できない
    // (Err)」を区別して返す。取得できない場合は接続が使えない状態なので、
    // 交渉失敗として扱わず取得失敗として返す
    let selected = connection
        .application_protocol()
        .await
        .map_err(|e| TransportError::Quic(format!("failed to read the negotiated ALPN: {e}")))?;
    super::verify_alpn(selected.as_deref())?;
    let close_guard = Arc::new(CloseGuard::new(connection.clone()));

    if multipath.has_scheduler_overrides()
        || multipath.loss_detection.is_some()
        || !multipath.explicit_paths.is_empty()
    {
        // RFC 10069 Section 2.1: Multipath 専用の方針を明示したときは、単一パスへ
        // フォールバックしないようにピアの Multipath 広告も確かめる。
        let peer = connection
            .peer_transport_params()
            .await
            .ok_or(TransportError::ConnectionClosed)?;
        if peer.initial_max_path_id.is_none() {
            return Err(TransportError::Unsupported(
                "the peer did not negotiate Multipath QUIC required by the explicit transmission policy"
                    .to_string(),
            ));
        }
    }
    if let Some(scheduler) = scheduler
        && multipath.has_scheduler_overrides()
    {
        tracing::info!(
            data_scheduler = scheduler.data.name(),
            ack_path = scheduler.ack.name(),
            retransmission = scheduler.retx.name(),
            "Configured Multipath QUIC scheduling"
        );
    }
    if let Some(loss_detection) = multipath.loss_detection {
        tracing::info!(?loss_detection, "Configured Multipath QUIC loss detection");
    }
    if let Some(congestion_control) = multipath.congestion_control {
        tracing::info!(
            ?congestion_control,
            "Configured Multipath QUIC congestion control"
        );
    }

    tobi::spawn_packet_diagnostics(&connection);
    let stop_sending_rx = tobi::spawn_connection_observer(&connection);

    if multipath.mode.is_enabled() {
        // 待機パスを middlebox のタイムアウトで失わないよう、すべてのパスに
        // keep-alive を設定する (RFC 10069 Section 5.9)。間隔を指定しない場合は
        // transport parameter の max_idle_timeout から間隔を決める。
        connection
            .keep_alive(true)
            .await
            .map_err(|e| TransportError::Quic(format!("failed to enable keep-alive: {e}")))?;
        // パスの開設・検証・切り替えは診断ログに出す。MOQT 層はパスを意識しない
        tobi::spawn_path_observer(&connection);
    }

    // 自動選択に任せず、指定されたローカル / リモートアドレスでパスを開く。
    // 検証の完了は待たず、パスイベントと統計で状態を観測できるようにする。
    for explicit in &multipath.explicit_paths {
        let request = match explicit.remote {
            Some(remote) => NewPath::with_addrs(explicit.local, remote),
            None => NewPath::with_local_addr(explicit.local),
        };
        let path = open_explicit_path(&connection, request, explicit.local).await?;
        tracing::info!(
            path_id = path.id(),
            local = %explicit.local,
            remote = ?explicit.remote,
            "Opened explicit multipath path"
        );
    }
    if let Some(interval) = multipath.stats_interval {
        tobi::spawn_path_stats(&connection, interval);
    }

    tracing::info!("Connected to {socket_addr}");
    Ok((
        Connected {
            inner: connection,
            close_guard,
        },
        stop_sending_rx,
    ))
}

/// テスト用の QUIC サーバー
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct Server {
    /// tobi-quic のサーバー
    inner: TobiServer,
}

#[cfg(any(test, feature = "test-support"))]
impl Server {
    /// 待ち受けているアドレスを返す
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr()
    }

    /// クライアントの接続を 1 つ受理する
    pub(crate) async fn accept(&mut self) -> Result<Connected> {
        let connection = self.inner.accept().await.map_err(|e| {
            TransportError::Quic(format!("server failed to accept a connection: {e}"))
        })?;
        let close_guard = Arc::new(CloseGuard::new(connection.clone()));
        Ok(Connected {
            inner: connection,
            close_guard,
        })
    }
}

/// テスト用の QUIC サーバーを起動する
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn start_server(tls: ServerTls, bind_addr: SocketAddr) -> Result<Server> {
    start_server_with_multipath(tls, bind_addr, &MultipathOptions::default()).await
}

/// テスト用の QUIC サーバーを Multipath の設定付きで起動する
///
/// `multipath.mode` が `Off` 以外の場合は、クライアントから追加パスを受け付ける。
/// テストで Multipath のネゴシエーションと追加パスの検証を確かめるために使う。
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn start_server_with_multipath(
    tls: ServerTls,
    bind_addr: SocketAddr,
    multipath: &MultipathOptions,
) -> Result<Server> {
    let mut config = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| {
            TransportError::Internal(format!(
                "failed to configure the TLS protocol versions: {e}"
            ))
        })?
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(tls.cert_der)],
            rustls::pki_types::PrivateKeyDer::Pkcs8(tls.key_der.into()),
        )
        .map_err(|e| TransportError::Internal(format!("failed to set certificate: {e}")))?;
    config.alpn_protocols = tls.alpn;

    let transport = if multipath.mode.is_enabled() {
        tobi::build_multipath_transport_config(multipath)
    } else {
        tobi::build_transport_config()
    };
    // クライアントと同じ変換を使い、テスト用サーバーでも明示されたスケジューラーと
    // 輻輳制御を反映する。モードの既定もクライアントと揃う。
    let scheduler = tobi::multipath_scheduler_config(multipath, transport.scheduler);
    let congestion_control = tobi::multipath_congestion_control(multipath);
    let tls = crate::tls::wrap_quic_server_tls_config(Arc::new(config))?;
    let mut builder = TobiServer::builder()
        .with_tls(tls)
        .with_io(IoConfig::new(bind_addr))
        .with_transport(transport)
        .with_datagram(tobi::datagram_config())
        .with_background_driver(true);
    if let Some(config) = tobi::build_multipath_config(multipath) {
        builder = builder.with_multipath(config);
    }
    if let Some(scheduler) = scheduler {
        builder = builder.with_scheduler(scheduler);
    }
    if let Some(congestion_control) = congestion_control {
        builder = builder.with_congestion_control(congestion_control);
    }
    if multipath.mode.is_enabled()
        && let Some(interval) = multipath.network_monitor_interval
    {
        builder = builder.with_network_monitor(interval);
    }
    let server = builder
        .start()
        .map_err(|e| TransportError::Internal(format!("failed to start server: {e}")))?;
    Ok(Server { inner: server })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(windows))]
    use crate::multipath::MultipathMode;
    use crate::multipath::MultipathOptions;
    use std::time::Duration;
    #[cfg(not(windows))]
    use tobi_quic::{NewPath, PathState};

    /// テスト用のサーバー証明書を作る
    fn test_server_tls() -> ServerTls {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("自己署名証明書を生成できること");
        ServerTls {
            cert_der: certified.cert.der().to_vec(),
            key_der: certified.signing_key.serialize_der(),
            alpn: vec![ALPN.to_vec()],
        }
    }

    /// Multipath を有効にした接続を確立する
    async fn connect_multipath_pair(options: &MultipathOptions) -> (Connected, Connected) {
        let mut server = start_server_with_multipath(
            test_server_tls(),
            "127.0.0.1:0"
                .parse()
                .expect("ループバックアドレスのリテラルを解析できること"),
            options,
        )
        .await
        .expect("Multipath のサーバーを起動できること");
        let addr = server.local_addr();
        let (client, accepted) = tokio::join!(
            connect(addr, "localhost", None, true, options),
            server.accept(),
        );
        let (client, _stop_sending_rx) = client.expect("クライアントが接続できること");
        let accepted = accepted.expect("サーバーが接続を受理できること");
        (client, accepted)
    }

    /// Multipath を有効にすると Path ID の上限を広告し、追加パスが検証されること
    ///
    /// パスの使い方 (Handover / Aggregate) によらず、追加パスの検証とデータ転送が
    /// 成立することを確かめる。
    #[cfg(not(windows))]
    async fn assert_multipath_round_trip(options: MultipathOptions) {
        let (client, server) = connect_multipath_pair(&options).await;

        let params = client
            .inner
            .peer_transport_params()
            .await
            .expect("ハンドシェイクが完了していること");
        assert!(
            params.initial_max_path_id.is_some(),
            "Multipath を有効にしたサーバーが initial_max_path_id を広告すること"
        );

        // 別のループバックポートから追加パスを開く。サーバーは同じ接続で受理する
        let path = client
            .inner
            .open_path(NewPath::with_local_addr(
                "127.0.0.1:0"
                    .parse()
                    .expect("ループバックアドレスのリテラルを解析できること"),
            ))
            .await
            .expect("追加パスを開けること");

        // パスイベントは接続の観測タスクが消費するため、状態の遷移を paths() で待つ
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let paths = client.inner.paths().await;
            if paths
                .iter()
                .any(|snapshot| snapshot.handle == path && snapshot.state == PathState::Active)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "追加パスが検証されて Active になること"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // パスを追加した後もストリームでデータを送受信できること
        let mut send = client
            .inner
            .open_send_stream()
            .await
            .expect("単方向ストリームを開けること");
        send.send_all(b"multipath")
            .await
            .expect("追加パスを経由してデータを送れること");
        send.finish().await.expect("ストリームを FIN できること");

        let mut recv = server
            .inner
            .accept_receive_stream()
            .await
            .expect("サーバーが単方向ストリームを受理できること");
        let chunk = recv
            .receive_bytes(1024)
            .await
            .expect("Multipath 接続でデータを受信できること");
        assert_eq!(
            &chunk.data[..],
            b"multipath",
            "追加パスの検証後もデータが欠けずに届くこと"
        );
    }

    /// Handover モードで追加パスを検証し、データを送受信できること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_handover_validates_an_additional_path() {
        tokio::time::timeout(Duration::from_secs(10), async {
            assert_multipath_round_trip(MultipathOptions {
                mode: MultipathMode::Handover,
                initial_max_path_id: 4,
                keep_alive_interval: Some(Duration::from_secs(10)),
                ..MultipathOptions::default()
            })
            .await;
        })
        .await
        .expect("Handover の Multipath が制限時間内に完了すること");
    }

    /// Aggregate モードでも追加パスを検証し、データを送受信できること
    ///
    /// Aggregate モードでは複数パスへ振り分けるスケジューラーと BBR 系の輻輳制御を
    /// 使う。設定が接続の確立とデータ転送を壊さないことを確かめる。
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_aggregate_validates_an_additional_path() {
        tokio::time::timeout(Duration::from_secs(10), async {
            assert_multipath_round_trip(MultipathOptions {
                mode: MultipathMode::Aggregate,
                initial_max_path_id: 4,
                keep_alive_interval: Some(Duration::from_secs(10)),
                ..MultipathOptions::default()
            })
            .await;
        })
        .await
        .expect("Aggregate の Multipath が制限時間内に完了すること");
    }

    /// 明示指定した追加パスが接続時に開設され、検証されること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_explicit_path_is_opened() {
        use crate::multipath::ExplicitPath;

        tokio::time::timeout(Duration::from_secs(10), async {
            let options = MultipathOptions {
                mode: MultipathMode::Aggregate,
                local_bind: Some(
                    "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                ),
                explicit_paths: vec![ExplicitPath {
                    local: "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                    remote: None,
                }],
                ..MultipathOptions::default()
            };
            let (client, _server) = connect_multipath_pair(&options).await;

            // 明示パスは接続時に開設される。検証は非同期なので、Active になるまで待つ
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let paths = client.inner.paths().await;
                if paths.len() >= 2
                    && paths.iter().any(|snapshot| {
                        snapshot.handle.id() != 0 && snapshot.state == PathState::Active
                    })
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "明示指定した追加パスが検証されて Active になること"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("明示パスの開設が制限時間内に完了すること");
    }

    /// 複数の明示パスがレート制限を越えて開設され、検証されること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_multiple_explicit_paths_are_opened() {
        use crate::multipath::ExplicitPath;

        tokio::time::timeout(Duration::from_secs(15), async {
            let explicit_paths: Vec<ExplicitPath> = (0..3)
                .map(|_| ExplicitPath {
                    local: "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                    remote: None,
                })
                .collect();
            let options = MultipathOptions {
                mode: MultipathMode::Aggregate,
                local_bind: Some(
                    "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                ),
                explicit_paths,
                ..MultipathOptions::default()
            };
            let (client, _server) = connect_multipath_pair(&options).await;

            // 明示パスは接続時に順番に開設される。レート制限を越えて 3 本とも
            // 検証されることを確かめる。
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let paths = client.inner.paths().await;
                let active_additional = paths
                    .iter()
                    .filter(|snapshot| {
                        snapshot.handle.id() != 0 && snapshot.state == PathState::Active
                    })
                    .count();
                if active_additional >= 3 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "明示指定した 3 本の追加パスが検証されて Active になること"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("複数の明示パスの開設が制限時間内に完了すること");
    }

    /// 同時検証数の上限に達しても、枠が空けば次の明示パスを開設できること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_explicit_paths_wait_for_validation_slots() {
        use crate::multipath::ExplicitPath;

        tokio::time::timeout(Duration::from_secs(15), async {
            let explicit_paths: Vec<ExplicitPath> = (0..2)
                .map(|_| ExplicitPath {
                    local: "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                    remote: None,
                })
                .collect();
            let options = MultipathOptions {
                mode: MultipathMode::Aggregate,
                local_bind: Some(
                    "127.0.0.1:0"
                        .parse()
                        .expect("ループバックアドレスのリテラルを解析できること"),
                ),
                max_concurrent_validations: 1,
                explicit_paths,
                ..MultipathOptions::default()
            };
            let (client, _server) = connect_multipath_pair(&options).await;

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let paths = client.inner.paths().await;
                let active_additional = paths
                    .iter()
                    .filter(|snapshot| {
                        snapshot.handle.id() != 0 && snapshot.state == PathState::Active
                    })
                    .count();
                if active_additional >= 2 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "同時検証数を 1 にしても 2 本の明示パスが検証されて Active になること"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("同時検証数の上限を待つ明示パスの開設が制限時間内に完了すること");
    }

    /// 送信と ACK と再送と輻輳制御の方針を指定しても、実 QUIC 接続で追加パスとデータ転送が成立すること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_overrides_allow_additional_path() {
        use crate::multipath::{
            AckPathPolicy, CongestionControl, DataScheduler, RetransmissionPolicy,
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            assert_multipath_round_trip(MultipathOptions {
                mode: MultipathMode::Aggregate,
                max_concurrent_validations: 2,
                data_scheduler: Some(DataScheduler::Redundant { max_paths: 2 }),
                ack_path: Some(AckPathPolicy::Sticky),
                retransmission: Some(RetransmissionPolicy::EarliestRecoveryPath),
                congestion_control: Some(CongestionControl::BbrV3),
                ..MultipathOptions::default()
            }),
        )
        .await
        .expect("方針を指定した Multipath 接続の転送が制限時間内に完了すること");
    }

    /// Handover と Backup でもクライアントとサーバーにスケジューラーの上書きを適用して通信できること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_non_aggregate_overrides_allow_additional_path() {
        use crate::multipath::{
            AckPathPolicy, CongestionControl, DataScheduler, RetransmissionPolicy,
        };

        for mode in [MultipathMode::Handover, MultipathMode::Backup] {
            tokio::time::timeout(
                Duration::from_secs(10),
                assert_multipath_round_trip(MultipathOptions {
                    mode,
                    data_scheduler: Some(DataScheduler::RoundRobin),
                    ack_path: Some(AckPathPolicy::Sticky),
                    retransmission: Some(RetransmissionPolicy::SelectiveDuplicate),
                    congestion_control: Some(CongestionControl::BbrV2),
                    ..MultipathOptions::default()
                }),
            )
            .await
            .expect("非 Aggregate で上書きした Multipath 接続の転送が制限時間内に完了すること");
        }
    }

    /// ピアが Multipath を広告しない接続は、方針を明示した場合に限り拒否すること
    #[cfg(not(windows))]
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_overrides_require_peer_negotiation() {
        use crate::multipath::{AckPathPolicy, LossDetection, RetransmissionPolicy};

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server = start_server(test_server_tls(), SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .expect("Multipath を無効にしたサーバーを起動できること");
            let addr = server.local_addr();
            let defaults = MultipathOptions {
                mode: MultipathMode::Aggregate,
                ..MultipathOptions::default()
            };
            // モードだけを指定した接続は、従来どおり単一パスにフォールバックできる。
            let (client, accepted) = tokio::join!(
                connect(addr, "localhost", None, true, &defaults),
                server.accept(),
            );
            let (client, _stop_sending) = client.expect("従来の接続は確立できること");
            let _accepted = accepted.expect("従来の接続を受理できること");
            client.close();

            // 再送ポリシー、ACK 返送パス、損失検出の単独指定でも、Multipath を広告しない
            // ピアは拒否する。
            for options in [
                MultipathOptions {
                    retransmission: Some(RetransmissionPolicy::CrossPathImmediate),
                    ..defaults.clone()
                },
                MultipathOptions {
                    ack_path: Some(AckPathPolicy::SamePath),
                    ..defaults.clone()
                },
                MultipathOptions {
                    loss_detection: Some(LossDetection::Rfc9002),
                    ..defaults
                },
            ] {
                let (client, _accepted) = tokio::join!(
                    connect(addr, "localhost", None, true, &options),
                    server.accept(),
                );
                let error = client.expect_err("方針の指定時は単一パス接続を拒否すること");
                assert!(
                    matches!(error, TransportError::Unsupported(ref message)
                        if message.contains("did not negotiate Multipath QUIC")),
                    "Multipath のネゴシエーションが必要であることを示すこと: {error}"
                );
            }
        })
        .await
        .expect("接続の可否が制限時間内に判明すること");
    }

    /// Multipath を無効にすると Path ID の上限を広告しないこと
    #[tokio::test(flavor = "multi_thread")]
    async fn multipath_off_does_not_advertise_path_ids() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let options = MultipathOptions::default();
            let (client, _server) = connect_multipath_pair(&options).await;
            let params = client
                .inner
                .peer_transport_params()
                .await
                .expect("ハンドシェイクが完了していること");
            assert!(
                params.initial_max_path_id.is_none(),
                "Multipath を無効にした接続では initial_max_path_id を広告しないこと"
            );
        })
        .await
        .expect("Multipath を無効にした接続が制限時間内に確立すること");
    }

    /// 実 QUIC 接続で DATAGRAM ペイロード上限を取得でき、上限ちょうどまで送れること
    ///
    /// draft-ietf-webtrans-overview-14 §4.2 はアプリに送信可能な最大 datagram サイズを
    /// 提供することを MUST とする。tobi-quic の `max_datagram_size` はピアの
    /// `max_datagram_frame_size` と PMTU から求めた DATAGRAM ペイロード上限を返す。
    #[tokio::test(flavor = "multi_thread")]
    async fn max_datagram_size_is_available_over_loopback() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server = start_server(test_server_tls(), SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .expect("QUIC サーバーを起動できること");
            let addr = server.local_addr();
            let options = MultipathOptions::default();
            let (client, accepted) = tokio::join!(
                connect(addr, "localhost", None, true, &options),
                server.accept(),
            );
            let (client, _stop_sending_rx) = client.expect("クライアントが接続できること");
            let accepted = accepted.expect("サーバーが接続を受理できること");
            let (client_handle, _client_acceptor) = client.split();
            let (server_handle, _server_acceptor) = accepted.split();

            let max = client_handle
                .max_datagram_size()
                .await
                .expect("DATAGRAM のペイロード上限を取得できること");
            assert!(max > 0, "上限が正の値であること: {max}");

            // 上限ちょうどの datagram は送信でき、受信側で同じ長さで観測できる
            client_handle
                .send_datagram_wait(Bytes::from(vec![0x5a; max]))
                .await
                .expect("上限ちょうどの datagram を送れること");
            let received =
                tokio::time::timeout(Duration::from_secs(5), server_handle.receive_datagram())
                    .await
                    .expect("datagram が届くこと")
                    .expect("datagram を受信できること");
            assert_eq!(
                received.len(),
                max,
                "上限ちょうどの payload が欠けずに届くこと"
            );

            // ピアの max_datagram_frame_size (既定 65535) を超える大きさは、PMTU の
            // 変化に関係なく送信 API が拒否する
            let error = client_handle
                .send_datagram_wait(Bytes::from(vec![0x5a; 65536]))
                .await
                .expect_err("ピアの上限を超える datagram は拒否されること");
            assert!(
                matches!(error, QuicError::Other(_)),
                "上限を超える datagram の送信エラーが Other として返ること: {error:?}"
            );
        })
        .await
        .expect("DATAGRAM 上限のループバックテストが制限時間内に完了すること");
    }
}
