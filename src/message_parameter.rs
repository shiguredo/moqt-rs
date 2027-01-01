//! Message Parameters (draft-ietf-moq-transport-23 §9.19 (Control Message Parameters))
//!
//! Message Parameters はカウントプレフィックス付きで、
//! 型ごとに固有のエンコーディングを持つ。
//! 未知のパラメータ型は PROTOCOL_VIOLATION を返す (スキップ不可)。
//!
//! ワイヤーフォーマット:
//!   Number of Parameters (vi64)
//!   For each:
//!     Type Delta (vi64)
//!     Value (型固有エンコーディング)
//!
//! Value エンコーディング:
//!   - uint8: 1 バイト固定
//!   - varint: vi64
//!   - Location: vi64 (Group) + vi64 (Object)
//!   - Length-prefixed: vi64 (length) + bytes
//!   - Location Filter: Location Filter Type (vi64) + Type が定める vi64 フィールド列
//!     (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
//!   - FILL_PARAMETERS: vi64 (Number of Parameters) + その個数の Parameters
//!     (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))
//!
//! 公開型の定義と `MessageParameters` の実装は本モジュールに置く。`AuthorizationToken` /
//! `LocationFilter` / `RangeFilterSet` の `impl` は
//! `message_parameter/{authorization_token,location_filter,range_filter}.rs` に分離している。
//! `pub use` による re-export は行わないため、公開パスは
//! `crate::message_parameter::{...}` のまま変わらない。

// 型ごとの `impl` を持つ private サブモジュール。`pub use` による re-export は行わない。
mod authorization_token;
mod location_filter;
mod range_filter;

use crate::{
    error::MessageError,
    message::common::{Location, TrackNamespace},
    track_properties::TrackProperties,
    varint,
};
use alloc::boxed::Box;
use alloc::vec::Vec;
use hashbrown::HashSet;
use range_filter::{
    count_ranges_in_filter, decode_range_filter_set, is_range_filter_type,
    parse_range_filter_header, validate_range_filter_deltas,
};

// ─── 既知パラメータ型定数 ──────────────────────────────────────

/// OBJECT_DELIVERY_TIMEOUT パラメータ (varint, draft-ietf-moq-transport-23 §9.19.4 (OBJECT_DELIVERY_TIMEOUT Parameter))
pub const PARAM_OBJECT_DELIVERY_TIMEOUT: u64 = 0x02;
/// AUTHORIZATION_TOKEN パラメータ (length-prefixed)
pub const PARAM_AUTHORIZATION_TOKEN: u64 = 0x03;
/// SUBGROUP_DELIVERY_TIMEOUT パラメータ (varint, draft-ietf-moq-transport-23 §9.19.3 (SUBGROUP_DELIVERY_TIMEOUT Parameter))
pub const PARAM_SUBGROUP_DELIVERY_TIMEOUT: u64 = 0x06;
/// EXPIRES パラメータ (varint)
pub const PARAM_EXPIRES: u64 = 0x08;
/// LARGEST_OBJECT パラメータ (Location)
pub const PARAM_LARGEST_OBJECT: u64 = 0x09;
/// PAUSED (uint8, draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter))
///
/// 0 (unpaused) または 1 (paused)。既定値は 0。
/// REQUEST_UPDATE / PUBLISH_STATE_NOTIFY で省略された場合は現在値を維持し、
/// それ以外のメッセージで省略された場合は 0 として扱う。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub const PARAM_PAUSED: u64 = 0x11;
/// RENDEZVOUS_TIMEOUT (varint, draft-ietf-moq-transport-23 §9.19.6 (RENDEZVOUS TIMEOUT Parameter))
///
/// 本ライブラリは relay を実装しないため値を解釈しないが、§16.7 (Message Parameters) の
/// Table 14 に定義済みであり、§9.19 (Control Message Parameters) が INVALID_PARAMETER を
/// 要求する「未知のパラメータ」には該当しない。したがって SUBSCRIBE への出現は受理し、
/// アプリが `MessageParameters` から読む。
/// 節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub const PARAM_RENDEZVOUS_TIMEOUT: u64 = 0x04;
/// SUBSCRIBER_PRIORITY パラメータ (uint8)
pub const PARAM_SUBSCRIBER_PRIORITY: u64 = 0x20;
/// LOCATION_FILTER (Location Filter 形式, draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
pub const PARAM_LOCATION_FILTER: u64 = 0x21;
/// GROUP_ORDER パラメータ (uint8)
pub const PARAM_GROUP_ORDER: u64 = 0x22;
/// FILL_TIMEOUT パラメータ (varint, draft-ietf-moq-transport-23 §9.19.5 (FILL TIMEOUT Parameter))
pub const PARAM_FILL_TIMEOUT: u64 = 0x0A;
/// FILL_PARAMETERS (Number of Parameters + その個数の Parameters, draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))
pub const PARAM_FILL_PARAMETERS: u64 = 0x23;
/// NEW_GROUP_REQUEST パラメータ (varint)
pub const PARAM_NEW_GROUP_REQUEST: u64 = 0x32;
/// TRACK_NAMESPACE_PREFIX (Track Namespace 形式, draft-ietf-moq-transport-23 §9.19.20 (TRACK_NAMESPACE_PREFIX Parameter))
pub const PARAM_TRACK_NAMESPACE_PREFIX: u64 = 0x34;
/// INCLUDE_PROPERTIES パラメータ (uint8, draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter))
pub const PARAM_INCLUDE_PROPERTIES: u64 = 0x35;
/// SUBSCRIBE_TRACKS_ID (varint, draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter))
///
/// SUBSCRIBE_TRACKS の結果として送る PUBLISH にだけ出現し、値は元の SUBSCRIBE_TRACKS の
/// Request ID である (draft-ietf-moq-transport-23 §3.6 (Subscribing to Tracks by Prefix))。
/// 受信側は対応する SUBSCRIBE_TRACKS を自側が送っている場合に、prefix との一致や重複
/// PUBLISH を検証する。
/// 節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub const PARAM_SUBSCRIBE_TRACKS_ID: u64 = 0x36;

// ─── Range Filter パラメータ (draft-ietf-moq-transport-23 §3.3.2 (Range Filters)) ───

/// SUBGROUP_FILTER パラメータ (length-prefixed, draft-ietf-moq-transport-23 §3.3.2)
pub const PARAM_SUBGROUP_FILTER: u64 = 0x25;
/// OBJECTID_FILTER パラメータ (length-prefixed, draft-ietf-moq-transport-23 §3.3.2)
pub const PARAM_OBJECTID_FILTER: u64 = 0x26;
/// PRIORITY_FILTER パラメータ (length-prefixed, draft-ietf-moq-transport-23 §3.3.2)
pub const PARAM_PRIORITY_FILTER: u64 = 0x27;
/// OBJECT_PROPERTY_FILTER パラメータ (length-prefixed, draft-ietf-moq-transport-23 §3.3.2)
pub const PARAM_OBJECT_PROPERTY_FILTER: u64 = 0x28;
/// TRACK_PROPERTY_FILTER パラメータ (length-prefixed, draft-ietf-moq-transport-23 §3.3.2)
pub const PARAM_TRACK_PROPERTY_FILTER: u64 = 0x29;

// ─── FILL_PARAMETERS 内側スコープ ──────────────────────────────

/// FILL_PARAMETERS 内に出現可能なパラメータ型 (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter) Table 7)
///
/// 外側メッセージとは別のパラメータスコープであり、同一型が外側と内側の両方に
/// 現れても重複とみなさない。Table 7 外の受信時は PROTOCOL_VIOLATION で
/// セッションを閉じなければならない (MUST)。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(crate) const FILL_PARAMETERS_ALLOWED_PARAMS: &[u64] = &[
    PARAM_FILL_TIMEOUT,
    PARAM_SUBSCRIBER_PRIORITY,
    PARAM_LOCATION_FILTER,
    PARAM_GROUP_ORDER,
    PARAM_SUBGROUP_FILTER,
    PARAM_OBJECTID_FILTER,
    PARAM_PRIORITY_FILTER,
    PARAM_OBJECT_PROPERTY_FILTER,
];

// ─── Value エンコーディング種別 ────────────────────────────────

/// パラメータ型に応じた値エンコーディングの種別
#[derive(Debug, Clone, Copy, PartialEq)]
enum ValueEncoding {
    /// 1 バイト固定
    Uint8,
    /// vi64 で表現する。
    VarInt,
    /// Group (vi64) と Object (vi64) の並び。
    Location,
    /// vi64 (長さ) と bytes の並び。
    LengthPrefixed,
    /// Location Filter: Location Filter Type (vi64) + Type が定める vi64 フィールド列
    /// (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
    ///
    /// 値の詳細は [`MessageParameterValue::LocationFilter`] を参照。
    LocationFilter,
    /// Track Namespace 形式: vi64 (count) + per-field (vi64 length + bytes)
    TrackNamespacePrefix,
    /// FILL_PARAMETERS: vi64 (Number of Parameters) + その個数の Parameters
    /// (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))
    ///
    /// 外側の byte length を持たず、Number of Parameters が内側スコープの終端を定める。
    /// 内側の Parameters は delta の基準を 0 から取り直す別スコープとして符号化する
    /// (§9.19 (Control Message Parameters))。値の詳細は
    /// [`MessageParameterValue::FillParameters`] を参照。
    FillParameters,
}

/// パラメータ型からエンコーディング種別を返す
///
/// 未知の型は INVALID_PARAMETER を返す (draft-ietf-moq-transport-23 §9.19 (Control Message Parameters))
fn value_encoding(param_type: u64) -> Result<ValueEncoding, MessageError> {
    match param_type {
        PARAM_OBJECT_DELIVERY_TIMEOUT => Ok(ValueEncoding::VarInt),
        PARAM_AUTHORIZATION_TOKEN => Ok(ValueEncoding::LengthPrefixed),
        PARAM_SUBGROUP_DELIVERY_TIMEOUT => Ok(ValueEncoding::VarInt),
        PARAM_EXPIRES => Ok(ValueEncoding::VarInt),
        PARAM_LARGEST_OBJECT => Ok(ValueEncoding::Location),
        PARAM_PAUSED => Ok(ValueEncoding::Uint8),
        PARAM_SUBSCRIBER_PRIORITY => Ok(ValueEncoding::Uint8),
        PARAM_LOCATION_FILTER => Ok(ValueEncoding::LocationFilter),
        PARAM_GROUP_ORDER => Ok(ValueEncoding::Uint8),
        PARAM_RENDEZVOUS_TIMEOUT => Ok(ValueEncoding::VarInt),
        PARAM_FILL_TIMEOUT => Ok(ValueEncoding::VarInt),
        PARAM_FILL_PARAMETERS => Ok(ValueEncoding::FillParameters),
        PARAM_NEW_GROUP_REQUEST => Ok(ValueEncoding::VarInt),
        PARAM_TRACK_NAMESPACE_PREFIX => Ok(ValueEncoding::TrackNamespacePrefix),
        PARAM_INCLUDE_PROPERTIES => Ok(ValueEncoding::Uint8),
        PARAM_SUBSCRIBE_TRACKS_ID => Ok(ValueEncoding::VarInt),
        PARAM_SUBGROUP_FILTER => Ok(ValueEncoding::LengthPrefixed),
        PARAM_OBJECTID_FILTER => Ok(ValueEncoding::LengthPrefixed),
        PARAM_PRIORITY_FILTER => Ok(ValueEncoding::LengthPrefixed),
        PARAM_OBJECT_PROPERTY_FILTER => Ok(ValueEncoding::LengthPrefixed),
        PARAM_TRACK_PROPERTY_FILTER => Ok(ValueEncoding::LengthPrefixed),
        _ => Err(MessageError::InvalidParameter),
    }
}

