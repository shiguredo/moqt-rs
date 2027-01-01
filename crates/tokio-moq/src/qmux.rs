//! QMux (draft-ietf-quic-qmux-02) 経由の接続確立
//!
//! 順序保証された 1 本の双方向バイトストリーム (TLS over TCP) の上で、QMux が提供する
//! QUIC version 1 互換のストリームと DATAGRAM を使う。QMux 自体は暗号化も ALPN の
//! ネゴシエーションも行わないため、両方をこのモジュールが張る。
//!
//! QMux 固有の処理 (TCP + TLS の接続、[`Config`] の組み立て、accept を流すタスク、
//! STOP_SENDING の詰め替え、ピアの `max_datagram_frame_size` の確認) はここに閉じ込め、
//! `transport.rs` の enum と `moqt_client.rs` からは腕で参照する。qmux-rs の API が
//! 変わったときに追随する範囲を局所にするためである。
//!
//! 経路の位置づけ: draft-ietf-moq-transport-23 §6.2 は「TCP など他のトランスポート上で
//! 直接動かす方法は定義しない」と明記しており、QMux 上の MOQT を扱うのは
//! `refs/moq/draft-nandakumar-moq-qmux-moqt-00.txt` (individual draft) である。同 draft は
//! MOQT draft-16 を前提としており、control stream を QMux の双方向 stream 0 とする点
//! (Section 4.2) は draft-ietf-moq-transport-23 §6.4.1 (control stream は単方向ストリーム)
//! と矛盾する。本実装は QMux が QUIC version 1 のストリームを多重化する性質に従い、
//! ストリームを 1 対 1 に対応させる (individual draft Section 4.2 は採らない)。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration as StdDuration;

use shiguredo_qmux::codec::role::Role;
use shiguredo_qmux::codec::time::Duration;
use shiguredo_qmux::config::Config;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;

use crate::error::{Result, TransportError};
use crate::quic::{StopSendingObserved, StopSendingReceiver};
use crate::transport::{RecvStream, SendStream};

/// TLS の ALPN に載せる識別子
///
/// QMux 上の MOQT は native QUIC と同じ識別子を使い、新しい ALPN を定義しない
/// (`refs/moq/draft-nandakumar-moq-qmux-moqt-00.txt` Section 3.2。下位トランスポートは
/// ALPN ではなく接続そのもので区別する)。
///
/// 一方 draft-ietf-quic-qmux-02 Section 8.1 は「QMux へのマッピングの識別子は同一
/// プロトコルの QUIC マッピングと異なるものでなければならない (SVCB との互換のため)」と
/// MUST で定めるため、この選択は同節から外れる。MOQT 側に QMux 用の登録が無く
/// (draft-ietf-moq-transport-23 §16 の ALPN registry は未整備)、SVCB 互換レコードを
/// 定義する draft も未整備である (同 §6.1.2 の TODO) ことから interop を優先する。
/// 両 draft が決着したら見直すこと。
const ALPN: &[u8] = crate::MOQT_PROTOCOL.as_bytes();

/// 受信ストリームの読み出しに使うバッファ長
///
/// shiguredo_tokio_qmux の `RecvStream::read` は呼び出し側のバッファへ書くため、読み出しごとの確保と
/// ゼロ埋めを避けてストリームごとに 1 本持つ。収まらない Object は呼び出し側が繰り返し読む。
/// QUIC 直接接続の per-stream の受信窓 (16 MiB) より十分小さいため、多数のストリームを
/// 同時に保持しても `Arc` + 1 本のバッファで収まる。
pub(crate) const READ_BUFFER_SIZE: usize = 64 * 1024;

/// QMux 接続で広告する `max_datagram_frame_size`
///
/// 1 Record の上限 (`max_record_size`) の既定に合わせる。qmux-rs の
/// `Connection::send_datagram` は DATAGRAM フレーム全体 (Type 1 バイト + Length + payload) を
/// ピアの `max_datagram_frame_size` と `max_record_size` の両方と比較するため、Record の
/// 既定と同じ値にすると既定の Record に収まる DATAGRAM を受け入れられる。
/// moq-pub の `--datagram-max-size` の既定 1160 の OBJECT_DATAGRAM はフレーム全体で
/// 1163 バイトになるため、これも満たす。
const MAX_DATAGRAM_FRAME_SIZE: u64 = shiguredo_qmux::record::DEFAULT_MAX_RECORD_SIZE;

