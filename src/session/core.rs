//! MOQT セッション本体 (draft-ietf-moq-transport-23)
//!
//! `Session` 構造体と、1 本の `MOQT Transport Session` に閉じた endpoint-local な
//! 状態機械の基盤となる以下の責務を持つ:
//! - ライフサイクル (作成 / `poll_event` / `close` / `fail`)
//! - SETUP ハンドシェイク (draft §9.1 (SETUP))
//! - 制御ストリーム受信 dispatcher (`recv_control` / `recv_request` / `recv_stream_message`)
//! - peer 起点のセッション終了通知 (`recv_session_closed`)
//! - Request ID API (`next_local_request_id`)
//! - REQUEST_OK / REQUEST_ERROR の送受信 (共通 dispatcher)
//!
//! data stream / datagram の送受信 state (`send_subgroup_header` / `send_subgroup_object` /
//! `send_data_stream_closed` / `recv_data_stream_stop_sending` / `recv_data_stream_type` /
//! `recv_subgroup_header` / `recv_subgroup_object` / `recv_fetch_header` /
//! `recv_object_datagram`) は `data.rs` に分離している。
//! 各メッセージ種別 (SUBSCRIBE / PUBLISH / FETCH / TRACK_STATUS / NAMESPACE 系 / GOAWAY) の
//! 送受信処理は兄弟モジュール (`subscription.rs` / `fetch.rs` / `track_status.rs` /
//! `namespace.rs` / `goaway.rs`) に分離している。relay 全体の routing / fan-out / cache / policy はこの型の責務ではない。

use alloc::borrow::Cow;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use hashbrown::{HashMap, HashSet};

use crate::error::{
    MessageError, PUBLISH_DONE_UPDATE_FAILED, REQUEST_INTERNAL_ERROR, REQUEST_MALFORMED_AUTH_TOKEN,
    REQUEST_REDIRECT, SESSION_AUTH_TOKEN_CACHE_OVERFLOW, SESSION_CLOSED_CONTROL_STREAM,
    SESSION_FIELD_LENGTH_EXCEEDED, SESSION_INTERNAL_ERROR, SESSION_INVALID_AUTHORITY,
    SESSION_INVALID_FIELD, SESSION_INVALID_PARAMETER, SESSION_INVALID_PATH,
    SESSION_INVALID_STREAM_HEADER, SESSION_MALFORMED_AUTHORITY, SESSION_MALFORMED_MESSAGE,
    SESSION_MALFORMED_PATH, SESSION_PROTOCOL_VIOLATION, SESSION_ROLE_VIOLATION,
    SESSION_UNEXPECTED_MESSAGE, SESSION_UNKNOWN_AUTH_TOKEN_ALIAS, is_local_error_code,
};
use crate::message::{
    ControlMessage, ErrorDetails, FETCH_OK_ALLOWED_PARAMS, PublishDone,
    REQUEST_UPDATE_OK_ALLOWED_PARAMS, ReasonPhrase, RequestError, RequestOk, Setup,
    TRACK_STATUS_OK_ALLOWED_PARAMS, common::Location, common::TrackNamespace,
};
use crate::message_parameter::{
    AuthorizationToken, MessageParameters, validate_auth_token_uniqueness,
};
use crate::object_properties::ObjectFieldTracker;
use crate::parameter::{
    DEFAULT_MAX_CONTROL_MESSAGE_SIZE, MIN_MAX_CONTROL_MESSAGE_SIZE,
    SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE, SetupOptionValue, SetupOptions,
};
use crate::setup_uri::SetupUriValidationError;
use crate::subgroup_tracker::SubgroupTracker;
use crate::track_properties::TrackProperties;

use crate::stream::SETUP_STREAM_TYPE;

use super::auth_token_cache::AuthTokenCache;
use super::data::{IncomingDataStream, OutgoingDataStream, TerminatedOutgoingSubgroup};
use super::request_id::{BoundedRequestIdSet, RequestIdGenerator, RequestIdTracker};
use super::subscription::dispatch::SubscriptionOkResponse;
use super::types::{
    DataStreamId, DeadlineTimer, Fetch, NamespaceRequestState, NamespaceSubscription,
    PeerControlMessageSizeLimit, PeerGoawayInfo, PublishNamespaceRequest, RecvRequestError,
    RequestKind, RequestStreamEnd, ResetTracking, Role, SendRequestError, SessionError,
    SessionEvent, SessionState, Subscription, SubscriptionInitiator, SubscriptionState,
    TerminationReason, TrackRole, TrackStatusEntry, TrackSubscription, Transport,
};

/// STOP_SENDING を受けた outgoing Subgroup の識別子 (`(track_alias, group_id, subgroup_id)`)
///
/// `subgroup_id` の `None` は FirstObjectId モードの未解決 subgroup_id を表す。
type StoppedOutgoingSubgroupKey = (u64, u64, Option<u64>);

/// request_id ごとの「STOP_SENDING を受けた outgoing Subgroup」の対応表
///
/// 内側の `HashMap` の値は STOP_SENDING と一緒に受信したエラーコードである。`None` は
/// 「アプリケーションエラーコード無し」を表す (意味は [`RequestStreamEnd::Reset`] の
/// `error_code` と同じ。draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams))。
type StoppedOutgoingSubgroups = HashMap<u64, HashMap<StoppedOutgoingSubgroupKey, Option<u64>>>;

/// 1 本の `MOQT Transport Session` に閉じた sans-I/O 状態機械
///
/// この型が保持するのは、この endpoint から見た peer との protocol state のみ。
/// relay 全体のオーケストレーションは呼び出し側が扱う。
#[derive(Debug)]
pub(super) struct SetupState {
    pub(super) local: Option<Setup>,
    pub(super) peer: Option<Setup>,
}

#[derive(Debug)]
pub(super) struct AuthState {
    pub(super) peer_token_cache: AuthTokenCache,
}

#[derive(Debug)]
pub(super) struct RequestIdState {
    pub(super) local_generator: RequestIdGenerator,
    pub(super) peer_tracker: RequestIdTracker,
}

/// Track Alias と subscription の対応索引
///
/// draft-ietf-moq-transport-23 §3.1 (Subscriptions): "An endpoint MAY have multiple concurrent
/// subscriptions to the same Track, each identified by a unique Request ID. A publisher MAY
/// assign the same or different Track Aliases to these subscriptions."
///
/// 同一 Track への複数 subscription が同じ alias を共有できるため、alias → request_ids は
/// 1:N である。`Vec` の順序は登録順 (= Established 順) で、HashMap のイテレーション順に
/// 依存しない決定的な選択ができるようにしている。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
#[derive(Debug)]
pub(super) struct AliasState {
    pub(super) my_publisher_aliases: HashMap<u64, Vec<u64>>,
    pub(super) peer_publisher_aliases: HashMap<u64, Vec<u64>>,
    pub(super) subscriptions_by_track: HashMap<(TrackNamespace, Vec<u8>, TrackRole), Vec<u64>>,
    /// キャンセル済み peer publisher alias の discard 用 tombstone
    ///
    /// draft-ietf-moq-transport-23 §3.1.3 (Track Alias): "Objects can arrive after a
    /// subscription has been cancelled. Subscribers SHOULD retain sufficient state to quickly
    /// discard these unwanted Objects, rather than treating them as belonging to an unknown
    /// Track Alias."
    ///
    /// alias に紐づく subscription が 1 つも残らなくなった時点で登録し、
    /// `peer_alias_retention_ms` の期間だけ保持する。期間中に届いた Object は
    /// [`crate::session::types::TrackDataAcceptance::Discarded`] として報告し、未知 alias と区別する。
    pub(super) peer_alias_tombstones: HashMap<u64, DeadlineTimer>,
}

/// キャンセル済み peer publisher alias の tombstone 保持期間のデフォルト値 (ms)
///
/// draft-ietf-moq-transport-23 §3.1.3 (Track Alias) は "retain sufficient state" と SHOULD で
/// 述べるのみで具体的な期間を規定していない。遅延 Object を捨てられる程度に短く、かつ
/// 通常の再確立を妨げない値として 5000ms を採用する。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub const DEFAULT_PEER_ALIAS_RETENTION_MS: u64 = 5000;

/// datagram の object header 提供完了追跡エントリの上限 (subscription 単位の件数)
///
/// `TimingState::datagram_header_complete_ms` は再送の経過時間リセット防止のため
/// subscription の forget まで保持する。長期ライブ配信で無制限に増加するため、
/// 1 subscription あたりの件数に上限を設け、超過時は最も古い Group から丸ごと破棄する。
/// 上限超過時に破棄された範囲の再送は新規扱いで再計時される (保持期間外の再送とみなす)。
/// 30fps 換算で約 1 時間分に相当する 10 万件を採用する。
pub const MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION: usize = 100_000;

/// alias が「異なる Track」に既に使われているかを判定する
///
/// draft-ietf-moq-transport-23 §3.1.3 (Track Alias):
///
/// > The same Track Alias MUST NOT be used by a publisher to refer to two different Tracks
/// > simultaneously in the same session. If a subscriber receives a PUBLISH or SUBSCRIBE_OK
/// > that uses the same Track Alias as a different Track with an Established subscription,
/// > it MUST close the session with error DUPLICATE_TRACK_ALIAS.
///
/// 判定は Full Track Name (Track Namespace + Track Name) で行う。同一 Track なら §3.1 が
/// alias 共有を明示的に許可しているので衝突ではない。
///
/// `established_only` で 2 つの規範を撃ち分ける。
/// - 受信側 (`true`): 上記 2 文目どおり **Established** な subscription のみを対象とする。
///   Pending 状態の subscription との衝突は MUST の条件に入らない
/// - 送信側 (`false`): 1 文目の "simultaneously" に対応し、Terminated 以外を対象とする。
///   自側が違反メッセージを送出しないよう保守的に判定する
///
/// `exclude_request_id` は自分自身 (再確立や同一 request への再設定) を除外するために使う。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub(super) fn alias_used_by_different_track(
    holders: &HashMap<u64, Vec<u64>>,
    subscriptions: &HashMap<u64, Subscription>,
    track_alias: u64,
    track_namespace: &TrackNamespace,
    track_name: &[u8],
    exclude_request_id: Option<u64>,
    established_only: bool,
) -> bool {
    let Some(ids) = holders.get(&track_alias) else {
        return false;
    };
    ids.iter().any(|id| {
        if Some(*id) == exclude_request_id {
            return false;
        }
        let Some(existing) = subscriptions.get(id) else {
            return false;
        };
        let state_matches = if established_only {
            existing.state == SubscriptionState::Established
        } else {
            existing.state != SubscriptionState::Terminated
        };
        state_matches
            && (existing.track_namespace != *track_namespace || existing.track_name != track_name)
    })
}

/// alias に紐づく request_id を追加する (重複追加はしない)
///
/// 呼び出し元が peer publisher 側の索引を扱う場合は、tombstone のクリアを忘れないよう
/// [`Session::register_peer_alias`](Session::register_peer_alias) を使うこと。
pub(super) fn insert_alias_holder(
    holders: &mut HashMap<u64, Vec<u64>>,
    track_alias: u64,
    request_id: u64,
) {
    let ids = holders.entry(track_alias).or_default();
    if !ids.contains(&request_id) {
        ids.push(request_id);
    }
}

/// alias から request_id を 1 つ外す
///
/// 残りが空になったら alias エントリ自体を削除し `true` を返す。共有 alias の
/// 他の subscription が残っている場合は `false` を返し、呼び出し側は
/// `remove_track_alias` などの alias 単位のクリーンアップを行ってはならない。
pub(super) fn remove_alias_holder(
    holders: &mut HashMap<u64, Vec<u64>>,
    track_alias: u64,
    request_id: u64,
) -> bool {
    let Some(ids) = holders.get_mut(&track_alias) else {
        return false;
    };
    ids.retain(|&id| id != request_id);
    if ids.is_empty() {
        holders.remove(&track_alias);
        return true;
    }
    false
}

/// Range Filter の有無と Range の総数を FILL_PARAMETERS の内側も含めて求める
///
/// 戻り値は `(Range Filter パラメータが 1 つでもあるか, Range の総数)` である。
///
/// draft-ietf-moq-transport-23 §9.1.6 (MAX FILTER RANGES) は "all Range filter Section 3.3.2
/// parameters for a given subscription or fetch" の Range 総数を上限の対象とする。
/// §9.19.15 (FILL PARAMETERS Parameter) は内側に Range Filter (0x25-0x28) を置けるとし、
/// その値を "a sequence of Parameters that apply to the fill fetch stream (see Section 3.4)"
/// と定めるため、内側の Range も同じ subscription / fetch の予算に含まれる。
///
/// §9.19.15 の "separate parameter scope" は内側のパラメータを外側メッセージに出現したものと
/// みなさないという §9.19 の重複判定のための規定であり、効力範囲は引用文自身が
/// "for the purposes of Section 9.19" に限定している。したがって §3.3.2 の予算には及ばない。
///
/// [`MessageParameters::has_range_filters`] と [`MessageParameters::count_range_filters`] は
/// 公開 API であり、`src/session/subscription/dispatch.rs` が subscription の `range_filters`
/// 再構築という別用途で外側だけを見るために使う。意味を変えないよう合算は本 helper に閉じる。
///
/// FILL_PARAMETERS を運べるのは SUBSCRIBE / SUBSCRIBE_TRACKS / PUBLISH / REQUEST_UPDATE で
/// あり (§9.19.15)、このうち本実装が受信側として予算を数えるのは SUBSCRIBE / PUBLISH /
/// subscription の REQUEST_UPDATE を処理する経路である。FETCH は内側を持ち得ないため
/// この合算は FETCH では外側の総数と一致する。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
pub(super) fn range_filter_usage(parameters: &MessageParameters) -> (bool, u64) {
    let fill = parameters.fill_parameters();
    (
        parameters.has_range_filters() || fill.is_some_and(|inner| inner.has_range_filters()),
        parameters.count_range_filters() + fill.map_or(0, MessageParameters::count_range_filters),
    )
}

#[derive(Debug)]
pub(super) struct DataStreamState {
    pub(super) incoming: HashMap<DataStreamId, IncomingDataStream>,
    pub(super) outgoing: HashMap<DataStreamId, OutgoingDataStream>,
    /// 終端済み subgroup stream の識別情報 (stream_id → 識別情報)
    ///
    /// STOP_SENDING の観測 (`Session::recv_data_stream_stop_sending`) は、I/O 層の契約上
    /// 終端通知 (`Session::send_data_stream_closed`) より後に届きうる
    /// (draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) の再オープン禁止を
    /// 記録する契機を失わないための保持である)。
    ///
    /// `outgoing` から除去した stream の `(request_id, track_alias, group_id, subgroup_id)` を
    /// 残し、後着の STOP_SENDING を `stopped_outgoing_subgroups` へ記録できるようにする。
    /// 保持期間は `stopped_outgoing_subgroups` と揃え、購読を再開する REQUEST_UPDATE
    /// (PAUSED 1→0) の受理と [`Session::forget_subscription`] で
    /// [`Session::discard_outgoing_subgroup_cancel_tracking`] が同時に破棄する。
    /// 自動 reset (`DataStreamState::auto_reset`) で終端した stream も同じ経路で保持する
    /// (後着の STOP_SENDING を `Ok(())` で吸収し、再オープン禁止を記録するため)。
    /// 購読がキャンセルも再開もされないまま長期間続くと、閉じた stream の数だけエントリが
    /// 増える。これは後着の STOP_SENDING を再オープン禁止へ写像するために必要な情報であり、
    /// 再オープン禁止エントリと同じ契機 (再開 / 破棄) まで保持する設計である。
    pub(super) terminated_outgoing_subgroups: HashMap<DataStreamId, TerminatedOutgoingSubgroup>,
    /// 自端点が送信中の FETCH data stream (draft §11.4.1 (Fetch Header))
    ///
    /// FETCH_HEADER は Request ID のみを持ち subgroup stream とフィールド構成が異なるため、
    /// `outgoing` とは別の索引で管理する。
    pub(super) outgoing_fetch: HashMap<DataStreamId, super::data::OutgoingFetchStream>,
    /// 自端点が送信中の fill fetch stream (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))
    ///
    /// FETCH_HEADER に subscription の Request ID を載せる点は FETCH 応答と共通のため
    /// [`super::data::OutgoingFetchStream`] を流用するが、紐づく `Fetch` 状態が存在せず
    /// subscription に direct に紐づく点が異なるため別の索引で管理する。
    /// 1 つの subscription に複数本が同時に開くことがある。
    pub(super) outgoing_fill: HashMap<DataStreamId, super::data::OutgoingFetchStream>,
    /// 破棄対象の受信 data stream id の保持集合。登録時点から `peer_alias_retention_ms`
    /// (既定値は [`DEFAULT_PEER_ALIAS_RETENTION_MS`]) と同じ期間だけ、破棄対象 stream の
    /// 受信・終端を no-op で吸収するために使う。対象はキャンセル由来 `Terminated`
    /// subscription に属する stream と、`forget_subscription` 後に届く新規 stream の
    /// 終端済み id、および DATA_STREAM_TIMEOUT の期限到達で破棄した subgroup stream
    /// (生きた `Established` の購読に属しうる) である ([`Session::register_discarded_stream`] /
    /// [`Session::retain_discarded_stream_id`] /
    /// [`Session::discard_timed_out_subgroup_stream`] 参照)。
    ///
    /// draft-ietf-moq-transport-23 §3.1.3 (Track Alias): "Objects can arrive after a
    /// subscription has been cancelled. Subscribers SHOULD retain sufficient state to
    /// quickly discard these unwanted Objects, rather than treating them as belonging
    /// to an unknown Track Alias."
    ///
    /// alias tombstone (`AliasState::peer_alias_tombstones`) には連動させない
    /// (共有 alias で `Established` subscription が残っている間は tombstone が
    /// 登録されず、連動すると掃除が発火しない)。
    pub(super) discarded: HashMap<DataStreamId, super::types::DeadlineTimer>,
    /// cancel 経路で Session が自動 reset した送信 data stream id
    ///
    /// draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management) の
    /// "It MUST reset any open streams associated with the SUBSCRIBE." と §3.2.4 (Fetch State
    /// Management) の "It MUST reset the bidi request stream and unidirectional data stream
    /// associated with the FETCH." により、STOP_SENDING を受けた購読と FETCH の open な送信
    /// stream は Session が reset する。reset した id を記録し、以後の
    /// `send_data_stream_closed` / `send_fetch_data_stream_closed` を `Ok(())` にする
    /// (自動 reset の事実をアプリが知らないまま呼びうる)。未知 id の通知は従来どおり
    /// `SESSION_PROTOCOL_VIOLATION` であり、区別するために集合を使う。
    /// 値は対象 stream が属する request id であり、`forget_subscription` / `forget_fetch`
    /// で破棄する。
    pub(super) auto_reset: HashMap<DataStreamId, u64>,
    /// FIN で閉じた受信 data stream id の保持集合
    ///
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): "A sender might send
    /// all objects in a Subgroup and the FIN on a QUIC stream, and then reset the stream.
    /// ... If the application receives all data on the stream and the FIN, it can ignore any
    /// subsequent reset."
    ///
    /// QUIC では FIN 送信後も RESET_STREAM を送れるため、FIN で閉じた id を登録時点から
    /// `peer_alias_retention_ms` の期間だけ保持し、同じ id の終端通知を no-op で吸収する。
    /// [`Self::discarded`] と分けているのは、破棄対象 stream の受信を広く吸収する
    /// `discarded` に対し、本集合は終端通知の重複吸収だけを目的とするためである
    /// (直列化途中の FIN を検出する `report_mid_object_fin` の判定を弱めない)。
    pub(super) fin_closed: HashMap<DataStreamId, super::types::DeadlineTimer>,
}

/// GOAWAY 処理の状態
///
/// 拒否済み request id の集合 (`rejected_request_ids`) は GOING_AWAY 拒否専用ではなく
/// REQUEST_ERROR 拒否全般の共通経路のため `Session` 直下に置く
/// (request stream 上の GOAWAY は `local_sent` を立てないため、この struct の状態だけでは
/// GOING_AWAY 拒否は発生しない)。
#[derive(Debug)]
pub(super) struct GoawayState {
    pub(super) local_sent: bool,
    /// 自側が request stream の GOAWAY を送った request id
    ///
    /// 送信済み判定 (再送の拒否) に加え、遅延して届く data stream を破棄対象として扱う
    /// 判定 (`Session::tolerates_late_data_stream`) にも使う。後者の用途では peer の close
    /// 通知後も必要になるため、request の破棄時にあわせて除去しない (セッション寿命まで
    /// 保持するが、`MAX_TRACKED_REQUEST_IDS` で件数を抑え、上限超過時は古い id から捨てる)。
    ///
    /// 遅延 data stream の許容は「GOAWAY を送った request」全体に及び、GOAWAY の deadline
    /// 満了以外の理由で `Terminated` になった request も含む。どの理由であっても、reset を
    /// 観測する前に peer が開いた stream は正当に届くため、個別に区別しない
    /// (`RequestKind` ごとの終端理由は `TerminationReason` としてアプリへ通知される)。
    pub(super) request_stream_sent: BoundedRequestIdSet,
    /// 自側が request stream 上の GOAWAY を受信した request id
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "The endpoint MUST close the session with
    /// UNEXPECTED_MESSAGE (Section 12.2) if it receives more than one GOAWAY on the control
    /// stream or on a single request stream." の重複判定に使う。request の sender / receiver を
    /// 判定できなかった場合も、受理した GOAWAY の記録として残す (2 回目は重複として閉じる)。
    /// セッション寿命まで保持するが、`MAX_TRACKED_REQUEST_IDS` で件数を抑え、上限超過時は
    /// 古い id から捨てる。
    pub(super) request_stream_received: BoundedRequestIdSet,
    pub(super) peer: Option<PeerGoawayInfo>,
    pub(super) local_deadline_ms: Option<u64>,
    pub(super) local_pending_timeout_ms: Option<u64>,
    /// 自側 GOAWAY の drain 完了イベントを発行済みか
    ///
    /// drain 完了は tick のたびに成立しうるため、同じイベントを繰り返し発行しないよう
    /// 記録する。GOAWAY は 1 セッションに 1 回しか送れないので、セッション中に 1 回だけ立つ。
    pub(super) local_drain_ready_emitted: bool,
    /// request_id ごとの request stream GOAWAY の reset deadline
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): request stream 上の GOAWAY は timeout 経過後に
    /// 送信側が `GOING_AWAY` で stream を reset する SHOULD。control stream の単一スロット
    /// (`local_deadline_ms`) とは独立に request ごとに保持し、期限到達で 1 回だけ reset イベントを
    /// 発行してエントリを削除する。timeout == 0 の GOAWAY は登録しない。
    /// 期限到達時は reset に加えて、まだ終端していない request を `Terminated` にして
    /// [`SessionEvent::RequestTerminated`] (`TerminationReason::GoawayTimeout`) を 1 回発行し、
    /// 保留中の PUBLISH_DONE を破棄する ([`Session::terminate_request_on_goaway_timeout`])。
    /// 既に終端済みの request では reset イベントのみを発行する。
    /// tick 未経験で送信した場合は `DeadlineTimer::new(timeout, None)` として登録し、最初の
    /// `tick` で `since_ms` / `deadline_ms` を確定する。
    pub(super) request_stream_deadlines: HashMap<u64, super::types::DeadlineTimer>,
}

/// SUBGROUP_DELIVERY_TIMEOUT の FIN タイマー保持値
///
/// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): FIN 時点の
/// 購読者値と Track Property だけでは足りず、per-subgroup の Object Property override を
/// tick 時に再計算する必要がある。stream は FIN で `data_streams.outgoing` から除去される
/// ため、override のキーになる (group_id, subgroup_id) をタイマー側で保持する。
#[derive(Debug, Clone, Copy)]
pub(super) struct SubgroupFinTimer {
    /// FIN 検出時刻 (ms)。`None` は tick 未到達で未確定であることを示す
    pub(super) fin_ms: Option<u64>,
    /// 対象 stream が属する subscription の request id
    pub(super) request_id: u64,
    /// 対象 subgroup の Group ID
    pub(super) group_id: u64,
    /// 対象 subgroup の Subgroup ID
    pub(super) subgroup_id: u64,
}

