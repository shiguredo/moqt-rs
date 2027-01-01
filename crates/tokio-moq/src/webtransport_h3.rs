//! WebTransport over HTTP/3 クライアント実装
//!
//! tobi-quic + shiguredo_http3 (Sans I/O) を使い WebTransport セッションを確立する。
//! 節番号は特記しない限り draft-ietf-webtrans-http3-16 を参照する。SETTINGS の codepoint と
//! 版選択は draft-ietf-webtrans-http3-17 に対応し、依存する shiguredo_http3 の `Draft17` を使う。
//!
//! publisher (datagram 送信) と subscriber (datagram 受信 + 受信ストリーム accept) の
//! 双方が利用する union API を提供する。
//!
//! 本モジュールはクライアント実装であり、サーバ側専用の要件 (非対応リソースへの 405 応答など)
//! や、未実装の任意要件 (応答前の optimistic capsule 送信) は対象外とする。
//! 対象外の詳細は `WtClient::connect` / `WtSession::close` のコメントを参照。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;
use shiguredo_http3::event::WebTransportEvent;
use shiguredo_http3::webtransport::ApplicationErrorCode;
use shiguredo_http3::webtransport::ErrorCode as WtErrorCode;
use shiguredo_http3::webtransport::capsule::Capsule;
use shiguredo_http3::webtransport::connect::ConnectRequest;
use shiguredo_http3::webtransport::stream::{
    ClassifiedUniStream, StreamHeader, StreamHeaderDecodeError, classify_uni_stream_checked,
};
use shiguredo_http3::{ClientConnection, ErrorCode as H3ErrorCode, Event, Settings as H3Settings};
use shiguredo_moqt::session::types::RequestStreamEnd;
use tobi_quic::SendStream;
use tobi_quic::{Client, Connect, IoConfig};

use crate::quic::tobi::RecvStream as QuicRecvStream;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;

use crate::error::{Result, TransportError};
use crate::transport::PeerSessionClose;
use crate::webtransport::{
    MAX_BUFFERED_DATAGRAMS, MAX_BUFFERED_STREAMS, MoqtCloseCode, WT_BUFFERED_STREAM_REJECTED,
    WtSessionState, session_policy, update_session_state, wait_until_terminated,
};

/// WebTransport over HTTP/3 の ALPN プロトコル識別子 (RFC 9114 §3.1)
///
/// rustls の設定には ALPN を明示する必要があるため、開発用経路でも同じ値を設定する。
const H3_ALPN: &[u8] = b"h3";

// ---------------------------------------------------------------------------
// クライアント設定
// ---------------------------------------------------------------------------

/// WebTransport クライアント設定
pub struct ClientConfig {
    /// 接続先のアドレス
    pub remote_addr: SocketAddr,
    /// SNI / 証明書検証に使うサーバー名 (ポートを含まない)
    pub server_name: String,
    /// WebTransport CONNECT の `:authority` に使う値 (URL の authority)
    ///
    /// URL でポートを省略した場合はポートを含まない。
    pub authority: String,
    /// 検証に使う CA 証明書 (PEM)
    ///
    /// 指定した場合はこの CA 証明書だけをルートとして検証する。指定しない場合は
    /// OS のシステムルートストアで検証する。
    pub ca_cert_pem: Option<String>,
    /// 証明書検証を無効化する (開発用)
    ///
    /// `insecure()` でだけ true になる。true の場合は CA 証明書もシステムルートも使わない。
    pub disable_cert_validation: bool,
    /// HTTP/3 の SETTINGS
    pub h3_settings: H3Settings,
    /// datagram 継続受信のバックグラウンドタスクを起動するか
    ///
    /// subscriber (datagram 受信側) のみ `true` にする。publisher は datagram を
    /// 送信するだけで受信しないため `false` のままとし、未消費の datagram が
    /// HTTP/3 接続状態に蓄積し続けることや、不要なポーリングを避ける。
    pub receive_datagrams: bool,
}

/// WtH3 のクライアント SETTINGS を構築する
///
/// draft-ietf-webtrans-http3-17 §3.1 / §9.2: draft-17 の codepoint (`0x20b8933b`) だけを
/// 広告する。旧 codepoint (`0x2c7cf000`) は広告しない。
pub(crate) fn wt_h3_settings() -> shiguredo_http3::webtransport::Settings {
    shiguredo_http3::webtransport::Settings::new()
        .wt_enabled_draft17(shiguredo_http3::VarInt::from_static(1))
}

impl ClientConfig {
    /// 既定値でクライアント設定を作る
    ///
    /// 証明書検証は有効 (CA 証明書を指定しなければ OS のシステムルートストアを使う) で、
    /// datagram の受信は無効で初期化する。
    pub fn new(remote_addr: SocketAddr, server_name: impl Into<String>) -> Self {
        let server_name = server_name.into();
        Self {
            remote_addr,
            // 既定では SNI と同じ値を `:authority` に使う (ポート無し)
            authority: server_name.clone(),
            server_name,
            ca_cert_pem: None,
            disable_cert_validation: false,
            h3_settings: H3Settings::default(),
            receive_datagrams: false,
        }
    }

    /// WebTransport CONNECT の `:authority` を設定する
    ///
    /// draft-ietf-webtrans-http3-16 §3.2 は拡張 CONNECT で `:authority` と `:path` を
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

    /// WebTransport をクライアントとして有効にする
    ///
    /// 受け取った `Settings` をそのまま `enable_webtransport_client` に渡す。どの
    /// `SETTINGS_WT_ENABLED` の codepoint を広告するか (どの draft 版に対応するか) は
    /// 呼び出し側の責務であり、本メソッドでは版を選ばない。draft-17 だけに対応する場合は
    /// `Settings::new().wt_enabled_draft17(VarInt::from_static(1))` を渡す。
    pub fn enable_webtransport(mut self, wt: shiguredo_http3::webtransport::Settings) -> Self {
        self.h3_settings = self.h3_settings.enable_webtransport_client(wt);
        self
    }

    /// datagram 継続受信タスクを有効化する (subscriber 側で使用)
    pub fn receive_datagrams(mut self) -> Self {
        self.receive_datagrams = true;
        self
    }
}

// ---------------------------------------------------------------------------
// HTTP/3 接続状態 (Sans I/O ラッパー)
// ---------------------------------------------------------------------------

/// h3 層へ入力を流した結果と、その結果発行されたイベント
///
/// h3 層は入力を処理する途中でイベントをキューへ積んでからエラーを返すことがある
/// (CONNECT stream に `WT_CLOSE_SESSION` の DATA と、終了後の追加 DATA が同じチャンクで
/// 届くと、`SessionClosed` を積んだ後に H3_MESSAGE_ERROR を返す)。
/// そのためエラーとイベントを別々に運び、エラーでもイベントを処理できるようにする。
///
/// エラーは `TransportError` に畳まず h3 層の [`shiguredo_http3::Error`] のまま運ぶ。
/// RFC 9114 §8 の接続エラー (接続を閉じる) とストリームエラー (そのストリームだけを
/// 止める) を variant で切り分ける必要があるためである (`connection_error_code`)。
struct H3FeedOutcome {
    /// h3 層へ入力を流した結果
    result: std::result::Result<(), shiguredo_http3::Error>,
    /// h3 層が発行したイベント (drain に失敗した場合は空)
    events: Vec<Event>,
}

struct ClientConnectionState {
    h3_conn: ClientConnection,
    /// バックグラウンドのイベント処理後も、購読処理が取り出すまで保持する datagram
    received_datagrams: Vec<Vec<u8>>,
    /// バッファ上限を超えて破棄した datagram の件数 (初回の破棄だけ warn に出す)
    dropped_datagrams: u64,
}

impl ClientConnectionState {
    fn new(settings: H3Settings) -> Self {
        Self {
            h3_conn: ClientConnection::new(settings),
            received_datagrams: Vec::new(),
            dropped_datagrams: 0,
        }
    }

    /// h3 層へストリームデータを流し、流した結果と drain したイベントを返す
    ///
    /// feed がエラーでも drain する (理由は [`H3FeedOutcome`] を参照)。
    fn feed_stream_and_drain(&mut self, id: u64, data: &[u8], fin: bool) -> H3FeedOutcome {
        let result = self.h3_conn.feed_stream(id, data, fin);
        self.drain_after(result)
    }

    /// QUIC からストリームの RESET_STREAM を受けたことを h3 層へ伝える
    ///
    /// h3 層は Sans I/O のため、I/O 層が通知しないと RESET_STREAM を処理できない。
    /// CONNECT stream の RESET_STREAM はセッション終了であり (draft-ietf-webtrans-http3-16 §6)、
    /// h3 層は `WebTransportEvent::SessionClosed` を発火する。
    /// `stream_reset` の `final_size` (RFC 9000 §19.4 の Final Size) は、h3 層が
    /// セッション終了の判定に使わないため常に 0 を渡す。
    fn process_stream_reset(&mut self, id: u64, error_code: u64) -> H3FeedOutcome {
        let result = self.h3_conn.stream_reset(id, error_code, 0);
        self.drain_after(result)
    }

    /// QUIC からストリームの STOP_SENDING を受けたことを h3 層へ伝える
    ///
    /// h3 層は Sans I/O のため、I/O 層が通知しないと STOP_SENDING を処理できない
    /// (draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams))。h3 層は登録済みの
    /// WebTransport ストリームに対して `WebTransportEvent::StreamStopSending` を、
    /// それ以外には汎用の `Event::StopSending` を発火する。本実装は
    /// `register_local_wt_stream` を呼ばないため実際には後者になるが、送信データの破棄と
    /// QPACK の Stream Cancellation という h3 層側の処理はどちらでも行われる。
    /// 本実装はフレーム観測でコードを既に持つため、これらのイベントは h3 層の状態更新として
    /// drain して捨てる。
    fn process_stop_sending(&mut self, id: u64, error_code: u64) -> H3FeedOutcome {
        let result = self.h3_conn.stop_sending(id, error_code);
        self.drain_after(result)
    }

    /// h3 層へ入力を流した結果を保ったままイベントを取り出す
    ///
    /// 入力がエラーでもイベントは取り出す。drain 自体がエラーになった場合もイベントを
    /// 取得できないため空を返すが、そのエラーは接続エラーであり得る (`drain_events` は
    /// QPACK のブロック解除を試み、その過程で `Error::ConnectionError` を返す) ため捨てない。
    ///
    /// drain のエラーが接続エラーなら、入力側のエラーより優先して結果にする。接続エラーを
    /// 見落とすと接続を閉じないままクローズ判断を落とすためであり、入力のストリームエラーを
    /// 返すより目的に合う。依存 crate は接続エラーを記録すると以降の入力を処理しないため、
    /// 入力が先にエラーになっている場合がほとんどであり、この優先は通常到達しない防御である。
    fn drain_after(
        &mut self,
        result: std::result::Result<(), shiguredo_http3::Error>,
    ) -> H3FeedOutcome {
        match self.drain_events() {
            Ok(events) => H3FeedOutcome { result, events },
            Err(drain_error) => {
                tracing::warn!("Failed to drain HTTP/3 events: {drain_error}");
                // 接続エラーは接続を閉じる判断に必要なので、入力側のエラーより優先する
                let result = if connection_error_code(&drain_error).is_some() {
                    Err(drain_error)
                } else {
                    result.or(Err(drain_error))
                };
                H3FeedOutcome {
                    result,
                    events: Vec::new(),
                }
            }
        }
    }

    /// h3 層のイベントを取り出し、datagram は購読処理用に保持する
    ///
    /// 受信タスクがイベントを先に処理しても payload を失わないよう、同じロック保持中に
    /// datagram を分離する。CONNECT 応答で確立前の datagram が解放される経路もここを通る。
    /// 失敗は h3 層のエラーをそのまま返す。`Error::ConnectionError` であり得るため、呼び出し側は
    /// 接続エラーとして切り分けられる (`connection_error_code`)。
    fn drain_events(&mut self) -> std::result::Result<Vec<Event>, shiguredo_http3::Error> {
        let mut events = Vec::new();
        for event in self.h3_conn.drain_events()? {
            match event {
                Event::WebTransport(WebTransportEvent::Datagram { payload, .. }) => {
                    // draft-ietf-webtrans-http3-17 §4.6: 「When the number of buffered datagrams is
                    // exceeded, a datagram MUST be dropped.」受信ループは直ちに取り出すため、
                    // これはアプリが取り出さない異常時にメモリを抑える防御的上限である。
                    if self.received_datagrams.len() < MAX_BUFFERED_DATAGRAMS {
                        self.received_datagrams.push(payload);
                    } else {
                        if self.dropped_datagrams == 0 {
                            tracing::warn!(
                                max_buffered_datagrams = MAX_BUFFERED_DATAGRAMS,
                                "Dropping received WebTransport datagrams because the buffer is full"
                            );
                        }
                        self.dropped_datagrams += 1;
                    }
                }
                event => events.push(event),
            }
        }
        Ok(events)
    }

    /// 購読処理へ未配送の datagram を受信順で一度だけ取り出す
    fn take_datagrams(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.received_datagrams)
    }

    /// h3 層のイベントを入力なしで取り出し、結果を [`H3FeedOutcome`] の形に揃える
    ///
    /// h3 層へ入力を流さずにイベントを取り出す経路 (セッション確立時の CONNECT レスポンス
    /// 待ち) が使う。`drain_events` のエラーは入力のエラーと同じく接続エラーであり得る
    /// (h3 層は接続エラーを記録すると以降の drain でも同じエラーを返す) ため、入力の結果と
    /// 同じ形にして [`process_h3_outcome`] へ通せるようにする。
    fn drain_events_outcome(&mut self) -> H3FeedOutcome {
        match self.drain_events() {
            Ok(events) => H3FeedOutcome {
                result: Ok(()),
                events,
            },
            Err(error) => H3FeedOutcome {
                result: Err(error),
                events: Vec::new(),
            },
        }
    }

    /// QUIC DATAGRAM のペイロードを h3 層へ流し、流した結果と drain したイベントを返す
    ///
    /// 扱いは `feed_stream_and_drain` と同じである。
    fn feed_datagram(&mut self, data: &[u8]) -> H3FeedOutcome {
        let result = self.h3_conn.feed_datagram(data);
        self.drain_after(result)
    }
}

// ---------------------------------------------------------------------------
// セッション状態
// ---------------------------------------------------------------------------

// セッション状態 (`WtSessionState`) と、状態から動作を決める純関数 (`session_policy` /
// `update_session_state`) は HTTP/2 実装と共有するため `crate::webtransport` に置く。

/// h3 層へ入力を流した結果が接続エラーかどうかを切り分ける純関数
///
/// RFC 9114 §8 は接続エラー (接続を直ちに閉じる。§5.3) とストリームエラー (そのストリーム
/// だけを終了する) を区別し、wire のエラーコードは §8.1 の登録簿が定める。h3 層はこの 2 つを
/// `Error` の variant で区別するため、本実装は variant で切り分けて接続を閉じるかどうかを
/// 決める。
///
/// `Error::ConnectionError` だけが接続を閉じる対象であり、`Error::StreamError` などの
/// 接続エラーでないものは接続を閉じない。エラーコードは h3 層の
/// [`shiguredo_http3::ErrorCode`] が持つ wire の値をそのまま返し、実装側で数値を
/// 再定義しない。
fn connection_error_code(error: &shiguredo_http3::Error) -> Option<u64> {
    match error {
        shiguredo_http3::Error::ConnectionError(code) => Some(code.code()),
        _ => None,
    }
}

/// h3 層へ入力を流した結果を判定し、接続エラーなら接続を閉じる
///
/// 戻り値は入力の処理を継続してよいかどうか (`Err` なら呼び出し側はその入力の処理を
/// 止める)。接続エラーは [`TransportError::ConnectionClosed`] として返し、接続エラー以外は
/// 具体コードを保持できる [`TransportError::Http3`] として返す。
///
/// 接続エラーを検知した場合は、接続を閉じる前に共有状態を [`WtSessionState::ConnectionFailed`]
/// へ進める。先に進めるのは、接続を閉じると route タスクと datagram タスクが終了して
/// チャネルが閉じ、読み出し側が「チャネルが閉じた」ことだけを観測して原因 (h3 層の
/// 接続エラー) を失うためである。
///
/// `stream_kind` はログに出す入力の種別である。h3 層へストリームを流す 2 つのルーティング
/// タスク (単方向 / 双方向) はどちらも `feed_stream_to_h3` を通り、同関数が
/// `"HTTP/3 stream"` を渡すため、この値では両者を区別できない。
fn process_h3_result(
    result: std::result::Result<(), shiguredo_http3::Error>,
    session_state: &watch::Sender<WtSessionState>,
    handle: &tobi_quic::Connection,
    stream_kind: &str,
) -> Result<()> {
    let Err(error) = result else {
        return Ok(());
    };
    // 接続エラーかどうかの判定は 1 回だけ行う (判定とエラーコードの取り出しを分けると、
    // 同じ variant を 2 回評価することになる)
    match connection_error_code(&error) {
        Some(error_code) => {
            update_session_state(session_state, WtSessionState::ConnectionFailed);
            tracing::warn!(
                stream_kind,
                "Closing the connection because the HTTP/3 layer reported a connection error: {error}"
            );
            close_connection_with_h3_error(handle, error_code, stream_kind);
            Err(TransportError::ConnectionClosed)
        }
        None => {
            // 接続エラー以外のエラーは接続を閉じない。h3 層は `Error::StreamError` を
            // 「そのストリームを reset すべき」と定義するが、本実装が h3 層へ流すのは
            // 他セッション向けの双方向ストリームと制御 / QPACK ストリームであり、自前で
            // reset すべきストリームを所有していない。そのため、その入力の処理を止めると
            // ログにとどめる
            tracing::warn!(
                stream_kind,
                "Stopping the input because the HTTP/3 layer reported an error that is not a connection error: {error}"
            );
            Err(TransportError::Http3(error))
        }
    }
}

/// h3 層へ入力を流した結果をセッション状態へ反映し、流した結果を返す
///
/// h3 層へ入力を流す経路 (セッション確立時の CONNECT レスポンス待ち / CONNECT stream の
/// 受信タスク / 制御 / QPACK ストリームのルーティングタスク / datagram 受信タスク) が
/// 共通で使う。feed がエラーでも drain したイベントは必ず `process_h3_events` へ渡す
/// (取りこぼすとセッション終了を検知できず、MOQT 層の受信ループが待ち続ける)。
/// datagram payload は `ClientConnectionState::drain_events` が購読処理用に保持する。
///
/// エラーの切り分けと接続クローズは [`process_h3_result`] に集約する。接続エラーは
/// この関数の中で接続を閉じて共有状態を [`WtSessionState::ConnectionFailed`] へ進めるところまで
/// 終わるため、呼び出し側に接続を閉じる責任は残らない。戻り値は「その入力を流し続けるか
/// どうか」だけを表す。
fn process_h3_outcome(
    outcome: H3FeedOutcome,
    session_state: &watch::Sender<WtSessionState>,
    peer_close: &Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: &tobi_quic::Connection,
    stream_kind: &str,
) -> Result<()> {
    let _ = process_h3_events(outcome.events, session_state, peer_close, Some(handle));
    process_h3_result(outcome.result, session_state, handle, stream_kind)
}

