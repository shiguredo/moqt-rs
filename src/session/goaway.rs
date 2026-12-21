//! GOAWAY / Migration / Tick 関連
//!
//! draft-ietf-moq-transport-23 §6.6 (Termination), §6.6.1 (Graceful Session Migration), §9.2 (GOAWAY) に対応する
//! `impl Session` のメソッドをまとめる。sans-I/O 制約のため、session 自体はタイマーを
//! 持たず、外部時計から渡される `tick(now_ms)` だけが時刻源となる。
//! draft 由来の実装のため将来変更される可能性がある。

use crate::error::{
    SESSION_CONTROL_MESSAGE_TIMEOUT, SESSION_DATA_STREAM_TIMEOUT, SESSION_FIELD_LENGTH_EXCEEDED,
    SESSION_GOAWAY_TIMEOUT, SESSION_PROTOCOL_VIOLATION, SESSION_ROLE_VIOLATION,
    SESSION_UNEXPECTED_MESSAGE, STREAM_GOING_AWAY,
};
use crate::message::{ControlMessage, Goaway};
use alloc::vec::Vec;

use super::core::{RequestTable, Session};
use super::types::{
    DataStreamResetReason, DeadlineTimer, FetchState, GoawayDrainSnapshot,
    MAX_NEW_SESSION_URI_LENGTH, PeerGoawayInfo, RequestKind, Role, SessionError, SessionEvent,
    SessionState, SubscriptionState, TerminationReason,
};

/// GOAWAY URI の検証ヘルパー (送信側)
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の URI 長制限と Client の非空 URI 制限を検証する。
fn validate_outgoing_goaway_uri(role: Role, uri: &[u8]) -> Result<(), SessionError> {
    if uri.len() > MAX_NEW_SESSION_URI_LENGTH {
        return Err(SessionError::new(
            SESSION_PROTOCOL_VIOLATION,
            "new_session_uri exceeds 8192 bytes",
        ));
    }
    if role == Role::Client && !uri.is_empty() {
        return Err(SessionError::new(
            SESSION_PROTOCOL_VIOLATION,
            "client MUST send zero-length new_session_uri",
        ));
    }
    Ok(())
}

/// 追跡中でない request の Request ID の偶奇と自側 role から receiver かを判定する
///
/// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID) は client が偶数、server が奇数を
/// 生成すると定める。自側がその request の initiator なら自側が sender、peer が initiator
/// なら自側が receiver である。§9.2 (GOAWAY) の receiver 判定に使う。
fn is_request_receiver_from_parity(role: Role, request_id: u64) -> bool {
    let even = request_id.is_multiple_of(2);
    let initiated_by_self = match role {
        Role::Client => even,
        Role::Server => !even,
    };
    !initiated_by_self
}

/// GOAWAY URI の検証ヘルパー (受信側)
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の URI 長制限と Client の非空 URI 制限を検証する。
/// 受信側では Role を反転して使う (自側 Server → peer Client)。
fn validate_incoming_goaway_uri(role: Role, uri: &[u8]) -> Result<(), SessionError> {
    if uri.len() > MAX_NEW_SESSION_URI_LENGTH {
        // 長さの超過は draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の
        // 優先規則により FIELD_LENGTH_EXCEEDED (0x401) で閉じる。
        return Err(SessionError::new(
            SESSION_FIELD_LENGTH_EXCEEDED,
            "received GOAWAY new_session_uri exceeds 8192 bytes",
        ));
    }
    // draft-ietf-moq-transport-23 §9.2 (GOAWAY): "A client MUST send a zero-length New Session
    // URI". §12.2 (Session Termination Codes) の ROLE_VIOLATION は "a server receiving a
    // non-empty New Session URI" を例示しており、role 違反として ROLE_VIOLATION (0x304) で閉じる。
    if role == Role::Server && !uri.is_empty() {
        return Err(SessionError::new(
            SESSION_ROLE_VIOLATION,
            "client sent non-zero new_session_uri",
        ));
    }
    Ok(())
}

impl Session {
    // ─── クエリ API ─────────────────────────────────────────