#[derive(Debug)]
pub(super) struct TimingState {
    pub(super) last_tick_ms: Option<u64>,
    pub(super) control_message_timeout_ms: Option<u64>,
    pub(super) control_message_deadlines: HashMap<u64, super::types::DeadlineTimer>,
    pub(super) data_stream_timeout_ms: Option<u64>,
    pub(super) data_stream_last_activity_ms: HashMap<DataStreamId, u64>,
    /// OBJECT_DELIVERY_TIMEOUT 追跡: (stream_id, object_id) → object header 提供完了時刻 (ms)
    /// None は tick 未到達で未確定であることを示す。最初の tick で現在時刻に確定する。
    /// draft-ietf-moq-transport-23 §5.2: "MUST retain the time at which the last header byte
    /// of every object has been either received from the upstream subscription, or provided
    /// by the original publisher application."
    /// Sans I/O 制約下では `send_subgroup_object` 呼び出し tick を object header 提供完了の近似とする。
    pub(super) object_delivery_header_complete_ms: HashMap<(DataStreamId, u64), Option<u64>>,
    /// SUBGROUP_DELIVERY_TIMEOUT 追跡: stream_id → [`SubgroupFinTimer`]
    ///
    /// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): FIN 時点で
    /// 知りうる値だけを保持し、tick 時に購読者値と override を再計算する。stream は FIN で
    /// `data_streams.outgoing` から除去されるため、(group_id, subgroup_id) も保持しないと
    /// Object Property override を引けない。
    pub(super) subgroup_delivery_fin_ms: HashMap<DataStreamId, SubgroupFinTimer>,
    /// Datagram OBJECT_DELIVERY_TIMEOUT 追跡: (request_id, group_id, object_id) → object header 提供完了時刻 (ms)
    /// None は tick 未到達で未確定であることを示す。最初の tick で現在時刻に確定する。
    /// draft-ietf-moq-transport-23 §5.2: "For datagrams, the implementation MUST drop the datagrams
    /// if the time elapsed exceeds OBJECT_DELIVERY_TIMEOUT." 起点は object header の最終バイト。
    /// Sans I/O 制約下では `send_object_datagram` 呼び出し tick を object header 提供完了の近似とする。
    pub(super) datagram_header_complete_ms: HashMap<(u64, u64, u64), Option<u64>>,
    /// `datagram_header_complete_ms` のうち未確定 (None) エントリのキー集合
    ///
    /// tick 時の確定走査を全エントリ走査ではなく Pending のみに限定するための索引。
    /// `send_object_datagram` で tick 未到達 (None) として作られたキーを登録し、
    /// tick 時に確定 (Some) して集合から除去する。確定済みエントリの tick 走査コストは O(1) になる。
    pub(super) datagram_pending_ms: HashSet<(u64, u64, u64)>,
    /// キャンセル済み peer publisher alias の tombstone 保持期間 (ms)
    ///
    /// draft-ietf-moq-transport-23 §3.1.3 (Track Alias) の SHOULD は「十分な期間」としか
    /// 述べておらず具体値を規定していないため、実装のデフォルトを
    /// [`DEFAULT_PEER_ALIAS_RETENTION_MS`] とし、アプリケーションが変更できるようにする。
    pub(super) peer_alias_retention_ms: u64,
}

#[derive(Debug)]
/// 1 本の `MOQT Transport Session` に閉じた endpoint-local な状態機械
///
/// I/O を持たない Sans I/O 設計で、`new_client` / `new_server` で生成し、
/// `poll_event` で取り出した指示を I/O 層が実行する。relay 固有の
/// routing / fan-out / cache / policy は含まない。
pub struct Session {
    pub(super) role: Role,
    pub(super) transport: Transport,
    pub(super) state: SessionState,
    pub(super) setup: SetupState,
    pub(super) auth: AuthState,
    pub(super) request_ids: RequestIdState,
    pub(super) subscriptions: HashMap<u64, Subscription>,
    pub(super) aliases: AliasState,
    /// Track 単位で保持する自側 publish 済み最大 Location
    ///
    /// draft-ietf-moq-transport-23 §3.1.4 (Largest Object) / §9.19.17 (LARGEST OBJECT
    /// Parameter): LARGEST_OBJECT は Track 単位の値であり、publisher 役 subscription を
    /// forget した後も自側が publish した Track 最大として残る必要がある。subscriber 役で
    /// 受信した Object は含めない (relay の上流受信の集約は relay の責務)。セッション終了まで
    /// 保持し、エントリ数はセッション中に publish した Track 数に比例する。
    pub(super) published_track_largest: HashMap<(TrackNamespace, Vec<u8>), Location>,
    /// 自側が publisher として送った MSF_COMPRESSION Track Property (request_id -> value)
    ///
    /// draft-ietf-moq-msf-02 §12.1.1 (Compression Signaling): Track Property を設定した
    /// track では、Object ごとの Object Property を使ってはならない (§12.1 の MUST NOT)。
    /// 送信 Object の検証に使う。property の presence が必要なため、値 0 も記録する。
    pub(super) local_msf_compression: HashMap<u64, u64>,
    /// Fetch の管理 (Request ID 索引)
    pub(super) fetches: HashMap<u64, Fetch>,
    /// TRACK_STATUS の管理
    pub(super) track_status_requests: HashMap<u64, TrackStatusEntry>,
    /// PUBLISH_NAMESPACE の管理 (draft-ietf-moq-transport-23 §9.13)
    pub(super) publish_namespaces: HashMap<u64, PublishNamespaceRequest>,
    /// SUBSCRIBE_NAMESPACE の管理 (draft-ietf-moq-transport-23 §9.14)
    pub(super) namespace_subscriptions: HashMap<u64, NamespaceSubscription>,
    /// SUBSCRIBE_TRACKS の管理 (draft-ietf-moq-transport-23 §9.17)
    pub(super) track_subscriptions: HashMap<u64, TrackSubscription>,
    /// SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の未応答 REQUEST_UPDATE ごとの prefix 確定待ち
    ///
    /// draft-ietf-moq-transport-23 §9.5.2 (Updating Namespace Subscriptions): prefix 更新は
    /// REQUEST_UPDATE_OK を受け取るまで適用しない。各要素の `Option` が `None` の更新は
    /// prefix を変更しない REQUEST_UPDATE を表し、REQUEST_UPDATE_OK と送信順の対応を保つ。
    /// request が終端したときに破棄する。
    pub(super) pending_prefix_updates: HashMap<u64, VecDeque<Option<TrackNamespace>>>,
    /// SUBSCRIBE_TRACKS の prefix 更新で置換された旧 prefix の履歴
    ///
    /// draft-ietf-moq-transport-23 §9.5.2 は prefix 更新後も既存 subscription に影響しないと
    /// 定める。PUBLISH は REQUEST_UPDATE_OK と別の bidi stream で届くため、旧 prefix の
    /// PUBLISH を照合する目的だけで保持し、TrackSubscription の終端や forget で破棄する。
    pub(super) track_prefix_history: HashMap<u64, Vec<TrackNamespace>>,
    pub(super) data_streams: DataStreamState,
    /// peer の REQUEST_ERROR で終端した fetch の request ID を、遅延 data stream の許容対象として
    /// 保持する集合
    ///
    /// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management): "some Objects could be
    /// received even if the FETCH results in error." FETCH_ERROR (REQUEST_ERROR) の後に届く
    /// in-flight の FETCH_HEADER / Object は正当な競合であり、これを `PROTOCOL_VIOLATION` で
    /// 閉じないための受信側方針である。
    ///
    /// 各 entry は登録時点から `peer_alias_retention_ms` を保持期間とする
    /// [`super::types::DeadlineTimer`] であり、`tick_discarded_data_stream_ids` が掃除する。
    /// 対象 data stream の終端を観測した時点でも除去する
    /// (`remove_incoming_data_streams_for_request` が移した stream は
    /// `fetch_error_late_stream_ids` から逆引きする)。
    pub(super) fetch_error_late_streams: HashMap<u64, super::types::DeadlineTimer>,
    /// 遅延 data stream の許容対象の data stream id から request ID への対応表
    ///
    /// `recv_data_stream_closed` は stream id しか受け取らないため、終端観測時に
    /// `fetch_error_late_streams` の request ID を逆引きするために保持する。
    /// 保持期間は `peer_alias_retention_ms` (`tick_discarded_data_stream_ids` が掃除する)。
    pub(super) fetch_error_late_stream_ids: HashMap<DataStreamId, u64>,
    /// fill fetch stream の effective fill range の pending 状態
    ///
    /// `maybe_open_fill_stream` が `OpenFillFetchStream` を発行した時点で、
    /// subscription の Request ID ごとに計算済みの (start, end) を積む。
    /// `send_fill_fetch_header` が 1 件取り出して `OutgoingFetchStream::range` へ移す。
    /// 未消費の entry は subscription の破棄時に掃除する。1 subscription に複数 stream を
    /// 開く場合は計算順に消費する。
    pub(super) pending_fill_ranges:
        HashMap<u64, alloc::collections::VecDeque<super::types::PendingFillOpen>>,
    /// peer publisher の Track 単位の既出 Object 位置と不存在区間 (Full Track Name ごと)
    ///
    /// draft-ietf-moq-transport-23 §2.1.2 (Object States) / §3.2.2 (Gaps in a Fetch Stream) /
    /// §11.4.2 (End of Range) / §12.1 (Malformed Tracks) 条件 10 の判定を、subscription /
    /// FETCH / fill fetch stream をまたいで共有する。参照している request が残る間は保持し、
    /// 最後の参照が外れた時点で破棄する。受理済み受信 data stream は request の破棄時に
    /// 一緒に取り除かれるため、request 単位の参照で寿命を管理できる。
    /// 詳細は [`super::track_history`] を参照する。
    pub(super) peer_track_history:
        HashMap<super::track_history::TrackKey, super::track_history::PeerTrackHistory>,
    /// Track 履歴を参照している request id → Track キー
    pub(super) track_history_requests: HashMap<u64, super::track_history::TrackKey>,
    /// 受信した fill fetch stream の実効フィルタ (fill の Request ID → フィルタ)
    ///
    /// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter): FILL_PARAMETERS は
    /// 購読状態として保持されないため、fill fetch stream を受信する側が送信時の値を覚えて
    /// おく。暗黙 gap の判定に使う。
    pub(super) fill_contexts: HashMap<u64, super::track_history::FillContext>,
    /// FILL_PARAMETERS 付き要求の内側パラメータ (fill Request ID ごと)
    ///
    /// fill fetch stream の実効フィルタと fill range は、SUBSCRIBE_OK / REQUEST_UPDATE_OK の
    /// 最終 LARGEST_OBJECT が確定してから計算する。それまで内側パラメータを保持する。
    pub(super) pending_fill_parameters: HashMap<u64, MessageParameters>,
    /// subscriber が送信した fill 付き REQUEST_UPDATE の実効 Range Filters のスナップショット
    ///
    /// REQUEST_UPDATE_OK 受信時に fill 文脈を計算するとき、後続の REQUEST_UPDATE で
    /// 購読の Range Filters が変わっていても、その更新を送った時点の実効フィルタを使う。
    pub(super) pending_fill_range_filters:
        HashMap<u64, crate::session::types::SubscriptionRangeFilters>,
    /// SUBSCRIBE_OK / REQUEST_UPDATE_OK の送信後に開く fill fetch stream の保留情報
    ///
    /// OK の SendOnStream より後に OpenFillFetchStream を積むため、OK を送る関数の中で
    /// 計算した情報を一時的に保持する。
    pub(super) pending_fill_open: Option<super::types::PendingFillOpenRequest>,
    /// 応答終端の確定を待つ FETCH stream の gap 判定状態 (request ID → 状態)
    pub(super) pending_fetch_tails: HashMap<u64, super::track_history::PendingFetchTail>,
    /// peer publisher 由来 track ごとの重複 Object フィールド一貫性追跡 (request_id → tracker)
    /// (draft §12.1 条件 6/7, §7.1)
    pub(super) peer_object_fields: HashMap<u64, ObjectFieldTracker>,
    /// peer publisher 由来 subgroup stream のライフサイクル追跡
    pub(super) peer_subgroups: SubgroupTracker,
    /// 自端点 publisher 由来 subgroup stream のライフサイクル追跡
    pub(super) my_subgroups: SubgroupTracker,
    /// bidi request stream の種別逆引きマップ (request_id → [`RequestKind`])
    ///
    /// draft-ietf-moq-transport-23 §6.3 (Session initialization) が規定する request のうち
    /// 本ライブラリが扱う 4 種類について、`recv_request_stream_closed` など stream 単位の
    /// 通知を dispatch するために使う。entry は各 request の生成時 (自側 `send_*` /
    /// 相手発行 `handle_peer_*`) に insert され、`forget_*` 系、および Subscribe / Publish の
    /// bidi stream 終端 (`close_subscription_on_stream_end`) で remove される。
    pub(super) request_streams: HashMap<u64, RequestKind>,
    /// 終端を確定した bidi request stream の request id の集合
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) の cancel は
    /// 受信方向の RESET_STREAM と送信方向の STOP_SENDING が対で届くため、同じ request の
    /// 終端通知が 2 回 `recv_request_stream_closed` へ届きうる。1 回目の通知で request が
    /// 終端して `request_streams` から除去された後、2 回目を未知 id として
    /// `PROTOCOL_VIOLATION` にしないよう、終端済みの id を記録する。I/O 層が二重通知を
    /// 抑止する必要はない。
    ///
    /// `SubscribeTracksTerminated` の発行時点でも記録する。request stream の close を待たずに
    /// 終端を通知した後、アプリが `forget_track_subscription` を呼んだり、遅延した close が
    /// 届いたりしても no-op で吸収するためである。`request_streams` に entry が残っている間は
    /// 通常の close 処理が先に走る。
    ///
    /// 記録はセッション終了まで保持するため、id 数はセッション中に終端した request 数に
    /// 比例する。`forget_*` で state を破棄した後の遅延 close も吸収できる。件数は
    /// `MAX_TRACKED_REQUEST_IDS` で抑え、上限超過時は古い id から捨てる
    /// ([`BoundedRequestIdSet`] 参照)。
    pub(super) terminated_request_streams: BoundedRequestIdSet,
    /// REQUEST_ERROR で拒否した、peer のクローズ通知前に状態を破棄した、または drain 中の
    /// malformed 終端で request stream を残したまま終端した request id の集合 (`request_streams`
    /// 未登録のものと、drain 中の malformed 終端で登録したものを含む)
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection):
    /// "When an endpoint rejects a request without performing any application processing,
    /// it SHOULD send a REQUEST_ERROR and FIN the stream." 拒否された request は
    /// `request_streams` に登録されないため、peer がストリームを FIN / RESET_STREAM で
    /// 閉じると `recv_request_stream_closed` が unknown id として `PROTOCOL_VIOLATION` を
    /// 検出してしまう。拒否済み id のストリームクローズを no-op で吸収するために
    /// この集合を持つ (`emit_request_error` が `request_streams` 未登録の場合のみ記録する。
    /// GOAWAY 拒否 (draft §9.2) もこの共通経路で吸収される)。
    /// 登録済み request への REQUEST_ERROR (REQUEST_UPDATE 拒否等) は記録されない
    /// (クローズは `request_streams` 経由で処理される)。
    /// request stream 上の GOAWAY の deadline 満了で終端した request は
    /// `terminate_request_on_goaway_timeout` が `request_streams` を除去する際に記録する。
    /// なお登録済み request への拒否 (fetch を `Terminated` に遷移させた上での
    /// REQUEST_ERROR) やアプリ主導の `send_request_error` は登録済みのため記録されず、
    /// アプリが peer のクローズ通知前に `forget_*` を呼ぶと遅延クローズが unknown id で
    /// fail するレースが残る (本変更前から存在する既知の挙動)。fetch の終端済み
    /// (publisher 側・データストリーム終端済み。FIN / RESET の両方の終端通知を含む)
    /// 破棄だけは `forget_fetch` が本集合へ記録して遅延クローズを吸収する。
    /// malformed 終端も同様に `terminate_malformed_track` が記録する。
    /// 本集合への記録は close 通知の no-op 吸収と、各ハンドラが遅延メッセージを状態遷移せず
    /// 受理する判定 (`Session::is_locally_terminated_request`) に使う。自側が送信方向を reset
    /// しても peer の送信方向は開いたままなので、peer が GOAWAY / reset を観測する前に送った
    /// メッセージは正当に届き、状態検証に掛けるとセッションを閉じてしまうためである。
    /// state テーブルから破棄済み (`forget_*` 後) の request へのメッセージは、request 種別と
    /// 状態が失われているため受理しない (従来どおり違反)。
    /// クローズ通知の受信時に削除される (2 回目以降の close 通知は unknown id として
    /// `PROTOCOL_VIOLATION` になる。QUIC では FIN 後に RESET_STREAM が遅延して届きうるが、
    /// 同一 request stream への 2 回目の close 通知を抑止する責務は I/O 層にある)。
    /// 例外として、drain 中 (PUBLISH_DONE 受信済み) に malformed で終端した subscription は、
    /// subscription の存続中に遅延して開かれる fill fetch stream を受理し続けるため、
    /// `request_streams` の entry が残った状態で記録する。この記録は、`forget_subscription`
    /// より後に届いた bidi request stream の close 通知を no-op で吸収するのにも使う。
    /// 除去されるのは、forget 後に no-op 経路で close 通知を処理したとき、または通常の
    /// malformed 終端 (request_streams を除去してから登録する経路) の close 通知処理時である。
    /// close 通知が forget より先に届いて `request_streams` 経路で処理された場合は記録が
    /// 残り、セッション終了まで保持される (いずれも malformed 異常系でのみ発生する)。
    /// サイズは「拒否後・破棄済みのうち未クローズの id 数」と「drain 中の malformed 終端を
    /// 経て close 済みの id 数」の合計に比例する (`terminate_malformed_track` 参照)。
    pub(super) rejected_request_ids: BoundedRequestIdSet,
    /// 自側が responder の request で peer の FIN を受信済みの request id の集合
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure): "A FIN only
    /// indicates that an endpoint will send no further messages in that direction; it is not
    /// a request cancellation." また §6.4.2.3 (Request Cancellation and Rejection) は cancel を
    /// RESET_STREAM / STOP_SENDING と定める。したがって自側が responder の SUBSCRIBE / FETCH /
    /// TRACK_STATUS で peer の FIN を受けても request は終端せず、応答 (SUBSCRIBE_OK /
    /// FETCH_OK / TRACK_STATUS_OK / REQUEST_ERROR) の送信経路を塞がない。
    /// PUBLISH を送った側 (publisher 役) も PUBLISH_DONE を送るまで終端しない。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    ///
    /// 記録するのは SUBSCRIBE / FETCH / TRACK_STATUS の responder と、PUBLISH を送った側
    /// (publisher 役) の `Established` である。bidi stream は方向ごとに独立に
    /// 閉じるため、request の終端は両方向が閉じた時点、すなわち本集合と
    /// `local_fin_sent` の両方に id が入った時点で [`Session::finish_request_on_fin_exchange`]
    /// が確定させる (順序に依存しない)。`Session::send_fetch_ok` は送信方向を閉じない
    /// (`fin: false`) ため、FETCH の responder は自側の最終メッセージが単独 REQUEST_ERROR の
    /// ときにだけ終端する。それ以外の FETCH の終端は `RequestStreamEnd::Reset`、
    /// `Session::fetch_stop_sending_received`、FETCH データストリームの終端、
    /// [`Session::forget_fetch`] に委ねる。
    ///
    /// 不変条件: 本集合の id は必ず `request_streams` にも entry を持つ。両者は常に同時に
    /// 除去する (`Session::close_fetch_on_stream_end` は `request_streams` を除去しないため、
    /// requester 側の fetch が本集合に入らないことを前提に解除も行わない)。
    pub(super) peer_fin_received: HashSet<u64>,
    /// 自側が送信方向を最終メッセージとともに FIN で閉じた request id の集合
    ///
    /// `peer_fin_received` と対になる記録である。draft-ietf-moq-transport-23 §6.4.2.2
    /// (Graceful Request Stream Closure) の FIN は方向ごとの終端であり、request の終端は
    /// 両方向が閉じた時点で確定する。したがって「自側が最終メッセージを送った」事実も
    /// 記録し、peer の FIN と揃った時点で [`Session::finish_request_on_fin_exchange`] が
    /// `SessionEvent::RequestTerminated { reason: PeerStreamFin }` を発行する。
    ///
    /// 記録するのは `fin: true` で最終メッセージを送る経路 (PUBLISH_DONE、単独
    /// REQUEST_ERROR、TRACK_STATUS_OK) である。記録は当該 request のイベント (最終メッセージの
    /// `SendOnStream` と、それに伴う `ResetDataStream`) をすべて積んだ後に行う。peer の FIN を
    /// 受信済みなら記録と同時に `RequestTerminated` が積まれ、それを当該 request の最後の
    /// イベントにするためである。解除は `peer_fin_received` と同時に行う。peer の FIN が届かな
    /// ければ `Session::forget_subscription` などによる破棄まで残る (id 数の上限は
    /// `request_streams` と同じ)。この節番号・規則は draft 由来であり将来 draft 改定で
    /// 変わる可能性がある。
    pub(super) local_fin_sent: HashSet<u64>,
    pub(super) goaway: GoawayState,
    pub(super) timing: TimingState,
    /// request stream ごとの自側送信 outstanding REQUEST_UPDATE 数 (draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES))
    pub(super) outgoing_request_updates: HashMap<u64, u64>,
    /// request stream ごとの peer 送信 outstanding REQUEST_UPDATE 数 (draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES))
    pub(super) incoming_request_updates: HashMap<u64, u64>,
    /// fill fetch stream の Request ID から subscription の Request ID への対応
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §6.4.2.1 (Request ID) /
    /// §9.5 (REQUEST_UPDATE): fill fetch stream の FETCH_HEADER は起因メッセージの
    /// Request ID を載せる。初回 fill は SUBSCRIBE / PUBLISH の Request ID
    /// (= subscription の Request ID そのもの) だが、REQUEST_UPDATE 起因の fill は
    /// REQUEST_UPDATE 自身の Request ID を載せる。REQUEST_UPDATE は §6.4.2.1 により
    /// 独立した Request ID を消費するため、両者は一致しない。
    ///
    /// 受信した fill fetch stream を正しい subscription へ帰属させるために
    /// REQUEST_UPDATE の Request ID だけを登録する (FILL_PARAMETERS を持つ
    /// REQUEST_UPDATE だけが fill fetch stream を開きうるため、その場合のみ登録する)。
    /// 解決は [`Session::resolve_fill_subscription`] が行い、直接 subscription の
    /// Request ID と一致する場合より優先する。破棄は
    /// [`Session::forget_subscription`](crate::session::core::Session::forget_subscription) が行う。
    pub(super) fill_request_subscriptions: HashMap<u64, u64>,
    /// request_id ごとの「STOP_SENDING を受けた outgoing Subgroup」の対応表
    ///
    /// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): "A publisher that
    /// receives a STOP_SENDING on a Subgroup stream SHOULD NOT attempt to open a new stream
    /// to deliver additional Objects in that Subgroup. However, if the publisher subsequently
    /// receives a REQUEST_UPDATE that resumes the subscription, it MAY open a
    /// new stream ..." の再オープン禁止状態を保持する。値のタプル
    /// `(track_alias, group_id, subgroup_id)` の 3 番目の `Option<u64>` は FirstObjectId
    /// モードの未解決 subgroup_id (`None`) を表す。終端状態 (`StoppedByPeer` / `Reset`) の
    /// 上書きに影響されず、購読を再開する REQUEST_UPDATE (PAUSED 1→0) が受理された時点または
    /// `forget_subscription` で破棄する (共有 alias の兄弟 subscription が残っていても
    /// 所有者の破棄でエントリは消えるため、STOP_SENDING による再オープン禁止は適用されなく
    /// なる。FIN で正常終了した Subgroup は tracker 側で引き続き再オープン不可)。なお
    /// REQUEST_UPDATE の受信から REQUEST_OK の送信までに記録された STOP_SENDING も
    /// 解除対象になる (順序の近似)。
    ///
    /// PUBLISH 起点 (自側 publisher) の subscription でも、peer subscriber の
    /// REQUEST_UPDATE に REQUEST_OK で応答できるため、PAUSED 1→0 の受理で解除される
    /// (SUBSCRIBE 起点と同じ)。値の意味は [`StoppedOutgoingSubgroups`] を参照する。
    pub(super) stopped_outgoing_subgroups: StoppedOutgoingSubgroups,
    pub(super) events: VecDeque<SessionEvent>,
}

/// PUBLISH_DONE Stream Count の sentinel 値 (`2^64 - 1` = `u64::MAX`)
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): publisher が subscription
/// に対して開いたデータストリーム数 (空 Subgroup を含み、fill fetch streams を
/// 含む) を正確に提供できない場合、`Stream Count` を `2^64 - 1` にセットする
/// (MUST)。stream を 1 本も開かなかった場合は MUST 0。subscriber は本値を受信
/// した場合に stream 数の比較を行わず、timeout 等で subscription state を破棄
/// することが期待される (SHOULD)。
///
/// なお現実装の `published_count` tracking は subgroup stream と fill fetch stream
/// (draft-ietf-moq-transport-23 §3.4) の両方を数える。
///
/// 将来 draft 改定で値が変更される可能性があるため、ユーザは数値直書きでは
/// なく本定数を参照すること。
pub const PUBLISH_DONE_STREAM_COUNT_UNKNOWN: u64 = u64::MAX;

/// request_id が属するテーブルの種別 (内部 dispatch 用)
///
/// 3 種類のテーブル (subscriptions / fetches / track_status_requests) のどれに
/// 属するかを識別する。`send_request_ok` / `send_request_error` /
/// `handle_peer_request_ok` / `handle_peer_request_error` の dispatch に使用する。
///
/// 公開 API 用の種別は [`super::types::RequestKind`] (bidi request stream の
/// 開始メッセージ種別) を参照。両者は役割が異なる (前者は内部の state テーブル
/// 単位、後者は bidi request stream の開始メッセージ単位で SUBSCRIBE と
/// PUBLISH を区別する)。`RequestKind` からは [`RequestTable::from_kind`] で
/// 一方向に変換する。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum RequestTable {
    Subscription,
    Fetch,
    TrackStatus,
    PublishNamespace,
    NamespaceSubscription,
    TrackSubscription,
}