/// ピアの QX_TRANSPORT_PARAMETERS を待つ上限
///
/// QMux の TLS + ALPN が成功しても、ピアが QMux のトランスポートパラメータを送らない
/// 場合は QMux の接続として扱わない。TCP / TLS のハンドシェイクは完了しているため、
/// パラメータは通常ただちに届く。1 秒待っても届かない場合は別の候補へ進める。
const PEER_TRANSPORT_PARAMETERS_TIMEOUT: StdDuration = StdDuration::from_secs(1);

/// ピアの QX_TRANSPORT_PARAMETERS を確認する間隔
const PEER_TRANSPORT_PARAMETERS_POLL_INTERVAL: StdDuration = StdDuration::from_millis(10);

/// QMux 接続のハンドル
///
/// `transport.rs` の `StreamHandle::Qmux` が持つ。破棄された受信 DATAGRAM の通知を
/// 1 度だけログへ出すための記録をあわせて持つ (QMux は速やかに配送できない DATAGRAM の
/// 破棄を許すため、取りこぼしを追えるようにする)。
#[derive(Debug)]
pub struct QmuxHandle {
    /// ストリームの open / DATAGRAM の送信 / 接続の close に使う
    connection: Arc<shiguredo_tokio_qmux::Connection>,
    /// 最後にログへ出した破棄数
    logged_dropped_datagrams: AtomicU64,
    /// ハンドルがすべて drop されたときに接続を閉じるガード
    _close_guard: QmuxCloseGuard,
}

/// QMux 接続を所有者の drop 時に閉じるガード
///
/// QMux の受理タスクは接続の `Arc` を保持するため、ハンドルを drop するだけでは
/// ドライバが idle timeout まで残ることがある。最後のハンドルが drop された時点で
/// close フレームを送り、ドライバと受理タスクを終了させる。
#[derive(Debug)]
struct QmuxCloseGuard {
    connection: Arc<shiguredo_tokio_qmux::Connection>,
}

impl Drop for QmuxCloseGuard {
    fn drop(&mut self) {
        let _ = self.connection.close(0, "closed");
    }
}

impl QmuxHandle {
    /// 接続を返す
    pub(crate) fn connection(&self) -> &shiguredo_tokio_qmux::Connection {
        &self.connection
    }

    /// 送信可能な最大 datagram サイズ (MOQT メッセージ全体の長さ) を返す
    ///
    /// draft-ietf-webtrans-overview-14 §4.2: 「The application MUST be provided with the
    /// maximum datagram size that it can send.」ピアが DATAGRAM を広告していない場合
    /// (`None` または `Some(0)`) は `None` を返す。
    pub(crate) fn max_datagram_size(&self) -> Option<usize> {
        let peer = self.connection().peer_transport_parameters()?;
        max_datagram_payload(&peer)
    }

    /// 接続が閉じるまで待ち、閉じた理由を返す
    ///
    /// 自側の close、ピアの CONNECTION_CLOSE、下位トランスポートの終了のいずれでも解決する。
    /// close の後にドライバと受理タスクが終了したことを確かめるために使う。
    ///
    /// `peer_harness` の `TestPeer::wait_qmux_closed` とこのモジュールのテストが使う。
    /// どちらも `cfg(test)` のビルドでだけ現れるため、テストビルドに限定する。
    #[cfg(test)]
    pub(crate) async fn closed(&self) -> shiguredo_qmux::event::CloseReason {
        self.connection.closed().await
    }

    /// 破棄された受信 DATAGRAM が増えていればログへ出す
    pub(crate) fn log_dropped_datagrams(&self) {
        let dropped = self.connection.dropped_datagrams();
        let previous = self
            .logged_dropped_datagrams
            .swap(dropped, Ordering::Relaxed);
        if dropped > previous {
            tracing::warn!(
                "Dropped {} received QMux datagram(s) (total {dropped}): the receive buffer overflowed",
                dropped - previous
            );
        }
    }
}

/// 接続確立済みの QMux 接続と、そこから生まれる受け入れ口
///
/// `connect` が作り、`MoqtClient::establish_qmux` が制御ストリームを分類してから
/// 残りを `StreamAcceptor` / `BidiStreamAcceptor` へ渡す。
pub struct QmuxSession {
    /// ストリームの open と DATAGRAM、close に使うハンドル
    pub(crate) handle: Arc<QmuxHandle>,
    /// peer 起動の単方向ストリーム (制御ストリームとデータストリームを含む)
    pub(crate) uni_rx: mpsc::UnboundedReceiver<RecvStream>,
    /// peer 起動の双方向ストリーム
    pub(crate) bi_rx: mpsc::UnboundedReceiver<(SendStream, RecvStream)>,
    /// peer の STOP_SENDING の観測
    pub(crate) stop_sending_rx: StopSendingReceiver,
}

