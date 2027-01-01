//! WebTransport over HTTP/2 クライアント実装
//!
//! TCP+TLS (rustls、ALPN `h2`) の上で shiguredo_http2 (Sans I/O) の `Connection` と
//! `webtransport::WtSession` を駆動し WebTransport セッションを確立する。
//! 節番号は draft-ietf-webtrans-http2-16 を参照する。
//!
//! WebTransport over HTTP/2 は、HTTP/2 の 1 本の Extended CONNECT ストリーム上に
//! Capsule Protocol でストリーム (WT_STREAM capsule) と DATAGRAM を多重化する。
//! セッション状態はすべて CONNECT ストリームの 1 本に閉じるため、このモジュールの
//! driver タスクが `Connection` と `WtSession` を所有し、[`WtH2Session`] /
//! [`WtH2SendStream`] / [`WtH2RecvStream`] は mpsc / oneshot で操作を依頼する。
//!
//! publisher (datagram 送信) と subscriber (datagram 受信 + 受信ストリーム accept) の
//! 双方が利用する union API を提供する。
//!
//! 本モジュールはクライアント例であり、サーバ側専用の要件 (Origin の検証や 405 応答など)
//! は対象外とする。

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use shiguredo_http2::settings::DEFAULT_INITIAL_WINDOW_SIZE;
use shiguredo_http2::webtransport::stream::stream_id as wt_stream_id;
use shiguredo_http2::webtransport::varint::MAX_VALUE as WT_MAX_VARINT;
use shiguredo_http2::webtransport::{
    WtConfig, WtError, WtErrorKind, WtEvent, WtSession, WtSessionState as RawWtSessionState,
    WtStreamId,
};
use shiguredo_http2::{ErrorCode, Event, HeaderField, Limits, StreamId};
use shiguredo_moqt::session::types::RequestStreamEnd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::TlsConnector;

use crate::error::{Result, TransportError};
use crate::quic::{StopSendingObserved, StopSendingReceiver};
use crate::transport::PeerSessionClose;
use crate::webtransport::{
    MAX_BUFFERED_DATAGRAMS, MAX_BUFFERED_STREAMS, WT_BUFFERED_STREAM_REJECTED, WtSessionState,
    session_policy, update_session_state, wait_until_terminated,
};

/// WebTransport over HTTP/2 の ALPN プロトコル識別子 (RFC 9113 §3.3)
const H2_ALPN: &[u8] = b"h2";

/// WebTransport CONNECT の `:protocol` 値 (draft-ietf-webtrans-http2-16 §3.1)
const WEBTRANSPORT_PROTOCOL: &[u8] = b"webtransport";

/// WT 出力を `Connection::send_data` に 1 回で渡せる上限
///
/// shiguredo_http2 のストリーム送信バッファの固定容量 (`DEFAULT_INITIAL_WINDOW_SIZE` =
/// 65535) と同じ値である。1 回の `send_data` にそれ以上を渡すと全量拒否されるため、
/// WT の capsule は capsule 境界と無関係に分割して送る
/// (draft-ietf-webtrans-http2-16 §2 / RFC 9297 §3.1)。
const WT_SEND_CHUNK_SIZE: usize = DEFAULT_INITIAL_WINDOW_SIZE as usize;

/// 1 つの DATA フレームに収まる DATAGRAM capsule の payload の最大長
///
/// draft-ietf-webtrans-http2-16 §6.11 の DATAGRAM capsule は Type (0x00、1 バイト) +
/// Length (可変長整数) + payload でエンコードされる。shiguredo_http2 には最大 datagram
/// サイズの API が無く、HTTP/2 の仕様も datagram の最大サイズを定めないため、ピアの
/// `SETTINGS_MAX_FRAME_SIZE` (RFC 9113 §6.5.2、最小 16384) を上限として、ヘッダーを
/// 含めて 1 つの DATA フレームに収まる payload 長を保守的に返す。
/// capsule は複数の DATA フレームに分割できるため、実際にはこれより大きくても送れる。
fn max_datagram_payload_for_frame(max_frame_size: u32) -> Option<usize> {
    let max_frame_size = u64::from(max_frame_size);
    if max_frame_size < 2 {
        return None;
    }
    let mut payload = max_frame_size;
    loop {
        let header = 1 + shiguredo_http2::webtransport::varint::encoded_len(payload) as u64;
        if header + payload <= max_frame_size {
            return usize::try_from(payload).ok();
        }
        if payload == 0 {
            return None;
        }
        payload -= 1;
    }
}

/// peer の SETTINGS を待つ上限 (ms)
///
/// サーバーは接続直後に SETTINGS を送るため通常は 1 RTT 以内に届く。届かない場合は
/// 接続が壊れているため、待ち続けずに失敗させる。
const PEER_SETTINGS_TIMEOUT_MS: u64 = 10_000;

// ---------------------------------------------------------------------------
// クライアント設定
// ---------------------------------------------------------------------------

/// WebTransport over HTTP/2 クライアント設定
pub struct ClientConfig {
    /// 接続先アドレス
    pub remote_addr: SocketAddr,
    /// SNI / 証明書検証に使うサーバー名 (ポートを含まない)
    pub server_name: String,
    /// CONNECT の `:authority` に使う値 (URL の authority)
    ///
    /// URL でポートを省略した場合はポートを含まない。
    pub authority: String,
    /// 検証に使う CA 証明書 (PEM)
    ///
    /// 指定した場合はこの CA 証明書だけをルートとして検証する。指定しない場合は
    /// OS のシステムルートストアで検証する。
    pub ca_cert_pem: Option<String>,
    /// 証明書検証を無効化するかどうか (開発用)
    ///
    /// `insecure()` でだけ true になる。true の場合は CA 証明書もシステムルートも使わない。
    pub disable_cert_validation: bool,
    /// datagram をアプリへ引き渡すか
    ///
    /// subscriber (datagram 受信側) のみ `true` にする。publisher は datagram を
    /// 送信するだけで受信しないため `false` のままとし、未消費の datagram を
    /// 溜め込まないようにする。
    pub receive_datagrams: bool,
}

impl ClientConfig {
    /// 既定値でクライアント設定を作る
    ///
    /// 証明書検証は有効、datagram の受信は無効で初期化する。
    pub fn new(remote_addr: SocketAddr, server_name: impl Into<String>) -> Self {
        let server_name = server_name.into();
        Self {
            remote_addr,
            // 既定では SNI と同じ値を `:authority` に使う (ポート無し)
            authority: server_name.clone(),
            server_name,
            ca_cert_pem: None,
            disable_cert_validation: false,
            receive_datagrams: false,
        }
    }

    /// CONNECT の `:authority` を設定する
    ///
    /// draft-ietf-webtrans-http2-16 §3.2 は Extended CONNECT で `:authority` と `:path` を
    /// 設定する MUST を定める。SNI 用の `server_name` とは別に、target URI の authority を
    /// URL の表記どおり (ポートの有無も含めて) 指定するために使う。
    pub fn authority(mut self, authority: impl Into<String>) -> Self {
        self.authority = authority.into();
        self
    }

    /// 検証に使う CA 証明書 (PEM) を設定する
    ///
    /// 指定した場合はこの CA 証明書だけをルートとして検証する。指定しない場合は
    /// OS のシステムルートストアで検証する。
    pub fn ca_cert(mut self, pem: impl Into<String>) -> Self {
        self.ca_cert_pem = Some(pem.into());
        self
    }

    /// 証明書検証を無効化する (開発用)
    ///
    /// 検証をスキップした旨の警告ログは TLS の設定を組み立てるときに出る。
    pub fn insecure(mut self) -> Self {
        self.disable_cert_validation = true;
        self
    }

    /// datagram をアプリへ引き渡す (subscriber 側で使用)
    pub fn receive_datagrams(mut self) -> Self {
        self.receive_datagrams = true;
        self
    }
}

impl std::fmt::Debug for ClientConfig {
    // CA 証明書 (PEM) は大きいため、有無だけを出す
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientConfig")
            .field("remote_addr", &self.remote_addr)
            .field("server_name", &self.server_name)
            .field("authority", &self.authority)
            .field("ca_cert_pem", &self.ca_cert_pem.as_ref().map(|_| "<PEM>"))
            .field("disable_cert_validation", &self.disable_cert_validation)
            .field("receive_datagrams", &self.receive_datagrams)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// TLS 設定
// ---------------------------------------------------------------------------

/// rustls のクライアント設定を構築する (ALPN `h2` 固定)
///
/// TLS の組み立ては QMux 経路と共通である (`crate::tls::build_client_config`)。
/// CA 証明書も `insecure()` も指定されていない場合は OS のシステムルートストアで検証する。
fn build_tls_client_config(config: &ClientConfig) -> Result<Arc<rustls::ClientConfig>> {
    crate::tls::build_client_config(
        config.ca_cert_pem.as_deref(),
        config.disable_cert_validation,
        H2_ALPN,
    )
}

// ---------------------------------------------------------------------------
// HTTP/2 の非同期 I/O ラッパー
// ---------------------------------------------------------------------------

/// クライアントの TLS ストリーム型
type TlsStream = tokio_rustls::client::TlsStream<TcpStream>;

/// shiguredo_http2 の Sans I/O `Connection` を TCP+TLS ストリーム上で駆動する
///
/// tokio-http2 の `Connection` と同じ構成であり、`poll_output` の書き出し (`flush`) と
/// 受信 (`recv_into_connection`) を提供する。ストリーム型を汎用にするのは、
/// 結合テストでサーバー側の `tokio_rustls::server::TlsStream` も同じ手順で駆動するためである。
struct H2Io<S> {
    stream: S,
    conn: shiguredo_http2::Connection,
    recv_buf: Vec<u8>,
}

impl<S> H2Io<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// クライアントコネクションを作成する
    fn client(stream: S, limits: Limits) -> Self {
        Self {
            stream,
            conn: shiguredo_http2::Connection::client(limits),
            recv_buf: vec![0u8; 16384],
        }
    }

    /// サーバーコネクションを作成する (結合テスト用)
    #[cfg(test)]
    fn server(stream: S, limits: Limits) -> Self {
        Self {
            stream,
            conn: shiguredo_http2::Connection::server(limits),
            recv_buf: vec![0u8; 16384],
        }
    }

    /// 接続プリフェイスと初期 SETTINGS を送信する (クライアント。RFC 9113 §3.4)
    async fn send_preface(&mut self) -> Result<()> {
        self.conn.initiate()?;
        self.flush().await
    }

    /// 送信データをすべて書き出す
    async fn flush(&mut self) -> Result<()> {
        let mut has_data = false;
        while let Some(data) = self.conn.poll_output() {
            self.stream
                .write_all(&data)
                .await
                .map_err(TransportError::transport)?;
            has_data = true;
        }
        if has_data {
            self.stream
                .flush()
                .await
                .map_err(TransportError::transport)?;
        }
        Ok(())
    }

    /// 受信して接続状態へ流し込む
    ///
    /// 戻り値は受信したバイト数である。接続が閉じた場合は
    /// [`TransportError::ConnectionClosed`] を返す。
    async fn recv_into_connection(&mut self) -> Result<usize> {
        let n = self
            .stream
            .read(&mut self.recv_buf)
            .await
            .map_err(TransportError::transport)?;
        if n == 0 {
            return Err(TransportError::ConnectionClosed);
        }
        // RFC 9113 §5.4.1: connection error は GOAWAY で peer に伝える (SHOULD)。
        // draft-ietf-webtrans-http2-16 §3.1 は `0x2b67 > 1` を PROTOCOL_ERROR の
        // connection error とする。エラーを返すだけでは伝達にならないため、
        // 依存が返した接続エラーコードを GOAWAY に載せてから失敗する
        let result = match self.conn.feed(&self.recv_buf[..n]) {
            Ok(_) => self.conn.process(),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            if let shiguredo_http2::ErrorKind::ConnectionError(code) = error.kind() {
                match self.conn.send_goaway(code, Vec::new()) {
                    Ok(()) => {
                        if let Err(e) = self.flush().await {
                            tracing::debug!("Failed to flush the GOAWAY frame: {e}");
                        }
                    }
                    Err(e) => {
                        tracing::debug!("Failed to send the GOAWAY frame for {code}: {e}");
                    }
                }
            }
            return Err(error.into());
        }
        Ok(n)
    }

