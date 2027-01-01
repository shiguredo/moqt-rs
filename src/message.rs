//! MOQT コントロールメッセージ (draft-ietf-moq-transport-23 §9 (Control Messages))
//!
//! ワイヤーフォーマット: Type (vi64) | Length (vi64) | Message Body
//!
//! Length は Message Body のバイト数であり、MOQT の可変長整数 (vi64, 1〜9 バイト) で表す。
//! 非最小符号化も受信側は受理する (draft-ietf-moq-transport-23 §8.1 (Variable-Length Integers))。
//! 本文長が Length と一致しない場合は MALFORMED_MESSAGE でセッションを閉じる (§9)。

pub mod common;

use common::{
    TrackNamespace, decode_track_name, encode_track_name, validate_full_track_name,
    validate_track_name,
};

use crate::{
    error::{MessageError, REQUEST_REDIRECT, REQUEST_UNSUPPORTED_EXTENSION},
    message_parameter::{
        MessageParameters, PARAM_AUTHORIZATION_TOKEN, PARAM_EXPIRES, PARAM_FILL_PARAMETERS,
        PARAM_FILL_TIMEOUT, PARAM_GROUP_ORDER, PARAM_INCLUDE_PROPERTIES, PARAM_LARGEST_OBJECT,
        PARAM_LOCATION_FILTER, PARAM_NEW_GROUP_REQUEST, PARAM_OBJECT_DELIVERY_TIMEOUT,
        PARAM_OBJECT_PROPERTY_FILTER, PARAM_OBJECTID_FILTER, PARAM_PAUSED, PARAM_PRIORITY_FILTER,
        PARAM_RENDEZVOUS_TIMEOUT, PARAM_SUBGROUP_DELIVERY_TIMEOUT, PARAM_SUBGROUP_FILTER,
        PARAM_SUBSCRIBE_TRACKS_ID, PARAM_SUBSCRIBER_PRIORITY, PARAM_TRACK_NAMESPACE_PREFIX,
        PARAM_TRACK_PROPERTY_FILTER,
    },
    parameter::SetupOptions,
    track_properties::TrackProperties,
    varint,
};
use alloc::{
    string::{String, ToString},
    vec::Vec,
};

// ─── メッセージ型定数 ────────────────────────────────────────

const MSG_REQUEST_UPDATE: u64 = 0x02;
const MSG_SUBSCRIBE: u64 = 0x03;
const MSG_SUBSCRIBE_OK: u64 = 0x04;
const MSG_REQUEST_ERROR: u64 = 0x05;
const MSG_REQUEST_OK: u64 = 0x07;
const MSG_PUBLISH_DONE: u64 = 0x0B;
const MSG_TRACK_STATUS: u64 = 0x0D;
const MSG_GOAWAY: u64 = 0x10;
const MSG_FETCH: u64 = 0x16;
// 0x18 は draft-ietf-moq-transport-23 §9 Table 5 で "RESERVED (FETCH_OK in <= 22)" と
// 定義される。FETCH_OK は REQUEST_OK (0x07) に統合されたため、0x18 を受信した場合は
// 未知のメッセージ型として UNEXPECTED_MESSAGE でセッションを閉じる (§9 の MUST)。
const MSG_PUBLISH: u64 = 0x1D;
const MSG_PUBLISH_STATE_NOTIFY: u64 = 0x22;
// src/stream.rs の SETUP_STREAM_TYPE と同じ値。制御ストリームの先頭ではこの Type が
// stream type を兼ねるため、制御ストリームの 0x2F00 はワイヤに 1 回だけ書く。
const MSG_SETUP: u64 = 0x2F00;
// namespace 発見・告知機構 (draft-ietf-moq-transport-23 §4 Namespace Discovery)
const MSG_PUBLISH_NAMESPACE: u64 = 0x06;
const MSG_NAMESPACE: u64 = 0x08;
const MSG_NAMESPACE_DONE: u64 = 0x0E;
const MSG_PUBLISH_SKIPPED: u64 = 0x0F;
const MSG_SUBSCRIBE_NAMESPACE: u64 = 0x50;
const MSG_SUBSCRIBE_TRACKS: u64 = 0x51;

// ─── パラメータスコープテーブル (draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope)) ────

/// SUBSCRIBE で許可されるパラメータ型 (draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope))
///
/// 送信側の `send_subscribe` (src/session/subscription/send.rs) が request_id 発行前に
/// スコープ検証するため、および受信側の `Session::accept_peer_request` が API 経路で
/// 検証するために `pub(crate)` で公開している。
pub(crate) const SUBSCRIBE_ALLOWED_PARAMS: &[u64] = &[
    PARAM_AUTHORIZATION_TOKEN,
    // draft-ietf-moq-transport-23 §9.19.6 (RENDEZVOUS TIMEOUT Parameter):
    // "It MAY appear in a SUBSCRIBE message." 本ライブラリは値を解釈しないが、
    // 定義済みパラメータのため受理する。
    PARAM_RENDEZVOUS_TIMEOUT,
    PARAM_OBJECT_DELIVERY_TIMEOUT,
    PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_PAUSED,
    PARAM_LOCATION_FILTER,
    PARAM_GROUP_ORDER,
    PARAM_NEW_GROUP_REQUEST,
    PARAM_INCLUDE_PROPERTIES,
    PARAM_FILL_PARAMETERS,
    PARAM_SUBGROUP_FILTER,
    PARAM_OBJECTID_FILTER,
    PARAM_PRIORITY_FILTER,
    PARAM_OBJECT_PROPERTY_FILTER,
];

/// SUBSCRIBE_OK で許可されるパラメータ型 (draft-ietf-moq-transport-23 §9.19.16 (EXPIRES Parameter) /
/// §9.19.17 (LARGEST OBJECT Parameter) の MAY appear 列挙)
///
/// 送信側の `send_subscribe_ok` (src/session/subscription/send.rs) が状態遷移前に
/// スコープ検証するために `pub(crate)` で公開している。
pub(crate) const SUBSCRIBE_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES, PARAM_LARGEST_OBJECT];

/// REQUEST_OK で許可されるパラメータ型 (draft-ietf-moq-transport-23 §9.3 (REQUEST_OK))
///
/// これは codec 層が REQUEST_OK のワイヤ妥当性検証に用いる許可集合である。
/// §9.3 は応答 context ごとの許可パラメータを列挙し、その和集合は `EXPIRES` と
/// `LARGEST_OBJECT` の 2 型になる。本ライブラリが実装する PUBLISH_OK / FETCH_OK /
/// REQUEST_UPDATE_OK / TRACK_STATUS_OK の和集合はこの 2 型で尽き、namespace 系の初回応答
/// (PUBLISH_NAMESPACE_OK / SUBSCRIBE_NAMESPACE_OK / SUBSCRIBE_TRACKS_OK) は EXPIRES のみ、
/// 更新応答は EXPIRES と LARGEST_OBJECT を許す。
///
/// 和集合外のパラメータの受信は §9.19.1 (Parameter Scope) の MUST により
/// INVALID_PARAMETER で閉じる。decode 側はこの MUST に対応する検証であり、encode 側の
/// 同じ検証は非準拠のワイヤを生成しないためのライブラリの防御である。
///
/// 応答 context ごとの厳密な検証はセッション層が `*_OK_ALLOWED_PARAMS` で行う。
const REQUEST_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES, PARAM_LARGEST_OBJECT];

// ─── REQUEST_OK の応答 context 別許可パラメータ集合 ─────────────────
//
// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): REQUEST_OK (Type 0x07) は PUBLISH_OK /
// REQUEST_UPDATE_OK / TRACK_STATUS_OK が共有する単一ワイヤメッセージ。
// draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope) は許可されない context に出現したパラメータの受信を
// INVALID_PARAMETER でクローズすることを MUST で要求する。各集合は §9.3 の context 別列挙と
// 各 Parameter 節の "MAY appear in" から導出している (将来 draft 改版で変わりうる)。

/// PUBLISH_OK context で許可されるパラメータ型 (draft-ietf-moq-transport-23 §9.19.16 (EXPIRES Parameter) の MAY appear 列挙)
///
/// draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19) (Subscription parameters appear in
/// REQUEST_UPDATE, not PUBLISH_OK) により、subscription 更新用パラメータは
/// REQUEST_UPDATE (要求) に出現し、PUBLISH_OK は EXPIRES のみとなる。
pub(crate) const PUBLISH_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES];

/// REQUEST_UPDATE_OK context で許可されるパラメータ型 (subscription / fetch 共通)
///
/// draft-ietf-moq-transport-23 §9.19.16 (EXPIRES Parameter) / draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) のみ許可。
pub(crate) const REQUEST_UPDATE_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES, PARAM_LARGEST_OBJECT];

/// TRACK_STATUS_OK context で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): "TRACK_STATUS_OK: EXPIRES,
/// LARGEST_OBJECT"。EXPIRES は同じ Track に対して SUBSCRIBE_OK を返すなら提示した値であり
/// (draft-ietf-moq-transport-23 §9.19.16 (EXPIRES Parameter))、TRACK_STATUS 自身の期限を
/// 表すものではない。将来 draft 改版で許可集合が変わりうる。
pub(crate) const TRACK_STATUS_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES, PARAM_LARGEST_OBJECT];

// ─── REQUEST_UPDATE の context 別許可パラメータ集合 ─────────────────
//
// draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope): REQUEST_UPDATE は
// subscription / fetch / track status の 3 種で許可されるが、context ごとに
// 許可パラメータが異なる。各定数は draft-ietf-moq-transport-23 §9.19.2 以降の各 Parameter 節の
// "MAY appear in" スコープ定義から導出している (将来 draft 改版で変わりうる)。
// エンコード層の REQUEST_UPDATE_ALLOWED_PARAMS は全 context の和集合であり、
// context 別の厳密な検証はセッション層でこれらの定数を用いて行う。

/// FETCH context の REQUEST_UPDATE で許可されるパラメータ型 (draft-ietf-moq-transport-23 §9.19.2 (AUTHORIZATION TOKEN Parameter) / §9.19.7 (SUBSCRIBER PRIORITY Parameter))
pub(crate) const FETCH_UPDATE_ALLOWED_PARAMS: &[u64] =
    &[PARAM_AUTHORIZATION_TOKEN, PARAM_SUBSCRIBER_PRIORITY];

/// SUBSCRIBE (Subscription) context の REQUEST_UPDATE で許可されるパラメータ型
/// (draft-ietf-moq-transport-23 §3.3.2 (Range Filters): Range Filter 0x25-0x28 は
/// subscription の REQUEST_UPDATE に出現可能だが、TRACK_PROPERTY_FILTER (0x29) は
/// SUBSCRIBE_TRACKS 専用であるため除外する)
pub(crate) const SUBSCRIPTION_UPDATE_ALLOWED_PARAMS: &[u64] = &[
    PARAM_AUTHORIZATION_TOKEN,
    PARAM_OBJECT_DELIVERY_TIMEOUT,
    PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_PAUSED,
    PARAM_LOCATION_FILTER,
    PARAM_NEW_GROUP_REQUEST,
    PARAM_FILL_PARAMETERS,
    PARAM_SUBGROUP_FILTER,
    PARAM_OBJECTID_FILTER,
    PARAM_PRIORITY_FILTER,
    PARAM_OBJECT_PROPERTY_FILTER,
];

/// REQUEST_UPDATE で許可されるパラメータ型 (draft-ietf-moq-transport-23 §3.3.2 (Range Filters): subscriber からの REQUEST_UPDATE に Range Filter 出現可能)
const REQUEST_UPDATE_ALLOWED_PARAMS: &[u64] = &[
    PARAM_AUTHORIZATION_TOKEN,
    PARAM_OBJECT_DELIVERY_TIMEOUT,
    PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_PAUSED,
    PARAM_LOCATION_FILTER,
    PARAM_NEW_GROUP_REQUEST,
    PARAM_TRACK_NAMESPACE_PREFIX,
    PARAM_FILL_PARAMETERS,
    PARAM_SUBGROUP_FILTER,
    PARAM_OBJECTID_FILTER,
    PARAM_PRIORITY_FILTER,
    PARAM_OBJECT_PROPERTY_FILTER,
    PARAM_TRACK_PROPERTY_FILTER,
];

