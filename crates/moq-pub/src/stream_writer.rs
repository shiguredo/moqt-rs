//! Subgroup Stream ライター
//!
//! 1 つの Group に対応する一方向ストリームへオブジェクトを書き込む。
//! draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §11.3.2 (Closing Subgroup Streams) に準拠する。

use shiguredo_moqt::loc::LocProperties;
use shiguredo_moqt::stream::subgroup_encoder::SubgroupWriteState;
use shiguredo_moqt::{
    message::common::Location, session::types::DataStreamId, session::types::RequestStreamEnd,
    session::types::ResetTracking, stream::subgroup::SubgroupHeader,
    stream::subgroup::SubgroupIdMode, stream::subgroup::SubgroupObject,
};

use crate::error::{Error, Result};
use bytes::Bytes;
use tokio_moq::error::TransportError;
use tokio_moq::moqt_client::{DataPlaneHandle, ObjectFilterOutcome};
use tokio_moq::transport;

/// [`SubgroupWriter::write_object_with_result`] の結果
///
/// 購読フィルタの評価結果と、ワイヤ送信のエラーを分けて返す。カタログの送信では
/// 「フィルタを通過したか」と「実際に送れたか」を別々に扱う必要がある。フィルタが Pass でも
/// 書き込みに失敗した場合、フィルタを通過した事実は購読者の Largest Object の記録条件に
/// 影響するため、エラーだけを返して捨ててはならない。
pub struct WriteObjectResult {
    /// 購読フィルタの評価結果 (判定まで進まなかった場合は `None`)
    pub outcome: Option<ObjectFilterOutcome>,
    /// ワイヤ送信のエラー (成功した場合は `None`)
    pub error: Option<Error>,
}

/// Subgroup Stream ライター
///
/// 1 つの Group (= GOP) に対応する一方向ストリームにオブジェクトを書き込む。
/// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §11.3.2 (Closing Subgroup Streams)
pub struct SubgroupWriter {
    stream: transport::SendStream,
    data_plane: DataPlaneHandle,
    stream_id: DataStreamId,
    /// ヘッダ再構築用の Track Alias
    track_alias: u64,
    /// ヘッダ再構築用の Group ID
    group_id: u64,
    /// ヘッダ再構築用の Subgroup ID のエンコードモード
    subgroup_id: SubgroupIdMode,
    /// ヘッダ再構築用の Publisher Priority
    publisher_priority: u8,
    /// SUBGROUP_HEADER の PROPERTIES ビット
    has_properties: bool,
    /// Object ID 追跡、FIRST_OBJECT bit、終端方法の決定状態
    object_state: SubgroupWriteState,
}