impl QmuxSession {
    /// 競争に負けたセッションを破棄する
    ///
    /// `QmuxHandle` の `QmuxCloseGuard` が接続を閉じるため、セッションを drop するだけで
    /// close フレームが送られ、ドライバと受理タスクが終了する。
    pub(crate) fn discard(self) {
        // `QmuxHandle` の `_close_guard` が接続を閉じる
        drop(self);
    }
}

/// QMux 接続を確立する
///
/// 名前解決とアドレスのフォールバックは [`crate::connect`] の Happy Eyeballs v3 の競争が
/// 済ませており、ここは解決済みの 1 つのアドレスへ TCP を張るところから始める。
/// TLS の検証方法は [`crate::tls::build_client_config`] と共有する。
///
/// - `insecure` が true: 証明書検証をスキップする (開発用)
/// - `cert` が指定されている: その CA 証明書で検証する
/// - どちらも指定されていない: `rustls-platform-verifier` で検証する
///
/// # Errors
///
/// TCP 接続、TLS 設定の構築、TLS ハンドシェイク、QMux のトランスポートパラメータ検証の
/// いずれかに失敗した場合は [`TransportError`] を返す。
pub(crate) async fn connect(
    socket_addr: SocketAddr,
    server_name: &str,
    cert: Option<&str>,
    insecure: bool,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<QmuxSession> {
    let connection = connect_connection(socket_addr, server_name, cert, insecure).await?;
    let session = split_connection(Arc::clone(&connection), task_monitor);
    wait_for_peer_transport_parameters(&connection).await?;
    Ok(session)
}

/// テスト用に、ピアのトランスポートパラメータを待たずに QMux 接続を作る
///
/// ピアが QMux を話さない場合のドライバ終了を確認するテストで使う。通常の接続経路では
/// `connect` を使い、この関数は使わない。
#[cfg(test)]
pub(crate) async fn connect_without_peer_parameters(
    socket_addr: SocketAddr,
    server_name: &str,
    cert: Option<&str>,
    insecure: bool,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> Result<QmuxSession> {
    let connection = connect_connection(socket_addr, server_name, cert, insecure).await?;
    Ok(split_connection(connection, task_monitor))
}

/// TCP + TLS + QMux の接続を作る
///
/// ドライバの起動とピアのトランスポートパラメータの待機は呼び出し側で行う。
async fn connect_connection(
    socket_addr: SocketAddr,
    server_name: &str,
    cert: Option<&str>,
    insecure: bool,
) -> Result<Arc<shiguredo_tokio_qmux::Connection>> {
    // TCP。QMux は 1 本のバイトストリームを多重化するため、Nagle による遅延が全ストリームに
    // 乗る。音声の datagram を 20 ms ごとに送るため無効化する。
    //
    // shiguredo_tokio_qmux は接続確立前の I/O エラーを表す variant を持たない (接続後の I/O エラーは
    // 下位トランスポートの閉塞として `Connection::closed` の `CloseReason::TransportClosed`
    // で通知する)。接続確立前の失敗は他経路と同じ `TransportError::Transport` に写す。
    let tcp = TcpStream::connect(socket_addr)
        .await
        .map_err(TransportError::transport)?;
    tcp.set_nodelay(true).map_err(TransportError::transport)?;

    // TLS。CA 証明書の読み込みと検証の有無は WebTransport over HTTP/2 経路と同じ扱いにする。
    // 検証をスキップする場合は CA 証明書を使わないため、読み込みもしない。
    let ca_cert_pem = if insecure {
        None
    } else {
        match cert {
            Some(path) => {
                Some(crate::tls::read_ca_cert_pem(path).map_err(TransportError::Internal)?)
            }
            None => None,
        }
    };
    let tls_config = crate::tls::build_client_config(ca_cert_pem.as_deref(), insecure, ALPN)?;
    let server_name = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|e| TransportError::Internal(format!("invalid server name: {e}")))?;
    let tls = TlsConnector::from(tls_config)
        .connect(server_name, tcp)
        .await
        .map_err(TransportError::transport)?;

    // draft-ietf-quic-qmux-02 Section 8.1 は QMux の client に「ALPN 交渉に失敗した場合は
    // ハンドシェイクを中断する」ことを MUST で求める。rustls が ALPN 未交渉でハンドシェイクを
    // 失敗させるのは QUIC のときだけであり、TCP + TLS では成功してしまうため、ここで確認する。
    // ハンドシェイクは完了しているため alert は送れず、接続を閉じるだけになる
    if tls.get_ref().1.alpn_protocol() != Some(ALPN) {
        return Err(TransportError::Internal(format!(
            "the server did not negotiate the MOQT ALPN ({}); it is not a QMux peer",
            crate::MOQT_PROTOCOL
        )));
    }

    // QMux。`Connection::new` は送信できない設定の場合にエラーを返す。
    Ok(Arc::new(shiguredo_tokio_qmux::Connection::new(
        Role::Client,
        tls,
        build_config(),
    )?))
}

/// ピアの QX_TRANSPORT_PARAMETERS が届くまで待つ
///
/// qmux-rs の公開 API には待機用の関数が無いため、`peer_transport_parameters` を短い間隔で
/// 確認する。届かない場合は再試行可能なトランスポートエラーを返す。
async fn wait_for_peer_transport_parameters(
    connection: &shiguredo_tokio_qmux::Connection,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + PEER_TRANSPORT_PARAMETERS_TIMEOUT;
    loop {
        if connection.peer_transport_parameters().is_some() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TransportError::transport(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the QMux peer did not send QX_TRANSPORT_PARAMETERS",
            )));
        }
        tokio::time::sleep(PEER_TRANSPORT_PARAMETERS_POLL_INTERVAL).await;
    }
}