/// PUBLISH で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.8 (PUBLISH) の Parameters の列挙 (OBJECT_DELIVERY_TIMEOUT /
/// AUTHORIZATION_TOKEN / SUBGROUP_DELIVERY_TIMEOUT / EXPIRES / LARGEST_OBJECT / PAUSED /
/// SUBSCRIBER_PRIORITY / LOCATION_FILTER / GROUP_ORDER / FILL_PARAMETERS /
/// SUBSCRIBE_TRACKS_ID) と §9.19 各 Parameter 節の出現規定 (PUBLISH を含む) から再導出した
/// 11 種。Range Filter 等の PUBLISH 出現規定を持たない型は含めない。
///
/// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter) は FILL_PARAMETERS を
/// SUBSCRIBE / SUBSCRIBE_TRACKS / PUBLISH / REQUEST_UPDATE に出現可能とし、§3.4.1
/// (Opening and Closing Fill Fetch Streams) は PUBLISH 送信時の FILL_PARAMETERS でも
/// 初回 fill の fill fetch stream を開くと定める。
///
/// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter) は
/// SUBSCRIBE_TRACKS_ID を「SUBSCRIBE_TRACKS の結果として送る PUBLISH にだけ出現する」と
/// 定める。値は元の SUBSCRIBE_TRACKS の Request ID である (§3.6 (Subscribing to Tracks by
/// Prefix))。受信側は値を関連付け情報として保持し、対応する SUBSCRIBE_TRACKS を自側が
/// 送っていれば prefix の一致、同じ track の重複 PUBLISH、PUBLISH_SKIPPED 後の PUBLISH を
/// 検証する (§3.6 / §9.5.2 / §9.18)。対応する要求が見つからないことを理由に PUBLISH を
/// 拒否したりセッションを閉じたりはせず、通常の PUBLISH の検証と受理判断へ進む。送信側は
/// SUBSCRIBE_TRACKS 起因の PUBLISH にだけ指定する (`Session::send_publish` の doc 参照)。
///
/// draft-ietf-moq-transport-23 §3.6.2 (Parameters on SUBSCRIBE_TRACKS):
/// SUBSCRIBE_TRACKS 由来の PUBLISH には SUBSCRIBE_TRACKS の Parameters が
/// initial subscription parameters として明示的に載る (AUTHORIZATION TOKEN を除く)。
/// 受信した PUBLISH が SUBSCRIBE_TRACKS 起因かを判別する制御は行わず、全 PUBLISH で
/// 寛容に受理する。送信側 (アプリ) が正しく伝播する限り受信側の実害はない。
/// 伝播の構築には `MessageParameters::resulting_publish_parameters` を使う。
///
/// 送信側の `send_publish` (src/session/subscription/send.rs) が request_id 発行前に
/// スコープ検証するため、および受信側の `Session::accept_peer_request` が API 経路で
/// 検証するために `pub(crate)` で公開している。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(crate) const PUBLISH_ALLOWED_PARAMS: &[u64] = &[
    PARAM_OBJECT_DELIVERY_TIMEOUT,
    PARAM_AUTHORIZATION_TOKEN,
    PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    PARAM_EXPIRES,
    PARAM_LARGEST_OBJECT,
    PARAM_PAUSED,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_LOCATION_FILTER,
    PARAM_GROUP_ORDER,
    PARAM_FILL_PARAMETERS,
    PARAM_SUBSCRIBE_TRACKS_ID,
];

/// PUBLISH_STATE_NOTIFY で許可されるパラメータ型
/// (draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY) /
/// §9.19.9 (LOCATION FILTER Parameter) / §9.19.17 (LARGEST OBJECT Parameter) /
/// §9.19.18 (PAUSED Parameter) の MAY appear 列挙)
///
/// 送信側の `send_publish_state_notify` (src/session/subscription/send.rs) が
/// 状態遷移前にスコープ検証するために `pub(crate)` で公開している。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(crate) const PUBLISH_STATE_NOTIFY_ALLOWED_PARAMS: &[u64] =
    &[PARAM_PAUSED, PARAM_LOCATION_FILTER, PARAM_LARGEST_OBJECT];

/// FETCH で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.11 (FETCH): range は LOCATION_FILTER
/// パラメータで指定する。`PARAM_FILL_TIMEOUT` は draft-ietf-moq-transport-23
/// §9.19.5 で FETCH 直下と FILL_PARAMETERS 内の両方に出現可能なため残す。
/// Range Filter 0x25-0x28 は FETCH に出現可能 (§3.3.2 (Range Filters))。
/// TRACK_PROPERTY_FILTER (0x29) は SUBSCRIBE_TRACKS 専用のため含めない。
///
/// 送信側の `send_fetch` (src/session/fetch.rs) が request_id 発行前にスコープ検証するため、
/// および受信側の `Session::accept_peer_request` が API 経路で検証するために `pub(crate)` で
/// 公開している。
pub(crate) const FETCH_ALLOWED_PARAMS: &[u64] = &[
    PARAM_AUTHORIZATION_TOKEN,
    PARAM_FILL_TIMEOUT,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_GROUP_ORDER,
    PARAM_INCLUDE_PROPERTIES,
    PARAM_LOCATION_FILTER,
    PARAM_SUBGROUP_FILTER,
    PARAM_OBJECTID_FILTER,
    PARAM_PRIORITY_FILTER,
    PARAM_OBJECT_PROPERTY_FILTER,
];

/// FETCH_OK で許可されるパラメータ型 (draft-ietf-moq-transport-23 §9.3 (REQUEST_OK))
///
/// FETCH_OK は REQUEST_OK (Type 0x07) の別名であり、§9.3 の Parameters の列挙は
/// "FETCH_OK: EXPIRES, LARGEST_OBJECT" とする。§9.19.1 (Parameter Scope) は許可されない
/// パラメータを含むメッセージの受信を INVALID_PARAMETER で拒否する MUST を規定する。
///
/// 同じ REQUEST_OK でも FETCH の REQUEST_UPDATE_OK は Track Properties を運べない (§9.3)。
/// メッセージ型だけでは両者を区別できないため、Track Properties の可否は初回応答かどうかを
/// 知っているセッション層が判定する。
///
/// 送信側の `send_fetch_ok` (src/session/fetch.rs) が状態遷移前にスコープ検証するために
/// `pub(crate)` で公開している。
pub(crate) const FETCH_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES, PARAM_LARGEST_OBJECT];

/// TRACK_STATUS で許可されるパラメータ型
///
/// 送信側の `send_track_status` (src/session/track_status.rs) が request_id 発行前に
/// スコープ検証するため、および受信側の `Session::accept_peer_request` が API 経路で
/// 検証するために `pub(crate)` で公開している。
pub(crate) const TRACK_STATUS_ALLOWED_PARAMS: &[u64] =
    &[PARAM_AUTHORIZATION_TOKEN, PARAM_INCLUDE_PROPERTIES];

// ─── namespace 発見・告知 request の許可パラメータ集合 ───────────────
//
// draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope): "If a parameter appears in some other
// type of message, the receiving endpoint MUST close the session with INVALID_PARAMETER."
// 各集合は各メッセージ節が列挙する許可パラメータから導出している (将来 draft 改版で変わりうる)。

/// PUBLISH_NAMESPACE で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.13 (PUBLISH_NAMESPACE): "The only parameter that can appear
/// in a PUBLISH_NAMESPACE is AUTHORIZATION_TOKEN."
pub(crate) const PUBLISH_NAMESPACE_ALLOWED_PARAMS: &[u64] = &[PARAM_AUTHORIZATION_TOKEN];

/// SUBSCRIBE_NAMESPACE で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.14 (SUBSCRIBE_NAMESPACE): "The only parameter that can
/// appear in a SUBSCRIBE_NAMESPACE is AUTHORIZATION_TOKEN."
pub(crate) const SUBSCRIBE_NAMESPACE_ALLOWED_PARAMS: &[u64] = &[PARAM_AUTHORIZATION_TOKEN];

/// SUBSCRIBE_TRACKS で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.17 (SUBSCRIBE_TRACKS) が列挙する 14 種をそのまま採る
/// (OBJECT_DELIVERY_TIMEOUT / AUTHORIZATION_TOKEN / SUBGROUP_DELIVERY_TIMEOUT / PAUSED /
/// SUBSCRIBER_PRIORITY / LOCATION_FILTER / GROUP_ORDER / FILL_PARAMETERS / SUBGROUP_FILTER /
/// OBJECTID_FILTER / PRIORITY_FILTER / OBJECT_PROPERTY_FILTER / TRACK_PROPERTY_FILTER /
/// INCLUDE_PROPERTIES)。
///
/// draft-ietf-moq-transport-23 §3.6.2 (Parameters on SUBSCRIBE_TRACKS): "Parameters that only
/// apply to a SUBSCRIBE for a single Track, such as RENDEZVOUS_TIMEOUT and NEW_GROUP_REQUEST,
/// cannot appear in SUBSCRIBE_TRACKS." のため、SUBSCRIBE が許可する 2 型
/// (RENDEZVOUS_TIMEOUT / NEW_GROUP_REQUEST) は含めない。単一 Track の購読にだけ意味を持つ
/// 値を namespace 単位の購読へ載せると、どの Track に対する値か決まらないためである。
/// AUTHORIZATION_TOKEN と TRACK_PROPERTY_FILTER は SUBSCRIBE_TRACKS 自体に作用し、それ以外は
/// resulting PUBLISH の initial Subscription parameters になる (同 §3.6.2 / §9.19.2 /
/// §9.19.14)。
///
/// 許可されないパラメータの受信は §9.19.1 (Parameter Scope) の MUST により
/// INVALID_PARAMETER でセッションを閉じる。節番号・規則は draft 由来であり将来 draft 改定で
/// 変わる可能性がある。
pub(crate) const SUBSCRIBE_TRACKS_ALLOWED_PARAMS: &[u64] = &[
    PARAM_OBJECT_DELIVERY_TIMEOUT,
    PARAM_AUTHORIZATION_TOKEN,
    PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    PARAM_PAUSED,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_LOCATION_FILTER,
    PARAM_GROUP_ORDER,
    PARAM_FILL_PARAMETERS,
    PARAM_SUBGROUP_FILTER,
    PARAM_OBJECTID_FILTER,
    PARAM_PRIORITY_FILTER,
    PARAM_OBJECT_PROPERTY_FILTER,
    PARAM_TRACK_PROPERTY_FILTER,
    PARAM_INCLUDE_PROPERTIES,
];

/// SUBSCRIBE_NAMESPACE の REQUEST_UPDATE で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "SUBSCRIBE_NAMESPACE:
/// AUTHORIZATION_TOKEN, TRACK_NAMESPACE_PREFIX"。Track Namespace Prefix の更新は
/// §9.19.20 (TRACK_NAMESPACE_PREFIX Parameter) で行う。
pub(crate) const SUBSCRIBE_NAMESPACE_UPDATE_ALLOWED_PARAMS: &[u64] =
    &[PARAM_AUTHORIZATION_TOKEN, PARAM_TRACK_NAMESPACE_PREFIX];

/// SUBSCRIBE_TRACKS の REQUEST_UPDATE で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "SUBSCRIBE_TRACKS:
/// AUTHORIZATION_TOKEN, PAUSED, TRACK_PROPERTY_FILTER, TRACK_NAMESPACE_PREFIX"。
/// PAUSED は今後 PUBLISH される track に対する初期状態だけを変え、既存 subscription には
/// 影響しない (§9.19.18 (PAUSED Parameter))。TRACK_PROPERTY_FILTER は同じく今後の
/// PUBLISH の選別に使う (§9.19.14 (TRACK PROPERTY FILTER Parameter))。
pub(crate) const SUBSCRIBE_TRACKS_UPDATE_ALLOWED_PARAMS: &[u64] = &[
    PARAM_AUTHORIZATION_TOKEN,
    PARAM_PAUSED,
    PARAM_TRACK_PROPERTY_FILTER,
    PARAM_TRACK_NAMESPACE_PREFIX,
];

/// PUBLISH_NAMESPACE の REQUEST_UPDATE で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "PUBLISH_NAMESPACE:
/// AUTHORIZATION_TOKEN"。購読者が PUBLISH_NAMESPACE を受理した後に、publisher が認可
/// トークンを更新するために使う。
pub(crate) const PUBLISH_NAMESPACE_UPDATE_ALLOWED_PARAMS: &[u64] = &[PARAM_AUTHORIZATION_TOKEN];

/// PUBLISH_NAMESPACE_OK / SUBSCRIBE_NAMESPACE_OK / SUBSCRIBE_TRACKS_OK で許可される
/// パラメータ型 (初回応答)
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): "PUBLISH_NAMESPACE_OK: EXPIRES" /
/// "SUBSCRIBE_NAMESPACE_OK: EXPIRES" / "SUBSCRIBE_TRACKS_OK: EXPIRES"。
pub(crate) const NAMESPACE_INITIAL_OK_ALLOWED_PARAMS: &[u64] = &[PARAM_EXPIRES];

