//! PUBLISH_STATE_NOTIFY のテスト (draft-ietf-moq-transport-23 §9.10)
//!
//! 送受信の往復、subscription 状態への反映、LARGEST_OBJECT の条件付き必須、
//! スコープ違反の拒否、subscriber 送信・非 subscription 宛の拒否、
//! MAX_REQUEST_UPDATES クレジット非消費を扱う.

use super::*;
use shiguredo_moqt::error::SESSION_TOO_MANY_REQUEST_UPDATES;
use shiguredo_moqt::message::PublishStateNotify;
use shiguredo_moqt::message_parameter::{
    MessageParameter, MessageParameterValue, PARAM_EXPIRES, PARAM_LARGEST_OBJECT,
    PARAM_LOCATION_FILTER, PARAM_PAUSED,
};
use shiguredo_moqt::{
    message::common::Location, message_parameter::LocationFilter, stream::subgroup::SubgroupHeader,
    stream::subgroup::SubgroupIdMode,
};

/// PAUSED 1 件を持つパラメータ群を作る
///
/// draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 0 は unpaused、1 は paused。
fn paused_params(value: u8) -> MessageParameters {
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(value),
    });
    params
}

/// SUBSCRIBE を Established にし、server 側で {group, object} を公開する
fn establish_sub_with_object(group: u64, object: u64) -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
    let sub_rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(sub_rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server (publisher) が指定位置を公開し、観測 Largest を確定させる
    let stream_id = DataStreamId(1);
    server
        .send_subgroup_header(
            stream_id,
            sub_rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: group,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(128),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(stream_id, object, None)
        .expect("テストフィクスチャの前提条件を満たす");
    (client, server, sub_rid)
}

/// OpenFillFetchStream ではなく PublishStateNotifyReceived を取り出す
///
/// 他イベントは読み飛ばす (既存の take 系ヘルパーと同様の前提)。
/// FILL なし fixture では通知以外のイベントは積まれない。
fn take_notify(session: &mut Session) -> (u64, MessageParameters) {
    while let Some(e) = session.poll_event() {
        if let SessionEvent::PublishStateNotifyReceived {
            request_id,
            parameters,
        } = e
        {
            return (request_id, parameters);
        }
    }
    panic!("PublishStateNotifyReceived イベントが期待されたが発行されなかった");
}

/// PAUSED 通知の往復で subscriber 側 paused が更新される
/// (draft-ietf-moq-transport-23 §9.10 / draft-ietf-moq-transport-23 §9.19.18)
#[test]
fn notify_paused_round_trip_updates_paused_state() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    server
        .send_publish_state_notify(sub_rid, paused_params(1))
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "通知された PAUSED が subscriber 側に反映されること"
    );
    let (rid, params) = take_notify(&mut client);
    assert_eq!(
        rid, sub_rid,
        "通知は同一 subscription の Request ID で届くこと"
    );
    assert_eq!(params.paused(), Some(1), "通知パラメータがアプリに渡ること");
}

/// LOCATION_FILTER と LARGEST_OBJECT が subscriber 側状態に反映される
/// (draft-ietf-moq-transport-23 §9.10 / §9.19.9 / §9.19.17)
#[test]
fn notify_filter_and_largest_reflected() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 0,
        }),
    });
    params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 0,
            object: 0,
        },
    });
    server
        .send_publish_state_notify(sub_rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = client
        .subscription(sub_rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        sub.filter.is_some(),
        "通知された LOCATION_FILTER が反映されること"
    );
    assert_eq!(
        sub.largest_location,
        Some(Location {
            group_id: 0,
            object_id: 0
        }),
        "通知された LARGEST_OBJECT が反映されること"
    );
}

/// 観測 Largest がある場合、LARGEST_OBJECT なしの通知に自動で補われる
/// (draft-ietf-moq-transport-23 §9.10 / §9.19.17 の条件付き必須)
#[test]
fn notify_injects_largest_object_when_observed() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(2, 0);
    server
        .send_publish_state_notify(sub_rid, paused_params(0))
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    let params = match msg {
        ControlMessage::PublishStateNotify(notify) => notify.parameters,
        other => panic!("PublishStateNotify が期待されたが {other:?} を受け取った"),
    };
    assert_eq!(
        params.largest_object(),
        Some((2, 0)),
        "観測 Largest がある場合は LARGEST_OBJECT が補われること"
    );
    // subscriber 側にも反映される
    client
        .recv_stream_message(
            sub_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify { parameters: params }),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 2,
            object_id: 0
        }),
        "補完された LARGEST_OBJECT が subscriber 側に反映されること"
    );
}

