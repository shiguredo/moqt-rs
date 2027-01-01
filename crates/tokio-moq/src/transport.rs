//! トランスポート抽象化層
//!
//! QUIC / WebTransport over HTTP/3 / WebTransport over HTTP/2 / QMux を統一的に扱うための
//! 型を定義する。
//!
//! publisher (送信側) と subscriber (受信側) の双方が利用する union API を提供し、
//! 各バイナリは必要なメソッドだけを呼び出す。

use std::collections::VecDeque;
use std::sync::Arc;

use crate::quic::QuicError;
use bytes::Bytes;
use shiguredo_moqt::session::types::RequestStreamEnd;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::watch;

use crate::error::TransportError;
use crate::webtransport::{MoqtCloseCode, WtSessionState, moqt_close_code, wait_until_terminated};
use crate::webtransport_h2::{WtH2RecvStream, WtH2SendStream, WtH2Session};
// WebTransport over HTTP/3 のストリーム型 (全プラットフォームでコンパイルする)。
use crate::webtransport_h3::{WtRecvStream, WtSendStream, WtSession};

/// 受信ストリームから取り出した 1 要素
pub enum RecvChunk {
    /// 受信したデータ
    ///
    /// QUIC は tobi-quic の `receive_bytes` が返す `Bytes` をそのまま渡す。
    /// WebTransport は受信した `Vec` を実長へ寄せてから `Bytes` にする。
    Data(Bytes),
    /// peer によるストリームの終端
    End(RequestStreamEnd),
}

/// 受信した `Vec` を実長の `Bytes` にする
///
/// WebTransport (HTTP/3 / HTTP/2) の受信バッファは 64 KiB を確保して `truncate` するため、
/// `Vec` の容量が実長より大きいまま `Bytes::from` すると、小さい受信でも 64 KiB の
/// 割り当てが残る。余剰容量がある場合は `shrink_to_fit` で実長へ寄せ、縮まない場合だけ
/// 実長へ写す。
fn shrink_receive_vec(mut data: Vec<u8>) -> Vec<u8> {
    if data.capacity() != data.len() {
        data.shrink_to_fit();
    }
    data
}

fn bytes_from_receive_vec(data: Vec<u8>) -> Bytes {
    let data = shrink_receive_vec(data);
    if data.capacity() == data.len() {
        Bytes::from(data)
    } else {
        Bytes::copy_from_slice(&data)
    }
}

/// チャンク列を 1 つの `Vec<u8>` へ連結する
///
/// WebTransport over HTTP/2 と QMux は下位 API が単一のスライスを要求するため、
/// チャンク列を渡されたときに連結する。合計長は渡された `Bytes` の長さの和である。
fn concat_chunks(chunks: &[Bytes]) -> Vec<u8> {
    let len = chunks.iter().map(Bytes::len).sum();
    let mut data = Vec::with_capacity(len);
    for chunk in chunks {
        data.extend_from_slice(chunk);
    }
    data
}

/// peer が transport 層でセッションを終了したときに観測した終了コードと理由
///
/// WebTransport の `WT_CLOSE_SESSION` は application error code と UTF-8 の理由を運ぶ。
/// native QUIC は `CONNECTION_CLOSE` の application error code だけを取得でき、理由は
/// 取得できないため空文字列になる。理由は transport が取得できた場合だけ設定する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerSessionClose {
    /// peer が載せた application error code
    pub(crate) code: u64,
    /// peer が載せた理由 (取得できない transport では空文字列)
    pub(crate) reason: String,
}

/// 送信ストリーム
pub enum SendStream {
    /// QUIC 直接接続の送信ストリーム
    Quic(crate::quic::SendStream),
    /// WebTransport over HTTP/3 の送信ストリーム
    WtH3(WtSendStream),
    /// WebTransport over HTTP/2 の送信ストリーム
    WtH2(WtH2SendStream),
    /// QMux 経路 (draft-ietf-quic-qmux-02)
    Qmux(shiguredo_tokio_qmux::SendStream),
}

impl SendStream {
    /// データを送信する
    ///
    /// 所有 `Vec<u8>` を受け取る。QUIC と WebTransport over HTTP/3 は `Bytes::from` で
    /// 割り当てを引き継いで渡すため、transport の内部で payload を写さない。
    pub async fn send(&mut self, data: Vec<u8>) -> Result<(), TransportError> {
        match self {
            SendStream::Quic(s) => s.send_all_bytes(Bytes::from(data)).await.map_err(|e| {
                TransportError::from_send_error(e, |e| TransportError::Quic(format!("{e}")))
            }),
            SendStream::WtH3(s) => s.send(Bytes::from(data)).await,
            SendStream::WtH2(s) => s.send(&data[..]).await,
            SendStream::Qmux(s) => {
                // shiguredo_tokio_qmux の `write` は渡したデータをすべて受け付けるまで待つ
                // (フロー制御の調整はドライバが行う)。戻り値は常に `data.len()` になる
                s.write(&data)
                    .await
                    .map(|_| ())
                    .map_err(TransportError::from_qmux)
            }
        }
    }

    /// 所有 `Bytes` のチャンク列を送信する
    ///
    /// チャンクを連結せずに transport へ渡す。QUIC と WebTransport over HTTP/3 は
    /// チャンクの割り当てを共有したまま送信バッファへ渡す。WebTransport over HTTP/2 と
    /// QMux は下位 API が単一のスライスを要求するため、複数チャンクのときだけ連結する。
    pub async fn send_chunks(&mut self, chunks: &[Bytes]) -> Result<(), TransportError> {
        match self {
            SendStream::Quic(s) => s.send_all_bytes_vectored(chunks).await.map_err(|e| {
                TransportError::from_send_error(e, |e| TransportError::Quic(format!("{e}")))
            }),
            SendStream::WtH3(s) => s.send_chunks(chunks).await,
            SendStream::WtH2(s) => {
                let joined;
                let data: &[u8] = match chunks {
                    [only] => &only[..],
                    _ => {
                        joined = concat_chunks(chunks);
                        &joined
                    }
                };
                s.send(data).await
            }
            SendStream::Qmux(s) => {
                let joined;
                let data: &[u8] = match chunks {
                    [only] => &only[..],
                    _ => {
                        joined = concat_chunks(chunks);
                        &joined
                    }
                };
                // shiguredo_tokio_qmux の `write` は渡したデータをすべて受け付けるまで待つ
                // (フロー制御の調整はドライバが行う)。戻り値は常に `data.len()` になる
                s.write(data)
                    .await
                    .map(|_| ())
                    .map_err(TransportError::from_qmux)
            }
        }
    }

    /// ストリーム ID を返す
    pub fn stream_id(&self) -> u64 {
        match self {
            SendStream::Quic(s) => s.id(),
            SendStream::WtH3(s) => s.stream_id(),
            SendStream::WtH2(s) => s.stream_id(),
            SendStream::Qmux(s) => s.id().as_u64(),
        }
    }