/// namespace 系 request の REQUEST_UPDATE_OK で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): "REQUEST_UPDATE_OK: EXPIRES,
/// LARGEST_OBJECT"。初回応答 (PUBLISH_NAMESPACE_OK など) は EXPIRES だけを許すため、
/// 更新応答とは別の集合を使う。
pub(crate) const NAMESPACE_UPDATE_OK_ALLOWED_PARAMS: &[u64] =
    &[PARAM_EXPIRES, PARAM_LARGEST_OBJECT];

/// NAMESPACE で許可されるパラメータ型
///
/// draft-ietf-moq-transport-23 §9.15 (NAMESPACE) は Parameters を "Section 9.19 で定義する"
/// とするだけで明示リストを持たない。§9.19 の各 Parameter 節も NAMESPACE を出現先に
/// 挙げていないため、§9.19.1 (Parameter Scope) の MUST に従い空集合として検証する。
/// 将来 draft が NAMESPACE 用のパラメータを追加した場合は、この集合を更新する。
pub(crate) const NAMESPACE_ALLOWED_PARAMS: &[u64] = &[];

// ─── 共通型 ──────────────────────────────────────────────────
//
// `TrackNamespace` / `Location` は message_parameter.rs からも使用されるため、
// 循環依存を避けるため `common` モジュールに定義し、ここでは再エクスポートする。

// ─── メッセージに共通するベース型 ──────────────────────────────

/// request_id と TrackNamespace をバッファにエンコードする (namespace 系メッセージの骨格前半)
///
/// SUBSCRIBE / PUBLISH / TRACK_STATUS はいずれも Request ID (vi64) の次に Track Namespace が
/// 続く (PUBLISH はその後に Track Name などが続き、TRACK_STATUS は SUBSCRIBE と同じ
/// フィールド配置。draft-ietf-moq-transport-23 §9 各メッセージ節)。
fn encode_request_id_and_namespace(
    request_id: u64,
    ns: &TrackNamespace,
    buf: &mut Vec<u8>,
) -> Result<(), MessageError> {
    varint::encode(request_id, buf);
    ns.encode_to(buf);
    Ok(())
}

/// request_id と TrackNamespace をバッファの `pos` 位置からデコードする (namespace 系メッセージの骨格前半)
fn decode_request_id_and_namespace(
    payload: &[u8],
    pos: &mut usize,
) -> Result<(u64, TrackNamespace), MessageError> {
    let (request_id, n) = varint::decode(&payload[*pos..])?;
    *pos += n;
    let ns = TrackNamespace::decode_from(payload, pos)?;
    Ok((request_id, ns))
}

/// request_id + TrackNamespace + Parameters のメッセージ本体をエンコードする
///
/// PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS が共有する骨格である。
/// `allowed_params` に含まれないパラメータは INVALID_PARAMETER で拒否する
/// (draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope))。
fn encode_namespace_request_body(
    request_id: u64,
    track_namespace: &TrackNamespace,
    parameters: &MessageParameters,
    allowed_params: &[u64],
    buf: &mut Vec<u8>,
) -> Result<(), MessageError> {
    parameters.validate_scope(allowed_params)?;
    encode_request_id_and_namespace(request_id, track_namespace, buf)?;
    parameters.encode(buf)?;
    Ok(())
}

/// request_id + TrackNamespace + Parameters のメッセージ本体をデコードする
fn decode_namespace_request_body(
    payload: &[u8],
    allowed_params: &[u64],
) -> Result<(u64, TrackNamespace, MessageParameters, usize), MessageError> {
    let mut pos = 0;
    let (request_id, track_namespace) = decode_request_id_and_namespace(payload, &mut pos)?;
    let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
    pos += n;
    parameters.validate_scope(allowed_params)?;
    Ok((request_id, track_namespace, parameters, pos))
}

/// request_id + TrackNamespace + Track Name + Parameters のメッセージ本体をエンコードする
///
/// SUBSCRIBE と TRACK_STATUS が共有する骨格である。Full Track Name の長さ制限
/// (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure)) と空の Track Name の
/// 禁止 (§2.4.1 (Track Naming)) を送出前に検証する。
fn encode_track_request_body(
    request_id: u64,
    track_namespace: &TrackNamespace,
    track_name: &[u8],
    parameters: &MessageParameters,
    allowed_params: &[u64],
    buf: &mut Vec<u8>,
) -> Result<(), MessageError> {
    // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の 4096 バイト制限
    validate_full_track_name(track_namespace, track_name)?;
    // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は送出しない
    validate_track_name(track_name)?;
    parameters.validate_scope(allowed_params)?;
    encode_request_id_and_namespace(request_id, track_namespace, buf)?;
    encode_track_name(track_name, buf);
    parameters.encode(buf)?;
    Ok(())
}

/// request_id + TrackNamespace + Track Name + Parameters のメッセージ本体をデコードする
fn decode_track_request_body(
    payload: &[u8],
    allowed_params: &[u64],
) -> Result<(u64, TrackNamespace, Vec<u8>, MessageParameters, usize), MessageError> {
    let mut pos = 0;
    let (request_id, track_namespace) = decode_request_id_and_namespace(payload, &mut pos)?;
    let track_name = decode_track_name(payload, &mut pos)?;
    // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の 4096 バイト制限
    validate_full_track_name(&track_namespace, &track_name)?;
    // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は PROTOCOL_VIOLATION
    validate_track_name(&track_name)?;
    let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
    pos += n;
    parameters.validate_scope(allowed_params)?;
    Ok((request_id, track_namespace, track_name, parameters, pos))
}

/// Reason Phrase (draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure)) — UTF-8 文字列、最大 1024 バイト。
/// 将来 draft 改定で上限値や節番号が変更される可能性がある。
#[derive(Debug, Clone, PartialEq)]
pub struct ReasonPhrase(String);

impl ReasonPhrase {
    /// 内部文字列の参照を返す
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 文字列から ReasonPhrase を構築する
    ///
    /// 1024 バイトを超える場合は `MessageError::ReasonPhraseTooLong` を返す
    /// (draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure))。
    pub fn new(s: impl Into<String>) -> Result<Self, MessageError> {
        let s = s.into();
        if s.len() > 1024 {
            return Err(MessageError::ReasonPhraseTooLong);
        }
        Ok(Self(s))
    }

    fn encode_to(&self, buf: &mut Vec<u8>) {
        varint::encode(self.0.len() as u64, buf);
        buf.extend_from_slice(self.0.as_bytes());
    }

    fn decode_from(buf: &[u8], pos: &mut usize) -> Result<Self, MessageError> {
        let (len, n) = varint::decode(&buf[*pos..])?;
        *pos += n;
        // draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure) / §12.2
        // (Session Termination Codes): 1024 バイトを超える Reason Phrase の受信は
        // FIELD_LENGTH_EXCEEDED (0x401) でセッションを閉じる (MUST)。
        if len > 1024 {
            return Err(MessageError::ReasonPhraseTooLong);
        }
        let len = varint::checked_len(len, buf[*pos..].len())?;
        let s = core::str::from_utf8(&buf[*pos..*pos + len])
            .map_err(|_| MessageError::ProtocolViolation("reason phrase is not valid UTF-8"))?
            .to_string();
        *pos += len;
        Ok(Self(s))
    }
}

// ─── メッセージ型 ─────────────────────────────────────────────

/// SETUP メッセージ (draft-ietf-moq-transport-23 §9.1 (SETUP))
#[derive(Debug, Clone, PartialEq)]
pub struct Setup {
    /// 交換する Setup Options (draft-ietf-moq-transport-23 §9.1 (SETUP))
    pub options: SetupOptions,
}

impl Setup {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.options.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (options, n) = SetupOptions::decode(payload)?;
        Ok((Self { options }, n))
    }
}

/// GOAWAY メッセージ (draft-ietf-moq-transport-23 §9.2 (GOAWAY))
///
/// draft-ietf-moq-transport-23 Appendix A.5 (Since draft-ietf-moq-transport-18):
/// Request ID フィールドは削除された。Message Body は New Session URI + Timeout のみ。
#[derive(Debug, Clone, PartialEq)]
pub struct Goaway {
    /// 新しいセッション URI (最大 8192 バイト)
    pub new_session_uri: Vec<u8>,
    /// タイムアウト (varint)
    pub timeout: u64,
}

impl Goaway {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY) / §12.2 (Session Termination Codes):
        // New Session URI は最大 8192 バイトであり、超過は FIELD_LENGTH_EXCEEDED (0x401)。
        if self.new_session_uri.len() > 8192 {
            return Err(MessageError::FieldLengthExceeded(
                "new session URI too long (max 8192)",
            ));
        }
        varint::encode(self.new_session_uri.len() as u64, buf);
        buf.extend_from_slice(&self.new_session_uri);
        varint::encode(self.timeout, buf);
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    ///
    /// Timeout 以降に余剰バイトがある場合は呼び出し側 (`ControlMessage::decode`) の
    /// 末尾長一致検証が draft-ietf-moq-transport-23 §9 (Control Messages) に従い
    /// MALFORMED_MESSAGE にする。
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (uri_len, n) = varint::decode(&payload[pos..])?;
        pos += n;
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY) / §12.2 (Session Termination Codes):
        // New Session URI は最大 8192 バイトであり、超過は FIELD_LENGTH_EXCEEDED (0x401)。
        if uri_len > 8192 {
            return Err(MessageError::FieldLengthExceeded(
                "new session URI too long (max 8192)",
            ));
        }
        let uri_len = varint::checked_len(uri_len, payload[pos..].len())?;
        let new_session_uri = payload[pos..pos + uri_len].to_vec();
        pos += uri_len;
        let (timeout, n) = varint::decode(&payload[pos..])?;
        pos += n;
        Ok((
            Self {
                new_session_uri,
                timeout,
            },
            pos,
        ))
    }
}

/// REQUEST_OK メッセージ (draft-ietf-moq-transport-23 §9.3 (REQUEST_OK))
#[derive(Debug, Clone, PartialEq)]
pub struct RequestOk {
    /// 応答に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.3 (REQUEST_OK))
    pub parameters: MessageParameters,
    /// 応答に付随するトラック プロパティ (draft-ietf-moq-transport-23 §9.3 (REQUEST_OK))
    pub track_properties: TrackProperties,
}

impl RequestOk {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.parameters.validate_scope(REQUEST_OK_ALLOWED_PARAMS)?;
        self.parameters.encode(buf)?;
        self.track_properties.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    ///
    /// 末尾の `TrackProperties::decode` は残スライス全体を消費するため、消費バイト数は
    /// 常に `payload.len()` となる (ControlMessage 側の末尾長一致検証は no-op になる)。
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
        pos += n;
        parameters.validate_scope(REQUEST_OK_ALLOWED_PARAMS)?;
        let track_properties = TrackProperties::decode(&payload[pos..])?;
        pos = payload.len();
        Ok((
            Self {
                parameters,
                track_properties,
            },
            pos,
        ))
    }
}

/// REDIRECT Error Detail の Type 値 (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))
const ERROR_DETAIL_REDIRECT: u64 = 0x01;

/// UNSUPPORTED_PROPERTY Error Detail の Type 値
/// (draft-ietf-moq-transport-23 §9.4.2.2 (UNSUPPORTED_PROPERTY))
const ERROR_DETAIL_UNSUPPORTED_PROPERTY: u64 = 0x02;

/// Error Detail の値長の上限 (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))
///
/// "The maximum length of a value is 2^16-1 bytes." Length が上限を超える KVP を
/// 受信した場合は FIELD_LENGTH_EXCEEDED でセッションを閉じる (MUST)。
const MAX_ERROR_DETAIL_LENGTH: u64 = 65_535;

/// リダイレクト情報 (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))
///
/// Error Code = REDIRECT の REQUEST_ERROR に付加される REDIRECT Error Detail の値である。
/// Connect URI 長が 0 なら現在のセッションの URI を使うことが推奨される (SHOULD)。
/// Track Namespace と Track Name はまとめて Redirect target と呼ばれ、リダイレクト先の
/// 要求が使う Full Track Name になる。そのため track-scoped request 向けの Redirect target の
/// Track Name は 1 バイト以上でなければならない (draft-ietf-moq-transport-23 §2.4.1
/// (Track Naming))。一方 namespace-scoped リクエスト (SUBSCRIBE_NAMESPACE /
/// PUBLISH_NAMESPACE / SUBSCRIBE_TRACKS) 向けでは Track Name は意味を持たず、空でなければ
/// ならない (MUST)。非空なら INVALID_FIELD でセッションを閉じる。
///
/// この型自体は空の Track Name を表現できる。ワイヤの decode は REQUEST_ERROR の応答先が
/// track-scoped か namespace-scoped かを知らないため、空の可否を一律には判定できない。
/// 応答先の request を知っている Session 層が request 種別に応じて検証する。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
#[derive(Debug, Clone, PartialEq)]
pub struct Redirect {
    /// リダイレクト先の Connect URI (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))
    pub connect_uri: Vec<u8>,
    /// リダイレクト先のトラック名前空間 (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))
    pub track_namespace: TrackNamespace,
    /// リダイレクト先のトラック名 (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))
    pub track_name: Vec<u8>,
}