/// h3 層のイベント列をセッション状態へ反映し、受信した datagram の payload を返す
///
/// h3 層のイベントを扱う唯一の経路である。`WebTransportEvent::Datagram` 以外のイベントを
/// 捨てると `SessionClosed` / `SessionDraining` を取りこぼし、セッションが終了しても MOQT 層の
/// 受信ループが待ち続ける。h3 層へ入力を流すすべての経路 (セッション確立時の CONNECT
/// レスポンス待ち / CONNECT stream の受信タスク / 制御 / QPACK ストリームの
/// ルーティングタスク / datagram 受信タスク / `take_buffered_datagrams`) がこの関数を通す。
///
/// 本実装は 1 接続 1 セッションであり、イベントの `session_id` は照合しない
/// (h3 層は自セッションに関わるイベントだけを発火する)。`decide_route` の session ID 検証は
/// どのストリームを MOQT 層へ渡すかの判定であり、ここでの照合とは役割が異なる
/// (両方で照合すると同じ前提を二重に管理することになる)。
///
/// 実際の受信経路では `ClientConnectionState::drain_events` が datagram を先に保持するため、
/// ここにはセッション状態などのイベントだけが渡る。
fn process_h3_events(
    events: Vec<Event>,
    session_state: &watch::Sender<WtSessionState>,
    peer_close: &Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: Option<&tobi_quic::Connection>,
) -> Vec<Vec<u8>> {
    let mut datagrams = Vec::new();
    for event in events {
        match event {
            Event::WebTransport(WebTransportEvent::Datagram { payload, .. }) => {
                datagrams.push(payload);
            }
            Event::WebTransport(WebTransportEvent::SessionClosed {
                session_id,
                error_code,
                close_error_code,
                close_message,
                ..
            }) => {
                // draft-ietf-webtrans-http3-16 §6: CONNECT stream の close (FIN / RESET_STREAM)
                // または WT_CLOSE_SESSION の送受信でセッションが終了する。
                //
                // `reset_streams` は h3 層が把握しているストリームしか含まず、本実装が h3 層へ
                // feed していないストリーム (自側が開いた送信ストリーム) は含まれない。そのため
                // 中断対象の台帳には使わず、状態を配って各ストリームを所有するタスクに自分の
                // ストリームを中断させる (`register_local_wt_stream` による登録も行わない)。
                tracing::info!(
                    "WebTransport session closed: session_id={session_id}, error_code={error_code:#x}, close_error_code={close_error_code:#x}, close_message={close_message:?}"
                );
                // 自側の close では h3 層が SessionClosed を発行しない想定だが、発行された
                // 場合に自側の終了コードを peer 起点として記録しないよう状態で防御する。
                // SessionClosed の close_error_code は peer の WT_CLOSE_SESSION の
                // Application Error Code であり、WT_SESSION_GONE などの HTTP/3 コードとは
                // 別の値である (§6)。そのまま MOQT の終了コードとして保持する。
                if *session_state.borrow() != WtSessionState::ClosedLocally {
                    *peer_close
                        .lock()
                        .expect("peer close 情報の mutex が poison されていないこと") =
                        Some(PeerSessionClose {
                            code: u64::from(close_error_code),
                            reason: close_message,
                        });
                }
                update_session_state(session_state, WtSessionState::ClosedByPeer);
            }
            Event::WebTransport(WebTransportEvent::SessionDraining { session_id }) => {
                // draft-ietf-webtrans-http3-16 §4.7: drain はセッション終了の開始の合図であり、
                // 受信後もセッションを使い続けてよい (MAY)。既存ストリームは中断しない。
                // h3 層は GOAWAY の goaway_id で影響するセッションにだけ SessionDraining を
                // 発火するため、`Event::GoawayReceived` は使わない。
                tracing::info!("WebTransport session draining: session_id={session_id}");
                update_session_state(session_state, WtSessionState::Draining);
            }
            Event::WebTransport(WebTransportEvent::BufferedStreamRejected {
                stream_id,
                error_code,
            }) => {
                // draft-ietf-webtrans-http3-17 §4.6: バッファ上限を超えたストリームは
                // RESET_STREAM と STOP_SENDING で WT_BUFFERED_STREAM_REJECTED を使って閉じる
                // (MUST)。h3 層が保留したストリームを本実装が処理できないため、拒否コードを
                // 送って閉じる。
                let Some(handle) = handle else {
                    tracing::debug!(
                        stream_id,
                        error_code,
                        "Skipping buffered stream rejection without a connection handle"
                    );
                    continue;
                };
                let handle = handle.clone();
                // RFC 9000 §2.1: 0x02 ビットが 0 なら双方向、1 なら単方向
                let bidirectional = stream_id & 0x2 == 0;
                let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                    tracing::warn!(
                        stream_id,
                        error_code,
                        "Cannot reject a buffered WebTransport stream outside a Tokio runtime"
                    );
                    continue;
                };
                runtime.spawn(async move {
                    reject_buffered_stream(&handle, stream_id, bidirectional, error_code).await;
                });
            }
            other => {
                tracing::debug!("HTTP/3 event: {other:?}");
            }
        }
    }
    datagrams
}

/// h3 層へストリームデータを流し、生じたイベントをセッション状態へ反映する
///
/// セッション確立後に h3 層へストリームデータを流す経路 (CONNECT stream の受信タスク /
/// 制御 / QPACK ストリームのルーティングタスク) はこの関数を通る。確立前の CONNECT
/// レスポンス待ちループだけは例外で、`feed_stream_and_drain` をロック保持の中で直接呼ぶ
/// (ルーティングタスクはそのロックを取得できないため、確立ループが自分で feed と drain を
/// 行えば CONNECT レスポンスのイベントを取りこぼさない)。
///
/// feed と drain は同じロック保持の中で行うため、あるタスクが feed したイベントを別の
/// タスクが横取りすることはない。`wait_for_peer_settings` は `drain_events` ではなく
/// `peer_settings()` を直接見るため、ルーティングタスクが制御ストリームのイベントを
/// drain しても SETTINGS の到着判定は影響を受けない。
///
/// QPACK のブロック解除 (`retry_blocked_streams`) は drain の中で行われるため、drain する
/// タスクによっては別ストリーム (CONNECT レスポンス) のイベントがここで発火し得る。
/// 本実装は `SETTINGS_QPACK_MAX_TABLE_CAPACITY` を広告しない (既定の
/// `Settings::default()` は `None` = 0) ため peer は動的テーブルを参照できず、ブロック解除
/// 由来のイベントは発生しない。この広告を有効にする場合は、確立前の drain をセッション
/// 確立ループだけが行うように見直すこと。
fn feed_stream_to_h3(
    state: &Arc<StdMutex<ClientConnectionState>>,
    session_state: &watch::Sender<WtSessionState>,
    peer_close: &Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: &tobi_quic::Connection,
    stream_id: u64,
    data: &[u8],
    fin: bool,
) -> Result<()> {
    let outcome = {
        let mut s = state
            .lock()
            .expect("接続状態の mutex が poison されていないこと");
        s.feed_stream_and_drain(stream_id, data, fin)
    };
    process_h3_outcome(outcome, session_state, peer_close, handle, "HTTP/3 stream")
}

// ---------------------------------------------------------------------------
// CONNECT レスポンス判定
// ---------------------------------------------------------------------------

/// CONNECT レスポンスの観測から確定した判定結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectOutcome {
    /// 判定はまだ確定していない
    Pending,
    /// 2xx の `:status` を受信し、h3 層がセッション確立を通知した
    Established,
    /// ヘッダー終端までに 2xx の `:status` が無い (2xx 以外、または `:status` 不在)
    ///
    /// draft-ietf-webtrans-http3-16 §3.2: 2xx 以外の応答ではセッションは確立しない。
    Failed { status: Option<u16> },
    /// 確立前にプロトコル交渉の失敗でセッションが閉じられた (draft-ietf-webtrans-http3-16 §3.3)
    ///
    /// h3 層は失敗の理由 (`WT-Protocol` 無し / 不正 / `WT-Available-Protocols` に無い値) を
    /// 区別せず終了コードだけを通知するため、本実装は理由を切り分けない。
    ProtocolNegotiationFailed { error_code: u64 },
    /// 確立前にセッションが閉じられた (§6)
    ///
    /// CONNECT stream の close (FIN / RESET_STREAM) や `WT_CLOSE_SESSION` の送受信で h3 層が
    /// `WebTransportEvent::SessionClosed` を発行した場合と、h3 層のイベントを取りこぼした場合に
    /// 共有しているセッション状態から終了を観測した場合である。どちらもセッションは確立して
    /// いないため、確立待ちループは [`TransportError::ConnectionClosed`] を返す。
    ///
    /// 終了コードは判定に使わないため持たない。観測した終了コードは h3 層のイベント処理
    /// (`process_h3_events`) が `session_id` と合わせてログに残す。
    ConnectionClosed,
    /// 確立前にセッションの drain を観測した (§4.7)
    ///
    /// h3 層は HTTP/3 GOAWAY または `WT_DRAIN_SESSION` を受けると `Pending` のセッションを
    /// `Draining` に遷移させ、`WebTransportEvent::SessionDraining` を発行する。drain では
    /// `WebTransportEvent::SessionEstablished` が発行されないため、確立待ちを終える。
    SessionDraining,
}

/// CONNECT レスポンスの観測状態
///
/// h3 層はイベントを複数のバッチに分けて発行し得るため、判定に必要な観測をバッチをまたいで
/// 蓄積する。h3 層は `SessionEstablished` をヘッダーのイベントより先に発行するため、
/// `:status` とヘッダー終端を蓄積しても、同じバッチの最後まで観測するまで確立は確定しない。
#[derive(Debug, Default)]
struct ConnectObservation {
    /// 最初に観測した最終レスポンスの `:status` のパース結果
    ///
    /// 観測していない場合とパースできない `:status` を観測した場合のどちらも `None` になる
    /// (観測の有無は `status_taken` で分かる)。1xx 中間レスポンスの `:status` は入れない。
    status: Option<u16>,
    /// 最終レスポンスの `:status` を採用済みかどうか
    ///
    /// パースできない `:status` も採用済みとして扱い、後続の `:status` で上書きしない
    /// (h3 層はパースできない値を非 2xx として扱う)。
    status_taken: bool,
    /// 現在観測中のヘッダーブロックが 1xx 中間レスポンスかどうか
    informational: bool,
    /// 確定レスポンスの `Event::HeadersEnd` を受信したか
    ///
    /// 1xx 中間レスポンスの `Event::HeadersEnd` では立てない (最終レスポンスが続くため)。
    headers_end: bool,
    /// `WebTransportEvent::SessionEstablished` を観測したか
    established: bool,
    /// 観測した `WebTransportEvent::SessionClosed` の終了コード
    ///
    /// 観測したら必ず失敗として確定する。h3 層は同じバッチに `SessionClosed` と 2xx の
    /// `:status` / `SessionEstablished` を積むことがあり、その場合は確立ではなく失敗として
    /// 扱う (交渉失敗では `SessionClosed` のあとにヘッダーのイベントを、flow control 違反では
    /// `SessionEstablished` のあとに `SessionClosed` を積む)。
    session_closed: Option<u64>,
    /// 確立を確定させる前に `WebTransportEvent::SessionDraining` を観測したか
    session_draining: bool,
    /// 確立前に終了を (イベントではなく) 共有状態から観測したか
    session_gone: bool,
}

impl ConnectObservation {
    /// h3 層のイベント列を観測に取り込む
    ///
    /// 本実装は 1 接続 1 CONNECT リクエストであり、イベントの `stream_id` は照合しない
    /// (h3 層は自セッションに関わるイベントだけを発火する。`process_h3_events` と同じ前提)。
    /// 複数の CONNECT リクエストを扱う場合は、判定対象の `connect_stream_id` を渡して
    /// `stream_id` を照合する必要がある。
    fn observe_events(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::HeadersBegin { .. } => {
                    // ヘッダーブロックの先頭で中間レスポンスの判定を戻す
                    self.informational = false;
                }
                Event::Header { name, value, .. } if name == b":status" => {
                    // h3 層は `:status` を `find` で先頭だけ見るため、2 つ目以降の `:status` で
                    // 上書きすると h3 層の判定とずれる。h3 層は重複した `:status` を malformed
                    // (`H3_MESSAGE_ERROR`) として拒否するため通常は届かないが、届いた場合も
                    // 先頭を採用する
                    if self.status_taken {
                        continue;
                    }
                    match parse_status(value) {
                        // RFC 9114 §4.1: 1xx は中間レスポンスであり、最終レスポンスが続く。
                        // h3 層は中間レスポンスにもヘッダーのイベント (`HeadersEnd` を含む) を
                        // 発行するため、1xx を確定に使うと 2xx の最終レスポンスを受け取る前に
                        // 接続失敗として確定してしまう。1xx は判定に使わない
                        Some(status) if is_informational_status(status) => {
                            self.informational = true;
                        }
                        // パースできない `:status` は不在と同じ `None` として採用し、後続の
                        // `:status` では上書きしない。h3 層もパースできない値を非 2xx として
                        // 扱い、そもそもヘッダーの検証で拒否するため、届いた場合の防御である
                        parsed => {
                            self.status = parsed;
                            self.status_taken = true;
                            self.informational = false;
                        }
                    }
                }
                // 1xx 中間レスポンスのヘッダー終端は最終レスポンスの終端ではない
                Event::HeadersEnd { .. } if !self.informational => {
                    self.headers_end = true;
                }
                Event::WebTransport(WebTransportEvent::SessionEstablished { .. }) => {
                    self.established = true;
                }
                Event::WebTransport(WebTransportEvent::SessionClosed { error_code, .. }) => {
                    self.session_closed = Some(*error_code);
                }
                Event::WebTransport(WebTransportEvent::SessionDraining { .. }) => {
                    self.session_draining = true;
                }
                _ => {}
            }
        }
    }

    /// 共有しているセッションの状態を観測に取り込む
    ///
    /// h3 層のイベントは 1 つのタスクが drain すると他のタスクには届かない。制御ストリームを
    /// 処理するルーティングタスクは GOAWAY 由来の `SessionDraining` を自分で drain して
    /// セッション状態へ反映するため、確立待ちループはイベント列だけを見ていると drain や終了を
    /// 取りこぼして待機を終えられない。`process_h3_events` が配る watch からも観測する。
    /// 接続エラーで接続を閉じた場合もセッションが終了するため、確立しない。
    fn observe_session_state(&mut self, state: WtSessionState) {
        match state {
            WtSessionState::Active => {}
            WtSessionState::Draining => self.session_draining = true,
            // 終了の通知を観測しているが、このループでは終了コードを観測できていない
            WtSessionState::ClosedByPeer
            | WtSessionState::ClosedLocally
            | WtSessionState::ConnectionFailed => self.session_gone = true,
        }
    }
}

/// `:status` が 2xx かどうか (draft-ietf-webtrans-http3-16 §3.2)
///
/// §3.2 はクライアントの視点でセッションが確立するのは 2xx 応答を受信したときと定める。
fn is_success_status(status: Option<u16>) -> bool {
    matches!(status, Some(s) if (200..=299).contains(&s))
}

/// `:status` が 1xx 中間レスポンスかどうか (RFC 9114 §4.1)
///
/// h3 層と同じ判定 (101 を除く中間レスポンス) にする。h3 層は informational な応答で
/// ストリーム状態を最終レスポンスの受信前へ戻し、続く最終レスポンスを処理する。
///
/// 101 (Switching Protocols) は RFC 9114 §4.5 により HTTP/3 でサポートされないため、h3 層は
/// 受信したヘッダーを `validate_response_headers` で malformed (`H3_MESSAGE_ERROR`) として
/// 拒否する。101 のヘッダーはイベントとして発行されないためこの判定には届かないが、届いた
/// 場合も h3 層と同じ結果になるように中間レスポンスから除いておく。
fn is_informational_status(status: u16) -> bool {
    status < 200 && status != 101
}

/// WT_CLOSE_SESSION の Application Error Message 最大長 (バイト)
///
/// draft-ietf-webtrans-http3-16 §6: length MUST NOT exceed 1024 bytes。
/// 将来 draft 改定で上限が変わる可能性がある。
const CLOSE_SESSION_MESSAGE_MAX_BYTES: usize = 1024;

/// Application Error Message を UTF-8 境界で最大長に切り詰める
///
/// draft-ietf-webtrans-http3-16 §6:
/// Senders that truncate an application-supplied message MUST do so at a UTF-8 character boundary.
fn truncate_close_session_message(message: &str) -> &str {
    if message.len() <= CLOSE_SESSION_MESSAGE_MAX_BYTES {
        return message;
    }
    let mut end = CLOSE_SESSION_MESSAGE_MAX_BYTES;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}

/// CONNECT レスポンスの `:status` 擬似ヘッダー (ASCII 数字列) を u16 にパースする
fn parse_status(value: &[u8]) -> Option<u16> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

/// CONNECT レスポンスの観測から判定を確定する
///
/// 優先順位は「h3 層のイベントで観測したセッション終了 > 確立 > 共有状態で観測したセッション
/// 終了 > drain > ヘッダー終端での接続失敗」であり、前のものを観測していれば後のものを
/// 観測していても前の判定で確定する。
///
/// `Event::HeadersEnd` だけでは確定させず、`:status` とヘッダー終端、`SessionEstablished` /
/// `SessionClosed` / `SessionDraining` の観測を合わせて判定する。h3 層は `SessionEstablished`
/// をヘッダーのイベントより先に発行するため、`:status` を確認してから確立を確定するには
/// バッチの最後まで観測する必要がある。
///
/// draft-ietf-webtrans-http3-16 §3.2: クライアントは 2xx 応答受信時のみセッション確立とみなす。
/// §3.3 (Application Protocol Negotiation) の `WT-Protocol` の検証は h3 層
/// (`handle_wt_connect_response`) が行い、本実装は再実装しない。交渉に失敗した場合、h3 層は
/// `WT_ALPN_ERROR` の `SessionClosed` を発行し `SessionEstablished` は発行しないため、
/// 観測した終了コードで交渉失敗を判別する。
fn connect_outcome(observation: &ConnectObservation) -> ConnectOutcome {
    // h3 層のイベントでセッション終了を観測していれば、同じバッチで確立の通知を観測していても
    // 失敗として確定する (h3 層は交渉失敗では `SessionClosed` のあとにヘッダーのイベントを、
    // flow control 違反では `SessionEstablished` のあとに `SessionClosed` を積む)
    if let Some(error_code) = observation.session_closed {
        return if error_code == WtErrorCode::AlpnError as u64 {
            ConnectOutcome::ProtocolNegotiationFailed { error_code }
        } else {
            ConnectOutcome::ConnectionClosed
        };
    }

    // 2xx の `:status` を確認したうえで h3 層がセッション確立を通知していれば確立として確定する。
    // 確立後に届く drain (§4.7) や終了 (§6) は、確立待ちを終えたあとの受信経路が扱う
    if observation.established && is_success_status(observation.status) {
        return ConnectOutcome::Established;
    }

    // ここから下は、h3 層のイベントを取りこぼした場合に共有しているセッション状態から観測した
    // 結果で確定する経路である。終了を drain より先に見るのは、終了したセッションを drain と
    // して扱わないため
    if observation.session_gone {
        return ConnectOutcome::ConnectionClosed;
    }

    // draft-ietf-webtrans-http3-16 §4.7: drain (HTTP/3 GOAWAY / `WT_DRAIN_SESSION`) の通知後に
    // 新しいストリームを open しない方針 (`session_policy` の `reject_new_streams`) と整合する
    // ため、確立前に drain を観測したらセッションを確立しない。h3 層は `Pending` のセッションを
    // `Draining` に遷移させて `SessionEstablished` を発行しないため、待機を続けても確立しない。
    // §4.7 は drain の通知後もセッションの利用を MAY とするが、ここでは確立していないため
    // 中断する既存ストリームも無い
    if observation.session_draining {
        return ConnectOutcome::SessionDraining;
    }

    // ヘッダー終端までに 2xx の `:status` が無ければ従来どおりの接続失敗である。
    // 2xx を確認済みで `SessionEstablished` を待っている間は確定させない
    if observation.headers_end && !is_success_status(observation.status) {
        return ConnectOutcome::Failed {
            status: observation.status,
        };
    }
    ConnectOutcome::Pending
}

/// 判定結果が §3.3 の `WT_ALPN_ERROR` での接続クローズを要求するか
///
/// draft-ietf-webtrans-http3-16 §3.3 はアプリケーションプロトコル交渉を要求するクライアントに、
/// 交渉の失敗を `WT_ALPN_ERROR` で閉じる MUST を定める。交渉失敗以外の判定では接続を閉じない。
///
/// 2xx 以外の応答はサーバーが応答した接続失敗である。確立前の終了には、peer が CONNECT
/// stream を閉じたことを h3 層の `SessionClosed` で観測した場合と、h3 層のイベントを
/// 取りこぼして自側の受信経路が終了を検知した場合 (共有状態からの観測) があり、どちらも
/// 閉じるべきセッションが既に終了している。
///
/// h3 層は交渉失敗だけでなくプロトコルエラーでも `SessionClosed` を発行し、フロー制御違反では
/// §5.6.2 が `WT_FLOW_CONTROL_ERROR` でのクローズを MUST とする。本実装が送る
/// `webtransport::Settings` は `wt_enabled_draft17` だけを設定し、宣言に使う
/// `wt_initial_max_streams_uni` / `wt_initial_max_streams_bidi` / `wt_initial_max_data` と
/// `wt_max_sessions_draft14` は 0 / `None` のままにするためフロー制御を宣言しない。§5.1 は
/// フロー制御を両端点が宣言した場合に有効と定めるため、依存 crate (shiguredo_http3) の
/// `flow_control_enabled_with_peer` は偽になり、`check_received_data` /
/// `check_received_stream` が常に受信可を返してこの経路には到達しない。
fn closes_with_wt_alpn_error(outcome: ConnectOutcome) -> bool {
    matches!(outcome, ConnectOutcome::ProtocolNegotiationFailed { .. })
}

/// CONNECT レスポンスの判定結果を MOQT 層へ返すエラーへ変換する
///
/// セッションを確立した場合と判定中はエラーにしない (`None`)。
///
/// h3 層の `SessionClosed` は交渉失敗以外にもプロトコルエラー (フロー制御違反) で発行され得る
/// が、本実装はフロー制御を宣言しないため [`closes_with_wt_alpn_error`] の doc に書いた
/// とおりその経路には到達しない。
fn connect_error(outcome: ConnectOutcome) -> Option<TransportError> {
    match outcome {
        ConnectOutcome::Established | ConnectOutcome::Pending => None,
        // 2xx 以外 / :status 不在の応答は従来どおりの接続失敗である (§3.2)
        ConnectOutcome::Failed { status } => Some(TransportError::ConnectFailed { status }),
        // 交渉失敗は 2xx 以外の接続失敗と区別できる variant にする (§3.3)
        ConnectOutcome::ProtocolNegotiationFailed { error_code } => {
            Some(TransportError::ProtocolNegotiationFailed { error_code })
        }
        // 確立前の終了と drain は、セッション終了を表す既存の variant に畳む
        // (観測した終了コードは h3 層のイベント処理がログに残す)
        ConnectOutcome::ConnectionClosed | ConnectOutcome::SessionDraining => {
            Some(TransportError::ConnectionClosed)
        }
    }
}