impl RequestTable {
    /// bidi request stream の開始メッセージ種別 (`RequestKind`) から state テーブル単位へ
    /// 変換する一方向の対応。`Subscribe` / `Publish` は同じ `Subscription` テーブルに
    /// 対応する (多対一) ため、逆変換は定義しない。
    pub(super) fn from_kind(kind: RequestKind) -> Self {
        match kind {
            RequestKind::Subscribe | RequestKind::Publish => Self::Subscription,
            RequestKind::Fetch => Self::Fetch,
            RequestKind::TrackStatus => Self::TrackStatus,
            RequestKind::PublishNamespace => Self::PublishNamespace,
            RequestKind::SubscribeNamespace => Self::NamespaceSubscription,
            RequestKind::SubscribeTracks => Self::TrackSubscription,
        }
    }

    /// namespace-scoped request の state テーブルかを返す
    ///
    /// draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) は namespace-scoped request
    /// (SUBSCRIBE_NAMESPACE / PUBLISH_NAMESPACE / SUBSCRIBE_TRACKS) の Redirect target で
    /// Track Name が空であることを求める。track-scoped request は SUBSCRIBE / PUBLISH /
    /// FETCH / TRACK_STATUS である。
    pub(super) fn is_namespace_scoped(self) -> bool {
        matches!(
            self,
            Self::PublishNamespace | Self::NamespaceSubscription | Self::TrackSubscription
        )
    }
}

impl Session {
    /// Client セッションを作成する
    ///
    /// 成功時は自側の SETUP を [`SessionEvent::SendControl`] として発行し、
    /// 状態を [`SessionState::LocalSetupSent`] にする。
    pub fn new_client(transport: Transport, options: SetupOptions) -> Result<Self, SessionError> {
        Self::new(Role::Client, transport, options)
    }

    /// Server セッションを作成する
    ///
    /// draft §6.3 (Session initialization): 各エンドポイントは自側 control stream を開いて SETUP から始める。
    /// 0-RTT の有無に応じて Client / Server どちらが先にデータを送るかが変わるため、
    /// Server も作成直後に SETUP を発行可能とする (I/O 層がトランスポートに応じて送信する)。
    pub fn new_server(transport: Transport, options: SetupOptions) -> Result<Self, SessionError> {
        Self::new(Role::Server, transport, options)
    }

    fn new(role: Role, transport: Transport, options: SetupOptions) -> Result<Self, SessionError> {
        // draft §9.1.1 (AUTHORITY), §9.1.2 (PATH): 自側 SETUP に違反がないか確認
        validate_setup_role_transport(&options, role, transport)?;
        validate_setup_uri_format(&options)?;
        // draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE):
        // 自側が広告する受信上限も 65535 以上でなければならない
        validate_max_control_message_size(&options)?;

        // draft §8.9 (Authorization Token Compression): 自側 SETUP 内の AUTHORIZATION_TOKEN の alias 重複のみ事前検出する。
        // サイズ判定 (MAX_AUTH_TOKEN_CACHE_SIZE) は受信側の上限に従うため、自側が送った
        // REGISTER が peer の cache に実際収まるかは peer SETUP 受信時まで確定しない
        // (draft §9.1.4 (AUTHORIZATION TOKEN) 最終段落)。自側 cache 自体は保持しない
        // (内容を読む処理が存在しないため) が、重複検出のためだけに使い捨ての cache へ登録する。
        let mut validation_cache = AuthTokenCache::new(u64::MAX);
        register_setup_auth_tokens(&options, &mut validation_cache)?;

        let setup = Setup { options };
        let mut events = VecDeque::new();
        events.push_back(SessionEvent::SendControl(ControlMessage::Setup(
            setup.clone(),
        )));
        let peer_role = match role {
            Role::Client => Role::Server,
            Role::Server => Role::Client,
        };
        Ok(Self {
            role,
            transport,
            state: SessionState::LocalSetupSent,
            setup: SetupState {
                local: Some(setup),
                peer: None,
            },
            auth: AuthState {
                peer_token_cache: AuthTokenCache::new(0),
            },
            request_ids: RequestIdState {
                local_generator: RequestIdGenerator::new(role),
                peer_tracker: RequestIdTracker::new(peer_role),
            },
            subscriptions: HashMap::new(),
            published_track_largest: HashMap::new(),
            local_msf_compression: HashMap::new(),
            aliases: AliasState {
                my_publisher_aliases: HashMap::new(),
                peer_publisher_aliases: HashMap::new(),
                subscriptions_by_track: HashMap::new(),
                peer_alias_tombstones: HashMap::new(),
            },
            fetches: HashMap::new(),
            track_status_requests: HashMap::new(),
            publish_namespaces: HashMap::new(),
            namespace_subscriptions: HashMap::new(),
            track_subscriptions: HashMap::new(),
            pending_prefix_updates: HashMap::new(),
            track_prefix_history: HashMap::new(),
            data_streams: DataStreamState {
                incoming: HashMap::new(),
                outgoing: HashMap::new(),
                terminated_outgoing_subgroups: HashMap::new(),
                outgoing_fetch: HashMap::new(),
                outgoing_fill: HashMap::new(),
                discarded: HashMap::new(),
                auto_reset: HashMap::new(),
                fin_closed: HashMap::new(),
            },
            fetch_error_late_streams: HashMap::new(),
            fetch_error_late_stream_ids: HashMap::new(),
            pending_fill_ranges: HashMap::new(),
            peer_track_history: HashMap::new(),
            track_history_requests: HashMap::new(),
            fill_contexts: HashMap::new(),
            pending_fill_parameters: HashMap::new(),
            pending_fill_range_filters: HashMap::new(),
            pending_fill_open: None,
            pending_fetch_tails: HashMap::new(),
            peer_object_fields: HashMap::new(),
            peer_subgroups: SubgroupTracker::new(),
            my_subgroups: SubgroupTracker::new(),
            request_streams: HashMap::new(),
            terminated_request_streams: BoundedRequestIdSet::new(),
            rejected_request_ids: BoundedRequestIdSet::new(),
            peer_fin_received: HashSet::new(),
            local_fin_sent: HashSet::new(),
            goaway: GoawayState {
                local_sent: false,
                request_stream_sent: BoundedRequestIdSet::new(),
                request_stream_received: BoundedRequestIdSet::new(),
                peer: None,
                local_deadline_ms: None,
                local_pending_timeout_ms: None,
                local_drain_ready_emitted: false,
                request_stream_deadlines: HashMap::new(),
            },
            timing: TimingState {
                last_tick_ms: None,
                control_message_timeout_ms: None,
                control_message_deadlines: HashMap::new(),
                data_stream_timeout_ms: None,
                data_stream_last_activity_ms: HashMap::new(),
                object_delivery_header_complete_ms: HashMap::new(),
                subgroup_delivery_fin_ms: HashMap::new(),
                datagram_header_complete_ms: HashMap::new(),
                datagram_pending_ms: HashSet::new(),
                peer_alias_retention_ms: DEFAULT_PEER_ALIAS_RETENTION_MS,
            },
            outgoing_request_updates: HashMap::new(),
            incoming_request_updates: HashMap::new(),
            fill_request_subscriptions: HashMap::new(),
            stopped_outgoing_subgroups: HashMap::new(),
            events,
        })
    }

    /// 現在のセッション状態
    pub fn state(&self) -> SessionState {
        self.state
    }

    /// エンドポイントの役割
    pub fn role(&self) -> Role {
        self.role
    }

    /// 下位トランスポート種別
    pub fn transport(&self) -> Transport {
        self.transport
    }

    /// peer が SETUP で送ったオプションを返す (SETUP 未受信なら `None`)
    ///
    /// draft-ietf-moq-transport-23 §6.3.2 (Extension Negotiation): 拡張は SETUP の
    /// Option でネゴシエートする。アプリは本 API と [`SetupOptions::iter`] で peer が
    /// 広告した拡張を判定できる。値の解釈はアプリの責務であり、本 API は受信した
    /// オプションをそのまま返す。
    pub fn peer_setup_options(&self) -> Option<&SetupOptions> {
        self.setup.peer.as_ref().map(|setup| &setup.options)
    }

    /// 相手側 Alias Cache (peer が REGISTER したトークンで、自側が保持するもの)
    ///
    /// `max_size()` は自側の `MAX_AUTH_TOKEN_CACHE_SIZE` (draft §9.1.3 (MAX_AUTH_TOKEN_CACHE_SIZE)) で
    /// あり、peer の宣言値ではない。peer SETUP を受信すると自側 SETUP の宣言値で確定し、
    /// 受信前は 0 になる。自側が REGISTER した alias を peer が保持できる上限は
    /// `peer_max_auth_token_cache_size()` で取得する。
    ///
    /// 期限切れ token の検出はアプリ責務である。`resolve` は draft-ietf-moq-transport-23 §8.9
    /// (Authorization Token Compression): "If a receiver detects that an authorization token
    /// has expired, it MUST retain the registered Alias until it is deleted by the sender"
    /// のため期限切れ後も alias を DELETE まで解決し続ける。アプリが期限切れを検出したときは、
    /// 受信 request 文脈は `send_request_error` に `REQUEST_EXPIRED_AUTH_TOKEN`、SETUP などの
    /// セッション文脈は `close` に `SESSION_EXPIRED_AUTH_TOKEN`、data stream 文脈は
    /// `reset_outgoing_data_stream` に `DataStreamResetReason::ExpiredAuthToken`
    /// (コードは `STREAM_EXPIRED_AUTH_TOKEN`) を渡す。
    /// 詳細は [`AuthTokenCache`] の doc を参照。
    ///
    /// 返す [`AuthTokenCache`] の `Debug` は Token Value の実値を表示しない。
    pub fn peer_auth_token_cache(&self) -> &AuthTokenCache {
        &self.auth.peer_token_cache
    }

