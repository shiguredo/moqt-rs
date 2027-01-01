//! SUBSCRIBE / PUBLISH / REQUEST_UPDATE / PUBLISH_DONE / STOP_SENDING 関連
//!
//! draft-ietf-moq-transport-23 §3.1 (Subscriptions), §3.1.2 (Subscription State Management),
//! §9.6 (SUBSCRIBE)-§9.9 (PUBLISH_DONE) に対応する。
//! `impl Session` の送受信メソッドをサブモジュールに分割。将来 draft 側で変更される可能性がある。

pub(super) mod delivery;
pub(super) mod dispatch;
pub(super) mod fill;
pub(super) mod recv;
pub(super) mod send;
pub(super) mod validation;

use super::core::{Session, remove_alias_holder};
use super::types::{
    RequestKind, SessionEvent, Subscription, SubscriptionState, TerminationReason, TrackRole,
};
use crate::error::STREAM_CANCELLED;
use crate::message::common::{Location, TrackNamespace};
use crate::message_parameter::{LocationFilterContext, LocationFilterUpdate};
use alloc::vec::Vec;

use self::validation::resolve_location_filter;

/// subscription の Location Filter を更新する
///
/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter):
/// `Unchanged` は既存の解決値を変更せず、`Removed` (Type 0x00) は削除し、`Set` は
/// `largest` (省略時は Largest Object なし) で相対フィルタを解決して保存する。
pub(super) fn apply_subscription_location_filter_update(
    subscription: &mut Subscription,
    filter_update: LocationFilterUpdate,
    largest: Option<&Location>,
) {
    match filter_update {
        LocationFilterUpdate::Unchanged => {}
        LocationFilterUpdate::Removed => {
            subscription.filter = None;
            subscription.filter_start = None;
            subscription.filter_end = None;
        }
        LocationFilterUpdate::Set(filter) => {
            subscription.filter = Some(filter);
            resolve_subscription_location_filter(subscription, largest);
        }
    }
}

/// 保持中の Location Filter を `largest` で解決し直す
///
/// 相対フィルタは `largest` が確定した時点で 1 度だけ解決し、結果を状態として固定する
/// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters))。
pub(super) fn resolve_subscription_location_filter(
    subscription: &mut Subscription,
    largest: Option<&Location>,
) {
    let (start, end) = resolve_location_filter(
        subscription.filter.as_ref(),
        largest,
        LocationFilterContext::Subscription,
    );
    subscription.filter_start = start;
    subscription.filter_end = end;
}

impl Session {
    // ─── クエリ API ─────────────────────────────────────────

    /// 指定 Request ID の Subscription を参照する
    pub fn subscription(&self, request_id: u64) -> Option<&Subscription> {
        self.subscriptions.get(&request_id)
    }

    /// すべての Subscription をイテレートする
    pub fn subscriptions(&self) -> impl Iterator<Item = &Subscription> {
        self.subscriptions.values()
    }

    /// 購読系索引 (`subscriptions` / `subscriptions_by_track`) への追加を 1 箇所に集約する
    ///
    /// subscription 本体と、Track (namespace, name, role) 単位の索引を同時に登録する。
    /// 削除は [`Session::remove_subscription_track_index`] が `subscriptions_by_track` を担い、
    /// subscription 本体は `forget_subscription` が除去する。alias 索引は別フェーズで登録する
    /// (`my_publisher_aliases` は `insert_alias_holder`、`peer_publisher_aliases` は
    /// `register_peer_alias` (受信 PUBLISH / SUBSCRIBE_OK 確定時))。
    pub(crate) fn register_subscription(&mut self, request_id: u64, subscription: Subscription) {
        let key = (
            subscription.track_namespace.clone(),
            subscription.track_name.clone(),
            subscription.my_role,
        );
        // peer publisher から受信する Subscription 役だけが Track 履歴を参照する。
        // publisher 役は自側が送る側であり、受信 Object の履歴を持たない。
        if subscription.my_role == TrackRole::Subscriber {
            self.acquire_peer_track_history(
                request_id,
                &subscription.track_namespace,
                &subscription.track_name,
            );
        }
        self.subscriptions.insert(request_id, subscription);
        self.aliases
            .subscriptions_by_track
            .entry(key)
            .or_default()
            .push(request_id);
    }