// ─── AuthorizationToken (認可トークン) ───────────────────────────────────────

/// AUTHORIZATION_TOKEN の Token 構造 (draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression))
///
/// Token {
///   Alias Type (vi64),
///   [Token Alias (vi64),]
///   [Token Type (vi64),]
///   [Token Value (..)]
/// }
///
/// Alias Type ごとにフィールドの有無が異なる:
///   DELETE (0x0):    Token Alias のみ
///   REGISTER (0x1):  Token Alias + Token Type + Token Value
///   USE_ALIAS (0x2): Token Alias のみ
///   USE_VALUE (0x3): Token Type + Token Value (Alias なし)
///
/// Token Value は認可情報そのものであり、ログに残ると漏えいになる。`Debug` は実値を表示せず、
/// `token_value_bytes` としてバイト長だけを表示する。
#[derive(Clone, PartialEq, Eq)]
pub enum AuthorizationToken {
    /// DELETE (0x0): 登録済み Alias を削除する
    Delete {
        /// 削除対象の Token Alias
        alias: u64,
    },
    /// REGISTER (0x1): Alias を Token Type/Value に関連付ける
    Register {
        /// 登録する Token Alias
        alias: u64,
        /// Token の種別
        token_type: u64,
        /// Token の値 (種別固有のバイト列)。`Debug` は実値の代わりにバイト長を表示する
        token_value: Vec<u8>,
    },
    /// USE_ALIAS (0x2): 登録済み Alias を参照する
    UseAlias {
        /// 参照する登録済み Token Alias
        alias: u64,
    },
    /// USE_VALUE (0x3): Token Type/Value を直接指定する (Alias なし)
    UseValue {
        /// Token の種別
        token_type: u64,
        /// Token の値 (種別固有のバイト列)。`Debug` は実値の代わりにバイト長を表示する
        token_value: Vec<u8>,
    },
}

// ─── LocationFilter (Location フィルタ) ─────────────────────────────────────────

/// LOCATION_FILTER の解決コンテキスト (draft-ietf-moq-transport-23 §3.3.1 (Location Filters))
///
/// End フィールド省略時の扱いが subscription と Fetch で異なる。subscription は
/// open-ended (終端なし)、Fetch は End = Largest Object になる (§9.19.9)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationFilterContext {
    /// Subscription (SUBSCRIBE 由来の subscription / REQUEST_UPDATE)
    Subscription,
    /// Fetch (FETCH 要求、および FILL_PARAMETERS 内の fill range の解決)
    ///
    /// 単独 FETCH の相対フィルタは draft-ietf-moq-transport-23 §3.2 (Fetch) により
    /// REQUEST_ERROR (INVALID_RANGE) で拒否されるため、FETCH 要求の解決でこの
    /// コンテキストが使われるのは絶対値で範囲が定まる形式だけである。
    Fetch,
}

/// REQUEST_UPDATE / PUBLISH_STATE_NOTIFY における LOCATION_FILTER の更新指示
/// (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
///
/// Location Filter Type 0x00 (None) は no filter を表し、REQUEST_UPDATE では
/// フィルタ削除になる。パラメータ省略 (値 unchanged) と区別するため 3 状態で返す。
///
/// FILL_PARAMETERS の内側では `Removed` はフィルタ削除ではなく「フィルタなし
/// (fill range = track 全体)」を意味し、`Unchanged` は subscription の Location filter の
/// 継承を意味する (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationFilterUpdate {
    /// パラメータ省略時は値 unchanged (§9.19.9: "If omitted from REQUEST_UPDATE or
    /// PUBLISH_STATE_NOTIFY, the value is unchanged.")
    Unchanged,
    /// Location Filter Type 0x00 (None): フィルタ削除 (unfiltered に戻す)
    Removed,
    /// 新しいフィルタに置き換える
    Set(LocationFilter),
}

/// LOCATION_FILTER の typed 表現 (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
///
/// ワイヤ形式は先頭の Location Filter Type (vi64) が後続の vi64 フィールドを
/// 一意に定める符号化であり、Length フィールドを持たない。
/// `Option<LocationFilter>` の `None` は「パラメータ省略」を表し、
/// フィルタなし (Type 0x00) は [`LocationFilter::NoFilter`] で表す。
///
/// variant 名は本ライブラリ独自のものであり、draft の Type 名とは一対一で対応しない
/// (例: Type 0x03 の Table 6 の名前は "Absolute Start, Group End" で variant 名は
/// `AbsoluteRange`)。各 variant の doc に Table 6 の Type 名を併記する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationFilter {
    /// Type 0x00 (None): フィルタなし
    NoFilter,
    /// Type 0x01 (Relative Start): 相対 StartGroup のみ
    RelativeGroup {
        /// Largest Object の Group からの相対オフセット (draft-ietf-moq-transport-23 §3.3.1)
        start_group: u64,
    },
    /// Type 0x02 (Absolute Start): 絶対 Start Location
    AbsoluteStart {
        /// 開始 Location (絶対値)
        start: Location,
    },
    /// Type 0x03 (Absolute Start, Group End): End Group の全 Object を含む
    AbsoluteRange {
        /// 開始 Location (絶対値)
        start: Location,
        /// 開始 Group からの End Group の差分
        end_group_delta: u64,
    },
    /// Type 0x04 (Absolute Range): EndObject までを含む
    AbsoluteRangeWithEnd {
        /// 開始 Location (絶対値)
        start: Location,
        /// 開始 Group からの End Group の差分
        end_group_delta: u64,
        /// 終端 Group 内の終端 Object ID
        end_object: u64,
    },
    /// Type 0x05 (Next Object): Next Object から open-ended
    ///
    /// 絶対指定の `{0, 0}` とは区別される (Type 0x02 と Type 0x05 は別の符号化)。
    NextObject,
}

// ─── MessageParameterValue (パラメータ値) ─────────────────────────────────────

/// Message Parameter の値 (型固有エンコーディング)
#[derive(Debug, Clone, PartialEq)]
pub enum MessageParameterValue {
    /// uint8: 1 バイト固定
    Uint8(u8),
    /// varint: vi64 形式。
    VarInt(u64),
    /// Location: Group (vi64) と Object (vi64)。
    Location {
        /// Group ID (Group を識別する ID)
        group: u64,
        /// Object ID (Object を識別する ID)
        object: u64,
    },
    /// Length-prefixed: vi64 (長さ) と bytes。
    LengthPrefixed(Vec<u8>),
    /// Location Filter: Location Filter Type (vi64) + Type が定める vi64 フィールド列
    /// (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
    ///
    /// LOCATION_FILTER (0x21) 専用のエンコーディングである。Length フィールドを
    /// 持たないため、値の長さは Location Filter Type が一意に定める。
    LocationFilter(LocationFilter),
    /// FILL_PARAMETERS の内側パラメータ群 (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))
    ///
    /// ワイヤ上は `Number of Parameters (vi64)` とその個数の Parameters であり、
    /// 個数が内側スコープの終端を定める (外側の byte length は持たない)。
    /// 内側は独立したメッセージの Parameters と同じ count + デルタエンコードで書く
    /// (§9.19 (Control Message Parameters))。内側が 0 個の場合は
    /// `Number of Parameters = 0` の 1 バイトとして書く。
    /// 内側のデルタの基準も 0 から取り直すため、外側の直前パラメータ型に依存しない。
    /// 内側に FILL_PARAMETERS 自身は現れない (Table 7 外)。
    FillParameters(MessageParameters),
    /// AUTHORIZATION_TOKEN の Token 構造 (draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression))
    AuthorizationToken(AuthorizationToken),
    /// TRACK_NAMESPACE_PREFIX (Track Namespace 形式, draft-ietf-moq-transport-23 §9.19.20 (TRACK_NAMESPACE_PREFIX Parameter))
    TrackNamespacePrefix(TrackNamespace),
}

// ─── MessageParameter (単一パラメータ) ──────────────────────────────────────────

/// 単一の Message Parameter
#[derive(Debug, Clone, PartialEq)]
pub struct MessageParameter {
    /// パラメータ型 (draft-ietf-moq-transport-23 §9.19)
    pub param_type: u64,
    /// 型固有エンコーディングの値
    pub value: MessageParameterValue,
}

// ─── MessageParameters (パラメータ列) ─────────────────────────────────────────

/// Message Parameters リスト (draft-ietf-moq-transport-23 §9.19 (Control Message Parameters))
///
/// カウントプレフィックス付き。エンコード時に `param_type` の昇順にソートして
/// デルタエンコードを適用する。
#[derive(Clone, Default)]
pub struct MessageParameters {
    /// パラメータ列
    params: Vec<MessageParameter>,
    /// TRACK_PROPERTY_FILTER (0x29) のコンパイル結果 (set_id 昇順)
    ///
    /// 同じパラメータ列を複数の PUBLISH で評価する経路 (SUBSCRIBE_TRACKS 由来の
    /// TRACK_PROPERTY_FILTER) で、評価のたびに全インスタンスを再デコードしないために保持する。
    track_property_filters: Option<Box<MessageParametersCache>>,
}

/// `MessageParameters` の導出キャッシュ
///
/// パラメータ列を含むメッセージ型のサイズを増やさないよう、`Box` 越しに保持する。
#[derive(Clone, Default)]
struct MessageParametersCache {
    /// TRACK_PROPERTY_FILTER (0x29) のコンパイル結果 (set_id 昇順)
    track_property_filters: Vec<RangeFilterSet>,
}

impl core::fmt::Debug for MessageParameters {
    /// 従来の `MessageParameters([...])` 形式を保ち、導出したキャッシュを表示しない
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MessageParameters")
            .field(&self.params)
            .finish()
    }
}

impl PartialEq for MessageParameters {
    /// パラメータ列だけで比較する (キャッシュは列から一意に導出される)
    fn eq(&self, other: &Self) -> bool {
        self.params == other.params
    }
}

impl MessageParameters {
    /// 空のパラメータリストを作成する
    pub fn new() -> Self {
        Self::default()
    }

    /// パラメータを末尾に追加する
    pub fn push(&mut self, p: MessageParameter) {
        // TRACK_PROPERTY_FILTER ならコンパイル結果も同時に更新する
        if p.param_type == PARAM_TRACK_PROPERTY_FILTER
            && let MessageParameterValue::LengthPrefixed(bytes) = &p.value
            && let Some(set) = decode_range_filter_set(PARAM_TRACK_PROPERTY_FILTER, bytes)
            && !set.ranges.is_empty()
        {
            // set_id 昇順を保つため、同じ set_id の後ろに挿入する
            let filters = self
                .track_property_filters
                .get_or_insert_with(|| Box::new(MessageParametersCache::default()));
            let position = filters
                .track_property_filters
                .iter()
                .position(|existing| existing.set_id > set.set_id)
                .unwrap_or(filters.track_property_filters.len());
            filters.track_property_filters.insert(position, set);
        }
        self.params.push(p);
    }