    /// イベントが発生するまで読み進め、1 件返す
    async fn next_event(&mut self) -> Result<Event> {
        loop {
            // イベントを返す前に必ず書き出しを済ませる (応答 / WINDOW_UPDATE を滞留させない)
            self.flush().await?;
            if let Some(event) = self.conn.poll_event() {
                return Ok(event);
            }
            self.recv_into_connection().await?;
        }
    }

    /// ローカル SETTINGS を返す
    fn local_settings(&self) -> &shiguredo_http2::Settings {
        self.conn.local_settings()
    }

    /// ピア SETTINGS を返す
    fn remote_settings(&self) -> &shiguredo_http2::Settings {
        self.conn.remote_settings()
    }

    /// 指定ストリームに未送信の送信データまたは保留中の END_STREAM があるかを返す
    fn has_pending_send_data(&self, stream_id: StreamId) -> bool {
        self.conn.has_pending_send_data(stream_id)
    }
}

// ---------------------------------------------------------------------------
// 接続
// ---------------------------------------------------------------------------

/// WebTransport over HTTP/2 クライアント
pub struct WtH2Client;

impl WtH2Client {
    /// WebTransport セッションを確立する
    ///
    /// 1. TCP 接続と TLS ハンドシェイク (ALPN `h2`)
    /// 2. HTTP/2 の接続プリフェイスと SETTINGS (WebTransport の初期フロー制御値を広告する)
    /// 3. peer SETTINGS の待機 (`SETTINGS_ENABLE_CONNECT_PROTOCOL` と `SETTINGS_WT_ENABLED`
    ///    の確認。draft-ietf-webtrans-http2-16 §3.1)
    /// 4. Extended CONNECT (`:protocol=webtransport`) の送信と 2xx 応答の待機 (§3.2)
    /// 5. driver タスクの起動
    ///
    /// # Errors
    ///
    /// - TCP / TLS の失敗、peer SETTINGS が WebTransport に対応しない場合 (§3.1)
    /// - CONNECT が 2xx 以外で拒否された場合 (§3.2)
    /// - 2xx 応答の `WT-Protocol` が無い、または送った候補に一致しない場合 (§3.3)
    pub async fn connect(config: ClientConfig, path: &str) -> Result<WtH2Session> {
        // 1. TCP + TLS で接続する
        let tls_config = build_tls_client_config(&config)?;
        let tcp = TcpStream::connect(config.remote_addr)
            .await
            .map_err(TransportError::transport)?;
        let server_name = rustls::pki_types::ServerName::try_from(config.server_name.clone())
            .map_err(|e| {
                TransportError::Internal(format!(
                    "invalid server name '{}': {e}",
                    config.server_name
                ))
            })?;
        let tls_stream = TlsConnector::from(tls_config)
            .connect(server_name, tcp)
            .await
            .map_err(TransportError::transport)?;
        tracing::info!(
            "Connected to {} over TLS (HTTP/2) as {}",
            config.remote_addr,
            config.authority
        );

        // 2. HTTP/2 の初期化
        //
        // WebTransport の初期フロー制御値は SETTINGS で広告する (§4.3.1)。
        // ローカル設定 (`WtConfig::default`) と広告値が一致するよう同じ値を使う。
        let wt_config = WtConfig::default();
        let limits = build_limits(&wt_config)?;
        let mut io = H2Io::client(tls_stream, limits);
        io.send_preface().await?;

        // 3. peer SETTINGS の待機
        wait_for_peer_settings(&mut io).await?;

        // 4. CONNECT リクエスト
        let headers = build_connect_headers(&config.authority, path)?;
        let connect_stream = io.conn.start_stream(headers, false)?;
        io.flush().await?;
        wait_for_connect_response(&mut io, connect_stream).await?;
        tracing::info!(
            "WebTransport session established: connect_stream={}",
            connect_stream.as_u32()
        );

        // 5. WtSession を構築する
        //
        // セッション確立時に適用する初期値は、ACK 済みの自広告 SETTINGS と
        // ピアの SETTINGS である (§4.3.1)。未広告項目の Initial Value は 0 のため、
        // ピア設定は `peer_default` から始める (§11.2)。
        let mut local_config = WtConfig::default();
        local_config.overlay_settings(io.local_settings());
        let mut peer_config = WtConfig::peer_default();
        peer_config.overlay_settings(io.remote_settings());
        let mut wt_session = WtSession::client(local_config, peer_config);
        wt_session.initiate()?;

        // 6. driver タスクの起動
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (uni_tx, uni_rx) = mpsc::unbounded_channel();
        let (bi_tx, bi_rx) = mpsc::unbounded_channel();
        // 受信チャネルへ積んだがアプリがまだ使い始めていないストリームの件数。
        // チャネル自体は API の制約で unbounded のままにし、この件数で上限を判定する。
        let uni_pending = Arc::new(AtomicUsize::new(0));
        let bi_pending = Arc::new(AtomicUsize::new(0));
        // peer の STOP_SENDING を MOQT 層へ渡すチャネル。
        //
        // over HTTP/2 の WT_STOP_SENDING capsule はアプリケーションエラーコード
        // (MOQT §12.5 のコード) をそのまま運ぶため、HTTP/3 のような code space の
        // remap は不要である (draft-ietf-webtrans-http2-16 §6.3)。
        let (stop_sending_tx, stop_sending_rx) = mpsc::unbounded_channel();
        let (session_state_tx, _) = watch::channel(WtSessionState::Active);
        // peer の WT_CLOSE_SESSION が運んだ終了コードと理由を driver とアプリ側で共有する
        let peer_close: Arc<StdMutex<Option<PeerSessionClose>>> = Arc::new(StdMutex::new(None));
        let datagrams = Arc::new(StdMutex::new(VecDeque::new()));

        let driver_session_state = session_state_tx.clone();
        let driver_peer_close = Arc::clone(&peer_close);
        let driver_datagrams = Arc::clone(&datagrams);
        let driver_cmd_tx = cmd_tx.clone();
        let receive_datagrams = config.receive_datagrams;
        let driver = tokio::spawn(async move {
            let mut state = DriverState {
                io,
                connect_stream,
                wt_session,
                cmd_tx: driver_cmd_tx,
                cmd_rx,
                uni_tx,
                bi_tx,
                datagrams: driver_datagrams,
                receive_datagrams,
                session_state: driver_session_state,
                peer_close: driver_peer_close,
                streams: HashMap::new(),
                pending_sends: HashMap::new(),
                wt_out_pending: Vec::new(),
                wt_out_offset: 0,
                stop_sending_sent: HashSet::new(),
                stop_sending_received: HashMap::new(),
                stop_sending_tx,
                session_consumed: 0,
                dropped_datagrams: 0,
                uni_pending,
                bi_pending,
            };
            state.run().await;
        });

        Ok(WtH2Session {
            cmd_tx,
            uni_rx: Some(uni_rx),
            bi_rx: Some(bi_rx),
            stop_sending_rx: Some(stop_sending_rx),
            session_state: session_state_tx,
            peer_close,
            datagrams,
            _driver: AbortOnDrop(driver),
        })
    }
}

/// WebTransport の初期フロー制御値を含む `Limits` を構築する
///
/// draft-ietf-webtrans-http2-16 §4.3.1: 初期フロー制御値は SETTINGS で広告する。
/// §3.1: WebTransport を使うには `SETTINGS_ENABLE_CONNECT_PROTOCOL` と
/// `SETTINGS_WT_ENABLED` (`0x2b67`) の両方が必要である。旧 draft-15 の `0x2b60` は
/// 広告しない (依存は未知の SETTINGS として無視する)。
/// 初期値を SETTINGS で広告するため、任意の `WebTransport-Init` ヘッダーは送らない
/// (§4.3.2 のヘッダーは SETTINGS と併用する場合に大きい方が採用される)。
fn build_limits(wt_config: &WtConfig) -> Result<Limits> {
    let setting = |value: u64| -> Result<u32> {
        u32::try_from(value).map_err(|_| {
            TransportError::Internal(format!(
                "WebTransport flow control limit {value} does not fit in a SETTINGS value (u32)"
            ))
        })
    };
    Limits::builder()
        .enable_connect_protocol(true)
        .wt_enabled(true)
        .webtransport(
            Some(setting(wt_config.initial_max_data)?),
            Some(setting(wt_config.initial_max_stream_data_uni)?),
            Some(setting(wt_config.initial_max_stream_data_bidi_local)?),
            Some(setting(wt_config.initial_max_streams_uni)?),
            Some(setting(wt_config.initial_max_streams_bidi)?),
            Some(setting(wt_config.initial_max_stream_data_bidi_remote)?),
        )
        .build()
        .map_err(|e| TransportError::Internal(format!("invalid HTTP/2 limits: {e}")))
}

/// WebTransport CONNECT のリクエストヘッダーを構築する
///
/// draft-ietf-webtrans-http2-16 §3.1 / §3.2: `:method=CONNECT`、`:protocol=webtransport`、
/// `:scheme=https`、`:authority`、`:path` を設定する。MOQT は
/// `WT-Available-Protocols` でプロトコル識別子を通知する
/// (draft-ietf-moq-transport-23 §6.2 (Session establishment))。
fn build_connect_headers(authority: &str, path: &str) -> Result<Vec<HeaderField>> {
    let internal = |e: shiguredo_http2::HeaderFieldError| {
        TransportError::Internal(format!("failed to build CONNECT headers: {e}"))
    };
    let mut headers = vec![
        HeaderField::from_static(b":method", b"CONNECT"),
        HeaderField::from_static(b":protocol", WEBTRANSPORT_PROTOCOL),
        HeaderField::from_static(b":scheme", b"https"),
        HeaderField::new(b":authority", authority).map_err(internal)?,
        HeaderField::new(b":path", path).map_err(internal)?,
    ];
    // RFC 8941 §4.1.6 の sf-string としてシリアライズした値を 1 要素の List として送る
    let available =
        shiguredo_http2::webtransport::serialize_wt_protocol(crate::MOQT_PROTOCOL.as_bytes())
            .map_err(|e| {
                TransportError::Internal(format!("failed to build WT-Available-Protocols: {e}"))
            })?;
    headers.push(HeaderField::new(b"wt-available-protocols", available).map_err(internal)?);
    Ok(headers)
}