/// 確立待ちループが 1 バッチ分の判定に従って実行する操作
///
/// [`connect_actions`] が実行順に並べて返す。並び順そのものが仕様の要求であり、交渉失敗では
/// `WT_ALPN_ERROR` でのクローズがエラーの返却より先に来る。
#[derive(Debug)]
enum ConnectAction {
    /// `WT_ALPN_ERROR` で接続を閉じる (draft-ietf-webtrans-http3-16 §3.3 の MUST)
    CloseWithWtAlpnError,
    /// セッションの確立を反映する
    Established,
    /// 呼び出し元へエラーを返す
    ReturnError(TransportError),
}

/// 1 バッチ分の判定と feed の結果を、確立待ちループが実行する操作の並びへ変換する
///
/// 戻り値は実行順に並んだ操作であり、空なら判定は保留である。呼び出し側は
/// [`run_connect_actions`] で「接続を閉じる → エラーを返す → feed のエラーを伝播する」の順に
/// 実行する。判定で確定したエラーは同じ feed が返した二次的なエラーより優先するため、交渉失敗
/// では返すエラーが `ProtocolNegotiationFailed` になり、二次的なエラーは伝播しない (交渉失敗
/// では h3 層が `SessionClosed` を積んだあとに、終了済みセッションへの追加 DATA を
/// H3_MESSAGE_ERROR にする経路があり、二次的なエラーを先に返すと §3.3 の MUST である
/// `WT_ALPN_ERROR` の通知が飛んでしまう)。伝播しない二次的なエラーは、切り分けの情報を失わない
/// ように捨てた事実と内容を warn に残す。判定が保留のときと確立したときは、feed がエラーなら
/// その結果を伝播する (feed がエラーなら待機を続けない)。
fn connect_actions(
    outcome: ConnectOutcome,
    feed_error: Option<TransportError>,
) -> Vec<ConnectAction> {
    let mut actions = Vec::new();

    if closes_with_wt_alpn_error(outcome) {
        actions.push(ConnectAction::CloseWithWtAlpnError);
    }
    if let Some(error) = connect_error(outcome) {
        if let Some(feed_error) = feed_error {
            tracing::warn!(
                "Discarding the secondary feed error because the CONNECT outcome is already determined ({outcome:?}): {feed_error}"
            );
        }
        actions.push(ConnectAction::ReturnError(error));
        return actions;
    }

    if matches!(outcome, ConnectOutcome::Established) {
        actions.push(ConnectAction::Established);
    }
    if let Some(error) = feed_error {
        actions.push(ConnectAction::ReturnError(error));
    }
    actions
}

/// 判定に従って確立待ちループの操作を実行する
///
/// 戻り値はセッションが確立したかどうか。[`connect_actions`] が返した並びの順に実行する。
fn run_connect_actions(
    actions: Vec<ConnectAction>,
    handle: &tobi_quic::Connection,
) -> Result<bool> {
    let mut established = false;
    for action in actions {
        match action {
            ConnectAction::CloseWithWtAlpnError => close_connection_with_wt_alpn_error(handle),
            ConnectAction::Established => established = true,
            ConnectAction::ReturnError(error) => return Err(error),
        }
    }
    Ok(established)
}

// ---------------------------------------------------------------------------
// WebTransport クライアント
// ---------------------------------------------------------------------------

/// WebTransport over HTTP/3 の接続を所有者の drop 時に閉じるガード
///
/// tobi-quic の driver は接続ハンドルを保持するタスクが残る間は終了しないため、
/// CONNECT の途中で future を drop した場合や、確立済みのセッションを drop した場合に、
/// 接続と受信タスクが idle timeout まで残ることがある。`Drop` から非同期の `close` を
/// 待つことはできないので、close を別タスクへ送って driver を終了させる。
struct ConnectionCloseGuard {
    /// 中断時に閉じる接続
    connection: Option<tobi_quic::Connection>,
}

impl ConnectionCloseGuard {
    /// 接続を監視するガードを作る
    fn new(connection: tobi_quic::Connection) -> Self {
        Self {
            connection: Some(connection),
        }
    }
}

impl Drop for ConnectionCloseGuard {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        // runtime の外で drop された場合は close を送れないが、その場合も接続の
        // ハンドルはここで drop されるため、新たなタスクは増えない
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            // 0 は RFC 9000 §20.1 の NO_ERROR。理由は診断用の固定文字列であり、
            // 認可トークンなどの機密値を含めない
            let _ = connection.close(0, b"cancelled by Happy Eyeballs").await;
        });
    }
}

/// WebTransport セッションを確立するクライアント
pub struct WtClient;

impl WtClient {
    /// WebTransport セッションを確立する
    ///
    /// # 再開と SETTINGS
    ///
    /// 本クライアントは前回接続の WebTransport SETTINGS を保持・注入せず、0-RTT も使わない。
    /// 現在の接続で受信した SETTINGS と、省略された項目の既定値だけを使う。版選択は
    /// 現在のローカル SETTINGS と peer SETTINGS だけで決まり、前回接続の値には依存しない
    /// (draft-ietf-webtrans-http3-17 §3.2 / §7.1)。
    /// 証明書の検証方法は `ClientConfig` に従う。CA 証明書も `insecure()` も指定されていない
    /// 場合は `rustls-platform-verifier` で検証する。WebTransport over HTTP/3 の ALPN は
    /// `h3` (RFC 9114 §3.1) を使う。
    ///
    /// # Errors
    ///
    /// TLS 設定の構築、または QUIC / TLS / HTTP/3 の確立に失敗した場合は
    /// [`TransportError`] を返す。
    pub async fn connect(config: ClientConfig, path: &str) -> Result<WtSession> {
        let (connection, close_guard) = connect_quic_connection(&config).await?;
        // 0-RTT を使わないため `connect_early` は呼ばない。前回接続の SETTINGS を
        // 注入せず、現接続で受信した SETTINGS だけを使う
        // (draft-ietf-webtrans-http3-17 §3.2)。
        // peer の STOP_SENDING の観測を MOQT 層へ渡すタスクを起動する。
        //
        // WebTransport over HTTP/3 では HTTP/3 の code space を共有するため、MOQT 層が
        // `wt_stop_sending_error_code` で MOQT のコードへ戻す。観測は診断ではなく MOQT 層へ
        // 渡す必要のある情報であるため、`MOQT_PACKET_DIAG` の有無に関わらず常に行う。
        let stop_sending_rx = crate::quic::tobi::spawn_connection_observer(&connection);
        crate::quic::tobi::spawn_packet_diagnostics(&connection);

        let state = Arc::new(StdMutex::new(ClientConnectionState::new(
            config.h3_settings,
        )));
        let reset_stream_at_supported = verify_webtransport_transport(&connection, &state).await?;

        // 接続を分割し、単方向ストリームの受信タスクを先に起動する
        //
        // draft-ietf-webtrans-http3-17 Section 3.1 / 4.6 は WebTransport CONNECT を
        // 送る前に peer の SETTINGS (SETTINGS_WT_ENABLED / enable_connect_protocol / h3_datagram) を
        // 受信していることを要求する。peer の SETTINGS はサーバーの制御ストリーム
        // (単方向) で届くため、CONNECT を送る前に単方向ストリームを受信して
        // HTTP/3 状態へ流し込む必要がある。
        let (handle, stream_acceptor) = connection.split();
        // tobi-quic の `StreamAcceptor` は単方向と双方向の両方を受け付けるため `Arc` で共有する
        let stream_acceptor = Arc::new(stream_acceptor);
        let bidi_acceptor = Arc::clone(&stream_acceptor);
        let uni_acceptor = stream_acceptor;

        let unblock_notify = Arc::new(Notify::new());
        let (uni_tx, uni_rx) = mpsc::channel::<WtRecvStream>(MAX_BUFFERED_STREAMS);
        let (bi_tx, bi_rx) = mpsc::channel::<(WtSendStream, WtRecvStream)>(MAX_BUFFERED_STREAMS);
        // CONNECT の stream id (= session ID) を単方向ストリームのルーティングタスクへ共有する。
        // 単方向ストリームのタスクは CONNECT より前に spawn されるため、確定値を watch で配る。
        let (session_id_tx, session_id_rx) = watch::channel(None::<u64>);
        // セッション状態 (§6 の終了 / §4.7 の drain / h3 層が返した接続エラー) をストリームと
        // 受信経路へ配る。各タスクは spawn 済みで `WtSession` を参照できないため watch で共有し、
        // 初期値の receiver は受け取らず必要とするタスクが `subscribe()` で作る。理由は
        // [`WtSessionState`] を参照する。
        let (session_state_tx, _) = watch::channel(WtSessionState::Active);
        // セッション終了時に WT_SESSION_GONE で中断するアクティブストリームの台帳。
        // ルーティングタスクと WtSession で共有し、監視タスクが終了時に走査する。
        let stream_registry = StreamRegistry::new();
        // peer の WT_CLOSE_SESSION が運んだ終了コードと理由を、接続確立前から共有する。
        // SessionClosed を処理するタスクは複数あり、WtSession の生成前にも動くため
        // (CONNECT stream の受信タスク / datagram 受信タスク)、`WtSession` とは独立に持つ。
        let peer_close: Arc<StdMutex<Option<PeerSessionClose>>> = Arc::new(StdMutex::new(None));
        // ルーティングタスクが共有するハンドル (ストリームごとのタスクへ clone して渡す)
        let route_context = RouteContext {
            state: Arc::clone(&state),
            notify: Arc::clone(&unblock_notify),
            handle: handle.clone(),
            reset_stream_at_supported,
            session_state: session_state_tx.clone(),
            peer_close: Arc::clone(&peer_close),
            streams: stream_registry.clone(),
        };

        // 単方向ストリーム受信タスクを先に起動する
        spawn_uni_stream_router(uni_acceptor, uni_tx, session_id_rx, route_context.clone());

        // H3 ストリーム (制御 + QPACK encoder/decoder) を初期化する
        let (control_send, encoder_send, decoder_send) = init_h3_streams(&handle, &state).await?;

        // peer の SETTINGS を待ってから CONNECT を送る
        //
        // 待機中にセッションの終了や接続エラーを観測した場合は、SETTINGS が届かないまま
        // 待ち続けずに `ConnectionClosed` で失敗する (受信タスクが検知した接続エラーは
        // 共有するセッション状態で伝わる)
        let mut settings_session_state = session_state_tx.subscribe();
        wait_for_peer_settings(&state, &unblock_notify, &mut settings_session_state).await?;

        // CONNECT リクエスト (双方向ストリーム) を開いて送信する
        let (send_stream, mut recv_stream, connect_stream_id) =
            open_connect_request(&handle, &state, &config, path, &session_id_tx).await?;

        // 双方向ストリーム受信タスクを起動する (CONNECT を開いた後に起動する)
        spawn_bi_stream_router(bidi_acceptor, connect_stream_id, bi_tx, route_context);

        // datagram 受信タスク (subscriber 側のみ起動する)
        if config.receive_datagrams {
            spawn_datagram_receiver(
                handle.clone(),
                Arc::clone(&state),
                session_state_tx.clone(),
                Arc::clone(&peer_close),
            );
        }

        // CONNECT レスポンスを待つ。確立までは H3 の制御 / QPACK ストリームを
        // この future が所有し、確立に失敗した場合や途中で破棄された場合は解放する。
        wait_for_connect_response(
            &state,
            &session_state_tx,
            &peer_close,
            &handle,
            &mut recv_stream,
            connect_stream_id,
            &unblock_notify,
        )
        .await?;

        // CONNECT stream の受信半はセッション終了の検知に必要なので保持し、専用のタスクで
        // h3 層へ feed し続ける。
        spawn_connect_stream_receiver(
            Arc::clone(&state),
            session_state_tx.clone(),
            Arc::clone(&peer_close),
            handle.clone(),
            connect_stream_id,
            recv_stream,
        );

        tokio::spawn(hold_h3_critical_streams(
            handle.clone(),
            [control_send, encoder_send, decoder_send],
        ));

        // セッション終了を監視し、待機中でないストリームも含めて WT_SESSION_GONE で中断する。
        // WtSession の drop では shutdown の sender drop で監視タスクを終了させる。
        let stream_monitor_shutdown = spawn_session_stream_abort_monitor(
            handle.clone(),
            stream_registry.clone(),
            reset_stream_at_supported,
            &session_state_tx,
        );

        Ok(WtSession {
            session_id: connect_stream_id,
            reset_stream_at_supported,
            handle,
            connect_send: send_stream,
            uni_rx: Some(uni_rx),
            bi_rx: Some(bi_rx),
            stop_sending_rx: Some(stop_sending_rx),
            state,
            session_state: session_state_tx,
            peer_close,
            streams: stream_registry,
            _stream_monitor_shutdown: stream_monitor_shutdown,
            _close_guard: close_guard,
        })
    }
}

/// QUIC / TLS のクライアント設定から WebTransport over HTTP/3 の QUIC 接続を確立する
///
/// 接続を drop したときに driver と受信タスクを残さないためのガードも一緒に返す。
async fn connect_quic_connection(
    config: &ClientConfig,
) -> Result<(tobi_quic::Connection, ConnectionCloseGuard)> {
    let tls = crate::tls::wrap_quic_client_tls_config(crate::tls::build_client_config(
        config.ca_cert_pem.as_deref(),
        config.disable_cert_validation,
        H3_ALPN,
    )?)?;

    // WebTransport over HTTP/3 は draft-ietf-webtrans-http3-17 §3.1 の ALPN
    let client = Client::builder()
        .with_tls(tls)
        .with_io(IoConfig::new(crate::local_bind_addr(config.remote_addr)))
        // ビルダーに保持した設定は `start()` で固定順に適用されるため、呼ぶ順序に
        // 依存しない
        .with_transport(crate::quic::tobi::build_webtransport_transport_config())
        .with_datagram(crate::quic::tobi::datagram_config())
        // tobi-quic の既定はコマンド駆動であり、API を呼んでいない間は受信とタイマーを
        // 処理しないため、接続の生成時からバックグラウンド駆動を有効にする
        .with_background_driver(true);
    // qlog は QLOGDIR が設定されているときだけ有効にする (診断用)
    let client = match crate::quic::qlog::DirFactory::from_env() {
        Some(factory) => client.with_qlog_writer_factory(factory),
        None => client,
    };
    let client = client
        .start()
        .map_err(|e| TransportError::Internal(format!("client start failed: {e}")))?;

    let connection = client
        .connect(Connect::new(
            config.remote_addr,
            config.server_name.as_str(),
        ))
        .await
        .map_err(TransportError::transport)?;
    // 競争に負けてこの future が drop されたときや、確立後にセッションが drop された
    // ときに、tobi-quic の driver と受信タスクが接続を握ったまま残らないようにする。
    // ガードは確立後は `WtSession` が所有する
    let close_guard = ConnectionCloseGuard::new(connection.clone());
    Ok((connection, close_guard))
}

/// QUIC transport parameter レベルの前提条件を h3 状態へ注入する
///
/// 戻り値はピアが `RESET_STREAM_AT` に対応しているかどうか。draft-ietf-webtrans-http3-17
/// Section 3.1 / 4.6 は WebTransport CONNECT の前にピアの transport parameter
/// (max_datagram_frame_size > 0 と RESET_STREAM_AT 対応) を検証することを求める。I/O 層が
/// その結果を注入しないと CONNECT は拒否される。
///
/// - max_datagram_frame_size: ピアが DATAGRAM (RFC 9221) を広告しない場合は以降の
///   WebTransport datagram 送受信が成立しないため、ピアの広告の有無を渡す。
/// - reset_stream_at: ピアの広告の有無を渡す。広告があれば `RESET_STREAM_AT` で
///   reset し、無ければ `RESET_STREAM` にフォールバックする。draft-15 以降は
///   ピアの対応が前提条件になるため、非対応の相手とは CONNECT で失敗する。
///
/// # Errors
///
/// h3 層が transport parameter の検証を拒否した場合は [`TransportError::Internal`] を返す。
async fn verify_webtransport_transport(
    connection: &tobi_quic::Connection,
    state: &Arc<StdMutex<ClientConnectionState>>,
) -> Result<bool> {
    let datagram_supported = connection.max_datagram_size().await.is_some();
    let reset_stream_at_supported = connection.peer_supports_reset_stream_at().await;
    {
        let mut s = state
            .lock()
            .expect("接続状態の mutex が poison されていないこと");
        s.h3_conn
            .set_webtransport_transport_verified(datagram_supported, reset_stream_at_supported)
            .map_err(|e| {
                TransportError::Internal(format!(
                    "failed to set WebTransport transport parameters: {e}"
                ))
            })?;
    }
    Ok(reset_stream_at_supported)
}

/// H3 の制御 / QPACK encoder / QPACK decoder ストリームを開いて初期データを送る
///
/// `init_h3_streams` が返す初期データを各ストリームに書き、ピアがそれぞれの
/// ストリーム種別を識別できるようにする (RFC 9114 §6.2 / RFC 9204 §4.2)。
///
/// # Errors
///
/// ストリームの open、h3 層の初期化、初期データの送信に失敗した場合は
/// [`TransportError`] を返す。
async fn init_h3_streams(
    handle: &tobi_quic::Connection,
    state: &Arc<StdMutex<ClientConnectionState>>,
) -> Result<(SendStream, SendStream, SendStream)> {
    let mut control_send = handle
        .open_send_stream_wait()
        .await
        .map_err(TransportError::transport)?;
    let mut encoder_send = handle
        .open_send_stream_wait()
        .await
        .map_err(TransportError::transport)?;
    let mut decoder_send = handle
        .open_send_stream_wait()
        .await
        .map_err(TransportError::transport)?;

    let init_data = {
        let mut s = state
            .lock()
            .expect("接続状態の mutex が poison されていないこと");
        s.h3_conn
            .init_h3_streams(control_send.id(), encoder_send.id(), decoder_send.id())?
    };

    control_send
        .send_all_bytes(Bytes::from(init_data.control_data))
        .await
        .map_err(crate::quic::QuicError::from)?;
    encoder_send
        .send_all_bytes(Bytes::from(init_data.encoder_data))
        .await
        .map_err(crate::quic::QuicError::from)?;
    decoder_send
        .send_all_bytes(Bytes::from(init_data.decoder_data))
        .await
        .map_err(crate::quic::QuicError::from)?;
    Ok((control_send, encoder_send, decoder_send))
}

/// 単方向ストリーム受信タスクを起動する
///
/// H3 の制御 / QPACK ストリームは HTTP/3 状態へ流し、WebTransport の
/// 単方向ストリームは `uni_tx` へ渡す。
fn spawn_uni_stream_router(
    acceptor: Arc<tobi_quic::StreamAcceptor>,
    uni_tx: mpsc::Sender<WtRecvStream>,
    session_id_rx: watch::Receiver<Option<u64>>,
    route_context: RouteContext,
) {
    tokio::spawn(async move {
        loop {
            let recv = match acceptor.accept_receive_stream().await {
                Ok(recv) => recv,
                // 接続が終了した。これ以上ストリームは届かない
                Err(_) => break,
            };
            let context = route_context.clone();
            let uni_tx = uni_tx.clone();
            let session_id = session_id_rx.clone();
            let stream_id: u64 = recv.id();
            tokio::spawn(route_uni_stream(
                stream_id,
                QuicRecvStream::new(recv),
                uni_tx,
                session_id,
                context,
            ));
        }
    });
}

/// 双方向ストリーム受信タスクを起動する
///
/// サーバー (MOQT relay) が開始する request stream は双方向ストリームで届く。
/// WT の双方向ストリームヘッダー (0x41 + session_id) を読み捨ててから
/// payload 部分を `WtRecvStream` として公開する。session_id の検証には
/// CONNECT stream の id が要るため、CONNECT を開いた後に起動する。
fn spawn_bi_stream_router(
    acceptor: Arc<tobi_quic::StreamAcceptor>,
    connect_stream_id: u64,
    bi_tx: mpsc::Sender<(WtSendStream, WtRecvStream)>,
    route_context: RouteContext,
) {
    tokio::spawn(async move {
        loop {
            let stream = match acceptor.accept_bidirectional_stream().await {
                Ok(stream) => stream,
                // 接続が終了した。これ以上ストリームは届かない
                Err(_) => break,
            };
            let context = route_context.clone();
            let bi_tx = bi_tx.clone();
            let stream_id: u64 = stream.id();
            tokio::spawn(route_bi_stream(
                connect_stream_id,
                stream_id,
                stream,
                bi_tx,
                context,
            ));
        }
    });
}