    /// パラメータ数を返す
    pub fn len(&self) -> usize {
        self.params.len()
    }

    /// パラメータが空かどうかを返す
    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }

    /// 内部のパラメータスライスを返す
    pub fn as_slice(&self) -> &[MessageParameter] {
        &self.params
    }

    /// LARGEST_OBJECT パラメータを取り除く
    ///
    /// 存在しない場合は何もしない。FETCH_OK の応答範囲は LARGEST_OBJECT が要求範囲内に
    /// あるときだけそこへ切り詰められる (draft-ietf-moq-transport-23 §3.2 (Fetch) /
    /// §3.2.2 (Gaps in a Fetch Stream)) ため、範囲外の値を載せないために使う。
    pub fn remove_largest_object(&mut self) {
        self.params.retain(|p| p.param_type != PARAM_LARGEST_OBJECT);
    }

    /// LARGEST_OBJECT パラメータを設定する
    ///
    /// 既存の LARGEST_OBJECT があれば置き換え、なければ追加する。
    pub fn set_largest_object(&mut self, group_id: u64, object_id: u64) {
        if let Some(existing) = self
            .params
            .iter_mut()
            .find(|p| p.param_type == PARAM_LARGEST_OBJECT)
        {
            existing.value = MessageParameterValue::Location {
                group: group_id,
                object: object_id,
            };
        } else {
            self.params.push(MessageParameter {
                param_type: PARAM_LARGEST_OBJECT,
                value: MessageParameterValue::Location {
                    group: group_id,
                    object: object_id,
                },
            });
        }
    }

    /// Message Parameters をバッファにエンコードする (draft-ietf-moq-transport-23 §9.19 (Control Message Parameters))
    ///
    /// フォーマット: Number(vi64) + デルタエンコードされたパラメータ列
    ///
    /// draft-ietf-moq-transport-23 §9.19 (Control Message Parameters): パラメータ定義が明示的に複数インスタンスを
    /// 許可していない限り、同一 Parameter Type の重複送信は禁止されている。重複がある場合は
    /// `InvalidParameter` を返す。
    ///
    /// # Errors
    ///
    /// - 同一 Parameter Type の重複、型と値形式の不整合: `InvalidParameter`
    /// - 未知の Parameter Type、uint8 値域違反 (PAUSED / GROUP_ORDER / INCLUDE_PROPERTIES)、
    ///   FILL_PARAMETERS の内側スコープ違反
    ///   (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter)): `InvalidParameter`
    /// - LOCATION_FILTER の StartGroup + EndGroupDelta オーバーフロー
    ///   (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter)): `DeltaEncodingOverflow`
    /// - 値長が 2^16-1 バイトを超える KVP
    ///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure)): `FieldLengthExceeded`
    /// - AUTHORIZATION_TOKEN の (Token Type, Token Value) 重複: `MalformedAuthToken`
    pub fn encode(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        // 同一 Parameter Type が複数ある場合、安定ソートにより push 順が保たれたまま隣接し、
        // 2 件目以降は delta=0 でエンコードされる
        let mut sorted = self.params.clone();
        sorted.sort_by_key(|p| p.param_type);

        // draft-ietf-moq-transport-23 §9.19 (Control Message Parameters): "Senders MUST NOT repeat the same
        // Parameter Type in a message unless the parameter definition explicitly allows multiple
        // instances of that type to be sent in a single message."
        // 明示的に複数出現を許可されているのは以下の 2 種:
        //   - AUTHORIZATION_TOKEN (0x03): draft-ietf-moq-transport-23 §9.19.2 (AUTHORIZATION TOKEN Parameter)
        //   - Range Filter (0x25-0x29): draft-ietf-moq-transport-23 §3.3.2 (Range Filters)
        for window in sorted.windows(2) {
            let param_type = window[0].param_type;
            if param_type == window[1].param_type
                && param_type != PARAM_AUTHORIZATION_TOKEN
                && !is_range_filter_type(param_type)
            {
                return Err(MessageError::InvalidParameter);
            }
        }

        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): AUTHORIZATION_TOKEN の
        // (Token Type, Token Value) は alias 解決後に一意でなければならない。
        // USE_ALIAS の alias 解決はセッション状態依存のためコーデック層では検証不可。
        self.validate_auth_token_uniqueness()?;

        varint::encode(sorted.len() as u64, buf);

        let mut prev_type: u64 = 0;
        for param in &sorted {
            // draft-ietf-moq-transport-23 §9.19 (Control Message Parameters): 型と値形式の整合性 + 値域を検証する
            validate_param_encoding(param)?;
            crate::kvp::encode_delta_key(prev_type, param.param_type, buf);
            encode_value(&param.value, buf)?;
            prev_type = param.param_type;
        }
        Ok(())
    }

    /// バッファの先頭から Message Parameters をデコードし `(Self, 消費バイト数)` を返す
    ///
    /// AUTHORIZATION_TOKEN の (Token Type, Token Value) 重複は本メソッドでは検出しない。
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) が求める
    /// 不正トークンの扱いはメッセージ単位の判断であり、Request ID を持つ request では
    /// REQUEST_ERROR (MALFORMED_AUTH_TOKEN) を返す責務がセッション層にある。ここで
    /// decode を失敗させると Request ID が得られずメッセージ単位の reject を送れないため、
    /// [`MessageParameters::validate_auth_token_uniqueness`] を別途呼ぶこと。
    /// セッション層は peer の token cache を使って alias 解決後まで含めた
    /// `Session::validate_peer_message_auth_token_uniqueness` で検証する。
    ///
    /// FILL_PARAMETERS の値は外側の byte length を持たず、`Number of Parameters (vi64)` が内側
    /// スコープの終端を定める (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))。
    /// 本メソッドは内側の個数ぶんだけを読み進めるため、続く外側パラメータを内側へ巻き込まない。
    /// 内側の個数が実際の内側パラメータ数より大きいワイヤは送信側の違反であり、受信側には
    /// 内側の境界が無い。内側として読んだ先に別のフィールドが続く場合は、その先頭を内側の
    /// パラメータとして読み進めて decode が成立し得るため、外側の個数・内側の個数の不一致を
    /// 受信側だけで常に検出できるわけではない。呼び出し側は内側の内容を信頼してはならない。
    ///
    /// 呼び出し側はパラメータブロックの終端までのスライスを渡すこと。Track Properties が後続する
    /// メッセージ (REQUEST_OK / SUBSCRIBE_OK / PUBLISH / FETCH_OK) は payload の残り全体を渡す
    /// ため、KVP の宣言長がパラメータブロックの終端を超えても Track Properties の範囲に収まる
    /// 場合は本メソッドでは検出できず、Track Properties 側の検証に委ねる。KVP の Length varint は
    /// 読めるが宣言長が渡されたスライスの残りを超える場合は、Type を理解したうえで Length/Value が
    /// 直列化と一致しないため `MalformedKeyValue` にする (§8.3 の MUST)。
    ///
    /// # Errors
    ///
    /// - 未知の Parameter Type、同一 Parameter Type の重複、FILL_PARAMETERS の入れ子、Table 7 外の
    ///   内側パラメータ、uint8 値域違反 (PAUSED / GROUP_ORDER / INCLUDE_PROPERTIES)、
    ///   LOCATION_FILTER の未知の Location Filter Type
    ///   (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter)): `InvalidParameter`
    /// - LOCATION_FILTER の StartGroup + EndGroupDelta オーバーフロー、KVP Type / Parameter Type
    ///   の delta オーバーフロー (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) /
    ///   §9.19 (Control Message Parameters)): `DeltaEncodingOverflow`
    /// - Track Namespace のデコード失敗 (空フィールド / フィールド数超過):
    ///   `InvalidTrackNamespace`、4,096 バイト超過: `FieldLengthExceeded`
    ///   (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure))
    /// - 値長が 2^16-1 バイトを超える KVP
    ///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure)): `FieldLengthExceeded`
    /// - count がバッファ容量を超える場合: `MalformedMessage`
    /// - 値の直列化 (Length/Value) が型の定義と一致しない場合 (壊れた AUTHORIZATION_TOKEN、
    ///   宣言長が残りバッファを超える KVP): `MalformedKeyValue`
    /// - ヘッダや値の varint が途中で切れている場合 (count / delta key / Type varint / Length
    ///   varint / 偶数型の値 varint の途中終端、LOCATION_FILTER の必須フィールド欠落、
    ///   TRACK_NAMESPACE_PREFIX の Track Namespace 値が途中で切れている場合、
    ///   FILL_PARAMETERS の Number of Parameters と内側パラメータの varint 終端): `UnexpectedEof`
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), MessageError> {
        Self::decode_inner(buf, true)
    }

    /// `decode` の実装本体
    ///
    /// `allow_fill` が false のときは FILL_PARAMETERS の入れ子を拒否する。
    fn decode_inner(buf: &[u8], allow_fill: bool) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;

        let (count, n) = varint::decode(&buf[pos..])?;
        pos += n;

        // 各パラメータは最低 2 バイト (delta varint + value) 必要なので、
        // 残りバッファの半分を超える count は不正
        let remaining = buf.len() - pos;
        // count (u64) を usize に切り捨ててから比較すると 32bit 環境で巨大 count が
        // ガードをすり抜けるため、u64 空間で比較する ((remaining / 2) as u64 は widening で安全)
        if count > (remaining / 2) as u64 {
            return Err(MessageError::MalformedMessage(
                "message parameter count exceeds buffer capacity",
            ));
        }

        let mut params = Vec::new();
        let mut prev_type: u64 = 0;

        for _ in 0..count {
            let (param_type, delta) = crate::kvp::decode_delta_key(prev_type, buf, &mut pos)?;

            // draft-ietf-moq-transport-23 §9.19 (Control Message Parameters): パラメータ定義が明示的に許可して
            // いない同一型の繰り返しは PROTOCOL_VIOLATION。許可される 2 種は `encode()` の注記を参照。
            // Range Filter の (Parameter Type, SetID, Property Type) 重複は codec 層ではなく
            // `validate_range_filters()` が INVALID_FILTER 相当として検出する。
            // delta == 0 かつ最初のパラメータでない場合が同一型の繰り返しにあたる。
            if delta == 0
                && !params.is_empty()
                && param_type != PARAM_AUTHORIZATION_TOKEN
                && !is_range_filter_type(param_type)
            {
                return Err(MessageError::InvalidParameter);
            }

            // 未知のパラメータ型は PROTOCOL_VIOLATION
            let encoding = value_encoding(param_type)?;
            // FILL_PARAMETERS の値は内側スコープを持つため、内側で再帰しないことを
            // 示すフラグを値のデコードまで引き継ぐ (`decode_value` を参照)
            let (mut value, consumed) = decode_value(encoding, &buf[pos..], allow_fill)?;
            pos += consumed;

            // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): AUTHORIZATION_TOKEN は Token 構造として検証する
            // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 既知 Type の Value が定義された serialization と
            // 一致しない場合は MALFORMED_KEY_VALUE
            if param_type == PARAM_AUTHORIZATION_TOKEN
                && let MessageParameterValue::LengthPrefixed(ref bytes) = value
            {
                let token = AuthorizationToken::decode(bytes)?;
                value = MessageParameterValue::AuthorizationToken(token);
            }

            // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter) / draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter) /
            // draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
            // encode 側と同じ値域検証を行う
            if let MessageParameterValue::Uint8(v) = &value {
                validate_uint8_param_value(param_type, *v)?;
            }

            params.push(MessageParameter { param_type, value });
            prev_type = param_type;
        }

        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): AUTHORIZATION_TOKEN の
        // (Token Type, Token Value) 重複はここでは検出しない。decode を失敗させると
        // Request ID が得られず、メッセージ単位の REQUEST_ERROR (MALFORMED_AUTH_TOKEN) を
        // 送れなくなるため、`MessageParameters::validate_auth_token_uniqueness` (alias 解決を
        // 要さない範囲) または `Session::validate_peer_message_auth_token_uniqueness`
        // (alias 解決後まで含む) で検証する。
        // TRACK_PROPERTY_FILTER のコンパイル結果を 1 回だけ作る
        let track_property_filters = compile_track_property_filters(&params);
        Ok((
            Self {
                params,
                track_property_filters: if track_property_filters.is_empty() {
                    None
                } else {
                    Some(Box::new(MessageParametersCache {
                        track_property_filters,
                    }))
                },
            },
            pos,
        ))
    }

    // ─── アクセサ ──────────────────────────────────────────────

    /// OBJECT_DELIVERY_TIMEOUT (type 0x02) の値を返す
    pub fn object_delivery_timeout(&self) -> Option<u64> {
        self.find_varint(PARAM_OBJECT_DELIVERY_TIMEOUT)
    }

    /// SUBGROUP_DELIVERY_TIMEOUT (type 0x06) の値を返す (draft-ietf-moq-transport-23 §9.19.3)
    pub fn subgroup_delivery_timeout(&self) -> Option<u64> {
        self.find_varint(PARAM_SUBGROUP_DELIVERY_TIMEOUT)
    }

    /// FILL_TIMEOUT (type 0x0A) の値を返す (draft-ietf-moq-transport-23 §9.19.5 (FILL TIMEOUT Parameter))
    pub fn fill_timeout(&self) -> Option<u64> {
        self.find_varint(PARAM_FILL_TIMEOUT)
    }

    /// RENDEZVOUS_TIMEOUT (type 0x04) の値を返す
    ///
    /// draft-ietf-moq-transport-23 §9.19.6 (RENDEZVOUS TIMEOUT Parameter)。
    pub fn rendezvous_timeout(&self) -> Option<u64> {
        self.find_varint(PARAM_RENDEZVOUS_TIMEOUT)
    }

    /// FILL_PARAMETERS (type 0x23) の内側パラメータ群を返す
    ///
    /// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
    /// 存在しない場合は `None` を返す。内側は外側とは別のパラメータスコープ
    /// (Table 7) であり、subscription 状態として保持されない。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn fill_parameters(&self) -> Option<&MessageParameters> {
        for p in &self.params {
            if p.param_type == PARAM_FILL_PARAMETERS
                && let MessageParameterValue::FillParameters(ref inner) = p.value
            {
                return Some(inner);
            }
        }
        None
    }

    /// 指定型のパラメータをすべて除去する
    ///
    /// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
    /// FILL_PARAMETERS は運んできたメッセージにのみ適用され subscription 状態として
    /// 保持されない (sticky 対象外) ため、適用待ちグループの累積パラメータ
    /// (`Subscription::pending_update_params`) への保持から除外する用途に使う。
    pub(crate) fn remove_type(&mut self, param_type: u64) {
        self.params.retain(|p| p.param_type != param_type);
        if param_type == PARAM_TRACK_PROPERTY_FILTER {
            self.track_property_filters = None;
        }
    }

    /// すべての AUTHORIZATION_TOKEN (type 0x03) を返す
    ///
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): AUTHORIZATION_TOKEN は同一メッセージ内で複数回出現できる
    pub fn authorization_tokens(&self) -> Vec<&AuthorizationToken> {
        self.params
            .iter()
            .filter_map(|p| {
                if p.param_type == PARAM_AUTHORIZATION_TOKEN
                    && let MessageParameterValue::AuthorizationToken(ref t) = p.value
                {
                    Some(t)
                } else {
                    None
                }
            })
            .collect()
    }

    /// EXPIRES (type 0x08) パラメータが存在するかどうかを返す
    ///
    /// EXPIRES=0 もパラメータとしては存在する。
    /// `has_expires() == true` の場合でも `expires()` は `None` を返しうる
    /// (EXPIRES=0 のとき)。
    /// draft-ietf-moq-transport-23 §9.19.16 (将来の draft で変更される可能性がある)
    pub fn has_expires(&self) -> bool {
        self.params.iter().any(|p| p.param_type == PARAM_EXPIRES)
    }

    /// EXPIRES (type 0x08) の値を返す
    ///
    /// EXPIRES=0 または不在の場合は `None` を返す。
    /// draft-ietf-moq-transport-23 §9.19.16 (将来の draft で変更される可能性がある)
    /// では「EXPIRES が 0 または不在なら subscription は expire しないか、
    /// 不明な時刻に expire する」と規定される。本実装では両者を「期限なし」
    /// (`None`) として正規化する。
    pub fn expires(&self) -> Option<u64> {
        self.find_varint(PARAM_EXPIRES).filter(|&v| v != 0)
    }

    /// LARGEST_OBJECT (type 0x09) の値を (group, object) として返す
    pub fn largest_object(&self) -> Option<(u64, u64)> {
        for p in &self.params {
            if p.param_type == PARAM_LARGEST_OBJECT
                && let MessageParameterValue::Location { group, object } = &p.value
            {
                return Some((*group, *object));
            }
        }
        None
    }

    /// PAUSED (type 0x11) の値を返す
    ///
    /// draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 0 は unpaused、
    /// 1 は paused。省略時は `None` を返し、呼び出し側がメッセージ種別に応じた
    /// 既定値を決める (REQUEST_UPDATE / PUBLISH_STATE_NOTIFY は現在値の維持、
    /// それ以外は 0 = unpaused)。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn paused(&self) -> Option<u8> {
        self.find_uint8(PARAM_PAUSED)
    }

    /// INCLUDE_PROPERTIES (type 0x35) の値を返す
    ///
    /// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
    /// 0 (Properties を送らない) / 1 (送る)。不在時は default 1 として扱う。
    pub fn include_properties(&self) -> Option<u8> {
        self.find_uint8(PARAM_INCLUDE_PROPERTIES)
    }

    /// SUBSCRIBER_PRIORITY (type 0x20) の値を返す
    pub fn subscriber_priority(&self) -> Option<u8> {
        self.find_uint8(PARAM_SUBSCRIBER_PRIORITY)
    }

    /// LOCATION_FILTER (type 0x21) を typed filter として返す
    ///
    /// パラメータ省略時と Location Filter Type 0x00 (no filter) のときは `None` を返す。
    /// REQUEST_UPDATE での削除指示と省略の区別が必要な場合は
    /// `location_filter_update` を使う。
    ///
    /// # Errors
    ///
    /// 0x21 の値が Location Filter 形式でない場合は `InvalidParameter`、
    /// `StartGroup + EndGroupDelta` が 2^64 - 1 を超える場合は `DeltaEncodingOverflow` を返す。
    pub fn location_filter_typed(&self) -> Result<Option<LocationFilter>, MessageError> {
        match self.location_filter_update()? {
            LocationFilterUpdate::Set(filter) => Ok(Some(filter)),
            LocationFilterUpdate::Unchanged | LocationFilterUpdate::Removed => Ok(None),
        }
    }

    /// LOCATION_FILTER (type 0x21) の更新指示を返す
    ///
    /// draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter): Location Filter
    /// Type 0x00 (None) は no filter であり、REQUEST_UPDATE / PUBLISH_STATE_NOTIFY では
    /// フィルタ削除になる。パラメータ省略 (値 unchanged) と区別する。
    ///
    /// # Errors
    ///
    /// 0x21 の値が Location Filter 形式でない (公開 API による in-memory 構築でのみ
    /// 起こりうる) 場合は `InvalidParameter`、`StartGroup + EndGroupDelta` が 2^64 - 1 を
    /// 超える場合は `DeltaEncodingOverflow` を返す。
    pub fn location_filter_update(&self) -> Result<LocationFilterUpdate, MessageError> {
        for p in &self.params {
            if p.param_type != PARAM_LOCATION_FILTER {
                continue;
            }
            let MessageParameterValue::LocationFilter(filter) = &p.value else {
                return Err(MessageError::InvalidParameter);
            };
            filter.validate()?;
            return Ok(if *filter == LocationFilter::NoFilter {
                LocationFilterUpdate::Removed
            } else {
                LocationFilterUpdate::Set(*filter)
            });
        }
        Ok(LocationFilterUpdate::Unchanged)
    }

    /// GROUP_ORDER (type 0x22) の値を返す
    pub fn group_order(&self) -> Option<u8> {
        self.find_uint8(PARAM_GROUP_ORDER)
    }

    /// NEW_GROUP_REQUEST (type 0x32) の値を返す
    pub fn new_group_request(&self) -> Option<u64> {
        self.find_varint(PARAM_NEW_GROUP_REQUEST)
    }

    /// TRACK_NAMESPACE_PREFIX (type 0x34) の値を返す (draft-ietf-moq-transport-23 §9.19.20 (TRACK_NAMESPACE_PREFIX Parameter))
    pub fn track_namespace_prefix(&self) -> Option<&TrackNamespace> {
        for p in &self.params {
            if p.param_type == PARAM_TRACK_NAMESPACE_PREFIX
                && let MessageParameterValue::TrackNamespacePrefix(ref ns) = p.value
            {
                return Some(ns);
            }
        }
        None
    }

    /// SUBSCRIBE_TRACKS_ID (type 0x36) の値を返す
    ///
    /// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter): この
    /// パラメータは SUBSCRIBE_TRACKS の結果として送られた PUBLISH にだけ出現し、値は
    /// 元の SUBSCRIBE_TRACKS の Request ID である。本ライブラリは SUBSCRIBE_TRACKS を
    /// 実装し、セッション層が送信側の prefix 一致・PUBLISH_SKIPPED 済み track・重複 PUBLISH を
    /// 検証する。このアクセサは値を返すだけで、検証は行わない。受信側は値を関連付け情報
    /// として保持し、要求が見つからないことを理由に PUBLISH を拒否しない。
    /// 省略時は `None` を返す。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn subscribe_tracks_id(&self) -> Option<u64> {
        self.find_varint(PARAM_SUBSCRIBE_TRACKS_ID)
    }

    /// 指定した Range Filter 型 (0x25-0x29) の全インスタンスのバイト列を出現順に返す
    ///
    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): Range Filter は同一 Parameter Type が
    /// 同一メッセージ内で複数回出現できる。1 インスタンスは 1 SetID しか持てず、SetID ごとの
    /// 結果は OR 結合される (SetID=0 OR SetID=1 OR ... SetID=255) ため、フィルタを正しく評価するには
    /// 全インスタンスが必要になる。単一インスタンスしか返さない検索ヘルパーでは表現できない。
    ///
    /// フィルタの実際の適用 (§3.3.3 の `Pass = (NOT Paused) AND Location Filters AND Range Filters`) は
    /// 本クレートの責務ではなく、返したバイト列を解釈する呼び出し側が行う。
    ///
    /// REQUEST_UPDATE の削除指示にあたる Length=0 のインスタンスも空スライスとして含まれる
    /// (フィルタとしては評価できない)。呼び出し側で除外すること。
    /// Range Filter 型以外を渡した場合は空の `Vec` を返す。
    /// この節番号・規則は draft-ietf-moq-transport-23 由来であり将来の draft 改版で変わる可能性がある。
    pub fn range_filters(&self, param_type: u64) -> Vec<&[u8]> {
        if !is_range_filter_type(param_type) {
            return Vec::new();
        }
        self.params
            .iter()
            .filter_map(|p| {
                if p.param_type == param_type
                    && let MessageParameterValue::LengthPrefixed(ref bytes) = p.value
                {
                    Some(bytes.as_slice())
                } else {
                    None
                }
            })
            .collect()
    }

    /// 指定型の Range Filter をデコードして [`RangeFilterSet`] の列で返す
    ///
    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters) のデルタエンコーディングを解決し、
    /// 絶対値の範囲として扱えるようにする。範囲を 1 つも持たないインスタンス
    /// (Length=0 の削除指示や SetID のみ) と、パースできないインスタンスは除外する。
    ///
    /// パース不能な入力は `validate_range_filters` が受信・送信の両経路で先に弾いているため、
    /// 状態として保持する時点では現れない。
    pub fn range_filter_sets(&self, param_type: u64) -> Vec<RangeFilterSet> {
        self.range_filters(param_type)
            .into_iter()
            .filter_map(|bytes| decode_range_filter_set(param_type, bytes))
            .filter(|set| !set.ranges.is_empty())
            .collect()
    }

    /// TRACK_PROPERTY_FILTER (0x29) を Track Properties に対して評価する
    ///
    /// draft-ietf-moq-transport-23 §3.6.1 (Filtering SUBSCRIBE_TRACKS): "Range Filters
    /// Section 3.3.2 can be used in SUBSCRIBE_TRACKS to filter Tracks in a namespace using the
    /// Track Property Filter." フィルタが無い場合はすべての Track を通す。Range を持たない
    /// インスタンス (Length=0 の削除指示) はフィルタとして機能しないため評価対象から外す。
    ///
    /// §3.3.2 (Range Filters) の SetID の扱いは Object の Range Filter と同じであり、
    /// 同じ SetID の Set はすべて満たす必要があり、いずれかの SetID を満たせば通す。
    /// Property を持たない Track は条件を満たせない (AND が落ちる)。
    /// 節番号・規則は draft 由来であり将来 draft 改版で変わる可能性がある。
    pub fn track_property_filter_passes(&self, track_properties: &TrackProperties) -> bool {
        // コンパイル済みのキャッシュを参照する (呼び出しのたびに再デコードしない)
        let sets = self
            .track_property_filters
            .as_deref()
            .map_or(&[][..], |cache| cache.track_property_filters.as_slice());
        if sets.is_empty() {
            return true;
        }
        // set_id 昇順に並んでいるため、同じ SetID の連続区間ごとに AND を評価し、
        // いずれかの SetID が満たせば true を返す (§3.3.2)
        let mut index = 0;
        while index < sets.len() {
            let set_id = sets[index].set_id;
            let mut all_pass = true;
            while index < sets.len() && sets[index].set_id == set_id {
                let set = &sets[index];
                let pass = match set.property_type {
                    Some(property_type) => track_properties
                        .find_varint(property_type)
                        .is_some_and(|value| set.contains(value)),
                    None => false,
                };
                if !pass {
                    all_pass = false;
                }
                index += 1;
            }
            if all_pass {
                return true;
            }
        }
        false
    }

    /// SUBSCRIBE_TRACKS の Parameters から resulting PUBLISH に載せる    /// SUBSCRIBE_TRACKS の Parameters から resulting PUBLISH に載せる
    /// initial subscription parameters を導出する
    ///
    /// draft-ietf-moq-transport-23 §3.6.2 (Parameters on SUBSCRIBE_TRACKS):
    /// SUBSCRIBE_TRACKS 由来の PUBLISH には SUBSCRIBE_TRACKS の Parameters が
    /// initial subscription parameters として明示的に載る。
    /// PUBLISH に出現可能な subset (`PUBLISH_ALLOWED_PARAMS`) のみ残し、
    /// AUTHORIZATION TOKEN は除外する (送信者義務。draft-ietf-moq-transport-23
    /// §9.19.2 (AUTHORIZATION TOKEN Parameter) の MUST NOT copy)。
    /// SUBSCRIBE_TRACKS_ID も除外する。これは SUBSCRIBE_TRACKS のパラメータではなく、
    /// 元の要求の Request ID を指す PUBLISH 専用の識別子であり
    /// (draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter))、
    /// publisher が PUBLISH ごとに自分で設定する値だからである。
    /// 本メソッドは濾過のみ行い、subscription 側の PAUSED 状態は見ない。
    /// 蓄積値と明示値が競合した場合は、呼び出し側で明示値を優先して解決すること。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub fn resulting_publish_parameters(&self) -> MessageParameters {
        let mut result = MessageParameters::new();
        for p in &self.params {
            if p.param_type == PARAM_AUTHORIZATION_TOKEN {
                continue;
            }
            // 元の SUBSCRIBE_TRACKS の Request ID は要求のパラメータから引き継がず、
            // PUBLISH を送る側が改めて指定する
            if p.param_type == PARAM_SUBSCRIBE_TRACKS_ID {
                continue;
            }
            if crate::message::PUBLISH_ALLOWED_PARAMS.contains(&p.param_type) {
                result.params.push(p.clone());
            }
        }
        result
    }

    /// 後続の REQUEST_UPDATE のパラメータをマージする (draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17), draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions))
    ///
    /// 各パラメータ型について後の値で上書きする (field-by-field merge)。
    /// AUTHORIZATION_TOKEN (0x03) は複数回出現が許可されているため上書きせず追記する。
    ///
    /// Range Filter (0x25-0x29) は同一 Parameter Type が複数インスタンス存在しうるため、型単位で
    /// まとめて置換する (draft-ietf-moq-transport-23 §3.3.2: "In REQUEST_UPDATE, Length of 0 removes
    /// the filter; non-zero replaces it entirely.")。型単位の置換であり、sets と Property Types を
    /// 含めて全体が対象になる (Length=0 の符号化は §8.6 (Range Filter Structure))。
    /// セマンティクスは以下のとおり:
    ///
    /// - `other` に型 X が出現した場合: `self` の型 X を全削除し、`other` の非ゼロインスタンスを
    ///   すべて追加する (Length=0 のみなら追加は 0 件 = 削除だけになる)
    /// - `other` に型 X が含まれない場合: `self` の型 X は変更しない
    ///   (§3.3.2: "If a filter parameter is omitted from REQUEST_UPDATE, it is unchanged.")
    ///
    /// 同一 REQUEST_UPDATE 内に型 X の Length=0 と非ゼロが混在した場合、全削除のあとに非ゼロを
    /// 追加するため非ゼロが残る。§3.3.2 はこの混在について規定しておらず、本実装の選択である。
    ///
    /// Range Filter 型の値が `LengthPrefixed` 以外の場合 (公開 API による in-memory 構築でのみ
    /// 起こりうる) も型単位の置換対象として扱う。その値は `encode()` が `InvalidParameter`、
    /// `validate_range_filters()` が `ProtocolViolation` で検出する。
    pub fn merge_from(&mut self, other: &MessageParameters) {
        // 削除パス: other に出現した Range Filter 型を self からまとめて削除する。
        // 逐次ループ内で型ごとに「全削除 → 追加」を行うと、other に同一型が 2 件以上あるとき
        // 2 件目の削除で 1 件目に追加したインスタンスまで消えてしまうため、削除を先に済ませる。
        // Range Filter 型は 5 種しかないので、重複を除いて `retain` の線形探索を
        // `other` のパラメータ数ではなく型数 (最大 5) で抑える
        let mut reset_types: Vec<u64> = Vec::new();
        for p in other.as_slice() {
            if is_range_filter_type(p.param_type) && !reset_types.contains(&p.param_type) {
                reset_types.push(p.param_type);
            }
        }
        self.params.retain(|e| !reset_types.contains(&e.param_type));

        // 追加パス: Range Filter は非ゼロ Length のみ追加し、それ以外は従来どおり型ごとに上書きする
        for p in other.as_slice() {
            if is_range_filter_type(p.param_type) {
                // draft-ietf-moq-transport-23 §3.3.2: Length=0 は削除のみを意味するので追加しない
                if let MessageParameterValue::LengthPrefixed(bytes) = &p.value
                    && bytes.is_empty()
                {
                    continue;
                }
                self.params.push(p.clone());
                continue;
            }
            if p.param_type != PARAM_AUTHORIZATION_TOKEN
                && let Some(existing) = self
                    .params
                    .iter_mut()
                    .find(|e| e.param_type == p.param_type)
            {
                existing.value = p.value.clone();
                continue;
            }
            self.params.push(p.clone());
        }
        // 追加・置換した TRACK_PROPERTY_FILTER をまとめてコンパイルし直す
        let track_property_filters = compile_track_property_filters(&self.params);
        self.track_property_filters = if track_property_filters.is_empty() {
            None
        } else {
            Some(Box::new(MessageParametersCache {
                track_property_filters,
            }))
        };
    }

    // ─── スコープ検証 ──────────────────────────────────────────

    /// デコードしたパラメータがメッセージ種別に対して許可されているか検証する
    ///
    /// draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope): 許可されていないメッセージ種別に出現した場合は
    /// PROTOCOL_VIOLATION を返す。
    pub fn validate_scope(&self, allowed: &[u64]) -> Result<(), MessageError> {
        for p in &self.params {
            if !allowed.contains(&p.param_type) {
                return Err(MessageError::InvalidParameter);
            }
        }
        Ok(())
    }

    /// FILL_PARAMETERS の内側パラメータのスコープを検証する
    ///
    /// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter): 内側のパラメータは
    /// `FILL_PARAMETERS_ALLOWED_PARAMS` に限られ、それ以外の受信は INVALID_PARAMETER で
    /// セッションを閉じる MUST。本 codec も `InvalidParameter` を返す。また同 §9.19 (Control Message
    /// Parameters) は、同じパラメータ型の繰り返しを送信側の MUST NOT、受信側の SHOULD 検証
    /// (INVALID_PARAMETER で閉じる) と定める。wire では内側スコープを
    /// `decode_fill_parameters` が、重複を `decode_inner` の一般規則が検証する。
    /// decode 済みメッセージを直接受け取る session API 経路でも同じ検証を行う。
    pub(crate) fn validate_fill_parameters_scope(&self) -> Result<(), MessageError> {
        let mut seen = false;
        for p in &self.params {
            if p.param_type != PARAM_FILL_PARAMETERS {
                continue;
            }
            // 同じパラメータ型の繰り返しは §9.19 (Control Message Parameters) が送信側の
            // MUST NOT、受信側の SHOULD 検証 (INVALID_PARAMETER) と定める
            if seen {
                return Err(MessageError::InvalidParameter);
            }
            seen = true;
            match &p.value {
                MessageParameterValue::FillParameters(inner) => {
                    inner
                        .validate_scope(FILL_PARAMETERS_ALLOWED_PARAMS)
                        .map_err(|_| MessageError::InvalidParameter)?;
                }
                // wire の decode は型と値の不一致を拒否する。decode を通らない手組み
                // メッセージも同じくセッションを閉じる (他の手組み不正パラメータと同じ扱い)
                _ => {
                    return Err(MessageError::InvalidParameter);
                }
            }
        }
        Ok(())
    }

    /// AUTHORIZATION_TOKEN の (Token Type, Token Value) の一意性を検証する
    ///
    /// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): "The receiver
    /// of a message containing a well-formed Token structure that is otherwise invalid
    /// MUST reject that message with an MALFORMED_AUTH_TOKEN error."
    ///
    /// REGISTER / USE_VALUE の (Token Type, Token Value) の重複を「構造は正しいが内容が
    /// 不正」として `MalformedAuthToken` で返す。重複が無ければ `Ok(())` を返す。
    ///
    /// 対象は alias 解決を要さない Token に限る。§8.9 が定める「alias 解決後の一意性」
    /// ("unique after resolving any aliases") のうち、USE_ALIAS を含む重複 (同一 Alias の
    /// USE_ALIAS の繰り返し、同一メッセージ内の REGISTER とそれを参照する USE_ALIAS の
    /// 組み合わせ) は alias 解決を要するため本検証の対象外である。受信メッセージに対しては
    /// セッション層の `Session::validate_peer_message_auth_token_uniqueness` が peer の
    /// token cache を使って alias 解決後まで含めた検証を行う。本メソッドは alias 解決を
    /// 要さない範囲の検証として残し、[`MessageParameters::encode`] の送信値検証でも使う。
    ///
    /// [`MessageParameters::decode`] は本検証を行わない。受信 request の reject はセッション層が
    /// `Session::validate_peer_message_auth_token_uniqueness` で判定する。本メソッドの呼び出し元は
    /// [`MessageParameters::encode`] の送信値検証である。
    pub fn validate_auth_token_uniqueness(&self) -> Result<(), MessageError> {
        validate_auth_token_uniqueness(self.params.iter().filter_map(|p| {
            if p.param_type == PARAM_AUTHORIZATION_TOKEN
                && let MessageParameterValue::AuthorizationToken(ref token) = p.value
            {
                Some(token)
            } else {
                None
            }
        }))
    }

    /// Range Filter パラメータ (0x25-0x29) が 1 つでも含まれているかを返す
    ///
    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters) の検証を行うかどうかの判定に使う。
    /// `count_range_filters()` が 0 でも Range Filter パラメータ自体は存在しうるため、
    /// Range の総数ではなくパラメータの有無で判定しなければ検証がすり抜ける。
    /// Range 総数が 0 になるのは次の場合:
    /// - Length=0 (REQUEST_UPDATE でのフィルタ削除指示)
    /// - 0x25-0x27 でペイロードが SetID のみ
    /// - 0x28 / 0x29 でペイロードが SetID + Property Type のみ
    /// - 内部構造のパースに失敗した (`count_range_filters()` が数えられず 0 に畳まれる)
    ///
    /// この節番号・規則は draft-ietf-moq-transport-23 由来であり将来の draft 改版で変わる可能性がある。
    pub fn has_range_filters(&self) -> bool {
        self.params
            .iter()
            .any(|p| is_range_filter_type(p.param_type))
    }

    /// Range Filter パラメータ (0x25-0x29) に含まれる Range の総数を返す
    ///
    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): MAX_FILTER_RANGES は
    /// 全 Range Filter パラメータ内の Range 総数を制限する。
    /// 内部構造のパースに失敗した場合は 0 を返す (パースエラーは別途検証する)。
    pub fn count_range_filters(&self) -> u64 {
        self.params
            .iter()
            .filter(|p| is_range_filter_type(p.param_type))
            .filter_map(|p| match &p.value {
                MessageParameterValue::LengthPrefixed(bytes) => {
                    count_ranges_in_filter(p.param_type, bytes)
                }
                _ => None,
            })
            .sum()
    }

    /// Range Filter パラメータの内部構造を検証する
    ///
    /// draft-ietf-moq-transport-23 §3.3.2 (Range Filters):
    /// - デルタエンコーディングの結果が 2^64-1 を超える場合は INVALID_FILTER
    /// - 同一メッセージ内で (Parameter Type, SetID, Property Type) が重複する場合は INVALID_FILTER
    ///
    /// 同一 Parameter Type の複数出現そのものは仕様上許可されているため codec 層では弾かない。
    /// Property Type フィールドを持たない 0x25-0x27 では判定キーが実質 (Parameter Type, SetID) に
    /// なる (`parse_range_filter_header` が Property Type に `None` を返す)。
    pub fn validate_range_filters(&self) -> Result<(), MessageError> {
        let mut seen: alloc::vec::Vec<(u64, u8, Option<u64>)> = alloc::vec::Vec::new();
        for p in &self.params {
            if !is_range_filter_type(p.param_type) {
                continue;
            }
            let MessageParameterValue::LengthPrefixed(bytes) = &p.value else {
                return Err(MessageError::InvalidParameter);
            };
            // draft-ietf-moq-transport-23 §3.3.2: Length=0 は REQUEST_UPDATE でのフィルタ削除を表し、
            // SetID フィールド自体がワイヤ上に存在しない (ペイロードが空)。仕様の重複規則が対象とする
            // (Parameter Type, SetID, Property Type) を持たないため重複検証から除外する。
            if bytes.is_empty() {
                continue;
            }
            let (set_id, property_type, _) = parse_range_filter_header(p.param_type, bytes).ok_or(
                MessageError::ProtocolViolation("malformed Range Filter header"),
            )?;
            // デルタ溢出検証
            validate_range_filter_deltas(p.param_type, bytes)?;
            seen.push((p.param_type, set_id, property_type));
        }
        // 重複検証: (Parameter Type, SetID, Property Type)
        //
        // キーごとに線形探索すると比較回数がインスタンス数の 2 乗になる。同一 Parameter Type の
        // 複数出現が許可された結果、1 メッセージに載る Range Filter の個数は制御メッセージ長
        // (2^16-1 バイト) 律速まで増え、かつ Range を持たないインスタンスは MAX_FILTER_RANGES の
        // 上限判定 (Range 総数) を通過してここへ到達する。ネットワーク入力で二次オーダーの
        // 計算量を踏ませないため、ソートしてから隣接比較する。
        seen.sort_unstable();
        if seen.windows(2).any(|w| w[0] == w[1]) {
            return Err(MessageError::ProtocolViolation(
                "duplicate Range Filter (Parameter Type, SetID, Property Type)",
            ));
        }
        Ok(())
    }

    // ─── 検索ヘルパー ──────────────────────────────────────────

    /// uint8 型パラメータの値を検索する
    fn find_uint8(&self, param_type: u64) -> Option<u8> {
        for p in &self.params {
            if p.param_type == param_type
                && let MessageParameterValue::Uint8(v) = p.value
            {
                return Some(v);
            }
        }
        None
    }

    /// varint 型パラメータの値を検索する
    fn find_varint(&self, param_type: u64) -> Option<u64> {
        for p in &self.params {
            if p.param_type == param_type
                && let MessageParameterValue::VarInt(v) = p.value
            {
                return Some(v);
            }
        }
        None
    }
}