/// peer の SETTINGS を受信し、WebTransport に対応していることを確認する
///
/// draft-ietf-webtrans-http2-16 §3.1: クライアントはサーバーが
/// `SETTINGS_ENABLE_CONNECT_PROTOCOL=1` と `SETTINGS_WT_ENABLED=1` (`0x2b67`) を送るまで
/// WebTransport の CONNECT を送ってはならない。最初の SETTINGS で両方が無い場合
/// (旧 draft-15 の `0x2b60` だけの場合と `0x2b67=0` の場合を含む) は、
/// この接続では WebTransport を使えないため、待ち続けずに失敗させる。
async fn wait_for_peer_settings(io: &mut H2Io<TlsStream>) -> Result<()> {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(PEER_SETTINGS_TIMEOUT_MS);
    loop {
        if io.remote_settings().enable_connect_protocol() && io.remote_settings().wt_enabled() {
            return Ok(());
        }
        tokio::select! {
            event = io.next_event() => {
                // 最初の SETTINGS で WebTransport の対応が宣言されなければ、
                // この接続で WebTransport は使えない (§3.1)。SETTINGS は
                // `next_event` の中で `remote_settings` へ反映済みである。
                // それ以外のイベントは接続開始前の処理なので読み飛ばす
                if matches!(event?, Event::SettingsReceived { ack: false })
                    && !(io.remote_settings().enable_connect_protocol()
                        && io.remote_settings().wt_enabled())
                {
                    return Err(TransportError::InvalidState(format!(
                        "peer does not support WebTransport over HTTP/2 (enable_connect_protocol={}, wt_enabled={})",
                        io.remote_settings().enable_connect_protocol(),
                        io.remote_settings().wt_enabled()
                    )));
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(TransportError::Internal(
                    "peer SETTINGS not received before WebTransport CONNECT".to_string(),
                ));
            }
        }
    }
}

/// CONNECT の 2xx 応答を待ち、`WT-Protocol` を検証する
///
/// draft-ietf-webtrans-http2-16 §3.2: 2xx でセッションが確立する。§3.3: クライアントが
/// `WT-Available-Protocols` を送った場合、サーバーが `WT-Protocol` を含めるなら
/// 候補の中から 1 つを選ばなければならない。MOQT はプロトコル識別子の交渉に使うため、
/// 2xx に `WT-Protocol` が無い場合も失敗させる (§3.3 の MUST)。
async fn wait_for_connect_response(
    io: &mut H2Io<TlsStream>,
    connect_stream: StreamId,
) -> Result<()> {
    loop {
        match io.next_event().await? {
            Event::HeadersReceived {
                stream_id,
                headers,
                end_stream,
                ..
            } if stream_id == connect_stream => {
                let status = headers
                    .iter()
                    .find(|h| h.name() == b":status")
                    .and_then(|h| std::str::from_utf8(h.value()).ok())
                    .and_then(|s| s.parse::<u16>().ok());
                let Some(status) = status else {
                    return Err(TransportError::ConnectFailed { status: None });
                };
                if !(200..300).contains(&status) {
                    return Err(TransportError::ConnectFailed {
                        status: Some(status),
                    });
                }
                if end_stream {
                    // 2xx + END_STREAM はセッション確立直後の終了であり、使えるセッションにならない
                    return Err(TransportError::InvalidState(
                        "WebTransport CONNECT response ended the stream".to_string(),
                    ));
                }
                verify_wt_protocol(&headers)?;
                return Ok(());
            }
            Event::StreamReset {
                stream_id,
                error_code,
                ..
            } if stream_id == connect_stream => {
                return Err(TransportError::Internal(format!(
                    "WebTransport CONNECT stream reset before the response: {error_code:?}"
                )));
            }
            Event::StreamClosed { stream_id } if stream_id == connect_stream => {
                return Err(TransportError::Internal(
                    "WebTransport CONNECT stream closed before the response".to_string(),
                ));
            }
            Event::ConnectionError { error_code, reason } => {
                return Err(TransportError::from(
                    shiguredo_http2::Error::connection_error(error_code, reason),
                ));
            }
            _ => {}
        }
    }
}

/// 応答の `WT-Protocol` が送った候補に一致するかを検証する
///
/// draft-ietf-webtrans-http2-16 §3.3: 2xx 応答の `WT-Protocol` は
/// `WT-Available-Protocols` に含めた値でなければならない。String 以外の型は無視され、
/// パラメータは読み飛ばされる (同節)。パラメータの読み飛ばしは
/// `WtAvailableProtocols::parse` の List パーサーに任せ、要素数を 1 に限定して
/// Item of String として扱う。候補は MOQT のプロトコル識別子 1 つだけなので、別の
/// 識別子 (draft-22 の `moqt-22` など) を選んだ相手は交渉失敗として扱う
/// (draft-ietf-moq-transport-23 §6.2 (Session establishment))。
fn verify_wt_protocol(headers: &[HeaderField]) -> Result<()> {
    let negotiation_failed = || {
        TransportError::InvalidState(format!(
            "WebTransport protocol negotiation failed: the response does not select {}",
            crate::MOQT_PROTOCOL
        ))
    };
    let Some(value) = headers
        .iter()
        .find(|h| h.name() == b"wt-protocol")
        .map(HeaderField::value)
    else {
        return Err(negotiation_failed());
    };
    let parsed = shiguredo_http2::webtransport::WtAvailableProtocols::parse(value)
        .map_err(|_| negotiation_failed())?;
    if parsed.protocols.len() != 1 || parsed.protocols[0] != crate::MOQT_PROTOCOL {
        return Err(negotiation_failed());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// セッション
// ---------------------------------------------------------------------------

/// WebTransport over HTTP/2 セッション
///
/// driver タスクと mpsc / oneshot で通信する。driver は `WtH2Session` が drop されて
/// `cmd_tx` が閉じると終了する。
pub struct WtH2Session {
    cmd_tx: mpsc::UnboundedSender<Command>,
    /// 単方向受信ストリームの receiver。`take_uni_receiver` で取り出すと None になる
    uni_rx: Option<mpsc::UnboundedReceiver<WtH2RecvStream>>,
    /// 双方向受信ストリームの receiver。`take_bi_receiver` で取り出すと None になる
    bi_rx: Option<mpsc::UnboundedReceiver<(WtH2SendStream, WtH2RecvStream)>>,
    /// peer の STOP_SENDING の観測 receiver。`take_stop_sending_receiver` で取り出すと None になる
    stop_sending_rx: Option<StopSendingReceiver>,
    /// セッション状態 (§6.12 の終了 / §6.13 の drain / 接続エラー) を配る sender
    session_state: watch::Sender<WtSessionState>,
    /// peer の WT_CLOSE_SESSION が運んだ終了コードと理由 (観測前は `None`)
    peer_close: Arc<StdMutex<Option<PeerSessionClose>>>,
    /// 受信した datagram のバッファ
    datagrams: Arc<StdMutex<VecDeque<Vec<u8>>>>,
    /// driver タスクの JoinHandle (drop で abort する)。
    /// 読み出さないが、セッションより長生きしないための RAII ガードとして保持する
    _driver: AbortOnDrop,
}

impl WtH2Session {
    /// 競争に負けたセッションを破棄する
    ///
    /// driver は `AbortOnDrop` で drop 時に中断され、TCP + TLS の I/O も driver が
    /// 所有しているため、明示的な close は不要である。
    pub(crate) fn discard(self) {
        drop(self);
    }

    /// セッション状態の変更を観測する receiver を作る
    pub(crate) fn session_state_receiver(&self) -> watch::Receiver<WtSessionState> {
        self.session_state.subscribe()
    }

    /// peer が WT_CLOSE_SESSION で通知した終了コードと理由を返す
    ///
    /// 観測前は `None` を返す。`reason` は capsule が運んだ UTF-8 文字列をそのまま保持する。
    /// WT_CLOSE_SESSION を伴わない終了 (CONNECT stream の close / 接続エラー) では
    /// 終了コードを取得できないため `None` のままになる。
    pub(crate) fn peer_session_close(&self) -> Option<PeerSessionClose> {
        self.peer_close
            .lock()
            .expect("peer close info mutex must not be poisoned")
            .clone()
    }

    /// 単方向送信ストリームを開く
    ///
    /// drain / 終了を観測している場合は開かずに `ConnectionClosed` を返す
    /// (`session_policy` の `reject_new_streams`。受信ループを待たせない)。
    pub async fn open_uni_stream(&mut self) -> Result<WtH2SendStream> {
        self.ensure_new_stream_allowed()?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::OpenUni { reply })
            .map_err(|_| TransportError::ConnectionClosed)?;
        rx.await.map_err(|_| TransportError::ConnectionClosed)?
    }

    /// 双方向ストリームを開く
    ///
    /// drain / 終了を観測している場合は開かずに `ConnectionClosed` を返す
    /// (`open_uni_stream` と同じ)。
    pub async fn open_bi_stream(&mut self) -> Result<(WtH2SendStream, WtH2RecvStream)> {
        self.ensure_new_stream_allowed()?;
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::OpenBi { reply })
            .map_err(|_| TransportError::ConnectionClosed)?;
        rx.await.map_err(|_| TransportError::ConnectionClosed)?
    }

    /// 新しいストリームを開ける状態かを確認する
    ///
    /// draft-ietf-webtrans-http2-16 §6.12 はセッション終了の検知後に新しいストリームを
    /// 開くことを禁じ、§6.13 の drain 後もセッションの利用は許す (MAY) が、本 example は
    /// drain を「できるだけ早く終了する」合図として扱い新規の作業を始めない。
    /// どちらの状態でも MOQT 層へは `ConnectionClosed` を返す。
    fn ensure_new_stream_allowed(&self) -> Result<()> {
        let state = *self.session_state.borrow();
        if session_policy(state).reject_new_streams {
            tracing::debug!(
                "Refusing to open a new WebTransport stream: session state is {state:?}"
            );
            return Err(TransportError::ConnectionClosed);
        }
        Ok(())
    }

    /// 単方向受信ストリームを受け付ける
    ///
    /// `take_uni_receiver` で receiver を取り出した後は `StreamClosed` を返す。
    pub async fn accept_uni_stream(&mut self) -> Result<WtH2RecvStream> {
        let rx = self.uni_rx.as_mut().ok_or(TransportError::StreamClosed)?;
        rx.recv().await.ok_or(TransportError::StreamClosed)
    }

    /// 単方向受信ストリームの receiver を取り出す
    ///
    /// 受信ループのように長く待つ呼び出しは receiver を取り出してロック外で `recv()` する。
    /// 取り出しは 1 回だけで、2 回目以降は None を返す。
    pub fn take_uni_receiver(&mut self) -> Option<mpsc::UnboundedReceiver<WtH2RecvStream>> {
        self.uni_rx.take()
    }

    /// 双方向受信ストリームの receiver を取り出す
    ///
    /// 詳細は `take_uni_receiver` を参照する。
    pub fn take_bi_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<(WtH2SendStream, WtH2RecvStream)>> {
        self.bi_rx.take()
    }

    /// peer の STOP_SENDING の観測 receiver を取り出す
    ///
    /// MOQT 層は観測した cancel を該当する subscription / fetch の状態遷移に使う
    /// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    /// 詳細は `take_uni_receiver` を参照する。
    pub fn take_stop_sending_receiver(&mut self) -> Option<StopSendingReceiver> {
        self.stop_sending_rx.take()
    }

    /// セッションをクローズする (draft-ietf-webtrans-http2-16 §6.12)
    ///
    /// `WT_CLOSE_SESSION` を送り、直後に CONNECT ストリームを END_STREAM で half-close する
    /// (MUST)。`code` は 32 ビットの Application Error Code である
    /// (`moqt_close_code` で判定する)。
    ///
    /// 32 ビットを超える MOQT の close code は capsule で運べない。over HTTP/2 は接続レベルの
    /// close へのフォールバックを実装していないため、呼び出し元 (`StreamHandle::close`) が
    /// エラーとして報告する。
    pub async fn close(&mut self, code: u32, reason: &str) -> Result<()> {
        update_session_state(&self.session_state, WtSessionState::ClosedLocally);
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::Close {
                error_code: code,
                reason: reason.to_string(),
                reply,
            })
            .map_err(|_| TransportError::ConnectionClosed)?;
        rx.await.map_err(|_| TransportError::ConnectionClosed)?
    }

    /// datagram を送信する (publisher 側で使用)
    pub async fn send_datagram(&self, payload: &[u8]) -> Result<()> {
        let state = *self.session_state.borrow();
        if session_policy(state).reject_datagrams {
            tracing::debug!("Refusing to send a WebTransport datagram: session state is {state:?}");
            return Err(TransportError::ConnectionClosed);
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::SendDatagram {
                data: payload.to_vec(),
                reply,
            })
            .map_err(|_| TransportError::ConnectionClosed)?;
        rx.await.map_err(|_| TransportError::ConnectionClosed)?
    }

    /// 送信可能な最大 datagram ペイロードサイズを返す
    ///
    /// draft-ietf-webtrans-overview-14 §4.2: 「The application MUST be provided with the
    /// maximum datagram size that it can send.」
    /// HTTP/2 には datagram の最大サイズを定める仕様も shiguredo_http2 の API も無い。
    /// driver がピアの `SETTINGS_MAX_FRAME_SIZE` から DATAGRAM capsule のヘッダー長を
    /// 引いた値を返す。セッションが datagram を送れない状態の場合は `None`。
    pub async fn max_datagram_size(&self) -> Option<usize> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx.send(Command::MaxDatagramSize { reply }).ok()?;
        rx.await.ok()?
    }

    /// TLS keying material exporter で WebTransport セッション用の鍵素材を導出する
    ///
    /// draft-ietf-webtrans-overview-14 §4.1 の「export keying material」と
    /// draft-ietf-webtrans-http2-16 §5.3: 「If the application requests an exporter for a
    /// given WebTransport session with a specified label and context, the resulting
    /// exporter SHALL be a TLS exporter ... with the label set to "EXPORTER-WebTransport"
    /// and the context set to the serialization of the "WebTransport Exporter Context"
    /// struct」に対応する。
    ///
    /// label と context はそれぞれ 255 バイト以下、output は 0 バイトより長い必要がある。
    /// driver が所有する TLS 接続で exporter を実行し、結果を output へ書き込む。
    pub async fn export_keying_material(
        &self,
        label: &[u8],
        context: &[u8],
        output: &mut [u8],
    ) -> Result<()> {
        if label.len() > 255 {
            return Err(TransportError::InvalidState(format!(
                "WebTransport exporter label length {} exceeds 255 bytes",
                label.len()
            )));
        }
        if context.len() > 255 {
            return Err(TransportError::InvalidState(format!(
                "WebTransport exporter context length {} exceeds 255 bytes",
                context.len()
            )));
        }
        if output.is_empty() {
            return Err(TransportError::InvalidState(
                "WebTransport exporter output length must not be zero".to_string(),
            ));
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::ExportKeyingMaterial {
                label: label.to_vec(),
                context: context.to_vec(),
                output_len: output.len(),
                reply,
            })
            .map_err(|_| TransportError::ConnectionClosed)?;
        let exported = rx.await.map_err(|_| TransportError::ConnectionClosed)??;
        if exported.len() != output.len() {
            return Err(TransportError::Internal(format!(
                "TLS exporter returned {} bytes, expected {}",
                exported.len(),
                output.len()
            )));
        }
        output.copy_from_slice(&exported);
        Ok(())
    }

    /// バッファリングされた datagram を取り出す (subscriber 側で使用)
    ///
    /// セッション終了後に呼ぶと `ConnectionClosed` を返し、MOQT 層の受信ループを
    /// 待たせない。終了直前までに受信した datagram は捨てない。
    pub fn take_buffered_datagrams(&self) -> Result<Vec<Vec<u8>>> {
        let datagrams = self
            .datagrams
            .lock()
            .expect("datagram buffer mutex must not be poisoned")
            .drain(..)
            .collect::<Vec<_>>();
        let state = *self.session_state.borrow();
        if datagrams.is_empty() && session_policy(state).abort_streams {
            return Err(TransportError::ConnectionClosed);
        }
        Ok(datagrams)
    }
}

