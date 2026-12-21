//! data stream / datagram の送受信 state
//!
//! draft-ietf-moq-transport-23 §6.3 (Session initialization) / §6.4.1 (Unidirectional Streams) /
//! §11 (Data Streams and Datagrams) に基づき、
//! Session が raw byte parse を持たずに data plane の protocol state を扱うための
//! sans I/O API を提供する。

use crate::error::{
    MessageError, PUBLISH_DONE_UPDATE_FAILED, SESSION_INVALID_STREAM_HEADER,
    SESSION_MALFORMED_OBJECT, SESSION_PROTOCOL_VIOLATION, SESSION_ROLE_VIOLATION,
    SESSION_TRUNCATED_OBJECT, SESSION_UNEXPECTED_MESSAGE, STREAM_CANCELLED,
    STREAM_DELIVERY_TIMEOUT, STREAM_INTERNAL_ERROR, STREAM_MALFORMED_TRACK, is_local_error_code,
};
use crate::message::{
    ControlMessage, PublishDone, ReasonPhrase, common::Location, common::TrackNamespace,
};
use crate::object_properties::{DeliveryMode, ObjectFieldTracker, ObjectProperties};
use crate::session::types::SubscriptionRangeFilters;
use crate::stream::{
    DataStreamType, OBJECT_STATUS_END_OF_GROUP, OBJECT_STATUS_END_OF_TRACK, OBJECT_STATUS_NORMAL,
    PADDING_DATAGRAM_TYPE, classify_data_stream_type,
    datagram::{ObjectDatagram, validate_datagram_properties_blob, validate_object_datagram_type},
    decoder::{DecodedFetchEntry, DecodedSubgroupObject},
    fetch::FetchHeader,
    subgroup::{SubgroupHeader, SubgroupIdMode},
};
use crate::varint;
use alloc::vec::Vec;
use hashbrown::HashMap;

use super::core::{
    MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION, PUBLISH_DONE_STREAM_COUNT_UNKNOWN, Session,
};
use super::subscription::validation::{
    ObjectFilterInput, header_passes_filters, object_passes_filters,
};
use super::track_history::{
    FetchGapContext, MissingRange, PendingFetchTail, empty_stream_gap, end_marker_location,
    end_of_range_region, first_end_of_range_missing, gap_between_entries, leading_gap,
    trailing_gap,
};
use super::types::{
    DEFAULT_PUBLISHER_GROUP_ORDER_ASCENDING, DataStreamId, DataStreamResetReason,
    DatagramAcceptance, FetchHeaderAcceptance, FetchState, PUBLISHER_PRIORITY_DEFAULT,
    RecvDataStreamError, RequestKind, RequestStreamEnd, ResetTracking, SendRequestError,
    SessionError, SessionEvent, SessionState, Subscription, SubscriptionState, TerminationReason,
    TrackDataAcceptance, TrackRole, TrackStatusResponse,
};

/// subscription がキャンセル由来 `Terminated` かどうかを判定する
///
/// キャンセル経路は `publish_done` を設定しないため、`Terminated` かつ `publish_done` が
/// `None` であればキャンセル由来と判定できる。PUBLISH_DONE 受信による `Terminated`
/// (`publish_done` が `Some`) は drain 期間中の遅延データを受理するため対象外
/// (draft-ietf-moq-transport-23 §9.9)。
fn is_cancelled_terminated(subscription: &Subscription) -> bool {
    subscription.state == SubscriptionState::Terminated && subscription.publish_done.is_none()
}

/// request_id が `subscriptions` 内に存在し、キャンセル由来 `Terminated` でない場合に
/// その request_id を返す
///
/// [`Session::live_attribution`] と同じ判定を、`Session` の一部フィールドだけを
/// 借用して行う必要がある箇所 (`remove_incoming_data_streams_for_request` の
/// `retain` クロージャ) から使う。メソッド呼び出しは `&self` 全体を借用してしまい、
/// `data_streams.incoming` の可変借用と両立しないため、subscriptions マップを受け取る
/// 自由関数にしている。
fn live_attributed_request_id(
    subscriptions: &HashMap<u64, Subscription>,
    request_id: Option<u64>,
) -> Option<u64> {
    request_id.filter(|&request_id| {
        subscriptions
            .get(&request_id)
            .is_some_and(|subscription| !is_cancelled_terminated(subscription))
    })
}

/// `remove_incoming_data_streams_for_request` が除去した受信 data stream の内訳
///
/// `Session::forget_subscription` はこのうち STOP_SENDING を指示すべき stream に
/// `SessionEvent::StopSendingDataStream` を発行する (draft-ietf-moq-transport-23
/// §9.9 (PUBLISH_DONE): "The subscriber SHOULD send STOP_SENDING on all streams related to
/// the subscription when it deletes subscription state.")。
/// 共有 Track Alias で生きた subscription へ移管した stream は含まない (移管先の受信を
/// 止めてしまうため)。`Discarded` の stream と既に終端済みの stream も含まない
/// (既に破棄対象として扱われており、STOP_SENDING を重ねて発行しない)。
#[derive(Debug, Default)]
pub(super) struct RemovedIncomingStreams {
    /// 移管先が無く除去した open な subgroup stream の id (昇順)
    pub subgroup_ids: Vec<DataStreamId>,
    /// 除去した FETCH data stream の id (昇順)。通常の FETCH 応答 stream か
    /// fill fetch stream かは `Session::fetches` の entry 有無で判定する
    pub fetch_ids: Vec<DataStreamId>,
}

/// 受信中の uni data stream の内部状態
#[derive(Debug, Clone, Copy)]
pub(super) enum IncomingDataStream {
    AwaitingHeader {
        kind: DataStreamType,
    },
    /// 受信中の subgroup stream
    ///
    /// 状態は [`IncomingSubgroupStream`] が持つ。variant のフィールドを直接列挙する箇所を
    /// 減らすため、フィールドを専用の型にまとめている。
    Subgroup(IncomingSubgroupStream),
    /// 受信 FETCH data stream (通常の FETCH 応答と fill fetch stream の両方)
    ///
    /// `request_id` に `fetches` の entry がある場合は通常の FETCH 応答 stream。
    /// entry を持たない場合は fill fetch stream (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))
    /// であり、`request_id` は subscription の Request ID を指す。この識別規則は
    /// `recv_fetch_header` / `recv_data_stream_closed` / `send_data_stream_stop_sending` が
    /// 依拠する。
    Fetch(IncomingFetchStream),
    /// 破棄対象の受信 data stream
    ///
    /// キャンセル由来 `Terminated` (`publish_done` が `None`) の subscription に属する
    /// stream、または `recv_subgroup_header` が `Discarded` を返した新規 stream を表す。
    /// 以後の受信・終端 (SUBGROUP_HEADER / object / FIN / RESET_STREAM / STOP_SENDING) は
    /// すべて no-op で吸収し、`peer_subgroups` tracker 等の内部状態を汚染しない
    /// (draft-ietf-moq-transport-23 §3.1.3: "Objects can arrive after a subscription has been
    /// cancelled. Subscribers SHOULD retain sufficient state to quickly discard these unwanted
    /// Objects, rather than treating them as belonging to an unknown Track Alias.")。
    ///
    /// `request_id` はキャンセル由来候補の subscription が存在する場合に `Some`、
    /// `forget_subscription` 後 (候補が存在しない場合) は `None` になる。
    Discarded {
        request_id: Option<u64>,
    },
}

/// 受信中の subgroup stream の状態 ([`IncomingDataStream::Subgroup`])
///
/// SUBGROUP_HEADER の受信で確定する値と、Object の受信で更新する値を保持する。
/// variant のフィールドを直接列挙する箇所を [`IncomingDataStream`] のアクセサと本型の定義へ
/// 寄せるため、専用の型にしている。
#[derive(Debug, Clone, Copy)]
pub(super) struct IncomingSubgroupStream {
    /// header 時に紐づいた subscription の request_id
    pub(super) request_id: u64,
    /// SUBGROUP_HEADER の Track Alias
    pub(super) track_alias: u64,
    /// SUBGROUP_HEADER の Group ID
    pub(super) group_id: u64,
    /// 解決済みの Subgroup ID (SUBGROUP_ID_MODE `0b01` (FirstObjectId) は先頭 Object 受信まで `None`)
    pub(super) subgroup_id: Option<u64>,
    /// SUBGROUP_HEADER の Publisher Priority 生値 (draft §11.3.1 (Subgroup Header))
    ///
    /// DEFAULT_PRIORITY bit が立っている場合は `None`。Object 単位フィルタ再適用時の
    /// PRIORITY_FILTER は、候補ごとに
    /// [`Subscription::resolve_header_publisher_priority`] でこの生値を解決して評価する
    /// (header 時の `header_passes_filters` と同じ規則)。購読単位の直近解決値は持たない
    /// (共有 Track Alias では別 stream の header で変わりうるため stream の priority に使えない)。
    ///
    /// [`Subscription::resolve_header_publisher_priority`]: super::types::Subscription::resolve_header_publisher_priority
    pub(super) header_publisher_priority: Option<u8>,
    /// SUBGROUP_HEADER 時点で解決済みの Publisher Priority (draft §10.4 (DEFAULT PUBLISHER PRIORITY))
    ///
    /// 解決は [`Subscription::resolve_header_publisher_priority`] (header 値 → Track Property の
    /// DEFAULT_PUBLISHER_PRIORITY → 128) による。Subgroup 単位の値であり、§12.1 条件 1 の
    /// priority 一致検証と重複 Object 検証 (`observe_object_fields_with_content`) で使う。
    /// 購読単位では直近 header の解決値を保持しないため、並行 Subgroup の検証には
    /// この stream 保持値を使う。
    ///
    /// [`Subscription::resolve_header_publisher_priority`]: super::types::Subscription::resolve_header_publisher_priority
    pub(super) resolved_publisher_priority: u8,
    /// 先頭 object を受信済みか (draft-ietf-moq-transport-23 §10.1 / §10.2: Object Property による
    /// delivery timeout オーバーライドは先頭 object のみ有効)
    pub(super) first_object_received: bool,
    /// SUBGROUP_HEADER の END_OF_GROUP bit (draft §11.3.1 (Subgroup Header))
    ///
    /// §11.3.1: "indicates that this subgroup contains the largest Object in the Group.
    /// When set to 1, the subscriber can infer the final Object in the Group when the data
    /// stream is terminated by a FIN."
    /// FIN 時に `last_object_id` と組み合わせて Group 終端を確定する。
    pub(super) end_of_group: bool,
    /// この stream で最後に受信した Object ID (FIN 時の Group 終端確定に使う)
    pub(super) last_object_id: Option<u64>,
    /// この stream で最後に Object を受理した subscription の request_id
    ///
    /// 共有 Track Alias では Object ごとに帰属先が変わりうる (draft §3.1 (Subscriptions))
    /// ため、FIN 時の Group 終端 (END_OF_GROUP) の確定先を「最後に受理した帰属先」から
    /// 決める。フィルタ不通過・破棄の Object では更新しない。
    pub(super) last_attributed_request_id: Option<u64>,
    /// 先頭 Object の delivery timeout override を登録した subscription の request_id
    ///
    /// 共有 Track Alias では先頭 Object の帰属先が stream 所有者 (header 時に紐づいた
    /// `request_id`) と異なりうるため、stream 終端時の override 削除先をここに記録する。
    pub(super) timeout_override_request_id: Option<u64>,
}

impl IncomingDataStream {
    /// `Subgroup` variant の状態への参照を返す (他の variant では `None`)
    fn as_subgroup(&self) -> Option<&IncomingSubgroupStream> {
        match self {
            IncomingDataStream::Subgroup(stream) => Some(stream),
            _ => None,
        }
    }

    /// `Subgroup` variant の状態への可変参照を返す (他の variant では `None`)
    fn subgroup_mut(&mut self) -> Option<&mut IncomingSubgroupStream> {
        match self {
            IncomingDataStream::Subgroup(stream) => Some(stream),
            _ => None,
        }
    }
}

/// 受信中の FETCH data stream の状態 ([`IncomingDataStream::Fetch`])
///
/// 通常の FETCH 応答と fill fetch stream の両方で使い、暗黙 gap の判定
/// (draft-ietf-moq-transport-23 §3.2.2 (Gaps in a Fetch Stream)) に必要な直前 entry と
/// 境界情報を保持する。`End of Range` の意味判定は Session が行い、本構造体は
/// デコード済み entry をそのまま受け取るための位置情報だけを持つ。
#[derive(Debug, Clone, Copy)]
pub(super) struct IncomingFetchStream {
    /// 紐づく request の Request ID
    pub(super) request_id: u64,
    /// 要求・応答の境界と実効 Range Filters
    pub(super) gap: FetchGapContext,
    /// 直前の entry の Location
    pub(super) prior_entry: Option<Location>,
    /// 応答終端の確定待ちの先頭 Object (leading gap の判定待ち)
    pub(super) pending_leading_object: Option<Location>,
    /// 応答終端の確定待ちの先頭 End of Non-Existent Range
    pub(super) pending_leading_marker: Option<Location>,
}

impl IncomingFetchStream {
    /// 新しい受信 FETCH stream の状態を作る
    pub(super) fn new(request_id: u64, gap: FetchGapContext) -> Self {
        Self {
            request_id,
            gap,
            prior_entry: None,
            pending_leading_object: None,
            pending_leading_marker: None,
        }
    }
}

/// 自端点が送信中の FETCH data stream の状態
///
/// draft-ietf-moq-transport-23 §11.4.1 (Fetch Header): FETCH_HEADER は Request ID のみを持ち、
/// Track Alias / Group ID / Subgroup ID を持たない。[`OutgoingDataStream`] とはフィールド構成が
/// 根本的に異なるので別構造体にする (enum 化すると match 腕が肥大化する)。
#[derive(Debug)]
pub(super) struct OutgoingFetchStream {
    pub(super) request_id: u64,
    /// fill fetch stream の effective fill range (start, end)
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) の FILL_PARAMETERS と継承 filter から
    /// 解決した範囲。通常の FETCH 応答 stream は `None` (要求範囲は `Fetch` が保持する)。
    /// `send_fetch_object` の Location 検証に使う。
    pub(super) range: Option<(Location, Location)>,
    /// fill fetch stream の実効 Range Filters
    ///
    /// 通常の FETCH 応答 stream は空。fill fetch stream は購読の Range Filters と
    /// FILL_PARAMETERS の内側を合成したものを保持し、Object 送信時に評価する。
    pub(super) range_filters: SubscriptionRangeFilters,
}

/// 終端済み subgroup stream の識別情報
///
/// STOP_SENDING の観測が終端通知より後に届いても再オープン禁止
/// (`DataStreamState::stopped_outgoing_subgroups`) を記録できるよう、`data_streams.outgoing`
/// から除去した stream の識別子を保持する。保持期間と破棄箇所は
/// [`Session::discard_outgoing_subgroup_cancel_tracking`] を参照する。
#[derive(Debug, Clone, Copy)]
pub(super) struct TerminatedOutgoingSubgroup {
    pub(super) request_id: u64,
    pub(super) track_alias: u64,
    pub(super) group_id: u64,
    /// FirstObjectId モードの未解決 subgroup_id は `None` で保持する
    pub(super) subgroup_id: Option<u64>,
}

/// 自端点が送信中の uni subgroup data stream の内部状態
///
/// draft-ietf-moq-transport-23 §6.4.1 Table 2 は data stream を SUBGROUP_HEADER /
/// FETCH_HEADER の 2 種に enumerate する。本 struct は subgroup stream 専用で、
/// フィールド構成は §11.3.1 (Subgroup Header) の wire 構造に対応し、`subgroup_id` の
/// `Option` は SUBGROUP_ID_MODE `0b01` (FirstObjectId) の解決遅延を表す。
///
/// §11.4.1 (Fetch Header) は Request ID のみで Track Alias / Group ID /
/// Subgroup ID を持たないため本 struct を流用できない。outgoing FETCH stream は
/// [`OutgoingFetchStream`] が別途担当する (enum 化するとフィールド差異により
/// match 腕が肥大化するため別構造体にしている)。
#[derive(Debug)]
pub(super) struct OutgoingDataStream {
    pub(super) request_id: u64,
    pub(super) track_alias: u64,
    pub(super) group_id: u64,
    pub(super) subgroup_id: Option<u64>,
    /// SUBGROUP_HEADER が示す Publisher Priority (draft §10.4 (DEFAULT PUBLISHER PRIORITY))
    ///
    /// DEFAULT_PRIORITY bit が立っている場合は Track Property → 既定値 128 の順で解決した値。
    /// §3.3.2 (Range Filters) の PRIORITY_FILTER 評価に使う。
    pub(super) publisher_priority: u8,
    /// tick の OBJECT_DELIVERY_TIMEOUT で既に reset したか
    ///
    /// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): tick が
    /// DELIVERY_TIMEOUT で stream を reset した後も追跡 (`ResetTracking::Retained`) は残るため、
    /// その後の再送は transport に渡してはならない。tick 側で timing エントリを除去する
    /// 代わりにこのフラグを立て、`send_subgroup_object` が
    /// `SendRequestError::LocalSubgroupTimeout` を返す判定に使う (重複した
    /// `ResetDataStream` は発行しない)。
    pub(super) delivery_timeout_reset: bool,
    /// 先頭 Object を一度送信したか
    ///
    /// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): per-subgroup の
    /// Object Property override は「subgroup の先頭 Object」に限られる。FirstObjectId モードは
    /// `subgroup_id` の解決を初回送信時に伴うため `subgroup_id` の有無で判定できるが、
    /// Explicit / Zero モードでは stream を開いた時点で `subgroup_id` が確定するため、この
    /// フラグで先頭 Object を判定する。
    pub(super) first_object_sent: bool,
}

/// 候補評価に渡すフィルタ入力
///
/// draft-ietf-moq-transport-23 §3.1 (Subscriptions): "Because subscriptions can share a
/// Track Alias, the subscriber re-applies each subscription's filter to determine which
/// subscription a received Object belongs to." の候補評価は header / object / datagram で
/// 共通だが、評価できるフィルタが異なる。SUBGROUP_HEADER の受信時点では Object ID と
/// Object Properties が未知のため、[`header_passes_filters`] による Group 単位の評価になる。
/// この違いを [`Session::evaluate_candidates`] の呼び出し側が組み立てる入力だけに閉じ込める。
#[derive(Debug, Clone)]
enum CandidateFilterInput<'a> {
    /// SUBGROUP_HEADER 受信時点の入力 (Object ID と Object Properties は未確定)
    Header {
        group_id: u64,
        subgroup_id: Option<u64>,
        publisher_priority: u8,
    },
    /// Object 受信時点の入力 (datagram は §11.2.1 のワイヤ構造に Subgroup ID が無いので `None`)
    Object(ObjectFilterInput<'a>),
}

impl CandidateFilterInput<'_> {
    /// 候補の subscription がフィルタを通過するかどうか
    fn passes(&self, subscription: &Subscription) -> bool {
        match self {
            CandidateFilterInput::Header {
                group_id,
                subgroup_id,
                publisher_priority,
            } => header_passes_filters(subscription, *group_id, *subgroup_id, *publisher_priority),
            CandidateFilterInput::Object(input) => object_passes_filters(subscription, input),
        }
    }
}

/// Track Alias の候補評価の結果 ([`Session::evaluate_candidates`])
#[derive(Debug, Clone, Copy, Default)]
struct CandidateEvaluation {
    /// 最初にフィルタを通過した受理対象の request_id
    ///
    /// キャンセル由来 `Terminated` の候補は受理対象にしない。
    matched_request_id: Option<u64>,
    /// 最初にフィルタを通過したキャンセル由来 `Terminated` の候補の request_id
    ///
    /// 合格した候補がキャンセル由来のみの場合に「不要 Object として破棄」する
    /// (draft §3.1.3) ため、受理対象が無いときの判定に使う。該当が無ければ `None`。
    cancelled_request_id: Option<u64>,
}

/// 受信 subgroup Object の帰属判定の結果
/// ([`Session::attribute_subgroup_object`])
#[derive(Debug, Clone, Copy)]
enum ObjectAttribution {
    /// 帰属先の subscription が確定した
    Accepted(u64),
    /// 帰属先が確定せず、Object を Application へ渡さない
    ///
    /// どの候補もフィルタを通過しなかった `FilteredOut` か、キャンセル由来候補のみが
    /// 合格した `Discarded` のいずれかである。
    Rejected(TrackDataAcceptance),
}

impl Session {
    /// subscriber 側の per-subgroup effective delivery timeout を返す
    ///
    /// draft-ietf-moq-transport-23 §10.1 / §10.2: subgroup の先頭 object に付与された
    /// Object Property による Track-level 値の per-subgroup オーバーライドを反映した
    /// effective timeout を計算して返す。アプリケーション層が incoming ストリームの
    /// timeout 判定に使用する。
    ///
    /// 返り値: (subgroup_delivery_timeout_ms, object_delivery_timeout_ms)
    ///
    /// 計算規則 (draft-ietf-moq-transport-23 §5.2):
    /// - publisher's value = Object Property (先頭 object に存在する場合) or Track Property
    /// - effective = min(publisher's value, subscriber's value) (両方 non-zero の場合)
    pub fn subgroup_effective_delivery_timeout(
        &self,
        request_id: u64,
        group_id: u64,
        subgroup_id: u64,
    ) -> (Option<u64>, Option<u64>) {
        let Some(subscription) = self.subscriptions.get(&request_id) else {
            return (None, None);
        };
        let override_entry = subscription
            .delivery_timeouts
            .subgroup_overrides
            .get(&(group_id, subgroup_id));
        // publisher 側の値: Object Property による上書き、または Track Property のフォールバック
        let publisher_subgroup = match override_entry.and_then(|(s, _)| *s) {
            Some(v) => Some(v),
            None => subscription.delivery_timeouts.publisher_subgroup_ms,
        };
        let publisher_object = match override_entry.and_then(|(_, o)| *o) {
            Some(v) => Some(v),
            None => subscription.delivery_timeouts.publisher_object_ms,
        };
        // effective = min(publisher, subscriber) (両者の小さい方) (draft-ietf-moq-transport-23 §5.2)
        let effective_subgroup =
            super::subscription::delivery::compute_effective_delivery_timeout_ms(
                subscription.delivery_timeouts.subscriber_subgroup_ms,
                publisher_subgroup,
            );
        let effective_object = super::subscription::delivery::compute_effective_delivery_timeout_ms(
            subscription.delivery_timeouts.subscriber_object_ms,
            publisher_object,
        );
        (effective_subgroup, effective_object)
    }