/// TRACK_PROPERTY_FILTER (0x29) を評価用にコンパイルする
///
/// `LengthPrefixed` でない値、パースできない値、Range を 1 つも持たない値
/// (Length=0 の削除指示や SetID のみ) は除外する。評価を set_id ごとの連続走査で
/// 行えるよう set_id 昇順に並べる (同じ set_id 内の順序は入力順を保つ)。
fn compile_track_property_filters(params: &[MessageParameter]) -> Vec<RangeFilterSet> {
    let mut sets: Vec<RangeFilterSet> = params
        .iter()
        .filter_map(|p| {
            if p.param_type == PARAM_TRACK_PROPERTY_FILTER
                && let MessageParameterValue::LengthPrefixed(bytes) = &p.value
            {
                decode_range_filter_set(PARAM_TRACK_PROPERTY_FILTER, bytes)
            } else {
                None
            }
        })
        .filter(|set| !set.ranges.is_empty())
        .collect();
    sets.sort_by_key(|set| set.set_id);
    sets
}

// ─── 値のエンコード/デコード ───────────────────────────────────

/// uint8 値パラメータの値域を検証する
///
/// - PAUSED (0x11): 0 (unpaused) または 1 (paused) のみ
///   (draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter))
/// - GROUP_ORDER (0x22): 1 (Ascending) または 2 (Descending) のみ (draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter))
/// - INCLUDE_PROPERTIES (0x35): 0 または 1 のみ (draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter))
///
/// encode と decode の両経路で同一の検証を行い、検証の非対称を防ぐ。
fn validate_uint8_param_value(param_type: u64, value: u8) -> Result<(), MessageError> {
    match param_type {
        PARAM_PAUSED if value > 1 => Err(MessageError::InvalidParameter),
        PARAM_GROUP_ORDER if value != 1 && value != 2 => Err(MessageError::InvalidParameter),
        PARAM_INCLUDE_PROPERTIES if value > 1 => Err(MessageError::InvalidParameter),
        _ => Ok(()),
    }
}