/// JoinHandle を drop で abort するラッパー
///
/// `WtH2Session` の drop で driver タスクを確実に止めるために使う。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// ---------------------------------------------------------------------------
// ストリーム
// ---------------------------------------------------------------------------

/// WebTransport over HTTP/2 の送信ストリーム
///
/// `session_state` はセッション終了 / drain / 接続エラーの観測用である。
pub struct WtH2SendStream {
    stream_id: WtStreamId,
    cmd_tx: mpsc::UnboundedSender<Command>,
    session_state: watch::Receiver<WtSessionState>,
    /// 受信チャネルへ積んでからアプリが使い始めるまでの件数を管理するガード
    pending_guard: Option<Arc<PendingStreamGuard>>,
}

/// 受信チャネルへ積んだがアプリがまだ使い始めていないストリームの件数を管理するガード
///
/// H2 の uni_tx / bi_tx は API の都合で UnboundedSender のままにしている。tokio 1.54 の
/// UnboundedSender にはチャネル内の件数を返す API が無く、UnboundedReceiver は
/// take_uni_receiver / take_bi_receiver でアプリへ移るため driver は受信側の長さを観測できない。
/// そこで driver がチャネルへ積いた時点で件数を増やし、アプリがストリームを使い始めたか
/// drop した時点で減らし、この件数で防御的上限を判定する。
struct PendingStreamGuard {
    counter: Arc<AtomicUsize>,
    released: AtomicBool,
}

impl PendingStreamGuard {
    fn new(counter: Arc<AtomicUsize>) -> Arc<Self> {
        counter.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            counter,
            released: AtomicBool::new(false),
        })
    }

    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for PendingStreamGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// WebTransport の Application Error Code が 32 ビットに収まるか検証する
///
/// draft-ietf-webtrans-http2-16 §6.2 / §6.3 は WT_RESET_STREAM / WT_STOP_SENDING の
/// Application Error Code を 0x00000000-0xffffffff に限る。MOQT のエラーコードは varint
/// 全域を取り得るため、WebTransport 経路では 32 ビットを超える値を送信前に拒否する。
fn validate_wt_application_error_code(error_code: u64) -> Result<()> {
    u32::try_from(error_code).map(|_| ()).map_err(|_| {
        TransportError::Internal(format!(
            "WebTransport application error code {error_code:#x} is outside 0x00000000-0xffffffff \
             (draft-ietf-webtrans-http2-16 §6.2 / §6.3)"
        ))
    })
}

impl WtH2SendStream {
    /// アプリがストリームを使い始めたことを記録する
    fn release_pending(&mut self) {
        if let Some(guard) = self.pending_guard.take() {
            guard.release();
        }
    }

    /// データを送信する
    ///
    /// 返り値は driver が `WT_STREAM` capsule への変換を受理したことのみを表す。
    /// capsule を `WtSession` の出力バッファに積めた時点で返るため、CONNECT ストリーム
    /// への載せ込みと socket への書き出し完了は保証しない (いずれも reply 送出後の
    /// driver の pump で行う)。WT の送信ウィンドウが枯渇している間は待つ。
    /// reply が既に完成している場合は、セッション終了を観測しても reply の結果
    /// (Ok または下記の詳細エラー) を先に返す。セッション終了を観測した場合は
    /// `ConnectionClosed` を返す。peer の STOP_SENDING で cancel 済みのストリームでは
    /// [`TransportError::StreamReset`]、送信方向を既に閉じたストリームでは
    /// [`TransportError::StreamClosed`] を返す。
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        self.release_pending();
        let (reply, rx) = oneshot::channel();
        let cmd_tx = self.cmd_tx.clone();
        let stream_id = self.stream_id;
        let send = async move {
            cmd_tx
                .send(Command::Send {
                    stream_id,
                    data: data.to_vec(),
                    fin: false,
                    reply,
                })
                .map_err(|_| TransportError::ConnectionClosed)?;
            rx.await.map_err(|_| TransportError::ConnectionClosed)?
        };
        // 操作分岐 (reply) を先頭に置いて biased にする。両 ready のとき
        // reply の結果 (Ok または StreamReset / StreamClosed 等の詳細エラー) を優先する。
        // watch を選んで reply を捨てると「送信を受理したのに ConnectionClosed を返す」
        // 誤報告になる (reject 系では reply 送出 → violation → watch 発火の順が
        // 固定で、watch 発火時点で reply は常に完成している (必ず両 ready になる))
        tokio::select! {
            biased;
            sent = send => sent,
            _ = wait_until_terminated(&mut self.session_state) => {
                Err(TransportError::ConnectionClosed)
            }
        }
    }

    /// ストリームの送信方向を終了する (FIN)
    ///
    /// FIN は capsule として送られるが、driver が受理したかどうかは待つ。peer の STOP_SENDING で
    /// 終端したストリームへの FIN は driver が送らず、[`TransportError::StreamReset`] (台帳に
    /// peer のコードがある場合) または [`TransportError::StreamClosed`] (ストリームが既に
    /// 閉じている場合) を返す。cancel の検知は観測チャネル
    /// ([`WtH2Session::take_stop_sending_receiver`]) も担う (`crates/tokio-moq/src/quic.rs` の
    /// doc を参照)。
    ///
    /// 送信データが flow control で滞留している間は返らないため、[`Self::send`] と同じく
    /// セッションの終端を観測しながら待つ。reply が既に完成している場合は reply の結果を
    /// 先に返す点も [`Self::send`] と同じである。
    pub async fn finish(&mut self) -> Result<()> {
        self.release_pending();
        let (reply, rx) = oneshot::channel();
        let cmd_tx = self.cmd_tx.clone();
        let stream_id = self.stream_id;
        let finish = async move {
            cmd_tx
                .send(Command::Send {
                    stream_id,
                    data: Vec::new(),
                    fin: true,
                    reply,
                })
                .map_err(|_| TransportError::ConnectionClosed)?;
            rx.await.map_err(|_| TransportError::ConnectionClosed)?
        };
        // 操作分岐 (reply) を先頭に置いて biased にする (`send` と同じ契約)
        tokio::select! {
            biased;
            finished = finish => finished,
            _ = wait_until_terminated(&mut self.session_state) => {
                Err(TransportError::ConnectionClosed)
            }
        }
    }

    /// ストリームの送信方向を reset する (`WT_RESET_STREAM` capsule)
    ///
    /// MOQT のエラーコードは WebTransport の Application Error Code としてそのまま送る
    /// (over HTTP/2 の capsule は 32 ビットのコードを運ぶ)。peer の STOP_SENDING で終端した
    /// ストリームは capsule 層が既に `WT_RESET_STREAM` を送っているため、本要求は driver が
    /// 送らず、[`TransportError::StreamReset`] または [`TransportError::StreamClosed`] を返す
    /// ([`Self::finish`] と同じ扱い)。
    ///
    /// Application Error Code は 32 ビット (`0x00000000-0xffffffff`) に限る
    /// (draft-ietf-webtrans-http2-16 §6.2)。超える値は [`TransportError::Internal`] を返す。
    ///
    /// `WT_RESET_STREAM` capsule は Reliable Size を運ぶ (draft-ietf-webtrans-http2-16 §6.2)。
    /// ただし依存の shiguredo_http2 driver は Reliable Size を送信済みバイト数に固定して
    /// 設定するため、本 API から任意の Reliable Size を指定できない。`reliable_size` が
    /// `Some` の場合は [`TransportError::Unsupported`] を返す。reply が既に完成している場合は
    /// reply の結果を先に返す点も [`Self::send`] と同じである。
    pub async fn reset(&mut self, error_code: u64, reliable_size: Option<u64>) -> Result<()> {
        self.release_pending();
        validate_wt_application_error_code(error_code)?;
        if reliable_size.is_some() {
            return Err(TransportError::Unsupported(
                "RESET_STREAM_AT is not supported by WebTransport over HTTP/2".to_string(),
            ));
        }
        let (reply, rx) = oneshot::channel();
        let cmd_tx = self.cmd_tx.clone();
        let stream_id = self.stream_id;
        let reset = async move {
            cmd_tx
                .send(Command::Reset {
                    stream_id,
                    error_code,
                    reply,
                })
                .map_err(|_| TransportError::ConnectionClosed)?;
            rx.await.map_err(|_| TransportError::ConnectionClosed)?
        };
        // 操作分岐 (reply) を先頭に置いて biased にする (`send` と同じ契約)
        tokio::select! {
            biased;
            reset = reset => reset,
            _ = wait_until_terminated(&mut self.session_state) => {
                Err(TransportError::ConnectionClosed)
            }
        }
    }

    /// ストリーム ID を返す
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }
}