    /// 自端点が送る SUBGROUP_HEADER を Session に通知する
    ///
    /// publisher 側 subscription が確立済みであること、`track_alias` が subscription と
    /// 一致すること、同一 subgroup を再オープンしていないことを検証する。STOP_SENDING を
    /// 受けた Subgroup (draft-ietf-moq-transport-23 §11.3.2) は購読を再開する
    /// REQUEST_UPDATE (PAUSED が 1 から 0 へ変わる) が受理されるまで再オープンを拒否する。未解決 FirstObjectId の停止
    /// (`None`) は subgroup_id を同定できないため Explicit / Zero の新規 open とは照合せず、
    /// FirstObjectId の解決経路 (`send_subgroup_object`) のみを拒否する。stream は
    /// open 直後に `published_stream_count` へ反映される。
    pub fn send_subgroup_header(
        &mut self,
        stream_id: DataStreamId,
        request_id: u64,
        header: &SubgroupHeader,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        if self.data_streams.outgoing.contains_key(&stream_id) {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing data stream id already registered",
            ));
        }
        let subscription = self.subscriptions.get(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for outgoing subgroup stream",
            )
        })?;
        if subscription.my_role != TrackRole::Publisher {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup stream requires publisher role",
            ));
        }
        if subscription.state != SubscriptionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup stream requires Established subscription",
            ));
        }
        let Some(track_alias) = subscription.track_alias else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publisher subscription is missing track alias",
            ));
        };
        if header.track_alias != track_alias {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup header track alias does not match subscription",
            ));
        }
        let subgroup_id = match header.subgroup_id {
            SubgroupIdMode::Zero => Some(0),
            SubgroupIdMode::Explicit(id) => Some(id),
            SubgroupIdMode::FirstObjectId => None,
        };
        if let Some(subgroup_id) = subgroup_id {
            // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): STOP_SENDING を
            // 受けた Subgroup の再オープンは、購読を再開する REQUEST_UPDATE
            // (PAUSED が 1 から 0 へ変わる) の受理後のみ
            if self.outgoing_subgroup_reopen_blocked(
                track_alias,
                header.group_id,
                Some(subgroup_id),
            ) {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "outgoing subgroup stream was stopped by peer; a REQUEST_UPDATE that resumes the subscription (PAUSED 1 to 0) is required",
                ));
            }
            // 自側 publisher の送信経路であり §12.1 (Malformed Tracks) の受信側検出では
            // ないため `MalformedTrack` は返らない。再オープン禁止違反は PROTOCOL_VIOLATION。
            self.my_subgroups
                .open(track_alias, header.group_id, subgroup_id)
                .map_err(|e| SessionError::new(SESSION_PROTOCOL_VIOLATION, e.reason()))?;
        }
        let subscription = self
            .subscriptions
            .get_mut(&request_id)
            .expect("subscription must exist while registering outgoing subgroup stream");
        let counts = &mut subscription.stream_counts;
        counts.published_count = counts
            .published_count
            .checked_add(1)
            .ok_or(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "published stream count overflow",
            ))?;
        // draft §10.4 (DEFAULT PUBLISHER PRIORITY): DEFAULT_PRIORITY bit (= header の値が None)
        // なら Track Property → 既定値 128 の順で解決する
        let publisher_priority =
            subscription.resolve_header_publisher_priority(header.publisher_priority);
        self.data_streams.outgoing.insert(
            stream_id,
            OutgoingDataStream {
                request_id,
                track_alias,
                group_id: header.group_id,
                subgroup_id,
                publisher_priority,
                // 先頭 Object はまだ送信していない (§5.2 の override 判定に使う)
                first_object_sent: false,
                // まだ DELIVERY_TIMEOUT で reset していない
                delivery_timeout_reset: false,
            },
        );
        Ok(())
    }

    /// 自端点が送る subgroup object を Session に通知する
    ///
    /// `SubgroupIdMode::FirstObjectId` を使って stream を開いた場合のみ、最初の object を
    /// 見て実効 subgroup id を確定する。その他の stream では no-op。
    ///
    /// `Established` 状態の subscription に属する stream のみ受理する
    /// (draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management):
    /// "Objects MUST NOT be sent for requests that end with an error.")。
    /// `Terminated` 後の outgoing stream は `forget_subscription` まで
    /// `data_streams.outgoing` に残るため、`send_subgroup_header` と同じエラー種別・
    /// メッセージの Established 検証を本関数にも置く。実行順は
    /// Established 検証 → 再オープン禁止検証 (FirstObjectId で `subgroup_id` が未解決の
    /// ときのみ) → filter 評価 → FirstObjectId 解決 → 簿記であり、
    /// 拒否される呼び出しで内部状態を汚染しない。
    ///
    /// draft-ietf-moq-transport-23 §3.3.3 (Combining Filters) の Pass 評価を行い、
    /// フィルタを通らない Object は [`SendRequestError::LocalFilterMismatch`] を返して拒否する。
    /// `properties_bytes` は Object Properties の生バイト列 (Properties Length varint +
    /// データ) で、OBJECT_PROPERTY_FILTER (0x28) の評価に使う。Object Properties を
    /// 付けない場合は `None` を渡す。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある
    /// (上記 §3.1.2 の "Objects MUST NOT be sent for requests that end with an error." と
    /// §3.3.3 の Pass 評価の両方に係る)。
    pub fn send_subgroup_object(
        &mut self,
        stream_id: DataStreamId,
        object_id: u64,
        properties_bytes: Option<&[u8]>,
    ) -> Result<(), SendRequestError> {
        self.require_established()?;
        let Some((request_id, track_alias, group_id, subgroup_id)) =
            self.data_streams.outgoing.get(&stream_id).map(|stream| {
                (
                    stream.request_id,
                    stream.track_alias,
                    stream.group_id,
                    stream.subgroup_id,
                )
            })
        else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup object received for unknown stream id",
            )
            .into());
        };
        // draft-ietf-moq-msf-02 §12.1 (Compression Signaling): Track Property を設定した
        // track では Object Property の MSF_COMPRESSION を使ってはならない (MUST NOT)。
        if self.has_local_msf_compression(request_id)
            && crate::session::compression::object_properties_have_compression(properties_bytes)
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "track and object MSF_COMPRESSION are both set",
            )
            .into());
        }
        // draft §3.1.2 (Subscription State Management): "Objects MUST NOT be sent for requests
        // that end with an error." REQUEST_UPDATE 失敗応答 (`send_request_error`) で `Terminated` に
        // 遷移した subscription の outgoing stream は `forget_subscription` まで残るため、
        // `Established` でない subscription への送信をここで拒否する
        // (`send_subgroup_header` と同じエラー種別・メッセージ)。
        // 検証は FirstObjectId 解決 (`my_subgroups.open` / `stream.subgroup_id` 代入) より
        // 前に置き、拒否されるはずの呼び出しで内部状態を汚染しない。
        let subscription = self.subscriptions.get(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for outgoing subgroup object",
            )
        })?;
        if subscription.state != SubscriptionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup stream requires Established subscription",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): STOP_SENDING を
        // 受けた Subgroup の再オープンは、購読を再開する REQUEST_UPDATE
        // (PAUSED が 1 から 0 へ変わる) の受理後のみ。
        // FirstObjectId の subgroup_id 解決経路は filter 評価より前に拒否し、拒否される
        // 呼び出しで内部状態を汚染しない。未解決の停止 (`None`) と解決先 ID の停止
        // (`Some(object_id)`) の両方を確認する
        if subgroup_id.is_none()
            && (self.outgoing_subgroup_reopen_blocked(track_alias, group_id, None)
                || self.outgoing_subgroup_reopen_blocked(track_alias, group_id, Some(object_id)))
        {
            // 未解決 FirstObjectId stream への初回 Object 提供は subgroup_id の確定を伴うため
            // 「新 stream の open」と同様に拒否する。解決済み stream への追加 Object 送信は
            // §11.3.2 が禁じる対象ではないため gating しない (Explicit と同様)
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup stream was stopped by peer; a REQUEST_UPDATE that resumes the subscription (PAUSED 1 to 0) is required",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §3.3.3 (Combining Filters):
        // Pass = (NOT Paused) AND Location Filters AND Range Filters。
        // 通らない Object は送信を拒否する (§3.3.3 の "The publisher MUST forward only objects
        // that pass all filters.")。filter 評価は FirstObjectId 解決より前に実行し、拒否される
        // 呼び出しで内部状態 (`my_subgroups.open` / `stream.subgroup_id` 代入) を汚染しない。
        // 評価用 subgroup_id は `stream.subgroup_id.or(Some(object_id))` で計算する
        // (draft §11.3.1 の SUBGROUP_ID_MODE 0b01 "the Subgroup ID is the Object ID of the
        // first Object transmitted in this Subgroup" により、未解決なら今回送信するオブジェクト
        // の ID。拒否されたオブジェクトは送信されないため、通過した最初のオブジェクトの ID が
        // subgroup id になる。単純な「移動」では実装できない: 解決前の `subgroup_id` は `None`
        // であり、`range_filters_pass` の `None => true` により SUBGROUP_FILTER が常に通過して
        // しまい、§3.3.3 の MUST に反する転送が防げなくなるため)。
        let evaluation_subgroup_id = subgroup_id.or(Some(object_id));
        let publisher_priority = self
            .data_streams
            .outgoing
            .get(&stream_id)
            .map_or(PUBLISHER_PRIORITY_DEFAULT, |stream| {
                stream.publisher_priority
            });
        let input = ObjectFilterInput {
            location: Location {
                group_id,
                object_id,
            },
            subgroup_id: evaluation_subgroup_id,
            publisher_priority,
            properties_bytes,
        };
        if !object_passes_filters(subscription, &input) {
            return Err(SendRequestError::LocalFilterMismatch);
        }
        // filter 通過後に FirstObjectId 解決の副作用を実行する (未解決のときのみ。
        // `my_subgroups.open` は同一キーが Open 中のとき `PROTOCOL_VIOLATION` を返すため、
        // 解決済み stream の 2 回目以降の送信で実行しないこと)
        if subgroup_id.is_none() {
            self.my_subgroups
                .open(track_alias, group_id, object_id)
                .map_err(|e| SessionError::new(SESSION_PROTOCOL_VIOLATION, e.reason()))?;
            let Some(stream) = self.data_streams.outgoing.get_mut(&stream_id) else {
                unreachable!(
                    "outgoing subgroup stream must still exist while resolving subgroup id"
                );
            };
            stream.subgroup_id = Some(object_id);
        }
        // draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): 先頭 Object の
        // Object Property override を (group_id, subgroup_id) 単位で登録し、送信直前の
        // OBJECT_DELIVERY_TIMEOUT 検査にも反映する。FirstObjectId モードは `subgroup_id` の
        // 解決を初回送信時に伴うため、解決後の値で先頭判定と登録を行う。
        let Some(resolved_subgroup_id) = self
            .data_streams
            .outgoing
            .get(&stream_id)
            .and_then(|stream| stream.subgroup_id)
        else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing subgroup object without a resolved subgroup id",
            )
            .into());
        };
        // tick の OBJECT_DELIVERY_TIMEOUT で既に reset した stream への再送は transport に
        // 渡さない (§5.2)。重複した `ResetDataStream` は発行しない。
        if self
            .data_streams
            .outgoing
            .get(&stream_id)
            .is_some_and(|stream| stream.delivery_timeout_reset)
        {
            return Err(SendRequestError::LocalSubgroupTimeout);
        }
        let is_first_object = self
            .data_streams
            .outgoing
            .get(&stream_id)
            .is_some_and(|stream| !stream.first_object_sent);
        // 先頭 Object の properties から override を取り出す。decode に失敗した場合は
        // override を登録しない (不正な Properties 自体の拒否は `SubgroupObject::encode` の
        // 検証に委ねる)。timeout を 1 つも含まない場合も登録しない。
        let first_object_override: Option<(Option<u64>, Option<u64>)> = if is_first_object {
            decode_object_properties(properties_bytes)
                .ok()
                .flatten()
                .and_then(|properties| {
                    let subgroup_timeout = properties.subgroup_delivery_timeout();
                    let object_timeout = properties.object_delivery_timeout();
                    (subgroup_timeout.is_some() || object_timeout.is_some())
                        .then_some((subgroup_timeout, object_timeout))
                })
        } else {
            None
        };
        // 検査に使う publisher 値は「先頭 Object の override (これから登録する値) があればそれ、
        // なければ既に登録済みの override、それも無ければ Track Property」である (§5.2)。
        let (publisher_object_ms, publisher_subgroup_ms) = {
            let subscription = self.subscriptions.get(&request_id).ok_or_else(|| {
                SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "subscription not found for outgoing subgroup object",
                )
            })?;
            let stored = subscription
                .delivery_timeouts
                .subgroup_overrides
                .get(&(group_id, resolved_subgroup_id))
                .copied();
            let (subgroup_override, object_override) = match first_object_override {
                Some((subgroup_timeout, object_timeout)) => (subgroup_timeout, object_timeout),
                None => stored.unwrap_or((None, None)),
            };
            (
                object_override.or(subscription.delivery_timeouts.publisher_object_ms),
                subgroup_override.or(subscription.delivery_timeouts.publisher_subgroup_ms),
            )
        };
        // 送信直前の OBJECT_DELIVERY_TIMEOUT 検査
        // draft-ietf-moq-transport-23 §5.2: "The implementation SHOULD check object delivery
        // timeouts before retransmitting object data if the underlying transport implementation
        // allows." 再送では初回の提供完了時刻が既に記録されているため、経過時間が
        // OBJECT_DELIVERY_TIMEOUT 以上なら transport に渡さず stream を DELIVERY_TIMEOUT で
        // reset する (初回送信は呼び出し時刻を提供完了時刻の近似とするため経過 0 になる)。
        let effective_object_ms = {
            let subscription = self.subscriptions.get(&request_id).expect("checked above");
            super::subscription::delivery::compute_effective_delivery_timeout_ms(
                subscription.delivery_timeouts.subscriber_object_ms,
                publisher_object_ms,
            )
        };
        let _ = publisher_subgroup_ms;
        if let Some(timeout_ms) = effective_object_ms
            && let Some(header_complete_ms) = self
                .timing
                .object_delivery_header_complete_ms
                .get(&(stream_id, object_id))
                .copied()
        {
            let elapsed_ms = self.timing.last_tick_ms.unwrap_or(0).saturating_sub(
                header_complete_ms.unwrap_or(self.timing.last_tick_ms.unwrap_or(0)),
            );
            if elapsed_ms >= timeout_ms {
                // stream 追跡は保持する (I/O 層が reset 後に `send_data_stream_closed` で
                // 終端通知できる契約を維持する)。重複 reset を避けるため timing エントリは除去する。
                self.timing
                    .object_delivery_header_complete_ms
                    .retain(|&(sid, _), _| sid != stream_id);
                self.timing.subgroup_delivery_fin_ms.remove(&stream_id);
                // 以後の再送も拒否できるよう、reset 済みであることを stream に記録する
                if let Some(stream) = self.data_streams.outgoing.get_mut(&stream_id) {
                    stream.delivery_timeout_reset = true;
                }
                self.events.push_back(SessionEvent::ResetDataStream {
                    stream_id,
                    error_code: STREAM_DELIVERY_TIMEOUT,
                    reliable_size: None,
                    tracking: ResetTracking::Retained,
                });
                return Err(SendRequestError::LocalSubgroupTimeout);
            }
        }
        // 検査を通った先頭 Object の override を登録する
        if let Some((subgroup_timeout, object_timeout)) = first_object_override
            && let Some(subscription) = self.subscriptions.get_mut(&request_id)
        {
            subscription.delivery_timeouts.subgroup_overrides.insert(
                (group_id, resolved_subgroup_id),
                (subgroup_timeout, object_timeout),
            );
        }
        // 先頭 Object 送信済みフラグを更新する
        if let Some(stream) = self.data_streams.outgoing.get_mut(&stream_id) {
            stream.first_object_sent = true;
        }
        // alias ではなく stream が保持する request_id を使う。alias は同一 Track の複数
        // subscription で共有されうる (draft §5.1) が、送信 stream は必ず 1 subscription に
        // 属するため、alias 索引を引くと共有時に別 subscription の状態を更新してしまう。
        {
            let published_location = Location {
                group_id,
                object_id,
            };
            let track = self.subscriptions.get(&request_id).map(|subscription| {
                (
                    subscription.track_namespace.clone(),
                    subscription.track_name.clone(),
                )
            });
            if let Some((track_namespace, track_name)) = track {
                if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
                    subscription.record_largest_received_location(published_location);
                    // 検査に使った effective OBJECT_DELIVERY_TIMEOUT (override 反映済み) が
                    // Some かつ未記録の場合のみ記録する。Track Property だけでは None でも
                    // override により Some になる場合は記録する。
                    // last_tick_ms が None の場合は None で挿入し、最初の tick で確定する。
                    // draft-ietf-moq-transport-23 §5.2: object 単位で object header 提供完了時刻を保持する (MUST)。
                    // `send_subgroup_object` 呼び出し tick が last header byte 提供時刻の近似になる。
                    let _ = subscription;
                    if effective_object_ms.is_some() {
                        self.timing
                            .object_delivery_header_complete_ms
                            .entry((stream_id, object_id))
                            .or_insert(self.timing.last_tick_ms);
                    }
                }
                // publisher 役 subscription を forget した後も Track 最大を応答に載せるため、
                // Track 単位でも最大を保持する (§9.19.17 の MUST)。
                self.record_published_track_largest(
                    &track_namespace,
                    &track_name,
                    published_location,
                );
            }
        }
        Ok(())
    }

    /// 自端点が送信中の data stream を理由付きで reset する
    /// (draft §11.3.2 (Closing Subgroup Streams) / §12.5 (Stream Reset Error Codes))
    ///
    /// §12.5: "The application SHOULD use a relevant error code when resetting or sending
    /// STOP_SENDING on any stream." 理由から適切なコードを [`DataStreamResetReason`] が決める。
    ///
    /// uni stream の早期終了は MOQT application state に影響しないため、本 API は
    /// **subscription の状態を変更しない** (draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams)。
    /// 旧 draft-20 の Stream Cancellation 節は draft-21 で削除された)。
    /// stream の追跡だけを終端し、`ResetDataStream` イベントを発行する。
    ///
    /// I/O 層はイベントを受けて当該 uni stream を RESET_STREAM で閉じる。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn reset_outgoing_data_stream(
        &mut self,
        stream_id: DataStreamId,
        reason: DataStreamResetReason,
    ) -> Result<(), SessionError> {
        self.reset_outgoing_data_stream_at(stream_id, reason, None)
    }

    /// 生の Stream Reset Error Code を指定して data stream を reset する
    ///
    /// [`DataStreamResetReason`] に無いコード (将来の draft 追加や実装独自の値) を使う場合の
    /// 逃げ道。通常は [`reset_outgoing_data_stream`](Self::reset_outgoing_data_stream) を使う。
    /// subgroup stream と fill fetch stream (draft-ietf-moq-transport-23 §3.4.1 の
    /// 失敗時即 reset 経路を含む) の両方に使える。
    /// ローカル専用コード (`SESSION_LOCAL_FILTER_MISMATCH` / `SESSION_LOCAL_DATAGRAM_TIMEOUT`) を
    /// `error_code` に渡した場合は `STREAM_INTERNAL_ERROR` に置換する。
    pub fn reset_outgoing_data_stream_with_code(
        &mut self,
        stream_id: DataStreamId,
        error_code: u64,
    ) -> Result<(), SessionError> {
        self.reset_outgoing_data_stream_at_with_code(stream_id, error_code, None)
    }

    /// RESET_STREAM_AT で data stream を reset する
    ///
    /// [`reset_outgoing_data_stream`](Self::reset_outgoing_data_stream) と同じだが、
    /// `reliable_size` を指定して RESET_STREAM_AT を発行できる
    /// (draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams))。
    /// `reliable_size` が `Some(n)` の場合は RESET_STREAM_AT を `n` で発行し、
    /// `None` の場合は従来の RESET_STREAM を発行する。
    /// 渡した値は `ResetDataStream` イベントの同名フィールドと自側 stream 追跡の
    /// 終端状態の両方に一貫して反映される。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn reset_outgoing_data_stream_at(
        &mut self,
        stream_id: DataStreamId,
        reason: DataStreamResetReason,
        reliable_size: Option<u64>,
    ) -> Result<(), SessionError> {
        self.reset_outgoing_data_stream_at_with_code(stream_id, reason.error_code(), reliable_size)
    }

    /// 生の Stream Reset Error Code を指定して RESET_STREAM_AT で data stream を reset する
    ///
    /// [`reset_outgoing_data_stream_with_code`](Self::reset_outgoing_data_stream_with_code) と同じだが、
    /// `reliable_size` を指定して RESET_STREAM_AT を発行できる
    /// (draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams))。
    /// `reliable_size` が `Some(n)` の場合は RESET_STREAM_AT を `n` で発行し、
    /// `None` の場合は従来の RESET_STREAM を発行する。
    /// 渡した値は `ResetDataStream` イベントの同名フィールドと自側 stream 追跡の
    /// 終端状態の両方に一貫して反映される。
    /// ローカル専用コード (`SESSION_LOCAL_FILTER_MISMATCH` / `SESSION_LOCAL_DATAGRAM_TIMEOUT`) を
    /// `error_code` に渡した場合は `STREAM_INTERNAL_ERROR` に置換し、未登録値を wire に出さない。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn reset_outgoing_data_stream_at_with_code(
        &mut self,
        stream_id: DataStreamId,
        error_code: u64,
        reliable_size: Option<u64>,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // ローカル専用コードが wire に流出しないよう、Stream Reset レジストリの
        // INTERNAL_ERROR に置換する
        let error_code = if is_local_error_code(error_code) {
            STREAM_INTERNAL_ERROR
        } else {
            error_code
        };
        // RESET として stream 追跡を終端する。§6.4.1 (Unidirectional Streams) により subscription 状態は変えない。
        // 追跡の終端を先に行い、該当 request_id を受け取る (保留 PUBLISH_DONE の送信判定に使う)
        if let Some(request_id) = self.close_outgoing_subgroup_stream(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(error_code),
                reliable_size,
            },
        ) {
            self.events.push_back(SessionEvent::ResetDataStream {
                stream_id,
                error_code,
                reliable_size,
                tracking: ResetTracking::Removed,
            });
            // 保留中の PUBLISH_DONE (UPDATE_FAILED) は `ResetDataStream` イベントより後に push する
            // (ワイヤ順序を RESET_STREAM → PUBLISH_DONE に保ち、§9.9 の MUST NOT を満たす。
            // stream 終端時点で該当 request の全 stream が閉じ、subscription が Terminated で
            // 保留がある場合のみ送信される)
            self.maybe_flush_pending_publish_done(request_id);
            return Ok(());
        }
        // fill fetch stream (draft-ietf-moq-transport-23 §3.4) の単体 reset。
        // subgroup 用 tracker がないため除去とイベント発行のみ行う
        // (例: fill 失敗時に FETCH_HEADER 直後で即 reset する §3.4.1 の経路)。
        // 保留 PUBLISH_DONE の扱いは subgroup 経路と対称である。
        if let Some(request_id) = self
            .data_streams
            .outgoing_fill
            .get(&stream_id)
            .map(|s| s.request_id)
        {
            self.data_streams.outgoing_fill.remove(&stream_id);
            self.events.push_back(SessionEvent::ResetDataStream {
                stream_id,
                error_code,
                reliable_size,
                tracking: ResetTracking::Removed,
            });
            self.maybe_flush_pending_publish_done(request_id);
            return Ok(());
        }
        Err(SessionError::new(
            SESSION_PROTOCOL_VIOLATION,
            "outgoing data stream close received for unknown stream id",
        ))
    }

    /// 自端点が開いた uni data stream の終端を Session に通知する
    ///
    /// publisher 側 subgroup stream (`data_streams.outgoing`) のみを扱う。FIN / RESET の
    /// どちらでも open stream 集合から除去し、reopen prohibition 用 tracker を終端状態へ進める。
    /// fill fetch stream の終端は
    /// [`send_fetch_data_stream_closed`](Self::send_fetch_data_stream_closed) または
    /// [`reset_outgoing_data_stream`](Self::reset_outgoing_data_stream) が行う。
    ///
    /// RESET 時の適切なエラーコード選択は
    /// [`reset_outgoing_data_stream`](Self::reset_outgoing_data_stream) が行う。
    /// 本 API は既に I/O 層が閉じた stream を Session へ通知する用途で、
    /// `ResetDataStream` イベントは発行しない。
    ///
    /// STOP_SENDING を受けた購読の cancel では Session が open な subgroup stream を自動
    /// reset する (draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management) の MUST)。
    /// 自動 reset した stream への本 API は `Ok(())` を返す (アプリは自動 reset を知らないまま
    /// 呼びうる)。未知の stream id は従来どおり `SESSION_PROTOCOL_VIOLATION` である。
    ///
    /// 終端後に内部で `maybe_flush_pending_publish_done` を呼ぶ。同関数は該当 request の
    /// 全 outgoing data stream (subgroup / fill fetch) が閉じ、subscription が Terminated で
    /// 保留中の PUBLISH_DONE (UPDATE_FAILED) があれば自動送信する (§9.5.1 の MUST)。
    /// 本 API が終端できるのは subgroup stream だけだが、flush の条件判定は同関数が行う。
    /// FIN / RESET のどちらでも送信する (RESET では I/O 層が既にワイヤへ
    /// RESET_STREAM を送っているため、ワイヤ順序は RESET_STREAM → PUBLISH_DONE になる)。
    ///
    /// datagram は本 API の終端判定に含めない (§9.9 の "no further datagrams" は
    /// subscription 単位の条件)。subscription が Terminated になると datagram の送信 API が
    /// Established を要求して拒否するため、Terminated 後の終端判定で考慮する datagram は
    /// 存在しない。
    pub fn send_data_stream_closed(
        &mut self,
        stream_id: DataStreamId,
        end: RequestStreamEnd,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // cancel 経路で Session が自動 reset した stream への終端通知は no-op で吸収する
        // (アプリは自動 reset を知らないまま `send_data_stream_closed` を呼びうる)。
        // 未知の stream id は従来どおり `SESSION_PROTOCOL_VIOLATION` である。
        if self.data_streams.auto_reset.remove(&stream_id).is_some() {
            return Ok(());
        }
        let Some(request_id) = self.close_outgoing_subgroup_stream(stream_id, end) else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing data stream close received for unknown stream id",
            ));
        };
        self.maybe_flush_pending_publish_done(request_id);
        Ok(())
    }

    /// 自端点が開いた subgroup data stream の追跡を終端し、該当 request_id を返す
    ///
    /// 追跡していない stream では `None` を返す (`data_streams.outgoing` は subgroup stream
    /// 専用のため、fill fetch stream は `None` になる)。
    /// 保留 PUBLISH_DONE の flush は行わない。呼び出し元が、必要なら `ResetDataStream` などの
    /// イベントを push した後で、返り値の request_id を使って
    /// [`maybe_flush_pending_publish_done`](Self::maybe_flush_pending_publish_done) を呼ぶ
    /// (FIN 経路の [`send_data_stream_closed`](Self::send_data_stream_closed) はイベントを
    /// push しないため直ちに呼ぶ)。
    /// 先に PUBLISH_DONE を push するとワイヤ順序が PUBLISH_DONE → RESET_STREAM になり
    /// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) の MUST NOT に反するため、
    /// flush の判断は呼び出し元に委ねる。
    fn close_outgoing_subgroup_stream(
        &mut self,
        stream_id: DataStreamId,
        end: RequestStreamEnd,
    ) -> Option<u64> {
        let stream = self.data_streams.outgoing.remove(&stream_id)?;
        // ストリーム終端時に delivery timeout 追跡を除去する
        // キーが (stream_id, object_id) の複合キーのため、同一 stream_id の全エントリを削除する
        self.timing
            .object_delivery_header_complete_ms
            .retain(|&(sid, _), _| sid != stream_id);
        self.timing.subgroup_delivery_fin_ms.remove(&stream_id);
        let OutgoingDataStream {
            track_alias,
            group_id,
            subgroup_id,
            request_id,
            ..
        } = stream;
        // 後着の STOP_SENDING を再オープン禁止へ写像できるよう、終端した stream の識別情報を
        // 保持する。破棄は `stopped_outgoing_subgroups` と同じ契機
        // (購読を再開する REQUEST_UPDATE の受理 / `forget_subscription`) で行う
        self.data_streams.terminated_outgoing_subgroups.insert(
            stream_id,
            TerminatedOutgoingSubgroup {
                request_id,
                track_alias,
                group_id,
                subgroup_id,
            },
        );
        // SUBGROUP_DELIVERY_TIMEOUT: subgroup stream の FIN 検出時にタイマーを開始する
        // draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): subgroup stream が
        // FIN で終了した場合、SUBGROUP_DELIVERY_TIMEOUT のタイマーを開始し、
        // 期限内に全てのデータがコミットされなければ DELIVERY_TIMEOUT でリセットする (MUST)
        // per-subgroup の Object Property override を反映した effective 値で判定し、
        // tick 時に再計算できるよう (group_id, subgroup_id) を保持する。
        let fin_effective_subgroup_ms = match subgroup_id {
            Some(subgroup_id) => {
                self.subgroup_effective_delivery_timeout(request_id, group_id, subgroup_id)
                    .0
            }
            // FirstObjectId 未解決 (Object を送っていない) subgroup は override も無い
            None => self
                .subscriptions
                .get(&request_id)
                .and_then(|subscription| subscription.delivery_timeouts.effective_subgroup_ms),
        };
        if matches!(end, RequestStreamEnd::Fin) && fin_effective_subgroup_ms.is_some() {
            self.timing.subgroup_delivery_fin_ms.insert(
                stream_id,
                super::core::SubgroupFinTimer {
                    fin_ms: self.timing.last_tick_ms,
                    request_id,
                    group_id,
                    subgroup_id: subgroup_id.unwrap_or(0),
                },
            );
        } else {
            // FIN タイマーを開始しない場合と RESET 終端では override を保持しない
            // (subgroup は終端しており以後の判定で参照しない)
            self.remove_subgroup_override(request_id, group_id, subgroup_id);
        }
        if let Some(subgroup_id) = subgroup_id {
            match end {
                RequestStreamEnd::Fin => {
                    // 送信側は条件 3 の検出対象外 (自端点が publisher のため)
                    let _ = self
                        .my_subgroups
                        .mark_fin(track_alias, group_id, subgroup_id, None);
                }
                RequestStreamEnd::Reset { reliable_size, .. } => {
                    self.my_subgroups
                        .mark_reset(track_alias, group_id, subgroup_id, reliable_size);
                }
            }
        }
        // stream の終端が確定したので、flush 判断に使う request_id を呼び出し元へ返す
        Some(request_id)
    }

    /// subscription の実効 group 順序が Ascending かどうかを返す
    ///
    /// draft-ietf-moq-transport-23 §5.1.1: 購読者の group order の指定 (`GROUP_ORDER` parameter、
    /// §9.19.8) が優先され、指定が無ければ publisher の選好 (`DEFAULT_PUBLISHER_GROUP_ORDER`
    /// Track Property、§10.5) を使い、どちらも無ければ Ascending (0x1) である。
    /// `Subscription::effective_publisher_group_order` は publisher の選好だけを解決するため、
    /// parameter を含めた実効順序はここで解決する。
    /// `ObjectFieldTracker` の生成時に渡し、group の変化に応じた prune と保持量の上限超過時の
    /// 破棄方向に使う。subscription が見つからない場合は既定の Ascending として扱う。
    fn is_ascending_group_order(&self, request_id: u64) -> bool {
        self.subscriptions
            .get(&request_id)
            .map(|s| {
                s.group_order
                    .or(s.default_publisher_group_order)
                    .unwrap_or(DEFAULT_PUBLISHER_GROUP_ORDER_ASCENDING)
                    == DEFAULT_PUBLISHER_GROUP_ORDER_ASCENDING
            })
            .unwrap_or(true)
    }

    /// 保留中の PUBLISH_DONE (UPDATE_FAILED) を全 stream 終端後に自動送信する
    ///
    /// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) の MUST NOT (全 stream を閉じるまで
    /// PUBLISH_DONE を送ってはならない) により `send_request_error` が保留した
    /// `Subscription::pending_publish_done` を、該当 request の全 outgoing data stream
    /// (subgroup / fill fetch) が閉じた時点で送信する (§9.5.1 の MUST)。
    /// 条件は「全 stream 終端 (open なし) + subscription が Terminated + 保留あり」。
    /// `take()` で取り出すため二重 push は起きない。
    /// 保留の発生源は自側 REQUEST_UPDATE の失敗応答を送る `send_err_for_subscription` と、
    /// 受信した REQUEST_ERROR を処理する `handle_err_for_subscription` の 2 つであり、
    /// どちらも subscription を Terminated にする際に open 中の fill fetch stream を
    /// §3.4.1 の MUST で reset する。そのため保留を設定した時点で open の fill fetch stream は
    /// 残らず、保留中に open であり続ける stream は subgroup stream だけになる。
    /// fill fetch stream の終端通知 (`send_fetch_data_stream_closed`) が本関数の契機にならない
    /// のはこのためである (同じ fill fetch stream でも `Session::recv_data_stream_stop_sending` と
    /// `Session::reset_outgoing_data_stream_at_with_code` は本関数を呼ぶ)。
    /// delivery timeout によるリセット経路 (`tick_subscription_timeouts`) は outgoing から
    /// 除去しないため open が残り、本関数は発火しない (アプリの終端通知まで保留される。
    /// ワイヤ順序は RESET_STREAM 先行で違反にはならない)。
    /// アプリが stream を閉じないまま `forget_subscription` を呼んだ場合は、保留中の
    /// PUBLISH_DONE は push されずに破棄される (§9.9 の MUST NOT により stream が閉じる
    /// まで送れないため。§9.5.1 の MUST が果たせない場合の帰結であり、REQUEST_UPDATE
    /// 失敗応答後は全 stream を閉じること)。
    pub(super) fn maybe_flush_pending_publish_done(&mut self, request_id: u64) {
        if self.has_open_outgoing_data_streams_for_request(request_id) {
            return;
        }
        let Some(subscription) = self.subscriptions.get_mut(&request_id) else {
            return;
        };
        if subscription.state != SubscriptionState::Terminated {
            return;
        }
        let Some(stream_count) = subscription.pending_publish_done.take() else {
            return;
        };
        // PUBLISH_DONE は subscription の最終メッセージ (FIN) のため、request stream GOAWAY の
        // reset deadline は不要になる
        self.clear_request_stream_goaway_deadline(request_id);
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: ControlMessage::PublishDone(PublishDone {
                status_code: PUBLISH_DONE_UPDATE_FAILED,
                stream_count,
                reason: ReasonPhrase::new("").expect("empty reason phrase is always valid"),
            }),
            // PUBLISH_DONE が最終メッセージのため送信後に FIN する (§9.9)
            fin: true,
        });
        self.mark_send_direction_closed_with_fin(request_id);
    }

    /// peer から自端点が開いた uni data stream へ STOP_SENDING が届いたことを通知する
    ///
    /// subgroup stream に対する `STOP_SENDING` は reopen prohibition 用 tracker に
    /// 反映し、あわせて Session の再オープン禁止エントリ (`stopped_outgoing_subgroups`) に
    /// 記録する (draft-ietf-moq-transport-23 §11.3.2)。購読を再開する REQUEST_UPDATE
    /// (PAUSED が 1 から 0 へ変わる) が受理されるまで送信 API が再オープンを拒否する。
    ///
    /// I/O 層が STOP_SENDING の受信を終端通知より先に渡す順序は保証されない。終端通知
    /// (`Session::send_data_stream_closed`) が先に届いた場合は `data_streams.outgoing` から
    /// 既に除去されているため、`Session::close_outgoing_subgroup_stream` が保持した
    /// `data_streams.terminated_outgoing_subgroups` の識別情報から再オープン禁止を記録する
    /// (この経路も `Ok(())` で吸収する)。保持情報も無い stream id は一度も開いていない
    /// stream であり、従来どおり `SESSION_PROTOCOL_VIOLATION` を返す (セッションは閉じない)。
    ///
    /// local endpoint がまだ FIN / RESET を流していない可能性があるため、
    /// open stream 集合からは即時には除去しない。
    /// fill fetch stream に対する `STOP_SENDING` は subscriber による独立 cancel であり
    /// (draft-ietf-moq-transport-23 §3.4.1)、当該 stream のみ除去して `Ok` で吸収する
    /// (subscription には影響しない。保留 PUBLISH_DONE があり最後の stream が
    /// なくなれば flush する)。この経路ではエラーコードを保持しない (fill fetch は
    /// 再オープン禁止の対象ではなく、cancel 後の状態を要求する API が無いため)。
    ///
    /// `error_code` は peer が STOP_SENDING に載せたアプリケーションエラーコードである
    /// (`None` は「アプリケーションエラーコード無し」。意味は [`RequestStreamEnd::Reset`] の
    /// `error_code` を参照する)。受信したコードは再オープン禁止エントリと一緒に保持し、
    /// [`Session::stopped_outgoing_subgroup_error_code`] で参照できる。
    pub fn recv_data_stream_stop_sending(
        &mut self,
        stream_id: DataStreamId,
        error_code: Option<u64>,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // 保留 PUBLISH_DONE の flush は `reset_outgoing_data_stream_with_code` と対称に扱う。
        if let Some(request_id) = self
            .data_streams
            .outgoing_fill
            .get(&stream_id)
            .map(|stream| stream.request_id)
        {
            self.data_streams.outgoing_fill.remove(&stream_id);
            self.maybe_flush_pending_publish_done(request_id);
            return Ok(());
        }
        // open 中の stream を優先する。終端通知が先に届いた場合は、終端時に保持した識別情報
        // (`terminated_outgoing_subgroups`) から同じ判定に使う 4 値を得る。
        let stream_info = self
            .data_streams
            .outgoing
            .get(&stream_id)
            .map(|stream| {
                (
                    stream.request_id,
                    stream.track_alias,
                    stream.group_id,
                    stream.subgroup_id,
                )
            })
            .or_else(|| {
                self.data_streams
                    .terminated_outgoing_subgroups
                    .get(&stream_id)
                    .map(|stream| {
                        (
                            stream.request_id,
                            stream.track_alias,
                            stream.group_id,
                            stream.subgroup_id,
                        )
                    })
            });
        let Some((request_id, track_alias, group_id, subgroup_id)) = stream_info else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "STOP_SENDING received for unknown outgoing data stream id",
            ));
        };
        // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): STOP_SENDING を
        // 受けた Subgroup は再オープン禁止として request_id 単位で記録する。終端状態
        // (`StoppedByPeer` / `Reset`) とは独立に保持し、購読を再開する REQUEST_UPDATE
        // (PAUSED が 1 から 0 へ変わる) の受理まで解除しない。
        // FirstObjectId の未解決 subgroup は `None` で記録する。
        // peer が載せたエラーコードも同時に保持し、cancel の理由を参照できるようにする。
        // 終端済み stream の経路でも、終端時に `mark_reset` / `mark_fin` 済みの tracker へ
        // 後勝ちで `StoppedByPeer` を反映する (`mark_stop_sending` は ClosedFin を上書きしない)。
        self.stopped_outgoing_subgroups
            .entry(request_id)
            .or_default()
            .insert((track_alias, group_id, subgroup_id), error_code);
        if let Some(subgroup_id) = subgroup_id {
            self.my_subgroups
                .mark_stop_sending(track_alias, group_id, subgroup_id);
        }
        Ok(())
    }

    /// STOP_SENDING による再オープン禁止と、その判定に使う終端済み stream の保持情報を
    /// まとめて破棄する
    ///
    /// `stopped_outgoing_subgroups` と `data_streams.terminated_outgoing_subgroups` は
    /// 「STOP_SENDING を受けた Subgroup の再オープン禁止」という同一の状態を表すため、
    /// 保持期間を揃えて必ず同時に破棄する。呼び出し元は購読を再開する REQUEST_UPDATE
    /// (PAUSED 1→0) の受理 (`Session::send_ok_for_subscription` の適用) と
    /// [`Session::forget_subscription`] である。
    /// 保持情報だけが残ると、破棄済み subscription の終端 stream への STOP_SENDING を
    /// 誤って吸収しうるため、片方だけの破棄は行わない。
    pub(super) fn discard_outgoing_subgroup_cancel_tracking(&mut self, request_id: u64) {
        self.stopped_outgoing_subgroups.remove(&request_id);
        self.data_streams
            .terminated_outgoing_subgroups
            .retain(|_, stream| stream.request_id != request_id);
    }

    /// STOP_SENDING で再オープン禁止になった outgoing Subgroup のエラーコードを返す
    ///
    /// 外側の `Option` は「その Subgroup が STOP_SENDING を受けて再オープン禁止中か」を、
    /// 内側は「peer が載せたアプリケーションエラーコードを解釈できたか」を表す
    /// (内側の `None` の意味は [`RequestStreamEnd::Reset`] の `error_code` を参照する)。
    /// `subgroup_id` の `None` は FirstObjectId モードの未解決 subgroup を表す。
    /// 記録時のキーと完全一致する `(request_id, track_alias, group_id, subgroup_id)` の
    /// エントリだけを返す。再オープン禁止の判定 (`outgoing_subgroup_reopen_blocked`) は
    /// alias を共有する別 request のエントリも照合するため、本 API が `None` を返しても
    /// 再オープンが禁止されている場合がある。
    /// エントリは購読を再開する REQUEST_UPDATE の受理または
    /// `Session::forget_subscription` で破棄される。後着の STOP_SENDING を本エントリへ
    /// 写像するための終端済み stream の保持情報
    /// (`data_streams.terminated_outgoing_subgroups`) も同じ契機で破棄される
    /// (`Session::discard_outgoing_subgroup_cancel_tracking`)。
    pub fn stopped_outgoing_subgroup_error_code(
        &self,
        request_id: u64,
        track_alias: u64,
        group_id: u64,
        subgroup_id: Option<u64>,
    ) -> Option<Option<u64>> {
        self.stopped_outgoing_subgroups
            .get(&request_id)
            .and_then(|stopped| stopped.get(&(track_alias, group_id, subgroup_id)))
            .copied()
    }

    /// outgoing Subgroup が STOP_SENDING による再オープン禁止中か判定する
    ///
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): STOP_SENDING を
    /// 受けた Subgroup の再オープンは、購読を再開する REQUEST_UPDATE
    /// (PAUSED が 1 から 0 へ変わる) が受理された場合のみ許可する。Subgroup の同一性は
    /// `(track_alias, group_id, subgroup_id)` (alias 単位) であるため、alias を共有する
    /// 別 subscription の request_id からも再オープンできないよう全エントリを照合する
    /// (解除は停止ストリームを所有する request の PAUSED 1→0 のみ)。
    /// `subgroup_id` の `None` は FirstObjectId モードの未解決 subgroup を表す。
    ///
    /// [`Session::stopped_outgoing_subgroup_error_code`] が記録時の request_id と完全一致する
    /// エントリだけを返すのに対し、このメソッドは alias を共有する別 request のエントリも
    /// 含めて判定する。送信前に新しい Subgroup を開いてよいかを確かめる用途である。
    pub fn outgoing_subgroup_reopen_blocked(
        &self,
        track_alias: u64,
        group_id: u64,
        subgroup_id: Option<u64>,
    ) -> bool {
        self.stopped_outgoing_subgroups
            .values()
            .any(|stopped| stopped.contains_key(&(track_alias, group_id, subgroup_id)))
    }

    /// 受信 uni stream の type varint を Session に通知する
    ///
    /// control stream は対象外。caller は control stream を別途扱い、
    /// それ以外の uni stream について本 API を呼ぶ。
    ///
    /// draft §6.3 (Session initialization) に従い、SETUP 完了前の到着は `BeforeSessionEstablished`
    /// を返して caller に buffer 判断を委ねる。unknown stream type は draft §6.4.1
    /// (Unidirectional Streams) に従い `INVALID_STREAM_HEADER` で session を閉じる
    /// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
    pub fn recv_data_stream_type(
        &mut self,
        stream_id: DataStreamId,
        stream_type: u64,
    ) -> Result<DataStreamType, RecvDataStreamError> {
        if self.state != SessionState::Established {
            return Err(RecvDataStreamError::BeforeSessionEstablished);
        }
        if self.data_streams.incoming.contains_key(&stream_id) {
            return Err(RecvDataStreamError::InvalidInput(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "data stream type already registered for stream id",
            )));
        }
        let Some(kind) = classify_data_stream_type(stream_type) else {
            // draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams): 未知のストリーム型は
            // INVALID_STREAM_HEADER (0x200) でセッションを閉じる (MUST)。
            let err = SessionError::new(SESSION_INVALID_STREAM_HEADER, "unknown data stream type");
            self.fail(err.clone());
            return Err(RecvDataStreamError::Session(err));
        };
        // 破棄対象の保持集合に含まれる stream id への再通知は kind の分類のみ行い、
        // 再登録しない (DATA_STREAM_TIMEOUT の監視対象に戻さない。以降の受信・終端は
        // 保持集合のチェックで no-op で吸収される)
        if self.data_streams.discarded.contains_key(&stream_id) {
            return Ok(kind);
        }
        self.data_streams
            .incoming
            .insert(stream_id, IncomingDataStream::AwaitingHeader { kind });
        // draft-ietf-moq-transport-23 §11.5.1 (Padding Streams): padding stream は
        // 後続データ (ヘッダ・ Object) を持たないため、DATA_STREAM_TIMEOUT の
        // 監視対象に含めない。登録すると timestamp が永久に更新されず、
        // 必ず timeout を誘発してしまう。
        if kind != DataStreamType::Padding
            && let Some(now_ms) = self.timing.last_tick_ms
        {
            self.timing
                .data_stream_last_activity_ms
                .insert(stream_id, now_ms);
        }
        Ok(kind)
    }

    /// 受信した SUBGROUP_HEADER を Session に通知する
    ///
    /// unknown Track Alias は draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) に従い session close にせず、
    /// `UnknownTrackAlias` を返す。caller は stream を abandon するか、
    /// control message 到着を待って短時間 buffer するかを選べる。
    pub fn recv_subgroup_header(
        &mut self,
        stream_id: DataStreamId,
        header: &SubgroupHeader,
    ) -> Result<TrackDataAcceptance, SessionError> {
        self.require_established()?;
        // 保持集合に含まれる stream id (終端済みの破棄対象 stream) への再受信は
        // no-op で吸収する
        if self.data_streams.discarded.contains_key(&stream_id) {
            return Ok(TrackDataAcceptance::Discarded);
        }
        let mut cancelled_request_id = None;
        match self.data_streams.incoming.get(&stream_id) {
            Some(IncomingDataStream::AwaitingHeader {
                kind: DataStreamType::Subgroup,
            }) => {}
            Some(IncomingDataStream::AwaitingHeader {
                kind: DataStreamType::Fetch,
            }) => {
                // ストリーム型と受信ヘッダの種別が一致しない場合は
                // INVALID_STREAM_HEADER (0x200)。
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "subgroup header received on fetch stream",
                ));
            }
            Some(IncomingDataStream::Subgroup(stream)) => {
                if self.is_cancelled_terminated_subscription(stream.request_id)
                    && self
                        .live_attribution(stream.last_attributed_request_id)
                        .is_none()
                {
                    // キャンセル由来 Terminated に属し、生きた帰属先も無い既存 stream への
                    // 再 SUBGROUP_HEADER は破棄対象として no-op で吸収する。生きた帰属先が
                    // ある stream は帰属先にとって生きた stream なので吸収しない
                    cancelled_request_id = Some(stream.request_id);
                } else {
                    // 2 回目の SUBGROUP_HEADER は UNEXPECTED_MESSAGE (0x303)
                    // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
                    return Err(SessionError::new(
                        SESSION_UNEXPECTED_MESSAGE,
                        "subgroup header already received for stream id",
                    ));
                }
            }
            Some(IncomingDataStream::Fetch(_)) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "subgroup header received after fetch header",
                ));
            }
            Some(IncomingDataStream::AwaitingHeader {
                kind: DataStreamType::Padding,
            }) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "subgroup header received on padding stream",
                ));
            }
            Some(IncomingDataStream::Discarded { .. }) => {
                return Ok(TrackDataAcceptance::Discarded);
            }
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "subgroup header received for unknown stream id",
                ));
            }
        }
        if let Some(request_id) = cancelled_request_id {
            self.register_discarded_stream(stream_id, Some(request_id));
            return Ok(TrackDataAcceptance::Discarded);
        }

        // draft §3.1 (Subscriptions): alias は同一 Track の複数 subscription で共有されうる。
        // "the subscriber re-applies each subscription's filter to determine which subscription
        // a received Object belongs to."
        // header 時点で評価できるフィルタ (Location Filter の Group 部分・ SUBGROUP_FILTER ・
        // PRIORITY_FILTER) で候補を絞り、最初に通過した subscription に紐づける。
        // OBJECTID_FILTER と OBJECT_PROPERTY_FILTER は Object 受信時まで判定できないため
        // header 時点では評価対象外とする。
        let candidates = self.resolve_peer_track_alias(header.track_alias)?;
        if candidates.is_empty() {
            // draft §3.1.3 (Track Alias): キャンセル直後の遅延 Object は未知 alias ではなく
            // 「不要 Object」として破棄させる
            if self.peer_alias_is_tombstoned(header.track_alias) {
                // 新規 stream は破棄対象として登録する (forget 後は request_id が不明のため None)
                self.register_discarded_stream(stream_id, None);
                return Ok(TrackDataAcceptance::Discarded);
            }
            return Ok(TrackDataAcceptance::UnknownTrackAlias);
        }
        let subgroup_id = match header.subgroup_id {
            SubgroupIdMode::Zero => Some(0),
            SubgroupIdMode::Explicit(id) => Some(id),
            SubgroupIdMode::FirstObjectId => None,
        };
        // 候補を順に評価し、最初に通過した subscription に紐づける。
        // 候補ごとに異なる publisher_priority の解決と header 時点のフィルタ評価は
        // 入力の組み立てとして `evaluate_candidates` へ渡す。
        // キャンセル由来 `Terminated` の候補は受理対象から除外しつつフィルタ評価だけは
        // 実行し、合格したキャンセル由来候補のみの場合は `Discarded` で返り値を一意に決める
        // (draft §3.1.3 の「不要 Object として破棄」)。`Established` の候補が合格した場合は
        // 従来どおり受理する。
        let evaluation =
            self.evaluate_candidates(&candidates, |subscription| CandidateFilterInput::Header {
                group_id: header.group_id,
                subgroup_id,
                publisher_priority: subscription
                    .resolve_header_publisher_priority(header.publisher_priority),
            });
        let Some(request_id) = evaluation.matched_request_id else {
            if let Some(request_id) = evaluation.cancelled_request_id {
                // 合格した候補がキャンセル由来のみ。stream を破棄対象として登録し、
                // tombstone 判定にフォールバックしない (保持期間中は unknown alias 扱いに
                // してはならない。draft §3.1.3 の "rather than treating them as belonging to
                // an unknown Track Alias" に反する)。
                self.register_discarded_stream(stream_id, Some(request_id));
                return Ok(TrackDataAcceptance::Discarded);
            }
            return Ok(TrackDataAcceptance::FilteredOut);
        };
        if let Some(subgroup_id) = subgroup_id
            && let Err(err) =
                self.peer_subgroups
                    .open(header.track_alias, header.group_id, subgroup_id)
        {
            // 再オープン禁止違反 (§2.2 (Subgroups) / §11.3.2) は §12.1 の条件ではない
            let err = SessionError::new(SESSION_PROTOCOL_VIOLATION, err.reason());
            self.fail(err.clone());
            return Err(err);
        }
        if let Err(err) = self.note_incoming_stream_opened(request_id) {
            self.fail(err.clone());
            return Err(err);
        }
        // draft-ietf-moq-transport-23 §10.4 (DEFAULT PUBLISHER PRIORITY):
        // "Subgroups and Datagrams for this subscription inherit this priority, unless they
        // specifically override it." / "If omitted, the Default Publisher Priority is 128."
        //
        // SUBGROUP_HEADER の DEFAULT_PRIORITY bit が立っている (= `publisher_priority` が
        // `None`) 場合は override が無いので、Track Property の DEFAULT_PUBLISHER_PRIORITY を
        // 使い、それも無ければ既定値 128 を適用する。bit が立っていなければ header の値が
        // override になる。Subgroup 単位の検証とフィルタ評価で使うため、解決済みの値を
        // stream に保持する (購読単位の直近値は並行 Subgroup で上書きされるため使わない)。
        let resolved_priority = {
            let subscription = self
                .subscriptions
                .get(&request_id)
                .expect("subscription presence already checked by note_incoming_stream_opened");
            subscription.resolve_header_publisher_priority(header.publisher_priority)
        };
        self.data_streams.incoming.insert(
            stream_id,
            IncomingDataStream::Subgroup(IncomingSubgroupStream {
                request_id,
                track_alias: header.track_alias,
                group_id: header.group_id,
                subgroup_id,
                header_publisher_priority: header.publisher_priority,
                resolved_publisher_priority: resolved_priority,
                first_object_received: false,
                end_of_group: header.end_of_group,
                last_object_id: None,
                last_attributed_request_id: None,
                timeout_override_request_id: None,
            }),
        );
        // draft §12.1 (Malformed Tracks) 条件 1: 同一 Subgroup ID の直前 Object と
        // Publisher Priority が異なる場合を検出する。subgroup_id が確定している場合のみ
        // 記録できる (FirstObjectId モードは recv_subgroup_object で解決後に記録する)。
        if let Some(subgroup_id) = subgroup_id
            && let Err(err) = self.peer_subgroups.record_priority(
                header.track_alias,
                header.group_id,
                subgroup_id,
                resolved_priority,
            )
        {
            self.terminate_malformed_track(request_id, Some(stream_id), err.reason());
            return Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, err.reason()));
        }
        if let Some(now_ms) = self.timing.last_tick_ms {
            self.timing
                .data_stream_last_activity_ms
                .insert(stream_id, now_ms);
        }
        Ok(TrackDataAcceptance::Accepted)
    }

    /// `DecodedSubgroupObject` を Session に通知する
    ///
    /// caller は対応する `SubgroupStreamDecoder` を回し、header 受理後に object を
    /// 逐次通知する。`SubgroupIdMode::FirstObjectId` は最初の object 受信時に解決する。
    ///
    /// draft-ietf-moq-transport-23 §3.1 (Subscriptions): "Because subscriptions can share a
    /// Track Alias, the subscriber re-applies each subscription's filter to determine which
    /// subscription a received Object belongs to." に従い、header 時に紐づけた subscription
    /// だけでなく `resolve_peer_track_alias` の候補すべてへ `object_passes_filters` を
    /// 再適用し、最初に通過した (キャンセル由来 `Terminated` でない) subscription へ
    /// Object を帰属させる。
    /// `SubgroupIdMode::FirstObjectId` は `subgroup_id` を解決してからフィルタを評価する。
    ///
    /// 帰属先の候補は「キャンセル由来 `Terminated` を除く候補」である。PUBLISH_DONE 受信後の
    /// drain 中 `Terminated` (`publish_done` が `Some`) はキャンセル由来ではないため候補に含める
    /// (draft §9.9)。`Discarded` はキャンセル由来候補のみが合格した場合・破棄対象 stream
    /// (保持集合または `Discarded` variant)・候補消失のいずれかを表す。
    ///
    /// subscription スコープの状態 (`record_largest_received_location` / delivery timeout
    /// override / Object 系 tracker) は帰属した subscription にのみ更新する。フィルタ不通過でも
    /// wire 構造の整合と生存監視に必要な更新 (`first_object_received` / `last_object_id` /
    /// `subgroup_id` 解決 / `check_object_after_fin` / data stream activity) は行い、
    /// stream 会計は header 時に記録した request_id に維持する。受理した Object の帰属先は
    /// FIN 時の Group 終端確定 ([`recv_data_stream_closed`](Self::recv_data_stream_closed)) で
    /// 参照するため stream に記録する。
    /// Malformed Track (draft §12.1) の検出はフィルタ判定より優先し、終端対象は帰属先が
    /// 確定していれば帰属先、確定しなければ stream 所有者にする。あわせて同じ Track の
    /// subscriber 役の subscription / FETCH も sibling として終端される。
    ///
    /// 戻り値は帰属判定の結果:
    /// - `Accepted`: 帰属先が確定し状態を更新した
    /// - `FilteredOut`: 候補は存在するがどのフィルタも通らなかった
    /// - `Discarded`: キャンセル済み subscription への不要 Object などとして破棄した
    ///
    /// `FilteredOut` / `Discarded` を返した Object も payload は caller が読み出して
    /// 消費する契約である (stream に payload を残すと次の Object decode が
    /// `ProtocolViolation` になる)。
    ///
    /// header 受理済み stream では `UnknownTrackAlias` を返さない (header 受理後に
    /// subscription が忘れられた遅延 Object は破棄する。draft §3.1.3)。
    ///
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn recv_subgroup_object(
        &mut self,
        stream_id: DataStreamId,
        object: &DecodedSubgroupObject,
    ) -> Result<TrackDataAcceptance, SessionError> {
        self.require_established()?;
        // 段階 1: 受信 stream の状態を取得する
        // (破棄対象 stream への object 受信は no-op で吸収する)
        let Some(stream) = self.take_incoming_subgroup_object(stream_id, object.object_id)? else {
            return Ok(TrackDataAcceptance::Discarded);
        };

        // 段階 2: subgroup_id を解決する
        let resolved_subgroup_id = self.resolve_object_subgroup_id(stream_id, &stream, object)?;

        // 段階 3: 帰属判定
        let object_request_id = match self.attribute_subgroup_object(
            stream_id,
            &stream,
            object,
            resolved_subgroup_id,
        )? {
            ObjectAttribution::Accepted(request_id) => request_id,
            ObjectAttribution::Rejected(acceptance) => return Ok(acceptance),
        };

        // 段階 4: 受理後の状態更新
        // 段階 1 の写しは更新前の値を持つため、`first_object_received` が false なら
        // 今回の Object が Subgroup の先頭である
        let is_first_object = !stream.first_object_received;
        self.accept_subgroup_object(
            stream_id,
            &stream,
            object,
            object_request_id,
            resolved_subgroup_id,
            is_first_object,
        )?;
        Ok(TrackDataAcceptance::Accepted)
    }

    /// [`recv_subgroup_object`](Self::recv_subgroup_object) の段階 1: 受信 stream の状態を取得する
    ///
    /// 破棄対象の stream (破棄対象の保持集合または `Discarded` variant) への Object 受信は
    /// no-op で吸収するため `Ok(None)` を返す。`Subgroup` variant 以外の状態への Object 受信は
    /// `MALFORMED_OBJECT` (ヘッダ未受信) または `INVALID_STREAM_HEADER` (stream 種別の不一致)
    /// である (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
    ///
    /// 返す写しは本段階の更新前の値を持つ。先頭 Object フラグが `false` なら、これから処理する
    /// Object が Subgroup の先頭である。wire 構造に属する更新 (先頭 Object フラグ、最終 Object ID、
    /// DATA_STREAM_TIMEOUT 用の activity) はフィルタ判定の結果に依存させない。
    fn take_incoming_subgroup_object(
        &mut self,
        stream_id: DataStreamId,
        object_id: u64,
    ) -> Result<Option<IncomingSubgroupStream>, SessionError> {
        // 破棄対象 stream への object 受信は no-op で吸収する (保持集合・ Discarded variant)
        if self.data_streams.discarded.contains_key(&stream_id) {
            return Ok(None);
        }
        let stream = match self.data_streams.incoming.get_mut(&stream_id) {
            Some(IncomingDataStream::Subgroup(stream)) => {
                let snapshot = *stream;
                // 先頭 Object フラグはフィルタ不通過でも立てる (wire 構造の整合を
                // フィルタ判定に依存させない)
                stream.first_object_received = true;
                // FIN 時に Group 終端を確定するため最終 Object ID を覚えておく
                // (draft §11.3.1 (Subgroup Header) の END_OF_GROUP bit)。
                // フィルタ不通過でも記録し、wire 構造の整合をフィルタ判定に依存させない。
                stream.last_object_id = Some(object_id);
                snapshot
            }
            Some(IncomingDataStream::AwaitingHeader { .. }) => {
                // ヘッダ無しで Object を復号することはできないため MALFORMED_OBJECT (0x201)
                // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
                return Err(SessionError::new(
                    SESSION_MALFORMED_OBJECT,
                    "subgroup object received before subgroup header",
                ));
            }
            Some(IncomingDataStream::Fetch(_)) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "subgroup object received on fetch stream",
                ));
            }
            Some(IncomingDataStream::Discarded { .. }) => {
                return Ok(None);
            }
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "subgroup object received for unknown stream id",
                ));
            }
        };
        // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の
        // DATA_STREAM_TIMEOUT (0x12) は "fields of a stream header or an object header within
        // a data stream" も activity に含む。フィルタ不通過の Object でも受信し続けている
        // stream を timeout で閉じないよう更新する。
        if let Some(now_ms) = self.timing.last_tick_ms {
            self.timing
                .data_stream_last_activity_ms
                .insert(stream_id, now_ms);
        }
        Ok(Some(stream))
    }

    /// [`recv_subgroup_object`](Self::recv_subgroup_object) の段階 2: Object の subgroup_id を解決する
    ///
    /// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) の SUBGROUP_ID_MODE 0b01:
    /// "the Subgroup ID is the Object ID of the first Object transmitted in this Subgroup"。
    /// SUBGROUP_FILTER を解決済み subgroup_id で評価するため、フィルタ評価より先に解決する。
    /// フィルタ不通過でも wire 構造上の解決は済ませる (以後の Malformed Track 検出と
    /// 再オープン追跡に必要)。
    ///
    /// 条件 1: FirstObjectId モードで subgroup_id が遅延解決された場合、header 時点では
    /// 記録できないためここで priority を記録する。フィルタ不通過でも記録する
    /// (Subgroup 単位の wire 構造の整合)。priority は stream が header 時点で保持した
    /// 解決値を使う (購読単位の直近値は並行 Subgroup で上書きされるため使わない)。
    /// 購読が回収済みの stream は wire 構造の追跡対象にしない (record_priority を
    /// 呼ばない。既存挙動を維持)。
    ///
    /// 戻り値は解決済み subgroup_id (Zero / Explicit は header 時点、FirstObjectId は本段階で確定)。
    fn resolve_object_subgroup_id(
        &mut self,
        stream_id: DataStreamId,
        stream: &IncomingSubgroupStream,
        object: &DecodedSubgroupObject,
    ) -> Result<Option<u64>, SessionError> {
        let resolve_subgroup_id = stream.subgroup_id.is_none();
        if resolve_subgroup_id {
            if let Err(err) =
                self.peer_subgroups
                    .open(stream.track_alias, stream.group_id, object.object_id)
            {
                // 再オープン禁止違反 (§2.2 (Subgroups) / §11.3.2) は §12.1 の条件ではない
                let err = SessionError::new(SESSION_PROTOCOL_VIOLATION, err.reason());
                self.fail(err.clone());
                return Err(err);
            }
            let resolved = self
                .data_streams
                .incoming
                .get_mut(&stream_id)
                .and_then(IncomingDataStream::subgroup_mut);
            match resolved {
                Some(stream) => stream.subgroup_id = Some(object.object_id),
                None => {
                    return Err(SessionError::new(
                        SESSION_PROTOCOL_VIOLATION,
                        "subgroup stream state changed before first object",
                    ));
                }
            }
        }
        // 解決済み subgroup_id (Zero / Explicit は header 時点、FirstObjectId は直前で確定)
        let resolved_subgroup_id = self
            .data_streams
            .incoming
            .get(&stream_id)
            .and_then(IncomingDataStream::as_subgroup)
            .and_then(|stream| stream.subgroup_id);
        if resolve_subgroup_id
            && let Some(resolved_subgroup_id) = resolved_subgroup_id
            && self.subscriptions.contains_key(&stream.request_id)
            && let Err(err) = self.peer_subgroups.record_priority(
                stream.track_alias,
                stream.group_id,
                resolved_subgroup_id,
                stream.resolved_publisher_priority,
            )
        {
            self.terminate_malformed_track(stream.request_id, Some(stream_id), err.reason());
            return Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, err.reason()));
        }
        Ok(resolved_subgroup_id)
    }

    /// [`recv_subgroup_object`](Self::recv_subgroup_object) の段階 3: Object の帰属先を決める
    ///
    /// draft §3.1 (Subscriptions): "the subscriber re-applies each subscription's filter
    /// to determine which subscription a received Object belongs to."
    /// 候補を順に評価し、最初に通過した Established な subscription に帰属させる。
    /// キャンセル由来 `Terminated` の候補は帰属対象から除外しつつフィルタ評価だけは実行し、
    /// 合格した候補がキャンセル由来のみの場合は `Discarded` を返す
    /// (datagram の `recv_object_datagram` と同じ規則。draft §3.1.3)。
    ///
    /// draft §12.1 (Malformed Tracks) 条件 2 (FIN 済み Subgroup への最終 Object ID より大きい
    /// Object) の検出はフィルタ判定より優先する。終端対象は帰属が確定していれば帰属先、
    /// 確定しなければ stream 所有者にする (Object を受理するはずの subscription を Malformed
    /// として cancel する)。あわせて同じ Track の subscriber 役の subscription / FETCH も
    /// sibling として終端される。この場合も subscription スコープの状態更新は行わない。
    fn attribute_subgroup_object(
        &mut self,
        stream_id: DataStreamId,
        stream: &IncomingSubgroupStream,
        object: &DecodedSubgroupObject,
        resolved_subgroup_id: Option<u64>,
    ) -> Result<ObjectAttribution, SessionError> {
        // draft §12.1 (Malformed Tracks) 条件 2: FIN 済み Subgroup に対して最終 Object ID より
        // 大きい Object ID の Object が来たら Malformed Track。フィルタ不通過でも wire 構造の
        // 整合として検出する。終端対象は帰属先が確定してから決めるため (共有 Track Alias では
        // 帰属先が stream 所有者と異なりうる)、ここでは理由だけを保持する。
        let fin_violation = resolved_subgroup_id.and_then(|resolved_subgroup_id| {
            self.peer_subgroups.check_object_after_fin(
                stream.track_alias,
                stream.group_id,
                resolved_subgroup_id,
                object.object_id,
            )
        });
        let candidates = self.resolve_peer_track_alias(stream.track_alias)?;
        if candidates.is_empty() {
            // header 受理済み stream では未知 alias を返さない。header 受理後に subscription が
            // 忘れられた場合の遅延 Object は不要 Object として破棄する (draft §3.1.3)。
            // Malformed Track の検出はフィルタ判定より優先する (帰属先が無いため stream の
            // 所有者を終端する)。
            if let Some(reason) = fin_violation {
                let err = SessionError::new(SESSION_PROTOCOL_VIOLATION, reason);
                self.terminate_malformed_track(stream.request_id, Some(stream_id), reason);
                return Err(err);
            }
            return Ok(ObjectAttribution::Rejected(TrackDataAcceptance::Discarded));
        }
        let evaluation = self.evaluate_candidates(&candidates, |subscription| {
            // PRIORITY_FILTER は wire の SUBGROUP_HEADER が持つ Publisher Priority を
            // 候補ごとに解決して評価する (header の `header_passes_filters` と同じ規則)。
            // 購読単位では直近 header の解決値を保持しないため、候補ごとに解決する。
            let publisher_priority =
                subscription.resolve_header_publisher_priority(stream.header_publisher_priority);
            CandidateFilterInput::Object(ObjectFilterInput {
                location: Location {
                    group_id: stream.group_id,
                    object_id: object.object_id,
                },
                subgroup_id: resolved_subgroup_id,
                publisher_priority,
                properties_bytes: object.properties_bytes.as_deref(),
            })
        });
        if let Some(reason) = fin_violation {
            let err = SessionError::new(SESSION_PROTOCOL_VIOLATION, reason);
            let target_request_id = evaluation.matched_request_id.unwrap_or(stream.request_id);
            self.terminate_malformed_track(target_request_id, Some(stream_id), reason);
            return Err(err);
        }
        let Some(object_request_id) = evaluation.matched_request_id else {
            // 合格した候補がキャンセル由来のみなら不要 Object として破棄し、どの候補も
            // 通らなければフィルタ不通過として返す。どちらも subscription スコープの状態は
            // 更新しない (wire 構造と生存監視の更新は段階 1 で完了している)。
            return Ok(ObjectAttribution::Rejected(
                if evaluation.cancelled_request_id.is_some() {
                    TrackDataAcceptance::Discarded
                } else {
                    TrackDataAcceptance::FilteredOut
                },
            ));
        };
        Ok(ObjectAttribution::Accepted(object_request_id))
    }

    /// [`recv_subgroup_object`](Self::recv_subgroup_object) の段階 4: 受理した Object を反映する
    ///
    /// subscription スコープの状態だけを更新する。wire 構造と生存監視の更新は段階 1、
    /// Malformed Track 条件 2 の判定は段階 3 で完了している。
    fn accept_subgroup_object(
        &mut self,
        stream_id: DataStreamId,
        stream: &IncomingSubgroupStream,
        object: &DecodedSubgroupObject,
        object_request_id: u64,
        resolved_subgroup_id: Option<u64>,
        is_first_object: bool,
    ) -> Result<(), SessionError> {
        let group_id = stream.group_id;
        // Object Properties を 1 度だけ decode する。framing は wire 経路の
        // `SubgroupObject::decode` が保証するが、手組みの `DecodedSubgroupObject` を渡す
        // API 経路ではここで framing 違反も検出する。先頭 Object の delivery timeout
        // override、§12.1 条件 3/4/5 の gap 検証、§12.1 条件 6 の immutable properties 比較の
        // 3 用途で使い回す。
        let decoded_properties = match decode_object_properties(object.properties_bytes.as_deref())
        {
            Ok(properties) => properties,
            Err(msg_err) => {
                // Malformed Track の cancel 理由は静的な文言を要求するため、
                // SessionError へ包む前に取り出しておく
                let reason = msg_err.reason();
                let err = session_error_from_data_message(msg_err);
                self.terminate_malformed_track(object_request_id, Some(stream_id), reason);
                return Err(err);
            }
        };
        // draft-ietf-moq-msf-02 §12.1 (Compression Signaling): Track Property と Object
        // Property の両方に MSF_COMPRESSION があると MUST NOT に反する。Track Property を
        // 優先して Object Property を無視せず、Malformed Track として購読を cancel する。
        let compression_conflict = {
            let track = self
                .subscriptions
                .get(&object_request_id)
                .map(|subscription| subscription.peer_msf_compression());
            let object = decoded_properties
                .as_ref()
                .map(crate::session::compression::object_compression)
                .transpose();
            matches!((track, object), (Some(Ok(Some(_))), Ok(Some(_))))
        };
        if compression_conflict {
            let reason = "track and object MSF_COMPRESSION are both set";
            self.terminate_malformed_track(object_request_id, Some(stream_id), reason);
            return Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, reason));
        }
        // draft-ietf-moq-msf-02 §12.1.1 / §12.1.2: 未サポートの値 (2 以上) は payload を
        // 処理してはならない。Track Property 版は track の unsubscribe を促すが、ここでは
        // 当該 Object を受理せず track は継続する。
        let unsupported_compression = {
            let track = self
                .subscriptions
                .get(&object_request_id)
                .map(|subscription| subscription.peer_msf_compression());
            let object = decoded_properties
                .as_ref()
                .map(crate::session::compression::object_compression)
                .transpose();
            matches!(track, Some(Err(MessageError::UnsupportedCompression(_))))
                || matches!(object, Err(MessageError::UnsupportedCompression(_)))
        };
        if unsupported_compression {
            return Ok(());
        }
        // draft-ietf-moq-transport-23 §10.1 / §10.2: subgroup の先頭 object に付与された
        // SUBGROUP_DELIVERY_TIMEOUT / OBJECT_DELIVERY_TIMEOUT は Track-level 値を
        // per-subgroup で上書きする。先頭以外の object では無視される。
        // 帰属先の subscription にのみ適用する (フィルタ不通過の object は反映しない)。
        if is_first_object && let Some(properties) = decoded_properties.as_ref() {
            let subgroup_timeout = properties.subgroup_delivery_timeout();
            let object_timeout = properties.object_delivery_timeout();
            if (subgroup_timeout.is_some() || object_timeout.is_some())
                && let Some(resolved_subgroup_id) = resolved_subgroup_id
                && let Some(subscription) = self.subscriptions.get_mut(&object_request_id)
            {
                subscription.delivery_timeouts.subgroup_overrides.insert(
                    (group_id, resolved_subgroup_id),
                    (subgroup_timeout, object_timeout),
                );
                // override の削除は stream 所有者ではなく登録先 (Object の帰属先) で
                // 行う必要があるため、登録先の request_id を stream に記録する
                if let Some(stream) = self
                    .data_streams
                    .incoming
                    .get_mut(&stream_id)
                    .and_then(IncomingDataStream::subgroup_mut)
                {
                    stream.timeout_override_request_id = Some(object_request_id);
                }
            }
        }

        let received_location = Location {
            group_id,
            object_id: object.object_id,
        };
        if let Some(subscription) = self.subscriptions.get_mut(&object_request_id) {
            subscription.record_largest_received_location(received_location);
        }

        // draft §11.1.1 (Object Status) / §12.1 (Malformed Tracks): 終端宣言後の Object は
        // Malformed Track にあたる。同じ Track の subscription / FETCH を cancel する。
        if let Some(reason) = self.object_after_track_end(object_request_id, &received_location) {
            let err = SessionError::new(SESSION_PROTOCOL_VIOLATION, reason);
            self.terminate_malformed_track(object_request_id, Some(stream_id), reason);
            return Err(err);
        }
        // draft §11.1.1 (Object Status): End of Group / End of Track を状態として記録する
        self.record_object_status_end(object_request_id, group_id, object.object_id, object.status);
        // draft §12.1 (Malformed Tracks) 条件 3/4/5 / 条件 10: Object の存在と
        // PRIOR_GROUP_ID_GAP / PRIOR_OBJECT_ID_GAP の一貫性を Track 単位の履歴へ記録する。
        // 不存在区間内の Object や既出 Object を覆う Gap は Malformed Track として
        // 同じ Track の subscription / FETCH を cancel する。
        self.observe_peer_object(
            object_request_id,
            Some(stream_id),
            received_location,
            decoded_properties.as_ref(),
        )?;
        // draft §12.1 (Malformed Tracks) 条件 6/7, §7.1 (Caching Relays):
        // 重複 Object の Delivery Mode / Subgroup ID / Priority と、条件 6 の
        // Payload / immutable properties の一貫性を検証する。
        // subgroup stream 経由なので DeliveryMode::Subgroup。Priority は stream が header 時点で
        // 保持した Subgroup 単位の解決値を使う (購読単位の直近値は並行 Subgroup の header で
        // 上書きされるため、別 Subgroup の header 受信後に同一 Subgroup の Object を再受信すると
        // 直近値では priority 不一致を誤検出する)。
        let immutables = decoded_properties
            .as_ref()
            .and_then(ObjectProperties::immutable_properties);
        let payload_key = payload_key_of(object.status, Some(object.payload_length));
        // group 順序は subscription の実効値 (draft-ietf-moq-transport-23 §5.1.1。GROUP_ORDER
        // parameter を優先し、無ければ DEFAULT_PUBLISHER_GROUP_ORDER Track Property (§10.5)) を
        // tracker の生成時に渡す。tracker は group の変化に応じた prune と上限超過時の破棄方向に
        // これを使う。
        let ascending = self.is_ascending_group_order(object_request_id);
        if let Err(mismatch) = self
            .peer_object_fields
            .entry(object_request_id)
            .or_insert_with(|| ObjectFieldTracker::new(ascending))
            .observe_object_fields_with_content(
                group_id,
                object.object_id,
                DeliveryMode::Subgroup,
                resolved_subgroup_id,
                stream.resolved_publisher_priority,
                immutables,
                Some(&payload_key[..]),
            )
        {
            self.terminate_malformed_track(object_request_id, Some(stream_id), mismatch.reason);
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                mismatch.reason,
            ));
        }
        // FIN 時の Group 終端確定は stream 所有者ではなく Object の帰属先に反映するため、
        // 受理した帰属先を記録する (フィルタ不通過・破棄の Object では更新しない)
        match self
            .data_streams
            .incoming
            .get_mut(&stream_id)
            .and_then(IncomingDataStream::subgroup_mut)
        {
            Some(stream) => stream.last_attributed_request_id = Some(object_request_id),
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "subgroup stream state changed before accepted object",
                ));
            }
        }
        Ok(())
    }

    /// 自端点が送る FETCH_HEADER を Session に通知する (draft §11.4.1 (Fetch Header))
    ///
    /// publisher 側の FETCH が Established であることを検証し、outgoing FETCH stream として
    /// 登録する。§11.4.1 の FETCH_HEADER は Request ID のみを持つので引数もそれだけである。
    ///
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn send_fetch_header(
        &mut self,
        stream_id: DataStreamId,
        request_id: u64,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        if self.data_streams.outgoing.contains_key(&stream_id)
            || self.data_streams.outgoing_fetch.contains_key(&stream_id)
            || self.data_streams.outgoing_fill.contains_key(&stream_id)
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing data stream id already registered",
            ));
        }
        let fetch = self.fetches.get(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "fetch not found for outgoing fetch stream",
            )
        })?;
        if fetch.my_role != TrackRole::Publisher {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fetch stream requires publisher role",
            ));
        }
        if fetch.state != FetchState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fetch stream requires Established fetch",
            ));
        }
        self.data_streams.outgoing_fetch.insert(
            stream_id,
            OutgoingFetchStream {
                request_id,
                range: None,
                range_filters: SubscriptionRangeFilters::default(),
            },
        );
        Ok(())
    }

    /// 自端点が送る fill fetch stream の FETCH_HEADER を Session に通知する
    /// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §11.4.1 (Fetch Header))
    ///
    /// `SessionEvent::OpenFillFetchStream` を受けたアプリが uni stream を開き、
    /// FETCH_HEADER (起因 SUBSCRIBE / PUBLISH / REQUEST_UPDATE の Request ID を載せる) を
    /// 書いたときに呼ぶ。`fill_request_id` には FETCH_HEADER に載せた値
    /// (= `SessionEvent::OpenFillFetchStream::request_id`) をそのまま渡す。
    /// 初回 fill (SUBSCRIBE / PUBLISH 起因) は subscription の Request ID そのもの、
    /// REQUEST_UPDATE 起因の fill は REQUEST_UPDATE 自身の Request ID であり、
    /// 後者は購読へ解決してから会計する。
    /// 通常の FETCH 応答 (`send_fetch_header`) とは異なり
    /// `Fetch` 状態に紐づかず subscription に direct に紐づくため、1 つの
    /// subscription に複数本が同時に開くことがある。
    ///
    /// 失敗条件: 未確立セッション / `stream_id` の二重登録 / 未知 subscription /
    /// 非 publisher 役 / `Terminated` subscription。SUBSCRIBE 処理直後の
    /// `Pending` は許容する (確立前の Object 送出可否はアプリが判断する)。
    ///
    /// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): Stream Count は fill fetch
    /// stream を含むため、登録時に `published_count` を加算する。アプリは
    /// `send_publish_done` の `stream_count` に fill stream 数を含めること。
    ///
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn send_fill_fetch_header(
        &mut self,
        stream_id: DataStreamId,
        fill_request_id: u64,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        if self.data_streams.outgoing.contains_key(&stream_id)
            || self.data_streams.outgoing_fetch.contains_key(&stream_id)
            || self.data_streams.outgoing_fill.contains_key(&stream_id)
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing data stream id already registered",
            ));
        }
        // draft-ietf-moq-transport-23 §3.4 (Fill Semantics): 引数は FETCH_HEADER に
        // 載せた起因メッセージの Request ID。REQUEST_UPDATE 起因の fill では購読の
        // Request ID と異なるため購読へ解決してから、Stream Count と索引を会計する。
        let Some(subscription_request_id) = self.resolve_fill_subscription(fill_request_id) else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for outgoing fill fetch stream",
            ));
        };
        let subscription = self
            .subscriptions
            .get(&subscription_request_id)
            .expect("resolve_fill_subscription guarantees subscription presence");
        if subscription.my_role != TrackRole::Publisher {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fill fetch stream requires publisher role",
            ));
        }
        // SUBSCRIBE 処理直後 (Pending) の fill 開設を許す。確立前の Object 送出可否は
        // アプリが判断する。Terminated からの開設は認めない。
        if subscription.state == SubscriptionState::Terminated {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fill fetch stream requires non-terminated subscription",
            ));
        }
        let subscription = self
            .subscriptions
            .get_mut(&subscription_request_id)
            .expect("subscription presence already checked above");
        let counts = &mut subscription.stream_counts;
        counts.published_count = counts
            .published_count
            .checked_add(1)
            .ok_or(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "published stream count overflow",
            ))?;
        // draft-ietf-moq-transport-23 §3.4 (Fill Semantics): `maybe_open_fill_stream` が
        // 計算した effective fill range を取り出し、送信 Object の Location 検証に使う。
        // 同じ subscription に複数 stream を開く場合は計算順に消費する。
        let pending_open = self
            .pending_fill_ranges
            .get_mut(&subscription_request_id)
            .and_then(|ranges| ranges.pop_front());
        if let Some(ranges) = self.pending_fill_ranges.get(&subscription_request_id)
            && ranges.is_empty()
        {
            self.pending_fill_ranges.remove(&subscription_request_id);
        }
        let (range, range_filters) = match pending_open {
            Some(open) => (Some((open.start, open.end)), open.range_filters),
            None => (None, SubscriptionRangeFilters::default()),
        };
        self.data_streams.outgoing_fill.insert(
            stream_id,
            OutgoingFetchStream {
                request_id: subscription_request_id,
                range,
                range_filters,
            },
        );
        Ok(())
    }

    /// 自端点が送る FETCH Object を Session に通知する (draft §11.4.1 (Fetch Header))
    ///
    /// Object の Location を要求範囲と照合し、範囲外なら `SendRequestError::LocalFilterMismatch`
    /// で拒否する (draft-ietf-moq-transport-23 §3.3.1 (Location Filters): "A publisher MUST NOT
    /// send objects from outside the requested range.")。判定に使う範囲は次のとおり。
    /// - 通常の FETCH 応答: `Fetch::fetch_start` / `Fetch::request_end` (要求が明示した終端)
    ///   と、`send_fetch_ok` が確定した `Fetch::end_location` (応答範囲の終端を超えないこと)。
    ///   `request_end` は End を省略した要求では `None` になるが、応答を送れるのは
    ///   `send_fetch_ok` の後 (`send_fetch_header` が `Established` を要求する) ため、
    ///   終端は `end_location` で必ず抑止される。
    /// - fill fetch stream: `maybe_open_fill_stream` が計算した effective fill range
    ///   (`OutgoingFetchStream::range`)。range が不明なら判定をスキップする。
    ///
    /// Range Filters (§3.3.2) は `send_fetch_object_with_context` と同様に評価されるが、
    /// 本 API は Subgroup ID / Publisher Priority / Object Properties を渡せないため、
    /// これらの文脈を要するフィルタがある場合は `send_fetch_object_with_context` を使うこと。
    /// End of Range (§11.4.2) は Object ではないため
    /// [`send_fetch_end_of_range`](Self::send_fetch_end_of_range) を使う。
    pub fn send_fetch_object(
        &mut self,
        stream_id: DataStreamId,
        location: &Location,
    ) -> Result<(), SendRequestError> {
        self.send_fetch_object_with_context(
            stream_id,
            location,
            None,
            PUBLISHER_PRIORITY_DEFAULT,
            None,
        )
    }

    /// FETCH 応答 Object を、Range Filter の評価に必要な文脈付きで送信する
    ///
    /// draft-ietf-moq-transport-23 §3.3.3 (Combining Filters): "The publisher MUST forward
    /// only objects that pass all filters." FETCH 要求に Range Filter (SUBGROUP_FILTER /
    /// OBJECTID_FILTER / PRIORITY_FILTER / OBJECT_PROPERTY_FILTER) が含まれる場合、本 API は
    /// [`Location`] に加えて Subgroup ID / Publisher Priority / Object Properties を使って
    /// Pass を判定し、通らない Object を [`SendRequestError::LocalFilterMismatch`] で拒否する。
    ///
    /// `subgroup_id` が `None` の場合は SUBGROUP_FILTER を評価しない (datagram と同じ扱い。
    /// fetch Object の Subgroup ID は省略可能であり、省略時は Subgroup に属さない)。
    /// `properties_bytes` は Object Properties の生バイト列 (Properties Length を除く
    /// プロパティ本体) で、[`ObjectProperties`] として解釈する。
    /// フィルタが無い場合は従来の [`send_fetch_object`](Self::send_fetch_object) と同じ検証だけを行う。
    pub fn send_fetch_object_with_context(
        &mut self,
        stream_id: DataStreamId,
        location: &Location,
        subgroup_id: Option<u64>,
        publisher_priority: u8,
        properties_bytes: Option<&[u8]>,
    ) -> Result<(), SendRequestError> {
        self.require_established()?;
        if let Some(stream) = self.data_streams.outgoing_fill.get(&stream_id) {
            if let Some((start, end)) = stream.range.as_ref()
                && (location < start || location > end)
            {
                return Err(SendRequestError::LocalFilterMismatch);
            }
            if self.has_local_msf_compression(stream.request_id)
                && crate::session::compression::object_properties_have_compression(properties_bytes)
            {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "track and object MSF_COMPRESSION are both set",
                )
                .into());
            }
            if !stream.range_filters.is_empty() {
                let object_properties = properties_bytes
                    .and_then(|bytes| ObjectProperties::decode(bytes).ok().map(|(props, _)| props));
                let input = ObjectFilterInput {
                    location: *location,
                    subgroup_id,
                    publisher_priority,
                    properties_bytes,
                };
                if !super::subscription::validation::range_filters_pass(
                    &stream.range_filters,
                    &input,
                    object_properties.as_ref(),
                ) {
                    return Err(SendRequestError::LocalFilterMismatch);
                }
            }
            return Ok(());
        }
        let Some(stream) = self.data_streams.outgoing_fetch.get(&stream_id) else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fetch object sent before fetch header",
            )
            .into());
        };
        let request_id = stream.request_id;
        // draft-ietf-moq-msf-02 §12.1 (Compression Signaling): Track Property を設定した
        // track では Object Property の MSF_COMPRESSION を使ってはならない (MUST NOT)。
        if self.has_local_msf_compression(request_id)
            && crate::session::compression::object_properties_have_compression(properties_bytes)
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "track and object MSF_COMPRESSION are both set",
            )
            .into());
        }
        let Some(fetch) = self.fetches.get(&request_id) else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fetch stream refers to unknown fetch",
            )
            .into());
        };
        if !super::subscription::validation::location_filter_pass(
            fetch.fetch_start.as_ref(),
            fetch.request_end.as_ref(),
            location,
        ) {
            return Err(SendRequestError::LocalFilterMismatch);
        }
        // 応答範囲の終端 (要求の End と LARGEST_OBJECT から `send_fetch_ok` が確定した値) を
        // 超える Object は送らない
        if let Some(end) = fetch.end_location.as_ref()
            && location > end
        {
            return Err(SendRequestError::LocalFilterMismatch);
        }
        // draft-ietf-moq-transport-23 §3.3.3 (Combining Filters): "The publisher MUST forward
        // only objects that pass all filters." Location Filter に加えて Object 系 Range Filter
        // を評価する。Object Properties のデコードに失敗した場合は OBJECT_PROPERTY_FILTER を
        // 満たせないものとして扱う (フィルタが無ければ影響しない)。
        if !fetch.range_filters.is_empty() {
            let object_properties = properties_bytes
                .and_then(|bytes| ObjectProperties::decode(bytes).ok().map(|(props, _)| props));
            let input = ObjectFilterInput {
                location: *location,
                subgroup_id,
                publisher_priority,
                properties_bytes,
            };
            if !super::subscription::validation::range_filters_pass(
                &fetch.range_filters,
                &input,
                object_properties.as_ref(),
            ) {
                return Err(SendRequestError::LocalFilterMismatch);
            }
        }
        Ok(())
    }

    /// 自端点が送る End of Range を Session に通知する (draft §11.4.2 (End of Range))
    ///
    /// End of Range は Object ではないため Location 検証を行わず、stream が登録済みである
    /// ことだけを検証する。通常の FETCH 応答 / fill fetch stream のどちらでも使える。
    pub fn send_fetch_end_of_range(&mut self, stream_id: DataStreamId) -> Result<(), SessionError> {
        self.require_established()?;
        let known = self.data_streams.outgoing_fetch.contains_key(&stream_id)
            || self.data_streams.outgoing_fill.contains_key(&stream_id);
        if !known {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fetch end of range sent before fetch header",
            ));
        }
        Ok(())
    }

    /// 自端点が開いた FETCH data stream の終端を Session に通知する
    ///
    /// outgoing FETCH stream の索引から除去し、fetch エントリに「データストリーム終端済み」
    /// (`data_stream_finished`) を記録する。この記録により、publisher 側の fetch は
    /// `Established` のままでも `forget_fetch` で破棄可能になる
    /// (draft-ietf-moq-transport-23 §3.2.4 の "It can remove all FETCH state after closing
    /// the data stream with a FIN.")。FETCH の制御状態 (Pending / Established / Terminated)
    /// 自体は変更しない。stream の早期終了は §6.4.1 (Unidirectional Streams) により
    /// 制御状態には影響しない。
    ///
    /// FIN での正常終端だけでなく、RESET での終端も同じ API で通知する。
    /// draft-ietf-moq-transport-23 §3.2.4: "The Publisher can remove fetch state as soon as it
    /// has received a STOP_SENDING. It MUST reset the bidi request stream and unidirectional
    /// data stream associated with the FETCH." (STOP_SENDING 受信後) の reset 実行後に、
    /// この API を呼んで終端を通知する (終端種別は区別しない)。
    /// なお draft-ietf-moq-transport-23 §9.5.1: "When a REQUEST_UPDATE fails for a FETCH, the
    /// publisher MUST reset the FETCH data stream." (REQUEST_UPDATE 失敗応答後) の reset は
    /// `send_request_error` が Session から自動発行するため、本 API を呼ぶ必要はない
    /// (outgoing_fetch エントリの除去と `data_stream_finished` 記録も自動で行われる)。
    /// fill fetch stream (draft-ietf-moq-transport-23 §3.4) の終端通知も本 API で行う
    /// (fill stream には `Fetch` 状態がないため `data_stream_finished` 記録は行わない)。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    ///
    /// 本 API は保留 PUBLISH_DONE の flush 契機にはならない。保留が発生する
    /// ([`send_request_error`](Self::send_request_error) の失敗応答) 時点で、open 中の
    /// fill fetch stream は `send_err_for_subscription` が §3.4.1 の MUST に従って
    /// 先に reset するため、保留中に open であり続ける fill fetch stream は存在しない
    /// (subscription が Terminated の間は `send_fill_fetch_header` も拒否する)。
    /// STOP_SENDING を受けた publisher 役 FETCH の cancel では Session が open な outgoing
    /// FETCH data stream を自動 reset する (draft-ietf-moq-transport-23 §3.2.4 (Fetch State
    /// Management) の MUST)。自動 reset した stream への本 API は `Ok(())` を返す。
    /// 未知の stream id は従来どおり `SESSION_PROTOCOL_VIOLATION` である。
    pub fn send_fetch_data_stream_closed(
        &mut self,
        stream_id: DataStreamId,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // cancel 経路で Session が自動 reset した stream への終端通知は no-op で吸収する
        // (アプリは自動 reset を知らないまま `send_fetch_data_stream_closed` を呼びうる)。
        // 未知の stream id は従来どおり `SESSION_PROTOCOL_VIOLATION` である。
        if self.data_streams.auto_reset.remove(&stream_id).is_some() {
            return Ok(());
        }
        // fill fetch stream の終端。対応する `Fetch` 状態は存在しないため除去のみで
        // 終端記録は不要。subscription 側の終端は FIN / RESET とは独立している
        // (draft-ietf-moq-transport-23 §3.4.1)。
        if self.data_streams.outgoing_fill.remove(&stream_id).is_some() {
            return Ok(());
        }
        let Some(stream) = self.data_streams.outgoing_fetch.remove(&stream_id) else {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing fetch stream close received for unknown stream id",
            ));
        };
        // 終端済み記録の根拠 (公開 doc の §3.2.4 引用に加えて):
        // RESET 後の REQUEST_UPDATE 失敗応答 fetch も破棄可能になるのは
        // draft-ietf-moq-transport-23 §3.2.4 の "A FETCH_ERROR indicates that both
        // endpoints can immediately remove state." に適合する
        if let Some(fetch) = self.fetches.get_mut(&stream.request_id) {
            fetch.data_stream_finished = true;
        }
        Ok(())
    }

    /// 指定 subscription で現在 open している送信 fill fetch stream 数を返す (診断用)
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics): 1 つの subscription に
    /// 複数本の fill fetch stream が同時に開くことがある (REQUEST_UPDATE ごとに新規開設し、
    /// 既存 stream を暗黙キャンセルしない)。通常は 0 以上で、上限は設けない。
    pub fn open_outgoing_fill_stream_count(&self, subscription_request_id: u64) -> usize {
        self.data_streams
            .outgoing_fill
            .values()
            .filter(|stream| stream.request_id == subscription_request_id)
            .count()
    }

    /// 指定 subscription に紐づく open 中の fill fetch stream をすべて reset する
    ///
    /// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
    /// "When the subscription is cancelled, the publisher MUST reset any open fill
    /// fetch streams." アプリが QUIC RESET_STREAM を送るための
    /// `SessionEvent::ResetDataStream` を stream ごとに発火し、索引から除去する。
    /// error code は §12.5 (Stream Reset Error Codes) の `CANCELLED` (0x1) を使う
    /// (いずれかの端点による cancel に相当)。
    /// 呼び出し側は subscription の Terminated 遷移と対にして呼ぶこと。
    pub(super) fn reset_open_fill_streams(&mut self, subscription_request_id: u64) {
        let mut stream_ids: Vec<DataStreamId> = Vec::new();
        self.data_streams
            .outgoing_fill
            .retain(|&stream_id, stream| {
                if stream.request_id == subscription_request_id {
                    stream_ids.push(stream_id);
                    false
                } else {
                    true
                }
            });
        for stream_id in stream_ids {
            self.events.push_back(SessionEvent::ResetDataStream {
                stream_id,
                error_code: STREAM_CANCELLED,
                // Session 自動発火のため RESET_STREAM_AT の自動計算はしない (別途検討)
                reliable_size: None,
                tracking: ResetTracking::Removed,
            });
        }
    }

    /// 指定 subscription の open な送信 subgroup stream を Session が reset する
    ///
    /// draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management): "The Publisher can
    /// remove subscription state as soon as it has received STOP_SENDING. It MUST reset any
    /// open streams associated with the SUBSCRIBE." STOP_SENDING を受けた購読の open な
    /// subgroup stream はアプリの終端通知に依存せず Session が reset する。
    ///
    /// stream ごとに `SessionEvent::ResetDataStream` (`STREAM_CANCELLED`、
    /// `reliable_size: None`) を stream_id の昇順で発行し、追跡から除去して subgroup tracker を
    /// reset 終端へ進める。stream 追跡は `ResetTracking::Removed` で終端するため、I/O 層は
    /// 以後の終端通知を `send_data_stream_closed` で返す必要がない。ただしアプリが呼んでも
    /// `Ok(())` になるよう id を [`DataStreamState::auto_reset`] に記録する。
    ///
    /// FIN による終端は cancel ではないため、呼び出し側は `RequestStreamEnd::Reset` のときだけ
    /// 本関数を呼ぶこと (draft §6.4.2.3 (Request Cancellation and Rejection))。
    pub(super) fn reset_open_outgoing_subgroup_streams(&mut self, request_id: u64) {
        let mut stream_ids: Vec<DataStreamId> = self
            .data_streams
            .outgoing
            .iter()
            .filter(|(_, stream)| stream.request_id == request_id)
            .map(|(&stream_id, _)| stream_id)
            .collect();
        // 出力順を決定的にする
        stream_ids.sort_unstable();
        for stream_id in stream_ids {
            let end = RequestStreamEnd::Reset {
                error_code: Some(STREAM_CANCELLED),
                reliable_size: None,
            };
            // 追跡の終端と subgroup tracker の reset 終端への前進をまとめて行う
            if self
                .close_outgoing_subgroup_stream(stream_id, end)
                .is_none()
            {
                continue;
            }
            self.events.push_back(SessionEvent::ResetDataStream {
                stream_id,
                error_code: STREAM_CANCELLED,
                reliable_size: None,
                tracking: ResetTracking::Removed,
            });
            self.data_streams.auto_reset.insert(stream_id, request_id);
        }
    }

    /// 指定 FETCH の open な送信 FETCH data stream を Session が reset する
    ///
    /// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management): "The Publisher can remove
    /// fetch state as soon as it has received a STOP_SENDING. It MUST reset the bidi request
    /// stream and unidirectional data stream associated with the FETCH." 対象は publisher 役
    /// FETCH の open な `outgoing_fetch` であり、1 本の FETCH 応答は 1 本の data stream で
    /// 送るため高々 1 本である (§3.2.1 (Fetch Object Delivery))。
    ///
    /// 追跡から除去し、`Fetch::data_stream_finished` を true にして
    /// `SessionEvent::ResetDataStream` (`STREAM_CANCELLED`、`reliable_size: None`) を発行する。
    /// アプリが `send_fetch_data_stream_closed` を呼んでも `Ok(())` になるよう id を
    /// [`DataStreamState::auto_reset`] に記録する。
    pub(super) fn reset_open_outgoing_fetch_streams(&mut self, request_id: u64) {
        let stream_id = self
            .data_streams
            .outgoing_fetch
            .iter()
            .filter(|(_, stream)| stream.request_id == request_id)
            .map(|(&stream_id, _)| stream_id)
            .min();
        let Some(stream_id) = stream_id else {
            return;
        };
        self.data_streams.outgoing_fetch.remove(&stream_id);
        if let Some(fetch) = self.fetches.get_mut(&request_id) {
            // 終端済み記録: RESET も破棄可能な終端種別に含まれる (§3.2.4)
            fetch.data_stream_finished = true;
        }
        self.events.push_back(SessionEvent::ResetDataStream {
            stream_id,
            error_code: STREAM_CANCELLED,
            reliable_size: None,
            tracking: ResetTracking::Removed,
        });
        self.data_streams.auto_reset.insert(stream_id, request_id);
    }

    /// 受信した FETCH stream のデコード済み entry を Session に取り込む
    /// (draft §11.4.1 (Fetch Header))
    ///
    /// codec (`FetchStreamDecoder`) はデルタ解決済みの絶対 Location を提供し、本 API は
    /// その意味判定を行う。
    /// - FETCH_HEADER 受信済みの fetch stream であることの検証
    /// - DATA_STREAM_TIMEOUT 用の activity 記録の更新
    /// - Object の存在を Track 単位の履歴へ記録し、不存在区間との矛盾を検出する
    ///   (draft-ietf-moq-transport-23 §2.1.2 (Object States) / §12.1 (Malformed Tracks) 条件 10)
    /// - End of Non-Existent Range と、Range Filters を持たない FETCH 応答の暗黙 gap を
    ///   不存在として記録する (§3.2.2 (Gaps in a Fetch Stream) / §11.4.2 (End of Range))
    ///
    /// 応答の終端 (FETCH_OK の LARGEST_OBJECT) が未確定のままデータや FIN が届いた場合、
    /// 終端に依存する判定は FETCH_OK の受信まで保留する。
    ///
    /// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) の条件 4 は
    /// "If the end of a Group is implicitly determined via a gap in a FETCH response, the final
    /// Object in the Group remains unknown." と述べるので、End of Range から Group 終端を
    /// 推論することはしない (`Subscription::ended_groups` (EndOfGroup / EndOfTrack 用の
    /// group 終端追跡) には登録しない)。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    ///
    /// # Errors
    ///
    /// - FETCH_HEADER 未受信の stream、subgroup stream など、種別が一致しない場合
    /// - Malformed Track を検出した場合 (同じ Track の subscription / FETCH を cancel する)
    pub fn recv_fetch_entry(
        &mut self,
        stream_id: DataStreamId,
        entry: &DecodedFetchEntry,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // 破棄対象の保持集合に含まれる stream id (forget_fetch 後の遅延 fetch stream) は
        // no-op で吸収する
        if self.data_streams.discarded.contains_key(&stream_id) {
            return Ok(());
        }
        let mut stream = match self.data_streams.incoming.get(&stream_id) {
            Some(IncomingDataStream::Fetch(stream)) => *stream,
            Some(IncomingDataStream::AwaitingHeader { .. }) => {
                return Err(SessionError::new(
                    SESSION_MALFORMED_OBJECT,
                    "fetch entry received before fetch header",
                ));
            }
            Some(IncomingDataStream::Subgroup(_)) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "fetch entry received on subgroup stream",
                ));
            }
            // 破棄対象 stream への entry は no-op で吸収する (遅延 in-flight stream の
            // Object / End of Range)
            Some(IncomingDataStream::Discarded { .. }) => return Ok(()),
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "fetch entry received for unknown stream id",
                ));
            }
        };
        // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の
        // DATA_STREAM_TIMEOUT (0x12) は "fields of a stream header or an object
        // header within a data stream" も activity に含む。
        // fetch entry (Object / EndOfRange いずれも) 受信ごとに timestamp を更新する。
        if let Some(now_ms) = self.timing.last_tick_ms {
            self.timing
                .data_stream_last_activity_ms
                .insert(stream_id, now_ms);
        }
        let result = self.apply_fetch_entry(stream_id, &mut stream, entry);
        // malformed 検出でも stream 自体は終端通知まで残るため、更新した判定状態を書き戻す
        if let Some(IncomingDataStream::Fetch(current)) =
            self.data_streams.incoming.get_mut(&stream_id)
        {
            *current = stream;
        }
        result
    }

    /// デコード済み FETCH entry を判定状態へ反映する
    fn apply_fetch_entry(
        &mut self,
        stream_id: DataStreamId,
        stream: &mut IncomingFetchStream,
        entry: &DecodedFetchEntry,
    ) -> Result<(), SessionError> {
        let request_id = stream.request_id;
        // 通常の FETCH 応答は FETCH 状態が応答終端を保持する。fill fetch stream は
        // FETCH_HEADER 受理時に確定した context をそのまま使う。
        if self.fetches.contains_key(&request_id) {
            stream.gap = self.fetch_gap_context(request_id);
        }
        let context = stream.gap;
        match entry {
            DecodedFetchEntry::Object(object) => {
                let properties = match decode_object_properties(object.properties_bytes.as_deref())
                {
                    Ok(properties) => properties,
                    Err(err) => {
                        // 購読 / fetch の cancel は terminate_malformed_track が扱う。
                        // セッション終了コードは Object Properties の decode エラー分類に従う
                        // (MALFORMED_KEY_VALUE などは専用コード、MalformedTrack は
                        // draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) の cancel で
                        // セッションは閉じないため PROTOCOL_VIOLATION にフォールバックする)。
                        let reason = err.reason();
                        self.terminate_malformed_track(request_id, Some(stream_id), reason);
                        return Err(session_error_from_data_message(err));
                    }
                };
                let location = Location {
                    group_id: object.group_id,
                    object_id: object.object_id,
                };
                self.observe_peer_object(
                    request_id,
                    Some(stream_id),
                    location,
                    properties.as_ref(),
                )?;
                if context.implicit_enabled() {
                    if let Some(prior) = stream.prior_entry {
                        // 応答内の連続しない entry の間は不存在である (§3.2.2 (Gaps in a
                        // Fetch Stream): Range Filters が無い場合の暗黙 gap)。
                        let ranges = gap_between_entries(prior, location);
                        self.record_fetch_gap_ranges(request_id, stream_id, &context, ranges)?;
                    } else if let Some(anchor) = context.leading_anchor() {
                        let ranges = leading_gap(anchor, location);
                        self.record_fetch_gap_ranges(request_id, stream_id, &context, ranges)?;
                    } else if context.boundary_pending() {
                        // 降順で応答終端が未確定のため、先頭 gap の基準点が決まらない。
                        // FETCH_OK の受信まで保留する。
                        stream.pending_leading_object = Some(location);
                    }
                    // Start が無い FETCH では基準点を定められないため記録しない。
                }
                stream.prior_entry = Some(location);
            }
            DecodedFetchEntry::EndOfNonExistentRange {
                group_id,
                object_id,
            } => {
                let marker = Location {
                    group_id: *group_id,
                    object_id: *object_id,
                };
                // draft-ietf-moq-transport-23 §11.4.2 (End of Range): 直前の Object (または
                // End of Range 指示) とこの指示の間の全 Location が不存在である。
                let ranges = if let Some(prior) = stream.prior_entry {
                    end_of_range_region(prior, marker)
                } else if let Some(anchor) = context.leading_anchor() {
                    first_end_of_range_missing(anchor, marker)
                } else if context.boundary_pending() {
                    stream.pending_leading_marker = Some(marker);
                    Vec::new()
                } else {
                    // 基準点が無く解決できない。誤拒否を避けるため記録しない。
                    Vec::new()
                };
                self.record_fetch_gap_ranges(request_id, stream_id, &context, ranges)?;
                stream.prior_entry = Some(marker);
            }
            DecodedFetchEntry::EndOfUnknownRange {
                group_id,
                object_id,
            }
            | DecodedFetchEntry::EndOfTimedOutRange {
                group_id,
                object_id,
            }
            | DecodedFetchEntry::EndOfGoneRange {
                group_id,
                object_id,
            } => {
                // Gone / Unknown / Timed-Out は存在を否定しない (§2.1.2 (Object States))。
                // 不存在として記録すると、後から届く正当な Object を誤拒否する。
                let marker = Location {
                    group_id: *group_id,
                    object_id: *object_id,
                };
                stream.prior_entry = Some(marker);
            }
            DecodedFetchEntry::EndOfGroup { group_id }
            | DecodedFetchEntry::EndOfTrack { group_id } => {
                // marker は ID を運ばず、先行 Object の Object ID が 2^64-1 になる
                // (§11.4.2.2 (Prior Object Fields))。後続 entry の gap 計算ではこの
                // sentinel をそのまま使う。
                let marker = end_marker_location(*group_id);
                stream.prior_entry = Some(marker);
            }
        }
        Ok(())
    }

    /// FETCH 応答の暗黙 gap を Track 履歴へ記録する
    ///
    /// 応答終端が未確定の降順応答では、要求範囲への切り詰めに終端が必要なため、
    /// FETCH_OK の受信まで範囲を保留する。
    fn record_fetch_gap_ranges(
        &mut self,
        request_id: u64,
        stream_id: DataStreamId,
        context: &FetchGapContext,
        ranges: Vec<MissingRange>,
    ) -> Result<(), SessionError> {
        if ranges.is_empty() {
            return Ok(());
        }
        if context.boundary_pending() {
            self.pending_fetch_tails
                .entry(request_id)
                .or_default()
                .pending_ranges
                .extend(ranges);
            return Ok(());
        }
        let ranges = context.clamp(ranges);
        self.observe_peer_missing(request_id, Some(stream_id), &ranges)
    }

    /// FETCH 応答の FIN 時点で末尾 gap を確定する
    ///
    /// 応答終端が未確定なら、FETCH_OK の受信まで判定を保留する。
    /// RESET_STREAM では受信していない Location を確定できないため、末尾 gap を記録しない。
    /// Track 履歴の参照解放は呼び出し側 (data stream の登録解除経路) が行う。
    pub(super) fn finish_fetch_gap_stream(
        &mut self,
        stream_id: DataStreamId,
        stream: &IncomingFetchStream,
        end: RequestStreamEnd,
    ) -> Result<(), SessionError> {
        let request_id = stream.request_id;
        if !matches!(end, RequestStreamEnd::Fin) {
            self.pending_fetch_tails.remove(&request_id);
            return Ok(());
        }
        let context = stream.gap;
        let mut pending = self
            .pending_fetch_tails
            .remove(&request_id)
            .unwrap_or_default();
        pending.finished = true;
        pending.last_entry = stream.prior_entry;
        if pending.leading_object.is_none() {
            pending.leading_object = stream.pending_leading_object;
        }
        if pending.leading_marker.is_none() {
            pending.leading_marker = stream.pending_leading_marker;
        }
        // 応答終端が未確定の間は、末尾 gap と応答順 (降順) の範囲の切り詰めを確定できない。
        // FETCH_OK の受信まで保留する (fill は FETCH_OK を持たないため、境界が確定して
        // いない限り暗黙 gap の判定自体を行わない)。
        let needs_end = context.end.is_none();
        let has_work = pending.leading_object.is_some()
            || pending.leading_marker.is_some()
            || !pending.pending_ranges.is_empty()
            || context.implicit_enabled();
        if needs_end && has_work {
            self.pending_fetch_tails.insert(request_id, pending);
            return Ok(());
        }
        self.resolve_pending_fetch_gap_set(request_id, Some(stream_id), &context, pending)
    }

    /// request ID だけで通知された FETCH 応答 stream の終端を処理する
    ///
    /// [`recv_fetch_data_stream_closed`](Self::recv_fetch_data_stream_closed) は data stream の
    /// id を受け取らないため、受理済みの FETCH 応答 stream が残っていればここで取り出し、
    /// FIN 時点でしか確定できない末尾 gap を [`finish_fetch_gap_stream`](Self::finish_fetch_gap_stream)
    /// で確定する。`recv_data_stream_closed` 経由で既に取り出されていれば対象が無く no-op。
    ///
    /// FETCH として未登録・送信側・終端済みの request では何もしない (呼び出し元の
    /// `terminate_subscriber_fetch` が状態検証を行う)。
    pub(super) fn finish_fetch_gap_streams_for_request(
        &mut self,
        request_id: u64,
        end: RequestStreamEnd,
    ) -> Result<(), SessionError> {
        match self.fetches.get(&request_id) {
            Some(fetch)
                if fetch.my_role == TrackRole::Subscriber
                    && fetch.state != FetchState::Terminated => {}
            _ => return Ok(()),
        }
        let stream_ids: Vec<DataStreamId> = self
            .data_streams
            .incoming
            .iter()
            .filter_map(|(&stream_id, stream)| match stream {
                IncomingDataStream::Fetch(stream) if stream.request_id == request_id => {
                    Some(stream_id)
                }
                _ => None,
            })
            .collect();
        for stream_id in stream_ids {
            let Some(IncomingDataStream::Fetch(stream)) =
                self.data_streams.incoming.remove(&stream_id)
            else {
                continue;
            };
            self.timing.data_stream_last_activity_ms.remove(&stream_id);
            if matches!(end, RequestStreamEnd::Fin) {
                self.retain_fin_closed_stream_id(stream_id);
            }
            self.finish_fetch_gap_stream(stream_id, &stream, end)?;
        }
        Ok(())
    }

    /// 保留していた FETCH 応答の gap 判定を FETCH_OK 受信後に解決する
    ///
    /// 応答より先にデータが届いていた場合、先頭 gap と応答順の範囲をここで確定させる。
    /// stream がまだ open なら stream の context を更新して解決し、FIN 済みなら
    /// [`PendingFetchTail`] を解決する。
    pub(super) fn resolve_pending_fetch_gaps(
        &mut self,
        request_id: u64,
    ) -> Result<(), SessionError> {
        let context = self.fetch_gap_context(request_id);
        if let Some(pending) = self.pending_fetch_tails.remove(&request_id) {
            self.resolve_pending_fetch_gap_set(request_id, None, &context, pending)?;
        }
        let stream_ids: Vec<DataStreamId> = self
            .data_streams
            .incoming
            .iter()
            .filter_map(|(&stream_id, stream)| match stream {
                IncomingDataStream::Fetch(stream) if stream.request_id == request_id => {
                    Some(stream_id)
                }
                _ => None,
            })
            .collect();
        for stream_id in stream_ids {
            let Some(IncomingDataStream::Fetch(stream)) =
                self.data_streams.incoming.get(&stream_id)
            else {
                continue;
            };
            let mut stream = *stream;
            stream.gap = context;
            let leading_object = stream.pending_leading_object.take();
            let leading_marker = stream.pending_leading_marker.take();
            if let Some(IncomingDataStream::Fetch(current)) =
                self.data_streams.incoming.get_mut(&stream_id)
            {
                *current = stream;
            }
            if let Some(object) = leading_object
                && let Some(anchor) = context.leading_anchor()
            {
                let ranges = context.clamp(leading_gap(anchor, object));
                self.observe_peer_missing(request_id, Some(stream_id), &ranges)?;
            }
            if let Some(marker) = leading_marker
                && let Some(anchor) = context.leading_anchor()
            {
                let ranges = context.clamp(first_end_of_range_missing(anchor, marker));
                self.observe_peer_missing(request_id, Some(stream_id), &ranges)?;
            }
        }
        Ok(())
    }

    /// 保留状態を確定した context で解決する
    fn resolve_pending_fetch_gap_set(
        &mut self,
        request_id: u64,
        stream_id: Option<DataStreamId>,
        context: &FetchGapContext,
        pending: PendingFetchTail,
    ) -> Result<(), SessionError> {
        if let Some(object) = pending.leading_object
            && let Some(anchor) = context.leading_anchor()
        {
            let ranges = context.clamp(leading_gap(anchor, object));
            self.observe_peer_missing(request_id, stream_id, &ranges)?;
        }
        if let Some(marker) = pending.leading_marker
            && let Some(anchor) = context.leading_anchor()
        {
            let ranges = context.clamp(first_end_of_range_missing(anchor, marker));
            self.observe_peer_missing(request_id, stream_id, &ranges)?;
        }
        if !pending.pending_ranges.is_empty() {
            let ranges = context.clamp(pending.pending_ranges);
            self.observe_peer_missing(request_id, stream_id, &ranges)?;
        }
        if pending.finished && context.implicit_enabled() {
            // draft-ietf-moq-transport-23 §3.2.2: "Gaps at the end of a stream are only
            // detectable when the stream is terminated by a FIN." 応答範囲の終端までが
            // 暗黙の gap になる。
            if let Some(trailing_anchor) = context.trailing_anchor() {
                let ranges = match pending.last_entry {
                    Some(last) => trailing_gap(last, trailing_anchor),
                    None => match context.leading_anchor() {
                        Some(leading_anchor) => empty_stream_gap(leading_anchor, trailing_anchor),
                        None => Vec::new(),
                    },
                };
                let ranges = context.clamp(ranges);
                self.observe_peer_missing(request_id, stream_id, &ranges)?;
            }
        }
        Ok(())
    }

    /// Fetch 状態から暗黙 gap 判定用の境界情報を求める
    fn fetch_gap_context(&self, request_id: u64) -> FetchGapContext {
        let Some(fetch) = self.fetches.get(&request_id) else {
            return FetchGapContext::default();
        };
        if fetch.my_role != TrackRole::Subscriber {
            return FetchGapContext::default();
        }
        FetchGapContext {
            // draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter): FETCH で省略時は
            // Ascending (0x1) を使う。
            group_order: fetch.group_order.unwrap_or(1),
            has_range_filters: fetch.has_range_filters,
            start: fetch.fetch_start,
            end: fetch.end_location,
        }
    }

    /// 受信した FETCH_HEADER を Session に通知する
    ///
    /// セッション確立後のみ受け付ける (`require_established`)。
    /// FETCH request 自体は既に `send_fetch` で
    /// 登録済みであることを前提にし、pending / established のどちらでも受理する。
    /// `Fetch` 状態を先に引き、なければ fill fetch stream として subscription を引く。
    /// fill fetch stream の FETCH_HEADER は起因 SUBSCRIBE / PUBLISH / REQUEST_UPDATE の
    /// Request ID を載せる (§6.4.2.1 (Request ID))。初回 fill の Request ID は
    /// subscription の Request ID そのものなので、自側 `Subscriber` 役の
    /// `Pending` / `Established` subscription に対して受理する。
    /// PUBLISH_DONE 受信後の drain 中 (`publish_done` 付きの `Terminated`) は
    /// late-opening stream として受理し、Stream Count 集計にも加算する
    /// (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE))。
    /// `Session::tolerates_late_data_stream` が true の request (ローカル終端済み、または
    /// 自側が request stream の GOAWAY を送った request) へ遅延して届いた fill fetch stream は、
    /// peer が reset を観測する前に開いた正当な stream のため受理する。
    /// ただし帰属先の subscription が state テーブルに残っていることが前提であり、
    /// アプリが先に `forget_subscription` を呼んだ場合は解決できず拒否される。
    /// 同じく `Terminated` の fetch へ遅延して届いた FETCH 応答 stream も
    /// 破棄対象 stream として吸収する。
    /// 非 subscriber 役や上記以外の `Terminated` は
    /// `UNEXPECTED_MESSAGE` または `ROLE_VIOLATION` でセッションを閉じる
    /// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
    ///
    /// 未知の Request ID は §11.4.1 (Fetch Header) が扱いを定めていないため、セッションを
    /// 閉じずに [`FetchHeaderAcceptance::RequestNotRegistered`] を返す。publisher は
    /// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams) に従い
    /// PUBLISH を送るときに初回 fill の fill fetch stream を開くが、PUBLISH の bidi stream と
    /// fill fetch stream の到着順序は保証されないため、PUBLISH の処理前に初回 fill が届きうる。
    /// caller は stream と decode 済みヘッダを有限の上限・期限で保留し、PUBLISH の受理後に
    /// 本 API を再通知すること (期限超過時は stream を破棄して会計を解放する)。
    ///
    /// fill は複数本の同時存在を許すため `has_other_fetch_stream` 検証は行わない。
    /// なお FETCH と fill の判別は Session が行うため、アプリは request id 種別を
    /// 自前で管理する必要はない。
    pub fn recv_fetch_header(
        &mut self,
        stream_id: DataStreamId,
        header: &FetchHeader,
    ) -> Result<FetchHeaderAcceptance, SessionError> {
        self.require_established()?;
        // 破棄対象の保持集合に含まれる stream id (forget_fetch 後に保持した遅延 fetch stream) は
        // no-op で吸収する
        if self.data_streams.discarded.contains_key(&stream_id) {
            return Ok(FetchHeaderAcceptance::Accepted);
        }
        match self.data_streams.incoming.get(&stream_id) {
            Some(IncomingDataStream::AwaitingHeader {
                kind: DataStreamType::Fetch,
            }) => {}
            Some(IncomingDataStream::AwaitingHeader {
                kind: DataStreamType::Subgroup,
            }) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "fetch header received on subgroup stream",
                ));
            }
            Some(IncomingDataStream::Fetch(_)) => {
                return Err(SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "fetch header already received for stream id",
                ));
            }
            Some(IncomingDataStream::Subgroup(_)) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "fetch header received after subgroup header",
                ));
            }
            Some(IncomingDataStream::Discarded { .. }) => {
                return Err(SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "fetch header received on discarded stream",
                ));
            }
            Some(IncomingDataStream::AwaitingHeader {
                kind: DataStreamType::Padding,
            }) => {
                return Err(SessionError::new(
                    SESSION_INVALID_STREAM_HEADER,
                    "fetch header received on padding stream",
                ));
            }
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "fetch header received for unknown stream id",
                ));
            }
        }

        // fill fetch stream の索引には解決済みの subscription の Request ID を記録する
        // (通常の FETCH 応答では FETCH の Request ID のまま)。
        let mut stream_request_id = header.request_id;
        // FETCH 応答か fill fetch stream かを解決する。borrow を閉じてから
        // `fail` を呼ぶため、判定に必要な値はコピーして取り出す。
        let fetch_state = self
            .fetches
            .get(&header.request_id)
            .map(|fetch| (fetch.my_role, fetch.state));
        if let Some((role, state)) = fetch_state {
            if role != TrackRole::Subscriber {
                // 自側が publisher の FETCH へ FETCH_HEADER を送るのは role 違反
                // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
                let err = SessionError::new(
                    SESSION_ROLE_VIOLATION,
                    "FETCH_HEADER received on publisher side",
                );
                self.fail(err.clone());
                return Err(err);
            }
            // draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery): 1 つの FETCH の
            // 応答は 1 本の data stream に限る。遅延 stream の許容判定より先に検証する。
            if self.has_other_fetch_stream(stream_id, header.request_id) {
                // 1 つの FETCH の応答は 1 本の data stream に限る
                // (draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery))。
                // 許容回数を超える stream は UNEXPECTED_MESSAGE (0x303)。
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "concurrent FETCH data streams for the same request id",
                );
                self.fail(err.clone());
                return Err(err);
            }
            if state == FetchState::Terminated {
                // ローカル終端済み、または peer の REQUEST_ERROR で終端した fetch の
                // in-flight data stream が遅延して届く。セッションを閉じずに破棄対象
                // stream として吸収する。
                if self.tolerates_late_data_stream(header.request_id) {
                    self.register_fetch_error_late_stream(stream_id, header.request_id);
                    return Ok(FetchHeaderAcceptance::Accepted);
                }
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "FETCH_HEADER received for terminated fetch",
                );
                self.fail(err.clone());
                return Err(err);
            }
        } else {
            // peer の REQUEST_ERROR で終端した fetch は forget_fetch 後も許容集合に残るため、
            // fill fetch stream の解決より前に遅延 FETCH data stream として吸収する
            // (許容集合は fetch の request ID のみを持つため fill と衝突しない)。
            if self
                .fetch_error_late_streams
                .get(&header.request_id)
                .is_some_and(|timer| !timer.expired)
            {
                // draft-ietf-moq-transport-23 §3.2.1 (Fetch Object Delivery): 1 つの FETCH の
                // 応答は 1 本の data stream に限る。forget_fetch 後の 1 本目は
                // `fetch_error_late_stream_ids` で追跡されているため、同じ request ID の
                // 2 本目を拒否する。
                if self
                    .fetch_error_late_stream_ids
                    .values()
                    .any(|existing| *existing == header.request_id)
                {
                    let err = SessionError::new(
                        SESSION_UNEXPECTED_MESSAGE,
                        "concurrent FETCH data streams for the same request id",
                    );
                    self.fail(err.clone());
                    return Err(err);
                }
                self.register_fetch_error_late_stream(stream_id, header.request_id);
                return Ok(FetchHeaderAcceptance::Accepted);
            }
            // draft-ietf-moq-transport-23 §3.4 (Fill Semantics): fill fetch stream の
            // FETCH_HEADER は起因メッセージの Request ID を載せる。初回 fill は
            // SUBSCRIBE / PUBLISH の Request ID (= subscription の Request ID) だが、
            // REQUEST_UPDATE 起因の fill は REQUEST_UPDATE 自身の Request ID であり、
            // §6.4.2.1 (Request ID) により両者は一致しない。`Fetch` 状態を持たないため
            // subscription 側で受理する。複数本の同時存在を許すため
            // `has_other_fetch_stream` 検証は行わない (FIN / RESET 後の後始末は
            // `recv_data_stream_closed` / `send_data_stream_stop_sending` が
            // subscription の state を変えず Stream Count の open 数だけを戻す)。
            let Some(fill_subscription_request_id) =
                self.resolve_fill_subscription(header.request_id)
            else {
                // draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
                // publisher は PUBLISH を送るときに初回 fill の fill fetch stream を開く。
                // PUBLISH の bidi stream と fill fetch stream の到着順序は保証されないため、
                // PUBLISH の処理前に届いた初回 fill を未知の Request ID として扱ってセッションを
                // 閉じてはならない。ここでは incoming の状態も変えず、caller が保留して
                // 再通知できる結果を返す (§11.4.1 (Fetch Header) は未知 ID の扱いを定めない)。
                return Ok(FetchHeaderAcceptance::RequestNotRegistered);
            };
            let fill_state = self
                .subscriptions
                .get(&fill_subscription_request_id)
                .map(|subscription| {
                    (
                        subscription.my_role,
                        subscription.state,
                        subscription.publish_done.is_some(),
                    )
                })
                .expect("resolve_fill_subscription guarantees subscription presence");
            stream_request_id = fill_subscription_request_id;
            match fill_state {
                (TrackRole::Subscriber, SubscriptionState::Pending, _)
                | (TrackRole::Subscriber, SubscriptionState::Established, _) => {}
                // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): PUBLISH_DONE は
                // late-opening stream より先に届きうる。drain 中 (publish_done 付きの
                // Terminated) の fill fetch stream は subgroup と同じく受理する。
                // キャンセル由来 Terminated (publish_done なし) は受理しない
                (TrackRole::Subscriber, SubscriptionState::Terminated, true) => {}
                // ローカル終端済み (`rejected_request_ids` に記録済み) の subscription では、
                // peer が reset を観測する前に開いた fill fetch stream が遅延して届く。
                // subgroup の遅延到着は `is_cancelled_terminated` により破棄対象
                // (`TrackDataAcceptance::Discarded`) になるが、fill fetch stream は
                // 開設済みの正当な in-flight stream であり、受理しないとセッションを
                // 閉じてしまうため受理する (この差は意図的である)。
                // 受理した stream はアプリが subscription を破棄しても終端通知を吸収できる
                // よう、破棄時は破棄対象 stream として保持する
                // (`remove_incoming_data_streams_for_request` 参照)。
                // 判定は `Session::tolerates_late_data_stream` に集約する。
                // なおアプリが先に `forget_subscription` を呼んだ場合は
                // `resolve_fill_subscription` が subscription を解決できず、遅延 fill
                // stream は拒否される (受理できるのは subscription を破棄する前のみ)。
                (TrackRole::Subscriber, SubscriptionState::Terminated, false)
                    if self.tolerates_late_data_stream(fill_subscription_request_id) => {}

                (TrackRole::Subscriber, SubscriptionState::Terminated, false) => {
                    let err = SessionError::new(
                        SESSION_UNEXPECTED_MESSAGE,
                        "FETCH_HEADER received for cancelled subscription",
                    );
                    self.fail(err.clone());
                    return Err(err);
                }
                _ => {
                    // 自側が publisher の subscription へ FETCH_HEADER を送るのは role 違反
                    // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
                    let err = SessionError::new(
                        SESSION_ROLE_VIOLATION,
                        "FETCH_HEADER received for publisher-side subscription",
                    );
                    self.fail(err.clone());
                    return Err(err);
                }
            }
            // fill fetch stream も Stream Count に含める (draft §9.9 (PUBLISH_DONE))。
            // open / close は subscription の集計と `cleanup_ready` の open 判定で会計する
            if let Err(err) = self.note_incoming_stream_opened(fill_subscription_request_id) {
                self.fail(err.clone());
                return Err(err);
            }
        }
        let is_fill_stream = !self.fetches.contains_key(&stream_request_id);
        let gap = if is_fill_stream {
            self.fill_gap_context(header.request_id).unwrap_or_default()
        } else {
            self.fetch_gap_context(stream_request_id)
        };
        if is_fill_stream {
            // fill の実効フィルタは 1 本の fill fetch stream にだけ使う
            self.fill_contexts.remove(&header.request_id);
        }
        self.data_streams.incoming.insert(
            stream_id,
            IncomingDataStream::Fetch(IncomingFetchStream::new(stream_request_id, gap)),
        );
        if let Some(now_ms) = self.timing.last_tick_ms {
            self.timing
                .data_stream_last_activity_ms
                .insert(stream_id, now_ms);
        }
        Ok(FetchHeaderAcceptance::Accepted)
    }

    /// 自端点が Object Datagram を送信することを Session に通知する
    ///
    /// publisher 側 subscription が確立済みであること、`track_alias` が割り当て済みであることを
    /// 検証する。ObjectDatagram のエンコードは呼び出し側が行う。
    ///
    /// `properties_data` は Properties Length varint + Properties の生バイト列
    /// ([`ObjectDatagram::properties_data`](crate::stream::datagram::ObjectDatagram::properties_data) と同じ規約)。
    /// 空スライス (Length varint すら含まない)、Properties Length varint が途中で切れている、
    /// Properties Length = 0、宣言長と実データ長の不一致は送信前に拒否する
    /// (draft-ietf-moq-transport-23 §11.2.1 (Object Datagram): Datagram では Properties Length = 0 は
    /// プロトコル違反)。
    ///
    /// `end_of_group` は END_OF_GROUP bit を立てるかどうかを示す
    /// (draft-ietf-moq-transport-23 §11.2.1 (Object Datagram))。この bit は
    /// 「同じ Group ID で、この Object ID より大きい Object ID の Object は存在しない」ことを
    /// 宣言する。STATUS (0x20) との同時指定は §11.2.1 が無効な Type 値と定めるため、
    /// `SESSION_PROTOCOL_VIOLATION` で拒否する (判定条件は encoder の
    /// [`ObjectDatagram::encode`](crate::stream::datagram::ObjectDatagram::encode) と同じ)。
    ///
    /// draft-ietf-moq-transport-23 §3.3.1 (Location Filters): サブスクリプション経由で
    /// Object が公開または受信されたときに最大位置を更新する。status は問わず更新対象となる。
    /// 節番号・規定は draft 由来であり将来の draft 改版で変更される可能性がある。
    /// draft-ietf-moq-transport-23 §11.1.2 (Object Properties): 非 Normal status に Properties は不可。
    /// フィルタを通らない Object は [`SendRequestError::LocalFilterMismatch`] を返し、
    /// delivery timeout 超過によるドロップは [`SendRequestError::LocalDatagramTimeout`] を返す。
    pub fn send_object_datagram(
        &mut self,
        request_id: u64,
        group_id: u64,
        object_id: u64,
        properties_data: Option<Vec<u8>>,
        status: Option<u64>,
        end_of_group: bool,
    ) -> Result<(), SendRequestError> {
        self.require_established()?;
        let subscription = self.subscriptions.get(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "subscription not found for outgoing object datagram",
            )
        })?;
        if subscription.my_role != TrackRole::Publisher {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing object datagram requires publisher role",
            )
            .into());
        }
        if subscription.state != SubscriptionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "outgoing object datagram requires Established subscription",
            )
            .into());
        }
        // draft-ietf-moq-msf-02 §12.1 (Compression Signaling): Track Property を設定した
        // track では Object Property の MSF_COMPRESSION を使ってはならない (MUST NOT)。
        if self.has_local_msf_compression(request_id)
            && crate::session::compression::object_properties_have_compression(
                properties_data.as_deref(),
            )
        {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "track and object MSF_COMPRESSION are both set",
            )
            .into());
        }
        if subscription.track_alias.is_none() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "publisher subscription is missing track alias",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §11.2.1 (Object Datagram): Datagram では Properties Length = 0 は
        // プロトコル違反。空スライス (Length varint すら含まない) と宣言長の不一致も
        // Session 段で早期に拒否する。
        if let Some(ref data) = properties_data
            && let Err(err) = validate_datagram_properties_blob(data)
        {
            return Err(session_error_from_data_message(err).into());
        }
        // draft-ietf-moq-transport-23 §11.1.1 (Object Status) / §12.2
        // (Session Termination Codes): 定義値以外の Status は INVALID_OBJECT_STATUS (0x202) で
        // セッションを閉じる。未知 status は wire 生成前 (フィルタ評価と最大位置更新より前) に
        // 拒否する。
        // 判定は encoder (`ObjectDatagram::encode`) と同じ validate_object_status を使う。
        if let Some(status) = status
            && let Err(err) = crate::stream::validate_object_status(status)
        {
            return Err(session_error_from_data_message(err).into());
        }
        // draft-ietf-moq-transport-23 §11.2.1 (Object Datagram): STATUS (0x20) と
        // END_OF_GROUP (0x02) の両方が立った Type 値は無効であり、受信側は
        // INVALID_STREAM_HEADER (0x200) でセッションを閉じる。wire を生成しないよう
        // 送信前にも拒否する。
        // 判定は encoder (`ObjectDatagram::encode`) と同じ条件を使い、フィルタ評価と
        // 最大位置更新より前に置いて拒否時に状態を汚染しない。
        if status.is_some() && end_of_group {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "STATUS and END_OF_GROUP cannot both be set",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §3.3.3 (Combining Filters):
        // Pass = (NOT Paused) AND Location Filters AND Range Filters。
        // datagram は §11.2.1 のワイヤ構造に Subgroup ID フィールドを持たないので
        // SUBGROUP_FILTER は評価対象外 (`subgroup_id: None`)。Publisher Priority は
        // 送信する datagram が常に DEFAULT_PRIORITY bit を立てる (§11.2.1) ため header 明示値が
        // 無く、購読を確立した制御メッセージの DEFAULT_PUBLISHER_PRIORITY (無ければ 128) を継承する。
        {
            let input = ObjectFilterInput {
                location: Location {
                    group_id,
                    object_id,
                },
                subgroup_id: None,
                publisher_priority: subscription.resolve_header_publisher_priority(None),
                properties_bytes: properties_data.as_deref(),
            };
            if !object_passes_filters(subscription, &input) {
                return Err(SendRequestError::LocalFilterMismatch);
            }
        }
        // draft-ietf-moq-transport-23 §11.1.2 (Object Properties): 非 Normal status に Properties は不可
        if properties_data.is_some() && matches!(status, Some(s) if s != 0) {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "properties on non-Normal status object is not allowed",
            )
            .into());
        }
        // draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability):
        // "For datagrams, the implementation MUST drop the datagrams if the time elapsed
        // exceeds OBJECT_DELIVERY_TIMEOUT." 起点は object header の最終バイト。
        // "For objects whose Object Delivery Mode is Datagram, the SUBGROUP_DELIVERY_TIMEOUT
        // acts the same way as OBJECT_DELIVERY_TIMEOUT; if both are non-zero, the smaller of the
        // two is used."
        {
            let subscription = self.subscriptions.get(&request_id).expect("checked above");
            let effective_timeout_ms = match (
                subscription.delivery_timeouts.effective_object_ms,
                subscription.delivery_timeouts.effective_subgroup_ms,
            ) {
                (Some(obj), Some(sub)) => Some(obj.min(sub)),
                (Some(obj), None) => Some(obj),
                (None, Some(sub)) => Some(sub),
                (None, None) => None,
            };
            if let Some(timeout_ms) = effective_timeout_ms {
                let key = (request_id, group_id, object_id);
                // object header 提供完了 tick は最初の tick で確定する (tick 未到達は None)
                // (sans-I/O の制約により、 `send_object_datagram` 呼び出し tick を
                // last header byte 提供時刻の近似とする)。
                // 未確定の間は経過時間を判定せず、drop もしない。
                // drop 時はエントリを削除しない (削除すると同じオブジェクトの再送が
                // 新しい object header 提供完了時刻として記録され、経過時間判定がリセットされるため)。
                // 件数は subscription 単位で上限
                // (`MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION`) を設け、超過時は
                // 最も古い Group から丸ごと破棄する。破棄範囲の再送は新規扱いで再計時される。
                // 通常時は全体件数 (O(1)) で早期判定し、上限到達後のみ該当 request を走査する。
                if !self.timing.datagram_header_complete_ms.contains_key(&key) {
                    if self.timing.datagram_header_complete_ms.len()
                        >= MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION
                        && self
                            .timing
                            .datagram_header_complete_ms
                            .keys()
                            .filter(|&&(rid, _, _)| rid == request_id)
                            .count()
                            >= MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION
                        && let Some(oldest_group) = self
                            .timing
                            .datagram_header_complete_ms
                            .keys()
                            .filter(|&&(rid, _, _)| rid == request_id)
                            .map(|&(_, g, _)| g)
                            .min()
                    {
                        self.timing
                            .datagram_header_complete_ms
                            .retain(|&(rid, g, _), _| !(rid == request_id && g == oldest_group));
                        self.timing
                            .datagram_pending_ms
                            .retain(|&(rid, g, _)| !(rid == request_id && g == oldest_group));
                    }
                    let is_pending = self.timing.last_tick_ms.is_none();
                    self.timing
                        .datagram_header_complete_ms
                        .insert(key, self.timing.last_tick_ms);
                    if is_pending {
                        self.timing.datagram_pending_ms.insert(key);
                    }
                }
                let header_complete_ms = self
                    .timing
                    .datagram_header_complete_ms
                    .get(&key)
                    .copied()
                    .flatten();
                if let Some(header_complete_ms) = header_complete_ms {
                    let now_ms = self.timing.last_tick_ms.unwrap_or(0);
                    if now_ms.saturating_sub(header_complete_ms) >= timeout_ms {
                        return Err(SendRequestError::LocalDatagramTimeout);
                    }
                }
            }
        }
        // 検証済みの publisher subscription の最大位置を更新する。
        // draft-ietf-moq-transport-23 §3.3.1 (Location Filters) に従い、
        // サブスクリプション経由で公開または受信された Object で最大位置を更新し、
        // status は問わず対象とする。
        // 節番号・規定は draft 由来であり将来の draft 改版で変更される可能性がある。
        let published_location = Location {
            group_id,
            object_id,
        };
        let track = self.subscriptions.get(&request_id).map(|subscription| {
            (
                subscription.track_namespace.clone(),
                subscription.track_name.clone(),
            )
        });
        if let Some((track_namespace, track_name)) = track {
            if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
                subscription.record_largest_received_location(published_location);
            }
            // publisher 役 subscription を forget した後も Track 最大を応答に載せるため、
            // Track 単位でも最大を保持する (§9.19.17 の MUST)。
            self.record_published_track_largest(&track_namespace, &track_name, published_location);
        }
        Ok(())
    }

    /// 受信 datagram を type で分岐して Session に取り込む (draft §11 (Data Streams and Datagrams))
    ///
    /// datagram 受信の共通入口。I/O 層は受信した datagram をそのまま渡すだけでよい。
    ///
    /// §11 は "All MOQT datagrams start with a variable-length integer indicating the type
    /// of the datagram." と "An endpoint that receives an unknown datagram type MUST close
    /// the session with INVALID_STREAM_HEADER." を規定する
    /// (draft-ietf-moq-transport-23 §11 (Data Streams and Datagrams) / §12.2
    /// (Session Termination Codes))。
    ///
    /// Sans I/O の Session が raw bytes を受け取るのは、先頭 varint による type 分岐が
    /// プロトコル状態の判定にあたるためである。分岐後の処理は
    /// [`recv_object_datagram`](Self::recv_object_datagram) /
    /// [`recv_padding_datagram`](Self::recv_padding_datagram) に委ねる。
    ///
    /// `raw` は厳密に 1 つの datagram 全体でなければならない
    /// ([`ObjectDatagram::decode`] が残りバイト数を payload 長として検証するため)。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn recv_datagram(&mut self, raw: &[u8]) -> Result<DatagramAcceptance, SessionError> {
        self.require_established()?;
        let Ok((type_id, _)) = varint::decode(raw) else {
            // datagram の先頭 varint を復号できない = ストリーム/データグラムの型が不正
            // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
            let err = SessionError::new(
                SESSION_INVALID_STREAM_HEADER,
                "datagram type varint could not be decoded",
            );
            self.fail(err.clone());
            return Err(err);
        };
        // draft §11.5.2 (Padding Datagrams): 既知 type。ペイロードは無条件に破棄する
        if type_id == PADDING_DATAGRAM_TYPE {
            self.recv_padding_datagram()?;
            return Ok(DatagramAcceptance::Padding);
        }
        // draft §11.2.1 (Object Datagram): type 値の妥当性だけを先に判定し、
        // unknown type とヘッダ本体の不正を別の reason で区別する
        if validate_object_datagram_type(type_id).is_err() {
            // draft-ietf-moq-transport-23 §11 (Data Streams and Datagrams): 未知の datagram
            // type は INVALID_STREAM_HEADER (0x200) で閉じる (MUST)。
            let err = SessionError::new(SESSION_INVALID_STREAM_HEADER, "unknown datagram type");
            self.fail(err.clone());
            return Err(err);
        }
        let datagram = match ObjectDatagram::decode(raw) {
            Ok((datagram, _)) => datagram,
            Err(err) => {
                // decode が返す原因 (INVALID_OBJECT_STATUS / MALFORMED_OBJECT など) を
                // 失わずにセッション終了コードへ写す。
                let err = session_error_from_data_message(err);
                self.fail(err.clone());
                return Err(err);
            }
        };
        self.recv_object_datagram(&datagram)
            .map(DatagramAcceptance::Object)
    }

    /// 受信 datagram を Session に通知する
    ///
    /// unknown Track Alias は draft §11.2 (Datagrams) に従い session close にせず、
    /// `UnknownTrackAlias` を返す。
    ///
    /// `datagram.properties_data` は Properties Length varint + Properties の生バイト列
    /// (通常は [`ObjectDatagram::decode`](crate::stream::datagram::ObjectDatagram::decode) が返す値)。
    ///
    /// type 分岐を含む共通入口は [`recv_datagram`](Self::recv_datagram)。unknown datagram
    /// type に対する §11 の MUST (セッションクローズ) はそちらで実行される。
    ///
    /// 手組みの `ObjectDatagram` を渡した場合でも、wire 経路 (`ObjectDatagram::decode`) と同じ
    /// protocol 検証 (draft §11.1.1 Object Status / §11.1.2 Object Properties / §11.2.1 Object
    /// Datagram) を行い、違反時は原因に応じて `SESSION_INVALID_OBJECT_STATUS` /
    /// `SESSION_MALFORMED_OBJECT` / `SESSION_INVALID_STREAM_HEADER` でセッションを閉じる。
    ///
    /// Object Payload 長の規則 (status がある場合は payload を保持しない、status がなく
    /// zero-length payload を禁止する) は `ObjectDatagram` が payload を保持しないため本 API では
    /// 検証しない。この規則は wire decode 層の責務である。
    pub fn recv_object_datagram(
        &mut self,
        datagram: &ObjectDatagram,
    ) -> Result<TrackDataAcceptance, SessionError> {
        self.require_established()?;
        // draft-ietf-moq-transport-23 §11.1.1 (Object Status) / §11.1.2 (Object Properties) /
        // §11.2.1 (Object Datagram):
        // wire 経路 (`recv_datagram` → `ObjectDatagram::decode`) が行う検証を、decode 済みまたは
        // 手組みの `ObjectDatagram` を受け取る本 API の入口でも同じ順序で行う。違反時は
        // wire 経路と同じ `SESSION_PROTOCOL_VIOLATION` でセッションを閉じる。
        // Track Alias 解決と状態更新より前に検証し、拒否時に状態を汚染しない。
        //
        // 検証しない項目: Object Payload 長の規則 (status ありなら payload なし、status なしの
        // zero-length の禁止) は `ObjectDatagram` が payload を保持しないため本 API では判定できない。
        // payload 長の整合は wire decode 層 (`ObjectDatagram::decode`) の責務である。
        let validation_error = validate_object_datagram_type(
            // struct から wire の Type Flags を復元する (decode 済みなら decode 時の値と一致する)
            (if datagram.status.is_some() {
                0x20
            } else {
                0x00
            }) | (if datagram.end_of_group { 0x02 } else { 0x00 }),
        )
        .err()
        .or_else(|| {
            datagram
                .status
                .and_then(|status| crate::stream::validate_object_status(status).err())
        })
        .or_else(|| {
            datagram
                .properties_data
                .as_deref()
                .and_then(|data| validate_datagram_properties_blob(data).err())
        })
        .or_else(|| {
            // draft §11.1.2 (Object Properties): 非 Normal status に Properties は不可 (MUST close)
            if datagram.properties_data.is_some()
                && datagram
                    .status
                    .is_some_and(|status| status != OBJECT_STATUS_NORMAL)
            {
                Some(crate::error::MessageError::InvalidObjectStatus(
                    "properties on non-Normal status object is not allowed",
                ))
            } else {
                None
            }
        });
        if let Some(err) = validation_error {
            let session_error = session_error_from_data_message(err);
            self.fail(session_error.clone());
            return Err(session_error);
        }
        // draft §3.1 (Subscriptions): 共有 alias の候補をフィルタ再適用で振り分ける
        let candidates = self.resolve_peer_track_alias(datagram.track_alias)?;
        if candidates.is_empty() {
            // draft §3.1.3 (Track Alias): キャンセル直後の遅延 Object は未知 alias ではなく
            // 「不要 Object」として破棄させる
            return Ok(if self.peer_alias_is_tombstoned(datagram.track_alias) {
                TrackDataAcceptance::Discarded
            } else {
                TrackDataAcceptance::UnknownTrackAlias
            });
        }
        // Object Properties の生バイト列 (Properties Length varint + データ) をそのまま
        // フィルタ検証と Malformed Track 検証へ渡す
        // (decode が Length 込みで返す規約に統一済み)。
        let properties_bytes = datagram.properties_data.as_deref();
        // draft §3.1 (Subscriptions): "the subscriber re-applies each subscription's filter
        // to determine which subscription a received Object belongs to."
        // 候補を順に評価し、最初に通過した subscription に紐づける。
        // publisher は matching subscription ごとに Object を 1 回ずつ送るため、
        // 1 つの datagram は 1 つの subscription に対応するのが本来の姿である。
        // SUBGROUP_FILTER は §11.2.1 のワイヤ構造に Subgroup ID が無いので評価対象外
        // (`subgroup_id: None` の入力になる)。
        let evaluation = self.evaluate_candidates(&candidates, |subscription| {
            // DEFAULT_PRIORITY bit が立っている (= `publisher_priority` が `None`) 場合は、
            // 直近 SUBGROUP_HEADER の解決値ではなく購読を確立した制御メッセージの
            // DEFAULT_PUBLISHER_PRIORITY を継承する (draft-ietf-moq-transport-23
            // §11.2.1 (Object Datagram) / §10.4 (DEFAULT PUBLISHER PRIORITY))。
            let publisher_priority = datagram
                .publisher_priority
                .unwrap_or_else(|| subscription.resolve_header_publisher_priority(None));
            CandidateFilterInput::Object(ObjectFilterInput {
                location: Location {
                    group_id: datagram.group_id,
                    object_id: datagram.object_id,
                },
                subgroup_id: None,
                publisher_priority,
                properties_bytes,
            })
        });
        let Some(request_id) = evaluation.matched_request_id else {
            // 合格した候補がキャンセル由来のみの場合は不要 Object として破棄する
            // (datagram は stream を持たないため登録対象はない)
            if evaluation.cancelled_request_id.is_some() {
                return Ok(TrackDataAcceptance::Discarded);
            }
            return Ok(TrackDataAcceptance::FilteredOut);
        };
        // draft-ietf-moq-msf-02 §12.1 (Compression Signaling): Track Property と Object
        // Property の両方に MSF_COMPRESSION があると MUST NOT に反する。
        let compression_conflict = {
            let track = self
                .subscriptions
                .get(&request_id)
                .map(|subscription| subscription.peer_msf_compression());
            let object = decode_object_properties(properties_bytes)
                .ok()
                .flatten()
                .map(|properties| crate::session::compression::object_compression(&properties));
            matches!((track, object), (Some(Ok(Some(_))), Some(Ok(Some(_)))))
        };
        if compression_conflict {
            let reason = "track and object MSF_COMPRESSION are both set";
            self.terminate_malformed_track(request_id, None, reason);
            return Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, reason));
        }
        // draft-ietf-moq-msf-02 §12.1.1 / §12.1.2: 未サポートの値 (2 以上) は payload を
        // 処理してはならない。Track Property 版は track の unsubscribe を促すが、ここでは
        // 当該 Object を処理せず購読は継続する。Track Property の未サポートを検出した場合は
        // 以後の payload も処理しない。
        let unsupported_compression = {
            let track = self
                .subscriptions
                .get(&request_id)
                .map(|subscription| subscription.peer_msf_compression());
            let object = decode_object_properties(properties_bytes)
                .ok()
                .flatten()
                .map(|properties| crate::session::compression::object_compression(&properties));
            matches!(track, Some(Err(MessageError::UnsupportedCompression(_))))
                || matches!(object, Some(Err(MessageError::UnsupportedCompression(_))))
        };
        if unsupported_compression {
            return Ok(TrackDataAcceptance::FilteredOut);
        }
        let received_location = Location {
            group_id: datagram.group_id,
            object_id: datagram.object_id,
        };
        if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            subscription.record_largest_received_location(received_location);
        }
        // draft §11.1.1 (Object Status) / §12.1 (Malformed Tracks): 終端宣言後の Object は
        // Malformed Track にあたる
        if let Some(reason) = self.object_after_track_end(
            request_id,
            &Location {
                group_id: datagram.group_id,
                object_id: datagram.object_id,
            },
        ) {
            let err = SessionError::new(SESSION_PROTOCOL_VIOLATION, reason);
            self.terminate_malformed_track(request_id, None, reason);
            return Err(err);
        }
        // draft §11.1.1 (Object Status): Object Status 由来の終端宣言を記録する
        self.record_object_status_end(
            request_id,
            datagram.group_id,
            datagram.object_id,
            datagram.status,
        );
        // draft §11.2.1 (Object Datagram): END_OF_GROUP bit は「この位置より大きい Object ID が
        // 存在しない」ことを宣言する
        if datagram.end_of_group {
            self.record_group_end_after(request_id, datagram.group_id, datagram.object_id);
        }
        // Object Properties を 1 度だけ decode し、gap 検証 (条件 3/4/5) と
        // 条件 6 の immutable properties 比較に使い回す
        let decoded_properties = match decode_object_properties(properties_bytes) {
            Ok(properties) => properties,
            Err(msg_err) => {
                // Malformed Track の cancel 理由は静的な文言を要求するため、
                // SessionError へ包む前に取り出しておく
                let reason = msg_err.reason();
                let err = session_error_from_data_message(msg_err);
                self.terminate_malformed_track(request_id, None, reason);
                return Err(err);
            }
        };
        // draft §12.1 (Malformed Tracks) 条件 3/4/5 / 条件 10: datagram 経路も Track 単位の
        // 履歴へ記録する。datagram は stream を持たないので reset 対象の stream_id は無い。
        self.observe_peer_object(
            request_id,
            None,
            Location {
                group_id: datagram.group_id,
                object_id: datagram.object_id,
            },
            decoded_properties.as_ref(),
        )?;
        // draft §12.1 (Malformed Tracks) 条件 6/7, §7.1 (Caching Relays):
        // 重複 Object の Delivery Mode / Subgroup ID / Priority と、条件 6 の
        // Payload / immutable properties の一貫性を検証する。
        // datagram 経由なので DeliveryMode::Datagram、subgroup_id = None。
        {
            // DEFAULT_PRIORITY bit が立っている場合の継承元は、直近 SUBGROUP_HEADER ではなく
            // 購読を確立した制御メッセージの DEFAULT_PUBLISHER_PRIORITY である
            // (draft-ietf-moq-transport-23 §11.2.1 (Object Datagram))。
            let publisher_priority = datagram.publisher_priority.unwrap_or_else(|| {
                self.subscriptions
                    .get(&request_id)
                    .map_or(PUBLISHER_PRIORITY_DEFAULT, |s| {
                        s.resolve_header_publisher_priority(None)
                    })
            });
            // `ObjectDatagram` は payload 長を運ばないため、`recv_object_datagram` の API からは
            // payload 長を知ることができない。wire 経路 (`recv_datagram`) は
            // `ObjectDatagram::decode` の消費バイト数から payload 長を復元できるが、入口によって
            // 検出能力が変わると同じ Object を両入口に渡した場合に誤検出になりうるため、
            // datagram 経路は payload 長を「未提供」に統一する。
            // その結果、同じ status で payload 長だけが異なる重複 datagram は見逃す
            // (draft §7.1 (Caching Relays) の無条件 MUST に対する既知の穴であり、別途対応する)。
            let immutables = decoded_properties
                .as_ref()
                .and_then(ObjectProperties::immutable_properties);
            let payload_key = payload_key_of(datagram.status, None);
            // subgroup 経路と同じく、group 順序は subscription の実効値 (§5.1.1) を tracker の
            // 生成時に渡す
            let ascending = self.is_ascending_group_order(request_id);
            if let Err(mismatch) = self
                .peer_object_fields
                .entry(request_id)
                .or_insert_with(|| ObjectFieldTracker::new(ascending))
                .observe_object_fields_with_content(
                    datagram.group_id,
                    datagram.object_id,
                    DeliveryMode::Datagram,
                    None,
                    publisher_priority,
                    immutables,
                    Some(&payload_key[..]),
                )
            {
                self.terminate_malformed_track(request_id, None, mismatch.reason);
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    mismatch.reason,
                ));
            }
        }
        Ok(TrackDataAcceptance::Accepted)
    }

    /// 終端宣言済みの範囲に入る Object かどうかを判定する
    ///
    /// draft-ietf-moq-transport-23 §11.1.1 (Object Status) の End of Group / End of Track と
    /// §11.3.1 (Subgroup Header) / §11.2.1 (Object Datagram) の END_OF_GROUP bit で宣言された
    /// 終端位置を参照する。終端後の Object は §12.1 (Malformed Tracks) の条件 4 / 5 に該当する。
    ///
    /// 該当する場合は理由文字列を返す。
    pub(super) fn object_after_track_end(
        &self,
        request_id: u64,
        location: &Location,
    ) -> Option<&'static str> {
        let subscription = self.subscriptions.get(&request_id)?;
        // draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 5: "An Object is received
        // whose Group and Object ID are larger than the final Object in the Track. The final
        // Object in a Track is the Object with Status END_OF_TRACK or the last Object sent in a
        // FETCH whose response indicated End of Track" であるため、終端を宣言した Object 自身
        // (同一 Location) は Malformed にしない。同一位置の重複は §12.1 条件 6 の内容比較
        // (`ObjectFieldTracker`) に委ねる。FETCH 応答内の Object は本判定の対象外である
        // (`recv_fetch_entry` は位置検証を行わない。Track の終端は FETCH 応答ストリームの
        // End of Track で受け取り、FETCH_OK は終端位置を運ばない)。
        // `Location` は group_id → object_id の辞書順なので、厳密な `>` が条件 5 の
        // "larger than" と一致する (桁溢れも起きない)。
        if let Some(end) = subscription.end_of_track.as_ref()
            && location > end
        {
            return Some("object received after End of Track");
        }
        // draft §12.1 条件 4: "An Object is received in a Group whose Object ID is larger than
        // the final Object in the Group" であるため、Group 終端も宣言した Object 自身は
        // Malformed にしない。`ended_groups` は「存在しない最小の Object ID」であり、
        // 終端を宣言した Object 自身は存在するものとして正規化済み (`object_id + 1`)。
        if let Some(&end_object_id) = subscription.ended_groups.get(&location.group_id)
            && location.object_id >= end_object_id
        {
            return Some("object received after End of Group");
        }
        None
    }

    /// Object Status から End of Group / End of Track を状態へ記録する
    ///
    /// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 4/5 は「final Object より
    /// **larger than**」な Object だけを Malformed とし、final Object は終端を宣言した Object
    /// 自身である。宣言した位置を不存在として記録すると、同じ Object の再受信が条件 10 と
    /// 誤判定されるため、「存在しない最小の Object ID」を記録して宣言した Object 自身は存在する
    /// ものとして扱う。同じ位置の重複は条件 6 の内容比較に委ねる。
    ///
    /// - 0x3 (End of Group): `ended_groups` に「存在しない最小の Object ID」として宣言位置の
    ///   1 つ先 (`object_id + 1`) を記録する。同一位置の重複は §12.1 条件 6 の内容比較に委ねる
    /// - 0x4 (End of Track): `end_of_track` に宣言 Location 自身を格納し、判定は
    ///   `location > end` の厳密比較にする (`object_after_track_end`)
    pub(super) fn record_object_status_end(
        &mut self,
        request_id: u64,
        group_id: u64,
        object_id: u64,
        status: Option<u64>,
    ) {
        let Some(status) = status else { return };
        let Some(subscription) = self.subscriptions.get_mut(&request_id) else {
            return;
        };
        match status {
            OBJECT_STATUS_END_OF_GROUP => {
                // draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 4 は終端を宣言した
                // Object 自身を "the final Object in the Group" として扱い、"larger than" な
                // Object だけを Malformed とする。`ended_groups` は「存在しない最小の Object ID」
                // を保持するため、宣言した Object 自身を存在するものとして 1 つ先を記録する
                // (宣言位置を不存在にすると、同じ Object の再受信が条件 10 と衝突する)。
                // `u64::MAX` では境界を 1 つ先へ進められず、宣言した Object 自身の再受信も
                // Malformed のままになる既知の限界がある (`Subscription::ended_groups` の doc)。
                let end = object_id.saturating_add(1);
                // 既にもっと手前で終端宣言されている場合は狭い方 (小さい方) を残す
                subscription.record_ended_group(group_id, end);
            }
            OBJECT_STATUS_END_OF_TRACK => {
                let location = Location {
                    group_id,
                    object_id,
                };
                subscription.end_of_track = Some(match subscription.end_of_track.take() {
                    Some(existing) => existing.min(location),
                    None => location,
                });
            }
            _ => {}
        }
    }

    /// END_OF_GROUP bit が立った Group の終端を「存在しない最小 Object ID」で記録する
    ///
    /// draft-ietf-moq-transport-23 §11.2.1 (Object Datagram) の END_OF_GROUP bit は
    /// "no Object with the same Group ID and an Object ID greater than the Object ID in this
    /// datagram exists" なので、宣言位置の 1 つ後ろが存在しない最小 ID になる。
    /// §11.3.1 (Subgroup Header) の END_OF_GROUP bit + FIN も同じ表現に正規化する
    /// (§12.1 の "the last Object before a FIN in a Subgroup which has the END_OF_GROUP bit set")。
    pub(super) fn record_group_end_after(
        &mut self,
        request_id: u64,
        group_id: u64,
        last_object_id: u64,
    ) {
        let Some(subscription) = self.subscriptions.get_mut(&request_id) else {
            return;
        };
        let end = last_object_id.saturating_add(1);
        subscription.record_ended_group(group_id, end);
    }

    /// Malformed Track を検出したときに同じ Track の全 request を終端する (draft §12.1 (Malformed Tracks))
    ///
    /// §12.1: "When a subscriber detects a Malformed Track, it MUST cancel any corresponding
    /// subscription or fetches for that Track from that publisher (see Section 6.4.2.3), and
    /// SHOULD deliver an error to the application."
    ///
    /// draft-23 §3.1 (Subscriptions) も同一 Track への複数同時 subscription を許可するため、
    /// 検出した request だけでなく、
    /// 同じ Track に対する自側 subscriber 役の subscription と FETCH をすべて cancel する。
    /// 個々の request の終端処理は [`Self::terminate_request_for_malformed_track`] が担う。
    /// 検出した request は sibling の終端後に最後に処理し、渡された `stream_id` の reset を維持する。
    ///
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn terminate_malformed_track(
        &mut self,
        request_id: u64,
        stream_id: Option<DataStreamId>,
        reason: &'static str,
    ) {
        // 検出した request の Track を先に取り出す (sibling 列挙中は可変借用しない)
        if let Some((track_namespace, track_name, my_role)) = self.malformed_track_of(request_id) {
            self.terminate_malformed_track_siblings(
                request_id,
                &track_namespace,
                &track_name,
                my_role,
                reason,
            );
        }
        self.terminate_request_for_malformed_track(request_id, stream_id, reason);
    }

    /// 受信メッセージの Request ID と Full Track Name から Malformed Track を終端する
    ///
    /// 初回 PUBLISH は購読を登録する前に Malformed Track を検出しうるため、
    /// [`Self::terminate_malformed_track`] のように自側の状態から Track を取り出せない。
    /// 受信メッセージが運ぶ Full Track Name を明示して同じ Track の既存の subscription /
    /// FETCH を cancel し、検出した PUBLISH 自身は購読として登録しないまま bidi request
    /// stream の cancel と `RequestTerminated` で終端する。
    ///
    /// §12.1 (Malformed Tracks) の "it MUST cancel any corresponding subscription or fetches
    /// for that Track from that publisher (see Section 6.4.2.3), and SHOULD deliver an error
    /// to the application." を、未登録の request でも満たすための経路である。
    /// 検出した PUBLISH を購読として登録しないため、アプリは正常な受信として観測しない。
    ///
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn terminate_malformed_track_for_publish(
        &mut self,
        request_id: u64,
        track_namespace: &TrackNamespace,
        track_name: &[u8],
        reason: &'static str,
    ) {
        // 初回 PUBLISH の時点では自側の subscription は未登録であり、Track の文脈は
        // 受信メッセージの Full Track Name から解決する。自側は常に subscriber 役である。
        self.terminate_malformed_track_siblings(
            request_id,
            track_namespace,
            track_name,
            TrackRole::Subscriber,
            reason,
        );
        self.terminate_unregistered_request_for_malformed_track(
            request_id,
            RequestKind::Publish,
            reason,
        );
    }

    /// 指定 request の Track 文脈 (名前空間 / 名前 / 自側の役割) を取り出す
    ///
    /// subscription / FETCH / TRACK_STATUS の順に探す。TRACK_STATUS は購読状態を持たないが、
    /// draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track Properties) が
    /// TRACK_STATUS_OK の Property 検証を求めるため、Track 文脈の解決対象に含める。
    fn malformed_track_of(&self, request_id: u64) -> Option<(TrackNamespace, Vec<u8>, TrackRole)> {
        if let Some(subscription) = self.subscriptions.get(&request_id) {
            Some((
                subscription.track_namespace.clone(),
                subscription.track_name.clone(),
                subscription.my_role,
            ))
        } else if let Some(fetch) = self.fetches.get(&request_id) {
            fetch
                .track_namespace
                .clone()
                .zip(fetch.track_name.clone())
                .map(|(track_namespace, track_name)| (track_namespace, track_name, fetch.my_role))
        } else {
            self.track_status_requests.get(&request_id).map(|entry| {
                (
                    entry.track_namespace.clone(),
                    entry.track_name.clone(),
                    entry.my_role,
                )
            })
        }
    }

    /// 同じ Track の sibling request を Malformed Track として終端する
    ///
    /// `(track_namespace, track_name, my_role)` の `my_role` が `Subscriber` のときだけ
    /// sibling を列挙する。publisher 役の subscription / FETCH は自側が配信する側であり、
    /// §12.1 の "cancel any corresponding subscription or fetches for that Track from that
    /// publisher" の対象ではない。
    ///
    /// sibling の data stream はこの Session が reset しない。request stream の STOP_SENDING を
    /// 受けた publisher が §3.1.2 / §3.2.4 の MUST で reset するため、`ResetDataStream` は
    /// 検出した data stream だけに発行する (呼び出し元が `stream_id` を渡す)。
    fn terminate_malformed_track_siblings(
        &mut self,
        request_id: u64,
        track_namespace: &TrackNamespace,
        track_name: &[u8],
        my_role: TrackRole,
        reason: &'static str,
    ) {
        if my_role != TrackRole::Subscriber {
            return;
        }
        let mut siblings = Vec::new();
        // subscription は索引から、FETCH は fetches から列挙する。
        // 検出した request 自身は呼び出し元が最後に処理するため除外する。
        let key = (
            track_namespace.clone(),
            track_name.to_vec(),
            TrackRole::Subscriber,
        );
        if let Some(ids) = self.aliases.subscriptions_by_track.get(&key) {
            siblings.extend(ids.iter().copied().filter(|&id| id != request_id));
        }
        for (id, fetch) in &self.fetches {
            if *id != request_id
                && fetch.my_role == TrackRole::Subscriber
                && fetch.track_namespace.as_ref() == Some(track_namespace)
                && fetch.track_name.as_deref() == Some(track_name)
            {
                siblings.push(*id);
            }
        }
        // HashMap の反復順に依存せず、同じ入力で同じイベント順になるよう request id を
        // 昇順に揃える (AliasState が HashMap 反復順への依存を避ける方針と同じ)。
        siblings.sort_unstable();
        siblings.dedup();
        for sibling in siblings {
            self.terminate_request_for_malformed_track(sibling, None, reason);
        }
    }

    /// 状態を持たない request を Malformed Track として終端する
    ///
    /// 購読登録前の初回 PUBLISH のように、Session がまだ request の状態を持たない場合に使う。
    /// bidi request stream の受信方向を STOP_SENDING、送信方向を RESET_STREAM で
    /// [`STREAM_MALFORMED_TRACK`] により打ち切り (§6.4.2.3 / §12.5)、
    /// `RequestTerminated { reason: MalformedTrack }` を発行してアプリへエラーを届ける
    /// (§12.1 の SHOULD)。
    ///
    /// `request_streams` に entry を作らないため、peer が reset を観測する前に送った
    /// stream close は [`Session::rejected_request_ids`] 経由で no-op に吸収される。
    fn terminate_unregistered_request_for_malformed_track(
        &mut self,
        request_id: u64,
        kind: RequestKind,
        reason: &'static str,
    ) {
        self.rejected_request_ids.insert(request_id);
        // 状態を持たない request では deadline は開始されていないが、同じ request id に
        // 対する遅延メッセージを no-op にする状態を既存の終端経路と揃えておく。
        self.clear_control_message_deadline(request_id);
        self.clear_request_stream_goaway_deadline(request_id);
        self.events
            .push_back(SessionEvent::StopSendingRequestStream {
                request_id,
                error_code: STREAM_MALFORMED_TRACK,
            });
        self.events.push_back(SessionEvent::ResetRequestStream {
            request_id,
            error_code: STREAM_MALFORMED_TRACK,
        });
        self.events.push_back(SessionEvent::RequestTerminated {
            request_id,
            kind,
            reason: TerminationReason::MalformedTrack { reason },
        });
    }

    /// Malformed Track を検出した 1 件の request を終端する (draft §12.1 (Malformed Tracks))
    ///
    /// [`Self::terminate_malformed_track`] が同じ Track の sibling を列挙して呼ぶほか、
    /// 検出した request 自身の終端にも使う。
    ///
    /// **セッション全体は閉じない。** 該当 request だけを Terminated にし、他の Track の
    /// request は生き残る (同じ Track の sibling は呼び出し元が終端する)。
    ///
    /// 行うこと:
    /// - 該当 subscription / fetch を `Terminated` へ遷移させる
    /// - TRACK_STATUS の entry は応答済みの失敗 (`TrackStatusResponse::Error`) として確定する
    ///   (TRACK_STATUS_OK の Track Properties から Malformed Track を検出した経路)
    /// - 対象 request の bidi request stream を cancel する
    ///   ([`SessionEvent::StopSendingRequestStream`] → [`SessionEvent::ResetRequestStream`] の順、
    ///   どちらも [`STREAM_MALFORMED_TRACK`] (§6.4.2.3 / §12.5))
    /// - `stream_id` が与えられていれば、その data stream を
    ///   [`STREAM_MALFORMED_TRACK`] で `ResetDataStream` する
    ///   (§12.1 の "reset any fetch streams with Status Code MALFORMED_TRACK" に対応)
    /// - `RequestTerminated { reason: MalformedTrack }` を発行してアプリへエラーを届ける
    ///   (§12.1 の SHOULD)
    ///
    /// drain 中の subscription は既に PUBLISH_DONE で正常終了を通知済みのため、早期 return
    /// 経路では `RequestTerminated` を発行せず、§12.1 の SHOULD のエラー通知は行わない。
    ///
    /// 既に `Terminated` のエントリには `RequestTerminated` を発行しない (二重発行の抑止)。
    /// PUBLISH_DONE 受信済み (`publish_done` が `Some`) の subscription は `publish_done` を
    /// `None` にリセットして drain モードを解除し、以後のデータを破棄対象にする
    /// (draft §12.1 の MUST cancel に従い、malformed 検出後のデータは破棄する)。
    /// このとき `stream_id` が与えられていれば `ResetDataStream` は発行する
    /// (draft §12.1 の reset 要求を維持。抑止するのは `RequestTerminated` の発行のみ)。
    /// `publish_done` が `None` (キャンセル由来) の `Terminated` は早期 return で何もしない。
    ///
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    fn terminate_request_for_malformed_track(
        &mut self,
        request_id: u64,
        stream_id: Option<DataStreamId>,
        reason: &'static str,
    ) {
        let kind = if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            if subscription.state == SubscriptionState::Terminated {
                // 二重発行の抑止。キャンセル由来 (`publish_done` が `None`) は何もしない
                if is_cancelled_terminated(subscription) {
                    return;
                }
                // PUBLISH_DONE 受信済み: drain モードを解除し、以後のデータを破棄対象にする。
                // `RequestTerminated` は発行せず、`ResetDataStream` のみ発行する。drain 中の
                // subscription は PUBLISH_DONE で正常終了を通知済みであり、malformed 検出で
                // 同じ終端を重複通知しない実装判断である。この経路では §12.1 の SHOULD
                // "deliver an error to the application" のエラー通知は行わない。
                // drain 中は PUBLISH_DONE より後に開かれる fill fetch stream を受理していたため、
                // 解除後も遅延 data stream を破棄対象として受理できるよう rejected_request_ids に
                // 記録する (記録しないと遅延 FETCH_HEADER が PROTOCOL_VIOLATION になる)。
                // 記録は subscription 存続中の遅延 fill stream 受理判定と、破棄後に届く
                // request stream close の no-op 吸収に使う。除去は forget 後に届いた close 通知の
                // no-op 経路が行い、close が forget より先に届いた場合はセッション終了まで残る。
                subscription.publish_done = None;
                self.rejected_request_ids.insert(request_id);
                if let Some(stream_id) = stream_id {
                    self.events.push_back(SessionEvent::ResetDataStream {
                        stream_id,
                        error_code: STREAM_MALFORMED_TRACK,
                        // malformed 検出時は header の完全性が保証できないため RESET_STREAM とする
                        reliable_size: None,
                        tracking: ResetTracking::Removed,
                    });
                }
                return;
            }
            subscription.state = SubscriptionState::Terminated;
            // subscription は SUBSCRIBE 由来と PUBLISH 由来がある。`request_streams` の
            // 記録が正しい種別を持つのでそれを優先する
            // (詳細は `Session::request_kind_for_termination` の doc 参照)。
            self.request_kind_for_termination(request_id)
        } else if let Some(fetch) = self.fetches.get_mut(&request_id) {
            // sibling 列挙から同じ Track の FETCH もここへ到達する。
            // 既に `Terminated` の fetch には二重発行しない。データストリームの FIN / RESET で
            // `Terminated` になった fetch は応答と受信 data stream が既に閉じており、cancel で
            // 止める対象が残っていないため、ここでは何もしない (bidi request stream は
            // アプリが FIN で閉じる)。
            if fetch.state == FetchState::Terminated {
                return;
            }
            fetch.state = FetchState::Terminated;
            RequestKind::Fetch
        } else if let Some(entry) = self.track_status_requests.get_mut(&request_id) {
            // TRACK_STATUS は購読も FETCH も持たない単発の問い合わせである。draft
            // §12.1 (Malformed Tracks) の MUST cancel の対象は subscription / FETCH だが、
            // TRACK_STATUS_OK の Track Properties から Malformed Track を検出した場合は、
            // この request 自身も終端してアプリへ理由を届ける (SHOULD)。
            // 応答済み・終端済みの entry は終端を重ねない。
            if entry.response.is_some() || entry.terminated {
                return;
            }
            entry.response = Some(TrackStatusResponse::Error);
            RequestKind::TrackStatus
        } else {
            // 対象が既に回収されている場合は通知だけ行わない (二重終端を避ける)
            return;
        };
        self.clear_control_message_deadline(request_id);
        // malformed 終端でローカルから request を閉じるため、request stream GOAWAY の
        // reset deadline も解除する
        self.clear_request_stream_goaway_deadline(request_id);
        // malformed 終端後に bidi request stream の close 通知を受けても二重終端しないよう、
        // close 未受信の request_streams entry を除去して rejected_request_ids に登録する
        // (`forget_fetch` と同じ前例)。
        if self.request_streams.remove(&request_id).is_some() {
            self.rejected_request_ids.insert(request_id);
        }
        self.peer_fin_received.remove(&request_id);
        self.local_fin_sent.remove(&request_id);
        // draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) の cancel 手順に従い、受信方向を
        // 先に STOP_SENDING で打ち切り、続けて送信方向を RESET_STREAM で打ち切るよう I/O 層へ
        // 指示する (送信方向が既に FIN / RESET 済みの場合の扱いは `ResetRequestStream` の doc 参照)。
        self.events
            .push_back(SessionEvent::StopSendingRequestStream {
                request_id,
                error_code: STREAM_MALFORMED_TRACK,
            });
        self.events.push_back(SessionEvent::ResetRequestStream {
            request_id,
            error_code: STREAM_MALFORMED_TRACK,
        });
        if let Some(stream_id) = stream_id {
            // draft §12.1 (Malformed Tracks): Malformed Track を運んだ data stream は
            // MALFORMED_TRACK で reset する
            self.events.push_back(SessionEvent::ResetDataStream {
                stream_id,
                error_code: STREAM_MALFORMED_TRACK,
                // malformed 検出時は header の完全性が保証できないため RESET_STREAM とする
                reliable_size: None,
                tracking: ResetTracking::Removed,
            });
        }
        self.events.push_back(SessionEvent::RequestTerminated {
            request_id,
            kind,
            reason: TerminationReason::MalformedTrack { reason },
        });
    }

    /// 受信したパディングデータグラムを Session に通知する (draft §11.5.2 (Padding Datagrams))
    ///
    /// §11.5.2 は "The receiver MUST discard all data received in a padding datagram."
    /// と無条件の破棄を要求する。ペイロードの内容による分岐は無いので、本 API は
    /// ペイロードを受け取らず、状態も追跡せずに受諾する。
    ///
    /// 送信側には全バイト 0x00 の MUST があるが (§11.5.2)、**非 0 バイトを受信した場合の
    /// 受信側の動作を draft は規定していない**。破棄が MUST である以上、非 0 を
    /// protocol error として扱う根拠は無いため、無条件破棄とする。したがって I/O 層も
    /// ペイロードの検査は不要であり、Session へ渡す必要もない。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn recv_padding_datagram(&mut self) -> Result<(), SessionError> {
        self.require_established()?;
        Ok(())
    }

    /// シリアライズ途中の Object で stream が graceful 終了したことを報告する
    /// (draft §11.3 (Subgroup Streams))
    ///
    /// draft-ietf-moq-transport-23 §11.3 (Subgroup Streams): "If a stream ends gracefully
    /// (i.e., the stream terminates with a FIN) in the middle of a serialized Object, the
    /// receiver SHOULD close the session with TRUNCATED_OBJECT."
    ///
    /// Sans I/O の Session は decoder を持たない (`SubgroupStreamDecoder` /
    /// `FetchStreamDecoder` はアプリケーションが Session の外で保持する) ため、
    /// decoder の `finish()` が `UnexpectedEof` を返したことを Session が自力で知れない。
    /// アプリケーションがそれを検出したときに本 API を呼ぶ。
    ///
    /// §11.3 は SHOULD なので、本 API を **呼ぶこと自体が** セッションを閉じる判断である。
    /// 呼び出すと `TRUNCATED_OBJECT` で session fail し `Err` を返す。
    ///
    /// 例外は破棄対象 stream のみである。`Discarded` variant、またはキャンセル由来
    /// `Terminated` に属し現在も生きた Object の帰属先が無い `Subgroup` variant は
    /// no-op で受理する (draft §3.1.3 (Track Alias) の破棄対象と、
    /// [`recv_data_stream_closed`](Self::recv_data_stream_closed) の FIN / RESET と同じ後始末を
    /// 行う)。帰属実績の参照先が既に `forget_subscription` で回収されている場合も
    /// 生きた帰属先とは扱わない (死んだ id を指したまま session を閉じない)。
    /// 帰属先 subscription が現在も生きている stream は、その subscription にとって
    /// 生きた stream なので吸収せず、§11.3 の SHOULD どおり session を閉じる。
    ///
    /// [`recv_data_stream_closed`](Self::recv_data_stream_closed) との呼び出し順序は問わない。
    /// stream が既に登録解除されていても閉じる (順序で挙動が変わると、アプリケーションが
    /// FIN 通知と decoder 検査のどちらを先に行うかで結果が変わってしまう)。
    ///
    /// RESET による途中終了は §11.3.2 の別経路であり本 API の対象ではない。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn report_mid_object_fin(&mut self, stream_id: DataStreamId) -> Result<(), SessionError> {
        self.require_established()?;
        // 破棄対象 stream での mid-object FIN は no-op で受理する
        // (アプリが decoder を回して mid-object FIN を検出した場合でも、
        // 破棄対象 stream でセッションを fail させない)
        let removed = self.data_streams.incoming.remove(&stream_id);
        self.timing.data_stream_last_activity_ms.remove(&stream_id);
        // 破棄対象: Discarded variant、またはキャンセル由来 Terminated に属し
        // 現在も生きた Object の帰属先が無い Subgroup variant。保持集合に含まれる id も対象。
        // 判定と後始末は `discard_cancelled_subgroup_stream` に集約している
        let removed_subgroup = removed
            .as_ref()
            .and_then(IncomingDataStream::as_subgroup)
            .copied();
        let discarded = matches!(removed, Some(IncomingDataStream::Discarded { .. }))
            || removed_subgroup
                .is_some_and(|stream| self.discard_cancelled_subgroup_stream(&stream));
        if discarded {
            // 除去した id は保持集合へ移し、以後の終端通知 (FIN / RESET_STREAM) も
            // no-op で吸収する (recv_data_stream_closed との呼び出し順序に依存させない)
            self.retain_discarded_stream_id(stream_id);
            return Ok(());
        }
        if self.data_streams.discarded.contains_key(&stream_id) {
            return Ok(());
        }
        // draft-ietf-moq-transport-23 §11.3 (Subgroup Streams) / §12.2
        // (Session Termination Codes): シリアライズ途中の Object での FIN は
        // TRUNCATED_OBJECT (0x203) でセッションを閉じる。
        let err = SessionError::new(
            SESSION_TRUNCATED_OBJECT,
            "data stream finished in the middle of a serialized object",
        );
        self.fail(err.clone());
        Err(err)
    }

    /// 受信 uni data stream の終端を Session に通知する
    ///
    /// subgroup stream は subgroup tracker に反映し、fetch stream は既存の
    /// `recv_fetch_data_stream_closed` に dispatch する。fill fetch stream (`fetches` に
    /// entry を持たない FETCH stream) は dispatch せず、Stream Count の open 数を戻して
    /// 吸収する。header 未受理のまま終わった stream は単に破棄する。
    ///
    /// FIN で閉じた stream に対して同じ id の終端をもう一度通知しても no-op で吸収する。
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) が「FIN を受信した
    /// アプリケーションはその後の reset を無視してよい」と定めており、QUIC では FIN 送信後も
    /// RESET_STREAM を送れるためである。保持期間は `peer_alias_retention_ms`
    /// (`tick_discarded_data_stream_ids` が掃除する)。
    ///
    /// END_OF_GROUP bit + FIN の Group 終端確定は、この stream で最後に Object を受理した
    /// 帰属先 subscription に反映する (共有 Track Alias で帰属先が stream 所有者と異なる
    /// 場合がある。draft §3.1 (Subscriptions))。帰属先がキャンセル由来 `Terminated` なら
    /// 破棄対象として記録しない。帰属実績の参照先が既に `forget_subscription` で回収されて
    /// いる場合も生きた帰属先とは扱わず、header 時に紐づいた所有者へフォールバックする。
    /// 帰属実績が無い stream は header 時に紐づいた所有者を使い、所有者がキャンセル由来なら
    /// subscription スコープの状態は更新せず no-op で吸収する。
    /// このときも `peer_subgroups` には wire 構造の終端状態 (FIN / RESET) だけを記録する。
    /// track 単位の事実記録であり破棄対象 subscription のデータを受理する意味ではない。
    /// エントリを `Open` のまま残すと、同じ `(track_alias, group_id, subgroup_id)` の
    /// 正当な再オープン (RESET 後 / STOP_SENDING 後の PAUSED 1→0 による再開) が open 衝突で
    /// session close になるためである (draft §2.2 / §11.3.2)。
    ///
    /// 本 API は Object 境界での終端を前提とする。シリアライズ途中の Object で FIN した
    /// 場合は draft §11.3 によりセッションを閉じるべきなので、アプリケーションは
    /// decoder の `finish()` 失敗を検出して
    /// [`report_mid_object_fin`](Self::report_mid_object_fin) を呼ぶ。Session は decoder を
    /// 持たないため、本 API 側でその判定はできない。
    pub fn recv_data_stream_closed(
        &mut self,
        stream_id: DataStreamId,
        end: RequestStreamEnd,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        let Some(stream) = self.data_streams.incoming.remove(&stream_id) else {
            // 破棄対象の保持集合に含まれる stream id の終端は no-op で吸収する
            // (STOP_SENDING 送信後に届く peer の FIN / RESET_STREAM など。保持期間中は
            // 吸収し続け、掃除は tick_discarded_data_stream_ids が行う)
            if self.data_streams.discarded.contains_key(&stream_id) {
                // 遅延 fetch stream の終端を観測したため、同じ request ID の許容を解除する
                if let Some(request_id) = self.fetch_error_late_stream_ids.remove(&stream_id) {
                    self.fetch_error_late_streams.remove(&request_id);
                }
                return Ok(());
            }
            // FIN で閉じた stream に対して、その後に届く RESET_STREAM は no-op で吸収する。
            // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams):
            // "A sender might send all objects in a Subgroup and the FIN on a QUIC stream, and
            // then reset the stream. In this case, the receiving application would receive the
            // FIN if and only if all objects were received. If the application receives all data
            // on the stream and the FIN, it can ignore any subsequent reset."
            // QUIC では FIN 送信後も RESET_STREAM を送れるため、この順序は正当である。
            // FIN の重複通知は I/O 層の誤りであり、従来どおり unknown stream id として
            // 検出する (吸収するのは reset のみ)。
            if matches!(end, RequestStreamEnd::Reset { .. })
                && self.data_streams.fin_closed.contains_key(&stream_id)
            {
                return Ok(());
            }
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "data stream close received for unknown stream id",
            ));
        };
        self.timing.data_stream_last_activity_ms.remove(&stream_id);
        // FIN で閉じた id を保持し、以後の終端通知 (RESET_STREAM) を no-op で吸収する。
        // QUIC の stream id は再利用されないため、保持中に同一 id の正当なイベントが
        // 届くことはない。掃除は tick_discarded_data_stream_ids が行う。
        if matches!(end, RequestStreamEnd::Fin) {
            self.retain_fin_closed_stream_id(stream_id);
        }
        match stream {
            IncomingDataStream::AwaitingHeader { .. } => Ok(()),
            IncomingDataStream::Subgroup(stream) => {
                // FIN / RESET の Group 終端確定と tracker 更新は Object の帰属先に反映する。
                // 帰属実績が無ければ header 時に紐づいた stream 所有者を使う。帰属実績の
                // 参照先が forget 済みの場合は死んだ id へ記録・終端しないよう所有者へ
                // フォールバックする
                let attributed_request_id = self
                    .live_attribution(stream.last_attributed_request_id)
                    .unwrap_or(stream.request_id);
                // キャンセル由来 Terminated に属する既存 stream の終端は破棄対象として
                // no-op で吸収する (subscription スコープの状態は更新しない)。id は保持集合へ
                // 移して以後の受信・終端も吸収し続ける (draft §3.1.3)。
                // 破棄分岐の判定と後始末は `discard_cancelled_subgroup_stream` に集約している
                if self.discard_cancelled_subgroup_stream(&stream) {
                    if let Some(subgroup_id) = stream.subgroup_id {
                        // 破棄分岐でも wire 構造の終端を tracker に記録する。これは
                        // 破棄対象 subscription のデータを受理するという意味ではなく、
                        // track 単位の wire 事実を記録するものである。記録しないと
                        // エントリが `Open` のまま残り、同じ
                        // `(track_alias, group_id, subgroup_id)` の正当な再オープン
                        // (RESET 後 / STOP_SENDING 後の PAUSED 1→0 による再開、
                        // draft §2.2 / §11.3.2) が open 衝突で session close になる。
                        match end {
                            RequestStreamEnd::Fin => {
                                // 条件 3 (同一 Subgroup を複数 FIN で最終 Object 不一致) の
                                // Err では mark_fin が状態を更新しない (`Open` のまま) ため、
                                // reset として終端状態にする
                                if self
                                    .peer_subgroups
                                    .mark_fin(
                                        stream.track_alias,
                                        stream.group_id,
                                        subgroup_id,
                                        stream.last_object_id,
                                    )
                                    .is_err()
                                {
                                    self.peer_subgroups.mark_reset(
                                        stream.track_alias,
                                        stream.group_id,
                                        subgroup_id,
                                        None,
                                    );
                                }
                            }
                            RequestStreamEnd::Reset { reliable_size, .. } => {
                                self.peer_subgroups.mark_reset(
                                    stream.track_alias,
                                    stream.group_id,
                                    subgroup_id,
                                    reliable_size,
                                );
                            }
                        }
                    }
                    self.retain_discarded_stream_id(stream_id);
                    return Ok(());
                }
                // draft §11.3.1 (Subgroup Header) / §12.1 (Malformed Tracks):
                // END_OF_GROUP bit が立った subgroup stream が FIN で終わったら、その stream の
                // 最終 Object が Group の最終 Object になる。以降その Group に来る大きい
                // Object ID は Malformed Track として扱う。帰属先がキャンセル由来 Terminated の
                // 場合は破棄対象なので記録しない (tracker を汚染しない)。
                if stream.end_of_group
                    && matches!(end, RequestStreamEnd::Fin)
                    && !self.is_cancelled_terminated_subscription(attributed_request_id)
                {
                    if let Some(last_object_id) = stream.last_object_id {
                        self.record_group_end_after(
                            attributed_request_id,
                            stream.group_id,
                            last_object_id,
                        );
                    } else {
                        // END_OF_GROUP 空 Subgroup (オブジェクト 0 個) の FIN:
                        // draft §11.3.1 (Subgroup Header) の END_OF_GROUP bit
                        // ("indicates that this subgroup contains the largest Object in
                        // the Group") をオブジェクト 0 個に適用すると、この Group には
                        // 配達すべきオブジェクトが存在しないことを宣言したことになる。
                        // 「存在しない最小の Object ID = 0」として終端を記録し、後から
                        // この Group に届くオブジェクトは Malformed Track として検出する
                        // (draft §12.1 (Malformed Tracks))。
                        // `record_group_end_after` は last_object_id + 1 を記録するため
                        // 0 を渡すと 1 になり「Object ID 0 すら存在しない」という空 Group
                        // の意味論を壊す。ここでは 0 を直接記録する。
                        if let Some(subscription) =
                            self.subscriptions.get_mut(&attributed_request_id)
                        {
                            subscription.record_ended_group(stream.group_id, 0);
                        }
                    }
                }
                if let Some(subgroup_id) = stream.subgroup_id {
                    // per-subgroup delivery timeout オーバーライドのエントリを削除する。
                    // 帰属先が stream 所有者と異なる場合があるため、両方の subscription から
                    // 削除する
                    self.remove_subgroup_delivery_timeout_override(
                        stream.request_id,
                        stream.timeout_override_request_id,
                        stream.group_id,
                        subgroup_id,
                    );
                    match end {
                        RequestStreamEnd::Fin => {
                            // draft §12.1 (Malformed Tracks) 条件 3: 同一 Subgroup が複数
                            // stream で FIN され最終 Object が異なる場合を検出する
                            if let Err(err) = self.peer_subgroups.mark_fin(
                                stream.track_alias,
                                stream.group_id,
                                subgroup_id,
                                stream.last_object_id,
                            ) {
                                // stream は incoming から除去済みのため、所有者の open 中の
                                // 受信 stream 数をここで戻す (計数リークで `cleanup_ready` が
                                // 永久に false になるのを防ぐ)
                                let _ = self.note_incoming_stream_closed(stream.request_id);
                                // 終端対象は帰属先 (帰属実績が無ければ stream 所有者)。同じ Track の
                                // subscriber 役の subscription / FETCH も sibling として終端される
                                self.terminate_malformed_track(
                                    attributed_request_id,
                                    None,
                                    err.reason(),
                                );
                                return Err(SessionError::new(
                                    SESSION_PROTOCOL_VIOLATION,
                                    err.reason(),
                                ));
                            }
                        }
                        RequestStreamEnd::Reset { reliable_size, .. } => {
                            self.peer_subgroups.mark_reset(
                                stream.track_alias,
                                stream.group_id,
                                subgroup_id,
                                reliable_size,
                            );
                        }
                    }
                }
                self.close_incoming_stream_or_fail(stream.request_id)
            }
            IncomingDataStream::Discarded { request_id } => {
                // 遅延 fetch stream の終端を観測したため、同じ request ID の許容を解除する
                if let Some(request_id) = request_id {
                    self.forget_fetch_error_late_stream(request_id, Some(stream_id));
                }
                // 破棄対象 stream の終端は no-op で吸収し、id を保持集合へ移す
                self.retain_discarded_stream_id(stream_id);
                Ok(())
            }
            IncomingDataStream::Fetch(stream) => {
                let request_id = stream.request_id;
                let fetch_state = self.fetches.get(&request_id).map(|fetch| fetch.state);
                // draft-ietf-moq-transport-23 §3.2.2 (Gaps in a Fetch Stream): 末尾の gap は
                // FIN でしか検出できない。dispatch は fetch を Terminated にして保留状態を
                // 整理するため、保留中の gap を失わないよう先に確定する。
                let gap_error = match fetch_state {
                    // REQUEST_ERROR / cancel で終端済みの fetch は応答範囲が確定しないため、
                    // 保留中の判定を破棄する (data stream の終端は遅延 stream として吸収する)。
                    Some(FetchState::Terminated) => {
                        self.pending_fetch_tails.remove(&request_id);
                        None
                    }
                    _ => self.finish_fetch_gap_stream(stream_id, &stream, end).err(),
                };
                let result = match fetch_state {
                    // fill fetch stream は `fetches` に entry を持たない。Stream Count の
                    // open 数は gap 判定の成否によらず戻す (通常の FETCH 応答 stream は
                    // 集計対象外のため減算しない)
                    None => self.close_incoming_stream_or_fail(request_id),
                    // gap 判定で malformed を検出した場合、fetch は既に Terminated であり
                    // data stream の終端による state 遷移は不要
                    Some(_) if gap_error.is_some() => Ok(()),
                    Some(FetchState::Terminated) => Ok(()),
                    Some(_) => self.recv_fetch_data_stream_closed(request_id, end),
                };
                // 遅延 fetch stream の終端を観測したため、同じ request ID の許容を解除する
                self.forget_fetch_error_late_stream(request_id, Some(stream_id));
                match gap_error {
                    Some(err) => Err(err),
                    None => result,
                }
            }
        }
    }

    /// 受信 uni data stream に対して local endpoint が STOP_SENDING を送ることを通知する
    ///
    /// 通常の FETCH 応答 stream (`fetches` に entry を持つ FETCH stream) は既存の
    /// `send_fetch_stop_sending` に dispatch する。dispatch 先は bidi request stream の
    /// 受信方向へ `StopSendingRequestStream`、送信方向へ `ResetRequestStream` を順に発行する
    /// ため (draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management) /
    /// §6.4.2.3 (Request Cancellation and Rejection))、data stream だけを止めて
    /// bidi を開いたまま残すことはない。
    /// fill fetch stream (`fetches` に entry を持たない FETCH stream) は Stream Count の
    /// open 数を戻して吸収する。subgroup stream は
    /// reopen prohibited の追跡用に `StoppedByPeer` として記録する。
    /// キャンセル由来 `Terminated` に属し現在も生きた Object の帰属先が無い subgroup stream は
    /// 破棄対象として no-op で吸収し、生きた帰属先がある stream は通常どおり tracker と
    /// 会計を処理する (所有者のキャンセルだけでは帰属先への受信を止めない)。
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) /
    /// draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17):
    /// REQUEST_UPDATE で購読が再開された (PAUSED が 1→0 に変わった) 場合のみ再オープン MAY。
    pub fn send_data_stream_stop_sending(
        &mut self,
        stream_id: DataStreamId,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        let Some(stream) = self.data_streams.incoming.remove(&stream_id) else {
            // 破棄対象の保持集合に含まれる stream id への STOP_SENDING は no-op で吸収する
            // (保持期間中は吸収し続け、掃除は tick_discarded_data_stream_ids が行う)
            if self.data_streams.discarded.contains_key(&stream_id) {
                return Ok(());
            }
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "STOP_SENDING sent for unknown data stream id",
            ));
        };
        self.timing.data_stream_last_activity_ms.remove(&stream_id);
        match stream {
            IncomingDataStream::AwaitingHeader { .. } => Ok(()),
            IncomingDataStream::Subgroup(stream) => {
                // キャンセル由来 Terminated に属し、現在も生きた帰属先が無い既存 stream への
                // STOP_SENDING は破棄対象として no-op で吸収する。id は保持集合へ移して
                // 以後の受信・終端も吸収し続ける (draft §11.1)。
                // 生きた帰属先がある stream は帰属先にとって生きた stream なので、
                // 通常分岐で tracker と会計を処理する。
                // 破棄分岐の判定と後始末は `discard_cancelled_subgroup_stream` に集約している
                if self.discard_cancelled_subgroup_stream(&stream) {
                    if let Some(subgroup_id) = stream.subgroup_id {
                        // 破棄分岐でも wire 構造の終端 (STOP_SENDING 受信) を tracker に
                        // 記録する。track 単位の事実記録であり破棄対象 subscription の
                        // データを受理する意味ではない。記録しないとエントリが `Open` の
                        // まま残り、PAUSED 1→0 による再開後の正当な再オープン
                        // (draft §11.3.2 (Closing Subgroup Streams)) が open 衝突で session close になる。
                        self.peer_subgroups.mark_stop_sending(
                            stream.track_alias,
                            stream.group_id,
                            subgroup_id,
                        );
                    }
                    self.retain_discarded_stream_id(stream_id);
                    return Ok(());
                }
                if let Some(subgroup_id) = stream.subgroup_id {
                    // per-subgroup delivery timeout オーバーライドのエントリを削除する。
                    // 帰属先が stream 所有者と異なる場合があるため、両方の subscription から
                    // 削除する
                    self.remove_subgroup_delivery_timeout_override(
                        stream.request_id,
                        stream.timeout_override_request_id,
                        stream.group_id,
                        subgroup_id,
                    );
                    self.peer_subgroups.mark_stop_sending(
                        stream.track_alias,
                        stream.group_id,
                        subgroup_id,
                    );
                }
                self.close_incoming_stream_or_fail(stream.request_id)
            }
            IncomingDataStream::Discarded { .. } => {
                // 破棄対象 stream への STOP_SENDING は no-op で吸収し、id を保持集合へ移す
                self.retain_discarded_stream_id(stream_id);
                Ok(())
            }
            IncomingDataStream::Fetch(stream) => {
                let request_id = stream.request_id;
                let result = match self.fetches.get(&request_id).map(|fetch| fetch.state) {
                    // fill fetch stream は `fetches` に entry を持たない。Stream Count の
                    // open 数を戻す (通常の FETCH 応答 stream は集計対象外のため減算しない)
                    None => self.close_incoming_stream_or_fail(request_id),
                    Some(FetchState::Terminated) => Ok(()),
                    Some(_) => self.send_fetch_stop_sending(request_id),
                };
                // 遅延 fetch data stream の許容対象は、STOP_SENDING 後も publisher の
                // reset を観測して終端通知を吸収できるよう破棄対象の保持集合へ移す
                if self.fetch_error_late_stream_ids.contains_key(&stream_id)
                    || self
                        .fetch_error_late_streams
                        .get(&request_id)
                        .is_some_and(|timer| !timer.expired)
                {
                    self.retain_discarded_stream_id(stream_id);
                    self.fetch_error_late_stream_ids
                        .insert(stream_id, request_id);
                }
                result
            }
        }
    }

    /// 指定 request の受信 data stream を Session から除去する
    ///
    /// 共有 Track Alias では stream の Object が header 時の所有者とは別の
    /// subscription に帰属しうる (draft §3.1 (Subscriptions) のフィルタ再適用)。
    /// 所有者の `forget_subscription` で stream を除去すると移管先への受信が黙って
    /// 止まるため、移管先を次の順で決めて stream を維持する。
    ///
    /// 1. 最後に Object を受理した帰属先 (`last_attributed_request_id`) が現在も生きた
    ///    subscription ならその subscription
    /// 2. そうでなければ同じ Track Alias の生きた他候補 (`peer_publisher_aliases` の
    ///    登録順) の先頭。忘却対象の request_id は候補から除外する
    ///
    /// 移管では `request_id` を移管先へ付け替え、移管先の `incoming_subgroup_count` /
    /// `open_incoming_subgroup_count` に開いている stream として 1 本加算する。
    /// `timeout_override_request_id` は生存判定で正規化し、回収済み・キャンセル済みの
    /// subscription を override 所有者として参照し続けない (request_id 再利用時に
    /// 無関係な override を削除しないため)。`track_alias` / `group_id` / `subgroup_id` /
    /// `header_publisher_priority` / `resolved_publisher_priority` / `first_object_received` /
    /// `last_object_id` / `end_of_group` は維持する。per-subgroup delivery timeout override は
    /// 移管先に登録済みのため削除しない。`resolved_publisher_priority` は移管元の解決値の
    /// まま運ぶ (同一 Track Alias は同一 Track に限られ、Track Property の
    /// DEFAULT_PUBLISHER_PRIORITY が異なる購読間で共有される前提は置かない)。
    ///
    /// 移管先が無い場合のみ、従来どおり stream を除去し、帰属先が別 subscription の
    /// override を削除して id を破棄対象の保持集合へ移す。除去した FETCH data stream
    /// (fill fetch stream) の id も、購読の破棄後に関終端通知が届きうるため保持集合へ移す
    /// (`Session::forget_subscription` が STOP_SENDING を指示する経路)。
    ///
    /// 戻り値の [`RemovedIncomingStreams`] は `Session::forget_subscription` が
    /// `SessionEvent::StopSendingDataStream` を発行する対象を表す。
    /// # 戻り値
    ///
    /// 除去した stream の id を [`RemovedIncomingStreams`] で返す。呼び出し側
    /// (`Session::forget_subscription`) はこのうち STOP_SENDING を指示すべき stream に
    /// `SessionEvent::StopSendingDataStream` を発行する。FETCH の破棄経路
    /// (`Session::forget_fetch` / `terminate_subscriber_fetch` / `fetch_stop_sending_received`)
    /// は購読状態の削除ではないためイベントを発行しない。
    pub(super) fn remove_incoming_data_streams_for_request(
        &mut self,
        request_id: u64,
    ) -> RemovedIncomingStreams {
        let mut removed_ids = Vec::new();
        let mut removed_terminated_ids = Vec::new();
        let mut removed_fetch_ids = Vec::new();
        // 帰属先 (または同一 Track Alias の生きた他候補) へ移管した stream の移管先 request_id
        let mut migrated_request_ids = Vec::new();
        // 除去する Subgroup stream が保持する delivery timeout override のうち、
        // 帰属先が別 subscription のもの (group_id, subgroup_id, 帰属先 request_id)
        let mut removed_foreign_overrides = Vec::new();
        self.data_streams
            .incoming
            .retain(|stream_id, stream| match stream {
                IncomingDataStream::AwaitingHeader { .. } => true,
                IncomingDataStream::Subgroup(stream) => {
                    if stream.request_id == request_id {
                        // 移管先: 最後の帰属先が現在も生きていればそれを優先し、死んでいる
                        // (回収済み / キャンセル済み) 場合は同じ Track Alias の生きた他候補の
                        // 先頭へフォールバックする。subscription はこの retain の間に
                        // 消えないため、存在確認はここで足りる
                        let migration_target = live_attributed_request_id(
                            &self.subscriptions,
                            stream.last_attributed_request_id,
                        )
                        .filter(|&owner| owner != request_id)
                        .or_else(|| {
                            self.aliases
                                .peer_publisher_aliases
                                .get(&stream.track_alias)
                                .and_then(|candidates| {
                                    candidates.iter().copied().find(|&candidate| {
                                        candidate != request_id
                                            && live_attributed_request_id(
                                                &self.subscriptions,
                                                Some(candidate),
                                            )
                                            .is_some()
                                    })
                                })
                        });
                        match migration_target {
                            Some(owner) => {
                                stream.request_id = owner;
                                // 回収済み・キャンセル済みの request_id を override 所有者と
                                // して残さない
                                stream.timeout_override_request_id = live_attributed_request_id(
                                    &self.subscriptions,
                                    stream.timeout_override_request_id,
                                );
                                migrated_request_ids.push(owner);
                                true
                            }
                            None => {
                                removed_ids.push(*stream_id);
                                if let (Some(override_request_id), Some(subgroup_id)) =
                                    (stream.timeout_override_request_id, stream.subgroup_id)
                                {
                                    removed_foreign_overrides.push((
                                        stream.group_id,
                                        subgroup_id,
                                        override_request_id,
                                    ));
                                }
                                false
                            }
                        }
                    } else {
                        true
                    }
                }
                IncomingDataStream::Discarded {
                    request_id: Some(stream_request_id),
                } => {
                    if *stream_request_id == request_id {
                        // 既に破棄対象として扱われている stream には STOP_SENDING を重ねて
                        // 発行しない (保持集合への移動だけを行う)
                        removed_terminated_ids.push(*stream_id);
                        false
                    } else {
                        true
                    }
                }
                IncomingDataStream::Discarded { request_id: None } => true,
                IncomingDataStream::Fetch(stream) => {
                    if stream.request_id == request_id {
                        removed_fetch_ids.push(*stream_id);
                        false
                    } else {
                        true
                    }
                }
            });
        // 移管した stream を帰属先の開いている受信 stream として会計に加算する。
        // retain の判定で subscription の存在は確認済みであり、加算が Err になるのは
        // 計数のオーバーフローという防御検出のみなのでセッションを fail させる
        for owner in migrated_request_ids {
            if let Err(err) = self.note_incoming_stream_opened(owner) {
                self.fail(err.clone());
            }
        }
        for id in &removed_fetch_ids {
            self.timing.data_stream_last_activity_ms.remove(id);
            // 除去した fill fetch stream は破棄対象の保持集合へ常に移す。購読の
            // `forget_subscription` は open な受信 stream が残ったまま呼べるため
            // (キャンセル由来 `Terminated` は `cleanup_ready()` が即 true)、STOP_SENDING の
            // 指示後に peer が送る FIN / RESET_STREAM を unknown stream id の
            // `SESSION_PROTOCOL_VIOLATION` にしないためである。
            self.retain_discarded_stream_id(*id);
            if self.tolerates_late_data_stream(request_id) {
                // 遅延 fetch stream の終端観測で request ID の許容を解除できるよう逆引きを残す
                self.fetch_error_late_stream_ids.insert(*id, request_id);
            }
        }
        for id in removed_ids.iter().chain(removed_terminated_ids.iter()) {
            self.timing.data_stream_last_activity_ms.remove(id);
            // アプリは open 中 stream が残ったまま `forget_subscription` を呼びうる
            // (キャンセル由来 `Terminated` は `cleanup_ready()` が即 true)。
            // 除去した破棄対象 stream id は保持集合へ移し、以後の受信・終端を
            // no-op で吸収し続ける (draft §11.1)
            self.retain_discarded_stream_id(*id);
        }
        // 共有 Track Alias では override の帰属先が stream 所有者と異なりうる。stream と
        // 一緒に除去しないと、帰属先の終端通知が来ず override が残留する
        for (group_id, subgroup_id, override_request_id) in removed_foreign_overrides {
            self.remove_subgroup_delivery_timeout_override(
                request_id,
                Some(override_request_id),
                group_id,
                subgroup_id,
            );
        }
        self.peer_object_fields.remove(&request_id);
        // stream id の昇順に揃え、呼び出し側のイベント発行順を決定的にする
        removed_ids.sort_unstable();
        removed_fetch_ids.sort_unstable();
        RemovedIncomingStreams {
            subgroup_ids: removed_ids,
            fetch_ids: removed_fetch_ids,
        }
    }

    /// 指定 request の outgoing subgroup stream と datagram の追跡エントリを掃除する
    ///
    /// `forget_subscription` からのみ呼ばれる subscription 用の掃除。
    /// outgoing FETCH stream は対象外で、fetch 用の掃除は `forget_fetch`
    /// (`src/session/fetch.rs`) と終端通知 API (`send_fetch_data_stream_closed`) が行う。
    pub(super) fn remove_outgoing_data_plane_for_request(&mut self, request_id: u64) {
        let mut removed_ids: Vec<DataStreamId> = Vec::new();
        self.data_streams.outgoing.retain(|&stream_id, stream| {
            if stream.request_id == request_id {
                removed_ids.push(stream_id);
                false
            } else {
                true
            }
        });
        // fill fetch stream は subscription に direct に紐づくため、fetch 用の掃除
        // (`forget_fetch`) では除去されない。subscription の掃除でまとめて除去する。
        // 残骸が残るのはアプリが終端通知漏れ・ reset 漏れをした場合のみであり、
        // イベント発行なしの silent 除去でよい (state は Terminated 確定済み)。
        // fill stream は delivery timeout の時刻追跡 (`object_delivery_header_complete_ms` 等)
        // を使わないため、subgroup 側のような timing 掃除は不要である。
        self.data_streams
            .outgoing_fill
            .retain(|_, stream| stream.request_id != request_id);
        for id in removed_ids {
            self.timing
                .object_delivery_header_complete_ms
                .retain(|&(sid, _), _| sid != id);
            self.timing.subgroup_delivery_fin_ms.remove(&id);
        }
        // datagram の object header 提供完了追跡エントリも掃除する
        // (datagram 送信は subscription 経由のみで、fetch の request_id では
        // エントリは作られないため、request_id 単位の削除で過不足ない)
        self.timing
            .datagram_header_complete_ms
            .retain(|&(rid, _, _), _| rid != request_id);
        self.timing
            .datagram_pending_ms
            .retain(|&(rid, _, _)| rid != request_id);
    }

    pub(super) fn has_open_outgoing_data_streams_for_request(&self, request_id: u64) -> bool {
        // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "A sender MUST NOT send
        // PUBLISH_DONE until it has closed all streams it will ever open" の対象に
        // fill fetch stream (§3.4) も含まれるため `outgoing_fill` も見る。
        // `outgoing_fetch` は別 request 種別 (FETCH) のため対象外のまま据え置く。
        self.data_streams
            .outgoing
            .values()
            .any(|stream| stream.request_id == request_id)
            || self
                .data_streams
                .outgoing_fill
                .values()
                .any(|stream| stream.request_id == request_id)
    }

    /// 受信 data stream (subgroup / fill fetch) の open を会計する
    ///
    /// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) の Stream Count は fill fetch
    /// stream を含むため、fill も subgroup と同じ会計を通す。
    fn note_incoming_stream_opened(&mut self, request_id: u64) -> Result<(), SessionError> {
        let subscription = self.subscriptions.get_mut(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "incoming data stream points to missing subscription",
            )
        })?;
        let counts = &mut subscription.stream_counts;
        counts.incoming_subgroup_count =
            counts
                .incoming_subgroup_count
                .checked_add(1)
                .ok_or(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "incoming data stream count overflow",
                ))?;
        counts.open_incoming_subgroup_count = counts
            .open_incoming_subgroup_count
            .checked_add(1)
            .ok_or(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "open incoming data stream count overflow",
            ))?;
        let incoming_subgroup_count = counts.incoming_subgroup_count;
        if let Some(publish_done) = subscription.publish_done.as_mut()
            // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
            // sentinel (`PUBLISH_DONE_STREAM_COUNT_UNKNOWN`) を受信した場合、publisher は
            // exact 数を表明していないので overrun の比較対象が存在しない。フラグは false のまま据え置く。
            && publish_done.stream_count != PUBLISH_DONE_STREAM_COUNT_UNKNOWN
            && incoming_subgroup_count > publish_done.stream_count
        {
            publish_done.stream_count_overrun = true;
        }
        Ok(())
    }

    /// 受信 data stream (subgroup / fill fetch) の close を会計し、失敗時はセッションを閉じる
    fn close_incoming_stream_or_fail(&mut self, request_id: u64) -> Result<(), SessionError> {
        if let Err(err) = self.note_incoming_stream_closed(request_id) {
            self.fail(err.clone());
            return Err(err);
        }
        Ok(())
    }

    /// 受信 data stream (subgroup / fill fetch) の close を会計する
    fn note_incoming_stream_closed(&mut self, request_id: u64) -> Result<(), SessionError> {
        let subscription = self.subscriptions.get_mut(&request_id).ok_or_else(|| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "incoming data stream points to missing subscription",
            )
        })?;
        let counts = &mut subscription.stream_counts;
        counts.open_incoming_subgroup_count = counts
            .open_incoming_subgroup_count
            .checked_sub(1)
            .ok_or(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "open incoming data stream count underflow",
            ))?;
        Ok(())
    }

    /// 指定 request の subscription がキャンセル由来 `Terminated` かどうかを判定する
    ///
    /// キャンセル経路 (`stop_sending` / `handle_err_for_subscription` /
    /// `close_subscription_on_stream_end` / `terminate_malformed_track` /
    /// `handle_peer_subscribe_ok` の未知 Mandatory Track Property 検出) と、自側が
    /// PUBLISH_DONE を送ったことによる `Terminated` は `publish_done` を設定しないため、
    /// `Terminated` かつ `publish_done` が `None` であれば遅延応答を吸収できる終端と
    /// 判定できる。PUBLISH_DONE 受信による `Terminated` (`publish_done` が `Some`) は
    /// drain 期間中の遅延データを受理するため対象外
    /// (draft-ietf-moq-transport-23 §9.9)。
    pub(super) fn is_cancelled_terminated_subscription(&self, request_id: u64) -> bool {
        self.subscriptions
            .get(&request_id)
            .is_some_and(is_cancelled_terminated)
    }

    /// 自側が PUBLISH_DONE を送って Terminated にした subscription かを判定する
    ///
    /// publisher が PUBLISH_DONE を送った後に、subscriber が送った PUBLISH_OK や
    /// REQUEST_UPDATE が遅延して届くことは正当である。これらを状態違反にせず吸収する
    /// 判定に使う。受信した PUBLISH_DONE の drain 状態は含めない。
    pub(super) fn is_local_publish_done_terminated(&self, request_id: u64) -> bool {
        self.subscriptions
            .get(&request_id)
            .is_some_and(|subscription| {
                subscription.state == SubscriptionState::Terminated
                    && subscription.local_publish_done_sent
            })
    }

    /// 帰属実績 / override 所有者の request_id が現在も有効な購読先かを判定する
    ///
    /// subscription が存在し、キャンセル由来 `Terminated` でない場合のみ `Some` を返す
    /// (PUBLISH_DONE 受信後の drain 中 `Terminated` は有効な購読先として扱う)。
    /// `forget_subscription` 後は `None` になるため、死んだ request_id を帰属実績や
    /// delivery timeout override の所有者として参照し続けないための判定に使う。
    fn live_attribution(&self, request_id: Option<u64>) -> Option<u64> {
        live_attributed_request_id(&self.subscriptions, request_id)
    }

    /// peer の REQUEST_ERROR で終端した fetch の request ID を遅延 data stream 許容集合へ登録する
    ///
    /// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management): FETCH_ERROR 受信後に
    /// in-flight の FETCH data stream が届くのは正当な競合である。保持期間は
    /// `peer_alias_retention_ms`。
    pub(super) fn record_fetch_error_late_stream(&mut self, request_id: u64) {
        self.fetch_error_late_streams.insert(
            request_id,
            super::types::DeadlineTimer::new(
                self.timing.peer_alias_retention_ms,
                self.timing.last_tick_ms,
            ),
        );
    }

    /// 許容対象の fetch data stream を破棄対象として登録する
    ///
    /// request ID を `IncomingDataStream::Discarded` と
    /// `fetch_error_late_stream_ids` の両方に保持し、`forget_fetch` 後の終端吸収に使う。
    pub(super) fn register_fetch_error_late_stream(
        &mut self,
        stream_id: DataStreamId,
        request_id: u64,
    ) {
        self.register_discarded_stream(stream_id, Some(request_id));
        self.fetch_error_late_stream_ids
            .insert(stream_id, request_id);
    }

    /// 許容集合から request ID と data stream の対応を除去する
    pub(super) fn forget_fetch_error_late_stream(
        &mut self,
        request_id: u64,
        stream_id: Option<DataStreamId>,
    ) {
        self.fetch_error_late_streams.remove(&request_id);
        if let Some(stream_id) = stream_id {
            self.fetch_error_late_stream_ids.remove(&stream_id);
        }
    }

    /// 破棄対象 stream を `IncomingDataStream::Discarded` として登録する
    ///
    /// `request_id` はキャンセル由来候補の subscription が存在する場合に `Some`、
    /// `forget_subscription` 後 (候補が存在しない場合) は `None` になる。
    ///
    /// この variant は終端 (FIN / RESET_STREAM / STOP_SENDING / `report_mid_object_fin` /
    /// forget による除去) が来るまで `incoming` に残る。データが流れ続ける間は
    /// 吸収し続けるのが設計であり (draft §3.1.3)、期限管理の対象は終端済み id を移す
    /// 保持集合 (`data_streams.discarded`) のみ。peer が終端を送らず放置した場合は
    /// I/O 層が STOP_SENDING を送って閉じることで初めて保持集合 (期限管理) に入る。
    ///
    /// ローカル終端済みの fetch へ遅延して届いた FETCH 応答 data stream も本関数で登録する
    /// (peer が終端通知を送るまで `incoming` に残り、`forget_fetch` 等での除去時に
    /// [`retain_discarded_stream_id`](Self::retain_discarded_stream_id) で保持集合へ移る)。
    ///
    /// 既存 `Subgroup` variant からの置き換えでは
    /// [`cleanup_discarded_subgroup_stream`](Self::cleanup_discarded_subgroup_stream) で
    /// `open_incoming_subgroup_count` をデクリメントする。`Discarded` variant の終端
    /// (`retain_discarded_stream_id`) は `note_incoming_stream_closed` を呼ばないため、
    /// 置き換え時点で補正しないと計数が張り付いたまま残り、`cleanup_ready()` が
    /// `open_incoming_subgroup_count == 0` を要求するために `forget_subscription` が
    /// 永久に不可能になる (subscription リーク)。
    fn register_discarded_stream(&mut self, stream_id: DataStreamId, request_id: Option<u64>) {
        let existing_subgroup = self
            .data_streams
            .incoming
            .get(&stream_id)
            .and_then(IncomingDataStream::as_subgroup)
            .copied();
        self.data_streams
            .incoming
            .insert(stream_id, IncomingDataStream::Discarded { request_id });
        // DATA_STREAM_TIMEOUT の監視対象から外す
        self.timing.data_stream_last_activity_ms.remove(&stream_id);
        if let Some(existing_subgroup) = existing_subgroup {
            // Subgroup variant として登録されていれば subscription は必ず存在する不変条件
            // (forget_subscription は remove_incoming_data_streams_for_request で incoming
            // からも同時に除去するため)。それでも subscription が消えていた場合は
            // 計数対象がないので何もしない (Err の伝播は不要)。
            self.cleanup_discarded_subgroup_stream(&existing_subgroup);
        }
    }

    /// 受信 data stream が subgroup stream か (`AwaitingHeader` で stream type だけ受信した状態を含む)
    ///
    /// DATA_STREAM_TIMEOUT の期限到達で STOP_SENDING を送れる対象の判定に使う。
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の DATA_STREAM_TIMEOUT (0x12) は、
    /// open な subgroup stream で新しい object header を待って timeout した場合の措置として
    /// "it MAY send a STOP_SENDING on that stream or terminate the subscription" を挙げる。
    /// stream header の受信待ちも DATA_STREAM_TIMEOUT の対象であるため `AwaitingHeader` の
    /// Subgroup も含める。FETCH stream には §12.2 が代替措置を示していないため、呼び出し側は
    /// 現行どおりセッションを閉じる。破棄対象 (`IncomingDataStream::Discarded`) と保持集合へ
    /// 移した id は DATA_STREAM_TIMEOUT の監視対象から外れているため `expired` には現れない
    /// (呼び出し側は false を FETCH 相当として扱う)。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn is_subgroup_data_stream(&self, stream_id: DataStreamId) -> bool {
        matches!(
            self.data_streams.incoming.get(&stream_id),
            Some(IncomingDataStream::Subgroup(_))
                | Some(IncomingDataStream::AwaitingHeader {
                    kind: DataStreamType::Subgroup,
                })
        )
    }

    /// DATA_STREAM_TIMEOUT の期限到達で timeout した subgroup stream を会計から外す
    ///
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) の STOP_SENDING と同じ後始末を
    /// 行う。`peer_subgroups` に停止を記録し、購読の受信 stream 計数と per-subgroup delivery timeout
    /// override を戻し、stream を `data_streams.incoming` から除去して破棄対象の保持集合へ移す。
    /// 保持期間 (`peer_alias_retention_ms`) の間は、STOP_SENDING に応答する RESET_STREAM や
    /// in-flight の Object / FIN / 遅延 SUBGROUP_HEADER を no-op で吸収する。
    /// `data_streams.incoming` に残さないのは、STOP_SENDING の送出後にアプリが読み取りを打ち切ると
    /// 終端通知が Session に届かず、破棄対象の entry が回収されないためである
    /// (保持集合は `tick_discarded_data_stream_ids` が期限で掃除する)。この経路では Session が
    /// 当該 stream の終端通知を受けないため、保持期間が遅延到着を吸収する唯一の防波堤になる。
    /// SUBGROUP_HEADER 受信前 (`AwaitingHeader`) は購読が未確定なので tracker への記録と
    /// 計数の補正は行わない。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn discard_timed_out_subgroup_stream(&mut self, stream_id: DataStreamId) {
        let subgroup = self
            .data_streams
            .incoming
            .get(&stream_id)
            .and_then(IncomingDataStream::as_subgroup)
            .copied();
        if let Some(subgroup) = &subgroup {
            if let Some(subgroup_id) = subgroup.subgroup_id {
                self.peer_subgroups.mark_stop_sending(
                    subgroup.track_alias,
                    subgroup.group_id,
                    subgroup_id,
                );
            }
            // 受信 stream の会計 (open_incoming_subgroup_count) と per-subgroup delivery timeout
            // override を戻す
            self.cleanup_discarded_subgroup_stream(subgroup);
        }
        self.data_streams.incoming.remove(&stream_id);
        self.retain_discarded_stream_id(stream_id);
    }

    /// REQUEST_ERROR で拒否した subscription に属する open 受信 data stream を破棄する
    ///
    /// draft-ietf-moq-transport-23 §9.8 (PUBLISH): "A subscriber receiving a PUBLISH for a
    /// Track it does not wish to receive SHOULD send PUBLISH_ERROR with error code UNINTERESTED,
    /// and abandon reading any publisher initiated streams associated with that subscription
    /// using a STOP_SENDING frame." 拒否した subscription に現在帰属している受信 subgroup stream を
    /// 会計から外して破棄対象の保持集合へ移し、I/O 層へ STOP_SENDING 指示を発行する。
    /// 共有 Track Alias で別の生きた subscription に帰属する stream は破棄しない
    /// (`discard_cancelled_subgroup_stream` の判定に従う)。既に `Discarded` の stream と
    /// 終端通知済みの stream は `incoming` に無いため対象外である。
    pub(super) fn discard_rejected_subscription_incoming_streams(&mut self, request_id: u64) {
        let stream_ids: Vec<DataStreamId> = self
            .data_streams
            .incoming
            .iter()
            .filter_map(|(&stream_id, stream)| {
                matches!(
                    stream,
                    IncomingDataStream::Subgroup(subgroup) if subgroup.request_id == request_id
                )
                .then_some(stream_id)
            })
            .collect();
        for stream_id in stream_ids {
            let Some(subgroup) = self
                .data_streams
                .incoming
                .get(&stream_id)
                .and_then(IncomingDataStream::as_subgroup)
                .copied()
            else {
                continue;
            };
            if !self.discard_cancelled_subgroup_stream(&subgroup) {
                // 共有 Track Alias の生きた帰属先がある stream は生きたまま残す
                continue;
            }
            if let Some(subgroup_id) = subgroup.subgroup_id {
                self.peer_subgroups.mark_stop_sending(
                    subgroup.track_alias,
                    subgroup.group_id,
                    subgroup_id,
                );
            }
            self.data_streams.incoming.remove(&stream_id);
            // 以後の FIN / RESET_STREAM / 遅延 header は破棄対象として no-op で吸収する
            self.retain_discarded_stream_id(stream_id);
            self.events.push_back(SessionEvent::StopSendingDataStream {
                stream_id,
                error_code: STREAM_CANCELLED,
            });
        }
    }

    /// 破棄対象の subgroup stream が破棄分岐に入るかどうかを判定し、入る場合は後始末する
    ///
    /// 破棄分岐へ入る条件は「キャンセル由来 `Terminated` に属し、現在も生きた Object の
    /// 帰属先が無い」ことである。帰属実績の参照先が生きている stream は帰属先 subscription
    /// にとって生きた stream であり、所有者のキャンセルだけを理由に破棄しない
    /// (draft §3.1 (Subscriptions) のフィルタ再適用で Object を受理した実績が根拠)。
    /// 帰属先が forget 済みの場合も死んだ id を根拠に session を閉じず、破棄対象として吸収する。
    ///
    /// 破棄対象なら `true` を返し、
    /// [`cleanup_discarded_subgroup_stream`](Self::cleanup_discarded_subgroup_stream) で
    /// 会計と per-subgroup delivery timeout override を戻す。wire 構造の終端
    /// (`peer_subgroups` への FIN / RESET / STOP_SENDING の記録) は終端の種類で異なるため
    /// 呼び出し側の責務である。
    fn discard_cancelled_subgroup_stream(&mut self, stream: &IncomingSubgroupStream) -> bool {
        if !self.is_cancelled_terminated_subscription(stream.request_id)
            || self
                .live_attribution(stream.last_attributed_request_id)
                .is_some()
        {
            return false;
        }
        self.cleanup_discarded_subgroup_stream(stream);
        true
    }

    /// 破棄する subgroup stream の後始末を行う
    ///
    /// 受信 stream の会計を戻し (この経路は `register_discarded_stream` を通らないため、
    /// 計数リークで `cleanup_ready` が永久に false になるのを防ぐ)、per-subgroup delivery
    /// timeout override を stream 所有者と登録先 (先頭 Object の帰属先) の両方から削除する。
    ///
    /// 破棄分岐へ入る条件の判定は
    /// [`discard_cancelled_subgroup_stream`](Self::discard_cancelled_subgroup_stream) に置く。
    /// 条件判定なしで呼ぶのは、既存 `Subgroup` variant を無条件に破棄する
    /// [`register_discarded_stream`](Self::register_discarded_stream) と、
    /// DATA_STREAM_TIMEOUT の期限到達で timeout した stream を破棄する
    /// [`discard_timed_out_subgroup_stream`](Self::discard_timed_out_subgroup_stream) である。
    fn cleanup_discarded_subgroup_stream(&mut self, stream: &IncomingSubgroupStream) {
        let _ = self.note_incoming_stream_closed(stream.request_id);
        if let Some(subgroup_id) = stream.subgroup_id {
            self.remove_subgroup_delivery_timeout_override(
                stream.request_id,
                stream.timeout_override_request_id,
                stream.group_id,
                subgroup_id,
            );
        }
    }

    /// publisher 側 subscription の per-subgroup delivery timeout オーバーライドを削除する
    ///
    /// 送信側の override は (group_id, subgroup_id) 単位で subscription に保持する。
    /// FIN タイマーを開始しない終端と RESET 終端で削除する。
    pub(super) fn remove_subgroup_override(
        &mut self,
        request_id: u64,
        group_id: u64,
        subgroup_id: Option<u64>,
    ) {
        let Some(subgroup_id) = subgroup_id else {
            return;
        };
        if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            subscription
                .delivery_timeouts
                .subgroup_overrides
                .remove(&(group_id, subgroup_id));
        }
    }

    /// per-subgroup delivery timeout オーバーライドを stream 所有者と登録先の両方から削除する
    ///
    /// 共有 Track Alias では先頭 Object の帰属先 (`timeout_override_request_id`) が
    /// stream 所有者 (`request_id`) と異なりうる。どちらか一方だけを削除するとエントリが
    /// 残留し、`subgroup_effective_delivery_timeout` が終端済み Subgroup の古い値を返す。
    fn remove_subgroup_delivery_timeout_override(
        &mut self,
        request_id: u64,
        timeout_override_request_id: Option<u64>,
        group_id: u64,
        subgroup_id: u64,
    ) {
        if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            subscription
                .delivery_timeouts
                .subgroup_overrides
                .remove(&(group_id, subgroup_id));
        }
        if let Some(override_request_id) = timeout_override_request_id
            && override_request_id != request_id
            && let Some(subscription) = self.subscriptions.get_mut(&override_request_id)
        {
            subscription
                .delivery_timeouts
                .subgroup_overrides
                .remove(&(group_id, subgroup_id));
        }
    }

    /// stream id を破棄対象の保持集合へ登録する
    ///
    /// 保持期間は登録時点から `peer_alias_retention_ms` (alias tombstone と同じ長さ)。
    /// 既に登録済みの id は期限を更新しない。
    fn retain_discarded_stream_id(&mut self, stream_id: DataStreamId) {
        self.data_streams
            .discarded
            .entry(stream_id)
            .or_insert_with(|| {
                super::types::DeadlineTimer::new(
                    self.timing.peer_alias_retention_ms,
                    self.timing.last_tick_ms,
                )
            });
        // DATA_STREAM_TIMEOUT の監視対象から外す (更新を止めた stream を監視対象に
        // 残すと、データが流れ続けていてもセッションが fail する)
        self.timing.data_stream_last_activity_ms.remove(&stream_id);
    }

    /// FIN で閉じた stream id を保持集合へ登録する
    ///
    /// 保持期間は登録時点から `peer_alias_retention_ms` (破棄対象 stream と同じ長さ)。
    /// 既に登録済みの id は期限を更新しない。
    /// `discarded` と異なり受信そのものは吸収しない (終端通知の重複のみを吸収する)。
    fn retain_fin_closed_stream_id(&mut self, stream_id: DataStreamId) {
        self.data_streams
            .fin_closed
            .entry(stream_id)
            .or_insert_with(|| {
                super::types::DeadlineTimer::new(
                    self.timing.peer_alias_retention_ms,
                    self.timing.last_tick_ms,
                )
            });
    }

    /// 終端済みの破棄対象 stream id の保持期間を進め、期限切れを掃除する
    ///
    /// 対象は保持集合 (`data_streams.discarded`) に移された終端済み id のみで、
    /// `incoming` に残る `Discarded` variant (未終端) は対象外
    /// ([`register_discarded_stream`](Self::register_discarded_stream) の doc 参照)。
    /// alias tombstone (`tick_peer_alias_tombstones`) には連動させない
    /// (共有 alias で `Established` subscription が残っている間は tombstone が
    /// 登録されず、連動すると掃除が発火しない)。
    pub(super) fn tick_discarded_data_stream_ids(&mut self, now_ms: u64) {
        for timer in self.data_streams.discarded.values_mut() {
            timer.tick(now_ms);
        }
        self.data_streams
            .discarded
            .retain(|_, timer| !timer.expired);
        // FIN で閉じた stream id の保持期間も同じ tick で進める
        for timer in self.data_streams.fin_closed.values_mut() {
            timer.tick(now_ms);
        }
        self.data_streams
            .fin_closed
            .retain(|_, timer| !timer.expired);
        // peer の REQUEST_ERROR で終端した fetch の遅延 data stream 許容集合も同じ tick で掃除する
        for timer in self.fetch_error_late_streams.values_mut() {
            timer.tick(now_ms);
        }
        self.fetch_error_late_streams
            .retain(|_, timer| !timer.expired);
        let live_request_ids: Vec<u64> = self.fetch_error_late_streams.keys().copied().collect();
        self.fetch_error_late_stream_ids
            .retain(|_, request_id| live_request_ids.contains(request_id));
    }

    /// peer publisher の Track Alias から候補 subscription をすべて解決する
    ///
    /// draft-ietf-moq-transport-23 §3.1 (Subscriptions): "Because subscriptions can share a
    /// Track Alias, the subscriber re-applies each subscription's filter to determine which
    /// subscription a received Object belongs to."
    ///
    /// 同一 Track への複数 subscription が alias を共有しうるため候補は複数になる。
    /// 呼び出し側は [`evaluate_candidates`](Self::evaluate_candidates) で候補を絞り込み、
    /// 最初に通過した subscription に紐づける。キャンセル由来 `Terminated` の候補は
    /// 受理対象から除外され、合格した候補がキャンセル由来のみの場合は `Discarded` になる
    /// (draft §3.1.3)。
    /// 返り値が空なら未知 alias である。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    fn resolve_peer_track_alias(&self, track_alias: u64) -> Result<Vec<u64>, SessionError> {
        let Some(ids) = self.aliases.peer_publisher_aliases.get(&track_alias) else {
            return Ok(Vec::new());
        };
        for request_id in ids {
            let Some(subscription) = self.subscriptions.get(request_id) else {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "peer track alias points to missing subscription",
                ));
            };
            if subscription.my_role != TrackRole::Subscriber {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "peer track alias points to non-subscriber subscription",
                ));
            }
        }
        Ok(ids.clone())
    }

    /// 候補 subscription を順に評価し、最初に通過した subscription を選ぶ
    ///
    /// draft-ietf-moq-transport-23 §3.1 (Subscriptions): "the subscriber re-applies each
    /// subscription's filter to determine which subscription a received Object belongs to."
    ///
    /// 候補順にフィルタを評価し、最初に通過した (キャンセル由来 `Terminated` でない)
    /// subscription を採用する。キャンセル由来 `Terminated` の候補は受理対象から除外しつつ
    /// フィルタ評価だけは実行し、合格した候補がキャンセル由来のみの場合は
    /// [`CandidateEvaluation::cancelled_request_id`] で判別できるようにする
    /// (draft §3.1.3 の「不要 Object として破棄」)。
    ///
    /// header / object / datagram の差は `build_input` が組み立てる
    /// [`CandidateFilterInput`] だけに閉じ込める。候補ごとに解決が必要な値
    /// (Publisher Priority など) も `build_input` が担う。
    fn evaluate_candidates<'a, F>(
        &self,
        candidates: &[u64],
        mut build_input: F,
    ) -> CandidateEvaluation
    where
        F: FnMut(&Subscription) -> CandidateFilterInput<'a>,
    {
        let mut evaluation = CandidateEvaluation::default();
        for &candidate_id in candidates {
            let Some(subscription) = self.subscriptions.get(&candidate_id) else {
                continue;
            };
            if !build_input(subscription).passes(subscription) {
                continue;
            }
            if is_cancelled_terminated(subscription) {
                // 複数合格時は最初に合格した候補を保持する (上書きしない。後続の Established
                // 候補の評価を失わないため break もしない)
                if evaluation.cancelled_request_id.is_none() {
                    evaluation.cancelled_request_id = Some(candidate_id);
                }
            } else {
                evaluation.matched_request_id = Some(candidate_id);
                break;
            }
        }
        evaluation
    }

    fn has_other_fetch_stream(&self, stream_id: DataStreamId, request_id: u64) -> bool {
        self.data_streams
            .incoming
            .iter()
            .any(|(existing_id, stream)| {
                *existing_id != stream_id
                    && match stream {
                        IncomingDataStream::Fetch(stream) => stream.request_id == request_id,
                        // peer の REQUEST_ERROR で終端した fetch の遅延 stream は
                        // Discarded として保持する。同じ request ID の 2 本目を
                        // 単一 stream 制約 (§3.2.1 Fetch Object Delivery) で拒否するため
                        // 数える。
                        IncomingDataStream::Discarded {
                            request_id: Some(existing_request_id),
                        } => *existing_request_id == request_id,
                        _ => false,
                    }
            })
    }
}