impl SubgroupWriter {
    /// 新しい Subgroup Stream を開き、Session に登録する
    ///
    /// ワイヤへの SUBGROUP_HEADER 送信は最初の Pass まで遅延し、`first_object` は最初の Pass が
    /// Object 0 かどうかで確定する (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) / §2.2 (Subgroups))。
    /// Session 登録 (`send_subgroup_header`) は `send_subgroup_object` のフィルタ評価と
    /// `send_data_stream_closed` の前提になるため、`new` の時点で行う。
    ///
    /// `subgroup_id` は SUBGROUP_HEADER の Subgroup ID のエンコードモードである。1 Group を
    /// 1 Subgroup に載せる `group` モードでは [`SubgroupIdMode::Zero`]、1 Object を 1 Subgroup
    /// に載せる `object` モードでは [`SubgroupIdMode::FirstObjectId`] または
    /// [`SubgroupIdMode::Explicit`] を渡す。`object` モードでは Subgroup ごとに writer を作り、
    /// 1 Object を書いたら [`SubgroupWriter::finish`] で閉じる。
    ///
    /// `first_object_id` はこの Subgroup が最初に送る Object の Object ID である。
    /// `group` モードでは 0、`object` モードでは送る Object の Group 内の ID を渡す。
    /// Subgroup ID を Object ID から決めるモード ([`SubgroupIdMode::FirstObjectId`]) では、
    /// この値が Subgroup ID になる。
    ///
    /// `start_location` は Subgroup 開始時点の購読の Start Location
    /// (`MoqtClient::subscription_filter_start`)。
    #[expect(
        clippy::too_many_arguments,
        reason = "Subgroup を開くために必要なヘッダ情報とフィルタ判定情報を 1 回で渡すため"
    )]
    pub async fn new(
        handle: &transport::StreamHandle,
        data_plane: &DataPlaneHandle,
        request_id: u64,
        track_alias: u64,
        group_id: u64,
        subgroup_id: SubgroupIdMode,
        first_object_id: u64,
        publisher_priority: u8,
        has_properties: bool,
        start_location: Option<Location>,
    ) -> Result<Self> {
        let stream = handle.open_send_stream().await?;
        let stream_id = DataStreamId(stream.stream_id());

        let writer = Self {
            stream,
            data_plane: data_plane.clone(),
            stream_id,
            track_alias,
            group_id,
            subgroup_id,
            publisher_priority,
            has_properties,
            object_state: SubgroupWriteState::new(group_id, first_object_id, start_location),
        };
        // Session 登録用のヘッダ。first_object は Session では参照されないため、
        // ワイヤ送信時に確定した値で組み立て直す
        let header = writer.build_header(false);
        data_plane.send_subgroup_header(stream_id, request_id, &header)?;
        Ok(writer)
    }

    /// ヘッダ再構築用の値から SUBGROUP_HEADER を組み立てる
    fn build_header(&self, first_object: bool) -> SubgroupHeader {
        SubgroupHeader {
            track_alias: self.track_alias,
            group_id: self.group_id,
            subgroup_id: self.subgroup_id,
            publisher_priority: Some(self.publisher_priority),
            has_properties: self.has_properties,
            end_of_group: false,
            first_object,
        }
    }

    /// peer の STOP_SENDING に起因する transport エラーかどうか
    ///
    /// `TransportError::StreamReset` は peer の STOP_SENDING により送信 API が
    /// 失敗したことを表す。`TransportError::StreamClosed` は driver が台帳に peer の
    /// コードを持たないままストリームを閉じていた場合の拒否であり、同じく peer が
    /// 当該ストリームを終端した結果として現れる
    /// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))。
    /// どちらも当該ストリームだけの終端であり、セッションは継続する。
    fn is_peer_stream_termination(error: &TransportError) -> bool {
        matches!(
            error,
            TransportError::StreamReset { .. } | TransportError::StreamClosed
        )
    }

    /// peer が終端したストリームを Session へ通知する (ベストエフォート)
    ///
    /// `write_object` / `finish` / `reset_by_session` が STOP_SENDING に起因する
    /// transport エラーで失敗した場合、アプリが `send_data_stream_closed` を呼ばないまま
    /// writer を捨てると Session の追跡が終端されず、保留中の PUBLISH_DONE の flush 条件
    /// (全 outgoing stream の終端) が満たされない。失敗を返す前にこの通知を行い、追跡を
    /// 終端する。
    ///
    /// 通知する終端は `RequestStreamEnd::Reset` で、`error_code` / `reliable_size` は `None`
    /// にする。peer が載せた STOP_SENDING のコードは別経路
    /// (`MoqtClient::pump_once` 経由の `Session::recv_data_stream_stop_sending`) で観測され、
    /// 後着の観測が `stopped_outgoing_subgroups` に remap 後のコードを記録するため、
    /// ここでは確定したコードを主張しない。
    ///
    /// 通知自体の失敗 (セッション終了・既に終端済みの stream id など) は無視する。
    /// 呼び出し元は元の transport エラーを返す。
    fn notify_peer_stream_termination(&self) {
        if let Err(e) = self.data_plane.send_data_stream_closed(
            self.stream_id,
            RequestStreamEnd::Reset {
                error_code: None,
                reliable_size: None,
            },
        ) {
            tracing::debug!(
                "failed to notify the session of the peer-terminated subgroup stream: stream_id={}, error={e}",
                self.stream_id.0,
            );
        }
    }

    /// ストリーム操作の transport エラーを分類し、peer の終端なら Session へ通知する
    ///
    /// peer の終端を表すエラーの場合だけ [`SubgroupWriter::notify_peer_stream_termination`]
    /// を呼び、元の transport エラーを [`Error`] に変換して返す。
    fn stream_operation_error(&self, error: TransportError) -> Error {
        if Self::is_peer_stream_termination(&error) {
            self.notify_peer_stream_termination();
        }
        error.into()
    }

    /// オブジェクトを書き込む
    ///
    /// LOC プロパティとペイロードを含むオブジェクトをストリームに書き込む。
    /// Session のフィルタ評価を先に行い、通過時のみワイヤへ出す
    /// (draft-ietf-moq-transport-23 §3.3.3 (Combining Filters): "The publisher MUST forward
    /// only objects that pass all filters.")。フィルタ不通過
    /// (`SendRequestError::LocalFilterMismatch`) のオブジェクトはワイヤに出さず `Skip` を返す。
    /// 再送時の delivery timeout 超過 (`SendRequestError::LocalSubgroupTimeout`、draft §5.2
    /// (Delivery Timeouts and Data Reliability)) も同じく `Skip` として扱い、Session が
    /// 発行する `SessionEvent::ResetDataStream` に従って stream を閉じる。
    /// オブジェクト ID だけ進める (ID ギャップは draft §11.3.1 (Subgroup Header) の
    /// "A consumer cannot infer information about the existence of Objects between the current
    /// and previous Object ID in the Subgroup" により許容される。なおフィルタ由来の
    /// ギャップに PRIOR_OBJECT_ID_GAP (draft §10.9 (Prior Object ID Gap)) は付与しない: 同プロパティは任意であり、
    /// フィルタは REQUEST_UPDATE で変化しうるため確定情報を出せない以上、省略が最も安全)。
    /// 直前の Pass 済み Object ID はフィルタを通過したオブジェクトでのみ更新する
    /// (受信側は直前の受信オブジェクト ID に delta + 1 を足して絶対 ID を復元するため、
    /// スキップ時に進めると delta が 1 つ分小さくなり絶対 ID が静かにずれる。
    /// draft §11.3.1 (Subgroup Header): "The Object ID Delta + 1 is added to the previous Object ID in the
    /// Subgroup stream if there was one.")。
    ///
    /// 返り値の `ObjectFilterOutcome::Pass` はワイヤへ送信したこと、`Skip` はフィルタ
    /// 不通過で送信しなかったことを示す。呼び出し側は `Skip` をスキップとして扱い、
    /// 送信を継続する (その他のエラーは伝播する)。
    ///
    /// ワイヤ送信が peer の STOP_SENDING に起因する `TransportError::StreamReset` /
    /// `TransportError::StreamClosed` で失敗した場合は、エラーを返す前に
    /// [`SubgroupWriter::notify_peer_stream_termination`] で Session へ終端
    /// (`RequestStreamEnd::Reset`) を通知する。通知自体の失敗は無視し、元の transport
    /// エラーを返す。
    ///
    /// 検証 (手動): OBJECT_PROPERTY_FILTER 付きの subscription に対して、
    /// フィルタ外のオブジェクトが subscriber に届かず publisher が生存すること、
    /// フィルタを通過するオブジェクトの配信が従来どおり行われること (ID ギャップ後の
    /// 絶対 ID 復元を含む) を確認する。リポジトリ内の moq-sub はフィルタ付き
    /// SUBSCRIBE を発行する手段を持たないため、 subscriber 側にフィルタを付与する
    /// 改変が必要である。
    pub async fn write_object(
        &mut self,
        payload: &Bytes,
        properties: &LocProperties,
    ) -> Result<ObjectFilterOutcome> {
        let result = self.write_object_with_result(payload, properties).await;
        match (result.outcome, result.error) {
            (Some(outcome), None) => Ok(outcome),
            // フィルタ判定に失敗した場合 (`outcome` が `None`) も、ワイヤ送信に失敗した
            // 場合も、従来の `write_object` はエラーを返していた
            (_, Some(error)) => Err(error),
            (None, None) => Err(Error::Other(
                "subgroup object was neither delivered nor rejected".to_string(),
            )),
        }
    }

    /// 購読フィルタの評価結果とワイヤ送信のエラーを分けて返す
    ///
    /// フィルタの評価結果を捨てずに呼び出し元へ渡す。カタログの送信では、フィルタを通過した
    /// 事実と実際に送れた事実の両方が要るためである。
    pub async fn write_object_with_result(
        &mut self,
        payload: &Bytes,
        properties: &LocProperties,
    ) -> WriteObjectResult {
        let object_id = self.object_state.current_object_id();
        let object_id_delta = self.object_state.current_object_id_delta();

        // LOC プロパティをエンコードする
        //
        // SUBGROUP_HEADER の PROPERTIES ビットを立てている場合は、Object の
        // Properties が空でも Properties Length = 0 のバイト列が必要になる
        // (draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header))。
        let properties_data = if self.has_properties || !properties.is_empty() {
            match properties.encode() {
                Ok(data) => Some(data),
                Err(e) => {
                    return WriteObjectResult {
                        outcome: None,
                        error: Some(e.into()),
                    };
                }
            }
        } else {
            None
        };

        // フィルタ評価は doc のとおりワイヤ送信より先に行う
        let outcome = match self.data_plane.send_subgroup_object(
            self.stream_id,
            object_id,
            properties_data.as_deref(),
        ) {
            Ok(outcome) => outcome,
            Err(e) => {
                return WriteObjectResult {
                    outcome: None,
                    error: Some(e.into()),
                };
            }
        };
        if outcome == ObjectFilterOutcome::Skip {
            tracing::debug!(
                "skip subgroup object (filter mismatch): stream_id={}, object_id={}",
                self.stream_id.0,
                object_id,
            );
            if let Err(e) = self.object_state.on_skip() {
                return WriteObjectResult {
                    outcome: Some(ObjectFilterOutcome::Skip),
                    error: Some(e.into()),
                };
            }
            return WriteObjectResult {
                outcome: Some(ObjectFilterOutcome::Skip),
                error: None,
            };
        }

        // 最初の Pass まで SUBGROUP_HEADER を遅延し、FIRST_OBJECT bit を確定させる
        match self.object_state.on_pass() {
            Ok(Some(first_object)) => {
                let header = self.build_header(first_object);
                let encoded = header.encode();
                if let Err(e) = self.stream.send(encoded).await {
                    return WriteObjectResult {
                        outcome: Some(ObjectFilterOutcome::Pass),
                        error: Some(self.stream_operation_error(e)),
                    };
                }
            }
            Ok(None) => {}
            Err(e) => {
                return WriteObjectResult {
                    outcome: Some(ObjectFilterOutcome::Pass),
                    error: Some(e.into()),
                };
            }
        }

        let obj = SubgroupObject {
            object_id_delta,
            payload_length: payload.len() as u64,
            status: None,
        };

        // Object ヘッダと payload を別の `Bytes` のまま渡し、連結したバッファを作らない。
        // 1 KiB 未満のチャンクは transport の staging へ複製されるが、payload が大きい
        // 場合は `Bytes` の割り当てを共有したまま送信バッファへ渡せる。
        let mut header = Vec::new();
        if let Err(e) = obj.encode(self.has_properties, properties_data.as_deref(), &mut header) {
            return WriteObjectResult {
                outcome: Some(ObjectFilterOutcome::Pass),
                error: Some(e.into()),
            };
        }
        let header = Bytes::from(header);

        if let Err(e) = self.stream.send_chunks(&[header, payload.clone()]).await {
            return WriteObjectResult {
                outcome: Some(ObjectFilterOutcome::Pass),
                error: Some(self.stream_operation_error(e)),
            };
        }

        WriteObjectResult {
            outcome: Some(ObjectFilterOutcome::Pass),
            error: None,
        }
    }

    /// アプリが指定した Object ID の Object を書き込む
    ///
    /// 動的 Track の Object はアプリが Object ID を採番するため、次に送る位置を
    /// 指定の Object ID に合わせてから書き込む。同じ Group 内で Object ID が戻る場合は
    /// エラーになる。
    pub async fn write_object_at(
        &mut self,
        object_id: u64,
        payload: &Bytes,
        properties: &LocProperties,
    ) -> Result<ObjectFilterOutcome> {
        self.object_state
            .advance_to(object_id)
            .map_err(Error::from)?;
        self.write_object(payload, properties).await
    }

    /// このストリームの ID を返す
    ///
    /// Session が指示する reset (`SessionEvent::ResetDataStream`) の対象かどうかを
    /// 照合するために使う。
    pub fn stream_id(&self) -> DataStreamId {
        self.stream_id
    }

    /// 次に [`SubgroupWriter::write_object`] が書く Object の Location を返す
    ///
    /// FETCH 応答のために保持する Location と、SUBGROUP_OBJECT に載る Object ID を
    /// 一致させるために使う (フィルタ不通過で送らなかった Object も Object ID を進めるため、
    /// 呼び出し側が数え直すとずれる)。
    pub fn next_object_location(&self) -> Location {
        Location {
            group_id: self.group_id,
            object_id: self.object_state.current_object_id(),
        }
    }

    /// ストリームを終了する
    ///
    /// 終端方法は `SubgroupWriteState::termination` が決める (sans I/O)。RESET 側の場合は
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) の MUST に従い reset で
    /// 終端する。
    ///
    /// `current_start_location` には終端時点の購読の Start Location を渡す
    /// (`MoqtClient::subscription_filter_start`)。
    ///
    /// draft は配送可能な Object が無い Subgroup を SUBGROUP_HEADER + RESET_STREAM_AT で通知する
    /// ことを MAY で示すが、example の transport API に RESET_STREAM_AT が無いためヘッダを送らず
    /// RESET_STREAM で代替する。
    ///
    /// ワイヤの終端 (`reset` / `finish`) が peer の STOP_SENDING に起因する
    /// `TransportError::StreamReset` / `TransportError::StreamClosed` で失敗した場合は、
    /// エラーを返す前に [`SubgroupWriter::notify_peer_stream_termination`] で Session へ終端
    /// (`RequestStreamEnd::Reset`) を通知する。通知自体の失敗は無視し、元の transport
    /// エラーを返す。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub async fn finish(mut self, current_start_location: Option<Location>) -> Result<()> {
        let termination = self.object_state.termination(current_start_location);
        tracing::debug!(
            "finish subgroup stream: stream_id={}, group_id={}, termination={:?}, start_location={:?}, \
             current_start_location={:?}, max_skipped_location={:?}",
            self.stream_id.0,
            self.group_id,
            termination,
            self.object_state.start_location(),
            current_start_location,
            self.object_state.max_skipped_location(),
        );
        // 判定から終端方法への写像は `SubgroupTermination::reset_error_code` が持つ
        // (`transport::SendStream` を要求する分岐そのものは example の単体テストから観測できない)
        match termination.reset_error_code() {
            Some(error_code) => {
                if let Err(e) = self.stream.reset(error_code, None).await {
                    return Err(self.stream_operation_error(e));
                }
                self.data_plane.send_data_stream_closed(
                    self.stream_id,
                    RequestStreamEnd::Reset {
                        error_code: Some(error_code),
                        reliable_size: None,
                    },
                )?;
            }
            None => {
                if let Err(e) = self.stream.finish().await {
                    return Err(self.stream_operation_error(e));
                }
                self.data_plane
                    .send_data_stream_closed(self.stream_id, RequestStreamEnd::Fin)?;
            }
        }
        Ok(())
    }

    /// Session の指示でストリームを reset して終了する
    ///
    /// `SessionEvent::ResetDataStream` を受けたときに呼ぶ。I/O 層は当該 stream を
    /// RESET_STREAM で閉じた後に [`DataPlaneHandle::send_data_stream_closed`] で終端を通知する契約
    /// (`src/session/types.rs` のイベント doc)。この通知が `Subscription::pending_publish_done` の
    /// flush 条件 (全 outgoing stream の終端) を満たすため、ワイヤ reset と通知を 1 箇所で行う。
    ///
    /// Session 側で stream 追跡を除去済みの reset 経路 (`Session::reset_outgoing_data_stream_*` /
    /// fill fetch stream の reset / malformed 検出) では本メソッドを呼ばない。呼ぶと
    /// `send_data_stream_closed` が未知 stream id で `SESSION_PROTOCOL_VIOLATION` になる。
    /// 呼び出し側が「Session が追跡を残す経路」と「除去済みの経路」を見分ける。
    ///
    /// draft は RESET_STREAM_AT も認めるが、example の transport API に RESET_STREAM_AT が無いため
    /// `reliable_size` は使わず RESET_STREAM で代替する (`Session` 自身も自動発火の reset では
    /// `reliable_size: None` を渡す)。
    ///
    /// ワイヤの reset が peer の STOP_SENDING に起因する `TransportError::StreamReset` /
    /// `TransportError::StreamClosed` で失敗した場合は、エラーを返す前に
    /// [`SubgroupWriter::notify_peer_stream_termination`] で Session へ終端
    /// (`RequestStreamEnd::Reset`) を通知する。通知自体の失敗は無視し、元の transport
    /// エラーを返す (`ResetTracking::Removed` で既に追跡が除去されている場合もあり、
    /// その場合の通知は未知 stream id として失敗するが無視される)。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub async fn reset_by_session(
        mut self,
        error_code: u64,
        reliable_size: Option<u64>,
        tracking: ResetTracking,
    ) -> Result<()> {
        tracing::debug!(
            "reset subgroup stream by session: stream_id={}, group_id={}, error_code={:#x}, reliable_size={:?}, tracking={:?}",
            self.stream_id.0,
            self.group_id,
            error_code,
            reliable_size,
            tracking,
        );
        if let Err(e) = self.stream.reset(error_code, reliable_size).await {
            return Err(self.stream_operation_error(e));
        }
        // 配送 timeout の reset は Session が stream 追跡を残しているため、終端を通知して
        // 保留 PUBLISH_DONE の flush を進める。アプリ起点の reset は Session 側で既に
        // 追跡を除去済みであり、通知すると未知 stream id になる
        if tracking == ResetTracking::Retained {
            self.data_plane.send_data_stream_closed(
                self.stream_id,
                RequestStreamEnd::Reset {
                    error_code: Some(error_code),
                    reliable_size,
                },
            )?;
        }
        Ok(())
    }
}