    /// ストリームを終了する
    ///
    /// peer が cancel 済みのストリームでは I/O 層が拒否を返す (wt-h2 の driver の reply を待つ。
    /// [`TransportError::StreamReset`] / [`TransportError::StreamClosed`])。
    pub async fn finish(&mut self) -> Result<(), TransportError> {
        match self {
            SendStream::Quic(s) => s.finish().await.map_err(|e| {
                TransportError::from_send_error(e, |e| TransportError::Quic(format!("{e}")))
            }),
            SendStream::WtH3(s) => s.finish().await,
            SendStream::WtH2(s) => s.finish().await,
            SendStream::Qmux(s) => s.finish().await.map_err(TransportError::from_qmux),
        }
    }

    /// ストリームの送信方向を reset する
    ///
    /// Session の `ResetRequestStream` / `ResetDataStream` イベントに対応する。
    /// `reliable_size` が `Some(n)` の場合は `RESET_STREAM_AT` を使い、MOQT の data stream の
    /// 先頭 `n` バイトまでの配送を保証する。WebTransport over HTTP/3 だけが対応し、他の
    /// transport では [`TransportError::Unsupported`] を返す。`None` は従来の RESET_STREAM である。
    ///
    /// QUIC 経路はエラーコードを QUIC varint の上限 (`2^62 - 1`) まで送れる。WebTransport
    /// 経路は draft-ietf-webtrans-http3-17 §4.4 と draft-ietf-webtrans-http2-16 §6.2 / §6.3 が
    /// Application Error Code を 32 ビット (`0x00000000-0xffffffff`) に限るため、
    /// それを超える値は [`TransportError::Internal`] で拒否する。
    pub async fn reset(
        &mut self,
        error_code: u64,
        reliable_size: Option<u64>,
    ) -> Result<(), TransportError> {
        match self {
            SendStream::Quic(s) => {
                reject_reliable_size(reliable_size)?;
                s.reset(error_code).await.map_err(|e| {
                    TransportError::from_send_error(e, |e| TransportError::Quic(format!("{e}")))
                })
            }
            SendStream::WtH3(s) => s.reset(error_code, reliable_size).await,
            SendStream::WtH2(s) => s.reset(error_code, reliable_size).await,
            SendStream::Qmux(s) => {
                reject_reliable_size(reliable_size)?;
                s.reset(error_code).await.map_err(TransportError::from_qmux)
            }
        }
    }
}

/// Reliable Size 付き reset がこの transport で未対応であることを表すエラー
fn unsupported_reliable_size() -> TransportError {
    TransportError::Unsupported(
        "RESET_STREAM_AT is only supported by WebTransport over HTTP/3".to_string(),
    )
}

/// WebTransport over HTTP/3 以外で Reliable Size 付き reset を拒否する
fn reject_reliable_size(reliable_size: Option<u64>) -> Result<(), TransportError> {
    if reliable_size.is_some() {
        return Err(unsupported_reliable_size());
    }
    Ok(())
}

/// 受信ストリーム
pub enum RecvStream {
    /// QUIC 直接接続の受信ストリーム
    Quic(crate::quic::RecvStream),
    /// WebTransport over HTTP/3 の受信ストリーム
    WtH3(WtRecvStream),
    /// WebTransport over HTTP/2 の受信ストリーム
    WtH2(WtH2RecvStream),
    /// QMux (draft-ietf-quic-qmux-02)
    ///
    /// `shiguredo_tokio_qmux::RecvStream::read` は呼び出し側のバッファへ書くため、読み出しごとの
    /// 確保を避けてストリームごとに 1 本持つ (`RecvStream::new_qmux`)。
    Qmux {
        /// QMux の受信ストリーム
        stream: shiguredo_tokio_qmux::RecvStream,
        /// 読み出し用のバッファ (初回の読み出しまで確保しない)
        buf: Option<Box<[u8]>>,
    },
    /// 型判定で読み取ったバイト列を再供給する受信ストリーム
    ///
    /// SETUP 完了前に制御ストリームより先に到着したデータストリームを保持するときに使う。
    /// 先頭の stream type varint だけでなく、同じチャンクで読み取った後続バイトも `prefix` に
    /// 入れておき、利用側が改めて型とヘッダを読めるようにする。
    Prefetched {
        /// 型判定で読み取ったバイト列
        prefix: Vec<u8>,
        /// `prefix` の何バイト目まで再生したか
        offset: usize,
        /// 本来の受信ストリーム
        stream: Box<RecvStream>,
    },
}

impl RecvStream {
    /// QUIC の受信ストリームを作る
    pub(crate) fn new_quic(stream: crate::quic::RecvStream) -> Self {
        Self::Quic(stream)
    }

    /// QMux の受信ストリームを作る
    ///
    /// 読み出し用のバッファは初回の読み出しで確保する。受理したまま読まれないストリームが
    /// 積まれても、ストリームごとの 64 KiB を先行確保しないためである。
    pub(crate) fn new_qmux(stream: shiguredo_tokio_qmux::RecvStream) -> Self {
        Self::Qmux { stream, buf: None }
    }

    /// 型判定で読み取ったバイト列を保持する受信ストリームを作る
    pub(crate) fn new_prefetched(prefix: Vec<u8>, stream: RecvStream) -> Self {
        Self::Prefetched {
            prefix,
            offset: 0,
            stream: Box::new(stream),
        }
    }

    /// データまたは終端を受信する
    pub async fn receive_chunk(&mut self) -> Result<RecvChunk, TransportError> {
        match self {
            RecvStream::Quic(stream) => match stream.receive().await {
                Ok(Some(data)) => Ok(RecvChunk::Data(data)),
                Ok(None) => Ok(RecvChunk::End(RequestStreamEnd::Fin)),
                Err(QuicError::Reset {
                    error_code,
                    reliable_size,
                }) => {
                    // QUIC 経路は QUIC のコード空間であり常にコードがあるため Some にする。
                    // `RESET_STREAM_AT` を受信した場合は Reliable Size が載る
                    Ok(RecvChunk::End(RequestStreamEnd::Reset {
                        error_code: Some(error_code),
                        reliable_size,
                    }))
                }
                // QUIC のコード空間の情報 (peer の application error など) を失わないよう、
                // 文字列へ畳まずに共通の写像を通す
                Err(e) => Err(TransportError::from(e)),
            },
            RecvStream::WtH3(s) => match s.recv_chunk().await? {
                crate::webtransport_h3::RecvChunk::Data(data) => Ok(RecvChunk::Data(data)),
                crate::webtransport_h3::RecvChunk::End(end) => Ok(RecvChunk::End(end)),
            },
            RecvStream::WtH2(s) => match s.recv_chunk().await? {
                crate::webtransport_h2::RecvChunk::Data(data) => {
                    Ok(RecvChunk::Data(bytes_from_receive_vec(data)))
                }
                crate::webtransport_h2::RecvChunk::End(end) => Ok(RecvChunk::End(end)),
            },
            // `shiguredo_tokio_qmux::RecvStream::read` は await 点の前で内部状態を変えないため
            // cancel safe である (qmux-rs の doc には明記されていないが、呼び出し側が
            // 破棄しても読み出し済みのバイトは失われない)。moq-sub は `select!` で
            // この future を破棄しうる
            RecvStream::Qmux { stream, buf } => {
                let buf = buf.get_or_insert_with(|| {
                    vec![0u8; crate::qmux::READ_BUFFER_SIZE].into_boxed_slice()
                });
                match stream.read(buf).await {
                    Ok(Some(len)) => Ok(RecvChunk::Data(Bytes::copy_from_slice(&buf[..len]))),
                    Ok(None) => Ok(RecvChunk::End(RequestStreamEnd::Fin)),
                    // QMux は RESET_STREAM_AT 拡張を実装しないため reliable_size は常に None
                    Err(shiguredo_tokio_qmux::Error::Reset(error_code)) => {
                        Ok(RecvChunk::End(RequestStreamEnd::Reset {
                            error_code: Some(error_code),
                            reliable_size: None,
                        }))
                    }
                    Err(e) => Err(TransportError::from_qmux(e)),
                }
            }
            RecvStream::Prefetched {
                prefix,
                offset,
                stream,
            } => {
                if *offset < prefix.len() {
                    let data = Bytes::copy_from_slice(&prefix[*offset..]);
                    *offset = prefix.len();
                    Ok(RecvChunk::Data(data))
                } else {
                    Box::pin(stream.receive_chunk()).await
                }
            }
        }
    }

