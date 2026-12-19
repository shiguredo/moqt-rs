//! FILL_PARAMETERS と fill fetch stream (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))
//!
//! FILL_PARAMETERS パラメータ (Type 0x23) が載った SUBSCRIBE / REQUEST_UPDATE を処理した
//! publisher、および FILL_PARAMETERS 付きの PUBLISH を送る publisher は、unpaused
//! (PAUSED=0) のときに fill fetch stream を開く (§3.4.1 (Opening and Closing Fill Fetch
//! Streams))。開設するのは常に publisher 側であり、PUBLISH を受けて PUBLISH_OK を返す
//! subscriber は開設しない。将来 draft 側で変更される可能性がある。

use super::super::core::Session;
use super::super::track_history::FillContext;
use super::super::types::{
    DEFAULT_PUBLISHER_GROUP_ORDER_ASCENDING, PendingFillOpen, SessionError, SessionEvent,
    Subscription, SubscriptionRangeFilters, SubscriptionState, TrackRole,
};
use super::validation::apply_range_filter_update;
use crate::error::SESSION_PROTOCOL_VIOLATION;
use crate::message::common::Location;
use crate::message_parameter::{
    FILL_PARAMETERS_ALLOWED_PARAMS, LocationFilterContext, LocationFilterUpdate, MessageParameters,
};
use alloc::vec::Vec;

/// 送信前の FILL_PARAMETERS 事前検証 (Table 7 スコープ + 内側 LOCATION_FILTER)
/// (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))
///
/// 外側 scope と同様、request_id 発行・状態更新より前に検証し、不正 inner の
/// 送出と孤児状態 (登録済みだが I/O 層 encode で失敗する) を防ぐ。
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub(crate) fn validate_outgoing_fill_parameters(
    parameters: &MessageParameters,
) -> Result<(), SessionError> {
    let Some(fill) = parameters.fill_parameters() else {
        return Ok(());
    };
    fill.validate_scope(FILL_PARAMETERS_ALLOWED_PARAMS)
        .map_err(|_| {
            SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "FILL_PARAMETERS parameter not allowed in this context",
            )
        })?;
    if fill.location_filter_update().is_err() {
        return Err(SessionError::new(
            SESSION_PROTOCOL_VIOLATION,
            "invalid fill filter encoding",
        ));
    }
    Ok(())
}

/// fill fetch stream の実効フィルタ、GROUP_ORDER、fill range を計算する
///
/// draft-ietf-moq-transport-23 §3.4 (Fill Semantics) / §9.19.15 (FILL PARAMETERS Parameter):
/// - Range Filters は購読のスナップショットを複製し、FILL 内側の型だけを置換・削除する
/// - GROUP_ORDER は FILL 内側、購読、購読の既定 publisher group order、Ascending の順
/// - LOCATION_FILTER は FILL 内側が明示なら最終 LARGEST_OBJECT で Fetch の規則で解決し、
///   省略なら購読の解決済み `filter_start` / `filter_end` を使う
/// - fill range は開始位置が Largest Object を超える場合や空の場合に開設しない
///
/// `largest` は当該メッセージを確定する最終 `LARGEST_OBJECT` である。
pub(super) fn compute_fill_context(
    subscription: &Subscription,
    fill: &MessageParameters,
    largest: Option<Location>,
) -> Option<FillContext> {
    let range_filters = subscription.range_filters.clone();
    compute_fill_context_with_range_filters(subscription, fill, largest, &range_filters)
}

