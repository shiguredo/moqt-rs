//! 共有トランスポート層のエラー型
//!
//! QUIC / WebTransport / QMux の全戻り値をこの `TransportError` に統一する。
//! 応答を待たない PUBLISH 送信だけは、`Session::send_publish` の記録前失敗と
//! transport 失敗を区別するため [`SendPublishTrackError`] を返す。
//! 各バイナリのアプリケーションエラー型は `From<TransportError>` を実装して
//! `?` で伝播できるようにする。
//! バイナリのエラー型へ写すときの分類と文言は [`TransportErrorKind`] に集約する。
//!
//! MOQT メッセージの encode / decode 失敗をどのセッション終了コードで閉じるかも、この層の
//! [`session_error_code`] に集約する (`moq-pub` / `moq-sub` / 確立前の `MoqtClient` が共有する)。
//! セッション終了に伴う失敗のログレベルも [`log_failure`] に集約する。

use shiguredo_moqt::error::{MessageError, SESSION_PROTOCOL_VIOLATION};

/// encode / decode 失敗を閉じる終了コード
///
/// library の [`MessageError::session_termination_code`] に写像を委譲する。
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の分類に従い、原因を失わない
/// 最も具体的なコードを返す (MALFORMED_KEY_VALUE / MALFORMED_AUTH_TOKEN /
/// INVALID_STREAM_HEADER / MALFORMED_OBJECT / INVALID_OBJECT_STATUS /
/// DELTA_ENCODING_OVERFLOW / FIELD_LENGTH_EXCEEDED / MALFORMED_MESSAGE / INVALID_FIELD /
/// INVALID_TRACK_NAMESPACE / UNEXPECTED_MESSAGE / INVALID_PARAMETER)。
///
/// Request ID を持つ request メッセージの不正トークンは、library のセッションが
/// REQUEST_ERROR (MALFORMED_AUTH_TOKEN) でメッセージ単位に拒否するためここには届かない。
/// ここへ届く `MalformedAuthToken` は、自側で重複トークンを組み立てた encode 失敗と、
/// peer の SETUP (確立前後を問わない) の decode 失敗である。確立前の SETUP の decode 失敗も
/// `MoqtClient::establish_*` がこの写像で終了コードを決める。
/// セッション終了を伴わない variant (draft §12.1 の `MalformedTrack`、MSF の
/// アプリケーションエラー) は `PROTOCOL_VIOLATION` にフォールバックする。
pub fn session_error_code(error: &MessageError) -> u64 {
    error
        .session_termination_code()
        .unwrap_or(SESSION_PROTOCOL_VIOLATION)
}

/// セッション終了に伴う失敗を `info!`、それ以外を `warn!` で出す
///
/// WebTransport のセッション終了 (draft-ietf-webtrans-http3-16 §6) は異常ではないため、
/// 終了に伴う失敗を warn として出すとログから実際の異常を区別できない。
///
/// `expected` はセッション終了に伴う失敗かどうか。セッション終了後の後始末では `close` の
/// 送信失敗がセッション終了以外のエラーに畳まれる経路もあるため、呼び出し側が「セッション終了を
/// 観測して後始末に入った」ことも含めて渡す。
pub fn log_failure(message: std::fmt::Arguments<'_>, expected: bool) {
    if expected {
        tracing::info!("{message}");
    } else {
        tracing::warn!("{message}");
    }
}

