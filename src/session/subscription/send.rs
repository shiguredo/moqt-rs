//! SUBSCRIBE / PUBLISH / REQUEST_UPDATE / PUBLISH_DONE / PUBLISH_STATE_NOTIFY の送信
//!
//! draft-ietf-moq-transport-23 §9.6-§9.9 と
//! draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY) に対応。
//! 将来 draft 側で変更される可能性がある。

use crate::error::{
    PUBLISH_DONE_INTERNAL_ERROR, SESSION_DUPLICATE_TRACK_ALIAS, SESSION_PROTOCOL_VIOLATION,
    is_local_error_code,
};
use crate::message::{
    ControlMessage, FETCH_UPDATE_ALLOWED_PARAMS, PUBLISH_ALLOWED_PARAMS,
    PUBLISH_NAMESPACE_UPDATE_ALLOWED_PARAMS, PUBLISH_STATE_NOTIFY_ALLOWED_PARAMS, Publish,
    PublishDone, PublishStateNotify, ReasonPhrase, RequestUpdate, SUBSCRIBE_ALLOWED_PARAMS,
    SUBSCRIBE_NAMESPACE_UPDATE_ALLOWED_PARAMS, SUBSCRIBE_OK_ALLOWED_PARAMS,
    SUBSCRIBE_TRACKS_UPDATE_ALLOWED_PARAMS, SUBSCRIPTION_UPDATE_ALLOWED_PARAMS, Subscribe,
    SubscribeOk,
    common::{Location, TrackNamespace},
};
use crate::message_parameter::{LocationFilterContext, LocationFilterUpdate, MessageParameters};
use crate::track_properties::TrackProperties;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use hashbrown::HashMap;

use super::super::core::{
    PUBLISH_DONE_STREAM_COUNT_UNKNOWN, RequestTable, Session, alias_used_by_different_track,
    insert_alias_holder,
};
use super::super::types::{
    DeadlineTimer, DeliveryTimeoutState, DynamicGroupsSupport, PendingFillOpenRequest, RequestKind,
    RequestStreamEnd, SendRequestError, SessionError, SessionEvent, StreamCountState, Subscription,
    SubscriptionInitiator, SubscriptionState, TerminationReason, TrackRole,
    terminationreason_from_end,
};
use super::delivery::{
    compute_effective_delivery_timeout_ms, set_subscription_expires,
    set_subscription_publisher_object_delivery_timeout,
    set_subscription_publisher_subgroup_delivery_timeout, update_largest_object_in_parameters,
    update_subscription_subscriber_delivery_timeouts_if_present,
};
use super::validation::{
    apply_range_filter_update, extract_paused_state, extract_range_filters,
    initial_subscription_values, resolve_location_filter, validate_group_order,
    validate_include_properties, validate_paused,
};