/// WebTransport ストリームから取り出した 1 要素
#[derive(PartialEq, Eq)]
pub enum RecvChunk {
    /// 受信データ
    Data(Vec<u8>),
    /// ストリーム終端
    End(RequestStreamEnd),
}

impl std::fmt::Debug for RecvChunk {
    // 受信データは長さだけを出す。`#[derive(Debug)]` だとメディアの payload 全体が
    // ログに載るため手書きする。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Data(data) => write!(f, "Data({} bytes)", data.len()),
            Self::End(end) => write!(f, "End({end:?})"),
        }
    }
}

/// WebTransport over HTTP/2 の受信ストリーム
pub struct WtH2RecvStream {
    stream_id: WtStreamId,
    cmd_tx: mpsc::UnboundedSender<Command>,
    data_rx: mpsc::UnboundedReceiver<StreamPacket>,
    session_state: watch::Receiver<WtSessionState>,
    /// 受信チャネルへ積んでからアプリが使い始めるまでの件数を管理するガード
    pending_guard: Option<Arc<PendingStreamGuard>>,
    /// 直近のデータに付いていた FIN をまだアプリへ返していない
    pending_fin: bool,
    /// FIN / reset を返し終えた終端 (以降は同じ値を返す)
    terminal: Option<RequestStreamEnd>,
}

impl WtH2RecvStream {
    /// アプリがストリームを使い始めたことを記録する
    fn release_pending(&mut self) {
        if let Some(guard) = self.pending_guard.take() {
            guard.release();
        }
    }

    /// データまたは終端を 1 つ受信する
    ///
    /// セッション終了を観測した場合は受信を待たずに `ConnectionClosed` を返す
    /// (受信ループを永久に待たせない)。
    pub async fn recv_chunk(&mut self) -> Result<RecvChunk> {
        self.release_pending();
        loop {
            if self.pending_fin {
                self.pending_fin = false;
                self.terminal = Some(RequestStreamEnd::Fin);
                return Ok(RecvChunk::End(RequestStreamEnd::Fin));
            }
            if let Some(end) = self.terminal {
                return Ok(RecvChunk::End(end));
            }
            tokio::select! {
                packet = self.data_rx.recv() => match packet {
                    Some(StreamPacket::Data { data, fin }) => {
                        if fin {
                            self.pending_fin = true;
                        }
                        if !data.bytes.is_empty() {
                            return Ok(RecvChunk::Data(data.read()));
                        }
                        // 空の FIN はデータを挟まず、次の反復で終端として返す。
                    }
                    Some(StreamPacket::Reset {
                        error_code,
                        reliable_size,
                    }) => {
                        // draft-ietf-webtrans-http2-16 §6.2: WT_RESET_STREAM は Reliable Size を
                        // 運び、送信側が WT_STREAM で送った総バイト数と一致する (MUST)。
                        // over HTTP/2 の WT stream data は MOQT data stream のバイトそのもので
                        // (HTTP/3 のようなストリームヘッダーは無い)、Reliable Size は MOQT の
                        // data stream のバイト数と等しい。over HTTP/2 の WT_RESET_STREAM は
                        // MOQT §12.5 のコードをそのまま運ぶため、エラーコードは常にある
                        // (HTTP/3 のような code space の remap は不要)。
                        let end = RequestStreamEnd::Reset {
                            error_code: Some(error_code),
                            reliable_size: Some(reliable_size),
                        };
                        self.terminal = Some(end);
                        return Ok(RecvChunk::End(end));
                    }
                    // driver が終了した = セッション終了 (チャネルが閉じた)
                    None => {
                        return Err(TransportError::ConnectionClosed);
                    }
                },
                _ = wait_until_terminated(&mut self.session_state) => {
                    return Err(TransportError::ConnectionClosed);
                }
            }
        }
    }

    /// 受信方向へ `WT_STOP_SENDING` capsule を送る
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): 受信方向の
    /// cancel は STOP_SENDING で行う。
    ///
    /// Application Error Code は 32 ビット (`0x00000000-0xffffffff`) に限る
    /// (draft-ietf-webtrans-http2-16 §6.3)。超える値は driver へ送らずに
    /// [`TransportError::Internal`] を返す。
    pub fn stop_sending(&mut self, error_code: u64) -> Result<()> {
        self.release_pending();
        validate_wt_application_error_code(error_code)?;
        self.cmd_tx
            .send(Command::StopSending {
                stream_id: self.stream_id,
                error_code,
            })
            .map_err(|_| TransportError::ConnectionClosed)
    }

    /// ストリーム ID を返す
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }
}

// ---------------------------------------------------------------------------
// ドライバ
// ---------------------------------------------------------------------------

