//! エラー分類とログ出力

use super::*;

/// macOS 以外で H.264 / H.265 のエンコーダを指定したときのエラーを作る
#[cfg(not(target_os = "macos"))]
pub(super) fn unsupported_macos_encoder(codec: &str) -> Error {
    Error::Other(format!(
        "{codec} encoder is only available on macOS; rebuild on macOS or specify --video-codec av1"
    ))
}

/// transport がセッション終了 (WebTransport の CONNECT stream の close / WT_CLOSE_SESSION) や
/// 接続クローズを検知したことを表すエラーか
///
/// セッション終了は異常ではなく期待される終了である。data plane の送信経路
/// (`SubgroupWriter::new` / `SubgroupWriter::write_object` / `DatagramWriter::write_object`
/// など) はセッション終了後に `TransportError::ConnectionClosed` を返すため、`?` で `run` まで
/// 通すと `Fatal: session closed` で異常終了し、終了時の後始末 (`PUBLISH_DONE` /
/// `close(0, "")`) に到達しない。WebTransport で §6 が求めるのは `close(0, "")` が送る
/// CONNECT stream の FIN であり、終了検知後の GOAWAY は失敗しうる (warn ログになる)。
///
/// `From<TransportError> for Error` が `TransportErrorKind::ConnectionClosed` を
/// [`Error::Transport`] に包むため、[`tokio_moq::error::TransportErrorKind::is_session_end`] で
/// variant だけで判定できる (表示文字列には依存しない)。
pub(super) fn is_transport_session_end(error: &Error) -> bool {
    matches!(error, Error::Transport(kind) if kind.is_session_end())
}

/// transport エラーが peer によるストリーム終端 (送信方向への STOP_SENDING) を表すかどうか
///
/// peer の STOP_SENDING を受信したストリームの送信 API は失敗し、I/O 層はそれを
/// [`tokio_moq::error::TransportErrorKind::StreamReset`] に写す (QUIC 直接接続は
/// `tobi-quic` の `StreamError::Stopped`、QMux は `Error::Stopped`)。これは該当ストリーム
/// だけの終端でありセッションは継続するため (draft-ietf-moq-transport-23 §6.4.2.3
/// (Request Cancellation and Rejection))、pipeline は致命エラーにしない。
///
/// WebTransport over HTTP/2 も driver が受領した `WT_STOP_SENDING` のエラーコードを
/// `StreamReset` として返すため本判定の対象になる (draft-ietf-webtrans-http2-16 §6.3)。
/// WebTransport over HTTP/3 の送信 API も同じ `StreamReset` を返す (コードは HTTP/3 の
/// code space のままで、MOQT のコードへ写すのは観測経路だけである)。
/// 本判定は variant のみを見るため、コードの空間に依存しない。
pub(super) fn is_peer_stream_reset(error: &Error) -> bool {
    matches!(error, Error::Transport(kind) if kind.is_peer_stream_reset())
}

/// 後始末での `finish` の失敗を `info!` で出すべきかどうか
///
/// 期待する失敗の範囲をループ内の分類と同じにする。セッション終了を観測していれば
/// (`session_ended`) どの失敗も期待される。観測していなくても transport によるセッション終了
/// (`TransportErrorKind::ConnectionClosed`) と peer による該当ストリームの cancel
/// (`TransportErrorKind::StreamReset`) は期待される失敗である。cancel は peer の
/// STOP_SENDING を観測した場合に限られるため `StreamReset` だけが対象になる
/// (draft-ietf-moq-transport-23 §6.4.2.3)。
/// ループ内は想定外のエラーを致命エラーにして `run` を終わらせるが、後始末はそれらを warn に
/// 落として続ける点が異なる。
///
/// peer の cancel でも、driver が台帳に peer のコードを持たないままストリームを閉じている
/// 場合の拒否は `TransportError::StreamClosed` になる。これは `Error::Transport` に
/// `TransportErrorKind::WebTransport` として文字列で畳まれるため、`session_ended` が偽の
/// ときは本判定では拾えず warn のままになる (peer の cancel ではないので期待される失敗に
/// 数えない)。
pub(super) fn cleanup_finish_is_expected(session_ended: bool, error: &Error) -> bool {
    session_ended || is_transport_session_end(error) || is_peer_stream_reset(error)
}

/// transport エラーがセッション終了 (接続クローズ) を表すかどうか
///
/// MoqtClient の後始末 API は `Error` ではなく `TransportError` を返す。
/// 接続クローズの判別は [`TransportError::is_connection_closed`] に委譲する。
pub(super) fn is_connection_closed(error: &TransportError) -> bool {
    error.is_connection_closed()
}

/// MOQT メッセージの encode / decode 失敗なら終了コード付きで閉じる
///
/// draft-ietf-moq-transport-23 §9 (Control Messages) と §9.19.1 (Parameter Scope) は
/// 不正なメッセージの受信を終了コード付きで閉じることを MUST で要求する。
/// decode 失敗は codec 層で完結するため Session はこの違反を観測できず、I/O 層である
/// main ループが終了コードを決める。encode 失敗はローカル要因だが、いずれにせよ致命的な
/// 経路のため同じ写像で閉じる。`Error::Transport(TransportErrorKind::Moqt(..))` 以外は
/// 何もしない (呼び出し側が `run` の戻り値として扱う)。
pub(super) async fn close_on_message_error(client: &mut MoqtClient, error: &Error) {
    let Error::Transport(TransportErrorKind::Moqt(e)) = error else {
        return;
    };
    let code = session_error_code(e);
    tracing::warn!("Closing session on MOQT message error: {code:#x} {e}");
    if let Err(close_err) = client.close(code, e.reason()).await {
        tracing::warn!("Failed to close session: {close_err}");
    }
}