/// datagram 受信タスクを起動する (subscriber 側のみ起動する)
///
/// 受信した datagram を h3 層へ feed し、セッション終了や接続エラーを観測したら止まる。
fn spawn_datagram_receiver(
    handle: tobi_quic::Connection,
    state: Arc<StdMutex<ClientConnectionState>>,
    session_state: watch::Sender<WtSessionState>,
    peer_close: Arc<StdMutex<Option<PeerSessionClose>>>,
) {
    // セッション終了を観測するための receiver (タスクが終了すると、このタスクが持つ
    // `watch::Sender` の clone も drop される)
    let mut session_state_rx = session_state.subscribe();
    tokio::spawn(async move {
        loop {
            let result = tokio::select! {
                result = handle.receive_datagram() => result,
                // セッション終了 (§6) や h3 層の接続エラーを検知したら受信を止める。
                // 止めないと `watch::Sender` の clone を保持し続けて他の待機側の
                // sender drop 経路も塞ぐ
                _ = wait_until_terminated(&mut session_state_rx) => {
                    break;
                }
            };
            match result {
                Ok(bytes) => {
                    // h3 状態のロックは feed の間だけ保持し、イベント処理はロック外で行う
                    let outcome = {
                        let mut s = state
                            .lock()
                            .expect("接続状態の mutex が poison されていないこと");
                        s.feed_datagram(&bytes)
                    };
                    // payload は共有状態に保持し、MOQT 層が取り出すまで残す。セッション
                    // 状態の反映 (`SessionClosed` / `SessionDraining`) と、h3 層が
                    // 返したエラーの切り分けだけを行う。feed がエラーでも
                    // イベントは処理済みである。
                    //
                    // エラーならこのタスクは止まる。接続エラーは
                    // `process_h3_outcome` が接続を閉じて共有状態を終了へ進めるため、
                    // MOQT 層へは共有状態を観測した読み出し側が伝える (エラーの内容は
                    // `process_h3_result` が warn へ残している)
                    if process_h3_outcome(
                        outcome,
                        &session_state,
                        &peer_close,
                        &handle,
                        "HTTP/3 datagram",
                    )
                    .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    // datagram の受信 API のエラーは datagram を読めないことを意味する
                    // ためこのタスクは止まる。購読を静かに止めないよう、MOQT 層の
                    // 受信ループを待たせないセッション終了として共有状態へ進める
                    // (h3 層の接続エラーで既に終了していれば、この遷移は
                    // `update_session_state` が同じ段階として無視する)
                    tracing::warn!("Datagram receive error: {e}");
                    update_session_state(&session_state, WtSessionState::ConnectionFailed);
                    break;
                }
            }
        }
    });
}

/// CONNECT リクエストの双方向ストリームを開き、リクエストヘッダーを送る
///
/// 戻り値は (送信半, 受信半, CONNECT stream id)。stream id はセッション ID として
/// 単方向ストリームのルーティングへ共有する。
///
/// # Errors
///
/// ストリームの open、ヘッダーのエンコード、リクエストの送信に失敗した場合は
/// [`TransportError`] を返す。
async fn open_connect_request(
    handle: &tobi_quic::Connection,
    state: &Arc<StdMutex<ClientConnectionState>>,
    config: &ClientConfig,
    path: &str,
    session_id_tx: &watch::Sender<Option<u64>>,
) -> Result<(SendStream, QuicRecvStream, u64)> {
    // CONNECT リクエスト (双方向ストリーム) を開く
    let connect_stream = handle
        .open_bidirectional_stream_wait()
        .await
        .map_err(TransportError::transport)?;
    let connect_stream_id: u64 = connect_stream.id();
    let (mut send_stream, recv_stream) = connect_stream.split();
    let recv_stream = QuicRecvStream::new(recv_stream);
    // 単方向ストリームのルーティングタスクへ session ID を配る (draft-ietf-webtrans-http3-16 §4)
    session_id_tx.send_replace(Some(connect_stream_id));

    // Sans I/O で CONNECT リクエストをエンコードする
    let request_data = {
        let mut s = state
            .lock()
            .expect("接続状態の mutex が poison されていないこと");
        let headers = ConnectRequest::new("https", &config.authority, path)
            // draft-ietf-moq-transport-23 §6.2 / draft-ietf-webtrans-http3-16 §3.3:
            // MOQT のプロトコル識別子を WT-Available-Protocols で通知する
            .available_protocols(vec![crate::MOQT_PROTOCOL.to_string()])
            .to_headers()
            .map_err(|e| {
                TransportError::Internal(format!("failed to build CONNECT headers: {e}"))
            })?;
        let h3_id = s.h3_conn.send_request(&headers, false)?;
        if h3_id != connect_stream_id {
            return Err(TransportError::Internal(format!(
                "unexpected CONNECT stream id: expected {connect_stream_id}, got {h3_id}"
            )));
        }
        let mut data = Vec::new();
        while let Some((chunk, _fin)) = s.h3_conn.take_stream_data(h3_id) {
            data.extend_from_slice(&chunk);
        }
        data
    };

    // CONNECT リクエストを送信する (fin=false)
    // draft-ietf-webtrans-http3-16 §3.2: クライアントは応答前に capsule を楽観送信してよい (MAY)。
    // 本実装は 2xx 受信まで capsule を送らない (非対応)。
    send_stream
        .send_all_bytes(Bytes::from(request_data))
        .await
        .map_err(crate::quic::QuicError::from)?;
    Ok((send_stream, recv_stream, connect_stream_id))
}

/// CONNECT レスポンスを待ち、セッション確立を確認する
///
/// 確立までは H3 の制御 / QPACK ストリームをこの future が所有し、確立に失敗した場合や
/// 途中で破棄された場合は解放する。draft-ietf-webtrans-http3-16 §3.2: クライアントは 2xx
/// 応答受信時のみセッション確立とみなす。:status を見ず HeadersEnd だけで判定すると
/// 4xx/5xx エラーレスポンスを成功と誤認するため、connect_outcome で :status を確認する。
/// §3.3 (Application Protocol Negotiation) の `WT-Protocol` の検証は h3 層が行い、
/// connect_outcome はその結果 (`SessionEstablished` / `SessionClosed`) を観測して受け取る。
/// サーバが非対応リソースに返す推奨ステータスは -16 で 404 から 405 に変わったが、
/// クライアントは 2xx 以外を一律失敗として扱うため追加の分岐は不要。
///
/// # Errors
///
/// CONNECT stream の受信失敗、h3 層の接続エラー、2xx 以外の応答、プロトコル交渉の失敗、
/// 確立前のセッション終了の場合は [`TransportError`] を返す。
async fn wait_for_connect_response(
    state: &Arc<StdMutex<ClientConnectionState>>,
    session_state: &watch::Sender<WtSessionState>,
    peer_close: &Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: &tobi_quic::Connection,
    recv_stream: &mut QuicRecvStream,
    connect_stream_id: u64,
    unblock_notify: &Notify,
) -> Result<()> {
    let mut observation = ConnectObservation::default();
    let mut session_established = false;
    while !session_established {
        tokio::select! {
            received = recv_stream.receive() => {
                let (data, fin) = match received {
                    Ok(Some(data)) => (data, false),
                    Ok(None) => (Bytes::new(), true),
                    Err(crate::quic::QuicError::Reset { error_code, .. }) => {
                        // draft-ietf-webtrans-http3-16 §6: CONNECT stream の RESET_STREAM は
                        // セッション終了である。確立後の CONNECT stream の受信タスクと同じ
                        // 経路で h3 層へ通知する (h3 層は `SessionClosed` を発行し、
                        // セッション状態も終了へ進む)
                        reset_connect_stream(
                            state,
                            session_state,
                            peer_close,
                            handle,
                            connect_stream_id,
                            error_code,
                        );
                        // 確立前に終了したため確立待ちを終える (ループのあとの判定が
                        // セッション終了のエラーを返す)
                        break;
                    }
                    Err(e) => return Err(TransportError::transport(e)),
                };
                let outcome = {
                    // feed と drain を同じロック保持で行う。ルーティングタスクも
                    // イベントを drain するため、ロックを跨ぐと CONNECT レスポンスの
                    // イベントを横取りされ得る
                    let mut s = state.lock().expect("接続状態の mutex が poison されていないこと");
                    s.feed_stream_and_drain(connect_stream_id, &data, fin)
                };
                observation.observe_events(&outcome.events);
                // イベントは CONNECT の判定だけでなくセッション状態へも反映する
                // (feed がエラーでもイベントは処理済みである)
                let feed_result = process_h3_outcome(
                    outcome,
                    session_state,
                    peer_close,
                    handle,
                    "WebTransport CONNECT stream",
                );
                // 他のタスクが drain したイベントはこの関数には届かないため、
                // 共有しているセッション状態からも drain / 終了を観測する
                observation.observe_session_state(*session_state.borrow());
                let actions = connect_actions(connect_outcome(&observation), feed_result.err());
                session_established = run_connect_actions(actions, handle)?;
                if fin { break; }
            }
            _ = unblock_notify.notified() => {
                // このループは h3 層へ入力を流さないが、drain も接続エラーを返し得る。
                // 他の経路と同じく `process_h3_outcome` に通し、接続エラーなら接続を
                // 閉じて共有状態を終了へ進めてから返す
                let outcome = {
                    let mut s = state
                        .lock()
                        .expect("接続状態の mutex が poison されていないこと");
                    s.drain_events_outcome()
                };
                observation.observe_events(&outcome.events);
                // CONNECT stream を流れない datagram は確立待ちでは使わないため捨てる。
                // エラーの切り分け (`process_h3_outcome`) は他の経路と同じである
                let feed_result = process_h3_outcome(
                    outcome,
                    session_state,
                    peer_close,
                    handle,
                    "WebTransport CONNECT setup",
                );
                observation.observe_session_state(*session_state.borrow());
                let actions = connect_actions(connect_outcome(&observation), feed_result.err());
                session_established = run_connect_actions(actions, handle)?;
            }
        }
    }

    if !session_established {
        return Err(TransportError::ConnectionClosed);
    }
    Ok(())
}

/// CONNECT stream の受信半を h3 層へ feed し続けるタスクを起動する
///
/// draft-ietf-webtrans-http3-16 §6 は CONNECT stream の close (FIN / RESET_STREAM) と
/// WT_CLOSE_SESSION の送受信をセッション終了の条件とする。h3 層 (shiguredo_http3) は
/// CONNECT stream を feed したときに `WebTransportEvent::SessionClosed` を発火するため、
/// 受信半を drop すると終了を検知できない (受信半を drop していた従来の実装では
/// `SessionClosed` が永久に発火しなかった)。
fn spawn_connect_stream_receiver(
    state: Arc<StdMutex<ClientConnectionState>>,
    session_state: watch::Sender<WtSessionState>,
    peer_close: Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: tobi_quic::Connection,
    connect_stream_id: u64,
    mut recv_stream: QuicRecvStream,
) {
    tokio::spawn(async move {
        // セッション状態の変化も待つ。自発 close (`WtSession::close`) では peer が
        // CONNECT stream を閉じるまで `receive()` が返らないため、状態を観測しないと
        // このタスクが残る。
        let mut state_watch = session_state.subscribe();
        loop {
            tokio::select! {
                received = recv_stream.receive() => match received {
                    Ok(Some(data)) => {
                        if let Err(e) = feed_connect_stream(
                            &state,
                            &session_state,
                            &peer_close,
                            &handle,
                            connect_stream_id,
                            &data,
                            false,
                        ) {
                            // draft-ietf-webtrans-http3-16 §6: WT_CLOSE_SESSION 受信後の
                            // 追加データは CONNECT stream を H3_MESSAGE_ERROR で reset する MUST。
                            // 接続は閉じない (ストリームの reset であり connection error ではない)
                            if is_close_session_extra_data_error(
                                &e,
                                *session_state.borrow(),
                            ) {
                                abort_connect_stream_with_message_error(&mut recv_stream).await;
                                break;
                            }
                            // 依存 shiguredo_http3 には `SessionClosed` を発行せずにエラーを
                            // 返す CONNECT stream の経路がある (malformed capsule / 未完成の
                            // capsule を残した FIN)。状態を `Active` のまま break すると
                            // `ensure_new_stream_allowed` / `ensure_datagram_allowed` が
                            // 新しいストリームの open と datagram の送信を許可し続けるため、
                            // 受信エラーの分岐と同じく終了として扱ってから抜ける。
                            // このタスクは `recv_stream` の drop で終わるため、ここで状態を
                            // 移さないと以降 `SessionClosed` は永久に発火しない。
                            // 接続エラーの場合は `process_h3_result` が既に接続を閉じて
                            // 状態を進めているため、この遷移は無視される (状態は戻らない)
                            update_session_state(
                                &session_state,
                                WtSessionState::ClosedByPeer,
                            );
                            break;
                        }
                    }
                    Ok(None) => {
                        // FIN (CONNECT stream の clean な close)。h3 層がセッション終了として
                        // 扱い `SessionClosed` を発火する (§6)
                        if feed_connect_stream(
                            &state,
                            &session_state,
                            &peer_close,
                            &handle,
                            connect_stream_id,
                            &[],
                            true,
                        )
                        .is_err()
                        {
                            // FIN の feed が失敗した場合も上と同じ理由で終了として扱う
                            update_session_state(
                                &session_state,
                                WtSessionState::ClosedByPeer,
                            );
                        }
                        break;
                    }
                    Err(crate::quic::QuicError::Reset { error_code, .. }) => {
                        // RESET_STREAM (CONNECT stream の abrupt な close) もセッション終了である (§6)。
                        // h3 層は Sans I/O のため、I/O 層からの通知で `SessionClosed` を発火する
                        reset_connect_stream(
                            &state,
                            &session_state,
                            &peer_close,
                            &handle,
                            connect_stream_id,
                            error_code,
                        );
                        break;
                    }
                    Err(e) => {
                        // 受信の異常終了も §6 の「CONNECT stream が close した場合」に当たるため
                        // セッション終了として扱う。状態を `Active` のまま残すと
                        // `ensure_new_stream_allowed` / `ensure_datagram_allowed` が新しい
                        // ストリームの open と datagram の送信を許可し続ける
                        tracing::warn!("CONNECT stream receive error: {e}");
                        update_session_state(
                            &session_state,
                            WtSessionState::ClosedByPeer,
                        );
                        break;
                    }
                },
                _ = wait_until_terminated(&mut state_watch) => {
                    // セッション終了を観測したら、CONNECT stream 自身の受信半も
                    // `WT_SESSION_GONE` で中断する。§6 はセッション終了を検知したときに
                    // "abort reading on the receive side of all unidirectional and
                    // bidirectional streams" を MUST とし、`WT_CLOSE_SESSION` を送った側にも
                    // 同じ中断を定める。中断しないと `ReceiveStream` の drop で
                    // `stop_sending(0x0)` が送られ、プロトコルコードが peer へ伝わらない。
                    //
                    // `wait_until_terminated` は `abort_streams` が真になったときのほか、
                    // 状態を配る sender が drop されたときにも返る。後者は状態を観測できない
                    // 場合であり、送信しても失敗する (production では通常到達しない)。
                    // 観測した状態は問わず、受信半の中断だけを行う
                    abort_connect_stream_read(&mut recv_stream).await;
                    break;
                }
            }
        }
    });
}

/// HTTP/3 の制御 / QPACK ストリームを QUIC 接続が閉じるまで保持する
///
/// WebTransport セッションの終了だけでこれらの送信ハンドルを破棄すると、QUIC 接続が
/// 開いたままストリームがリセットされ、ピアで `H3_CLOSED_CRITICAL_STREAM` になり得る
/// (RFC 9114 §6.2.1 / RFC 9204 §4.2)。一方、QUIC の終了後は保持する必要がない。
async fn hold_h3_critical_streams(handle: tobi_quic::Connection, streams: [SendStream; 3]) {
    let _ = handle.closed().await;
    drop(streams);
}

/// CONNECT stream から読んだデータを h3 層へ流し、イベントをセッション状態へ反映する
///
/// 戻り値はその入力のあとも CONNECT stream を読み続けるかどうか (h3 層がエラーを返した場合は
/// false)。feed がエラーでも `feed_stream_to_h3` が drain したイベントを処理してから返るため、
/// 同じチャンクで届いたセッション終了 (§6) を取りこぼさない。
/// datagram は CONNECT stream を流れないため、`process_h3_events` の戻り値は捨てる。
///
/// h3 層が返した接続エラーは [`process_h3_result`] が接続を閉じて共有状態を終了へ進める。
/// エラーの内容はここではログに出さない (`process_h3_result` が経路の種別とともに warn へ
/// 残している)。
fn feed_connect_stream(
    state: &Arc<StdMutex<ClientConnectionState>>,
    session_state: &watch::Sender<WtSessionState>,
    peer_close: &Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: &tobi_quic::Connection,
    stream_id: u64,
    data: &[u8],
    fin: bool,
) -> Result<()> {
    feed_stream_to_h3(
        state,
        session_state,
        peer_close,
        handle,
        stream_id,
        data,
        fin,
    )
}

/// CONNECT stream がセッション終了後の追加データで `H3_MESSAGE_ERROR` になったかを返す
///
/// draft-ietf-webtrans-http3-16 §6 (Session Termination) は
/// "If any additional stream data is received on the CONNECT stream after receiving a
/// WT_CLOSE_SESSION capsule, the stream MUST be reset with code H3_MESSAGE_ERROR." と定める。
/// 依存 shiguredo_http3 は malformed capsule と WT_CLOSE_SESSION 後の追加データの
/// どちらでも `Error::StreamError(MessageError)` を返すため、セッションが終了しているかで
/// 判別する。判別を純関数に切り出し、I/O ハンドルを持たないテストから固定できるようにする。
fn is_close_session_extra_data_error(
    error: &TransportError,
    session_state: WtSessionState,
) -> bool {
    session_policy(session_state).abort_streams
        && matches!(
            error,
            TransportError::Http3(shiguredo_http3::Error::StreamError(
                H3ErrorCode::MessageError
            ))
        )
}

/// CONNECT stream の受信半を `H3_MESSAGE_ERROR` で中断する (§6)
///
/// `H3_MESSAGE_ERROR` は HTTP/3 のプロトコルエラーコードであり、§4.4 のアプリケーション
/// エラーコードの remap (`moqt_to_wt_code`) を通さない (`StreamErrorCode::Protocol`)。
/// 数値は 実装側で再定義せず依存 crate の定義を使う。
async fn abort_connect_stream_with_message_error(recv_stream: &mut QuicRecvStream) {
    let error =
        stream_application_error(StreamErrorCode::Protocol(H3ErrorCode::MessageError as u64))
            .expect("H3_MESSAGE_ERROR fits in the QUIC application error code range");
    match recv_stream.stop_sending(error).await {
        Ok(()) => {
            tracing::debug!("Reset the WebTransport CONNECT stream with H3_MESSAGE_ERROR");
        }
        Err(e) => {
            tracing::warn!(
                "Failed to reset the WebTransport CONNECT stream with H3_MESSAGE_ERROR: {e}"
            );
        }
    }
}

/// CONNECT stream の RESET_STREAM を h3 層へ伝え、イベントをセッション状態へ反映する
///
/// h3 層へは `error_code` だけを渡す (`ClientConnectionState::process_stream_reset`)。
/// 戻り値を使わないのは、接続エラーの扱いが `process_h3_outcome` の中で完結しているためである。
fn reset_connect_stream(
    state: &Arc<StdMutex<ClientConnectionState>>,
    session_state: &watch::Sender<WtSessionState>,
    peer_close: &Arc<StdMutex<Option<PeerSessionClose>>>,
    handle: &tobi_quic::Connection,
    stream_id: u64,
    error_code: u64,
) {
    let outcome = {
        let mut s = state
            .lock()
            .expect("接続状態の mutex が poison されていないこと");
        s.process_stream_reset(stream_id, error_code)
    };
    let _ = process_h3_outcome(
        outcome,
        session_state,
        peer_close,
        handle,
        "WebTransport CONNECT stream RESET_STREAM",
    );
}

/// CONNECT stream の受信半を `WT_SESSION_GONE` で中断する (draft-ietf-webtrans-http3-16 §6)
///
/// §6 はセッション終了を検知したら "abort reading on the receive side of all unidirectional
/// and bidirectional streams associated with the session ... using the WT_SESSION_GONE error
/// code" を MUST とする。CONNECT stream 自身も対象に含まれるため、peer 主導の終了を観測した
/// ときに受信半へ STOP_SENDING を送る。`WT_SESSION_GONE` はプロトコルコードであり §4.4 の
/// remap を通さない (`StreamErrorCode::Protocol`)。
async fn abort_connect_stream_read(recv_stream: &mut QuicRecvStream) {
    // `WT_SESSION_GONE` (0x170d7b68) は QUIC の application error code の範囲に収まるため失敗しない
    let error = stream_application_error(session_gone_code())
        .expect("WT_SESSION_GONE fits in the QUIC application error code range");
    match recv_stream.stop_sending(error).await {
        Ok(()) => {
            tracing::debug!("Aborted reading the WebTransport CONNECT stream with WT_SESSION_GONE");
        }
        Err(e) => {
            tracing::warn!(
                "Failed to abort reading the WebTransport CONNECT stream with WT_SESSION_GONE: {e}"
            );
        }
    }
}