/// 観測 Largest がない場合、LARGEST_OBJECT なしの通知は省略のまま送れる
/// (draft-ietf-moq-transport-23 §9.19.17 の省略可)
#[test]
fn notify_without_largest_stays_omitted_when_nothing_published() {
    let (mut client, mut server) = establish_pair();
    let sub_rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(sub_rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let _ = take_send_on_stream(&mut server);
    server
        .send_publish_state_notify(sub_rid, paused_params(0))
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    match msg {
        ControlMessage::PublishStateNotify(notify) => {
            assert!(
                notify.parameters.largest_object().is_none(),
                "未公開なら LARGEST_OBJECT は省略できること"
            );
        }
        other => panic!("PublishStateNotify が期待されたが {other:?} を受け取った"),
    }
}

/// 観測より小さい LARGEST_OBJECT は観測値に引き上げられる
#[test]
fn notify_upgrades_smaller_largest_object() {
    let (mut _client, mut server, sub_rid) = establish_sub_with_object(2, 0);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 0,
            object: 0,
        },
    });
    server
        .send_publish_state_notify(sub_rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    match msg {
        ControlMessage::PublishStateNotify(notify) => {
            assert_eq!(
                notify.parameters.largest_object(),
                Some((2, 0)),
                "観測より小さい LARGEST_OBJECT は引き上げられること"
            );
        }
        other => panic!("PublishStateNotify が期待されたが {other:?} を受け取った"),
    }
}

/// 許可外パラメータの通知送信は送信前に拒否し副作用を残さない
/// (draft-ietf-moq-transport-23 §9.19.1 (Parameter Scope))
#[test]
fn notify_with_disallowed_parameter_rejected_without_side_effects() {
    let (_client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_EXPIRES,
        value: MessageParameterValue::VarInt(100),
    });
    let err = server
        .send_publish_state_notify(sub_rid, params)
        .expect_err("許可外パラメータの通知は送信前に拒否されること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // paused は変わらず、イベントも発行されない
    assert!(
        !server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "拒否された通知で paused が変わらないこと"
    );
    while let Some(e) = server.poll_event() {
        assert!(
            !matches!(
                e,
                SessionEvent::SendOnStream { .. } | SessionEvent::CloseSession(_)
            ),
            "拒否した送信で SendOnStream / CloseSession は発行されないこと"
        );
    }
}

