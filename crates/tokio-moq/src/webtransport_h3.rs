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

use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};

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
use tobi_quic::{Client, ClientTlsConfig, Connect, IoConfig};

use crate::quic::tobi::RecvStream as QuicRecvStream;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::watch;

use crate::error::{Result, TransportError};
use crate::transport::PeerSessionClose;
use crate::webtransport::{
    MoqtCloseCode, WtSessionState, session_policy, update_session_state, wait_until_terminated,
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
}

impl ClientConnectionState {
    fn new(settings: H3Settings) -> Self {
        Self {
            h3_conn: ClientConnection::new(settings),
            received_datagrams: Vec::new(),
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
                    self.received_datagrams.push(payload);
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
    let _ = process_h3_events(outcome.events, session_state, peer_close);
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
        let tls = crate::tls::build_client_config(
            config.ca_cert_pem.as_deref(),
            config.disable_cert_validation,
            H3_ALPN,
        )?;

        // WebTransport over HTTP/3 は draft-ietf-webtrans-http3-17 §3.1 の ALPN
        let client = Client::builder()
            .with_tls(ClientTlsConfig::new(tls))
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

        // QUIC transport parameter レベルの前提条件を注入する
        //
        // draft-ietf-webtrans-http3-17 Section 3.1 / 4.6 は WebTransport CONNECT の前に
        // ピアの transport parameter (max_datagram_frame_size > 0 と RESET_STREAM_AT 対応) を
        // 検証することを求める。I/O 層がその結果を注入しないと CONNECT は拒否される。
        //
        // - max_datagram_frame_size: ピアが DATAGRAM (RFC 9221) を広告しない場合は以降の
        //   WebTransport datagram 送受信が成立しないため、ピアの広告の有無を渡す。
        // - reset_stream_at: ピアの広告の有無を渡す。広告があれば `RESET_STREAM_AT` で
        //   reset し、無ければ `RESET_STREAM` にフォールバックする。draft-15 以降は
        //   ピアの対応が前提条件になるため、非対応の相手とは CONNECT で失敗する。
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
        let (uni_tx, uni_rx) = mpsc::channel::<WtRecvStream>(16);
        let (bi_tx, bi_rx) = mpsc::channel::<(WtSendStream, WtRecvStream)>(16);
        // CONNECT の stream id (= session ID) を単方向ストリームのルーティングタスクへ共有する。
        // 単方向ストリームのタスクは CONNECT より前に spawn されるため、確定値を watch で配る。
        let (session_id_tx, session_id_rx) = watch::channel(None::<u64>);
        // セッション状態 (§6 の終了 / §4.7 の drain / h3 層が返した接続エラー) をストリームと
        // 受信経路へ配る。各タスクは spawn 済みで `WtSession` を参照できないため watch で共有し、
        // 初期値の receiver は受け取らず必要とするタスクが `subscribe()` で作る。理由は
        // [`WtSessionState`] を参照する。
        let (session_state_tx, _) = watch::channel(WtSessionState::Active);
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
        };

        // 単方向ストリーム受信タスク
        //
        // H3 の制御 / QPACK ストリームは HTTP/3 状態へ流し、WebTransport の
        // 単方向ストリームは `uni_tx` へ渡す。
        let context_for_uni = route_context.clone();
        tokio::spawn(async move {
            loop {
                let recv = match uni_acceptor.accept_receive_stream().await {
                    Ok(recv) => recv,
                    // 接続が終了した。これ以上ストリームは届かない
                    Err(_) => break,
                };
                let context = context_for_uni.clone();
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

        // H3 ストリーム (制御 + QPACK encoder/decoder) を初期化する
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

        // `init_h3_streams` が返す初期データを各ストリームに書き、ピアがそれぞれの
        // ストリーム種別を識別できるようにする (RFC 9114 §6.2 / RFC 9204 §4.2)。
        control_send
            .send_all(&init_data.control_data)
            .await
            .map_err(crate::quic::QuicError::from)?;
        encoder_send
            .send_all(&init_data.encoder_data)
            .await
            .map_err(crate::quic::QuicError::from)?;
        decoder_send
            .send_all(&init_data.decoder_data)
            .await
            .map_err(crate::quic::QuicError::from)?;

        // peer の SETTINGS を待ってから CONNECT を送る
        //
        // 待機中にセッションの終了や接続エラーを観測した場合は、SETTINGS が届かないまま
        // 待ち続けずに `ConnectionClosed` で失敗する (受信タスクが検知した接続エラーは
        // 共有するセッション状態で伝わる)
        let mut settings_session_state = session_state_tx.subscribe();
        wait_for_peer_settings(&state, &unblock_notify, &mut settings_session_state).await?;

        // CONNECT リクエスト (双方向ストリーム) を開く
        let connect_stream = handle
            .open_bidirectional_stream_wait()
            .await
            .map_err(TransportError::transport)?;
        let connect_stream_id: u64 = connect_stream.id();
        let (mut send_stream, recv_stream) = connect_stream.split();
        let mut recv_stream = QuicRecvStream::new(recv_stream);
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
            .send_all(&request_data)
            .await
            .map_err(crate::quic::QuicError::from)?;

        // 双方向ストリーム受信タスク
        //
        // サーバー (MOQT relay) が開始する request stream は双方向ストリームで届く。
        // WT の双方向ストリームヘッダー (0x41 + session_id) を読み捨ててから
        // payload 部分を `WtRecvStream` として公開する。session_id の検証には
        // CONNECT stream の id が要るため、CONNECT を開いた後に起動する。
        let context_for_bi = route_context.clone();
        tokio::spawn(async move {
            loop {
                let stream = match bidi_acceptor.accept_bidirectional_stream().await {
                    Ok(stream) => stream,
                    // 接続が終了した。これ以上ストリームは届かない
                    Err(_) => break,
                };
                let context = context_for_bi.clone();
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

        // datagram 受信タスク (subscriber 側のみ起動する)
        if config.receive_datagrams {
            let state_for_datagram = Arc::clone(&state);
            let handle_for_datagram = handle.clone();
            let session_state_for_datagram = session_state_tx.clone();
            let peer_close_for_datagram = Arc::clone(&peer_close);
            // セッション終了を観測するための receiver (タスクが終了すると、このタスクが持つ
            // `watch::Sender` の clone も drop される)
            let mut session_state_rx_for_datagram = session_state_tx.subscribe();
            tokio::spawn(async move {
                loop {
                    let result = tokio::select! {
                        result = handle_for_datagram.receive_datagram() => result,
                        // セッション終了 (§6) や h3 層の接続エラーを検知したら受信を止める。
                        // 止めないと `watch::Sender` の clone を保持し続けて他の待機側の
                        // sender drop 経路も塞ぐ
                        _ = wait_until_terminated(&mut session_state_rx_for_datagram) => {
                            break;
                        }
                    };
                    match result {
                        Ok(bytes) => {
                            // h3 状態のロックは feed の間だけ保持し、イベント処理はロック外で行う
                            let outcome = {
                                let mut s = state_for_datagram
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
                                &session_state_for_datagram,
                                &peer_close_for_datagram,
                                &handle_for_datagram,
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
                            update_session_state(
                                &session_state_for_datagram,
                                WtSessionState::ConnectionFailed,
                            );
                            break;
                        }
                    }
                }
            });
        }

        // CONNECT レスポンスを待つ。確立までは H3 の制御 / QPACK ストリームを
        // この future が所有し、確立に失敗した場合や途中で破棄された場合は解放する。
        // draft-ietf-webtrans-http3-16 §3.2: クライアントは 2xx 応答受信時のみセッション確立とみなす。
        // :status を見ず HeadersEnd だけで判定すると 4xx/5xx エラーレスポンスを成功と誤認するため、
        // connect_outcome で :status を確認する。
        // §3.3 (Application Protocol Negotiation) の `WT-Protocol` の検証は h3 層が行い、
        // connect_outcome はその結果 (`SessionEstablished` / `SessionClosed`) を観測して受け取る。
        // サーバが非対応リソースに返す推奨ステータスは -16 で 404 から 405 に変わったが、
        // クライアントは 2xx 以外を一律失敗として扱うため追加の分岐は不要。
        let mut observation = ConnectObservation::default();
        let mut session_established = false;
        while !session_established {
            tokio::select! {
                received = recv_stream.receive() => {
                    let (data, fin) = match received {
                        Ok(Some(data)) => (data, false),
                        Ok(None) => (vec![], true),
                        Err(crate::quic::QuicError::Reset { error_code, .. }) => {
                            // draft-ietf-webtrans-http3-16 §6: CONNECT stream の RESET_STREAM は
                            // セッション終了である。確立後の CONNECT stream の受信タスクと同じ
                            // 経路で h3 層へ通知する (h3 層は `SessionClosed` を発行し、
                            // セッション状態も終了へ進む)
                            reset_connect_stream(
                                &state,
                                &session_state_tx,
                                &peer_close,
                                &handle,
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
                        &session_state_tx,
                        &peer_close,
                        &handle,
                        "WebTransport CONNECT stream",
                    );
                    // 他のタスクが drain したイベントはこの関数には届かないため、
                    // 共有しているセッション状態からも drain / 終了を観測する
                    observation.observe_session_state(*session_state_tx.borrow());
                    let actions = connect_actions(connect_outcome(&observation), feed_result.err());
                    session_established = run_connect_actions(actions, &handle)?;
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
                        &session_state_tx,
                        &peer_close,
                        &handle,
                        "WebTransport CONNECT setup",
                    );
                    observation.observe_session_state(*session_state_tx.borrow());
                    let actions = connect_actions(connect_outcome(&observation), feed_result.err());
                    session_established = run_connect_actions(actions, &handle)?;
                }
            }
        }

        if !session_established {
            return Err(TransportError::ConnectionClosed);
        }

        // CONNECT stream の受信半はセッション終了の検知に必要なので保持し、専用のタスクで
        // h3 層へ feed し続ける。
        //
        // draft-ietf-webtrans-http3-16 §6 は CONNECT stream の close (FIN / RESET_STREAM) と
        // WT_CLOSE_SESSION の送受信をセッション終了の条件とする。h3 層 (shiguredo_http3) は
        // CONNECT stream を feed したときに `WebTransportEvent::SessionClosed` を発火するため、
        // 受信半を drop すると終了を検知できない (受信半を drop していた従来の実装では
        // `SessionClosed` が永久に発火しなかった)。
        let state_for_connect = Arc::clone(&state);
        let session_state_for_connect = session_state_tx.clone();
        let peer_close_for_connect = Arc::clone(&peer_close);
        let handle_for_connect = handle.clone();
        tokio::spawn(async move {
            // セッション状態の変化も待つ。自発 close (`WtSession::close`) では peer が
            // CONNECT stream を閉じるまで `receive()` が返らないため、状態を観測しないと
            // このタスクが残る。
            let mut state_watch = session_state_for_connect.subscribe();
            loop {
                tokio::select! {
                    received = recv_stream.receive() => match received {
                        Ok(Some(data)) => {
                            if let Err(e) = feed_connect_stream(
                                &state_for_connect,
                                &session_state_for_connect,
                                &peer_close_for_connect,
                                &handle_for_connect,
                                connect_stream_id,
                                &data,
                                false,
                            ) {
                                // draft-ietf-webtrans-http3-16 §6: WT_CLOSE_SESSION 受信後の
                                // 追加データは CONNECT stream を H3_MESSAGE_ERROR で reset する MUST。
                                // 接続は閉じない (ストリームの reset であり connection error ではない)
                                if is_close_session_extra_data_error(
                                    &e,
                                    *session_state_for_connect.borrow(),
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
                                    &session_state_for_connect,
                                    WtSessionState::ClosedByPeer,
                                );
                                break;
                            }
                        }
                        Ok(None) => {
                            // FIN (CONNECT stream の clean な close)。h3 層がセッション終了として
                            // 扱い `SessionClosed` を発火する (§6)
                            if feed_connect_stream(
                                &state_for_connect,
                                &session_state_for_connect,
                                &peer_close_for_connect,
                                &handle_for_connect,
                                connect_stream_id,
                                &[],
                                true,
                            )
                            .is_err()
                            {
                                // FIN の feed が失敗した場合も上と同じ理由で終了として扱う
                                update_session_state(
                                    &session_state_for_connect,
                                    WtSessionState::ClosedByPeer,
                                );
                            }
                            break;
                        }
                        Err(crate::quic::QuicError::Reset { error_code, .. }) => {
                            // RESET_STREAM (CONNECT stream の abrupt な close) もセッション終了である (§6)。
                            // h3 層は Sans I/O のため、I/O 層からの通知で `SessionClosed` を発火する
                            reset_connect_stream(
                                &state_for_connect,
                                &session_state_for_connect,
                                &peer_close_for_connect,
                                &handle_for_connect,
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
                                &session_state_for_connect,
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

        tokio::spawn(hold_h3_critical_streams(
            handle.clone(),
            [control_send, encoder_send, decoder_send],
        ));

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
            _close_guard: close_guard,
        })
    }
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
        send.send_all(&header)
            .await
            .map_err(crate::quic::QuicError::from)?;
        let header_len = header.len() as u64;

        Ok(WtSendStream {
            stream_id,
            send,
            header_len,
            sent_data_len: 0,
            reset_stream_at_supported: self.reset_stream_at_supported,
            session_state: self.session_state_receiver(),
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
        let recv = QuicRecvStream::new(recv);

        let mut header = Vec::new();
        // session_id は CONNECT stream ID である (client 起動の双方向、session_id % 4 == 0)
        StreamHeader::new(self.session_id)
            .expect("session_id must be a client-initiated bidirectional stream ID")
            .encode_bidirectional(&mut header);
        send.send_all(&header)
            .await
            .map_err(crate::quic::QuicError::from)?;
        let header_len = header.len() as u64;

        Ok(WtBiStream {
            stream_id,
            recv,
            send,
            header_len,
            reset_stream_at_supported: self.reset_stream_at_supported,
            pending: Vec::new(),
            session_state: self.session_state_receiver(),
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
    /// 非対応:
    /// - CONNECT stream の受信半への `STOP_SENDING` with `WT_SESSION_GONE` (§6 MAY)
    /// - `WT_CLOSE_SESSION` 受信後に追加データを受信した場合の `H3_MESSAGE_ERROR` reset (§6)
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
            .send_all(&buf)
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
        let _ = process_h3_events(events, &self.session_state, &self.peer_close);
        resolve_buffered_datagrams(datagrams, self.session_state())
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
            .send_datagram_wait(datagram_bytes)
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
/// `reliable_size` は `RESET_STREAM_AT` を受信したときに埋まる値だが、
/// `StreamError::Reset` の `final_size` は `RESET_STREAM` でも設定されるため、
/// `RESET_STREAM_AT` を受信したかを区別できない。受信側では常に `None` にする。
fn wt_reset_stream_end(http3_code: u64, reliable_size: Option<u64>) -> RequestStreamEnd {
    RequestStreamEnd::Reset {
        error_code: wt_reset_error_code(http3_code),
        reliable_size,
    }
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
    /// (draft-ietf-webtrans-http3-17 §4.4)。
    header_len: u64,
    /// この送信方向で送ったアプリケーションデータの長さ (バイト)
    ///
    /// Final Size は `header_len + sent_data_len` になる。
    sent_data_len: u64,
    /// ピアが `reset_stream_at` transport parameter を提示しているか
    reset_stream_at_supported: bool,
    session_state: watch::Receiver<WtSessionState>,
}

impl WtSendStream {
    /// データを送信する
    ///
    /// セッション終了 (§6) を観測した場合は送信を待たずに送信方向を `WT_SESSION_GONE` で
    /// 中断し、MOQT 層へ `ConnectionClosed` を返す (受信経路と同じ扱い)。
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        let result = tokio::select! {
            sent = self.send.send_all(data) => {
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
            self.sent_data_len += data.len() as u64;
        }
        result
    }

    /// ストリームの送信方向を終了する (FIN)
    pub async fn finish(&mut self) -> Result<()> {
        self.send.finish().await.map_err(|e| {
            TransportError::from_send_error(
                crate::quic::QuicError::from(e),
                TransportError::transport,
            )
        })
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
        match reliable_size {
            Some(size) => {
                if !self.reset_stream_at_supported {
                    return Err(TransportError::Unsupported(
                        "the peer does not support RESET_STREAM_AT".to_string(),
                    ));
                }
                let reliable_size =
                    absolute_reliable_size(self.header_len, self.sent_data_len, size)?;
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
                    self.send.reset_stream_at(error_code, self.header_len).await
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
        }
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
    }

    /// エラーコードの種別を指定してストリームの送信方向を reset する
    async fn reset_with(&mut self, code: StreamErrorCode) -> Result<()> {
        let error_code = stream_application_error(code)?;
        // WebTransport ヘッダーの長さまでを Reliable Size にする (§4.4)
        let result = if self.reset_stream_at_supported {
            self.send.reset_stream_at(error_code, self.header_len).await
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

impl WtRecvStream {
    fn new(
        stream_id: u64,
        recv: QuicRecvStream,
        pending: Vec<u8>,
        session_state: watch::Receiver<WtSessionState>,
    ) -> Self {
        Self {
            stream_id,
            recv,
            pending,
            session_state,
        }
    }

    /// データまたは終端を 1 つ受信する
    ///
    /// セッション終了 (§6) を観測した場合は受信を待たずに受信方向を `WT_SESSION_GONE` で
    /// 中断し、MOQT 層へ `ConnectionClosed` を返す (受信ループを永久に待たせない)。
    pub async fn recv_chunk(&mut self) -> Result<RecvChunk> {
        if !self.pending.is_empty() {
            return Ok(RecvChunk::Data(std::mem::take(&mut self.pending)));
        }
        tokio::select! {
            received = self.recv.receive() => match received {
                Ok(Some(data)) => Ok(RecvChunk::Data(data)),
                Ok(None) => Ok(RecvChunk::End(RequestStreamEnd::Fin)),
                Err(crate::quic::QuicError::Reset {
                    error_code,
                    reliable_size,
                }) => Ok(RecvChunk::End(wt_reset_stream_end(
                    error_code,
                    reliable_size,
                ))),
                Err(e) => Err(TransportError::transport(e)),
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
    }

    /// エラーコードの種別を指定して受信方向へ STOP_SENDING を送出する
    async fn stop_sending_with(&mut self, code: StreamErrorCode) -> Result<()> {
        self.recv
            .stop_sending(stream_application_error(code)?)
            .await
            .map_err(TransportError::transport)
    }

    /// ストリーム ID を返す (subscriber 側で使用)
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }
}

/// WebTransport の双方向ストリーム
pub struct WtBiStream {
    stream_id: u64,
    recv: QuicRecvStream,
    send: SendStream,
    /// WebTransport ストリームヘッダーの長さ (バイト)
    header_len: u64,
    /// ピアが `reset_stream_at` transport parameter を提示しているか
    reset_stream_at_supported: bool,
    pending: Vec<u8>,
    session_state: watch::Receiver<WtSessionState>,
}

impl WtBiStream {
    /// 双方向ストリームを送信側と受信側に分解する
    ///
    /// 分解後の双方がセッション終了を観測できるよう、状態の receiver は clone して渡す。
    pub fn into_parts(self) -> (WtSendStream, WtRecvStream) {
        (
            WtSendStream {
                stream_id: self.stream_id,
                send: self.send,
                header_len: self.header_len,
                sent_data_len: 0,
                reset_stream_at_supported: self.reset_stream_at_supported,
                session_state: self.session_state.clone(),
            },
            WtRecvStream::new(self.stream_id, self.recv, self.pending, self.session_state),
        )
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
        RouteInput::InvalidFormat => RouteAction::Discard,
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
            let wt_recv = WtRecvStream::new(
                stream_id,
                recv_stream,
                pending,
                context.session_state.subscribe(),
            );
            let _ = uni_tx.send(wt_recv).await;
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
async fn route_bi_stream(
    session_id: u64,
    stream_id: u64,
    stream: tobi_quic::BidirectionalStream,
    bi_tx: mpsc::Sender<(WtSendStream, WtRecvStream)>,
    context: RouteContext,
) {
    let (send_stream, recv_stream) = stream.split();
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
            let wt_send = WtSendStream {
                stream_id,
                send: send_stream,
                // server 開始 bidi では peer がヘッダーを送っているため、自側の送信方向に
                // WebTransport ヘッダーは含まれない (Final Size はデータ長だけ)
                header_len: 0,
                sent_data_len: 0,
                reset_stream_at_supported: context.reset_stream_at_supported,
                session_state: context.session_state.subscribe(),
            };
            let wt_recv = WtRecvStream::new(
                stream_id,
                recv_stream,
                pending,
                context.session_state.subscribe(),
            );
            let _ = bi_tx.send((wt_send, wt_recv)).await;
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
        // 双方向の形式不正は MOQT 層へ渡さず drop する (従来動作)。追加受信待ちはループ内で
        // 消化されるためこの時点では残らない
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
mod tests {
    use super::*;

    // HTTP/2 実装と共有する定義を明示的に import する (`super::*` には含まれない)
    use crate::webtransport::{SessionPolicy, moqt_close_code};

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
            .with_tls(tobi_quic::ServerTlsConfig::new(Arc::new(tls)))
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
                .with_tls(ClientTlsConfig::new(Arc::new(client_tls)))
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
            let holding = hold_h3_critical_streams(
                connection,
                streams.try_into().expect("3 本を保持すること"),
            );
            tokio::pin!(holding);

            // 接続が開いたままの時点で一度 poll し、そこで解放していないことを確かめる。
            assert!(
                std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(
                        std::future::Future::poll(holding.as_mut(), cx).is_pending(),
                    )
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
    async fn recv_h3_loopback_chunk(recv: &mut tobi_quic::ReceiveStream) -> Vec<u8> {
        let chunk = recv
            .receive_vec(crate::qmux::READ_BUFFER_SIZE)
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
                            }) => assert_eq!(
                                actual, session_id,
                                "SETUP は確立したセッションに届くこと"
                            ),
                            Event::WebTransport(WebTransportEvent::UniStreamData {
                                data, ..
                            }) => {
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
                    encode_control_stream_setup(
                        &setup,
                        moqt.peer_control_message_size_limit().bytes(),
                    )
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
                .receive_vec(crate::qmux::READ_BUFFER_SIZE)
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

                peer_phase.set("SUBGROUP の送信");
                let subgroup_bytes = subgroup_stream_bytes();
                let mut subgroup_send = send_wt_h3_uni_stream(
                    &peer.handle,
                    &mut peer.h3,
                    peer.session_id,
                    &subgroup_bytes,
                )
                .await;
                subgroup_send
                    .finish()
                    .await
                    .expect("SUBGROUP ストリームを終端できること");

                peer_phase.set("MOQT SETUP の送信");
                let setup_bytes = peer.setup_bytes.clone();
                let control_send = send_wt_h3_uni_stream(
                    &peer.handle,
                    &mut peer.h3,
                    peer.session_id,
                    &setup_bytes,
                )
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
                let unknown_send = send_wt_h3_uni_stream(
                    &peer.handle,
                    &mut peer.h3,
                    peer.session_id,
                    &unknown_bytes,
                )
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
    static WARN_MESSAGES: StdMutex<Vec<(std::thread::ThreadId, String)>> =
        StdMutex::new(Vec::new());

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
    fn feed_datagram_error(
        state: &mut ClientConnectionState,
        data: &[u8],
    ) -> shiguredo_http3::Error {
        state
            .feed_datagram(data)
            .result
            .expect_err("接続エラーになること")
    }

    /// フレームを wire のバイト列にする
    fn frame_bytes(frame: &shiguredo_http3::Frame) -> Vec<u8> {
        let mut buf = vec![
            0u8;
            shiguredo_http3::frame::encoded_frame_len(frame)
                .expect("長さが求まること")
        ];
        let written =
            shiguredo_http3::frame::encode_frame(&mut buf, frame).expect("符号化できること");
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
            let _ = process_h3_events(outcome.events, &session_state, &peer_close);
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
            let _ = process_h3_events(outcome.events, &session_state, &peer_close);
        }

        // 購読側が取り出す前に終了イベントを処理しても、直前までの受信分は捨てない。
        server
            .send_body(session_id, &[], true)
            .expect("CONNECT の FIN を送信できること");
        while let Some((data, fin)) = server.take_stream_data(session_id) {
            let outcome = state.feed_stream_and_drain(session_id, &data, fin);
            outcome.result.expect("CONNECT の FIN を受信できること");
            let _ = process_h3_events(outcome.events, &session_state, &peer_close);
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
        let (returned, count, messages) =
            with_warn_recorder(|| wt_stop_sending_error_code(reserved));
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
                decide_route(direction, RouteInput::InvalidFormat),
                RouteAction::Discard,
                "{direction:?} の形式不正は読み捨てること"
            );
            assert_eq!(
                decide_route(direction, RouteInput::Http3),
                RouteAction::ForwardToH3,
                "{direction:?} の HTTP/3 ストリームは HTTP/3 層へ渡すこと"
            );
        }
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
        let connection_error =
            shiguredo_http3::Error::ConnectionError(H3ErrorCode::MissingSettings);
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
            !actions.iter().any(|action| matches!(
                action,
                ConnectAction::ReturnError(TransportError::Http3(_))
            )),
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
}