/// パラメータ型と値の整合性を検証する (encode 側)
///
/// decode 側は `value_encoding()` + `decode_value()` で型と値形式の整合性を保証しているが、
/// encode 側でも同等の検証を行い、RFC 非準拠のワイヤーフォーマット生成を防ぐ。
fn validate_param_encoding(param: &MessageParameter) -> Result<(), MessageError> {
    let expected = value_encoding(param.param_type)?;
    // エンコーディング種別が同じでも variant が異なる型があるため、
    // 型ごとに許可する variant を厳密に判定する。
    //   - 0x03 AUTHORIZATION_TOKEN: AuthorizationToken のみ
    //   - 0x21 LOCATION_FILTER: LocationFilter のみ
    //   - 0x23 FILL_PARAMETERS: FillParameters のみ
    // encoding の一致だけで受理すると、encode は通るのに decode が別 variant へ
    // 解釈したり拒否したりするラウンドトリップ不整合が生じる。
    let actual_matches = match &param.value {
        MessageParameterValue::Uint8(_) => matches!(expected, ValueEncoding::Uint8),
        MessageParameterValue::VarInt(_) => matches!(expected, ValueEncoding::VarInt),
        MessageParameterValue::Location { .. } => matches!(expected, ValueEncoding::Location),
        MessageParameterValue::LengthPrefixed(_) => {
            // LengthPrefixed を受ける型のうち、専用 variant を要求するのは
            // 0x03 AUTHORIZATION_TOKEN だけである。0x25-0x29 の Range Filter は生バイト列を
            // 受理するため、ここでは 0x03 だけを除外する
            matches!(expected, ValueEncoding::LengthPrefixed)
                && param.param_type != PARAM_AUTHORIZATION_TOKEN
        }
        MessageParameterValue::LocationFilter(_) => {
            matches!(expected, ValueEncoding::LocationFilter)
                && param.param_type == PARAM_LOCATION_FILTER
        }
        MessageParameterValue::FillParameters(_) => {
            matches!(expected, ValueEncoding::FillParameters)
                && param.param_type == PARAM_FILL_PARAMETERS
        }
        MessageParameterValue::AuthorizationToken(_) => {
            matches!(expected, ValueEncoding::LengthPrefixed)
                && param.param_type == PARAM_AUTHORIZATION_TOKEN
        }
        MessageParameterValue::TrackNamespacePrefix(_) => {
            matches!(expected, ValueEncoding::TrackNamespacePrefix)
        }
    };
    if !actual_matches {
        return Err(MessageError::InvalidParameter);
    }

    // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter) / draft-ietf-moq-transport-23 §9.19.8 (GROUP ORDER Parameter) /
    // draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
    // decode 側と同じ値域検証を行う
    if let MessageParameterValue::Uint8(v) = &param.value {
        validate_uint8_param_value(param.param_type, *v)?;
    }

    // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter):
    // decode 側と同じ値域検証を行い、StartGroup + EndGroupDelta のオーバーフローを
    // PROTOCOL_VIOLATION として拒否する (型 0x21 が LocationFilter variant のみを
    // 受理することは上の match で保証済み)。
    if let MessageParameterValue::LocationFilter(filter) = &param.value {
        filter.validate()?;
    }

    // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
    // encode 側でも内側スコープ (Table 7) を検証し、decode 側との非対称を防ぐ。
    // 型 0x23 が FillParameters variant のみを受理することは上の match で保証済み。
    // 内側の重複・値域検証は `encode_value` 側の `inner.encode()` が行う。
    // 内側に FILL_PARAMETERS を含む入れ子も、ここで内側スコープ外として拒否されるため
    // エンコードが再帰しない。
    if let MessageParameterValue::FillParameters(inner) = &param.value {
        inner
            .validate_scope(FILL_PARAMETERS_ALLOWED_PARAMS)
            .map_err(|_| MessageError::InvalidParameter)?;
    }

    Ok(())
}