    /// GOAWAY sender 側の drain blocker snapshot
    ///
    /// 呼び出し側が個々の blocker を確認するための一覧である。各一覧の順序は保証しない
    /// (内部の表の反復順になる)。tick のたびに呼ばれる [`Session::goaway_drain_ready`] は
    /// 一覧を作らずに直接判定する (Vec 化を避ける)。
    pub fn goaway_drain_snapshot(&self) -> GoawayDrainSnapshot {
        let mut snapshot = GoawayDrainSnapshot::default();
        snapshot
            .blocking_subscription_request_ids
            .extend(
                self.subscriptions
                    .iter()
                    .filter_map(|(&request_id, subscription)| {
                        (!subscription.cleanup_ready()).then_some(request_id)
                    }),
            );
        snapshot.blocking_fetch_request_ids.extend(
            self.fetches
                .keys()
                .copied()
                .filter(|request_id| self.fetch_cleanup_ready(*request_id) == Some(false)),
        );
        snapshot.blocking_track_status_request_ids.extend(
            self.track_status_requests
                .iter()
                .filter_map(|(&request_id, ts)| {
                    // subscription (`cleanup_ready`) / fetch (`fetch_cleanup_ready`) と同じく
                    // 「破棄できない entry だけを blocker にする」。受理条件は
                    // `forget_track_status` と共通の `is_track_status_discardable` に集約する。
                    (!super::track_status::is_track_status_discardable(ts)).then_some(request_id)
                }),
        );
        snapshot
    }

    /// GOAWAY sender 側の drain が完了しているか
    ///
    /// blocker の一覧 (`GoawayDrainSnapshot`) を作らず、各表を直接走査して判定する。
    /// tick から毎回呼ばれるため、Vec の確保とソートを行わない。
    pub fn goaway_drain_ready(&self) -> bool {
        !self
            .subscriptions
            .values()
            .any(|subscription| !subscription.cleanup_ready())
            && !self
                .fetches
                .keys()
                .any(|request_id| self.fetch_cleanup_ready(*request_id) == Some(false))
            && !self
                .track_status_requests
                .values()
                .any(|entry| !super::track_status::is_track_status_discardable(entry))
    }

    /// peer から受信した GOAWAY の情報を返す
    ///
    /// [`SessionEvent::GoawayReceived`] を取りこぼしても、移行判断に必要な
    /// `new_session_uri` / `timeout` をここから取得できる。受信していない場合は `None`。
    pub fn peer_goaway(&self) -> Option<&PeerGoawayInfo> {
        self.goaway.peer.as_ref()
    }

    // ─── 送信 API ──────────────────────────────────────────