    /// 受信方向へ STOP_SENDING を送出する
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): 受信方向の
    /// cancel は STOP_SENDING で行う。error code は §12.5 (Stream Reset Error Codes) から選ぶ。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    ///
    /// QUIC 経路はエラーコードを QUIC varint の上限 (`2^62 - 1`) まで送れる。WebTransport
    /// 経路は draft-ietf-webtrans-http3-17 §4.4 と draft-ietf-webtrans-http2-16 §6.2 / §6.3 が
    /// Application Error Code を 32 ビット (`0x00000000-0xffffffff`) に限るため、
    /// それを超える値は [`TransportError::Internal`] で拒否する。
    pub async fn stop_sending(&mut self, error_code: u64) -> Result<(), TransportError> {
        match self {
            RecvStream::Quic(stream) => stream
                .stop_sending(error_code)
                .await
                .map_err(|e| TransportError::Quic(format!("{e}"))),
            RecvStream::WtH3(s) => s.stop_sending(error_code).await,
            RecvStream::WtH2(s) => s.stop_sending(error_code),
            RecvStream::Qmux { stream, .. } => stream
                .stop_sending(error_code)
                .await
                .map_err(TransportError::from_qmux),
            RecvStream::Prefetched { stream, .. } => {
                Box::pin(stream.stop_sending(error_code)).await
            }
        }
    }

    /// ストリーム ID を返す
    pub fn stream_id(&self) -> u64 {
        match self {
            RecvStream::Quic(stream) => stream.id(),
            RecvStream::WtH3(s) => s.stream_id(),
            RecvStream::WtH2(s) => s.stream_id(),
            RecvStream::Qmux { stream, .. } => stream.id().as_u64(),
            RecvStream::Prefetched { stream, .. } => stream.stream_id(),
        }
    }
}

/// STOP_SENDING のエラーコード変換に使う transport 種別
///
/// wire のエラーコードの code space は transport ごとに異なるため、変換則を型で分ける。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopSendingTransport {
    /// QUIC 直接接続 (`moqt://`)。QUIC の code space を共有する
    Quic,
    /// WebTransport over HTTP/3。HTTP/3 の code space を共有する
    WtH3,
    /// WebTransport over HTTP/2。capsule がアプリケーションエラーコードを直接運ぶため
    /// remap しない (draft-ietf-webtrans-http2-16 §6.3)
    WtH2,
    /// QMux。QUIC version 1 のフレームをそのまま多重化するため QUIC の code space を
    /// 共有し、remap しない (draft-ietf-quic-qmux-02 Section 4)
    Qmux,
}

/// peer から受信した STOP_SENDING の wire コードを MOQT のコードへ写す
///
/// QUIC 直接接続は QUIC の code space を共有するため remap しない。
/// QMux は QUIC version 1 のフレーム (STOP_SENDING / RESET_STREAM) をそのまま多重化するため
/// remap しない (draft-ietf-quic-qmux-02 Section 4)。
/// WebTransport over HTTP/2 は capsule がアプリケーションエラーコードをそのまま運ぶため
/// remap しない (draft-ietf-webtrans-http2-16 §6.3)。
/// WebTransport over HTTP/3 は HTTP/3 の code space を共有するため §4.4 の remap を行い、
/// remap できない値は「アプリケーションエラーコード無し」を表す `None` にする
/// (draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams))。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(crate) fn remap_stop_sending_error_code(
    transport: StopSendingTransport,
    wire_code: u64,
) -> Option<u64> {
    match transport {
        StopSendingTransport::Quic | StopSendingTransport::WtH2 | StopSendingTransport::Qmux => {
            Some(wire_code)
        }
        StopSendingTransport::WtH3 => crate::webtransport_h3::wt_stop_sending_error_code(wire_code),
    }
}

/// 送信ストリームを開くためのハンドル (Clone 可能)
///
/// 将来の FETCH 等でデータストリームを開く際にも使用する。
///
/// WebTransport では session を `Arc<Mutex<...>>` で共有する。`StreamHandle` は
/// 複数の非同期タスクから clone され、各操作は送信ストリームの open と 1 回の
/// send のように await をまたいでも短時間で終わるため、チャネルで単一所有者へ
/// 依頼する構成より `Mutex` の方が構成を単純にできる。
///
/// 一方、受信ループ (peer 起動ストリームの accept) は次の 1 件が届くまで待ち続ける。
/// その待機をロック内で行うと `open_send_stream` / `send_datagram` / `close` が
/// 待たされるため、受信側は receiver を acceptor が持ち、ロック外で待つ
/// (`WtSession::take_uni_receiver` / `WtH2Session::take_uni_receiver`)。
#[derive(Clone)]
pub enum StreamHandle {
    /// QUIC 直接接続の接続ハンドル
    ///
    /// いずれの経路のハンドルも Clone 可能であり、複数タスクから同じ接続を
    /// 操作できる。
    Quic(crate::quic::Connection),
    /// WebTransport over HTTP/3 の接続ハンドル
    WtH3(Arc<Mutex<WtSession>>),
    /// WebTransport over HTTP/2 の接続ハンドル
    WtH2(Arc<Mutex<WtH2Session>>),
    /// QMux (draft-ietf-quic-qmux-02)
    ///
    /// `shiguredo_tokio_qmux::Connection` は Clone できないが、接続を必要とするメソッドはすべて
    /// `&self` を取るため `Arc` で共有できる。accept の待機は接続を共有した別タスクが行い、
    /// 結果を receiver へ流す (`StreamAcceptor::Qmux` / `BidiStreamAcceptor::Qmux`)。
    Qmux(Arc<crate::qmux::QmuxHandle>),
}

