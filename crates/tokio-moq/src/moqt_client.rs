//! `shiguredo_moqt::session::core::Session` を tokio I/O 層と結線する MOQT クライアント
//!
//! sans-I/O な [`Session`] を核に、QUIC / WebTransport / QMux の制御ストリームと
//! bidi request stream を駆動する。publisher / subscriber の双方が共有する。
//!
//! # 構造
//!
//! - control stream: uni 送信用 + uni 受信用の 1 ペア (draft-ietf-moq-transport-23 §6.3 (Session initialization))
//! - bidi request stream: 自側が開く PUBLISH / SUBSCRIBE と peer 起点の request を `bidi_sends` に保持する
//! - data stream: 各バイナリが [`DataPlaneHandle`] 経由で `Session` に通知する
//! - 受信は `tokio::spawn` した task で行い、`mpsc` 経由でメインループに集約する

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{Mutex as TokioMutex, Notify, mpsc, oneshot, watch};

use shiguredo_moqt::decoder::MessageDecoder;
use shiguredo_moqt::error::{SESSION_INVALID_STREAM_HEADER, STREAM_CANCELLED};
use shiguredo_moqt::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE;
use shiguredo_moqt::session::pending_fetch_headers::{
    PendingFetchHeader as PendingFetchHeaderEntry, PendingFetchHeaders,
};
use shiguredo_moqt::session::types::{
    DatagramAcceptance, FetchHeaderAcceptance, FetchState, NamespaceRequestState,
    RecvDataStreamError, RecvRequestError, RequestKind, SendRequestError, SubscriptionState,
    TrackDataAcceptance,
};
use shiguredo_moqt::stream::decoder::DecodedFetchEntry;
use shiguredo_moqt::stream::encode_control_stream_setup;
use shiguredo_moqt::stream::{DataStreamType, SETUP_STREAM_TYPE, classify_data_stream_type};
use shiguredo_moqt::{
    error::SESSION_PROTOCOL_VIOLATION, message::ControlMessage, message::ErrorDetails,
    message::ReasonPhrase, message::common::Location, message::common::TrackNamespace,
    message_parameter::AuthorizationToken, message_parameter::MessageParameter,
    message_parameter::MessageParameterValue, message_parameter::MessageParameters,
    message_parameter::PARAM_AUTHORIZATION_TOKEN, message_parameter::PARAM_SUBSCRIBER_PRIORITY,
    session::core::Session, session::types::DataStreamId, session::types::DataStreamResetReason,
    session::types::RequestStreamEnd, session::types::SessionError, session::types::SessionEvent,
    session::types::SessionState, session::types::TerminationReason,
    session::types::Transport as MoqtTransport, stream::decoder::DecodedSubgroupObject,
    stream::encoder::FetchObjectInput, stream::encoder::FetchStreamEncoder,
    stream::fetch::FetchHeader, stream::fetch::FetchPriorContext, stream::fetch::FetchStreamEntry,
    stream::fetch::FetchStreamObject, stream::fetch::FetchSubgroupIdMode,
    stream::subgroup::SubgroupHeader, track_properties::TrackProperties,
};

use crate::error::{
    Result, SendPublishTrackError, TransportError, normalize_request_error_code, session_error_code,
};
use crate::qmux::QmuxSession;
use crate::quic::{StopSendingObserved, StopSendingReceiver};
use crate::transport::{
    BidiStreamAcceptor, PeerSessionClose, RecvChunk, RecvStream, SendStream, StreamAcceptor,
    StreamHandle,
};
use crate::webtransport_h2::WtH2Session;
use crate::webtransport_h3::WtSession;

/// デフォルトの Subscriber Priority
const DEFAULT_SUBSCRIBER_PRIORITY: u8 = 128;

/// SUBSCRIBER_PRIORITY が未指定なら既定値を追加する
///
/// draft-ietf-moq-transport-23 §9.19.7 (SUBSCRIBER PRIORITY Parameter)。呼び出し側が
/// 明示した値を上書きせず、重複したパラメータも追加しない。
fn with_default_subscriber_priority(mut parameters: MessageParameters) -> MessageParameters {
    if !parameters
        .as_slice()
        .iter()
        .any(|parameter| parameter.param_type == PARAM_SUBSCRIBER_PRIORITY)
    {
        parameters.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(DEFAULT_SUBSCRIBER_PRIORITY),
        });
    }
    parameters
}

/// オブジェクト送信前のフィルタ評価の結果
///
/// draft-ietf-moq-transport-23 §3.3.3 (Combining Filters): "The publisher MUST forward only
/// objects that pass all filters."。フィルタ不通過のオブジェクトはワイヤに出さずスキップする。
/// 加えて、再送時の delivery timeout 超過 (draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts
/// and Data Reliability) の SHOULD) もスキップに含める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "Skip の場合はワイヤ送信を省略する必要がある"]
pub enum ObjectFilterOutcome {
    /// フィルタを通過したため、ワイヤへ送信してよい
    Pass,
    /// 送信しない (SendRequestError::LocalFilterMismatch のフィルタ不通過、または
    /// SendRequestError::LocalSubgroupTimeout の delivery timeout 超過)。
    /// 呼び出し側はワイヤ送信をスキップして処理を続ける
    Skip,
}

/// bidi ストリームからメインループへの通知
///
/// 自側が開始した request stream 上のメッセージ (`Response`) と、peer (MOQT relay) が
/// 開始した request stream の先頭メッセージ (`PeerRequest`) を同じチャネルで運ぶ。
/// 同一チャネルに載せることで、ある request stream の先頭メッセージと後続メッセージの
/// 処理順が入れ替わらないことを保証する (先頭メッセージの登録より前に後続メッセージを
/// 処理すると未知の Request ID として扱われる)。
pub(crate) enum BidiMessage {
    /// 自側が開始した request stream 上のメッセージ (応答または追加メッセージ)
    Response(u64, Result<StreamRead<ControlMessage>>),
    /// peer が開始した request stream の先頭メッセージの読み出しに失敗した
    ///
    /// decode 失敗 (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) /
    /// §8.9 (Authorization Token Compression) が MUST とするセッション終了の対象) と
    /// transport エラーの両方を運ぶ。warn ログだけで破棄すると終了コード付きの
    /// セッション終了を果たせないため、エラーを保ったまま main ループへ伝える。
    /// 終了コードを決めるのは呼び出し側 (pipeline) である。
    PeerRequestError(TransportError),
    /// peer が開始した request stream の先頭メッセージ
    ///
    /// メインループが `Session::recv_request` で受理した後、`send` を応答用の
    /// 送信半として、`stop_tx` を受信方向の STOP_SENDING 依頼用として登録する。
    PeerRequest {
        /// 開始メッセージに含まれる Request ID
        request_id: u64,
        /// 開始メッセージ (SUBSCRIBE / PUBLISH / FETCH / TRACK_STATUS)
        message: ControlMessage,
        /// 応答を書き戻すための送信半
        send: SendStream,
        /// 受信方向の STOP_SENDING を依頼するチャネル
        stop_tx: mpsc::Sender<StopSendingCommand>,
    },
    /// peer が開始した request stream の先頭メッセージのうち、アプリへ渡さないもの
    ///
    /// decode できる先頭メッセージのうち、本実装が扱う 4 種類以外を運ぶ。§6.3 (Session
    /// initialization) の 7 種類のうち未対応の 3 種類 (PUBLISH_NAMESPACE /
    /// SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS) は `REQUEST_ERROR` (NOT_SUPPORTED、control GOAWAY
    /// を送信済みなら GOING_AWAY、`.` 単独または `.session` の Track Namespace Prefix なら
    /// DOES_NOT_EXIST) で拒否してセッションを維持する。SUBSCRIBE_TRACKS の Range Filter が
    /// §3.3.2 に違反する場合は INVALID_FILTER で拒否し、PUBLISH_NAMESPACE /
    /// SUBSCRIBE_NAMESPACE が Range Filter を載せている場合は §9.19.1 (Parameter Scope) 違反で
    /// セッションを閉じる。7 種類以外は
    /// `UNEXPECTED_MESSAGE` でセッションを閉じる。どちらの判定も `Session::recv_request` が
    /// 持つため、main ループはこの variant をそのまま `Session::recv_request` へ渡す。アプリへ
    /// 要求として渡さないのは、未対応 request にアプリが応答すると
    /// `Session::send_request_error` が未登録の Request ID を拒否して example が致命終了する
    /// ためである。decode できない先頭メッセージは [`BidiMessage::PeerRequestError`] が運ぶ。
    PeerRequestRejected {
        /// 先頭メッセージ
        message: ControlMessage,
        /// 応答 (REQUEST_ERROR) を書き戻すための送信半
        send: SendStream,
    },
    /// 拒否した request stream の終端
    ///
    /// Session は拒否した request の記録を終端通知で回収する
    /// (`Session::recv_request_stream_closed`)。I/O 層が終端を通知しないと記録がセッション
    /// 生存中に残り続けるため、受信半の終端を main ループへ運ぶ。
    RejectedRequestStreamClosed {
        /// 先頭メッセージの Request ID (Request ID を持たないメッセージでは `None`)
        request_id: Option<u64>,
        /// 受信半の終端
        end: RequestStreamEnd,
    },
}

/// peer (MOQT relay) から届いた要求
#[derive(Debug)]
pub struct IncomingRequest {
    /// 要求の Request ID
    pub request_id: u64,
    /// 要求メッセージ
    pub message: ControlMessage,
}

/// peer (MOQT relay) から届いた REQUEST_UPDATE
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE):
/// "The receiver of a REQUEST_UPDATE MUST respond with exactly one REQUEST_OK or
///  REQUEST_ERROR message indicating if the update was successful, unless it is
///  coalescing failed updates."
/// 応答は [`MoqtClient::send_request_ok`] / [`MoqtClient::send_request_error`] で行う。
/// パラメータの検証 (scope / Range Filter / PAUSED 値域) は session 層が受信時に
/// 済ませており、ここに来た更新は購読状態へ反映済みである。
///
/// [`MoqtClient::set_acknowledge_request_updates_while_waiting`] を有効にしたクライアントでは、
/// 同期待機中に届いた更新へクライアント自身が REQUEST_OK を返す。その場合は
/// [`IncomingRequestUpdate::is_acknowledged`] が `true` になるため、アプリは応答を重ねないこと。
///
/// draft-ietf-moq-transport-23 §9.19.19 (NEW GROUP REQUEST Parameter): Track が
/// `DYNAMIC_GROUPS=1` を告知していなくても NEW_GROUP_REQUEST はここに届く。動的 Group に
/// 対応しない original publisher は同節の "it ignores the parameter" に従うため、対応しない
/// Track ではアプリが無視する。
#[derive(Debug)]
pub struct IncomingRequestUpdate {
    /// 対象 request の Request ID
    pub request_id: u64,
    /// 受信したパラメータ (購読の累積パラメータ)
    pub parameters: MessageParameters,
    /// 同期待機中にクライアントが既に REQUEST_OK で応答したかどうか
    acknowledged: bool,
}

impl IncomingRequestUpdate {
    /// この更新が既に REQUEST_OK で応答済みかどうかを返す
    ///
    /// `true` の場合は [`MoqtClient::send_request_ok`] を再度呼ばないこと。
    /// NEW_GROUP_REQUEST などの副作用の処理は引き続き行う。
    pub fn is_acknowledged(&self) -> bool {
        self.acknowledged
    }
}

/// [`MoqtClient::next_event`] が返すイベント
#[derive(Debug)]
pub enum ClientEvent {
    /// session の注目イベント (GOAWAY / close / PUBLISH_DONE など)
    Session(SessionEvent),
    /// peer から届いた要求 (relay が転送した SUBSCRIBE / FETCH など)
    Request(IncomingRequest),
    /// peer から届いた REQUEST_UPDATE (確立済み購読の変更要求)
    RequestUpdate(IncomingRequestUpdate),
}

/// bidi 受信タスクへの STOP_SENDING 指示
pub(crate) struct StopSendingCommand {
    /// stream reset のエラーコード (draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes))
    error_code: u64,
    /// 受信半への STOP_SENDING 送出結果の完了通知
    ack: oneshot::Sender<Result<()>>,
}

/// 受信 data stream 1 本への STOP_SENDING 指示
///
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の DATA_STREAM_TIMEOUT (0x12) は、
/// open な subgroup stream で新しい object header を待って timeout した場合の措置として
/// STOP_SENDING または購読終了を挙げる。Session はセッションを閉じずに本指示を発行し、
/// 当該 stream を読んでいるタスクが [`DataPlaneHandle::wait_data_stream_stop_sending`] で
/// 観測して `transport::RecvStream::stop_sending` を呼ぶ。
///
/// `notify` は待機中のタスクを起こすためだけに使い、指示そのものは `code` に保持する。
/// 待機を始める前に指示が届いていても取りこぼさないようにするためである。
/// `Mutex` を使うのは、ロックの保持区間が `code` の読み書きだけで await をまたがず、
/// 指示の到着が受信タスクの起動より先でも値を取りこぼさないためである
/// (チャネルで単一所有者へ依頼する構成では、購読側のタスクが moq-sub の所有であり
/// 本 example 側で受信タスクを spawn しないため、依頼先を定められない)。
#[derive(Debug, Default)]
struct StopSendingSignal {
    /// 指示された error code (`None` は未指示)
    code: StdMutex<Option<u64>>,
    /// 待機中のタスクを起こすための通知
    notify: Notify,
}

impl StopSendingSignal {
    /// STOP_SENDING の指示があるまで待ち、載せる error code を返す
    async fn wait(&self) -> u64 {
        loop {
            // 待機登録を状態確認より先に行い、確認と通知の競合で取りこぼさないようにする
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(error_code) = *self.code.lock().expect("stop sending mutex poisoned") {
                return error_code;
            }
            notified.await;
        }
    }

    /// STOP_SENDING を指示する
    fn request(&self, error_code: u64) {
        *self.code.lock().expect("stop sending mutex poisoned") = Some(error_code);
        self.notify.notify_waiters();
    }
}

/// 受信 data stream の STOP_SENDING 指示のレジストリ
///
/// Session が `SessionEvent::StopSendingDataStream` を発行したときに対象 stream へ指示を記録し、
/// 当該 stream を読んでいるタスクが [`DataPlaneHandle::wait_data_stream_stop_sending`] で受け取る。
/// 登録は `Mutex` で保護する。ロックの保持区間は map の操作だけで await をまたがない。
#[derive(Debug, Default)]
pub(crate) struct StopSendingSignals {
    signals: StdMutex<HashMap<u64, Arc<StopSendingSignal>>>,
}

impl StopSendingSignals {
    /// 対象 stream の STOP_SENDING 指示を待つ
    async fn wait(&self, stream_id: u64) -> u64 {
        let signal = self.entry(stream_id);
        signal.wait().await
    }

    /// 対象 stream に STOP_SENDING を指示する
    fn request(&self, stream_id: u64, error_code: u64) {
        self.entry(stream_id).request(error_code);
    }

    /// 終了した stream の登録を破棄する
    fn clear(&self, stream_id: u64) {
        self.signals
            .lock()
            .expect("stop sending mutex poisoned")
            .remove(&stream_id);
    }

    /// 対象 stream の指示スロットを取得する (未登録なら作る)
    fn entry(&self, stream_id: u64) -> Arc<StopSendingSignal> {
        self.signals
            .lock()
            .expect("stop sending mutex poisoned")
            .entry(stream_id)
            .or_insert_with(|| Arc::new(StopSendingSignal::default()))
            .clone()
    }
}

/// 制御ストリーム受信タスクからメインループへの通知
pub type ControlIncoming = Result<StreamRead<ControlMessage>>;

/// SUBSCRIBE_OK の結果
pub struct SubscribeResult {
    /// SUBSCRIBE の Request ID
    pub request_id: u64,
    /// SUBSCRIBE_OK が割り当てた Track Alias
    pub track_alias: u64,
    /// SUBSCRIBE_OK が広告した LARGEST_OBJECT (未広告なら `None`)
    ///
    /// draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) /
    /// §3.1.4 (Largest Object)。購読の確立時点で track に publish 済みの最新 Location であり、
    /// 購読より前に配られた Object は FILL_PARAMETERS 付き購読の fill fetch stream
    /// (§3.4) で受け取る。LARGEST_OBJECT は fill range の上限を publisher が決めるために使う。
    pub largest_object: Option<Location>,
    /// SUBSCRIBE_OK が運んだ Track Properties
    ///
    /// draft-ietf-moq-transport-23 §8.4 / draft-ietf-moq-msf-02 §12.1。INCLUDE_PROPERTIES=0
    /// 指定時も MSF_COMPRESSION は保持される。application はここから
    /// `TrackProperties::msf_compression` を読める。
    pub track_properties: TrackProperties,
}

/// FETCH 応答ストリームの writer (publisher 側)
///
/// [`MoqtClient::open_fetch_response`] または [`MoqtClient::open_fill_fetch_response`] が返す。
/// 1 本の uni stream に Object と End of Range、End of Group / End of Track の marker を
/// 順に書き、[`FetchResponseWriter::finish`] で FIN する。
///
/// End of Range は「直前に書いた entry の Location から自分の Location までの区間」を表すため
/// (draft-ietf-moq-transport-23 §11.4.2 (End of Range))、書く順序と Location は呼び出し側が決める。
/// End of Group / End of Track は ID を持たず、直前に書いた Object が Group / Track の
/// 最終 Object であることだけを示す (draft-ietf-moq-transport-23 §11.4.2.2 (Prior Object
/// Fields))。どちらを書くかは、応答末尾の Object が Group / Track の終端と分かっている
/// 場合に呼び出し側が決める。
pub struct FetchResponseWriter {
    /// 応答を書く送信ストリーム
    stream: crate::transport::SendStream,
    /// Session へ data stream の状態を通知するハンドル
    data_plane: DataPlaneHandle,
    /// 応答 stream の ID (Session への通知と終了に使う)
    stream_id: DataStreamId,
    /// Object と End of Range、marker のエンコーダ (直前の Location を保持する)
    encoder: FetchStreamEncoder,
}