/// 実効 Range Filters の基準値を指定して fill 文脈を計算する
///
/// subscriber が送信した fill 付き REQUEST_UPDATE では、送信時点のスナップショットを
/// 基準にする。OK 時点の購読値を使うと、OK 待ちの間に送った後続の REQUEST_UPDATE の
/// Range Filters が先の fill 文脈に影響してしまう。
pub(super) fn compute_fill_context_with_range_filters(
    subscription: &Subscription,
    fill: &MessageParameters,
    largest: Option<Location>,
    base_range_filters: &SubscriptionRangeFilters,
) -> Option<FillContext> {
    let largest = largest?;
    let mut range_filters = base_range_filters.clone();
    apply_range_filter_update(&mut range_filters, fill);
    let explicit_group_order = fill.group_order().or(subscription.group_order);
    let default_group_order = subscription.default_publisher_group_order;
    // INCLUDE_PROPERTIES=0 で Track Properties を空化した購読では、publisher の Track
    // Properties にある既定 GROUP_ORDER を subscriber が受け取れない。明示値も既定値も
    // なければ sender と receiver で同じ GROUP_ORDER を決められないため、暗黙 gap 判定を
    // 無効にして誤った不存在記録を避ける。
    let implicit_gap_allowed = explicit_group_order.is_some()
        || default_group_order.is_some()
        || subscription.include_properties != Some(0);
    let group_order = explicit_group_order
        .or(default_group_order)
        .unwrap_or(DEFAULT_PUBLISHER_GROUP_ORDER_ASCENDING);
    let (start, end) = match fill.location_filter_update() {
        Ok(LocationFilterUpdate::Unchanged) => {
            // 購読の Location Filter が未解決のまま fill を開かない (SUBSCRIBE_OK 到着前)。
            if subscription.filter.is_some() && subscription.filter_start.is_none() {
                return None;
            }
            match subscription.filter_start {
                Some(start) => (start, subscription.filter_end.unwrap_or(largest)),
                None => (
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    largest,
                ),
            }
        }
        Ok(LocationFilterUpdate::Removed) => (
            Location {
                group_id: 0,
                object_id: 0,
            },
            largest,
        ),
        Ok(LocationFilterUpdate::Set(filter)) => {
            let start = filter.effective_start_location(Some(&largest))?;
            let end = filter
                .effective_end_location(Some(&largest), LocationFilterContext::Fetch)
                .unwrap_or(largest);
            (start, end)
        }
        Err(_) => return None,
    };
    if start > largest {
        return None;
    }
    let end = if end > largest { largest } else { end };
    if start > end {
        return None;
    }
    Some(FillContext {
        range_filters,
        group_order,
        start,
        end,
        implicit_gap_allowed,
    })
}

impl Session {
    /// FILL_PARAMETERS 付きメッセージ処理時の fill fetch stream 開設判定と通知
    ///
    /// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams) /
    /// draft-ietf-moq-transport-23 §3.1.1 (Pausing Subscriptions):
    /// unpaused (PAUSED=0) で FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE を処理した
    /// publisher、および FILL_PARAMETERS 付き PUBLISH を送る publisher は、
    /// fill range が空でなく Largest Object より後に始まらない場合に
    /// `SessionEvent::OpenFillFetchStream` を発火する。paused (PAUSED=1) での運搬や
    /// FILL なし REQUEST_UPDATE では発火しない。
    ///
    /// 開設するのは自側が publisher 役の subscription に限る。PUBLISH を受けて
    /// PUBLISH_OK を返す subscriber は fill を配送される側であり、fill fetch stream を
    /// 開いてはならない (§3.4 が開設主体を publisher と定める)。
    ///
    /// `fill_request_id` は fill fetch stream の FETCH_HEADER に載せる起因メッセージの
    /// Request ID である (SUBSCRIBE / PUBLISH 起因なら subscription の Request ID、
    /// REQUEST_UPDATE 起因なら REQUEST_UPDATE 自身の Request ID で、§6.4.2.1 により
    /// 両者は一致しない)。`subscription_request_id` は fill 対象 subscription の
    /// Request ID で、開設判定にだけ使う。
    /// `fill` は当該メッセージの FILL_PARAMETERS 内側パラメータ群
    /// (`MessageParameters::fill_parameters`) で、FILL_PARAMETERS を持たない場合は `None`。
    /// `largest_view` は当該メッセージを確定する最終 `LARGEST_OBJECT` である。
    /// SUBSCRIBE / REQUEST_UPDATE は SUBSCRIBE_OK / REQUEST_UPDATE_OK を送る時点で、
    /// PUBLISH は PUBLISH を送る時点で確定した値を渡す。`None` は Largest Object なしを
    /// 意味し、`largest_location` などへフォールバックしない。
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    pub(super) fn maybe_open_fill_stream(
        &mut self,
        fill_request_id: u64,
        subscription_request_id: u64,
        fill: Option<&MessageParameters>,
        largest_view: Option<Location>,
        paused: bool,
    ) {
        // draft-ietf-moq-transport-23 §3.1.1 (Pausing Subscriptions): paused な
        // subscription では publisher が Object を送らないため、fill fetch stream も
        // 開かない (ライブ配送と同じ PAUSED の意味で判定する)
        if paused {
            return;
        }
        let Some(fill) = fill else {
            return;
        };
        let Some(subscription) = self.subscriptions.get(&subscription_request_id) else {
            return;
        };
        // 自側が publisher の subscription に対してのみ fill stream を開く
        if subscription.my_role != TrackRole::Publisher {
            return;
        }
        if subscription.state == SubscriptionState::Terminated {
            return;
        }
        // fill range の終端となる Largest Object。呼び出し側が確定した最終値だけを使い、
        // 自側の別の観測値へフォールバックしない。
        let largest = largest_view;
        let Some(context) = compute_fill_context(subscription, fill, largest) else {
            return;
        };
        // `send_fill_fetch_header` が Location と実効 Range Filters の検証に使う fill range を
        // subscription ごとに保持する (stream を開くたびに 1 件消費する)
        let has_range_filters = !context.range_filters.is_empty();
        self.pending_fill_ranges
            .entry(subscription_request_id)
            .or_default()
            .push_back(PendingFillOpen {
                start: context.start,
                end: context.end,
                range_filters: context.range_filters,
            });
        self.events.push_back(SessionEvent::OpenFillFetchStream {
            request_id: fill_request_id,
            subscription_request_id,
            start: context.start,
            end: context.end,
            group_order: context.group_order,
            has_range_filters,
        });
    }