/// peer の SETTINGS 受信を待つ
///
/// draft-ietf-webtrans-http3-17 Section 3.1 / 4.6 は WebTransport CONNECT の送信前に
/// peer の SETTINGS を受信していることを要求する。待たずに送ると
/// `WtSetupError::PeerSettingsNotReceived` で失敗する。
/// peer の SETTINGS はサーバーの制御ストリーム (単方向) で届き、受信タスクが
/// HTTP/3 状態へ流し込むたびに `notify` で通知する。
///
/// peer の SETTINGS を受信しても共通の WebTransport draft 版が無い場合
/// (`negotiated_wt_draft_version()` が `None`) は、CONNECT を送らずに
/// [`TransportError::InvalidState`] を返す (draft-ietf-webtrans-http3-17 §7.1)。
///
/// 共有するセッション状態が終了へ進んだ場合も待機を終える。peer の制御ストリームが SETTINGS
/// 以外のフレームで始まると h3 層は接続エラー (`H3_MISSING_SETTINGS`) を記録し、以後の入力を
/// 処理しないため SETTINGS は永久に届かない。待ち続けると接続を閉じた原因と無関係な
/// タイムアウトのエラーになり、接続エラーの原因が分からなくなる。
async fn wait_for_peer_settings(
    state: &Arc<StdMutex<ClientConnectionState>>,
    notify: &Notify,
    session_state: &mut watch::Receiver<WtSessionState>,
) -> Result<()> {
    /// peer SETTINGS を待つ上限 (ms)
    ///
    /// サーバーは接続直後に制御ストリームを開くため通常は 1 RTT 以内に届く。
    /// 届かない場合は接続が壊れているため、待ち続けずに失敗させる。
    const PEER_SETTINGS_TIMEOUT_MS: u64 = 10_000;

    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(PEER_SETTINGS_TIMEOUT_MS);
    loop {
        // 条件確認より先に通知の受信登録を行う (取りこぼしを避ける)
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let s = state
                .lock()
                .expect("接続状態の mutex が poison されていないこと");
            if s.h3_conn.peer_settings().is_some() {
                // draft-ietf-webtrans-http3-17 §7.1: 共通版が無い peer とは CONNECT を
                // 開始しない。旧 codepoint だけの peer は `None` になる
                if s.h3_conn.negotiated_wt_draft_version().is_none() {
                    return Err(TransportError::InvalidState(
                        "no common WebTransport draft version with the peer".to_string(),
                    ));
                }
                return Ok(());
            }
        }
        tokio::select! {
            _ = &mut notified => {}
            // セッションの終了 (§6) や接続エラーを観測した場合は SETTINGS を待たない。
            // 接続を閉じた原因は `process_h3_result` の warn に残っており、ここでは
            // 「このセッションではもう受信できない」ことだけを呼び出し元へ返す
            _ = wait_until_terminated(session_state) => {
                return Err(TransportError::ConnectionClosed);
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(TransportError::Internal(
                    "peer SETTINGS not received before WebTransport CONNECT".to_string(),
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WebTransport セッション
// ---------------------------------------------------------------------------

/// WebTransport セッション
///
/// `state` は `ClientConnectionState` (HTTP/3 の Sans I/O 状態) を `Arc<StdMutex<...>>` で
/// 共有する。datagram 受信タスクと各ストリーム操作が並行して状態を更新するため
/// `Mutex` で保護するが、各操作は await をまたがず短時間で完結する。
///
/// `session_state` は §6 の終了 / §4.7 の drain / h3 層が返した接続エラーを各タスクへ
/// 配る `watch` である。ストリームを所有するタスクは自分では状態を更新せず、この watch の
/// 変化を観測して自分のストリームを中断する (`wait_until_terminated` を参照)。
pub struct WtSession {
    session_id: u64,
    /// ピアが `reset_stream_at` transport parameter を提示しているか
    ///
    /// WebTransport のデータストリームの reset に `RESET_STREAM_AT` を使えるかどうか
    /// (draft-ietf-webtrans-http3-16 §4.4)。
    reset_stream_at_supported: bool,
    handle: tobi_quic::Connection,
    /// CONNECT stream の送信側
    connect_send: SendStream,
    /// 単方向受信ストリームの receiver。`take_uni_receiver` で取り出すと None になる
    uni_rx: Option<mpsc::Receiver<WtRecvStream>>,
    /// 双方向受信ストリームの receiver。`take_bi_receiver` で取り出すと None になる
    bi_rx: Option<mpsc::Receiver<(WtSendStream, WtRecvStream)>>,
    /// peer の STOP_SENDING の観測 receiver。`take_stop_sending_receiver` で取り出すと None になる
    stop_sending_rx: Option<crate::quic::StopSendingReceiver>,
    state: Arc<StdMutex<ClientConnectionState>>,
    /// セッション状態 (§6 の終了 / §4.7 の drain / h3 層が返した接続エラー) を配る sender
    session_state: watch::Sender<WtSessionState>,
    /// peer の WT_CLOSE_SESSION が運んだ終了コードと理由 (観測前は `None`)
    peer_close: Arc<StdMutex<Option<PeerSessionClose>>>,
    /// セッション終了時に WT_SESSION_GONE で中断するアクティブストリームの台帳
    streams: StreamRegistry,
    /// ストリーム中断の監視タスクを WtSession の drop で終了させる sender
    ///
    /// WtSession が drop されると sender が drop され、監視タスクが終了して接続ハンドルを
    /// 手放す。これにより監視タスクが接続を保持し続けない。
    _stream_monitor_shutdown: oneshot::Sender<()>,
    /// 接続の所有者が drop されたときに接続を閉じるガード
    _close_guard: ConnectionCloseGuard,
}

impl WtSession {
    /// 競争に負けたセッションを閉じる
    ///
    /// 受信タスクと `hold_h3_critical_streams` が接続ハンドルを保持するため、drop だけでは
    /// 接続が idle timeout まで残ることがある。明示的に close を送って接続を終了させる。
    pub(crate) fn discard(self) {
        // `_close_guard` の Drop が接続を閉じる
        drop(self);
    }

    /// 現在のセッションの状態を返す
    ///
    /// 状態を配る sender から直接読む。読み取りロックはこの式の中だけで解放されるため、
    /// 待機中のタスクに影響しない。
    fn session_state(&self) -> WtSessionState {
        *self.session_state.borrow()
    }

    /// セッション状態の変更を観測する receiver を作る
    ///
    /// 受信ループのように `WtSession` のロックを保持せずに待つタスクが、セッション終了を
    /// 観測するために使う。既に終了している場合は `wait_until_terminated` がすぐに返る。
    pub(crate) fn session_state_receiver(&self) -> watch::Receiver<WtSessionState> {
        self.session_state.subscribe()
    }

    /// peer が WT_CLOSE_SESSION で通知した終了コードと理由を返す
    ///
    /// 観測前は `None` を返す。`close_error_code` は WT_CLOSE_SESSION の Application Error
    /// Code であり、`error_code` (WT_SESSION_GONE などの HTTP/3 のコード) ではない。
    /// WT_CLOSE_SESSION を伴わない終了 (CONNECT stream の FIN / RESET_STREAM) では
    /// コード 0 / 空文字列として記録される。
    pub(crate) fn peer_session_close(&self) -> Option<PeerSessionClose> {
        self.peer_close
            .lock()
            .expect("peer close 情報の mutex が poison されていないこと")
            .clone()
    }

    /// 新しいストリームを開ける状態かを確認する
    ///
    /// draft-ietf-webtrans-http3-16 §6 はセッション終了の検知後に新しいストリームを開くことを
    /// 禁じ (MUST NOT)、§4.7 の drain の通知後もセッションの利用は許す (MAY) が、本実装は
    /// drain を「できるだけ早く終了する」合図として扱い、新規ストリームの open を拒否する。
    ///
    /// どちらの状態でも MOQT 層へは `ConnectionClosed` を返す。MOQT 層に必要な情報は
    /// 「このセッションでは新しい作業を始められない」ことで、drain と終了で呼び出し側の
    /// 動作が変わらないためである。
    fn ensure_new_stream_allowed(&self) -> Result<()> {
        let state = self.session_state();
        if session_policy(state).reject_new_streams {
            // 呼び出し側 (MOQT 層 / transport の受信ループ) はこのエラーをセッション終了と
            // して扱い、info (受信ループの終了) または warn (後始末の送信失敗) でログする。
            // ここでは debug に留めて二重にログを出さない
            tracing::debug!(
                "Refusing to open a new WebTransport stream: session state is {state:?}"
            );
            return Err(TransportError::ConnectionClosed);
        }
        Ok(())
    }

    /// datagram を送れる状態かを確認する
    ///
    /// 判定の理由は `ensure_new_stream_allowed` を参照する。
    fn ensure_datagram_allowed(&self) -> Result<()> {
        let state = self.session_state();
        if session_policy(state).reject_datagrams {
            // 拒否の理由は `ensure_new_stream_allowed` と同じである
            tracing::debug!("Refusing to send a WebTransport datagram: session state is {state:?}");
            return Err(TransportError::ConnectionClosed);
        }
        Ok(())
    }

    /// 単方向送信ストリームを開く
    pub async fn open_uni_stream(&mut self) -> Result<WtSendStream> {
        self.ensure_new_stream_allowed()?;
        // ストリーム枠が空くまで待つ必要があるため、`open_send_stream` ではなく
        // `open_send_stream_wait` を使う
        let stream = self
            .handle
            .open_send_stream_wait()
            .await
            .map_err(TransportError::transport)?;
        let stream_id: u64 = stream.id();
        let mut send = stream;

        // WT 単方向ストリームヘッダー (0x54 + session_id) を送信する
        let mut header = Vec::new();
        // session_id は CONNECT stream ID である (client 起動の双方向、session_id % 4 == 0)
        StreamHeader::new(self.session_id)
            .expect("session_id must be a client-initiated bidirectional stream ID")
            .encode_unidirectional(&mut header);
        let header_len =
            u32::try_from(header.len()).expect("WebTransport header length fits in u32");
        // STOP_SENDING 応答と drop 時の自動 reset でも WebTransport ヘッダー長を
        // Reliable Size にする (draft-ietf-webtrans-http3-17 §4.4)。
        // ヘッダー送出より前に設定し、直後に STOP_SENDING が届く競合を避ける。
        set_reliable_reset_prefix(
            &mut send,
            u64::from(header_len),
            self.reset_stream_at_supported,
        )
        .await?;
        send.send_all_bytes(Bytes::from(header))
            .await
            .map_err(crate::quic::QuicError::from)?;

        // セッション終了後に開いたストリームは台帳に登録できないため、WT_SESSION_GONE で
        // 中断して終了として返す (draft-ietf-webtrans-http3-17 §6)。
        let Some(send_guard) = self.streams.register_send(stream_id, u64::from(header_len)) else {
            send.set_drop_error_code(WtErrorCode::SessionGone as u64);
            abort_session_gone_send(
                &self.handle,
                stream_id,
                u64::from(header_len),
                self.reset_stream_at_supported,
            )
            .await;
            return Err(TransportError::ConnectionClosed);
        };

        Ok(WtSendStream {
            stream_id,
            send,
            header_len,
            sent_data_len: 0,
            reset_stream_at_supported: self.reset_stream_at_supported,
            session_state: self.session_state_receiver(),
            send_guard: Some(Box::new(send_guard)),
        })
    }

    /// 単方向受信ストリームを受け付ける
    ///
    /// `take_uni_receiver` で receiver を取り出した後は `StreamClosed` を返す。
    pub async fn accept_uni_stream(&mut self) -> Result<WtRecvStream> {
        let rx = self.uni_rx.as_mut().ok_or(TransportError::StreamClosed)?;
        rx.recv().await.ok_or(TransportError::StreamClosed)
    }

    /// 単方向受信ストリームの receiver を取り出す
    ///
    /// `accept_uni_stream` は `&mut self` の await であり、`Arc<Mutex<WtSession>>` を
    /// 共有していると待機中ロックを保持してしまう。受信ループのように長く待つ呼び出しは
    /// receiver を取り出してロック外で `recv()` する。
    /// 取り出しは 1 回だけで、2 回目以降は None を返す。
    pub fn take_uni_receiver(&mut self) -> Option<mpsc::Receiver<WtRecvStream>> {
        self.uni_rx.take()
    }

    /// 双方向受信ストリームの receiver を取り出す
    ///
    /// 詳細は `take_uni_receiver` を参照する。
    pub fn take_bi_receiver(&mut self) -> Option<mpsc::Receiver<(WtSendStream, WtRecvStream)>> {
        self.bi_rx.take()
    }

    /// peer の STOP_SENDING の観測 receiver を取り出す
    ///
    /// 詳細は `take_uni_receiver` を参照する。
    pub fn take_stop_sending_receiver(&mut self) -> Option<crate::quic::StopSendingReceiver> {
        self.stop_sending_rx.take()
    }

    /// peer から受信した STOP_SENDING を h3 層へ通知する
    ///
    /// h3 層は Sans I/O のため、I/O 層が通知しないと STOP_SENDING を処理できない
    /// (draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams))。通知で発行される
    /// イベントは h3 層の状態更新として drain する (MOQT 層はフレーム観測でコードを
    /// 既に持っているため、イベントの内容は使わない)。
    /// h3 層が返したエラーはセッション状態へ反映し、接続エラーなら接続を閉じる。
    pub(crate) fn notify_received_stop_sending(
        &mut self,
        stream_id: u64,
        error_code: u64,
    ) -> Result<()> {
        let outcome = {
            let mut state = self
                .state
                .lock()
                .expect("接続状態の mutex が poison されていないこと");
            state.process_stop_sending(stream_id, error_code)
        };
        process_h3_outcome(
            outcome,
            &self.session_state,
            &self.peer_close,
            &self.handle,
            "WebTransport STOP_SENDING",
        )
    }

    /// 双方向ストリームを開く (draft-ietf-webtrans-http3-17 Section 4.3)
    pub async fn open_bi_stream(&mut self) -> Result<WtBiStream> {
        self.ensure_new_stream_allowed()?;
        let stream = self
            .handle
            .open_bidirectional_stream_wait()
            .await
            .map_err(TransportError::transport)?;
        let stream_id: u64 = stream.id();
        let (mut send, recv) = stream.split();
        let mut recv = QuicRecvStream::new(recv);

        let mut header = Vec::new();
        // session_id は CONNECT stream ID である (client 起動の双方向、session_id % 4 == 0)
        StreamHeader::new(self.session_id)
            .expect("session_id must be a client-initiated bidirectional stream ID")
            .encode_bidirectional(&mut header);
        let header_len =
            u32::try_from(header.len()).expect("WebTransport header length fits in u32");
        // STOP_SENDING 応答と drop 時の自動 reset でも WebTransport ヘッダー長を
        // Reliable Size にする (draft-ietf-webtrans-http3-17 §4.4)。
        // ヘッダー送出より前に設定し、直後に STOP_SENDING が届く競合を避ける。
        set_reliable_reset_prefix(
            &mut send,
            u64::from(header_len),
            self.reset_stream_at_supported,
        )
        .await?;
        send.send_all_bytes(Bytes::from(header))
            .await
            .map_err(crate::quic::QuicError::from)?;

        // セッション終了後に開いたストリームは台帳に登録できないため、両方向を
        // WT_SESSION_GONE で中断して終了として返す (draft-ietf-webtrans-http3-17 §6)。
        let Some((send_guard, recv_guard)) = self
            .streams
            .register_bidirectional(stream_id, u64::from(header_len))
        else {
            send.set_drop_error_code(WtErrorCode::SessionGone as u64);
            recv.set_drop_error_code(WtErrorCode::SessionGone as u64);
            abort_session_gone_send(
                &self.handle,
                stream_id,
                u64::from(header_len),
                self.reset_stream_at_supported,
            )
            .await;
            abort_session_gone_recv(&self.handle, stream_id).await;
            return Err(TransportError::ConnectionClosed);
        };
        let wt_send = WtSendStream {
            stream_id,
            send,
            header_len,
            sent_data_len: 0,
            reset_stream_at_supported: self.reset_stream_at_supported,
            session_state: self.session_state_receiver(),
            send_guard: Some(Box::new(send_guard)),
        };
        let wt_recv = WtRecvStream::new(
            stream_id,
            recv,
            Vec::new(),
            self.session_state_receiver(),
            Some(recv_guard),
        );
        Ok(WtBiStream {
            send: wt_send,
            recv: wt_recv,
        })
    }

    /// セッションをクローズする (draft-ietf-webtrans-http3-16 §6)
    ///
    /// 32 ビットに収まる close code は `WT_CLOSE_SESSION` を送り、直後に CONNECT stream へ
    /// FIN を送る (MUST)。Application Error Message が 1024 バイトを超える場合は UTF-8 境界で
    /// truncate する (MUST)。
    ///
    /// 32 ビットに収まらない close code は QUIC の `CONNECTION_CLOSE` で接続を閉じる
    /// ([`MoqtCloseCode::ConnectionClose`])。`WT_CLOSE_SESSION` capsule の Application Error Code は
    /// 32 ビットであり (draft-ietf-webtrans-http3-16 §6)、MOQT §13 (Grease) の greasing 値は
    /// 32 ビットを超え得る。同じ §6 は CONNECT stream の close もセッション終了の条件とするため、
    /// 詳細メッセージは送れないが接続レベルの close に切り替える。varint の上限 (2^62-1) を
    /// 超える値は `Error::UNKNOWN` に落とす (コードは伝わらない)。
    ///
    /// 送信の前にセッション状態を終了へ移す。§6 はセッション終了を検知したら関連する
    /// 全 uni / bidi ストリームを `WT_SESSION_GONE` で中断する MUST を定めるが、中断は
    /// ストリームを所有するタスクが状態変化を観測して行う (この関数はストリームを保持しない)。
    /// 接続レベルの close でも状態を終了へ移すため、新規ストリーム / datagram の拒否と
    /// 既存ストリームの中断は同じように効く。
    ///
    /// 受信側の §6 の処理 (CONNECT stream の受信半への `STOP_SENDING` with `WT_SESSION_GONE`、
    /// `WT_CLOSE_SESSION` 受信後の追加データの `H3_MESSAGE_ERROR` reset) は、この関数ではなく
    /// CONNECT stream の受信経路が処理する。
    pub async fn close(&mut self, code: MoqtCloseCode, reason: &str) -> Result<()> {
        update_session_state(&self.session_state, WtSessionState::ClosedLocally);
        let code = match code {
            MoqtCloseCode::Capsule(code) => code,
            MoqtCloseCode::ConnectionClose(code) => {
                // RFC 9000 §19.19: application error code は varint。`moqt_close_code` が
                // 上限を判定済みのため、そのまま載せられる
                self.handle
                    .close_application(code, &[])
                    .await
                    .map_err(TransportError::transport)?;
                return Ok(());
            }
            MoqtCloseCode::ConnectionCloseUnknown => {
                self.handle
                    .close_application(0, &[])
                    .await
                    .map_err(TransportError::transport)?;
                return Ok(());
            }
        };
        let capsule = Capsule::CloseSession {
            error_code: code,
            message: truncate_close_session_message(reason).to_string(),
        };
        let mut buf = Vec::new();
        // CONNECT ストリーム上の capsule は Capsule Protocol に従い HTTP/3 の DATA フレームで
        // 運ぶ (RFC 9297 §3.2 (The Capsule Protocol) / draft-ietf-webtrans-http3-16 §2.1.2
        // (Capsule-Based WebTransport over HTTP/3))。カプセル本体だけを書くと、ピアの h3 層は
        // 先頭バイトを未知のフレーム種別として扱い capsule を解釈できない。`encode_as_data_frame`
        // は DATA フレームの種別と長さを前置する。
        capsule.encode_as_data_frame(&mut buf);
        self.connect_send
            .send_all_bytes(Bytes::from(buf))
            .await
            .map_err(crate::quic::QuicError::from)?;
        // draft-ietf-webtrans-http3-16 §6 (Session Termination):
        // WT_CLOSE_SESSION 送信後は CONNECT stream に即座に FIN を送る (MUST)
        self.connect_send
            .finish()
            .await
            .map_err(TransportError::transport)
    }

    /// WebTransport セッションにバッファリングされた datagram を取り出す (subscriber 側で使用)
    ///
    /// h3 層のイベントを `process_h3_events` に通すため、イベントに `SessionClosed` /
    /// `SessionDraining` が含まれていても取りこぼさない。受信を継続できない終了を検知している
    /// 場合は MOQT 層の受信ループを待たせないよう `ConnectionClosed` を返すが、同じバッチで
    /// 取り出した datagram は捨てない (`resolve_buffered_datagrams` を参照)。
    ///
    /// `drain_events` は h3 層が接続エラーを返した接続では同じエラーを返す (`process_h3_result`
    /// が接続エラーの発生源であり、この関数はその接続エラーを観測する経路の 1 つ)。イベントを
    /// 取り出せなくても、既に保持した datagram は先に返す。保持分がなくなったら、
    /// 接続エラーは他の受信経路と同じ `ConnectionClosed` に畳んで返す。
    pub fn take_buffered_datagrams(&self) -> Result<Vec<Vec<u8>>> {
        let (events, datagrams) = {
            let mut s = self
                .state
                .lock()
                .expect("接続状態の mutex が poison されていないこと");
            // 接続エラーは接続を閉じた終了であり、読み出し側には「このセッションではもう受信
            // できない」ことだけを伝える (接続エラーの内容は `process_h3_result` が warn に
            // 残している)。それ以外のエラーは原因を保持したまま返し、購読を静かに止めない
            let events = match s.drain_events() {
                Ok(events) => events,
                Err(e) if connection_error_code(&e).is_some() => {
                    return resolve_buffered_datagrams(
                        s.take_datagrams(),
                        WtSessionState::ConnectionFailed,
                    );
                }
                Err(e) => return Err(TransportError::Http3(e)),
            };
            (events, s.take_datagrams())
        };
        let _ = process_h3_events(
            events,
            &self.session_state,
            &self.peer_close,
            Some(&self.handle),
        );
        resolve_buffered_datagrams(datagrams, self.session_state())
    }

    /// 送信可能な最大 datagram ペイロードサイズを返す
    ///
    /// draft-ietf-webtrans-overview-14 §4.2: 「The application MUST be provided with the
    /// maximum datagram size that it can send.」
    /// QUIC の DATAGRAM ペイロード上限から HTTP/3 datagram のヘッダー長 (Quarter Stream ID
    /// の可変長整数) を引いた値を返す。HTTP/3 datagram は空 payload でも
    /// `send_datagram` がヘッダー付きのバイト列を返すため、その長さを overhead として求める。
    /// datagram がネゴシエーションされていない場合や、セッションが終了・drain している
    /// 場合は `None` を返す。
    pub async fn max_datagram_size(&self) -> Option<usize> {
        self.ensure_datagram_allowed().ok()?;
        let overhead = {
            let s = self
                .state
                .lock()
                .expect("接続状態の mutex が poison されていないこと");
            s.h3_conn.send_datagram(self.session_id, &[]).ok()?.len()
        };
        let quic_max = self.handle.max_datagram_size().await?;
        Some(quic_max.saturating_sub(overhead))
    }

    /// datagram を送信する (publisher 側で使用)
    ///
    /// HTTP Datagram フォーマットでエンコードし、QUIC の DATAGRAM で送信する。
    /// `state` のロックは HTTP Datagram 生成後に解放してから送信し、デッドロックを回避する。
    /// セッション終了 / drain の検知後は新しい datagram を送らない (§6 の MUST NOT / §4.7)。
    pub async fn send_datagram(&self, payload: &[u8]) -> Result<()> {
        self.ensure_datagram_allowed()?;
        let datagram_bytes = {
            let s = self
                .state
                .lock()
                .expect("接続状態の mutex が poison されていないこと");
            s.h3_conn.send_datagram(self.session_id, payload)?
        };
        // 送信キューの空きができるまで待つ。待たずに捨てるとメディアが飛ぶ
        self.handle
            .send_datagram_wait(Bytes::from(datagram_bytes))
            .await
            .map_err(TransportError::transport)
    }
}

/// 取り出した datagram とセッションの状態から `take_buffered_datagrams` の戻り値を決める純関数
///
/// セッション終了 (§6) を検知しても、同じバッチで取り出した datagram は捨てない
/// (終了直前の datagram を落とすと、peer が送った最後の object が届かない)。
/// 次回の呼び出しでは取り出せるイベントが無いため、datagram が空で終了を検知している
/// 場合だけ `ConnectionClosed` を返し、MOQT 層の受信ループを待たせない。
///
/// h3 層の接続エラーを検知した場合 (`ConnectionFailed`) も同じ扱いである (接続を閉じるため、
/// 以後 datagram は取り出せない)。drain (§4.7) は終了ではないため、空でも返さない。
fn resolve_buffered_datagrams(
    datagrams: Vec<Vec<u8>>,
    state: WtSessionState,
) -> Result<Vec<Vec<u8>>> {
    // セッションが終了したかどうかは `session_policy` の `abort_streams` で判断する
    if datagrams.is_empty() && session_policy(state).abort_streams {
        return Err(TransportError::ConnectionClosed);
    }
    Ok(datagrams)
}

// ---------------------------------------------------------------------------
// WebTransport のエラーコード変換
// ---------------------------------------------------------------------------

/// MOQT のエラーコードを WebTransport の HTTP/3 エラーコードへ remap する
///
/// draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams) は、WebTransport の
/// アプリケーションエラーコード (0x00000000-0xffffffff) を WT_APPLICATION_ERROR の範囲へ
/// remap する MUST を定める。0x00000000 が 0x52e4a40fa8db、0xffffffff が 0x52e5ac983162 に
/// 対応し、予約コードポイント (0x1f * N + 0x21) はスキップする。
/// 変換自体は `shiguredo_http3::webtransport::ApplicationErrorCode` に実装済みのものを使う。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
///
/// MOQT のエラーコードは §12.5 (Stream Reset Error Codes) の登録値だけでなく、
/// §13 (Grease) の greasing 値 (`0x7f * N + 0x9D`。`0x9D, 0x11C, ..., 0x3fffffffffffffde` を取り得る) も含む。
/// §16.12.4 の Stream Reset Error Codes registry も同じ greasing 予約を持つ。
/// §4.4 は WebTransport のアプリケーションエラーコードを 32 ビットに限るため、
/// 32 ビットを超える greasing 値は WebTransport 経路では remap できずリセットを送れない。
/// 黙って切り捨てずエラーにする (2^32 以上 2^62 未満は従来は remap せず wire に載っていたため、
/// この防御は挙動変更になる)。公開 API (`Session::reset_outgoing_data_stream_with_code` など) は
/// 任意の `u64` を受け付けるため、32 ビットを超える値が到達し得る。
/// この制限は §4.4 の u32 制限に由来し、`RequestStreamEnd` の型や greasing の扱いとは別に
/// WebTransport 経路の既知の制限として扱う。
fn moqt_to_wt_code(code: u64) -> Result<u64> {
    let app_code = u32::try_from(code).map_err(|_| {
        TransportError::Internal(format!(
            "MOQT error code {code:#x} does not fit in a WebTransport application error code (0x00000000-0xffffffff)"
        ))
    })?;
    Ok(ApplicationErrorCode::to_http3_code(app_code))
}

/// HTTP/3 のエラーコードを WebTransport のアプリケーションエラーコードへ戻す
///
/// WT_APPLICATION_ERROR の範囲外のコード (WT_SESSION_GONE = 0x170d7b68 などのプロトコルコード) と
/// 予約コードポイント (0x1f * N + 0x21) は `None` を返す (draft-ietf-webtrans-http3-16 §4.4)。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
fn wt_to_moqt_code(http3_code: u64) -> Option<u32> {
    ApplicationErrorCode::from_http3_code(http3_code)
}

/// RESET_STREAM で受信した HTTP/3 のエラーコードを `RequestStreamEnd::Reset` へ入れる値に変換する
///
/// remap できれば MOQT のエラーコードを `Some` で返し、できない場合は `None` を返す。
/// 「アプリケーションエラーコード無し」は [`RequestStreamEnd::Reset`] の `error_code: None` で表す。
/// 変換則と warn 文言は [`remap_received_error_code`] を参照する。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
fn wt_reset_error_code(http3_code: u64) -> Option<u64> {
    remap_received_error_code(RemapSource::ResetStream, http3_code)
}

/// STOP_SENDING で受信した HTTP/3 のエラーコードを Session API へ入れる値に変換する
///
/// remap できれば MOQT のエラーコードを `Some` で返し、できない場合は `None` を返す。
/// 「アプリケーションエラーコード無し」は Session API の `error_code: None` で表す。
/// 変換則と warn 文言は [`remap_received_error_code`] を参照する。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(crate) fn wt_stop_sending_error_code(http3_code: u64) -> Option<u64> {
    remap_received_error_code(RemapSource::StopSending, http3_code)
}

/// remap の対象となる受信フレーム
///
/// warn 文言に載せるフレーム名を型で固定し、文字列の綴り間違いでログが壊れるのを防ぐ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemapSource {
    /// RESET_STREAM で受信したコード
    ResetStream,
    /// STOP_SENDING で受信したコード
    StopSending,
}

impl RemapSource {
    /// warn 文言に載せるフレーム名
    fn frame_name(self) -> &'static str {
        match self {
            RemapSource::ResetStream => "RESET_STREAM",
            RemapSource::StopSending => "STOP_SENDING",
        }
    }
}

/// peer から受信した HTTP/3 のエラーコードを MOQT のコードへ戻す共通処理
///
/// remap できれば MOQT のエラーコードを `Some` で返す。remap できない場合は §4.4 の
/// "the stream is still considered reset, but the error code is not mapped to a WebTransport
/// application error code." / "The WebTransport implementation SHOULD deliver this to the
/// application as a stream reset with no application error code." に従い `None` を返し、
/// wire の HTTP/3 コードは `tracing::warn!` でログに残す。
/// §4.4 は予約コードポイント (0x1f * N + 0x21) を remap の対象から除外する (MUST) ため、
/// 予約コードポイントも範囲外のコードと同じく「アプリケーションエラーコード無し」になる。
///
/// [`RemapSource`] で warn 文言のフレーム名を分け、ログの読み手がどちらのフレームで
/// 受信したコードなのかを区別できるようにする。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
fn remap_received_error_code(source: RemapSource, http3_code: u64) -> Option<u64> {
    match wt_to_moqt_code(http3_code) {
        Some(code) => Some(u64::from(code)),
        None => {
            let frame_name = source.frame_name();
            if ApplicationErrorCode::is_application_error(http3_code) {
                // 数値上は WT_APPLICATION_ERROR の範囲内だが予約コードポイント (0x1f * N + 0x21)。
                // 依存に予約コードポイントの判定 API が無いため、`from_http3_code` が None を返す条件と
                // `is_application_error` が範囲だけを見ることの組み合わせで判定している。
                // shiguredo_http3 を更新したらこの 2 つの条件が変わっていないか確認すること
                tracing::warn!(
                    "{frame_name} received with a reserved HTTP/3 error code point: {http3_code:#x}"
                );
            } else {
                // 範囲外 (WT_SESSION_GONE などのプロトコルコード)
                tracing::warn!(
                    "{frame_name} received with an HTTP/3 error code outside the WebTransport application error range: {http3_code:#x}"
                );
            }
            None
        }
    }
}

/// ストリームの中断・送信停止に載せるエラーコード
///
/// WebTransport のストリーム操作には 2 種類のコードが載る。型で分けることで、プロトコル
/// コードが §4.4 の remap 経路へ入る事故を防ぐ。
///
/// - `Application`: MOQT のアプリケーションエラーコード。§4.4 の remap を通して
///   WT_APPLICATION_ERROR の範囲へ写す
/// - `Protocol`: WebTransport / HTTP/3 のプロトコルコード (`WT_SESSION_GONE` など)。
///   §4.4 の remap はアプリケーションエラーコード専用であり、プロトコルコードを通しては
///   ならない (通すと `WT_SESSION_GONE` = 0x170d7b68 が WT_APPLICATION_ERROR の別のコードに
///   化ける)。wire の値のまま渡す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamErrorCode {
    /// MOQT のアプリケーションエラーコード
    Application(u64),
    /// WebTransport / HTTP/3 のプロトコルコード
    Protocol(u64),
}

/// ストリーム操作のエラーコードを QUIC の application error code へ変換する
///
/// remap した値 / wire の値だけをここに通す経路に閉じ、`WtSendStream` / `WtRecvStream` の
/// reset / stop_sending から呼ぶ。tobi-quic のストリーム操作は `u64` のコードを受け取る。
fn stream_application_error(code: StreamErrorCode) -> Result<u64> {
    let wire_code = match code {
        StreamErrorCode::Application(code) => moqt_to_wt_code(code)?,
        // プロトコルコードは §4.4 の remap を通さない (`moqt_to_wt_code` は MOQT の
        // アプリケーションエラーコード専用)。そのまま wire に載せる
        StreamErrorCode::Protocol(code) => code,
    };
    Ok(wire_code)
}

/// セッション終了時にストリームを中断するエラーコード (draft-ietf-webtrans-http3-16 §6)
///
/// "the endpoint MUST reset the send side and abort reading on the receive side of all
/// unidirectional and bidirectional streams associated with the session ... using the
/// WT_SESSION_GONE error code" と定める。`WT_SESSION_GONE` は
/// "a protocol-level error code rather than an application error code" であるため、
/// MOQT のアプリケーションエラーコードとして扱わない (`StreamErrorCode::Protocol`)。
/// 数値は 実装側で再定義せず依存 crate の定義を使う。
fn session_gone_code() -> StreamErrorCode {
    StreamErrorCode::Protocol(WtErrorCode::SessionGone as u64)
}

/// wire の HTTP/3 エラーコードから `RequestStreamEnd::Reset` を組み立てる
///
/// `reliable_size` は `RESET_STREAM_AT` を受信したときに埋まる値で、受信した値をそのまま
/// `RequestStreamEnd::Reset` の `reliable_size` に渡す。`RESET_STREAM` の `final_size` からは
/// `RESET_STREAM_AT` を受信したかを区別できないため、値の有無は呼び出し元が持つ。
fn wt_reset_stream_end(http3_code: u64, reliable_size: Option<u64>) -> RequestStreamEnd {
    RequestStreamEnd::Reset {
        error_code: wt_reset_error_code(http3_code),
        reliable_size,
    }
}

/// ストリームの方向
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSide {
    /// 送信方向
    Send,
    /// 受信方向
    Recv,
}

/// ストリーム ID ごとのアクティブな方向
#[derive(Default)]
struct ActiveStreamDirections {
    /// 送信方向がある場合の Reliable Size (WebTransport ヘッダー長、server-initiated は 0)
    send_reliable_size: Option<u64>,
    /// 受信方向がアクティブか
    recv: bool,
}

impl ActiveStreamDirections {
    fn is_empty(&self) -> bool {
        self.send_reliable_size.is_none() && !self.recv
    }
}

/// セッション終了時に WT_SESSION_GONE で中断するアクティブストリームの台帳
///
/// draft-ietf-webtrans-http3-17 §6: 「the endpoint MUST reset the send side and abort
/// reading on the receive side of all unidirectional and bidirectional streams associated
/// with the session ... using the WT_SESSION_GONE error code」。
/// ストリームは送受信を待機していなくても中断する必要があるため、WtSession が台帳を
/// 共有し、監視タスクがセッション終了時に台帳を走査して tobi-quic の接続ハンドル経由で
/// 中断する。ストリーム自身は方向ごとのガードを持ち、終端または drop で台帳から外れる。
#[derive(Clone)]
struct StreamRegistry {
    inner: Arc<StdMutex<StreamRegistryInner>>,
}

#[derive(Default)]
struct StreamRegistryInner {
    /// ストリーム ID ごとのアクティブな方向
    streams: HashMap<u64, ActiveStreamDirections>,
    /// セッション終了の中断処理を済ませたか (以後の登録を拒否する)
    closed: bool,
}

impl StreamRegistry {
    fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(StreamRegistryInner::default())),
        }
    }

    /// 送信方向を登録する。終了処理後は登録せず `None` を返す
    fn register_send(&self, stream_id: u64, reliable_size: u64) -> Option<StreamDirectionGuard> {
        let mut inner = self
            .inner
            .lock()
            .expect("ストリーム台帳の mutex が poison されていないこと");
        if inner.closed {
            return None;
        }
        inner
            .streams
            .entry(stream_id)
            .or_default()
            .send_reliable_size = Some(reliable_size);
        Some(StreamDirectionGuard {
            registry: self.clone(),
            stream_id,
            side: StreamSide::Send,
        })
    }

    /// 受信方向を登録する。終了処理後は登録せず `None` を返す
    fn register_recv(&self, stream_id: u64) -> Option<StreamDirectionGuard> {
        let mut inner = self
            .inner
            .lock()
            .expect("ストリーム台帳の mutex が poison されていないこと");
        if inner.closed {
            return None;
        }
        inner.streams.entry(stream_id).or_default().recv = true;
        Some(StreamDirectionGuard {
            registry: self.clone(),
            stream_id,
            side: StreamSide::Recv,
        })
    }

    /// 双方向ストリームの送受信方向をまとめて登録する
    ///
    /// 片方だけ登録される中途半端な状態を避けるため、同じロック保持中に行う。
    fn register_bidirectional(
        &self,
        stream_id: u64,
        send_reliable_size: u64,
    ) -> Option<(StreamDirectionGuard, StreamDirectionGuard)> {
        let mut inner = self
            .inner
            .lock()
            .expect("ストリーム台帳の mutex が poison されていないこと");
        if inner.closed {
            return None;
        }
        let entry = inner.streams.entry(stream_id).or_default();
        entry.send_reliable_size = Some(send_reliable_size);
        entry.recv = true;
        Some((
            StreamDirectionGuard {
                registry: self.clone(),
                stream_id,
                side: StreamSide::Send,
            },
            StreamDirectionGuard {
                registry: self.clone(),
                stream_id,
                side: StreamSide::Recv,
            },
        ))
    }

    /// 台帳を閉じて全エントリを取り出す
    fn close_and_drain(&self) -> Vec<(u64, ActiveStreamDirections)> {
        let mut inner = self
            .inner
            .lock()
            .expect("ストリーム台帳の mutex が poison されていないこと");
        inner.closed = true;
        inner.streams.drain().collect()
    }

    /// 指定方向の登録を解除する
    fn unregister(&self, stream_id: u64, side: StreamSide) {
        let mut inner = self
            .inner
            .lock()
            .expect("ストリーム台帳の mutex が poison されていないこと");
        let Some(entry) = inner.streams.get_mut(&stream_id) else {
            return;
        };
        match side {
            StreamSide::Send => entry.send_reliable_size = None,
            StreamSide::Recv => entry.recv = false,
        }
        if entry.is_empty() {
            inner.streams.remove(&stream_id);
        }
    }
}