impl FetchResponseWriter {
    /// Object を 1 件書く
    ///
    /// `properties_data` は Properties Length varint を含む生バイト列である
    /// (draft-ietf-moq-transport-23 §11.1.2 (Object Properties))。
    /// `input.has_properties` が true のときだけ渡す。
    ///
    /// # Errors
    ///
    /// エンコードの規則 (delta encoding / Group Order / Publisher Priority) に反する場合は
    /// [`TransportError`] になる。
    pub async fn write_object(
        &mut self,
        input: &FetchObjectInput,
        payload: &[u8],
        properties_data: Option<&[u8]>,
    ) -> Result<()> {
        // 要求範囲の検証を encode より先に行い、拒否時に encoder の直前 Location を進めない
        let location = Location {
            group_id: input.group_id,
            object_id: input.object_id,
        };
        self.data_plane
            .send_fetch_object(self.stream_id, &location)?;
        let mut buf = Vec::new();
        self.encoder
            .encode_object(input, properties_data, &mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch object encode: {e}")))?;
        buf.extend_from_slice(payload);
        self.stream.send(Bytes::from(buf)).await?;
        Ok(())
    }

    /// End of Non-Existent Range を書く
    ///
    /// 直前までに書いた entry の Location から `location` までの区間の Object が
    /// 「存在しない」ことを示す (draft-ietf-moq-transport-23 §11.4.2 (End of Range))。
    /// §3.2.2 は「存在しない範囲と不明な範囲に分割する」用途に限って使ってよいとしている。
    ///
    /// # Errors
    ///
    /// エンコードの規則 (直前の Location との順序など) に反する場合は [`TransportError`] になる。
    pub async fn write_end_of_non_existent_range(&mut self, location: Location) -> Result<()> {
        self.data_plane.send_fetch_end_of_range(self.stream_id)?;
        let mut buf = Vec::new();
        self.encoder
            .encode_end_of_non_existent_range(location.group_id, location.object_id, &mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch end of range encode: {e}")))?;
        self.stream.send(Bytes::from(buf)).await?;
        Ok(())
    }

    /// End of Unknown Range を書く
    ///
    /// 直前までに書いた entry の Location から `location` までの区間が「不明」であることを示す
    /// (draft-ietf-moq-transport-23 §11.4.2 (End of Range))。
    ///
    /// # Errors
    ///
    /// エンコードの規則 (直前の Location との順序など) に反する場合は [`TransportError`] になる。
    pub async fn write_end_of_unknown_range(&mut self, location: Location) -> Result<()> {
        self.data_plane.send_fetch_end_of_range(self.stream_id)?;
        let mut buf = Vec::new();
        self.encoder
            .encode_end_of_unknown_range(location.group_id, location.object_id, &mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch end of range encode: {e}")))?;
        self.stream.send(Bytes::from(buf)).await?;
        Ok(())
    }

    /// End of Gone Range を書く
    ///
    /// 直前までに書いた entry の Location から `location` までの区間の Object が「Gone」で
    /// あることを示す (draft-ietf-moq-transport-23 §11.4.2 (End of Range) / §11.4.1 Table 8)。
    /// Gone は元の publisher が再配送できないが存在自体を否定しない状態である
    /// (同 §2.1.2 (Object States))。元の publisher が再起動で state を失った過去や、
    /// 保持期間を過ぎて再配送できない過去は、存在しないと断定せずこの指示で通知する。
    /// 存在しないと確定した範囲には [`FetchResponseWriter::write_end_of_non_existent_range`] を
    /// 使う。Gone の範囲に含まれる Location の Object を後から受け取っても矛盾ではないため
    /// (同 §2.1.2)、書き手は両者を混同しないこと。
    ///
    /// # Errors
    ///
    /// エンコードの規則 (直前の Location との順序など) に反する場合は [`TransportError`] になる。
    pub async fn write_end_of_gone_range(&mut self, location: Location) -> Result<()> {
        self.data_plane.send_fetch_end_of_range(self.stream_id)?;
        let mut buf = Vec::new();
        self.encoder
            .encode_end_of_gone_range(location.group_id, location.object_id, &mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch end of range encode: {e}")))?;
        self.stream.send(Bytes::from(buf)).await?;
        Ok(())
    }

    /// End of Group を書く
    ///
    /// 直前までに書いた Object がその Group の最終 Object であることを示す
    /// (draft-ietf-moq-transport-23 §11.4.2.2 (Prior Object Fields))。marker は ID を持たない
    /// ため、書けるのは直前の Object または End of Range がある場合だけである。書いた後は
    /// 同じ Group に Object を置けず、次の Object は新しい Group に置く必要がある。
    ///
    /// # Errors
    ///
    /// 直前の Object も End of Range も無い場合は [`TransportError`] になる。
    pub async fn write_end_of_group(&mut self) -> Result<()> {
        let mut buf = Vec::new();
        self.encoder
            .encode_end_of_group(&mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch end of group encode: {e}")))?;
        self.stream.send(Bytes::from(buf)).await?;
        Ok(())
    }

    /// End of Track を書く
    ///
    /// 直前までに書いた Object がその Track の最終 Object であることを示す
    /// (draft-ietf-moq-transport-23 §11.4.2.2 (Prior Object Fields))。End of Track は
    /// End of Group も意味し、書いた後は Object も End of Range も書けなくなる。
    /// 応答末尾の Object が Track の終端と分かっている場合に使う。
    ///
    /// # Errors
    ///
    /// 直前の Object も End of Range も無い場合は [`TransportError`] になる。
    pub async fn write_end_of_track(&mut self) -> Result<()> {
        let mut buf = Vec::new();
        self.encoder
            .encode_end_of_track(&mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch end of track encode: {e}")))?;
        self.stream.send(Bytes::from(buf)).await?;
        Ok(())
    }

    /// 応答を FIN で閉じる
    ///
    /// # Errors
    ///
    /// ストリームの終端に失敗した場合は [`TransportError`] になる。
    pub async fn finish(mut self) -> Result<()> {
        self.stream.finish().await?;
        self.data_plane
            .send_fetch_data_stream_closed(self.stream_id)?;
        Ok(())
    }
}

/// 制御ストリームから読み出した値または終端
#[derive(Debug)]
pub enum StreamRead<T> {
    /// ストリームから 1 要素を読み出した
    Value(T),
    /// peer がストリームを終端した
    Closed(RequestStreamEnd),
}

/// バッファ付き制御ストリームリーダー
pub struct ControlStream {
    stream: RecvStream,
    decoder: MessageDecoder,
}

impl ControlStream {
    /// 受信ストリームと自側の受信上限からリーダーを作る
    ///
    /// `max_control_message_size` は `Session::local_max_control_message_size` の値
    /// (自側が SETUP で広告した `MAX_CONTROL_MESSAGE_SIZE`) を渡す。宣言された Length が
    /// この値を超えるメッセージは本文を待たずに FIELD_LENGTH_EXCEEDED として失敗する
    /// (draft-ietf-moq-transport-23 §9 (Control Messages))。transport のフロー制御窓は
    /// ヘッダ込みでこの値以上の 1 メッセージを受け取れる必要がある (§15.5
    /// (Resource Exhaustion))。
    pub fn new(stream: RecvStream, max_control_message_size: u64) -> Self {
        Self {
            stream,
            decoder: MessageDecoder::new(max_control_message_size),
        }
    }

    /// 先頭 varint を含む読み取り済みバイト列を最初に持つ制御ストリームリーダーを作る
    ///
    /// I/O 層が stream type の判定のために読んだバイト列を戻し、`read_stream_type` と
    /// `recv_message` がワイヤと同じ順序でデコードできるようにする。
    pub(crate) fn with_initial_bytes(
        stream: RecvStream,
        max_control_message_size: u64,
        initial_bytes: &[u8],
    ) -> Self {
        let mut control = Self::new(stream, max_control_message_size);
        control.decoder.push(initial_bytes);
        control
    }

    /// 制御ストリーム先頭の varint を peek して返す
    ///
    /// 制御ストリームの先頭 varint は SETUP メッセージの Type (0x2F00) が stream type を
    /// 兼ねる (draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams) / §9.1 (SETUP))。
    /// バッファを消費しないため、続く [`Self::recv_message`] が同じ varint を SETUP の Type と
    /// して改めてデコードできる。ワイヤ上の 0x2F00 は 1 回、デコードは stream type の検証と
    /// message type の読み取りで 2 回になる。
    pub async fn read_stream_type(&mut self) -> Result<StreamRead<u64>> {
        loop {
            if let Some(val) = self.decoder.try_peek_varint()? {
                return Ok(StreamRead::Value(val));
            }
            match self.stream.receive_chunk().await? {
                RecvChunk::Data(data) => self.decoder.push(&data),
                RecvChunk::End(end) => return Ok(StreamRead::Closed(end)),
            }
        }
    }

    /// 制御メッセージを 1 つ読む。終端なら `Closed` を返す
    pub async fn recv_message(&mut self) -> Result<StreamRead<ControlMessage>> {
        loop {
            if let Some(msg) = self.decoder.try_decode_message()? {
                return Ok(StreamRead::Value(msg));
            }
            match self.stream.receive_chunk().await? {
                RecvChunk::Data(data) => self.decoder.push(&data),
                RecvChunk::End(end) => return Ok(StreamRead::Closed(end)),
            }
        }
    }

    /// 受信方向へ STOP_SENDING を送出する
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): 受信方向の
    /// cancel は STOP_SENDING で行う。error code は §12.5 (Stream Reset Error Codes) から選ぶ。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    ///
    /// QMux 経路は QMux の接続へコマンドを渡すため非同期になる。
    pub async fn stop_sending(&mut self, error_code: u64) -> Result<()> {
        self.stream.stop_sending(error_code).await
    }
}

/// 対応 PUBLISH の受理を待つ FETCH_HEADER の上限件数
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams) により、
/// FILL_PARAMETERS 付き PUBLISH を送る publisher は初回 fill の fill fetch stream を開く。
/// PUBLISH の bidi stream と fill fetch stream の到着順序は保証されないため、PUBLISH の
/// 処理前に届いた初回 fill を保留する。保留は接続ごとの資源であり、PUBLISH を送らずに
/// fill だけを開き続ける peer で無制限に増えないよう件数の上限を設ける。
const MAX_PENDING_FILL_HEADERS: usize = 64;

/// 保留した FETCH_HEADER の期限 (ミリ秒)
///
/// 期限を過ぎた保留は stream を破棄して Session の会計を解放する。PUBLISH と初回 fill は
/// 同じ接続の別 stream であり、通常は制御メッセージ数往復の間に到達するため数秒で十分である。
const PENDING_FILL_HEADER_TIMEOUT_MS: u64 = 5_000;

/// 保留中の FETCH_HEADER の解決結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchHeaderResolution {
    /// PUBLISH の受理後に Session が FETCH_HEADER を受理した。entry の処理を続けてよい
    Accepted,
    /// 保留の期限・上限の超過、または PUBLISH の不受理により破棄した
    ///
    /// Session の会計は解放済みである。呼び出し側は stream の読み取りを打ち切る。
    Discarded,
}

/// [`DataPlaneHandle::recv_fetch_header`] の登録結果
#[derive(Debug)]
#[must_use = "Pending の場合は wait_fetch_header_registration で受理を待つ必要がある"]
pub enum FetchHeaderRegistration {
    /// Session が受理した。entry の処理を続けてよい
    Accepted,
    /// 対応する PUBLISH が未登録のため保留した。受理は
    /// [`DataPlaneHandle::wait_fetch_header_registration`] で待つ
    Pending(PendingFetchHeader),
    /// 保留の上限に達したため受理も保留もしない。Session の会計は解放済みである
    ///
    /// 呼び出し側は stream を破棄する (STOP_SENDING の送出と読み取りの打ち切り)。
    Rejected,
}

/// 対応 PUBLISH の受理待ちで保留した FETCH_HEADER の待機ハンドル
///
/// [`DataPlaneHandle::recv_fetch_header`] が保留を作ったときに返す。解決結果は
/// [`DataPlaneHandle::wait_fetch_header_registration`] で受け取る。
#[derive(Debug)]
#[must_use = "wait_fetch_header_registration で受理を待つ必要がある"]
pub struct PendingFetchHeader {
    /// 保留のキーである FETCH_HEADER の Request ID
    request_id: u64,
    /// fill fetch stream の stream id
    stream_id: DataStreamId,
    /// 保留の期限
    deadline: tokio::time::Instant,
    /// 解決結果の受信半
    receiver: oneshot::Receiver<FetchHeaderResolution>,
}

/// 対応 PUBLISH の受理待ちで保留している FETCH_HEADER の集合
///
/// 上限件数・期限・entry の集合は sans I/O な [`PendingFetchHeaders`] が管理する。この型は
/// その集合を共有ロック越しに保持し、transport 固有の解決結果の送信半と、tokio の時計から
/// `now_ms` を求めるための起点を持つ。
///
/// `DataPlaneHandle` (data plane の受信側) と `MoqtClient` (制御メッセージの受信側) の
/// 両方から更新する必要があるため `Arc<StdMutex<...>>` で共有する。状態の所有者を 1 タスクに
/// 寄せる mpsc 構成は、fill の到着と PUBLISH の受理という 2 つの独立した入力のどちらからも
/// 同じ保留集合を読み書きする必要があり、往復の遅延が保留の期限に影響するため採らない。
/// Session 自体も同じ粒度の `StdMutex` で共有しており、ロック中に await しない規則も揃える。
#[derive(Debug)]
struct PendingFillHeaders {
    /// 保留の状態 (上限件数・期限・entry) を管理する sans I/O の集合
    state: PendingFetchHeaders,
    /// 期限判定の起点
    ///
    /// tokio の時計を起点とする。`std::time::Instant` を起点にすると、`tokio::time::pause` /
    /// `advance` で時間を止めたテストの仮想時計と実時計が混ざるため、`tokio::time::Instant`
    /// 同士の差から経過ミリ秒を求める。
    start: tokio::time::Instant,
    /// Request ID → 解決結果の送信半
    ///
    /// `oneshot` は transport 固有の待機機構であり、ルートの sans I/O な集合には置かない。
    /// 保留の entry と同じロックで更新し、entry と送信半の対応がずれないようにする。
    senders: HashMap<u64, oneshot::Sender<FetchHeaderResolution>>,
}

impl PendingFillHeaders {
    /// 上限件数と期限を既定値で初期化する
    fn new() -> Self {
        Self {
            state: PendingFetchHeaders::new(
                MAX_PENDING_FILL_HEADERS,
                PENDING_FILL_HEADER_TIMEOUT_MS,
            ),
            start: tokio::time::Instant::now(),
            senders: HashMap::new(),
        }
    }

    /// 起点から現在までの経過ミリ秒
    ///
    /// tokio の時計を止めたテストでも同じ経過を観測できるよう、`tokio::time::Instant` 同士の
    /// 差を使う。経過ミリ秒が `u64` に収まらないのは現実的ではないが、期限判定を panic
    /// させないため飽和させる。
    fn now_ms(&self) -> u64 {
        let elapsed = tokio::time::Instant::now().saturating_duration_since(self.start);
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }
}

/// 保留集合のロックを取る
fn lock_pending_fill_headers(
    pending: &Arc<StdMutex<PendingFillHeaders>>,
) -> std::sync::MutexGuard<'_, PendingFillHeaders> {
    pending.lock().expect("pending fill headers mutex poisoned")
}

/// 保留した FETCH_HEADER を破棄し、Session の会計を解放する
///
/// `AwaitingHeader` の受信 data stream を Session から除去する
/// ([`Session::send_data_stream_stop_sending`])。これにより stream の open 数の会計と
/// DATA_STREAM_TIMEOUT の監視が残らない。
fn discard_pending_fill_header(
    data_plane: &DataPlaneHandle,
    entry: PendingFetchHeaderEntry,
    resolution: Option<oneshot::Sender<FetchHeaderResolution>>,
) {
    // Session が既に閉じている場合は会計も不要である。エラーは無視する。
    let _ =
        data_plane.with_session(|session| session.send_data_stream_stop_sending(entry.stream_id));
    // 待機側が既に期限超過で諦めている場合は送信できない。結果を捨てるだけでよい
    // (呼び出し側は会計の解放を済ませている)。
    if let Some(resolution) = resolution {
        let _ = resolution.send(FetchHeaderResolution::Discarded);
    }
}

/// PUBLISH が受理されたことを、対応する保留中の FETCH_HEADER へ通知する
///
/// 制御メッセージの処理側 (`MoqtClient::pump_once`) が PUBLISH を Session に受理させた
/// 直後に呼ぶ。保留のヘッダを Session へ再通知し、受理された場合だけ待機側へ
/// [`FetchHeaderResolution::Accepted`] を渡す。
///
/// PUBLISH を処理した後もまだ要求が登録されていない場合 (PUBLISH が REQUEST_ERROR で
/// 拒否された等) は、対応する subscription が存在しないため保留を破棄する。
fn resolve_pending_fill_header(data_plane: &DataPlaneHandle, publish_request_id: u64) {
    let (entry, resolution) = {
        let mut pending = lock_pending_fill_headers(&data_plane.pending_fill_headers);
        let entry = pending.state.resolve(publish_request_id);
        // entry と送信半は同じロック内で対で取り出す。entry が無ければ送信半も無い
        let resolution = if entry.is_some() {
            pending.senders.remove(&publish_request_id)
        } else {
            None
        };
        (entry, resolution)
    };
    let Some(entry) = entry else {
        return;
    };
    let result = data_plane
        .with_session(|session| session.recv_fetch_header(entry.stream_id, &entry.header));
    match result {
        Ok(FetchHeaderAcceptance::Accepted) => {
            if let Some(resolution) = resolution {
                // 待機側が期限超過で諦めている場合は送信できない。結果は捨てるだけでよい
                let _ = resolution.send(FetchHeaderResolution::Accepted);
            }
        }
        // PUBLISH の受理後も要求が未登録である。PUBLISH が拒否された等で fill の帰属先が
        // 存在しないため、保留を破棄して会計を解放する
        Ok(FetchHeaderAcceptance::RequestNotRegistered) => {
            discard_pending_fill_header(data_plane, entry, resolution);
        }
        // Session が closing へ遷移した。会計は Session の終了とともに不要になるが、
        // stream を残さないため同じ経路で破棄する
        Err(_) => discard_pending_fill_header(data_plane, entry, resolution),
    }
}

/// data stream から Session の data plane を駆動するためのハンドル
#[derive(Clone)]
pub struct DataPlaneHandle {
    session: Arc<StdMutex<Session>>,
    /// Session が指示した受信 data stream の STOP_SENDING
    stop_sending: Arc<StopSendingSignals>,
    /// 対応 PUBLISH の受理待ちで保留している FETCH_HEADER
    ///
    /// `MoqtClient` と共有する。PUBLISH の受理は制御メッセージの受信側で観測されるため、
    /// 同じ集合を両者から更新できる必要がある。
    pending_fill_headers: Arc<StdMutex<PendingFillHeaders>>,
    events_ready: Arc<Notify>,
}

impl DataPlaneHandle {
    fn new(
        session: Arc<StdMutex<Session>>,
        stop_sending: Arc<StopSendingSignals>,
        pending_fill_headers: Arc<StdMutex<PendingFillHeaders>>,
    ) -> Self {
        Self {
            session,
            stop_sending,
            pending_fill_headers,
            events_ready: Arc::new(Notify::new()),
        }
    }

    fn with_session<T>(&self, operation: impl FnOnce(&mut Session) -> T) -> T {
        let (result, has_events) = {
            let mut session = lock_session(&self.session);
            let result = operation(&mut session);
            (result, session.has_pending_events())
        };
        if has_events {
            // notify_one は受信待機の登録前でも許可を 1 つ保持する。キューの空を確認した直後に
            // 別タスクがイベントを追加しても、制御ドライバーは通信なしで再開できる。
            self.events_ready.notify_one();
        }
        result
    }

    /// Session が指示した STOP_SENDING を待つ
    ///
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes): open な subgroup stream で
    /// 新しい object header を待って timeout した場合、Session はセッションを閉じず
    /// [`SessionEvent::StopSendingDataStream`] を発行する。購読状態の削除
    /// (`Session::forget_subscription`、§9.9 (PUBLISH_DONE)) と subscriber 役 subscription への
    /// REQUEST_ERROR 送信 (§9.8 (PUBLISH)) でも同じイベントが発行される。受信タスクは
    /// `stream.receive_chunk()` と併せて本 future を select し、完了したら
    /// `transport::RecvStream::stop_sending` に本メソッドが返す error code を渡す。
    /// 既に指示済みの場合は即座に返る。
    pub async fn wait_data_stream_stop_sending(&self, stream_id: DataStreamId) -> u64 {
        self.stop_sending.wait(stream_id.0).await
    }

    /// 受信 data stream の STOP_SENDING 指示の登録を破棄する
    ///
    /// 受信タスクの読み取り終了時に呼ぶ。登録を残すと指示が出た stream 数に比例して
    /// メモリが増える。待機中のタスクがある間に呼ぶと、その待機は以後の指示を観測できないため、
    /// 読み取りを終えてから呼ぶこと。指示より先に読み取りが終わった stream では登録が残りうるが、
    /// その場合の `request` は新しい登録を作るだけで、既に終了した stream には影響しない。
    pub fn clear_data_stream_stop_sending(&self, stream_id: DataStreamId) {
        self.stop_sending.clear(stream_id.0);
    }

    /// subgroup stream open を Session に通知する
    pub fn send_subgroup_header(
        &self,
        stream_id: DataStreamId,
        request_id: u64,
        header: &SubgroupHeader,
    ) -> Result<()> {
        self.with_session(|session| {
            session
                .send_subgroup_header(stream_id, request_id, header)
                .map_err(|e| TransportError::Internal(format!("send_subgroup_header: {e}")))
        })
    }

    /// subgroup object を Session に通知し、フィルタ評価の結果を返す
    ///
    /// `SendRequestError::LocalFilterMismatch` (フィルタ不通過) と
    /// `SendRequestError::LocalSubgroupTimeout` (再送時の delivery timeout 超過) は `Skip`
    /// として返し、呼び出し側はワイヤ送信をスキップして処理を続ける。timeout 超過時は
    /// Session が `SessionEvent::ResetDataStream` (`STREAM_DELIVERY_TIMEOUT`) を発行しており、
    /// I/O 層が当該 stream を reset する。その他のエラーは伝播する。
    pub fn send_subgroup_object(
        &self,
        stream_id: DataStreamId,
        object_id: u64,
        properties_bytes: Option<&[u8]>,
    ) -> Result<ObjectFilterOutcome> {
        self.with_session(|session| {
            match session.send_subgroup_object(stream_id, object_id, properties_bytes) {
                Ok(()) => Ok(ObjectFilterOutcome::Pass),
                Err(
                    SendRequestError::LocalFilterMismatch | SendRequestError::LocalSubgroupTimeout,
                ) => Ok(ObjectFilterOutcome::Skip),
                Err(e) => Err(TransportError::Internal(format!(
                    "send_subgroup_object: {e}"
                ))),
            }
        })
    }

    /// Object Datagram 送信を Session に通知し、フィルタ評価の結果を返す
    ///
    /// `SendRequestError::LocalFilterMismatch` (フィルタ不通過) は `Skip` として返し、
    /// 呼び出し側はワイヤ送信をスキップする。その他のエラーは伝播する。
    ///
    /// `end_of_group` は Object Datagram の END_OF_GROUP bit に対応する
    /// (draft-ietf-moq-transport-23 §11.2.1 (Object Datagram))。
    pub fn send_object_datagram(
        &self,
        request_id: u64,
        group_id: u64,
        object_id: u64,
        properties_data: Option<Vec<u8>>,
        status: Option<u64>,
        end_of_group: bool,
    ) -> Result<ObjectFilterOutcome> {
        self.with_session(|session| {
            match session.send_object_datagram(
                request_id,
                group_id,
                object_id,
                properties_data,
                status,
                end_of_group,
            ) {
                Ok(()) => Ok(ObjectFilterOutcome::Pass),
                Err(SendRequestError::LocalFilterMismatch) => Ok(ObjectFilterOutcome::Skip),
                Err(e) => Err(TransportError::Internal(format!(
                    "send_object_datagram: {e}"
                ))),
            }
        })
    }

    /// uni data stream close を Session に通知する (publisher 側)
    pub fn send_data_stream_closed(
        &self,
        stream_id: DataStreamId,
        end: RequestStreamEnd,
    ) -> Result<()> {
        self.with_session(|session| {
            session
                .send_data_stream_closed(stream_id, end)
                .map_err(|e| TransportError::Internal(format!("send_data_stream_closed: {e}")))
        })
    }

    /// FETCH 応答用 uni stream の open を Session に通知する (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §11.4.1 (Fetch Header): FETCH_OK を返した publisher は
    /// 要求の Request ID を載せた FETCH_HEADER で応答 stream を開く。
    pub fn send_fetch_header(&self, stream_id: DataStreamId, request_id: u64) -> Result<()> {
        self.with_session(|session| {
            session
                .send_fetch_header(stream_id, request_id)
                .map_err(|e| TransportError::Internal(format!("send_fetch_header: {e}")))
        })
    }

    /// fill fetch stream の open を Session に通知する (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §11.4.1 (Fetch Header):
    /// `SessionEvent::OpenFillFetchStream` を受けた publisher は uni stream を開き、起因
    /// メッセージの Request ID を載せた FETCH_HEADER を書く。`fill_request_id` には
    /// FETCH_HEADER に載せた値 (= `SessionEvent::OpenFillFetchStream::request_id`) を渡す。
    pub fn send_fill_fetch_header(
        &self,
        stream_id: DataStreamId,
        fill_request_id: u64,
    ) -> Result<()> {
        self.with_session(|session| {
            session
                .send_fill_fetch_header(stream_id, fill_request_id)
                .map_err(|e| TransportError::Internal(format!("send_fill_fetch_header: {e}")))
        })
    }

    /// FETCH 応答 stream 上の Object 送信を Session に通知する (publisher 側)
    ///
    /// `location` は要求範囲の検証に使う (draft-ietf-moq-transport-23 §3.3.1)。
    /// 範囲外なら `LocalFilterMismatch` 由来のエラーになる。
    pub fn send_fetch_object(&self, stream_id: DataStreamId, location: &Location) -> Result<()> {
        self.with_session(|session| {
            session
                .send_fetch_object(stream_id, location)
                .map_err(|e| TransportError::Internal(format!("send_fetch_object: {e}")))
        })
    }

    /// FETCH 応答 stream 上の End of Range 送信を Session に通知する (publisher 側)
    ///
    /// End of Range は Object ではないため Location 検証は行わない
    /// (draft-ietf-moq-transport-23 §11.4.2 (End of Range))。
    pub fn send_fetch_end_of_range(&self, stream_id: DataStreamId) -> Result<()> {
        self.with_session(|session| {
            session
                .send_fetch_end_of_range(stream_id)
                .map_err(|e| TransportError::Internal(format!("send_fetch_end_of_range: {e}")))
        })
    }

    /// FETCH 応答 stream の終端を Session に通知する (publisher 側)
    pub fn send_fetch_data_stream_closed(&self, stream_id: DataStreamId) -> Result<()> {
        self.with_session(|session| {
            session
                .send_fetch_data_stream_closed(stream_id)
                .map_err(|e| {
                    TransportError::Internal(format!("send_fetch_data_stream_closed: {e}"))
                })
        })
    }

    /// uni data stream の type を Session に通知する (subscriber 側)
    pub fn recv_data_stream_type(&self, stream_id: DataStreamId, stream_type: u64) -> Result<()> {
        self.with_session(
            |session| match session.recv_data_stream_type(stream_id, stream_type) {
                Ok(_) => Ok(()),
                Err(RecvDataStreamError::BeforeSessionEstablished) => {
                    Err(TransportError::Internal(
                        "data stream arrived before session established".to_string(),
                    ))
                }
                Err(RecvDataStreamError::InvalidInput(e) | RecvDataStreamError::Session(e)) => Err(
                    TransportError::Internal(format!("recv_data_stream_type: {e}")),
                ),
            },
        )
    }

    /// subgroup header を Session に通知する (subscriber 側)
    pub fn recv_subgroup_header(
        &self,
        stream_id: DataStreamId,
        header: &SubgroupHeader,
    ) -> Result<TrackDataAcceptance> {
        self.with_session(|session| {
            session
                .recv_subgroup_header(stream_id, header)
                .map_err(|e| TransportError::Internal(format!("recv_subgroup_header: {e}")))
        })
    }

    /// subgroup object を Session に通知する (subscriber 側)
    ///
    /// 戻り値は帰属判定 (`Accepted` / `FilteredOut` / `Discarded`)。`FilteredOut` /
    /// `Discarded` の object も wire 上は payload を持つため、呼び出し側は payload を
    /// 読み出して消費する。header 受理済み stream では `UnknownTrackAlias` を返さない。
    pub fn recv_subgroup_object(
        &self,
        stream_id: DataStreamId,
        object: &DecodedSubgroupObject,
    ) -> Result<TrackDataAcceptance> {
        self.with_session(|session| {
            session
                .recv_subgroup_object(stream_id, object)
                .map_err(|e| TransportError::Internal(format!("recv_subgroup_object: {e}")))
        })
    }

    /// fetch header を Session に通知する (subscriber 側)
    ///
    /// draft-ietf-moq-transport-23 §11.4.1 (Fetch Header) / §3.4.1 (Opening and Closing Fill
    /// Fetch Streams): FETCH_HEADER の Request ID は FETCH の応答なら FETCH の Request ID、
    /// fill fetch stream なら起因メッセージ (SUBSCRIBE / PUBLISH / REQUEST_UPDATE) の
    /// Request ID である。FILL_PARAMETERS 付き PUBLISH を送った publisher は初回 fill の
    /// fill fetch stream を開くが、PUBLISH の bidi stream と fill fetch stream の到着順序は
    /// 保証されないため、Session が「要求が未登録」を返す場合がある。
    ///
    /// その場合は decode 済みヘッダを Request ID をキーに上限 (64 件)・期限 (5 秒) 付きで保留し、
    /// [`FetchHeaderRegistration::Pending`] を返す。呼び出し側は
    /// [`Self::wait_fetch_header_registration`] で受理を待ち、受理された場合だけ entry の
    /// 処理へ進む。期限・上限を超えた場合は stream を破棄して Session の会計を解放する
    /// (呼び出し側は stream の読み取りを打ち切る)。
    ///
    /// 保留の判定と挿入は pending ロックで原子化し、挿入後にも Session へ再通知する。判定と
    /// 挿入の間に制御メッセージの処理側が PUBLISH を受理して
    /// [`Self::notify_publish_accepted`] を呼んでも、先着した fill を取りこぼさないためである。
    pub fn recv_fetch_header(
        &self,
        stream_id: DataStreamId,
        header: &FetchHeader,
    ) -> Result<FetchHeaderRegistration> {
        // 期限切れの保留を先に片付ける。待機側が期限を観測できないまま (タスクが停止した等)
        // 残った保留で会計とメモリが残らないようにする。entry の状態はルートの
        // `PendingFetchHeaders` が持ち、transport は対になる送信半を取り出して破棄する
        let expired = {
            let mut pending = lock_pending_fill_headers(&self.pending_fill_headers);
            let now_ms = pending.now_ms();
            let expired = pending.state.take_expired(now_ms);
            expired
                .into_iter()
                .map(|entry| {
                    let resolution = pending.senders.remove(&entry.header.request_id);
                    (entry, resolution)
                })
                .collect::<Vec<_>>()
        };
        for (entry, resolution) in expired {
            discard_pending_fill_header(self, entry, resolution);
        }
        let acceptance = self
            .with_session(|session| session.recv_fetch_header(stream_id, header))
            .map_err(|e| TransportError::Internal(format!("recv_fetch_header: {e}")))?;
        if acceptance == FetchHeaderAcceptance::Accepted {
            return Ok(FetchHeaderRegistration::Accepted);
        }
        // 保留の判定と挿入を原子化する。上の Session 判定が「要求が未登録」を返してから
        // 保留表へ挿入するまでの間に、制御メッセージの処理側が PUBLISH を受理して
        // [`resolve_pending_fill_header`] を呼ぶと、保留表に entry が無いため通知が
        // 取りこぼされ、先着した fill が期限切れまで誰にも解決されない。pending ロックを
        // 保持したまま挿入し、その後に Session へ再通知することで、この競合を塞ぐ。
        // pending ロック → Session ロックの順序は既存の discard 経路と同じであり、
        // 逆順 (Session → pending) に取る経路は無いため deadlock しない。
        let mut pending = lock_pending_fill_headers(&self.pending_fill_headers);
        // 同じ Request ID の保留が既にある場合 (peer が同じ要求に対して 2 本目を開いた) は、
        // 古い方を破棄する。Request ID をキーに 1 件だけ保持するため、後着を残す。古い entry の
        // stream を Session の会計からも外すため、挿入前に取り出す
        if let Some(old) = pending.state.resolve(header.request_id) {
            let old_resolution = pending.senders.remove(&header.request_id);
            discard_pending_fill_header(self, old, old_resolution);
        }
        let now_ms = pending.now_ms();
        if let Err(rejected) = pending.state.insert(now_ms, stream_id, header.clone()) {
            drop(pending);
            // 上限超過。保留せずに会計だけ解放し、呼び出し側に破棄させる。返った entry は
            // 集合に加わっていないため、その stream をそのまま解放する
            let _ = self
                .with_session(|session| session.send_data_stream_stop_sending(rejected.stream_id));
            return Ok(FetchHeaderRegistration::Rejected);
        }
        let (resolution, receiver) = oneshot::channel();
        pending.senders.insert(header.request_id, resolution);
        // 待機側のタイムアウトもルートが持つ期限に揃える。保留の期限を 2 箇所で計算すると、
        // 期限切れの判定 (ルート) と待機の打ち切り (transport) がずれるためである
        let deadline_ms = pending
            .state
            .get(header.request_id)
            .map(|entry| entry.deadline_ms)
            .expect("entry inserted just above");
        let deadline = pending.start + Duration::from_millis(deadline_ms);
        // 挿入後に Session へ再通知する。挿入までに PUBLISH が受理されていれば、ここで
        // FETCH_HEADER が受理されて保留は不要になる (受理されずに通知だけが先に走った
        // 場合も、この再通知が拾う)。再通知の結果を受け取るまで pending ロックを保持する
        // ため、通知側は「保留を解決する」か「保留がまだ無いので何もしない」のどちらか
        // になり、両者の間で entry が取り残されることはない。
        let retry = self.with_session(|session| session.recv_fetch_header(stream_id, header));
        match retry {
            Ok(FetchHeaderAcceptance::Accepted) => {
                // Session が受理したため保留は不要である。待機側は作らない
                pending.state.resolve(header.request_id);
                let _ = pending.senders.remove(&header.request_id);
                Ok(FetchHeaderRegistration::Accepted)
            }
            Ok(FetchHeaderAcceptance::RequestNotRegistered) => {
                drop(pending);
                Ok(FetchHeaderRegistration::Pending(PendingFetchHeader {
                    request_id: header.request_id,
                    stream_id,
                    deadline,
                    receiver,
                }))
            }
            Err(e) => {
                // Session が closing へ遷移した。保留は解決されないため取り下げる
                pending.state.resolve(header.request_id);
                let _ = pending.senders.remove(&header.request_id);
                Err(TransportError::Internal(format!("recv_fetch_header: {e}")))
            }
        }
    }

    /// 保留した FETCH_HEADER が受理されるまで待つ
    ///
    /// [`FetchHeaderRegistration::Pending`] を受け取った直後に呼ぶ。PUBLISH が受理されて
    /// Session が FETCH_HEADER を受理した場合は [`FetchHeaderResolution::Accepted`] を返し、
    /// 呼び出し側は entry の処理へ進む。
    ///
    /// 期限 (5 秒) を過ぎても受理されなかった場合は、保留を破棄し Session の会計を解放して
    /// [`FetchHeaderResolution::Discarded`] を返す。呼び出し側は stream の読み取りを打ち切る。
    pub async fn wait_fetch_header_registration(
        &self,
        pending: PendingFetchHeader,
    ) -> FetchHeaderResolution {
        let PendingFetchHeader {
            request_id,
            stream_id,
            deadline,
            mut receiver,
        } = pending;
        match tokio::time::timeout_at(deadline, &mut receiver).await {
            Ok(Ok(resolution)) => return resolution,
            // 送信半が解決を通知せずに破棄された。保留は既に失われている
            Ok(Err(_)) => return FetchHeaderResolution::Discarded,
            // 期限到達
            Err(_) => {}
        }
        // 期限到達と PUBLISH の受理が競合した場合は、送信済みの解決結果を優先する
        if let Ok(resolution) = receiver.try_recv() {
            return resolution;
        }
        // 保留を取り出せた場合だけ表から外す。取り出せない場合は `notify_publish_accepted` 側が
        // 取り出して処理中であり、その結果は使わない (呼び出し側は stream を破棄する)。
        // 同じ Request ID の後着 fill で置き換えられている場合は、その entry を消さないよう
        // stream id を確認する
        {
            let mut pending = lock_pending_fill_headers(&self.pending_fill_headers);
            let is_own = pending
                .state
                .get(request_id)
                .is_some_and(|entry| entry.stream_id == stream_id);
            if is_own {
                // 待機する entry と送信半を表から外す。送信半を残すと解決されない送信半が
                // セッション終了まで溜まる
                pending.state.resolve(request_id);
                let _ = pending.senders.remove(&request_id);
            }
        }
        // Session の会計を解放する。未登録なら no-op であり、競合して解決側が受理済みでも
        // fill fetch stream の会計と DATA_STREAM_TIMEOUT の監視が戻る。逆にここが先に通った
        // 場合、解決側の再通知は未知 stream id のエラーとなり受理されない (セッションは閉じない)
        {
            let _ = self.with_session(|session| session.send_data_stream_stop_sending(stream_id));
        }
        FetchHeaderResolution::Discarded
    }

    /// PUBLISH が受理されたことを保留中の FETCH_HEADER へ通知する
    ///
    /// 制御メッセージの処理側が PUBLISH を Session に受理させた直後に呼ぶ。この crate では
    /// `MoqtClient` の受信ループが呼ぶ。呼び出し側 (アプリ) が独自に制御メッセージを
    /// 処理する場合は、PUBLISH の受理後にも同じく呼ぶ必要がある。
    pub fn notify_publish_accepted(&self, publish_request_id: u64) {
        resolve_pending_fill_header(self, publish_request_id);
    }

    /// fetch entry を Session に通知する (subscriber 側)
    ///
    /// `entry` は `FetchStreamDecoder::try_decode_entry` が返したデコード済みの値である。
    /// Location の解決はデコード時に行われ、Session が Gap と不存在区間の意味判定を行う。
    /// data stream の activity 更新 (DATA_STREAM_TIMEOUT の対象) は tick 実行後のみ行われ、
    /// 最初の tick 前 (受信開始直後) に呼んでも更新されない (時刻の起点が無いため)。
    pub fn recv_fetch_entry(
        &self,
        stream_id: DataStreamId,
        entry: &DecodedFetchEntry,
    ) -> Result<()> {
        self.with_session(|session| {
            session
                .recv_fetch_entry(stream_id, entry)
                .map_err(|e| TransportError::Internal(format!("recv_fetch_entry: {e}")))
        })
    }

    /// uni data stream close を Session に通知する (subscriber 側)
    pub fn recv_data_stream_closed(
        &self,
        stream_id: DataStreamId,
        end: RequestStreamEnd,
    ) -> Result<()> {
        self.with_session(|session| {
            session
                .recv_data_stream_closed(stream_id, end)
                .map_err(|e| TransportError::Internal(format!("recv_data_stream_closed: {e}")))
        })
    }

    /// Object のシリアライズ途中で FIN が届いたことを Session に通知する (subscriber 側)
    ///
    /// draft-ietf-moq-transport-23 §11.3 (Subgroup Streams): "If a stream ends gracefully
    /// (i.e., the stream terminates with a FIN) in the middle of a serialized Object, the
    /// receiver SHOULD close the session with TRUNCATED_OBJECT." 破棄対象の stream では
    /// Session が no-op で吸収する。
    pub fn report_mid_object_fin(&self, stream_id: DataStreamId) -> Result<()> {
        self.with_session(|session| {
            session
                .report_mid_object_fin(stream_id)
                .map_err(|e| TransportError::Internal(format!("report_mid_object_fin: {e}")))
        })
    }

    /// data stream へ STOP_SENDING を送信する (subscriber 側)
    pub fn send_data_stream_stop_sending(&self, stream_id: DataStreamId) -> Result<()> {
        self.with_session(|session| {
            session
                .send_data_stream_stop_sending(stream_id)
                .map_err(|e| {
                    TransportError::Internal(format!("send_data_stream_stop_sending: {e}"))
                })
        })
    }

    /// FETCH データストリームの終端を Session に通知する (subscriber 側)
    pub fn recv_fetch_data_stream_closed(
        &self,
        request_id: u64,
        end: RequestStreamEnd,
    ) -> Result<()> {
        self.with_session(|session| {
            session
                .recv_fetch_data_stream_closed(request_id, end)
                .map_err(|e| {
                    TransportError::Internal(format!("recv_fetch_data_stream_closed: {e}"))
                })
        })
    }

    /// 受信 datagram を Session に渡す (subscriber 側)
    ///
    /// type 分岐は Session が行う。未知 type は draft-ietf-moq-transport-23 §11 (Data Streams and Datagrams) に従い
    /// セッションクローズになるため、I/O 層は decode せずそのまま渡す。
    pub fn recv_datagram(&self, raw: &[u8]) -> Result<DatagramAcceptance> {
        self.with_session(|session| {
            session
                .recv_datagram(raw)
                .map_err(|e| TransportError::Internal(format!("recv_datagram: {e}")))
        })
    }
}

/// publisher / subscriber 共通の MOQT クライアント (Session ドライバ)
pub struct MoqtClient {
    /// URL の MSF fragment (`#msf:...&cat=...`) から取り出した認可トークン
    ///
    /// 既存 API の PUBLISH / PUBLISH_NAMESPACE / SUBSCRIBE / FETCH / REQUEST_UPDATE には
    /// [`with_auth_parameters`] がこの一覧をすべて載せる。明示トークン API
    /// (`subscribe_track_with_parameters_and_auth_tokens` /
    /// `fetch_with_parameters_and_auth_tokens` /
    /// `send_request_update_with_parameters_and_auth_tokens`) はこの一覧を使わず、
    /// 呼び出し側が指定したトークンだけを載せる。SETUP に載せる分はここではなく、
    /// `establish_*` の `cat_tokens` 引数から
    /// `shiguredo_moqt::parameter::build_client_setup_options` が別に組み立てる。
    auth_tokens: Vec<AuthorizationToken>,
    /// `tick` / `tick_now` の時刻起点
    ///
    /// Session の deadline は単調増加ミリ秒で管理される。クライアントごとに起点を持ち、
    /// 受信待ちの内部ループでも `tick_now` を呼べるようにする。
    tick_epoch: Instant,
    /// WebTransport セッションの drain 状態 (QUIC / QMux では `None`)
    ///
    /// HTTP/3 / HTTP/2 の GOAWAY や WT_DRAIN_SESSION を契機に `Draining` へ遷移する。
    /// アプリはこの変化を観測し、MOQT の GOAWAY より先に移行を始められる。
    wt_session_state: Option<watch::Receiver<crate::webtransport::WtSessionState>>,
    session: Arc<StdMutex<Session>>,
    handle: StreamHandle,
    data_plane: DataPlaneHandle,
    /// 処理開始時に所有権を移す間を除いて、常にドライバーか実行中の処理を保持する。
    driver: Option<DriverSlot>,
    /// 同期待機中に届いた REQUEST_UPDATE へクライアントが REQUEST_OK を返すかどうか
    acknowledge_request_updates_while_waiting: bool,
}

/// アプリが待機を中断しても、確定済み I/O を保持するスロット
// ドライバーを Box に入れ、処理開始・完了ごとに台帳の全フィールドを移動させない。
enum DriverSlot {
    Idle(Box<SessionDriver>),
    Working(DriverFuture),
}

type DriverFuture = Pin<Box<dyn Future<Output = (Box<SessionDriver>, Result<()>)> + Send + Sync>>;

/// 受信を待つ段階と、その入力に対する処理を始める段階を分ける
// mpsc の recv はキャンセル安全だが、取り出したメッセージの処理は中断できない。
enum DriverInput {
    Control(Option<ControlIncoming>),
    Bidi(Option<BidiMessage>),
    StopSending(Option<StopSendingObserved>),
    /// WebTransport セッションが終了状態へ遷移した (drain では通知しない)
    WtSessionTerminated,
    LocalEvents,
}

/// 制御ストリーム、要求ストリーム、終了処理の I/O 資源を単独で所有する
struct SessionDriver {
    session: Arc<StdMutex<Session>>,
    /// 自側が受信を許容する制御メッセージ本文の最大長 (バイト)
    ///
    /// SETUP 交換時に `Session::local_max_control_message_size` から確定する
    /// (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE))。request stream 用の
    /// [`ControlStream`] を作るたびに Session のロックを取らずに済むよう保持する。
    max_control_message_size: u64,
    control_send: SendStream,
    handle: StreamHandle,
    bidi_sends: HashMap<u64, SendStream>,
    /// bidi 受信タスクへ STOP_SENDING の送出を依頼するチャネル (request_id 単位、値は error code と完了通知)
    bidi_stop_txs: HashMap<u64, mpsc::Sender<StopSendingCommand>>,
    closed_request_streams: HashSet<u64>,
    /// peer の STOP_SENDING の観測 (transport のストリーム ID と wire のエラーコード)
    ///
    /// 接続確立時に受け取る。`pump_once` が受信し、該当する送信ストリームの終端として扱う。
    /// QUIC 直接接続 / WebTransport over HTTP/3 / WebTransport over HTTP/2 のいずれも
    /// 観測経路を持ち、wt-h2 は driver が受信した capsule をそのまま流す。
    stop_sending_rx: Option<StopSendingReceiver>,
    data_plane: DataPlaneHandle,
    /// FETCH 応答用 uni stream の stream id → request_id
    ///
    /// `Session::fetch_stop_sending_received` は request_id を要求するため、peer の
    /// STOP_SENDING を受信したときに stream id から対象 FETCH を引き当てるための台帳である。
    /// `send_fetch_response` が登録し、request の回収 (`forget_ready_requests` と
    /// `finish_forgotten`) で破棄する。
    outgoing_fetch_streams: HashMap<u64, u64>,
    /// peer から届いた未処理の要求 (relay が転送した SUBSCRIBE / FETCH など)
    incoming_requests: VecDeque<IncomingRequest>,
    /// peer から届いた未処理の REQUEST_UPDATE
    incoming_updates: VecDeque<IncomingRequestUpdate>,
    /// 応答を待たずに送った PUBLISH の Request ID
    ///
    /// `SessionEvent::RequestOkReceived` は通常はアプリへ配送しないが、この集合に含まれる
    /// Request ID の最初の `RequestOkReceived` だけを配送する。`send_publish_track` が
    /// 登録し、PUBLISH_OK / REQUEST_ERROR / 終端 / close で取り除く。
    async_publish_requests: HashSet<u64>,
    /// drain_events が Session から取り出した notable イベント
    ///
    /// `drain_events` は受信メッセージを契機に生成されたイベントも一緒に poll するため、
    /// アプリが観測するイベントをその場で捨てないようここへ移す。
    notable_events: VecDeque<SessionEvent>,
    control_rx: mpsc::Receiver<ControlIncoming>,
    bidi_tx: mpsc::Sender<BidiMessage>,
    bidi_rx: mpsc::Receiver<BidiMessage>,
    /// WebTransport セッションの終了を直接待つための receiver (QUIC / QMux では `None`)
    ///
    /// `WT_CLOSE_SESSION` の終了コードと理由は制御ストリームの終端より先に観測できる。
    /// セッション状態の変化を直接待つことで、制御ストリームの RESET_STREAM が先に届く
    /// 順序でも終了コードを失わない。終了を 1 度処理したら `None` にして待機を止める。
    wt_session_state: Option<watch::Receiver<crate::webtransport::WtSessionState>>,
    task_monitor: tokio_metrics::TaskMonitor,
}

/// アプリ (`next_event`) が観測する notable イベントか
///
/// `drain_events` はアプリより先に `Session` のイベントを poll し、配送対象のイベントを
/// 配送キュー (`notable_events`) へ積む。`next_event` はこのキューから取り出すため、
/// 配送対象から漏れたイベントはアプリへ届かない。
///
/// 配送対象の判定は `drain_events` の arm の列挙が行う。この述語は同じ集合を表し、
/// 通常の notable / 非配送の arm が debug ビルドで一致を検査する (`CloseSession` /
/// `PeerClosed` は専用 arm で配送するため、単体テストで notable であることを固定する)。
/// `RequestOkReceived` は固定の配送対象ではないが、`send_publish_track` が登録した
/// Request ID の最初の 1 件だけを `drain_events` の専用 arm が配送する。
/// variant を追加するときは arm の列挙とこの述語の両方を更新する (リリースビルドでは
/// arm の debug_assert は実行されない)。
fn is_notable_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::GoawayReceived { .. }
            | SessionEvent::GoawayDrainReady
            | SessionEvent::CloseSession(_)
            | SessionEvent::PeerClosed(_)
            | SessionEvent::PublishDoneReceived { .. }
            // Malformed Track の検出による request の cancel は、draft §12.1 がアプリへの
            // エラー通知を SHOULD とする終端である。Session は該当 Track の購読と FETCH を
            // cancel 済みであり、アプリが後始末や再購読を判断できるよう配送する。
            // 自側 cancel など、アプリが後始末する必要のない終端理由は配送しない
            | SessionEvent::RequestTerminated {
                reason: TerminationReason::MalformedTrack { .. },
                ..
            }
            // peer が request stream を FIN / RESET_STREAM で終端した場合、購読者側の
            // アプリは当該購読を終端して後始末する必要がある (draft-ietf-moq-transport-23
            // §6.4.2.3 (Request Cancellation and Rejection))。配送しないと、購読状態を
            // 保持したまま次の Object 送出で失敗するまで終端を検知できない
            | SessionEvent::RequestTerminated {
                reason: TerminationReason::PeerStreamFin | TerminationReason::PeerStreamReset { .. },
                kind: RequestKind::Subscribe | RequestKind::Publish,
                ..
            }
            // ResetDataStream は「I/O 層が当該 uni data stream を RESET_STREAM で閉じる」指示であり、
            // ワイヤを閉じるのも Session へ終端を通知するのも I/O 層 (example) の責務である。
            // ここで捨てると保留 PUBLISH_DONE の flush 条件が満たされないため、アプリへ届ける
            | SessionEvent::ResetDataStream { .. }
            // OpenFillFetchStream は「FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE を
            // 処理した publisher、または FILL_PARAMETERS 付き PUBLISH を送る publisher が
            // uni stream を開く」指示である (draft-ietf-moq-transport-23 §3.4.1 (Opening and
            // Closing Fill Fetch Streams))。stream を開いて FETCH_HEADER と fill range の
            // Object を書くのは I/O 層 (example) の責務であり、ここで捨てると fill に
            // 応答できないため、アプリへ届ける
            | SessionEvent::OpenFillFetchStream { .. }
            // FetchOkReceived は自側が FETCH を発行したときの初回応答である
            // (draft-ietf-moq-transport-23 §3.2 (Fetch) / §9.3 (REQUEST_OK))。応答範囲の
            // 終端はアプリが応答 stream を読む範囲の決定に使うため、アプリへ届ける
            | SessionEvent::FetchOkReceived { .. }
            // TrackStatusUnsupported は自側が送った TRACK_STATUS への応答が未知の
            // Mandatory Track Property を含むことを示す
            // (draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track Properties))。
            // 未対応の型はアプリが Track を利用しない判断に使うため、アプリへ届ける
            | SessionEvent::TrackStatusUnsupported { .. }
            // RequestErrorReceived は自側が送った request (FETCH / SUBSCRIBE / PUBLISH /
            // TRACK_STATUS / REQUEST_UPDATE) の拒否である (draft-ietf-moq-transport-23 §9.4
            // (REQUEST_ERROR))。Retry Interval と Error Details (REDIRECT を含む) は再試行や
            // 代替の判断材料であり、FETCH の拒否は他の経路では観測できないため、アプリへ届ける
            | SessionEvent::RequestErrorReceived { .. }
            // namespace 発見・告知系の受信イベントは、アプリが応答や購読の判断に使う
            // (draft-ietf-moq-transport-23 §4 (Namespace Discovery))
            | SessionEvent::PublishNamespaceReceived { .. }
            | SessionEvent::SubscribeNamespaceReceived { .. }
            | SessionEvent::SubscribeTracksReceived { .. }
            | SessionEvent::SubscribeTracksUpdated { .. }
            | SessionEvent::SubscribeTracksTerminated { .. }
            | SessionEvent::NamespaceReceived { .. }
            | SessionEvent::NamespaceDoneReceived { .. }
            | SessionEvent::PublishSkippedReceived { .. }
    )
}