/// driver へのコマンド
enum Command {
    /// 単方向送信ストリームを開く
    OpenUni {
        reply: oneshot::Sender<Result<WtH2SendStream>>,
    },
    /// 双方向ストリームを開く
    OpenBi {
        reply: oneshot::Sender<Result<(WtH2SendStream, WtH2RecvStream)>>,
    },
    /// ストリームへデータ (または FIN) を送る
    Send {
        stream_id: WtStreamId,
        data: Vec<u8>,
        fin: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    /// ストリームの送信方向を reset する
    Reset {
        stream_id: WtStreamId,
        error_code: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    /// ストリームの受信方向へ STOP_SENDING を送る
    StopSending {
        stream_id: WtStreamId,
        error_code: u64,
    },
    /// 受信データを読み取ったか破棄した。破棄時はセッション窓だけを補充する。
    RecvConsumed {
        stream_id: Option<WtStreamId>,
        len: u64,
    },
    /// datagram を送る
    SendDatagram {
        data: Vec<u8>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// 送信可能な最大 datagram サイズを返す
    MaxDatagramSize {
        reply: oneshot::Sender<Option<usize>>,
    },
    /// TLS keying material exporter で WebTransport セッション用の鍵素材を導出する
    ExportKeyingMaterial {
        /// WebTransport の Application-Supplied Exporter Label
        label: Vec<u8>,
        /// WebTransport の Application-Supplied Exporter Context
        context: Vec<u8>,
        /// 出力する鍵素材の長さ (バイト)
        output_len: usize,
        /// 導出した鍵素材
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    /// セッションをクローズする
    Close {
        error_code: u32,
        reason: String,
        reply: oneshot::Sender<Result<()>>,
    },
}

/// ストリームのチャネルへ流すメッセージ
enum StreamPacket {
    /// データ (FIN 付きの場合がある)
    Data { data: BufferedRecvData, fin: bool },
    /// peer からの reset
    Reset {
        /// WT_RESET_STREAM が運んだ Application Protocol Error Code
        error_code: u64,
        /// WT_RESET_STREAM が運んだ Reliable Size (draft-ietf-webtrans-http2-16 §6.2)
        ///
        /// 送信側が WT_STREAM で送った総バイト数と一致する (MUST)。
        reliable_size: u64,
    },
}

/// 受信バッファに滞留しているデータと、データを読み取り・破棄したときのクレジットの通知先
struct BufferedRecvData {
    bytes: Vec<u8>,
    stream_id: WtStreamId,
    cmd_tx: mpsc::UnboundedSender<Command>,
}

impl BufferedRecvData {
    fn read(mut self) -> Vec<u8> {
        // ピアがクレジットを待っていても次の受信を待たず driver を起こす。
        self.notify_consumed(Some(self.stream_id));
        // データを渡したと同時に Drop 側の二重通知を防ぐ。
        std::mem::take(&mut self.bytes)
    }

    fn notify_consumed(&self, stream_id: Option<WtStreamId>) {
        if !self.bytes.is_empty() {
            let _ = self.cmd_tx.send(Command::RecvConsumed {
                stream_id,
                len: self.bytes.len() as u64,
            });
        }
    }
}

impl Drop for BufferedRecvData {
    fn drop(&mut self) {
        // 受信ハンドルの破棄と driver の enqueue が競合しても、チャネル自身が破棄する
        // データが通知する。破棄した分は他ストリームも使うセッション窓だけに戻す。
        self.notify_consumed(None);
    }
}

/// 送信待ちのデータ
struct PendingSend {
    /// 未送信のデータ
    data: Vec<u8>,
    /// `data` の何バイト目まで送信済みか
    offset: usize,
    /// このデータを送り終えたら FIN を送るか
    fin: bool,
    /// 送信完了 (capsule への変換完了) を知らせる reply
    reply: oneshot::Sender<Result<()>>,
}

/// ストリームごとの受信状態
struct StreamState {
    /// アプリへデータを渡すチャネル
    tx: mpsc::UnboundedSender<StreamPacket>,
    /// アプリが消費したバイト数 (受信ウィンドウの拡張に使う)
    consumed: u64,
}

/// WebTransport over HTTP/2 の driver
///
/// `Connection` と `WtSession` を所有し、H2 のイベントとアプリからのコマンドを
/// 単一のタスクで直列に処理する。
struct DriverState {
    io: H2Io<TlsStream>,
    connect_stream: StreamId,
    wt_session: WtSession,
    cmd_tx: mpsc::UnboundedSender<Command>,
    cmd_rx: mpsc::UnboundedReceiver<Command>,
    /// peer 起動の単方向受信ストリームを渡すチャネル
    uni_tx: mpsc::UnboundedSender<WtH2RecvStream>,
    /// peer 起動の双方向ストリームを渡すチャネル
    bi_tx: mpsc::UnboundedSender<(WtH2SendStream, WtH2RecvStream)>,
    datagrams: Arc<StdMutex<VecDeque<Vec<u8>>>>,
    receive_datagrams: bool,
    session_state: watch::Sender<WtSessionState>,
    /// peer の WT_CLOSE_SESSION が運んだ終了コードと理由
    peer_close: Arc<StdMutex<Option<PeerSessionClose>>>,
    streams: HashMap<WtStreamId, StreamState>,
    /// 送信待ちのデータ (ストリームごと、FIFO)
    pending_sends: HashMap<WtStreamId, VecDeque<PendingSend>>,
    /// `poll_output` から取り出してまだ HTTP/2 へ流していない WT 出力
    wt_out_pending: Vec<u8>,
    /// `wt_out_pending` の何バイト目まで HTTP/2 へ流したか
    wt_out_offset: usize,
    /// `WT_STOP_SENDING` を送ったストリーム (以降の受信データを破棄する)
    stop_sending_sent: HashSet<WtStreamId>,
    /// peer から `WT_STOP_SENDING` を受けたストリームの台帳 (ストリーム ID → エラーコード)
    ///
    /// 以降の送信を拒否し、未送信データを該当ストリームの終端として失敗させる。
    /// エラーコードは capsule が運んだ MOQT のコードであり、アプリへそのまま伝える
    /// (draft-ietf-webtrans-http2-16 §6.3)。
    /// エントリは削除せず、上限も設けない。WebTransport のストリーム ID は QUIC の識別子を
    /// 写したもので再利用されないため (draft-ietf-webtrans-http2-16 §5.2 が RFC 9000 §2.1 の
    /// 識別子を写すと定める) 誤判定は起きず、削除すると遅延した送信が `StreamClosed`
    /// (アプリは該当ストリームの終端と判別できず致命エラーとして扱う) に化けるためである。
    /// したがって本 map は peer が cancel したストリーム数に比例して増える。
    stop_sending_received: HashMap<WtStreamId, u64>,
    /// peer の STOP_SENDING の観測を MOQT 層へ流す sender
    stop_sending_tx: mpsc::UnboundedSender<StopSendingObserved>,
    /// アプリが読み取ったか破棄したバイト数 (セッション全体)
    session_consumed: u64,
    /// バッファ上限を超えて破棄した datagram の件数 (初回の破棄だけ warn に出す)
    dropped_datagrams: u64,
    /// 受信チャネルへ積んだがアプリがまだ使い始めていない単方向ストリームの件数
    uni_pending: Arc<AtomicUsize>,
    /// 受信チャネルへ積んだがアプリがまだ使い始めていない双方向ストリームの件数
    bi_pending: Arc<AtomicUsize>,
}

/// 終端済みストリームへの操作に対するエラーを作る
///
/// `error_code` が `Some` の場合は peer の STOP_SENDING で終端したストリームであり、
/// 該当ストリームだけの終端であることをアプリが判別できるように
/// [`TransportError::StreamReset`] にする。`None` は FIN / reset 済みなど STOP_SENDING
/// 以外で終端したストリームであり [`TransportError::StreamClosed`] にする。
fn stream_end_error(error_code: Option<u64>) -> TransportError {
    match error_code {
        Some(error_code) => TransportError::StreamReset { error_code },
        None => TransportError::StreamClosed,
    }
}

/// 初期ウィンドウの半分以上を補充できるときに広告する
///
/// varint の上限に達する最後の更新だけは半分未満でも広告する。
fn next_recv_max(initial: u64, consumed: u64, current: u64) -> Option<u64> {
    if initial == 0 {
        return None;
    }
    // 初期値も消費量も検証済みの受信上限 (最大 2^62-1) を超えない。
    let maximum = (initial + consumed).min(WT_MAX_VARINT);
    if maximum > current && (maximum - current >= initial.div_ceil(2) || maximum == WT_MAX_VARINT) {
        Some(maximum)
    } else {
        None
    }
}

/// CONNECT stream の clean な終了 (FIN) で peer close 情報が未設定なら既定値で記録する
///
/// draft-ietf-webtrans-http2-16 §3.4: 「A WebTransport session over HTTP/2 is terminated
/// when either endpoint closes the stream associated with the CONNECT request that
/// initiated the session.」§6.12: WT_CLOSE_SESSION は任意であり、送られない場合の
/// Application Error Code と理由は既定値の 0 と空文字列である。
/// ローカル起点の close (`ClosedLocally`) と接続エラー (`ConnectionFailed`) では記録しない。
/// 既に WT_CLOSE_SESSION で記録済みの場合はそのコードと理由を保持し、上書きしない。
fn record_clean_peer_close(
    session_state: WtSessionState,
    peer_close: &StdMutex<Option<PeerSessionClose>>,
) {
    if matches!(
        session_state,
        WtSessionState::ClosedLocally | WtSessionState::ConnectionFailed
    ) {
        return;
    }
    let mut guard = peer_close
        .lock()
        .expect("peer close info mutex must not be poisoned");
    if guard.is_none() {
        *guard = Some(PeerSessionClose {
            code: 0,
            reason: String::new(),
        });
    }
}

impl DriverState {
    /// driver のメインループ
    ///
    /// 終了時は必ずセッション状態を終了方向へ進める。ストリームを待っているタスクは
    /// この状態の変化かチャネルの閉鎖 (`ConnectionClosed`) で終了を観測する。
    async fn run(&mut self) {
        loop {
            tokio::select! {
                biased;
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            if !self.handle_command(cmd).await {
                                break;
                            }
                        }
                        // セッションが drop された
                        None => break,
                    }
                }
                event = self.io.next_event() => {
                    match event {
                        Ok(event) => {
                            match self.handle_event(event).await {
                                Ok(true) => {}
                                Ok(false) => break,
                                Err(e) => {
                                    tracing::warn!("WebTransport over HTTP/2 session failed: {e}");
                                    update_session_state(
                                        &self.session_state,
                                        WtSessionState::ConnectionFailed,
                                    );
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            tracing::debug!("HTTP/2 connection ended: {e}");
                            update_session_state(
                                &self.session_state,
                                WtSessionState::ConnectionFailed,
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    /// コマンドを処理し、ループを継続するかどうかを返す
    async fn handle_command(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::OpenUni { reply } => {
                let result = self
                    .wt_session
                    .open_uni_stream()
                    .map_err(TransportError::from)
                    .map(|stream_id| self.create_send_stream(stream_id, None));
                let _ = reply.send(result);
                true
            }
            Command::OpenBi { reply } => {
                let result = self
                    .wt_session
                    .open_bidi_stream()
                    .map_err(TransportError::from)
                    .map(|stream_id| {
                        let (send, recv) = self.create_stream(stream_id, true, None);
                        (send.expect("bidirectional stream has a send part"), recv)
                    });
                let _ = reply.send(result);
                true
            }
            Command::Send {
                stream_id,
                data,
                fin,
                reply,
            } => {
                // FIN / reset / peer の STOP_SENDING 済みのストリームへの送信は受け付けない。
                // 送信方向を閉じたストリーム (bidi は `WtSession` に残る) も含めるため、
                // 存在しないか送信できない場合を拒否する
                if self.stop_sending_received.contains_key(&stream_id)
                    || self
                        .wt_session
                        .stream(stream_id)
                        .is_none_or(|stream| !stream.can_send())
                {
                    let _ = reply.send(Err(self.closed_stream_error(stream_id)));
                    return true;
                }
                self.pending_sends
                    .entry(stream_id)
                    .or_default()
                    .push_back(PendingSend {
                        data,
                        offset: 0,
                        fin,
                        reply,
                    });
                self.flush_pending_sends();
                if !self.pump_and_flush().await {
                    return false;
                }
                true
            }
            Command::Reset {
                stream_id,
                error_code,
                reply,
            } => {
                // FIN / reset / peer の STOP_SENDING 済みのストリームへの reset は受け付けない
                // (`Command::Send` と同じ判定)。台帳に peer のコードがあれば `StreamReset`、
                // 無ければ `StreamClosed` を返す (どちらも `closed_stream_error` が決める)。
                if self.stop_sending_received.contains_key(&stream_id)
                    || self
                        .wt_session
                        .stream(stream_id)
                        .is_none_or(|stream| !stream.can_send())
                {
                    let _ = reply.send(Err(self.closed_stream_error(stream_id)));
                    return true;
                }
                // 未送信のデータを破棄し、待っている reply を失敗させる
                self.fail_pending_sends(stream_id);
                let result = match self.wt_session.reset_stream(stream_id, error_code) {
                    Ok(()) => {
                        if !self.pump_and_flush().await {
                            return false;
                        }
                        Ok(())
                    }
                    Err(e) => {
                        // 終端済みストリームへの reset など、アプリの後始末で起きる。
                        // ストリームが閉じている場合は `StreamClosed`、それ以外 (状態不正など) は
                        // 依存 crate のエラーを保つ
                        tracing::debug!(
                            "Failed to send WT_RESET_STREAM for stream {stream_id}: {e}"
                        );
                        if self.wt_session.stream(stream_id).is_none() {
                            Err(TransportError::StreamClosed)
                        } else {
                            Err(TransportError::from(e))
                        }
                    }
                };
                let _ = reply.send(result);
                true
            }
            Command::StopSending {
                stream_id,
                error_code,
            } => {
                match self.wt_session.stop_sending(stream_id, error_code) {
                    Ok(()) => {
                        self.stop_sending_sent.insert(stream_id);
                        if !self.pump_and_flush().await {
                            return false;
                        }
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Failed to send WT_STOP_SENDING for stream {stream_id}: {e}"
                        );
                    }
                }
                true
            }
            Command::RecvConsumed { stream_id, len } => {
                match self.consume_recv_data(stream_id, len) {
                    Ok(true) => self.pump_and_flush().await,
                    Ok(false) => true,
                    Err(e) => {
                        tracing::warn!("Failed to replenish WebTransport receive credit: {e}");
                        update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
                        false
                    }
                }
            }
            Command::SendDatagram { data, reply } => {
                let result = match self.wt_session.send_datagram(&data) {
                    Ok(()) => {
                        if self.pump_and_flush().await {
                            Ok(())
                        } else {
                            Err(TransportError::ConnectionClosed)
                        }
                    }
                    Err(e) => Err(TransportError::from(e)),
                };
                let failed = result.is_err();
                let _ = reply.send(result);
                if failed {
                    update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
                }
                !failed
            }
            Command::MaxDatagramSize { reply } => {
                let _ = reply.send(self.max_datagram_size());
                true
            }
            Command::ExportKeyingMaterial {
                label,
                context,
                output_len,
                reply,
            } => {
                let result = self.export_keying_material(&label, &context, output_len);
                let _ = reply.send(result);
                true
            }
            Command::Close {
                error_code,
                reason,
                reply,
            } => {
                let result = self.handle_close(error_code, &reason).await;
                let _ = reply.send(result);
                false
            }
        }
    }

    /// セッションをクローズする (draft-ietf-webtrans-http2-16 §6.12)
    ///
    /// `WT_CLOSE_SESSION` を送ったあと、CONNECT ストリームを END_STREAM で half-close する
    /// (MUST)。送信ウィンドウの枯渇で capsule が送り切れなかった場合は、呼び出し側が
    /// 「実際には送信されていない」ことを認識できるようエラーを返す。
    async fn handle_close(&mut self, error_code: u32, reason: &str) -> Result<()> {
        self.wt_session.close(error_code, reason)?;
        self.pump_wt_output()?;
        self.io.flush().await?;
        // RFC 9113 §6.9.1: 空 DATA + END_STREAM はフロー制御ウィンドウの空きが
        // 無くても送信できる
        self.io
            .conn
            .send_data(self.connect_stream, Vec::new(), true)?;
        self.io.flush().await?;
        if self.io.has_pending_send_data(self.connect_stream) {
            return Err(TransportError::ConnectionClosed);
        }
        Ok(())
    }

    /// H2 のイベントを処理し、ループを継続するかどうかを返す
    async fn handle_event(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::DataReceived {
                stream_id,
                data,
                end_stream,
            } if stream_id == self.connect_stream => {
                let len = u32::try_from(data.len())
                    .expect("HTTP/2 DATA payload always fits in u32 per RFC 9113");
                if let Err(e) = self.wt_session.feed(&data) {
                    return Err(self.abort_session_with_wt_error(e).await);
                }
                if let Err(e) = self.wt_session.process() {
                    return Err(self.abort_session_with_wt_error(e).await);
                }
                while let Some(event) = self.wt_session.poll_event() {
                    if !self.dispatch_wt_event(event).await? {
                        return Ok(false);
                    }
                }
                // WT_MAX_* の増加で送信ウィンドウが広がった場合に、滞留中の送信を再開する。
                // 受信した capsule の処理だけでは `Command::Send` が来るまで再開しないため、
                // 増加を反映した直後にも送信可能分を流す
                self.flush_pending_sends();

                // RFC 9113 §6.9.1: 受信した分の WINDOW_UPDATE を即座に返し、
                // 単一の CONNECT ストリーム上でピアが送り続けられるようにする
                if len > 0 {
                    self.io.conn.send_window_update(StreamId::Connection, len)?;
                    if !end_stream {
                        self.io.conn.send_window_update(self.connect_stream, len)?;
                    }
                }

                if !self.pump_and_flush().await {
                    return Ok(false);
                }

                if end_stream {
                    // CONNECT ストリームの終了はセッション終了である (§3.4)
                    tracing::info!("WebTransport session closed by peer: CONNECT stream ended");
                    // WT_CLOSE_SESSION を伴わない clean な終了は既定の code 0 / 空理由で記録する (§6.12)
                    record_clean_peer_close(*self.session_state.borrow(), &self.peer_close);
                    update_session_state(&self.session_state, WtSessionState::ClosedByPeer);
                    return Ok(false);
                }
                Ok(true)
            }
            Event::StreamReset {
                stream_id,
                error_code,
                ..
            } if stream_id == self.connect_stream => {
                // draft-ietf-webtrans-http2-16 §3.4: CONNECT ストリームの reset は
                // アプリケーション層の通知を伴わないセッション終了である
                tracing::warn!(
                    "WebTransport session terminated by CONNECT stream reset: {error_code:?}"
                );
                update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
                Ok(false)
            }
            Event::StreamClosed { stream_id } if stream_id == self.connect_stream => {
                tracing::info!("WebTransport session closed: CONNECT stream closed");
                // CONNECT stream の clean な終了も peer close として記録する (§3.4 / §6.12)
                record_clean_peer_close(*self.session_state.borrow(), &self.peer_close);
                update_session_state(&self.session_state, WtSessionState::ClosedByPeer);
                Ok(false)
            }
            Event::ConnectionError { error_code, reason } => {
                tracing::warn!("HTTP/2 connection error: {error_code:?}: {reason}");
                update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
                Err(TransportError::from(
                    shiguredo_http2::Error::connection_error(error_code, reason),
                ))
            }
            Event::GoawayReceived { error_code, .. } => {
                // draft-ietf-webtrans-http2-16 §6.13: GOAWAY は新しいセッションを
                // 作れなくする。既存セッションは継続できるため drain と同じ扱いにする
                tracing::info!("Received GOAWAY: {error_code:?}");
                update_session_state(&self.session_state, WtSessionState::Draining);
                Ok(true)
            }
            Event::WindowUpdateReceived { .. } | Event::SettingsReceived { .. } => {
                // 送信ウィンドウが開いた可能性があるため、待っていた出力を流す
                if !self.pump_and_flush().await {
                    return Ok(false);
                }
                Ok(true)
            }
            Event::DataDiscarded {
                stream_id,
                connection_window_consumed,
            } if stream_id == self.connect_stream && connection_window_consumed > 0 => {
                // RFC 9113 §6.9.1: 破棄した DATA の分も接続ウィンドウを補充する
                let increment = u32::try_from(connection_window_consumed)
                    .expect("discarded DATA always fits in u32 per RFC 9113");
                self.io
                    .conn
                    .send_window_update(StreamId::Connection, increment)?;
                self.io.flush().await?;
                Ok(true)
            }
            other => {
                tracing::debug!("Ignoring HTTP/2 event: {other:?}");
                Ok(true)
            }
        }
    }

    /// WT イベントを処理し、ループを継続するかどうかを返す
    async fn dispatch_wt_event(&mut self, event: WtEvent) -> Result<bool> {
        match event {
            WtEvent::StreamOpened {
                stream_id,
                bidirectional,
            } => {
                let queued = if bidirectional {
                    self.bi_pending.load(Ordering::Relaxed)
                } else {
                    self.uni_pending.load(Ordering::Relaxed)
                };
                if queued >= MAX_BUFFERED_STREAMS {
                    // draft-ietf-webtrans-http2-16 には draft-ietf-webtrans-http3-17 §4.6 に
                    // 相当する節が無く、WT_BUFFERED_STREAM_REJECTED の登録もない。ストリーム数は
                    // §4.2 / §6.7 の WT_MAX_STREAMS で制限するのが本来の手段だが、アプリが
                    // 受信しない間にチャネルへ無制限に積まないよう防御的上限を設け、H3 と同じ
                    // 32 ビットの値を WT_STOP_SENDING / WT_RESET_STREAM で通知する。
                    tracing::debug!(
                        stream_id,
                        queued,
                        max_buffered_streams = MAX_BUFFERED_STREAMS,
                        "Rejecting a WebTransport stream because the receive queue is full"
                    );
                    return Ok(self.reject_buffered_stream(stream_id, bidirectional).await);
                }
                let counter = if bidirectional {
                    Arc::clone(&self.bi_pending)
                } else {
                    Arc::clone(&self.uni_pending)
                };
                let (send, recv) = self.create_stream(
                    stream_id,
                    bidirectional,
                    Some(PendingStreamGuard::new(counter)),
                );
                if bidirectional {
                    let send = send.expect("bidirectional stream has a send part");
                    let _ = self.bi_tx.send((send, recv));
                } else {
                    let _ = self.uni_tx.send(recv);
                }
                Ok(true)
            }
            WtEvent::StreamData {
                stream_id,
                data,
                fin,
            } => {
                // FIN を伴わない空データはアプリに渡さない。受信バイト数が増えないため、
                // 受信窓だけではこの種の capsule がチャネルに滞留する件数を制限できない。
                if data.is_empty() && !fin {
                    return Ok(true);
                }
                let len = data.len() as u64;
                if self.stop_sending_sent.contains(&stream_id) {
                    // draft-ietf-moq-transport-23 §6.4.2.3: STOP_SENDING 後のデータは破棄する。
                    // draft-ietf-webtrans-http2-16 §6.5 / §6.6: 破棄したデータもセッション全体の
                    // 受信上限に算入されるが、このストリームの受信上限は増やしてはならない。
                    self.consume_recv_data(None, len)?;
                    if fin {
                        self.streams.remove(&stream_id);
                        self.stop_sending_sent.remove(&stream_id);
                    }
                    return Ok(true);
                }
                if let Some(state) = self.streams.get(&stream_id) {
                    let data = BufferedRecvData {
                        bytes: data,
                        stream_id,
                        cmd_tx: self.cmd_tx.clone(),
                    };
                    // ハンドルがすでに閉じていれば、送信に失敗したデータの Drop が通知する。
                    let _ = state.tx.send(StreamPacket::Data { data, fin });
                } else {
                    self.consume_recv_data(None, len)?;
                }
                if fin {
                    self.streams.remove(&stream_id);
                }
                Ok(true)
            }
            WtEvent::StreamReset {
                stream_id,
                error_code,
                reliable_size,
            } => {
                if let Some(state) = self.streams.remove(&stream_id) {
                    let _ = state.tx.send(StreamPacket::Reset {
                        error_code,
                        reliable_size,
                    });
                }
                self.stop_sending_sent.remove(&stream_id);
                Ok(true)
            }
            WtEvent::StopSending {
                stream_id,
                error_code,
            } => {
                // 送信側のストリームに対して peer が停止を要求した。未送信データを
                // 該当ストリームの終端として破棄し、以降の送信を拒否する
                tracing::debug!(
                    "Received WT_STOP_SENDING for stream {stream_id}: error_code={error_code:#x}"
                );
                self.stop_sending_received.insert(stream_id, error_code);
                self.fail_pending_sends(stream_id);
                // MOQT 層は cancel を該当する subscription / fetch の状態遷移に使う。
                // MOQT 層が receiver を drop 済みの場合は送信が失敗するが、driver の処理は
                // 継続する
                let _ = self.stop_sending_tx.send(StopSendingObserved {
                    stream_id,
                    error_code,
                });
                Ok(true)
            }
            WtEvent::DatagramReceived { data } => {
                if self.receive_datagrams {
                    // draft-ietf-webtrans-http3-17 §4.6 の上限に合わせて防御的に制限する。
                    // HTTP/2 では §5.1 / §6.11 がバッファできない datagram の破棄を許す。
                    let dropped = {
                        let mut datagrams = self
                            .datagrams
                            .lock()
                            .expect("datagram buffer mutex must not be poisoned");
                        if datagrams.len() < MAX_BUFFERED_DATAGRAMS {
                            datagrams.push_back(data);
                            false
                        } else {
                            true
                        }
                    };
                    if dropped {
                        if self.dropped_datagrams == 0 {
                            tracing::warn!(
                                max_buffered_datagrams = MAX_BUFFERED_DATAGRAMS,
                                "Dropping received WebTransport datagrams because the buffer is full"
                            );
                        }
                        self.dropped_datagrams += 1;
                    }
                }
                Ok(true)
            }
            WtEvent::SessionDraining => {
                tracing::info!("WebTransport session draining");
                update_session_state(&self.session_state, WtSessionState::Draining);
                Ok(true)
            }
            WtEvent::SessionClosed { error_code, reason } => {
                // draft-ietf-webtrans-http2-16 §6.12: WT_CLOSE_SESSION を受信したら
                // CONNECT ストリームを END_STREAM で閉じる (MUST)
                tracing::info!(
                    "WebTransport session closed by peer: error_code={error_code:#x}, reason={reason:?}"
                );
                // WT_CLOSE_SESSION の Application Error Code と理由を保持する。draft §6.12 は
                // この capsule を受信したらセッションを終了することを定めるため、この経路は
                // peer 起点である (自側の close は `WtSession::close` が送るのみで、
                // このイベントを発行しない)。
                // 自側の close 起点では peer close を記録しない。既に clean な終了などで
                // 記録済みの場合も、そのコードと理由を保持して上書きしない。
                if !matches!(
                    *self.session_state.borrow(),
                    WtSessionState::ClosedLocally | WtSessionState::ConnectionFailed
                ) {
                    let mut guard = self
                        .peer_close
                        .lock()
                        .expect("peer close info mutex must not be poisoned");
                    if guard.is_none() {
                        *guard = Some(PeerSessionClose {
                            code: u64::from(error_code),
                            reason,
                        });
                    }
                }
                update_session_state(&self.session_state, WtSessionState::ClosedByPeer);
                let _ = self
                    .io
                    .conn
                    .send_data(self.connect_stream, Vec::new(), true);
                let _ = self.io.flush().await;
                Ok(false)
            }
        }
    }

    /// ストリームの受信チャネルとハンドルを作る
    ///
    /// `bidirectional` が false の場合は受信専用の uni ストリームであり、
    /// `send` は `None` になる。受信ハンドルは常に作る (ローカルから開く送信専用の
    /// uni ストリームではこのメソッドを呼ばない)。
    fn create_stream(
        &mut self,
        stream_id: WtStreamId,
        bidirectional: bool,
        pending_guard: Option<Arc<PendingStreamGuard>>,
    ) -> (Option<WtH2SendStream>, WtH2RecvStream) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.streams
            .insert(stream_id, StreamState { tx, consumed: 0 });
        let recv_guard = pending_guard.as_ref().map(Arc::clone);
        let recv = WtH2RecvStream {
            stream_id,
            cmd_tx: self.cmd_tx.clone(),
            data_rx: rx,
            session_state: self.session_state.subscribe(),
            pending_guard: recv_guard,
            pending_fin: false,
            terminal: None,
        };
        let send = if bidirectional {
            Some(self.create_send_stream(stream_id, pending_guard))
        } else {
            None
        };
        (send, recv)
    }

    /// 送信ストリームのハンドルを作る
    fn create_send_stream(
        &self,
        stream_id: WtStreamId,
        pending_guard: Option<Arc<PendingStreamGuard>>,
    ) -> WtH2SendStream {
        WtH2SendStream {
            stream_id,
            cmd_tx: self.cmd_tx.clone(),
            session_state: self.session_state.subscribe(),
            pending_guard,
        }
    }

    /// 消費した分だけ受信上限を増やし、新しい広告を積んだかを返す
    ///
    /// draft-ietf-webtrans-http2-16 §6.5 / §6.6 の上限は累積値である。初期値に
    /// 消費量を足した絶対値を使い、アプリに滞留するデータを初期ウィンドウ内に保つ。
    /// draft の改訂によって仕様が変わる可能性がある。
    fn consume_recv_data(&mut self, stream_id: Option<WtStreamId>, len: u64) -> Result<bool> {
        // `process` が同じ HTTP/2 DATA 内の WT_CLOSE_SESSION を先に処理していることがある。
        if len == 0 || self.wt_session.state() == RawWtSessionState::Closed {
            return Ok(false);
        }
        self.session_consumed += len;
        let mut updated = false;
        if let Some(maximum) = next_recv_max(
            self.wt_session.config().initial_max_data,
            self.session_consumed,
            self.wt_session.flow_control().recv_max(),
        ) {
            self.wt_session.send_max_data(maximum)?;
            updated = true;
        }

        let Some(stream_id) = stream_id else {
            return Ok(updated);
        };
        // FIN や reset と消費通知の到着順は独立している。終端後はセッション窓だけ補充する。
        let Some(state) = self.streams.get_mut(&stream_id) else {
            return Ok(updated);
        };
        let Some(stream) = self.wt_session.stream(stream_id) else {
            return Ok(updated);
        };
        if !stream.can_recv() || self.stop_sending_sent.contains(&stream_id) {
            return Ok(updated);
        }
        state.consumed += len;
        let config = self.wt_session.config();
        let initial = if !stream.is_bidirectional() {
            config.initial_max_stream_data_uni
        } else if wt_stream_id::is_client_initiated(stream_id) {
            config.initial_max_stream_data_bidi_local
        } else {
            config.initial_max_stream_data_bidi_remote
        };
        if let Some(maximum) = next_recv_max(initial, state.consumed, stream.recv_max()) {
            self.wt_session.send_max_stream_data(stream_id, maximum)?;
            updated = true;
        }
        Ok(updated)
    }

    /// 送信待ちのデータを送信ウィンドウの空きに応じて送る
    ///
    /// 本メソッドを呼ぶのは [`Command::Send`] の処理と、受信した `WT_MAX_*` の処理後である。
    /// 増加した送信ウィンドウを反映した直後に呼ぶことで、滞留したデータを次の
    /// `Command::Send` を待たずに送る。
    fn flush_pending_sends(&mut self) {
        let stream_ids: Vec<WtStreamId> = self.pending_sends.keys().copied().collect();
        for stream_id in stream_ids {
            if self.wt_session.stream(stream_id).is_none() {
                // FIN / reset 済みのストリームに残ったデータは送れない
                self.fail_pending_sends(stream_id);
                continue;
            }
            while let Some(front) = self
                .pending_sends
                .get(&stream_id)
                .and_then(|queue| queue.front())
            {
                let session_available = self.wt_session.flow_control().send_available();
                let stream_available = self
                    .wt_session
                    .stream(stream_id)
                    .map_or(0, |stream| stream.send_available());
                let available = session_available.min(stream_available);
                let remaining = front.data.len() - front.offset;
                let empty_fin = remaining == 0 && front.fin;
                if available == 0 && !empty_fin {
                    break;
                }
                let take = (available as usize).min(remaining);
                let (chunk, is_last, send_fin) = {
                    let front = self
                        .pending_sends
                        .get_mut(&stream_id)
                        .and_then(|queue| queue.front_mut())
                        .expect("front was checked above");
                    let end = front.offset + take;
                    let chunk = front.data[front.offset..end].to_vec();
                    front.offset = end;
                    let is_last = front.offset == front.data.len();
                    (chunk, is_last, is_last && front.fin)
                };
                match self
                    .wt_session
                    .send_stream_data(stream_id, &chunk, send_fin)
                {
                    Ok(()) => {
                        if is_last {
                            let pending = self
                                .pending_sends
                                .get_mut(&stream_id)
                                .and_then(|queue| queue.pop_front())
                                .expect("front was checked above");
                            let _ = pending.reply.send(Ok(()));
                        }
                    }
                    Err(e) => {
                        let pending = self
                            .pending_sends
                            .get_mut(&stream_id)
                            .and_then(|queue| queue.pop_front())
                            .expect("front was checked above");
                        let _ = pending.reply.send(Err(TransportError::from(e)));
                    }
                }
                if self
                    .pending_sends
                    .get(&stream_id)
                    .is_some_and(VecDeque::is_empty)
                {
                    self.pending_sends.remove(&stream_id);
                    break;
                }
            }
        }
    }

    /// `pending_sends` の未送信データを、そのストリームの終端理由で失敗させる
    fn fail_pending_sends(&mut self, stream_id: WtStreamId) {
        if let Some(queue) = self.pending_sends.remove(&stream_id) {
            for pending in queue {
                let _ = pending.reply.send(Err(self.closed_stream_error(stream_id)));
            }
        }
    }

    /// 終端済みストリームへの操作を拒否するときのエラーを返す
    ///
    /// 台帳に載っていれば peer の STOP_SENDING による終端 (`StreamReset`)、載っていなければ
    /// FIN / reset による終端 (`StreamClosed`) になる。写像の規則は [`stream_end_error`] を
    /// 参照する。
    fn closed_stream_error(&self, stream_id: WtStreamId) -> TransportError {
        stream_end_error(self.stop_sending_received.get(&stream_id).copied())
    }

    /// WT の出力を HTTP/2 の DATA として送信可能な分だけ流す
    fn pump_wt_output(&mut self) -> Result<()> {
        while let Some(out) = self.wt_session.poll_output() {
            if self.wt_out_offset == self.wt_out_pending.len() {
                self.wt_out_pending.clear();
                self.wt_out_offset = 0;
            }
            self.wt_out_pending.extend(out);
        }
        if self.wt_out_offset == self.wt_out_pending.len() {
            return Ok(());
        }
        // 送信バッファに滞留データがある間は追加しない (固定容量 65535 の超過を避ける)
        if self.io.has_pending_send_data(self.connect_stream) {
            return Ok(());
        }
        let mut sent = self.wt_out_offset;
        while sent < self.wt_out_pending.len() {
            let end = (sent + WT_SEND_CHUNK_SIZE).min(self.wt_out_pending.len());
            let chunk = self.wt_out_pending[sent..end].to_vec();
            self.io.conn.send_data(self.connect_stream, chunk, false)?;
            sent = end;
            if self.io.has_pending_send_data(self.connect_stream) {
                break;
            }
        }
        self.wt_out_offset = sent;
        if self.wt_out_offset == self.wt_out_pending.len() {
            self.wt_out_pending.clear();
            self.wt_out_offset = 0;
        }
        Ok(())
    }

    /// WT の出力を流して TCP まで書き出す
    ///
    /// 失敗した場合はセッションを終了として扱い、false を返す。
    async fn pump_and_flush(&mut self) -> bool {
        if let Err(e) = self.pump_wt_output() {
            tracing::warn!("Failed to serialize WebTransport output: {e}");
            update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
            return false;
        }
        if let Err(e) = self.io.flush().await {
            tracing::debug!("Failed to write HTTP/2 output: {e}");
            update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
            return false;
        }
        true
    }

    /// バッファ上限を超えたストリームを WT_BUFFERED_STREAM_REJECTED で拒否する
    ///
    /// draft-ietf-webtrans-http2-16 には draft-ietf-webtrans-http3-17 §4.6 に相当する
    /// バッファ上限の MUST も WT_BUFFERED_STREAM_REJECTED の登録も無い。ストリーム数は
    /// §4.2 / §6.7 の WT_MAX_STREAMS で制限する。ここではアプリが受信しない間に
    /// チャネルへ無制限に積まないための防御的上限として、H3 と同じ 32 ビットの値を
    /// §6.3 の WT_STOP_SENDING と §6.2 の WT_RESET_STREAM で通知する。
    async fn reject_buffered_stream(&mut self, stream_id: WtStreamId, bidirectional: bool) -> bool {
        let error_code = WT_BUFFERED_STREAM_REJECTED;
        match self.wt_session.stop_sending(stream_id, error_code) {
            Ok(()) => {
                self.stop_sending_sent.insert(stream_id);
            }
            Err(e) => {
                tracing::debug!(
                    "Failed to send WT_STOP_SENDING for rejected stream {stream_id}: {e}"
                );
            }
        }
        if bidirectional && let Err(e) = self.wt_session.reset_stream(stream_id, error_code) {
            tracing::debug!("Failed to send WT_RESET_STREAM for rejected stream {stream_id}: {e}");
        }
        self.pump_and_flush().await
    }

    /// WT のセッションエラーでセッションを中断する
    ///
    /// draft-ietf-webtrans-http2-16 §3.4 / §11.3: セッションエラーは CONNECT ストリームの
    /// RST_STREAM で伝える。エラーコードが特定できる場合は RST_STREAM を送ってから返す。
    async fn abort_session_with_wt_error(&mut self, error: WtError) -> TransportError {
        if let Some(code) = wt_http2_error_code(error.kind())
            && self.io.conn.reset_stream(self.connect_stream, code).is_ok()
        {
            let _ = self.io.flush().await;
        }
        update_session_state(&self.session_state, WtSessionState::ConnectionFailed);
        TransportError::from(error)
    }

    /// 送信可能な最大 datagram サイズ (MOQT メッセージ全体の長さ) を返す
    ///
    /// draft-ietf-webtrans-overview-14 §4.2 の「get maximum datagram size」に対応する。
    /// HTTP/2 には datagram の最大サイズを定める仕様が無いため、ピアの
    /// `SETTINGS_MAX_FRAME_SIZE` から DATAGRAM capsule のヘッダー長を引いた値を返す。
    /// セッションが datagram を送れない状態 (終了・drain) の場合は `None`。
    fn max_datagram_size(&self) -> Option<usize> {
        if session_policy(*self.session_state.borrow()).reject_datagrams {
            return None;
        }
        max_datagram_payload_for_frame(self.io.remote_settings().max_frame_size().get())
    }

    /// TLS keying material exporter で WebTransport セッション用の鍵素材を導出する
    ///
    /// draft-ietf-webtrans-http2-16 §5.3 のとおり、ラベルは `EXPORTER-WebTransport`、
    /// コンテキストは CONNECT stream ID (Session ID) とアプリの label / context を
    /// シリアライズした WebTransport Exporter Context にする。TLS 接続は driver が
    /// 所有する `tokio_rustls::client::TlsStream` から rustls の公開 API で参照する。
    fn export_keying_material(
        &self,
        label: &[u8],
        context: &[u8],
        output_len: usize,
    ) -> Result<Vec<u8>> {
        if output_len == 0 {
            return Err(TransportError::InvalidState(
                "TLS exporter output length must not be zero".to_string(),
            ));
        }
        let session_id = u64::from(self.connect_stream.as_u32());
        let exporter_context = shiguredo_http2::webtransport::exporter::serialize_exporter_context(
            session_id, label, context,
        )?;
        let mut output = vec![0u8; output_len];
        self.io
            .stream
            .get_ref()
            .1
            .export_keying_material(
                &mut output[..],
                b"EXPORTER-WebTransport",
                Some(&exporter_context),
            )
            .map_err(|e| {
                TransportError::Internal(format!("TLS keying material exporter failed: {e}"))
            })?;
        Ok(output)
    }
}

/// セッション終了系の `WtErrorKind` を HTTP/2 のエラーコードへ対応付ける
///
/// draft-ietf-webtrans-http2-16 §3.4 / §11.3: セッションエラーは CONNECT ストリームの
/// RST_STREAM で伝える。対応するコードが無い場合は `None` を返し、RST_STREAM を送らない。
fn wt_http2_error_code(kind: WtErrorKind) -> Option<ErrorCode> {
    match kind {
        WtErrorKind::StreamStateError => Some(ErrorCode::WtStreamStateError),
        WtErrorKind::FlowControlError => Some(ErrorCode::WtFlowControlError),
        WtErrorKind::SessionStateError => Some(ErrorCode::WtError),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