impl Session {
    /// Subscribe / Publish の bidi request stream 終端時の共通処理
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) / §6.4.2.3
    /// (Request Cancellation and Rejection): FIN はその方向に送るメッセージが終わったこと
    /// だけを示し、cancel は RESET_STREAM / STOP_SENDING で表現される。
    ///
    /// 自側が終端メッセージをまだ送っていない役割 (SUBSCRIBE / FETCH / TRACK_STATUS の
    /// responder、および PUBLISH を送った側 (publisher 役) の `Established`) で peer の FIN を
    /// 受けた場合は、送信経路を塞がないよう request を終端しない。呼び出し側
    /// (`recv_request_stream_closed` の `Session::defers_peer_fin`) が peer FIN の受信だけを
    /// 記録して本関数を呼ばないため、ここに到達するのは次のいずれかである。
    ///
    /// - `RequestStreamEnd::Reset` (cancel)
    /// - 自側が requester のときの responder の FIN (要求の完了通知)
    /// - PUBLISH を受けた側 (subscriber 役) が受けた peer FIN (PUBLISH_DONE 受信後の完了通知)
    /// - PUBLISH を送った側 (publisher 役) で `Pending(Publisher)` のときの peer FIN (要求未完)
    /// - PUBLISH を送った側 (publisher 役) が PUBLISH_DONE を送信済みの後に届いた peer FIN
    ///   (遅延が解けており、購読は既に `Terminated` である)
    ///
    /// state を `Terminated` にし、`request_streams` から除去することで、以降の close 通知が
    /// 重複処理されないようにする。
    pub(crate) fn close_subscription_on_stream_end(
        &mut self,
        request_id: u64,
        end: RequestStreamEnd,
    ) -> Result<TerminationReason, SessionError> {
        let Some(sub) = self.subscriptions.get_mut(&request_id) else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "bidi request stream close for unknown subscription request id",
            ));
        };
        sub.state = SubscriptionState::Terminated;
        // draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management): "The Publisher
        // can remove subscription state as soon as it has received STOP_SENDING. It MUST reset
        // any open streams associated with the SUBSCRIBE." I/O 層は bidi request stream の
        // STOP_SENDING を `RequestStreamEnd::Reset` として渡すため、cancel のときは open な
        // outgoing subgroup stream も Session が reset する。FIN は cancel ではないため
        // 対象外である (draft §6.4.2.3 (Request Cancellation and Rejection))。
        // `ResetDataStream` は呼び出し元が積む `RequestTerminated` より前に発行する。
        if matches!(end, RequestStreamEnd::Reset { .. }) {
            self.reset_open_outgoing_subgroup_streams(request_id);
        }
        // draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
        // "When the subscription is cancelled, the publisher MUST reset any open fill fetch
        // streams." 自側が publisher 役のときは open 中の fill fetch stream を持ちうるため、
        // 終端時は reset する (subscriber 役の subscription は fill fetch stream を開かない
        // ため no-op になる。`maybe_open_fill_stream` 参照)。cancel (§6.4.2.3 (Request
        // Cancellation and Rejection)) は RESET_STREAM / STOP_SENDING であり、FIN による
        // 終端は cancel ではない。
        self.reset_open_fill_streams(request_id);
        // cancel (§6.4.2.3 (Request Cancellation and Rejection)) または requester 側の
        // 完了通知 (§6.4.2.2 (Graceful Request Stream Closure)) で request が終端したため、
        // 未応答の REQUEST_UPDATE と MAX_REQUEST_UPDATES のクレジットを解放する。
        // 応答を返す経路が残らないため、保持し続ける理由がない。
        self.release_request_update_state(request_id);
        // クローズ通知を受信済みの request は request_streams と peer FIN の記録から除去する。
        // これにより同じ subscription への遅延した終端通知で `RequestTerminated` を
        // 二重に発行したり `rejected_request_ids` に close 済み id を登録したりしない。
        self.request_streams.remove(&request_id);
        self.peer_fin_received.remove(&request_id);
        self.local_fin_sent.remove(&request_id);
        Ok(terminationreason_from_end(end))
    }

    // ─── 送信 API ──────────────────────────────────────────

    /// SUBSCRIBE を送信する (自側が subscriber)
    ///
    /// draft §3.1 (Subscriptions): Idle → Pending (Subscriber) に遷移し、
    /// [`SessionEvent::SendRequest`] を発行する。
    pub fn send_subscribe(
        &mut self,
        track_namespace: TrackNamespace,
        track_name: Vec<u8>,
        parameters: MessageParameters,
    ) -> Result<u64, SendRequestError> {
        self.require_established()?;
        self.check_peer_goaway()?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は送出しない
        Self::validate_outgoing_track_name(&track_name)?;
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の
        // 4096 バイト上限を request_id 発行前に検証する (超過は FIELD_LENGTH_EXCEEDED)
        Self::validate_outgoing_full_track_name(&track_namespace, &track_name)?;
        // draft-ietf-moq-transport-23 §2.4.3 (Reserved Namespaces): single period `.` 予約名前空間への SUBSCRIBE は送信不可
        if track_namespace.is_single_period() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "application cannot use single-period reserved namespace",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §3.3.2 (Range Filters): peer の MAX_FILTER_RANGES 超過は送信不可
        self.validate_outgoing_range_filters(&parameters)?;
        // draft §9.19.1 (Parameter Scope): SUBSCRIBE で許可されないパラメータを含む
        // 送信は API 呼び出し時に拒否する。検証がないと request 登録・ SendRequest の push
        // まで完了した後に I/O 層のエンコード時 (validate_scope) で非同期に失敗し、アプリ
        // は送信成功と誤認したまま peer に届かない (受信側はワイヤ層で検証済みのため、
        // ここは送信側の状態整合性のための検証)。
        // 検証は request_id 発行より前に置き、エラー時に欠番を作らない。なお本検証は
        // パラメータのスコープのみを対象とし、スコープ内の同一型の重複出現
        // (例: OBJECT_DELIVERY_TIMEOUT 2 件) は検出されず encode 層の重複検出で失敗する
        // 残存ギャップがある (SUBSCRIBE_OK 送信側 parameter scope 検証と同じ制約)。
        if parameters.validate_scope(SUBSCRIBE_ALLOWED_PARAMS).is_err() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "SUBSCRIBE parameter not allowed in this context",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §3.1: 同一 Track への複数同時 subscription が許可されたため、
        // 自側 subscriber role の重複チェックは行わない。
        //
        // draft §10.4 / §10.5: SUBSCRIBE に TrackProperties は乗らない。peer publisher が
        // SUBSCRIBE_OK で発行した値を handle_subscribe_ok が反映する。
        let default_publisher_priority = None;
        let default_publisher_group_order = None;
        let request_id = self.request_ids.local_generator.next_id();
        // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 送信前に値域を検証し、
        // 不正値の送出と状態登録を防ぐ
        if let Some(value) = parameters.paused() {
            validate_paused(value)?;
        }
        let paused = extract_paused_state(&parameters);
        let subscriber_object_delivery_timeout_ms = parameters.object_delivery_timeout();
        let subscriber_subgroup_delivery_timeout_ms = parameters.subgroup_delivery_timeout();
        let filter = match parameters.location_filter_update() {
            Ok(LocationFilterUpdate::Set(filter)) => Some(filter),
            // 省略時と Location Filter Type 0x00 (None) はどちらも unfiltered として扱う
            Ok(_) => None,
            Err(_) => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "invalid subscription filter encoding",
                )
                .into());
            }
        };
        // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
        // FILL 内側の Table 7 スコープと LOCATION_FILTER も送信前に検証し、
        // 不正値の送出と状態登録を防ぐ
        super::fill::validate_outgoing_fill_parameters(&parameters)?;
        // draft §3.3.1 / §3.3.2: 自側が送ったフィルタを保持する。相対フィルタは
        // SUBSCRIBE_OK の LARGEST_OBJECT で確定するため、ここでは解決しない。
        let filter_start = None;
        let filter_end = None;
        let range_filters = extract_range_filters(&parameters);
        let subscriber_priority = parameters.subscriber_priority();
        let group_order = parameters.group_order();
        if let Some(order) = group_order {
            validate_group_order(order)?;
        }
        // draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
        // 送信前に値域を検証し、不正値の送出と状態登録を防ぐ
        if let Some(v) = parameters.include_properties() {
            validate_include_properties(v)?;
        }
        let subscription = Subscription {
            request_id,
            initiator: SubscriptionInitiator::Subscriber,
            my_role: TrackRole::Subscriber,
            track_namespace: track_namespace.clone(),
            track_name: track_name.clone(),
            track_alias: None,
            state: SubscriptionState::Pending,
            paused,
            largest_location: None,
            largest_received_location: None,
            delivery_timeouts: DeliveryTimeoutState {
                subscriber_object_ms: subscriber_object_delivery_timeout_ms,
                subscriber_subgroup_ms: subscriber_subgroup_delivery_timeout_ms,
                publisher_object_ms: None,
                publisher_subgroup_ms: None,
                effective_object_ms: compute_effective_delivery_timeout_ms(
                    subscriber_object_delivery_timeout_ms,
                    None,
                ),
                effective_subgroup_ms: compute_effective_delivery_timeout_ms(
                    subscriber_subgroup_delivery_timeout_ms,
                    None,
                ),
                subgroup_overrides: HashMap::new(),
            },
            expires: None,
            // Subscriber 役では Track Properties をまだ受け取っていないため未判明で初期化する。
            // 受信した SUBSCRIBE_OK の値で handle_peer_subscribe_ok が更新し、
            // REQUEST_UPDATE 送信時の NEW_GROUP_REQUEST 検証に使われる。
            dynamic_groups: DynamicGroupsSupport::Unknown,
            default_publisher_priority,
            default_publisher_group_order,
            // SUBSCRIBE を送った直後は peer publisher の Track Properties をまだ受け取って
            // いないため空で初期化する。SUBSCRIBE_OK の受信時に
            // handle_peer_subscribe_ok が peer の値を格納する。
            peer_track_properties: TrackProperties::new(),
            stream_counts: StreamCountState {
                published_count: 0,
                incoming_subgroup_count: 0,
                open_incoming_subgroup_count: 0,
            },
            publish_done: None,
            pending_publish_done: None,
            local_publish_done_sent: false,
            filter,
            subscriber_priority,
            group_order,
            // SUBSCRIBE に SUBSCRIBE_TRACKS_ID は出現しない
            // (draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter))
            subscribe_tracks_id: None,
            // draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
            // 自側が SUBSCRIBE で指定した値を保持する。SUBSCRIBE_OK の Track Properties が
            // 空で届いたとき、それが自側の 0 指定によって空にされた結果なのか、peer が
            // DYNAMIC_GROUPS を告知しなかった結果なのかを区別するために使う (§9.19.19)。
            include_properties: parameters.include_properties(),
            filter_start,
            filter_end,
            range_filters,
            ended_groups: BTreeMap::new(),
            end_of_track: None,
            pending_update_params: VecDeque::new(),
            pending_outgoing_update_filters: VecDeque::new(),
            pending_outgoing_update_fill_ids: VecDeque::new(),
        };
        // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter): FILL_PARAMETERS は
        // 購読状態として保持されないため、SUBSCRIBE_OK で最終 LARGEST_OBJECT が確定するまで
        // 内側パラメータを要求状態として保持する。
        if let Some(fill) = parameters.fill_parameters() {
            self.pending_fill_parameters
                .insert(request_id, fill.clone());
        }
        self.register_subscription(request_id, subscription);
        self.request_streams
            .insert(request_id, RequestKind::Subscribe);
        self.start_control_message_deadline(request_id);
        let msg = ControlMessage::Subscribe(Subscribe {
            request_id,
            track_namespace,
            track_name,
            parameters,
        });
        self.events.push_back(SessionEvent::SendRequest {
            request_id,
            message: msg,
        });
        Ok(request_id)
    }

    /// PUBLISH を送信する (自側が publisher)
    ///
    /// draft §3.1 (Subscriptions): Idle → Pending (Publisher) に遷移し、
    /// [`SessionEvent::SendRequest`] を発行する。`track_alias` は draft §3.1.3 (Track Alias) に従い自側が一意に採番する。
    /// peer の TRACK_PROPERTY_FILTER を通らない Track は
    /// [`SendRequestError::LocalFilterMismatch`] を返して送信を抑止する。
    ///
    /// draft-ietf-moq-transport-23 §9.8 (PUBLISH) / §9.19.15 (FILL PARAMETERS Parameter) /
    /// §3.4.1 (Opening and Closing Fill Fetch Streams): `parameters` に FILL_PARAMETERS が
    /// 載っていて unpaused (PAUSED=0) の場合、PUBLISH の送信後に初回 fill の
    /// fill fetch stream の開設を `SessionEvent::OpenFillFetchStream` で指示する。
    /// 開設するのは publisher である自側だけであり、PUBLISH を受けて PUBLISH_OK を返す
    /// subscriber は開設しない。fill range が空、Largest Object より後に始まる、
    /// Largest Object が未知のいずれかなら開設しない (§3.4 (Fill Semantics))。
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics): "The subscriber learns the Largest
    /// Object from the LARGEST_OBJECT parameter in SUBSCRIBE_OK, PUBLISH or
    /// REQUEST_UPDATE_OK." そのため初回 fill の fill range の終端は、自側の観測最大では
    /// なく、送信する PUBLISH の LARGEST_OBJECT (アプリ指定値と観測値の大きい方) で解決する。
    /// 観測最大が無くアプリが LARGEST_OBJECT だけを指定した場合も、subscriber は Largest
    /// Object を知るため fill を開ける。
    ///
    /// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter): `parameters` に
    /// SUBSCRIBE_TRACKS_ID (0x36) を載せられるのは、SUBSCRIBE_TRACKS の結果として送る
    /// PUBLISH だけであり、値は元の SUBSCRIBE_TRACKS の Request ID でなければならない。
    /// 対応する SUBSCRIBE_TRACKS を自側が受けている場合、その要求の prefix と一致する
    /// こと、同じ track の PUBLISH を重複させないこと、PUBLISH_SKIPPED を送った track では
    /// ないことを送信前に検証する (§9.5.2 / §9.18)。対応する要求が無い場合は、パラメータ型が
    /// PUBLISH のスコープ内にあることだけを検証する (要求の照合はアプリの責務)。
    /// SUBSCRIBE_TRACKS 起因ではない PUBLISH に指定してはならない。
    pub fn send_publish(
        &mut self,
        track_namespace: TrackNamespace,
        track_name: Vec<u8>,
        track_alias: u64,
        mut parameters: MessageParameters,
        mut track_properties: TrackProperties,
    ) -> Result<u64, SendRequestError> {
        self.require_established()?;
        self.check_peer_goaway()?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は送出しない
        Self::validate_outgoing_track_name(&track_name)?;
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の
        // 4096 バイト上限を request_id 発行前に検証する (超過は FIELD_LENGTH_EXCEEDED)
        Self::validate_outgoing_full_track_name(&track_namespace, &track_name)?;
        // draft-ietf-moq-transport-23 §2.4.3 (Reserved Namespaces): single period `.` 予約名前空間への PUBLISH は送信不可
        if track_namespace.is_single_period() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "application cannot use single-period reserved namespace",
            )
            .into());
        }
        // draft §6.5 (Session-Level Tracks and Namespaces): Application は .session 名前空間に publish できない
        if track_namespace.is_session_level() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "application cannot publish to .session namespace",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §3.6.2 (Parameters on SUBSCRIBE_TRACKS): SUBSCRIBE_TRACKS
        // の結果として送る PUBLISH には、AUTHORIZATION_TOKEN と TRACK_PROPERTY_FILTER を除く
        // SUBSCRIBE_TRACKS のパラメータを初期購読パラメータとして載せる。アプリが明示した
        // PUBLISH の値を優先し、PUBLISH で省略された初期値だけを補う。この補完は
        // SUBSCRIBE_TRACKS_ID に対応する自側 Publisher の TrackSubscription がある場合だけ行う。
        let initial_subscribe_tracks_parameters = parameters
            .subscribe_tracks_id()
            .and_then(|id| self.track_subscriptions.get(&id))
            .filter(|entry| entry.my_role == TrackRole::Publisher)
            .map(|entry| entry.parameters.clone());
        if let Some(initial) = initial_subscribe_tracks_parameters.as_ref() {
            let mut merged = initial.resulting_publish_parameters();
            merged.merge_from(&parameters);
            parameters = merged;
        }
        // draft §3.1.3 (Track Alias): "The same Track Alias MUST NOT be used by a publisher to
        // refer to two different Tracks simultaneously in the same session."
        // 同一 Track への共有は §3.1 (Subscriptions) が明示的に許可しているので拒否しない。
        if alias_used_by_different_track(
            &self.aliases.my_publisher_aliases,
            &self.subscriptions,
            track_alias,
            &track_namespace,
            &track_name,
            None,
            false,
        ) {
            return Err(SessionError::new(
                SESSION_DUPLICATE_TRACK_ALIAS,
                "local publisher reused track alias for a different track",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §3.1: 同一 Track への複数同時 subscription が許可されたため、
        // 自側 publisher role の重複チェックは行わない。
        // draft §9.19.1 (Parameter Scope): PUBLISH で許可されないパラメータを含む送信は
        // API 呼び出し時に拒否する。検証がないと request 登録・ SendRequest の push まで
        // 完了した後に I/O 層のエンコード時 (validate_scope) で非同期に失敗し、アプリは
        // 送信成功と誤認したまま peer に届かない (受信側はワイヤ層で検証済みのため、
        // ここは送信側の状態整合性のための検証)。
        // 検証は request_id 発行より前に置き、エラー時に欠番を作らない。なお本検証は
        // パラメータのスコープのみを対象とし、スコープ内の同一型の重複出現 (例: EXPIRES 2 件) は
        // 検出されず encode 層の重複検出で失敗する残存ギャップがある (SUBSCRIBE_OK 送信側
        // parameter scope 検証と同じ制約)。
        if parameters.validate_scope(PUBLISH_ALLOWED_PARAMS).is_err() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "PUBLISH parameter not allowed in this context",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
        // FILL 内側の Table 7 スコープと LOCATION_FILTER も送信前に検証し、
        // 不正内側パラメータの送出と状態登録を防ぐ (SUBSCRIBE / REQUEST_UPDATE の
        // 送信と同じ検証を PUBLISH にも適用する)。
        super::fill::validate_outgoing_fill_parameters(&parameters)?;
        // draft-ietf-moq-transport-23 §9.1.6 (MAX FILTER RANGES) / §3.3.2 (Range Filters):
        // PUBLISH の FILL_PARAMETERS 内側に置ける Range Filter も、同じ subscription の
        // 予算 ("all Range filter ... parameters for a given subscription or fetch") に
        // 含まれる。§9.1.6 は "The default value is 0, so if not specified, the peer MUST
        // NOT send any such filter parameters." と定めるため、SUBSCRIBE / REQUEST_UPDATE と
        // 同じく request_id 発行前に検証する。検証がないと peer が宣言していない
        // (既定 0) Range Filter を載せた PUBLISH を送出してしまい、相手に INVALID_FILTER の
        // 拒否 MUST を強いる。検証は request_id 発行より前に置き、エラー時に欠番を作らない。
        self.validate_outgoing_range_filters(&parameters)?;
        // draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter): GROUP_ORDER は
        // SUBSCRIBE / PUBLISH / SUBSCRIBE_TRACKS / FETCH に出現可能であり、値域は Ascending
        // (0x1) / Descending (0x2) のみ。値域外は API 呼び出し時に拒否する (検証がないと
        // request 登録・ SendRequest の push まで完了した後に I/O 層のエンコード時
        // (validate_param_encoding) で非同期に失敗する)。
        // 検証は request_id 発行より前に置き、エラー時に欠番を作らない。なお本検証は
        // Uint8 型の最初の 1 件のみを対象とし、型不一致 (VarInt)・複数出現の 2 番目以降は
        // すり抜けて encode 時に失敗する残存ギャップがある。
        if let Some(order) = parameters.group_order() {
            validate_group_order(order)?;
        }
        // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter):
        // 不正形式の LOCATION_FILTER は送信前に拒否し、不正値の送出と状態登録を防ぐ
        // (request_id 発行より前に置き、エラー時に欠番を作らない)。
        // `location_filter_update()` は `Result<LocationFilterUpdate, MessageError>` を
        // 返し、`MessageError` から `SessionError` への `From` 実装はないため
        // `?` では伝播できない。ここで束縛した filter は後段の状態構築に使い回す。
        // この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
        let filter = match parameters.location_filter_update() {
            Ok(LocationFilterUpdate::Set(filter)) => Some(filter),
            Ok(_) => None,
            Err(_) => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "invalid filter encoding in PUBLISH",
                )
                .into());
            }
        };
        // draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter): Track に Object を
        // publish 済みなら Publisher は LARGEST_OBJECT を必ず含めなければならない。
        // `publisher_track_largest` が返す Track 最大 (live な publisher 役 subscription 群の
        // 最大値と、Track 単位で保持した自側 publish 済み最大の大きい方) で補完する
        // (`update_largest_object_in_parameters` はアプリ指定値との max を取るため上書きしない)。
        // 補完は request_id の発行より前に置き、他のパラメータ検証と同じく
        // 「検証と補完が済んでから採番する」順序を保つ。
        if let Some(largest) = self.publisher_track_largest(&track_namespace, &track_name) {
            update_largest_object_in_parameters(&mut parameters, &largest);
        }
        // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 送信前に値域を検証し、
        // 不正値の送出と状態登録を防ぐ。PAUSED は Track Properties や接続検証より先に
        // 検証し、不正値がフィルタ評価まで進まないようにする。
        if let Some(value) = parameters.paused() {
            validate_paused(value)?;
        }
        let paused = extract_paused_state(&parameters);
        // Track Properties の事前検証: `Publish::encode_message_body` の
        // `track_properties.encode(buf)?` と同一の検証を request_id 発行と状態登録より前に
        // 通す。検証がないと、subscription が Pending のまま登録され、Pending は
        // `Subscription::cleanup_ready` が Terminated を要求するため `forget_subscription` で
        // 回収できず、同じ request_id で PUBLISH を再送できない孤児状態が残る。
        Self::validate_outgoing_track_properties(
            &track_properties,
            "invalid track properties in PUBLISH",
        )?;
        // SUBSCRIBE_TRACKS の接続検証 (prefix 一致、PUBLISH_SKIPPED 後、重複 PUBLISH) と
        // TRACK_PROPERTY_FILTER の評価を、request_id 発行と状態登録より前に行う。
        // 接続検証の違反は既存どおり SESSION_PROTOCOL_VIOLATION を返し、フィルタ不通過は
        // LocalFilterMismatch を返す。評価には INCLUDE_PROPERTIES=0 で Track Properties を
        // 空化する前のアプリ入力を使う。
        let track_property_filter_passes = match self.validate_outgoing_subscribe_tracks_publish(
            &parameters,
            &track_namespace,
            &track_name,
            &track_properties,
        ) {
            Ok(passes) => passes,
            Err(err) => {
                self.fail(err.clone());
                return Err(err.into());
            }
        };
        if !track_property_filter_passes {
            return Err(SendRequestError::LocalFilterMismatch);
        }
        let request_id = self.request_ids.local_generator.next_id();
        let publisher_object_delivery_timeout_ms = track_properties.object_delivery_timeout();
        let publisher_subgroup_delivery_timeout_ms = track_properties.subgroup_delivery_timeout();
        let expires = parameters
            .expires()
            .map(|expires_ms| DeadlineTimer::new(expires_ms, self.timing.last_tick_ms));
        // draft-ietf-moq-transport-23 §10.6 (DYNAMIC GROUPS) / §9.19.19 (NEW GROUP REQUEST
        // Parameter): 自側 Publisher が発行する DYNAMIC_GROUPS Property の値を対応状況として
        // 保持する。peer からの REQUEST_UPDATE に NEW_GROUP_REQUEST が含まれる場合の判断材料
        // になる。publisher 側は wire 上に提示する値そのものが判定材料であり、未判明にはならない。
        let dynamic_groups = DynamicGroupsSupport::from_local_properties(&track_properties);
        // 仕様: draft §10.4 (DEFAULT PUBLISHER PRIORITY) / §10.5 (DEFAULT PUBLISHER GROUP ORDER)
        let default_publisher_priority = track_properties.default_publisher_priority();
        let default_publisher_group_order = track_properties.default_publisher_group_order();
        // draft-ietf-moq-transport-23 §9.8 (PUBLISH) / §3.6.2 (Parameters on SUBSCRIBE_TRACKS):
        // PUBLISH の Parameters に現れる subscription パラメータは初期状態として保持する。
        // SUBSCRIBE_TRACKS_ID に対応する要求がある場合は、その要求の subscriber timeout と
        // Range Filters も初期値として引き継ぐ。PUBLISH に現れる値はそちらを優先する。
        // 相対フィルタは、この PUBLISH に載せる最終 LARGEST_OBJECT で解決する。
        let subscribe_tracks_parameters = parameters
            .subscribe_tracks_id()
            .and_then(|id| self.track_subscriptions.get(&id))
            .filter(|entry| entry.my_role == TrackRole::Publisher)
            .map(|entry| entry.parameters.clone());
        let (
            subscriber_object_delivery_timeout_ms,
            subscriber_subgroup_delivery_timeout_ms,
            range_filters,
        ) = initial_subscription_values(&parameters, subscribe_tracks_parameters.as_ref());
        let publish_largest = parameters
            .largest_object()
            .map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            });
        let (filter_start, filter_end) = resolve_location_filter(
            filter.as_ref(),
            publish_largest.as_ref(),
            LocationFilterContext::Subscription,
        );
        // draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter): GROUP_ORDER は
        // SUBSCRIBE / PUBLISH / SUBSCRIBE_TRACKS / FETCH に出現可能であり、PUBLISH にも
        // 直接含められる。初期状態として保持する。
        let subscription = Subscription {
            request_id,
            initiator: SubscriptionInitiator::Publisher,
            my_role: TrackRole::Publisher,
            track_namespace: track_namespace.clone(),
            track_name: track_name.clone(),
            track_alias: Some(track_alias),
            state: SubscriptionState::Pending,
            paused,
            largest_location: None,
            largest_received_location: None,
            delivery_timeouts: DeliveryTimeoutState {
                subscriber_object_ms: subscriber_object_delivery_timeout_ms,
                subscriber_subgroup_ms: subscriber_subgroup_delivery_timeout_ms,
                publisher_object_ms: publisher_object_delivery_timeout_ms,
                publisher_subgroup_ms: publisher_subgroup_delivery_timeout_ms,
                effective_object_ms: compute_effective_delivery_timeout_ms(
                    subscriber_object_delivery_timeout_ms,
                    publisher_object_delivery_timeout_ms,
                ),
                effective_subgroup_ms: compute_effective_delivery_timeout_ms(
                    subscriber_subgroup_delivery_timeout_ms,
                    publisher_subgroup_delivery_timeout_ms,
                ),
                subgroup_overrides: HashMap::new(),
            },
            expires,
            dynamic_groups,
            default_publisher_priority,
            default_publisher_group_order,
            // 自側が publisher であり、peer が送った Track Properties は存在しない。
            // 自側の既知 MOQT 値は個別フィールドに反映済みだが、LOC などのその他の自側発行値は
            // このフィールドに保持しない。
            peer_track_properties: TrackProperties::new(),
            stream_counts: StreamCountState {
                published_count: 0,
                incoming_subgroup_count: 0,
                open_incoming_subgroup_count: 0,
            },
            publish_done: None,
            pending_publish_done: None,
            local_publish_done_sent: false,
            filter,
            subscriber_priority: parameters.subscriber_priority(),
            group_order: parameters.group_order(),
            // draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter):
            // SUBSCRIBE_TRACKS 起因の PUBLISH を識別する Request ID を、受信側と対称に
            // 相関情報として保持する (要求の存在検証は行わない)
            subscribe_tracks_id: parameters.subscribe_tracks_id(),
            // PUBLISH に INCLUDE_PROPERTIES は出現しない
            // (draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter) の MAY appear
            // 列挙は SUBSCRIBE / TRACK_STATUS / FETCH / SUBSCRIBE_TRACKS であり、PUBLISH は含まない)
            include_properties: None,
            filter_start,
            filter_end,
            range_filters,
            ended_groups: BTreeMap::new(),
            end_of_track: None,
            pending_update_params: VecDeque::new(),
            pending_outgoing_update_filters: VecDeque::new(),
            pending_outgoing_update_fill_ids: VecDeque::new(),
        };
        self.register_subscription(request_id, subscription);
        self.request_streams
            .insert(request_id, RequestKind::Publish);
        self.start_control_message_deadline(request_id);
        insert_alias_holder(
            &mut self.aliases.my_publisher_aliases,
            track_alias,
            request_id,
        );
        // publisher 側は LARGEST_OBJECT を保存しない
        // (旧称 Joining Location の保持 MUST は draft-20 で廃止。
        // publisher の観測 Largest は `largest_received_location` で追跡する)。
        // `parameters` は Publish メッセージへ move するため、初回 fill の開設判定に使う
        // FILL_PARAMETERS の内側パラメータと LARGEST_OBJECT を先に取り出しておく
        // (`maybe_open_fill_stream` が見るのは内側パラメータだけである)。
        // LARGEST_OBJECT は上の補完後の値であり、subscriber が PUBLISH から知る Largest
        // Object そのものである (§3.4)。fill range はこの値でクランプする。
        let fill_parameters = parameters.fill_parameters().cloned();
        let fill_largest = parameters
            .largest_object()
            .map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            });
        // draft-ietf-moq-transport-23 §9.18 (PUBLISH_SKIPPED) / §9.5.2 (Updating Namespace
        // Subscriptions): SUBSCRIBE_TRACKS の結果として PUBLISH を送る場合、PUBLISH_SKIPPED を
        // 送った track への PUBLISH と、同じ track の重複 PUBLISH を拒否する。対応する
        // SUBSCRIBE_TRACKS が無い場合は §9.19.21 の契約をアプリの責務として受理する。
        if let Err(err) = self.record_outgoing_subscribe_tracks_publish(
            &parameters,
            &track_namespace,
            &track_name,
        ) {
            self.fail(err.clone());
            return Err(err.into());
        }
        // draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter): SUBSCRIBE_TRACKS
        // が INCLUDE_PROPERTIES=0 を指定した場合、resulting PUBLISH の Track Properties は
        // 存在するが空にする SHOULD。指定が無い場合はアプリが渡した値を使う。
        // draft-ietf-moq-msf-02 §12.1.1 の MSF_COMPRESSION は MUST include のため、
        // 空化しても MSF_COMPRESSION だけは残す。
        if let Some(request_id) = parameters.subscribe_tracks_id()
            && self
                .track_subscriptions
                .get(&request_id)
                .is_some_and(|entry| entry.parameters.include_properties() == Some(0))
        {
            track_properties =
                crate::session::compression::retain_msf_compression(&track_properties);
        }
        // draft-ietf-moq-msf-02 §12.1.1 (MSF_COMPRESSION Track Property): PUBLISH で
        // 送る MSF_COMPRESSION を記録し、同じ購読で Object Property との併用を検出する。
        // INCLUDE_PROPERTIES=0 で空化した後でも、wire に残る MSF_COMPRESSION を記録する。
        self.record_local_msf_compression(request_id, &track_properties);
        let msg = ControlMessage::Publish(Publish {
            request_id,
            track_namespace,
            track_name,
            track_alias,
            parameters,
            track_properties,
        });
        self.events.push_back(SessionEvent::SendRequest {
            request_id,
            message: msg,
        });
        // draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
        // FILL_PARAMETERS 付き PUBLISH を送る publisher は、unpaused (PAUSED=0) で fill range が
        // 空でない場合に初回 fill の fill fetch stream を開く。初回 fill の FETCH_HEADER には
        // subscription の Request ID を載せる (§3.4 (Fill Semantics)。PUBLISH 起因の初回 fill
        // では PUBLISH の Request ID と一致する)。PUBLISH の SendRequest を先に積み、初回 fill の
        // 開設指示を後ろに置くことで、I/O 層が PUBLISH を書いてから fill stream を開く順序を
        // 保つ (逆順にすると peer が PUBLISH を処理する前に fill の FETCH_HEADER を受け取る
        // 確率が上がる。先着した場合の扱いは `recv_fetch_header` の
        // `FetchHeaderAcceptance::RequestNotRegistered` が担う)。
        self.maybe_open_fill_stream(
            request_id,
            request_id,
            fill_parameters.as_ref(),
            fill_largest,
            paused,
        );
        Ok(request_id)
    }

    /// SUBSCRIBE_OK を応答送信する (自側が publisher、Subscribe を受信した側)
    ///
    /// draft §3.1 (Subscriptions): Pending (Subscriber) → Established に遷移する。
    /// `track_alias` は draft §3.1.3 (Track Alias) に従い自側 (publisher) が一意に採番する。
    ///
    /// draft §9.19.1 (Parameter Scope): SUBSCRIBE_OK で許可されるパラメータは
    /// EXPIRES / LARGEST_OBJECT のみ。スコープ外パラメータを含む SUBSCRIBE_OK は
    /// `SESSION_PROTOCOL_VIOLATION` で拒否され、subscription の状態・ track_alias ・
    /// パラメータは一切変更されない。
    ///
    /// 同様に、エンコード時に失敗する不正な `track_properties` (同一 prop_type の重複・
    /// 型不整合・値域違反・ IMMUTABLE_PROPERTIES 内側の不正) も `SESSION_PROTOCOL_VIOLATION`
    /// で拒否され、subscription の状態・ track_alias ・パラメータは一切変更されない。
    pub fn send_subscribe_ok(
        &mut self,
        request_id: u64,
        track_alias: u64,
        mut parameters: MessageParameters,
        track_properties: TrackProperties,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        let now_ms = self.timing.last_tick_ms;
        // draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) /
        // §3.1.4 (Largest Object):
        // "If the sending endpoint has published or received any Objects in the Track, it
        //  MUST include this parameter in the above messages it sends."
        // LARGEST_OBJECT は Track 単位の値であるため、`publisher_track_largest` が返す
        // Track 最大 (live な publisher 役 subscription 群の最大値と、Track 単位で保持した
        // 自側 publish 済み最大の大きい方) を使う。新規 subscription は観測値を持たないが、
        // 同じ Track の別 subscription で publish 済み、または過去に publish 済みなら値を載せる。
        // publisher_track_largest は self を不変借用するため、subscription の可変借用より前に求める。
        let track_largest = match self.subscriptions.get(&request_id) {
            Some(subscription) => self
                .publisher_track_largest(&subscription.track_namespace, &subscription.track_name),
            None => None,
        };
        let subscription = self.subscriptions.get_mut(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for send_subscribe_ok",
            )
        })?;
        if subscription.my_role != TrackRole::Publisher || !subscription.is_pending_subscriber() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "send_subscribe_ok requires publisher role in Pending(Subscriber) state",
            ));
        }
        // draft §9.19.1 (Parameter Scope): SUBSCRIBE_OK で許可されるパラメータは
        // EXPIRES / LARGEST_OBJECT のみ (draft-ietf-moq-transport-23 §9.19.16 (EXPIRES Parameter) /
        // §9.19.17 (LARGEST OBJECT Parameter) の MAY appear 列挙)。
        // スコープ外パラメータを含む SUBSCRIBE_OK では状態を一切変更せずエラーを返す。
        // 受信側はワイヤ層 (`SubscribeOk::decode_message_body` の validate_scope) で検証済みのため、
        // ここは送信側の状態整合性のための検証。検証が状態遷移後に走ると、subscription が
        // `Established` に遷移済みのまま後段のエンコード失敗で peer に SUBSCRIBE_OK が送られない
        // 孤児状態が残る (エンコードは sans-I/O のため I/O 層で行われる)。
        // 検証は LARGEST_OBJECT 注入処理 (`update_largest_object_in_parameters`) より前に置き、
        // 注入ロジックを失わない (注入は検証通過後のパラメータに対して行われる)。
        // なお本検証はパラメータのスコープのみを対象とし、スコープ外でないがエンコード時に
        // 失敗する入力のうち `track_properties` は後述の事前検証で弾かれ、同一パラメータの
        // 重複はエンコード時検証のまま残る (同型の孤児化経路)。
        if parameters
            .validate_scope(SUBSCRIBE_OK_ALLOWED_PARAMS)
            .is_err()
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "SUBSCRIBE_OK parameter not allowed in this context",
            ));
        }
        // track_properties の事前検証: `SubscribeOk::encode_message_body` の
        // `track_properties.encode(buf)?` と同一の検証 (同一 prop_type の重複・型整合性・
        // 値域・ IMMUTABLE_PROPERTIES 内側の KVP 列検証) を状態遷移・ track_alias 代入・
        // パラメータ適用より前に通す。検証がないと、それらの適用後に I/O 層のエンコードで
        // 失敗し、subscription が Established に遷移済みのまま peer に SUBSCRIBE_OK が
        // 送られない孤児状態が残る (エンコードは sans-I/O のため I/O 層で行われる)。
        Self::validate_outgoing_track_properties(
            &track_properties,
            "invalid track properties in SUBSCRIBE_OK",
        )?;
        // draft §3.1.3 (Track Alias): 異なる Track への alias 再利用のみ拒否する。
        // 同一 Track の別 subscription が同じ alias を使うのは §3.1 が許可している。
        let (ns_for_alias, name_for_alias) = (
            subscription.track_namespace.clone(),
            subscription.track_name.clone(),
        );
        if alias_used_by_different_track(
            &self.aliases.my_publisher_aliases,
            &self.subscriptions,
            track_alias,
            &ns_for_alias,
            &name_for_alias,
            Some(request_id),
            false,
        ) {
            return Err(SessionError::new(
                SESSION_DUPLICATE_TRACK_ALIAS,
                "local publisher reused track alias in subscribe_ok for a different track",
            ));
        }
        let subscription = self
            .subscriptions
            .get_mut(&request_id)
            .expect("subscription presence already checked above");
        subscription.track_alias = Some(track_alias);
        subscription.state = SubscriptionState::Established;
        // draft-ietf-moq-transport-23 §10.6 (DYNAMIC GROUPS) / §9.19.19 (NEW GROUP REQUEST
        // Parameter): SUBSCRIBE_OK で発行する DYNAMIC_GROUPS を対応状況として記録する。
        // この時点の値は空化前の発行値であり、INCLUDE_PROPERTIES=0 で wire 上を空にしても
        // ローカルの対応情報は失われない。
        subscription.dynamic_groups =
            DynamicGroupsSupport::from_local_properties(&track_properties);
        // 仕様: draft §10.4 (DEFAULT PUBLISHER PRIORITY) / §10.5 (DEFAULT PUBLISHER GROUP ORDER)
        subscription.default_publisher_priority = track_properties.default_publisher_priority();
        subscription.default_publisher_group_order =
            track_properties.default_publisher_group_order();
        set_subscription_publisher_object_delivery_timeout(
            subscription,
            track_properties.object_delivery_timeout(),
        );
        set_subscription_publisher_subgroup_delivery_timeout(
            subscription,
            track_properties.subgroup_delivery_timeout(),
        );
        set_subscription_expires(subscription, parameters.expires(), now_ms);
        if let Some(ref loc) = track_largest {
            update_largest_object_in_parameters(&mut parameters, loc);
        }
        // draft §3.3.1 (Location Filters): SUBSCRIBE の初期フィルタは、応答に載せる
        // 最終 LARGEST_OBJECT (アプリ指定値と Track 最大の max、省略時はなし) で確定する。
        let ok_largest = parameters
            .largest_object()
            .map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            });
        let (filter_start, filter_end) = resolve_location_filter(
            subscription.filter.as_ref(),
            ok_largest.as_ref(),
            LocationFilterContext::Subscription,
        );
        subscription.filter_start = filter_start;
        subscription.filter_end = filter_end;
        insert_alias_holder(
            &mut self.aliases.my_publisher_aliases,
            track_alias,
            request_id,
        );
        // draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
        // peer が SUBSCRIBE で INCLUDE_PROPERTIES=0 を指定したとき、SUBSCRIBE_OK の
        // Track Properties は存在するが空にする (SHOULD)。状態への反映
        // (dynamic_groups 等) には元の発行値を使い、wire 上の値だけ空化する。
        // ただし draft-ietf-moq-msf-02 §12.1.1 は MSF_COMPRESSION を MUST include と
        // するため、空化しても MSF_COMPRESSION だけは残す。
        let track_properties = if subscription.include_properties == Some(0) {
            crate::session::compression::retain_msf_compression(&track_properties)
        } else {
            track_properties
        };
        self.record_local_msf_compression(request_id, &track_properties);
        let msg = ControlMessage::SubscribeOk(SubscribeOk {
            track_alias,
            parameters,
            track_properties,
        });
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            fin: false,
        });
        // SUBSCRIBE_OK の送信後に fill fetch stream を開く。OK より先に
        // OpenFillFetchStream を積むと、自側が pre-OK の fill 到着を作ってしまう。
        if self.pending_fill_parameters.contains_key(&request_id) {
            self.pending_fill_open = Some(PendingFillOpenRequest {
                fill_request_id: request_id,
                subscription_request_id: request_id,
                largest: ok_largest,
            });
            self.flush_pending_fill_open();
        }
        Ok(())
    }

    /// REQUEST_UPDATE を送信する
    ///
    /// draft §9.5 (REQUEST_UPDATE): request の sender は同じ bidi request stream に
    /// REQUEST_UPDATE を書ける。Session は `request_id` の種別ごとに送信可否を
    /// 検証する。subscription のみ、PAUSED parameter が含まれていれば
    /// `paused` を楽観的に更新する。
    ///
    /// draft-ietf-moq-transport-23 §9.19.19 (NEW GROUP REQUEST Parameter):
    /// Track Properties を受け取っていない間 ([`DynamicGroupsSupport::Unknown`]) と
    /// `DYNAMIC_GROUPS=1` が判明している間 ([`DynamicGroupsSupport::Supported`]) は
    /// `NEW_GROUP_REQUEST` を送れる。`DYNAMIC_GROUPS` が `1` でないと判明している
    /// ([`DynamicGroupsSupport::Unsupported`]) subscription に含めると
    /// `SESSION_PROTOCOL_VIOLATION` を返す (`SUBSCRIBE` での foreknowledge 無しの送信は
    /// 許可されるため対象外)。
    ///
    /// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): クレジットは送信が
    /// 確定したときのみ消費される (検証失敗で送信されない場合は消費されない。
    /// "A REQUEST_UPDATE is considered outstanding from when it is sent until the sender
    /// receives the corresponding REQUEST_OK or REQUEST_ERROR response.")。
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure): peer の FIN を
    /// 受信済みの request への送信は `SESSION_PROTOCOL_VIOLATION` を返す。FIN は「その方向に
    /// もうメッセージを送らない」表明であり応答が届かないため、応答待ちのまま
    /// `CONTROL_MESSAGE_TIMEOUT` でセッションを閉じることを防ぐ送信側ローカルの拒否である
    /// (セッションは閉じない)。
    pub fn send_request_update(
        &mut self,
        request_id: u64,
        parameters: MessageParameters,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // draft-ietf-moq-transport-23 §3.3.2 (Range Filters): peer の MAX_FILTER_RANGES 超過は送信不可
        self.validate_outgoing_range_filters(&parameters)?;

        // draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): peer の SETUP で宣言された
        // MAX_REQUEST_UPDATES を超える outstanding REQUEST_UPDATE の送信を禁止する。
        // デフォルト値 0 は無制限を意味する。
        // 上限チェックは楽観的に state を更新する検証 (`send_update_for_*` 内、
        // 例: subscription の `paused`) の前に残す: 検証の後方に移動すると
        // `TOO_MANY_REQUEST_UPDATES` の Err なのに state が更新済みになる不整合が生じる。
        // 帰結として、outstanding 満杯時は `TOO_MANY_REQUEST_UPDATES` が
        // `send_update_for_*` 内の `SESSION_PROTOCOL_VIOLATION` より優先される
        // (満杯 + 状態違反なら上限違反が返る。なお `require_established` と
        // `validate_outgoing_range_filters` は上限チェックより前にあり優先され、
        // `locate_request` による未知 request id の検出とパラメータ scope 検証は
        // 上限チェックより後方にあるため満杯時は到達しない)。
        // クレジット加算 (エントリ生成) は送信が確定する全検証の後に移動し、
        // 送信されなかった REQUEST_UPDATE がクレジットを消費しないようにする
        // (draft §9.1.7: "A REQUEST_UPDATE is considered outstanding from when it is sent
        // until the sender receives the corresponding REQUEST_OK or REQUEST_ERROR response.")。
        // 上限チェックはエントリを生成せずに読む。
        let peer_max = self
            .setup
            .peer
            .as_ref()
            .and_then(|s| s.options.max_request_updates())
            .unwrap_or(0);
        if peer_max > 0 {
            let count = self
                .outgoing_request_updates
                .get(&request_id)
                .copied()
                .unwrap_or(0);
            if count >= peer_max {
                return Err(SessionError::new(
                    crate::error::SESSION_TOO_MANY_REQUEST_UPDATES,
                    "outgoing REQUEST_UPDATE exceeds peer MAX_REQUEST_UPDATES",
                ));
            }
        }

        // draft §9.19.1 (Parameter Scope): context 別の許可パラメータ集合で
        // 検証する。
        let table = self.locate_request(request_id);
        let context_allowed = match table {
            Some(RequestTable::Subscription) => Some((
                SUBSCRIPTION_UPDATE_ALLOWED_PARAMS,
                "REQUEST_UPDATE (subscription) parameter not allowed in this context",
            )),
            Some(RequestTable::Fetch) => Some((
                FETCH_UPDATE_ALLOWED_PARAMS,
                "REQUEST_UPDATE (fetch) parameter not allowed in this context",
            )),
            Some(RequestTable::NamespaceSubscription) => Some((
                SUBSCRIBE_NAMESPACE_UPDATE_ALLOWED_PARAMS,
                "REQUEST_UPDATE (subscribe_namespace) parameter not allowed in this context",
            )),
            Some(RequestTable::TrackSubscription) => Some((
                SUBSCRIBE_TRACKS_UPDATE_ALLOWED_PARAMS,
                "REQUEST_UPDATE (subscribe_tracks) parameter not allowed in this context",
            )),
            Some(RequestTable::PublishNamespace) => Some((
                PUBLISH_NAMESPACE_UPDATE_ALLOWED_PARAMS,
                "REQUEST_UPDATE (publish_namespace) parameter not allowed in this context",
            )),
            Some(RequestTable::TrackStatus) | None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "request_update not allowed for this request id",
                ));
            }
        };
        if let Some((allowed, message)) = context_allowed
            && parameters.validate_scope(allowed).is_err()
        {
            return Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, message));
        }

        match table {
            Some(RequestTable::Subscription) => {
                self.send_update_for_subscription(request_id, &parameters)?
            }
            Some(RequestTable::Fetch) => self.send_update_for_fetch(request_id, &parameters)?,
            Some(RequestTable::NamespaceSubscription) => {
                self.send_update_for_namespace_subscription(request_id, &parameters)?
            }
            Some(RequestTable::TrackSubscription) => {
                self.send_update_for_track_subscription(request_id, &parameters)?
            }
            Some(RequestTable::PublishNamespace) => {
                self.send_update_for_publish_namespace(request_id, &parameters)?
            }
            Some(RequestTable::TrackStatus) | None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "request_update not allowed for this request id",
                ));
            }
        }
        // 全検証が通ったため送信が確定する。ここでクレジットを消費する
        // (検証失敗時は消費しない。クレジットの回復は REQUEST_OK / REQUEST_ERROR 応答受信時のみ)。
        if peer_max > 0 {
            *self.outgoing_request_updates.entry(request_id).or_insert(0) += 1;
        }
        self.start_control_message_deadline(request_id);
        // draft-ietf-moq-transport-23 §6.4.2.1 (Request ID): REQUEST_UPDATE は
        // SUBSCRIBE / PUBLISH とは別に新しい Request ID を消費する。購読の
        // Request ID を再利用すると重複 Request ID となり、draft の MUST に反する。
        // 対象 request は「同じ bidi stream 上で送る」ことで識別されるため、
        // `SendOnStream` の `request_id` (= 送信先 stream の識別子) は購読の
        // Request ID のままにする。採番は全検証の後に行い、送信されなかった
        // REQUEST_UPDATE が peer 側の Request ID の欠番を作らないようにする。
        let update_request_id = self.request_ids.local_generator.next_id();
        // subscriber の REQUEST_UPDATE は、REQUEST_UPDATE_OK を送信順に対応付けて fill 文脈を
        // 確定するため、送信順の fill Request ID キューにも 1 件積む。通常の更新も `None` を
        // 積み、送信した REQUEST_UPDATE と 1 対 1 にする。
        if let Some(subscription) = self.subscriptions.get_mut(&request_id)
            && subscription.my_role == TrackRole::Subscriber
        {
            subscription
                .pending_outgoing_update_fill_ids
                .push_back(parameters.fill_parameters().map(|_| update_request_id));
        }
        // draft-ietf-moq-transport-23 §3.4 (Fill Semantics): REQUEST_UPDATE 起因の
        // fill fetch stream は REQUEST_UPDATE 自身の Request ID を FETCH_HEADER に載せる。
        // 受信した fill fetch stream を購読へ帰属させるため対応を登録する。
        // fill fetch stream を開きうるのは FILL_PARAMETERS を持つ REQUEST_UPDATE だけ。
        if let Some(fill) = parameters.fill_parameters() {
            self.register_fill_request_subscription(update_request_id, request_id);
            self.pending_fill_parameters
                .insert(update_request_id, fill.clone());
            if let Some(subscription) = self.subscriptions.get(&request_id)
                && subscription.my_role == TrackRole::Subscriber
            {
                self.pending_fill_range_filters
                    .insert(update_request_id, subscription.range_filters.clone());
            }
        }
        let msg = ControlMessage::RequestUpdate(RequestUpdate {
            request_id: update_request_id,
            parameters,
        });
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            fin: false,
        });
        Ok(())
    }

    pub(crate) fn send_update_for_subscription(
        &mut self,
        request_id: u64,
        parameters: &MessageParameters,
    ) -> Result<(), SessionError> {
        let subscription = self
            .subscriptions
            .get_mut(&request_id)
            .expect("locate_request guarantees key presence");
        // draft §9.5 (REQUEST_UPDATE): REQUEST_UPDATE の送信は
        //   (a) 元 request の sender (= initiator) が送る (primary rule)
        //   (b) PUBLISH で確立された subscription に対して subscriber も送れる
        //       (exception: "A subscriber can also send REQUEST_UPDATE to
        //        modify parameters of a subscription established with PUBLISH.")
        // 2 ケースを合わせると「initiator 自身」または「自側が Subscriber」であれば OK。
        // 反対側 (SUBSCRIBE 経由の Publisher responder) は送信禁止。
        if !(subscription.is_initiator_self() || subscription.my_role == TrackRole::Subscriber) {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "request_update cannot be sent by publisher responder of a SUBSCRIBE",
            ));
        }
        // draft §3.1 (Subscriptions) / state diagram:
        // REQUEST_UPDATE は Established の self loop として定義されており、
        // Pending* / Terminated からの遷移は state machine に存在しない。
        if subscription.state != SubscriptionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "request_update requires Established subscription",
            ));
        }
        // draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure): peer の FIN は
        // 「その方向にもうメッセージを送らない」表明であり、同節は REQUEST_UPDATE に応答する
        // 必要が無い場合の FIN を想定している。peer FIN を受信済みの request へ送ると応答が
        // 届かず、CONTROL_MESSAGE_TIMEOUT でセッションを閉じることになるため送信を拒否する。
        if self.peer_fin_received.contains(&request_id) {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "request_update cannot be sent after peer FIN",
            ));
        }
        // 値の検証をパラメータの適用より前に実行する。検証エラー時は `Err` のみを返し、
        // 適用済みパラメータを残留させない (ローカルと peer の subscription パラメータの
        // 乖離を防ぐ)。検証の順序 (PAUSED → filter) と適用順序は旧実装から変えない。
        // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 1 は paused、
        // 0 は unpaused、省略は現在値の維持である。
        let new_paused = parameters.paused().map(validate_paused).transpose()?;
        // `location_filter_update()` は `Result<LocationFilterUpdate, MessageError>` を
        // 返し、`MessageError` から `SessionError` への `From` 実装はないため
        // `?` では伝播できない。エラーメッセージ・エラーコードは既存挙動から変えない
        let filter_update = match parameters.location_filter_update() {
            Ok(update) => update,
            Err(_) => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "invalid subscription filter encoding in REQUEST_UPDATE",
                ));
            }
        };
        // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
        // FILL 内側の Table 7 スコープと LOCATION_FILTER も送信前に検証し、
        // 不正値の送出を防ぐ (楽観的状態更新より前に置き、エラー時に更新済み状態を残さない)
        super::fill::validate_outgoing_fill_parameters(parameters)?;
        // draft-ietf-moq-transport-23 §9.19.19 (NEW GROUP REQUEST Parameter):
        // "A subscriber MUST NOT send this parameter in REQUEST_UPDATE if it has received
        // the Track's Properties and they did not include the DYNAMIC_GROUPS Property with
        // value 1." Track Properties をまだ受け取っていない間は Must Not の条件を満たさない
        // ため、既知の非対応と判明した後だけ拒否する。SUBSCRIBE での foreknowledge 無しの
        // 送信は許可されるため REQUEST_UPDATE のみを対象とする。
        // 楽観的状態更新より前に置き、拒否時は併載パラメータをローカルに適用しない。
        if parameters.new_group_request().is_some()
            && !subscription.dynamic_groups.allows_new_group_request()
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "NEW_GROUP_REQUEST in REQUEST_UPDATE for a track known not to support dynamic groups",
            ));
        }
        // subscriber の LOCATION_FILTER 更新の直列化条件は、他の状態を変更する前に
        // 検証する。未応答のフィルタ更新がある間は次の REQUEST_UPDATE を送れず、
        // 未応答の REQUEST_UPDATE がある間は LOCATION_FILTER を含む更新を送れない。
        if subscription.my_role == TrackRole::Subscriber {
            let has_pending = !subscription.pending_outgoing_update_filters.is_empty();
            let filter_in_flight = subscription
                .pending_outgoing_update_filters
                .iter()
                .any(|update| !matches!(update, LocationFilterUpdate::Unchanged));
            match filter_update {
                LocationFilterUpdate::Unchanged => {
                    if filter_in_flight {
                        return Err(SessionError::new(
                            SESSION_PROTOCOL_VIOLATION,
                            "request_update cannot be sent while a LOCATION_FILTER update is outstanding",
                        ));
                    }
                }
                _ => {
                    if has_pending {
                        return Err(SessionError::new(
                            SESSION_PROTOCOL_VIOLATION,
                            "request_update with LOCATION_FILTER requires no outstanding REQUEST_UPDATE",
                        ));
                    }
                }
            }
        }
        update_subscription_subscriber_delivery_timeouts_if_present(subscription, parameters);
        if let Some(new_paused) = new_paused {
            subscription.paused = new_paused;
        }
        // draft-ietf-moq-transport-23 §3.3.2 (Range Filters): subscriber が送る
        // REQUEST_UPDATE の Range Filters は、送信前に検証済みの値をローカル購読へ反映する。
        // Length 0 は対象型の削除、非ゼロは置換であり、publisher 側の適用と同じ規則を使う。
        // 送信に失敗した場合はこの関数に到達しないため、ローカル状態は変更されない。
        if subscription.my_role == TrackRole::Subscriber {
            apply_range_filter_update(&mut subscription.range_filters, parameters);
        }
        // draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter):
        // subscriber が送る REQUEST_UPDATE のフィルタは、REQUEST_UPDATE_OK の
        // LARGEST_OBJECT で確定するまでローカル状態へ反映しない。publisher が送る
        // REQUEST_UPDATE は publisher 視点の Largest Object を要求メッセージで伝えられない
        // ため、従来どおり送信時に解決する。
        if subscription.my_role == TrackRole::Subscriber {
            subscription
                .pending_outgoing_update_filters
                .push_back(filter_update);
        } else {
            match filter_update {
                LocationFilterUpdate::Unchanged => {}
                LocationFilterUpdate::Removed => {
                    subscription.filter = None;
                    subscription.filter_start = None;
                    subscription.filter_end = None;
                }
                LocationFilterUpdate::Set(filter) => {
                    subscription.filter = Some(filter);
                    let largest = subscription.largest_received_location;
                    let (start, end) = resolve_location_filter(
                        subscription.filter.as_ref(),
                        largest.as_ref(),
                        LocationFilterContext::Subscription,
                    );
                    subscription.filter_start = start;
                    subscription.filter_end = end;
                }
            }
        }
        // draft-ietf-moq-transport-23 §9.19.7 (SUBSCRIBER PRIORITY Parameter): REQUEST_UPDATE に SUBSCRIBER_PRIORITY が含まれる場合は更新
        if let Some(priority) = parameters.subscriber_priority() {
            subscription.subscriber_priority = Some(priority);
        }
        // draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter): GROUP_ORDER は確定後変更不可 (draft-ietf-moq-transport-23 §5.1.1 (Definitions)) のため更新しない
        Ok(())
    }

    /// PUBLISH_STATE_NOTIFY を送信する (自側が publisher)
    ///
    /// draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY):
    /// subscriber 発 REQUEST_UPDATE 以外の理由で subscription 状態が変わったことを
    /// 通知する一方向メッセージ。応答を要求せず、MAX_REQUEST_UPDATES の
    /// クレジットも消費しない。LARGEST_OBJECT は観測済みなら必須
    /// (未公開なら省略可) のため、観測値がある場合は送出パラメータに自動で補う
    /// (補完値は wire のみで `largest_location` には保存しない)。
    /// PAUSED / LOCATION_FILTER は自側の subscription 状態にも反映する。
    ///
    /// 未応答の REQUEST_UPDATE と競合する PAUSED / filter 変更はアプリ側で
    /// 直列化すること。応答待ち UPDATE の累積パラメータは REQUEST_OK 応答時に
    /// 適用されるため、NOTIFY 送信後に OK を返すと両端の状態が乖離しうる。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn send_publish_state_notify(
        &mut self,
        request_id: u64,
        mut parameters: MessageParameters,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        let subscription = self.subscriptions.get(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for publish_state_notify",
            )
        })?;
        // draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter):
        // LARGEST_OBJECT は Track 単位の値であるため、`publisher_track_largest` が返す
        // Track 最大 (live な publisher 役 subscription 群の最大値と、Track 単位で保持した
        // 自側 publish 済み最大の大きい方) を使う。
        // self の可変借用より前に求める (不変借用が必要なため)。
        let track_largest =
            self.publisher_track_largest(&subscription.track_namespace, &subscription.track_name);
        if subscription.my_role != TrackRole::Publisher {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publish_state_notify can only be sent by publisher",
            ));
        }
        // draft §3.1 (Subscriptions): REQUEST_UPDATE と同様、確立済みの
        // subscription に対する状態通知のみ送れる。
        if subscription.state != SubscriptionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publish_state_notify requires Established subscription",
            ));
        }
        // 値の検証をパラメータの適用より前に実行する。検証エラー時は `Err` のみを返し、
        // 適用済みパラメータを残留させない (REQUEST_UPDATE 送信経路と同じ設計判断)。
        // draft §9.19.1 (Parameter Scope): スコープ外パラメータを含む PUBLISH_STATE_NOTIFY では
        // 状態を一切変更せずエラーを返す。受信側はワイヤ層で検証済みのため、
        // ここは送信側の状態整合性のための検証。なお本検証はパラメータのスコープのみを
        // 対象とし、スコープ内の同一型の重複出現・型不一致は検出されず encode 層で
        // 失敗する残存ギャップがある (SUBSCRIBE 送信側の検証と同じ制約)。
        if parameters
            .validate_scope(PUBLISH_STATE_NOTIFY_ALLOWED_PARAMS)
            .is_err()
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "PUBLISH_STATE_NOTIFY parameter not allowed in this context",
            ));
        }
        // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 1 は paused、
        // 0 は unpaused、省略は現在値の維持である。
        let new_paused = parameters.paused().map(validate_paused).transpose()?;
        // `location_filter_update()` は `Result<LocationFilterUpdate, MessageError>` を
        // 返し、`MessageError` から `SessionError` への `From` 実装はないため
        // `?` では伝播できない。
        let filter_update = match parameters.location_filter_update() {
            Ok(update) => update,
            Err(_) => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "invalid filter encoding in PUBLISH_STATE_NOTIFY",
                ));
            }
        };
        // draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY) /
        // §9.19.17 (LARGEST OBJECT Parameter): LARGEST_OBJECT は観測済みなら必須の
        // ため、観測値がある場合は送出パラメータに補う (未公開なら省略可のまま残す)。
        // フィルタ解決には、この補完とアプリ指定値の max を含む最終値を使う。
        if let Some(ref loc) = track_largest {
            update_largest_object_in_parameters(&mut parameters, loc);
        }
        let notify_largest = parameters
            .largest_object()
            .map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            });
        let subscription = self
            .subscriptions
            .get_mut(&request_id)
            .expect("subscription presence already checked above");
        if let Some(new_paused) = new_paused {
            subscription.paused = new_paused;
        }
        // draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter):
        // LOCATION_FILTER が含まれる場合は更新し、Type 0x00 (None) なら削除する。
        // 省略時は値 unchanged であり、既存の解決値も変更しない。
        match filter_update {
            LocationFilterUpdate::Unchanged => {}
            LocationFilterUpdate::Removed => {
                subscription.filter = None;
                subscription.filter_start = None;
                subscription.filter_end = None;
            }
            LocationFilterUpdate::Set(filter) => {
                subscription.filter = Some(filter);
                let (start, end) = resolve_location_filter(
                    subscription.filter.as_ref(),
                    notify_largest.as_ref(),
                    LocationFilterContext::Subscription,
                );
                subscription.filter_start = start;
                subscription.filter_end = end;
            }
        }
        let msg = ControlMessage::PublishStateNotify(PublishStateNotify { parameters });
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            fin: false,
        });
        Ok(())
    }

    /// PUBLISH_DONE を送信する (publisher 側のみ)
    ///
    /// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): subscription 終了を通知する最後のメッセージ。
    /// subscription state を Terminated に遷移させる。
    ///
    /// # Errors
    ///
    /// publisher 役でない、Publish Side の状態が Pending(Publisher) / Established でない、
    /// 未終端の outgoing data stream がある場合は `SESSION_PROTOCOL_VIOLATION` を返す。
    /// `stream_count` は `published_count == 0` のとき `0` のみ、`published_count > 0` のとき
    /// 追跡値との一致または `PUBLISH_DONE_STREAM_COUNT_UNKNOWN` のみを許可し、
    /// それ以外は `SESSION_PROTOCOL_VIOLATION` を返す。
    /// `status_code` にローカル専用コード (`SESSION_LOCAL_FILTER_MISMATCH` /
    /// `SESSION_LOCAL_DATAGRAM_TIMEOUT`) を渡した場合は `PUBLISH_DONE_INTERNAL_ERROR` に置換する。
    pub fn send_publish_done(
        &mut self,
        request_id: u64,
        status_code: u64,
        stream_count: u64,
        reason: ReasonPhrase,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // ローカル専用コードが wire に流出しないよう、PUBLISH_DONE レジストリの
        // INTERNAL_ERROR に置換する
        let status_code = if is_local_error_code(status_code) {
            PUBLISH_DONE_INTERNAL_ERROR
        } else {
            status_code
        };
        let subscription = self.subscriptions.get(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for send_publish_done",
            )
        })?;
        if subscription.my_role != TrackRole::Publisher {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publish_done can only be sent by publisher",
            ));
        }
        // draft §3.1 (Subscriptions): "The publisher terminates a subscription in
        // the Pending (Publisher) or Established states by sending PUBLISH_DONE".
        // 自側 SUBSCRIBE responder の Pending(Subscriber) / Terminated からは送信不可。
        if !(subscription.is_pending_publisher()
            || subscription.state == SubscriptionState::Established)
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publish_done requires Pending(Publisher) or Established state",
            ));
        }
        let published_stream_count = subscription.stream_counts.published_count;
        if self.has_open_outgoing_data_streams_for_request(request_id) {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publish_done requires all outgoing streams closed",
            ));
        }
        // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
        // - stream を 1 本も開かなかった場合 (published_stream_count == 0) は MUST 0
        // - published_stream_count > 0 のときは Session が tracking した exact 値との一致、
        //   または正確な数を表明できない場合の escape として
        //   `PUBLISH_DONE_STREAM_COUNT_UNKNOWN` (2^64 - 1) を許可する
        let stream_count_accepted = if published_stream_count == 0 {
            stream_count == 0
        } else {
            stream_count == published_stream_count
                || stream_count == PUBLISH_DONE_STREAM_COUNT_UNKNOWN
        };
        if !stream_count_accepted {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publish_done stream_count does not match tracked data streams",
            ));
        }
        let (subscribe_tracks_id, track_namespace, track_name) = {
            let subscription = self.subscriptions.get(&request_id).expect(
                "subscription must exist while transitioning to Terminated by PUBLISH_DONE",
            );
            (
                subscription.subscribe_tracks_id,
                subscription.track_namespace.clone(),
                subscription.track_name.clone(),
            )
        };
        let subscription = self
            .subscriptions
            .get_mut(&request_id)
            .expect("subscription must exist while transitioning to Terminated by PUBLISH_DONE");
        subscription.state = SubscriptionState::Terminated;
        subscription.local_publish_done_sent = true;
        // publisher の最終メッセージ (PUBLISH_DONE) で subscription が終端するため、
        // 未応答の REQUEST_UPDATE と MAX_REQUEST_UPDATES のクレジットを解放する。
        // 応答を返す経路が残らないため、保持し続ける理由がない。
        self.release_request_update_state(request_id);
        // draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
        // subscription の終了時は open 中の fill fetch stream を reset する (MUST)。
        // PUBLISH_DONE の MUST NOT (全 stream 終端まで送信禁止) と両立するため、
        // 呼び出し側は本関数より前に fill stream を終端していること。
        // そのため本呼び出しは通常 no-op の防御であり、到達時は終端通知漏れの残骸掃除になる。
        self.reset_open_fill_streams(request_id);
        // PUBLISH_DONE は subscription の最終メッセージ (FIN) のため、request stream GOAWAY の
        // reset deadline は不要になる
        self.clear_request_stream_goaway_deadline(request_id);
        // SUBSCRIBE_TRACKS の結果として送った PUBLISH を終端したら、同じ Full Track Name の
        // 新しい PUBLISH を送れるように送信済みの記録を外す
        if let Some(id) = subscribe_tracks_id
            && let Some(entry) = self.track_subscriptions.get_mut(&id)
        {
            entry
                .sent_published
                .remove(track_namespace.fields(), &track_name);
        }
        let msg = ControlMessage::PublishDone(PublishDone {
            status_code,
            stream_count,
            reason,
        });
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            // PUBLISH_DONE は subscription の最終メッセージのため送信後に FIN する (§9.9)
            fin: true,
        });
        self.mark_send_direction_closed_with_fin(request_id);
        Ok(())
    }
}