/// transport のエラーが peer 起点のセッション終了コードを運んでいるかを取り出す
///
/// native QUIC はストリーム受信 / 受理 API のエラーに `CONNECTION_CLOSE` の
/// application error code を載せる ([`TransportError::PeerSessionClosed`])。
/// 理由は tobi-quic の公開 API から取得できないため空文字列になる。
/// WebTransport 経路はこの variant を使わず、[`StreamHandle::peer_session_close`] で
/// `WT_CLOSE_SESSION` の終了コードと理由を取得する。
fn peer_session_close_from_error(error: &TransportError) -> Option<PeerSessionClose> {
    match error {
        TransportError::PeerSessionClosed { error_code } => Some(PeerSessionClose {
            code: *error_code,
            reason: String::new(),
        }),
        _ => None,
    }
}

/// `SessionEvent::SendOnStream` の処理方法
///
/// 送信半がある場合は、メッセージと必要な FIN の送出を試みる。FIN が失敗した場合は、
/// 以降の処理でも送信半を参照できるよう台帳に残す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendOnStreamStep {
    /// 送信半が台帳に無い。encode も送信もしない
    Skip,
    /// 送信半がある。encode して送信し、`fin` が真なら送信の完了後に FIN する。台帳からの
    /// 取り出しは FIN が成功したときだけ行う ([`MoqtClient::next_event`] の doc を参照)
    Send {
        /// 送信の完了後に FIN するか (library の `SessionEvent::SendOnStream` の `fin` に対応)
        fin: bool,
    },
}

/// `SessionEvent::SendOnStream` の処理方法を決める
///
/// 送信半が台帳にあるかと `fin` だけで決まる純関数にする。判定が `Skip` のときは encode も
/// 送信もしないため、送信半が無い request への送信で example を停止させない。
/// 送信の完了後に台帳から取り出すのは `fin` のときだけである。
fn plan_send_on_stream(send_present: bool, fin: bool) -> SendOnStreamStep {
    if send_present {
        SendOnStreamStep::Send { fin }
    } else {
        SendOnStreamStep::Skip
    }
}

/// peer 起点の bidi request stream の終端を Session へ通知済みの記録
///
/// WebTransport セッションの終了を待つ
///
/// QUIC 直接接続と QMux は WebTransport のセッションを持たないため、完了しない future を
/// 返す (他の受信経路だけで駆動する)。
async fn wait_wt_session_terminated(
    state: &mut Option<watch::Receiver<crate::webtransport::WtSessionState>>,
) {
    match state {
        Some(state) => crate::webtransport::wait_until_terminated(state).await,
        None => std::future::pending().await,
    }
}

/// `Session` を排他ロックして取り出す
///
/// `Session` は sans-I/O な状態機械で、control / bidi / data plane の複数の非同期タスクから
/// 共有される。各操作は await をまたがず短時間で完結するため、チャネルで単一所有者へ
/// 操作を依頼する構成より `Mutex` の方が状態の一貫性を保ったまま構成を単純にできる。
fn lock_session(session: &Arc<StdMutex<Session>>) -> std::sync::MutexGuard<'_, Session> {
    session.lock().expect("session mutex poisoned")
}