/// Object Properties の生バイト列を decode する
///
/// 引数は Properties Length varint を含む Object Properties の生バイト列
/// (subgroup の `properties_bytes` / datagram の `properties_data`) である。
/// framing の検証は [`ObjectProperties::decode_exact`] に集約している。
fn decode_object_properties(
    properties_bytes: Option<&[u8]>,
) -> Result<Option<ObjectProperties>, MessageError> {
    properties_bytes
        .map(ObjectProperties::decode_exact)
        .transpose()
}

/// payload の比較キー (固定長 18 バイト) を作る
///
/// draft-ietf-moq-transport-23 §7.1 (Caching Relays) の "Payload" と、§12.1 (Malformed Tracks)
/// 条件 6 の "Payload" を重複 Object 間で比較するためのキーである (§11.1.1 (Object Status) は
/// status 付き Object が payload を持たないと定めるため、status の有無の差異も Payload の
/// 差異として扱う)。subgroup 経路は payload 長と status を、datagram 経路は status だけを
/// 符号化する。
///
/// 未提供の値は「値なし」として符号化する。値 `0` と未提供を区別するため、値ごとに
/// presence バイト (1 = あり / 0 = なし) を置く。18 バイト固定長なので比較はバイト列の
/// 等価比較で足り、`u64::MAX` のような番兵と実値が衝突しない。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
fn payload_key_of(status: Option<u64>, payload_length: Option<u64>) -> [u8; 18] {
    let mut key = [0u8; 18];
    if let Some(status) = status {
        key[0] = 1;
        key[1..9].copy_from_slice(&status.to_be_bytes());
    }
    if let Some(payload_length) = payload_length {
        key[9] = 1;
        key[10..18].copy_from_slice(&payload_length.to_be_bytes());
    }
    key
}