/// 確立済みの QMux 接続から、MOQT 層が使う資源を組み立てる
///
/// accept 系と STOP_SENDING の待ちは `&self` を取るため、接続を共有した別タスクで待ち、
/// 結果をチャネルへ流す。client は `connect` から呼び、テストの peer は接続を作った側から
/// 呼ぶ (client / server で扱いは同じ)。
pub(crate) fn split_connection(
    connection: Arc<shiguredo_tokio_qmux::Connection>,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> QmuxSession {
    // 受理チャネルは上限を設けない。shiguredo_tokio_qmux の受理チャネルは容量 16 だが、あふれた
    // ストリームはドライバが保持し、空きができ次第配送する (失われない)。ここで上限を
    // 設けると受理タスクが channel の空き待ちで止まり、制御ストリームや data stream の
    // 引き取りが遅れるため、上限なしで即座に流す。受信量は QMux のフロー制御で抑えられる。
    let (uni_tx, uni_rx) = mpsc::unbounded_channel();
    let (bi_tx, bi_rx) = mpsc::unbounded_channel();
    let (stop_sending_tx, stop_sending_rx) = mpsc::unbounded_channel();
    spawn_accept_unidirectional(Arc::clone(&connection), uni_tx, task_monitor);
    spawn_accept_bidirectional(Arc::clone(&connection), bi_tx, task_monitor);
    spawn_stop_sending(Arc::clone(&connection), stop_sending_tx, task_monitor);

    let handle = Arc::new(QmuxHandle {
        connection: Arc::clone(&connection),
        logged_dropped_datagrams: AtomicU64::new(0),
        _close_guard: QmuxCloseGuard { connection },
    });
    QmuxSession {
        handle,
        uni_rx,
        bi_rx,
        stop_sending_rx,
    }
}

/// テスト用に QMux 接続を組み立てる (server 役)
///
/// テストの peer は client と同じ設定を使う。ストリーム ID の parity は `Role` で決まるため、
/// server 役は [`Role::Server`] を渡す。設定を共有するためここに置く。
///
/// `peer_harness` の `QmuxTestPeerServer` が使う。`QmuxTestPeerServer` は `cfg(test)` の
/// ビルドにだけ現れるため、テストビルドに限定する。
#[cfg(test)]
pub(crate) fn build_server_connection<T>(
    io: T,
) -> shiguredo_tokio_qmux::Result<Arc<shiguredo_tokio_qmux::Connection>>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    Ok(Arc::new(shiguredo_tokio_qmux::Connection::new(
        Role::Server,
        io,
        build_config(),
    )?))
}