/// 制御ストリームの受信 task を起動する
fn spawn_control_recv_task(
    mut stream: ControlStream,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> (mpsc::Receiver<ControlIncoming>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<ControlIncoming>(16);
    let handle = tokio::spawn(task_monitor.clone().instrument(async move {
        loop {
            match stream.recv_message().await {
                Ok(message) => {
                    let is_closed = matches!(message, StreamRead::Closed(_));
                    if tx.send(Ok(message)).await.is_err() || is_closed {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    }));
    (rx, handle)
}

/// bidi request stream の受信 task を起動する
///
/// メインループから停止指示 (`mpsc`) を受けると、受信半に STOP_SENDING を送出し、
/// その結果を `ack` で返して終了する。
fn spawn_bidi_recv_task(
    request_id: u64,
    mut stream: ControlStream,
    tx: mpsc::Sender<BidiMessage>,
    mut stop_rx: mpsc::Receiver<StopSendingCommand>,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(task_monitor.clone().instrument(async move {
        loop {
            tokio::select! {
                biased;
                command = stop_rx.recv() => {
                    // 停止指示を受けたら受信半に STOP_SENDING を送出し、結果を依頼元へ返す
                    if let Some(command) = command {
                        let result = stream.stop_sending(command.error_code).await;
                        let _ = command.ack.send(result);
                    }
                    break;
                }
                message = stream.recv_message() => {
                    match message {
                        Ok(message) => {
                            let is_closed = matches!(message, StreamRead::Closed(_));
                            if tx.send(BidiMessage::Response(request_id, Ok(message))).await.is_err() || is_closed {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(BidiMessage::Response(request_id, Err(e))).await;
                            break;
                        }
                    }
                }
            }
        }
    }))
}

/// peer (MOQT relay) が開始する bidi request stream を受け入れる task を起動する
///
/// relay は subscriber の SUBSCRIBE / FETCH を publisher 側 session の新しい
/// request stream として転送する (draft-ietf-moq-transport-23 §6.3 (Session initialization))。
/// ストリームごとに reader task を起こし、decode できる先頭メッセージを
/// [`BidiMessage::PeerRequest`] (本実装が扱う 4 種類) または [`BidiMessage::PeerRequestRejected`]
/// (それ以外) としてメインループへ渡す。decode できない先頭メッセージは
/// [`BidiMessage::PeerRequestError`] として渡す。以降のメッセージは、先頭メッセージをアプリへ
/// 渡したストリームでは通常の bidi メッセージと同じ経路で流し、拒否したストリームでは Session が
/// 受理していないため読み捨て、終端を [`BidiMessage::RejectedRequestStreamClosed`] として渡す。
fn spawn_peer_bidi_accept_task(
    mut acceptor: BidiStreamAcceptor,
    tx: mpsc::Sender<BidiMessage>,
    max_control_message_size: u64,
    task_monitor: &tokio_metrics::TaskMonitor,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(task_monitor.clone().instrument(async move {
        loop {
            let pair = match acceptor.accept_bidi_stream().await {
                Ok(Some(pair)) => pair,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("Failed to accept peer bidi stream: {e}");
                    break;
                }
            };
            let (send, recv) = pair;
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut stream = ControlStream::new(recv, max_control_message_size);
                // 先頭メッセージが request の開始メッセージである
                let first = match stream.recv_message().await {
                    Ok(StreamRead::Value(message)) => message,
                    Ok(StreamRead::Closed(_)) => return,
                    Err(e) => {
                        // decode 失敗は warn ログで破棄せず main ループへ伝える
                        // (破棄すると §8.3 / §8.9 が MUST とするセッション終了を果たせない)
                        tracing::warn!("Failed to read peer request start message: {e}");
                        let _ = tx.send(BidiMessage::PeerRequestError(e)).await;
                        return;
                    }
                };
                // アプリへ渡すのは本実装が扱う 4 種類だけにする。§6.3 (Session initialization) の
                // 7 種類判定と、未対応 request の拒否 / 7 種類以外のセッション終了は Session が
                // 持つため、それ以外はアプリへ渡さず Session に判定させる
                let Some(request_id) = request_id_of(&first) else {
                    // request stream の先頭に置けないメッセージ (応答専用の NAMESPACE /
                    // NAMESPACE_DONE / PUBLISH_SKIPPED など) である。Session に判定させるため
                    // 送信半ごと main ループへ渡し、受信半は終端まで読む (drop すると peer へ
                    // STOP_SENDING が届く)
                    if tx
                        .send(BidiMessage::PeerRequestRejected {
                            message: first,
                            send,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    read_rejected_request_stream(stream, tx, None).await;
                    return;
                };
                let (stop_tx, mut stop_rx) = mpsc::channel::<StopSendingCommand>(1);
                if tx
                    .send(BidiMessage::PeerRequest {
                        request_id,
                        message: first,
                        send,
                        stop_tx,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                loop {
                    tokio::select! {
                        biased;
                        command = stop_rx.recv() => {
                            if let Some(command) = command {
                                let result = stream.stop_sending(command.error_code).await;
                                let _ = command.ack.send(result);
                            }
                            break;
                        }
                        message = stream.recv_message() => {
                            match message {
                                Ok(message) => {
                                    let is_closed = matches!(message, StreamRead::Closed(_));
                                    if tx
                                        .send(BidiMessage::Response(request_id, Ok(message)))
                                        .await
                                        .is_err()
                                        || is_closed
                                    {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    let _ = tx
                                        .send(BidiMessage::Response(request_id, Err(e)))
                                        .await;
                                    break;
                                }
                            }
                        }
                    }
                }
            });
        }
    }))
}

/// 拒否した request stream の終端まで読み続ける
///
/// Session が受理しないストリームであるため、先頭メッセージ以外は読み捨てる。受信半を drop
/// すると peer へ STOP_SENDING が届くため終端まで読む。終端は main ループへ伝え、Session が
/// 拒否した request の記録を回収できるようにする。
async fn read_rejected_request_stream(
    mut stream: ControlStream,
    tx: mpsc::Sender<BidiMessage>,
    request_id: Option<u64>,
) {
    loop {
        match stream.recv_message().await {
            Ok(StreamRead::Value(_)) => {
                // 先頭メッセージ以外は Session が受理していないため読み捨てる
                // (メッセージ全体はログに出さない。AUTHORIZATION_TOKEN を含み得る)
                tracing::debug!("Dropping a message on a rejected request stream");
            }
            Ok(StreamRead::Closed(end)) => {
                let _ = tx
                    .send(BidiMessage::RejectedRequestStreamClosed { request_id, end })
                    .await;
                return;
            }
            Err(e) => {
                // 終端を観測できないまま読めなくなった。Session へ終端を通知できないため、
                // 拒否した request の記録はセッション終了まで残る
                tracing::warn!("Failed to read a rejected request stream: {e}");
                return;
            }
        }
    }
}

/// request の開始メッセージから Request ID を取り出す
///
/// draft-ietf-moq-transport-23 §6.3 (Session initialization) は bidi request stream の先頭
/// メッセージを 7 種類 (SUBSCRIBE / PUBLISH / FETCH / PUBLISH_NAMESPACE /
/// SUBSCRIBE_NAMESPACE / TRACK_STATUS / SUBSCRIBE_TRACKS) に限る。7 種類すべてがアプリへ
/// 渡す request であり、それ以外のメッセージは応答専用か未定義である。
fn request_id_of(message: &ControlMessage) -> Option<u64> {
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

/// Token 構造を AUTHORIZATION_TOKEN (0x03) のメッセージパラメータへ変換する (変換の 2 段目)
///
/// Token 構造の組み立ては [`AuthorizationToken::cat_use_value`] が行う (1 段目)。
/// SETUP の AUTHORIZATION_TOKEN は option、メッセージのそれはパラメータであり、
/// 2 段目は共有できない。
fn authorization_parameter(token: &AuthorizationToken) -> MessageParameter {
    MessageParameter {
        param_type: PARAM_AUTHORIZATION_TOKEN,
        value: MessageParameterValue::AuthorizationToken(token.clone()),
    }
}

/// 受け取ったパラメータに、渡された C4M 認可トークンを AUTHORIZATION_TOKEN (0x03)
/// として追加したパラメータを返す
///
/// draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization): track に紐づくトークンは、
/// その track に関係する AUTHORIZATION TOKEN パラメータを受け付けるすべての制御
/// メッセージ (original publisher は PUBLISH / PUBLISH_NAMESPACE、subscriber は
/// SUBSCRIBE / SUBSCRIBE_NAMESPACE / FETCH / REQUEST_UPDATE) へ MUST 付与する。
/// SETUP に載せていても免除されない。
///
/// 本 client (`MoqtClient`) は catalog を解析しないため、既定 API では送信時点で track と
/// トークンの対応を決められない (end subscriber は catalog を解析して認可要件を知る。
/// draft-ietf-moq-msf-02 §11.5.1 (Authorization)。authInfo の解釈は §5.2.42、
/// URI fragment からのトークン配送は §5.2.43)。C4M の `moqt` クレームでアクションごとに
/// 選別すると、クレームをデコードできないトークンや対象のアクションを認可しないトークンが
/// 落ちて MUST の付与漏れになるため、既定 API では保持している URL トークンをすべて載せる。
/// track ごとのトークンを呼び出し側が選ぶ場合は、明示トークン API にそのトークンを渡す。
///
/// 複数のトークンを提示したときに relay がどう評価するかは一次資料に規定が無く実装依存で
/// ある。draft-ietf-moq-c4m-02 §8.2.1 (CAT Token Type) は relay にトークン検証を課し、
/// 検証に失敗した場合は接続またはアクションの拒否を MUST とするため、track に紐づかないトークンを
/// 載せると制御メッセージが拒否されうる。あわせて draft-ietf-moq-transport-23 §8.9
/// (Authorization Token Compression) の MUST (整形だが内容が不正なトークンを含むメッセージは
/// MALFORMED_AUTH_TOKEN で拒否) の対象にもなりうる。付与漏れ
/// (draft-ietf-moq-msf-02 §11.5.3 の MUST) を避ける側に倒す。
///
/// PUBLISH (`publish_track` / `publish_track_with_parameters` / `send_publish_track`) /
/// PUBLISH_NAMESPACE (`publish_namespace`) / SUBSCRIBE (`subscribe_track_inner`) /
/// FETCH (`fetch_inner`) / REQUEST_UPDATE (`send_request_update_inner`) は本関数の
/// 単一経路でトークンを付与する。明示トークン API
/// (`subscribe_track_with_parameters_and_auth_tokens` /
/// `fetch_with_parameters_and_auth_tokens` /
/// `send_request_update_with_parameters_and_auth_tokens`) も本関数を通る。
/// 送信経路を追加するときも本関数を通すこと。なお SETUP は `establish_*` の `cat_tokens`
/// 引数から `shiguredo_moqt::parameter::build_client_setup_options` が option として組み立てる別経路である。
fn with_auth_parameters(
    mut parameters: MessageParameters,
    tokens: &[AuthorizationToken],
) -> MessageParameters {
    for token in tokens {
        parameters.push(authorization_parameter(token));
    }
    parameters
}

// `finish_handshake` の引数を 7 個以下に保つため、接続確立済みの I/O 資源をまとめて渡す
// (`clippy::too_many_arguments`)。
/// `finish_handshake` へ渡す接続確立済みの I/O 資源
struct HandshakeIo {
    /// control stream 送信側 (SETUP 送信済み)
    control_send: SendStream,
    /// ストリームを開くためのハンドル
    handle: StreamHandle,
    /// peer の STOP_SENDING の観測。`None` は同一セッションから receiver を 2 回取り出した
    /// 場合 (実装バグ) を表す
    stop_sending_rx: Option<StopSendingReceiver>,
    /// control stream 受信側
    control_recv: ControlStream,
    /// peer 起動の bidi request stream の受理
    bidi_acceptor: BidiStreamAcceptor,
    /// WebTransport セッションの drain 状態 (QUIC / QMux では `None`)
    wt_session_state: Option<watch::Receiver<crate::webtransport::WtSessionState>>,
}

impl MoqtClient {
    /// QUIC 直接接続で MOQT client を確立する
    /// (draft-ietf-moq-transport-23 §6.2 (Session establishment) / §6.3 (Session initialization))
    ///
    /// `cat_tokens` は URL の MSF fragment から取り出した C4M 認可トークンで、
    /// SETUP の AUTHORIZATION_TOKEN として送り、既定 API では同じトークンを PUBLISH /
    /// PUBLISH_NAMESPACE / SUBSCRIBE / FETCH / REQUEST_UPDATE の AUTHORIZATION_TOKEN としても
    /// 付与する。明示トークン API を使う要求には、呼び出し側が指定したトークンだけを付与する。
    ///
    /// `stop_sending_rx` は `crate::quic::connect` が返す peer の STOP_SENDING の観測で、
    /// 該当する送信ストリームの終端として扱う。QUIC の code space のコードがそのまま流れる。
    ///
    /// 戻り値の [`StreamAcceptor`] は data stream を受信する側 (subscriber) が使う。
    /// peer 起動の request stream は MoqtClient 内部の受理タスクが受け取るため、
    /// publisher も本 API を使える。
    #[expect(clippy::too_many_arguments)]
    /// `max_filter_ranges` が `Some(n)` のとき SETUP に MAX_FILTER_RANGES を n として
    /// 載せ、`None` のときは載せない。n は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS /
    /// FETCH に対する全 Range Filter の Range 総数で、FILL_PARAMETERS 内側の
    /// Range Filter も含む。
    pub async fn establish_quic(
        connection: crate::quic::Connected,
        stop_sending_rx: StopSendingReceiver,
        path: &str,
        authority: &str,
        impl_name: &str,
        cat_tokens: &[Vec<u8>],
        max_filter_ranges: Option<u64>,
        task_monitor: &tokio_metrics::TaskMonitor,
    ) -> Result<(Self, StreamAcceptor)> {
        let (handle, acceptor) = connection.split();
        // 単方向と双方向の受理を別のタスクから同時に待つため `Arc` で共有する
        let acceptor = std::sync::Arc::new(acceptor);
        let bidi_acceptor = BidiStreamAcceptor::Quic(std::sync::Arc::clone(&acceptor));
        let handle = StreamHandle::Quic(handle);

        // 自側 uni stream (control 送信側) を開く
        let mut control_send = handle.open_send_stream().await?;

        // Session を生成 (初期の SendControl(Setup) イベントが積まれる)
        let options = shiguredo_moqt::parameter::build_client_setup_options(
            Some(path),
            Some(authority),
            impl_name,
            cat_tokens,
            max_filter_ranges,
        );
        let mut session = Session::new_client(MoqtTransport::Quic, options)?;

        // SETUP を取り出して送信する
        let setup_msg = pop_send_control(&mut session)?;
        send_control_stream_setup(
            &mut control_send,
            &setup_msg,
            session.peer_control_message_size_limit().bytes(),
        )
        .await?;
        tracing::info!("Sent SETUP message");

        // 制御ストリームを受理するまで peer uni stream を分類し、既知のデータストリームは
        // SETUP 完了まで保持する
        let max_control_message_size = session.local_max_control_message_size();
        let mut prefetched = VecDeque::new();
        let control_recv = loop {
            let recv_stream = acceptor.accept_receive_stream().await.map_err(|e| {
                TransportError::Quic(format!("failed to accept unidirectional stream: {e}"))
            })?;
            let stream = RecvStream::new_quic(recv_stream);
            match accept_early_uni_stream(&mut session, &handle, max_control_message_size, stream)
                .await?
            {
                EarlyUniStream::Control(control) => break control,
                EarlyUniStream::Data(stream) => prefetched.push_back(stream),
                EarlyUniStream::Continue => {}
            }
        };

        let client = Self::finish_handshake(
            session,
            HandshakeIo {
                control_send,
                handle,
                stop_sending_rx: Some(stop_sending_rx),
                control_recv,
                bidi_acceptor,
                wt_session_state: None,
            },
            cat_tokens,
            task_monitor,
        )
        .await?;
        Ok((
            client,
            StreamAcceptor::Quic(acceptor).with_prefetched(prefetched),
        ))
    }

    /// QMux (draft-ietf-quic-qmux-02) 接続で MOQT client を確立する
    ///
    /// QMux は QUIC version 1 のストリームを順序保証された 1 本のバイトストリームへ多重化する
    /// ため、ストリームの種類は QUIC 直接接続と同じになる。制御ストリームは単方向
    /// (draft-ietf-moq-transport-23 §6.4.1、stream type 0x2F00)、request stream は双方向である
    /// (§6.4.2)。
    ///
    /// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY) / §9.1.2 (PATH) は AUTHORITY / PATH を
    /// native QUIC に限る。QMux は WebTransport ではないため、QUIC 直接接続と同じく
    /// PATH / AUTHORITY を送る (この扱いは同節の範囲外である)。
    ///
    /// `stop_sending_rx` は `crate::qmux::connect` が起動した観測タスクが流す peer の
    /// STOP_SENDING で、該当する送信ストリームの終端として扱う。QMux は QUIC version 1 の
    /// code space を共有するため、QUIC のコードがそのまま流れる。
    ///
    /// 戻り値の [`StreamAcceptor`] は data stream を受信する側 (subscriber) が使う。
    /// peer 起動の request stream は MoqtClient 内部の受理タスクが受け取るため、
    /// publisher も本 API を使える。
    /// `max_filter_ranges` が `Some(n)` のとき SETUP に MAX_FILTER_RANGES を n として
    /// 載せ、`None` のときは載せない。n は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS /
    /// FETCH に対する全 Range Filter の Range 総数で、FILL_PARAMETERS 内側の
    /// Range Filter も含む。
    pub async fn establish_qmux(
        session: QmuxSession,
        path: &str,
        authority: &str,
        impl_name: &str,
        cat_tokens: &[Vec<u8>],
        max_filter_ranges: Option<u64>,
        task_monitor: &tokio_metrics::TaskMonitor,
    ) -> Result<(Self, StreamAcceptor)> {
        let QmuxSession {
            handle,
            mut uni_rx,
            bi_rx,
            stop_sending_rx,
        } = session;
        let handle = StreamHandle::Qmux(handle);

        // 自側 uni stream (control 送信側) を開く
        let mut control_send = handle.open_send_stream().await?;

        // Session を生成 (初期の SendControl(Setup) イベントが積まれる)
        let options = shiguredo_moqt::parameter::build_client_setup_options(
            Some(path),
            Some(authority),
            impl_name,
            cat_tokens,
            max_filter_ranges,
        );
        let mut session = Session::new_client(MoqtTransport::Qmux, options)?;

        // SETUP を取り出して送信する
        let setup_msg = pop_send_control(&mut session)?;
        send_control_stream_setup(
            &mut control_send,
            &setup_msg,
            session.peer_control_message_size_limit().bytes(),
        )
        .await?;
        tracing::info!("Sent SETUP message");

        // 制御ストリームを受理するまで peer uni stream を分類し、既知のデータストリームは
        // SETUP 完了まで保持する。受理は接続を共有した別タスクが行っているため、ここでは
        // 流れてきた順に取り出す
        let max_control_message_size = session.local_max_control_message_size();
        let mut prefetched = VecDeque::new();
        let control_recv = loop {
            let recv_stream = uni_rx
                .recv()
                .await
                .ok_or(TransportError::ConnectionClosed)?;
            match accept_early_uni_stream(
                &mut session,
                &handle,
                max_control_message_size,
                recv_stream,
            )
            .await?
            {
                EarlyUniStream::Control(control) => break control,
                EarlyUniStream::Data(stream) => prefetched.push_back(stream),
                EarlyUniStream::Continue => {}
            }
        };

        let client = Self::finish_handshake(
            session,
            HandshakeIo {
                control_send,
                handle,
                stop_sending_rx: Some(stop_sending_rx),
                control_recv,
                bidi_acceptor: BidiStreamAcceptor::Qmux { bi_rx },
                wt_session_state: None,
            },
            cat_tokens,
            task_monitor,
        )
        .await?;
        Ok((
            client,
            StreamAcceptor::Qmux { uni_rx }.with_prefetched(prefetched),
        ))
    }

    /// WebTransport over HTTP/3 接続で MOQT client を確立する
    ///
    /// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY) / §9.1.2 (PATH) により
    /// WebTransport 使用時は PATH (0x01) と AUTHORITY (0x05) を送信してはならない。
    ///
    /// `cat_tokens` は URL の MSF fragment から取り出した C4M 認可トークンで、
    /// SETUP の AUTHORIZATION_TOKEN として送り、既定 API では同じトークンを PUBLISH /
    /// PUBLISH_NAMESPACE / SUBSCRIBE / FETCH / REQUEST_UPDATE の AUTHORIZATION_TOKEN としても
    /// 付与する。明示トークン API を使う要求には、呼び出し側が指定したトークンだけを付与する。
    ///
    /// 戻り値の [`StreamAcceptor`] は data stream を受信する側 (subscriber) が使う。
    /// peer 起動の request stream は MoqtClient 内部の受理タスクが受け取るため、
    /// publisher も本 API を使える。
    ///
    /// `max_filter_ranges` が `Some(n)` のとき SETUP に MAX_FILTER_RANGES を n として
    /// 載せ、`None` のときは載せない。n は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS /
    /// FETCH に対する全 Range Filter の Range 総数で、FILL_PARAMETERS 内側の
    /// Range Filter も含む。
    pub async fn establish_wt(
        wt_session: WtSession,
        impl_name: &str,
        cat_tokens: &[Vec<u8>],
        max_filter_ranges: Option<u64>,
        task_monitor: &tokio_metrics::TaskMonitor,
    ) -> Result<(Self, StreamAcceptor)> {
        let shared = Arc::new(TokioMutex::new(wt_session));
        let handle = StreamHandle::WtH3(shared.clone());
        // draft-ietf-moq-transport-23 §6.3: 両端は独立した制御ストリームを開く。
        // peer がこちらの SETUP を待つ場合も進めるよう、受信を待つ前に送信する。
        // draft 由来の仕様であり将来変更されうる。
        let wt_send = {
            let mut s = shared.lock().await;
            s.open_uni_stream().await?
        };
        let mut control_send = SendStream::WtH3(wt_send);

        let options = shiguredo_moqt::parameter::build_client_setup_options(
            None,
            None,
            impl_name,
            cat_tokens,
            max_filter_ranges,
        );
        let mut session = Session::new_client(MoqtTransport::WebTransport, options)?;

        let setup_msg = pop_send_control(&mut session)?;
        send_control_stream_setup(
            &mut control_send,
            &setup_msg,
            session.peer_control_message_size_limit().bytes(),
        )
        .await?;
        tracing::info!("Sent SETUP message");

        // 受信ストリームの receiver を先に取り出し、制御ストリームを探す間もロックを
        // 保持しないようにする。双方向受信とセッション状態の receiver もここで取り出す。
        let (mut wt_uni_rx, wt_bi_rx, stop_sending_rx, session_state) = {
            let mut s = shared.lock().await;
            // 受信ストリームの receiver は acceptor が持ち、accept の待機中に
            // session のロックを保持しないようにする (`WtSession::take_uni_receiver`)。
            // セッション状態の receiver も同じ理由でここで取り出す (セッション終了を
            // accept の待機中に観測し、受信ループを待たせないため)。
            let uni_rx = s.take_uni_receiver().ok_or_else(|| {
                TransportError::Internal("uni stream receiver already taken".into())
            })?;
            let bi_rx = s.take_bi_receiver().ok_or_else(|| {
                TransportError::Internal("bidi stream receiver already taken".into())
            })?;
            let stop_sending_rx = s.take_stop_sending_receiver();
            let session_state = s.session_state_receiver();
            (uni_rx, bi_rx, stop_sending_rx, session_state)
        };

        let max_control_message_size = session.local_max_control_message_size();
        let mut prefetched = VecDeque::new();
        let control_recv = loop {
            let stream = wt_uni_rx
                .recv()
                .await
                .ok_or(TransportError::ConnectionClosed)?;
            match accept_early_uni_stream(
                &mut session,
                &handle,
                max_control_message_size,
                RecvStream::WtH3(stream),
            )
            .await?
            {
                EarlyUniStream::Control(control) => break control,
                EarlyUniStream::Data(stream) => prefetched.push_back(stream),
                EarlyUniStream::Continue => {}
            }
        };

        let client = Self::finish_handshake(
            session,
            HandshakeIo {
                control_send,
                handle,
                stop_sending_rx,
                control_recv,
                bidi_acceptor: BidiStreamAcceptor::WtH3 {
                    session: shared.clone(),
                    bi_rx: wt_bi_rx,
                    session_state: session_state.clone(),
                },
                wt_session_state: Some(session_state.clone()),
            },
            cat_tokens,
            task_monitor,
        )
        .await?;
        Ok((
            client,
            StreamAcceptor::WtH3 {
                session: shared,
                uni_rx: wt_uni_rx,
                session_state,
            }
            .with_prefetched(prefetched),
        ))
    }

    /// WebTransport over HTTP/2 接続で MOQT client を確立する
    ///
    /// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY) / §9.1.2 (PATH) により
    /// WebTransport 使用時は PATH (0x01) と AUTHORITY (0x05) を送信してはならない。
    ///
    /// `cat_tokens` は URL の MSF fragment から取り出した C4M 認可トークンで、
    /// SETUP の AUTHORIZATION_TOKEN として送り、既定 API では同じトークンを PUBLISH /
    /// PUBLISH_NAMESPACE / SUBSCRIBE / FETCH / REQUEST_UPDATE の AUTHORIZATION_TOKEN としても
    /// 付与する。明示トークン API を使う要求には、呼び出し側が指定したトークンだけを付与する。
    ///
    /// 戻り値の [`StreamAcceptor`] は data stream を受信する側 (subscriber) が使う。
    /// peer 起動の request stream は MoqtClient 内部の受理タスクが受け取るため、
    /// publisher も本 API を使える。
    /// `max_filter_ranges` が `Some(n)` のとき SETUP に MAX_FILTER_RANGES を n として
    /// 載せ、`None` のときは載せない。n は 1 つの SUBSCRIBE / SUBSCRIBE_TRACKS /
    /// FETCH に対する全 Range Filter の Range 総数で、FILL_PARAMETERS 内側の
    /// Range Filter も含む。
    pub async fn establish_wt_h2(
        wt_session: WtH2Session,
        impl_name: &str,
        cat_tokens: &[Vec<u8>],
        max_filter_ranges: Option<u64>,
        task_monitor: &tokio_metrics::TaskMonitor,
    ) -> Result<(Self, StreamAcceptor)> {
        let shared = Arc::new(TokioMutex::new(wt_session));
        let handle = StreamHandle::WtH2(shared.clone());
        // 受信ストリームの receiver は acceptor が持ち、accept の待機中に
        let wt_send = {
            let mut s = shared.lock().await;
            s.open_uni_stream().await?
        };
        let mut control_send = SendStream::WtH2(wt_send);

        let options = shiguredo_moqt::parameter::build_client_setup_options(
            None,
            None,
            impl_name,
            cat_tokens,
            max_filter_ranges,
        );
        let mut session = Session::new_client(MoqtTransport::WebTransport, options)?;

        let setup_msg = pop_send_control(&mut session)?;
        send_control_stream_setup(
            &mut control_send,
            &setup_msg,
            session.peer_control_message_size_limit().bytes(),
        )
        .await?;
        tracing::info!("Sent SETUP message");

        // 受信ストリームの receiver を先に取り出し、制御ストリームを探す間もロックを
        // 保持しないようにする。
        let (mut wt_uni_rx, wt_bi_rx, stop_sending_rx, session_state) = {
            let mut s = shared.lock().await;
            let uni_rx = s.take_uni_receiver().ok_or_else(|| {
                TransportError::Internal("uni stream receiver already taken".into())
            })?;
            let bi_rx = s.take_bi_receiver().ok_or_else(|| {
                TransportError::Internal("bidi stream receiver already taken".into())
            })?;
            let stop_sending_rx = s.take_stop_sending_receiver();
            let session_state = s.session_state_receiver();
            (uni_rx, bi_rx, stop_sending_rx, session_state)
        };
        let max_control_message_size = session.local_max_control_message_size();
        let mut prefetched = VecDeque::new();
        let control_recv = loop {
            let stream = wt_uni_rx
                .recv()
                .await
                .ok_or(TransportError::ConnectionClosed)?;
            match accept_early_uni_stream(
                &mut session,
                &handle,
                max_control_message_size,
                RecvStream::WtH2(stream),
            )
            .await?
            {
                EarlyUniStream::Control(control) => break control,
                EarlyUniStream::Data(stream) => prefetched.push_back(stream),
                EarlyUniStream::Continue => {}
            }
        };

        let client = Self::finish_handshake(
            session,
            HandshakeIo {
                control_send,
                handle,
                stop_sending_rx,
                control_recv,
                bidi_acceptor: BidiStreamAcceptor::WtH2 {
                    session: shared.clone(),
                    bi_rx: wt_bi_rx,
                    session_state: session_state.clone(),
                },
                wt_session_state: Some(session_state.clone()),
            },
            cat_tokens,
            task_monitor,
        )
        .await?;
        Ok((
            client,
            StreamAcceptor::WtH2 {
                session: shared,
                uni_rx: wt_uni_rx,
                session_state,
            }
            .with_prefetched(prefetched),
        ))
    }

    async fn finish_handshake(
        mut session: Session,
        io: HandshakeIo,
        cat_tokens: &[Vec<u8>],
        task_monitor: &tokio_metrics::TaskMonitor,
    ) -> Result<Self> {
        let HandshakeIo {
            control_send,
            handle,
            stop_sending_rx,
            mut control_recv,
            bidi_acceptor,
            wt_session_state,
        } = io;
        // peer SETUP 受信
        let peer_setup = match control_recv.recv_message().await {
            Ok(StreamRead::Value(message)) => message,
            Ok(StreamRead::Closed(end)) => {
                let _ = session.recv_control_stream_closed(end);
                close_handshake_session(
                    &mut session,
                    &handle,
                    SESSION_PROTOCOL_VIOLATION,
                    "control stream closed before SETUP",
                )
                .await;
                return Err(TransportError::Internal(
                    "control stream closed before SETUP".into(),
                ));
            }
            Err(e) => {
                close_handshake_session_on_message_error(&mut session, &handle, &e).await;
                return Err(e);
            }
        };
        if let Err(e) = session.recv_control(peer_setup) {
            close_handshake_session(
                &mut session,
                &handle,
                SESSION_PROTOCOL_VIOLATION,
                "peer SETUP was rejected",
            )
            .await;
            return Err(e.into());
        }
        if session.state() != SessionState::Established {
            close_handshake_session(
                &mut session,
                &handle,
                SESSION_PROTOCOL_VIOLATION,
                "session not established after SETUP exchange",
            )
            .await;
            return Err(TransportError::Internal(
                "session not established after SETUP exchange".into(),
            ));
        }
        // Established イベントは drain しておく
        while let Some(ev) = session.poll_event() {
            if matches!(ev, SessionEvent::Established) {
                tracing::info!("Session established");
                break;
            }
        }

        let session = Arc::new(StdMutex::new(session));

        // 自側の受信上限は SETUP 交換で確定する。request stream 用の decoder も同じ上限を使う
        let max_control_message_size = lock_session(&session).local_max_control_message_size();

        // 制御 stream の受信を task 化
        let (control_rx, _) = spawn_control_recv_task(control_recv, task_monitor);
        let (bidi_tx, bidi_rx) = mpsc::channel::<BidiMessage>(64);

        // peer (relay) 起動の request stream の受理を task 化
        let _peer_bidi_task = spawn_peer_bidi_accept_task(
            bidi_acceptor,
            bidi_tx.clone(),
            max_control_message_size,
            task_monitor,
        );

        let task_monitor = task_monitor.clone();

        let data_plane = DataPlaneHandle::new(
            Arc::clone(&session),
            Arc::new(StopSendingSignals::default()),
            Arc::new(StdMutex::new(PendingFillHeaders::new())),
        );
        let driver = Box::new(SessionDriver {
            session: Arc::clone(&session),
            max_control_message_size,
            control_send,
            handle: handle.clone(),
            bidi_sends: HashMap::new(),
            bidi_stop_txs: HashMap::new(),
            closed_request_streams: HashSet::new(),
            stop_sending_rx,
            data_plane: data_plane.clone(),
            outgoing_fetch_streams: HashMap::new(),
            incoming_requests: VecDeque::new(),
            incoming_updates: VecDeque::new(),
            async_publish_requests: HashSet::new(),
            notable_events: VecDeque::new(),
            control_rx,
            bidi_tx,
            bidi_rx,
            wt_session_state: wt_session_state.clone(),
            task_monitor,
        });
        Ok(Self {
            auth_tokens: cat_tokens
                .iter()
                .map(|token_value| AuthorizationToken::cat_use_value(token_value.as_slice()))
                .collect(),
            tick_epoch: Instant::now(),
            wt_session_state,
            session,
            handle,
            data_plane,
            driver: Some(DriverSlot::Idle(driver)),
            acknowledge_request_updates_while_waiting: false,
        })
    }

    /// ストリーム開設用ハンドルのクローン
    pub fn handle(&self) -> StreamHandle {
        self.handle.clone()
    }

    /// WebTransport セッションの drain 状態を購読する receiver を返す
    ///
    /// draft-ietf-webtrans-http3-16 §4.7 / draft-ietf-webtrans-http2-16 §6.13: HTTP/3 /
    /// HTTP/2 の GOAWAY や `WT_DRAIN_SESSION` を受けると `crate::webtransport::WtSessionState::Draining` へ
    /// 遷移する。アプリはこの変化を観測し、MOQT の GOAWAY より先に移行を始められる。
    /// QUIC 直接接続と QMux では drain の通知が無いため `None` を返す。
    pub fn wt_session_state(&self) -> Option<watch::Receiver<crate::webtransport::WtSessionState>> {
        self.wt_session_state.clone()
    }

    /// 終端済み subscription の cleanup 状態を返す
    ///
    /// `Session::subscription_cleanup_ready` の値 (Subscription::cleanup_ready の結果) を
    /// そのまま返す。`None` は Session にその request id の subscription が無いこと
    /// (回収済み / 未知の request id) を表す。`Some(true)` は open な受信 stream が 0 で、
    /// drain timer 満了または PUBLISH_DONE の Stream Count 超過に達したことを表す。
    ///
    /// 終端済み subscription の回収 (`forget_ready_requests`) はこの値を見て行う
    /// (`pending_publish_done` は Publisher 起点の経路にのみ現れるため、Subscriber では
    /// `Some(true)` の直後に cleanup が回収する)。
    pub fn subscription_cleanup_ready(&self, request_id: u64) -> Option<bool> {
        let session = lock_session(&self.session);
        session.subscription_cleanup_ready(request_id)
    }

    /// SUBSCRIBE_TRACKS の要求状態を破棄する
    ///
    /// `SessionEvent::SubscribeTracksTerminated` を受けたアプリが、その要求の
    /// 状態を Session から回収するために呼ぶ。既に確立した派生 PUBLISH 購読は
    /// 維持される。
    ///
    /// # Errors
    ///
    /// 指定した Request ID の SUBSCRIBE_TRACKS が Session に存在しない場合に
    /// `TransportError::Internal` を返す。
    pub fn forget_track_subscription(&self, request_id: u64) -> Result<()> {
        let mut session = lock_session(&self.session);
        session
            .forget_track_subscription(request_id)
            .map_err(|e| TransportError::Internal(format!("forget_track_subscription: {e}")))
    }

    /// SUBSCRIBE_TRACKS から送った Track の送信済み記録を外す
    ///
    /// 動的 Track を終了したあとに同じ Full Track Name を再 PUBLISH できるよう、
    /// すべての SUBSCRIBE_TRACKS 要求から PUBLISH / PUBLISH_SKIPPED の記録を消す。
    /// 要求自体は維持する。
    pub fn clear_subscribe_tracks_sent_published(&self, namespace: &[Vec<u8>], track_name: &[u8]) {
        let mut session = lock_session(&self.session);
        session.clear_subscribe_tracks_sent_published(namespace, track_name);
    }

    /// data plane 通知用ハンドルのクローン
    pub fn data_plane(&self) -> DataPlaneHandle {
        self.data_plane.clone()
    }

    /// PUBLISH を発行し、REQUEST_OK または REQUEST_ERROR が返るまで待つ (publisher 側)
    ///
    /// パラメータを指定する場合は [`Self::publish_track_with_parameters`] を使う。
    /// `track_properties` は PUBLISH に載せる Track Properties である
    /// (draft-ietf-moq-transport-23 §9.8 (PUBLISH) / §8.4 (Track and Object Properties))。
    /// 不要な場合は空を渡す。
    pub async fn publish_track(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        track_alias: u64,
        track_properties: TrackProperties,
    ) -> Result<u64> {
        self.publish_track_with_parameters(
            namespace,
            track_name,
            track_alias,
            MessageParameters::new(),
            track_properties,
        )
        .await
    }

    /// PUBLISH を発行し、REQUEST_OK または REQUEST_ERROR が返るまで待つ (publisher 側)
    ///
    /// [`Self::publish_track`] と違い、呼び出し側が指定した [`MessageParameters`] を
    /// PUBLISH に載せる。`SUBSCRIBE_TRACKS_ID` の付与は呼び出し側の責務であり、この API は
    /// 呼び出し側が指定したパラメータを保持し、AUTHORIZATION_TOKEN だけを追加して core へ渡す。
    /// `track_properties` は PUBLISH に載せる Track Properties である。
    pub async fn publish_track_with_parameters(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        track_alias: u64,
        parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> Result<u64> {
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_publish(
                    namespace,
                    track_name,
                    track_alias,
                    with_auth_parameters(parameters, &self.auth_tokens),
                    track_properties,
                )
                .map_err(|e| TransportError::Internal(format!("send_publish: {e}")))?
        };
        self.drain_events().await?;
        tracing::info!(
            "Sent PUBLISH (request_id={}, alias={})",
            request_id,
            track_alias
        );
        self.wait_subscription_resolved(request_id).await?;
        Ok(request_id)
    }

    /// PUBLISH を応答待ちなしで発行する (publisher 側)
    ///
    /// PUBLISH_OK / REQUEST_ERROR を待たずに request id を返す。PUBLISH_OK は
    /// [`ClientEvent::Session`] の [`SessionEvent::RequestOkReceived`] として `next_event` で
    /// 観測でき、REQUEST_ERROR は既存の [`SessionEvent::RequestErrorReceived`] で観測できる。
    ///
    /// 呼び出し側が指定したパラメータを保持し、AUTHORIZATION_TOKEN だけを追加して core へ
    /// 渡す。`track_properties` は PUBLISH に載せる Track Properties である。
    ///
    /// `Session::send_publish` が PUBLISH を送出せずに返した失敗は
    /// [`SendPublishTrackError::SendRequest`] として返す。
    /// `SendRequestError::LocalFilterMismatch` は PUBLISH を送っていないことを表すため、
    /// 呼び出し側は PUBLISH_SKIPPED と区別できる。
    pub async fn send_publish_track(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        track_alias: u64,
        parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> std::result::Result<u64, SendPublishTrackError> {
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_publish(
                    namespace,
                    track_name,
                    track_alias,
                    with_auth_parameters(parameters, &self.auth_tokens),
                    track_properties,
                )
                .map_err(SendPublishTrackError::SendRequest)?
        };
        self.drain_events()
            .await
            .map_err(SendPublishTrackError::Transport)?;
        // PUBLISH_OK はこの時点より前に届かない。drain_events が PUBLISH の SendRequest を
        // 処理した後に登録し、後続の next_event で PUBLISH_OK を観測できるようにする。
        // drain 中にセッションが閉じた場合は、close の後始末で集合が clear 済みなので登録しない。
        if lock_session(&self.session).state() == SessionState::Established {
            self.idle_driver().async_publish_requests.insert(request_id);
        }
        tracing::info!(
            "Sent PUBLISH without waiting for response (request_id={}, alias={})",
            request_id,
            track_alias
        );
        Ok(request_id)
    }

    /// PUBLISH_DONE を送信する (publisher 側)
    /// (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE))
    pub async fn send_publish_done(
        &mut self,
        request_id: u64,
        status_code: u64,
        reason: &str,
    ) -> Result<()> {
        let reason = ReasonPhrase::new(reason)?;
        let stream_count = {
            let session = lock_session(&self.session);
            session
                .subscription(request_id)
                .map(|sub| sub.stream_counts.published_count)
                .ok_or_else(|| {
                    TransportError::Internal(format!("subscription not found: {request_id}"))
                })?
        };
        {
            let mut session = lock_session(&self.session);
            session
                .send_publish_done(request_id, status_code, stream_count, reason)
                .map_err(|e| TransportError::Internal(format!("send_publish_done: {e}")))?;
        }
        self.drain_events().await?;
        self.idle_driver()
            .async_publish_requests
            .remove(&request_id);
        // bidi 送信側の後始末は不要である。PUBLISH_DONE は subscription の最終メッセージであり、
        // 直前の drain_events が SendOnStream { fin: true } を処理する時点で送信半は FIN 済みで
        // 台帳 (bidi_sends) から外れている。ここで取り出しても常に None になる。
        tracing::info!("Sent PUBLISH_DONE (request_id={request_id}, stream_count={stream_count})");
        Ok(())
    }

    /// トラックを SUBSCRIBE する (subscriber 側)
    ///
    /// Location Filter を指定しないため、購読の確立後に配られる Object と、relay が
    /// 保持している Object の双方が届きうる (draft-ietf-moq-transport-23 §3.3.1 (Location Filters))。
    pub async fn subscribe_track(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
    ) -> Result<SubscribeResult> {
        self.subscribe_track_inner(namespace, track_name, MessageParameters::new(), None)
            .await
    }

    /// メッセージパラメータを指定してトラックを SUBSCRIBE する (subscriber 側)
    ///
    /// LOCATION_FILTER や FILL_PARAMETERS (draft-ietf-moq-transport-23 §9.19.15) のように
    /// 呼び出し側が組み立てたパラメータをそのまま渡す。`MoqtClient` は C4M の
    /// AUTHORIZATION_TOKEN と既定の SUBSCRIBER_PRIORITY を追加する。
    pub async fn subscribe_track_with_parameters(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        parameters: MessageParameters,
    ) -> Result<SubscribeResult> {
        self.subscribe_track_inner(namespace, track_name, parameters, None)
            .await
    }

    /// 提示する認可トークンを指定してトラックを SUBSCRIBE する (subscriber 側)
    ///
    /// `tokens` を空にした場合は URL 由来の `cat_tokens` を自動付与しない。`tokens` を
    /// 指定した場合は URL 由来の `cat_tokens` を自動付与せず、指定したトークンを追加する。
    /// `parameters` に既に AUTHORIZATION_TOKEN が含まれる場合はそのまま残る。既存の
    /// `subscribe_track` / `subscribe_track_with_parameters` は従来どおり URL 由来の
    /// `cat_tokens` を使う。
    /// track に紐づく認可トークンの提示は draft-ietf-moq-msf-02 §11.5.3 (Presenting
    /// Authorization) に従う。draft 由来であり将来の改版で変わる可能性がある。
    ///
    /// # Errors
    ///
    /// Session が確立していない場合、peer の GOAWAY を受信済みの場合、パラメータが
    /// SUBSCRIBE の規則に反する場合、peer の REQUEST_ERROR で拒否された場合に
    /// [`TransportError`] になる。
    pub async fn subscribe_track_with_parameters_and_auth_tokens(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        parameters: MessageParameters,
        tokens: &[AuthorizationToken],
    ) -> Result<SubscribeResult> {
        self.subscribe_track_inner(namespace, track_name, parameters, Some(tokens))
            .await
    }

    /// peer が SETUP で送ったオプションを返す (SETUP 未受信なら `None`)
    ///
    /// draft-ietf-moq-transport-23 §6.3.2 (Extension Negotiation): 拡張は SETUP の Option で
    /// ネゴシエートする。ライブラリの `SetupOptions` を clone して返すため、呼び出し側は
    /// `iter` / `moqt_implementation` などで peer の宣言を読める。
    pub fn peer_setup_options(&self) -> Option<shiguredo_moqt::parameter::SetupOptions> {
        lock_session(&self.session).peer_setup_options().cloned()
    }

    /// PUBLISH_NAMESPACE を発行し、REQUEST_OK または REQUEST_ERROR が返るまで待つ
    ///
    /// draft-ietf-moq-transport-23 §9.13 (PUBLISH_NAMESPACE): publisher が subscriber へ、
    /// Track Namespace Prefix に一致する namespace の track を配信できることを告知する。
    /// 拒否 (`REQUEST_ERROR`) は [`TransportError::Internal`] として返す。
    /// 呼び出し側が指定した `MessageParameters` を保持し、C4M の AUTHORIZATION_TOKEN だけを
    /// 追加して core へ渡す (draft-ietf-moq-msf-02 §11.5.3 の MUST)。
    pub async fn publish_namespace(
        &mut self,
        track_namespace: TrackNamespace,
        parameters: MessageParameters,
    ) -> Result<u64> {
        let parameters = with_auth_parameters(parameters, &self.auth_tokens);
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_publish_namespace(track_namespace, parameters)
                .map_err(|e| TransportError::Internal(format!("send_publish_namespace: {e}")))?
        };
        self.drain_events().await?;
        tracing::info!("Sent PUBLISH_NAMESPACE (request_id={request_id})");
        self.wait_namespace_request_resolved(request_id).await?;
        Ok(request_id)
    }

    /// SUBSCRIBE_NAMESPACE を発行し、REQUEST_OK または REQUEST_ERROR が返るまで待つ
    ///
    /// draft-ietf-moq-transport-23 §9.14 (SUBSCRIBE_NAMESPACE): 要求の受理後は
    /// [`ClientEvent::Session`] の `NamespaceReceived` / `NamespaceDoneReceived` で
    /// 発見した namespace が届く。
    pub async fn subscribe_namespace(
        &mut self,
        track_namespace: TrackNamespace,
        parameters: MessageParameters,
    ) -> Result<u64> {
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_subscribe_namespace(track_namespace, parameters)
                .map_err(|e| TransportError::Internal(format!("send_subscribe_namespace: {e}")))?
        };
        self.drain_events().await?;
        tracing::info!("Sent SUBSCRIBE_NAMESPACE (request_id={request_id})");
        self.wait_namespace_request_resolved(request_id).await?;
        Ok(request_id)
    }

    /// SUBSCRIBE_TRACKS を発行し、REQUEST_OK または REQUEST_ERROR が返るまで待つ
    ///
    /// draft-ietf-moq-transport-23 §9.17 (SUBSCRIBE_TRACKS): 要求の受理後は、一致する
    /// track ごとに PUBLISH が `ClientEvent::Request` として届き、購読を作れない track は
    /// `PublishSkippedReceived` で届く。
    pub async fn subscribe_tracks(
        &mut self,
        track_namespace: TrackNamespace,
        parameters: MessageParameters,
    ) -> Result<u64> {
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_subscribe_tracks(track_namespace, parameters)
                .map_err(|e| TransportError::Internal(format!("send_subscribe_tracks: {e}")))?
        };
        self.drain_events().await?;
        tracing::info!("Sent SUBSCRIBE_TRACKS (request_id={request_id})");
        self.wait_namespace_request_resolved(request_id).await?;
        Ok(request_id)
    }

    /// SUBSCRIBE_NAMESPACE の response stream に NAMESPACE を送信する (publisher 側)
    ///
    /// `track_namespace` は要求の prefix の後ろに付く suffix である。
    pub async fn send_namespace(
        &mut self,
        subscription_request_id: u64,
        track_namespace_suffix: TrackNamespace,
        parameters: MessageParameters,
    ) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_namespace(subscription_request_id, track_namespace_suffix, parameters)
                .map_err(|e| TransportError::Internal(format!("send_namespace: {e}")))?;
        }
        self.drain_events().await
    }

    /// SUBSCRIBE_NAMESPACE の response stream に NAMESPACE_DONE を送信する (publisher 側)
    pub async fn send_namespace_done(
        &mut self,
        subscription_request_id: u64,
        track_namespace_suffix: TrackNamespace,
    ) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_namespace_done(subscription_request_id, track_namespace_suffix)
                .map_err(|e| TransportError::Internal(format!("send_namespace_done: {e}")))?;
        }
        self.drain_events().await
    }

    /// SUBSCRIBE_TRACKS の response stream に PUBLISH_SKIPPED を送信する (publisher 側)
    ///
    /// `track_namespace_suffix` は要求の prefix の後ろに付く suffix である。
    pub async fn send_publish_skipped(
        &mut self,
        subscription_request_id: u64,
        track_namespace_suffix: TrackNamespace,
        track_name: Vec<u8>,
    ) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_publish_skipped(subscription_request_id, track_namespace_suffix, track_name)
                .map_err(|e| TransportError::Internal(format!("send_publish_skipped: {e}")))?;
        }
        self.drain_events().await
    }

    /// 同期待機中に届いた REQUEST_UPDATE へ REQUEST_OK を返す
    ///
    /// `acknowledge_request_updates_while_waiting` が有効なときだけ動く。応答した更新は
    /// `acknowledged` を立てて `incoming_updates` に残すため、アプリは待機完了後に
    /// 同じ更新を受け取り、副作用だけを処理できる。応答の順序を保つため、
    /// `incoming_updates` の先頭から未応答のものを順に処理する。
    async fn acknowledge_pending_updates(&mut self) -> Result<()> {
        if !self.acknowledge_request_updates_while_waiting {
            return Ok(());
        }
        loop {
            let next_request_id = self
                .idle_driver()
                .incoming_updates
                .iter()
                .find(|update| !update.acknowledged)
                .map(|update| update.request_id);
            let Some(request_id) = next_request_id else {
                return Ok(());
            };
            self.send_request_ok(request_id).await?;
            self.idle_driver()
                .incoming_updates
                .iter_mut()
                .find(|update| !update.acknowledged && update.request_id == request_id)
                .expect("the acknowledged update must still be queued")
                .acknowledged = true;
        }
    }

    /// namespace 系 request の応答待ち
    ///
    /// `wait_subscription_resolved` と同じ待ち方で、Session の state が Established /
    /// Terminated のどちらになるまで駆動する。
    async fn wait_namespace_request_resolved(&mut self, request_id: u64) -> Result<()> {
        loop {
            self.tick_now();
            self.drain_events().await?;
            self.acknowledge_pending_updates().await?;
            let (established, terminated) = {
                let session = lock_session(&self.session);
                if session.state() != SessionState::Established {
                    return Err(TransportError::Internal(
                        "session closed while waiting for a request response".to_string(),
                    ));
                }
                let state = session
                    .publish_namespace_request(request_id)
                    .map(|entry| entry.state)
                    .or_else(|| {
                        session
                            .namespace_subscription(request_id)
                            .map(|entry| entry.state)
                    })
                    .or_else(|| {
                        session
                            .track_subscription(request_id)
                            .map(|entry| entry.state)
                    });
                match state {
                    Some(NamespaceRequestState::Established) => (true, false),
                    Some(NamespaceRequestState::Terminated) => (false, true),
                    _ => (false, false),
                }
            };
            if established {
                return Ok(());
            }
            if terminated {
                let detail = self
                    .idle_driver()
                    .request_error(request_id)
                    .map(|(code, reason)| {
                        format!(": code={code} reason={}", crate::sanitize_for_log(reason))
                    })
                    .unwrap_or_default();
                return Err(TransportError::Internal(format!(
                    "request {request_id} rejected{detail}"
                )));
            }
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(50), self.pump_once()).await
            {
                result?;
            }
        }
    }

    /// 自側が持つ購読の track 名を返す (publisher 側)
    ///
    /// `SessionEvent::OpenFillFetchStream` は track 名を持たないため、その
    /// `subscription_request_id` (fill 対象 subscription の Request ID) を渡して
    /// FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE (§9.19.15) が対象とする track を引く。
    /// 回収済みの request では `None` を返す (`Subscription` は `Pending` でも存在する)。
    pub fn subscription_track_name(&self, subscription_request_id: u64) -> Option<Vec<u8>> {
        lock_session(&self.session)
            .subscription(subscription_request_id)
            .map(|subscription| subscription.track_name.clone())
    }

    /// 自側が持つ購読の GROUP_ORDER パラメータ値を返す (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter): GROUP_ORDER は SUBSCRIBE
    /// に載り、省略時は publisher の選好 (`DEFAULT_PUBLISHER_GROUP_ORDER`) または Ascending に
    /// なる。fill fetch stream が購読から継承する GROUP_ORDER の明示値を引くために使う。
    /// 回収済みの request では `None` を返す。
    pub fn subscription_group_order(&self, subscription_request_id: u64) -> Option<u8> {
        lock_session(&self.session)
            .subscription(subscription_request_id)
            .and_then(|subscription| subscription.group_order)
    }

    /// SUBSCRIBE を発行して確立まで待ち、結果を組み立てる
    async fn subscribe_track_inner(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        mut parameters: MessageParameters,
        tokens: Option<&[AuthorizationToken]>,
    ) -> Result<SubscribeResult> {
        // C4M の AUTHORIZATION_TOKEN を追加する。呼び出し側が渡した LOCATION_FILTER などは
        // そのまま残す (draft-ietf-moq-transport-23 §9.19.2 (AUTHORIZATION TOKEN Parameter))
        // `None` は URL 由来の `cat_tokens`、`Some(&[])` はトークン無しを表す
        parameters = match tokens {
            Some(tokens) => with_auth_parameters(parameters, tokens),
            None => with_auth_parameters(parameters, &self.auth_tokens),
        };
        // 呼び出し側が SUBSCRIBER_PRIORITY を指定していればそれを優先し、既定値は
        // 指定が無い場合だけ追加する (draft-ietf-moq-transport-23 §9.19.7)
        parameters = with_default_subscriber_priority(parameters);
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_subscribe(namespace, track_name, parameters)
                .map_err(|e| TransportError::Internal(format!("send_subscribe: {e}")))?
        };
        self.drain_events().await?;
        self.wait_subscription_resolved(request_id).await?;
        let (request_id, track_alias, largest_object, track_properties) = {
            let session = lock_session(&self.session);
            let sub = session
                .subscription(request_id)
                .ok_or_else(|| TransportError::Internal("subscription disappeared".into()))?;
            let track_alias = sub.track_alias.ok_or_else(|| {
                TransportError::Internal("SUBSCRIBE_OK without track_alias".into())
            })?;
            (
                sub.request_id,
                track_alias,
                sub.largest_location,
                sub.peer_track_properties.clone(),
            )
        };
        tracing::info!("SUBSCRIBE_OK: request_id={request_id}, alias={track_alias}");
        Ok(SubscribeResult {
            request_id,
            track_alias,
            largest_object,
            track_properties,
        })
    }

    /// FETCH を発行する (subscriber 側)
    ///
    /// draft-ietf-moq-transport-23 §9.11 (FETCH)。取り出す範囲は LOCATION_FILTER パラメータで
    /// 指定する。応答は [`ClientEvent::Session`] の [`SessionEvent::FetchOkReceived`]
    /// (応答範囲の終端 Location) または [`SessionEvent::RequestErrorReceived`] として届く。
    /// 拒否 (REQUEST_ERROR) は [`MoqtClient::next_event`] で届き、Retry Interval
    /// (`retry_interval`) と Error Details (`error_details`。REDIRECT の移動先は
    /// `error_details.redirect()`) も含む。
    /// 応答範囲の終端は LARGEST_OBJECT が要求範囲内ならその値、そうでなければ要求で明示した
    /// End Location になる (§3.2 (Fetch) / §3.2.2 (Gaps in a Fetch Stream))。Track の終端は
    /// 応答ストリームの End of Group / End of Track で届く (§11.4.2.2 (Prior Object Fields))。
    /// FETCH_OK のあと、応答の Object と End of Range は peer が開いた uni stream に載るため、
    /// [`DataPlaneHandle::recv_data_stream_type`] などで読む。
    ///
    /// track に紐づく C4M 認可トークンは、SUBSCRIBE / REQUEST_UPDATE と同じく
    /// AUTHORIZATION_TOKEN (0x03) としてすべて付与する
    /// (draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization))。
    ///
    /// # Errors
    ///
    /// Session が確立していない場合、peer の GOAWAY を受信済みの場合、パラメータが
    /// §9.11 / §9.19 の規則に反する場合に [`TransportError`] になる。
    pub async fn fetch(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        parameters: MessageParameters,
    ) -> Result<u64> {
        self.fetch_inner(namespace, track_name, parameters, None)
            .await
    }

    /// 提示する認可トークンを指定して FETCH を発行する (subscriber 側)
    ///
    /// `tokens` を空にした場合は URL 由来の `cat_tokens` を自動付与しない。`tokens` を
    /// 指定した場合は URL 由来の `cat_tokens` を自動付与せず、指定したトークンを追加する。
    /// `parameters` に既に AUTHORIZATION_TOKEN が含まれる場合はそのまま残る。既存の
    /// `fetch` は従来どおり URL 由来の `cat_tokens` を使う。
    /// track に紐づく認可トークンの提示は draft-ietf-moq-msf-02 §11.5.3 (Presenting
    /// Authorization) に従う。draft 由来であり将来の改版で変わる可能性がある。
    ///
    /// # Errors
    ///
    /// Session が確立していない場合、peer の GOAWAY を受信済みの場合、パラメータが
    /// FETCH の規則に反する場合に [`TransportError`] になる。
    pub async fn fetch_with_parameters_and_auth_tokens(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        parameters: MessageParameters,
        tokens: &[AuthorizationToken],
    ) -> Result<u64> {
        self.fetch_inner(namespace, track_name, parameters, Some(tokens))
            .await
    }

    async fn fetch_inner(
        &mut self,
        namespace: TrackNamespace,
        track_name: Vec<u8>,
        parameters: MessageParameters,
        tokens: Option<&[AuthorizationToken]>,
    ) -> Result<u64> {
        // `None` は URL 由来の `cat_tokens`、`Some(&[])` はトークン無しを表す
        let parameters = match tokens {
            Some(tokens) => with_auth_parameters(parameters, tokens),
            None => with_auth_parameters(parameters, &self.auth_tokens),
        };
        let request_id = {
            let mut session = lock_session(&self.session);
            session
                .send_fetch(namespace, track_name, parameters)
                .map_err(|e| TransportError::Internal(format!("send_fetch: {e}")))?
        };
        tracing::info!("Sent FETCH: request_id={request_id}");
        self.drain_events().await?;
        Ok(request_id)
    }

    async fn wait_subscription_resolved(&mut self, request_id: u64) -> Result<()> {
        loop {
            // 応答を待つ間も Session の期限を進める。これがないと、応答を返さない peer に
            // 対して control message timeout が発火せず、移行処理が transport の切断まで
            // 戻らなくなる。
            self.tick_now();
            self.drain_events().await?;
            self.acknowledge_pending_updates().await?;
            {
                let session = lock_session(&self.session);
                if session.state() != SessionState::Established {
                    return Err(TransportError::Internal(
                        "session closed while waiting for a request response".to_string(),
                    ));
                }
            }
            let state = {
                let session = lock_session(&self.session);
                session.subscription(request_id).map(|sub| sub.state)
            };
            match state {
                Some(SubscriptionState::Established) => return Ok(()),
                Some(SubscriptionState::Terminated) => {
                    // 拒否の理由が分かっていれば添える (relay 側の判断を調べるため)
                    let detail = self
                        .idle_driver()
                        .request_error(request_id)
                        .map(|(code, reason)| {
                            format!(
                                ": code={code} normalized_code={} reason={}",
                                normalize_request_error_code(code),
                                crate::sanitize_for_log(reason)
                            )
                        })
                        .unwrap_or_default();
                    return Err(TransportError::Internal(format!(
                        "request {request_id} rejected{detail}"
                    )));
                }
                _ => {}
            }
            // メッセージ到着だけを待つと、応答を返さない peer に対して tick が進まず
            // control message timeout が発火しない。短い周期で待ちを区切り、次のループ
            // 先頭で時刻を進める (`pump_once` は select! で作られており、キャンセルしても
            // チャネルからメッセージを取りこぼさない)。
            match tokio::time::timeout(Duration::from_millis(50), self.pump_once()).await {
                Ok(result) => result?,
                // タイムアウトしたら次のループ先頭で tick を進める
                Err(_) => continue,
            }
        }
    }

    /// 次のイベントを返す
    ///
    /// session の注目イベント (GoawayReceived / GoawayDrainReady / CloseSession / PeerClosed /
    /// PublishDoneReceived / ResetDataStream / OpenFillFetchStream / FetchOkReceived /
    /// TrackStatusUnsupported / RequestErrorReceived / MalformedTrack の RequestTerminated /
    /// PublishNamespaceReceived / SubscribeNamespaceReceived / SubscribeTracksReceived /
    /// SubscribeTracksUpdated / SubscribeTracksTerminated / NamespaceReceived /
    /// NamespaceDoneReceived / PublishSkippedReceived /
    /// `send_publish_track` の対象 Request ID の RequestOkReceived) に加えて、peer (MOQT relay) から届いた要求を
    /// [`ClientEvent::Request`]、REQUEST_UPDATE を [`ClientEvent::RequestUpdate`] として返す。
    /// 未処理の要求が溜まっている場合はそちらを優先して返す (アプリ向けキュー
    /// (`incoming_updates` / `incoming_requests`) は notable イベントより優先する)。
    /// REQUEST_UPDATE は応答を待たせると peer の control message timeout を招くため、
    /// 要求より先に返す。
    ///
    /// Session のイベントは `drain_events` で I/O 操作へ変換し、固定の notable イベントと
    /// `send_publish_track` の対象 Request ID の RequestOkReceived は `notable_events` 経由で返す。
    ///
    /// `RequestErrorReceived` は FETCH に限らず、自側が送った SUBSCRIBE / PUBLISH /
    /// TRACK_STATUS / REQUEST_UPDATE の拒否でも届く。`subscribe_track` / `publish_track` は
    /// 同期 API として戻り値でも失敗を返すため、同じ request の拒否がこのイベントでも
    /// 届き得る (戻り値は同期 API の失敗、イベントはセッションの通知であり、Retry Interval と
    /// Error Details はイベントにだけ載る)。
    ///
    /// `tokio::select!` の分岐が破棄されても、受信した入力や送出途中の指示は失われない。
    /// 次の駆動時には、保留中の I/O を最初から繰り返さず、続きから処理する。
    pub async fn next_event(&mut self) -> Result<Option<ClientEvent>> {
        loop {
            self.finish_driver_work().await?;
            let driver = self.idle_driver();
            if let Some(update) = driver.incoming_updates.pop_front() {
                return Ok(Some(ClientEvent::RequestUpdate(update)));
            }
            if let Some(request) = driver.incoming_requests.pop_front() {
                return Ok(Some(ClientEvent::Request(request)));
            }
            self.drain_events().await?;
            let driver = self.idle_driver();
            // 同じ drain で積まれた更新要求は CloseSession 等より先に配送する。
            if !driver.incoming_updates.is_empty() || !driver.incoming_requests.is_empty() {
                continue;
            }
            if let Some(event) = driver.notable_events.pop_front() {
                return Ok(Some(ClientEvent::Session(event)));
            }
            self.pump_once().await?;
        }
    }

    /// peer から届いた要求に SUBSCRIBE_OK で応答する (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): SUBSCRIBE_OK は REQUEST_OK の別名であり、
    /// 応答は要求と同じ bidi request stream に載る。
    pub async fn send_subscribe_ok(
        &mut self,
        request_id: u64,
        track_alias: u64,
        parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_subscribe_ok(request_id, track_alias, parameters, track_properties)
                .map_err(|e| TransportError::Internal(format!("send_subscribe_ok: {e}")))?;
        }
        self.drain_events().await
    }

    /// peer から届いた FETCH の初回成功応答 (REQUEST_OK、別名 FETCH_OK) を送る (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery): publisher は FETCH 応答用の
    /// uni stream を開き、FETCH_HEADER (要求の Request ID) に続けて Object を書く。
    /// Object の送信は §3.2 (Fetch) により FETCH_OK の前後どちらでもよい。
    ///
    /// 応答範囲の終端は Session が要求範囲と LARGEST_OBJECT から導出する (§3.2 (Fetch))。
    /// 自前のキャッシュ等で Track の Largest Object を把握している場合は `parameters` に
    /// LARGEST_OBJECT を載せること。Largest Object が要求範囲内なら応答はそこへ切り詰められ、
    /// LARGEST_OBJECT が応答に載る。範囲外なら要求で明示した End Location が終端になる。
    pub async fn send_fetch_ok(
        &mut self,
        request_id: u64,
        parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_fetch_ok(request_id, parameters, track_properties)
                .map_err(|e| TransportError::Internal(format!("send_fetch_ok: {e}")))?;
        }
        self.drain_events().await
    }

    /// peer から届いた REQUEST_UPDATE に REQUEST_OK で応答する
    ///
    /// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 受信側は必ず 1 通の
    /// REQUEST_OK または REQUEST_ERROR を返す。REQUEST_UPDATE_OK に載せる
    /// パラメータは無いため空で送る (LARGEST_OBJECT / EXPIRES は publisher が
    /// 状態を通知したい場合に載せるもので、本 example は購読状態を session 層に
    /// 持たせているため送らない)。
    pub async fn send_request_ok(&mut self, request_id: u64) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_request_ok(request_id, MessageParameters::new(), TrackProperties::new())
                .map_err(|e| TransportError::Internal(format!("send_request_ok: {e}")))?;
        }
        self.drain_events().await
    }

    /// peer から届いた要求を REQUEST_ERROR で拒否する (publisher 側)
    pub async fn send_request_error(
        &mut self,
        request_id: u64,
        error_code: u64,
        reason: &str,
    ) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            let phrase = ReasonPhrase::new(reason)
                .map_err(|e| TransportError::Internal(format!("reason phrase: {e}")))?;
            session
                .send_request_error(request_id, error_code, 0, phrase, ErrorDetails::new())
                .map_err(|e| TransportError::Internal(format!("send_request_error: {e}")))?;
        }
        self.drain_events().await
    }

    /// FETCH 応答ストリームを開き、Object を 1 件書いて FIN する (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §11.4.1 (Fetch Header): FETCH 応答は uni stream を開き、
    /// FETCH_HEADER (要求の Request ID) に続けて FETCH_STREAM_OBJECT を書く。
    /// 位置は最初の Object のため Group ID / Object ID を絶対値で載せる。
    pub async fn send_fetch_response(
        &mut self,
        request_id: u64,
        group_id: u64,
        object_id: u64,
        payload: &[u8],
        properties_data: Option<&[u8]>,
        publisher_priority: u8,
    ) -> Result<()> {
        let data_plane = self.data_plane();
        self.finish_driver_work().await?;
        let mut stream = self.handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());

        // Session に FETCH 応答 stream の open を通知する
        data_plane.send_fetch_header(stream_id, request_id)?;
        // 台帳に登録する
        self.idle_driver()
            .outgoing_fetch_streams
            .insert(stream_id.0, request_id);

        let mut buf = Vec::new();
        buf.extend_from_slice(&FetchHeader { request_id }.encode());
        let object = FetchStreamEntry::Object(FetchStreamObject {
            group_id: Some(group_id),
            subgroup_id: FetchSubgroupIdMode::Zero,
            object_id: Some(object_id),
            // 最初の Object は prior Object を持たないため Publisher Priority を明示する
            // (draft-ietf-moq-transport-23 §11.4.1.1 (Flags))
            publisher_priority: Some(publisher_priority),
            has_properties: properties_data.is_some(),
            is_datagram_origin: false,
            payload_length: payload.len() as u64,
        });
        object
            .encode(properties_data, FetchPriorContext::First, &mut buf)
            .map_err(|e| TransportError::Internal(format!("fetch object encode: {e}")))?;
        buf.extend_from_slice(payload);

        data_plane.send_fetch_object(
            stream_id,
            &Location {
                group_id,
                object_id,
            },
        )?;
        stream.send(Bytes::from(buf)).await?;
        stream.finish().await?;
        data_plane.send_fetch_data_stream_closed(stream_id)?;
        Ok(())
    }

    /// FETCH 応答ストリームを開き、FETCH_HEADER を書く (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §11.4.1 (Fetch Header): FETCH 応答は uni stream を開き、
    /// FETCH_HEADER (要求の Request ID) に続けて Object と End of Range を書く。
    /// [`send_fetch_response`](Self::send_fetch_response) が「Object 1 件で FIN」するのに対し、
    /// こちらは保持している複数の Object と End of Range を 1 本の stream に並べて書く。
    ///
    /// 返る [`FetchResponseWriter`] で Object と End of Range を書き、最後に
    /// [`FetchResponseWriter::finish`] で FIN する。
    pub async fn open_fetch_response(&mut self, request_id: u64) -> Result<FetchResponseWriter> {
        let data_plane = self.data_plane();
        self.finish_driver_work().await?;
        let mut stream = self.handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());

        // Session に FETCH 応答 stream の open を通知する
        data_plane.send_fetch_header(stream_id, request_id)?;
        self.idle_driver()
            .outgoing_fetch_streams
            .insert(stream_id.0, request_id);

        let encoder = FetchStreamEncoder::new(request_id);
        stream.send(Bytes::from(encoder.encode_header())).await?;
        Ok(FetchResponseWriter {
            stream,
            data_plane,
            stream_id,
            encoder,
        })
    }

    /// fill fetch stream を開き、FETCH_HEADER を書く (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.4.1 (Opening and Closing Fill
    /// Fetch Streams): fill fetch stream は起因メッセージの Request ID を載せた FETCH_HEADER に
    /// 続けて fill range の Object と End of Range を書き、FIN で閉じる。FETCH_OK は送らない。
    ///
    /// 返る [`FetchResponseWriter`] で Object と End of Range を書き、最後に
    /// [`FetchResponseWriter::finish`] で FIN する。`fill_request_id` には起因メッセージの
    /// Request ID (REQUEST_UPDATE 起因なら REQUEST_UPDATE 自身の Request ID) を渡す。
    /// `outgoing_fetch_streams` には登録せず、Session の `outgoing_fill` を
    /// `send_fill_fetch_header` / `send_fetch_data_stream_closed` で更新する
    /// (`send_fill_fetch_response` と同じ会計)。
    pub async fn open_fill_fetch_response(
        &mut self,
        fill_request_id: u64,
    ) -> Result<FetchResponseWriter> {
        let data_plane = self.data_plane();
        let mut stream = self.handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());
        if let Err(e) = data_plane.send_fill_fetch_header(stream_id, fill_request_id) {
            // 開いた stream を閉じずに返すと、Session にも peer にも終端が伝わらない
            let _ = stream
                .reset(DataStreamResetReason::InternalError.error_code(), None)
                .await;
            return Err(e);
        }

        let encoder = FetchStreamEncoder::new(fill_request_id);
        let header = encoder.encode_header();
        if let Err(e) = stream.send(Bytes::from(header)).await {
            // header 登録後に送信できなかった場合は transport と Session の双方を閉じる
            let _ = stream
                .reset(DataStreamResetReason::InternalError.error_code(), None)
                .await;
            let _ = data_plane.send_fetch_data_stream_closed(stream_id);
            return Err(e);
        }
        Ok(FetchResponseWriter {
            stream,
            data_plane,
            stream_id,
            encoder,
        })
    }

    /// fill fetch stream を開いてカタログ Object を 1 つ送る (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §3.4.1 (Opening and Closing Fill Fetch
    /// Streams): `SessionEvent::OpenFillFetchStream` を受けた publisher は uni stream を開き、
    /// 起因メッセージの Request ID を載せた FETCH_HEADER に続けて fill range の Object を送り、
    /// FIN で閉じる。通常の FETCH 応答と異なり FETCH_OK は送らない。
    ///
    /// `outgoing_fetch_streams` には登録しない。peer の STOP_SENDING は Session が
    /// `outgoing_fill` を見て fill stream として吸収するため、FETCH 応答として扱うと
    /// subscription 側の会計が更新されない (`recv_data_stream_stop_sending` の doc 参照)。
    pub async fn send_fill_fetch_response(
        &mut self,
        fill_request_id: u64,
        group_id: u64,
        object_id: u64,
        payload: &[u8],
        publisher_priority: u8,
    ) -> Result<()> {
        let data_plane = self.data_plane();
        let mut stream = self.handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());
        if let Err(e) = data_plane.send_fill_fetch_header(stream_id, fill_request_id) {
            // 開いた stream を閉じずに返すと、Session にも peer にも終端が伝わらない
            let _ = stream
                .reset(DataStreamResetReason::InternalError.error_code(), None)
                .await;
            return Err(e);
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(
            &FetchHeader {
                request_id: fill_request_id,
            }
            .encode(),
        );
        let object = FetchStreamEntry::Object(FetchStreamObject {
            group_id: Some(group_id),
            subgroup_id: FetchSubgroupIdMode::Zero,
            object_id: Some(object_id),
            // 最初の Object は prior Object を持たないため Publisher Priority を明示する
            publisher_priority: Some(publisher_priority),
            has_properties: false,
            is_datagram_origin: false,
            payload_length: payload.len() as u64,
        });
        object
            .encode(None, FetchPriorContext::First, &mut buf)
            .map_err(|e| TransportError::Internal(format!("fill fetch object encode: {e}")))?;
        buf.extend_from_slice(payload);

        data_plane.send_fetch_object(
            stream_id,
            &Location {
                group_id,
                object_id,
            },
        )?;
        stream.send(Bytes::from(buf)).await?;
        stream.finish().await?;
        data_plane.send_fetch_data_stream_closed(stream_id)?;
        Ok(())
    }

    /// 応答できない fill fetch stream を開き、FETCH_HEADER の直後で reset する (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): fill fetch
    /// stream には REQUEST_ERROR が無いため、publisher は fill の失敗を reset で伝える。
    /// 「必要なら fill fetch stream を開き、FETCH_HEADER の直後で reset する」MUST があるため、
    /// 応答できない場合も stream を開いて reset する (無応答にすると peer が待ち続ける)。
    /// エラーコードは §12.5 (Stream Reset Error Codes) の `INTERNAL_ERROR` を使う。
    pub async fn reject_fill_fetch(&mut self, fill_request_id: u64) -> Result<()> {
        let data_plane = self.data_plane();
        let mut stream = self.handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());
        if let Err(e) = data_plane.send_fill_fetch_header(stream_id, fill_request_id) {
            let _ = stream
                .reset(DataStreamResetReason::InternalError.error_code(), None)
                .await;
            return Err(e);
        }
        let buf = FetchHeader {
            request_id: fill_request_id,
        }
        .encode();
        let result = async {
            stream.send(Bytes::from(buf)).await?;
            stream
                .reset(DataStreamResetReason::InternalError.error_code(), None)
                .await?;
            Ok(())
        }
        .await;
        let _ = data_plane.send_fetch_data_stream_closed(stream_id);
        result
    }

    /// Object を 1 つも含まない FETCH 応答ストリームを開く (publisher 側)
    ///
    /// draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery): 要求 range に Object が
    /// 1 つも無い場合、publisher は uni stream を開いて FETCH_HEADER だけを送り、FIN で閉じる。
    /// FETCH_OK はこの stream を開く前に別途送る (§9.3 (REQUEST_OK)。FETCH_OK は FETCH への
    /// REQUEST_OK の別名である (§1.5))。
    pub async fn send_empty_fetch_response(&mut self, request_id: u64) -> Result<()> {
        let data_plane = self.data_plane();
        self.finish_driver_work().await?;
        let mut stream = self.handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());

        // Session に FETCH 応答 stream の open を通知し、台帳に登録する
        data_plane.send_fetch_header(stream_id, request_id)?;
        self.idle_driver()
            .outgoing_fetch_streams
            .insert(stream_id.0, request_id);

        let buf = FetchHeader { request_id }.encode();
        stream.send(Bytes::from(buf)).await?;
        stream.finish().await?;
        data_plane.send_fetch_data_stream_closed(stream_id)?;
        Ok(())
    }

    /// Session::tick を呼び出す (GOAWAY_TIMEOUT の deadline 判定)
    ///
    /// 同期 API のため `drain_events` を呼べない。request の回収は Session のイベントを
    /// I/O へ変換し終えた後にだけ行う契約であり (`forget_ready_requests` /
    /// `cleanup_closed_requests` 参照)、
    /// ここでは行わない。
    pub fn tick(&mut self, now_ms: u64) {
        self.data_plane.with_session(|session| session.tick(now_ms));
    }

    /// クライアント生成時からの経過時間で [`Session::tick`] を呼び出す
    ///
    /// `tick` は呼び出し側が単調増加ミリ秒を渡す設計だが、受信待ちの内部ループ
    /// (`Self::wait_subscription_resolved`) はアプリの tick 周期に依存できない。
    /// 本メソッドでクライアント自身の起点から時刻を進める。
    pub fn tick_now(&mut self) {
        let now_ms = self.tick_epoch.elapsed().as_millis() as u64;
        self.tick(now_ms);
    }

    /// FETCH の bidi request stream を STOP_SENDING と RESET_STREAM で終端する
    ///
    /// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management) は、FETCH を取り消す
    /// subscriber に bidi request stream への STOP_SENDING を MUST で求める。
    /// draft 由来の仕様であり将来変更されうる。
    pub async fn stop_fetch_sending(&mut self, request_id: u64) -> Result<()> {
        self.finish_driver_work().await?;
        {
            let mut session = lock_session(&self.session);
            session
                .send_fetch_stop_sending(request_id)
                .map_err(|e| TransportError::Internal(format!("send_fetch_stop_sending: {e}")))?;
        }
        self.reset_request(request_id, false).await
    }

    /// 要求を打ち切り、要求ストリームの両方向を終端する。
    ///
    /// STOP_SENDING / RESET_STREAM の送出だけが失敗した場合は警告を記録して継続する。
    pub async fn stop_sending(&mut self, request_id: u64) -> Result<()> {
        self.finish_driver_work().await?;
        {
            let mut session = lock_session(&self.session);
            session
                .stop_sending(request_id)
                .map_err(|e| TransportError::Internal(format!("stop_sending: {e}")))?;
        }
        self.reset_request(request_id, true).await
    }

    /// 指定した request に対して REQUEST_UPDATE を送信する (subscriber 側)
    ///
    /// SUBSCRIBE / PUBLISH と同じ C4M 認可トークンを AUTHORIZATION_TOKEN (0x03) として
    /// 載せる。更新対象の track に紐づくトークンは、SUBSCRIBE などの元の要求だけで
    /// なく REQUEST_UPDATE にも付与しなければならない
    /// (draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization))。
    pub async fn send_request_update(
        &mut self,
        request_id: u64,
        parameters: MessageParameters,
    ) -> Result<()> {
        self.send_request_update_inner(request_id, parameters, None)
            .await
    }

    /// 提示する認可トークンを指定して REQUEST_UPDATE を送信する (subscriber 側)
    ///
    /// `tokens` を空にした場合は URL 由来の `cat_tokens` を自動付与しない。`tokens` を
    /// 指定した場合は URL 由来の `cat_tokens` を自動付与せず、指定したトークンを追加する。
    /// `parameters` に既に AUTHORIZATION_TOKEN が含まれる場合はそのまま残る。既存の
    /// `send_request_update` は従来どおり URL 由来の `cat_tokens` を使う。
    /// track に紐づく認可トークンの提示は draft-ietf-moq-msf-02 §11.5.3 (Presenting
    /// Authorization) に従う。draft 由来であり将来の改版で変わる可能性がある。
    ///
    /// # Errors
    ///
    /// Session が確立していない場合、peer の GOAWAY を受信済みの場合、未知の request id を
    /// 指定した場合、更新回数が上限に達した場合、パラメータが REQUEST_UPDATE の規則に
    /// 反する場合に [`TransportError`] になる。
    pub async fn send_request_update_with_parameters_and_auth_tokens(
        &mut self,
        request_id: u64,
        parameters: MessageParameters,
        tokens: &[AuthorizationToken],
    ) -> Result<()> {
        self.send_request_update_inner(request_id, parameters, Some(tokens))
            .await
    }

    async fn send_request_update_inner(
        &mut self,
        request_id: u64,
        parameters: MessageParameters,
        tokens: Option<&[AuthorizationToken]>,
    ) -> Result<()> {
        // `None` は URL 由来の `cat_tokens`、`Some(&[])` はトークン無しを表す
        let parameters = match tokens {
            Some(tokens) => with_auth_parameters(parameters, tokens),
            None => with_auth_parameters(parameters, &self.auth_tokens),
        };
        {
            let mut session = lock_session(&self.session);
            session
                .send_request_update(request_id, parameters)
                .map_err(|e| TransportError::Internal(format!("send_request_update: {e}")))?;
        }
        self.drain_events().await?;
        tracing::info!("Sent REQUEST_UPDATE (request_id={request_id})");
        Ok(())
    }

    /// GOAWAY を送信する (draft-ietf-moq-transport-23 §9.2 (GOAWAY))
    ///
    /// graceful shutdown の開始を peer に通知する。
    pub async fn send_goaway(&mut self, new_session_uri: Vec<u8>, timeout_ms: u64) -> Result<()> {
        {
            let mut session = lock_session(&self.session);
            session
                .send_goaway(new_session_uri, timeout_ms)
                .map_err(|e| TransportError::Internal(format!("send_goaway: {e}")))?;
        }
        self.drain_events().await?;
        tracing::info!("Sent GOAWAY (timeout={timeout_ms}ms)");
        Ok(())
    }

    /// 制御メッセージ応答待ちタイムアウト (ms) を取得する
    pub fn control_message_timeout_ms(&self) -> Option<u64> {
        let session = lock_session(&self.session);
        session.control_message_timeout_ms()
    }

    /// 制御メッセージ応答待ちタイムアウト (ms) を設定する
    pub fn set_control_message_timeout_ms(&mut self, timeout_ms: Option<u64>) {
        let mut session = lock_session(&self.session);
        session.set_control_message_timeout_ms(timeout_ms);
    }

    /// 同期待機中に届いた REQUEST_UPDATE へ REQUEST_OK を返すかどうかを設定する
    ///
    /// 有効にすると、[`Self::publish_track`] や [`Self::publish_namespace`] などの応答待ちの間に
    /// 届いた REQUEST_UPDATE へ、待機を続けながら REQUEST_OK を返す。応答済みの更新は
    /// 待機完了後に [`IncomingRequestUpdate::is_acknowledged`] が `true` のイベントとして
    /// アプリへ届く。アプリはその場合に [`Self::send_request_ok`] を再度呼ばないこと。
    /// 既定は無効。
    pub fn set_acknowledge_request_updates_while_waiting(&mut self, enabled: bool) {
        self.acknowledge_request_updates_while_waiting = enabled;
    }

    /// 指定 Request ID の subscription の Start Location を取得する
    ///
    /// 解決済みの Location Filter の Start Location を返す。Location Filter が無い (unfiltered)
    /// 場合と該当 subscription が無い場合はどちらも `None` を返す。
    /// この値は REQUEST_UPDATE で更新されうるため、Subgroup の終端方法を決める側
    /// (draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams)) が時点を決めて読む。
    pub fn subscription_filter_start(&self, request_id: u64) -> Option<Location> {
        let session = lock_session(&self.session);
        session.subscription(request_id)?.filter_start
    }

    /// Data Stream タイムアウト (ms) を取得する
    pub fn data_stream_timeout_ms(&self) -> Option<u64> {
        let session = lock_session(&self.session);
        session.data_stream_timeout_ms()
    }

    /// Data Stream タイムアウト (ms) を設定する
    pub fn set_data_stream_timeout_ms(&mut self, timeout_ms: Option<u64>) {
        let mut session = lock_session(&self.session);
        session.set_data_stream_timeout_ms(timeout_ms);
    }

    /// セッションを明示的にクローズする
    ///
    /// `Session::close` を呼び出し、`CloseSession` イベントを drain して
    /// transport 層に接続クローズを伝える。`reason` には静的な英語文言だけでなく、
    /// アプリが組み立てた動的な文字列も渡せる。
    pub async fn close(&mut self, code: u64, reason: impl Into<Cow<'static, str>>) -> Result<()> {
        let reason = reason.into();
        {
            let mut session = lock_session(&self.session);
            session.close(code, reason.clone());
        }
        self.drain_events().await?;
        // コード 0 以外はエラー終了なので "gracefully" とは出さない。
        // アプリ側が `Session closed: {:#x} {}` を警告として記録するため、
        // ここでは通常終了と同じ info を出さず debug に留める
        if code == 0 {
            tracing::info!("Session closed gracefully");
        } else {
            tracing::debug!("Session close sent: {code:#x} {reason}");
        }
        Ok(())
    }

    /// namespace request の状態を参照する (テスト専用)
    #[cfg(test)]
    pub(crate) fn publish_namespace_request_state(
        &self,
        request_id: u64,
    ) -> Option<NamespaceRequestState> {
        lock_session(&self.session)
            .publish_namespace_request(request_id)
            .map(|request| request.state)
    }

    /// namespace subscription の状態を参照する (テスト専用)
    #[cfg(test)]
    pub(crate) fn namespace_subscription_state(
        &self,
        request_id: u64,
    ) -> Option<NamespaceRequestState> {
        lock_session(&self.session)
            .namespace_subscription(request_id)
            .map(|request| request.state)
    }

    /// track subscription の状態を参照する (テスト専用)
    #[cfg(test)]
    pub(crate) fn track_subscription_state(
        &self,
        request_id: u64,
    ) -> Option<NamespaceRequestState> {
        lock_session(&self.session)
            .track_subscription(request_id)
            .map(|request| request.state)
    }

    /// Session の状態を参照する (テスト専用)
    #[cfg(test)]
    pub(crate) fn session_state_for_test(&self) -> SessionState {
        lock_session(&self.session).state()
    }

    /// ドライバーを 1 回だけ駆動する (テスト専用)
    #[cfg(test)]
    pub(crate) async fn pump_once_for_test(&mut self) -> Result<()> {
        self.pump_once().await
    }

    fn idle_driver(&mut self) -> &mut SessionDriver {
        match self.driver.as_mut() {
            Some(DriverSlot::Idle(driver)) => driver,
            _ => unreachable!("driver still has in-flight work"),
        }
    }

    /// ドライバーを所有する Future を、現在の API 呼び出しではなくクライアントへ格納する。
    /// 受信確定後には await を挟まず、I/O 開始前に必ず格納を済ませる。
    fn start_driver_work<F>(&mut self, work: impl FnOnce(Box<SessionDriver>) -> F)
    where
        F: Future<Output = (Box<SessionDriver>, Result<()>)> + Send + Sync + 'static,
    {
        let Some(DriverSlot::Idle(driver)) = self.driver.take() else {
            unreachable!("driver work already in progress");
        };
        self.driver = Some(DriverSlot::Working(Box::pin(work(driver))));
    }

    async fn finish_driver_work(&mut self) -> Result<()> {
        let Some(DriverSlot::Working(work)) = self.driver.as_mut() else {
            return Ok(());
        };
        let (driver, result) = work.await;
        self.driver = Some(DriverSlot::Idle(driver));
        result
    }

    async fn drain_events(&mut self) -> Result<()> {
        self.finish_driver_work().await?;
        self.start_driver_work(|mut driver| async move {
            let result = driver.drain_events().await;
            (driver, result)
        });
        self.finish_driver_work().await
    }

    async fn pump_once(&mut self) -> Result<()> {
        self.finish_driver_work().await?;
        let input = self.idle_driver().receive().await;
        self.start_driver_work(move |mut driver| async move {
            let result = driver.handle_input(input).await;
            (driver, result)
        });
        self.finish_driver_work().await
    }

    async fn reset_request(&mut self, request_id: u64, stop_sending: bool) -> Result<()> {
        // 呼び出し側が Session を更新した時点で idle のため、待機せずに処理を確定する。
        self.start_driver_work(move |mut driver| async move {
            let result = driver.reset_request(request_id, stop_sending).await;
            (driver, result)
        });
        self.finish_driver_work().await
    }
}