/// FILL_PARAMETERS の値 (個数プレフィックス付きの内側パラメータ列) をデコードする
///
/// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter): "Its value is a Number of
/// Parameters (vi64) followed by that many Parameters that apply to the fill fetch stream (see
/// Section 3.4), encoded as if they were Parameters for a separate message (see Section 9.19)."
/// したがって値は `Number of Parameters (vi64)` と、その個数のデルタエンコードされた
/// Parameters であり、外側の byte length は存在しない。
///
/// 個数が内側スコープの終端を定めるため、本関数は内側の個数ぶんだけを消費して
/// `(内側パラメータ群, 消費バイト数)` を返し、外側パラメータの次エントリを内側へ巻き込まない。
/// 内側のデルタの基準は 0 から取り直す (`decode_inner` が新規に `prev_type = 0` で読む)。
///
/// - `Number of Parameters` の varint が無い / 途中で切れている場合は `UnexpectedEof`
/// - 内側の個数がバッファ容量を超える場合はフレーミング違反として `MalformedMessage`、
///   内側の varint (delta key / Type / Length / 偶数型の値) が途中で切れている場合も
///   `UnexpectedEof` になる
/// - 内側の長さプレフィックス付き値の宣言長が残りバッファを超える場合は、Type を理解した
///   うえで Length/Value が直列化と一致しないため `MalformedKeyValue` になる
/// - 内側の重複型は `decode_inner` の一般規則 (§9.19 (Control Message Parameters)) が
///   `InvalidParameter` として検出する
/// - 内側に FILL_PARAMETERS 自身は現れない (Table 7)。`decode_value` が内側を読む前に
///   `InvalidParameter` として拒否するため、深い入れ子でも再帰しない
/// - Table 7 外のパラメータがある場合は §9.19.15 の MUST に従って `InvalidParameter` で拒否する
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
fn decode_fill_parameters(bytes: &[u8]) -> Result<(MessageParameters, usize), MessageError> {
    let (inner, consumed) = MessageParameters::decode_inner(bytes, false)?;
    inner
        .validate_scope(FILL_PARAMETERS_ALLOWED_PARAMS)
        .map_err(|_| MessageError::InvalidParameter)?;
    Ok((inner, consumed))
}