/// 共有トランスポート層のエラー型
#[derive(Debug)]
pub enum TransportError {
    /// QUIC 接続 / ストリームのエラー (詳細メッセージ付き)
    Quic(String),
    /// 接続先 URL の authority を解釈できなかった (トランスポート種別に依存しない)
    InvalidAuthority(String),
    /// 接続先の名前解決に失敗した (トランスポート種別に依存しない)
    ResolutionFailed(String),
    /// QUIC / TCP などの下位トランスポートエラー
    Transport(Box<dyn std::error::Error + Send + Sync>),
    /// HTTP/3 プロトコルエラー
    Http3(shiguredo_http3::Error),
    /// HTTP/2 プロトコルエラー
    Http2(shiguredo_http2::Error),
    /// WebTransport over HTTP/2 のセッション / ストリームエラー
    WtH2(shiguredo_http2::webtransport::WtError),
    /// QMux (draft-ietf-quic-qmux-02) の接続 / ストリームエラー
    Qmux(shiguredo_tokio_qmux::Error),
    /// 接続がクローズ済み
    ConnectionClosed,
    /// peer が transport 層でセッションを終了した (終了コード付き)
    ///
    /// QUIC 直接接続のストリーム受信 / 受理 API が返す。`error_code` は peer が
    /// `CONNECTION_CLOSE` に載せた application error code であり、
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) のコードとして
    /// そのまま扱える。WebTransport 経路は `WT_CLOSE_SESSION` の終了コードと理由を
    /// セッション終了イベントとして観測できるため、この variant を使わない。
    PeerSessionClosed {
        /// peer が載せた application error code
        error_code: u64,
    },
    /// peer がこのストリームの送信方向を終端した (STOP_SENDING)
    ///
    /// tobi-quic は peer の STOP_SENDING を受信したストリームの送信 API (send / finish /
    /// reset) を `StreamError::Stopped` で失敗させ、shiguredo_tokio_qmux は同じ条件で
    /// `Error::Stopped` を返す。これは該当ストリームだけの終端でありセッションは継続するため
    /// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))、
    /// アプリはセッション終了と区別して扱う必要がある。
    /// `error_code` は transport 依存の wire コードであり、QUIC 直接接続と QMux は QUIC の
    /// code space、WebTransport over HTTP/3 は HTTP/3 の code space になる (MOQT のコードへ
    /// 戻すには `StreamHandle::remap_stop_sending_error_code` を通す)。WebTransport over
    /// HTTP/2 は capsule が MOQT のコードをそのまま運ぶため remap は不要である
    /// (draft-ietf-webtrans-http2-16 §6.3)。受信方向の終端 (RESET_STREAM) は
    /// `RequestStreamEnd::Reset` が運ぶ。
    StreamReset {
        /// peer が載せた wire のエラーコード
        error_code: u64,
    },
    /// MOQT メッセージの encode / decode 失敗
    ///
    /// draft-ietf-moq-transport-23 §9 (Control Messages) と §9.19.1 (Parameter Scope) は
    /// 不正なメッセージの受信を終了コード付きで閉じることを MUST で要求する。終了コードは
    /// 失敗の種類に応じて `MessageError` から選ぶ (本文長の不一致は MALFORMED_MESSAGE、
    /// 宣言長の超過は FIELD_LENGTH_EXCEEDED、フィールド値の逸脱は INVALID_FIELD など)。
    /// どの終了コードで閉じるかは I/O 層 (アプリ) が決めるため、`MessageError` の
    /// variant を保って伝える。
    Moqt(shiguredo_moqt::error::MessageError),
    /// CONNECT レスポンスが 2xx 以外、または :status ヘッダー不在でセッション確立に失敗した
    /// (draft-ietf-webtrans-http3-16 §3.2)
    ConnectFailed {
        /// CONNECT レスポンスの `:status` (応答が無い場合は `None`)
        status: Option<u16>,
    },
    /// アプリケーションプロトコル交渉に失敗した (draft-ietf-webtrans-http3-16 §3.3)
    ///
    /// 成功応答の `WT-Protocol` が無い / 不正 / `WT-Available-Protocols` に無い値だったことを
    /// 表す。h3 層が `WebTransportEvent::SessionClosed` で通知した終了コードを保持し、
    /// 2xx 以外の応答を表す [`Self::ConnectFailed`] と区別する。
    /// 交渉失敗では `error_code` は `WT_ALPN_ERROR` になる。
    ProtocolNegotiationFailed {
        /// h3 層が通知した WT の終了コード (`WT_ALPN_ERROR` など)
        error_code: u64,
    },
    /// ストリームがクローズ済み
    StreamClosed,
    /// 無効な状態
    InvalidState(String),
    /// この transport では要求された操作を実装していない
    ///
    /// 再試行しても成功しない。Reliable Size 付きの reset (`RESET_STREAM_AT`) を
    /// WebTransport over HTTP/3 以外で要求した場合などに返る。
    Unsupported(String),
    /// 内部エラー
    Internal(String),
}

impl TransportError {
    /// 任意のエラーを `Transport` variant に畳み込むヘルパー
    pub(crate) fn transport(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Transport(e.into())
    }