impl SessionDriver {
    /// 同期的な要求待ちに拒否理由を添える。`next_event` にも渡すためキューには残す。
    fn request_error(&self, request_id: u64) -> Option<(u64, &str)> {
        self.notable_events
            .iter()
            .rev()
            .find_map(|event| match event {
                SessionEvent::RequestErrorReceived {
                    request_id: rejected_id,
                    error_code,
                    reason,
                    ..
                } if *rejected_id == request_id => Some((*error_code, reason.as_str())),
                _ => None,
            })
    }

    /// bidi 受信タスクへ STOP_SENDING を指示する (失敗は warn のみ)
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection):
    /// 受信方向の cancel は STOP_SENDING で行う。
    async fn request_stop_sending(&mut self, request_id: u64, error_code: u64) {
        let Some(stop_tx) = self.bidi_stop_txs.remove(&request_id) else {
            tracing::warn!(
                "Failed to send STOP_SENDING: no bidi receive task (request_id={request_id})"
            );
            return;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        let command = StopSendingCommand {
            error_code,
            ack: ack_tx,
        };
        if stop_tx.send(command).await.is_err() {
            tracing::warn!(
                "Failed to send STOP_SENDING: bidi receive task already finished (request_id={request_id})"
            );
            return;
        }
        // 受信タスクが bidi メッセージ送信でブロックしている場合に備え、ack 待ちに上限を設ける
        match tokio::time::timeout(std::time::Duration::from_secs(1), ack_rx).await {
            Ok(Ok(Ok(()))) => tracing::info!("Sent STOP_SENDING (request_id={request_id})"),
            Ok(Ok(Err(e))) => {
                tracing::warn!("Failed to send STOP_SENDING (request_id={request_id}): {e}");
            }
            Ok(Err(_)) => {
                tracing::warn!(
                    "Failed to send STOP_SENDING: bidi receive task dropped the command (request_id={request_id})"
                );
            }
            Err(_) => {
                tracing::warn!(
                    "Failed to send STOP_SENDING: timed out waiting for the bidi receive task (request_id={request_id})"
                );
            }
        }
    }

    async fn reset_request(&mut self, request_id: u64, stop_sending: bool) -> Result<()> {
        self.drain_events().await?;
        // draft-ietf-moq-transport-23 §6.4.2.3 / §12.5: 自側の送信を CANCELLED で打ち切る。
        // FETCH の受信方向を終端する指示は Session が発行し、上の drain で処理済みである。
        // draft 由来の仕様であり将来変更されうる。
        let error_code = DataStreamResetReason::Cancelled.error_code();
        if let Some(mut send) = self.bidi_sends.remove(&request_id)
            && let Err(e) = send.reset(error_code, None).await
        {
            tracing::warn!(
                "Failed to reset the bidi request stream (request_id={request_id}): {e}"
            );
        }
        // 受信タスクが停止すると peer の FIN / RESET を観測できないため、回収対象へ登録する。
        self.closed_request_streams.insert(request_id);
        if stop_sending {
            self.request_stop_sending(request_id, error_code).await;
        }
        Ok(())
    }

    async fn receive(&mut self) -> DriverInput {
        tokio::select! {
            result = self.control_rx.recv() => DriverInput::Control(result),
            message = self.bidi_rx.recv() => DriverInput::Bidi(message),
            () = self.data_plane.events_ready.notified() => DriverInput::LocalEvents,
            observed = async {
                match self.stop_sending_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => DriverInput::StopSending(observed),
            // WebTransport の WT_CLOSE_SESSION は制御ストリームの終端より先に観測できる。
            // セッション状態の変化を直接待ち、終了コードを失わずに終了イベントを発行する
            () = wait_wt_session_terminated(&mut self.wt_session_state) => {
                DriverInput::WtSessionTerminated
            }
        }
    }

    /// peer 起点のセッション終了を Session へ通知する
    ///
    /// transport のエラーが QUIC の application error code を運んでいればそのコードを、
    /// 運んでいなければ transport が観測した `WT_CLOSE_SESSION` の終了コードと理由を使う。
    /// コードを取得できない場合と、Session が既に Closing / Closed の場合は何もせず `false` を
    /// 返す (後続の control stream 終了通知を no-op にする既存のガードが働く)。
    async fn notify_peer_session_closed(&self, error: Option<&TransportError>) -> bool {
        let close = match error.and_then(peer_session_close_from_error) {
            Some(close) => Some(close),
            None => self.handle.peer_session_close().await,
        };
        let Some(close) = close else {
            return false;
        };
        let mut session = lock_session(&self.session);
        if matches!(
            session.state(),
            SessionState::Closing | SessionState::Closed
        ) {
            return false;
        }
        session.recv_session_closed(close.code, close.reason);
        true
    }

    /// 受信した入力を Session に渡し、その結果を I/O に反映する。
    async fn handle_input(&mut self, input: DriverInput) -> Result<()> {
        match input {
            DriverInput::Control(maybe) => {
                let Some(res) = maybe else {
                    // 制御チャネルが閉じた。peer 起点のセッション終了を観測していれば、
                    // 終了イベントをアプリへ届ける (以降の呼び出しはエラーになる)
                    if self.notify_peer_session_closed(None).await {
                        self.drain_events().await?;
                        return Ok(());
                    }
                    return Err(TransportError::Internal("control channel closed".into()));
                };
                match res {
                    Ok(StreamRead::Value(msg)) => {
                        let recv_result = {
                            let mut session = lock_session(&self.session);
                            session.recv_control(msg)
                        };
                        if let Err(e) = recv_result {
                            // Session は `fail` で `CloseSession` を積んでいる。`drain_events` が
                            // その `CloseSession` を処理して `handle.close` で終了コードを送る。
                            // `lock_session` のガードは `drain_events` の前に落とす (同一 Mutex の
                            // 再ロックで停止するため)。`pump_once` はこの後 error を返すので、
                            // アプリは同じ呼び出しで `CloseSession` イベントを観測しない。
                            // 終了コードは transport の close として peer が観測する。
                            self.drain_events().await?;
                            return Err(TransportError::Internal(format!("recv_control: {e}")));
                        }
                    }
                    Ok(StreamRead::Closed(end)) => {
                        // peer が transport 層でセッションを終了していれば、その終了コードと
                        // 理由をセッション終了として扱う。単なる control stream の不正終端
                        // (§6.3 違反) は従来どおり CLOSED_CONTROL_STREAM として扱う。
                        if !self.notify_peer_session_closed(None).await {
                            let mut session = lock_session(&self.session);
                            let _ = session.recv_control_stream_closed(end);
                        }
                    }
                    Err(e) => {
                        // peer の接続終了 (QUIC の CONNECTION_CLOSE / WebTransport の
                        // WT_CLOSE_SESSION に伴うストリーム中断) は control stream の
                        // 受信エラーとして現れる。終了コードを取得できた場合はセッション終了
                        // イベントとしてアプリへ届け、エラーを返さない。
                        if !self.notify_peer_session_closed(Some(&e)).await {
                            return Err(e);
                        }
                    }
                }
                self.drain_events().await?;
            }
            DriverInput::WtSessionTerminated => {
                // peer 起点の終了 (ClosedByPeer) なら終了コードと理由が記録されている。
                // 自側の close や接続エラーでは通知しない (それぞれ CloseSession / 受信エラーが扱う)。
                self.notify_peer_session_closed(None).await;
                // 同じ終了状態で `receive` が完了し続けないよう、待機を終える
                self.wt_session_state = None;
                self.drain_events().await?;
            }
            DriverInput::Bidi(maybe) => {
                let Some(message) = maybe else {
                    return Err(TransportError::Internal("bidi channel closed".into()));
                };
                match message {
                    BidiMessage::Response(rid, res) => {
                        match res? {
                            StreamRead::Value(msg) => {
                                let recv_result = {
                                    let mut session = lock_session(&self.session);
                                    session.recv_stream_message(rid, msg)
                                };
                                if let Err(e) = recv_result {
                                    // control stream と同じく、Session が積んだ `CloseSession` を
                                    // `drain_events` で処理してから error を返す。ガードは
                                    // `drain_events` の前に落とす。
                                    self.drain_events().await?;
                                    return Err(TransportError::Internal(format!(
                                        "recv_stream_message: {e}"
                                    )));
                                }
                                self.drain_events().await?;
                            }
                            StreamRead::Closed(end) => {
                                // peer の RESET_STREAM / FIN による終端。同じ cancel に対する
                                // RESET_STREAM と STOP_SENDING の 2 回目の通知は Session が
                                // no-op で吸収する。
                                // 回収済み request (malformed 終端後など) への遅延 close は Session が
                                // no-op 吸収するため、回収対象として登録しない (登録すると誰も除去できない)
                                let register_for_cleanup = {
                                    let mut session = lock_session(&self.session);
                                    if session.recv_request_stream_closed(rid, end).is_err() {
                                        false
                                    } else {
                                        // 正常に終端した request と、STOP_SENDING 側で終端済みの
                                        // request を回収対象にする
                                        session.subscription(rid).is_some()
                                            || session.fetch(rid).is_some()
                                    }
                                };
                                if register_for_cleanup {
                                    self.closed_request_streams.insert(rid);
                                }
                                tracing::debug!("bidi stream {rid} closed by peer");
                                self.drain_events().await?;
                            }
                        }
                    }
                    BidiMessage::PeerRequestError(e) => {
                        // peer request の開始メッセージを復号できない以上この session は
                        // 継続できない。終了コードの決定は呼び出し側 (pipeline) に委ねる。
                        return Err(e);
                    }
                    BidiMessage::PeerRequest {
                        request_id,
                        message,
                        send,
                        stop_tx,
                    } => {
                        // peer (relay) が開始した request stream の受理。
                        // 先頭メッセージを Session に通知して状態を作り、応答用の送信半を
                        // 登録したうえでアプリへ引き渡す。
                        let accepted = {
                            let mut session = lock_session(&self.session);
                            session.recv_request(message.clone())
                        };
                        match accepted {
                            Ok(()) => {}
                            Err(RecvRequestError::Session(_)) => {
                                // parity 違反 / Request ID 重複で Session は closing に遷移して
                                // CloseSession を積んでいる。終了コード付きで閉じるため
                                // drain_events に処理させる (TransportError::Internal に写して
                                // ? で伝播させると drain_events を飛ばし、終了コードが peer に
                                // 届かない)
                                self.drain_events().await?;
                                return Ok(());
                            }
                            Err(e) => {
                                // SETUP 完了前の到着など。Session は状態を変えていない。
                                return Err(TransportError::Internal(format!("recv_request: {e}")));
                            }
                        }
                        self.bidi_sends.insert(request_id, send);
                        self.bidi_stop_txs.insert(request_id, stop_tx);
                        // draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch
                        // Streams): PUBLISH を送った publisher は初回 fill の fill fetch stream を
                        // 開く。fill fetch stream が PUBLISH より先に届いている場合は、Session が
                        // 受理できるようになったここで保留中の FETCH_HEADER を再通知する
                        // (通知しないと保留の期限まで fill が Session に届かない)。
                        if matches!(message, ControlMessage::Publish(_)) {
                            self.data_plane.notify_publish_accepted(request_id);
                        }
                        // Session が受理しなかった FETCH はアプリへ渡さない。§3.2 の MUST 2 条件
                        // (publish 実績が無い / Start Location が Largest Object より大きい) と
                        // 空 range の INVALID_RANGE は Session が送済みで、request は `fetches` に
                        // 登録されていない。アプリが重ねて応答すると `send_fetch_ok` /
                        // `send_request_error` が未登録の Request ID を拒否して致命終了する
                        let accepted_fetch = match &message {
                            ControlMessage::Fetch(_) => {
                                let session = lock_session(&self.session);
                                session.fetch(request_id).is_some()
                            }
                            _ => true,
                        };
                        if accepted_fetch {
                            tracing::info!("Received peer request: request_id={request_id}");
                            self.incoming_requests.push_back(IncomingRequest {
                                request_id,
                                message,
                            });
                        } else {
                            tracing::info!(
                                "Peer FETCH was rejected by the session; not delivering it to the application: request_id={request_id}"
                            );
                        }
                        // 受理時に Session が自動応答 (REQUEST_ERROR 等) を積むことがある
                        self.drain_events().await?;
                    }
                    BidiMessage::PeerRequestRejected { message, send } => {
                        // request stream の先頭に置けないメッセージの受理。§6.3
                        // (Session initialization) の 7 種類判定と、7 種類以外のセッション
                        // 終了 (UNEXPECTED_MESSAGE) の決定は Session が持つ。アプリへは渡さない
                        // (アプリが応答すると send_request_error が未登録の Request ID を拒否して
                        // 致命終了する)。
                        let _send = send;
                        let accepted = {
                            let mut session = lock_session(&self.session);
                            session.recv_request(message)
                        };
                        match accepted {
                            Ok(()) => {
                                // 7 種類の request はすべて request_id_of が Some を返すため、
                                // ここへ来て受理されることはない (防御)。
                                self.drain_events().await?;
                            }
                            Err(RecvRequestError::Session(_)) => {
                                // Session は closing に遷移して CloseSession を積んでいる。
                                // 終了コード付きで閉じるため drain_events に処理させる
                                self.drain_events().await?;
                            }
                            Err(e) => {
                                // SETUP 完了前の到着など。Session は状態を変えていない。
                                return Err(TransportError::Internal(format!("recv_request: {e}")));
                            }
                        }
                    }
                    BidiMessage::RejectedRequestStreamClosed { request_id, end } => {
                        // 拒否した request stream の終端。Session へ通知して拒否した request の
                        // 記録を回収させ、example 側の台帳からも外す (通知しないと記録が
                        // セッション生存中に残り続ける)。この回収は公開 API から観測できないため
                        // `peer_harness` のテストでは固定できない (通知を削除しても
                        // テストは通る)。回収の要否を判断するときはここを直接確認すること
                        if let Some(request_id) = request_id {
                            let _ = lock_session(&self.session)
                                .recv_request_stream_closed(request_id, end);
                            // 応答を送れなかった場合 (セッション終了など) に備えて外す。
                            // 応答を送れていれば FIN 付きの送信で既に外れている
                            self.bidi_sends.remove(&request_id);
                        }
                    }
                }
            }
            DriverInput::LocalEvents => self.drain_events().await?,
            DriverInput::StopSending(maybe) => {
                match maybe {
                    Some(observed) => self.handle_stop_sending(observed).await?,
                    // 接続終了で観測チャネルが閉じた場合は receiver を落とす。
                    // 閉じた receiver を poll し続けると select が即時完了を繰り返す
                    None => self.stop_sending_rx = None,
                }
            }
        }
        Ok(())
    }

    /// peer から受信した STOP_SENDING を該当する送信ストリームの終端として扱う
    ///
    /// peer の cancel は該当ストリームだけを終端させ、セッションと他のストリームの配信は
    /// 継続する (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) は
    /// cancel の手段を定め、§6.6 (Termination) は request 単位のエラーをセッションエラーとして
    /// 扱うかは端点の判断に委ねている。本 example は扱わない)。
    /// 検知はフレーム観測で行い、送信 API の失敗からは推測しない (FIN ack 済みの
    /// ストリームでは STOP_SENDING に由来するエラーが `send` / `finish` に現れないため)。
    /// wire のコードの扱いは経路で異なる。WebTransport over HTTP/3 は HTTP/3 の code space を
    /// 共有するため、h3 層への通知と MOQT のコードへの remap を行う
    /// (draft-ietf-webtrans-http3-16 §4.4)。WebTransport over HTTP/2 は capsule が MOQT の
    /// コードをそのまま運ぶため remap は不要である (draft-ietf-webtrans-http2-16 §6.3)。
    async fn handle_stop_sending(&mut self, observed: StopSendingObserved) -> Result<()> {
        let StopSendingObserved {
            stream_id,
            error_code: wire_code,
        } = observed;
        // h3 層の状態更新。h3 層が接続エラーと判定した場合は接続が閉じられる
        // (`WtSession::notify_received_stop_sending` の doc 参照) が、ここでは MOQT 層の処理を
        // 打ち切らず、該当ストリームの終端として扱う
        if let Err(e) = self
            .handle
            .notify_received_stop_sending(stream_id, wire_code)
            .await
        {
            tracing::warn!(
                "Failed to notify the WebTransport layer of STOP_SENDING (stream_id={stream_id}): {e}"
            );
        }
        // remap できないコードは「アプリケーションエラーコード無し」を表す None になる
        let error_code = self.handle.remap_stop_sending_error_code(wire_code);
        // 自側が開いた bidi request stream の送信方向への STOP_SENDING
        if let Some(request_id) = self.request_id_for_outgoing_stream(stream_id) {
            self.terminate_request_stream_by_stop_sending(request_id, error_code)
                .await?;
            return Ok(());
        }
        // FETCH 応答データストリーム (FETCH_OK 後の応答 stream)
        //
        // この経路は `recv_request_stream_closed` を呼ばないため二重通知ガードは使わない。
        // データストリーム側の STOP_SENDING は fetch state の終端だけを行い、bidi request
        // stream の終端通知は後着の close 通知 (`pump_once` の Closed 分岐) が 1 回だけ行う。
        if let Some(request_id) = self.outgoing_fetch_streams.get(&stream_id).copied() {
            {
                let mut session = lock_session(&self.session);
                // bidi request stream 側の STOP_SENDING が先に fetch を終端している場合、
                // 後着の data stream 側は該当ストリームの終端として吸収する
                let terminated = session
                    .fetch(request_id)
                    .is_none_or(|fetch| fetch.state == FetchState::Terminated);
                if terminated {
                    tracing::debug!(
                        "Ignoring STOP_SENDING for a terminated FETCH (request_id={request_id})"
                    );
                } else if let Err(e) = session.fetch_stop_sending_received(request_id, error_code) {
                    // 予期しないエラーも該当ストリームの終端として吸収するが、原因を追えるように warn に残す
                    tracing::warn!(
                        "Failed to handle STOP_SENDING for FETCH (request_id={request_id}): {e}"
                    );
                }
            }
            self.drain_events().await?;
            return Ok(());
        }
        // outgoing subgroup data stream と fill fetch stream。
        // 未知の stream id (終端済みなど) は Session が session を閉じずにエラーを返すため、
        // 該当ストリームの終端として吸収する。STOP_SENDING の観測と、RESET_STREAM / FIN による
        // 終端通知の順序は保証されない (別経路から届く) ため、どちらの順序でも吸収できる
        // ようにしている。
        {
            let mut session = lock_session(&self.session);
            if let Err(e) =
                session.recv_data_stream_stop_sending(DataStreamId(stream_id), error_code)
            {
                tracing::debug!(
                    "Ignoring STOP_SENDING for an unknown outgoing data stream (stream_id={stream_id}): {e}"
                );
            }
        }
        self.drain_events().await?;
        Ok(())
    }

    /// 送信中の bidi request stream の stream id から request_id を引く
    ///
    /// 自側が送信方向を FIN した request は `bidi_sends` から外れているため引き当たらない
    /// (STOP_SENDING は該当ストリームの終端として吸収される)。仕様適合な cancel は
    /// 相手の送信方向を RESET_STREAM / FIN で閉じるため、request の終端はその close 通知で
    /// 確定する (draft-ietf-moq-transport-23 §6.4.2.3)。
    fn request_id_for_outgoing_stream(&self, stream_id: u64) -> Option<u64> {
        self.bidi_sends
            .iter()
            .find(|(_, send)| send.stream_id() == stream_id)
            .map(|(request_id, _)| *request_id)
    }

    /// peer の STOP_SENDING による bidi request stream の終端を Session へ通知する
    ///
    /// Session が request を保持している場合に限り通知する。回収済みの request への
    /// `recv_request_stream_closed` は未知 id としてセッションを閉じるため、
    /// peer の STOP_SENDING だけでセッションを終わらせない。
    /// 同じ cancel の RESET_STREAM と対で届いた場合の二重通知は Session が no-op で吸収する。
    async fn terminate_request_stream_by_stop_sending(
        &mut self,
        request_id: u64,
        error_code: Option<u64>,
    ) -> Result<()> {
        let known = {
            let session = lock_session(&self.session);
            session.subscription(request_id).is_some()
                || session.fetch(request_id).is_some()
                || session.track_status_request(request_id).is_some()
                || session.publish_namespace_request(request_id).is_some()
                || session.namespace_subscription(request_id).is_some()
                || session.track_subscription(request_id).is_some()
        };
        if !known {
            return Ok(());
        }
        {
            let mut session = lock_session(&self.session);
            // 受信方向の RESET_STREAM と同じ終端として扱う。STOP_SENDING には
            // Reliable Size が無いため `reliable_size` は None を渡す。
            // 同じ cancel の 2 回目の通知は Session が no-op で吸収する
            if let Err(e) = session.recv_request_stream_closed(
                request_id,
                RequestStreamEnd::Reset {
                    error_code,
                    reliable_size: None,
                },
            ) {
                tracing::warn!(
                    "Failed to terminate the request stream for STOP_SENDING (request_id={request_id}): {e}"
                );
            }
        }
        // 回収対象 (`closed_request_streams`) への登録は bidi request stream の close 通知
        // (`pump_once` の Closed 分岐) に委ねる。仕様適合な cancel は相手の送信方向を
        // RESET_STREAM または FIN で閉じるため (draft-ietf-moq-transport-23 §6.4.2.3)、
        // その close 通知で登録される。ここで登録すると、保留中の PUBLISH_DONE を
        // 持つ subscription を回収条件だけで破棄する経路を増やしてしまう。
        self.drain_events().await?;
        Ok(())
    }

    /// Session のイベントを取り出した順に I/O 操作へ変換する。
    /// この処理の Future はクライアントが保持するため、await 中にアプリが待機をやめても
    /// 取り出したイベントや FIN の進捗は失われない。
    async fn drain_events(&mut self) -> Result<()> {
        loop {
            let (event, forgotten, peer_max_control_message_size) = {
                let mut session = lock_session(&self.session);
                let event = session.poll_event();
                // キューが空である観測と、終端済み request の回収の判定を同一のロック保持で行う。
                // flush は同じロックを取るため、この観測と判定の間に別タスクの flush が
                // `SessionEvent::SendOnStream` (PUBLISH_DONE) を積むことはない。flush が先に
                // 起きていれば、その `SendOnStream` がキューに残り `poll_event` が `Some` を
                // 返すため、この判定では回収しない。
                let forgotten = if event.is_none() {
                    forget_ready_requests(&mut session, &self.closed_request_streams)
                } else {
                    Vec::new()
                };
                // 送信上限 (peer の MAX_CONTROL_MESSAGE_SIZE) は同一ロック保持で読む。
                // SETUP 交換が終わっていれば以降の値は変わらない。
                let limit = session.peer_control_message_size_limit().bytes();
                (event, forgotten, limit)
            };
            // 送信半の後始末はロックを解放してから行う
            self.finish_forgotten(forgotten).await;
            let Some(event) = event else {
                break;
            };
            match event {
                SessionEvent::SendControl(msg) => {
                    // encode の段階で peer の MAX_CONTROL_MESSAGE_SIZE を検証し、
                    // 超過時はワイヤへ書き出す前に失敗する
                    self.control_send
                        .send(Bytes::from(msg.encode(peer_max_control_message_size)?))
                        .await?;
                }
                SessionEvent::SendRequest {
                    request_id,
                    message,
                } => {
                    // encode はストリームを開く前に行う (encode 失敗でストリームを開かない)
                    let bytes =
                        Bytes::from(message.encode(peer_max_control_message_size)?);
                    let (mut send, recv) = self.handle.open_bidi_stream().await?;
                    // 受信タスクと STOP_SENDING のチャネルを先に整え、即時応答を受け取れるようにする。
                    let (stop_tx, stop_rx) = mpsc::channel(1);
                    self.bidi_stop_txs.insert(request_id, stop_tx);
                    let reader =
                        ControlStream::new(recv, self.max_control_message_size);
                    spawn_bidi_recv_task(
                        request_id,
                        reader,
                        self.bidi_tx.clone(),
                        stop_rx,
                        &self.task_monitor,
                    );
                    send.send(bytes).await?;
                    // ヘッドメッセージの送信に失敗したストリームは台帳へ登録しない。
                    self.bidi_sends.insert(request_id, send);
                }
                SessionEvent::SendOnStream {
                    request_id,
                    message,
                    fin,
                } => {
                    // 送信半が台帳に無い request への送信は no-op にする。Session が同一
                    // request へ 2 度目の fin 付き送信を発行し得るためである (例: 拒否した
                    // REQUEST_UPDATE がパイプラインで届き、同じ request へ 2 度目の
                    // REQUEST_ERROR + fin が発行される)。ResetRequestStream と同じ扱いで
                    // example を停止させず、encode も行わない。
                    match plan_send_on_stream(self.bidi_sends.contains_key(&request_id), fin) {
                        SendOnStreamStep::Skip => {
                            // ログにメッセージ全体を出さない (AUTHORIZATION_TOKEN を含み得る)
                            tracing::warn!(
                                "Dropping send on a request stream with no send half: request_id={request_id}, fin={fin}"
                            );
                        }
                        SendOnStreamStep::Send { fin } => {
                            // 送信がエラーで返った場合も取り出さずに台帳へ残す
                            let send = self
                                .bidi_sends
                                .get_mut(&request_id)
                                .expect("the ledger entry is present");
                            send.send(Bytes::from(
                                message.encode(peer_max_control_message_size)?,
                            ))
                            .await?;
                            if fin {
                                // FIN は必須メッセージを送り終えてから送る
                                // (draft-ietf-moq-transport-23 §6.4.2.2)
                                // 台帳から取り出すのは FIN が成功したときだけにする。
                                let finish_result = self
                                    .bidi_sends
                                    .get_mut(&request_id)
                                    .expect("the ledger entry is present")
                                    .finish()
                                    .await;
                                match finish_result {
                                    Ok(()) => {
                                        self.bidi_sends.remove(&request_id);
                                    }
                                    Err(e) => {
                                        // FIN を送れなかった場合は送信半を台帳へ残し、以後の
                                        // 送信で再試行できるようにする (drain は継続する)
                                        tracing::warn!(
                                            "Failed to finish bidi request stream (request_id={request_id}): {e}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                SessionEvent::FinishRequestStream { request_id } => {
                    // draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure):
                    // responder の FIN で request が完了したため、requester である自側も
                    // 送信方向を FIN で閉じる (SHOULD)。既に FIN 済みなら送信半は台帳に無い。
                    // 台帳から取り出すのは FIN が成功したときだけにする。
                    if let Some(send) = self.bidi_sends.get_mut(&request_id)
                        && let Err(e) = send.finish().await
                    {
                        tracing::warn!(
                            "Failed to finish bidi request stream (request_id={request_id}): {e}"
                        );
                    } else if self.bidi_sends.contains_key(&request_id) {
                        self.bidi_sends.remove(&request_id);
                    }
                }
                SessionEvent::ResetRequestStream {
                    request_id,
                    error_code,
                } => {
                    // 送信方向が既に FIN / RESET 済みの request では no-op にする
                    // (GOING_AWAY timeout reset と malformed cancel が重複して届きうる。
                    // `ResetRequestStream` の doc 参照)
                    if let Some(mut send) = self.bidi_sends.remove(&request_id)
                        && let Err(e) = send.reset(error_code, None).await
                    {
                        tracing::warn!(
                            "Failed to reset bidi request stream (request_id={request_id}): {e}"
                        );
                    }
                }
                SessionEvent::StopSendingRequestStream {
                    request_id,
                    error_code,
                } => {
                    // Session が Malformed Track 検出 (§12.1)、未知の Mandatory Track
                    // Property を含む SUBSCRIBE_OK / FETCH_OK の受信 (§3.7)、アプリ起点の
                    // FETCH cancel (`Session::send_fetch_stop_sending`、§3.2.4) で発行する
                    // 受信方向の cancel (draft-ietf-moq-transport-23 §6.4.2.3)。
                    // bidi 受信タスクへ STOP_SENDING を指示する。
                    // 受信タスク終了後は peer の close を検知できないため、回収対象として登録する
                    self.closed_request_streams.insert(request_id);
                    self.request_stop_sending(request_id, error_code).await;
                }
                SessionEvent::CloseSession(err) => {
                    // 終了理由をアプリへ届けるため配送キューへ積む。ここで積まないと
                    // `next_event` は終了理由を観測できない。自側の `close` 起点でも
                    // 1 度だけ配送される。
                    // transport の close 失敗で終了理由の配送を落とさないよう、エラーは
                    // warn に留める (QUIC の close は失敗しないが、WebTransport の
                    // close は接続断や FIN 済みで失敗しうる)。
                    if let Err(e) = self.handle.close(err.code, err.reason.as_ref()).await {
                        tracing::warn!(
                            "Failed to close the transport with the session error (code={:#x}): {e}",
                            err.code
                        );
                    }
                    self.notable_events
                        .push_back(SessionEvent::CloseSession(err));
                    self.async_publish_requests.clear();
                    // 閉じた後は Session のイベントを I/O へ変換できないため drain を終える。
                    // キューが空である観測を伴う通常の回収 (`forget_ready_requests`) には
                    // 到達しないため、ここで回収を済ませる
                    self.cleanup_closed_requests().await;
                    return Ok(());
                }
                SessionEvent::PeerClosed(error) => {
                    // peer 起点の終了は transport が既に閉じているため、`CloseSession` の
                    // ように `handle.close` で終了コードを送り返さない。終了理由をアプリへ
                    // 届けるため配送キューへ積む。
                    self.notable_events
                        .push_back(SessionEvent::PeerClosed(error));
                    self.async_publish_requests.clear();
                    // 以後の Session イベントは I/O へ変換できないため drain を終える。
                    // 回収は `CloseSession` と同じ理由でここで済ませる
                    self.cleanup_closed_requests().await;
                    return Ok(());
                }
                SessionEvent::StopSendingDataStream {
                    stream_id,
                    error_code,
                } => {
                    // アプリへ配送せず I/O 層で完結させる (当該 stream の受信半を持つタスクが
                    // 指示を観測して transport へ送出する。ここでは指示を記録するだけ)
                    debug_assert!(
                        !is_notable_event(&event),
                        "notable event predicate is inconsistent with this arm"
                    );
                    tracing::info!(
                        "Session requested STOP_SENDING for data stream: \
                         stream_id={}, error_code={:#x}",
                        stream_id.0,
                        error_code
                    );
                    self.data_plane.stop_sending.request(stream_id.0, error_code);
                }
                SessionEvent::RequestUpdateReceived {
                    request_id,
                    parameters,
                } => {
                    // draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE):
                    // 受信側は必ず 1 通の REQUEST_OK または REQUEST_ERROR で応答する MUST。
                    // 黙殺すると peer の control message 応答待ち (CONTROL_MESSAGE_TIMEOUT)
                    // を招くため、応答の判断をアプリへ引き渡す。
                    tracing::info!("Received REQUEST_UPDATE: request_id={request_id}");
                    self.incoming_updates.push_back(IncomingRequestUpdate {
                        request_id,
                        parameters,
                        acknowledged: false,
                    });
                }
                ev @ (SessionEvent::GoawayReceived { .. }
                | SessionEvent::GoawayDrainReady
                | SessionEvent::PublishDoneReceived { .. }
                | SessionEvent::ResetDataStream { .. }
                // OpenFillFetchStream は「FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE を
                // 処理した publisher、または FILL_PARAMETERS 付き PUBLISH を送る publisher が
                // uni stream を開く」指示である (draft-ietf-moq-transport-23 §3.4.1 (Opening
                // and Closing Fill Fetch Streams))。stream を開いて FETCH_HEADER と fill
                // range の Object を書くのは I/O 層 (example) の責務であり、ここで捨てると
                // fill に応答できない
                | SessionEvent::OpenFillFetchStream { .. }
                // FetchOkReceived は自側が FETCH を発行したときの初回応答である
                // (draft-ietf-moq-transport-23 §3.2 (Fetch) / §9.3 (REQUEST_OK))。
                // I/O 層で行うことは無く、アプリが応答範囲の終端を使って応答 stream を読む
                // TrackStatusUnsupported は自側が送った TRACK_STATUS への応答が未知の
                // Mandatory Track Property を含むことを示す
                // (draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track
                // Properties))。I/O 層で行うことは無く、未対応の型はアプリが Track を
                // 利用しない判断に使う
                | SessionEvent::TrackStatusUnsupported { .. }
                | SessionEvent::FetchOkReceived { .. }
                | SessionEvent::PublishNamespaceReceived { .. }
                | SessionEvent::SubscribeNamespaceReceived { .. }
                | SessionEvent::SubscribeTracksReceived { .. }
                | SessionEvent::SubscribeTracksUpdated { .. }
                | SessionEvent::SubscribeTracksTerminated { .. }
                | SessionEvent::NamespaceReceived { .. }
                | SessionEvent::NamespaceDoneReceived { .. }
                | SessionEvent::PublishSkippedReceived { .. }) => {
                    // アプリ (`next_event`) が観測する notable イベント。ここで捨てると
                    // `next_event` に届かない。
                    // (配送キューへ積むのはこの drain だけ)。
                    // 配送の判定はこの arm の列挙で行い、`is_notable_event` との一致を
                    // debug ビルドで検査する。
                    debug_assert!(
                        is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                    self.notable_events.push_back(ev);
                }
                ev @ SessionEvent::RequestTerminated {
                    request_id,
                    reason: TerminationReason::MalformedTrack { .. },
                    ..
                } => {
                    // draft §12.1 (Malformed Tracks): Malformed Track を検出した購読者は、
                    // 該当 Track の購読と FETCH を cancel し、アプリへエラーを通知する
                    // SHOULD がある。Session はその終端を `RequestTerminated` で発行済みで
                    // あるため、アプリが後始末や再購読を判断できるよう配送する。
                    debug_assert!(
                        is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                    self.async_publish_requests.remove(&request_id);
                    self.notable_events.push_back(ev);
                }
                ev @ SessionEvent::RequestTerminated {
                    request_id,
                    reason: TerminationReason::PeerStreamFin | TerminationReason::PeerStreamReset { .. },
                    kind: RequestKind::Subscribe | RequestKind::Publish,
                    ..
                } => {
                    debug_assert!(
                        is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                    self.async_publish_requests.remove(&request_id);
                    self.notable_events.push_back(ev);
                }
                ev @ SessionEvent::RequestTerminated { request_id, .. } => {
                    // Malformed Track 以外の終端でも、応答を待たない PUBLISH の
                    // Request ID を回収する。
                    self.async_publish_requests.remove(&request_id);
                    debug_assert!(
                        !is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                }
                ev @ SessionEvent::RequestOkReceived { request_id, .. } => {
                    // 応答を待たない PUBLISH の Request ID だけを配送する。
                    // 同じ Request ID の最初の RequestOkReceived が PUBLISH_OK であり、
                    // 後続の REQUEST_UPDATE_OK は配送しない。
                    // draft-ietf-moq-transport-23 §3.1 (Subscriptions) / §9.5 (REQUEST_UPDATE):
                    // PUBLISH の応答は PUBLISH_OK が最初で、REQUEST_UPDATE_OK は確立後の
                    // 更新に対する応答である。節番号・規則は draft 由来であり将来変わりうる。
                    debug_assert!(
                        !is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                    let deliver = self.async_publish_requests.remove(&request_id);
                    if deliver {
                        self.notable_events.push_back(ev);
                    }
                }
                ev @ (SessionEvent::Established
                | SessionEvent::PublishStateNotifyReceived { .. }
                | SessionEvent::SendPaddingStream { .. }
                | SessionEvent::SendPaddingDatagram { .. }) => {
                    // ここに列挙したイベントはアプリへ配送しない。この列挙も網羅性の担保であり、
                    // variant を追加するとコンパイルエラーになる (`is_notable_event` との一致は
                    // debug ビルドで検査する)。
                    debug_assert!(
                        !is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                    // PublishStateNotifyReceived は peer publisher の通知であり、
                    // 本 example では特別な処理を行わない
                    // (draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY))。
                    // SendPaddingStream / SendPaddingDatagram は padding を要求していないため
                    // 到達しない。
                    // その他の Received 系 / Established は本 example では特別な処理を行わない。
                }
                ev @ SessionEvent::RequestErrorReceived { request_id, .. } => {
                    // アプリ (`next_event`) へも届ける notable イベントである。FETCH の拒否は
                    // この経路でしか観測できず、Retry Interval と Error Details もここにだけ載る
                    debug_assert!(
                        is_notable_event(&ev),
                        "notable event predicate is inconsistent with this arm"
                    );
                    self.async_publish_requests.remove(&request_id);
                    self.notable_events.push_back(ev);
                }
            }
        }
        Ok(())
    }

    /// 終端済み request を Session から回収する
    ///
    /// 保留中の PUBLISH_DONE を持つ subscription は破棄しない (`should_forget_subscription`)。
    /// flush は `SessionEvent::SendOnStream` を積むだけで、ワイヤへの書き出しは
    /// `drain_events` が行うため、回収は Session のイベントを I/O へ変換し終えた後にだけ行う。
    /// drain できない同期経路 (`tick`) から呼ぶと、未送出の PUBLISH_DONE を捨ててしまう。
    ///
    /// 通常の回収は `drain_events` が「キューが空である観測」と同じロック保持で行う
    /// (`forget_ready_requests` を参照)。本メソッドは `CloseSession` で早期 return する分岐専用で、
    /// そのときはキューが空であることを観測しない。セッション終了後は flush の契機
    /// (`send_data_stream_closed` / `reset_outgoing_data_stream` / fill への `STOP_SENDING`) が
    /// すべて `require_established` で失敗するため、新たな `SendOnStream` は積まれない。
    /// 保留中の subscription は回収しないので、未送出の保留はそのまま残る。
    /// またイベントが一切来ない間は、回収が次の `drain_events` まで遅延する。
    async fn cleanup_closed_requests(&mut self) {
        let forgotten = {
            let mut session = lock_session(&self.session);
            forget_ready_requests(&mut session, &self.closed_request_streams)
        };
        self.finish_forgotten(forgotten).await;
    }

    /// 回収した request の後始末を行う
    ///
    /// `forgotten` は [`forget_ready_requests`] が返した request_id であることを前提とする。
    /// ロックを保持したまま `finish()` を待つと Session を使う他のタスクを止めてしまうため、
    /// 台帳から取り出してから呼ぶ。
    async fn finish_forgotten(&mut self, forgotten: Vec<u64>) {
        for request_id in forgotten {
            self.closed_request_streams.remove(&request_id);
            self.bidi_stop_txs.remove(&request_id);
            // FETCH 応答 stream の台帳も request の回収で破棄する
            self.outgoing_fetch_streams
                .retain(|_, rid| *rid != request_id);
            if let Some(mut send) = self.bidi_sends.remove(&request_id)
                && let Err(e) = send.finish().await
            {
                tracing::warn!(
                    "Failed to finish bidi request stream (request_id={request_id}): {e}"
                );
            }
        }
    }
}

/// 回収してよい終端済み request を Session から破棄し、その request_id を返す
///
/// 通常経路 (`drain_events`) では、キューが空であることを観測したのと同じロック保持で呼ぶ。
/// flush は同じロックを取るため、「保留 PUBLISH_DONE がキューに積まれる前に回収してしまう」
/// 競合を閉じる。セッション終了後の `cleanup_closed_requests` はキューが空である観測を伴わないが、
/// flush の契機がすべて `require_established` で失敗するため同じ競合は起きない。判定と
/// `Session::forget_subscription` / `Session::forget_fetch` を分離できない (分離するとロックを
/// 解放した隙に flush が入る) ため、本関数は破棄まで行う。個々の判定は純関数
/// (`should_forget_subscription`) に保つ。
fn forget_ready_requests(session: &mut Session, closed_request_streams: &HashSet<u64>) -> Vec<u64> {
    let mut forgotten = Vec::new();
    for request_id in closed_request_streams.iter().copied() {
        // 保留中の PUBLISH_DONE がある間は Session が cleanup 不可を返す
        let subscription_forgettable = session.subscription_cleanup_ready(request_id) == Some(true);
        if subscription_forgettable && session.forget_subscription(request_id).is_some() {
            forgotten.push(request_id);
            continue;
        }
        // fetch / track_status には保留 PUBLISH_DONE に相当する状態が無いため、
        // Session の判定 (fetch_cleanup_ready) をそのまま使う
        if session.fetch_cleanup_ready(request_id) == Some(true)
            && session.forget_fetch(request_id).is_some()
        {
            forgotten.push(request_id);
        }
    }
    forgotten
}

fn pop_send_control(session: &mut Session) -> Result<ControlMessage> {
    match session.poll_event() {
        Some(SessionEvent::SendControl(msg)) => Ok(msg),
        other => Err(TransportError::Internal(format!(
            "expected SendControl as initial event, got {other:?}"
        ))),
    }
}

/// 自側の SETUP を制御ストリームへ送る
///
/// `max_control_message_size` は peer の `MAX_CONTROL_MESSAGE_SIZE`
/// (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE))。peer の SETUP を
/// 受信する前は既定値 65535 が適用されるため、呼び出し側は
/// `Session::peer_control_message_size_limit().bytes()` を渡す。
async fn send_control_stream_setup(
    control_send: &mut SendStream,
    setup: &ControlMessage,
    max_control_message_size: u64,
) -> Result<()> {
    control_send
        .send(Bytes::from(encode_control_stream_setup(
            setup,
            max_control_message_size,
        )?))
        .await?;
    Ok(())
}

/// SETUP 交換中に失敗した session を終了コード付きで閉じる
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は書式違反の受信を
/// MALFORMED_KEY_VALUE で、§8.9 (Authorization Token Compression) は Token 構造を
/// decode できない場合を MALFORMED_AUTH_TOKEN で、それぞれセッションを閉じることを
/// MUST で要求する (§8.9 の整形式だが不正な Token はメッセージ単位の reject を要求するが、
/// SETUP は Request ID を持たず reject できないため、同じくセッションを閉じる)。
/// 確立前の失敗では `MoqtClient` がまだ存在しないため、この関数が Session と送信ハンドルを
/// 直接使って終了コードを送る (`drain_events` の `CloseSession` 処理と同じ経路)。
///
/// session が `CloseSession` を積んでいれば (session 層の検証失敗) そのコードと理由を使い、
/// 積んでいなければ (decode 失敗) 呼び出し側が渡したコードと理由を使う。終了コードを wire に
/// 載せるのは [`StreamHandle::close`] であり、QUIC では CONNECTION_CLOSE になる
/// (draft-ietf-moq-transport-23 §6.6 (Termination))。制御ストリームへメッセージを書くのでは
/// ない。
async fn close_handshake_session(
    session: &mut Session,
    handle: &StreamHandle,
    fallback_code: u64,
    fallback_reason: &'static str,
) {
    let mut close_session = take_close_session(session);
    if close_session.is_none() {
        // session が `CloseSession` を積んでいない場合は渡されたコードで閉じる。
        // `Session::close` はローカル専用コードを `INTERNAL_ERROR` に置換するため、
        // 正規化後のコードと理由を改めて取り出す。既に Closing / Closed の場合は `close` が
        // no-op になり正規化できないが、呼び出し側が渡すコードはレジストリのコードに限る
        session.close(fallback_code, fallback_reason);
        close_session = take_close_session(session);
    }
    let (code, reason) = match close_session {
        Some(error) => (error.code, error.reason),
        None => (fallback_code, std::borrow::Cow::Borrowed(fallback_reason)),
    };
    tracing::warn!("Closing session during SETUP exchange: {code:#x} {reason}");
    if let Err(e) = handle.close(code, reason.as_ref()).await {
        tracing::warn!("Failed to close session during SETUP exchange: {e}");
    }
}

/// session が積んだ `CloseSession` を取り出す
///
/// `CloseSession` はキューの先頭とは限らないため、見つかるまで取り出す。`Session::fail` は
/// Closing / Closed で早期 return するため、キューに積まれる `CloseSession` は高々 1 件である。
/// 見つかるまでに取り出した他のイベントは捨てる (SETUP 交換中の失敗経路からのみ呼ぶため、
/// 捨てても問題になるイベントは積まれていない)。
fn take_close_session(session: &mut Session) -> Option<SessionError> {
    while let Some(event) = session.poll_event() {
        if let SessionEvent::CloseSession(error) = event {
            return Some(error);
        }
    }
    None
}

/// SETUP 完了前に受理した単方向ストリームの分類結果
enum EarlyUniStream {
    /// 制御ストリームとして SETUP の受信へ進む
    Control(ControlStream),
    /// SETUP 完了まで保持するデータストリーム
    Data(RecvStream),
    /// PADDING を cancel したので次のストリームを受理する
    Continue,
}

/// 単方向ストリームの先頭 varint を読み、読み取ったチャンク全体を返す
///
/// 先頭 varint と後続のヘッダや本文が同じチャンクに含まれることがあるため、
/// `bytes` には varint より後ろの未消費バイトも含める。呼び出し側はこのバイト列を
/// 制御ストリームまたはデータストリームの再生用に使う。
async fn read_uni_stream_type(stream: &mut RecvStream) -> Result<StreamRead<(u64, Vec<u8>)>> {
    let mut decoder = MessageDecoder::new(DEFAULT_MAX_CONTROL_MESSAGE_SIZE);
    let mut bytes = Vec::new();
    loop {
        if let Some(stream_type) = decoder.try_decode_varint()? {
            return Ok(StreamRead::Value((stream_type, bytes)));
        }
        match stream.receive_chunk().await? {
            RecvChunk::Data(data) => {
                bytes.extend_from_slice(&data);
                decoder.push(&data);
            }
            RecvChunk::End(end) => return Ok(StreamRead::Closed(end)),
        }
    }
}

/// SETUP 完了前に単方向ストリームを受理し、制御・保持・PADDING cancel・未知型のいずれかへ分類する
///
/// 制御ストリームを受理するまでこの関数を繰り返し呼ぶ。既知のデータストリームは
/// SETUP 完了まで保持し、PADDING は受信データを破棄するために cancel する。未知の型は
/// `INVALID_STREAM_HEADER` でセッションを閉じる。
async fn accept_early_uni_stream(
    session: &mut Session,
    handle: &StreamHandle,
    max_control_message_size: u64,
    mut stream: RecvStream,
) -> Result<EarlyUniStream> {
    let (stream_type, bytes) = match read_uni_stream_type(&mut stream).await {
        Ok(StreamRead::Value(value)) => value,
        Ok(StreamRead::Closed(end)) => {
            let _ = session.recv_control_stream_closed(end);
            close_handshake_session(
                session,
                handle,
                SESSION_PROTOCOL_VIOLATION,
                "unidirectional stream closed before stream type",
            )
            .await;
            return Err(TransportError::Internal(
                "unidirectional stream closed before stream type".into(),
            ));
        }
        Err(e) => {
            close_handshake_session_on_message_error(session, handle, &e).await;
            return Err(e);
        }
    };

    if stream_type == SETUP_STREAM_TYPE {
        let mut control =
            ControlStream::with_initial_bytes(stream, max_control_message_size, &bytes);
        recv_control_stream_type(session, handle, &mut control).await?;
        return Ok(EarlyUniStream::Control(control));
    }

    match classify_data_stream_type(stream_type) {
        Some(DataStreamType::Fetch | DataStreamType::Subgroup) => Ok(EarlyUniStream::Data(
            RecvStream::new_prefetched(bytes, stream),
        )),
        Some(DataStreamType::Padding) => {
            // draft-ietf-moq-transport-23 §11.5.1 (Padding Streams): 受信側は PADDING の
            // データをすべて破棄しなければならず、送受信どちらの端点もいつでも cancel
            // できる。SETUP 完了まで保持すると flow control を消費するため、ここで cancel する。
            stream.stop_sending(STREAM_CANCELLED).await?;
            Ok(EarlyUniStream::Continue)
        }
        None => {
            let result = session.recv_unknown_unidirectional_stream_type(stream_type);
            close_handshake_session(
                session,
                handle,
                SESSION_INVALID_STREAM_HEADER,
                "unknown unidirectional stream type",
            )
            .await;
            match result {
                Err(e) => Err(e.into()),
                Ok(()) => Err(TransportError::Internal(
                    "unknown unidirectional stream type".into(),
                )),
            }
        }
    }
}

/// peer の control stream の先頭 varint を peek して stream type を検証する
///
/// SETUP 交換中の失敗は終了コード付きで閉じる。control stream の先頭 varint は
/// SETUP メッセージの Type `SETUP_STREAM_TYPE` (0x2F00) が stream type を兼ね、
/// 未知の値の受信は `INVALID_STREAM_HEADER` で閉じる (draft-ietf-moq-transport-23 §6.4.1
/// (Unidirectional Streams) / §12.2 (Session Termination Codes))。ストリームが先頭 varint を
/// 読む前に終端した場合も同じである。検証する値は [`ControlStream::read_stream_type`] が
/// peek したものであり、バッファは消費されない。したがって直後の
/// [`ControlStream::recv_message`] が同じ varint を SETUP の Type としてデコードする。
/// 呼び出し側は既知のデータストリームを `accept_early_uni_stream` で別経路に分類した後、
/// 制御ストリームと判定したストリームについて本関数を呼ぶ。
async fn recv_control_stream_type(
    session: &mut Session,
    handle: &StreamHandle,
    control_recv: &mut ControlStream,
) -> Result<()> {
    let stream_type = match control_recv.read_stream_type().await {
        Ok(StreamRead::Value(stream_type)) => stream_type,
        Ok(StreamRead::Closed(end)) => {
            let _ = session.recv_control_stream_closed(end);
            close_handshake_session(
                session,
                handle,
                SESSION_PROTOCOL_VIOLATION,
                "control stream closed before stream type",
            )
            .await;
            return Err(TransportError::Internal(
                "control stream closed before stream type".into(),
            ));
        }
        Err(e) => {
            close_handshake_session_on_message_error(session, handle, &e).await;
            return Err(e);
        }
    };
    if let Err(e) = session.recv_control_stream_type(stream_type) {
        close_handshake_session(
            session,
            handle,
            SESSION_PROTOCOL_VIOLATION,
            "control stream has an unexpected stream type",
        )
        .await;
        return Err(e.into());
    }
    Ok(())
}

/// decode 失敗で SETUP 交換中の session を閉じる
///
/// 終了コードは [`session_error_code`] の写像で決める。decode 失敗以外 (transport 自体の
/// 失敗) は接続が死んでいるため終了コードを送れず、何もしない。
async fn close_handshake_session_on_message_error(
    session: &mut Session,
    handle: &StreamHandle,
    error: &TransportError,
) {
    let TransportError::Moqt(message_error) = error else {
        return;
    };
    close_handshake_session(
        session,
        handle,
        session_error_code(message_error),
        message_error.reason(),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64ct::{Base64UrlUnpadded, Encoding};
    use shiguredo_moqt::c4m::cat::{CatToken, MOQT_AUTH_TOKEN_TYPE_CAT};
    use shiguredo_moqt::c4m::{CLAIM_MOQT, MoqtAction, MoqtClaim, MoqtScope, cbor};
    use shiguredo_moqt::error::{SESSION_CONTROL_MESSAGE_TIMEOUT, SESSION_PROTOCOL_VIOLATION};
    use shiguredo_moqt::session::types::RequestKind;
    use shiguredo_moqt::session::types::SessionError;

    /// 共通ヘルパが、渡したトークンをすべて入力順に付与すること
    ///
    /// PUBLISH (`publish_track`) / PUBLISH_NAMESPACE (`publish_namespace`) /
    /// SUBSCRIBE (`subscribe_track_inner`) / REQUEST_UPDATE (`send_request_update`) は
    /// `with_auth_parameters` の単一経路で
    /// トークンを付与する。本テストはその共通ヘルパの契約 (呼び出し側のパラメータを保持し、
    /// トークンを入力順に末尾へ追加し、0 件なら追加しない) を固定する。各送信経路が
    /// 本ヘルパを呼ぶこと自体は送信に I/O を要するためここでは固定できない。
    ///
    /// C4M のクレームをデコードできない Token Value でも付与する (付与漏れを作らない側に
    /// 倒す)。
    #[test]
    fn with_auth_parameters_attaches_all_tokens_in_order() {
        // C4M (CAT) として解釈できない Token Value 2 件
        for value in [&[0xff, 0x00][..], &[0x01, 0x02, 0x03][..]] {
            assert!(
                CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, value).is_err(),
                "テストフィクスチャは C4M (CAT) として解釈できないこと"
            );
        }
        let tokens = vec![
            AuthorizationToken::cat_use_value(&[0xff, 0x00]),
            AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
        ];
        let mut base = MessageParameters::new();
        base.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(192),
        });
        let parameters = with_auth_parameters(base, &tokens);
        assert_eq!(
            parameters.len(),
            3,
            "呼び出し側のパラメータと AUTHORIZATION_TOKEN 2 件になること"
        );
        assert_eq!(
            parameters.as_slice()[0].param_type,
            PARAM_SUBSCRIBER_PRIORITY,
            "呼び出し側のパラメータを保持すること"
        );

        let token_values: Vec<&[u8]> = parameters.as_slice()[1..]
            .iter()
            .map(|parameter| match &parameter.value {
                MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                    token_type,
                    token_value,
                }) => {
                    assert_eq!(*token_type, MOQT_AUTH_TOKEN_TYPE_CAT, "Token Type は CAT");
                    token_value.as_slice()
                }
                other => panic!("UseValue でない: {other:?}"),
            })
            .collect();
        assert_eq!(
            token_values,
            vec![&[0xff, 0x00][..], &[0x01, 0x02, 0x03][..]],
            "デコードできないトークンも入力順にすべて付与すること"
        );

        // トークンが無いときは呼び出し側のパラメータだけを送る
        let mut base = MessageParameters::new();
        base.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(192),
        });
        let parameters = with_auth_parameters(base, &[]);
        assert_eq!(parameters.len(), 1, "トークンが無ければ追加しないこと");
        assert_eq!(
            parameters.as_slice()[0].param_type,
            PARAM_SUBSCRIBER_PRIORITY,
            "呼び出し側のパラメータだけになること"
        );
    }

    /// SUBSCRIBER_PRIORITY は明示値を保持し、未指定時だけ既定値を追加すること
    #[test]
    fn with_default_subscriber_priority_preserves_explicit_value() {
        let mut explicit = MessageParameters::new();
        explicit.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(192),
        });
        let parameters = with_default_subscriber_priority(explicit);
        assert_eq!(parameters.len(), 1, "明示値を重複追加しないこと");
        assert_eq!(
            parameters.as_slice()[0].value,
            MessageParameterValue::Uint8(192),
            "明示値を上書きしないこと"
        );

        let parameters = with_default_subscriber_priority(MessageParameters::new());
        assert_eq!(parameters.len(), 1, "未指定時は既定値を追加すること");
        assert_eq!(
            parameters.as_slice()[0].value,
            MessageParameterValue::Uint8(DEFAULT_SUBSCRIBER_PRIORITY),
            "既定値 128 を追加すること"
        );
    }

    /// `moqt` クレームを 1 つ持つ C4M トークンを compact 形式で組み立てる
    ///
    /// 署名検証は行わないため署名は任意のバイト列でよい。ヘッダの `alg` は
    /// RFC 9052 §3.1 の HMAC 256/256 (5) を使う。
    fn compact_c4m_token(scope: MoqtScope) -> Vec<u8> {
        let protected = cbor::encode(&cbor::Value::Map(vec![(
            cbor::Value::integer(1),
            cbor::Value::integer(5),
        )]))
        .expect("protected ヘッダをエンコードできる");
        let moqt = MoqtClaim::new()
            .scope(scope)
            .encode()
            .expect("moqt クレームをエンコードできる");
        let payload = cbor::encode(&cbor::Value::Map(vec![(
            cbor::Value::integer(CLAIM_MOQT),
            moqt,
        )]))
        .expect("クレームをエンコードできる");
        format!(
            "{}.{}.{}",
            Base64UrlUnpadded::encode_string(&protected),
            Base64UrlUnpadded::encode_string(&payload),
            Base64UrlUnpadded::encode_string(&[0x00]),
        )
        .into_bytes()
    }

    /// 送信経路のアクションを認可しない有効な C4M トークンでも選別せずに付与すること
    ///
    /// draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization): track に紐づくトークンは
    /// AUTHORIZATION TOKEN パラメータを受け付ける制御メッセージへ MUST 付与する。
    /// C4M の `moqt` クレーム (draft-ietf-moq-c4m-02 §2.1) がメッセージのアクションを
    /// 認可しないトークンでも、client 側で選別すると付与漏れになるため選別しない。
    /// 以前は FETCH の送信経路だけがクレームで選別しており、認可しないトークンが
    /// その経路から落ちていた (本 fixture のトークンは FETCH だけを認可する)。
    #[test]
    fn with_auth_parameters_attaches_c4m_token_outside_action_scope() {
        // 残る送信経路 (PUBLISH / PUBLISH_NAMESPACE / SUBSCRIBE / REQUEST_UPDATE) の
        // いずれも認可しないスコープ
        let token_value = compact_c4m_token(MoqtScope::new([MoqtAction::Fetch]));
        let decoded = CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, &token_value)
            .expect("テストフィクスチャはデコードできる C4M トークンであること");
        assert!(
            decoded
                .claims()
                .authorize(MoqtAction::Fetch, &[&b"ns"[..]], b"catalog"),
            "テストフィクスチャは FETCH を認可する"
        );
        for action in [
            MoqtAction::PublishNamespace,
            MoqtAction::Subscribe,
            MoqtAction::Publish,
            MoqtAction::RequestUpdate,
        ] {
            assert!(
                !decoded
                    .claims()
                    .authorize(action, &[&b"ns"[..]], b"catalog"),
                "テストフィクスチャは送信経路のアクションを認可しない"
            );
        }

        // 送信経路の共通ヘルパはクレームで選別せず付与する
        let parameters = with_auth_parameters(
            MessageParameters::new(),
            &[AuthorizationToken::cat_use_value(&token_value)],
        );
        assert_eq!(
            parameters.len(),
            1,
            "送信経路のアクションを認可しないトークンでも付与すること"
        );
        match &parameters.as_slice()[0] {
            MessageParameter {
                param_type,
                value:
                    MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                        token_type,
                        token_value: parameter_value,
                    }),
            } => {
                assert_eq!(
                    *param_type, PARAM_AUTHORIZATION_TOKEN,
                    "AUTHORIZATION_TOKEN パラメータとして付与すること"
                );
                assert_eq!(*token_type, MOQT_AUTH_TOKEN_TYPE_CAT, "Token Type は CAT");
                assert_eq!(
                    parameter_value, &token_value,
                    "テストフィクスチャのトークンがそのまま付与されること"
                );
            }
            other => panic!("UseValue の AUTHORIZATION_TOKEN でない: {other:?}"),
        }
    }

    /// セッション終了もアプリが観測する notable イベントである
    ///
    /// 終了理由 (`ClientEvent::Session(CloseSession)`) をアプリがログに残せるようにする。
    #[test]
    fn close_session_is_notable_event() {
        let event = SessionEvent::CloseSession(SessionError::new(
            SESSION_PROTOCOL_VIOLATION,
            "protocol violation",
        ));
        assert!(
            is_notable_event(&event),
            "CloseSession は notable であること"
        );
    }

    /// peer 起点のセッション終了もアプリが観測する notable イベントである
    ///
    /// `CloseSession` と同じく、アプリが終了コードと理由をログに残せるようにする。
    #[test]
    fn peer_closed_is_notable_event() {
        let event = SessionEvent::PeerClosed(SessionError::new(
            SESSION_CONTROL_MESSAGE_TIMEOUT,
            "control message timeout",
        ));
        assert!(is_notable_event(&event), "PeerClosed は notable であること");
    }

    /// 受信 data stream の STOP_SENDING 指示は、待機中のタスクを起こす
    ///
    /// Session の DATA_STREAM_TIMEOUT で指示が届いたとき、受信タスクが `stream.receive_chunk()`
    /// と併せて待っている future が完了すること (待機中の取りこぼしが無いこと)。
    #[tokio::test]
    async fn stop_sending_signals_wakes_waiter() {
        let signals = StopSendingSignals::default();
        let wait = async {
            assert_eq!(
                signals.wait(1).await,
                0x1,
                "待機中のタスクへ指示された error code が返ること"
            );
        };
        let request = async {
            // 待機が登録された後に指示する
            tokio::task::yield_now().await;
            signals.request(1, 0x1);
        };
        tokio::join!(wait, request);
    }

    /// 指示が待機より先に届いても取りこぼさない
    ///
    /// 受信タスクが読み取りに入る前に Session が指示を出した場合 (tick が先に走った場合) でも、
    /// 後から待機を始めたタスクが指示を観測できること。
    #[tokio::test]
    async fn stop_sending_signals_keeps_request_before_wait() {
        let signals = StopSendingSignals::default();
        signals.request(7, 0x2);
        assert_eq!(
            signals.wait(7).await,
            0x2,
            "指示済みの stream では待機が即座に完了すること"
        );
    }

    /// 登録を破棄した stream の待機は、破棄前の指示を引き継がない
    ///
    /// `clear_data_stream_stop_sending` は登録を破棄するだけであり、以後の待機は新しい登録を
    /// 作る (受信タスクが終了した stream の指示を後から別のタスクが拾わないこと)。
    #[tokio::test]
    async fn stop_sending_signals_clear_drops_registration() {
        let signals = StopSendingSignals::default();
        signals.request(9, 0x1);
        signals.clear(9);
        let wait = signals.wait(9);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), wait)
                .await
                .is_err(),
            "登録破棄後の待機は新しい登録を待ち続けること"
        );
    }

    /// PUBLISH_DONE はアプリが観測する notable イベントである
    #[test]
    fn publish_done_is_notable_event() {
        let event = SessionEvent::PublishDoneReceived {
            request_id: 0,
            status_code: 0x2,
            stream_count: u64::MAX,
            reason: ReasonPhrase::new("").expect("空の理由句は有効である"),
        };
        assert!(is_notable_event(&event));
    }

    /// GOAWAY はアプリが観測する notable イベントである
    #[test]
    fn goaway_is_notable_event() {
        let event = SessionEvent::GoawayReceived {
            new_session_uri: Vec::new(),
            timeout: 5000,
            on_request_stream: None,
        };
        assert!(is_notable_event(&event));
    }

    /// ResetDataStream はアプリが観測する notable イベントである
    ///
    /// I/O 層 (example) がワイヤの RESET_STREAM と Session への終端通知を行うため、
    /// アプリまで届ける必要がある。
    #[test]
    fn reset_data_stream_is_notable_event() {
        let event = SessionEvent::ResetDataStream {
            stream_id: shiguredo_moqt::session::types::DataStreamId(3),
            error_code: 0x2,
            reliable_size: None,
            tracking: shiguredo_moqt::session::types::ResetTracking::Removed,
        };
        assert!(is_notable_event(&event));
    }

    /// REQUEST_ERROR の受信はアプリが観測する notable イベントである
    ///
    /// 自側が発行した FETCH の拒否は他の経路では観測できず、Retry Interval と Error Details
    /// (REDIRECT を含む) もこのイベントにだけ載る。
    #[test]
    fn request_error_is_notable_event() {
        let event = SessionEvent::RequestErrorReceived {
            request_id: 4,
            error_code: 0x10,
            retry_interval: 0,
            reason: ReasonPhrase::new("not found").expect("理由句は有効である"),
            error_details: shiguredo_moqt::message::ErrorDetails::new(),
        };
        assert!(is_notable_event(&event));
    }

    /// Malformed Track による request の終端はアプリが観測する notable イベントである
    ///
    /// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は、Malformed Track を検出した
    /// 購読者にアプリへのエラー通知を SHOULD とする。Session は該当 Track の購読 / FETCH を
    /// cancel し、`RequestTerminated` を発行するため、これをアプリへ配送する。
    #[test]
    fn malformed_track_termination_is_notable_event() {
        let event = SessionEvent::RequestTerminated {
            request_id: 7,
            kind: RequestKind::Subscribe,
            reason: TerminationReason::MalformedTrack {
                reason: "non-existent range covers a received object",
            },
        };
        assert!(
            is_notable_event(&event),
            "MalformedTrack の終端は notable であること"
        );
    }

    /// SUBSCRIBE_TRACKS の更新はアプリが観測する notable イベントである
    ///
    /// publisher アプリが prefix / PAUSED / TRACK_PROPERTY_FILTER の変化に追随して
    /// PUBLISH の送信先を判断するため、更新内容を配送する。
    #[test]
    fn subscribe_tracks_updated_is_notable_event() {
        let event = SessionEvent::SubscribeTracksUpdated {
            request_id: 9,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("名前空間を作れること"),
            parameters: MessageParameters::new(),
        };
        assert!(
            is_notable_event(&event),
            "SubscribeTracksUpdated は notable であること"
        );
    }

    /// SUBSCRIBE_TRACKS の終了はアプリが観測する notable イベントである
    ///
    /// 終了した要求へ PUBLISH を送り続けないよう、publisher アプリへ配送する。
    #[test]
    fn subscribe_tracks_terminated_is_notable_event() {
        let event = SessionEvent::SubscribeTracksTerminated { request_id: 9 };
        assert!(
            is_notable_event(&event),
            "SubscribeTracksTerminated は notable であること"
        );
    }

    /// peer の FIN / RESET_STREAM による購読終端はアプリが観測する notable イベントである
    #[test]
    fn peer_stream_termination_is_notable_event() {
        for kind in [RequestKind::Subscribe, RequestKind::Publish] {
            let event = SessionEvent::RequestTerminated {
                request_id: 7,
                kind,
                reason: TerminationReason::PeerStreamFin,
            };
            assert!(
                is_notable_event(&event),
                "peer の FIN による購読終端は notable であること: {kind:?}"
            );
        }
    }

    /// FETCH の FIN による終端は従来どおり notable ではない
    #[test]
    fn fetch_termination_is_not_notable_event() {
        let event = SessionEvent::RequestTerminated {
            request_id: 7,
            kind: RequestKind::Fetch,
            reason: TerminationReason::PeerStreamFin,
        };
        assert!(
            !is_notable_event(&event),
            "FETCH の FIN による終端は notable ではないこと"
        );
    }

    /// 自側 cancel による request 終端は notable ではない
    #[test]
    fn other_termination_is_not_notable_event() {
        let event = SessionEvent::RequestTerminated {
            request_id: 7,
            kind: RequestKind::Subscribe,
            reason: TerminationReason::LocalCancel,
        };
        assert!(
            !is_notable_event(&event),
            "自側 cancel による終端は notable ではないこと"
        );
    }

    /// アプリが観測しないイベントは notable ではない
    #[test]
    fn established_is_not_notable_event() {
        assert!(!is_notable_event(&SessionEvent::Established));
    }

    /// fill 配信の指示がアプリへ配送されること
    ///
    /// `SessionEvent::OpenFillFetchStream` は「FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE
    /// を処理した publisher、または FILL_PARAMETERS 付き PUBLISH を送る publisher が uni
    /// stream を開く」指示であり (draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill
    /// Fetch Streams))、ここで捨てると fill に応答できない。
    #[test]
    fn open_fill_fetch_stream_is_notable_event() {
        assert!(
            is_notable_event(&SessionEvent::OpenFillFetchStream {
                request_id: 1,
                subscription_request_id: 1,
                start: Location {
                    group_id: 1,
                    object_id: 0,
                },
                end: Location {
                    group_id: 1,
                    object_id: 0,
                },
                group_order: 1,
                has_range_filters: false,
            }),
            "fill 配信の指示はアプリへ配送すること"
        );
    }

    /// `SendOnStream` の判定が no-op と送信を正しく分けること
    ///
    /// FIN / RESET 済みの request では送信半が台帳に無い。Session は同一 request へ 2 度目の
    /// fin 付き送信を発行し得るため、この経路は no-op のままにして example を停止させない
    /// (判定が `Skip` のときは encode も送信もしない)。送信半があるときは台帳から取り出さずに
    /// 送信し、`fin` のときだけ送信の完了後に台帳から取り出す。
    #[test]
    fn send_on_stream_plan_skips_closed_requests() {
        assert_eq!(
            plan_send_on_stream(false, false),
            SendOnStreamStep::Skip,
            "送信半が無い request への送信は no-op にすること"
        );
        assert_eq!(
            plan_send_on_stream(false, true),
            SendOnStreamStep::Skip,
            "FIN / RESET 済みの request への 2 度目の fin 付き送信も no-op にすること"
        );
        assert_eq!(
            plan_send_on_stream(true, false),
            SendOnStreamStep::Send { fin: false },
            "送信半があるときは送信の判定にすること (台帳から取り出さない)"
        );
        assert_eq!(
            plan_send_on_stream(true, true),
            SendOnStreamStep::Send { fin: true },
            "fin のときは送信の判定にすること (送信後に台帳から取り出す)"
        );
    }

    // ─── 対応 PUBLISH の受理待ちの保留 ─────────────────────────

    /// SETUP を交換して Established にした client 側の Session を作る
    fn established_client_session() -> Arc<StdMutex<Session>> {
        use shiguredo_moqt::parameter::SetupOptions;

        let mut client = Session::new_client(MoqtTransport::WebTransport, SetupOptions::new())
            .expect("テストフィクスチャの前提条件を満たす");
        let mut server = Session::new_server(MoqtTransport::WebTransport, SetupOptions::new())
            .expect("テストフィクスチャの前提条件を満たす");
        let client_setup = take_send_control(&mut client);
        let server_setup = take_send_control(&mut server);
        server
            .recv_control(client_setup)
            .expect("テストフィクスチャの前提条件を満たす");
        client
            .recv_control(server_setup)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            client.state(),
            SessionState::Established,
            "テストフィクスチャの前提条件を満たす"
        );
        Arc::new(StdMutex::new(client))
    }

    /// 初期イベントの SETUP を取り出す
    fn take_send_control(session: &mut Session) -> ControlMessage {
        while let Some(event) = session.poll_event() {
            if let SessionEvent::SendControl(message) = event {
                return message;
            }
        }
        panic!("SendControl イベントが期待されたが発行されなかった");
    }

    /// 保留集合と Session を共有するデータプレーンハンドルを作る
    /// テスト用の最小の FETCH Object entry を作る
    fn test_fetch_entry() -> DecodedFetchEntry {
        use shiguredo_moqt::stream::decoder::DecodedFetchObject;

        DecodedFetchEntry::Object(DecodedFetchObject {
            group_id: 0,
            subgroup_id: 0,
            object_id: 0,
            publisher_priority: 128,
            is_datagram_origin: false,
            payload_length: 0,
            properties_bytes: None,
        })
    }

    fn test_data_plane() -> (DataPlaneHandle, Arc<StdMutex<PendingFillHeaders>>) {
        let session = established_client_session();
        let pending = Arc::new(StdMutex::new(PendingFillHeaders::new()));
        let handle = DataPlaneHandle::new(
            session,
            Arc::new(StopSendingSignals::default()),
            Arc::clone(&pending),
        );
        (handle, pending)
    }

    /// 先着した初回 fill は PUBLISH の受理後に Session へ再通知され、受理されること
    ///
    /// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): PUBLISH を
    /// 送った publisher は初回 fill の fill fetch stream を開く。PUBLISH の bidi stream と fill の
    /// uni stream の到着順序は保証されないため、先着した fill は Session が受理できるまで
    /// 保留する。受理後は entry の処理へ進める (stream の終端通知が通る)。
    #[tokio::test]
    async fn pending_fetch_header_is_accepted_after_publish() {
        use shiguredo_moqt::message::{Publish, common::TrackNamespace};
        use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

        let (handle, pending) = test_data_plane();
        let stream_id = DataStreamId(7);
        let publish_request_id = 1;
        handle
            .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let registration = handle
            .recv_fetch_header(
                stream_id,
                &FetchHeader {
                    request_id: publish_request_id,
                },
            )
            .expect("未知の Request ID でもセッションを閉じないこと");
        let pending_header = match registration {
            FetchHeaderRegistration::Pending(pending_header) => pending_header,
            other => panic!("PUBLISH の受理待ちとして保留すること: {other:?}"),
        };
        assert_eq!(
            lock_pending_fill_headers(&pending).state.len(),
            1,
            "保留が 1 件登録されること"
        );

        // PUBLISH が Session に受理されたら、制御メッセージの処理側が通知する
        {
            let mut session = lock_session(&handle.session);
            session
                .recv_request(ControlMessage::Publish(Publish {
                    request_id: publish_request_id,
                    track_namespace: TrackNamespace::new(vec![b"prop".to_vec()])
                        .expect("正当な namespace である"),
                    track_name: b"fill".to_vec(),
                    track_alias: 1,
                    parameters: MessageParameters::new(),
                    track_properties: TrackProperties::new(),
                }))
                .expect("FILL_PARAMETERS の有無によらず PUBLISH を受理できること");
        }
        handle.notify_publish_accepted(publish_request_id);
        assert_eq!(
            handle.wait_fetch_header_registration(pending_header).await,
            FetchHeaderResolution::Accepted,
            "PUBLISH の受理後に FETCH_HEADER が受理されること"
        );
        assert!(
            lock_pending_fill_headers(&pending).state.is_empty(),
            "受理した保留は残らないこと"
        );
        handle
            .recv_fetch_entry(stream_id, &test_fetch_entry())
            .expect("受理した stream の entry 通知が通ること");
        handle
            .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
            .expect("受理した stream の終端通知が通ること");
    }

    /// 期限を過ぎた保留は破棄され、Session の会計が解放されること
    ///
    /// 保留は接続ごとの資源であるため期限を設ける。期限超過時は stream を Session の会計から
    /// 外し (STOP_SENDING 相当)、DATA_STREAM_TIMEOUT の監視と open 数が残らないようにする。
    #[tokio::test(start_paused = true)]
    async fn pending_fetch_header_expires_and_releases_accounting() {
        use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

        let (handle, pending) = test_data_plane();
        let stream_id = DataStreamId(8);
        handle
            .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let registration = handle
            .recv_fetch_header(stream_id, &FetchHeader { request_id: 1 })
            .expect("未知の Request ID でもセッションを閉じないこと");
        let pending_header = match registration {
            FetchHeaderRegistration::Pending(pending_header) => pending_header,
            other => panic!("PUBLISH の受理待ちとして保留すること: {other:?}"),
        };
        // PUBLISH が届かないまま期限を過ぎる (start_paused により時計が進む)
        assert_eq!(
            handle.wait_fetch_header_registration(pending_header).await,
            FetchHeaderResolution::Discarded,
            "期限超過で破棄されること"
        );
        assert!(
            lock_pending_fill_headers(&pending).state.is_empty(),
            "破棄した保留は残らないこと"
        );
        // Session の会計から外れているため、終端通知は unknown stream id になる
        assert!(
            handle
                .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
                .is_err(),
            "会計を解放済みの stream の終端通知は拒否されること"
        );
    }

    /// 保留が上限に達したら、それ以上の FETCH_HEADER は受理せずに会計を解放すること
    ///
    /// PUBLISH を送らずに fill だけを開く peer で保留が無制限に増えないよう件数の上限を設ける。
    /// 上限超過時は stream を Session の会計から外し、呼び出し側に破棄させる。
    #[tokio::test]
    async fn pending_fetch_headers_are_capped() {
        use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

        let (handle, pending) = test_data_plane();
        for index in 0..MAX_PENDING_FILL_HEADERS {
            let stream_id = DataStreamId(100 + index as u64);
            handle
                .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
                .expect("テストフィクスチャの前提条件を満たす");
            let registration = handle
                .recv_fetch_header(
                    stream_id,
                    &FetchHeader {
                        request_id: 2 * index as u64 + 1,
                    },
                )
                .expect("未知の Request ID でもセッションを閉じないこと");
            assert!(
                matches!(registration, FetchHeaderRegistration::Pending(_)),
                "上限までは保留すること"
            );
        }
        assert_eq!(
            lock_pending_fill_headers(&pending).state.len(),
            MAX_PENDING_FILL_HEADERS,
            "上限まで保留されること"
        );
        let overflow_stream = DataStreamId(100 + MAX_PENDING_FILL_HEADERS as u64);
        handle
            .recv_data_stream_type(overflow_stream, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let registration = handle
            .recv_fetch_header(overflow_stream, &FetchHeader { request_id: 9999 })
            .expect("上限超過でもセッションを閉じないこと");
        assert!(
            matches!(registration, FetchHeaderRegistration::Rejected),
            "上限超過では保留せず破棄させること"
        );
        assert_eq!(
            lock_pending_fill_headers(&pending).state.len(),
            MAX_PENDING_FILL_HEADERS,
            "上限超過分は保留に加えないこと"
        );
        assert!(
            handle
                .recv_data_stream_closed(overflow_stream, RequestStreamEnd::Fin)
                .is_err(),
            "上限超過で会計を解放済みの stream の終端通知は拒否されること"
        );
    }

    /// PUBLISH を処理しても要求が未登録のままなら、保留を破棄して会計を解放すること
    ///
    /// PUBLISH が REQUEST_ERROR で拒否された場合などは、fill の帰属先 subscription が
    /// 存在しない。保留を残すと期限まで資源と会計を占有するため、再通知の時点で破棄する。
    #[tokio::test]
    async fn pending_fetch_header_is_discarded_when_publish_is_not_accepted() {
        use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

        let (handle, pending) = test_data_plane();
        let stream_id = DataStreamId(9);
        handle
            .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let registration = handle
            .recv_fetch_header(stream_id, &FetchHeader { request_id: 3 })
            .expect("未知の Request ID でもセッションを閉じないこと");
        let pending_header = match registration {
            FetchHeaderRegistration::Pending(pending_header) => pending_header,
            other => panic!("PUBLISH の受理待ちとして保留すること: {other:?}"),
        };
        // PUBLISH が受理されていない状態で通知する
        handle.notify_publish_accepted(3);
        assert_eq!(
            handle.wait_fetch_header_registration(pending_header).await,
            FetchHeaderResolution::Discarded,
            "未登録のままなら破棄されること"
        );
        assert!(
            lock_pending_fill_headers(&pending).state.is_empty(),
            "破棄した保留は残らないこと"
        );
        assert!(
            handle
                .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
                .is_err(),
            "会計を解放済みの stream の終端通知は拒否されること"
        );
    }

    /// 指定の Request ID の PUBLISH を Session に受理させる
    ///
    /// Track は Request ID ごとに変え、同一 publisher が同じ Track を重複して
    /// 公開しないようにする (fill の帰属先だけが Request ID で決まればよい)。
    fn accept_publish(session: &Arc<StdMutex<Session>>, request_id: u64) {
        use shiguredo_moqt::message::{Publish, common::TrackNamespace};

        let namespace =
            TrackNamespace::new(vec![b"prop".to_vec()]).expect("正当な namespace である");
        let mut session = lock_session(session);
        session
            .recv_request(ControlMessage::Publish(Publish {
                request_id,
                track_namespace: namespace,
                track_name: format!("fill-{request_id}").into_bytes(),
                track_alias: request_id,
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }))
            .expect("FILL_PARAMETERS の有無によらず PUBLISH を受理できること");
    }

    /// 登録結果が最終的に受理されることを検証する
    ///
    /// PUBLISH の受理が先なら最初から `Accepted`、保留が先なら `Pending` を経て
    /// `Accepted` になる。どちらの順序でも fill を失わないことが本テストの主張である。
    async fn assert_fetch_header_eventually_accepted(
        handle: &DataPlaneHandle,
        registration: FetchHeaderRegistration,
        label: &str,
    ) {
        match registration {
            FetchHeaderRegistration::Accepted => {}
            FetchHeaderRegistration::Pending(pending_header) => {
                assert_eq!(
                    handle.wait_fetch_header_registration(pending_header).await,
                    FetchHeaderResolution::Accepted,
                    "{label}: 保留した fill が PUBLISH の受理で解決されること"
                );
            }
            FetchHeaderRegistration::Rejected => {
                panic!("{label}: 保留の上限に達してはならない")
            }
        }
    }

    /// PUBLISH の受理通知と保留の挿入が競合しても先着 fill を取りこぼさないこと
    ///
    /// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
    /// PUBLISH の bidi stream と初回 fill の uni stream の到着順序は保証されない。
    /// `recv_fetch_header` の Session 判定 (要求が未登録) と保留の挿入の間に制御側が
    /// PUBLISH を受理して `notify_publish_accepted` を呼ぶと、通知側は保留を見つけられず
    /// 先着 fill が期限まで解決されない。挿入後に Session へ再通知することで、
    /// 「通知が先」「挿入が先」「同時」のどの順序でも最終的に受理されることを固定する。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pending_fetch_header_insert_and_notify_race_keeps_fill() {
        use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

        let (handle, pending) = test_data_plane();

        // 1) PUBLISH の受理と通知が保留の挿入より先に起きる順序。
        //    受理済みのため最初の Session 判定で受理し、保留は作らない
        let accepted_stream = DataStreamId(20);
        handle
            .recv_data_stream_type(accepted_stream, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        accept_publish(&handle.session, 11);
        handle.notify_publish_accepted(11);
        let registration = handle
            .recv_fetch_header(accepted_stream, &FetchHeader { request_id: 11 })
            .expect("受理済みの PUBLISH の fill でセッションを閉じないこと");
        assert_fetch_header_eventually_accepted(&handle, registration, "PUBLISH が先").await;

        // 2) 保留の挿入後に PUBLISH の受理と通知が起きる順序。
        //    先着した fill は保留され、PUBLISH の受理で解決される
        let pending_stream = DataStreamId(21);
        handle
            .recv_data_stream_type(pending_stream, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let registration = handle
            .recv_fetch_header(pending_stream, &FetchHeader { request_id: 13 })
            .expect("未知の Request ID でもセッションを閉じないこと");
        assert!(
            matches!(registration, FetchHeaderRegistration::Pending(_)),
            "PUBLISH の受理前は保留すること"
        );
        accept_publish(&handle.session, 13);
        handle.notify_publish_accepted(13);
        assert_fetch_header_eventually_accepted(&handle, registration, "fill が先").await;

        // 3) 挿入と受理通知を別スレッドで同時に走らせる順序。
        //    どの interleaving でも fill を失わないことを複数回固定する
        for iteration in 0..32u64 {
            // peer (server) が開始する request の Request ID は奇数である
            let request_id = 101 + 2 * iteration;
            let stream_id = DataStreamId(1000 + iteration);
            handle
                .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
                .expect("テストフィクスチャの前提条件を満たす");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let control = {
                let handle = handle.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    accept_publish(&handle.session, request_id);
                    handle.notify_publish_accepted(request_id);
                })
            };
            barrier.wait();
            let registration = handle
                .recv_fetch_header(stream_id, &FetchHeader { request_id })
                .expect("同時到着の fill でセッションを閉じないこと");
            assert_fetch_header_eventually_accepted(&handle, registration, "同時到着").await;
            control.await.expect("制御側のタスクが正常に終了すること");
        }
        assert!(
            lock_pending_fill_headers(&pending).state.is_empty(),
            "解決済みの保留が残らないこと"
        );
        assert_eq!(
            lock_session(&handle.session).state(),
            SessionState::Established,
            "fill の受理でセッションが終了しないこと"
        );
    }
}