    /// peer が SETUP で宣言した `MAX_AUTH_TOKEN_CACHE_SIZE` を返す
    ///
    /// draft-ietf-moq-transport-23 §9.1.3 (MAX_AUTH_TOKEN_CACHE_SIZE): 自側が REGISTER した
    /// token の合計サイズ (バイト) を peer が保持できる上限。peer SETUP 未受信時は暫定値として
    /// 0 を返し、peer SETUP 受信後に未宣言だった場合の 0 が仕様のデフォルト値である。
    /// 両者は値では区別できないため、アプリの purge 判断は peer SETUP 受信後
    /// (`SessionEvent::Established` の受信時など) に行う (どちらの 0 も自側が peer に対して
    /// token Alias を使用できないことを意味する)。
    /// draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN): "the sender MUST handle
    /// registration failures of this kind by purging any Token Aliases that failed to register
    /// based on the peer's MAX_AUTH_TOKEN_CACHE_SIZE option in SETUP (or the default value of 0)."
    /// ライブラリはメッセージを組み立てないため、アプリがこの値と容量計算
    /// (draft §9.1.3: Token 1 つあたり 16 バイト + Token Value のバイト数。登録分を合算し
    /// DELETE 分を減算する) を突き合わせ、peer の MAX に収まらない alias は register 失敗として
    /// purge し、以後その alias を使うメッセージを USE_VALUE へフォールバックする。
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): "Once a Token Alias
    /// has been registered, it cannot be re-registered by the same endpoint in the Session
    /// without first being deleted." のため、register 失敗と判断した alias は自側が当該 alias の
    /// DELETE を送って peer の登録を解除するまで再 REGISTER しない (peer 側で実際には登録が
    /// 成立していた場合、再 REGISTER は `DUPLICATE_AUTH_TOKEN_ALIAS` でセッションを閉じる。
    /// SETUP は DELETE を運べないため、解除はメッセージパラメータの DELETE で行う)。
    pub fn peer_max_auth_token_cache_size(&self) -> u64 {
        self.setup
            .peer
            .as_ref()
            .and_then(|s| s.options.max_auth_token_cache_size())
            .unwrap_or(0)
    }

    /// 自側が受信を許容する制御メッセージ本文の最大長 (バイト) を返す
    ///
    /// 自側が SETUP で広告した `MAX_CONTROL_MESSAGE_SIZE`
    /// (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE)) であり、省略時は
    /// 既定値 [`DEFAULT_MAX_CONTROL_MESSAGE_SIZE`] (65535) を返す。
    /// 自側の受信上限は交渉を待たずに確定するため、peer の SETUP 受信前でも同じ値を適用する
    /// (peer の SETUP 自体も受信上限で検証する)。
    ///
    /// I/O 層はこの値を [`crate::decoder::MessageDecoder::new`] に渡す。65535 より大きい値を
    /// 設定した場合は、transport のストリームごとのフロー制御窓をヘッダ込みの 1 メッセージ
    /// 以上に設定すること (draft-ietf-moq-transport-23 §15.5 (Resource Exhaustion))。
    pub fn local_max_control_message_size(&self) -> u64 {
        self.setup
            .local
            .as_ref()
            .and_then(|s| s.options.max_control_message_size())
            .unwrap_or(DEFAULT_MAX_CONTROL_MESSAGE_SIZE)
    }

    /// peer が広告した `MAX_CONTROL_MESSAGE_SIZE` (自側の送信上限) の状態を返す
    ///
    /// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE): peer の SETUP を受信する
    /// までは、SETUP 自体を含めて既定値 65535 を適用する。省略と交渉前を区別できるよう
    /// [`PeerControlMessageSizeLimit`] を返す。送信上限の値は
    /// [`PeerControlMessageSizeLimit::bytes`] で取得する。
    ///
    /// I/O 層は [`crate::message::ControlMessage::encode`] に `.bytes()` の値を渡す。
    pub fn peer_control_message_size_limit(&self) -> PeerControlMessageSizeLimit {
        match self.setup.peer.as_ref() {
            None => PeerControlMessageSizeLimit::BeforeSetup,
            Some(setup) => match setup.options.max_control_message_size() {
                Some(value) => PeerControlMessageSizeLimit::Advertised(value),
                None => PeerControlMessageSizeLimit::Omitted,
            },
        }
    }

    /// 制御メッセージ応答待ちタイムアウト (ms) を取得する (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
    pub fn control_message_timeout_ms(&self) -> Option<u64> {
        self.timing.control_message_timeout_ms
    }

    /// 制御メッセージ応答待ちタイムアウト (ms) を設定する (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
    ///
    /// `None` で無効化する。設定変更後に既に開始済みの deadline は影響を受けない。
    pub fn set_control_message_timeout_ms(&mut self, timeout_ms: Option<u64>) {
        self.timing.control_message_timeout_ms = timeout_ms;
    }

    /// Data Stream タイムアウト (ms) を取得する (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
    pub fn data_stream_timeout_ms(&self) -> Option<u64> {
        self.timing.data_stream_timeout_ms
    }

    /// Data Stream タイムアウト (ms) を設定する (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
    ///
    /// `None` で無効化する。設定変更後に既に記録済みの activity 時刻は影響を受けない。
    /// 無効化は `None` であり、`Some(0)` は「期限なし」ではなく監視中の Data Stream が
    /// 即座に期限到達する (draft §5.2 (Delivery Timeouts and Data Reliability) の
    /// "a value of 0 means that there is no timeout set" は delivery timeout の規則である)。
    pub fn set_data_stream_timeout_ms(&mut self, timeout_ms: Option<u64>) {
        self.timing.data_stream_timeout_ms = timeout_ms;
    }

    /// 取り出せる [`SessionEvent`] があるかを返す。
    ///
    /// I/O 層が別タスクのイベント処理を起こす必要があるか判定するために使う。
    /// [`Self::poll_event`] と異なり、キューやセッション状態は変更しない。
    pub fn has_pending_events(&self) -> bool {
        !self.events.is_empty()
    }

    /// 次の [`SessionEvent`] を取り出す
    ///
    /// 呼び出し側は `None` が返るまで繰り返し呼び出して I/O 層と同期する。
    pub fn poll_event(&mut self) -> Option<SessionEvent> {
        let event = self.events.pop_front();
        // セッション終了イベントを取り出したタイミングで Closing → Closed
        // (CloseSession は自側起点、PeerClosed は peer 起点であり、どちらも終了イベント)
        if matches!(
            event,
            Some(SessionEvent::CloseSession(_) | SessionEvent::PeerClosed(_))
        ) && self.state == SessionState::Closing
        {
            self.state = SessionState::Closed;
        }
        event
    }

    /// 受信した制御メッセージを処理する
    ///
    /// 制御ストリーム上で受け取れるのは SETUP と GOAWAY のみ (draft §9.1 (SETUP) / §9.2 (GOAWAY))。
    /// それ以外のメッセージは UNEXPECTED_MESSAGE としてクローズする
    /// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
    ///
    /// クローズ処理中 / クローズ済みの呼び出しは `Ok(())` で no-op。
    pub fn recv_control(&mut self, msg: ControlMessage) -> Result<(), SessionError> {
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return Ok(());
        }
        match msg {
            ControlMessage::Setup(setup) => self.handle_peer_setup(setup),
            ControlMessage::Goaway(g) => self.handle_peer_goaway(g),
            _ => {
                // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の
                // UNEXPECTED_MESSAGE: 制御ストリーム上で受信できないメッセージ。
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "unsupported control stream message",
                );
                self.fail(err.clone());
                Err(err)
            }
        }
    }

    /// peer から受け取った control stream の先頭 varint を検証する
    ///
    /// draft §6.4.1 (Unidirectional Streams): control stream の先頭 varint は SETUP メッセージの
    /// Type である `SETUP_STREAM_TYPE` (0x2F00) でなければならず、この値が stream type を兼ねる。
    /// I/O 層は SETUP を消費せずに peek した値を渡すこと。この検証の後、同じ varint を
    /// SETUP メッセージの Type として [`Self::recv_control`] が読む。
    /// 受信した値が異なる場合は `INVALID_STREAM_HEADER` でセッションを閉じる
    /// (draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams) / §12.2
    /// (Session Termination Codes))。
    ///
    /// クローズ処理中 / クローズ済みの呼び出しは no-op。
    pub fn recv_control_stream_type(&mut self, stream_type: u64) -> Result<(), SessionError> {
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return Ok(());
        }
        if stream_type != SETUP_STREAM_TYPE {
            // draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams): 未知のストリーム型は
            // INVALID_STREAM_HEADER (0x200) でセッションを閉じる (MUST)。
            let err = SessionError::new(
                SESSION_INVALID_STREAM_HEADER,
                "unexpected control stream type",
            );
            self.fail(err.clone());
            return Err(err);
        }
        Ok(())
    }

    /// 未知の単方向ストリーム型を受信したことを Session に通知する
    ///
    /// draft §6.4.1 (Unidirectional Streams) は、未知のストリーム型を受信した peer が
    /// `INVALID_STREAM_HEADER` (0x200) でセッションを閉じることを MUST とする。
    /// I/O 層が `classify_data_stream_type` で未知と判定したストリーム型を渡す。
    /// 制御ストリーム型の検証 (`recv_control_stream_type`) と同じ終了経路を使うが、
    /// 0x2F00 以外の既知データストリーム型は呼び出し側が別途判定してから本 API を呼ぶ。
    ///
    /// クローズ処理中 / クローズ済みの呼び出しは no-op。
    pub fn recv_unknown_unidirectional_stream_type(
        &mut self,
        stream_type: u64,
    ) -> Result<(), SessionError> {
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return Ok(());
        }
        let err = SessionError::new(
            SESSION_INVALID_STREAM_HEADER,
            alloc::format!("unknown unidirectional stream type {stream_type:#x}"),
        );
        self.fail(err.clone());
        Err(err)
    }

    /// peer control stream の終端 (FIN / RESET_STREAM) を session に通知する
    ///
    /// draft-ietf-moq-transport-23 §6.3 (Session initialization): control stream は
    /// session の lifetime 中に閉じてはならない。SETUP 交換中
    /// (`LocalSetupSent`) であっても、transport 層で peer control stream が
    /// 閉じた時点で `CLOSED_CONTROL_STREAM` として扱う
    /// (draft-ietf-moq-transport-23 §6.3 (Session initialization) / §12.2
    /// (Session Termination Codes))。
    ///
    /// この経路は §6.3 違反の検出であり、自側が `CLOSED_CONTROL_STREAM` でセッションを
    /// 終了させるローカル起点の終了である ([`SessionEvent::CloseSession`] を発行する)。
    /// peer が transport 層でセッションを終了した場合は、I/O 層が
    /// [`Self::recv_session_closed`] で通知すること。
    ///
    /// クローズ処理中 / クローズ済みの呼び出しは `Ok(())` で no-op。
    pub fn recv_control_stream_closed(
        &mut self,
        end: RequestStreamEnd,
    ) -> Result<(), SessionError> {
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return Ok(());
        }
        // draft-ietf-moq-transport-23 §6.3 (Session initialization) / §12.2
        // (Session Termination Codes): 制御ストリームの終端は CLOSED_CONTROL_STREAM (0x306)。
        let err = match end {
            RequestStreamEnd::Fin => SessionError::new(
                SESSION_CLOSED_CONTROL_STREAM,
                "peer control stream closed with FIN",
            ),
            RequestStreamEnd::Reset { .. } => {
                SessionError::new(SESSION_CLOSED_CONTROL_STREAM, "peer control stream reset")
            }
        };
        self.fail(err.clone());
        Err(err)
    }

    /// peer が transport 層でセッションを終了したことを、終了コードと理由付きで通知する
    ///
    /// I/O 層が transport 層から peer 起点のセッション終了を観測したときに呼ぶ
    /// (native QUIC の `CONNECTION_CLOSE` / WebTransport の `WT_CLOSE_SESSION`)。
    /// `code` は transport が通知した値をそのまま保持し、正規化しない (既知コードとして
    /// 扱うかは [`crate::error::normalize_session_termination_code`] でアプリが判定する)。
    /// `reason` は transport が取得できた場合だけ渡し、取得できない場合は空文字列にする。
    /// UTF-8 文字列であれば長さの上限はなく、空文字列も受理する。
    ///
    /// 本 API は [`SessionEvent::PeerClosed`] を発行し、状態を [`SessionState::Closing`] に
    /// する。`poll_event` で [`SessionEvent::PeerClosed`] を取り出した時点で
    /// [`SessionState::Closed`] へ遷移する。クローズ処理中 / クローズ済みの呼び出しは
    /// no-op であり、後続の [`Self::recv_control_stream_closed`] も no-op になる。
    pub fn recv_session_closed(&mut self, code: u64, reason: impl Into<Cow<'static, str>>) {
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return;
        }
        // peer の終了コードは transport 由来の値であり、ローカル専用コードの置換は行わない。
        // ローカル専用コードは wire に載らない値であるため peer が通知することはなく、
        // 観測した値をそのままアプリへ渡すことを優先する。
        self.state = SessionState::Closing;
        self.events
            .push_back(SessionEvent::PeerClosed(SessionError::new(code, reason)));
    }

    /// セッションを明示的にクローズする
    ///
    /// [`SessionEvent::CloseSession`] を発行し、状態を [`SessionState::Closing`] にする。
    /// 既に Closing / Closed の場合は何もしない。
    /// ローカル専用コード (`SESSION_LOCAL_FILTER_MISMATCH` / `SESSION_LOCAL_DATAGRAM_TIMEOUT`) を
    /// 渡した場合は `SESSION_INTERNAL_ERROR` に置換し、未登録値を wire に出さない。
    /// `reason` には静的な英語文言だけでなく、動的な文字列も渡せる。
    pub fn close(&mut self, code: u64, reason: impl Into<Cow<'static, str>>) {
        // 公開 API の契約として、ローカル専用コードを Session Termination レジストリの
        // INTERNAL_ERROR に置換する (`fail` の最終防御とは独立に行う)
        let code = if is_local_error_code(code) {
            SESSION_INTERNAL_ERROR
        } else {
            code
        };
        self.fail(SessionError::new(code, reason));
    }

    /// パディングストリームを送信する (draft §11.5.1 (Padding Streams))
    ///
    /// I/O 層は stream type `PADDING_STREAM_TYPE` の単方向ストリームを開き、
    /// `length` バイトの 0x00 を書き込んで閉じる。
    ///
    /// §11.5.1 は "The stream begins with the stream type, followed by zero or more
    /// bytes that MUST all be set to zero." と全バイト 0x00 を MUST で要求する。
    /// Sans I/O の Session はペイロードのバイト列を保持しないため
    /// ([`SessionEvent::SendPaddingStream`] が持つのは `length` だけ)、
    /// この MUST を満たす責務は I/O 層にあり Session 側の検証は不要である。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn send_padding_stream(&mut self, length: u64) -> Result<(), SessionError> {
        self.require_established()?;
        self.events
            .push_back(SessionEvent::SendPaddingStream { length });
        Ok(())
    }

    /// パディングデータグラムを送信する (draft §11.5.2 (Padding Datagrams))
    ///
    /// I/O 層は datagram type `PADDING_DATAGRAM_TYPE` を先頭 varint として、
    /// `length` バイトの 0x00 をペイロードとするデータグラムを送信する。
    ///
    /// §11.5.2 は "The datagram contains the type followed by zero or more bytes that
    /// MUST all be set to zero." と全バイト 0x00 を MUST で要求する。
    /// [`send_padding_stream`](Self::send_padding_stream) と同じ理由で、この MUST を
    /// 満たす責務は I/O 層にある。
    pub fn send_padding_datagram(&mut self, length: u64) -> Result<(), SessionError> {
        self.require_established()?;
        self.events
            .push_back(SessionEvent::SendPaddingDatagram { length });
        Ok(())
    }

    /// 自側の次の Request ID を発行する (draft §6.4.2.1 (Request ID))
    ///
    /// `Established` 状態でのみ呼び出し可能。それ以外の状態では `PROTOCOL_VIOLATION` を返す
    /// (セッションを閉じる副作用はない。純粋な API バリデーション)。
    pub fn next_local_request_id(&mut self) -> Result<u64, SessionError> {
        if self.state != SessionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "next_local_request_id called before session established",
            ));
        }
        Ok(self.request_ids.local_generator.next_id())
    }

    /// peer から受信した Request ID の parity と重複を検証する
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID): "If an endpoint receives a Request ID
    /// where the least significant bit is incorrect for the sender, it MUST close the session
    /// with INVALID_REQUEST_ID." および "If an endpoint detects a duplicate Request ID, it MUST
    /// close the session with INVALID_REQUEST_ID." に従い、違反時は `fail` を呼んで
    /// セッションを `Closing` に遷移させ、`INVALID_REQUEST_ID` を返す。
    ///
    /// 新規 request の受理判断 (GOAWAY 送信済みの peer request を `REQUEST_ERROR` で拒否する経路)
    /// を含まないため、既存の bidi request stream 上を流れる REQUEST_UPDATE の Request ID 検証からも
    /// 呼べる。draft §9.2 (GOAWAY) は "The GOAWAY message does not impact subscription state." と
    /// 定めており、既存 subscription に対する REQUEST_UPDATE を `GOING_AWAY` で拒否しない。
    ///
    /// 同じ peer request に対して 2 回呼ぶと 2 回目が重複として拒否されるため、1 メッセージに
    /// つき 1 回だけ呼ぶこと。
    pub(super) fn validate_peer_request_id(&mut self, request_id: u64) -> Result<(), SessionError> {
        // draft §6.4.2.1 (Request ID): parity 不正・重複は無条件で
        // INVALID_REQUEST_ID クローズ。GOING_AWAY 拒否より優先。
        if let Err(err) = self.request_ids.peer_tracker.accept(request_id) {
            self.fail(err.clone());
            return Err(err);
        }
        Ok(())
    }

    /// peer から受信した Track を名指す要求の Track Name を検証する
    ///
    /// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): "Each Track Name MUST contain at
    /// least one byte. If an endpoint receives a Track Name with a length of 0, it MUST close
    /// the session with a PROTOCOL_VIOLATION."
    ///
    /// wire 経路ではメッセージの decode が同じ検証を行うため、本関数へ到達するのは decode
    /// 済みのメッセージを直接受け取る Session API の経路だけである。request 単位の拒否
    /// (REQUEST_ERROR) ではなく session 終了を MUST とする検証のため、各受信ハンドラは
    /// request ID の parity 検証やメッセージ単位の拒否より前に本関数を呼ぶ。
    pub(super) fn validate_peer_track_name(
        &mut self,
        track_name: &[u8],
    ) -> Result<(), SessionError> {
        match crate::message::common::validate_track_name(track_name) {
            Ok(()) => Ok(()),
            Err(err) => {
                let err = session_error_from_message(&err, SESSION_PROTOCOL_VIOLATION);
                self.fail(err.clone());
                Err(err)
            }
        }
    }

    /// 自側が送る Track Properties が encode 可能かを状態遷移前に検証する
    ///
    /// sans-I/O では encode は I/O 層で行われるため、送信 API が状態遷移後に encode で
    /// 失敗すると、状態だけ進んで peer に応答が届かない孤児状態が残る。本関数は
    /// [`TrackProperties::encode`] と同一の検証 (同一 prop_type の重複・型整合性・値域・
    /// IMMUTABLE_PROPERTIES 内側の KVP 列) を一時バッファに対して行い、失敗を
    /// `SESSION_PROTOCOL_VIOLATION` の [`SessionError`] に変換する。`what` は呼び出し元の
    /// メッセージ種別を表す理由文字列である。
    ///
    /// この規則は sans-I/O の状態整合性のための実装方針であり、draft の MUST そのものでは
    /// ない (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure) の 4096 バイト上限は
    /// [`Session::validate_outgoing_full_track_name`] が扱う)。
    pub(super) fn validate_outgoing_track_properties(
        track_properties: &TrackProperties,
        what: &'static str,
    ) -> Result<(), SessionError> {
        let mut buf = Vec::new();
        match track_properties.encode(&mut buf) {
            Ok(()) => Ok(()),
            Err(_) => Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, what)),
        }
    }

    /// 自側が送る Full Track Name の長さを request_id 発行前に検証する
    ///
    /// draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): "The maximum total length
    /// of a Full Track Name is 4,096 bytes. ... If an endpoint receives a Track Namespace or a
    /// Full Track Name exceeding 4,096 bytes, it MUST close the session with
    /// FIELD_LENGTH_EXCEEDED." 超過は encode 時にしか検出されないため、送信 API が
    /// request 登録後に失敗すると、Session に request が登録されたまま送信されない状態を
    /// 作り得る。`src/message/common.rs` の `validate_full_track_name` を再利用し、超過時は
    /// FIELD_LENGTH_EXCEEDED (0x401) に対応する [`SESSION_FIELD_LENGTH_EXCEEDED`] を返す。
    pub(super) fn validate_outgoing_full_track_name(
        track_namespace: &TrackNamespace,
        track_name: &[u8],
    ) -> Result<(), SessionError> {
        match crate::message::common::validate_full_track_name(track_namespace, track_name) {
            Ok(()) => Ok(()),
            Err(err) => Err(SessionError::new(
                SESSION_FIELD_LENGTH_EXCEEDED,
                err.reason(),
            )),
        }
    }

    /// 自側が送る track-scoped request の Track Name を検証する
    ///
    /// draft-ietf-moq-transport-23 §2.4.1 (Track Naming) により、長さ 0 の Track Name を
    /// 受信した peer は PROTOCOL_VIOLATION でセッションを閉じる (MUST)。送信 API は
    /// request_id の採番と状態登録より前に本関数で拒否し、アプリが送信成功と誤認したまま
    /// peer のセッションだけが閉じる状態を防ぐ。encode 層でも同じ検証を行う。
    pub(super) fn validate_outgoing_track_name(track_name: &[u8]) -> Result<(), SessionError> {
        match crate::message::common::validate_track_name(track_name) {
            Ok(()) => Ok(()),
            Err(err) => Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, err.reason())),
        }
    }

    /// request 種別に応じて REDIRECT の Track Name を検証する
    ///
    /// draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) は namespace-scoped request の
    /// Redirect target で Track Name が空であることを求め、track-scoped request では
    /// §2.4.1 (Track Naming) により 1 バイト以上を求める。
    pub(super) fn validate_outgoing_redirect_track_name(
        kind: RequestTable,
        track_name: &[u8],
    ) -> Result<(), SessionError> {
        if kind.is_namespace_scoped() {
            if track_name.is_empty() {
                Ok(())
            } else {
                Err(SessionError::new(
                    SESSION_INVALID_FIELD,
                    "namespace-scoped request redirect track name must be empty",
                ))
            }
        } else {
            Self::validate_outgoing_track_name(track_name)
        }
    }

    /// peer からの request stream の先頭メッセージを受けたときの検証を行う
    ///
    /// - `validate_peer_request_id` で parity と重複を検証 (draft §6.4.2.1 (Request ID))
    /// - `allowed_params` に無いメッセージパラメータ、および FILL_PARAMETERS の内側に
    ///   `FILL_PARAMETERS_ALLOWED_PARAMS` 外のパラメータが無いかを検証する (draft §9.19.1
    ///   (Parameter Scope) / §9.19.15 (FILL PARAMETERS Parameter) の MUST close)。
    ///   FILL_PARAMETERS の重複は §9.19 (Control Message Parameters) の受信側 SHOULD 検証として
    ///   INVALID_PARAMETER で閉じる。いずれもセッション終了を伴う検証であり、下の
    ///   メッセージ単位の reject より先に処理する
    /// - 構造は正しいが内容が不正な AUTHORIZATION_TOKEN を含む場合は
    ///   REQUEST_ERROR(MALFORMED_AUTH_TOKEN) を送信し `Ok(false)` を返す
    ///   (draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression))。
    ///   「内容が不正」は alias 解決後の (Token Type, Token Value) の重複であり、判定は
    ///   `Session::validate_peer_message_auth_token_uniqueness` が行う
    /// - control GOAWAY 送信済み (`local_sent`) なら REQUEST_ERROR(GOING_AWAY) を送信し
    ///   `Ok(false)` を返す (draft §9.2 (GOAWAY))
    ///
    /// REQUEST_ERROR で拒否する 2 経路 (MALFORMED_AUTH_TOKEN / GOING_AWAY) はいずれも
    /// request error であって session error ではないため、拒否の前に当該 request の
    /// AUTHORIZATION_TOKEN の **REGISTER のみ** を `peer_token_cache` に反映させる
    /// (draft §8.9 (Authorization Token Compression): "The receiver of a message carrying an
    /// Authorization Token with Alias Type REGISTER that does not result in a Session error
    /// MUST register the Token Alias in the token cache, even if the message fails for other
    /// reasons, including Unauthorized." (MUST))。DELETE / USE_ALIAS / USE_VALUE は「失敗した
    /// request のパラメータ」として peer 側で not-applied 扱いされる可能性があるため触らない
    /// (`apply_peer_message_auth_token_registers_only` の doc 参照)。
    /// REGISTER 適用が session error (`AUTH_TOKEN_CACHE_OVERFLOW` /
    /// `DUPLICATE_AUTH_TOKEN_ALIAS`) になった場合は、session error を優先して `Err` を返し、
    /// REQUEST_ERROR は発行しない。
    /// §8.9 のメッセージ拒否は MUST、§9.2 の GOAWAY 拒否は MAY のため、MALFORMED_AUTH_TOKEN
    /// の判定を GOAWAY 拒否より先に行う。
    /// 受理経路 (Ok(true)) では従来どおり呼び出し側 handler が `apply_peer_message_auth_tokens`
    /// を呼ぶ (二重登録を避けるため本関数では適用しない)。
    ///
    /// 致命エラー時は `fail` を呼んで session を Closing に遷移させ、
    /// エラーを返す。呼び出し側は `?` で伝播すればよい。
    ///
    /// `is_publisher_request` は、受信した request に対して自側が publisher として応答するか
    /// (SUBSCRIBE / FETCH / TRACK_STATUS なら true、PUBLISH なら false) を表す。
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の新規 request 拒否の MAY は 2 箇所にあり、
    /// 主語が異なる。
    ///
    /// - "a publisher MAY reject new requests after sending a GOAWAY" (GOAWAY を送った publisher)
    /// - "An endpoint that receives a GOAWAY MAY reject new requests with an appropriate error
    ///   code (e.g., REQUEST_ERROR with error code GOING_AWAY)." (GOAWAY を受けた endpoint)
    ///
    /// 本実装は 1 文目を採り、仕様のとおり publisher が応答する request 種別に限定する。
    /// 2 文目は採らない。同節は GOAWAY を送った側も migration のために新規 request を
    /// 開始できると定めており (SHOULD avoid ただし required by migration を除く)、受信側が
    /// 一律に拒否すると migration を阻害するためである。したがって GOAWAY を受信した後も
    /// peer の新規 request は受理する。
    ///
    /// 1 文目はエラーコードを指定していない。§12.3 (Request Error Codes) は `GOING_AWAY` を
    /// 「GOAWAY を受信した endpoint」の語で定義しており、送信側の拒否に使うと registry の
    /// 定義とはずれる。本実装は peer に「この endpoint を離れる」ことを伝える最も近い
    /// 定義済みコードとして `GOING_AWAY` を使う。
    ///
    /// 戻り値:
    /// - `Ok(true)`: 受理された
    /// - `Ok(false)`: REQUEST_ERROR を送信済み (セッションは継続。MALFORMED_AUTH_TOKEN または
    ///   GOING_AWAY)
    /// - `Err(SessionError)`: parity/重複、パラメータスコープ違反、または REGISTER 適用時の
    ///   session error (セッションは Closing に遷移)
    pub(super) fn accept_peer_request(
        &mut self,
        request_id: u64,
        parameters: &MessageParameters,
        is_publisher_request: bool,
        allowed_params: &[u64],
        scope_error_reason: &'static str,
    ) -> Result<bool, SessionError> {
        self.validate_peer_request_id(request_id)?;
        // draft §9.19.1 (Parameter Scope) / §9.19.15 (FILL PARAMETERS Parameter):
        // メッセージ型ごとの許可パラメータと FILL_PARAMETERS の内側スコープを検証する。
        // これらはセッション終了の MUST であり、AUTH_TOKEN 一意性や GOAWAY 拒否などの
        // メッセージ単位の reject より先に処理する (namespace 系 request と同じ順序)。
        // draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope) / §9.19.15 (FILL PARAMETERS
        // Parameter): 許可されないパラメータは INVALID_PARAMETER (0x305) で閉じる (MUST)。
        if parameters.validate_scope(allowed_params).is_err() {
            let err = SessionError::new(SESSION_INVALID_PARAMETER, scope_error_reason);
            self.fail(err.clone());
            return Err(err);
        }
        if let Err(err) = parameters.validate_fill_parameters_scope() {
            let err = SessionError::new(SESSION_INVALID_PARAMETER, err.reason());
            self.fail(err.clone());
            return Err(err);
        }
        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): "The receiver
        // of a message containing a well-formed Token structure that is otherwise invalid
        // MUST reject that message with an MALFORMED_AUTH_TOKEN error."
        // 「構造は正しいが内容が不正」は alias 解決後の (Token Type, Token Value) の重複であり、
        // 判定は `Session::validate_peer_message_auth_token_uniqueness` が行う。alias を解決
        // できない USE_ALIAS は判定対象から外し、未登録 alias の扱いは下の適用経路
        // (`apply_peer_message_auth_tokens`) に委ねる。そのため未登録 alias と重複が同居する
        // メッセージでは、この reject が優先される。
        // メッセージ単位の reject は request を処理せず REQUEST_ERROR を返すことで表す。
        // REGISTER の MUST (失敗したメッセージでも alias を登録する) を先に適用する。
        if self
            .validate_peer_message_auth_token_uniqueness(parameters)
            .is_err()
        {
            self.apply_peer_message_auth_token_registers_only(parameters)?;
            self.emit_request_error(
                request_id,
                REQUEST_MALFORMED_AUTH_TOKEN,
                "malformed AUTHORIZATION_TOKEN",
            );
            return Ok(false);
        }
        // draft §9.2 (GOAWAY): control GOAWAY を送信した publisher は
        // GOAWAY 後に到着する新規 request を GOING_AWAY で MAY 拒否。
        // REQUEST_ERROR は SendOnStream イベントとして発行し、自側の送信方向の FIN は
        // I/O 層が閉じる (draft §6.4.2.3 の SHOULD)。
        // 拒否済み id の記録は `emit_request_error` が共通経路で行う。
        if self.goaway.local_sent && is_publisher_request {
            // draft §8.9 (Authorization Token Compression) の REGISTER MUST を GOING_AWAY より先に適用する。
            // MUST の対象は REGISTER のみ (DELETE / USE_ALIAS / USE_VALUE は failed request の
            // パラメータとして触らない)。REGISTER 適用中に session error が発生した場合は
            // session error 優先で Err を返し、REQUEST_ERROR は発行しない。
            self.apply_peer_message_auth_token_registers_only(parameters)?;
            self.emit_request_error(
                request_id,
                crate::error::REQUEST_GOING_AWAY,
                "peer request arrived after GOAWAY sent",
            );
            return Ok(false);
        }
        Ok(true)
    }

    /// bidi request stream の最初のメッセージを受信する
    ///
    /// draft-ietf-moq-transport-23 §6.3 (Session initialization): request stream の開始メッセージ
    /// として許されるのは SUBSCRIBE / PUBLISH / FETCH / PUBLISH_NAMESPACE /
    /// SUBSCRIBE_NAMESPACE / TRACK_STATUS / SUBSCRIBE_TRACKS の 7 種類のいずれかである。
    /// 本実装は 7 種類すべてを受理する。namespace 発見・告知の 3 種類は relay 専用ではなく
    /// client / server の endpoint 同士でも使う request である (§4 (Namespace Discovery))。
    ///
    /// 構造は正しいが内容が不正な AUTHORIZATION_TOKEN (同一 (Token Type, Token Value) の
    /// 重複) を含む request は、セッションを閉じずに REQUEST_ERROR (MALFORMED_AUTH_TOKEN) で
    /// メッセージ単位に拒否する (draft-ietf-moq-transport-23 §8.9 (Authorization Token
    /// Compression))。確立済み request stream 上の REQUEST_UPDATE は
    /// [`Session::recv_stream_message`] が同じ検証を行う。
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID): peer の Request ID の parity 違反と
    /// 重複を検証し、違反時は `INVALID_REQUEST_ID` でセッションを `Closing` に遷移させる
    /// (検証は各ハンドラ先頭の `accept_peer_request` が 1 メッセージにつき 1 回行う)。
    /// 仕様がセッション終了を MUST とするのは parity 違反と重複の 2 条件だけであり、
    /// 未到達 Request ID の保持数に上限は設けない。
    ///
    /// draft §6.3 (Session initialization): SETUP 完了前に request stream が到着することは
    /// 許容される。本 API は session state を変えずに
    /// `RecvRequestError::BeforeSessionEstablished` を返すので、呼び出し側は
    /// buffer して後で再投入するか、その bidi stream だけを RESET_STREAM で
    /// 閉じるかを選べる。将来 draft が変更される可能性がある。
    ///
    /// 7 種類以外の message type (draft §6.3 (Session initialization) 違反) と、応答専用の
    /// メッセージ (NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED) を先頭に置いた場合は
    /// `UNEXPECTED_MESSAGE` で session を closing に遷移させる。
    ///
    /// PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS は、本体の解析に失敗した
    /// 場合、許可されないパラメータを含む場合 (§9.19.1 (Parameter Scope))、REGISTER が
    /// token cache の上限や alias 重複に触れる場合に、原因に応じた終了コード
    /// (`INVALID_TRACK_NAMESPACE` / `MALFORMED_KEY_VALUE` / `INVALID_PARAMETER` /
    /// `AUTH_TOKEN_CACHE_OVERFLOW` / `DUPLICATE_AUTH_TOKEN_ALIAS` など) で session を
    /// closing に遷移させる。予約名前空間 (`.` 単独 / `.session`) と Range Filter の違反は
    /// `REQUEST_ERROR` でメッセージ単位に拒否し、セッションを維持する。
    ///
    /// draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope): メッセージ型ごとに許可された
    /// パラメータ以外の受信は INVALID_PARAMETER でセッションを閉じる MUST。§9.19.15
    /// (FILL PARAMETERS Parameter) の内側パラメータも同じく検証する。wire 経路では
    /// `ControlMessage::decode` が検証するが、本 API は decode 済みの `ControlMessage` を
    /// 直接受け取るため、decode を通らない手組みメッセージでは session 層が検証する。
    ///
    /// 本 API が扱う初回 request メッセージは 7 種類すべてである。REQUEST_UPDATE などは
    /// `Session::recv_stream_message` 経由で受信し、それぞれの context 別検証に従う。
    pub fn recv_request(&mut self, msg: ControlMessage) -> Result<(), RecvRequestError> {
        if self.state != SessionState::Established {
            // draft §6.3 (Session initialization): SETUP 完了前の前置到着は session を落とさない。
            return Err(RecvRequestError::BeforeSessionEstablished);
        }
        match msg {
            ControlMessage::Subscribe(subscribe) => self.handle_peer_subscribe(subscribe)?,
            ControlMessage::Publish(publish) => {
                self.handle_peer_publish(publish)?;
            }
            ControlMessage::Fetch(fetch) => self.handle_peer_fetch(fetch)?,
            ControlMessage::TrackStatus(track_status) => {
                self.handle_peer_track_status(track_status)?;
            }
            ControlMessage::PublishNamespace(msg) => {
                self.handle_peer_publish_namespace(msg)?;
            }
            ControlMessage::SubscribeNamespace(msg) => {
                self.handle_peer_subscribe_namespace(msg)?;
            }
            ControlMessage::SubscribeTracks(msg) => {
                self.handle_peer_subscribe_tracks(msg)?;
            }
            _ => {
                // draft-ietf-moq-transport-23 §6.3 (Session initialization): bidi stream の
                // 先頭に置けるのは 7 種の request だけであり、それ以外は
                // UNEXPECTED_MESSAGE (0x303) で閉じる (MUST)。
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "unsupported request message in current phase",
                );
                self.fail(err.clone());
                return Err(RecvRequestError::Session(err));
            }
        }
        Ok(())
    }

    /// request stream の終端で PUBLISH 由来 track の受信記録を外す
    ///
    /// publisher 再接続後の同じ Full Track Name の新しい PUBLISH を handoff として
    /// 受理できるようにする。
    pub(crate) fn forget_published_track_for_request(&mut self, request_id: u64) {
        let Some(subscription) = self.subscriptions.get(&request_id) else {
            return;
        };
        if subscription.my_role != TrackRole::Subscriber {
            return;
        }
        let Some(id) = subscription.subscribe_tracks_id else {
            return;
        };
        let namespace = subscription.track_namespace.clone();
        let track_name = subscription.track_name.clone();
        // 同じ Full Track Name の新しい PUBLISH が既に生きている場合は、その記録を
        // 消さない。旧 request の終端だけが記録を消すようにする
        let has_newer = self.subscriptions.values().any(|other| {
            other.request_id != request_id
                && other.my_role == TrackRole::Subscriber
                && other.subscribe_tracks_id == Some(id)
                && other.track_namespace == namespace
                && other.track_name == track_name
                && other.state != SubscriptionState::Terminated
        });
        if has_newer {
            return;
        }
        if let Some(entry) = self.track_subscriptions.get_mut(&id) {
            entry
                .received_published
                .remove(namespace.fields(), &track_name);
        }
    }

    /// bidi request stream の終端 (FIN / RESET_STREAM) を session に通知する
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): request の
    /// cancel / reject はストリーム方向の終端で表現される。`Reset` は request の打ち切り
    /// として即時に `Terminated` 相当へ進め、`SessionEvent::RequestTerminated { reason:
    /// PeerStreamReset }` を発行する。
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) は FIN を
    /// 方向ごとの終端として定義し、cancel とは区別する。そのため FIN の扱いは終端の方向では
    /// なく自側の役割で分岐する。
    ///
    /// - 自側が requester のとき: responder の FIN は「応答とそれに続くメッセージを送り
    ///   終えた」通知なので従来どおり終端する。送信方向を閉じるための
    ///   [`SessionEvent::FinishRequestStream`] も発行する。
    /// - 自側が SUBSCRIBE / FETCH / TRACK_STATUS の responder のとき: FIN は requester がもう
    ///   メッセージを送らないことしか意味せず、request は終端しない。応答の MUST
    ///   (SUBSCRIBE は §3.1 (Subscriptions)、FETCH は §3.2 (Fetch)、
    ///   TRACK_STATUS は §9.12 (TRACK_STATUS)) を果たす送信経路を塞がないよう、
    ///   peer FIN の受信だけを `peer_fin_received` に記録して `Terminated` へは遷移させない。
    ///   自側が送信方向を最後に閉じる時点で `RequestTerminated { reason: PeerStreamFin }` を
    ///   発行する (FETCH は `Session::send_fetch_ok` が送信方向を閉じないため、自側の
    ///   最終メッセージが単独 REQUEST_ERROR のときにだけ終端する)。
    /// - 自側が PUBLISH を送った側 (publisher 役) で `Established` のとき: §3.1 は Established の
    ///   購読の終端手段を subscriber の STOP_SENDING と publisher の PUBLISH_DONE として
    ///   規定するため、subscriber の FIN は購読の終端ではない。PUBLISH_DONE を送る経路を
    ///   塞がないよう終端を遅延させ、PUBLISH_DONE (`fin: true`) の送信時点で終端が確定する。
    /// - 自側が PUBLISH を受けた側 (subscriber 役) のとき: peer publisher の FIN は
    ///   PUBLISH_DONE を送った後の完了通知であるため、従来どおり終端する。
    /// - 自側が PUBLISH を送った側でも `Pending(Publisher)` (REQUEST_OK 未受信) のとき:
    ///   §6.4.2.2 "An endpoint that receives a FIN before all required messages have arrived
    ///   treats the request as failed." に従い、従来どおり終端する。
    ///
    /// 遅延させるかどうかの判定は `Session::defers_peer_fin` に集約する。節番号・規則は
    /// draft 由来であり将来 draft 改定で変わる可能性がある。
    ///
    /// 呼び出し側は後続で `forget_*` を呼んでマップから除去する責務を持つ。
    ///
    /// 不明な `request_id` (既に forget 済みの場合を含む) は `PROTOCOL_VIOLATION` で
    /// session を `Closing` に遷移させる。ただし `request_streams` 未登録のまま
    /// REQUEST_ERROR で拒否した request id (draft-ietf-moq-transport-23 §6.4.2.3 "When an
    /// endpoint rejects a request without performing any application processing, it SHOULD
    /// send a REQUEST_ERROR and FIN the stream." に従う拒否。control GOAWAY 送信後の
    /// GOING_AWAY 拒否 (draft §9.2) も含む) と、終端済み fetch の破棄
    /// (`forget_fetch` が記録する publisher 側・データストリーム終端済みの request id。
    /// 詳細は `rejected_request_ids` のフィールド doc 参照)、および request stream 上の
    /// GOAWAY の deadline 満了で終端した request (`terminate_request_on_goaway_timeout` が
    /// 記録する) のストリームクローズは
    /// 拒否済み・破棄済みのため state を持たず no-op で吸収する。登録済み request への
    /// REQUEST_ERROR (REQUEST_UPDATE 拒否等) のクローズは `request_streams` 経由で処理され、
    /// `RequestTerminated` が発行される。
    /// 終端済み request への 2 回目以降の close 通知は原則 unknown id として
    /// `PROTOCOL_VIOLATION` になるが、`Session::defers_peer_fin` が true を返す経路
    /// (SUBSCRIBE / FETCH / TRACK_STATUS の responder と、PUBLISH を送った側 (publisher 役) の
    /// `Established`) だけは冪等な no-op になる。
    /// 将来 draft が変更される可能性がある。
    pub fn recv_request_stream_closed(
        &mut self,
        request_id: u64,
        end: RequestStreamEnd,
    ) -> Result<(), SessionError> {
        self.clear_control_message_deadline(request_id);
        self.forget_published_track_for_request(request_id);
        // request stream GOAWAY の reset deadline はここでは解除しない。自側が responder の
        // 場合は送信方向がまだ開いており、応答を送るまで reset の必要が残るためである
        // (解除は request の終端が確定した時点、または自側が最後のメッセージを送る経路で
        // 行う。`Session::send_fetch_ok` は送信方向を閉じないため、FETCH responder が
        // peer FIN を受けた場合は deadline が残る)。
        let Some(kind) = self.request_streams.get(&request_id).copied() else {
            // 同じ cancel の RESET_STREAM と STOP_SENDING で 2 回通知された場合は、
            // 1 回目の通知で終端済みのため no-op にする
            if self.terminated_request_streams.contains(&request_id) {
                // PUBLISH_DONE 受信後に malformed track で終端した subscription は、
                // subscription が存続する間、遅延 fill fetch stream を受理するために
                // rejected_request_ids の記録を必要とする。entry がまだ生きている間は残す。
                let keep_rejected_request_id =
                    self.subscriptions
                        .get(&request_id)
                        .is_some_and(|subscription| {
                            subscription.state == SubscriptionState::Terminated
                                && subscription.publish_done.is_none()
                        });
                if !keep_rejected_request_id {
                    self.rejected_request_ids.remove(&request_id);
                }
                self.local_fin_sent.remove(&request_id);
                self.peer_fin_received.remove(&request_id);
                self.clear_request_stream_goaway_deadline(request_id);
                return Ok(());
            }
            // REQUEST_ERROR 拒否済み request id のクローズは通常フローであり
            // (draft §6.4.2.2: bidi の各方向は独立に閉じる。拒否する側は REQUEST_ERROR +
            // FIN を送る (SHOULD, §6.4.2.3) ため peer も自分の送信方向を閉じる)、
            // プロトコル違反ではない。state を持たないため集合から削除して no-op で返す。
            if self.rejected_request_ids.remove(&request_id) {
                // 拒否済み request の stream は既に自側が閉じているため、GOAWAY の reset は
                // 不要になる (request_streams 未登録の id に deadline が残っている場合に備える)
                self.clear_request_stream_goaway_deadline(request_id);
                self.local_fin_sent.remove(&request_id);
                return Ok(());
            }
            let err = SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "bidi request stream close for unknown request id",
            );
            self.fail(err.clone());
            return Err(err);
        };
        // peer FIN を終端として扱わない役割 (`Session::defers_peer_fin`) では、peer FIN の
        // 受信だけを記録して return する (終端の確定は `finish_request_on_fin_exchange` が担う)。
        if matches!(end, RequestStreamEnd::Fin) && self.defers_peer_fin(request_id, kind) {
            self.peer_fin_received.insert(request_id);
            // 自側が既に最終メッセージを送っていれば両方向が閉じたため、request の終端を
            // 確定する。まだ送っていなければ、送信時 (fin: true) に確定する。
            self.finish_request_on_fin_exchange(request_id);
            return Ok(());
        }
        // peer の RESET_STREAM は cancel であり、FIN は自側が requester のときの
        // responder 側の終端である。いずれも request を終端する。3 分岐の dispatch を
        // 1 つの `Result` に集約し、session の fail 処理を 1 箇所に保つ。
        let track_subscription_was_terminated = self
            .track_subscriptions
            .get(&request_id)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Terminated);
        let reason_result = match RequestTable::from_kind(kind) {
            RequestTable::Subscription => self.close_subscription_on_stream_end(request_id, end),
            RequestTable::Fetch => self.close_fetch_on_stream_end(request_id, end),
            RequestTable::TrackStatus => self.close_track_status_on_stream_end(request_id, end),
            RequestTable::PublishNamespace => {
                self.close_publish_namespace_on_stream_end(request_id, end)
            }
            RequestTable::NamespaceSubscription => {
                self.close_namespace_subscription_on_stream_end(request_id, end)
            }
            RequestTable::TrackSubscription => {
                self.close_track_subscription_on_stream_end(request_id, end)
            }
        };
        let reason = match reason_result {
            Ok(reason) => reason,
            Err(err) => {
                self.fail(err.clone());
                return Err(err);
            }
        };
        // request の終端が確定したため request stream GOAWAY の reset は不要になる。自側が
        // responder で peer FIN を受けただけの場合は上で return しており、送信方向がまだ
        // 開いているため deadline は維持する (自側が最後のメッセージを送る時点で解除する)。
        self.clear_request_stream_goaway_deadline(request_id);
        // draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure): "A FIN sent
        // by the responder after its response and any subsequent messages for the request
        // signals that the request is complete; if it has not already done so, the requester
        // SHOULD then send a FIN on its direction, gracefully closing the stream."
        // requester 側で responder の FIN を受けたら、送信方向を閉じるよう I/O 層へ依頼する。
        // 実際に FIN するかは I/O 層が判断する (既に FIN 済みなら no-op)。
        if matches!(end, RequestStreamEnd::Fin) && self.is_local_requester(request_id, kind) {
            self.events
                .push_back(SessionEvent::FinishRequestStream { request_id });
        }
        if matches!(kind, RequestKind::SubscribeTracks) && !track_subscription_was_terminated {
            self.emit_subscribe_tracks_terminated(request_id);
        }
        self.terminated_request_streams.insert(request_id);
        self.events.push_back(SessionEvent::RequestTerminated {
            request_id,
            kind,
            reason,
        });
        Ok(())
    }

    /// bidi request stream の両方向が FIN で閉じた時点で request の終端を確定する
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) の FIN は
    /// 方向ごとの終端であり、cancel (§6.4.2.3 (Request Cancellation and Rejection)) とは
    /// 区別される。自側が SUBSCRIBE / FETCH / TRACK_STATUS の responder、または PUBLISH を
    /// 送った側 (publisher 役) で `Established` のときは peer の FIN を受信しても送信経路を
    /// 塞がないよう request を終端しないため、終端は「peer FIN を受信済み」と「自側が
    /// 最終メッセージを送信済み」の両方が揃った時点で確定する。呼び出し側は先に
    /// `peer_fin_received` または `local_fin_sent` へ `request_id` を記録してから本関数を
    /// 呼ぶこと。
    ///
    /// 両方が揃っていなければ何もしない (request は継続中で、後から届く peer の
    /// FIN / RESET_STREAM で従来どおり終端する)。両方が揃ったときに発行する
    /// `SessionEvent::RequestTerminated` の理由は `TerminationReason::PeerStreamFin` である。
    ///
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn finish_request_on_fin_exchange(&mut self, request_id: u64) {
        if !(self.peer_fin_received.contains(&request_id)
            && self.local_fin_sent.contains(&request_id))
        {
            return;
        }
        self.peer_fin_received.remove(&request_id);
        self.local_fin_sent.remove(&request_id);
        // request が終端したため request stream GOAWAY の reset は不要になる
        self.clear_request_stream_goaway_deadline(request_id);
        // `peer_fin_received` への記録は `request_streams` に entry がある request にしか
        // 行われず、両集合と `request_streams` は常に同時に除去されるため entry は必ずある。
        let kind = self
            .request_streams
            .remove(&request_id)
            .expect("peer_fin_received implies a request_streams entry");
        // 両方向の FIN で request が完了したため、未応答の REQUEST_UPDATE と
        // MAX_REQUEST_UPDATES のクレジットを解放する。正常な応答順序なら未応答の更新は
        // 残っていないが、最終メッセージ送信後に届いた更新をアプリが応答していない場合の
        // 取りこぼしを残さない (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE))。
        self.release_request_update_state(request_id);
        // namespace 系 request は state を Terminated に揃える (subscription / fetch /
        // track_status は個別の終端経路で遷移済み)。
        if let Some(entry) = self.publish_namespaces.get_mut(&request_id) {
            entry.state = NamespaceRequestState::Terminated;
        } else if let Some(entry) = self.namespace_subscriptions.get_mut(&request_id) {
            entry.state = NamespaceRequestState::Terminated;
        } else if let Some(entry) = self.track_subscriptions.get_mut(&request_id) {
            entry.state = NamespaceRequestState::Terminated;
        }
        self.events.push_back(SessionEvent::RequestTerminated {
            request_id,
            kind,
            reason: TerminationReason::PeerStreamFin,
        });
        self.terminated_request_streams.insert(request_id);
    }

    /// 自側が送信方向を最終メッセージとともに FIN で閉じたことを記録する
    ///
    /// `fin: true` で最終メッセージ (PUBLISH_DONE / 単独 REQUEST_ERROR / TRACK_STATUS_OK) を
    /// 送る経路から呼ぶ。既に peer の FIN を受信済みなら、この時点で request の終端が確定し
    /// `SessionEvent::RequestTerminated { reason: PeerStreamFin }` が発行される
    /// ([`Session::finish_request_on_fin_exchange`])。
    ///
    /// 呼び出し側は、その API 呼び出しで当該 request に積むイベント (最終メッセージの
    /// `SendOnStream` と、それに伴う `ResetDataStream`) をすべて push した後に呼ぶこと。
    /// `RequestTerminated` を当該 request の最後のイベントにし、アプリが終端を観測した後に
    /// 最終メッセージの送信や data stream の reset を指示されないようにするためである。
    pub(super) fn mark_send_direction_closed_with_fin(&mut self, request_id: u64) {
        self.local_fin_sent.insert(request_id);
        self.finish_request_on_fin_exchange(request_id);
    }

    /// 自側がその request の requester (要求を開始した側) かどうかを返す
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) の
    /// 「requester は FIN を返す SHOULD」を適用する対象かを判定するために使う。
    /// 継続中の request が対象であり、既に `forget` 済みの request は判定できないため false を
    /// 返す (その場合 I/O 層は既に stream を閉じている)。
    ///
    /// PUBLISH 起点の subscription は対象外とする。publisher は購読の終了時に PUBLISH_DONE を
    /// 送ってから FIN する必要があり (同節 "the publisher of an Established subscription MUST
    /// send PUBLISH_DONE, before sending a FIN")、responder の FIN を受けた時点で送信方向を
    /// 閉じると PUBLISH_DONE を送れなくなるためである。実際に PUBLISH_DONE と共に FIN する
    /// (`send_publish_done` の `fin`)。
    fn is_local_requester(&self, request_id: u64, kind: RequestKind) -> bool {
        match RequestTable::from_kind(kind) {
            // SUBSCRIBE は subscriber が要求を開始した側である
            // (draft-ietf-moq-transport-23 §3.1 (Subscriptions))。
            RequestTable::Subscription => match kind {
                RequestKind::Subscribe => self
                    .subscriptions
                    .get(&request_id)
                    .is_some_and(|s| s.my_role == TrackRole::Subscriber),
                _ => false,
            },
            // FETCH は subscriber 役が要求を開始した側である
            // (draft-ietf-moq-transport-23 §9.11 (FETCH))。
            RequestTable::Fetch => self
                .fetches
                .get(&request_id)
                .is_some_and(|f| f.my_role == TrackRole::Subscriber),
            // TRACK_STATUS は自側が要求を送った側 (Subscriber) のときだけ requester である
            // (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))。peer から受けた要求に
            // 応答する側 (Publisher) は responder なので、peer FIN で送信方向を閉じない
            // (§6.4.2.2 (Graceful Request Stream Closure) の FIN は方向ごとの終端)。
            RequestTable::TrackStatus => self
                .track_status_requests
                .get(&request_id)
                .is_some_and(|e| e.my_role == TrackRole::Subscriber),
            // PUBLISH_NAMESPACE は publisher が要求を開始する (§9.13)
            RequestTable::PublishNamespace => self
                .publish_namespaces
                .get(&request_id)
                .is_some_and(|e| e.my_role == TrackRole::Publisher),
            // SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS は subscriber が要求を開始する
            // (§9.14 / §9.17)
            RequestTable::NamespaceSubscription => self
                .namespace_subscriptions
                .get(&request_id)
                .is_some_and(|e| e.my_role == TrackRole::Subscriber),
            RequestTable::TrackSubscription => self
                .track_subscriptions
                .get(&request_id)
                .is_some_and(|e| e.my_role == TrackRole::Subscriber),
        }
    }

    /// 自側がその request の受信側 (responder) かどうかを返す
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "Only the receiver of a request can send
    /// GOAWAY on its request stream." の判定に使う。request の送信側 (initiator) は
    /// SUBSCRIBE / FETCH / TRACK_STATUS が subscriber (§9.6 / §9.11 / §9.12)、PUBLISH が
    /// publisher (§9.8) である。したがって client / server の `Role` や `TrackRole` 単独では
    /// 決まらず、request 種別と initiator の組で決まる。
    ///
    /// 継続中の request のみ判定できる。`forget` 済みなど自側 state に該当 request が
    /// 無い場合は `None` を返す。
    pub(super) fn is_request_receiver(&self, request_id: u64) -> Option<bool> {
        if let Some(subscription) = self.subscriptions.get(&request_id) {
            // SUBSCRIBE は subscriber、PUBLISH は publisher が request を開始した側である。
            // `Subscription::is_initiator_self` が true なら自側が request の送信側になる。
            // 例: 自側が受けた SUBSCRIBE は initiator=Subscriber / my_role=Publisher で受信側、
            // 自側が受けた PUBLISH は initiator=Publisher / my_role=Subscriber で受信側になる。
            return Some(!subscription.is_initiator_self());
        }
        // FETCH / TRACK_STATUS は subscriber が要求を開始する (§9.11 / §9.12)。
        // 自側が publisher なら request の受信側である。
        if let Some(fetch) = self.fetches.get(&request_id) {
            return Some(fetch.my_role == TrackRole::Publisher);
        }
        if let Some(entry) = self.track_status_requests.get(&request_id) {
            return Some(entry.my_role == TrackRole::Publisher);
        }
        // namespace 系は要求種別ごとに initiator の役割が異なる
        if let Some(entry) = self.publish_namespaces.get(&request_id) {
            return Some(entry.my_role == TrackRole::Subscriber);
        }
        if let Some(entry) = self.namespace_subscriptions.get(&request_id) {
            return Some(entry.my_role == TrackRole::Publisher);
        }
        self.track_subscriptions
            .get(&request_id)
            .map(|entry| entry.my_role == TrackRole::Publisher)
    }

    /// 遅延して届く data stream を破棄対象として扱う request かを返す
    ///
    /// request stream は方向ごとに独立に閉じるため (draft-ietf-moq-transport-23 §6.4.2.2
    /// (Graceful Request Stream Closure))、自側が request stream の送信方向を reset しても
    /// peer が開いた data stream は正当に届く。対象は次のいずれかである。
    ///
    /// - ローカル終端済み (`rejected_request_ids` に記録済み) の request
    /// - 自側が request stream の GOAWAY を送った request (`GoawayState::request_stream_sent`)。
    ///   `rejected_request_ids` は通常の malformed 終端では close 通知の処理で消えるが、
    ///   drain 中に malformed で終端した subscription では close 後も記録が残る場合がある
    ///   (詳細はフィールド doc 参照)。data stream は別 stream であり到着順に保証がないため、
    ///   こちらも併せて見る
    ///
    /// FETCH 応答 data stream は `IncomingDataStream::Discarded` として登録し、以後の受信・
    /// 終端を no-op で吸収する。fill fetch stream は subscription への帰属を保ったまま受理し
    /// (破棄対象の保持集合へ移るのはアプリが subscription を破棄した時点)、終端通知は
    /// 破棄後も no-op で吸収する。
    pub(super) fn tolerates_late_data_stream(&self, request_id: u64) -> bool {
        self.rejected_request_ids.contains(&request_id)
            || self.goaway.request_stream_sent.contains(&request_id)
            || self
                .fetch_error_late_streams
                .get(&request_id)
                .is_some_and(|timer| !timer.expired)
    }

    /// 終端通知に載せる request 種別を決める
    ///
    /// `request_streams` の記録 (SUBSCRIBE 起点と PUBLISH 起点の区別) を優先し、記録が無ければ
    /// SUBSCRIBE 起点として扱う。`terminate_request_on_goaway_timeout` /
    /// `terminate_malformed_track` は「非終端の subscription は `request_streams` に entry を持つ」
    /// 不変条件の下で呼ばれるため、fallback は防御コードである (不変条件は
    /// `close_subscription_on_stream_end` / `forget_subscription` / `recv_request_stream_closed` /
    /// `terminate_malformed_track` が保つ)。
    pub(super) fn request_kind_for_termination(&self, request_id: u64) -> RequestKind {
        self.request_streams
            .get(&request_id)
            .copied()
            .unwrap_or(RequestKind::Subscribe)
    }

    /// ローカル終端済み (`rejected_request_ids` に記録済み) の request かを返す
    ///
    /// GOAWAY の deadline 満了や malformed 終端で送信方向を reset した request には、
    /// peer が reset を観測する前に送った応答・通知が遅延して届く。各ハンドラは本関数で判定し、
    /// true なら MUST 検証を済ませた後に状態遷移とイベント発行を行わず `Ok` を返す。
    /// drain 中に malformed で終端した subscription は、close 後も記録が残る場合があるため
    /// (詳細は `rejected_request_ids` の doc 参照)、close 後に届いた in-flight メッセージも
    /// 同様に no-op で受理する。
    pub(super) fn is_locally_terminated_request(&self, request_id: u64) -> bool {
        self.rejected_request_ids.contains(&request_id)
    }

    /// peer REQUEST_ERROR の Error Details にある REDIRECT の MUST を検証する
    ///
    /// - draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT): "An endpoint that receives a
    ///   REQUEST_ERROR with Error Code REDIRECT and no REDIRECT Error Detail MUST close the
    ///   session with MALFORMED_MESSAGE."
    /// - 同節: "If a server receives a Redirect with a non-zero Connect URI Length it MUST
    ///   close the session with ROLE_VIOLATION."
    ///
    /// namespace-scoped request への REDIRECT では Track Name が空であることを検証し、
    /// 空でなければ `INVALID_FIELD` で閉じる (§9.4.2.1 (REDIRECT))。track-scoped request
    /// では空の Track Name を `PROTOCOL_VIOLATION` で拒否する (§2.4.1 (Track Naming))。
    /// request 種別が追跡されていない場合は Track Name を検証しない。
    ///
    /// 適用されない Error Code の Detail は無視する (draft-ietf-moq-transport-23 §9.4.2)。
    /// この検証は request の state に依存しないため、応答を通常処理する経路と、応答を吸収する
    /// 経路の両方から呼ぶ。decode 済みメッセージを直接受け取る API 経路でも、ワイヤの decode が
    /// 検出するのと同じ不正 (必須 Detail の欠落) をここで検出する。
    /// Connect URI の role 違反は `SESSION_ROLE_VIOLATION` で閉じる。
    /// 節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    fn validate_peer_redirect(
        &mut self,
        err: &RequestError,
        kind: Option<RequestTable>,
    ) -> Result<(), SessionError> {
        if err.error_code != REQUEST_REDIRECT {
            return Ok(());
        }
        if err.error_details.redirect().is_none() {
            let e = SessionError::new(
                SESSION_MALFORMED_MESSAGE,
                "REQUEST_ERROR with REDIRECT error code has no REDIRECT error detail",
            );
            self.fail(e.clone());
            return Err(e);
        }
        if self.role == Role::Server
            && let Some(redirect) = err.error_details.redirect()
            && !redirect.connect_uri.is_empty()
        {
            // draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT): "If a server receives a
            // Redirect with a non-zero Connect URI Length it MUST close the session with
            // ROLE_VIOLATION."
            let e = SessionError::new(
                SESSION_ROLE_VIOLATION,
                "server received redirect with non-zero connect URI length",
            );
            self.fail(e.clone());
            return Err(e);
        }
        // draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT): namespace-scoped request の
        // Redirect target は Track Name が空でなければならず、空でなければ INVALID_FIELD。
        // track-scoped request では §2.4.1 (Track Naming) により 1 バイト以上必要である。
        // 追跡されていない request では種別が取れないため Track Name を検証しない。
        if let Some(kind) = kind
            && let Some(redirect) = err.error_details.redirect()
        {
            if kind.is_namespace_scoped() {
                if !redirect.track_name.is_empty() {
                    let e = SessionError::new(
                        SESSION_INVALID_FIELD,
                        "namespace-scoped request redirect track name must be empty",
                    );
                    self.fail(e.clone());
                    return Err(e);
                }
            } else if let Err(e) = crate::message::common::validate_track_name(&redirect.track_name)
            {
                let e = session_error_from_message(&e, SESSION_PROTOCOL_VIOLATION);
                self.fail(e.clone());
                return Err(e);
            }
        }
        Ok(())
    }

    /// peer FIN の受信で request を終端せず、両方向の FIN が揃うまで遅延させるかを返す
    ///
    /// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) の FIN は
    /// 方向ごとの終端であり cancel (§6.4.2.3 (Request Cancellation and Rejection)) ではない。
    /// §3.1 (Subscriptions) は Established の購読の終端手段を subscriber の STOP_SENDING と
    /// publisher の PUBLISH_DONE として規定するため、自側がまだ終端メッセージを送っていない
    /// 役割では peer FIN で request を終端しない。終端の確定は
    /// [`Session::finish_request_on_fin_exchange`] が担う。
    ///
    /// - SUBSCRIBE / FETCH / TRACK_STATUS の responder は、応答の MUST
    ///   (SUBSCRIBE は §3.1、FETCH は §3.2 (Fetch)、
    ///   TRACK_STATUS は §9.12 (TRACK_STATUS)) を送る経路を塞がないよう遅延させる
    /// - PUBLISH を送った側 (publisher 役) は、自側の最終メッセージである PUBLISH_DONE を
    ///   送るまで遅延させる。`Session::is_local_requester` は `RequestKind::Publish` で常に
    ///   false を返すため responder 判定では publisher 役と subscriber 役を区別できない。
    ///   そのため `Subscription::initiator` と `Subscription::my_role` を明示的に見る。
    ///   `Pending(Publisher)` (PUBLISH_OK 未受信) は要求が未完のため遅延させない。
    ///   §9.9 (PUBLISH_DONE) の MUST NOT により open 中の outgoing stream がある間は
    ///   PUBLISH_DONE を保留するため、購読が `Terminated` でも保留が残っている間は
    ///   終端させない (先に終端するとアプリが購読を破棄でき、§9.5.1 (Updating Subscriptions) の
    ///   MUST を果たせない)
    ///
    /// 次の場合は遅延させない。
    ///
    /// - 自側が PUBLISH を受けた側 (subscriber 役): peer publisher の FIN は PUBLISH_DONE を
    ///   送った後の完了通知である
    /// - PUBLISH を送った側でも `Pending(Publisher)` (REQUEST_OK 未受信): §6.4.2.2 "An
    ///   endpoint that receives a FIN before all required messages have arrived treats the
    ///   request as failed." に従い、要求が未完のまま終端する
    fn defers_peer_fin(&self, request_id: u64, kind: RequestKind) -> bool {
        match RequestTable::from_kind(kind) {
            RequestTable::Subscription => match kind {
                RequestKind::Subscribe => !self.is_local_requester(request_id, kind),
                // PUBLISH 起点で自側が PUBLISH を送った側だけを遅延させる。PUBLISH を受けた側
                // (subscriber 役) は `my_role` が Subscriber になるため該当しない。
                // state は `Pending(Publisher)` (要求未完) だけを除外する: `Terminated` でも
                // PUBLISH_DONE を保留している間は自側の最終メッセージが未送信であるため
                // (§9.9 の MUST NOT による保留)、終端させない。
                RequestKind::Publish => self.subscriptions.get(&request_id).is_some_and(|s| {
                    s.state != SubscriptionState::Pending
                        && s.initiator == SubscriptionInitiator::Publisher
                        && s.my_role == TrackRole::Publisher
                        && !self.local_fin_sent.contains(&request_id)
                }),
                _ => false,
            },
            RequestTable::Fetch
            | RequestTable::TrackStatus
            | RequestTable::PublishNamespace
            | RequestTable::NamespaceSubscription
            | RequestTable::TrackSubscription => !self.is_local_requester(request_id, kind),
        }
    }

    /// 既存 bidi request stream 上の応答メッセージを受信する
    ///
    /// `request_id` は I/O 層が bidi stream に紐付けて記憶した値。
    ///
    /// 引数は decode 済みの [`ControlMessage`] である。wire 経路では
    /// `ControlMessage::decode` が各メッセージのパラメータスコープを検証するが、
    /// decode 済みメッセージを直接受け取るこの API では decode 層を経ないため、
    /// session 層の各ハンドラが同じスコープ検証を行う (draft-ietf-moq-transport-23
    /// §9.19.1 (Parameter Scope) の MUST: 許可外のパラメータは INVALID_PARAMETER で
    /// セッションを閉じる)。手組みのメッセージを渡しても MUST 違反が素通りしない。
    ///
    /// REQUEST_UPDATE に含まれる AUTHORIZATION_TOKEN のうち、構造は正しいが内容が不正な
    /// もの (同一 (Token Type, Token Value) の重複) は、セッションを閉じずに REQUEST_ERROR
    /// (MALFORMED_AUTH_TOKEN) でメッセージ単位に拒否する (draft-ietf-moq-transport-23
    /// §8.9 (Authorization Token Compression))。request stream の先頭メッセージは
    /// [`Session::recv_request`] が同じ検証を行う。
    ///
    /// ローカル終端済みの request (拒否した request、または request stream 上の GOAWAY の
    /// deadline 満了で終端した request) へ遅延して届く peer メッセージは peer の違反ではない。
    /// request stream は方向ごとに独立に閉じるため (draft-ietf-moq-transport-23 §6.4.2.2
    /// (Graceful Request Stream Closure))、自側が送信方向を `RESET_STREAM` しても peer の
    /// 送信方向は開いたままで、peer が GOAWAY / reset を観測する前に送ったメッセージは正当に届く。
    ///
    /// state テーブルに記録が残っている request へのメッセージは、各ハンドラがそのメッセージに
    /// 該当する MUST 検証 (送信者、パラメータ、Track Alias、Track Properties 等) を済ませた
    /// うえで状態遷移せず受理する (`Session::is_locally_terminated_request`)。
    ///
    /// state テーブルから既に破棄された request (`forget_*` 後) へのメッセージは、検証に必要な
    /// request 種別と状態が失われているため受理しない。`forget_fetch` 後の REQUEST_UPDATE を
    /// 違反として扱う既存契約と揃える。したがってアプリは、遅延メッセージの到着が止まってから
    /// `forget_*` を呼ぶこと (peer の close 通知は `recv_request_stream_closed` が no-op で
    /// 吸収するため、終端の完了はイベントとして通知されない)。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn recv_stream_message(
        &mut self,
        request_id: u64,
        msg: ControlMessage,
    ) -> Result<(), SessionError> {
        if self.state != SessionState::Established {
            // draft-ietf-moq-transport-23 §6.3 (Session initialization): SETUP 交換前の応答は
            // 順序違反であり UNEXPECTED_MESSAGE (0x303)。
            let err = SessionError::new(
                SESSION_UNEXPECTED_MESSAGE,
                "response received before session established",
            );
            self.fail(err.clone());
            return Err(err);
        }
        let result = match msg {
            ControlMessage::SubscribeOk(ok) => self.handle_peer_subscribe_ok(request_id, ok),
            ControlMessage::RequestError(err) => self.handle_peer_request_error(request_id, err),
            ControlMessage::RequestUpdate(update) => {
                self.handle_peer_request_update(request_id, update)
            }
            ControlMessage::RequestOk(ok) => self.handle_peer_request_ok(request_id, ok),
            ControlMessage::PublishDone(done) => self.handle_peer_publish_done(request_id, done),
            ControlMessage::PublishStateNotify(notify) => {
                self.handle_peer_publish_state_notify(request_id, notify)
            }
            ControlMessage::Publish(_) => {
                // draft-ietf-moq-transport-23 §9 Table 5: PUBLISH (0x1D) は Request, First。
                // Messages marked "First" MUST be the first message on a new request stream.
                // 既存 bidi stream 上の PUBLISH はプロトコル違反。
                // draft-ietf-moq-transport-23 §9 Table 5: "First" のメッセージを既存 bidi
                // stream 上で受信した場合は UNEXPECTED_MESSAGE (0x303)。
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "PUBLISH MUST be the first message on a new request stream (draft §9 Table 5)",
                );
                self.fail(err.clone());
                Err(err)
            }
            ControlMessage::Goaway(g) => self.handle_peer_goaway_on_request_stream(request_id, g),
            ControlMessage::Namespace(m) => self.handle_peer_namespace(request_id, m),
            ControlMessage::NamespaceDone(m) => self.handle_peer_namespace_done(request_id, m),
            ControlMessage::PublishSkipped(m) => self.handle_peer_publish_skipped(request_id, m),
            // ここに落ちるのは、request stream 上で受信してはならない型である。Table 5 で
            // "First" を持つ型 (SUBSCRIBE / PUBLISH / FETCH / TRACK_STATUS /
            // PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS) が 2 通目以降に
            // 届くのは同表の注記 ("Messages marked "First" MUST be the first message on a new
            // request stream.") に反し、応答専用の型 (NAMESPACE / NAMESPACE_DONE /
            // PUBLISH_SKIPPED) は応答先の request を持たないため、いずれも UNEXPECTED_MESSAGE
            // でセッションを閉じる。
            _ => {
                // draft-ietf-moq-transport-23 §9 Table 5 の "First" を持つ型と、応答専用の型を
                // 既存 request stream 上で受信した場合は UNEXPECTED_MESSAGE (0x303)。
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "unsupported stream message in current phase",
                );
                self.fail(err.clone());
                Err(err)
            }
        };
        // 受信メッセージの検証違反はセッション終了を伴う。各ハンドラは原因の分類だけを
        // 返し、`fail` の呼び出しをここへ集約する (`fail` は Closing 以降 no-op)。
        if let Err(err) = &result {
            self.fail(err.clone());
        }
        result
    }

    /// REQUEST_OK を送信する
    ///
    /// draft §9.5 (REQUEST_UPDATE): "The receiver of a REQUEST_UPDATE MUST respond with
    /// exactly one REQUEST_UPDATE_OK or REQUEST_UPDATE_ERROR message ..." のため、REQUEST_UPDATE への応答は
    /// それを送った側ではなく受信した側が送る。subscription の初回応答 (SUBSCRIBE_OK /
    /// PUBLISH_OK) を送れるのは responder だけだが、REQUEST_UPDATE への応答は受信側が送るため、
    /// PUBLISH 起点 subscription の publisher (initiator) も peer subscriber の
    /// REQUEST_UPDATE に応答できる ("A subscriber can also send REQUEST_UPDATE to modify
    /// parameters of a subscription established with PUBLISH.")。
    /// なお outstanding な REQUEST_UPDATE との対応付けは検証しないため、REQUEST_UPDATE を
    /// 受信していない購読に対して呼ぶことは想定しない。
    ///
    /// draft §9.3 (REQUEST_OK): REQUEST_OK は PUBLISH / FETCH / REQUEST_UPDATE / TRACK_STATUS /
    /// SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS / PUBLISH_NAMESPACE への成功応答として送信される。
    /// FETCH の初回成功応答も REQUEST_OK (別名 FETCH_OK) だが、応答範囲の終端を要求と
    /// LARGEST_OBJECT から導出する必要があるため [`send_fetch_ok`](Self::send_fetch_ok) を使う。
    /// `RequestTable::Fetch` 分岐は FETCH 確立後 (FetchState::Established) の
    /// REQUEST_UPDATE_OK 経路 (draft §9.5 (REQUEST_UPDATE): FETCH を REQUEST_UPDATE 対象に
    /// 含め、応答を REQUEST_OK / REQUEST_ERROR と規定) だけを扱う。
    ///
    /// subscription では「未応答の REQUEST_UPDATE グループの先頭を 1 つ適用して
    /// REQUEST_UPDATE_OK を返す」ことを意味する。REQUEST_UPDATE 1 通につき 1 回、
    /// 受信順に呼ぶこと。どのイベントへの応答を意図していても適用対象は常に先頭グループに
    /// なる (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "REQUEST_UPDATE_OKs MUST be
    /// returned in the order the REQUEST_UPDATEs were received.")。受信時に拒否を決めた
    /// 更新はアプリへ通知しないため、先行グループの OK を送った直後に、キューに残っている
    /// 拒否の REQUEST_ERROR が自動送出される。
    ///
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn send_request_ok(
        &mut self,
        request_id: u64,
        mut parameters: MessageParameters,
        mut track_properties: TrackProperties,
    ) -> Result<(), SessionError> {
        self.require_established()?;

        let table = self.locate_request(request_id);

        // request_id 未発見は先に検出し、track_properties 検証より優先する
        if table.is_none() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "request_id not found for send_request_ok",
            ));
        }

        // draft §9.3 (REQUEST_OK): TRACK_STATUS_OK 以外の context では
        // TrackProperties は空でなければならない。
        // 将来 draft 改版で context 別許可が変更される可能性がある。
        if !matches!(table, Some(RequestTable::TrackStatus)) && !track_properties.is_empty() {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "REQUEST_OK track_properties must be empty in this context",
            ));
        }

        // draft §9.19.1 (Parameter Scope): context 別の許可パラメータ集合で
        // 検証する。Subscription context は send_ok_for_subscription で検証する。
        let context_allowed = match table {
            Some(RequestTable::TrackStatus) => Some((
                TRACK_STATUS_OK_ALLOWED_PARAMS,
                "REQUEST_OK (track_status) parameter not allowed in this context",
            )),
            Some(RequestTable::Fetch) => Some((
                REQUEST_UPDATE_OK_ALLOWED_PARAMS,
                "REQUEST_OK (request_update for fetch) parameter not allowed",
            )),
            Some(RequestTable::PublishNamespace)
            | Some(RequestTable::NamespaceSubscription)
            | Some(RequestTable::TrackSubscription) => Some((
                crate::message::NAMESPACE_INITIAL_OK_ALLOWED_PARAMS,
                "REQUEST_OK parameter not allowed in this namespace request context",
            )),
            Some(RequestTable::Subscription) => None,
            None => unreachable!("table.is_none() checked above"),
        };
        if let Some((allowed, message)) = context_allowed
            && parameters.validate_scope(allowed).is_err()
        {
            return Err(SessionError::new(SESSION_PROTOCOL_VIOLATION, message));
        }
        // draft-ietf-moq-transport-23 §3.3.2 (Range Filters): Range Filter を載せられるのは
        // SUBSCRIBE / FETCH / REQUEST_UPDATE のみ。REQUEST_OK 系
        // (PUBLISH_OK / REQUEST_UPDATE_OK 等) は上の context 別スコープ検証で既に
        // 弾かれているか、そもそも Range Filter を含まないため `has_range_filters()`
        // が false になり実質 no-op になる。context 判定は追加しない。
        self.validate_outgoing_range_filters(&parameters)?;

        let mut fin = false;
        match table {
            Some(RequestTable::Subscription) => {
                // 先頭が拒否待ちグループだった場合、REQUEST_ERROR の送出まで済んでいる。
                // ここで REQUEST_OK を積むと応答が 2 通になり、受信順の MUST にも反する。
                if self.send_ok_for_subscription(request_id, &mut parameters)?
                    == SubscriptionOkResponse::Rejected
                {
                    return Ok(());
                }
            }
            Some(RequestTable::Fetch) => self.send_ok_for_fetch(request_id, &mut parameters)?,
            Some(RequestTable::PublishNamespace)
            | Some(RequestTable::NamespaceSubscription)
            | Some(RequestTable::TrackSubscription) => {
                self.send_ok_for_namespace_request(request_id)?;
            }
            Some(RequestTable::TrackStatus) => {
                track_properties =
                    self.send_ok_for_track_status(request_id, &mut parameters, track_properties)?;
                // draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS): "The bidi stream is closed
                // with a FIN after TRACK_STATUS_OK or TRACK_STATUS_ERROR are sent."
                fin = true;
            }
            None => unreachable!("table.is_none() checked above"),
        }
        let msg = ControlMessage::RequestOk(RequestOk {
            parameters,
            track_properties,
        });
        // draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): 応答送信で peer クレジット回復
        self.restore_incoming_request_update_credit(request_id);
        // TRACK_STATUS_OK を FIN 付きで送った後は reset する理由が無いため、
        // request stream GOAWAY の reset deadline を解除する (send_request_error の FIN 分岐と
        // 同じ契約。解除しないと deadline 満了で `ResetRequestStream` と
        // `RequestTerminated { reason: GoawayTimeout }` が誤って発行され、
        // 応答済みの request が自側 reset で終端したと報告されてしまう
        // (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS) の FIN 規則)
        if fin {
            self.clear_request_stream_goaway_deadline(request_id);
        }
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            fin,
        }); // 送信方向の終端の記録は SendOnStream を積んだ後に行う。peer の FIN を受信済みなら
        // REQUEST_UPDATE_OK の後に fill fetch stream を開く指示を積む。OK より先に
        // OpenFillFetchStream を積むと、自側が pre-OK の fill 到着を作ってしまう。
        self.flush_pending_fill_open();
        // ここで RequestTerminated が積まれ、最終メッセージより後になる
        if fin {
            self.mark_send_direction_closed_with_fin(request_id);
        }
        // 受信時に拒否を決めてキューへ積んだ更新は、先行グループの OK を積んだ後で
        // REQUEST_ERROR を送る (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) の
        // 応答順序)。FETCH / TRACK_STATUS は未応答キューを持たないため対象外である。
        if matches!(table, Some(RequestTable::Subscription)) {
            self.flush_deferred_update_rejections(request_id)?;
        }
        Ok(())
    }

    /// REQUEST_ERROR を応答送信する
    ///
    /// draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR): request 種別ごとに状態遷移が異なる。
    /// - subscription: 初回 request 失敗時は Pending → Terminated、
    ///   REQUEST_UPDATE 失敗時は Established → Terminated に遷移し、
    ///   PUBLISH_DONE(UPDATE_FAILED) を自動送信する
    ///   (draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions))。
    ///   ワイヤ順序は REQUEST_ERROR → PUBLISH_DONE で、open 中の outgoing subgroup
    ///   stream がある場合は §9.9 の MUST NOT に従い保留し全 stream 終端後に自動送信する。
    /// - fetch: 初回 request 失敗時は Pending → Terminated。
    ///   REQUEST_UPDATE 失敗時も `Established` → `Terminated` に遷移し、対応する
    ///   outgoing FETCH data stream に対して `SessionEvent::ResetDataStream` を自動発行する
    ///   (draft §9.5.1: "When a REQUEST_UPDATE fails for a FETCH, the publisher MUST reset
    ///   the FETCH data stream." (MUST))。ワイヤ順序は REQUEST_ERROR (bidi) →
    ///   RESET_STREAM (uni data)。error code は §12.5 (Stream Reset Error Codes) の
    ///   `CANCELLED` (0x1)。自動 reset により outgoing_fetch から stream エントリが除去され、
    ///   `data_stream_finished` が立つため終端通知なしでも `forget_fetch` が可能になる
    ///   (draft §3.2.4 の "A FETCH_ERROR indicates that both endpoints can immediately
    ///   remove state." の破棄許可を行使する)。
    ///
    /// draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions): REQUEST_UPDATE 失敗時、
    /// SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS / PUBLISH_NAMESPACE では
    /// responder が bidi ストリームを閉じなければならない (MUST)。
    /// subscription の残存 outgoing subgroup stream の FIN / RESET も含め、
    /// これらの I/O 操作はアプリケーション層が本関数呼び出し後に行うこと
    /// (FETCH の data stream reset は上記のとおり Session が自動発行する)。
    ///
    /// subscription の REQUEST_UPDATE 失敗応答時は、PUBLISH_DONE (UPDATE_FAILED) を
    /// §9.9 (PUBLISH_DONE) の MUST NOT (全 stream を閉じるまで送ってはならない) に
    /// 従い、open 中の outgoing data stream (subgroup / fill fetch) がある場合は保留し、
    /// 全 stream 終端後 (`send_data_stream_closed` / `reset_outgoing_data_stream` /
    /// `recv_data_stream_stop_sending`) に自動送信する。
    /// つまり **REQUEST_UPDATE 失敗応答後は全 stream を閉じること** (§9.5.1 の MUST)。
    /// また、保留 PUBLISH_DONE が push されるまで bidi request stream を閉じないこと
    /// (§9.9 の "A publisher sends a PUBLISH_DONE message as the final message before
    /// closing the subscription's bidi stream"。遅延により REQUEST_ERROR から時間が空く)。
    /// ただし PUBLISH 起点の Established subscriber は publisher からの REQUEST_UPDATE を
    /// REQUEST_ERROR で拒否でき、PUBLISH_DONE を送らずに REQUEST_ERROR 単独で FIN する。
    /// この経路は未応答の REQUEST_UPDATE がちょうど 1 グループで、先頭が自動拒否グループでは
    /// ない場合にだけ受け付ける。条件を満たさない呼び出しはローカル API の誤用として
    /// `PROTOCOL_VIOLATION` を返し、セッション状態を変更しない。
    /// subscriber 側は REQUEST_UPDATE 失敗応答の REQUEST_ERROR 受信で
    /// `handle_err_for_subscription` が `Terminated` に遷移させ (draft §3.1.2 の
    /// REQUEST_ERROR 受信で subscription state を終える帰結)、遷移後の
    /// `send_request_update` は Established 要求のためエラーを返す
    /// (再 REQUEST_UPDATE の窓は閉じている)。
    ///
    /// ローカル専用コード (`SESSION_LOCAL_FILTER_MISMATCH` / `SESSION_LOCAL_DATAGRAM_TIMEOUT`) を
    /// `error_code` に渡した場合は `REQUEST_INTERNAL_ERROR` に置換し、未登録値を wire に出さない。
    ///
    /// `error_details` は REQUEST_ERROR の Error Details である
    /// (draft-ietf-moq-transport-23 §9.4.2 (Error Details))。Error Code = REDIRECT のときは
    /// REDIRECT Detail を必ず含めること (§9.4.2.1)。適用外の Detail や REDIRECT Detail の
    /// 欠落は `ControlMessage::RequestError` のエンコード検証で拒否されるため、本関数は
    /// そのままイベントへ載せる。
    ///
    /// REDIRECT の Track Name は request 種別に応じて検証する。track-scoped request では
    /// 1 バイト以上、namespace-scoped request では空でなければならず、違反は状態遷移より前に
    /// 拒否する (§2.4.1 (Track Naming) / §9.4.2.1 (REDIRECT))。
    pub fn send_request_error(
        &mut self,
        request_id: u64,
        error_code: u64,
        retry_interval: u64,
        reason: ReasonPhrase,
        error_details: ErrorDetails,
    ) -> Result<(), SessionError> {
        self.send_request_error_inner(
            request_id,
            error_code,
            retry_interval,
            reason,
            error_details,
            false,
        )
    }

    /// `send_request_error` の本体
    ///
    /// `notify_subscribe_tracks_terminated` が true のとき、SUBSCRIBE_TRACKS の終了通知を
    /// REQUEST_ERROR の送信指示より後、FIN 交換による RequestTerminated より前に積む。
    pub(super) fn send_request_error_inner(
        &mut self,
        request_id: u64,
        error_code: u64,
        retry_interval: u64,
        reason: ReasonPhrase,
        error_details: ErrorDetails,
        notify_subscribe_tracks_terminated: bool,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        // ローカル専用コードが wire に流出しないよう、REQUEST_ERROR レジストリの
        // INTERNAL_ERROR に置換する
        let error_code = if is_local_error_code(error_code) {
            REQUEST_INTERNAL_ERROR
        } else {
            error_code
        };
        // request 種別に応じて REDIRECT の Track Name を検証する。状態遷移 (購読の終端 /
        // fetch の reset) より前に拒否し、自身の状態だけが進むのを防ぐ。request_id が
        // 追跡されていない場合は Track Name を検証せず、後段の not found エラーに任せる。
        let kind = self.locate_request(request_id);
        if error_code == REQUEST_REDIRECT
            && let Some(redirect) = error_details.redirect()
            && let Some(kind) = kind
        {
            Self::validate_outgoing_redirect_track_name(kind, &redirect.track_name)?;
        }
        // subscription の Established 分岐で PUBLISH_DONE(UPDATE_FAILED) 自動送信、
        // fetch の Established 分岐で FETCH data stream の RESET_STREAM 自動発火が
        // 必要になるため、それぞれのスナップショットを受け取る
        let mut publish_done_stream_count: Option<u64> = None;
        let mut fetch_reset_stream_id: Option<super::types::DataStreamId> = None;
        match kind {
            Some(RequestTable::Subscription) => {
                publish_done_stream_count = self.send_err_for_subscription(request_id)?;
            }
            Some(RequestTable::Fetch) => {
                fetch_reset_stream_id = self.send_err_for_fetch(request_id)?;
            }
            Some(RequestTable::TrackStatus) => {
                self.send_err_for_track_status(request_id)?;
            }
            Some(RequestTable::PublishNamespace) => {
                self.send_err_for_publish_namespace(request_id)?;
            }
            Some(RequestTable::NamespaceSubscription) => {
                self.send_err_for_namespace_subscription(request_id)?;
            }
            Some(RequestTable::TrackSubscription) => {
                self.send_err_for_subscribe_tracks(request_id)?;
            }
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "request_id not found for send_request_error",
                ));
            }
        }
        let msg = ControlMessage::RequestError(RequestError {
            error_code,
            retry_interval,
            reason,
            error_details,
        });
        // draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): 応答送信で peer クレジット回復
        self.restore_incoming_request_update_credit(request_id);
        // TRACK_STATUS への REQUEST_ERROR は subscription の PUBLISH_DONE を伴わないため
        // REQUEST_ERROR 自体が最終メッセージ (FIN) になる (§9.12)
        let fin = publish_done_stream_count.is_none();
        if fin {
            // REQUEST_ERROR 単独が最終メッセージ (FIN) のときは request stream GOAWAY の
            // reset deadline は不要になる (PUBLISH_DONE が続く場合はそちらで解除する)
            self.clear_request_stream_goaway_deadline(request_id);
        }
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            // PUBLISH_DONE が続く場合は FIN をそちらに付け、REQUEST_ERROR 単独が最終の
            // 場合のみここで FIN する (§6.4.2.3 / §9.9)
            fin,
        });
        // draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions): REQUEST_UPDATE 失敗時、
        // publisher は PUBLISH_DONE(UPDATE_FAILED) を送信する MUST。
        // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "A sender MUST NOT send
        // PUBLISH_DONE until it has closed all streams it will ever open, and has no further
        // datagrams to send, for a subscription." の MUST NOT と両立するため、
        // open 中の outgoing data stream (subgroup / fill fetch) がある場合は push を保留し
        // (`Subscription::pending_publish_done`)、全 stream 終端後
        // (`send_data_stream_closed` / `reset_outgoing_data_stream` 経由) に自動送信する。
        // open 中の stream がない場合は従来どおり REQUEST_ERROR 直後に push する
        // (ワイヤ順序は REQUEST_ERROR → PUBLISH_DONE)。
        if let Some(stream_count) = publish_done_stream_count {
            if self.has_open_outgoing_data_streams_for_request(request_id) {
                let subscription = self
                    .subscriptions
                    .get_mut(&request_id)
                    .expect("send_err_for_subscription guarantees key presence");
                subscription.pending_publish_done = Some(stream_count);
            } else {
                // PUBLISH_DONE は subscription の最終メッセージ (FIN) のため、request stream
                // GOAWAY の reset deadline は不要になる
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
        }
        // draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions): "When a REQUEST_UPDATE
        // fails for a FETCH, the publisher MUST reset the FETCH data stream." (MUST) を
        // Session から自動発行する。ワイヤ順序は REQUEST_ERROR (bidi) → RESET_STREAM (uni data)
        // を保つため、SendOnStream (REQUEST_ERROR) を push した後にここで発行する
        // (subscription 側の PUBLISH_DONE 遅延 push と対称)。
        // draft §12.5 (Stream Reset Error Codes): FETCH の REQUEST_UPDATE 失敗による reset は
        // publisher による cancel に該当するため `CANCELLED` (0x1) を用いる
        // (§16.12.4 のレジストリ表に定義され、Specification 列は §12.5 を指す)。
        if let Some(stream_id) = fetch_reset_stream_id {
            self.events.push_back(SessionEvent::ResetDataStream {
                stream_id,
                error_code: super::types::DataStreamResetReason::Cancelled.error_code(),
                // FETCH_HEADER 長の自動計算はしない (別途検討)
                reliable_size: None,
                tracking: ResetTracking::Removed,
            });
        }
        if notify_subscribe_tracks_terminated {
            self.emit_subscribe_tracks_terminated(request_id);
        }
        // REQUEST_ERROR 単独が最終メッセージのときの送信方向の終端は、FETCH の自動 reset まで
        // 積んだ後に記録する。peer の FIN を受信済みならここで RequestTerminated が積まれ、
        // 当該 request の最後のイベントになる
        if fin {
            self.mark_send_direction_closed_with_fin(request_id);
        }
        Ok(())
    }

    /// 制御メッセージ応答待ち deadline を開始する (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))
    pub(super) fn start_control_message_deadline(&mut self, request_id: u64) {
        if let Some(timeout_ms) = self.timing.control_message_timeout_ms {
            self.timing.control_message_deadlines.insert(
                request_id,
                super::types::DeadlineTimer::new(timeout_ms, self.timing.last_tick_ms),
            );
        }
    }

    /// 制御メッセージ応答待ち deadline を解除する
    pub(super) fn clear_control_message_deadline(&mut self, request_id: u64) {
        self.timing.control_message_deadlines.remove(&request_id);
    }

    pub(super) fn handle_peer_request_error(
        &mut self,
        request_id: u64,
        err: RequestError,
    ) -> Result<(), SessionError> {
        self.clear_control_message_deadline(request_id);
        // draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): 応答受信でクレジット回復
        self.restore_outgoing_request_update_credit(request_id);
        let kind = self.locate_request(request_id);
        self.validate_peer_redirect(&err, kind)?;
        // `handle_err_for_*` はローカル終端済みの request では状態遷移せず `Ok` を返す
        // (遅延した正当な応答を受理する)。この場合も `RequestErrorReceived` は
        // イベントとして通知する (アプリは `Terminated` 済みの request として扱うこと)。
        let result = match kind {
            Some(RequestTable::Subscription) => self.handle_err_for_subscription(request_id),
            Some(RequestTable::Fetch) => self.handle_err_for_fetch(request_id),
            Some(RequestTable::TrackStatus) => self.handle_err_for_track_status(request_id),
            Some(RequestTable::PublishNamespace) => {
                self.handle_err_for_publish_namespace(request_id)
            }
            Some(RequestTable::NamespaceSubscription) => {
                self.handle_err_for_subscribe_namespace(request_id)
            }
            Some(RequestTable::TrackSubscription) => {
                self.handle_err_for_subscribe_tracks(request_id)
            }
            None => {
                // 応答先の request を持たない REQUEST_ERROR は
                // UNEXPECTED_MESSAGE (0x303) (draft-ietf-moq-transport-23 §12.2)。
                let e = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "REQUEST_ERROR received for unknown request id",
                );
                self.fail(e.clone());
                Err(e)
            }
        };
        // サブディスパッチが state を正常に遷移させた場合のみイベントを発行する。
        // REQUEST_UPDATE 失敗応答で state を維持するケースでもアプリが副作用を取れるように、
        // 失敗理由を常に通知する。
        // subscription / fetch は REQUEST_UPDATE 失敗応答で `Terminated` に遷移する
        // (subscription: draft §3.1.2 の REQUEST_ERROR 受信で subscription state を終える帰結)。
        if result.is_ok() {
            // decode 済みメッセージを直接受け取る API 経路では、ワイヤの decode が落とす
            // 適用外の Detail が残りうる。ワイヤ経由と同じく、適用される Detail だけを
            // イベントへ載せる (draft-ietf-moq-transport-23 §9.4.2 (Error Details))。
            let error_code = err.error_code;
            self.events.push_back(SessionEvent::RequestErrorReceived {
                request_id,
                error_code,
                retry_interval: err.retry_interval,
                reason: err.reason,
                error_details: err.error_details.applicable(error_code),
            });
        }
        result
    }

    pub(super) fn handle_peer_request_ok(
        &mut self,
        request_id: u64,
        ok: RequestOk,
    ) -> Result<(), SessionError> {
        self.clear_control_message_deadline(request_id);
        // draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): 応答受信でクレジット回復
        self.restore_outgoing_request_update_credit(request_id);
        let table = self.locate_request(request_id);
        // draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): FETCH の初回成功応答 (FETCH_OK) と
        // FETCH の REQUEST_UPDATE_OK は同じ REQUEST_OK で届く。両者は応答の種類が違うため、
        // 初回応答を受領済みか (`response_received`) で応答 context を確定する。
        // §3.2 (Fetch) は FETCH への応答を 1 回に限り、REQUEST_UPDATE は確立後にだけ送れる。
        let fetch_initial = match table {
            Some(RequestTable::Fetch) => {
                Some(self.fetches.get(&request_id).is_some_and(|fetch| {
                    // publisher 側の fetch は応答を送る側であり、初回応答は受領しない。
                    // 役割違反は各ハンドラが検出するため、ここでは subscriber 側だけを
                    // 初回応答の候補にする。
                    fetch.my_role == TrackRole::Subscriber && !fetch.response_received
                }))
            }
            _ => None,
        };
        // namespace 系 request の REQUEST_OK は初回応答 (Pending) と REQUEST_UPDATE_OK
        // (Established) で同じ wire メッセージである。応答が届いた時点の state で
        // context を確定し、許可パラメータ集合を切り替える。
        let namespace_update_response = match table {
            Some(RequestTable::PublishNamespace) => self
                .publish_namespaces
                .get(&request_id)
                .is_some_and(|entry| entry.outstanding_updates > 0),
            Some(RequestTable::NamespaceSubscription) => self
                .namespace_subscriptions
                .get(&request_id)
                .is_some_and(|entry| entry.outstanding_updates > 0),
            Some(RequestTable::TrackSubscription) => self
                .track_subscriptions
                .get(&request_id)
                .is_some_and(|entry| entry.outstanding_updates > 0),
            _ => false,
        };
        // draft §9.3 (REQUEST_OK): Track Properties を運べるのは TRACK_STATUS_OK と
        // FETCH の初回応答 (FETCH_OK) だけであり、PUBLISH_OK / REQUEST_UPDATE_OK /
        // SUBSCRIBE_NAMESPACE_OK / PUBLISH_NAMESPACE_OK では空でなければならない。
        let track_properties_allowed =
            matches!(table, Some(RequestTable::TrackStatus)) || fetch_initial == Some(true);
        if !track_properties_allowed && !ok.track_properties.is_empty() {
            // draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): "If an endpoint receives Track
            // Properties in one of these messages it MUST close the session with INVALID_FIELD."
            let err = SessionError::new(
                SESSION_INVALID_FIELD,
                "REQUEST_OK track_properties must be empty in this context",
            );
            self.fail(err.clone());
            return Err(err);
        }
        // draft §9.19.1 (Parameter Scope): 許可されない context に出現した
        // パラメータの受信は PROTOCOL_VIOLATION でセッションをクローズしなければ
        // ならない (MUST)。REQUEST_OK は複数の応答 context で共有されるが、context
        // ごとに許可パラメータは異なる。RequestTable だけで context が確定する種別は
        // ここで context 別許可集合により検証する (旧 delivery-timeout 専用チェックを
        // 一般化して統合)。Subscription context は PUBLISH_OK と REQUEST_UPDATE_OK の
        // 区別に subscription.state が必要なため、handle_ok_for_subscription で検証する。
        let context_allowed = match table {
            Some(RequestTable::TrackStatus) => Some((
                TRACK_STATUS_OK_ALLOWED_PARAMS,
                "REQUEST_OK (track_status) parameter not allowed in this context",
            )),
            Some(RequestTable::Fetch) if fetch_initial == Some(true) => Some((
                FETCH_OK_ALLOWED_PARAMS,
                "REQUEST_OK (fetch) parameter not allowed in this context",
            )),
            Some(RequestTable::Fetch) => Some((
                REQUEST_UPDATE_OK_ALLOWED_PARAMS,
                "REQUEST_OK (request_update for fetch) parameter not allowed in this context",
            )),
            Some(RequestTable::PublishNamespace)
            | Some(RequestTable::NamespaceSubscription)
            | Some(RequestTable::TrackSubscription) => {
                if namespace_update_response {
                    Some((
                        crate::message::NAMESPACE_UPDATE_OK_ALLOWED_PARAMS,
                        "REQUEST_UPDATE_OK parameter not allowed in this namespace request context",
                    ))
                } else {
                    Some((
                        crate::message::NAMESPACE_INITIAL_OK_ALLOWED_PARAMS,
                        "REQUEST_OK parameter not allowed in this namespace request context",
                    ))
                }
            }
            Some(RequestTable::Subscription) | None => None,
        };
        if let Some((allowed, message)) = context_allowed
            && ok.parameters.validate_scope(allowed).is_err()
        {
            // 仕様: draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope): INVALID_PARAMETER (0x305)。
            let err = SessionError::new(SESSION_INVALID_PARAMETER, message);
            self.fail(err.clone());
            return Err(err);
        }
        match table {
            Some(RequestTable::Subscription) => {
                self.handle_ok_for_subscription(request_id, &ok.parameters)
            }
            Some(RequestTable::Fetch) => {
                if fetch_initial == Some(true) {
                    self.handle_ok_for_fetch_initial(request_id, ok)
                } else {
                    self.handle_ok_for_fetch_update(request_id, &ok.parameters)
                }
            }
            Some(RequestTable::TrackStatus) => {
                self.handle_ok_for_track_status(request_id, &ok.parameters, &ok.track_properties)
            }
            Some(RequestTable::PublishNamespace) => {
                self.handle_ok_for_publish_namespace(request_id, namespace_update_response)
            }
            Some(RequestTable::NamespaceSubscription) => {
                self.handle_ok_for_subscribe_namespace(request_id, namespace_update_response)
            }
            Some(RequestTable::TrackSubscription) => {
                self.handle_ok_for_subscribe_tracks(request_id, namespace_update_response)
            }
            None => {
                // 応答先の request を持たない REQUEST_OK は UNEXPECTED_MESSAGE (0x303)。
                let err = SessionError::new(
                    SESSION_UNEXPECTED_MESSAGE,
                    "REQUEST_OK received for unknown request id",
                );
                self.fail(err.clone());
                Err(err)
            }
        }
    }

    /// request_id が属するテーブルを特定する
    pub(super) fn locate_request(&self, request_id: u64) -> Option<RequestTable> {
        if self.subscriptions.contains_key(&request_id) {
            Some(RequestTable::Subscription)
        } else if self.fetches.contains_key(&request_id) {
            Some(RequestTable::Fetch)
        } else if self.track_status_requests.contains_key(&request_id) {
            Some(RequestTable::TrackStatus)
        } else if self.publish_namespaces.contains_key(&request_id) {
            Some(RequestTable::PublishNamespace)
        } else if self.namespace_subscriptions.contains_key(&request_id) {
            Some(RequestTable::NamespaceSubscription)
        } else if self.track_subscriptions.contains_key(&request_id) {
            Some(RequestTable::TrackSubscription)
        } else {
            None
        }
    }

    pub(super) fn require_established(&self) -> Result<(), SessionError> {
        if self.state != SessionState::Established {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "operation requires session in Established state",
            ));
        }
        Ok(())
    }

    /// peer GOAWAY 受信時に `Err(SendRequestError::PeerGoawayReceived)` を返す。
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "Upon receiving a GOAWAY on the
    /// control stream, an endpoint SHOULD NOT initiate new requests to the peer ..."
    /// 自側 GOAWAY 送信 (`local_sent`) は抑制対象外。
    pub(super) fn check_peer_goaway(&self) -> Result<(), SendRequestError> {
        if self.goaway.peer.is_some() {
            return Err(SendRequestError::PeerGoawayReceived);
        }
        Ok(())
    }

    /// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES):
    /// REQUEST_OK / REQUEST_ERROR 応答の受信時に自側 outstanding カウントを回復する。
    /// outstanding が 0 の場合 (初期 request への応答など) は何もしない。
    pub(super) fn restore_outgoing_request_update_credit(&mut self, request_id: u64) {
        if let Some(count) = self.outgoing_request_updates.get_mut(&request_id)
            && *count > 0
        {
            *count -= 1;
        }
    }

    /// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES):
    /// REQUEST_OK / REQUEST_ERROR 応答の送信時に peer 側 outstanding カウントを回復する。
    /// outstanding が 0 の場合 (初期 request への応答など) は何もしない。
    pub(super) fn restore_incoming_request_update_credit(&mut self, request_id: u64) {
        if let Some(count) = self.incoming_request_updates.get_mut(&request_id)
            && *count > 0
        {
            *count -= 1;
        }
    }

    /// request の終端時にクレジットカウントエントリを掃除する
    ///
    /// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES) のクレジット管理に使う
    /// `outgoing_request_updates` / `incoming_request_updates` はクレジットが残っていても
    /// request 終端後は使われないため、count の値に関係なく除去してよい。request_id は
    /// 再利用されない (自側採番は `RequestIdGenerator` の単調増加、peer 採番は
    /// `RequestIdTracker` の重複拒否で担保) ため、残ったエントリが新 request のクレジット
    /// として誤用されることはない。
    /// forget 系 API が `None` を返す場合 (cleanup 可能でない・ Pending 等) は掃除しない
    /// (生きている request のクレジットを失わせると MAX_REQUEST_UPDATES の上限検出が
    /// 緩むため。forget 系 API は成功時のみ本関数を呼ぶこと)。
    pub(super) fn remove_request_update_credit_entries(&mut self, request_id: u64) {
        self.outgoing_request_updates.remove(&request_id);
        self.incoming_request_updates.remove(&request_id);
    }

    /// SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の確定待ち prefix を送信順に積む
    ///
    /// `prefix` が `None` の更新も 1 件として積み、REQUEST_UPDATE_OK との対応を保つ。
    pub(super) fn push_pending_prefix_update(
        &mut self,
        request_id: u64,
        prefix: Option<TrackNamespace>,
    ) {
        self.pending_prefix_updates
            .entry(request_id)
            .or_default()
            .push_back(prefix);
    }

    /// 確定待ち prefix の先頭を 1 件取り出す
    ///
    /// REQUEST_UPDATE_OK を 1 通受信するごとに呼ぶ。キューが空になったら entry を除去する。
    pub(super) fn pop_pending_prefix_update(
        &mut self,
        request_id: u64,
    ) -> Option<Option<TrackNamespace>> {
        let queue = self.pending_prefix_updates.get_mut(&request_id)?;
        let front = queue.pop_front();
        if queue.is_empty() {
            self.pending_prefix_updates.remove(&request_id);
        }
        front
    }

    /// SUBSCRIBE_TRACKS の置換前 prefix を PUBLISH 照合用の履歴へ追加する
    pub(super) fn push_track_prefix_history(&mut self, request_id: u64, prefix: TrackNamespace) {
        let history = self.track_prefix_history.entry(request_id).or_default();
        if !history.contains(&prefix) {
            history.push(prefix);
        }
    }

    /// request の終端時に REQUEST_UPDATE の未応答キューとクレジット会計を解放する
    ///
    /// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 受信した REQUEST_UPDATE は受信順に
    /// 保持され、更新ごとに 1 つの応答が必要である。request stream が cancel されたとき
    /// (§6.4.2.3 (Request Cancellation and Rejection)) と、両方向の FIN で request が完了した
    /// とき (§6.4.2.2 (Graceful Request Stream Closure)) は、以後の応答が意味を持たないため、
    /// 適用待ちの更新と MAX_REQUEST_UPDATES (§9.1.7) のクレジットを解放する。namespace 系
    /// request の確定待ち prefix と PUBLISH 照合用の履歴も同時に破棄する。OK 待ちの
    /// FILL_PARAMETERS、fill range、fill 開設予約も応答が意味を持たなくなるため合わせて
    /// 破棄し、購読の終端後に保留状態が残らないようにする。
    ///
    /// 片方向の FIN を受けただけで request を維持する経路 (responder が応答を送る前など) では
    /// 呼ばないこと。未応答の更新とクレジットを保持し、必要な応答を順に返す必要がある。
    ///
    /// request_id は再利用されない (自側採番は `RequestIdGenerator` の単調増加、peer 採番は
    /// `RequestIdTracker` の重複拒否で担保) ため、解放後の会計が新しい request に誤用される
    /// ことはない。
    pub(super) fn release_request_update_state(&mut self, request_id: u64) {
        if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            subscription.pending_update_params.clear();
            subscription.pending_outgoing_update_filters.clear();
            subscription.pending_outgoing_update_fill_ids.clear();
        }
        // FILL_PARAMETERS は fill Request ID ごとに OK まで保留している。REQUEST_ERROR /
        // キャンセル / 終端で対応する subscription の保留が不要になったため、ここで解放する。
        self.pending_fill_parameters.remove(&request_id);
        self.pending_fill_ranges.remove(&request_id);
        let fill_request_ids: Vec<u64> = self
            .fill_request_subscriptions
            .iter()
            .filter_map(|(&fill_request_id, &subscription_request_id)| {
                (subscription_request_id == request_id).then_some(fill_request_id)
            })
            .collect();
        for fill_request_id in fill_request_ids {
            self.pending_fill_parameters.remove(&fill_request_id);
            self.pending_fill_range_filters.remove(&fill_request_id);
        }
        if self
            .pending_fill_open
            .as_ref()
            .is_some_and(|pending| pending.subscription_request_id == request_id)
        {
            self.pending_fill_open = None;
        }
        self.pending_prefix_updates.remove(&request_id);
        self.track_prefix_history.remove(&request_id);
        self.remove_request_update_credit_entries(request_id);
    }

    /// キャンセル済み peer publisher alias の tombstone 保持期間 (ms) を返す
    ///
    /// draft-ietf-moq-transport-23 §3.1.3 (Track Alias) の SHOULD に対応する保持期間。
    pub fn peer_alias_retention_ms(&self) -> u64 {
        self.timing.peer_alias_retention_ms
    }

    /// キャンセル済み peer publisher alias の tombstone 保持期間 (ms) を設定する
    ///
    /// `0` を設定すると tombstone は最初の `tick` で即期限切れになり、実質無効化できる。
    /// 既に登録済みの tombstone の期限は変更しない (以降の登録に新しい値を使う)。
    pub fn set_peer_alias_retention_ms(&mut self, retention_ms: u64) {
        self.timing.peer_alias_retention_ms = retention_ms;
    }

    /// peer publisher alias に subscription を登録する
    ///
    /// draft-ietf-moq-transport-23 §3.1.3 (Track Alias): tombstone 状態の alias は Established
    /// subscription を持たないため DUPLICATE_TRACK_ALIAS の対象外である。新しい PUBLISH /
    /// SUBSCRIBE_OK が同じ alias で届いたら tombstone を破棄して通常の索引へ戻す。
    pub(super) fn register_peer_alias(&mut self, track_alias: u64, request_id: u64) {
        self.aliases.peer_alias_tombstones.remove(&track_alias);
        insert_alias_holder(
            &mut self.aliases.peer_publisher_aliases,
            track_alias,
            request_id,
        );
    }

    /// peer publisher alias から subscription を 1 つ外す
    ///
    /// 最後の 1 つだった場合は discard 用 tombstone を登録し `true` を返す。
    /// 共有 alias の相手が残っている場合は `false` を返し、tombstone も登録しない。
    pub(super) fn release_peer_alias(&mut self, track_alias: u64, request_id: u64) -> bool {
        if !remove_alias_holder(
            &mut self.aliases.peer_publisher_aliases,
            track_alias,
            request_id,
        ) {
            return false;
        }
        // draft §3.1.3 (Track Alias): キャンセル直後の遅延 Object を未知 alias 扱いにせず
        // 確実に破棄できるよう、一定期間 alias を覚えておく
        let timer = DeadlineTimer::new(
            self.timing.peer_alias_retention_ms,
            self.timing.last_tick_ms,
        );
        self.aliases
            .peer_alias_tombstones
            .insert(track_alias, timer);
        true
    }

    /// discard 用 tombstone の保持期間を進め、期限切れのものを削除する
    ///
    /// draft-ietf-moq-transport-23 §3.1.3 (Track Alias) の保持期間終了後は、同じ alias の
    /// Object は従来どおり未知 alias として扱われる。
    pub(super) fn tick_peer_alias_tombstones(&mut self, now_ms: u64) {
        for timer in self.aliases.peer_alias_tombstones.values_mut() {
            timer.tick(now_ms);
        }
        self.aliases
            .peer_alias_tombstones
            .retain(|_, timer| !timer.expired);
    }

    /// tombstone が有効期間内かどうかを判定する
    pub(super) fn peer_alias_is_tombstoned(&self, track_alias: u64) -> bool {
        self.aliases
            .peer_alias_tombstones
            .get(&track_alias)
            .is_some_and(|timer| !timer.expired)
    }

    /// 自側 SETUP で宣言した MAX_FILTER_RANGES を返す (未宣言は 0)
    ///
    /// draft-ietf-moq-transport-23 §9.1.6 (MAX FILTER RANGES): "The default value is 0"。
    /// 単一メッセージの検証 ([`check_incoming_range_filters`](Self::check_incoming_range_filters)) と
    /// subscription 単位の累積検証が同じ値を見るよう、参照を 1 箇所にまとめている。
    pub(super) fn local_max_filter_ranges(&self) -> u64 {
        self.setup
            .local
            .as_ref()
            .and_then(|s| s.options.max_filter_ranges())
            .unwrap_or(0)
    }

    /// 自側 SETUP で宣言した MAX_REQUEST_UPDATES を返す (未宣言は 0 = 無制限)
    ///
    /// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): "A value of 0 means the
    /// endpoint does not limit REQUEST_UPDATE concurrency. If not present, the default value
    /// is 0."。受信時のクレジット検証と未応答グループ数の実装上限
    /// (`MAX_PENDING_UPDATE_GROUPS`) の判定が同じ値を見るよう、参照を 1 箇所にまとめている。
    pub(super) fn local_max_request_updates(&self) -> u64 {
        self.setup
            .local
            .as_ref()
            .and_then(|s| s.options.max_request_updates())
            .unwrap_or(0)
    }

    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): 受信メッセージの Range Filter を検証する。
    ///
    /// - Range 総数が自側 SETUP で宣言した MAX_FILTER_RANGES を超えていないか
    /// - デルタエンコーディング溢出・(Parameter Type, SetID, Property Type) 重複がないか
    ///
    /// デフォルト値 0 では Range を 1 つ以上持つ Range Filter がすべて拒否される。
    /// 一方 Range を持たないインスタンス (Length=0 の削除指示など) は総数 0 と数えられるため、
    /// MAX_FILTER_RANGES=0 でもこの上限判定を通過して**受理される**。
    ///
    /// これは意図した選択である。§3.3.2 の該当段落は 2 文で構成される。
    ///
    /// > Range Filters are only allowed if the setup option MAX_FILTER_RANGES is non-zero,
    /// > which limits the total number of Ranges allowed in all Range Filter parameters for
    /// > a given subscription or fetch. If this limit is exceeded, an endpoint MUST reject
    /// > this with REQUEST_ERROR with error code INVALID_FILTER.
    ///
    /// 1 文目は許容そのものを MAX_FILTER_RANGES != 0 に条件づけるが、2 文目の MUST reject は
    /// 「上限超過」しか条件にしていない。つまり Range 数 0 のインスタンスは「仕様が許して
    /// いない入力だが、拒否の MUST も無い」状態である。「送信は保守的・受信は寛容」の原則に
    /// 従い、MUST で要求されていない拒否で peer のリクエストを失敗させない。
    /// 送信側 ([`validate_outgoing_range_filters`](Self::validate_outgoing_range_filters)) は
    /// §9.1.6 に literal な MUST NOT があるため拒否する。この非対称は仕様の非対称に由来する。
    ///
    /// 違反時は拒否理由 (`&'static str`) を返す。REQUEST_ERROR の送出と後始末は呼び出し元が行う
    /// (REQUEST_UPDATE の Range Filter 拒否は role によって終端方法が異なるため、
    /// 呼び出し元が subscription の文脈を知っている必要がある)。namespace 系 request の
    /// 受信経路 (`Session::recv_request` の `handle_peer_subscribe_tracks`) からも呼ばれ、
    /// 違反は `INVALID_FILTER` で拒否される。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn check_incoming_range_filters(
        &self,
        parameters: &crate::message_parameter::MessageParameters,
    ) -> Result<(), &'static str> {
        // Range 総数は FILL 内側も合算する (`range_filter_usage` の doc を参照)。
        // 有無の判定と総数の判定を同じ helper に揃えることで、外側に Range が無く内側だけに
        // Range がある入力でも上限判定に到達する。
        let (has_range_filters, count) = range_filter_usage(parameters);
        if !has_range_filters {
            return Ok(());
        }
        let local_max = self.local_max_filter_ranges();
        if count > local_max {
            return Err("Range Filters exceed MAX_FILTER_RANGES");
        }
        // draft-ietf-moq-transport-23 §3.3.2: デルタ溢出・重複検証
        if parameters.validate_range_filters().is_err() {
            return Err("Range Filter validation failed");
        }
        // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
        // FILL 内側の Range Filter も外側と同様に内部構造を検証する (デルタ溢出・重複は
        // INVALID_FILTER で拒否)。内側は subscription 状態として保持されないが、総数には合算する。
        if let Some(fill) = parameters.fill_parameters()
            && fill.has_range_filters()
            && fill.validate_range_filters().is_err()
        {
            return Err("Range Filter validation failed inside FILL_PARAMETERS");
        }
        Ok(())
    }

    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): 送信メッセージの Range Filter を検証する。
    ///
    /// - peer が MAX_FILTER_RANGES を宣言しているか (§9.1.6)
    /// - Range 総数が peer の SETUP で宣言した MAX_FILTER_RANGES を超えていないか
    /// - デルタ溢出・(Parameter Type, SetID, Property Type) 重複・ Property Type 偶数の内部構造検証
    ///
    /// §9.1.6 は送信側に literal な MUST NOT を課す。
    ///
    /// > The default value is 0, so if not specified, the peer MUST NOT send any such
    /// > filter parameters.
    ///
    /// 条件は "any such filter parameters" であり Range 数ではないので、peer_max が 0 なら
    /// Range を 1 つも持たないインスタンス (Length=0 の削除指示など) も送出してはならない。
    /// 受信側 ([`check_incoming_range_filters`](Self::check_incoming_range_filters)) は
    /// Range 数 0 を受理するが、これは §3.3.2 に受信側の拒否 MUST が無いためで、
    /// 「送信は保守的・受信は寛容」に沿った意図的な非対称である。
    ///
    /// 重複した Range Filter は peer が INVALID_FILTER で拒否することが §3.3.2 で MUST とされるため、
    /// 送信前に自側で弾く。セッションは閉じず `Err` を呼び出し側へ返すだけに留める。
    ///
    /// Range Filter を載せられる送信経路すべてから呼ばれる (SUBSCRIBE / PUBLISH /
    /// REQUEST_UPDATE / FETCH)。PUBLISH の外側スコープに Range Filter は無く (§9.8 (PUBLISH)
    /// の Parameters 列挙)、FILL_PARAMETERS の内側だけが対象になるが、内側の Range も
    /// "all Range filter ... parameters for a given subscription or fetch" として同じ予算に
    /// 含まれるため検証対象である。応答経路 (REQUEST_OK 系) からも呼ばれるが、スコープ検証で
    /// 弾かれるか Range Filter を含まないため実質 no-op である。受信側の
    /// [`check_incoming_range_filters`](Self::check_incoming_range_filters) と対称である。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub(super) fn validate_outgoing_range_filters(
        &self,
        parameters: &crate::message_parameter::MessageParameters,
    ) -> Result<(), SessionError> {
        // Range 総数は FILL 内側も合算する (`range_filter_usage` の doc を参照)
        let (has_range_filters, count) = range_filter_usage(parameters);
        if !has_range_filters {
            return Ok(());
        }
        let peer_max = self
            .setup
            .peer
            .as_ref()
            .and_then(|s| s.options.max_filter_ranges())
            .unwrap_or(0);
        // draft-ietf-moq-transport-23 §9.1.6: peer が MAX_FILTER_RANGES を宣言していなければ
        // Range Filter パラメータ自体を送ってはならない。Range 総数が 0 のインスタンスも対象。
        if peer_max == 0 {
            return Err(SessionError::new(
                crate::error::SESSION_PROTOCOL_VIOLATION,
                "peer did not declare MAX_FILTER_RANGES",
            ));
        }
        if count > peer_max {
            return Err(SessionError::new(
                crate::error::SESSION_PROTOCOL_VIOLATION,
                "outgoing Range Filters exceed peer MAX_FILTER_RANGES",
            ));
        }
        if parameters.validate_range_filters().is_err() {
            return Err(SessionError::new(
                crate::error::SESSION_PROTOCOL_VIOLATION,
                "outgoing Range Filters are invalid",
            ));
        }
        // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
        // FILL 内側の Range Filter も外側と同様に送信前に自側で弾く
        // (受信側の `check_incoming_range_filters` と対称)。
        if let Some(fill) = parameters.fill_parameters()
            && fill.has_range_filters()
            && fill.validate_range_filters().is_err()
        {
            return Err(SessionError::new(
                crate::error::SESSION_PROTOCOL_VIOLATION,
                "outgoing Range Filters are invalid inside FILL_PARAMETERS",
            ));
        }
        Ok(())
    }

    /// REQUEST_ERROR を peer 宛に送出する (draft §9.4.1 (REQUEST_ERROR Message Format))。
    /// reason は §8.5 (Reason Phrase Structure) の 1024 バイト上限以下の静的文字列を想定し、超過時は panic する。
    ///
    /// 副作用: `request_streams` 未登録の request id は拒否済み集合 (`rejected_request_ids`)
    /// に記録され、peer のストリームクローズが no-op で吸収されるようになる
    /// (記録条件の詳細は集合の doc 参照)。登録済み request への応答として呼ぶ場合は
    /// 記録されない。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    #[track_caller]
    pub(super) fn emit_request_error(&mut self, request_id: u64, error_code: u64, reason: &str) {
        self.emit_request_error_with_details(request_id, error_code, reason, ErrorDetails::new());
    }

    /// Error Details 付きの REQUEST_ERROR を peer 宛に送出する
    ///
    /// draft-ietf-moq-transport-23 §9.4.2 (Error Details) の適用規則に従い、`error_details`
    /// は `error_code` に対して適用される Detail だけを含めること。適用外の Detail を含むと
    /// `ControlMessage::RequestError` の encode が `ProtocolViolation` で失敗し、peer へ
    /// メッセージが届かない (適用規則の検証は encode 層に集約する)。
    /// その他の契約・副作用は [`Session::emit_request_error`] と同じ。
    #[track_caller]
    pub(super) fn emit_request_error_with_details(
        &mut self,
        request_id: u64,
        error_code: u64,
        reason: &str,
        error_details: ErrorDetails,
    ) {
        // ローカル専用コードが wire に流出しないよう、REQUEST_ERROR レジストリの
        // INTERNAL_ERROR に置換する (`send_request_error` と同じ置換を最終防御として行う)
        let error_code = if is_local_error_code(error_code) {
            REQUEST_INTERNAL_ERROR
        } else {
            error_code
        };
        // 拒否済み request id のストリームクローズを no-op で吸収するため、
        // `request_streams` 未登録の場合のみ集合に記録する。
        // 登録済み request への応答としての REQUEST_ERROR (REQUEST_UPDATE 拒否等) は
        // 記録しない: `recv_request_stream_closed` は `request_streams` を先に引くため、
        // 登録済み id を記録すると集合から削除されずに残り続ける (リーク) 上、
        // `forget_*` 後の遅延クローズが no-op で吸収され、2 回目以降のクローズを
        // unknown id として fail させる保護が失われる。
        if !self.request_streams.contains_key(&request_id) {
            self.rejected_request_ids.insert(request_id);
        }
        let msg = ControlMessage::RequestError(RequestError {
            error_code,
            retry_interval: 0,
            reason: ReasonPhrase::new(reason)
                .expect("emit_request_error reason must be <= 1024 bytes"),
            error_details,
        });
        // draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES):
        // "Each REQUEST_OK or REQUEST_ERROR response restores one credit on that stream"。
        // プロトコル層が自動で返す REQUEST_ERROR も応答であり、peer の outstanding を回復させる。
        // outstanding が 0 の初期 request 応答 (SUBSCRIBE / FETCH 等の拒否) では no-op になる。
        self.restore_incoming_request_update_credit(request_id);
        // 自動拒否は最終応答 (FIN) のため、request stream GOAWAY の reset deadline は不要になる
        self.clear_request_stream_goaway_deadline(request_id);
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            // 自動拒否は最終応答のため送信後に FIN する (§6.4.2.3)
            fin: true,
        });
        // request_streams 未登録の request (アプリ処理前の拒否) は request の状態を
        // 持たないため記録しない。記録すると解除の契機が無くセッション寿命まで残る。
        if self.request_streams.contains_key(&request_id) {
            self.mark_send_direction_closed_with_fin(request_id);
        }
    }

    fn handle_peer_setup(&mut self, setup: Setup) -> Result<(), SessionError> {
        // draft §9.1 (SETUP): SETUP は各エンドポイントから 1 回のみ
        if self.setup.peer.is_some() {
            // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の
            // UNEXPECTED_MESSAGE: 許容回数を超えて受信したメッセージ。
            let err = SessionError::new(SESSION_UNEXPECTED_MESSAGE, "duplicate SETUP received");
            self.fail(err.clone());
            return Err(err);
        }

        // draft §9.1.1 (AUTHORITY), §9.1.2 (PATH): 相手 role + transport で違反がないか確認
        let peer_role = match self.role {
            Role::Client => Role::Server,
            Role::Server => Role::Client,
        };
        if let Err(err) = validate_setup_role_transport(&setup.options, peer_role, self.transport) {
            self.fail(err.clone());
            return Err(err);
        }
        if let Err(err) = validate_setup_uri_format(&setup.options) {
            self.fail(err.clone());
            return Err(err);
        }
        // draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE):
        // peer が広告した受信上限 (自側の送信上限) が 65535 未満なら INVALID_FIELD で閉じる
        if let Err(err) = validate_max_control_message_size(&setup.options) {
            self.fail(err.clone());
            return Err(err);
        }

        // draft §9.1.3 (MAX_AUTH_TOKEN_CACHE_SIZE) / §8.9 (Authorization Token Compression): peer が REGISTER したトークンの保持上限は
        // 「自側」の MAX_AUTH_TOKEN_CACHE_SIZE で決まる (受信側が自身のリソースを
        // 保護するために宣言する値)。draft §9.1.4 (AUTHORIZATION TOKEN): SETUP の REGISTER が自側 MAX
        // を超えたら USE_VALUE 扱い (session は閉じない)。
        let self_max_size = self
            .setup
            .local
            .as_ref()
            .and_then(|s| s.options.max_auth_token_cache_size())
            .unwrap_or(0);
        let mut peer_cache = AuthTokenCache::new(self_max_size);
        if let Err(err) = register_setup_auth_tokens(&setup.options, &mut peer_cache) {
            self.fail(err.clone());
            return Err(err);
        }
        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): "An Authorization
        // Token MAY be repeated within a message as long as the combination of Token Type and
        // Token Value are unique after resolving any aliases." 違反は "MUST reject that message
        // with an MALFORMED_AUTH_TOKEN error" であり、Request ID を持たない SETUP では §12.2 の
        // MALFORMED_AUTH_TOKEN によるセッション終了で実現する。wire 経由の SETUP は
        // `SetupOptions::decode` が同じ検証をするが、手組みの `Setup` はそれを経由しない。
        // SETUP の USE_ALIAS / DELETE は直前の `register_setup_auth_tokens` で拒否済みのため、
        // 残る REGISTER / USE_VALUE の (Token Type, Token Value) を比べれば alias 解決後の一意性と
        // 一致する。拒否時は既存の検証と同じく peer の token cache も peer の SETUP も保持しない
        // (§8.9 が REGISTER の登録を求めるのはセッションエラーにならない場合だけである)。
        // 節番号・規則は draft 由来であり将来変更される可能性がある
        if let Err(err) =
            validate_auth_token_uniqueness(setup.options.authorization_tokens().into_iter())
        {
            let err = session_error_from_message(&err, SESSION_PROTOCOL_VIOLATION);
            self.fail(err.clone());
            return Err(err);
        }
        self.auth.peer_token_cache = peer_cache;

        self.setup.peer = Some(setup);

        // 両側完了 → Established
        self.state = SessionState::Established;
        self.events.push_back(SessionEvent::Established);
        Ok(())
    }

    pub(super) fn fail(&mut self, err: SessionError) {
        // ローカル専用コードの wire 流出を防ぐ最終防御。公開 API 側で置換済みだが、
        // crate 内の誤用にも備える
        let err = if is_local_error_code(err.code) {
            SessionError::new(SESSION_INTERNAL_ERROR, err.reason)
        } else {
            err
        };
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return;
        }
        self.state = SessionState::Closing;
        self.events.push_back(SessionEvent::CloseSession(err));
    }

    /// 受信メッセージの AUTHORIZATION_TOKEN を alias 解決後まで含めて一意性検証する
    ///
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) は "An
    /// Authorization Token MAY be repeated within a message as long as the combination of
    /// Token Type and Token Value are unique after resolving any aliases." と定め、同節は
    /// "The receiver of a message containing a well-formed Token structure that is otherwise
    /// invalid MUST reject that message with an MALFORMED_AUTH_TOKEN error." と MUST を課す。
    /// 本メソッドはこの MUST を満たすために alias 解決後の重複を検出する。重複が無ければ
    /// `Ok(())`、重複があれば `Err(MessageError::MalformedAuthToken)` を返す。呼び出し側は
    /// 重複時に REQUEST_ERROR (`MALFORMED_AUTH_TOKEN`) でメッセージ単位に拒否し、
    /// セッションを維持する。
    ///
    /// alias の解決は実キャッシュを変更せずに行う。メッセージ内で REGISTER / DELETE された
    /// alias だけをオーバーレイに保持し、USE_ALIAS はオーバーレイを優先して実キャッシュへ
    /// フォールバックして解決する。トークンを 1 つも持たないメッセージでは何もしないため、
    /// 受信ホットパスに余分なコストを追加しない。
    /// `Session::apply_peer_message_auth_tokens` はメッセージ内の Token をワイヤ順に適用する
    /// ため、一意性判定も同じ順序で解決する。draft の "previously registered" は
    /// 「メッセージ内の先行 REGISTER を含む、その時点で登録済みの alias」と解釈する。
    ///
    /// 解決できない alias (未登録) は判定対象から外す。未登録 alias の扱いは既存の経路
    /// (受理経路は `apply_peer_message_auth_tokens` が `UNKNOWN_AUTH_TOKEN_ALIAS` でセッションを
    /// 閉じ、拒否経路はメッセージ単位の拒否で終わる) に委ねる。本検証では session error を
    /// 発生させないため、未登録 alias と重複が同じメッセージに同居する場合は
    /// `MALFORMED_AUTH_TOKEN` のメッセージ単位 reject が優先される。
    ///
    /// REGISTER の登録失敗 (alias 重複 / cache 容量超過) も本検証では扱わない。
    /// `apply_peer_message_auth_tokens` / `apply_peer_message_auth_token_registers_only` が
    /// 従来どおり session error として扱う。
    ///
    /// メッセージ内の Token 数は高々数件であるが、細工されたメッセージでも 2 乗の比較を
    /// 強いられないよう `hashbrown::HashSet` で重複を判定する。
    pub(super) fn validate_peer_message_auth_token_uniqueness(
        &self,
        parameters: &MessageParameters,
    ) -> Result<(), MessageError> {
        let tokens = parameters.authorization_tokens();
        if tokens.is_empty() {
            return Ok(());
        }
        // 実キャッシュを変更しないよう、メッセージ内で登録・削除された alias だけを
        // オーバーレイに保持する。`None` は DELETE された alias (tombstone) を表す。
        let mut overlay: HashMap<u64, Option<(u64, Vec<u8>)>> = HashMap::new();
        let mut seen: HashSet<(u64, Vec<u8>)> = HashSet::new();
        for token in tokens {
            match token {
                AuthorizationToken::Register {
                    alias,
                    token_type,
                    token_value,
                } => {
                    // 登録の成否 (alias 重複 / cache 容量超過) は一意性の判定に影響しない。
                    // 成否の session error 化は適用経路の責務である。
                    overlay.insert(*alias, Some((*token_type, token_value.clone())));
                    if !seen.insert((*token_type, token_value.clone())) {
                        return Err(MessageError::MalformedAuthToken(
                            "duplicate (Token Type, Token Value) after resolving aliases",
                        ));
                    }
                }
                AuthorizationToken::Delete { alias } => {
                    overlay.insert(*alias, None);
                }
                AuthorizationToken::UseAlias { alias } => {
                    // オーバーレイを優先し、無ければ実キャッシュから解決する。解決できない
                    // alias は判定対象から外し、扱いを適用経路と拒否経路に委ねる。
                    let resolved =
                        match overlay.get(alias) {
                            Some(value) => value.clone(),
                            None => self.auth.peer_token_cache.resolve(*alias).map(
                                |(token_type, token_value)| (token_type, token_value.to_vec()),
                            ),
                        };
                    if let Some((token_type, token_value)) = resolved
                        && !seen.insert((token_type, token_value))
                    {
                        return Err(MessageError::MalformedAuthToken(
                            "duplicate (Token Type, Token Value) after resolving aliases",
                        ));
                    }
                }
                AuthorizationToken::UseValue {
                    token_type,
                    token_value,
                } => {
                    if !seen.insert((*token_type, token_value.clone())) {
                        return Err(MessageError::MalformedAuthToken(
                            "duplicate (Token Type, Token Value) after resolving aliases",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// 非 SETUP メッセージに含まれる AUTHORIZATION_TOKEN を `peer_auth_token_cache` に反映する
    ///
    /// draft-ietf-moq-transport-23 §9.19.2 (AUTHORIZATION TOKEN Parameter) により
    /// PUBLISH / SUBSCRIBE / REQUEST_UPDATE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS /
    /// PUBLISH_NAMESPACE / TRACK_STATUS / FETCH の 8 種で AUTHORIZATION_TOKEN が出現しうる。
    /// 各呼び出し元 handler は受信メッセージの parameters から直接本関数を呼ぶ。
    ///
    /// - REGISTER: `peer_auth_token_cache.try_register` を呼び出す。
    ///   duplicate alias は `DUPLICATE_AUTH_TOKEN_ALIAS` (try_register が返す),
    ///   overflow (`Ok(false)`) は `AUTH_TOKEN_CACHE_OVERFLOW` で session を閉じる
    ///   (draft §8.9 (Authorization Token Compression): 非 SETUP ではセッション終了。SETUP で閉じない例外は
    ///   §9.1.4 (AUTHORIZATION TOKEN))。
    /// - DELETE: `peer_auth_token_cache.delete(alias)` を no-op で呼び出す
    ///   (未登録 alias の DELETE に対するセッションエラー規定はない)。
    /// - USE_ALIAS: 未登録 alias への参照は `UNKNOWN_AUTH_TOKEN_ALIAS` で閉じる
    ///   (draft §8.9 (Authorization Token Compression))。
    /// - USE_VALUE: cache 操作なし。
    ///
    /// (Token Type, Token Value) の重複 (`MALFORMED_AUTH_TOKEN`) は呼び出し元が
    /// `Session::validate_peer_message_auth_token_uniqueness` で判定済みであり、本関数は
    /// 重複の無い Token 構造のみを扱う (message_parameter の decode は重複を検出しないため、
    /// 保証は呼び出し元の事前検証が担う)。
    pub(super) fn apply_peer_message_auth_tokens(
        &mut self,
        parameters: &MessageParameters,
    ) -> Result<(), SessionError> {
        for token in parameters.authorization_tokens() {
            match token {
                AuthorizationToken::Register {
                    alias,
                    token_type,
                    token_value,
                } => {
                    match self.auth.peer_token_cache.try_register(
                        *alias,
                        *token_type,
                        token_value.clone(),
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            let err = SessionError::new(
                                SESSION_AUTH_TOKEN_CACHE_OVERFLOW,
                                "peer AUTHORIZATION_TOKEN REGISTER exceeds cache size",
                            );
                            self.fail(err.clone());
                            return Err(err);
                        }
                        Err(err) => {
                            // alias の重複
                            self.fail(err.clone());
                            return Err(err);
                        }
                    }
                }
                AuthorizationToken::Delete { alias } => {
                    self.auth.peer_token_cache.delete(*alias);
                }
                AuthorizationToken::UseAlias { alias } => {
                    if self.auth.peer_token_cache.resolve(*alias).is_none() {
                        let err = SessionError::new(
                            SESSION_UNKNOWN_AUTH_TOKEN_ALIAS,
                            "peer AUTHORIZATION_TOKEN USE_ALIAS references unknown alias",
                        );
                        self.fail(err.clone());
                        return Err(err);
                    }
                }
                AuthorizationToken::UseValue { .. } => {
                    // cache 操作なし
                }
            }
        }
        Ok(())
    }

    /// GOAWAY 拒否経路など「request 自体が失敗する」経路向けに、
    /// AUTHORIZATION_TOKEN のうち REGISTER だけを cache に反映する
    ///
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
    /// "The receiver of a message carrying an Authorization Token with Alias Type REGISTER
    /// that does not result in a Session error MUST register the Token Alias in the token
    /// cache, even if the message fails for other reasons, including Unauthorized." (MUST)
    ///
    /// MUST の対象は Alias Type が **REGISTER** の Token のみ。DELETE / USE_ALIAS / USE_VALUE
    /// は「失敗した request のパラメータ」として peer 側で not-applied 扱いされる可能性が
    /// あるため、本関数は触らない (例: USE_ALIAS を適用すると未登録 alias で
    /// `UNKNOWN_AUTH_TOKEN_ALIAS` として session を kill するが、これは GOAWAY 拒否の
    /// benign 失敗を session error に格上げしてしまい、拒否前の挙動より悪化する)。
    ///
    /// REGISTER 適用は `apply_peer_message_auth_tokens` と同じく `AUTH_TOKEN_CACHE_OVERFLOW`
    /// / `DUPLICATE_AUTH_TOKEN_ALIAS` で session error になり得る。
    pub(super) fn apply_peer_message_auth_token_registers_only(
        &mut self,
        parameters: &MessageParameters,
    ) -> Result<(), SessionError> {
        for token in parameters.authorization_tokens() {
            let AuthorizationToken::Register {
                alias,
                token_type,
                token_value,
            } = token
            else {
                continue;
            };
            match self
                .auth
                .peer_token_cache
                .try_register(*alias, *token_type, token_value.clone())
            {
                Ok(true) => {}
                Ok(false) => {
                    let err = SessionError::new(
                        SESSION_AUTH_TOKEN_CACHE_OVERFLOW,
                        "peer AUTHORIZATION_TOKEN REGISTER exceeds cache size",
                    );
                    self.fail(err.clone());
                    return Err(err);
                }
                Err(err) => {
                    // alias の重複
                    self.fail(err.clone());
                    return Err(err);
                }
            }
        }
        Ok(())
    }
}

/// codec のエラーをセッション終了コードへ写す共通ヘルパー
///
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の分類に従い、
/// [`MessageError::session_termination_code`] が返す最も具体的なコードを使う。
/// セッション終了を伴わない variant (`MalformedTrack` と MSF のアプリケーション
/// エラー) は `fallback` に写す。`fallback` は呼び出し文脈で決める
/// (制御メッセージなら `PROTOCOL_VIOLATION`、メッセージパラメータなら
/// `INVALID_PARAMETER` など)。
pub(crate) fn session_error_from_message(err: &MessageError, fallback: u64) -> SessionError {
    match err.session_termination_code() {
        Some(code) => SessionError::new(code, err.reason()),
        None => SessionError::new(fallback, err.reason()),
    }
}

fn validate_setup_uri_format(options: &SetupOptions) -> Result<(), SessionError> {
    options.validate_uri_format().map_err(|err| match err {
        SetupUriValidationError::Path => {
            SessionError::new(SESSION_MALFORMED_PATH, "PATH does not conform to RFC 3986")
        }
        SetupUriValidationError::Authority => SessionError::new(
            SESSION_MALFORMED_AUTHORITY,
            "AUTHORITY does not conform to RFC 3986",
        ),
    })
}

/// MAX_CONTROL_MESSAGE_SIZE が仕様の形式・最小値を満たすか検証する
///
/// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE): "The value ... MUST be at
/// least 65535." 値が許容範囲外の制御メッセージフィールドに該当するため INVALID_FIELD で閉じる
/// (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
/// 自側の SETUP に設定した値と peer の SETUP が広告した値の双方に適用する。
/// 型番号 0x09 の値は varint であるため、Bytes 値や重複した設定は広告として解釈できない。
/// こちらも同じく INVALID_FIELD で拒否する。
fn validate_max_control_message_size(options: &SetupOptions) -> Result<(), SessionError> {
    let mut found = false;
    for option in options.iter() {
        if option.option_type != SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE {
            continue;
        }
        if found {
            return Err(SessionError::new(
                SESSION_INVALID_FIELD,
                "MAX_CONTROL_MESSAGE_SIZE is duplicated",
            ));
        }
        found = true;
        let value = match &option.value {
            SetupOptionValue::VarInt(value) => *value,
            _ => {
                return Err(SessionError::new(
                    SESSION_INVALID_FIELD,
                    "MAX_CONTROL_MESSAGE_SIZE must be a variable-length integer",
                ));
            }
        };
        if value < MIN_MAX_CONTROL_MESSAGE_SIZE {
            return Err(SessionError::new(
                SESSION_INVALID_FIELD,
                "MAX_CONTROL_MESSAGE_SIZE is less than 65535",
            ));
        }
    }
    Ok(())
}

/// SETUP Options が送信者 role + transport と整合するか検証する
///
/// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY) / §9.1.2 (PATH):
/// - AUTHORITY / PATH は Client のみ送信可能 (Server が送信すると INVALID_AUTHORITY / INVALID_PATH)
/// - AUTHORITY / PATH は QUIC native のみ (WebTransport では INVALID_AUTHORITY / INVALID_PATH)
fn validate_setup_role_transport(
    options: &SetupOptions,
    sender_role: Role,
    transport: Transport,
) -> Result<(), SessionError> {
    if options.authority().is_some() {
        if sender_role == Role::Server {
            return Err(SessionError::new(
                SESSION_INVALID_AUTHORITY,
                "server MUST NOT send AUTHORITY",
            ));
        }
        if transport == Transport::WebTransport {
            return Err(SessionError::new(
                SESSION_INVALID_AUTHORITY,
                "AUTHORITY MUST NOT be used with WebTransport",
            ));
        }
    }
    if options.path().is_some() {
        if sender_role == Role::Server {
            return Err(SessionError::new(
                SESSION_INVALID_PATH,
                "server MUST NOT send PATH",
            ));
        }
        if transport == Transport::WebTransport {
            return Err(SessionError::new(
                SESSION_INVALID_PATH,
                "PATH MUST NOT be used with WebTransport",
            ));
        }
    }
    Ok(())
}

/// SETUP Options 内の AUTHORIZATION_TOKEN を cache に登録する
///
/// draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN):
/// - REGISTER が MAX_AUTH_TOKEN_CACHE_SIZE を超えた場合は USE_VALUE として扱う
///   (AUTH_TOKEN_CACHE_OVERFLOW では閉じない)
/// - DELETE / USE_ALIAS は SETUP では許可されない。parameter.rs のデコード段階で
///   既に弾かれているため、本関数に到達することは通常ないが、防御として検出する
///   (到達した場合は PROTOCOL_VIOLATION)
fn register_setup_auth_tokens(
    options: &SetupOptions,
    cache: &mut AuthTokenCache,
) -> Result<(), SessionError> {
    for token in options.authorization_tokens() {
        match token {
            AuthorizationToken::Register {
                alias,
                token_type,
                token_value,
            } => {
                // Ok(false) = 超過 (SETUP では USE_VALUE 扱いで無視する)
                cache.try_register(*alias, *token_type, token_value.clone())?;
            }
            AuthorizationToken::UseValue { .. } => {
                // cache 操作なし
            }
            AuthorizationToken::Delete { .. } | AuthorizationToken::UseAlias { .. } => {
                // draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN): SETUP の
                // DELETE / USE_ALIAS は ROLE_VIOLATION (0x304) で閉じる (MUST)。
                return Err(SessionError::new(
                    SESSION_ROLE_VIOLATION,
                    "DELETE / USE_ALIAS not allowed in SETUP",
                ));
            }
        }
    }
    Ok(())
}