    /// `subscriptions_by_track` から 1 つの request_id を除去する (空になったら key ごと削除)
    ///
    /// 購読系索引の削除を 1 箇所に集約する。`forget_subscription` と
    /// `supersede_pending_subscriber` がこのヘルパを通す。`Terminated` になっただけの
    /// subscription は索引に残るため、同じ Track への終端処理は索引から列挙できる。
    /// subscription 本体の除去は `forget_subscription` のみが行う。
    pub(crate) fn remove_subscription_track_index(
        &mut self,
        request_id: u64,
        key: &(TrackNamespace, Vec<u8>, TrackRole),
    ) {
        if let Some(ids) = self.aliases.subscriptions_by_track.get_mut(key) {
            ids.retain(|&id| id != request_id);
            if ids.is_empty() {
                self.aliases.subscriptions_by_track.remove(key);
            }
        }
    }

    /// 指定 Request ID の subscription が cleanup 可能か返す
    ///
    /// 保留中の PUBLISH_DONE (`Subscription::pending_publish_done`) がある間は、まだ送る
    /// べき PUBLISH_DONE が残っているため `false` を返す。保留が解消すると
    /// [`Subscription::cleanup_ready`] の結果を返す。
    ///
    /// draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions) は REQUEST_UPDATE が
    /// 失敗した場合に publisher が PUBLISH_DONE を送ることを MUST とし、§9.9 (PUBLISH_DONE)
    /// は "A sender MUST NOT destroy subscription state until it sends PUBLISH_DONE" と定める。
    /// `true` を返した時点で [`Session::forget_subscription`] を呼んでよい。
    pub fn subscription_cleanup_ready(&self, request_id: u64) -> Option<bool> {
        self.subscriptions.get(&request_id).map(|subscription| {
            subscription.cleanup_ready() && subscription.pending_publish_done.is_none()
        })
    }