/// ストリームの方向を台帳から解除するガード
struct StreamDirectionGuard {
    registry: StreamRegistry,
    stream_id: u64,
    side: StreamSide,
}

impl Drop for StreamDirectionGuard {
    fn drop(&mut self) {
        self.registry.unregister(self.stream_id, self.side);
    }
}

/// セッション終了時に送信方向を WT_SESSION_GONE で中断する
///
/// draft-ietf-webtrans-http3-17 §6 の MUST に従う。ピアが `reset_stream_at` を
/// 広告している場合は WebTransport ヘッダー長を Reliable Size にした RESET_STREAM_AT を
/// 使い、未対応なら RESET_STREAM にフォールバックする (§4.4)。
async fn abort_session_gone_send(
    handle: &tobi_quic::Connection,
    stream_id: u64,
    reliable_size: u64,
    reset_stream_at_supported: bool,
) {
    let error_code = WtErrorCode::SessionGone as u64;
    let result = if reset_stream_at_supported {
        handle
            .reset_stream_at(stream_id, error_code, reliable_size)
            .await
    } else {
        handle.reset_stream(stream_id, error_code).await
    };
    if let Err(error) = result {
        tracing::debug!(
            stream_id,
            error = %error,
            "Failed to reset WebTransport send stream with WT_SESSION_GONE"
        );
    }
}

/// セッション終了時に受信方向の読み取りを WT_SESSION_GONE で中断する
async fn abort_session_gone_recv(handle: &tobi_quic::Connection, stream_id: u64) {
    let error_code = WtErrorCode::SessionGone as u64;
    if let Err(error) = handle.stop_sending(stream_id, error_code).await {
        tracing::debug!(
            stream_id,
            error = %error,
            "Failed to stop WebTransport receive stream with WT_SESSION_GONE"
        );
    }
}

/// 台帳の全アクティブストリームを WT_SESSION_GONE で中断する
async fn abort_all_session_streams(
    handle: &tobi_quic::Connection,
    registry: &StreamRegistry,
    reset_stream_at_supported: bool,
) {
    for (stream_id, directions) in registry.close_and_drain() {
        if let Some(reliable_size) = directions.send_reliable_size {
            abort_session_gone_send(handle, stream_id, reliable_size, reset_stream_at_supported)
                .await;
        }
        if directions.recv {
            abort_session_gone_recv(handle, stream_id).await;
        }
    }
}

/// セッション終了を監視してアクティブストリームを中断するタスクを起動する
///
/// 監視タスクは WtSession が drop されると `shutdown` の sender drop で終了する。
/// これにより WtSession より長く接続ハンドルを保持しない。
fn spawn_session_stream_abort_monitor(
    handle: tobi_quic::Connection,
    registry: StreamRegistry,
    reset_stream_at_supported: bool,
    session_state: &watch::Sender<WtSessionState>,
) -> oneshot::Sender<()> {
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let mut state_rx = session_state.subscribe();
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = shutdown_rx => {}
            _ = wait_until_terminated(&mut state_rx) => {
                abort_all_session_streams(&handle, &registry, reset_stream_at_supported).await;
            }
        }
    });
    shutdown_tx
}

// ---------------------------------------------------------------------------
// ストリーム型
// ---------------------------------------------------------------------------