impl Redirect {
    fn encode_to(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の
        // 最大長は 4,096 バイトであり、超過は FIELD_LENGTH_EXCEEDED でセッションを閉じる
        // (MUST)。§9.4.2.1 (REDIRECT) は Track Namespace と Track Name をまとめて
        // "Redirect target" と呼び、§2.4.1 (Track Naming) のとおりこれは Full Track Name
        // そのものであるため、同じ上限を適用する。
        // Track Name の空の可否は応答先の request の種別で変わる (§9.4.2.1) ため、
        // 文脈を持たないここでは検証しない。
        validate_full_track_name(&self.track_namespace, &self.track_name)?;
        varint::encode(self.connect_uri.len() as u64, buf);
        buf.extend_from_slice(&self.connect_uri);
        self.track_namespace.encode_to(buf);
        encode_track_name(&self.track_name, buf);
        Ok(())
    }

    fn decode_from(buf: &[u8], pos: &mut usize) -> Result<Self, MessageError> {
        // server 受信時の非ゼロ Connect URI 長の拒否はここでは行わない。decode 時点では
        // 自 role が不明なため、Session 層の `handle_peer_request_error`
        // (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT)) で検証する。
        // Redirect target の Track Name は、応答先が track-scoped なら 1 バイト以上
        // (§2.4.1 (Track Naming))、namespace-scoped なら空 (§9.4.2.1) でなければならない。
        // REQUEST_ERROR の decode だけでは応答先の種別を特定できないため、ここでは空の可否を
        // 判定せず、request の種別を知っている Session 層が検証する。
        let (uri_len, n) = varint::decode(&buf[*pos..])?;
        *pos += n;
        let uri_len = varint::checked_len(uri_len, buf[*pos..].len())?;
        let connect_uri = buf[*pos..*pos + uri_len].to_vec();
        *pos += uri_len;
        let track_namespace = TrackNamespace::decode_from(buf, pos)?;
        let track_name = decode_track_name(buf, pos)?;
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Redirect target は
        // Full Track Name であるため 4,096 バイト上限を decode 側でも検証する
        // (FIELD_LENGTH_EXCEEDED で MUST close)
        validate_full_track_name(&track_namespace, &track_name)?;
        Ok(Self {
            connect_uri,
            track_namespace,
            track_name,
        })
    }
}

/// 未対応の Mandatory Track Property (draft-ietf-moq-transport-23 §9.4.2.2 (UNSUPPORTED_PROPERTY))
///
/// Error Code = UNSUPPORTED_EXTENSION の REQUEST_ERROR に付加され、送信側が理解できなかった
/// Mandatory Track Property (draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track
/// Properties)) の Property Type を伝える。この型は複数インスタンスを許すため、理解できない
/// 型ごとに 1 つの Detail を載せられる (§9.4.2.2 の SHOULD)。
///
/// Type は偶数 0x02 のため、KVP の値は Property Type の vi64 そのものであり Length
/// フィールドを持たない (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))。
///
/// [`property_type`](Self::property_type) は Mandatory Track Property の範囲
/// (0x4000-0x7FFF) のうち GREASE 値 (§13 (Grease)) でない型でなければならない
/// (§9.4.2.2 の "the Property Type (vi64) of a Mandatory Track Property" / §3.7)。
/// `ErrorDetails` のエンコードは送信前にこの条件を検証する。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedProperty {
    /// 理解できなかった Mandatory Track Property の Property Type
    pub property_type: u64,
}

/// REQUEST_ERROR の Error Detail (draft-ietf-moq-transport-23 §9.4.2 (Error Details))
///
/// Error Detail の型と値の対応は "MOQT Error Detail Types" レジストリ
/// (draft-ietf-moq-transport-23 §16.11 (Error Detail Types)) が定める。
/// 受信側が知らない型は無視し、既知の型でも当該 Error Code に適用されないものは無視する
/// (MUST)。同じ型の重複は、型の定義が複数インスタンスを明示的に許可しない限り
/// 送信側の MUST NOT 違反である。この節番号・規則は draft 由来であり将来の draft 改版で
/// 変わる可能性がある。
#[derive(Debug, Clone, PartialEq)]
pub enum ErrorDetail {
    /// Type 0x01: REDIRECT (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))
    ///
    /// リダイレクト先を指示する Detail であり、Error Code = REDIRECT でのみ意味を持つ。
    /// Error Code = REDIRECT の REQUEST_ERROR はこの Detail を必ず 1 つ含む。
    Redirect(Redirect),
    /// Type 0x02: UNSUPPORTED_PROPERTY
    /// (draft-ietf-moq-transport-23 §9.4.2.2 (UNSUPPORTED_PROPERTY))
    ///
    /// 理解できなかった Mandatory Track Property の型を伝える Detail であり、
    /// Error Code = UNSUPPORTED_EXTENSION でのみ意味を持つ。定義が複数インスタンスを
    /// 明示的に許可するため、複数の Property Type をそれぞれ別の Detail で運べる。
    UnsupportedProperty(UnsupportedProperty),
}

impl ErrorDetail {
    /// KVP の Type 値を返す
    fn detail_type(&self) -> u64 {
        match self {
            Self::Redirect(_) => ERROR_DETAIL_REDIRECT,
            Self::UnsupportedProperty(_) => ERROR_DETAIL_UNSUPPORTED_PROPERTY,
        }
    }

    /// この Error Detail が `error_code` の REQUEST_ERROR に適用されるかを返す
    ///
    /// draft-ietf-moq-transport-23 §9.4.2 (Error Details): "Each Error Detail type specifies
    /// which Error Codes it can accompany." 適用されない Detail は受信時に無視する (MUST)。
    fn applies_to(&self, error_code: u64) -> bool {
        match self {
            Self::Redirect(_) => error_code == REQUEST_REDIRECT,
            Self::UnsupportedProperty(_) => error_code == REQUEST_UNSUPPORTED_EXTENSION,
        }
    }
}

/// Mandatory Track Property の型かどうかを返す
///
/// draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track Properties): 0x4000-0x7FFF
/// が Mandatory Track Property の範囲であり、同範囲の GREASE 値
/// (draft-ietf-moq-transport-23 §13 (Grease)) は Mandatory Track Property ではない。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
fn is_mandatory_track_property_type(property_type: u64) -> bool {
    (crate::track_properties::MANDATORY_TRACK_PROPERTY_MIN
        ..=crate::track_properties::MANDATORY_TRACK_PROPERTY_MAX)
        .contains(&property_type)
        && !crate::grease::is_grease(property_type)
}

/// REQUEST_ERROR の Error Details 列 (draft-ietf-moq-transport-23 §9.4.2 (Error Details))
///
/// ワイヤ上は Error Reason の後ろからメッセージ末尾までを占める Delta Type 付きの
/// Key-Value-Pair 列である (draft-ietf-moq-transport-23 §9.4.1 (REQUEST_ERROR Message
/// Format) / §8.3 (Key-Value-Pair Structure))。未知の型と、既知でも当該 Error Code に
/// 適用されない型は受信時に取り込まない (MUST ignore) ため、この型が保持するのは
/// 受信側が解釈した Detail だけになる。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ErrorDetails(Vec<ErrorDetail>);

impl ErrorDetails {
    /// Detail を 1 つも持たない Error Details を作成する
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Detail を末尾に追加する
    pub fn push(&mut self, detail: ErrorDetail) {
        self.0.push(detail);
    }

    /// Detail 数を返す
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Detail が 1 つも無いかを返す
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Detail のスライスを返す
    pub fn as_slice(&self) -> &[ErrorDetail] {
        &self.0
    }

    /// REDIRECT Detail を返す
    ///
    /// Error Code = REDIRECT の REQUEST_ERROR では必ず 1 つ存在する。それ以外の
    /// Error Code では `None` を返す。
    pub fn redirect(&self) -> Option<&Redirect> {
        self.0.iter().find_map(|detail| match detail {
            ErrorDetail::Redirect(redirect) => Some(redirect),
            ErrorDetail::UnsupportedProperty(_) => None,
        })
    }

    /// UNSUPPORTED_PROPERTY Detail の Property Type を出現順に返す
    ///
    /// UNSUPPORTED_PROPERTY は複数インスタンスを許す型
    /// (draft-ietf-moq-transport-23 §9.4.2.2 (UNSUPPORTED_PROPERTY)) のため、
    /// Detail と同じ個数の要素を返す。Error Code = UNSUPPORTED_EXTENSION 以外では
    /// 適用外の Detail を保持しないため空になる。
    pub fn unsupported_properties(&self) -> Vec<u64> {
        self.0
            .iter()
            .filter_map(|detail| match detail {
                ErrorDetail::UnsupportedProperty(unsupported) => Some(unsupported.property_type),
                ErrorDetail::Redirect(_) => None,
            })
            .collect()
    }

    /// `error_code` に適用される Detail だけを残した複製を返す
    ///
    /// decode 済みメッセージを直接受け取る API 経路では、ワイヤの decode が行う適用規則
    /// (draft-ietf-moq-transport-23 §9.4.2 (Error Details)) を通らないメッセージを構築できる。
    /// Session はイベントへ載せる前にこのメソッドで適用外の Detail を取り除き、ワイヤ経由の
    /// メッセージと同じ解釈に揃える。
    pub(crate) fn applicable(&self, error_code: u64) -> Self {
        Self(
            self.0
                .iter()
                .filter(|detail| detail.applies_to(error_code))
                .cloned()
                .collect(),
        )
    }

    /// Error Details の KVP 列を `buf` に追記する
    ///
    /// `error_code` と [`ErrorDetail::applies_to`] の整合を検証し、適用外の Detail や
    /// 単一インスタンスのみ許す型の重複を `ProtocolViolation` として拒否する。
    /// 受信側は適用外の Detail を無視する (draft-ietf-moq-transport-23 §9.4.2) ため、
    /// 送信側が同じ形を生成すると decode で落ちて往復が崩れる。その不整合を送信前に防ぐ。
    /// Error Code = REDIRECT のときは REDIRECT Detail が必須であり、欠落も拒否する
    /// (§9.4.2.1)。
    ///
    /// UNSUPPORTED_PROPERTY Detail の値は Mandatory Track Property の Property Type である
    /// (§9.4.2.2)。§3.7 (Mandatory to Understand Track Properties) の範囲 (0x4000-0x7FFF) に
    /// 入らない型と、同範囲の GREASE 値 (§13 (Grease)) はこの Detail の対象になり得ないため
    /// 送信側で拒否する。
    ///
    /// # Errors
    ///
    /// - 適用されない Detail、単一インスタンス型の重複、REDIRECT Detail の欠落:
    ///   `ProtocolViolation`
    /// - Mandatory Track Property の範囲外または GREASE 値の Property Type を持つ
    ///   UNSUPPORTED_PROPERTY Detail: `ProtocolViolation`
    /// - REDIRECT の値長が 2^16-1 バイトを超える: `FieldLengthExceeded`
    /// - Redirect target の Full Track Name が 4,096 バイトを超える: `FieldLengthExceeded`
    ///   (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure))
    fn encode(&self, error_code: u64, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        let mut seen_redirect = false;
        for detail in &self.0 {
            if !detail.applies_to(error_code) {
                return Err(MessageError::ProtocolViolation(
                    "error detail is not defined for this error code",
                ));
            }
            match detail {
                ErrorDetail::Redirect(_) => {
                    // draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) は単一インスタンス
                    // のみを定義する。多重は送信側の MUST NOT 違反であり生成を拒否する。
                    if seen_redirect {
                        return Err(MessageError::ProtocolViolation(
                            "duplicate REDIRECT error detail",
                        ));
                    }
                    seen_redirect = true;
                }
                // draft-ietf-moq-transport-23 §9.4.2.2 (UNSUPPORTED_PROPERTY) は複数
                // インスタンスを明示的に許可するため、重複を拒否しない。
                // 値は "the Property Type (vi64) of a Mandatory Track Property" であり、
                // §3.7 (Mandatory to Understand Track Properties) の範囲外の型と、同範囲の
                // GREASE 値 (§13 (Grease)) はこの Detail が指す対象になり得ない。送信側で
                // そのような Detail を生成しないよう拒否する。
                ErrorDetail::UnsupportedProperty(unsupported) => {
                    if !is_mandatory_track_property_type(unsupported.property_type) {
                        return Err(MessageError::ProtocolViolation(
                            "unsupported property type is not a mandatory track property",
                        ));
                    }
                }
            }
        }
        if error_code == REQUEST_REDIRECT && !seen_redirect {
            // draft-ietf-moq-transport-23 §9.4.2.1: "It accompanies Error Code REDIRECT and MUST be present when the
            // Error Code is REDIRECT."
            return Err(MessageError::ProtocolViolation(
                "REQUEST_ERROR with REDIRECT error code requires a REDIRECT error detail",
            ));
        }
        // Delta Type は直前の Type からの差分であるため、Type の昇順に並べて書き出す。
        // 単一インスタンス型の重複は上で拒否済みなので、ソートで意味は変わらない。
        let mut sorted: Vec<&ErrorDetail> = self.0.iter().collect();
        sorted.sort_by_key(|detail| detail.detail_type());
        let mut prev_type = 0;
        for detail in sorted {
            crate::kvp::encode_delta_key(prev_type, detail.detail_type(), buf);
            match detail {
                ErrorDetail::Redirect(redirect) => encode_redirect_detail(redirect, buf)?,
                // Type 0x02 は偶数型のため、Property Type の vi64 だけを書く
                // (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))。
                ErrorDetail::UnsupportedProperty(unsupported) => {
                    varint::encode(unsupported.property_type, buf);
                }
            }
            prev_type = detail.detail_type();
        }
        Ok(())
    }