impl StreamHandle {
    /// 新しい送信ストリームを開く
    pub async fn open_send_stream(&self) -> Result<SendStream, TransportError> {
        match self {
            StreamHandle::Quic(handle) => {
                // いずれの経路も、ピアが許可した枠が空くまで待つ
                let stream = handle
                    .open_send_stream_wait()
                    .await
                    .map_err(|e| TransportError::Quic(format!("{e}")))?;
                Ok(SendStream::Quic(stream))
            }
            StreamHandle::WtH3(session) => {
                let mut session = session.lock().await;
                let stream = session.open_uni_stream().await?;
                Ok(SendStream::WtH3(stream))
            }
            StreamHandle::WtH2(session) => {
                let mut session = session.lock().await;
                let stream = session.open_uni_stream().await?;
                Ok(SendStream::WtH2(stream))
            }
            StreamHandle::Qmux(handle) => {
                let stream = handle
                    .connection()
                    .open_unidirectional()
                    .await
                    .map_err(TransportError::from_qmux)?;
                Ok(SendStream::Qmux(stream))
            }
        }
    }

    /// peer から受信した STOP_SENDING を WebTransport (h3) 層へ通知する
    ///
    /// WebTransport over HTTP/3 は h3 層がストリーム状態を持つため、Sans I/O の h3 層へ
    /// 受信を通知する必要がある (draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams))。
    /// QUIC 直接接続は h3 層を持たず、WebTransport over HTTP/2 は driver が capsule を
    /// 受信して自ら状態を更新するため、どちらも何もしない
    /// (draft-ietf-webtrans-http2-16 §6.3)。QMux も h3 層を持たないため何もしない
    /// (QMux 自身がストリーム状態を管理する)。
    pub(crate) async fn notify_received_stop_sending(
        &self,
        stream_id: u64,
        error_code: u64,
    ) -> Result<(), TransportError> {
        match self {
            StreamHandle::Quic(_) | StreamHandle::WtH2(_) | StreamHandle::Qmux(_) => Ok(()),
            StreamHandle::WtH3(session) => {
                let mut session = session.lock().await;
                session.notify_received_stop_sending(stream_id, error_code)
            }
        }
    }

    /// peer から受信した STOP_SENDING の wire コードを MOQT のコードへ戻す
    ///
    /// `None` は「アプリケーションエラーコード無し」を表す (draft-ietf-webtrans-http3-16 §4.4)。
    /// 変換則は [`remap_stop_sending_error_code`] を参照する。
    pub(crate) fn remap_stop_sending_error_code(&self, wire_code: u64) -> Option<u64> {
        remap_stop_sending_error_code(self.stop_sending_transport(), wire_code)
    }

    /// STOP_SENDING のコード変換に使う transport 種別
    fn stop_sending_transport(&self) -> StopSendingTransport {
        match self {
            StreamHandle::Quic(_) => StopSendingTransport::Quic,
            StreamHandle::WtH3(_) => StopSendingTransport::WtH3,
            StreamHandle::WtH2(_) => StopSendingTransport::WtH2,
            StreamHandle::Qmux(_) => StopSendingTransport::Qmux,
        }
    }

    /// 新しい双方向ストリームを開く (リクエスト-レスポンス用)
    ///
    /// draft-ietf-moq-transport-23 §6.3 (Session initialization): PUBLISH / SUBSCRIBE 等の
    /// リクエストメッセージは双方向ストリームで送受信する。
    pub async fn open_bidi_stream(&self) -> Result<(SendStream, RecvStream), TransportError> {
        match self {
            StreamHandle::Quic(handle) => {
                // `open_send_stream` と同じ理由で、枠が空くまで待つ variant を使う
                let (send, recv) = handle
                    .open_bidirectional_stream_wait()
                    .await
                    .map_err(|e| TransportError::Quic(format!("{e}")))?;
                Ok((SendStream::Quic(send), RecvStream::new_quic(recv)))
            }
            StreamHandle::WtH3(session) => {
                let mut session = session.lock().await;
                let wt_bi = session.open_bi_stream().await?;
                let (send, recv) = wt_bi.into_parts();
                Ok((SendStream::WtH3(send), RecvStream::WtH3(recv)))
            }
            StreamHandle::WtH2(session) => {
                let mut session = session.lock().await;
                let (send, recv) = session.open_bi_stream().await?;
                Ok((SendStream::WtH2(send), RecvStream::WtH2(recv)))
            }
            StreamHandle::Qmux(handle) => {
                let (send, recv) = handle
                    .connection()
                    .open_bidirectional()
                    .await
                    .map_err(TransportError::from_qmux)?;
                Ok((SendStream::Qmux(send), RecvStream::new_qmux(recv)))
            }
        }
    }

    /// peer が transport 層でセッションを終了したときの終了コードと理由を返す
    ///
    /// WebTransport は `WT_CLOSE_SESSION` が運んだ application error code と理由を返す。
    /// native QUIC は `CONNECTION_CLOSE` の application error code だけを返し、理由は
    /// 空文字列になる (`Connection::peer_session_close` の doc を参照)。QMux は接続終了の
    /// コードを MOQT 層へ公開しないため常に `None` を返し、制御ストリームの終端は従来どおり
    /// `CLOSED_CONTROL_STREAM` として扱う。
    ///
    /// peer の終了をまだ観測していない場合も `None` を返す。
    pub(crate) async fn peer_session_close(&self) -> Option<PeerSessionClose> {
        match self {
            StreamHandle::Quic(handle) => {
                handle.peer_session_close().map(|code| PeerSessionClose {
                    code,
                    reason: String::new(),
                })
            }
            StreamHandle::WtH3(session) => {
                let session = session.lock().await;
                session.peer_session_close()
            }
            StreamHandle::WtH2(session) => {
                let session = session.lock().await;
                session.peer_session_close()
            }
            StreamHandle::Qmux(_) => None,
        }
    }

