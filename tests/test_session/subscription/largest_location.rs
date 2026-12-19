//! LARGEST_OBJECT / largest_location 追跡のテスト
//!
//! draft-20 で publisher 側の Largest Location 保持 MUST 要件は
//! 削除された。publisher 側は SUBSCRIBE_OK / PUBLISH / REQUEST_UPDATE_OK の
//! LARGEST_OBJECT を `largest_location` に保存しない
//! (自側の観測値は `largest_received_location` で追跡する)。
//! subscriber 側の広告値保存は維持する。

use super::*;

/// publisher 側 send_subscribe_ok に LARGEST_OBJECT を含めても、
/// subscription.largest_location には保存されない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19))
#[test]
fn send_subscribe_ok_with_largest_object_does_not_save_largest_location() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 10,
            object: 3,
        },
    });
    server
        .send_subscribe_ok(rid, 1, params, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher 側は LARGEST_OBJECT を保存しないこと"
    );
}

/// publisher 側 send_subscribe_ok に LARGEST_OBJECT を含まない場合、
/// subscription.largest_location は None のまま (draft-ietf-moq-transport-23 §3.1 (Subscriptions))
#[test]
fn send_subscribe_ok_without_largest_object_leaves_largest_location_none() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none()
    );
}

/// publisher 側 send_subscribe_ok が paused (PAUSED=1) で確立する場合、LARGEST_OBJECT が
/// あっても largest_location には保存されない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19): publisher の MUST retain 要件は削除された)
#[test]
fn send_subscribe_ok_when_paused_does_not_save_largest_location() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // PAUSED=1 (paused) で SUBSCRIBE → publisher 側も paused で確立する
    let mut sub_params = MessageParameters::new();
    sub_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), sub_params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // SUBSCRIBE_OK に LARGEST_OBJECT を載せても paused での確立なので保存されない
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 7,
            object: 2,
        },
    });
    server
        .send_subscribe_ok(rid, 1, ok_params, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none()
    );
}

/// publisher 側 send_publish が unpaused で確立する場合でも、LARGEST_OBJECT は
/// 保存されない (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19))
#[test]
fn send_publish_unpaused_does_not_save_largest_location() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
    };
    let (mut client, _server) = establish_pair();
    // PAUSED 省略 (既定値 0 = unpaused) の PUBLISH に LARGEST_OBJECT を載せる
    let mut pub_params = MessageParameters::new();
    pub_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 8,
            object: 4,
        },
    });
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            111,
            pub_params,
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher 側は LARGEST_OBJECT を保存しないこと"
    );
}

/// publisher 側 send_publish が paused (PAUSED=1) で確立する場合、LARGEST_OBJECT があっても
/// largest_location には保存されない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19): publisher の MUST retain 要件は削除された)
#[test]
fn send_publish_when_paused_does_not_save_largest_location() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT, PARAM_PAUSED,
    };
    let (mut client, _server) = establish_pair();
    // PAUSED=1 + LARGEST_OBJECT の PUBLISH
    let mut pub_params = MessageParameters::new();
    pub_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    pub_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 8,
            object: 4,
        },
    });
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            111,
            pub_params,
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none()
    );
}

/// publisher 側 REQUEST_UPDATE_OK で購読が再開される (PAUSED 1→0) 場合でも、
/// LARGEST_OBJECT は保存されない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19): publisher の MUST retain 要件は削除された)
///
/// paused で確立した subscription が REQUEST_UPDATE_OK で再開されても
/// 保存は行わないことを確認する。
#[test]
fn send_ok_for_subscription_resume_does_not_save_largest_location() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // PAUSED=1 で SUBSCRIBE して publisher 側も paused で確立する
    let mut sub_params = MessageParameters::new();
    sub_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), sub_params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // paused で確立したので largest_location は未保存
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none()
    );
    // Client から REQUEST_UPDATE で PAUSED=0 (購読の再開) を送信する
    let mut upd_params = MessageParameters::new();
    upd_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, upd_params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Server が REQUEST_OK に LARGEST_OBJECT を含めて応答する。
    // 購読の再開 (PAUSED 1→0) でも publisher 側は保存しない。paused の遷移自体は行われる。
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 20,
            object: 5,
        },
    });
    server
        .send_request_ok(rid, ok_params, TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher 側は購読の再開後でも保存しないこと"
    );
}