/// QMux 接続の設定を組み立てる
///
/// `Config::default()` はフロー制御のクレジットがすべて 0 で DATAGRAM も無効なため、
/// ストリームと DATAGRAM を使うには明示する。同時実行数と窓の値は QUIC 直接接続の
/// `quic::build_limits` に相当する量を写す (moq-sub は同時に多数の subgroup ストリームを
/// 受けるため、QMux の既定である 0 では足りない)。
///
/// `refs/moq/draft-nandakumar-moq-qmux-moqt-00.txt` Section 3.3 の推奨値 (接続 1 MiB、
/// per-stream 256 KiB、stream 数 100) は moq-sub の要求に対して小さく、そのままは使わない。
/// `max_idle_timeout` だけは同節の推奨値 (30000 ms) を使う。
fn build_config() -> Config {
    Config {
        max_idle_timeout: Duration::from_secs(30),
        initial_max_data: 64 * 1024 * 1024,
        initial_max_stream_data_bidi_local: 16 * 1024 * 1024,
        initial_max_stream_data_bidi_remote: 16 * 1024 * 1024,
        initial_max_stream_data_uni: 16 * 1024 * 1024,
        initial_max_streams_bidi: 1_000,
        initial_max_streams_uni: 10_000,
        max_datagram_frame_size: Some(MAX_DATAGRAM_FRAME_SIZE),
        // max_record_size は既定値 (16382) のまま使う
        ..Config::default()
    }
}

/// peer 起動の単方向ストリームを受理して receiver へ流すタスクを起動する
///
/// accept の待機は接続を共有して別タスクで行う。shiguredo_tokio_qmux は受理待ちのストリームを
/// ドライバ内に保持するため、引き取りが遅れてもストリームは失われない。
fn spawn_accept_unidirectional(
    connection: Arc<shiguredo_tokio_qmux::Connection>,
    tx: mpsc::UnboundedSender<RecvStream>,
    task_monitor: &tokio_metrics::TaskMonitor,
) {
    let monitor = task_monitor.clone();
    tokio::spawn(monitor.instrument(async move {
        loop {
            let accepted = tokio::select! {
                biased;
                // アプリがアクセプターを drop したら止める。タスクが接続を握り続けると、
                // close されないままアプリが終了した場合にドライバが動き続ける
                // (shiguredo_tokio_qmux のドライバは close 後は linger の上限つきで終了する)
                _ = tx.closed() => break,
                // 自側 / ピアの close を観測したら止める
                _ = connection.closed() => break,
                accepted = connection.accept_unidirectional() => accepted,
            };
            match accepted {
                Ok(Some(stream)) => {
                    // 受け手が居なくなった (アプリの終了) ら止める
                    if tx.send(RecvStream::new_qmux(stream)).is_err() {
                        break;
                    }
                }
                // 接続が閉じた (channel が閉じるため、待ち手は ConnectionClosed を得る)
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("Failed to accept a QMux unidirectional stream: {e}");
                    break;
                }
            }
        }
    }));
}

/// peer 起動の双方向ストリームを受理して receiver へ流すタスクを起動する
fn spawn_accept_bidirectional(
    connection: Arc<shiguredo_tokio_qmux::Connection>,
    tx: mpsc::UnboundedSender<(SendStream, RecvStream)>,
    task_monitor: &tokio_metrics::TaskMonitor,
) {
    let monitor = task_monitor.clone();
    tokio::spawn(monitor.instrument(async move {
        loop {
            let accepted = tokio::select! {
                biased;
                // アプリがアクセプターを drop したら止める (accept のタスクと同じ理由)
                _ = tx.closed() => break,
                _ = connection.closed() => break,
                accepted = connection.accept_bidirectional() => accepted,
            };
            match accepted {
                Ok(Some((send, recv))) => {
                    let stream = (SendStream::Qmux(send), RecvStream::new_qmux(recv));
                    if tx.send(stream).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("Failed to accept a QMux bidirectional stream: {e}");
                    break;
                }
            }
        }
    }));
}