    /// 接続をクローズする
    ///
    /// QUIC では application error code を、WebTransport では CLOSE_SESSION capsule を送信する。
    /// WebTransport の Application Error Code は 32 ビットのため、収まらない MOQT のコードは
    /// 切り捨てず、接続レベルの close に切り替える (`moqt_close_code` の判定)。
    /// セッション状態を終了へ移すため、以降は新しいストリームの open と datagram の送信が
    /// 拒否される (§6)。
    pub async fn close(&self, code: u64, reason: &str) -> Result<(), TransportError> {
        match self {
            StreamHandle::Quic(handle) => {
                // 可変長整数に収まらないコードは UNKNOWN (0) で閉じる
                crate::quic::close_application(handle, code).await?;
                Ok(())
            }
            StreamHandle::WtH3(session) => {
                let code = moqt_close_code(code);
                let mut session = session.lock().await;
                session.close(code, reason).await
            }
            StreamHandle::WtH2(session) => {
                // over HTTP/2 の `WT_CLOSE_SESSION` の Application Error Code も実装は 32 ビットで
                // 扱う (`WtH2Session::close` の引数)。32 ビットを超える値は capsule で運べないため、
                // ここでは 32 ビットに収まらないことを利用者へ明示して失敗させる。
                // 接続レベルの close へのフォールバックは WebTransport over HTTP/3 のみ実装する。
                let original = code;
                let code = match moqt_close_code(code) {
                    MoqtCloseCode::Capsule(code) => code,
                    MoqtCloseCode::ConnectionClose(_) | MoqtCloseCode::ConnectionCloseUnknown => {
                        return Err(TransportError::Internal(format!(
                            "MOQT close code {original:#x} does not fit in the WT_CLOSE_SESSION application error code over HTTP/2 (0x00000000-0xffffffff)"
                        )));
                    }
                };
                let mut session = session.lock().await;
                session.close(code, reason).await
            }
            StreamHandle::Qmux(handle) => {
                // QMux の CONNECTION_CLOSE のエラーコードは QUIC version 1 の code space を
                // 共有するため、MOQT のコードをそのまま載せる (draft-ietf-quic-qmux-02 Section 4)。
                // shiguredo_tokio_qmux の `close` は可変長整数で表せないコードだけをエラーにし、要求は
                // 送らない (RFC 9000 Section 19.19)。黙って閉じないよう、その失敗を返す。
                // close 要求を送った後のドライバの終了は `closed()` で観測する
                // (ピアの shutdown を待つ上限は shiguredo_tokio_qmux の既定で 3 秒)
                handle
                    .connection()
                    .close(code, reason)
                    .map_err(TransportError::from_qmux)?;
                Ok(())
            }
        }
    }

    /// datagram を送信する (publisher 側で使用)
    ///
    /// QUIC では DATAGRAM (RFC 9221) を、WebTransport では HTTP Datagram 経由で送信する。
    ///
    /// QUIC の送信のキューが満杯のときは、空きができるまで待つ。datagram は再送されないため、
    /// ここで捨てると音声が飛ぶ。満杯になるのは回線が詰まっているときであり、待てば送れる。
    /// 待たずにエラーを返すと、購読側は音声を一切受け取れないまま publisher が終了する。
    /// `data` は所有 `Bytes` で受け取る。QUIC は複製せずに送信キューへ渡し、
    /// WebTransport / QMux は下位 API が `&[u8]` を要求するため参照で渡す。
    pub async fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        match self {
            StreamHandle::Quic(handle) => {
                // 送信キューの空きができるまで待つ。待たずに捨てると音声が飛ぶ
                handle
                    .send_datagram_wait(data)
                    .await
                    .map_err(|e| TransportError::Quic(format!("datagram send error: {e}")))
            }
            StreamHandle::WtH3(session) => {
                let session = session.lock().await;
                session.send_datagram(&data[..]).await
            }
            StreamHandle::WtH2(session) => {
                let session = session.lock().await;
                session.send_datagram(&data[..]).await
            }
            StreamHandle::Qmux(handle) => {
                // shiguredo_tokio_qmux の `send_datagram` は、ピアが DATAGRAM を広告していない場合や
                // フレームが `max_datagram_frame_size` / `max_record_size` を超える場合に
                // エラーを返す。黙って捨てる経路は無いため、そのまま伝播する。上限の不足は
                // 接続確立時に `qmux::warn_if_datagram_too_large` が 1 度だけ警告する
                handle
                    .connection()
                    .send_datagram(&data[..])
                    .await
                    .map_err(TransportError::from_qmux)
            }
        }
    }

    /// 送信可能な最大 datagram サイズ (MOQT メッセージ全体の長さ) を返す
    ///
    /// draft-ietf-webtrans-overview-14 §4.2: 「The application MUST be provided with the
    /// maximum datagram size that it can send.」トランスポートごとに下位のフレーミングで
    /// 送れる上限を返す。DATAGRAM が使えない場合やセッションが送信できない状態の場合は
    /// `None` を返す。
    pub async fn max_datagram_size(&self) -> Option<usize> {
        match self {
            StreamHandle::Quic(handle) => handle.max_datagram_size().await,
            StreamHandle::WtH3(session) => {
                let session = session.lock().await;
                session.max_datagram_size().await
            }
            StreamHandle::WtH2(session) => {
                let session = session.lock().await;
                session.max_datagram_size().await
            }
            StreamHandle::Qmux(handle) => handle.max_datagram_size(),
        }
    }

    /// TLS keying material exporter で WebTransport セッション用の鍵素材を導出する
    ///
    /// draft-ietf-webtrans-overview-14 §4.1: 「export keying material  Derive a TLS
    /// keying material exporter (Section 7.5 of [RFC8446]) to provide keying material
    /// specific to the WebTransport session.」
    ///
    /// label と context はそれぞれ 255 バイト以下、output は 0 バイトより長い必要がある。
    /// 対応するトランスポートは WebTransport over HTTP/2 だけである。
    /// - WebTransport over HTTP/2: CONNECT stream ID を Session ID として
    ///   draft-ietf-webtrans-http2-16 §5.3 のコンテキストを組み立て、TLS exporter を実行する
    /// - WebTransport over HTTP/3: tobi-quic が TLS exporter を公開していないため
    ///   `Unsupported` を返す
    /// - native QUIC / QMux: WebTransport セッションではないため `Unsupported` を返す
    pub async fn export_keying_material(
        &self,
        label: &[u8],
        context: &[u8],
        output: &mut [u8],
    ) -> Result<(), TransportError> {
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
        match self {
            StreamHandle::Quic(_) => Err(TransportError::Unsupported(
                "TLS keying material exporter is only defined for WebTransport sessions; native QUIC is not a WebTransport session".to_string(),
            )),
            StreamHandle::WtH3(_) => Err(TransportError::Unsupported(
                "WebTransport over HTTP/3 exporter is unavailable: tobi-quic does not expose a TLS keying material exporter; an upstream tobi-quic API such as Connection::export_keying_material is required".to_string(),
            )),
            StreamHandle::WtH2(session) => {
                let session = session.lock().await;
                session.export_keying_material(label, context, output).await
            }
            StreamHandle::Qmux(_) => Err(TransportError::Unsupported(
                "TLS keying material exporter is only defined for WebTransport sessions; QMux is not a WebTransport session".to_string(),
            )),
        }
    }

    /// datagram を受信する (subscriber 側で使用)
    ///
    /// QUIC では接続の DATAGRAM 受信キューから、WebTransport では
    /// `WtSession::take_buffered_datagrams` / `WtH2Session::take_buffered_datagrams`
    /// から取得する。
    /// WebTransport ではセッション終了を検知した場合に `ConnectionClosed` を返し、
    /// MOQT 層の受信ループを待たせない。
    ///
    /// 各 datagram は `Bytes` で返す。QUIC は tobi-quic が返す `Bytes` をそのまま渡し、
    /// WebTransport / QMux は受信した `Vec` を `Bytes::from` で割り当てごと移す。
    pub async fn recv_datagrams(&self) -> Result<Vec<Bytes>, TransportError> {
        match self {
            StreamHandle::Quic(handle) => {
                // 1 つ届くまで待つ。空のまま返すと呼び出し側の受信ループが空回りして
                // CPU を 1 コア使い切り、同じ runtime で動く接続の I/O を飢えさせる
                match handle.receive_datagram().await {
                    Ok(datagram) => Ok(vec![datagram]),
                    // 接続が終了した。MOQT 層の受信ループを待たせないようセッション終了として返す
                    Err(QuicError::ConnectionClosed) => Err(TransportError::ConnectionClosed),
                    Err(e) => Err(TransportError::Quic(format!("datagram receive error: {e}"))),
                }
            }
            StreamHandle::WtH3(session) => {
                let session = session.lock().await;
                session
                    .take_buffered_datagrams()
                    .map(|datagrams| datagrams.into_iter().map(Bytes::from).collect())
            }
            StreamHandle::WtH2(session) => {
                let session = session.lock().await;
                session
                    .take_buffered_datagrams()
                    .map(|datagrams| datagrams.into_iter().map(Bytes::from).collect())
            }
            StreamHandle::Qmux(handle) => {
                // 破棄された datagram が増えていれば記録する (QMux は速やかに配送できない
                // DATAGRAM の破棄を許すため、取りこぼしを追えるようにする)
                handle.log_dropped_datagrams();
                match handle.connection().recv_datagrams().await {
                    // 1 件以上届くまで待ち、到着済みをまとめて返す。取り出しと返却の間に
                    // await が無いため、呼び出し側が `select!` で future を捨てても
                    // 取り出し済みの datagram は失われない (cancel safe)
                    Ok(Some(datagrams)) => Ok(datagrams.into_iter().map(Bytes::from).collect()),
                    Ok(None) => Err(TransportError::ConnectionClosed),
                    Err(e) => Err(TransportError::from_qmux(e)),
                }
            }
        }
    }
}