    /// `buf` の `pos` からメッセージ末尾まで Error Details の KVP 列をデコードする
    ///
    /// `error_code` は REDIRECT Detail の必須性と適用規則の判定に使う。
    /// 未知の型は値の形式だけ KVP の規則に従って読み飛ばして無視する
    /// (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))。同じ未知 Type が
    /// 複数回出現しても許可する (§9.4.2 の MUST)。既知の型でも `error_code` に適用されない
    /// ものは読み飛ばして保持しない (§9.4.2 の MUST ignore)。
    ///
    /// # Errors
    ///
    /// - `pos` が `buf` の末尾に達する前に varint が尽きた: `UnexpectedEof`
    /// - 奇数型の Length が 2^16-1 バイトを超えた: `FieldLengthExceeded`
    /// - 奇数型の Length が残りバイトを超える、REDIRECT の Length が REDIRECT 構造と
    ///   一致しない: `MalformedKeyValue`
    /// - 単一インスタンスのみ許す既知型 (REDIRECT) が重複した: `ProtocolViolation`
    /// - Error Code = REDIRECT なのに REDIRECT Detail が無い: `MalformedMessage`
    fn decode_from(buf: &[u8], pos: &mut usize, error_code: u64) -> Result<Self, MessageError> {
        let mut details = Vec::new();
        let mut prev_type = 0;
        let mut seen_redirect = false;
        while *pos < buf.len() {
            let (detail_type, _) = crate::kvp::decode_delta_key(prev_type, buf, pos)?;
            match detail_type {
                ERROR_DETAIL_REDIRECT => {
                    // §9.4.2.1 は単一インスタンスのみを定義する。多重は送信側の MUST NOT
                    // 違反であり、KVP 列の構造としても不正なため ProtocolViolation にする。
                    if seen_redirect {
                        return Err(MessageError::ProtocolViolation(
                            "duplicate REDIRECT error detail",
                        ));
                    }
                    seen_redirect = true;
                    let redirect = decode_redirect_detail(buf, pos)?;
                    // 適用されない Error Code では意味を持たないため保持しない (§9.4.2)。
                    if error_code == REQUEST_REDIRECT {
                        details.push(ErrorDetail::Redirect(redirect));
                    }
                }
                ERROR_DETAIL_UNSUPPORTED_PROPERTY => {
                    // 偶数 Type の Value は vi64 そのもの (§8.3 (Key-Value-Pair Structure))。
                    // 値は Property Type 1 つであり、複数インスタンスが許可されているため
                    // 重複検査はしない (§9.4.2.2 (UNSUPPORTED_PROPERTY))。
                    let (property_type, n) = varint::decode(&buf[*pos..])?;
                    *pos += n;
                    // 適用されない Error Code では意味を持たないため保持しない (§9.4.2)。
                    if error_code == REQUEST_UNSUPPORTED_EXTENSION {
                        details.push(ErrorDetail::UnsupportedProperty(UnsupportedProperty {
                            property_type,
                        }));
                    }
                }
                // 未知の型は KVP の形式だけ読み飛ばして無視する (§9.4.2)。
                _ => skip_error_detail_value(buf, pos, detail_type)?,
            }
            prev_type = detail_type;
        }
        if error_code == REQUEST_REDIRECT && !seen_redirect {
            // draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT): "An endpoint that receives a
            // REQUEST_ERROR with Error Code REDIRECT and no REDIRECT Error Detail MUST close
            // the session with MALFORMED_MESSAGE."
            return Err(MessageError::MalformedMessage(
                "REQUEST_ERROR with REDIRECT error code has no REDIRECT error detail",
            ));
        }
        Ok(Self(details))
    }
}

/// 未知の Error Detail の値を KVP の規則に従って読み飛ばす
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 偶数 Type の Value は
/// vi64 1 つ、奇数 Type の Value は Length (vi64) + その長さのバイト列である。
/// 型を知らなくてもこの形式だけで値を読み飛ばせるため、後続の KVP の境界を保てる。
fn skip_error_detail_value(
    buf: &[u8],
    pos: &mut usize,
    detail_type: u64,
) -> Result<(), MessageError> {
    if detail_type.is_multiple_of(2) {
        let (_, n) = varint::decode(&buf[*pos..])?;
        *pos += n;
        return Ok(());
    }
    let (len, n) = varint::decode(&buf[*pos..])?;
    *pos += n;
    check_error_detail_length(len)?;
    let len = varint::checked_len(len, buf[*pos..].len()).map_err(|_| {
        MessageError::MalformedKeyValue("error detail value length exceeds remaining buffer")
    })?;
    *pos += len;
    Ok(())
}

/// Error Detail の値長が上限以内かを検証する
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長の上限は 2^16-1 バイト。
/// 超過は FIELD_LENGTH_EXCEEDED でセッションを閉じる (MUST)。
fn check_error_detail_length(len: u64) -> Result<(), MessageError> {
    if len > MAX_ERROR_DETAIL_LENGTH {
        return Err(MessageError::FieldLengthExceeded(
            "error detail value length exceeds 65535",
        ));
    }
    Ok(())
}

/// REDIRECT Error Detail の値 (Length + REDIRECT 構造) をデコードする
///
/// draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) の構造を KVP の Length が覆う範囲
/// だけで読み、Length と構造の消費バイト数が一致しない場合は MALFORMED_KEY_VALUE
/// (§8.3 の MUST) にする。Length の外にはみ出すフィールドは、後続の KVP の境界を壊すため
/// 読み進めずに拒否する。
fn decode_redirect_detail(buf: &[u8], pos: &mut usize) -> Result<Redirect, MessageError> {
    let (len, n) = varint::decode(&buf[*pos..])?;
    *pos += n;
    check_error_detail_length(len)?;
    let len = varint::checked_len(len, buf[*pos..].len()).map_err(|_| {
        MessageError::MalformedKeyValue("REDIRECT error detail length exceeds remaining buffer")
    })?;
    let end = *pos + len;
    let mut inner = 0;
    let redirect = Redirect::decode_from(&buf[*pos..end], &mut inner).map_err(|err| match err {
        // Length が REDIRECT 構造を覆い切れていない (フィールドが Length の外へはみ出す)
        MessageError::UnexpectedEof => MessageError::MalformedKeyValue(
            "REDIRECT error detail length does not cover its fields",
        ),
        other => other,
    })?;
    if inner != len {
        return Err(MessageError::MalformedKeyValue(
            "REDIRECT error detail has trailing bytes in its value",
        ));
    }
    *pos = end;
    Ok(redirect)
}

/// REDIRECT Error Detail の値を KVP の Length + バイト列として `buf` に追記する
fn encode_redirect_detail(redirect: &Redirect, buf: &mut Vec<u8>) -> Result<(), MessageError> {
    let mut value = Vec::new();
    redirect.encode_to(&mut value)?;
    let len = value.len() as u64;
    check_error_detail_length(len)?;
    varint::encode(len, buf);
    buf.extend_from_slice(&value);
    Ok(())
}

/// REQUEST_ERROR メッセージ (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))
#[derive(Debug, Clone, PartialEq)]
pub struct RequestError {
    /// エラーコード (draft-ietf-moq-transport-23 §16.12.2 (REQUEST_ERROR Codes))
    pub error_code: u64,
    /// 再送までの最小待ち時間 (ms) に 1 を足した値 (plus one)。
    /// 値 1 は即時リトライ可を表す。
    /// 値 0 は再送すべきでない (SHOULD NOT retry) ことを表す。REDIRECT 応答では
    /// 元のリクエストを as sent で再送すべきでないが、提供された URI への接続または
    /// Redirect target を使った再送 (follow) を妨げない
    /// (draft-ietf-moq-transport-23 §9.4.1 (REQUEST_ERROR Message Format))。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub retry_interval: u64,
    /// 人間可読な失敗理由 (draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure))
    pub reason: ReasonPhrase,
    /// 構造化されたエラー詳細 (draft-ietf-moq-transport-23 §9.4.2 (Error Details))
    ///
    /// Error Code = REDIRECT の場合は REDIRECT Detail を必ず 1 つ含む
    /// (draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT))。
    pub error_details: ErrorDetails,
}

impl RequestError {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        varint::encode(self.error_code, buf);
        varint::encode(self.retry_interval, buf);
        self.reason.encode_to(buf);
        // draft-ietf-moq-transport-23 §9.4.1 (REQUEST_ERROR Message Format):
        // Error Details は Error Reason の後ろからメッセージ末尾までを占める。
        self.error_details.encode(self.error_code, buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    ///
    /// Error Details はメッセージ末尾までを占めるため、消費バイト数は常に
    /// `payload.len()` になる。
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (error_code, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let (retry_interval, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let reason = ReasonPhrase::decode_from(payload, &mut pos)?;
        let error_details = ErrorDetails::decode_from(payload, &mut pos, error_code)?;
        Ok((
            Self {
                error_code,
                retry_interval,
                reason,
                error_details,
            },
            pos,
        ))
    }
}

/// SUBSCRIBE メッセージ (draft-ietf-moq-transport-23 §9.6 (SUBSCRIBE))
#[derive(Debug, Clone, PartialEq)]
pub struct Subscribe {
    /// 購読要求を識別する Request ID (draft-ietf-moq-transport-23 §9.6 (SUBSCRIBE))
    pub request_id: u64,
    /// 購読対象トラックの名前空間 (draft-ietf-moq-transport-23 §9.6 (SUBSCRIBE))
    pub track_namespace: TrackNamespace,
    /// 購読対象のトラック名 (draft-ietf-moq-transport-23 §9.6 (SUBSCRIBE))
    pub track_name: Vec<u8>,
    /// 購読に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.6 (SUBSCRIBE))
    pub parameters: MessageParameters,
}

impl Subscribe {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        encode_track_request_body(
            self.request_id,
            &self.track_namespace,
            &self.track_name,
            &self.parameters,
            SUBSCRIBE_ALLOWED_PARAMS,
            buf,
        )
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (request_id, track_namespace, track_name, parameters, pos) =
            decode_track_request_body(payload, SUBSCRIBE_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                track_namespace,
                track_name,
                parameters,
            },
            pos,
        ))
    }
}

/// SUBSCRIBE_OK メッセージ (draft-ietf-moq-transport-23 §9.7 (SUBSCRIBE_OK))
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeOk {
    /// データストリーム上でトラックを指す Track Alias (draft-ietf-moq-transport-23 §9.7 (SUBSCRIBE_OK))
    pub track_alias: u64,
    /// 応答に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.7 (SUBSCRIBE_OK))
    pub parameters: MessageParameters,
    /// 応答に付随するトラック プロパティ (draft-ietf-moq-transport-23 §9.7 (SUBSCRIBE_OK))
    pub track_properties: TrackProperties,
}

impl SubscribeOk {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.parameters
            .validate_scope(SUBSCRIBE_OK_ALLOWED_PARAMS)?;
        varint::encode(self.track_alias, buf);
        self.parameters.encode(buf)?;
        self.track_properties.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    ///
    /// 末尾の `TrackProperties::decode` は残スライス全体を消費するため、消費バイト数は
    /// 常に `payload.len()` となる (ControlMessage 側の末尾長一致検証は no-op になる)。
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (track_alias, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
        pos += n;
        parameters.validate_scope(SUBSCRIBE_OK_ALLOWED_PARAMS)?;
        let track_properties = TrackProperties::decode(&payload[pos..])?;
        pos = payload.len();
        Ok((
            Self {
                track_alias,
                parameters,
                track_properties,
            },
            pos,
        ))
    }
}