    /// ストリーム送信 API のエラーを transport エラーへ写す
    ///
    /// peer が STOP_SENDING で送信方向を閉じた場合、QUIC 実装は送信 API を
    /// STOP_SENDING 由来のエラーで失敗させる。セッションは継続し、該当ストリームだけが
    /// 終端するため、アプリがセッション終了と切り分けられるよう [`Self::StreamReset`] にする
    /// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    /// `fallback` は STOP_SENDING 以外のエラーを畳む先であり、経路ごとの既存の表示
    /// (QUIC 直接接続は [`Self::Quic`]、WebTransport は [`Self::Transport`]) を保つために渡す。
    pub(crate) fn from_send_error(
        e: crate::quic::QuicError,
        fallback: impl FnOnce(crate::quic::QuicError) -> Self,
    ) -> Self {
        match e {
            crate::quic::QuicError::Stopped { error_code } => Self::StreamReset { error_code },
            e => fallback(e),
        }
    }

    /// QMux (shiguredo_tokio_qmux) のエラーを transport エラーへ写す
    ///
    /// peer が STOP_SENDING を送った後の送信 API は `Error::Stopped` を返す。QUIC の
    /// STOP_SENDING と同じく該当ストリームだけの終端でありセッションは継続する
    /// ため、[`Self::StreamReset`] にして切断と区別する (draft-ietf-moq-transport-23
    /// §6.4.2.3 (Request Cancellation and Rejection))。
    pub(crate) fn from_qmux(e: shiguredo_tokio_qmux::Error) -> Self {
        match e {
            shiguredo_tokio_qmux::Error::Stopped(error_code) => Self::StreamReset { error_code },
            // 接続が閉じた場合は、セッション終了として variant で判定する経路
            // (moq-pub / moq-sub の `is_transport_session_end` 等) があるため、QUIC 経路と
            // 同じ ConnectionClosed に写す。`StreamFinished` は終端済みストリームへの書き込みで
            // 返るストリーム単位の失敗であり (shiguredo_tokio_qmux の `SendStream::write`)、セッション
            // 終了ではないため写像しない
            shiguredo_tokio_qmux::Error::ConnectionClosed => Self::ConnectionClosed,
            e => Self::Qmux(e),
        }
    }