/// 単方向ストリーム (data stream) を受け入れるためのアクセプター (subscriber 側で使用)
pub enum StreamAcceptor {
    /// QUIC 直接接続のストリーム受理
    ///
    /// 単方向と双方向の受理を別のタスクから同時に待つため `Arc` で共有する。
    /// 各経路は `&self` で受理できるよう内部で排他する。
    Quic(Arc<crate::quic::StreamAcceptor>),
    /// WebTransport over HTTP/3 のストリーム受理
    WtH3 {
        /// ストリームを開く側で使う session。accept ではロックを取らない
        session: Arc<Mutex<WtSession>>,
        /// 単方向受信ストリームの receiver (ロック外で待つ)
        uni_rx: mpsc::Receiver<WtRecvStream>,
        /// セッション状態 (§6 の終了 / h3 層が返した接続エラー) の観測用 (ロック外で待つ)
        session_state: watch::Receiver<WtSessionState>,
    },
    /// WebTransport over HTTP/2 の単方向ストリーム受理
    WtH2 {
        /// ストリームを開く側で使う session。accept ではロックを取らない
        session: Arc<Mutex<WtH2Session>>,
        /// 単方向受信ストリームの receiver (ロック外で待つ)
        uni_rx: mpsc::UnboundedReceiver<WtH2RecvStream>,
        /// セッション状態 (§6.12 の終了 / 接続エラー) の観測用 (ロック外で待つ)
        session_state: watch::Receiver<WtSessionState>,
    },
    /// QMux (draft-ietf-quic-qmux-02)
    ///
    /// accept の待機は接続を共有した別タスクが行い、結果を `uni_rx` へ流す
    /// (`qmux::spawn_accept_unidirectional`)。接続が閉じると channel も閉じるため、
    /// 待ち手は [`TransportError::ConnectionClosed`] を得る。
    Qmux {
        /// 単方向受信ストリームの receiver
        uni_rx: mpsc::UnboundedReceiver<RecvStream>,
    },
    /// SETUP 完了前に受理して保持したデータストリームを持つ acceptor
    ///
    /// control stream を探す間に既知のデータストリームが届いた場合、通常の
    /// トランスポートキューより先に保持分を返す。
    Prefetched {
        /// SETUP 完了まで保持したデータストリーム
        pending: VecDeque<RecvStream>,
        /// 保持分を返し終えた後に使う本来の acceptor
        inner: Box<StreamAcceptor>,
    },
}

impl StreamAcceptor {
    /// SETUP 完了前に保持したデータストリームを先に返す acceptor を作る
    pub(crate) fn with_prefetched(self, pending: VecDeque<RecvStream>) -> Self {
        if pending.is_empty() {
            self
        } else {
            Self::Prefetched {
                pending,
                inner: Box::new(self),
            }
        }
    }

    /// 単方向ストリーム (data stream) を 1 つ受け入れる
    ///
    /// QUIC では接続が閉じた場合に `Ok(None)` を返す。WebTransport では接続が閉じた場合も
    /// セッションが終了した場合も、接続層が接続エラーを返して接続を閉じた場合も
    /// `ConnectionClosed` を返す (MOQT 層の受信ループを待たせないため)。
    pub async fn accept_recv_stream(&mut self) -> Result<Option<RecvStream>, TransportError> {
        match self {
            StreamAcceptor::Quic(acceptor) => match acceptor.accept_receive_stream().await {
                Ok(stream) => Ok(Some(RecvStream::new_quic(stream))),
                // 接続終了は「これ以上ストリームが来ない」として扱う
                Err(e) if crate::quic::is_connection_closed(&e) => Ok(None),
                // peer の application error は終了コードを保ったまま返す
                Err(e) => Err(TransportError::from(e)),
            },
            StreamAcceptor::WtH3 {
                session: _session,
                uni_rx,
                session_state,
            } => {
                // ロックを保持せずに待つ。解放後も session は
                // `open_send_stream` / `send_datagram` / `close` で使える
                tokio::select! {
                    received = uni_rx.recv() => match received {
                        Some(s) => Ok(Some(RecvStream::WtH3(s))),
                        // ルーティングタスクが終了した = QUIC 接続が閉じた (h3 層の接続エラーを
                        // 検知して閉じた場合も含む)
                        None => Err(TransportError::ConnectionClosed),
                    },
                    // セッション終了 (§6) や h3 層の接続エラーを検知したら accept を待ち続けない
                    _ = wait_until_terminated(session_state) => {
                        Err(TransportError::ConnectionClosed)
                    }
                }
            }
            StreamAcceptor::WtH2 {
                session: _session,
                uni_rx,
                session_state,
            } => {
                // ロックを保持せずに待つ。解放後も session は
                // `open_send_stream` / `send_datagram` / `close` で使える
                tokio::select! {
                    received = uni_rx.recv() => match received {
                        Some(s) => Ok(Some(RecvStream::WtH2(s))),
                        // driver タスクが終了した = 接続が閉じた (接続エラーを
                        // 検知して閉じた場合も含む)
                        None => Err(TransportError::ConnectionClosed),
                    },
                    // セッション終了 (§6.12) や接続エラーを検知したら accept を待ち続けない
                    _ = wait_until_terminated(session_state) => {
                        Err(TransportError::ConnectionClosed)
                    }
                }
            }
            StreamAcceptor::Qmux { uni_rx } => match uni_rx.recv().await {
                Some(stream) => Ok(Some(stream)),
                // accept タスクが終了した = QMux 接続が閉じた
                None => Err(TransportError::ConnectionClosed),
            },
            StreamAcceptor::Prefetched { pending, inner } => {
                if let Some(stream) = pending.pop_front() {
                    Ok(Some(stream))
                } else {
                    Box::pin(inner.accept_recv_stream()).await
                }
            }
        }
    }
}