/// REQUEST_UPDATE メッセージ (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE))
#[derive(Debug, Clone, PartialEq)]
pub struct RequestUpdate {
    /// 更新対象の要求を指す Request ID (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE))
    pub request_id: u64,
    /// 更新内容のメッセージ パラメータ (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE))
    pub parameters: MessageParameters,
}

impl RequestUpdate {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.parameters
            .validate_scope(REQUEST_UPDATE_ALLOWED_PARAMS)?;
        varint::encode(self.request_id, buf);
        self.parameters.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (request_id, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
        pos += n;
        parameters.validate_scope(REQUEST_UPDATE_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                parameters,
            },
            pos,
        ))
    }
}

/// PUBLISH メッセージ (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
#[derive(Debug, Clone, PartialEq)]
pub struct Publish {
    /// 公開要求を識別する Request ID (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    pub request_id: u64,
    /// 公開対象トラックの名前空間 (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    pub track_namespace: TrackNamespace,
    /// 公開対象のトラック名 (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    pub track_name: Vec<u8>,
    /// データストリーム上でトラックを指す Track Alias (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    pub track_alias: u64,
    /// 公開に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    pub parameters: MessageParameters,
    /// 公開に付随するトラック プロパティ (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    pub track_properties: TrackProperties,
}

impl Publish {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の 4096 バイト制限
        validate_full_track_name(&self.track_namespace, &self.track_name)?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は送出しない
        validate_track_name(&self.track_name)?;
        self.parameters.validate_scope(PUBLISH_ALLOWED_PARAMS)?;
        encode_request_id_and_namespace(self.request_id, &self.track_namespace, buf)?;
        encode_track_name(&self.track_name, buf);
        varint::encode(self.track_alias, buf);
        self.parameters.encode(buf)?;
        self.track_properties.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    ///
    /// 末尾の `TrackProperties::decode` は残スライス全体を消費するため、消費バイト数は
    /// 常に `payload.len()` となる (ControlMessage 側の末尾長一致検証は no-op になる)。
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (request_id, track_namespace) = decode_request_id_and_namespace(payload, &mut pos)?;
        let track_name = decode_track_name(payload, &mut pos)?;
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の 4096 バイト制限
        validate_full_track_name(&track_namespace, &track_name)?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は PROTOCOL_VIOLATION
        validate_track_name(&track_name)?;
        let (track_alias, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
        pos += n;
        parameters.validate_scope(PUBLISH_ALLOWED_PARAMS)?;
        let track_properties = TrackProperties::decode(&payload[pos..])?;
        pos = payload.len();
        Ok((
            Self {
                request_id,
                track_namespace,
                track_name,
                track_alias,
                parameters,
                track_properties,
            },
            pos,
        ))
    }
}

/// PUBLISH_DONE メッセージ (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE))
#[derive(Debug, Clone, PartialEq)]
pub struct PublishDone {
    /// 公開終了のステータスコード (draft-ietf-moq-transport-23 §16.12.3 (PUBLISH_DONE Codes))
    pub status_code: u64,
    /// 当該トラック用に開いたデータストリーム数。正確な数を把握できない場合は 2^64 - 1 (unknown) を送る (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE))
    pub stream_count: u64,
    /// 人間可読な終了理由 (draft-ietf-moq-transport-23 §8.5 (Reason Phrase Structure))
    pub reason: ReasonPhrase,
}

impl PublishDone {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        varint::encode(self.status_code, buf);
        varint::encode(self.stream_count, buf);
        self.reason.encode_to(buf);
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (status_code, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let (stream_count, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let reason = ReasonPhrase::decode_from(payload, &mut pos)?;
        Ok((
            Self {
                status_code,
                stream_count,
                reason,
            },
            pos,
        ))
    }
}

/// PUBLISH_STATE_NOTIFY メッセージ (draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY))
///
/// publisher が subscriber 発 REQUEST_UPDATE 以外の理由で subscription 状態が
/// 変わったことを通知する一方向メッセージ。応答を要求せず、
/// MAX_REQUEST_UPDATES 制限の対象外である。Request ID を持たず、
/// 送信された subscription の bidi stream 上で運ばれる。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
#[derive(Debug, Clone, PartialEq)]
pub struct PublishStateNotify {
    /// 通知する購読状態のメッセージ パラメータ (draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY))
    pub parameters: MessageParameters,
}

impl PublishStateNotify {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.parameters
            .validate_scope(PUBLISH_STATE_NOTIFY_ALLOWED_PARAMS)?;
        self.parameters.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (parameters, pos) = MessageParameters::decode(payload)?;
        parameters.validate_scope(PUBLISH_STATE_NOTIFY_ALLOWED_PARAMS)?;
        Ok((Self { parameters }, pos))
    }
}

/// FETCH メッセージ (draft-ietf-moq-transport-23 §9.11 (FETCH))
#[derive(Debug, Clone, PartialEq)]
pub struct Fetch {
    /// 取得要求を識別する Request ID (draft-ietf-moq-transport-23 §9.11 (FETCH))
    pub request_id: u64,
    /// 取得対象トラックの名前空間 (draft-ietf-moq-transport-23 §9.11 (FETCH))
    pub track_namespace: TrackNamespace,
    /// 取得対象のトラック名 (draft-ietf-moq-transport-23 §9.11 (FETCH))
    pub track_name: Vec<u8>,
    /// 取得に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.11 (FETCH))
    pub parameters: MessageParameters,
}

impl Fetch {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.parameters.validate_scope(FETCH_ALLOWED_PARAMS)?;
        varint::encode(self.request_id, buf);
        // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の 4096 バイト制限
        validate_full_track_name(&self.track_namespace, &self.track_name)?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は送出しない
        validate_track_name(&self.track_name)?;
        self.track_namespace.encode_to(buf);
        encode_track_name(&self.track_name, buf);
        self.parameters.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (request_id, n) = varint::decode(&payload[pos..])?;
        pos += n;
        let track_namespace = TrackNamespace::decode_from(payload, &mut pos)?;
        let track_name = decode_track_name(payload, &mut pos)?;
        validate_full_track_name(&track_namespace, &track_name)?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は PROTOCOL_VIOLATION
        validate_track_name(&track_name)?;
        let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
        pos += n;
        parameters.validate_scope(FETCH_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                track_namespace,
                track_name,
                parameters,
            },
            pos,
        ))
    }
}

/// TRACK_STATUS メッセージ (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))
#[derive(Debug, Clone, PartialEq)]
pub struct TrackStatus {
    /// 状態照会要求を識別する Request ID (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))
    pub request_id: u64,
    /// 照会対象トラックの名前空間 (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))
    pub track_namespace: TrackNamespace,
    /// 照会対象のトラック名 (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))
    pub track_name: Vec<u8>,
    /// 照会に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))
    pub parameters: MessageParameters,
}

impl TrackStatus {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        encode_track_request_body(
            self.request_id,
            &self.track_namespace,
            &self.track_name,
            &self.parameters,
            TRACK_STATUS_ALLOWED_PARAMS,
            buf,
        )
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (request_id, track_namespace, track_name, parameters, pos) =
            decode_track_request_body(payload, TRACK_STATUS_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                track_namespace,
                track_name,
                parameters,
            },
            pos,
        ))
    }
}

// ─── namespace 発見・告知系メッセージ ──────────────────────────
//
// draft-ietf-moq-transport-23 §4 (Namespace Discovery) の 6 種を扱う。
// PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS は request stream の先頭に
// 置く request であり、NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED はその応答 stream に
// 置くメッセージである。節番号・規則は draft 由来であり将来 draft 改版で変わる可能性がある。

/// PUBLISH_NAMESPACE メッセージ (draft-ietf-moq-transport-23 §9.13 (PUBLISH_NAMESPACE))
///
/// publisher が subscriber へ、Track Namespace Prefix に一致する namespace の track を
/// 配信できることを告知する request である。応答は REQUEST_OK (PUBLISH_NAMESPACE_OK) か
/// REQUEST_ERROR (PUBLISH_NAMESPACE_ERROR) であり、同一 prefix の重複した告知も許される
/// (§4.1 (Publishing Namespaces))。取消は request stream の cancel で行う。
#[derive(Debug, Clone, PartialEq)]
pub struct PublishNamespace {
    /// 告知を識別する Request ID (draft-ietf-moq-transport-23 §9.13)
    pub request_id: u64,
    /// 告知する namespace の prefix (draft-ietf-moq-transport-23 §9.13)
    pub track_namespace: TrackNamespace,
    /// 告知に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.13)
    pub parameters: MessageParameters,
}

impl PublishNamespace {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        encode_namespace_request_body(
            self.request_id,
            &self.track_namespace,
            &self.parameters,
            PUBLISH_NAMESPACE_ALLOWED_PARAMS,
            buf,
        )
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (request_id, track_namespace, parameters, pos) =
            decode_namespace_request_body(payload, PUBLISH_NAMESPACE_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                track_namespace,
                parameters,
            },
            pos,
        ))
    }
}

/// SUBSCRIBE_NAMESPACE メッセージ (draft-ietf-moq-transport-23 §9.14 (SUBSCRIBE_NAMESPACE))
///
/// subscriber が publisher へ、Track Namespace Prefix に一致する namespace の発見を
/// 要求する request である。応答の REQUEST_OK (SUBSCRIBE_NAMESPACE_OK) のあと、
/// publisher は同じ response stream に NAMESPACE / NAMESPACE_DONE を送る。
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeNamespace {
    /// 発見要求を識別する Request ID (draft-ietf-moq-transport-23 §9.14)
    pub request_id: u64,
    /// 発見する namespace の prefix (draft-ietf-moq-transport-23 §9.14)
    pub track_namespace: TrackNamespace,
    /// 発見要求に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.14)
    pub parameters: MessageParameters,
}

impl SubscribeNamespace {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        encode_namespace_request_body(
            self.request_id,
            &self.track_namespace,
            &self.parameters,
            SUBSCRIBE_NAMESPACE_ALLOWED_PARAMS,
            buf,
        )
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (request_id, track_namespace, parameters, pos) =
            decode_namespace_request_body(payload, SUBSCRIBE_NAMESPACE_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                track_namespace,
                parameters,
            },
            pos,
        ))
    }
}

/// SUBSCRIBE_TRACKS メッセージ (draft-ietf-moq-transport-23 §9.17 (SUBSCRIBE_TRACKS))
///
/// subscriber が publisher へ、Track Namespace Prefix に一致する track の購読を
/// 要求する request である。応答の REQUEST_OK (SUBSCRIBE_TRACKS_OK) のあと、publisher は
/// 一致する track ごとに新しい request stream で PUBLISH を送り、購読を作れない track は
/// 同じ response stream に PUBLISH_SKIPPED で通知する (§3.6 (Subscribing to Tracks by
/// Prefix))。
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeTracks {
    /// 購読要求を識別する Request ID (draft-ietf-moq-transport-23 §9.17)
    pub request_id: u64,
    /// 購読する namespace の prefix (draft-ietf-moq-transport-23 §9.17)
    pub track_namespace: TrackNamespace,
    /// 購読要求に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.17)
    pub parameters: MessageParameters,
}

impl SubscribeTracks {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        encode_namespace_request_body(
            self.request_id,
            &self.track_namespace,
            &self.parameters,
            SUBSCRIBE_TRACKS_ALLOWED_PARAMS,
            buf,
        )
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let (request_id, track_namespace, parameters, pos) =
            decode_namespace_request_body(payload, SUBSCRIBE_TRACKS_ALLOWED_PARAMS)?;
        Ok((
            Self {
                request_id,
                track_namespace,
                parameters,
            },
            pos,
        ))
    }
}

/// NAMESPACE メッセージ (draft-ietf-moq-transport-23 §9.15 (NAMESPACE))
///
/// publisher が SUBSCRIBE_NAMESPACE の response stream に置く。発見した namespace の
/// Track Namespace Suffix (要求の prefix の後ろの部分) を運ぶ。Parameter が変化した
/// namespace は、更新後の Parameter で改めて送る (§9.15)。
#[derive(Debug, Clone, PartialEq)]
pub struct Namespace {
    /// 発見した namespace の suffix (要求の Track Namespace Prefix の後ろの部分)
    pub track_namespace_suffix: TrackNamespace,
    /// namespace に付随するメッセージ パラメータ (draft-ietf-moq-transport-23 §9.15)
    pub parameters: MessageParameters,
}