/// WebTransport の単方向送信ストリーム
///
/// `session_state` はセッション状態 (§6 の終了 / §4.7 の drain / h3 層が返した接続エラー)
/// の観測用である。
/// 送信待ちの間に終了を観測したら、送信方向を `WT_SESSION_GONE` で中断する (§6 の MUST)。
pub struct WtSendStream {
    stream_id: u64,
    /// tobi-quic の送信ストリーム
    send: SendStream,
    /// WebTransport ストリームヘッダーの長さ (バイト)
    ///
    /// `RESET_STREAM_AT` の Reliable Size にヘッダー長を加える
    /// (draft-ietf-webtrans-http3-17 §4.4)。WebTransport ヘッダーは最大 9 バイトであり、
    /// u32 に収まる。
    header_len: u32,
    /// この送信方向で送ったアプリケーションデータの長さ (バイト)
    ///
    /// Final Size は `header_len + sent_data_len` になる。
    sent_data_len: u64,
    /// ピアが `reset_stream_at` transport parameter を提示しているか
    reset_stream_at_supported: bool,
    session_state: watch::Receiver<WtSessionState>,
    /// セッション終了時に中断する台帳の送信方向ガード
    ///
    /// finish / reset で送信方向が終端したら `None` にして台帳から外す。
    /// `WtSendStream` は `transport::SendStream` に含まれ、そのサイズが
    /// `moqt_client::BidiMessage` の variant サイズへ波及するため、ガードは Box で持つ。
    send_guard: Option<Box<StreamDirectionGuard>>,
}

impl WtSendStream {
    /// データを送信する
    ///
    /// セッション終了 (§6) を観測した場合は送信を待たずに送信方向を `WT_SESSION_GONE` で
    /// 中断し、MOQT 層へ `ConnectionClosed` を返す (受信経路と同じ扱い)。
    ///
    /// 所有 `Bytes` を受け取り、複製せずに QUIC の送信キューへ渡す。
    pub async fn send(&mut self, data: Bytes) -> Result<()> {
        self.send_chunks(&[data]).await
    }

    /// 所有 `Bytes` のチャンク列を送信する
    ///
    /// チャンクを連結せずに QUIC の送信キューへ渡す。セッション終了 (§6) を観測した
    /// 場合は送信を待たずに送信方向を `WT_SESSION_GONE` で中断し、MOQT 層へ
    /// `ConnectionClosed` を返す (受信経路と同じ扱い)。
    pub async fn send_chunks(&mut self, chunks: &[Bytes]) -> Result<()> {
        let len = chunks.iter().map(Bytes::len).sum::<usize>() as u64;
        let result = tokio::select! {
            sent = self.send.send_all_bytes_vectored(chunks) => {
                sent.map_err(|e| {
                    TransportError::from_send_error(crate::quic::QuicError::from(e), TransportError::transport)
                })
            }
            _ = wait_until_terminated(&mut self.session_state) => {
                self.abort_session_gone().await;
                Err(TransportError::ConnectionClosed)
            }
        };
        if result.is_ok() {
            self.sent_data_len += len;
        }
        result
    }

    /// ストリームの送信方向を終了する (FIN)
    pub async fn finish(&mut self) -> Result<()> {
        let result = self.send.finish().await.map_err(|e| {
            TransportError::from_send_error(
                crate::quic::QuicError::from(e),
                TransportError::transport,
            )
        });
        if result.is_ok() {
            // 送信方向が終端したため、セッション終了時の中断対象から外す
            self.send_guard = None;
        }
        result
    }

    /// ストリームの送信方向を reset する
    ///
    /// MOQT のエラーコードは WebTransport のアプリケーションエラーコードとして
    /// WT_APPLICATION_ERROR の範囲へ remap してから送る (draft-ietf-webtrans-http3-17 §4.4)。
    /// `reliable_size` が `Some(n)` の場合は MOQT の data stream の先頭 `n` バイトまでの
    /// 配送を保証する `RESET_STREAM_AT` を送る。Final Size は
    /// `header_len + sent_data_len` であり、`n` はヘッダー長を含まない。
    /// ピアが `reset_stream_at` に対応していない場合は
    /// [`TransportError::Unsupported`] を返す。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub async fn reset(&mut self, error_code: u64, reliable_size: Option<u64>) -> Result<()> {
        let error_code = stream_application_error(StreamErrorCode::Application(error_code))?;
        let result = match reliable_size {
            Some(size) => {
                if !self.reset_stream_at_supported {
                    return Err(TransportError::Unsupported(
                        "the peer does not support RESET_STREAM_AT".to_string(),
                    ));
                }
                let reliable_size =
                    absolute_reliable_size(u64::from(self.header_len), self.sent_data_len, size)?;
                self.send
                    .reset_stream_at(error_code, reliable_size)
                    .await
                    .map_err(|e| {
                        TransportError::from_send_error(
                            crate::quic::QuicError::from(e),
                            TransportError::transport,
                        )
                    })
            }
            None => {
                // アプリの offset 指定が無い場合も、従来どおりヘッダー長までを
                // Reliable Size にする (ピアが対応している場合)
                let result = if self.reset_stream_at_supported {
                    self.send
                        .reset_stream_at(error_code, u64::from(self.header_len))
                        .await
                } else {
                    self.send.reset_stream(error_code).await
                };
                result.map_err(|e| {
                    TransportError::from_send_error(
                        crate::quic::QuicError::from(e),
                        TransportError::transport,
                    )
                })
            }
        };
        if result.is_ok() {
            // 送信方向が終端したため、セッション終了時の中断対象から外す
            self.send_guard = None;
        }
        result
    }

    /// セッション終了時の中断 (draft-ietf-webtrans-http3-16 §6)
    ///
    /// エラーコードは `WT_SESSION_GONE` (プロトコルコード) であり、MOQT のアプリケーション
    /// エラーコードではない。§4.4 の remap はアプリケーションエラーコード専用のため通さない
    /// (`StreamErrorCode::Protocol` で渡す)。
    ///
    /// ピアが `reset_stream_at` transport parameter を提示している場合は
    /// `RESET_STREAM_AT` を使い、提示していない場合は `RESET_STREAM` にフォールバックする。
    async fn abort_session_gone(&mut self) {
        let stream_id = self.stream_id;
        match self.reset_with(session_gone_code()).await {
            Ok(()) => {
                tracing::debug!("Reset WebTransport send stream {stream_id} with WT_SESSION_GONE");
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to reset WebTransport send stream {stream_id} with WT_SESSION_GONE: {e}"
                );
            }
        }
        // セッション終了の中断は済んだため、台帳から外す
        self.send_guard = None;
    }

    /// エラーコードの種別を指定してストリームの送信方向を reset する
    async fn reset_with(&mut self, code: StreamErrorCode) -> Result<()> {
        let error_code = stream_application_error(code)?;
        // WebTransport ヘッダーの長さまでを Reliable Size にする (§4.4)
        let result = if self.reset_stream_at_supported {
            self.send
                .reset_stream_at(error_code, u64::from(self.header_len))
                .await
        } else {
            self.send.reset_stream(error_code).await
        };
        result.map_err(|e| {
            TransportError::from_send_error(
                crate::quic::QuicError::from(e),
                TransportError::transport,
            )
        })
    }

    /// ストリーム ID を返す (publisher 側で使用)
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }
}

impl Drop for WtSendStream {
    fn drop(&mut self) {
        // セッション終了後に drop された送信ストリームが、監視タスクの WT_SESSION_GONE と
        // 異なるエラーコードで自動 RESET_STREAM を送らないよう、tobi-quic の drop 時の
        // エラーコードを合わせる。セッションが有効な間は従来どおり既定値のままにする。
        if session_policy(*self.session_state.borrow()).abort_streams {
            self.send
                .set_drop_error_code(WtErrorCode::SessionGone as u64);
        }
    }
}

/// MOQT の Reliable Size を WebTransport ストリームの絶対位置へ変換する
///
/// `header_len` は WebTransport のストリームヘッダー長、`sent_data_len` はこの送信方向で
/// 送ったアプリケーションデータ長である。Final Size は `header_len + sent_data_len` になり、
/// Reliable Size はヘッダー長を含まない MOQT のバイト数で指定される
/// (draft-ietf-webtrans-http3-17 §4.4)。
fn absolute_reliable_size(header_len: u64, sent_data_len: u64, reliable_size: u64) -> Result<u64> {
    if reliable_size > sent_data_len {
        return Err(TransportError::InvalidState(format!(
            "reliable size {reliable_size} exceeds the sent data length {sent_data_len}"
        )));
    }
    let absolute = header_len.checked_add(reliable_size).ok_or_else(|| {
        TransportError::InvalidState("reliable size overflows the stream offset".to_string())
    })?;
    // RFC 9000 §16: QUIC の可変長整数の上限は 2^62 - 1
    const MAX_VARINT: u64 = (1 << 62) - 1;
    if absolute > MAX_VARINT {
        return Err(TransportError::InvalidState(format!(
            "reliable size {absolute} exceeds the QUIC varint limit"
        )));
    }
    Ok(absolute)
}

/// tobi-quic の自動 reset に WebTransport ヘッダー長を reliable reset prefix として設定する
///
/// draft-ietf-webtrans-http3-17 §4.4 は「WebTransport implementations MUST use the
/// RESET_STREAM_AT frame ... when resetting a WebTransport data stream, with a Reliable Size set
/// to the size of the WebTransport header on that stream plus any offset provided by the
/// application」と定める。tobi-quic は STOP_SENDING への応答と未終端ストリームの drop で
/// 自動的に reset するため、ストリーム作成時にヘッダー長を設定しておく。
/// ピアが `reset_stream_at` を広告していない場合は従来どおり `RESET_STREAM` にフォールバックし、
/// 明示的な `reset` の挙動は変えない。
async fn set_reliable_reset_prefix(
    send: &mut SendStream,
    header_len: u64,
    reset_stream_at_supported: bool,
) -> Result<()> {
    if reset_stream_at_supported {
        send.set_reliable_reset_prefix(header_len)
            .await
            .map_err(crate::quic::QuicError::from)?;
    }
    Ok(())
}

/// バッファ上限を超えた WebTransport ストリームを WT_BUFFERED_STREAM_REJECTED で拒否する
///
/// draft-ietf-webtrans-http3-17 §4.6: 「When the number of buffered streams is exceeded, a
/// stream MUST be closed by sending a RESET_STREAM and/or STOP_SENDING with the
/// WT_BUFFERED_STREAM_REJECTED error code.」
/// 受信方向は STOP_SENDING で閉じ、双方向ストリームの送信方向は RESET_STREAM で閉じる。
/// 送信方向が無い単方向ストリームに RESET_STREAM は送れない。
/// error_code は h3 層がイベントで渡す値をそのまま使う (通常は
/// WT_BUFFERED_STREAM_REJECTED)。
async fn reject_buffered_stream(
    handle: &tobi_quic::Connection,
    stream_id: u64,
    bidirectional: bool,
    error_code: u64,
) {
    if let Err(error) = handle.stop_sending(stream_id, error_code).await {
        tracing::warn!(
            stream_id,
            error_code,
            error = %error,
            "Failed to send STOP_SENDING for a rejected WebTransport stream"
        );
    }
    if !bidirectional {
        return;
    }
    // ピアが RESET_STREAM_AT を広告していれば Reliable Size 0 の RESET_STREAM_AT を使う
    // (draft-ietf-webtrans-http3-17 §4.4)。未対応なら RESET_STREAM にフォールバックする。
    if let Err(error) = handle.reset_stream_at(stream_id, error_code, 0).await {
        tracing::debug!(
            stream_id,
            error = %error,
            "Falling back to RESET_STREAM for a rejected WebTransport stream"
        );
        if let Err(error) = handle.reset_stream(stream_id, error_code).await {
            tracing::warn!(
                stream_id,
                error_code,
                error = %error,
                "Failed to send RESET_STREAM for a rejected WebTransport stream"
            );
        }
    }
}

/// WebTransport の受信ストリーム
///
/// ストリームタイプ判定で読みすぎたバイトを `pending` に保持し、
/// `recv_chunk` の初回呼び出しで返す。
///
/// `session_state` はセッション状態 (§6 の終了 / §4.7 の drain / h3 層が返した接続エラー)
/// の観測用である。
/// 受信待ちの間に終了を観測したら、受信方向を `WT_SESSION_GONE` で中断する (§6 の MUST)。
pub struct WtRecvStream {
    stream_id: u64,
    recv: QuicRecvStream,
    pending: Vec<u8>,
    session_state: watch::Receiver<WtSessionState>,
    /// セッション終了時に中断する台帳の受信方向ガード
    ///
    /// FIN / reset の観測または stop_sending で受信方向が終端したら `None` にして台帳から外す。
    recv_guard: Option<Box<StreamDirectionGuard>>,
}

/// WebTransport ストリームから取り出した 1 要素
#[derive(PartialEq, Eq)]
pub enum RecvChunk {
    /// 受信データ
    ///
    /// QUIC の `receive_bytes` が返す `Bytes` をそのまま渡す。
    Data(Bytes),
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

impl WtRecvStream {
    fn new(
        stream_id: u64,
        recv: QuicRecvStream,
        pending: Vec<u8>,
        session_state: watch::Receiver<WtSessionState>,
        recv_guard: Option<StreamDirectionGuard>,
    ) -> Self {
        Self {
            stream_id,
            recv,
            pending,
            session_state,
            recv_guard: recv_guard.map(Box::new),
        }
    }

    /// データまたは終端を 1 つ受信する
    ///
    /// セッション終了 (§6) を観測した場合は受信を待たずに受信方向を `WT_SESSION_GONE` で
    /// 中断し、MOQT 層へ `ConnectionClosed` を返す (受信ループを永久に待たせない)。
    pub async fn recv_chunk(&mut self) -> Result<RecvChunk> {
        if !self.pending.is_empty() {
            // 型判定で読みすぎたバイトは `Vec` に溜めている。所有権ごと `Bytes` へ移す
            return Ok(RecvChunk::Data(Bytes::from(std::mem::take(
                &mut self.pending,
            ))));
        }
        tokio::select! {
            received = self.recv.receive() => match received {
                Ok(Some(data)) => Ok(RecvChunk::Data(data)),
                Ok(None) => {
                    // 受信方向が FIN で終端したため、セッション終了時の中断対象から外す
                    self.recv_guard = None;
                    Ok(RecvChunk::End(RequestStreamEnd::Fin))
                }
                Err(crate::quic::QuicError::Reset {
                    error_code,
                    reliable_size,
                }) => {
                    // 受信方向が reset で終端したため、セッション終了時の中断対象から外す
                    self.recv_guard = None;
                    Ok(RecvChunk::End(wt_reset_stream_end(
                        error_code,
                        reliable_size,
                    )))
                }
                Err(e) => {
                    // 接続終了などの受信エラーは受信方向の終端である
                    self.recv_guard = None;
                    Err(TransportError::transport(e))
                }
            },
            _ = wait_until_terminated(&mut self.session_state) => {
                self.abort_session_gone().await;
                Err(TransportError::ConnectionClosed)
            }
        }
    }

    /// 受信方向へ STOP_SENDING を送出する (QUIC STOP_SENDING)
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): 受信方向の
    /// cancel は STOP_SENDING で行う。error code は §12.5 (Stream Reset Error Codes) から選ぶ。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub async fn stop_sending(&mut self, error_code: u64) -> Result<()> {
        self.stop_sending_with(StreamErrorCode::Application(error_code))
            .await
    }

    /// セッション終了時の中断 (draft-ietf-webtrans-http3-16 §6)
    ///
    /// エラーコードの扱いは `WtSendStream::abort_session_gone` を参照する。
    async fn abort_session_gone(&mut self) {
        let stream_id = self.stream_id;
        match self.stop_sending_with(session_gone_code()).await {
            Ok(()) => {
                tracing::debug!(
                    "Aborted WebTransport receive stream {stream_id} with WT_SESSION_GONE"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to abort WebTransport receive stream {stream_id} with WT_SESSION_GONE: {e}"
                );
            }
        }
        // セッション終了の中断は済んだため、台帳から外す
        self.recv_guard = None;
    }

    /// エラーコードの種別を指定して受信方向へ STOP_SENDING を送出する
    async fn stop_sending_with(&mut self, code: StreamErrorCode) -> Result<()> {
        let result = self
            .recv
            .stop_sending(stream_application_error(code)?)
            .await
            .map_err(TransportError::transport);
        if result.is_ok() {
            // 受信方向を cancel したため、セッション終了時の中断対象から外す
            self.recv_guard = None;
        }
        result
    }

    /// ストリーム ID を返す (subscriber 側で使用)
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }
}

impl Drop for WtRecvStream {
    fn drop(&mut self) {
        // セッション終了後に drop された受信ストリームが、監視タスクの WT_SESSION_GONE と
        // 異なるエラーコードで自動 STOP_SENDING を送らないよう、tobi-quic の drop 時の
        // エラーコードを合わせる。セッションが有効な間は従来どおり既定値のままにする。
        if session_policy(*self.session_state.borrow()).abort_streams {
            self.recv
                .set_drop_error_code(WtErrorCode::SessionGone as u64);
        }
    }
}

/// WebTransport の双方向ストリーム
pub struct WtBiStream {
    send: WtSendStream,
    recv: WtRecvStream,
}

impl WtBiStream {
    /// 双方向ストリームを送信側と受信側に分解する
    ///
    /// 分解後の双方がセッション終了を観測できるよう、状態の receiver は clone して渡す。
    pub fn into_parts(self) -> (WtSendStream, WtRecvStream) {
        (self.send, self.recv)
    }
}

// ---------------------------------------------------------------------------
// ストリームルーティングの判定
// ---------------------------------------------------------------------------

/// ストリームの方向
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamDirection {
    /// 単方向ストリーム
    Uni,
    /// 双方向ストリーム
    Bi,
}

/// デコード結果を方向に依存しない形へ正規化した判定入力
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteInput {
    /// WebTransport のストリーム。`own_session` は自セッションの session ID と一致するか
    WebTransport { own_session: bool },
    /// HTTP/3 のストリーム (制御 / QPACK など、WebTransport 以外)
    Http3,
    /// ヘッダーのデコードにバッファが足りない
    BufferTooShort,
    /// session ID が client-initiated bidirectional stream ID ではない
    InvalidSessionId,
    /// session ID が QUIC のストリーム ID の範囲外
    SessionIdOutOfRange,
    /// 形式が不正 (WebTransport 以外のタイプ / 双方向の signal 値が所定の値でない)
    InvalidFormat,
}

/// ストリームをどこへ流すかの判定結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteAction {
    /// MOQT 層へ渡す (単方向は `uni_tx`、双方向は `bi_tx`)
    ForwardToMoqt,
    /// HTTP/3 層へ流す (制御 / QPACK ストリームなど)
    ForwardToH3,
    /// 読み捨てる
    Discard,
    /// 追加の受信を待つ
    Continue,
    /// 接続を HTTP/3 のエラーコードで閉じる
    CloseConnection(H3ErrorCode),
}

/// デコード結果から次の動作を決める純関数
///
/// draft-ietf-webtrans-http3-16 §4 (WebTransport Features): session ID は CONNECT ストリームの
/// stream ID 由来であり、常に client-initiated bidirectional stream に対応しなければならない。
/// "If an endpoint receives a session ID on a unidirectional stream, bidirectional stream, or
/// datagram that does not correspond to a client-initiated bidirectional stream ID, the endpoint
/// MUST close the connection with an H3_ID_ERROR error code." に従い、`InvalidSessionId` と
/// `SessionIdOutOfRange` は接続クローズにする (`SessionIdOutOfRange` は受信経路では
/// `StreamHeader::new` からのみ生成されるため到達しないが、網羅性のために扱いを固定する)。
///
/// 他セッションの session ID を持つストリームは §4 の "Session IDs that correspond to closed
/// sessions are not considered invalid for the purposes of this check" により接続を閉じない。
/// 単方向は MOQT 層へ渡さず読み捨て、双方向は HTTP/3 層へ流す (従来動作)。
///
/// 双方向ストリームの `InvalidFormat` は signal が 0x41 でないことを表す。
/// draft-ietf-webtrans-http3-17 §4.3 はサーバー開始の双方向ストリームを signal 0x41 と
/// session ID で始まると定める。RFC 9114 §6.1 は「Clients MUST treat receipt of a
/// server-initiated bidirectional stream as a connection error of type
/// H3_STREAM_CREATION_ERROR unless such an extension has been negotiated.」と定めるため、
/// 双方向の `InvalidFormat` は `H3_STREAM_CREATION_ERROR` で接続を閉じる。単方向の
/// `InvalidFormat` は `classify_uni_stream_checked` が返さない (未知のストリーム型は
/// `Http3` として h3 層へ渡り、h3 層が `H3_STREAM_CREATION_ERROR` にする) が、
/// 網羅性のため読み捨てを固定する。
///
/// datagram 経路は対象外である。依存する shiguredo_http3 は datagram の session ID 不正に
/// H3_DATAGRAM_ERROR を返すため、H3_ID_ERROR にするには crate 側の変更が要る。
fn decide_route(direction: StreamDirection, input: RouteInput) -> RouteAction {
    match input {
        RouteInput::WebTransport { own_session: true } => RouteAction::ForwardToMoqt,
        // 他セッション向けのストリームは MOQT の data stream ではない
        RouteInput::WebTransport { own_session: false } => match direction {
            StreamDirection::Uni => RouteAction::Discard,
            StreamDirection::Bi => RouteAction::ForwardToH3,
        },
        RouteInput::Http3 => RouteAction::ForwardToH3,
        RouteInput::BufferTooShort => RouteAction::Continue,
        RouteInput::InvalidSessionId | RouteInput::SessionIdOutOfRange => {
            RouteAction::CloseConnection(H3ErrorCode::IdError)
        }
        RouteInput::InvalidFormat => match direction {
            StreamDirection::Uni => RouteAction::Discard,
            StreamDirection::Bi => RouteAction::CloseConnection(H3ErrorCode::StreamCreationError),
        },
    }
}