/// ピアの STOP_SENDING を接続単位で観測し、QUIC 経路と同じチャネルへ流すタスクを起動する
///
/// `SendStream::stopped` は送信と同時に await できない (同じストリームの可変借用が
/// 重なる) ため、接続単位の `Connection::recv_stop_sending` を使う。
/// `crate::quic::StopSendingObserved` へ詰め替えることで、`MoqtClient::handle_stop_sending`
/// が QUIC 経路と同じ処理を行う。
fn spawn_stop_sending(
    connection: Arc<shiguredo_tokio_qmux::Connection>,
    tx: mpsc::UnboundedSender<StopSendingObserved>,
    task_monitor: &tokio_metrics::TaskMonitor,
) {
    let monitor = task_monitor.clone();
    tokio::spawn(monitor.instrument(async move {
        loop {
            let observed = tokio::select! {
                biased;
                // アプリが receiver を drop したら止める (accept のタスクと同じ理由)
                _ = tx.closed() => break,
                _ = connection.closed() => break,
                observed = connection.recv_stop_sending() => observed,
            };
            match observed {
                Ok(Some(observed)) => {
                    let observed = StopSendingObserved {
                        stream_id: observed.id.as_u64(),
                        error_code: observed.error_code,
                    };
                    if tx.send(observed).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("Failed to receive QMux STOP_SENDING: {e}");
                    break;
                }
            }
        }
    }));
}

/// DATAGRAM の大きさがピアの上限に対してどう外れているか
#[derive(Debug, PartialEq, Eq)]
enum DatagramLimit {
    /// ピアが DATAGRAM を広告していない (RFC 9221 Section 3 の「値 0」と同じ)
    Unsupported,
    /// ピアの `max_datagram_frame_size` に収まらない
    FrameSize {
        /// ピアが広告した `max_datagram_frame_size`
        peer_max: u64,
        /// 送ろうとしている DATAGRAM フレーム全体の大きさ
        frame_size: u64,
    },
    /// ピアの `max_record_size` (1 Record の上限) に収まらない
    RecordSize {
        /// ピアが広告した `max_record_size`
        peer_max: u64,
        /// 送ろうとしている DATAGRAM フレーム全体の大きさ
        frame_size: u64,
    },
}

/// ピアが広告した DATAGRAM の上限に対して、送る予定の datagram が収まるかを判定する
///
/// shiguredo_tokio_qmux の `send_datagram` は、ピアが DATAGRAM を広告していない場合やフレームが
/// 上限を超える場合にエラーを返す。音声は 20 ms ごとに送るため、そのエラーを毎回
/// ログへ出すと量大になる。接続確立後 (制御ストリームを開いた後) に 1 度だけ判定して
/// 警告し、原因と対処が分かるようにする。
///
/// qmux-rs の `Connection::send_datagram` は DATAGRAM フレーム全体の大きさを
/// ピアの `max_datagram_frame_size` と `max_record_size` の両方と比較する
/// (`refs/quic/draft-ietf-quic-qmux-02.txt` Section 5.2 の Record の上限)。
/// どちらの上限に当たったかで対処が変わる (前者はピアの DATAGRAM 対応、後者は QMux の
/// Record 構成) ため、判定結果を型で分ける。
///
/// `message_size` は MOQT の OBJECT_DATAGRAM メッセージ全体の長さで、QMux が送る
/// DATAGRAM フレームはこれに Type 1 バイトと Length の可変長整数を足した大きさになる。
fn datagram_limit_violation(
    peer: &shiguredo_qmux::transport_params::TransportParameters,
    message_size: usize,
) -> Option<DatagramLimit> {
    let frame_size = datagram_frame_size(message_size)?;
    // RFC 9221 Section 3: パラメータなしと値 0 は DATAGRAM 非対応を表す
    let Some(peer_max) = peer.max_datagram_frame_size.filter(|max| *max > 0) else {
        return Some(DatagramLimit::Unsupported);
    };
    if frame_size > peer_max {
        return Some(DatagramLimit::FrameSize {
            peer_max,
            frame_size,
        });
    }
    if frame_size > peer.max_record_size {
        return Some(DatagramLimit::RecordSize {
            peer_max: peer.max_record_size,
            frame_size,
        });
    }
    None
}