impl Namespace {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        // draft-ietf-moq-transport-23 §9.15 は Parameters を "Section 9.19 で定義する" と
        // するだけで明示リストを持たない。§9.19 の各 Parameter 節も NAMESPACE を出現先に
        // 挙げていないため、§9.19.1 (Parameter Scope) の MUST に従い空集合として検証する。
        // 将来 draft が NAMESPACE 用のパラメータを追加した場合は、この集合を更新する。
        self.parameters.validate_scope(NAMESPACE_ALLOWED_PARAMS)?;
        self.track_namespace_suffix.encode_to(buf);
        self.parameters.encode(buf)?;
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let track_namespace_suffix = TrackNamespace::decode_from(payload, &mut pos)?;
        let (parameters, n) = MessageParameters::decode(&payload[pos..])?;
        pos += n;
        parameters.validate_scope(NAMESPACE_ALLOWED_PARAMS)?;
        Ok((
            Self {
                track_namespace_suffix,
                parameters,
            },
            pos,
        ))
    }
}

/// NAMESPACE_DONE メッセージ (draft-ietf-moq-transport-23 §9.16 (NAMESPACE_DONE))
///
/// publisher が SUBSCRIBE_NAMESPACE の response stream に置く。publisher がその namespace
/// で新しい購読の受付をやめることを示す。対応する NAMESPACE より先に送ってはならない
/// (MUST NOT)。本メッセージはパラメータを持たない。
#[derive(Debug, Clone, PartialEq)]
pub struct NamespaceDone {
    /// 終了する namespace の suffix (要求の Track Namespace Prefix の後ろの部分)
    pub track_namespace_suffix: TrackNamespace,
}

impl NamespaceDone {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        self.track_namespace_suffix.encode_to(buf);
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let track_namespace_suffix = TrackNamespace::decode_from(payload, &mut pos)?;
        Ok((
            Self {
                track_namespace_suffix,
            },
            pos,
        ))
    }
}

/// PUBLISH_SKIPPED メッセージ (draft-ietf-moq-transport-23 §9.18 (PUBLISH_SKIPPED))
///
/// SUBSCRIBE_TRACKS の response stream に置く。publisher が PUBLISH を送らずに購読を
/// 作らなかった track を通知する。PUBLISH_SKIPPED を送った track には、その
/// SUBSCRIBE_TRACKS に対して以後 PUBLISH を送ってはならない (MUST NOT、§3.6.3
/// (Skipped Tracks))。本メッセージはパラメータを持たない。
#[derive(Debug, Clone, PartialEq)]
pub struct PublishSkipped {
    /// 購読を作らなかった track の namespace suffix (要求の prefix の後ろの部分)
    pub track_namespace_suffix: TrackNamespace,
    /// 購読を作らなかった track の名前
    pub track_name: Vec<u8>,
}

impl PublishSkipped {
    /// 自身のペイロードを `buf` に追記する (type_id は ControlMessage 側が持つ)
    pub(crate) fn encode_message_body(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は送出しない
        validate_track_name(&self.track_name)?;
        self.track_namespace_suffix.encode_to(buf);
        encode_track_name(&self.track_name, buf);
        Ok(())
    }

    /// `payload` 先頭から自身を構築し `(Self, 消費バイト数)` を返す
    pub(crate) fn decode_message_body(payload: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let track_namespace_suffix = TrackNamespace::decode_from(payload, &mut pos)?;
        let track_name = decode_track_name(payload, &mut pos)?;
        // draft-ietf-moq-transport-23 §2.4.1 (Track Naming): 空の Track Name は
        // PROTOCOL_VIOLATION
        validate_track_name(&track_name)?;
        Ok((
            Self {
                track_namespace_suffix,
                track_name,
            },
            pos,
        ))
    }
}

/// MOQT コントロールメッセージの列挙型
#[derive(Debug, Clone, PartialEq)]
pub enum ControlMessage {
    /// SETUP メッセージ (draft-ietf-moq-transport-23 §9.1 (SETUP))
    Setup(Setup),
    /// GOAWAY メッセージ (draft-ietf-moq-transport-23 §9.2 (GOAWAY))
    Goaway(Goaway),
    /// REQUEST_OK メッセージ (draft-ietf-moq-transport-23 §9.3 (REQUEST_OK))
    RequestOk(RequestOk),
    /// REQUEST_ERROR メッセージ (draft-ietf-moq-transport-23 §9.4 (REQUEST_ERROR))
    RequestError(RequestError),
    /// SUBSCRIBE メッセージ (draft-ietf-moq-transport-23 §9.6 (SUBSCRIBE))
    Subscribe(Subscribe),
    /// SUBSCRIBE_OK メッセージ (draft-ietf-moq-transport-23 §9.7 (SUBSCRIBE_OK))
    SubscribeOk(SubscribeOk),
    /// REQUEST_UPDATE メッセージ (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE))
    RequestUpdate(RequestUpdate),
    /// PUBLISH メッセージ (draft-ietf-moq-transport-23 §9.8 (PUBLISH))
    Publish(Publish),
    /// PUBLISH_DONE メッセージ (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE))
    PublishDone(PublishDone),
    /// PUBLISH_STATE_NOTIFY メッセージ (draft-ietf-moq-transport-23 §9.10 (PUBLISH_STATE_NOTIFY))
    PublishStateNotify(PublishStateNotify),
    /// FETCH メッセージ (draft-ietf-moq-transport-23 §9.11 (FETCH))
    Fetch(Fetch),
    /// TRACK_STATUS メッセージ (draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS))
    TrackStatus(TrackStatus),
    /// PUBLISH_NAMESPACE メッセージ (draft-ietf-moq-transport-23 §9.13 (PUBLISH_NAMESPACE))
    PublishNamespace(PublishNamespace),
    /// SUBSCRIBE_NAMESPACE メッセージ (draft-ietf-moq-transport-23 §9.14 (SUBSCRIBE_NAMESPACE))
    SubscribeNamespace(SubscribeNamespace),
    /// SUBSCRIBE_TRACKS メッセージ (draft-ietf-moq-transport-23 §9.17 (SUBSCRIBE_TRACKS))
    SubscribeTracks(SubscribeTracks),
    /// NAMESPACE メッセージ (draft-ietf-moq-transport-23 §9.15 (NAMESPACE))
    Namespace(Namespace),
    /// NAMESPACE_DONE メッセージ (draft-ietf-moq-transport-23 §9.16 (NAMESPACE_DONE))
    NamespaceDone(NamespaceDone),
    /// PUBLISH_SKIPPED メッセージ (draft-ietf-moq-transport-23 §9.18 (PUBLISH_SKIPPED))
    PublishSkipped(PublishSkipped),
}

/// 制御メッセージの外側フレームのヘッダ (Type + Length)
///
/// MOQT の制御メッセージは `Type (vi64) | Length (vi64) | Message Body` で構成される
/// (draft-ietf-moq-transport-23 §9 (Control Messages))。`payload_len` は Message Body の
/// バイト数であり、ヘッダのバイト数 (`header_len`) には含まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControlMessageHeader {
    /// メッセージ型
    pub(crate) type_id: u64,
    /// 宣言された Message Body のバイト数
    pub(crate) payload_len: u64,
    /// Type と Length を合わせたバイト数
    pub(crate) header_len: usize,
}