// ---------------------------------------------------------------------------
// 単方向ストリームルーティング
// ---------------------------------------------------------------------------

/// ストリームのルーティングタスクが共有するハンドル
///
/// ルーティングタスクは接続時に spawn され、ストリームごとのタスクへ clone して渡す。
/// `WtSession` はタスクの spawn より後に作られるため、HTTP/3 の状態・通知・接続ハンドル・
/// セッション状態は `WtSession` を経由せず個別に共有する。
#[derive(Clone)]
struct RouteContext {
    /// HTTP/3 の Sans I/O 状態
    state: Arc<StdMutex<ClientConnectionState>>,
    /// h3 層へデータを流したことの通知
    notify: Arc<Notify>,
    /// 接続を HTTP/3 のエラーコードで閉じるためのハンドル
    handle: tobi_quic::Connection,
    /// ピアが `reset_stream_at` transport parameter を提示しているか
    reset_stream_at_supported: bool,
    /// セッション状態 (§6 の終了 / §4.7 の drain / h3 層が返した接続エラー) を配る sender
    ///
    /// ルーティングタスクは自分が h3 層へ流したイベントを `process_h3_events` で処理し、
    /// MOQT 層へ渡す `WtSendStream` / `WtRecvStream` には `subscribe()` で作った receiver を
    /// 渡す。ストリームを所有する側がセッション終了を観測して中断できるようにするためである (§6)。
    session_state: watch::Sender<WtSessionState>,
    /// peer の WT_CLOSE_SESSION が運んだ終了コードと理由
    ///
    /// ルーティングタスクは h3 層へ流したイベントを drain するため、CONNECT stream の
    /// 受信タスクと同じく SessionClosed を最初に観測し得る。観測した値を
    /// `WtSession` と共有する。
    peer_close: Arc<StdMutex<Option<PeerSessionClose>>>,
    /// セッション終了時に WT_SESSION_GONE で中断するアクティブストリームの台帳
    streams: StreamRegistry,
}

/// 単方向ストリームをタイプで判別してルーティングする
///
/// 自セッション以外の session ID を持つ WebTransport ストリームは MOQT 層へ渡さず読み捨てる
/// (`decide_route`)。CONNECT の stream id が確定するまでは session ID を照合できないため、
/// `session_id` が設定されるまで待ってから判定する。
///
/// 制御 / QPACK ストリーム (`ForwardToH3`) は h3 層へ流し、そのつど `feed_stream_to_h3` で
/// イベントを処理する。drain しないと h3 層がキューへ積んだ `SessionDraining` (HTTP/3 GOAWAY
/// 由来) や `SessionClosed` を誰も取り出さず、publisher 側ではセッション終了を検知できない
/// (publisher は datagram を受信しないため `take_buffered_datagrams` も通らない)。
async fn route_uni_stream(
    stream_id: u64,
    mut recv_stream: QuicRecvStream,
    uni_tx: mpsc::Sender<WtRecvStream>,
    session_id: watch::Receiver<Option<u64>>,
    context: RouteContext,
) {
    let mut type_buf: Vec<u8> = Vec::new();
    let mut data_offset: Option<usize> = None;

    let mut action: Option<RouteAction> = None;
    while action.is_none() {
        match recv_stream.receive().await {
            Ok(Some(data)) => {
                type_buf.extend_from_slice(&data);
                let input = match classify_uni_stream_checked(&type_buf) {
                    Ok(ClassifiedUniStream::WebTransport {
                        session_id: stream_session_id,
                        data_offset: offset,
                    }) => {
                        data_offset = Some(offset);
                        let Some(own_session_id) = wait_for_session_id(session_id.clone()).await
                        else {
                            return;
                        };
                        RouteInput::WebTransport {
                            own_session: stream_session_id == own_session_id,
                        }
                    }
                    Ok(ClassifiedUniStream::Http3 { .. }) => RouteInput::Http3,
                    Err(StreamHeaderDecodeError::BufferTooShort) => RouteInput::BufferTooShort,
                    Err(StreamHeaderDecodeError::InvalidSessionId) => RouteInput::InvalidSessionId,
                    Err(StreamHeaderDecodeError::SessionIdOutOfRange) => {
                        RouteInput::SessionIdOutOfRange
                    }
                    // 単方向では WebTransport 以外の stream type がここに来る
                    // (`classify_uni_stream_checked` は `InvalidFormat` を返さない)
                    Err(StreamHeaderDecodeError::InvalidFormat) => RouteInput::InvalidFormat,
                };
                match decide_route(StreamDirection::Uni, input) {
                    RouteAction::Continue => continue,
                    decided => action = Some(decided),
                }
            }
            Ok(None) => {
                // 種別判定の途中で FIN したストリーム (制御 / QPACK など) も h3 層へ伝える。
                // h3 層は FIN を処理してイベントを発行することがある。戻り値を使わないのは、
                // 接続エラーの扱いが `process_h3_outcome` の中で完結しているためである
                let _ = feed_stream_to_h3(
                    &context.state,
                    &context.session_state,
                    &context.peer_close,
                    &context.handle,
                    stream_id,
                    &[],
                    true,
                );
                context.notify.notify_one();
                return;
            }
            // 種別判定の途中での RESET_STREAM とその他のエラーは、読み捨てる以外にできることが無い
            Err(_) => return,
        }
    }

    match action.expect("the classification loop always yields an action") {
        RouteAction::ForwardToMoqt => {
            let offset = data_offset.expect("WebTransport classification records a data offset");
            let pending = type_buf[offset..].to_vec();
            // セッション終了後に届いたストリームは台帳に登録できないため、WT_SESSION_GONE で
            // 中断する (draft-ietf-webtrans-http3-17 §6)。
            let Some(recv_guard) = context.streams.register_recv(stream_id) else {
                recv_stream.set_drop_error_code(WtErrorCode::SessionGone as u64);
                abort_session_gone_recv(&context.handle, stream_id).await;
                return;
            };
            let wt_recv = WtRecvStream::new(
                stream_id,
                recv_stream,
                pending,
                context.session_state.subscribe(),
                Some(recv_guard),
            );
            // draft-ietf-webtrans-http3-17 §4.6: バッファ上限を超えたストリームは
            // WT_BUFFERED_STREAM_REJECTED で閉じる (MUST)。try_send でブロックせず、
            // 明示的に STOP_SENDING を送ってから drop する (drop 時の自動 STOP_SENDING が
            // 別のコードになるのを避ける)。
            match uni_tx.try_send(wt_recv) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(wt_recv)) => {
                    reject_buffered_stream(
                        &context.handle,
                        stream_id,
                        false,
                        WT_BUFFERED_STREAM_REJECTED,
                    )
                    .await;
                    drop(wt_recv);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        RouteAction::ForwardToH3 => {
            // 制御 / QPACK ストリームは h3 層の管轄である。feed のあとは必ず drain して
            // イベントを処理する (drain しないと GOAWAY 由来の SessionDraining が
            // キューに残り、publisher では誰も取り出さない)。
            //
            // `notify` は feed の成否にかかわらず起こす。これは「h3 層へ入力を流した」ことの
            // 通知であり、peer の SETTINGS の到着を `wait_for_peer_settings` に確実に観測させる
            // 手段である。エラーで通知を飛ばすと、SETTINGS 以外のフレームで始まる制御ストリームを
            // 受けた接続 (h3 層が `H3_MISSING_SETTINGS` を返して接続を閉じる) では、SETTINGS が
            // 届かないまま確立待ちが 10 秒のタイムアウトまで待ち、接続を閉じた原因と無関係な
            // `TransportError::Internal` で失敗する (`wait_for_peer_settings` は共有状態の終了でも
            // 待機を終えるが、SETTINGS の到着はこの通知でしか観測できない)。
            //
            // feed がエラーならこのストリームの処理を止める。接続エラーなら
            // `feed_stream_to_h3` が接続を閉じて共有状態を終了へ進める (詳細は
            // `process_h3_outcome` を参照)
            let fed = feed_stream_to_h3(
                &context.state,
                &context.session_state,
                &context.peer_close,
                &context.handle,
                stream_id,
                &type_buf,
                false,
            );
            context.notify.notify_one();
            if fed.is_err() {
                return;
            }
            loop {
                let data = match recv_stream.receive().await {
                    Ok(Some(data)) => data,
                    // FIN、RESET_STREAM、接続断のいずれでも読み出しは終わる
                    Ok(None) | Err(_) => break,
                };
                let fed = feed_stream_to_h3(
                    &context.state,
                    &context.session_state,
                    &context.peer_close,
                    &context.handle,
                    stream_id,
                    &data,
                    false,
                );
                context.notify.notify_one();
                if fed.is_err() {
                    return;
                }
            }
            // ここへ来た時点で直前までの feed はすべて成功しており、h3 層は入力を処理している。
            // FIN も流してストリームの終端を伝える (h3 層は終端を処理して `SessionClosed` などの
            // イベントを発行することがある)
            let _ = feed_stream_to_h3(
                &context.state,
                &context.session_state,
                &context.peer_close,
                &context.handle,
                stream_id,
                &[],
                true,
            );
            context.notify.notify_one();
        }
        RouteAction::Discard => {
            // 他セッション向けのストリームは MOQT 層へ渡さず読み捨てる。読み続けないと
            // 受信バッファが滞留してフロー制御で peer が止まるため、FIN まで読み切る
            while let Ok(Some(_)) = recv_stream.receive().await {}
        }
        RouteAction::CloseConnection(code) => {
            close_connection_with_h3_error(&context.handle, code.code(), "unidirectional stream");
        }
        // `decide_route` が `Continue` を返すのはデコード途中のみであり、この時点では返らない
        RouteAction::Continue => {}
    }
}

/// 双方向ストリームをルーティングする
///
/// サーバーが開始する双方向ストリームには WT の双方向ストリームヘッダー
/// (0x41 + session_id) が先頭に付く (draft-ietf-webtrans-http3-17 Section 4.3)。
/// ヘッダーを読み捨てた残りを payload として公開する。
/// 自 session 以外の session_id を持つストリームは MOQT の request stream ではないため
/// HTTP/3 層へ渡す。
/// signal が 0x41 でない形式不正は RFC 9114 §6.1 に従い H3_STREAM_CREATION_ERROR で
/// 接続を閉じる。
async fn route_bi_stream(
    session_id: u64,
    stream_id: u64,
    stream: tobi_quic::BidirectionalStream,
    bi_tx: mpsc::Sender<(WtSendStream, WtRecvStream)>,
    context: RouteContext,
) {
    let (mut send_stream, recv_stream) = stream.split();
    let mut recv_stream = QuicRecvStream::new(recv_stream);
    let mut header_buf: Vec<u8> = Vec::new();
    let mut data_offset: Option<usize> = None;

    let mut action: Option<RouteAction> = None;
    while action.is_none() {
        match recv_stream.receive().await {
            Ok(Some(data)) => {
                header_buf.extend_from_slice(&data);
                let input = match StreamHeader::decode_bidirectional_checked(&header_buf) {
                    Ok((header, offset)) => {
                        data_offset = Some(offset);
                        RouteInput::WebTransport {
                            own_session: header.session_id() == session_id,
                        }
                    }
                    Err(StreamHeaderDecodeError::BufferTooShort) => RouteInput::BufferTooShort,
                    Err(StreamHeaderDecodeError::InvalidSessionId) => RouteInput::InvalidSessionId,
                    Err(StreamHeaderDecodeError::SessionIdOutOfRange) => {
                        RouteInput::SessionIdOutOfRange
                    }
                    // 双方向では signal 値が所定の値でない場合にここに来る
                    Err(StreamHeaderDecodeError::InvalidFormat) => RouteInput::InvalidFormat,
                };
                match decide_route(StreamDirection::Bi, input) {
                    RouteAction::Continue => continue,
                    decided => action = Some(decided),
                }
            }
            // 種別判定の途中で終端したストリームは MOQT 層へ渡さない
            Ok(None) | Err(_) => return,
        }
    }

    match action.expect("the classification loop always yields an action") {
        RouteAction::ForwardToMoqt => {
            let offset = data_offset.expect("WebTransport classification records a data offset");
            let pending = header_buf[offset..].to_vec();
            // server 開始 bidi では自側の送信方向に WebTransport ヘッダーがないため、
            // reliable reset prefix は 0 にする。STOP_SENDING 応答と drop 時の自動 reset を
            // RESET_STREAM_AT にする (draft-ietf-webtrans-http3-17 §4.4)。
            if let Err(e) =
                set_reliable_reset_prefix(&mut send_stream, 0, context.reset_stream_at_supported)
                    .await
            {
                tracing::warn!(
                    stream_id,
                    error = %e,
                    "Failed to set the reliable reset prefix for a server-initiated WebTransport stream"
                );
            }
            // セッション終了後に届いたストリームは台帳に登録できないため、両方向を
            // WT_SESSION_GONE で中断する (draft-ietf-webtrans-http3-17 §6)。
            let Some((send_guard, recv_guard)) =
                context.streams.register_bidirectional(stream_id, 0)
            else {
                send_stream.set_drop_error_code(WtErrorCode::SessionGone as u64);
                recv_stream.set_drop_error_code(WtErrorCode::SessionGone as u64);
                abort_session_gone_send(
                    &context.handle,
                    stream_id,
                    0,
                    context.reset_stream_at_supported,
                )
                .await;
                abort_session_gone_recv(&context.handle, stream_id).await;
                return;
            };
            let wt_send = WtSendStream {
                stream_id,
                send: send_stream,
                // server 開始 bidi では peer がヘッダーを送っているため、自側の送信方向に
                // WebTransport ヘッダーは含まれない (Final Size はデータ長だけ)
                header_len: 0,
                sent_data_len: 0,
                reset_stream_at_supported: context.reset_stream_at_supported,
                session_state: context.session_state.subscribe(),
                send_guard: Some(Box::new(send_guard)),
            };
            let wt_recv = WtRecvStream::new(
                stream_id,
                recv_stream,
                pending,
                context.session_state.subscribe(),
                Some(recv_guard),
            );
            // draft-ietf-webtrans-http3-17 §4.6: バッファ上限を超えたストリームは
            // WT_BUFFERED_STREAM_REJECTED で閉じる (MUST)。try_send でブロックせず、
            // 明示的に STOP_SENDING / RESET_STREAM を送ってから drop する。
            match bi_tx.try_send((wt_send, wt_recv)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full((wt_send, wt_recv))) => {
                    reject_buffered_stream(
                        &context.handle,
                        stream_id,
                        true,
                        WT_BUFFERED_STREAM_REJECTED,
                    )
                    .await;
                    drop(wt_send);
                    drop(wt_recv);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        RouteAction::ForwardToH3 => {
            // 他 session の双方向ストリームは HTTP/3 層の管轄である。feed のあとは必ず drain して
            // イベントを処理する (`route_uni_stream` と同じ理由)。h3 層は Sans I/O であり、
            // この経路は受け取ったヘッダーを流すところまでで、続きの受信は h3 層ではなく
            // I/O 層 (tobi-quic) が行う。戻り値を使わないのは、接続エラーの扱いが
            // `process_h3_outcome` の中で完結しているためである
            let _ = feed_stream_to_h3(
                &context.state,
                &context.session_state,
                &context.peer_close,
                &context.handle,
                stream_id,
                &header_buf,
                false,
            );
            context.notify.notify_one();
        }
        RouteAction::CloseConnection(code) => {
            close_connection_with_h3_error(&context.handle, code.code(), "bidirectional stream");
        }
        // 双方向の InvalidFormat は `decide_route` が接続エラーにするため、ここへ来る
        // `Discard` は現状ない。追加受信待ちはループ内で消化されるため `Continue` も残らない
        RouteAction::Discard | RouteAction::Continue => {}
    }
}

/// CONNECT の stream id (= session ID) が確定するまで待つ
///
/// 単方向ストリームのルーティングタスクは CONNECT より前に spawn されるため、session ID を
/// 共有セルで受け取り、確定するまで照合しない (確定前のストリームを他セッション扱いしないため)。
/// 送信側が drop された場合 (CONNECT の失敗) は `None` を返し、呼び出し側はストリームを捨てる。
async fn wait_for_session_id(mut session_id: watch::Receiver<Option<u64>>) -> Option<u64> {
    let id = session_id.wait_for(|id| id.is_some()).await.ok()?;
    *id
}

/// 接続を HTTP/3 のエラーコードで閉じる
///
/// h3 層は Sans I/O のため CONNECTION_CLOSE の送出は I/O 層 (tobi-quic) が行う。application
/// error code に HTTP/3 のエラーコードの wire の値を渡す。draft-ietf-webtrans-http3-16 §4 の
/// H3_ID_ERROR と RFC 9114 §8 の接続エラー (wire の値は §8.1 の登録簿) はどちらもこの関数を
/// 通り、数値は 実装側で再定義せず依存 crate の定義 (`ErrorCode`) から得る。
///
/// ここでは本実装が接続を閉じた事実を構造化フィールドで残す。理由 (h3 層が返したエラー) を
/// 説明する warn は、h3 層のエラーを検知した `process_h3_result` が出す。
/// `RouteAction::CloseConnection` の経路は h3 層のエラーではなく本実装の判定
/// (`decide_route`) で閉じるため、その warn は出ない。
fn close_connection_with_h3_error(
    handle: &tobi_quic::Connection,
    error_code: u64,
    stream_kind: &str,
) {
    // エラーコードの登録名 (`ErrorCode` の `Display`) は `process_h3_result` が出す warn に
    // 含まれる。ここで `from_code` を通すと、登録外のコードでも panic し得る判定を新たに作る
    // ことになる
    tracing::warn!(
        code = error_code,
        stream_kind,
        "closing connection with HTTP/3 error code"
    );
    // HTTP/3 のエラーコードは QUIC の application error code の範囲に収まる。
    // 送出は非同期であり、この関数は呼び出し元の処理を止めない
    let handle = handle.clone();
    tokio::spawn(async move {
        if let Err(e) = handle.close_application(error_code, &[]).await {
            tracing::warn!("Failed to close the connection with the HTTP/3 error code: {e}");
        }
    });
}

/// プロトコル交渉の失敗を `WT_ALPN_ERROR` で peer へ通知する (draft-ietf-webtrans-http3-16 §3.3)
///
/// §3.3 はアプリケーションプロトコル交渉を要求するクライアントに対し、成功応答の
/// `WT-Protocol` が無い / 不正 / `WT-Available-Protocols` に無い値だった場合に、
/// `WT_ALPN_ERROR` でセッションを閉じる MUST を定める。判定は h3 層
/// (`handle_wt_connect_response`) が行い、本実装は `SessionClosed` の観測で結果を受け取る。
///
/// h3 層は Sans I/O であり CONNECTION_CLOSE の送出 API を持たないため、I/O 層である
/// 本実装が接続を閉じる。`WtSendStream::reset` と同じく application error code として
/// プロトコルコードを渡す。
///
/// `Connection::close_application` は CONNECTION_CLOSE の送出を driver に依頼して完了を待つが、
/// この関数はそれを専用タスクへ渡して呼び出し元を止めない。交渉失敗では直後にエラーが
/// 呼び出し元へ伝播して 本実装が終了するため、peer が `WT_ALPN_ERROR` を観測できない可能性が
/// ある。実機確認では 実装側のログだけでなく、relay 側で `WT_ALPN_ERROR` を観測して
/// 確かめること。
fn close_connection_with_wt_alpn_error(handle: &tobi_quic::Connection) {
    let error = wt_alpn_error();
    tracing::warn!(
        code = error,
        "closing connection with WT_ALPN_ERROR after application protocol negotiation failure"
    );
    let handle = handle.clone();
    tokio::spawn(async move {
        if let Err(e) = handle.close_application(error, &[]).await {
            tracing::warn!("Failed to close the connection with WT_ALPN_ERROR: {e}");
        }
    });
}

/// `WT_ALPN_ERROR` の wire の値を返す
///
/// `WT_ALPN_ERROR` は WebTransport / HTTP/3 のプロトコルコード (draft-ietf-webtrans-http3-16 §9.5) で
/// あり、MOQT のアプリケーションエラーコードではない。§4.4 の remap
/// (`StreamErrorCode::Application`) はアプリケーションエラーコード専用であるため通さず、
/// wire の値のまま渡す。数値は 実装側で再定義せず依存 crate の定義を使う。
fn wt_alpn_error() -> u64 {
    WtErrorCode::AlpnError as u64
}

#[cfg(test)]
mod tests;