/// 通知送信は publisher 役・ Established の subscription に限る
#[test]
fn notify_send_requires_publisher_established() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    // subscriber 役からは送れない
    let err = client
        .send_publish_state_notify(sub_rid, paused_params(1))
        .expect_err("subscriber 役は通知を送れないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // Pending の subscription からは送れない
    let pending_rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pending_msg) = take_send_request(&mut client);
    server
        .recv_request(pending_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = server
        .send_publish_state_notify(pending_rid, paused_params(1))
        .expect_err("Pending の subscription からは送れないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // 未知 ID からは送れない
    let err = server
        .send_publish_state_notify(999, paused_params(1))
        .expect_err("未知 ID からは送れないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // Terminated からは送れない (setup 用 subgroup stream を先に終端する)
    server
        .send_data_stream_closed(DataStreamId(1), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_publish_done(
            sub_rid,
            0x2,
            1,
            shiguredo_moqt::message::ReasonPhrase::new("done")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let err = server
        .send_publish_state_notify(sub_rid, paused_params(1))
        .expect_err("Terminated からは送れないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// publisher 側で通知を受信したら PROTOCOL_VIOLATION でセッションを閉じる
/// (draft-ietf-moq-transport-23 §9.10: subscriber からの受信は MUST close)
#[test]
fn notify_received_on_publisher_side_closes_session() {
    let (mut client, mut server) = establish_pair();
    // server が PUBLISH を送り publisher 役の subscription を持つ
    let pub_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            999,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut server);
    client
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // publisher 役の server が通知を受け取ったら拒否する
    let err = server
        .recv_stream_message(
            pub_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify {
                parameters: paused_params(1),
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_ROLE_VIOLATION);
    assert_eq!(server.state(), SessionState::Closing);
}

/// subscription 以外への通知受信は PROTOCOL_VIOLATION でセッションを閉じる
/// (draft-ietf-moq-transport-23 §9.10)
#[test]
fn notify_for_non_subscription_closes_session() {
    let (mut client, mut server, _sub_rid) = establish_sub_with_object(0, 0);
    // FETCH の request_id 宛てに通知を送る
    let fetch_rid = client
        .send_fetch(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = server
        .recv_stream_message(
            fetch_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify {
                parameters: paused_params(1),
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert_eq!(server.state(), SessionState::Closing);
}

/// Pending (subscriber 役) の subscription への通知受信は拒否する
/// (state ゲートが発火すること。responder 側 Pending との対比用)
#[test]
fn notify_to_pending_subscriber_state_closes_session() {
    let (mut client, mut server) = establish_pair();
    let sub_rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // subscriber 役の client は SUBSCRIBE_OK 前 (Pending) で通知を受け取ったら拒否する
    let err = client
        .recv_stream_message(
            sub_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify {
                parameters: paused_params(1),
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert_eq!(client.state(), SessionState::Closing);
}

/// Pending (publisher 役の responder 側) の subscription への通知受信は拒否する
/// (role ゲートが state ゲートより先に発火すること)
#[test]
fn notify_to_pending_publisher_responder_closes_session() {
    let (mut client, mut server) = establish_pair();
    let sub_rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = server
        .recv_stream_message(
            sub_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify {
                parameters: paused_params(1),
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_ROLE_VIOLATION);
    assert_eq!(server.state(), SessionState::Closing);
}

/// 値域外 PAUSED の通知受信は PROTOCOL_VIOLATION でセッションを閉じる
/// (draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter))
#[test]
fn notify_with_invalid_paused_closes_session() {
    let (mut _client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    // decode 層を迂回して不正値を直接受信させる (decode 層も値域検証するため)
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(2),
    });
    let err = server
        .recv_stream_message(
            sub_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify { parameters: params }),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_ROLE_VIOLATION);
    assert_eq!(server.state(), SessionState::Closing);
}

/// Location Filter Type 0x00 (None) の LOCATION_FILTER の通知で filter が削除される
/// (draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter))
#[test]
fn notify_with_removed_filter_clears_filter() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    // 先に filter を設定する (REQUEST_UPDATE 経由)
    let mut upd = MessageParameters::new();
    upd.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 0,
        }),
    });
    client
        .send_request_update(sub_rid, upd)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(sub_rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(
            sub_rid,
            MessageParameters::new(),
            TrackProperties::default(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let _ = take_send_on_stream(&mut server);
    assert!(
        server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter
            .is_some()
    );
    // Type 0x00 (None) の通知で削除する
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
    });
    server
        .send_publish_state_notify(sub_rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    // 送信側の解決済み値も含めて 3 フィールドがクリアされる
    let server_sub = server
        .subscription(sub_rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(server_sub.filter.is_none());
    assert!(server_sub.filter_start.is_none());
    assert!(server_sub.filter_end.is_none());
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter
            .is_none(),
        "Type 0x00 (None) の通知で filter が削除されること"
    );
}

/// 省略されたフィールドは通知で変更されない
/// (draft-ietf-moq-transport-23 §9.10: 省略時は unchanged)
#[test]
fn notify_omitted_fields_stay_unchanged() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    // filter を設定する (REQUEST_UPDATE 経由)
    let mut upd = MessageParameters::new();
    upd.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 0,
        }),
    });
    client
        .send_request_update(sub_rid, upd)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(sub_rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(
            sub_rid,
            MessageParameters::new(),
            TrackProperties::default(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // PAUSED のみの通知では filter 系 3 フィールドが維持される
    server
        .send_publish_state_notify(sub_rid, paused_params(1))
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = client
        .subscription(sub_rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(sub.paused);
    assert!(sub.filter.is_some(), "省略された filter は維持されること");
    assert!(
        sub.filter_start.is_some() && sub.filter_end.is_some(),
        "省略された解決済み値も維持されること"
    );
    // filter のみの通知では paused が維持される
    let mut filter_only = MessageParameters::new();
    filter_only.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 0,
        }),
    });
    server
        .send_publish_state_notify(sub_rid, filter_only)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "省略された PAUSED は維持されること"
    );
}

/// PUBLISH_STATE_NOTIFY は MAX_REQUEST_UPDATES のクレジットを消費しない
/// (draft-ietf-moq-transport-23 §9.10)
///
/// PUBLISH 起点の subscription で publisher (initiator) が REQUEST_UPDATE を送り、
/// 通知を挟んで再度送ると上限超過になること (通知が回復も消費もしない証拠) で検証する。
#[test]
fn notify_does_not_consume_request_update_credit() {
    use shiguredo_moqt::parameter::{SetupOption, SetupOptionValue, SetupOptions};
    // client 側の MAX_REQUEST_UPDATES=1 (server の REQUEST_UPDATE 送出が 1 件で上限に達する)
    let mut client_opts = SetupOptions::new();
    client_opts.push(SetupOption {
        option_type: shiguredo_moqt::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let (mut client, mut server) = establish_pair_with_options(client_opts, SetupOptions::new());
    // server が PUBLISH し、client が REQUEST_OK で確立させる
    let pub_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            999,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut server);
    client
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_request_ok(
            pub_rid,
            MessageParameters::new(),
            TrackProperties::default(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(pub_rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // 1 件目の REQUEST_UPDATE で outgoing クレジットを使い切る
    server
        .send_request_update(pub_rid, paused_params(0))
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(pub_rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // 通知の送信はクレジット制限を受けない
    server
        .send_publish_state_notify(pub_rid, paused_params(0))
        .expect("通知送信はクレジット制限を受けないこと");
    let (_, notify_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(pub_rid, notify_msg)
        .expect("通知受信はクレジット制限を受けないこと");
    // 2 件目の REQUEST_UPDATE は上限超過で拒否される (通知が回復させていない証拠)
    let err = server
        .send_request_update(pub_rid, paused_params(0))
        .expect_err("上限超過の REQUEST_UPDATE は拒否されること");
    assert_eq!(err.code, SESSION_TOO_MANY_REQUEST_UPDATES);
}

/// 値域外 PAUSED の通知送信は送信前に拒否し副作用を残さない
/// (draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter))
#[test]
fn notify_send_with_invalid_paused_rejected_without_side_effects() {
    let (_client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    let err = server
        .send_publish_state_notify(sub_rid, paused_params(2))
        .expect_err("値域外 PAUSED の通知は送信前に拒否されること");
    assert_eq!(err.code, SESSION_INVALID_PARAMETER);
    // paused は変わらず、イベントも発行されない
    assert!(
        !server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "拒否された通知で paused が変わらないこと"
    );
    while let Some(e) = server.poll_event() {
        assert!(
            !matches!(
                e,
                SessionEvent::SendOnStream { .. } | SessionEvent::CloseSession(_)
            ),
            "拒否した送信で SendOnStream / CloseSession は発行されないこと"
        );
    }
}

/// EndGroupDelta がオーバーフローする filter の通知送信は送信前に拒否し副作用を残さない
/// (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
#[test]
fn notify_send_with_filter_end_group_overflow_rejected_without_side_effects() {
    let (_client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    // EndGroupDelta 溢出の LOCATION_FILTER (Start {1, 0} + Delta MAX は溢出する)
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
            start: Location {
                group_id: 1,
                object_id: 0,
            },
            end_group_delta: u64::MAX,
        }),
    });
    let err = server
        .send_publish_state_notify(sub_rid, params)
        .expect_err("オーバーフローする filter の通知は送信前に拒否されること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert!(
        server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter
            .is_none(),
        "拒否した送信で filter は変わらないこと"
    );
}

/// EndGroupDelta がオーバーフローする filter の通知受信は PROTOCOL_VIOLATION で
/// セッションを閉じる (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
#[test]
fn notify_with_filter_end_group_overflow_closes_session() {
    let (mut _client, mut server, sub_rid) = establish_sub_with_object(0, 0);
    // decode 層を迂回してオーバーフローする filter を直接受信させる
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
            start: Location {
                group_id: 1,
                object_id: 0,
            },
            end_group_delta: u64::MAX,
        }),
    });
    let err = server
        .recv_stream_message(
            sub_rid,
            ControlMessage::PublishStateNotify(PublishStateNotify { parameters: params }),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_ROLE_VIOLATION);
    assert_eq!(server.state(), SessionState::Closing);
}

/// PUBLISH_STATE_NOTIFY の相対 LOCATION_FILTER は、通知の LARGEST_OBJECT で解決される
///
/// draft-ietf-moq-transport-23 §9.10 / §9.19.17: 通知に載る LARGEST_OBJECT が
/// フィルタ解決の基準になる。既に {2, 3} を公開済みの Track で RelativeGroup{0} を
/// 通知すると、両端の start は {3, 0} になる。
#[test]
fn notify_relative_filter_resolves_with_notified_largest() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(2, 3);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    server
        .send_publish_state_notify(sub_rid, params)
        .expect("PUBLISH_STATE_NOTIFY を送信できること");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("PUBLISH_STATE_NOTIFY を受信できること");
    let expected = Location {
        group_id: 3,
        object_id: 0,
    };
    assert_eq!(
        server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "送信側は通知に載せる LARGEST_OBJECT で解決すること"
    );
    assert_eq!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "受信側も通知の LARGEST_OBJECT で解決すること"
    );
    assert_eq!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_end,
        None,
        "RelativeGroup は open-ended であること"
    );
}