/// peer が開始する双方向ストリーム (request stream) を受け入れるためのアクセプター
///
/// MOQT relay は subscriber の SUBSCRIBE / FETCH を publisher 側 session の新しい
/// request stream として転送する (draft-ietf-moq-transport-23 §6.3 (Session initialization))。
/// publisher はこのストリームを受理しなければ要求に応答できない。
pub enum BidiStreamAcceptor {
    /// QUIC 直接接続の双方向ストリーム受理 (`StreamAcceptor` と実体を共有する)
    Quic(Arc<crate::quic::StreamAcceptor>),
    /// WebTransport over HTTP/3 の双方向ストリーム受理
    WtH3 {
        /// ストリームを開く側で使う session。accept ではロックを取らない
        session: Arc<Mutex<WtSession>>,
        /// 双方向受信ストリームの receiver (ロック外で待つ)
        bi_rx: mpsc::Receiver<(WtSendStream, WtRecvStream)>,
        /// セッション状態 (§6 の終了 / h3 層が返した接続エラー) の観測用 (ロック外で待つ)
        session_state: watch::Receiver<WtSessionState>,
    },
    /// WebTransport over HTTP/2 の双方向ストリーム受理
    WtH2 {
        /// ストリームを開く側で使う session。accept ではロックを取らない
        session: Arc<Mutex<WtH2Session>>,
        /// 双方向受信ストリームの receiver (ロック外で待つ)
        bi_rx: mpsc::UnboundedReceiver<(WtH2SendStream, WtH2RecvStream)>,
        /// セッション状態 (§6.12 の終了 / 接続エラー) の観測用 (ロック外で待つ)
        session_state: watch::Receiver<WtSessionState>,
    },
    /// QMux (draft-ietf-quic-qmux-02)
    ///
    /// `StreamAcceptor::Qmux` と同じく、accept の待機は接続を共有した別タスクが行う
    /// (`qmux::spawn_accept_bidirectional`)。
    Qmux {
        /// 双方向受信ストリームの receiver
        bi_rx: mpsc::UnboundedReceiver<(SendStream, RecvStream)>,
    },
}