/// 値をバッファにエンコードする
fn encode_value(value: &MessageParameterValue, buf: &mut Vec<u8>) -> Result<(), MessageError> {
    match value {
        MessageParameterValue::Uint8(v) => {
            buf.push(*v);
        }
        MessageParameterValue::VarInt(v) => {
            varint::encode(*v, buf);
        }
        MessageParameterValue::Location { group, object } => {
            varint::encode(*group, buf);
            varint::encode(*object, buf);
        }
        MessageParameterValue::LengthPrefixed(bytes) => {
            // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長上限は 2^16-1 バイト
            if bytes.len() > 65535 {
                return Err(MessageError::FieldLengthExceeded(
                    "message parameter value length exceeds 65535",
                ));
            }
            varint::encode(bytes.len() as u64, buf);
            buf.extend_from_slice(bytes);
        }
        MessageParameterValue::LocationFilter(filter) => {
            // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter):
            // Length フィールドを持たず、Location Filter Type が後続フィールドを定める
            buf.extend_from_slice(&filter.encode_to_bytes());
        }
        MessageParameterValue::AuthorizationToken(token) => {
            // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長上限は 2^16-1 バイト
            let bytes = token.encode_to_bytes();
            if bytes.len() > 65535 {
                return Err(MessageError::FieldLengthExceeded(
                    "message parameter value length exceeds 65535",
                ));
            }
            varint::encode(bytes.len() as u64, buf);
            buf.extend_from_slice(&bytes);
        }
        MessageParameterValue::FillParameters(inner) => {
            // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
            // 値は `Number of Parameters (vi64)` とその個数の Parameters であり、
            // 外側の byte length は持たない。`MessageParameters::encode` の出力
            // (count + デルタエンコードされたパラメータ列) をそのまま値にする。
            // 内側のデルタの基準は 0 から取り直す (内側の encode が新規に prev_type = 0 で書く)。
            inner.encode(buf)?;
        }
        MessageParameterValue::TrackNamespacePrefix(ns) => {
            // draft-ietf-moq-transport-23 §9.19.20 (TRACK_NAMESPACE_PREFIX Parameter): Track Namespace 形式でエンコード
            ns.encode_to(buf);
        }
    }
    Ok(())
}

/// エンコーディング種別に従って値をデコードする
///
/// `allow_fill` が false のときは FILL_PARAMETERS の入れ子を拒否する。内側スコープの
/// デコード (`decode_fill_parameters` 経由の `decode_inner`) は常に false を渡すため、
/// 内側に FILL_PARAMETERS が現れると内側の値を読む前に `ProtocolViolation` になる。
fn decode_value(
    encoding: ValueEncoding,
    buf: &[u8],
    allow_fill: bool,
) -> Result<(MessageParameterValue, usize), MessageError> {
    match encoding {
        ValueEncoding::Uint8 => {
            if buf.is_empty() {
                return Err(MessageError::UnexpectedEof);
            }
            Ok((MessageParameterValue::Uint8(buf[0]), 1))
        }
        ValueEncoding::VarInt => {
            let (v, n) = varint::decode(buf)?;
            Ok((MessageParameterValue::VarInt(v), n))
        }
        ValueEncoding::Location => {
            let (group, n1) = varint::decode(buf)?;
            let (object, n2) = varint::decode(&buf[n1..])?;
            Ok((MessageParameterValue::Location { group, object }, n1 + n2))
        }
        ValueEncoding::LengthPrefixed => {
            let (len, n) = varint::decode(buf)?;
            // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長上限は 2^16-1 バイト
            if len > 65535 {
                return Err(MessageError::FieldLengthExceeded(
                    "message parameter value length exceeds 65535",
                ));
            }
            // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): Type を理解した
            // うえで Length/Value が直列化と一致しない場合は MALFORMED_KEY_VALUE。
            // `varint::checked_len` は他の用途と共有しているため、ここで文脈に応じた
            // variant へ写す。
            let len_usize = varint::checked_len(len, buf[n..].len()).map_err(|_| {
                MessageError::MalformedKeyValue(
                    "message parameter value length exceeds remaining buffer",
                )
            })?;
            let bytes = buf[n..n + len_usize].to_vec();
            Ok((MessageParameterValue::LengthPrefixed(bytes), n + len_usize))
        }
        ValueEncoding::LocationFilter => {
            // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter):
            // Location Filter Type が必須フィールド数を定めるため、消費バイト数は
            // Type から一意に決まる。
            let (filter, n) = LocationFilter::decode_partial(buf)?;
            Ok((MessageParameterValue::LocationFilter(filter), n))
        }
        ValueEncoding::TrackNamespacePrefix => {
            // draft-ietf-moq-transport-23 §9.19.20 (TRACK_NAMESPACE_PREFIX Parameter): Track Namespace 形式でデコード
            let mut pos = 0;
            let ns = TrackNamespace::decode_from(buf, &mut pos)?;
            Ok((MessageParameterValue::TrackNamespacePrefix(ns), pos))
        }
        ValueEncoding::FillParameters => {
            // draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter):
            // 内側に FILL_PARAMETERS 自身は現れない (Table 7 外)。再帰を許すと 1 メッセージで
            // 任意深さの再帰になりスタックを消費するため、内側を読む前に拒否する。
            if !allow_fill {
                return Err(MessageError::InvalidParameter);
            }
            let (inner, n) = decode_fill_parameters(buf)?;
            Ok((MessageParameterValue::FillParameters(inner), n))
        }
    }
}

/// AUTHORIZATION_TOKEN の (Token Type, Token Value) 一意性を検証する
///
/// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
/// "An Authorization Token MAY be repeated within a message as long as the
/// combination of Token Type and Token Value are unique after resolving any aliases."
///
/// USE_ALIAS の alias 解決はセッション状態に依存するため、コーデック層では検証不可能。
/// REGISTER / USE_VALUE の (Token Type, Token Value) のみを対象とする。
///
/// 線形走査ではトークン数の 2 乗の比較になるため、no_std 対応の
/// `hashbrown::HashSet` で重複を判定する。
pub(crate) fn validate_auth_token_uniqueness<'a>(
    tokens: impl Iterator<Item = &'a AuthorizationToken>,
) -> Result<(), MessageError> {
    let mut seen: HashSet<(u64, &[u8])> = HashSet::new();
    for token in tokens {
        if let Some((token_type, token_value)) = token.token_type_value()
            && !seen.insert((token_type, token_value))
        {
            return Err(MessageError::MalformedAuthToken(
                "duplicate (Token Type, Token Value) in AUTHORIZATION_TOKEN parameters",
            ));
        }
    }
    Ok(())
}