/// publisher 側 REQUEST_UPDATE_OK で paused が変化しない (unpaused のまま) 場合、
/// LARGEST_OBJECT は保存されない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19): publisher の MUST retain 要件は削除された)
#[test]
fn send_ok_for_subscription_unpaused_stays_does_not_save_largest_location() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
    };
    let (mut client, mut server) = establish_pair();
    // PAUSED 省略 (既定値 0 = unpaused) で SUBSCRIBE → unpaused で確立する
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // 確立時の SUBSCRIBE_OK で LARGEST_OBJECT {10,3} を載せても保存されない
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 10,
            object: 3,
        },
    });
    server
        .send_subscribe_ok(rid, 1, ok_params, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher 側は確立時に保存しないこと"
    );
    // REQUEST_UPDATE (paused 変更なし、unpaused のまま) → REQUEST_OK で別の
    // LARGEST_OBJECT {99,99} を載せても
    // 保存されない
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let mut upd_ok_params = MessageParameters::new();
    upd_ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 99,
            object: 99,
        },
    });
    server
        .send_request_ok(rid, upd_ok_params, TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher 側は paused が変化しなくても保存しないこと"
    );
}

/// publisher 側で largest_received_location が設定されている状態で REQUEST_UPDATE_OK が
/// 購読を再開する (PAUSED 1→0) 場合でも、largest_location には保存されない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19): publisher の MUST retain 要件は削除された)。
/// 送出パラメータへの effective 値 (largest_received_location との max) の注入は維持する。
#[test]
fn send_ok_for_subscription_effective_largest_object_injected_without_saving() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // unpaused (PAUSED 省略) で確立してから object を公開し、そのあと PAUSED=1 に落とす。
    // draft-ietf-moq-transport-23 §3.1.1 (Pausing Subscriptions): "The publisher does not send Objects on
    // a paused subscription" なので、paused のまま object を公開することはできない。
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Publisher 側でオブジェクトを公開し largest_received_location を設定する
    let stream_id = DataStreamId(10);
    server
        .send_subgroup_header(
            stream_id,
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 5,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(128),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(stream_id, 9, None)
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_UPDATE で PAUSED=1 に落とし、publisher 側を paused にする
    let mut off_params = MessageParameters::new();
    off_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, off_params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, off_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, off_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, off_ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, off_ok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    // Client から REQUEST_UPDATE で PAUSED=0 (購読の再開) を送信する
    let mut upd_params = MessageParameters::new();
    upd_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, upd_params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Server が REQUEST_OK に caller の LARGEST_OBJECT (1, 0) を含めて応答する。
    // 購読の再開後でも保存はしない。effective_largest_object は
    // largest_received_location (5, 9) を返すため、parameters は (5, 9) に調整される。
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 1,
            object: 0,
        },
    });
    server
        .send_request_ok(rid, ok_params, TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher 側は保存しないこと"
    );
    // 送出パラメータへの effective 値の注入は維持する
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::RequestOk(ok) => {
            assert_eq!(
                ok.parameters.largest_object(),
                Some((5, 9)),
                "送出 LARGEST_OBJECT は effective 値に調整されること"
            );
        }
        _ => panic!("REQUEST_OK が期待される"),
    }
}

/// subscriber-responder 経路 (my_role==Subscriber) の REQUEST_UPDATE_OK では、publisher 側の
/// 保存廃止と無関係に、paused が変化しなくても (ここでは unpaused のまま) LARGEST_OBJECT が
/// 従来どおり largest_location に無条件保存される (subscription の REQUEST_OK 送信共通関数で
/// ある send_ok_for_subscription は my_role==Subscriber でも末尾保存に到達する)
#[test]
fn send_ok_for_subscription_subscriber_responder_saves_largest_location_unconditionally() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
    };
    let (mut client, mut server) = establish_pair();
    // client=publisher-initiator が PUBLISH (PAUSED 省略 = unpaused)、
    // server=subscriber が REQUEST_OK で確立する
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            11,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server は my_role=Subscriber (non-initiator)、unpaused、largest_location 未保存
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .my_role,
        TrackRole::Subscriber
    );
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none()
    );
    // client=publisher-initiator が REQUEST_UPDATE (paused 変更なし) を送る
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server (subscriber, responder) が REQUEST_OK に LARGEST_OBJECT {12,8} を載せて応答する。
    // my_role==Subscriber 経路なので publisher gate の対象外、paused が変化しなくても
    // 従来どおり保存される。
    let mut req_ok_params = MessageParameters::new();
    req_ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 12,
            object: 8,
        },
    });
    server
        .send_request_ok(rid, req_ok_params, TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 12,
            object_id: 8,
        })
    );
}

/// publisher initiator が REQUEST_UPDATE_OK の LARGEST_OBJECT を受信しても保存しない
/// (draft-ietf-moq-transport-23 Appendix A.4 (Since draft-ietf-moq-transport-19): publisher の MUST retain 要件は削除された)
#[test]
fn initiator_publisher_ignores_largest_object_in_request_update_ok() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
    };
    let (mut client, mut server) = establish_pair();
    // client=publisher-initiator が PUBLISH し、server=subscriber が REQUEST_OK で確立する
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            11,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // client=publisher-initiator が REQUEST_UPDATE を送る
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server=subscriber-responder が LARGEST_OBJECT 付き REQUEST_OK を返す。
    // client=publisher-initiator 側では保存されない。
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 12,
            object: 8,
        },
    });
    server
        .send_request_ok(rid, ok_params, TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg2) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg2)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none(),
        "publisher initiator は REQUEST_UPDATE_OK の LARGEST_OBJECT を保存しないこと"
    );
}