/// 制御メッセージの外側フレームのヘッダを解析する
///
/// `buf` の先頭から Type (vi64) と Length (vi64) を読み、[`ControlMessageHeader`] を返す。
/// ヘッダが未完成 (varint がバッファ終端で切れている) の場合は `Ok(None)` を返し、
/// 呼び出し側が追加データを待てるようにする。ヘッダの varint 自体が不正な場合は `Err` を
/// 返す。
///
/// payload の完成判定は本関数では行わない。宣言された `payload_len` とバッファ長から
/// 呼び出し側が判定する ([`ControlMessage::decode`] と
/// [`crate::decoder::MessageDecoder::try_decode_message`] で共用する)。
pub(crate) fn decode_control_message_header(
    buf: &[u8],
) -> Result<Option<ControlMessageHeader>, MessageError> {
    let (type_id, type_len) = match varint::decode(buf) {
        Ok(value) => value,
        // ヘッダがバッファ終端で切れているだけなので、追加データ待ちとして扱う
        Err(MessageError::UnexpectedEof) => return Ok(None),
        Err(err) => return Err(err),
    };
    let (payload_len, length_len) = match varint::decode(&buf[type_len..]) {
        Ok(value) => value,
        // Length の varint がバッファ終端で切れている場合も追加データ待ちとして扱う
        Err(MessageError::UnexpectedEof) => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(Some(ControlMessageHeader {
        type_id,
        payload_len,
        header_len: type_len + length_len,
    }))
}

impl ControlMessage {
    /// メッセージ全体 (Type + Length + Message Body) をエンコードして返す
    ///
    /// `max_control_message_size` は peer が SETUP で広告した `MAX_CONTROL_MESSAGE_SIZE`
    /// (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE))。peer の SETUP を
    /// 受信するまでは、SETUP 自体を含めて既定値
    /// [`crate::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE`] を渡す。
    ///
    /// draft-ietf-moq-transport-23 §9 (Control Messages): "An endpoint MUST NOT send a control
    /// message with a length larger than the peer's MAX_CONTROL_MESSAGE_SIZE." (MUST NOT)
    /// 本文長が上限を超える場合はワイヤへ書き出す前に `FieldLengthExceeded` を返す。
    ///
    /// Length は vi64 で最小バイト数にエンコードする
    /// (draft-ietf-moq-transport-23 §8.1 (Variable-Length Integers))。
    ///
    /// # Errors
    ///
    /// - 本文長が `max_control_message_size` を超える: `FieldLengthExceeded`
    /// - 各メッセージ固有のエンコード検証に失敗した: そのエラー
    pub fn encode(&self, max_control_message_size: u64) -> Result<Vec<u8>, MessageError> {
        let (type_id, payload) = self.encode_message_body()?;
        let payload_len = payload.len() as u64;
        if payload_len > max_control_message_size {
            return Err(MessageError::FieldLengthExceeded(
                "control message exceeds peer MAX_CONTROL_MESSAGE_SIZE",
            ));
        }

        let mut buf = Vec::new();
        varint::encode(type_id, &mut buf);
        varint::encode(payload_len, &mut buf);
        buf.extend_from_slice(&payload);
        Ok(buf)
    }

    /// バッファの先頭からメッセージをデコードし `(ControlMessage, 消費バイト数)` を返す
    ///
    /// Length は vi64 として読み、非最小符号化も受理する
    /// (draft-ietf-moq-transport-23 §8.1 (Variable-Length Integers))。
    /// 宣言された Length 分の本文が `buf` に揃っていない場合は `UnexpectedEof` を返す
    /// (呼び出し側が追加データを待てるようにするため)。
    ///
    /// 本文が Length に満たない、または Length を超えて余剰がある場合は
    /// draft-ietf-moq-transport-23 §9 (Control Messages) の MUST に従い
    /// `MalformedMessage` を返す。受信上限 (`MAX_CONTROL_MESSAGE_SIZE`) の検証は
    /// 長さ宣言の段階で行う必要があるため [`crate::decoder::MessageDecoder`] が担う。
    ///
    /// AUTHORIZATION_TOKEN の (Token Type, Token Value) 重複を本 decode が検出するのは
    /// SETUP だけである (draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN)。
    /// Request ID を持たずメッセージ単位の reject ができないため decode 時に
    /// `MalformedAuthToken` で拒否する)。
    ///
    /// Request ID を持つ request メッセージの重複は本 decode では検出しない。
    /// draft §8.9 (Authorization Token Compression) の reject はメッセージ単位の判断であり、
    /// `Session` が受信時に REQUEST_ERROR (MALFORMED_AUTH_TOKEN) で拒否する
    /// ([`crate::session::core::Session::recv_request`] が request stream の先頭メッセージ、
    /// [`crate::session::core::Session::recv_stream_message`] が確立済み request stream 上の
    /// REQUEST_UPDATE)。decode を失敗させると Request ID が失われ、メッセージ単位の
    /// reject を送れないためである。
    /// `Session` を経由せずパラメータを直接扱う場合は
    /// [`crate::message_parameter::MessageParameters::validate_auth_token_uniqueness`] を
    /// 呼ぶこと。`Session` は alias 解決後まで含めた
    /// `Session::validate_peer_message_auth_token_uniqueness` で検証する。
    /// `ControlMessage::decode` が本体を解析しない未実装 request
    /// (PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS) も、`Session` が本体を
    /// 解析したうえで同じ検証を行う ([`crate::session::core::Session::recv_request`])。
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), MessageError> {
        // ヘッダの解析は `MessageDecoder` と共通のヘルパに委ねる。ヘッダ未完成は
        // 追加データ待ちを表す UnexpectedEof に写す。
        let Some(header) = decode_control_message_header(buf)? else {
            return Err(MessageError::UnexpectedEof);
        };

        // payload の完成判定は本関数が行う。宣言長が残りバッファを超える場合も
        // 追加データ待ちを表す UnexpectedEof になる。
        // 32bit 環境でも宣言長を usize へ切り捨てずに残りバッファと比較する
        let payload_len = varint::checked_len(header.payload_len, buf.len() - header.header_len)?;
        let payload_start = header.header_len;
        let payload_end = payload_start + payload_len;
        let payload = &buf[payload_start..payload_end];

        // 宣言された Length 分の本文は揃っているため、本文の解析中に生じた UnexpectedEof は
        // 「本文が Length より短い」ことを意味する (§9 の MALFORMED_MESSAGE)。
        let msg = Self::decode_message_body(header.type_id, payload).map_err(|err| match err {
            MessageError::UnexpectedEof => MessageError::MalformedMessage(
                "control message body is shorter than the declared length",
            ),
            other => other,
        })?;
        Ok((msg, payload_end))
    }

    /// ペイロードをエンコードして `(type_id, payload_bytes)` を返す
    ///
    /// 各アームは type_id の決定とペイロード生成の構造体メソッドへの委譲のみを行う。
    /// バリデーションやフィールド単位の直列化は各構造体の `encode_message_body` が持つ。
    fn encode_message_body(&self) -> Result<(u64, Vec<u8>), MessageError> {
        let mut payload = Vec::new();
        let type_id = match self {
            Self::Setup(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_SETUP
            }
            Self::Goaway(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_GOAWAY
            }
            Self::RequestOk(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_REQUEST_OK
            }
            Self::RequestError(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_REQUEST_ERROR
            }
            Self::Subscribe(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_SUBSCRIBE
            }
            Self::SubscribeOk(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_SUBSCRIBE_OK
            }
            Self::RequestUpdate(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_REQUEST_UPDATE
            }
            Self::Publish(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_PUBLISH
            }
            Self::PublishDone(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_PUBLISH_DONE
            }
            Self::PublishStateNotify(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_PUBLISH_STATE_NOTIFY
            }
            Self::Fetch(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_FETCH
            }
            Self::TrackStatus(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_TRACK_STATUS
            }
            Self::PublishNamespace(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_PUBLISH_NAMESPACE
            }
            Self::SubscribeNamespace(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_SUBSCRIBE_NAMESPACE
            }
            Self::SubscribeTracks(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_SUBSCRIBE_TRACKS
            }
            Self::Namespace(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_NAMESPACE
            }
            Self::NamespaceDone(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_NAMESPACE_DONE
            }
            Self::PublishSkipped(m) => {
                m.encode_message_body(&mut payload)?;
                MSG_PUBLISH_SKIPPED
            }
        };
        Ok((type_id, payload))
    }

    /// ペイロードバイト列から型 ID に対応するメッセージをデコードする
    ///
    /// 各アームは対応構造体の `decode_message_body` 呼び出しとバリアント構築のみを行う。
    /// 未知 type_id 弾きはここに残す (type_id → 構造体のディスパッチは構造体側に置けないため)。
    fn decode_message_body(type_id: u64, payload: &[u8]) -> Result<Self, MessageError> {
        let (msg, consumed) = match type_id {
            MSG_SETUP => {
                let (m, n) = Setup::decode_message_body(payload)?;
                (Self::Setup(m), n)
            }
            MSG_GOAWAY => {
                let (m, n) = Goaway::decode_message_body(payload)?;
                (Self::Goaway(m), n)
            }
            MSG_REQUEST_OK => {
                let (m, n) = RequestOk::decode_message_body(payload)?;
                (Self::RequestOk(m), n)
            }
            MSG_REQUEST_ERROR => {
                let (m, n) = RequestError::decode_message_body(payload)?;
                (Self::RequestError(m), n)
            }
            MSG_SUBSCRIBE => {
                let (m, n) = Subscribe::decode_message_body(payload)?;
                (Self::Subscribe(m), n)
            }
            MSG_SUBSCRIBE_OK => {
                let (m, n) = SubscribeOk::decode_message_body(payload)?;
                (Self::SubscribeOk(m), n)
            }
            MSG_REQUEST_UPDATE => {
                let (m, n) = RequestUpdate::decode_message_body(payload)?;
                (Self::RequestUpdate(m), n)
            }
            MSG_PUBLISH => {
                let (m, n) = Publish::decode_message_body(payload)?;
                (Self::Publish(m), n)
            }
            MSG_PUBLISH_DONE => {
                let (m, n) = PublishDone::decode_message_body(payload)?;
                (Self::PublishDone(m), n)
            }
            MSG_PUBLISH_STATE_NOTIFY => {
                let (m, n) = PublishStateNotify::decode_message_body(payload)?;
                (Self::PublishStateNotify(m), n)
            }
            MSG_FETCH => {
                let (m, n) = Fetch::decode_message_body(payload)?;
                (Self::Fetch(m), n)
            }
            MSG_TRACK_STATUS => {
                let (m, n) = TrackStatus::decode_message_body(payload)?;
                (Self::TrackStatus(m), n)
            }
            MSG_PUBLISH_NAMESPACE => {
                let (m, n) = PublishNamespace::decode_message_body(payload)?;
                (Self::PublishNamespace(m), n)
            }
            MSG_SUBSCRIBE_NAMESPACE => {
                let (m, n) = SubscribeNamespace::decode_message_body(payload)?;
                (Self::SubscribeNamespace(m), n)
            }
            MSG_SUBSCRIBE_TRACKS => {
                let (m, n) = SubscribeTracks::decode_message_body(payload)?;
                (Self::SubscribeTracks(m), n)
            }
            MSG_NAMESPACE => {
                let (m, n) = Namespace::decode_message_body(payload)?;
                (Self::Namespace(m), n)
            }
            MSG_NAMESPACE_DONE => {
                let (m, n) = NamespaceDone::decode_message_body(payload)?;
                (Self::NamespaceDone(m), n)
            }
            MSG_PUBLISH_SKIPPED => {
                let (m, n) = PublishSkipped::decode_message_body(payload)?;
                (Self::PublishSkipped(m), n)
            }
            _ => return Err(MessageError::InvalidMessageType(type_id)),
        };

        // 全メッセージ共通の末尾長一致検証
        //
        // draft-ietf-moq-transport-23 §9 (Control Messages): "If the length does not match the
        // length of the Message Body, the receiver MUST close the session with
        // MALFORMED_MESSAGE." (MUST) 本文が Length より長い (余剰がある) 場合を検出する。
        // 本文が Length より短い場合は `ControlMessage::decode` が UnexpectedEof を
        // `MalformedMessage` へ写す。
        if consumed != payload.len() {
            return Err(MessageError::MalformedMessage(
                "payload length does not match message content",
            ));
        }

        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SUBSCRIBE_TRACKS の許可集合が draft-ietf-moq-transport-23 §9.17 の明示リストと一致すること
    ///
    /// §9.17 (SUBSCRIBE_TRACKS) は許可パラメータを 14 種の明示リストで列挙する。
    /// 列挙の取りこぼしは仕様が許容するメッセージを INVALID_PARAMETER で閉じ、逆に余分な型は
    /// §9.19.1 (Parameter Scope) の MUST に反する。集合の一致で両方向の退行を検出する。
    #[test]
    fn subscribe_tracks_allowed_params_matches_spec_list() {
        let expected = [
            PARAM_OBJECT_DELIVERY_TIMEOUT,
            PARAM_AUTHORIZATION_TOKEN,
            PARAM_SUBGROUP_DELIVERY_TIMEOUT,
            PARAM_PAUSED,
            PARAM_SUBSCRIBER_PRIORITY,
            PARAM_LOCATION_FILTER,
            PARAM_GROUP_ORDER,
            PARAM_FILL_PARAMETERS,
            PARAM_SUBGROUP_FILTER,
            PARAM_OBJECTID_FILTER,
            PARAM_PRIORITY_FILTER,
            PARAM_OBJECT_PROPERTY_FILTER,
            PARAM_TRACK_PROPERTY_FILTER,
            PARAM_INCLUDE_PROPERTIES,
        ];
        let mut actual = SUBSCRIBE_TRACKS_ALLOWED_PARAMS.to_vec();
        actual.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(
            actual, expected,
            "SUBSCRIBE_TRACKS の許可集合が §9.17 の明示リストと一致すること"
        );
    }

    /// 単一 Track の購読にだけ意味を持つ 2 型が SUBSCRIBE_TRACKS で許可されないこと
    ///
    /// draft-ietf-moq-transport-23 §3.6.2 (Parameters on SUBSCRIBE_TRACKS): "Parameters that
    /// only apply to a SUBSCRIBE for a single Track, such as RENDEZVOUS_TIMEOUT and
    /// NEW_GROUP_REQUEST, cannot appear in SUBSCRIBE_TRACKS." の規定を固定する。
    /// 2 型は SUBSCRIBE では許可されるため、SUBSCRIBE 側の集合に残っていることも併せて
    /// 確認し、SUBSCRIBE と SUBSCRIBE_TRACKS の差異を明示する。
    #[test]
    fn subscribe_tracks_allowed_params_excludes_subscribe_only_params() {
        for param_type in [PARAM_RENDEZVOUS_TIMEOUT, PARAM_NEW_GROUP_REQUEST] {
            assert!(
                SUBSCRIBE_ALLOWED_PARAMS.contains(&param_type),
                "単一 Track の SUBSCRIBE では許可されるパラメータ {param_type:#x} が SUBSCRIBE の集合に無い"
            );
            assert!(
                !SUBSCRIBE_TRACKS_ALLOWED_PARAMS.contains(&param_type),
                "単一 Track 専用のパラメータ {param_type:#x} を SUBSCRIBE_TRACKS の集合に含めてはならない"
            );
        }
    }

    /// フレームヘッダの解析が未完成ヘッダと完成ヘッダを区別すること
    ///
    /// `MessageDecoder` は `Ok(None)` を追加データ待ちに写し、`ControlMessage::decode` は
    /// `UnexpectedEof` に写す。payload の有無ではなくヘッダ (Type + Length) の完成だけで
    /// 判定する境界をここで固定する。
    #[test]
    fn control_message_header_distinguishes_incomplete_header() {
        // 空バッファ、Type のみ、Length の varint 途中終端はすべてヘッダ未完成
        assert_eq!(decode_control_message_header(&[]), Ok(None));
        assert_eq!(decode_control_message_header(&[0x03]), Ok(None));
        assert_eq!(decode_control_message_header(&[0x03, 0x80]), Ok(None));
        // Type と Length が揃えば payload が 0 バイトでもヘッダは完成する
        assert_eq!(
            decode_control_message_header(&[0x03, 0x05]),
            Ok(Some(ControlMessageHeader {
                type_id: 0x03,
                payload_len: 5,
                header_len: 2,
            }))
        );
        // 非最小符号化された Type も受理し、ヘッダ長は実際のバイト数になる
        assert_eq!(
            decode_control_message_header(&[0xAF, 0x00, 0x00]),
            Ok(Some(ControlMessageHeader {
                type_id: MSG_SETUP,
                payload_len: 0,
                header_len: 3,
            }))
        );
    }

    /// PUBLISH の許可集合が draft-ietf-moq-transport-23 §9.8 の明示リストと一致すること
    ///
    /// §9.8 (PUBLISH) は許可パラメータを 11 種の明示リストで列挙する。列挙の取りこぼしは
    /// 仕様が許容するメッセージを INVALID_PARAMETER で閉じ、逆に余分な型は §9.19.1
    /// (Parameter Scope) の MUST に反する。集合の一致で両方向の退行を検出する。
    #[test]
    fn publish_allowed_params_matches_spec_list() {
        let expected = [
            PARAM_OBJECT_DELIVERY_TIMEOUT,
            PARAM_AUTHORIZATION_TOKEN,
            PARAM_SUBGROUP_DELIVERY_TIMEOUT,
            PARAM_EXPIRES,
            PARAM_LARGEST_OBJECT,
            PARAM_PAUSED,
            PARAM_SUBSCRIBER_PRIORITY,
            PARAM_LOCATION_FILTER,
            PARAM_GROUP_ORDER,
            PARAM_FILL_PARAMETERS,
            PARAM_SUBSCRIBE_TRACKS_ID,
        ];
        let mut actual = PUBLISH_ALLOWED_PARAMS.to_vec();
        actual.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(
            actual, expected,
            "PUBLISH の許可集合が §9.8 の明示リストと一致すること"
        );
    }
}