// ─── RangeFilterSet (Range Filter の集合) ────────────────────────────────────────

/// デコード済みの Range Filter インスタンス 1 つ (draft-ietf-moq-transport-23 §3.3.2 (Range Filters))
///
/// ワイヤ上のデルタエンコーディングを解決した絶対値の範囲列を持つ。
///
/// §3.3.2: "Filter parameters with the same SetID are AND'd; distinct SetIDs are OR'd."
/// つまり評価側は `set_id` でグループ化して AND し、グループ間を OR する。
/// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeFilterSet {
    /// SetID (8 ビット)
    pub set_id: u8,
    /// Property Type。OBJECT_PROPERTY_FILTER (0x28) / TRACK_PROPERTY_FILTER (0x29) のみ `Some`
    pub property_type: Option<u64>,
    /// inclusive な範囲の並び。End が `None` の要素は上限なし
    /// (§8.6 (Range Filter Structure): "End is optional in the last pair; if omitted it indicates the
    /// last Range is open-ended.")
    pub ranges: Vec<(u64, Option<u64>)>,
}

// ─── 購読 / FETCH の定石パラメータ ──────────────────────────────

/// 映像トラックの SUBSCRIBE に載せるメッセージパラメータを組み立てる
///
/// draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter) の Absolute Start で
/// 直前まで受信した Object の次から購読し、§9.19.19 (NEW GROUP REQUEST Parameter) で
/// Group の開始を要求できることを publisher に示す。`last` が `None` のときは
/// Location Filter を載せず、購読後の live だけを受ける。
pub fn video_subscribe_parameters(last: Option<Location>) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    if let Some(last) = last {
        parameters.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart {
                start: last,
            }),
        });
    }
    parameters.push(MessageParameter {
        param_type: PARAM_NEW_GROUP_REQUEST,
        value: MessageParameterValue::VarInt(0),
    });
    parameters
}

/// 音声トラックの SUBSCRIBE に載せるメッセージパラメータを組み立てる
///
/// 起動時の購読は「購読後の live のみ」でありパラメータを載せない。移行後の再購読でだけ
/// [`video_subscribe_parameters`] と同じ Absolute Start を載せ、移行中に publish された音声を
/// 取得し直す (draft-ietf-moq-transport-23 §3.3.1 / §9.19.9 Table 6)。
/// NEW GROUP REQUEST は映像の Group 開始を要求するパラメータであり、音声には載せない。
pub fn audio_subscribe_parameters(last: Option<Location>) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    if let Some(last) = last {
        parameters.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart {
                start: last,
            }),
        });
    }
    parameters
}

/// SUBSCRIBE のメッセージパラメータへ RENDEZVOUS_TIMEOUT を追加する
///
/// draft-ietf-moq-transport-23 §9.19.6 (RENDEZVOUS TIMEOUT Parameter): relay が publisher の
/// 居ない Track への購読を保持する時間 (ミリ秒) を指定する。パラメータが無い場合の既定は 0
/// であり、relay は publisher が居なければ即座に DOES_NOT_EXIST を返すため、publisher の
/// 起動が購読より遅れると購読を失う。
///
/// このパラメータは単一 Track の SUBSCRIBE にだけ意味を持つため、SUBSCRIBE_TRACKS には
/// 載せない (§3.6.2 (Parameters on SUBSCRIBE_TRACKS))。
pub fn with_rendezvous_timeout(
    mut parameters: MessageParameters,
    rendezvous_timeout_ms: u64,
) -> MessageParameters {
    parameters.push(MessageParameter {
        param_type: PARAM_RENDEZVOUS_TIMEOUT,
        value: MessageParameterValue::VarInt(rendezvous_timeout_ms),
    });
    parameters
}

/// 購読した映像 track の直近 Group を FETCH で要求する range を決める
///
/// `largest` は SUBSCRIBE_OK が運んだ Largest Object (draft-ietf-moq-transport-23
/// §3.1.4 (Largest Object) / §9.19.17 (LARGEST_OBJECT Parameter)) である。購読より前に
/// publish された Object の存在はこれでしか分からないため、無い場合は FETCH しない。
/// 開始 Location は Largest Object の Group を含む `groups` 個の Group の先頭
/// (Largest Object の Group が G なら G - (groups - 1))、終端は Largest Object とする。
/// 両端を含む range であり (§3.3.1 (Location Filters): "an inclusive range of Locations")、
/// Group 数が足りない場合は Group 0 で飽和させる。`groups` が 0 でも underflow しない。
pub fn plan_fetch_range(largest: Option<Location>, groups: u64) -> Option<(Location, Location)> {
    let largest = largest?;
    let start = Location {
        group_id: largest.group_id.saturating_sub(groups.saturating_sub(1)),
        object_id: 0,
    };
    Some((start, largest))
}

/// メディア FETCH のメッセージパラメータを組み立てる
///
/// 要求 range は LOCATION_FILTER (draft-ietf-moq-transport-23 §9.19.9) の Type 0x04
/// (Absolute Range) で指定する。Start は絶対 Location、End は StartGroup からの差分
/// (EndGroupDelta) と EndObject で表す (同節 Table 6)。
/// `start.group_id <= end.group_id` は [`plan_fetch_range`] が保証するため差分は
/// underflow しない。INCLUDE_PROPERTIES (§9.19.22) は載せない。同節が指定するのは OK
/// メッセージに載る Track Properties であり、応答 Object の Object Properties は常に
/// 運ばれるためである。
pub fn fetch_range_parameters(start: Location, end: Location) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRangeWithEnd {
            start,
            end_group_delta: end.group_id.saturating_sub(start.group_id),
            end_object: end.object_id,
        }),
    });
    parameters
}

/// カタログ購読のメッセージパラメータを組み立てる
///
/// draft-ietf-moq-transport-23 §3.5 (Joining an Ongoing Track) の購読パターンに従い、
/// 購読の Location Filter を Next Object (§9.19.9 Table 6 の Type 0x05) にしつつ、
/// FILL_PARAMETERS (§9.19.15) で現在 Group の先頭から埋める fill を要求する
/// (内側の Location Filter は Relative Start の StartGroup=1)。
/// 内側を省略すると購読の Next Object を継承してしまい、購読より前に publish された
/// 独立カタログが fill range に入らない。
///
/// `subscriber_priority` はカタログトラックの Subscriber Priority である
/// (draft-ietf-moq-transport-23 §9.19.1 (SUBSCRIBER PRIORITY Parameter))。
pub fn catalog_subscribe_parameters(subscriber_priority: u8) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(subscriber_priority),
    });
    parameters.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
    });
    let mut fill_params = MessageParameters::new();
    fill_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 1,
        }),
    });
    parameters.push(MessageParameter {
        param_type: PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(fill_params),
    });
    parameters
}

#[cfg(test)]
mod subscribe_parameter_tests {
    use super::*;

    /// Location を組み立てる
    fn loc(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    /// 映像の購読パラメータに位置フィルタと NEW GROUP REQUEST が載ること
    #[test]
    fn video_subscribe_parameters_include_the_filter_and_new_group_request() {
        let parameters = video_subscribe_parameters(Some(loc(3, 4)));
        assert_eq!(parameters.len(), 2);
        assert_eq!(parameters.new_group_request(), Some(0));
        assert_eq!(
            parameters
                .location_filter_typed()
                .expect("位置フィルタをデコードできること"),
            Some(LocationFilter::AbsoluteStart { start: loc(3, 4) })
        );
    }

    /// 音声の購読パラメータは位置フィルタだけを載せること
    #[test]
    fn audio_subscribe_parameters_omit_the_new_group_request() {
        let parameters = audio_subscribe_parameters(Some(loc(3, 4)));
        assert_eq!(parameters.len(), 1);
        assert_eq!(parameters.new_group_request(), None);
        assert_eq!(
            parameters
                .location_filter_typed()
                .expect("位置フィルタをデコードできること"),
            Some(LocationFilter::AbsoluteStart { start: loc(3, 4) })
        );
    }

    /// 直前の Location が無ければ位置フィルタを載せないこと
    #[test]
    fn subscribe_parameters_without_a_last_location_have_no_filter() {
        assert_eq!(
            video_subscribe_parameters(None)
                .location_filter_typed()
                .expect("位置フィルタをデコードできること"),
            None,
            "映像の購読は NEW GROUP REQUEST だけを載せること"
        );
        assert_eq!(
            audio_subscribe_parameters(None)
                .location_filter_typed()
                .expect("位置フィルタをデコードできること"),
            None,
            "音声の購読はパラメータを載せないこと"
        );
    }

    /// RENDEZVOUS_TIMEOUT を追加できること
    #[test]
    fn with_rendezvous_timeout_appends_the_parameter() {
        let parameters = with_rendezvous_timeout(MessageParameters::new(), 10_000);
        assert_eq!(parameters.rendezvous_timeout(), Some(10_000));
    }

    /// Largest Object から直近の Group を含む range を決めること
    #[test]
    fn plan_fetch_range_starts_at_the_earlier_group() {
        assert_eq!(
            plan_fetch_range(Some(loc(10, 2)), 3),
            Some((loc(8, 0), loc(10, 2)))
        );
        // Group 数が足りない場合は Group 0 で飽和させる
        assert_eq!(
            plan_fetch_range(Some(loc(1, 5)), 4),
            Some((loc(0, 0), loc(1, 5)))
        );
        // 1 以下なら Largest Object の Group だけを要求する
        assert_eq!(
            plan_fetch_range(Some(loc(10, 2)), 0),
            Some((loc(10, 0), loc(10, 2)))
        );
        // Largest Object が無ければ FETCH しない
        assert_eq!(plan_fetch_range(None, 3), None);
    }

    /// FETCH の位置フィルタが Absolute Range になること
    #[test]
    fn fetch_range_parameters_use_an_absolute_range() {
        let parameters = fetch_range_parameters(loc(3, 0), loc(5, 2));
        assert_eq!(
            parameters
                .location_filter_typed()
                .expect("位置フィルタをデコードできること"),
            Some(LocationFilter::AbsoluteRangeWithEnd {
                start: loc(3, 0),
                end_group_delta: 2,
                end_object: 2,
            })
        );
    }

    /// カタログの購読パラメータが Next Object と fill を含むこと
    #[test]
    fn catalog_subscribe_parameters_include_fill_parameters() {
        let parameters = catalog_subscribe_parameters(64);
        assert_eq!(parameters.subscriber_priority(), Some(64));
        assert_eq!(
            parameters
                .location_filter_typed()
                .expect("位置フィルタをデコードできること"),
            Some(LocationFilter::NextObject)
        );
        let fill = parameters
            .fill_parameters()
            .expect("FILL_PARAMETERS が載ること");
        assert_eq!(
            fill.location_filter_typed()
                .expect("fill の位置フィルタをデコードできること"),
            Some(LocationFilter::RelativeGroup { start_group: 1 })
        );
    }
}