impl BidiStreamAcceptor {
    /// 双方向ストリーム (peer 起動 request stream) を 1 つ受け入れる
    ///
    /// QUIC では接続が閉じた場合に `Ok(None)` を返す。WebTransport では接続が閉じた場合も
    /// セッションが終了した場合も、接続層が接続エラーを返して接続を閉じた場合も
    /// `ConnectionClosed` を返す (`accept_recv_stream` と同じ)。
    /// WebTransport over HTTP/3 では WT の双方向ストリームヘッダーを読み捨てた後の
    /// payload 部分が返る (`BidiStreamAcceptor::WtH3` が受け取る `WtSendStream` /
    /// `WtRecvStream` は `route_bi_stream` が作る)。WebTransport over HTTP/2 では
    /// ストリームの区別が capsule にあるため、読み捨てるヘッダーは無い。
    pub async fn accept_bidi_stream(
        &mut self,
    ) -> Result<Option<(SendStream, RecvStream)>, TransportError> {
        match self {
            BidiStreamAcceptor::Quic(acceptor) => {
                match acceptor.accept_bidirectional_stream().await {
                    Ok((send, recv)) => {
                        Ok(Some((SendStream::Quic(send), RecvStream::new_quic(recv))))
                    }
                    // 接続終了は「これ以上ストリームが来ない」として扱う
                    Err(e) if crate::quic::is_connection_closed(&e) => Ok(None),
                    // peer の application error は終了コードを保ったまま返す
                    Err(e) => Err(TransportError::from(e)),
                }
            }
            BidiStreamAcceptor::WtH3 {
                session: _session,
                bi_rx,
                session_state,
            } => {
                // ロックを保持せずに待つ
                tokio::select! {
                    received = bi_rx.recv() => match received {
                        Some((send, recv)) => Ok(Some((
                            SendStream::WtH3(send),
                            RecvStream::WtH3(recv),
                        ))),
                        // ルーティングタスクが終了した = QUIC 接続が閉じた
                        // (`accept_recv_stream` と同じ扱い)
                        None => Err(TransportError::ConnectionClosed),
                    },
                    // セッション終了 (§6) や h3 層の接続エラーを検知したら accept を待ち続けない
                    _ = wait_until_terminated(session_state) => {
                        Err(TransportError::ConnectionClosed)
                    }
                }
            }
            BidiStreamAcceptor::WtH2 {
                session: _session,
                bi_rx,
                session_state,
            } => {
                // ロックを保持せずに待つ
                tokio::select! {
                    received = bi_rx.recv() => match received {
                        Some((send, recv)) => Ok(Some((
                            SendStream::WtH2(send),
                            RecvStream::WtH2(recv),
                        ))),
                        // driver タスクが終了した = 接続が閉じた
                        // (`accept_recv_stream` と同じ扱い)
                        None => Err(TransportError::ConnectionClosed),
                    },
                    // セッション終了 (§6.12) や接続エラーを検知したら accept を待ち続けない
                    _ = wait_until_terminated(session_state) => {
                        Err(TransportError::ConnectionClosed)
                    }
                }
            }
            BidiStreamAcceptor::Qmux { bi_rx } => match bi_rx.recv().await {
                Some(stream) => Ok(Some(stream)),
                // accept タスクが終了した = QMux 接続が閉じた
                None => Err(TransportError::ConnectionClosed),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HTTP/3 以外の transport は wire のコードをそのまま MOQT のコードとして使う
    ///
    /// QUIC 直接接続は QUIC の code space を MOQT と共有するため remap しない。
    /// QMux も QUIC version 1 のフレーム (STOP_SENDING / RESET_STREAM) をそのまま多重化するため
    /// remap しない (draft-ietf-quic-qmux-02 Section 4)。
    /// WebTransport over HTTP/2 は capsule がアプリケーションエラーコードを直接運ぶため
    /// remap しない (wt-h2 の driver が capsule で受けたコードを MOQT のコードとして使う)。
    /// 32 ビットを超える値も切り詰めない。
    #[test]
    fn remap_stop_sending_error_code_keeps_non_http3_codes() {
        for wire_code in [0, 0x1, 0x1234_5678_9abc] {
            assert_eq!(
                remap_stop_sending_error_code(StopSendingTransport::Quic, wire_code),
                Some(wire_code),
                "QUIC のコードは remap せずそのまま使うこと: {wire_code:#x}"
            );
            assert_eq!(
                remap_stop_sending_error_code(StopSendingTransport::Qmux, wire_code),
                Some(wire_code),
                "QMux のコードは remap せずそのまま使うこと: {wire_code:#x}"
            );
            assert_eq!(
                remap_stop_sending_error_code(StopSendingTransport::WtH2, wire_code),
                Some(wire_code),
                "HTTP/2 の capsule のコードは remap せずそのまま使うこと: {wire_code:#x}"
            );
        }
    }

    /// WebTransport over HTTP/3 は §4.4 の remap を行い、できない値はコード無しになる
    #[test]
    fn remap_stop_sending_error_code_remaps_webtransport_codes() {
        use shiguredo_http3::webtransport::ApplicationErrorCode;
        let http3_code = ApplicationErrorCode::to_http3_code(0x1);
        assert_eq!(
            remap_stop_sending_error_code(StopSendingTransport::WtH3, http3_code),
            Some(0x1),
            "HTTP/3 のコードは MOQT のコードへ戻すこと"
        );
        assert_eq!(
            remap_stop_sending_error_code(StopSendingTransport::WtH3, 0x170d7b68),
            None,
            "WT_APPLICATION_ERROR の範囲外はコード無し (None) になること"
        );
        assert_eq!(
            remap_stop_sending_error_code(StopSendingTransport::WtH3, u64::MAX),
            None,
            "範囲外の上限値もコード無し (None) になること"
        );
    }
    /// Reliable Size 付き reset は WtH3 以外では拒否する
    #[test]
    fn reliable_size_is_rejected_without_webtransport_over_http3() {
        assert!(reject_reliable_size(None).is_ok());
        let error = reject_reliable_size(Some(1)).expect_err("拒否されること");
        assert!(
            matches!(error, TransportError::Unsupported(_)),
            "Unsupported になること: {error:?}"
        );
    }

    /// 容量が実長と同じ受信 `Vec` は、割り当てを引き継いで `Bytes` になること
    #[test]
    fn receive_vec_with_exact_capacity_keeps_allocation() {
        let data = vec![1u8, 2, 3];
        let pointer = data.as_ptr();
        let bytes = bytes_from_receive_vec(data);
        assert_eq!(&bytes[..], &[1, 2, 3], "受信データが保たれること");
        assert_eq!(
            bytes.as_ptr(),
            pointer,
            "容量が実長と同じなら割り当てを引き継ぐこと"
        );
    }

    /// 余剰容量を持つ受信 `Vec` は、実長へ寄せて `Bytes` にすること
    #[test]
    fn receive_vec_with_extra_capacity_is_converted_to_exact_bytes() {
        let mut data = Vec::with_capacity(crate::qmux::READ_BUFFER_SIZE);
        data.extend_from_slice(&[1u8, 2, 3]);
        let bytes = bytes_from_receive_vec(data);
        assert_eq!(&bytes[..], &[1, 2, 3], "受信データが保たれること");
        assert_eq!(bytes.len(), 3, "実長の Bytes を返すこと");

        // shrink_to_fit は allocator が縮めない場合がある。その場合も
        // bytes_from_receive_vec が実長へ写すので、容量は元の容量を超えない。
        let mut data = Vec::with_capacity(crate::qmux::READ_BUFFER_SIZE);
        data.extend_from_slice(&[1u8, 2, 3]);
        let original_capacity = data.capacity();
        let data = shrink_receive_vec(data);
        assert_eq!(&data[..], &[1, 2, 3], "受信データが保たれること");
        assert!(
            data.capacity() >= data.len() && data.capacity() <= original_capacity,
            "余剰容量を元の容量より大きくしないこと"
        );
    }

    /// native QUIC は WebTransport セッションではないため exporter は Unsupported になること
    ///
    /// draft-ietf-webtrans-overview-14 §4.1 の「export keying material」は WebTransport
    /// セッションの操作であり、native QUIC には定義されない。255 バイトを超える
    /// label / context と空の出力は transport 種別より先に InvalidState で拒否する。
    #[tokio::test(flavor = "multi_thread")]
    async fn native_quic_export_keying_material_is_unsupported() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                .expect("自己署名証明書を生成できること");
            let tls = crate::quic::ServerTls {
                cert_der: certified.cert.der().to_vec(),
                key_der: certified.signing_key.serialize_der(),
                alpn: vec![crate::MOQT_PROTOCOL.as_bytes().to_vec()],
            };
            let mut server = crate::quic::start_server(
                tls,
                "127.0.0.1:0"
                    .parse()
                    .expect("ループバックアドレスのリテラルを解析できること"),
            )
            .await
            .expect("QUIC サーバーを起動できること");
            let addr = server.local_addr();
            let options = crate::multipath::MultipathOptions::default();
            let (client, accepted) = tokio::join!(
                crate::quic::connect(addr, "localhost", None, true, &options),
                server.accept(),
            );
            let (client, _stop_sending_rx) = client.expect("クライアントが接続できること");
            let _accepted = accepted.expect("サーバーが接続を受理できること");
            let (connection, _acceptor) = client.split();
            let handle = StreamHandle::Quic(connection);

            let mut output = [0u8; 16];
            let error = handle
                .export_keying_material(&[0u8; 256], b"context", &mut output)
                .await
                .expect_err("256 バイトの label は拒否されること");
            assert!(
                matches!(error, TransportError::InvalidState(_)),
                "label 長超過は InvalidState になること: {error:?}"
            );
            let error = handle
                .export_keying_material(b"label", &[0u8; 256], &mut output)
                .await
                .expect_err("256 バイトの context は拒否されること");
            assert!(
                matches!(error, TransportError::InvalidState(_)),
                "context 長超過は InvalidState になること: {error:?}"
            );
            let error = handle
                .export_keying_material(b"label", b"context", &mut [])
                .await
                .expect_err("空の出力は拒否されること");
            assert!(
                matches!(error, TransportError::InvalidState(_)),
                "空の出力は InvalidState になること: {error:?}"
            );

            let error = handle
                .export_keying_material(b"label", b"context", &mut output)
                .await
                .expect_err("native QUIC では Unsupported になること");
            assert!(
                matches!(error, TransportError::Unsupported(_)),
                "Unsupported として返ること: {error:?}"
            );
        })
        .await
        .expect("native QUIC の Unsupported 確認が制限時間内に完了すること");
    }
}