    /// 接続がクローズ済みか
    ///
    /// 送信 API や後始末 API が返す [`Self::ConnectionClosed`] だけを真とする。
    /// peer 起点のセッション終了 ([`Self::PeerSessionClosed`]) は受信 API が返すものであり、
    /// 送信 API の接続クローズとは区別する。セッション終了として扱うかどうかは
    /// [`TransportErrorKind::is_session_end`] で判定する。
    pub fn is_connection_closed(&self) -> bool {
        matches!(self, Self::ConnectionClosed)
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quic(msg) => write!(f, "QUIC error: {msg}"),
            // トランスポート種別に依存しない失敗のため `QUIC:` を付けない (メッセージは生成側で組み立てる)
            Self::InvalidAuthority(msg) | Self::ResolutionFailed(msg) => write!(f, "{msg}"),
            Self::Transport(e) => write!(f, "transport error: {e}"),
            Self::Http3(e) => write!(f, "http3 error: {e}"),
            Self::Http2(e) => write!(f, "http2 error: {e}"),
            Self::WtH2(e) => write!(f, "webtransport over http2 error: {e}"),
            Self::Qmux(e) => write!(f, "QMux error: {e}"),
            Self::ConnectionClosed => write!(f, "connection closed"),
            Self::PeerSessionClosed { error_code } => {
                write!(f, "session closed by peer (error code {error_code:#x})")
            }
            Self::StreamReset { error_code } => {
                write!(f, "stream reset by peer (error code {error_code:#x})")
            }
            Self::Moqt(e) => write!(f, "MOQT message error: {e}"),
            Self::ConnectFailed { status } => match status {
                Some(s) => write!(f, "CONNECT failed with status {s}"),
                None => write!(f, "CONNECT failed with no :status header"),
            },
            Self::ProtocolNegotiationFailed { error_code } => write!(
                f,
                "application protocol negotiation failed (error code {error_code:#010x})"
            ),
            Self::StreamClosed => write!(f, "stream closed"),
            Self::InvalidState(msg) => write!(f, "invalid state: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported: {msg}"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// アプリケーションのエラー型へ写すためのトランスポートエラーの分類
///
/// publisher / subscriber の example が同じ表示方針で [`TransportError`] を写せるよう、
/// トランスポート層で分類と本文を確定させる。`QUIC:` / `WebTransport:` の接頭辞は
/// アプリケーションの `Error` 側が付ける。
#[derive(Debug)]
pub enum TransportErrorKind {
    /// QUIC 接続 / ストリームのエラー (`QUIC:` を付ける)
    Quic(String),
    /// WebTransport のエラー (`WebTransport:` を付ける)
    WebTransport(String),
    /// トランスポートがセッション終了を検知した
    ConnectionClosed,
    /// peer がこのストリームの送信方向を終端した (STOP_SENDING)
    StreamReset {
        /// peer が載せた wire のエラーコード
        error_code: u64,
    },
    /// MOQT メッセージの encode / decode 失敗
    Moqt(shiguredo_moqt::error::MessageError),
    /// その他のエラー
    Other(String),
}

impl From<TransportError> for TransportErrorKind {
    fn from(e: TransportError) -> Self {
        // トランスポート種別に依存しない失敗 (Internal / InvalidAuthority /
        // ResolutionFailed / Transport / Unsupported) は Other にして `QUIC:` や
        // `WebTransport:` を付けない。セッション終了とストリーム終端は専用 variant に分け、
        // WebTransport 系は表示を保ったまま明示 match する。catch-all を置かないことで、
        // TransportError に variant が増えたときにコンパイルエラーになる。
        match e {
            TransportError::Quic(msg) => Self::Quic(msg),
            // 統合した MoqtClient 由来の内部エラーは従来の Other 表示に合わせる
            TransportError::Internal(msg) => Self::Other(msg),
            // catch-all に落とすと WebTransport variant になり `WebTransport:` が付くため明示する
            TransportError::InvalidAuthority(msg) | TransportError::ResolutionFailed(msg) => {
                Self::Other(msg)
            }
            // セッション終了は表示文字列ではなく variant で判定できるように専用にする
            TransportError::ConnectionClosed | TransportError::PeerSessionClosed { .. } => {
                Self::ConnectionClosed
            }
            // peer の STOP_SENDING によるストリーム終端も、セッション終了と区別して
            // 判定できるように専用にする (pipeline は致命エラーにしない)
            TransportError::StreamReset { error_code } => Self::StreamReset { error_code },
            // encode / decode 失敗は main ループが終了コード (PROTOCOL_VIOLATION など) を
            // 決めるため MessageError の variant を保って伝える
            TransportError::Moqt(e) => Self::Moqt(e),
            // QMux 経路のエラーは WebTransport と区別して表示する
            TransportError::Qmux(e) => Self::Other(format!("QMux: {e}")),
            // 下位トランスポートと未実装操作は特定のトランスポートに紐づかないため Other
            TransportError::Transport(e) => Self::Other(e.to_string()),
            TransportError::Unsupported(msg) => Self::Other(msg),
            // WebTransport 系は表示を変えずに明示する
            TransportError::Http3(e) => Self::WebTransport(format!("http3 error: {e}")),
            TransportError::Http2(e) => Self::WebTransport(format!("http2 error: {e}")),
            TransportError::WtH2(e) => {
                Self::WebTransport(format!("webtransport over http2 error: {e}"))
            }
            TransportError::ConnectFailed { status } => Self::WebTransport(match status {
                Some(status) => format!("CONNECT failed with status {status}"),
                None => "CONNECT failed with no :status header".to_string(),
            }),
            TransportError::ProtocolNegotiationFailed { error_code } => Self::WebTransport(
                format!("application protocol negotiation failed (error code {error_code:#010x})"),
            ),
            TransportError::StreamClosed => Self::WebTransport("stream closed".to_string()),
            TransportError::InvalidState(msg) => {
                Self::WebTransport(format!("invalid state: {msg}"))
            }
        }
    }
}

impl std::fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quic(msg) => write!(f, "QUIC: {msg}"),
            Self::WebTransport(msg) => write!(f, "WebTransport: {msg}"),
            Self::ConnectionClosed => write!(f, "session closed"),
            Self::StreamReset { error_code } => {
                write!(f, "stream reset by peer (error code {error_code:#x})")
            }
            Self::Moqt(e) => write!(f, "MOQT: {e}"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for TransportErrorKind {}

impl TransportErrorKind {
    /// トランスポートがセッション終了を検知したか
    ///
    /// [`TransportError::ConnectionClosed`] と [`TransportError::PeerSessionClosed`] のどちらも
    /// [`Self::ConnectionClosed`] に写るため、peer 起点のセッション終了もここで真になる。
    /// 表示文字列ではなく variant で判定するために使う。
    pub fn is_session_end(&self) -> bool {
        matches!(self, Self::ConnectionClosed)
    }

    /// peer がこのストリームの送信方向を終端した (STOP_SENDING) か
    ///
    /// 該当ストリームだけの終端でありセッションは継続するため、pipeline は致命エラーに
    /// しない (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    /// 表示文字列ではなく variant で判定するために使う。
    pub fn is_peer_stream_reset(&self) -> bool {
        matches!(self, Self::StreamReset { .. })
    }
}

impl From<shiguredo_http3::Error> for TransportError {
    fn from(e: shiguredo_http3::Error) -> Self {
        Self::Http3(e)
    }
}

impl From<shiguredo_http2::Error> for TransportError {
    fn from(e: shiguredo_http2::Error) -> Self {
        Self::Http2(e)
    }
}

impl From<shiguredo_http2::webtransport::WtError> for TransportError {
    fn from(e: shiguredo_http2::webtransport::WtError) -> Self {
        Self::WtH2(e)
    }
}

impl From<shiguredo_tokio_qmux::Error> for TransportError {
    fn from(e: shiguredo_tokio_qmux::Error) -> Self {
        Self::from_qmux(e)
    }
}

impl From<shiguredo_moqt::error::MessageError> for TransportError {
    fn from(e: shiguredo_moqt::error::MessageError) -> Self {
        // encode / decode の失敗はアプリが終了コード (PROTOCOL_VIOLATION など) を決めるため
        // variant を保つ
        Self::Moqt(e)
    }
}

impl From<shiguredo_moqt::session::types::SessionError> for TransportError {
    fn from(e: shiguredo_moqt::session::types::SessionError) -> Self {
        Self::Internal(e.to_string())
    }
}

/// 応答を待たない PUBLISH 送信のエラー
///
/// `Session::send_publish` の失敗と、その後の `drain_events` の失敗を区別する。
/// 特に `SendRequestError::LocalFilterMismatch` は PUBLISH を送出していないローカル拒否で
/// あり、呼び出し側が PUBLISH_SKIPPED と区別できる必要がある。
#[derive(Debug)]
pub enum SendPublishTrackError {
    /// `Session::send_publish` が PUBLISH を送出せずに返した失敗
    SendRequest(shiguredo_moqt::session::types::SendRequestError),
    /// `Session::send_publish` 後の `drain_events` で起きた transport 層の失敗
    ///
    /// 先行イベントの処理で失敗した場合、PUBLISH の送出が完了しているとは限らない。
    Transport(TransportError),
}

impl std::fmt::Display for SendPublishTrackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SendRequest(e) => write!(f, "send_publish: {e}"),
            Self::Transport(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SendPublishTrackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SendRequest(e) => Some(e),
            Self::Transport(e) => Some(e),
        }
    }
}

/// transport 層の処理結果
pub type Result<T> = std::result::Result<T, TransportError>;

#[cfg(test)]
mod tests {
    use super::*;
    use shiguredo_moqt::error::{SESSION_FIELD_LENGTH_EXCEEDED, SESSION_MALFORMED_KEY_VALUE};

    /// `MessageError` は variant を保って伝わる
    ///
    /// decode / encode 失敗の終了コードはアプリが決めるため、`Internal` に畳むと
    /// 判別できなくなる。
    #[test]
    fn message_error_keeps_variant() {
        let err = TransportError::from(shiguredo_moqt::error::MessageError::ProtocolViolation(
            "out of scope parameter",
        ));
        assert!(
            matches!(err, TransportError::Moqt(_)),
            "Moqt に振り分けられること: {err}"
        );
        assert_eq!(
            err.to_string(),
            "MOQT message error: protocol violation: out of scope parameter"
        );
    }

    /// Track Properties の宣言長超過が decode で MALFORMED_KEY_VALUE になり、
    /// session_error_code がセッション終了コード 0x6 に写すこと
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の MUST を、
    /// wire の decode からセッション終了コードへの写像まで通しで固定する。
    #[test]
    fn track_property_length_error_maps_to_malformed_key_value() {
        use shiguredo_moqt::message::ControlMessage;
        // SUBSCRIBE_OK (0x04), Length = 7 (vi64), Track Alias = 0, Parameters: count=0,
        // Track Properties: delta=0x0B (既知の奇数型 IMMUTABLE_PROPERTIES) /
        // Length=10 / 実体 3 バイト
        let wire = [0x04, 0x07, 0x00, 0x00, 0x0B, 0x0A, 0x01, 0x02, 0x03];
        let err = ControlMessage::decode(&wire)
            .expect_err("Track Properties の宣言長超過は decode に失敗すること");
        assert_eq!(
            session_error_code(&err),
            SESSION_MALFORMED_KEY_VALUE,
            "書式違反は MALFORMED_KEY_VALUE (0x6) であること"
        );
    }

    /// encode / decode 失敗が原因を失わずセッション終了コードへ写ること
    ///
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の分類を
    /// variant ごとに固定する。制御メッセージの解析失敗とフレーミング違反が同じ
    /// PROTOCOL_VIOLATION に畳まれないことを確認する。
    #[test]
    fn session_error_code_maps_message_failures() {
        use shiguredo_moqt::error::{
            SESSION_DELTA_ENCODING_OVERFLOW, SESSION_INVALID_FIELD, SESSION_INVALID_OBJECT_STATUS,
            SESSION_INVALID_PARAMETER, SESSION_INVALID_STREAM_HEADER,
            SESSION_INVALID_TRACK_NAMESPACE, SESSION_MALFORMED_AUTH_TOKEN,
            SESSION_MALFORMED_MESSAGE, SESSION_MALFORMED_OBJECT, SESSION_PROTOCOL_VIOLATION,
            SESSION_ROLE_VIOLATION, SESSION_UNEXPECTED_MESSAGE,
        };
        let cases: &[(MessageError, u64, &str)] = &[
            (
                MessageError::MalformedKeyValue("test kvp"),
                SESSION_MALFORMED_KEY_VALUE,
                "KVP の直列化不整合は MALFORMED_KEY_VALUE (0x6)",
            ),
            (
                MessageError::MalformedAuthToken("test malformed token"),
                SESSION_MALFORMED_AUTH_TOKEN,
                "不正トークンは MALFORMED_AUTH_TOKEN (0x16)",
            ),
            (
                MessageError::FieldLengthExceeded("test field length exceeded"),
                SESSION_FIELD_LENGTH_EXCEEDED,
                "上限超過は FIELD_LENGTH_EXCEEDED (0x401)",
            ),
            (
                MessageError::PayloadTooLong,
                SESSION_FIELD_LENGTH_EXCEEDED,
                "KVP 値長の上限超過も FIELD_LENGTH_EXCEEDED (0x401)",
            ),
            (
                MessageError::ReasonPhraseTooLong,
                SESSION_FIELD_LENGTH_EXCEEDED,
                "Reason Phrase の長さ超過も FIELD_LENGTH_EXCEEDED (0x401)",
            ),
            (
                MessageError::MalformedMessage("test malformed message"),
                SESSION_MALFORMED_MESSAGE,
                "本文長の不一致は MALFORMED_MESSAGE (0x300)",
            ),
            (
                MessageError::UnexpectedEof,
                SESSION_MALFORMED_MESSAGE,
                "制御メッセージの途中終端は MALFORMED_MESSAGE (0x300)",
            ),
            (
                MessageError::InvalidField("test invalid field"),
                SESSION_INVALID_FIELD,
                "フィールド値の範囲外は INVALID_FIELD (0x301)",
            ),
            (
                MessageError::InvalidTrackNamespace("test namespace"),
                SESSION_INVALID_TRACK_NAMESPACE,
                "Track Namespace の構造違反は INVALID_TRACK_NAMESPACE (0x302)",
            ),
            (
                MessageError::InvalidMessageType(0x3F),
                SESSION_UNEXPECTED_MESSAGE,
                "未知のメッセージ型は UNEXPECTED_MESSAGE (0x303)",
            ),
            (
                MessageError::RoleViolation("test role"),
                SESSION_ROLE_VIOLATION,
                "role 違反は ROLE_VIOLATION (0x304)",
            ),
            (
                MessageError::InvalidParameter,
                SESSION_INVALID_PARAMETER,
                "Message Parameter の違反は INVALID_PARAMETER (0x305)",
            ),
            (
                MessageError::InvalidStreamHeader("test header"),
                SESSION_INVALID_STREAM_HEADER,
                "ストリームヘッダの不正は INVALID_STREAM_HEADER (0x200)",
            ),
            (
                MessageError::MalformedObject("test object"),
                SESSION_MALFORMED_OBJECT,
                "Object の復号失敗は MALFORMED_OBJECT (0x201)",
            ),
            (
                MessageError::InvalidObjectStatus("test status"),
                SESSION_INVALID_OBJECT_STATUS,
                "Object Status の不正は INVALID_OBJECT_STATUS (0x202)",
            ),
            (
                MessageError::DeltaEncodingOverflow("test delta"),
                SESSION_DELTA_ENCODING_OVERFLOW,
                "デルタ溢出は DELTA_ENCODING_OVERFLOW (0x400)",
            ),
            (
                MessageError::ProtocolViolation("test violation"),
                SESSION_PROTOCOL_VIOLATION,
                "汎用のプロトコル違反は PROTOCOL_VIOLATION (0x3)",
            ),
        ];
        for (error, expected, message) in cases {
            assert_eq!(
                session_error_code(error),
                *expected,
                "メッセージ {message}: {error:?}"
            );
        }
    }

    /// トランスポート種別に依存しない失敗は `Other` になり `QUIC:` が付かない
    #[test]
    fn transport_error_kind_omits_quic_prefix() {
        let cases = [
            TransportError::InvalidAuthority(
                "invalid server address ':4443': empty host".to_string(),
            ),
            TransportError::ResolutionFailed(
                "failed to resolve 'relay.invalid': no address".to_string(),
            ),
        ];
        for case in cases {
            let kind = TransportErrorKind::from(case);
            assert!(
                matches!(kind, TransportErrorKind::Other(_)),
                "Other に振り分けられること: {kind}"
            );
            assert!(
                !kind.to_string().contains("QUIC"),
                "QUIC を付けないこと: {kind}"
            );
        }
    }

    /// QUIC 由来のエラーは `Quic` になり `QUIC:` を付ける
    #[test]
    fn transport_error_kind_keeps_quic_prefix() {
        let kind = TransportErrorKind::from(TransportError::Quic("connection failed".to_string()));
        assert!(
            matches!(kind, TransportErrorKind::Quic(_)),
            "Quic に振り分けられること: {kind}"
        );
        assert_eq!(kind.to_string(), "QUIC: connection failed");
    }

    /// セッション終了は専用の `ConnectionClosed` になり `WebTransport:` を付けない
    #[test]
    fn transport_error_kind_uses_connection_closed() {
        let kind = TransportErrorKind::from(TransportError::ConnectionClosed);
        assert!(
            matches!(kind, TransportErrorKind::ConnectionClosed),
            "ConnectionClosed に振り分けられること: {kind}"
        );
        assert_eq!(kind.to_string(), "session closed");
    }

    /// peer のストリーム終端は専用の `StreamReset` になりセッション終了と区別できる
    ///
    /// 該当ストリームだけの終端でありセッションは継続するため、pipeline が
    /// `ConnectionClosed` と同じ扱いをしないよう variant で判定できる必要がある。
    #[test]
    fn transport_error_kind_uses_stream_reset() {
        let kind = TransportErrorKind::from(TransportError::StreamReset { error_code: 0x1 });
        assert!(
            matches!(kind, TransportErrorKind::StreamReset { error_code } if error_code == 0x1),
            "StreamReset に振り分けられること: {kind}"
        );
        assert_eq!(
            kind.to_string(),
            "stream reset by peer (error code 0x1)",
            "wire のコードが表示に残ること"
        );
    }

    /// encode / decode 失敗は `Moqt` になり、main ループが終了コードを決められる
    #[test]
    fn transport_error_kind_keeps_message_error() {
        let kind = TransportErrorKind::from(TransportError::Moqt(
            shiguredo_moqt::error::MessageError::ProtocolViolation("out of scope parameter"),
        ));
        assert!(
            matches!(kind, TransportErrorKind::Moqt(_)),
            "Moqt に振り分けられること: {kind}"
        );
        assert_eq!(
            kind.to_string(),
            "MOQT: protocol violation: out of scope parameter"
        );
    }

    /// 下位トランスポートと未実装操作は `Other` になり `WebTransport:` を付けない
    #[test]
    fn transport_error_kind_uses_other_for_transport_and_unsupported() {
        let unsupported =
            TransportErrorKind::from(TransportError::Unsupported("not supported".to_string()));
        assert!(matches!(unsupported, TransportErrorKind::Other(_)));
        assert_eq!(unsupported.to_string(), "not supported");
        let transport = TransportErrorKind::from(TransportError::Transport(Box::new(
            std::io::Error::other("transport boom"),
        )));
        assert!(matches!(transport, TransportErrorKind::Other(_)));
        assert!(!transport.to_string().contains("WebTransport:"));
    }

    /// WebTransport 系の variant は `WebTransport:` を付けたままにする
    #[test]
    fn transport_error_kind_keeps_webtransport_prefix() {
        let cases = [
            TransportError::ConnectFailed { status: Some(404) },
            TransportError::ProtocolNegotiationFailed { error_code: 1 },
            TransportError::StreamClosed,
            TransportError::InvalidState("bad state".to_string()),
        ];
        for case in cases {
            let kind = TransportErrorKind::from(case);
            assert!(
                matches!(kind, TransportErrorKind::WebTransport(_)),
                "WebTransport に振り分けられること: {kind}"
            );
            assert!(
                kind.to_string().starts_with("WebTransport: "),
                "エラー: {kind}"
            );
        }
    }

    /// `TransportError` の接続クローズだけをセッション終了として扱う
    ///
    /// MoqtClient の後始末 API は `Error` ではなく `TransportError` を返すため、送信 API の
    /// 接続クローズ (`ConnectionClosed`) だけを真とする。接続クローズ以外は異常として warn で
    /// 出す。peer 起点のセッション終了 (`PeerSessionClosed`) は受信 API が返すものであり、
    /// 送信 API の接続クローズとは区別する。
    #[test]
    fn transport_error_is_connection_closed_only_matches_connection_closed() {
        assert!(
            TransportError::ConnectionClosed.is_connection_closed(),
            "接続クローズはセッション終了として扱うこと"
        );

        for error in [
            TransportError::StreamClosed,
            TransportError::Quic("connection failed".to_string()),
            TransportError::ConnectFailed { status: Some(404) },
            TransportError::ProtocolNegotiationFailed {
                error_code: shiguredo_http3::webtransport::ErrorCode::AlpnError as u64,
            },
            TransportError::InvalidState("invalid state".to_string()),
            TransportError::Internal("internal".to_string()),
            TransportError::PeerSessionClosed { error_code: 0x1 },
        ] {
            assert!(
                !error.is_connection_closed(),
                "接続クローズ以外はセッション終了として扱わないこと: {error}"
            );
        }
    }

    /// `TransportErrorKind` のセッション終了判定は `ConnectionClosed` だけを真とする
    ///
    /// `From<TransportError> for TransportErrorKind` は `TransportError::ConnectionClosed` と
    /// `TransportError::PeerSessionClosed` のどちらも `TransportErrorKind::ConnectionClosed` に
    /// 写すため、peer 起点のセッション終了も同じ判定になる。
    #[test]
    fn transport_error_kind_is_session_end_only_matches_connection_closed() {
        for case in [
            TransportError::ConnectionClosed,
            TransportError::PeerSessionClosed {
                error_code: shiguredo_moqt::error::SESSION_CONTROL_MESSAGE_TIMEOUT,
            },
        ] {
            let kind = TransportErrorKind::from(case);
            assert!(
                kind.is_session_end(),
                "セッション終了として扱うこと: {kind}"
            );
        }

        for case in [
            TransportError::StreamClosed,
            TransportError::Quic("connection failed".to_string()),
            TransportError::ConnectFailed { status: Some(404) },
            // プロトコル交渉の失敗は通信の前提が揃わなかった異常終了であり、セッション終了ではない
            TransportError::ProtocolNegotiationFailed {
                error_code: shiguredo_http3::webtransport::ErrorCode::AlpnError as u64,
            },
            TransportError::StreamReset { error_code: 0x1 },
            TransportError::Moqt(MessageError::UnexpectedEof),
            TransportError::InvalidState("invalid state".to_string()),
            TransportError::Internal("internal".to_string()),
        ] {
            let kind = TransportErrorKind::from(case);
            assert!(
                !kind.is_session_end(),
                "セッション終了以外は扱わないこと: {kind}"
            );
        }
    }

    /// `TransportErrorKind` の peer ストリーム終端判定は `StreamReset` だけを真とする
    ///
    /// 該当ストリームだけの終端でありセッションは継続するため、pipeline は致命エラーに
    /// しない。セッション終了 (`ConnectionClosed`) は別扱いのままであることも固定する。
    #[test]
    fn transport_error_kind_is_peer_stream_reset_only_matches_stream_reset() {
        let reset = TransportErrorKind::from(TransportError::StreamReset { error_code: 0x1 });
        assert!(
            reset.is_peer_stream_reset(),
            "peer のストリーム終端は真とすること: {reset}"
        );

        for kind in [
            TransportErrorKind::from(TransportError::ConnectionClosed),
            TransportErrorKind::from(TransportError::PeerSessionClosed { error_code: 0x1 }),
            TransportErrorKind::from(TransportError::Quic("connection failed".to_string())),
            TransportErrorKind::from(TransportError::StreamClosed),
            TransportErrorKind::from(TransportError::Moqt(MessageError::UnexpectedEof)),
            TransportErrorKind::Other("other".to_string()),
        ] {
            assert!(
                !kind.is_peer_stream_reset(),
                "ストリーム終端以外は偽とすること: {kind}"
            );
        }
    }
}