/// LARGEST_OBJECT のない PUBLISH_STATE_NOTIFY では Largest Object なしで解決する
///
/// draft-ietf-moq-transport-23 §9.19.17: 通知に LARGEST_OBJECT がなければ、既存の
/// largest_location にフォールバックせず Largest Object なしで解決する。
#[test]
fn notify_relative_filter_without_largest_resolves_from_origin() {
    let (mut client, mut server) = establish_pair();
    let sub_rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let mut subscribe_ok_params = MessageParameters::new();
    subscribe_ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 5,
            object: 3,
        },
    });
    server
        .send_subscribe_ok(sub_rid, 1, subscribe_ok_params, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 5,
            object_id: 3,
        }),
        "テスト前提: SUBSCRIBE_OK の LARGEST_OBJECT が保存されていること"
    );
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    server
        .send_publish_state_notify(sub_rid, params)
        .expect("PUBLISH_STATE_NOTIFY を送信できること");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("PUBLISH_STATE_NOTIFY を受信できること");
    let expected = Location {
        group_id: 0,
        object_id: 0,
    };
    assert_eq!(
        server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "送信側は Largest Object なしで解決すること"
    );
    assert_eq!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "受信側は既存の largest_location にフォールバックしないこと"
    );
}

/// アプリ指定 LARGEST_OBJECT が観測値より大きい場合、通知のフィルタは max で解決される
///
/// draft-ietf-moq-transport-23 §9.19.17: wire に載る LARGEST_OBJECT はアプリ指定値と
/// 観測値の max である。{1, 1} を公開済みの Track に {5, 3} を指定して RelativeGroup{0}
/// を通知すると、両端の start は {6, 0} になる。
#[test]
fn notify_relative_filter_uses_app_largest_over_observed() {
    let (mut client, mut server, sub_rid) = establish_sub_with_object(1, 1);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 5,
            object: 3,
        },
    });
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    server
        .send_publish_state_notify(sub_rid, params)
        .expect("PUBLISH_STATE_NOTIFY を送信できること");
    let (_, msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(sub_rid, msg)
        .expect("PUBLISH_STATE_NOTIFY を受信できること");
    let expected = Location {
        group_id: 6,
        object_id: 0,
    };
    assert_eq!(
        server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "送信側はアプリ指定値と観測値の max で解決すること"
    );
    assert_eq!(
        client
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "受信側も同じ最終 LARGEST_OBJECT で解決すること"
    );
}
