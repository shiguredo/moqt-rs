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
    WtSessionState, session_policy, update_session_state, wait_until_terminated,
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
    /// `reliable_size` が `Some` の場合は [`TransportError::Unsupported`] を返す。
    /// `WT_RESET_STREAM` capsule は Reliable Size を運ばないため、RESET_STREAM_AT 相当は
    /// この transport では実装しない。reply が既に完成している場合は reply の結果を
    /// 先に返す点も [`Self::send`] と同じである。
    pub async fn reset(&mut self, error_code: u64, reliable_size: Option<u64>) -> Result<()> {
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
    /// 直近のデータに付いていた FIN をまだアプリへ返していない
    pending_fin: bool,
    /// FIN / reset を返し終えた終端 (以降は同じ値を返す)
    terminal: Option<RequestStreamEnd>,
}

impl WtH2RecvStream {
    /// データまたは終端を 1 つ受信する
    ///
    /// セッション終了を観測した場合は受信を待たずに `ConnectionClosed` を返す
    /// (受信ループを永久に待たせない)。
    pub async fn recv_chunk(&mut self) -> Result<RecvChunk> {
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
                    .map(|stream_id| self.create_send_stream(stream_id));
                let _ = reply.send(result);
                true
            }
            Command::OpenBi { reply } => {
                let result = self
                    .wt_session
                    .open_bidi_stream()
                    .map_err(TransportError::from)
                    .map(|stream_id| {
                        let (send, recv) = self.create_stream(stream_id, true);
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
                let (send, recv) = self.create_stream(stream_id, bidirectional);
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
                    self.datagrams
                        .lock()
                        .expect("datagram buffer mutex must not be poisoned")
                        .push_back(data);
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
                *self
                    .peer_close
                    .lock()
                    .expect("peer close info mutex must not be poisoned") =
                    Some(PeerSessionClose {
                        code: u64::from(error_code),
                        reason,
                    });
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
    ) -> (Option<WtH2SendStream>, WtH2RecvStream) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.streams
            .insert(stream_id, StreamState { tx, consumed: 0 });
        let recv = WtH2RecvStream {
            stream_id,
            cmd_tx: self.cmd_tx.clone(),
            data_rx: rx,
            session_state: self.session_state.subscribe(),
            pending_fin: false,
            terminal: None,
        };
        let send = if bidirectional {
            Some(self.create_send_stream(stream_id))
        } else {
            None
        };
        (send, recv)
    }

    /// 送信ストリームのハンドルを作る
    fn create_send_stream(&self, stream_id: WtStreamId) -> WtH2SendStream {
        WtH2SendStream {
            stream_id,
            cmd_tx: self.cmd_tx.clone(),
            session_state: self.session_state.subscribe(),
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
mod tests {
    use super::*;

    /// Extended CONNECT の必須フィールドが設定される
    #[test]
    fn build_connect_headers_sets_extended_connect_fields() {
        let headers = build_connect_headers("relay.example.com:4443", "/path?x=1")
            .expect("構築に成功すること");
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
            let headers =
                vec![HeaderField::new(b"wt-protocol", value).expect("構築に成功すること")];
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
                    let session =
                        accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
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
                    let session =
                        accept_wt_connect(&mut io, &wt_config, stream_id, &headers).await?;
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
        shiguredo_moqt::stream::encode_control_stream_setup(
            &setup,
            DEFAULT_MAX_CONTROL_MESSAGE_SIZE,
        )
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
                            let fetch = session.open_uni_stream().map_err(|e| {
                                format!("failed to open the FETCH_HEADER stream: {e}")
                            })?;
                            // 型 varint と後続バイトを同じ WT_STREAM capsule で送る
                            session
                                .send_stream_data(fetch, &early_fetch_header_bytes(), true)
                                .map_err(|e| {
                                    format!("failed to send the FETCH_HEADER stream: {e}")
                                })?;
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
                                    let _ = observed.send(EarlyUniStreamObservation::StopSending {
                                        error_code,
                                    });
                                }
                            }
                            WtEvent::SessionClosed { error_code, .. } => {
                                client_closed = true;
                                if scenario == EarlyUniStreamScenario::UnknownStreamType
                                    && let Some(observed) = observed.take()
                                {
                                    let _ =
                                        observed.send(EarlyUniStreamObservation::SessionClosed {
                                            error_code,
                                        });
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
                        let wt_protocol = shiguredo_http2::webtransport::serialize_wt_protocol(
                            protocol.as_bytes(),
                        )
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
        let (addr, server) =
            spawn_connect_only_server(false, 200, Some(crate::MOQT_PROTOCOL)).await;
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
                            if let FlowControlProbe::StreamDataIncreaseBidiLocal {
                                increase, ..
                            } = probe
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
                                            connect_stream.ok_or("connect stream is not established")?,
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
                                            connect_stream.ok_or("connect stream is not established")?,
                                            shiguredo_http2::webtransport::Capsule::WtMaxStreamData {
                                                stream_id,
                                                maximum: raw,
                                            },
                                        )
                                        .await?;
                                    }
                                    FlowControlProbe::StreamDataUpdatedUni {
                                        increase,
                                        raw,
                                        ..
                                    } if !bidirectional && target_stream.is_none() => {
                                        target_stream = Some(stream_id);
                                        session.send_max_stream_data(stream_id, increase).map_err(
                                            |e| format!("send_max_stream_data failed: {e}"),
                                        )?;
                                        pump_server_output(
                                            &mut io,
                                            session,
                                            connect_stream
                                                .ok_or("connect stream is not established")?,
                                        )
                                        .await?;
                                        send_raw_capsule(
                                            &mut io,
                                            connect_stream.ok_or("connect stream is not established")?,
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
                                            let _ =
                                                observed.send(FlowControlObservation::Streams(2));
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
                                    let _ = observed
                                        .send(FlowControlObservation::Data(received.clone()));
                                }
                            }
                            FlowControlProbe::StreamDataIncreaseBidiLocal { .. } => {
                                // 受信データ観測で観測結果を送り、接続は自発的に閉じない
                                // (テスト側の session drop で閉じる)。take で 2 回目の送信を防ぐ。
                                // ループを続けるため received は move せず clone を送る
                                if let Some(observed) = observed.take() {
                                    let _ = observed
                                        .send(FlowControlObservation::Data(received.clone()));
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
            FlowControlProbe::StreamDataUni { .. }
            | FlowControlProbe::StreamDataUpdatedUni { .. } => {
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
                    let bidirectional =
                        matches!(probe, FlowControlProbe::StreamsIncreaseBidi { .. });
                    let result =
                        tokio::time::timeout(std::time::Duration::from_millis(200), async {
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
        validate_wt_application_error_code(u64::from(u32::MAX))
            .expect("32 ビット上限は受理すること");
    }
}