/// データプレーンの decode エラーをセッション終了コードへ写す
///
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の分類に従い、
/// [`MessageError::session_termination_code`] が返す最も具体的なコードを使う。
/// データプレーン固有の差分は次の 2 点である。
///
/// - `UnexpectedEof` は制御メッセージの途中終端ではなく、データストリーム /
///   データグラムが Object のシリアライズ途中で終わったことを表すため
///   MALFORMED_OBJECT (0x201) に写す (§11.3 (Subgroup Streams) の FIN 途中断は
///   [`Session::report_mid_object_fin`] が TRUNCATED_OBJECT を返す)
/// - `MalformedTrack` は draft §12.1 (Malformed Tracks) の検出でありセッションを
///   閉じないため、購読 cancel の理由を添えて `PROTOCOL_VIOLATION` に写す
///
/// セッション終了コードを持たない variant (MSF カタログ等) は、データプレーンでは
/// 発生しない想定の防御として `PROTOCOL_VIOLATION` にフォールバックする。
fn session_error_from_data_message(err: crate::error::MessageError) -> SessionError {
    match err.data_plane_session_termination_code() {
        Some(code) => SessionError::new(code, err.reason()),
        // draft §12.1 (Malformed Tracks) は購読 cancel でありセッションを閉じない。
        // 呼び出し側は戻り値の reason を cancel 理由として使う。
        None => SessionError::new(SESSION_PROTOCOL_VIOLATION, err.reason()),
    }
}