/// ピアの上限に対して datagram が収まらない場合に警告する
pub(crate) fn warn_if_datagram_too_large(handle: &QmuxHandle, datagram_max_size: Option<usize>) {
    let Some(message_size) = datagram_max_size else {
        return;
    };
    let Some(peer) = handle.connection().peer_transport_parameters() else {
        // トランスポートパラメータ未受信。制御ストリームを開いた後なら通常は起きない
        tracing::warn!(
            "The peer transport parameters are not available yet; skipping the DATAGRAM size check"
        );
        return;
    };
    match datagram_limit_violation(&peer, message_size) {
        Some(DatagramLimit::Unsupported) => tracing::warn!(
            "The peer does not support DATAGRAM frames; audio sent as datagrams will be dropped"
        ),
        Some(DatagramLimit::FrameSize {
            peer_max,
            frame_size,
        }) => tracing::warn!(
            "The peer max_datagram_frame_size ({peer_max}) is smaller than the DATAGRAM frame size ({frame_size}) for --datagram-max-size {message_size}; audio sent as datagrams will be dropped"
        ),
        Some(DatagramLimit::RecordSize {
            peer_max,
            frame_size,
        }) => tracing::warn!(
            "The peer max_record_size ({peer_max}) is smaller than the DATAGRAM frame size ({frame_size}) for --datagram-max-size {message_size}; audio sent as datagrams will be dropped"
        ),
        None => {}
    }
}

/// MOQT メッセージ長から DATAGRAM フレーム全体の大きさを求める
///
/// QMux は DATAGRAM フレームを常に Length 付き (Type 0x31) で送るため、
/// Type 1 バイト + Length の可変長整数 + payload になる。可変長整数で表せない長さは
/// `None` になる (MOQT のメッセージ長では起きない)。
fn datagram_frame_size(payload_len: usize) -> Option<u64> {
    let payload = u64::try_from(payload_len).ok()?;
    let length_size = shiguredo_qmux::codec::varint::VarInt::try_from(payload)
        .ok()?
        .encoded_size();
    Some(1 + length_size as u64 + payload)
}

/// ピアのトランスポートパラメータから送信可能な最大 datagram サイズを求める
///
/// draft-ietf-webtrans-overview-14 §4.2 の「get maximum datagram size」に対応する。
/// QMux の `send_datagram` は DATAGRAM フレーム全体 (Type 1 バイト + Length + payload) を
/// ピアの `max_datagram_frame_size` と `max_record_size` の両方と比較するため、小さい方の
/// 上限に収まる最大の payload 長を返す。ピアが DATAGRAM を広告していない
/// (`None` または `Some(0)`) 場合は `None`。
fn max_datagram_payload(
    peer: &shiguredo_qmux::transport_params::TransportParameters,
) -> Option<usize> {
    // RFC 9221 Section 3: パラメータなしと値 0 は DATAGRAM 非対応を表す
    let frame_limit = peer.max_datagram_frame_size.filter(|max| *max > 0)?;
    let limit = frame_limit.min(peer.max_record_size);
    max_payload_for_datagram_frame(limit)
}

/// DATAGRAM フレームの上限から payload の最大長を求める
///
/// フレーム全体は Type 1 バイト + Length の可変長整数 + payload である
/// ([`datagram_frame_size`] を参照)。
fn max_payload_for_datagram_frame(frame_limit: u64) -> Option<usize> {
    if frame_limit < 2 {
        return None;
    }
    let mut payload = frame_limit - 1;
    loop {
        let length_size = shiguredo_qmux::codec::varint::VarInt::try_from(payload)
            .ok()?
            .encoded_size() as u64;
        let header = 1 + length_size;
        if header + payload <= frame_limit {
            return usize::try_from(payload).ok();
        }
        payload = frame_limit.saturating_sub(header);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod exporter_tests {
    use super::*;
    use crate::transport::StreamHandle;

    /// QMux は WebTransport セッションではないため exporter は Unsupported になること
    ///
    /// draft-ietf-webtrans-overview-14 §4.1 の「export keying material」は WebTransport
    /// セッションの操作であり、QMux には定義されない。
    #[tokio::test]
    async fn qmux_export_keying_material_is_unsupported() {
        let (client_io, _server_io) = tokio::io::duplex(1024);
        let connection = Arc::new(
            shiguredo_tokio_qmux::Connection::new(Role::Client, client_io, build_config())
                .expect("QMux 接続を作れること"),
        );
        let handle = Arc::new(QmuxHandle {
            connection: Arc::clone(&connection),
            logged_dropped_datagrams: AtomicU64::new(0),
            _close_guard: QmuxCloseGuard { connection },
        });
        let stream_handle = StreamHandle::Qmux(handle);
        let mut output = [0u8; 16];
        let error = stream_handle
            .export_keying_material(b"label", b"context", &mut output)
            .await
            .expect_err("QMux では Unsupported になること");
        assert!(
            matches!(error, TransportError::Unsupported(_)),
            "Unsupported として返ること: {error:?}"
        );
    }
}