    /// GOAWAY を送信する (draft-ietf-moq-transport-23 §9.2 (GOAWAY))
    ///
    /// 制約:
    /// - `Role::Client` は `new_session_uri` を空にする必要がある
    /// - `new_session_uri` の長さは 8192 バイト以下
    /// - 各エンドポイントから 1 回のみ
    ///
    /// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration): GOAWAY は新規セッションへの
    /// 移行合図 (drain) であり、Established subscription の自動終端は行わない。
    /// 移行する subscription への PUBLISH_DONE 送出はアプリケーションの責務であり、
    /// 送らずに GOAWAY_TIMEOUT の期限切れに任せる選択もある。
    /// 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    pub fn send_goaway(
        &mut self,
        new_session_uri: Vec<u8>,
        timeout: u64,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        if self.goaway.local_sent {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "GOAWAY already sent",
            ));
        }
        validate_outgoing_goaway_uri(self.role, &new_session_uri)?;
        // draft-ietf-moq-transport-23 Appendix A.5 (Since draft-ietf-moq-transport-18):
        // GOAWAY から Request ID は削除された。Message Body は URI + Timeout のみ。
        let msg = ControlMessage::Goaway(Goaway {
            new_session_uri,
            timeout,
        });
        self.events.push_back(SessionEvent::SendControl(msg));
        self.goaway.local_sent = true;
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY): timeout==0 は specific timeout なし。自動判定しない。
        if timeout > 0 {
            if let Some(now) = self.timing.last_tick_ms {
                self.goaway.local_deadline_ms = Some(now.saturating_add(timeout));
            } else {
                // tick 未経験。最初の tick で deadline を確定する
                self.goaway.local_pending_timeout_ms = Some(timeout);
            }
        }
        Ok(())
    }

    /// 外部時計からの時刻更新を受け取る (sans-I/O、session はタイマーを持たない)
    ///
    /// 呼び出し側は単調増加ミリ秒時刻を渡し、その時点で deadline 超過かつ
    /// drain blocker が残っている場合は
    /// session 内の `events` キューに `CloseSession` が積まれる。session 自体が
    /// 時刻取得やタイマー発火を行うことはない。
    ///
    /// また request stream 上の GOAWAY の timeout が満了した場合は、セッションを閉じずに
    /// 当該 request の `ResetRequestStream(STREAM_GOING_AWAY)` を積む。reset 時点で未終端の
    /// request は終端し、`RequestTerminated` (`TerminationReason::GoawayTimeout`) も積む
    /// (以後 1 回目の close 通知は拒否済み id として no-op で吸収される)。
    /// 既に終端済みの request には reset イベントのみを積む。
    ///
    /// また subgroup stream の DATA_STREAM_TIMEOUT が満了した場合は、セッションを閉じずに
    /// 当該 stream の `StopSendingDataStream` を積み、その stream を破棄対象として会計から外す
    /// (保持期間の間、遅延して届く Object / FIN / RESET_STREAM は no-op で吸収する)。
    /// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) の MAY が挙げる措置は
    /// STOP_SENDING と購読終了であり、セッション全体のクローズは挙げていない
    /// (§6.6 (Termination) は単一購読の条件をセッションエラーへ昇格させることを MAY で
    /// 認めているため、クローズも仕様違反ではない。他の購読への影響を避けるため本実装は
    /// STOP_SENDING を選ぶ)。FETCH stream の DATA_STREAM_TIMEOUT は同節に代替措置が無いため
    /// 現行どおり 0x12 で閉じる。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    ///
    /// また subscription の delivery timeout と alias tombstone / 破棄対象 stream id の
    /// 保持期間も同じ tick で進める。
    ///
    /// 既に Closing / Closed の場合は時刻の記録のみで何もしない。
    pub fn tick(&mut self, now_ms: u64) {
        self.timing.last_tick_ms = Some(now_ms);
        // 保留 timeout があればここで deadline を確定
        if self.goaway.local_deadline_ms.is_none()
            && let Some(t) = self.goaway.local_pending_timeout_ms.take()
        {
            self.goaway.local_deadline_ms = Some(now_ms.saturating_add(t));
        }
        if matches!(self.state, SessionState::Closing | SessionState::Closed) {
            return;
        }
        self.tick_subscription_timeouts(now_ms);
        // draft §3.1.3 (Track Alias): discard 用 tombstone の保持期間を進め、期限切れを片付ける
        self.tick_peer_alias_tombstones(now_ms);
        // draft §3.1.3 (Track Alias): 破棄対象 stream id の保持期間を進め、期限切れを片付ける
        // (alias tombstone とは独立に管理する。理由は `DataStreamState::discarded` の doc 参照)
        self.tick_discarded_data_stream_ids(now_ms);

        // 以下、3 種の session close timeout を固定順で評価する。
        // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) は各エラーコードを定義するのみで、
        // 複数 timeout の優先順位を規定していないため、実装で
        // control → data_stream → goaway の順に固定する。
        // 同一 tick に複数の deadline が満了しても、評価順で決定的に 1 つのエラーコードが
        // 選ばれる。各 HashMap ループ内の反復順は出力に影響しない。
        // DATA_STREAM_TIMEOUT は subgroup stream ではセッションを閉じないため、複数本が同時に
        // 期限到達しても評価順の影響を受けない (FETCH stream が 1 本でも期限到達した場合は
        // 0x12 で閉じる)。
        // (将来の draft で変更される可能性がある)

        // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) で定義される CONTROL_MESSAGE_TIMEOUT
        for deadline in self.timing.control_message_deadlines.values_mut() {
            deadline.tick(now_ms);
            if deadline.expired {
                self.fail(SessionError::new(
                    SESSION_CONTROL_MESSAGE_TIMEOUT,
                    "control message timeout expired",
                ));
                return;
            }
        }
        // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) で定義される DATA_STREAM_TIMEOUT
        //
        // open な subgroup stream で新しい object header を待って timeout した場合、同節は
        // "it MAY send a STOP_SENDING on that stream or terminate the subscription" と定め、
        // セッション全体のクローズを挙げていない。購読は生かしたまま timeout した subgroup stream
        // だけを止め、STOP_SENDING の送出を I/O 層へ依頼する。FETCH stream には同節が代替措置を
        // 示していないため、現行どおり 0x12 でセッションを閉じる。
        // 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
        if let Some(timeout_ms) = self.timing.data_stream_timeout_ms {
            let mut expired = Vec::new();
            for (&stream_id, &last_activity_ms) in &self.timing.data_stream_last_activity_ms {
                if now_ms.saturating_sub(last_activity_ms) >= timeout_ms {
                    expired.push(stream_id);
                }
            }
            // 同一 tick で複数が期限到達してもイベント順を決定的にする
            expired.sort_unstable();
            // FETCH stream (stream type だけ受信して header 待ちの状態を含む) が 1 本でも期限到達して
            // いれば、§12.2 が代替措置を示していないため現行どおりセッションを閉じる。
            // `data_stream_last_activity_ms` の全 entry は `data_streams.incoming` に存在する
            // 不変条件 (どの除去経路も両方を同時に更新する) があるため、FETCH stream 以外は
            // subgroup stream である。
            if expired
                .iter()
                .any(|stream_id| !self.is_subgroup_data_stream(*stream_id))
            {
                self.fail(SessionError::new(
                    SESSION_DATA_STREAM_TIMEOUT,
                    "data stream timeout expired",
                ));
                return;
            }
            for stream_id in expired {
                // draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes) には
                // DATA_STREAM_TIMEOUT に対応する stream reset code が無いため、stream の cancel を
                // 表す CANCELLED を使う
                self.events.push_back(SessionEvent::StopSendingDataStream {
                    stream_id,
                    error_code: DataStreamResetReason::Cancelled.error_code(),
                });
                self.discard_timed_out_subgroup_stream(stream_id);
            }
        }
        // draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration): 自側が GOAWAY を
        // 送った場合、open request が無くなった時点で NO_ERROR で閉じてよい。drain 完了を
        // 1 回だけイベントで知らせ、アプリが `goaway_drain_ready` を毎 tick ポーリングしなくて
        // 済むようにする。
        if self.goaway.local_sent
            && !self.goaway.local_drain_ready_emitted
            && self.goaway_drain_ready()
        {
            self.goaway.local_drain_ready_emitted = true;
            self.events.push_back(SessionEvent::GoawayDrainReady);
        }
        // draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) で定義される GOAWAY_TIMEOUT
        // (発生条件は §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY) を参照)
        if let Some(deadline) = self.goaway.local_deadline_ms
            && now_ms >= deadline
            && !self.goaway_drain_ready()
        {
            self.fail(SessionError::new(
                SESSION_GOAWAY_TIMEOUT,
                "goaway timeout expired",
            ));
            return;
        }
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY): "When sent on a request stream, the sender
        // SHOULD reset the stream with GOING_AWAY after the indicated timeout." セッションは
        // 閉じず、当該 request stream の reset イベントを 1 回だけ発行する。
        let mut expired = Vec::new();
        for (request_id, deadline) in self.goaway.request_stream_deadlines.iter_mut() {
            deadline.tick(now_ms);
            if deadline.expired {
                expired.push(*request_id);
            }
        }
        // 同一 tick で複数が期限到達してもイベント順を決定的にする
        expired.sort_unstable();
        for request_id in expired {
            // deadline は再発火させないため、終端処理より先にここで除去する
            self.goaway.request_stream_deadlines.remove(&request_id);
            // reset 時点を「PUBLISH_DONE を送れない終端」とみなし、まだ終端していない request を
            // 終端する。1 回目の peer FIN / RESET_STREAM は拒否済み id として no-op で吸収される。
            let kind = self.terminate_request_on_goaway_timeout(request_id);
            self.events.push_back(SessionEvent::ResetRequestStream {
                request_id,
                error_code: STREAM_GOING_AWAY,
            });
            if matches!(kind, Some(RequestKind::SubscribeTracks)) {
                self.emit_subscribe_tracks_terminated(request_id);
            }
            if let Some(kind) = kind {
                self.events.push_back(SessionEvent::RequestTerminated {
                    request_id,
                    kind,
                    reason: TerminationReason::GoawayTimeout,
                });
            }
        }
    }

    /// request stream 上の GOAWAY の reset deadline 満了で request の遅延状態を整理する
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "When sent on a request stream, the sender
    /// SHOULD reset the stream with GOING_AWAY after the indicated timeout." の reset 時点で
    /// まだ終端していない request を終端し、[`SessionEvent::RequestTerminated`] を 1 回だけ
    /// 発行できるよう `RequestKind` を返す (既に終端済み・未登録なら `None`)。
    ///
    /// 終端方法は [`Session::terminate_malformed_track`] と同じ枠組みである。state を
    /// `Terminated` にし、`request_streams` から除去して [`Session::rejected_request_ids`] へ
    /// 移す。これにより 1 回目の peer FIN / RESET_STREAM と、peer が GOAWAY / reset を観測する
    /// 前に送った応答が no-op に吸収され、`finish_request_on_fin_exchange` 経由の
    /// `RequestTerminated` 二重発行と、未知 id の `SESSION_PROTOCOL_VIOLATION` を防ぐ。
    ///
    /// 保留中の PUBLISH_DONE は reset 後に bidi request stream へ書き込めないため常に破棄する
    /// (既に `Terminated` の request でも破棄だけは行う)。
    /// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
    fn terminate_request_on_goaway_timeout(&mut self, request_id: u64) -> Option<RequestKind> {
        let Some(table) = self.locate_request(request_id) else {
            // deadline は request の登録中にだけ設定でき、request を破棄する経路
            // (`forget_*`) は deadline も解除するため、通常はここに到達しない。
            // 防御として、対象が見つからなければ何も終端しない。
            return None;
        };
        // request stream を reset するとローカル送信方向も閉じるため、reset 後に flush されると
        // 矛盾する保留 PUBLISH_DONE を破棄する (PUBLISH_DONE の FIN より reset が先に確定した場合)
        if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            subscription.pending_publish_done = None;
        }
        let kind = match table {
            RequestTable::Subscription => {
                let subscription = self
                    .subscriptions
                    .get(&request_id)
                    .expect("locate_request guarantees key presence");
                if subscription.state == SubscriptionState::Terminated {
                    return None;
                }
                // draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
                // "When the subscription is cancelled, the publisher MUST reset any open fill
                // fetch streams." 送信方向の reset は §6.4.2.3 (Request Cancellation and
                // Rejection) の cancel の一部であり、購読を自側で終端する以上 open 中の
                // fill fetch stream を reset する。
                self.reset_open_fill_streams(request_id);
                // 種別は `request_streams` の記録を優先する (SUBSCRIBE 起点と PUBLISH 起点を
                // 区別するため)。詳細は `Session::request_kind_for_termination` の doc 参照。
                self.request_kind_for_termination(request_id)
            }
            RequestTable::Fetch => {
                let fetch = self
                    .fetches
                    .get(&request_id)
                    .expect("locate_request guarantees key presence");
                if fetch.state == FetchState::Terminated {
                    return None;
                }
                // publisher 役 fetch の open 中の outgoing FETCH data stream は reset しない。
                // §3.4.1 の「cancel 時に開いている fill fetch stream を reset する」MUST は
                // subscription 側の話であり、fetch の data stream はアプリが
                // `send_fetch_data_stream_closed` で閉じる (`TerminationReason::GoawayTimeout`
                // と `skills/shiguredo-moqt/SKILL.md` にも記載がある)。
                RequestKind::Fetch
            }
            RequestTable::TrackStatus => {
                let entry = self
                    .track_status_requests
                    .get(&request_id)
                    .expect("locate_request guarantees key presence");
                if entry.terminated {
                    return None;
                }
                RequestKind::TrackStatus
            }
            RequestTable::PublishNamespace => {
                let entry = self
                    .publish_namespaces
                    .get(&request_id)
                    .expect("locate_request guarantees key presence");
                if entry.state == super::types::NamespaceRequestState::Terminated {
                    return None;
                }
                RequestKind::PublishNamespace
            }
            RequestTable::NamespaceSubscription => {
                let entry = self
                    .namespace_subscriptions
                    .get(&request_id)
                    .expect("locate_request guarantees key presence");
                if entry.state == super::types::NamespaceRequestState::Terminated {
                    return None;
                }
                RequestKind::SubscribeNamespace
            }
            RequestTable::TrackSubscription => {
                let entry = self
                    .track_subscriptions
                    .get(&request_id)
                    .expect("locate_request guarantees key presence");
                if entry.state == super::types::NamespaceRequestState::Terminated {
                    return None;
                }
                RequestKind::SubscribeTracks
            }
        };
        if let Some(subscription) = self.subscriptions.get_mut(&request_id) {
            subscription.state = SubscriptionState::Terminated;
        } else if let Some(fetch) = self.fetches.get_mut(&request_id) {
            fetch.state = FetchState::Terminated;
        } else if let Some(entry) = self.track_status_requests.get_mut(&request_id) {
            // 自側 (TRACK_STATUS の responder) の送信方向が reset で閉じたため、以後の応答は
            // 送れない (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and
            // Rejection))。`terminated` を立てれば `forget_track_status` と GOAWAY drain の
            // 判定は成立するため、`response` は変更しない。送れなかった応答の成否を `response`
            // に書くと、アプリが「応答を送れた」ものとして扱ってしまう。
            entry.terminated = true;
        } else if let Some(entry) = self.publish_namespaces.get_mut(&request_id) {
            entry.state = super::types::NamespaceRequestState::Terminated;
        } else if let Some(entry) = self.namespace_subscriptions.get_mut(&request_id) {
            entry.state = super::types::NamespaceRequestState::Terminated;
        } else if let Some(entry) = self.track_subscriptions.get_mut(&request_id) {
            entry.state = super::types::NamespaceRequestState::Terminated;
        }
        // 以後の close 通知を no-op で吸収できるよう、未終端の request_streams entry を
        // 除去して rejected_request_ids に登録する (`terminate_malformed_track` と同じ手順)
        if self.request_streams.remove(&request_id).is_some() {
            self.rejected_request_ids.insert(request_id);
        }
        self.peer_fin_received.remove(&request_id);
        self.local_fin_sent.remove(&request_id);
        // 終端後は応答が来ないため control message 応答待ち deadline を解除する。
        // request stream GOAWAY の reset deadline は呼び出し元 (`Session::tick`) が
        // 再発火防止のために先に除去済みである。
        self.clear_control_message_deadline(request_id);
        Some(kind)
    }

    /// request stream 上の GOAWAY の reset deadline を解除する
    ///
    /// request の終端が確定した後、または自側が送信方向を FIN / RESET_STREAM で閉じた後に
    /// 呼ぶ。以後 reset を送る意味がなくなるため deadline を破棄する。
    /// `Session::defers_peer_fin` が true を返す経路 (SUBSCRIBE / FETCH / TRACK_STATUS の
    /// responder、および PUBLISH を送った側 (publisher 役) の `Established`) で peer の FIN を
    /// 受けただけの場合は解除しない。終端メッセージを送るまで送信方向が開いており reset の
    /// 必要が残るためである。
    /// peer の RESET_STREAM は request を即時終端するので終端経路で解除される。
    pub(super) fn clear_request_stream_goaway_deadline(&mut self, request_id: u64) {
        self.goaway.request_stream_deadlines.remove(&request_id);
    }

    /// リクエストストリーム上で GOAWAY を送信する (draft-ietf-moq-transport-23 §9.2 (GOAWAY))
    ///
    /// 個別リクエストストリームに GOAWAY を送信し、そのリクエストのマイグレーションを開始する。
    /// `timeout > 0` の場合は request 単位の reset deadline を設定し、期限到達時に
    /// `ResetRequestStream(STREAM_GOING_AWAY)` を 1 回だけ発行する (control stream の発行と
    /// 異なりセッションは閉じない)。なお期限到達時には reset と併せて、まだ終端していない
    /// request を終端して `RequestTerminated` (`TerminationReason::GoawayTimeout`) を 1 回発行する
    /// (reset 後に PUBLISH_DONE を送れないため)。timeout == 0 は deadline を設定しない。
    /// peer の stream 終端やローカル FIN / RESET_STREAM で request が閉じた場合は解除され、
    /// reset は発行されない。
    ///
    /// 制約:
    /// - 自側が request の受信側 (responder) であること
    ///   (draft-ietf-moq-transport-23 §9.2 (GOAWAY): "Only the receiver of a request can send
    ///   GOAWAY on its request stream.")
    /// - `Role::Client` は `new_session_uri` を空にする必要がある
    /// - `new_session_uri` の長さは 8192 バイト以下
    /// - 各リクエストストリームから 1 回のみ
    ///
    /// request の受信側であるかは request 種別ごとの initiator で判定する。
    /// SUBSCRIBE / FETCH / TRACK_STATUS は subscriber (§9.6 / §9.11 / §9.12)、
    /// PUBLISH は publisher (§9.8) が要求を開始した側であり、この判定は client / server の
    /// `Role` とも publisher / subscriber の `TrackRole` 単独とも一致しない。
    /// 判定はイベントや deadline を積む前に行い、拒否時は session の状態を変更しない。
    /// 自側 state に該当 request が無い場合も receiver であることを確認できないため拒否する。
    /// 送信はローカルで止められるが、受信は判定できない場合も受理する (受信側の判定は
    /// `handle_peer_goaway_on_request_stream` を参照)。非対称なのは、判定できない受信を
    /// 違反として閉じると正当な GOAWAY でセッションを落とすためである。
    pub fn send_goaway_on_request_stream(
        &mut self,
        request_id: u64,
        new_session_uri: Vec<u8>,
        timeout: u64,
    ) -> Result<(), SessionError> {
        self.require_established()?;
        if self.goaway.request_stream_sent.contains(&request_id) {
            return Err(SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "GOAWAY already sent on this request stream",
            ));
        }
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY): "Only the receiver of a request can send
        // GOAWAY on its request stream." request の sender (requester) は自身が開始した
        // request stream 上で GOAWAY を送れない。event と deadline を積む前に拒否する。
        match self.is_request_receiver(request_id) {
            Some(true) => {}
            Some(false) => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "GOAWAY on a request stream cannot be sent by the sender of the request",
                ));
            }
            None => {
                return Err(SessionError::new(
                    SESSION_PROTOCOL_VIOLATION,
                    "GOAWAY on a request stream requires a tracked request",
                ));
            }
        }
        validate_outgoing_goaway_uri(self.role, &new_session_uri)?;
        let msg = ControlMessage::Goaway(Goaway {
            new_session_uri,
            timeout,
        });
        self.events.push_back(SessionEvent::SendOnStream {
            request_id,
            message: msg,
            fin: false,
        });
        self.goaway.request_stream_sent.insert(request_id);
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY): "When sent on a request stream, the sender
        // SHOULD reset the stream with GOING_AWAY after the indicated timeout. A value of 0
        // indicates the sender has no specific timeout, but the recipient SHOULD migrate as
        // quickly as possible." timeout == 0 は deadline を登録しない。
        if timeout > 0 {
            self.goaway.request_stream_deadlines.insert(
                request_id,
                DeadlineTimer::new(timeout, self.timing.last_tick_ms),
            );
        }
        Ok(())
    }

    // ─── 受信ハンドラ ──────────────────────────────────────

    pub(super) fn handle_peer_goaway(&mut self, msg: Goaway) -> Result<(), SessionError> {
        if self.state != SessionState::Established {
            // SETUP 交換前の GOAWAY は順序違反であり UNEXPECTED_MESSAGE (0x303)
            // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
            let err = SessionError::new(
                SESSION_UNEXPECTED_MESSAGE,
                "GOAWAY received before session established",
            );
            self.fail(err.clone());
            return Err(err);
        }
        if self.goaway.peer.is_some() {
            // 許容回数を超える GOAWAY は UNEXPECTED_MESSAGE (0x303)。
            let err = SessionError::new(SESSION_UNEXPECTED_MESSAGE, "duplicate GOAWAY received");
            self.fail(err.clone());
            return Err(err);
        }
        if let Err(err) = validate_incoming_goaway_uri(self.role, &msg.new_session_uri) {
            self.fail(err.clone());
            return Err(err);
        }
        self.goaway.peer = Some(PeerGoawayInfo {
            new_session_uri: msg.new_session_uri.clone(),
            timeout: msg.timeout,
        });
        self.events.push_back(SessionEvent::GoawayReceived {
            new_session_uri: msg.new_session_uri,
            timeout: msg.timeout,
            on_request_stream: None,
        });
        Ok(())
    }

    /// リクエストストリーム上で GOAWAY を受信する (draft-ietf-moq-transport-23 §9.2 (GOAWAY))
    ///
    /// 個別リクエストストリーム上の GOAWAY はそのリクエストのマイグレーションを開始する。
    /// control stream の GOAWAY と異なり session 全体には影響しない。
    ///
    /// 同節: "Only the receiver of a request can send GOAWAY on its request stream. If the
    /// receiver of a request receives a GOAWAY on that request stream, it MUST close the
    /// session with a PROTOCOL_VIOLATION."
    /// したがって自側が receiver の場合だけ PROTOCOL_VIOLATION でセッションを閉じ、
    /// peer が receiver である場合 (自側が request の sender の場合) は受理する。
    /// 自側 state に request が無く receiver かどうかを判定できない場合も受理する
    /// (理由は実装コメントを参照)。
    pub(super) fn handle_peer_goaway_on_request_stream(
        &mut self,
        request_id: u64,
        msg: Goaway,
    ) -> Result<(), SessionError> {
        if self.state != SessionState::Established {
            // SETUP 交換前の GOAWAY は順序違反であり UNEXPECTED_MESSAGE (0x303)
            // (draft-ietf-moq-transport-23 §12.2 (Session Termination Codes))。
            let err = SessionError::new(
                SESSION_UNEXPECTED_MESSAGE,
                "GOAWAY received before session established",
            );
            self.fail(err.clone());
            return Err(err);
        }
        if self.goaway.request_stream_received.contains(&request_id) {
            let err = SessionError::new(
                SESSION_UNEXPECTED_MESSAGE,
                "duplicate GOAWAY received on request stream",
            );
            self.fail(err.clone());
            return Err(err);
        }
        if let Err(err) = validate_incoming_goaway_uri(self.role, &msg.new_session_uri) {
            self.fail(err.clone());
            return Err(err);
        }
        // draft-ietf-moq-transport-23 §9.2 (GOAWAY): GOAWAY を送れるのは request の受信側だけ
        // である。自側が request の送信側 (requester) なら peer が受信側であり、peer からの
        // GOAWAY は正当である。自側が受信側の場合は peer が送信側であり、§9.2 の MUST に
        // 従って PROTOCOL_VIOLATION (0x3) で閉じる。
        //
        // 追跡中の request は request 種別ごとの role 判定を維持する。追跡中でない request
        // (拒否済み・forget 済みなど) は、Request ID の偶奇と自側 role から initiator が
        // 決まるため、receiver かどうかを判定できる。request ID はセッション内で再利用されない
        // (§6.4.2.1) ため、破棄済みの id を別の request と取り違えることもない。
        let is_receiver = self
            .is_request_receiver(request_id)
            .unwrap_or_else(|| is_request_receiver_from_parity(self.role, request_id));
        if is_receiver {
            let err = SessionError::new(
                SESSION_PROTOCOL_VIOLATION,
                "GOAWAY received on a request stream from the sender of the request",
            );
            self.fail(err.clone());
            return Err(err);
        }
        self.goaway.request_stream_received.insert(request_id);
        self.events.push_back(SessionEvent::GoawayReceived {
            new_session_uri: msg.new_session_uri,
            timeout: msg.timeout,
            on_request_stream: Some(request_id),
        });
        Ok(())
    }
}