    /// Terminated 状態の subscription をセッションから除去する
    ///
    /// draft §3.1.2 (Subscription State Management): PUBLISH_DONE 後の delivery timeout や open stream drain が残る間は
    /// subscription を保持し、`cleanup_ready()` になった時点で関連索引と合わせて解放する。
    /// cleanup 不可の state の場合は `None` を返し、削除は行わない。
    ///
    /// 受信 subgroup stream のうち Object の帰属先が別の subscription のものは削除せず、
    /// 帰属先へ付け替える (共有 Track Alias では stream 所有者と Object の帰属先が
    /// 異なりうる。詳細は `remove_incoming_data_streams_for_request` の doc を参照)。
    ///
    /// 実際に除去する open な受信 data stream には `SessionEvent::StopSendingDataStream`
    /// (`error_code` は CANCELLED (0x1)) を stream_id の昇順で発行する
    /// (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) の SHOULD)。対象は移管先の無い
    /// subgroup stream と fill fetch stream であり、移管する subgroup stream / 通常の FETCH
    /// 応答 stream / `Discarded` と終端済みの stream は対象外である。除去した fill fetch
    /// stream の id は破棄対象の保持集合へ移すため、STOP_SENDING の後に届く FIN /
    /// RESET_STREAM は no-op で吸収される。
    /// 最後の帰属先が既に回収・キャンセル済みの場合は、同じ Track Alias の生きた他候補の
    /// 先頭へ移管する。移管対象は移管先の `incoming_subgroup_count` /
    /// `open_incoming_subgroup_count` に加算され、移管先の終端処理まで会計が維持される。
    ///
    /// # 呼ぶ順序
    ///
    /// 保留中の PUBLISH_DONE (`Subscription::pending_publish_done`) がある間は本関数を呼ばないこと。
    /// 本関数は `subscriptions` から entry を除去して `pending_publish_done` を破棄するため、
    /// 呼ぶと全 outgoing stream を閉じても `Session::maybe_flush_pending_publish_done` は
    /// (entry が無いため) PUBLISH_DONE を送信しない。
    /// draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions) は REQUEST_UPDATE が失敗した場合に
    /// publisher が PUBLISH_DONE を送ることを MUST とし、§9.9 (PUBLISH_DONE) は
    /// "A sender MUST NOT destroy subscription state until it sends PUBLISH_DONE" と定める。
    /// 同節の "A sender MUST NOT send PUBLISH_DONE until it has closed all streams it will ever open,
    /// and has no further datagrams to send" により、stream と datagram が残る間は送れないため、
    /// 破棄すると §9.5.1 の MUST を果たせなくなる。
    ///
    /// したがって呼ぶ順序は次のとおり。
    ///
    /// 1. 全 outgoing stream を終端通知で閉じる (`Session::send_data_stream_closed` など)
    /// 2. 保留中の PUBLISH_DONE が flush される
    ///    (`Session::maybe_flush_pending_publish_done` が送信する) のを待つ
    /// 3. 本関数を呼ぶ
    ///
    /// 保留の有無は `Session::subscription` が返す `Subscription::pending_publish_done` で確認できる。
    /// なお `cleanup_ready` は保留の有無を見ないため、cleanup 可能でも保留中なら本関数を呼ばないこと。
    ///
    /// また本関数は受信側の追跡状態 (`ObjectFieldTracker`) と Track 履歴の参照を除去し、
    /// 受信 stream の帰属も除去する (共有 Track Alias で帰属先の生きた subscription が他にある場合は
    /// その subscription へ移管する)。Track 履歴は同じ Track の他の request が参照している
    /// 間は保持する。
    pub fn forget_subscription(&mut self, request_id: u64) -> Option<Subscription> {
        let entry = self.subscriptions.get(&request_id)?;
        if !entry.cleanup_ready() {
            return None;
        }
        let mut subscription = self.subscriptions.remove(&request_id)?;
        // REQUEST_UPDATE 失敗応答で保留された PUBLISH_DONE (UPDATE_FAILED) は、
        // stream を閉じないまま破棄する場合は push されずに破棄される
        // (draft-ietf-moq-transport-23 §9.9 の MUST NOT により stream が閉じるまで送れず、
        // §9.5.1 の MUST が果たせない場合の帰結。remove でセッションからは除去済みだが、
        // 返り値の subscription が「破棄済み」であることを明示する)
        subscription.pending_publish_done = None;
        self.clear_control_message_deadline(request_id);
        self.clear_request_stream_goaway_deadline(request_id);
        self.request_streams.remove(&request_id);
        // 未消費の fill range は subscription の破棄時に捨てる
        self.pending_fill_ranges.remove(&request_id);
        self.local_msf_compression.remove(&request_id);
        self.peer_fin_received.remove(&request_id);
        self.local_fin_sent.remove(&request_id);
        let track_key = (
            subscription.track_namespace.clone(),
            subscription.track_name.clone(),
            subscription.my_role,
        );
        // 既に別 entry (新 PUBLISH 等) が track_key を
        // 占有している可能性があるため、自分の request_id を含む場合のみ除去する。
        self.remove_subscription_track_index(request_id, &track_key);
        if let Some(alias) = subscription.track_alias {
            // draft §3.1 (Subscriptions): alias は同一 Track の複数 subscription で共有されうる。
            // 自分の request_id だけを索引から外し、共有相手が残っている場合は
            // subgroup tracker の alias 単位クリーンアップを行わない (残った subscription の
            // data plane 追跡を壊すため)。
            match subscription.my_role {
                TrackRole::Publisher => {
                    if remove_alias_holder(
                        &mut self.aliases.my_publisher_aliases,
                        alias,
                        request_id,
                    ) {
                        self.my_subgroups.remove_track_alias(alias);
                    }
                }
                TrackRole::Subscriber => {
                    if self.release_peer_alias(alias, request_id) {
                        self.peer_subgroups.remove_track_alias(alias);
                    }
                }
            }
        }
        // draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "The subscriber SHOULD send
        // STOP_SENDING on all streams related to the subscription when it deletes
        // subscription state." 購読状態の削除時点で、実際に除去する open な受信 data stream に
        // STOP_SENDING を指示する。共有 Track Alias で生きた別 subscription へ移管した stream は
        // 移管先の受信を止めてしまうため対象外であり、`Discarded` と終端済み stream も
        // 既に破棄対象として扱われているため重ねて発行しない。fill fetch stream は
        // `fetches` に entry を持たない FETCH data stream であり、通常の FETCH 応答 stream は
        // subscription の request id と一致しないため対象外になる。
        let removed_incoming = self.remove_incoming_data_streams_for_request(request_id);
        // 通常の FETCH 応答 stream は `fetches` に entry を持つため除外する
        let fill_fetch_streams = if self.fetches.contains_key(&request_id) {
            Vec::new()
        } else {
            removed_incoming.fetch_ids
        };
        let mut stop_sending_streams = removed_incoming.subgroup_ids;
        stop_sending_streams.extend(fill_fetch_streams);
        // 複数 stream を除去する場合は stream_id の昇順で発行し、出力順を決定的にする
        stop_sending_streams.sort_unstable();
        for stream_id in stop_sending_streams {
            self.events.push_back(SessionEvent::StopSendingDataStream {
                stream_id,
                // draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes) の CANCELLED。
                // 自端の購読削除による打ち切りであり、relay の MALFORMED_TRACK 検出ではない。
                error_code: STREAM_CANCELLED,
            });
        }
        // Track 履歴の参照を解放する。同じ Track の他の request が参照している間は
        // 履歴を保持する。
        self.release_peer_track_history(request_id);
        self.pending_fetch_tails.remove(&request_id);
        self.remove_outgoing_data_plane_for_request(request_id);
        self.remove_request_update_credit_entries(request_id);
        // REQUEST_UPDATE 起因の fill fetch stream の Request ID 対応も破棄する
        // (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))
        self.remove_fill_request_subscriptions(request_id);
        // STOP_SENDING による再オープン禁止エントリも破棄する。
        // 後着 STOP_SENDING の写像に使う終端済み stream の保持情報も同じ契機で破棄し、
        // 保持期間を揃える (`Session::discard_outgoing_subgroup_cancel_tracking`)
        self.discard_outgoing_subgroup_cancel_tracking(request_id);
        // 自動 reset した stream id の記録も破棄する (request id の再利用時に
        // 無関係な stream の終端通知を吸収しないため)
        self.data_streams
            .auto_reset
            .retain(|_, stream_request_id| *stream_request_id != request_id);
        // `rejected_request_ids` はここでは除去しない。drain 中の malformed 終端で登録した
        // id は、破棄後に peer が bidi request stream の close 通知を送っても no-op で
        // 吸収するために残す (登録の意図と除去の詳細はフィールド doc と
        // `terminate_malformed_track` を参照。除去は forget 後に届いた close 通知の no-op
        // 経路が行い、close が forget より先に届いた場合は記録が残る)。
        Some(subscription)
    }