/// 確立時に publisher 視点の Largest で相対フィルタが解決される
///
/// 配信済み {0, 0} / {0, 1} がある track への新規 SUBSCRIBE (NextObject) は
/// filter_start {0, 2} になる (先頭 {0, 0} ではなく履歴再送にならない)。
/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters): Largest Object は
/// publisher がメッセージを処理する視点で定義される。
#[test]
fn subscribe_establishment_resolves_relative_filter_with_publisher_largest() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    use shiguredo_moqt::stream::subgroup::SubgroupHeader;
    use shiguredo_moqt::stream::subgroup::SubgroupIdMode;
    let (mut client, mut server) = establish_pair();
    // 既存 subscription を確立する
    let rid1 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid1, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid1, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // {0, 0} / {0, 1} を配信済みにする
    let stream_id = DataStreamId(200);
    let header = SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid1, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(stream_id, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(stream_id, 1, None)
        .expect("テストフィクスチャの前提条件を満たす");
    // 新規 SUBSCRIBE (NextObject フィルタ付き)
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
    });
    let rid2 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg2) = take_send_request(&mut client);
    server
        .recv_request(sub_msg2)
        .expect("テストフィクスチャの前提条件を満たす");
    // SUBSCRIBE 受信後、SUBSCRIBE_OK を送る前に Largest Object を進める。
    server
        .send_subgroup_object(stream_id, 2, None)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid2)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        None,
        "SUBSCRIBE_OK を送るまではフィルタを確定しないこと"
    );
    server
        .send_subscribe_ok(rid2, 2, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK を送信できること");
    let (_, ok_msg2) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid2, ok_msg2)
        .expect("SUBSCRIBE_OK を受信できること");
    assert_eq!(
        server
            .subscription(rid2)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 0,
            object_id: 3,
        }),
        "SUBSCRIBE_OK 送信時の最新の Largest で解決されること"
    );
    assert_eq!(
        client
            .subscription(rid2)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 0,
            object_id: 3,
        }),
        "SUBSCRIBE_OK 受信時の Largest で subscriber も同じ値に解決すること"
    );
}

/// PUBLISH の相対 LOCATION_FILTER は、PUBLISH に載る最終 LARGEST_OBJECT で両端が解決する
///
/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters): 相対フィルタは確定メッセージの
/// Largest Object で 1 度だけ解決する。アプリ指定の LARGEST_OBJECT {5, 3} と
/// RelativeGroup{0} の PUBLISH では start が {6, 0} になる。LARGEST_OBJECT がなければ
/// Largest Object なしの {0, 0} になる。
#[test]
fn publish_relative_filter_resolves_with_final_largest() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
        PARAM_LOCATION_FILTER,
    };
    let (mut client, mut server) = establish_pair();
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
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            71,
            params,
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, publish) = take_send_request(&mut client);
    server
        .recv_request(publish)
        .expect("テストフィクスチャの前提条件を満たす");
    let expected = Location {
        group_id: 6,
        object_id: 0,
    };
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "PUBLISH 送信側はアプリ指定 LARGEST_OBJECT で解決すること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "PUBLISH 受信側も同じ LARGEST_OBJECT で解決すること"
    );

    let (mut client2, mut server2) = establish_pair();
    let mut params2 = MessageParameters::new();
    params2.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    let rid2 = client2
        .send_publish(
            ns(&[b"live"]),
            b"cam2".to_vec(),
            72,
            params2,
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, publish2) = take_send_request(&mut client2);
    server2
        .recv_request(publish2)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client2
            .subscription(rid2)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 0,
            object_id: 0,
        }),
        "LARGEST_OBJECT のない PUBLISH は Largest Object なしで解決すること"
    );
    assert_eq!(
        server2
            .subscription(rid2)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 0,
            object_id: 0,
        }),
        "受信側も同じ値に解決すること"
    );
}

/// LARGEST_OBJECT のない SUBSCRIBE_OK では相対フィルタを Largest Object なしで解決する
///
/// draft-ietf-moq-transport-23 §9.19.17: SUBSCRIBE_OK に LARGEST_OBJECT がなければ、
/// 相対フィルタは Largest Object なしで解決し、既存の largest_location を基準にしない。
#[test]
fn subscribe_ok_without_largest_resolves_relative_filter_from_origin() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    let (mut client, mut server) = establish_pair();
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, subscribe) = take_send_request(&mut client);
    server
        .recv_request(subscribe)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("テストフィクスチャの前提条件を満たす");
    let expected = Location {
        group_id: 0,
        object_id: 0,
    };
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "publisher は SUBSCRIBE_OK に LARGEST_OBJECT がなければ Largest Object なしで解決すること"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "subscriber も同じ値に解決すること"
    );
}