    /// fill fetch stream の Request ID から subscription の Request ID を解決する
    ///
    /// draft-ietf-moq-transport-23 §3.4 (Fill Semantics): fill fetch stream の
    /// FETCH_HEADER は起因メッセージの Request ID を載せる。初回 fill は
    /// SUBSCRIBE / PUBLISH の Request ID (= subscription の Request ID そのもの) で、
    /// REQUEST_UPDATE 起因の fill は REQUEST_UPDATE 自身の Request ID である。
    ///
    /// REQUEST_UPDATE の Request ID の対応を先に引き、無ければ subscription の
    /// Request ID として解決する。この順序により、REQUEST_UPDATE の Request ID が
    /// 別 subscription の Request ID と偶然一致しても、起因メッセージの
    /// subscription へ帰属させる。
    /// 対応先の subscription が既に破棄されている場合は `None` を返す。
    ///
    /// `None` は「対応する要求がまだ登録されていない」ことを意味しうる。
    /// PUBLISH の処理前に初回 fill が届く場合があるため、呼び出し側
    /// (`Session::recv_fetch_header`) はこの結果だけでセッションを閉じない。
    pub(crate) fn resolve_fill_subscription(&self, request_id: u64) -> Option<u64> {
        if let Some(&subscription_request_id) = self.fill_request_subscriptions.get(&request_id)
            && self.subscriptions.contains_key(&subscription_request_id)
        {
            return Some(subscription_request_id);
        }
        if self.subscriptions.contains_key(&request_id) {
            return Some(request_id);
        }
        None
    }

    /// REQUEST_UPDATE 起因の fill fetch stream の Request ID を subscription に対応付ける
    ///
    /// FILL_PARAMETERS を持つ REQUEST_UPDATE だけが fill fetch stream を開きうるため、
    /// 呼び出し側はその場合のみ登録すること。初回 fill は subscription の Request ID
    /// そのものなので登録しない。
    pub(super) fn register_fill_request_subscription(
        &mut self,
        fill_request_id: u64,
        subscription_request_id: u64,
    ) {
        self.fill_request_subscriptions
            .insert(fill_request_id, subscription_request_id);
    }

    /// subscription に紐づく fill fetch stream の Request ID の対応を破棄する
    ///
    /// subscription の破棄時に呼ぶ。残すと破棄済み subscription への対応が
    /// セッション生存中に蓄積する。
    pub(super) fn remove_fill_request_subscriptions(&mut self, subscription_request_id: u64) {
        let mut removed = Vec::new();
        self.fill_request_subscriptions
            .retain(|&fill_request_id, subscription| {
                if *subscription == subscription_request_id {
                    removed.push(fill_request_id);
                    false
                } else {
                    true
                }
            });
        for fill_request_id in removed {
            self.forget_fill_context(fill_request_id);
            self.pending_fetch_tails.remove(&fill_request_id);
        }
        self.forget_fill_context(subscription_request_id);
        self.pending_fetch_tails.remove(&subscription_request_id);
    }
    /// SUBSCRIBE_OK / REQUEST_UPDATE_OK の送信後に、保留した fill fetch stream を開く
    pub(crate) fn flush_pending_fill_open(&mut self) {
        let Some(pending) = self.pending_fill_open.take() else {
            return;
        };
        let Some(fill) = self
            .pending_fill_parameters
            .remove(&pending.fill_request_id)
        else {
            return;
        };
        let paused = self
            .subscriptions
            .get(&pending.subscription_request_id)
            .is_some_and(|subscription| subscription.paused);
        self.maybe_open_fill_stream(
            pending.fill_request_id,
            pending.subscription_request_id,
            Some(&fill),
            pending.largest,
            paused,
        );
    }
}