    /// `Pending(Subscriber)` 状態の既存 subscription を `PUBLISH` 受信に伴い
    /// Terminated に遷移させる
    ///
    /// draft-ietf-moq-transport-23 §3.1 (Subscriptions): subscriber が自ら送った
    /// SUBSCRIBE が応答待ち (Pending(Subscriber)) の最中に、同一 Track の PUBLISH を
    /// 受信した場合、既存を Terminated に遷移させてから PUBLISH_OK を送る。
    /// 本メソッドは呼び出し側 (handle_peer_publish) が新 PUBLISH を登録する直前に
    /// 呼ぶことを想定し、既存 entry の追跡期限だけ解除する (subscription 本体は
    /// `state = Terminated` で残り、`request_streams` の索引も保持して後続の
    /// stream close 通知を受理できるようにする)。最終的な回収は呼び出し側が
    /// `forget_subscription` で行う。
    ///
    /// `SessionEvent::RequestTerminated { reason: SupersededByPublish { new_request_id } }`
    /// を発火し、呼び出し側が旧 SUBSCRIBE bidi stream を STOP_SENDING /
    /// RESET_STREAM で閉じられるようにする。将来 draft が変更される可能性がある。
    fn supersede_pending_subscriber(&mut self, existing_id: u64, new_request_id: u64) {
        let existing = self
            .subscriptions
            .get_mut(&existing_id)
            .expect("supersede_pending_subscriber: existing subscription must be present");
        existing.state = SubscriptionState::Terminated;
        let track_alias = existing.track_alias;
        let key = (
            existing.track_namespace.clone(),
            existing.track_name.clone(),
            existing.my_role,
        );
        // 旧 subscription の索引を外す。subscriptions マップ本体は Terminated 状態で
        // 残し、呼び出し側の forget_subscription で最終的に回収する (応答 stream の
        // クリーンアップが必要になる可能性があるため)。
        self.remove_subscription_track_index(existing_id, &key);
        self.clear_control_message_deadline(existing_id);
        // 旧 subscription をローカルで終端するため、request stream GOAWAY の reset deadline も
        // 解除する
        self.clear_request_stream_goaway_deadline(existing_id);
        if let Some(alias) = track_alias {
            // subscriber 役の subscription は peer_publisher_aliases を経由しないので
            // 通常は None だが、将来仕様変更で alias を持つようになっても追従できるよう
            // チェックを入れておく。共有 alias を壊さないため自分の request_id だけを外す。
            self.release_peer_alias(alias, existing_id);
        }
        self.events.push_back(SessionEvent::RequestTerminated {
            request_id: existing_id,
            kind: RequestKind::Subscribe,
            reason: TerminationReason::SupersededByPublish { new_request_id },
        });
    }
}
