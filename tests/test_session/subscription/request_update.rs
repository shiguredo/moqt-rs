//! REQUEST_UPDATE / REQUEST_OK / REQUEST_ERROR のテスト

use super::*;
use shiguredo_moqt::message_parameter::LocationFilter;

/// Client (subscriber) → Server (publisher) の SUBSCRIBE/OK 確立後に
/// REQUEST_UPDATE → REQUEST_OK のフルサイクルが両端で動作する
#[test]
fn request_update_full_cycle() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    recv_response_helper(&mut client, rid, ok_msg);

    // Client から REQUEST_UPDATE で PAUSED=1 (paused)
    let mut params = MessageParameters::new();
    params.push(shiguredo_moqt::message_parameter::MessageParameter {
        param_type: shiguredo_moqt::message_parameter::PARAM_PAUSED,
        value: shiguredo_moqt::message_parameter::MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17): REQUEST_UPDATE のパラメータは即座に適用されず、
    // pending_update_params に蓄積される。REQUEST_OK 応答後に paused が反映される。
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_parameters()
            .is_some()
    );

    // Server が REQUEST_OK 応答
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, reqok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "REQUEST_OK 応答後に PAUSED=1 が publisher 側へ反映されること"
    );
}

/// REQUEST_UPDATE は購読とは別の Request ID を消費し、peer はその ID を受理する
///
/// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID): REQUEST_UPDATE は Request ID を
/// 消費するメッセージとして列挙され、購読の Request ID の再利用は重複 Request ID の
/// MUST 違反になる。対象の購読は同じ bidi request stream 上で送ることで識別される。
/// 送信側は購読の Request ID の次の値から 2 ずつ採番し、受信側はそれを購読と一致しなくても
/// 受理しなければならない。
#[test]
fn request_update_consumes_new_request_id() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // 1 回目: 購読 (0) の次に採番される 2
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (stream_rid, upd1) = take_send_on_stream(&mut client);
    assert_eq!(
        stream_rid, rid,
        "REQUEST_UPDATE は購読の bidi request stream 上で送ること"
    );
    assert_eq!(
        request_update_request_id(&upd1),
        rid + 2,
        "REQUEST_UPDATE は購読とは別に新しい Request ID を採番すること"
    );
    server
        .recv_stream_message(rid, upd1)
        .expect("購読とは異なる Request ID の REQUEST_UPDATE を受理すること");
    assert_ne!(server.state(), SessionState::Closing);

    // 2 回目: さらに 2 進んだ 4
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd2) = take_send_on_stream(&mut client);
    assert_eq!(
        request_update_request_id(&upd2),
        rid + 4,
        "連続する REQUEST_UPDATE は 2 ずつ進めること"
    );
    server
        .recv_stream_message(rid, upd2)
        .expect("連続する REQUEST_UPDATE も受理すること");
    assert_ne!(server.state(), SessionState::Closing);
}

/// parity が送信側の規則に合わない Request ID の REQUEST_UPDATE は INVALID_REQUEST_ID で閉じる
///
/// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID): "If an endpoint receives a Request ID
/// where the least significant bit is incorrect for the sender, it MUST close the session with
/// INVALID_REQUEST_ID."
/// REQUEST_UPDATE も Request ID を消費するメッセージとして列挙されるため、この MUST の
/// 対象になる。client は偶数を採番するので、奇数を載せた REQUEST_UPDATE は parity 違反になる。
#[test]
fn request_update_with_wrong_parity_closes_session() {
    use shiguredo_moqt::error::SESSION_INVALID_REQUEST_ID;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // client (peer) の parity は偶数である。奇数の Request ID を載せると parity 違反になる。
    let err = server
        .recv_stream_message(
            rid,
            inject_request_update(rid + 1, MessageParameters::new()),
        )
        .expect_err("parity 違反の Request ID は拒否されること");
    assert_eq!(err.code, SESSION_INVALID_REQUEST_ID);
    assert_eq!(
        server.state(),
        SessionState::Closing,
        "parity 違反の Request ID でセッションが Closing に遷移すること"
    );
}

/// 使用済みの Request ID を再利用した REQUEST_UPDATE は INVALID_REQUEST_ID で閉じる
///
/// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID): 重複した Request ID の受信も
/// INVALID_REQUEST_ID でのセッションクローズ MUST の対象である。
/// REQUEST_UPDATE が購読の Request ID を再利用していた旧実装ではこの検証が無く、
/// draft 準拠の peer との間でセッションが閉じていた。
#[test]
fn request_update_with_duplicate_request_id_closes_session() {
    use shiguredo_moqt::error::SESSION_INVALID_REQUEST_ID;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // SUBSCRIBE が消費したものと同じ Request ID を REQUEST_UPDATE が再利用する
    let err = server
        .recv_stream_message(rid, inject_request_update(rid, MessageParameters::new()))
        .expect_err("使用済みの Request ID は拒否されること");
    assert_eq!(err.code, SESSION_INVALID_REQUEST_ID);
    assert_eq!(
        server.state(),
        SessionState::Closing,
        "重複した Request ID でセッションが Closing に遷移すること"
    );
}

/// GOAWAY 送信後でも既存 subscription への REQUEST_UPDATE は受理される
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY): "The GOAWAY message does not impact
/// subscription state." / "A subscriber SHOULD individually unsubscribe from each existing
/// subscription, while a publisher MAY reject new requests after sending a GOAWAY."
/// GOAWAY 送信側が拒否してよいのは新規 request であり、既存の bidi request stream 上を流れる
/// REQUEST_UPDATE は含まない。§9.5 (REQUEST_UPDATE) も受信側に REQUEST_OK / REQUEST_ERROR の
/// いずれか 1 つで応答することを MUST としているため、GOING_AWAY では拒否しない。
#[test]
fn request_update_after_goaway_is_accepted() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    recv_response_helper(&mut client, rid, ok_msg);

    // server が control GOAWAY を送信する。GOAWAY は subscription state に影響しない。
    server
        .send_goaway(Vec::new(), 0)
        .expect("GOAWAY の送信に成功すること");
    take_send_control(&mut server);

    // GOAWAY 後でも既存 subscription への REQUEST_UPDATE は受理され、アプリへ通知される
    server
        .recv_stream_message(
            rid,
            inject_request_update(rid + 2, MessageParameters::new()),
        )
        .expect("GOAWAY 後の既存 subscription への REQUEST_UPDATE は受理されること");
    assert_ne!(
        server.state(),
        SessionState::Closing,
        "GOAWAY 後の REQUEST_UPDATE でセッションを閉じないこと"
    );
    let mut saw_update = false;
    while let Some(event) = server.poll_event() {
        if let SessionEvent::RequestUpdateReceived { request_id, .. } = event {
            assert_eq!(request_id, rid);
            saw_update = true;
        }
    }
    assert!(
        saw_update,
        "GOAWAY 後の REQUEST_UPDATE もアプリへ通知されること"
    );
    // アプリは REQUEST_OK で応答できる (draft §9.5 (REQUEST_UPDATE) の MUST)
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_OK の送信に成功すること");
    let (_, msg) = take_send_on_stream(&mut server);
    assert!(
        matches!(msg, ControlMessage::RequestOk(_)),
        "REQUEST_UPDATE には REQUEST_OK で応答すること"
    );
}

/// REQUEST_UPDATE への REQUEST_OK で EXPIRES=0 が既存の期限をクリアする
#[test]
fn request_ok_with_expires_zero_clears_existing_expires() {
    // EXPIRES=0 は「期限なし」を意味し、REQUEST_UPDATE_OK 経路でも既存の期限を
    // None にクリアする。draft-ietf-moq-transport-23 §9.19.16
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 1, expires_params(300), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    recv_response_helper(&mut client, rid, ok_msg);
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .expires
            .is_some()
    );

    // Client から REQUEST_UPDATE (EXPIRES なし) を送信
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // Server が EXPIRES=0 を含む REQUEST_OK 応答
    server
        .send_request_ok(rid, expires_params(0), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, reqok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");

    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .expires
            .is_none()
    );
}

/// REQUEST_UPDATE への REQUEST_OK で LARGEST_OBJECT parameter が
/// subscription.largest_location に保存される (draft-ietf-moq-transport-23 §3.1 (Subscriptions) / draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter) / draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions))
#[test]
fn request_ok_largest_object_updates_largest_location() {
    use shiguredo_moqt::message::common::Location;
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
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location
            .is_none()
    );

    // Client から REQUEST_UPDATE を送る
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Server が REQUEST_OK に LARGEST_OBJECT を含めて応答
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 42,
            object: 7,
        },
    });
    server
        .send_request_ok(rid, params, TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, reqok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 42,
            object_id: 7,
        })
    );
}

/// REQUEST_OK に LARGEST_OBJECT が含まれない場合、既存の largest_location は変更されない
#[test]
fn request_ok_without_largest_object_leaves_largest_location() {
    use shiguredo_moqt::message::common::Location;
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
    // SUBSCRIBE_OK 側で largest_location をセット
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 5,
            object: 0,
        },
    });
    server
        .send_subscribe_ok(rid, 1, ok_params, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 5,
            object_id: 0,
        })
    );
    // REQUEST_UPDATE → REQUEST_OK (parameters 無し) で largest_location は保持される
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, reqok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 5,
            object_id: 0,
        })
    );
}

/// draft-ietf-moq-transport-23 §9.7 (SUBSCRIBE_OK) / §9.6 (SUBSCRIBE): SUBSCRIBE 初回応答は SUBSCRIBE_OK であり
/// REQUEST_OK ではない。Pending(Subscriber) 状態の subscription に対して peer が REQUEST_OK を送ってきたら
/// PROTOCOL_VIOLATION で session を閉じる。
#[test]
fn peer_request_ok_for_subscription_in_pending_subscriber_closes_session() {
    use shiguredo_moqt::message::RequestOk;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // client はまだ Pending(Subscriber) のまま (SUBSCRIBE_OK 未受信)。
    // SUBSCRIBE_OK ではなく不正に REQUEST_OK が飛んできたと仮定する。
    let reqok = ControlMessage::RequestOk(RequestOk {
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::new(),
    });
    let err = client.recv_stream_message(rid, reqok).unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_UNEXPECTED_MESSAGE),
        _ => unreachable!(),
    }
}

/// Pending(Publisher) 状態 (自側 PUBLISH 後、REQUEST_OK (publish context) 未受信) で peer が
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): REQUEST_OK が PUBLISH_OK を統合。Pending(Publisher) で REQUEST_OK を受信すると
/// Established に遷移する。
#[test]
fn peer_request_ok_for_subscription_in_pending_publisher_establishes() {
    use shiguredo_moqt::message::RequestOk;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            100,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let reqok = ControlMessage::RequestOk(RequestOk {
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::default(),
    });
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );
}

/// 自側が publisher responder で Pending(Subscriber) 状態のときに
/// REQUEST_OK を送ろうとすると PROTOCOL_VIOLATION。初回 SUBSCRIBE の成功応答は
/// SUBSCRIBE_OK を使うべきで、REQUEST_OK は REQUEST_UPDATE 専用。
#[test]
fn send_request_ok_for_subscription_in_pending_subscriber_errors() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK): subscriber responder は Pending(Publisher) 状態で REQUEST_OK を送信できる
/// (旧 PUBLISH_OK 相当)。Pending → Established に遷移する。
#[test]
fn send_request_ok_for_subscription_in_pending_publisher_establishes() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            200,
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
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );
}

/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) / draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions): REQUEST_UPDATE への REQUEST_ERROR は
/// Established から Terminated に遷移し、PUBLISH_DONE(UPDATE_FAILED) が
/// REQUEST_ERROR 直後に自動送信される
#[test]
fn send_request_error_for_subscription_in_established_transitions_to_terminated() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // 両端 Established
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );

    // Server が REQUEST_UPDATE 失敗応答として REQUEST_ERROR を送る
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    // Terminated に遷移していること
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // REQUEST_ERROR と PUBLISH_DONE(UPDATE_FAILED) の 2 つが SendOnStream に push される
    // REQUEST_ERROR には FIN が付かず、最終の PUBLISH_DONE に FIN が付く (§6.4.2.3 / §9.9)
    let mut events = Vec::new();
    while let Some(e) = server.poll_event() {
        if let SessionEvent::SendOnStream {
            request_id,
            message,
            fin,
        } = e
        {
            assert_eq!(request_id, rid);
            events.push((message, fin));
        }
    }
    assert_eq!(
        events.len(),
        2,
        "REQUEST_ERROR と PUBLISH_DONE が発行されること"
    );
    let (err_msg, err_fin) = &events[0];
    assert!(
        matches!(err_msg, ControlMessage::RequestError(_)),
        "最初の SendOnStream は REQUEST_ERROR であること"
    );
    assert!(
        !err_fin,
        "PUBLISH_DONE が続く REQUEST_ERROR には FIN が付かないこと"
    );
    let (done_msg, done_fin) = &events[1];
    assert!(done_fin, "最終の PUBLISH_DONE には FIN が付くこと");
    match done_msg {
        ControlMessage::PublishDone(done) => {
            // draft §9.5.1: status_code は UPDATE_FAILED (0x8)
            assert_eq!(
                done.status_code,
                shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED
            );
            // stream_count は published_stream_count (このテストでは 0)
            assert_eq!(done.stream_count, 0);
        }
        other => panic!("PUBLISH_DONE が期待されたが {other:?} を受け取った"),
    }
}

/// Established 状態で peer から REQUEST_ERROR (REQUEST_UPDATE 失敗応答) を受けると
/// subscription は Terminated に遷移し、RequestErrorReceived イベントが発行される。
///
/// draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management): "A subscriber
/// keeps subscription state until it cancels the request (see Section 6.4.2.3), or until receipt
/// of a PUBLISH_DONE or REQUEST_ERROR." により、REQUEST_UPDATE 失敗応答の REQUEST_ERROR も
/// subscription state を終える条件に該当する。
/// 遷移後の帰結として、`send_request_update` は Established 要求のためエラーを返し
/// (再 REQUEST_UPDATE の窓が閉じる)、`forget_subscription` で cleanup 可能になる。
#[test]
fn peer_request_error_for_subscription_in_established_transitions_to_terminated_and_emits_event() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // Client (initiator) が REQUEST_UPDATE を送る
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Server が REQUEST_ERROR で失敗応答
    server
        .send_request_error(
            rid,
            0x42,
            100,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, err_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, err_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // Client 側の subscription が Terminated に遷移していること (draft §3.1.2)
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // RequestErrorReceived イベントが発行されていること
    let mut seen = false;
    while let Some(e) = client.poll_event() {
        if let SessionEvent::RequestErrorReceived {
            request_id,
            error_code,
            retry_interval,
            reason,
            error_details,
        } = e
        {
            assert_eq!(request_id, rid);
            assert_eq!(error_code, 0x42);
            assert_eq!(retry_interval, 100);
            assert_eq!(reason.as_str(), "update failed");
            assert!(
                error_details.is_empty(),
                "Error Detail の無い REQUEST_ERROR は空の Error Details になること"
            );
            seen = true;
        }
    }
    assert!(seen, "RequestErrorReceived イベントが期待された");

    // 遷移後の再 REQUEST_UPDATE は Established 要求でエラーを返すこと (窓の解消)
    let err = client
        .send_request_update(rid, MessageParameters::new())
        .expect_err("Terminated 遷移後の send_request_update は失敗するはず");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // Terminated かつ publish_done=None なので forget_subscription で cleanup 可能
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
    assert!(client.forget_subscription(rid).is_some());
}

/// REQUEST_UPDATE 失敗応答の REQUEST_ERROR で Terminated に遷移した後、publisher が
/// draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions) の MUST に基づいて送る
/// PUBLISH_DONE(UPDATE_FAILED) を subscriber 側が受理し、`PublishDoneReceived` イベントを
/// 発行してセッションを fail しないこと。
#[test]
fn subscription_terminated_by_peer_request_error_accepts_subsequent_publish_done() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // Client → REQUEST_UPDATE → Server が REQUEST_ERROR
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_ERROR と PUBLISH_DONE(UPDATE_FAILED) を順に client に配送
    let (_, err_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, err_msg)
        .expect("REQUEST_ERROR 受信は成功するはず");
    // Terminated に遷移済み・ publish_done は未記録
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );

    let (_, done_msg) = take_send_on_stream(&mut server);
    // draft-ietf-moq-transport-23 §9.5.1 の MUST で publisher が送る後続 PUBLISH_DONE を
    // Terminated 状態でも受理し、セッションを fail させないこと
    client
        .recv_stream_message(rid, done_msg)
        .expect("Terminated + publish_done=None の PUBLISH_DONE は受理されるはず");
    // PublishDoneReceived イベントが発行されていること
    let mut seen_publish_done = false;
    while let Some(e) = client.poll_event() {
        if let SessionEvent::PublishDoneReceived {
            request_id,
            status_code,
            ..
        } = e
        {
            assert_eq!(request_id, rid);
            assert_eq!(
                status_code,
                shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED
            );
            seen_publish_done = true;
        }
    }
    assert!(
        seen_publish_done,
        "PublishDoneReceived イベントが期待された"
    );

    // 重複 PUBLISH_DONE (publish_done が Some になった Terminated 状態) は
    // 従来どおり PROTOCOL_VIOLATION で拒否され、セッションが Closing に遷移すること。
    // これにより、`handle_peer_publish_done` の Terminated 受理条件が
    // 「publish_done が None」に限定されている境界が壊れていないことを検証する。
    let duplicate_done = ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
        status_code: shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED,
        stream_count: 0,
        reason: shiguredo_moqt::message::ReasonPhrase::new("")
            .expect("テストフィクスチャの前提条件を満たす"),
    });
    let err = client
        .recv_stream_message(rid, duplicate_done)
        .expect_err("重複 PUBLISH_DONE は PROTOCOL_VIOLATION になること");
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert!(matches!(
        client.state(),
        SessionState::Closing | SessionState::Closed
    ));
}

/// REQUEST_UPDATE 失敗応答で Terminated に遷移した subscription に、
/// (a) 遷移前に開かれた既存 subgroup stream があり、その後に (b) publisher が §9.5.1 の
/// MUST に基づいて送る PUBLISH_DONE(UPDATE_FAILED) を受理する経路で、既存 stream の
/// FIN 受信後に `forget_subscription` が可能になることを検証する。
///
/// Terminated + publish_done=None の窓に既存 subgroup stream が残っているとき、
/// stream 終端での計数デクリメント漏れがあると
/// `cleanup_ready` が永久に false のまま張り付き subscription がリークする。
#[test]
fn subscription_terminated_by_peer_request_error_forgets_after_stream_fin_and_publish_done() {
    let (mut client, mut server) = establish_pair();
    // client (subscriber) → server (publisher) の方向
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let track_alias = 700;
    server
        .send_subscribe_ok(
            rid,
            track_alias,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // client 側で既存 subgroup stream を 1 本開いておく
    let stream_id = DataStreamId(31);
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    let header = SubgroupHeader {
        track_alias,
        group_id: 3,
        subgroup_id: SubgroupIdMode::Explicit(7),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("SUBGROUP_HEADER の受信に成功すること"),
        TrackDataAcceptance::Accepted
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .incoming_subgroup_count,
        1
    );

    // client → REQUEST_UPDATE → server が REQUEST_ERROR
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, err_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, err_msg)
        .expect("REQUEST_ERROR 受信は成功するはず");
    // Terminated + publish_done=None の窓では REQUEST_ERROR 受信で subscription が残る
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が残ること")
            .state,
        SubscriptionState::Terminated
    );

    // 既存 stream にキャンセル由来 Terminated の subscription へ届いた object は、
    // stream を Subgroup variant のまま候補評価で Discarded として吸収する
    // (Discarded variant への置き換えは行わず、subscription スコープの状態も更新しない)。
    // open_incoming_subgroup_count は object 受信では変更せず、stream 終端で戻す。
    let obj = DecodedSubgroupObject {
        object_id: 0,
        payload_length: 1,
        status: None,
        properties_bytes: None,
    };
    assert_eq!(
        client
            .recv_subgroup_object(stream_id, &obj)
            .expect("キャンセル由来 Terminated への object は no-op で吸収されること"),
        TrackDataAcceptance::Discarded,
        "キャンセル由来 Terminated への object は候補評価で Discarded として吸収されること"
    );

    // 既存 stream の FIN。キャンセル由来 Terminated の所有者の stream は帰属実績が
    // 無いため no-op 吸収経路で open_incoming_subgroup_count を戻す。
    // デクリメント漏れがあると cleanup_ready が永久に false になる。
    // 最終の cleanup_ready 成立自体が計数の裏付けになるためここでは検証しない
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("キャンセル由来 Terminated の FIN は no-op で吸収されること");

    // publisher が続けて送る PUBLISH_DONE(UPDATE_FAILED)
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("Terminated + publish_done=None の PUBLISH_DONE は受理されるはず");

    // drain timer を 0 に張ってから tick して満了させ、cleanup_ready を true にする
    // (delivery timeout が未設定なら drain_timeout_ms=0 になり即満了)
    client.tick(1);
    // stream 終端で計数が 0、PUBLISH_DONE 受信で drain 開始・満了で cleanup_ready
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
    assert!(client.forget_subscription(rid).is_some());
}

/// Established で REQUEST_ERROR を送ると PUBLISH_DONE(UPDATE_FAILED) が自動送信され、
/// 後続の手動 send_publish_done は Terminated 状態のため失敗する
/// (draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions))。
#[test]
fn publish_done_auto_sent_after_request_error_in_established() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // Client → REQUEST_UPDATE → Server が REQUEST_ERROR
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // send_request_error により Terminated に遷移していること
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // REQUEST_ERROR と PUBLISH_DONE(UPDATE_FAILED) が自動送信されていること
    let (_, err_msg) = take_send_on_stream(&mut server);
    assert!(
        matches!(err_msg, ControlMessage::RequestError(_)),
        "最初の SendOnStream は REQUEST_ERROR であること"
    );
    let (_, done_msg) = take_send_on_stream(&mut server);
    match done_msg {
        ControlMessage::PublishDone(done) => {
            assert_eq!(
                done.status_code,
                shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED
            );
        }
        other => panic!("PUBLISH_DONE が期待されたが {other:?} を受け取った"),
    }
    // 後続の手動 send_publish_done は Terminated 状態のため失敗する
    let err = server
        .send_publish_done(
            rid,
            0x06,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update_failed")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// `Terminated` 状態の subscription への `send_subgroup_object` が
/// `Err(SESSION_PROTOCOL_VIOLATION)` を返し、内部状態を汚染しないこと
///
/// draft-ietf-moq-transport-23 §3.1.2 (Subscription State Management):
/// "Objects MUST NOT be sent for requests that end with an error." REQUEST_UPDATE 失敗応答として
/// `send_request_error` を送ると subscription は `Terminated` に遷移するが、outgoing stream は
/// `forget_subscription` まで `data_streams.outgoing` に残るため、`Terminated` 後の送信を
/// `send_subgroup_header` と同じエラー種別・メッセージの Established 検証で拒否する。
/// `SubgroupIdMode::FirstObjectId` で stream を開いてから拒否された送信を行い、
/// REQUEST_UPDATE 失敗応答で open 中の outgoing subgroup stream がある場合、PUBLISH_DONE
/// が保留され、全 stream 終端後に自動送信されること
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "A sender MUST NOT send PUBLISH_DONE
/// until it has closed all streams it will ever open, and has no further datagrams to send,
/// for a subscription." (§3.1.2 も同旨)。§9.5.1 の MUST (REQUEST_UPDATE 失敗時、publisher
/// は PUBLISH_DONE (UPDATE_FAILED) を送る) と両立させるため、open 中の outgoing subgroup
/// stream がある間は push を保留し (`pending_publish_done`)、全 stream 終端後に自動送信
/// する。Terminated 後の `send_subgroup_object` 拒否 + 内部状態非汚染 (検証位置が
/// FirstObjectId 解決より後へ後退した場合の回帰防御) も併せて検証する。
/// PUBLISH_DONE の stream_count 検証は、stream が「閉じた後 (push 時)」のケースであり、
/// 「open のまま (保留)」のケースを扱う `pending_publish_done_discarded_on_forget_subscription`
/// とは対象が異なる (published_count はどちらのケースでも同じ 1)。
#[test]
fn send_subgroup_object_to_terminated_subscription_rejected() {
    use shiguredo_moqt::message::ReasonPhrase;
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // FirstObjectId モードで outgoing stream を開く
    let stream_id = DataStreamId(160);
    let header = SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .published_count,
        1
    );

    // Client → REQUEST_UPDATE → Server が REQUEST_ERROR (失敗応答) → Terminated
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x42,
            0,
            ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated,
        "REQUEST_UPDATE 失敗応答で subscription が Terminated に遷移すること"
    );
    // 保留確認: REQUEST_ERROR のみ push され、PUBLISH_DONE は保留される (open stream があるため)
    let (_, err_msg) = take_send_on_stream(&mut server);
    assert!(matches!(err_msg, ControlMessage::RequestError(_)));
    let mut done_pushed = false;
    while let Some(ev) = server.poll_event() {
        if matches!(
            ev,
            SessionEvent::SendOnStream {
                message: ControlMessage::PublishDone(_),
                ..
            }
        ) {
            done_pushed = true;
        }
    }
    assert!(
        !done_pushed,
        "open stream がある間は PUBLISH_DONE が保留されること (§9.9 の MUST NOT)"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done,
        Some(1),
        "保留情報に stream_count (published_count=1) が記録されること"
    );

    // 拒否確認 (stream が残っているうちに行う。forget_subscription を呼ぶと stream が
    // 除去され偽陽性になるため)
    let err = server
        .send_subgroup_object(stream_id, 5, None)
        .expect_err("Terminated 状態の subscription への送信は拒否されること");
    let err = err.as_session_error().expect("SessionError が得られること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        err.reason, "outgoing subgroup stream requires Established subscription",
        "send_subgroup_header と同じエラー文言であること"
    );
    // FirstObjectId 解決が実行されていないこと (検証位置の回帰防御)
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .published_count,
        1,
        "拒否された送信で published_count が増えないこと"
    );
    // largest_received_location が更新されていないこと
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_received_location,
        None,
        "拒否された送信で largest_received_location が更新されないこと"
    );
    // stream はまだ残っている (forget 前)
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .published_count,
        1,
        "拒否後も stream は残っていること"
    );
    // ローカル API の検証拒否なのでセッションは closing しない
    assert_ne!(
        server.state(),
        SessionState::Closing,
        "ローカル検証の拒否でセッションが閉じないこと"
    );

    // stream 終端 (FIN) → 保留していた PUBLISH_DONE (UPDATE_FAILED) が自動 push される
    server
        .send_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    // 保留していた PUBLISH_DONE は送信方向の終端として 1 通だけ積まれる
    let (_, done_msg, done_fin) = take_send_on_stream_with_fin(&mut server);
    assert!(
        done_fin,
        "最後の outgoing data stream の終端で PUBLISH_DONE と同時に送信方向を閉じること"
    );
    match done_msg {
        ControlMessage::PublishDone(done) => {
            assert_eq!(
                done.status_code,
                shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED,
                "全 stream 終端後に PUBLISH_DONE(UPDATE_FAILED) が自動送信されること"
            );
            assert_eq!(
                done.stream_count, 1,
                "この subscription のために開いた subgroup stream が 1 本 (published_count=1) であること"
            );
        }
        other => panic!("PUBLISH_DONE が期待されたが {other:?} を受け取った"),
    }
    // 保留情報が push と同時にクリアされること (二重 push の回帰ガード)
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done,
        None,
        "push と同時に保留情報がクリアされること"
    );
    // 追加の PublishDone push がないこと
    let mut extra_push = false;
    while let Some(ev) = server.poll_event() {
        if matches!(
            ev,
            SessionEvent::SendOnStream {
                message: ControlMessage::PublishDone(_),
                ..
            }
        ) {
            extra_push = true;
        }
    }
    assert!(
        !extra_push,
        "保留情報クリア後は追加の PUBLISH_DONE が push されないこと"
    );
}

/// Established publisher の SUBSCRIBE を確立し、FirstObjectId モードの open outgoing subgroup
/// stream を group ごとに 1 本開く
///
/// 返り値は (subscriber, publisher, request_id, stream_ids)。REQUEST_UPDATE は未送信で、
/// 保留 PUBLISH_DONE もまだ発生していない。object は送らないため、delivery timeout を
/// 検証する場合は呼び出し元が `tick` してから object を送る。
fn establish_publisher_with_open_subgroups(
    group_ids: &[u64],
    params: MessageParameters,
) -> (Session, Session, u64, Vec<DataStreamId>) {
    let (client, mut server, rid) = establish_subscribe_track_with_params(1, params);

    // FirstObjectId モードで outgoing subgroup stream を開く。
    // stream id は本ファイル専用の帯 (170 番台) を使い、request stream と衝突させない
    let stream_ids: Vec<DataStreamId> = group_ids
        .iter()
        .enumerate()
        .map(|(index, group_id)| {
            let stream_id = DataStreamId(170 + index as u64);
            let header = SubgroupHeader {
                track_alias: 1,
                group_id: *group_id,
                subgroup_id: SubgroupIdMode::FirstObjectId,
                publisher_priority: Some(128),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            };
            server
                .send_subgroup_header(stream_id, rid, &header)
                .expect("テストフィクスチャの前提条件を満たす");
            stream_id
        })
        .collect();

    (client, server, rid, stream_ids)
}

/// イベント列に含まれる PUBLISH_DONE の送信イベント数を数える
fn count_publish_done(events: &[SessionEvent]) -> usize {
    events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                SessionEvent::SendOnStream {
                    message: ControlMessage::PublishDone(_),
                    ..
                }
            )
        })
        .count()
}

/// イベント列に PUBLISH_DONE の送信イベントが含まれるか
fn has_publish_done(events: &[SessionEvent]) -> bool {
    count_publish_done(events) > 0
}

/// REQUEST_UPDATE を送り、REQUEST_ERROR (失敗応答) で subscription を Terminated にして
/// PUBLISH_DONE を保留させる
///
/// open 中の outgoing stream が残っているため PUBLISH_DONE は送出されず (§9.9 の MUST NOT)、
/// `pending_publish_done` に記録されることを確認する。
fn fail_request_update(client: &mut Session, server: &mut Session, rid: u64) {
    use shiguredo_moqt::message::ReasonPhrase;
    // client → REQUEST_UPDATE → server が REQUEST_ERROR (失敗応答) → Terminated + 保留
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x42,
            0,
            ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let events = drain_events(server);
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            SessionEvent::SendOnStream {
                message: ControlMessage::RequestError(_),
                ..
            }
        )),
        "REQUEST_ERROR が送信されていること: {events:?}"
    );
    assert!(
        !has_publish_done(&events),
        "open stream がある間は PUBLISH_DONE が保留されること (§9.9 の MUST NOT): {events:?}"
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done
            .is_some(),
        "保留情報が記録されること"
    );
}

/// Established publisher の SUBSCRIBE を確立し、指定 group の open outgoing subgroup stream を
/// 開いたうえで REQUEST_UPDATE 失敗応答により PUBLISH_DONE を保留させる
///
/// 返り値は (publisher, request_id, stream_ids)。REQUEST_ERROR は消費済みで、PUBLISH_DONE は
/// `pending_publish_done` に保留されたままになっている。
fn establish_publisher_with_pending_publish_done(
    group_ids: &[u64],
) -> (Session, u64, Vec<DataStreamId>) {
    let (mut client, mut server, rid, stream_ids) =
        establish_publisher_with_open_subgroups(group_ids, MessageParameters::new());
    fail_request_update(&mut client, &mut server, rid);
    (server, rid, stream_ids)
}

/// `send_data_stream_closed(Reset)` で最後の outgoing stream を閉じると、保留 PUBLISH_DONE が
/// 1 回だけ自動送信される
///
/// draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions): "When a REQUEST_UPDATE is
/// unsuccessful, the publisher MUST also terminate the subscription by sending a PUBLISH_DONE
/// with error code UPDATE_FAILED." I/O 層が先に stream を reset して通知する経路でも MUST を果たす。
#[test]
fn pending_publish_done_flushed_on_data_stream_closed_reset() {
    let (mut server, rid, stream_ids) = establish_publisher_with_pending_publish_done(&[0]);
    let stream_id = stream_ids[0];

    let error_code = DataStreamResetReason::Cancelled.error_code();
    server
        .send_data_stream_closed(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(error_code),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");

    let events = drain_events(&mut server);
    let done_count = count_publish_done(&events);
    assert_eq!(
        done_count, 1,
        "Reset で最後の outgoing stream を閉じた後に PUBLISH_DONE が 1 回だけ送信されること"
    );
    assert!(
        matches!(
            events.last(),
            Some(SessionEvent::SendOnStream {
                message: ControlMessage::PublishDone(done),
                fin: true,
                ..
            }) if done.status_code == shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED
        ),
        "最後のイベントが PUBLISH_DONE(UPDATE_FAILED, fin 付き) であること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done,
        None,
        "送信後に保留情報が残らないこと"
    );
}

/// `send_data_stream_closed(Reset)` で PUBLISH_DONE を flush した後でも、後着の
/// STOP_SENDING を保持情報から吸収して再オープン禁止を記録する
///
/// I/O 層が STOP_SENDING の観測を終端通知より先に渡す順序は保証されない。アプリが
/// cancel を検知して `send_data_stream_closed(Reset)` を先に呼ぶと、保留 PUBLISH_DONE の
/// flush (§9.5.1 の MUST) はその時点で完了するが、STOP_SENDING の観測は後から届きうる。
/// Session は終端時に保持した識別情報
/// (`DataStreamState::terminated_outgoing_subgroups`) から停止エントリを記録し、
/// 未知 stream の `SESSION_PROTOCOL_VIOLATION` にしない。
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams)。
#[test]
fn late_stop_sending_after_publish_done_flush_is_absorbed() {
    let (mut server, rid, stream_ids) = establish_publisher_with_pending_publish_done(&[0]);
    let stream_id = stream_ids[0];
    let error_code = DataStreamResetReason::Cancelled.error_code();
    server
        .send_data_stream_closed(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(error_code),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        count_publish_done(&drain_events(&mut server)),
        1,
        "終端通知で保留 PUBLISH_DONE が flush されること"
    );

    // 後着の STOP_SENDING。終端通知が先でも保持情報から停止エントリを記録する
    server
        .recv_data_stream_stop_sending(stream_id, Some(error_code))
        .expect("終端済み stream への後着 STOP_SENDING は Ok で吸収されること");
    assert_eq!(
        server.state(),
        SessionState::Established,
        "後着の STOP_SENDING でセッションを閉じないこと"
    );
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, 1, 0, None),
        Some(Some(error_code)),
        "保持情報から FirstObjectId の停止エントリを記録すること"
    );
    assert!(
        server.outgoing_subgroup_reopen_blocked(1, 0, None),
        "後着の STOP_SENDING でも再オープン禁止が記録されること"
    );
}

/// open 中の outgoing stream が残っている間は `send_data_stream_closed(Reset)` でも
/// PUBLISH_DONE を送らず、最後の 1 本を閉じたときに 1 回だけ送る
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "A sender MUST NOT send PUBLISH_DONE
/// until it has closed all streams it will ever open, and has no further datagrams to send,
/// for a subscription."
#[test]
fn pending_publish_done_flushed_once_after_last_stream_reset() {
    let (mut server, rid, stream_ids) = establish_publisher_with_pending_publish_done(&[0, 1]);
    assert_eq!(stream_ids.len(), 2);
    let error_code = DataStreamResetReason::Cancelled.error_code();

    // 1 本目を閉じても、まだ open が残るため PUBLISH_DONE は送られない
    server
        .send_data_stream_closed(
            stream_ids[0],
            RequestStreamEnd::Reset {
                error_code: Some(error_code),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let events = drain_events(&mut server);
    assert!(
        !has_publish_done(&events),
        "open 中の stream が残っている間は PUBLISH_DONE を送らないこと (§9.9 の MUST NOT): {events:?}"
    );
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done
            .is_some(),
        "open 中の stream が残っている間は保留情報が残ること"
    );

    // 最後の 1 本を閉じると 1 回だけ送られる
    server
        .send_data_stream_closed(
            stream_ids[1],
            RequestStreamEnd::Reset {
                error_code: Some(error_code),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let done_count = count_publish_done(&drain_events(&mut server));
    assert_eq!(done_count, 1, "全 stream 終端後に 1 回だけ送られること");
}

/// `reset_outgoing_data_stream` / `reset_outgoing_data_stream_at` 経由では、保留
/// PUBLISH_DONE がある場合もイベント順が `ResetDataStream` → PUBLISH_DONE のままである
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE) の MUST NOT により、RESET_STREAM を
/// 送る前に PUBLISH_DONE を送ってはならない。`reset_outgoing_data_stream_at` は
/// `reliable_size` 付きの RESET_STREAM_AT を指定する経路で、イベントにもそれが乗る。
///
/// 本テストは修正前から通る回帰ガードであり、`reset_outgoing_data_stream_at_with_code` が
/// `ResetDataStream` を push してから flush する順序を固定する。
#[test]
fn reset_outgoing_data_stream_keeps_reset_before_publish_done() {
    let (mut server, rid, stream_ids) = establish_publisher_with_pending_publish_done(&[0, 1]);

    // reliable_size 付きの `_at` 経路。まだ 1 本残るため PUBLISH_DONE は保留のまま
    server
        .reset_outgoing_data_stream_at(stream_ids[0], DataStreamResetReason::Cancelled, Some(0))
        .expect("テストフィクスチャの前提条件を満たす");
    let events = drain_events(&mut server);
    assert_eq!(
        events.iter().find_map(|ev| match ev {
            SessionEvent::ResetDataStream {
                stream_id,
                reliable_size,
                ..
            } => Some((*stream_id, *reliable_size)),
            _ => None,
        }),
        Some((stream_ids[0], Some(0))),
        "`_at` の reliable_size がイベントにそのまま乗ること: {events:?}"
    );
    assert!(
        !has_publish_done(&events),
        "open 中の stream が残っている間は PUBLISH_DONE を送らないこと: {events:?}"
    );

    // 最後の 1 本を通常の reset で閉じると、ResetDataStream → PUBLISH_DONE の順で発行される
    server
        .reset_outgoing_data_stream(stream_ids[1], DataStreamResetReason::Cancelled)
        .expect("テストフィクスチャの前提条件を満たす");

    let events = drain_events(&mut server);
    assert_eq!(
        events.iter().find_map(|ev| match ev {
            SessionEvent::ResetDataStream {
                stream_id,
                reliable_size,
                ..
            } => Some((*stream_id, *reliable_size)),
            _ => None,
        }),
        Some((stream_ids[1], None)),
        "通常の reset は reliable_size なしでイベントに乗ること: {events:?}"
    );
    let reset_index = events
        .iter()
        .position(|ev| matches!(ev, SessionEvent::ResetDataStream { .. }))
        .expect("ResetDataStream が発行されること");
    let done_index = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                SessionEvent::SendOnStream {
                    message: ControlMessage::PublishDone(_),
                    ..
                }
            )
        })
        .expect("PUBLISH_DONE が発行されること");
    assert!(
        reset_index < done_index,
        "イベント順が ResetDataStream → PUBLISH_DONE であること: {events:?}"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done,
        None,
        "送信後に保留情報が残らないこと"
    );
}

/// delivery timeout の tick 経路でも、I/O 層が `send_data_stream_closed(Reset)` を呼んだ
/// 時点で flush 条件を満たせば PUBLISH_DONE が 1 回だけ送られる
///
/// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability) の DELIVERY_TIMEOUT で
/// Session が `ResetDataStream` を発行した後、I/O 層がワイヤ RESET_STREAM を送って
/// `send_data_stream_closed(Reset)` を呼ぶ契約である (§9.5.1 の MUST を果たす)。
#[test]
fn pending_publish_done_flushed_after_delivery_timeout_reset() {
    // OBJECT_DELIVERY_TIMEOUT を 10ms にして確実に timeout させる
    let (mut client, mut server, rid, stream_ids) =
        establish_publisher_with_open_subgroups(&[0], delivery_timeout_params(10));
    let stream_id = stream_ids[0];

    // object 提供完了時刻の追跡開始点を作ってから object を送る
    client.tick(1_000);
    server.tick(1_000);
    server
        .send_subgroup_object(stream_id, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");

    // REQUEST_UPDATE 失敗応答で PUBLISH_DONE を保留させる
    fail_request_update(&mut client, &mut server, rid);

    // delivery timeout を発火させ、Session が ResetDataStream を発行する
    server.tick(1_100); // 経過 100ms >= timeout 10ms
    let events = drain_events(&mut server);
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, SessionEvent::ResetDataStream { .. })),
        "delivery timeout で ResetDataStream が発行されること: {events:?}"
    );
    assert!(
        !has_publish_done(&events),
        "tick の時点では stream が session 追跡に残るため PUBLISH_DONE を送らないこと: {events:?}"
    );

    // I/O 層がワイヤ RESET_STREAM を送った後に通知すると、PUBLISH_DONE が 1 回だけ送られる
    server
        .send_data_stream_closed(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(DataStreamResetReason::DeliveryTimeout.error_code()),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let done_count = count_publish_done(&drain_events(&mut server));
    assert_eq!(
        done_count, 1,
        "tick 経路でも I/O 層の終端通知後に PUBLISH_DONE が 1 回だけ送られること"
    );
}

/// REQUEST_UPDATE 失敗応答で subscription が Terminated になるとき、open 中の fill fetch
/// stream は同時に reset されるため、fill stream が保留 PUBLISH_DONE の flush を妨げない
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): "When the
/// subscription is cancelled, the publisher MUST reset any open fill fetch streams." この reset が
/// Terminated への遷移と同じ箇所 (`send_err_for_subscription`) で先に行われるため、
/// `send_request_error` の保留判定 (`has_open_outgoing_data_streams_for_request`) に fill fetch
/// stream は残らない。よって保留中に open であり続ける stream は subgroup stream だけになり、
/// fill 側の終端通知 (`send_fetch_data_stream_closed`) に flush を足す必要はない。
///
/// 本テストは修正前から通る回帰ガードであり、`src/session/data.rs` の
/// `maybe_flush_pending_publish_done` の doc が依拠する前提 (Terminated 遷移時に fill fetch
/// stream が先に除去される) を固定する。不具合修正そのものを固定するのは
/// `pending_publish_done_flushed_on_data_stream_closed_reset` など subgroup 経路のテストである。
#[test]
fn request_error_resets_open_fill_streams_before_publish_done() {
    use shiguredo_moqt::message::ReasonPhrase;
    let (mut client, mut server, rid) = establish_subscribe_track(1);
    // subgroup stream は開かず、fill fetch stream だけを open にする。
    // stream id は本ファイル専用の帯 (190 番台) を使い、subgroup 用の 170 番台と衝突させない
    let fill_stream_id = DataStreamId(190);
    server
        .send_fill_fetch_header(fill_stream_id, rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server.open_outgoing_fill_stream_count(rid),
        1,
        "fill fetch stream が open として計上されること"
    );

    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x42,
            0,
            ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    let events = drain_events(&mut server);
    assert_eq!(
        server.open_outgoing_fill_stream_count(rid),
        0,
        "Terminated への遷移と同時に fill fetch stream が open 集合から除去されること"
    );
    // fill の reset が PUBLISH_DONE より先に発行される (§9.9 の MUST NOT を満たす)
    let reset_index = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                SessionEvent::ResetDataStream { stream_id, .. } if *stream_id == fill_stream_id
            )
        })
        .expect("fill fetch stream の ResetDataStream が発行されること");
    let done_index = events
        .iter()
        .position(|ev| {
            matches!(
                ev,
                SessionEvent::SendOnStream {
                    message: ControlMessage::PublishDone(_),
                    ..
                }
            )
        })
        .expect("PUBLISH_DONE が発行されること");
    assert!(
        reset_index < done_index,
        "イベント順が ResetDataStream → PUBLISH_DONE であること: {events:?}"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done,
        None,
        "fill stream は保留の妨げにならず、保留されずに送信されること"
    );
}

/// アプリが stream を閉じないまま `forget_subscription` を呼んだ場合、保留中の
/// PUBLISH_DONE が push されずに破棄されること
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "A sender MUST NOT send PUBLISH_DONE
/// until it has closed all streams it will ever open..." の MUST NOT により、stream が
/// 閉じるまで PUBLISH_DONE を送れない。stream を閉じないまま subscription を破棄した
/// 場合は、§9.5.1 の MUST (REQUEST_UPDATE 失敗時、publisher は PUBLISH_DONE (UPDATE_FAILED)
/// を送る) が果たせない帰結として、保留中の PUBLISH_DONE も push されずに破棄される。
#[test]
fn pending_publish_done_discarded_on_forget_subscription() {
    use shiguredo_moqt::message::ReasonPhrase;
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // FirstObjectId モードで outgoing stream を開く
    let stream_id = DataStreamId(161);
    let header = SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // Client → REQUEST_UPDATE → Server が REQUEST_ERROR (失敗応答) → Terminated (保留)
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x42,
            0,
            ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, err_msg) = take_send_on_stream(&mut server);
    assert!(matches!(err_msg, ControlMessage::RequestError(_)));
    // 保留が記録されていること
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_publish_done,
        Some(1),
        "REQUEST_UPDATE 失敗応答で PUBLISH_DONE が保留されること"
    );
    // stream を閉じないまま forget_subscription を呼ぶと、保留中の PUBLISH_DONE は
    // push されずに破棄される
    let sub = server
        .forget_subscription(rid)
        .expect("Terminated な subscription は forget できること");
    assert_eq!(
        sub.pending_publish_done, None,
        "forget した subscription の保留情報は破棄されること"
    );
    // PublishDone が push されていないこと
    let mut done_pushed = false;
    while let Some(ev) = server.poll_event() {
        if matches!(
            ev,
            SessionEvent::SendOnStream {
                message: ControlMessage::PublishDone(_),
                ..
            }
        ) {
            done_pushed = true;
        }
    }
    assert!(
        !done_pushed,
        "stream 未終端のままの forget では保留 PUBLISH_DONE が push されないこと"
    );
}

/// PUBLISH 経路: publisher (client) が REQUEST_UPDATE 失敗応答として REQUEST_ERROR を送ると、
/// PUBLISH_DONE(UPDATE_FAILED) が REQUEST_ERROR 直後に自動送信される
/// (draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions))
#[test]
fn send_request_error_for_publish_path_in_established_sends_publish_done() {
    let (mut client, mut server) = establish_pair();
    // Client が publisher として PUBLISH 送信
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam1".to_vec(),
            111,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Server (subscriber) が REQUEST_OK で確立
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );

    // Server (subscriber) が REQUEST_UPDATE を送信
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // Client (publisher) が REQUEST_ERROR で失敗応答
    client
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // Terminated に遷移していること
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // ワイヤ順序: REQUEST_ERROR → PUBLISH_DONE(UPDATE_FAILED)
    let (_, err_msg) = take_send_on_stream(&mut client);
    assert!(
        matches!(err_msg, ControlMessage::RequestError(_)),
        "最初の SendOnStream は REQUEST_ERROR であること"
    );
    let (_, done_msg) = take_send_on_stream(&mut client);
    match done_msg {
        ControlMessage::PublishDone(done) => {
            assert_eq!(
                done.status_code,
                shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED
            );
            // subgroup stream を開いていないので stream_count は 0
            assert_eq!(done.stream_count, 0);
        }
        other => panic!("PUBLISH_DONE が期待されたが {other:?} を受け取った"),
    }
}

/// published_stream_count > 0 の場合、PUBLISH_DONE(UPDATE_FAILED) の stream_count に
/// publisher が実際に開いた stream 数が反映される
/// (draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions) / §9.9 (PUBLISH_DONE))
#[test]
fn send_request_error_in_established_with_open_streams_uses_published_stream_count() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // publisher (server) が subgroup stream を 1 本開いて閉じる
    let header = SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    let stream_id = DataStreamId(100);
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .published_count,
        1
    );

    // Client → REQUEST_UPDATE → Server が REQUEST_ERROR
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // Terminated に遷移していること
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // REQUEST_ERROR → PUBLISH_DONE(UPDATE_FAILED, stream_count=1) の順
    let (_, err_msg) = take_send_on_stream(&mut server);
    assert!(
        matches!(err_msg, ControlMessage::RequestError(_)),
        "最初の SendOnStream は REQUEST_ERROR であること"
    );
    let (_, done_msg) = take_send_on_stream(&mut server);
    match done_msg {
        ControlMessage::PublishDone(done) => {
            assert_eq!(
                done.status_code,
                shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED
            );
            // 開いた subgroup stream は 1 本なので stream_count は 1
            assert_eq!(done.stream_count, 1);
        }
        other => panic!("PUBLISH_DONE が期待されたが {other:?} を受け取った"),
    }
}

/// 非回帰: Pending 状態での REQUEST_ERROR 送信は Terminated に遷移するが
/// PUBLISH_DONE は送信されない (初回 request 失敗応答のため)
#[test]
fn send_request_error_for_subscription_in_pending_does_not_send_publish_done() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Server はまだ Pending (SUBSCRIBE_OK 未送信)

    // Server が初回 request 失敗応答として REQUEST_ERROR を送る
    server
        .send_request_error(
            rid,
            0x10,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("nope".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // Terminated に遷移していること
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // SendOnStream は REQUEST_ERROR の 1 件のみ (PUBLISH_DONE は送信されない)
    let (_, err_msg) = take_send_on_stream(&mut server);
    assert!(
        matches!(err_msg, ControlMessage::RequestError(_)),
        "SendOnStream は REQUEST_ERROR であること"
    );
    // 2 件目の SendOnStream がないこと (PUBLISH_DONE なし)
    let mut extra = false;
    while let Some(e) = server.poll_event() {
        if matches!(e, SessionEvent::SendOnStream { .. }) {
            extra = true;
        }
    }
    assert!(
        !extra,
        "Pending からの REQUEST_ERROR では PUBLISH_DONE は送信されない"
    );
}

/// 非回帰: Terminated 状態での REQUEST_ERROR 送信は SESSION_PROTOCOL_VIOLATION
#[test]
fn send_request_error_for_subscription_in_terminated_errors() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_ERROR で Pending → Terminated に遷移
    server
        .send_request_error(
            rid,
            0x10,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("nope".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // 2 回目の REQUEST_ERROR 送信は PROTOCOL_VIOLATION
    let err = server
        .send_request_error(
            rid,
            0x10,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("again".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// Pending* での REQUEST_ERROR 受信でも RequestErrorReceived イベントが発行される
#[test]
fn request_error_received_event_emitted_for_pending_subscription() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_error(
            rid,
            0x05,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("nope".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, err_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, err_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let mut seen = false;
    while let Some(e) = client.poll_event() {
        if let SessionEvent::RequestErrorReceived { request_id, .. } = e
            && request_id == rid
        {
            seen = true;
        }
    }
    assert!(
        seen,
        "Pending* で RequestErrorReceived イベントが期待された"
    );
}

/// draft-ietf-moq-transport-23 §3.1 (Subscriptions):
/// REQUEST_UPDATE は Established 状態の self loop として定義されており、
/// Pending(Subscriber) (自側 SUBSCRIBE 送信後 SUBSCRIBE_OK 未受信) からは送信できない。
#[test]
fn send_request_update_in_pending_subscriber_errors() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    // SUBSCRIBE_OK は返さない。client は Pending(Subscriber) 状態のまま。
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_subscriber()
    );
    let err = client
        .send_request_update(rid, MessageParameters::new())
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // ローカル API バリデーションなので session は closing しない
    assert_ne!(client.state(), SessionState::Closing);
}

/// Pending(Publisher) (自側 PUBLISH 送信後 REQUEST_OK (publish context) 未受信) からも REQUEST_UPDATE は送れない。
#[test]
fn send_request_update_in_pending_publisher_errors() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_OK (publish context) は返さない。client は Pending(Publisher) 状態のまま。
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_publisher()
    );
    let err = client
        .send_request_update(rid, MessageParameters::new())
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_ne!(client.state(), SessionState::Closing);
}

/// 受信側: Pending(Subscriber) 状態の subscription に peer から REQUEST_UPDATE が届いた場合
/// PROTOCOL_VIOLATION でセッションを閉じる。
#[test]
fn peer_request_update_in_pending_subscriber_closes_session() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    // server は state=Pending(Subscriber) のまま SUBSCRIBE_OK を返さない。
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_subscriber()
    );
    // client 側で REQUEST_UPDATE を自前構築し、server に直接流し込む。
    let update = ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
        request_id: rid + 2,

        parameters: MessageParameters::new(),
    });
    let err = server.recv_stream_message(rid, update).unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert_eq!(server.state(), SessionState::Closing);
}

/// 受信側: Pending(Publisher) 状態の subscription に peer から REQUEST_UPDATE が届いた場合も
/// PROTOCOL_VIOLATION でセッションを閉じる。
#[test]
fn peer_request_update_in_pending_publisher_closes_session() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    // server は state=Pending(Publisher) のまま REQUEST_OK (publish context) を返さない。
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_publisher()
    );
    let update = ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
        request_id: rid + 2,

        parameters: MessageParameters::new(),
    });
    let err = server.recv_stream_message(rid, update).unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert_eq!(server.state(), SessionState::Closing);
}

/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "A subscriber can also send REQUEST_UPDATE to
/// modify parameters of a subscription established with PUBLISH."
/// PUBLISH で確立された subscription に対して、subscriber 側 (non-initiator) から
/// REQUEST_UPDATE を送れる。
#[test]
fn send_request_update_by_subscriber_on_publish_established_subscription() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // client=publisher が PUBLISH を送信、server=subscriber が REQUEST_OK (publish context) を返す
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
    // server は my_role=Subscriber, initiator=Publisher (non-initiator) で Established
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_initiator_self()
    );

    // server (subscriber, non-initiator) から REQUEST_UPDATE を送る
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    server
        .send_request_update(rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut server);
    // client (publisher, initiator) 側で受信できる
    client
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17): REQUEST_UPDATE のパラメータは pending_update_params に蓄積される
    let pending = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .pending_update_parameters();
    assert!(pending.is_some());
    assert_eq!(
        pending
            .expect("テストフィクスチャの前提条件を満たす")
            .paused(),
        Some(1)
    );
    // paused は REQUEST_OK 応答まで更新されない
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
}

/// SUBSCRIBE で確立された subscription に対して、publisher responder (non-initiator) からの
/// REQUEST_OK (REQUEST_UPDATE 応答) は Established 状態で受理される。
#[test]
fn send_request_ok_by_publisher_on_subscribe_established_subscription_succeeds() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_initiator_self()
    );
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );
}

/// draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17), draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions): 同一サブスクリプション上の複数 REQUEST_UPDATE が
/// 合体 (coalesce) される。後の値が前を上書きし、累積結果のみが適用される。
#[test]
fn multiple_request_updates_are_coalesced() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED, PARAM_SUBSCRIBER_PRIORITY,
    };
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    recv_response_helper(&mut client, rid, ok_msg);

    // 1 回目の REQUEST_UPDATE: PAUSED=1 (paused)
    let mut params1 = MessageParameters::new();
    params1.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, params1)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd1) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd1)
        .expect("テストフィクスチャの前提条件を満たす");

    // pending_update_params に PAUSED=1 が蓄積されている
    let pending = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .pending_update_parameters();
    assert!(pending.is_some());
    assert_eq!(
        pending
            .expect("テストフィクスチャの前提条件を満たす")
            .paused(),
        Some(1)
    );
    // まだ paused は変更されていない
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );

    // 2 回目の REQUEST_UPDATE: SUBSCRIBER_PRIORITY=100 (PAUSED を含まない)
    let mut params2 = MessageParameters::new();
    params2.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(100),
    });
    client
        .send_request_update(rid, params2)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd2) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd2)
        .expect("テストフィクスチャの前提条件を満たす");

    // 合体後: PAUSED=1 は保持され、SUBSCRIBER_PRIORITY=100 が追加されている
    let pending = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .pending_update_parameters();
    assert!(pending.is_some());
    assert_eq!(
        pending
            .expect("テストフィクスチャの前提条件を満たす")
            .paused(),
        Some(1)
    );
    assert_eq!(
        pending
            .expect("テストフィクスチャの前提条件を満たす")
            .subscriber_priority(),
        Some(100)
    );

    // 3 回目の REQUEST_UPDATE: PAUSED=0 (前の PAUSED=1 を上書き)
    let mut params3 = MessageParameters::new();
    params3.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, params3)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd3) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd3)
        .expect("テストフィクスチャの前提条件を満たす");

    // 合体後: PAUSED=0 に上書き、SUBSCRIBER_PRIORITY=100 は保持
    let pending = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .pending_update_parameters();
    assert!(pending.is_some());
    assert_eq!(
        pending
            .expect("テストフィクスチャの前提条件を満たす")
            .paused(),
        Some(0)
    );
    assert_eq!(
        pending
            .expect("テストフィクスチャの前提条件を満たす")
            .subscriber_priority(),
        Some(100)
    );

    // send_request_ok で累積パラメータが subscription に適用される。
    // 3 通の REQUEST_UPDATE に対する REQUEST_UPDATE_OK は 3 通返す MUST に従う。
    for _ in 0..3 {
        server
            .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
            .expect("テストフィクスチャの前提条件を満たす");
        let (_, reqok) = take_send_on_stream(&mut server);
        client
            .recv_stream_message(rid, reqok)
            .expect("テストフィクスチャの前提条件を満たす");
    }

    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(!sub.paused, "合体後の PAUSED=0 で購読が再開されること");
    assert_eq!(sub.subscriber_priority, Some(100));
    // pending_update_params はクリアされている
    assert!(sub.pending_update_params.is_empty());
}

/// draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17): REQUEST_UPDATE 合体後に REQUEST_ERROR で応答すると
/// pending_update_params が破棄される。
#[test]
fn request_error_discards_coalesced_pending_params() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    recv_response_helper(&mut client, rid, ok_msg);

    // REQUEST_UPDATE で PAUSED=1 を送信
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_parameters()
            .is_some()
    );

    // REQUEST_ERROR で応答 → pending_update_params が破棄される
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update rejected".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .is_empty()
    );
    // paused は元のまま
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );
}

/// draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17):
/// REQUEST_UPDATE で購読が再開された (PAUSED 1→0) 後、STOP_SENDING で停止された
/// サブグループを publisher が再オープンできる
#[test]
fn resume_allows_reopen_of_stopped_by_peer_subgroup() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // SUBSCRIBE に PAUSED=1 を指定して paused で購読を確立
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
        .send_subscribe_ok(rid, 100, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );

    // publisher (server) がサブグループを開く
    let stream_id = DataStreamId(60);
    let header = SubgroupHeader {
        track_alias: 100,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber (client) が STOP_SENDING を送信 → publisher は StoppedByPeer を記録する。
    // 記録自体は後段の再オープン成功で検証する (StoppedByPeer からのみ再オープン可)
    server
        .recv_data_stream_stop_sending(stream_id, None)
        .expect("テストフィクスチャの前提条件を満たす");

    // client が REQUEST_UPDATE で PAUSED=0 に変更して購読を再開する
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

    // server が REQUEST_OK で合体パラメータを適用 → 購読が再開される (PAUSED 1→0)
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, reqok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );

    // publisher (server) が同じサブグループを再オープンできる (draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17))
    // 再オープン成功自体が StoppedByPeer 記録の裏付けになる (他状態からは再オープン不可)
    let stream_id2 = DataStreamId(61);
    server
        .send_subgroup_header(stream_id2, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    // 再オープンした stream でオブジェクト送信できる (Open 状態であることの裏付け)
    server
        .send_subgroup_object(stream_id2, 0, None)
        .expect("再オープンした stream ではオブジェクト送信できること");
}

/// 受信側対称性: SUBSCRIBE 経由 (peer=publisher, self=subscriber) で peer が
/// REQUEST_UPDATE を送ってきた場合、publisher は draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) の送信資格がないので
/// UNEXPECTED_MESSAGE でセッションを閉じる。
#[test]
fn peer_request_update_from_publisher_on_subscribe_closes_session() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // client は my_role=Subscriber, initiator=Subscriber (is_initiator_self=true)。
    // peer (publisher) から REQUEST_UPDATE が届いたケースを模擬する。
    let update = ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
        request_id: rid + 1,

        parameters: MessageParameters::new(),
    });
    let err = client.recv_stream_message(rid, update).unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert_eq!(client.state(), SessionState::Closing);
}

/// send_request_update に PAUSED=2 を渡すと SESSION_PROTOCOL_VIOLATION が返り、
/// 値の検証失敗時に delivery timeout が適用されないこと
#[test]
fn send_request_update_rejects_invalid_paused_value() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // delivery timeout と値域違反の PAUSED=2 を混在させる
    // (修正前は delivery timeout が先に適用され、PAUSED 検証失敗後に残留していた)
    let mut params = delivery_timeout_params(100);
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(2),
    });
    let err = client.send_request_update(rid, params).unwrap_err();
    assert_eq!(err.code, SESSION_INVALID_PARAMETER);
    // 検証エラー時に delivery timeout が適用されていないこと (部分適用の残留を防ぐ)
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.delivery_timeouts.effective_object_ms, None,
        "値の検証失敗時に delivery timeout が適用されないこと"
    );
    assert!(
        !sub.paused,
        "値の検証失敗時に paused が更新されないこと (SUBSCRIBE 時の既定 unpaused のまま)"
    );
    // REQUEST_UPDATE が送信イベントとして積まれないこと
    while let Some(e) = client.poll_event() {
        if matches!(e, SessionEvent::SendOnStream { .. }) {
            panic!("値検証エラー時に REQUEST_UPDATE は送信されないこと");
        }
    }
}

/// send_request_update に不正な Location Filter を渡すと SESSION_PROTOCOL_VIOLATION が返り、
/// 値の検証失敗時に delivery timeout と paused が適用されないこと
///
/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters): 定義された serialization と
/// 一致しない LOCATION_FILTER は受信側の MUST で session close になるが、ローカル API の
/// 送信検証では同じ `SESSION_PROTOCOL_VIOLATION` コードの `Err` を返す (peer に未送信のため fail しない)。
#[test]
fn send_request_update_rejects_invalid_location_filter() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
        PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // delivery timeout + PAUSED=1 (正常値) + EndGroupDelta がオーバーフローする不正な
    // LOCATION_FILTER を混在させる (修正前は delivery timeout と paused が先に適用され、
    // Location Filter 検証失敗後に両方が残留していた。paused は SUBSCRIBE 時点で
    // 既定 unpaused のため、適用されなければ unpaused のまま残ることで判別できる)
    let mut params = delivery_timeout_params(100);
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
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
    let err = client.send_request_update(rid, params).unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // 検証エラー時に delivery timeout と paused の両方が適用されていないこと
    // (paused は SUBSCRIBE 時の既定 unpaused のまま更新されない)
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.delivery_timeouts.effective_object_ms, None,
        "値の検証失敗時に delivery timeout が適用されないこと"
    );
    assert!(!sub.paused, "値の検証失敗時に paused が更新されないこと");
    // REQUEST_UPDATE が送信イベントとして積まれないこと
    while let Some(e) = client.poll_event() {
        if matches!(e, SessionEvent::SendOnStream { .. }) {
            panic!("値検証エラー時に REQUEST_UPDATE は送信されないこと");
        }
    }
    // 検証失敗後も subscription は正常に使い続けられ、正当なパラメータで再送信できること
    client
        .send_request_update(rid, delivery_timeout_params(200))
        .expect("検証失敗後に正当な REQUEST_UPDATE は送信できること");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .delivery_timeouts
            .effective_object_ms,
        Some(200),
        "正当な REQUEST_UPDATE で delivery timeout が適用されること"
    );
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "正当な REQUEST_UPDATE でも paused は更新されないこと (PAUSED 未指定)"
    );
}

/// send_request_update に正常な Location Filter を含めると成功し、適用されること
#[test]
fn send_request_update_applies_valid_location_filter() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
        PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // delivery timeout + PAUSED=1 + NextObject (Type 0x05) の正常 filter を混在させる
    let mut params = delivery_timeout_params(100);
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
    });
    client
        .send_request_update(rid, params)
        .expect("正常な REQUEST_UPDATE は送信できること");
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.delivery_timeouts.effective_object_ms,
        Some(100),
        "正常な REQUEST_UPDATE で delivery timeout が適用されること"
    );
    assert!(
        sub.paused,
        "正常な REQUEST_UPDATE で PAUSED=1 が適用されること"
    );
    assert_eq!(
        sub.filter, None,
        "REQUEST_UPDATE_OK を受信するまでは Location Filter を適用しないこと"
    );
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_UPDATE_OK を受信できること");
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter,
        Some(shiguredo_moqt::message_parameter::LocationFilter::NextObject),
        "REQUEST_UPDATE_OK で指定した Location Filter が確定すること"
    );
}

/// REQUEST_UPDATE の Location Filter Type 0x00 (None) で Location Filter が削除されること
///
/// draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter): Type 0x00 は no filter であり、
/// REQUEST_UPDATE ではフィルタ削除になる。パラメータ省略時は値 unchanged のため、
/// フィルタなしの更新では既存フィルタが維持される。
#[test]
fn send_request_update_no_filter_location_filter_removes_filter() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
        PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // AbsoluteStart {5, 0} を送り、REQUEST_UPDATE_OK で確定する
    let start = Location {
        group_id: 5,
        object_id: 0,
    };
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart { start }),
    });
    client
        .send_request_update(rid, params)
        .expect("正常な REQUEST_UPDATE は送信できること");
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter, None,
        "REQUEST_UPDATE_OK を受信するまではフィルタを適用しないこと"
    );
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_UPDATE_OK を受信できること");
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter,
        Some(LocationFilter::AbsoluteStart { start }),
        "REQUEST_UPDATE_OK で指定した Location Filter が適用されること"
    );
    assert_eq!(
        sub.filter_start,
        Some(start),
        "解決済みの Start Location が追随すること"
    );
    assert_eq!(
        sub.filter_end, None,
        "AbsoluteStart は subscription open-ended のため End なしであること"
    );

    // フィルタなしの更新では既存フィルタが維持される (unchanged)
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, params)
        .expect("フィルタなしの REQUEST_UPDATE は送信できること");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_UPDATE_OK を受信できること");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter
            .is_some(),
        "LOCATION_FILTER 省略時は既存フィルタが維持されること"
    );

    // Type 0x00 (None) の更新でフィルタが削除される
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
    });
    client
        .send_request_update(rid, params)
        .expect("Type 0x00 (None) の REQUEST_UPDATE は送信できること");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_UPDATE_OK を受信できること");
    let sub = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter, None,
        "Type 0x00 (None) で Location Filter が削除されること"
    );
    assert_eq!(
        sub.filter_start, None,
        "Type 0x00 (None) で解決済みの Start Location が戻ること"
    );
    assert_eq!(
        sub.filter_end, None,
        "Type 0x00 (None) で解決済みの End Location が戻ること"
    );
}

/// peer からの REQUEST_UPDATE (Set → Location Filter Type 0x00) を REQUEST_OK で適用すると
/// フィルタが削除されること
///
/// draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter): Type 0x00 は no filter であり、
/// REQUEST_UPDATE ではフィルタ削除になる。LOCATION_FILTER を含む更新はグループ境界になり、
/// 受信側の publisher は REQUEST_UPDATE_OK の Largest Object で個別に適用する。
#[test]
fn recv_request_update_no_filter_clears_on_request_ok() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let start = Location {
        group_id: 5,
        object_id: 0,
    };
    let mut set_params = MessageParameters::new();
    set_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart { start }),
    });
    let mut remove_params = MessageParameters::new();
    remove_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
    });
    // 2 通の LOCATION_FILTER 更新を remote peer から直接流し込む。ローカル送信 API は
    // 未応答の LOCATION_FILTER 更新がある間の送信を拒否するため、受信側のグループ境界を
    // 検証するには直接入力を与える。
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1000,
                parameters: set_params,
            }),
        )
        .expect("1 通目の REQUEST_UPDATE を受信できること");
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1002,
                parameters: remove_params,
            }),
        )
        .expect("2 通目の REQUEST_UPDATE を受信できること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .len(),
        2,
        "LOCATION_FILTER を含む更新がグループ境界になること"
    );

    // 1 通目の OK で AbsoluteStart が適用される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 通目の REQUEST_OK を送信できること");
    let _ = take_send_on_stream(&mut server);
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter,
        Some(LocationFilter::AbsoluteStart { start }),
        "1 通目の Set が適用されること"
    );
    assert_eq!(sub.filter_start, Some(start));

    // 2 通目の OK で Type 0x00 (None) が適用される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 通目の REQUEST_OK を送信できること");
    let _ = take_send_on_stream(&mut server);
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter, None,
        "Set 後の Type 0x00 (None) でフィルタが削除されること"
    );
    assert_eq!(
        sub.filter_start, None,
        "Set 後の Type 0x00 (None) で解決済み Start が戻ること"
    );
    assert_eq!(
        sub.filter_end, None,
        "Set 後の Type 0x00 (None) で解決済み End が戻ること"
    );

    // LOCATION_FILTER 省略の追随更新では削除状態が維持される (unchanged)
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1004,
                parameters: MessageParameters::new(),
            }),
        )
        .expect("3 通目の REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("3 通目の REQUEST_OK を送信できること");
    let _ = take_send_on_stream(&mut server);
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter, None,
        "省略の追随更新では削除状態が維持されること"
    );
    assert_eq!(
        sub.filter_start, None,
        "省略の追随更新では解決済み Start が維持されること"
    );
    assert_eq!(
        sub.filter_end, None,
        "省略の追随更新では解決済み End が維持されること"
    );
}

/// peer からの REQUEST_UPDATE (Type 0x00 (None) → Set) を REQUEST_OK で適用すると Set が勝つこと
#[test]
fn recv_request_update_set_after_removed_wins() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let start = Location {
        group_id: 5,
        object_id: 0,
    };
    let mut remove_params = MessageParameters::new();
    remove_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
    });
    let mut set_params = MessageParameters::new();
    set_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart { start }),
    });
    // 2 通の LOCATION_FILTER 更新を remote peer から直接流し込む。
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1000,
                parameters: remove_params,
            }),
        )
        .expect("1 通目の REQUEST_UPDATE を受信できること");
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1002,
                parameters: set_params,
            }),
        )
        .expect("2 通目の REQUEST_UPDATE を受信できること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .len(),
        2,
        "LOCATION_FILTER を含む更新がグループ境界になること"
    );
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 通目の REQUEST_OK を送信できること");
    let _ = take_send_on_stream(&mut server);
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter,
        None,
        "1 通目の Type 0x00 (None) が適用されること"
    );
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 通目の REQUEST_OK を送信できること");
    let _ = take_send_on_stream(&mut server);
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.filter,
        Some(LocationFilter::AbsoluteStart { start }),
        "Type 0x00 (None) の後の Set が適用されること"
    );
    assert_eq!(
        sub.filter_start,
        Some(start),
        "解決済みの Start Location が追随すること"
    );
    assert_eq!(
        sub.filter_end, None,
        "AbsoluteStart は subscription open-ended のため End なしであること"
    );
}

/// PAUSED と Location Filter の両方が不正な場合は、検証順序 (PAUSED → filter) に従って
/// PAUSED 検証が先に失敗すること
#[test]
fn send_request_update_rejects_invalid_paused_before_invalid_filter() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
        PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // PAUSED=2 (値域外) + EndGroupDelta がオーバーフローする不正な LOCATION_FILTER の両方を混在させる
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(2),
    });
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
    let err = client.send_request_update(rid, params).unwrap_err();
    assert_eq!(err.code, SESSION_INVALID_PARAMETER);
    // PAUSED 検証が先に失敗するため、filter 検証のエラーメッセージにはならないこと
    assert_eq!(
        err.reason, "invalid paused value",
        "検証順序 (PAUSED → filter) が維持されること"
    );
}

#[test]
fn subscribe_ok_with_expires_zero_clears_expires() {
    // EXPIRES=0 は「期限なし」を意味し、subscription.expires が None のままとなる。
    // draft-ietf-moq-transport-23 §9.19.16
    let (mut client, mut server) = establish_pair();
    client.tick(2_000);

    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 11, expires_params(0), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(subscription.expires.is_none());
}

#[test]
fn subscribe_ok_expires_arms_and_expires_on_tick() {
    let (mut client, mut server) = establish_pair();
    client.tick(2_000);

    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 11, expires_params(300), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    let expires = subscription
        .expires
        .as_ref()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(expires.duration_ms, 300);
    assert_eq!(expires.deadline_ms, Some(2_300));
    assert!(!subscription.expires_elapsed());

    client.tick(2_299);
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .expires_elapsed()
    );
    client.tick(2_300);
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .expires_elapsed()
    );
}

/// SUBSCRIBE 確立後に REQUEST_UPDATE_OK を受信すると RequestOkReceived(request_kind=Subscribe) が発火する
#[test]
fn subscribe_request_update_ok_emits_request_ok_received_event_with_kind_subscribe() {
    // SUBSCRIBE → SUBSCRIBE_OK で確立し、その後に REQUEST_UPDATE → REQUEST_OK を受信する。
    // SUBSCRIBE_OK は handle_ok_for_subscription を通らないため、最初のイベントは発火しない。
    // REQUEST_UPDATE_OK 受信時に Established 分岐で RequestOkReceived(request_kind=Subscribe) が発火することを検証する。
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 500, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Established
    );

    // REQUEST_UPDATE → REQUEST_OK サイクル
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, req_ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, req_ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // SUBSCRIBE 由来の REQUEST_UPDATE_OK 受信時に RequestOkReceived(request_kind=Subscribe) が発火する
    let mut got = false;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::RequestOkReceived {
            request_id,
            request_kind,
            ..
        } = ev
            && request_id == rid
        {
            assert_eq!(request_kind, RequestKind::Subscribe);
            got = true;
            break;
        }
    }
    assert!(
        got,
        "SUBSCRIBE 由来の REQUEST_UPDATE_OK 受信時に RequestOkReceived(request_kind=Subscribe) が発火すること"
    );
}

/// PUBLISH 確立後に REQUEST_UPDATE_OK を受信すると RequestOkReceived(request_kind=Publish) が発火する
#[test]
fn publish_request_update_ok_emits_request_ok_received_event_with_kind_publish() {
    // PUBLISH → REQUEST_OK (Pending→Established) で最初の RequestOkReceived が発火する。
    // それを消費したあと、REQUEST_UPDATE → REQUEST_OK で二つ目の
    // RequestOkReceived(request_kind=Publish) が発火することを検証する。
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam1".to_vec(),
            0u64,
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

    // Pending→Established で発火した最初の RequestOkReceived を消費する
    let mut consumed_first = false;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::RequestOkReceived {
            request_id,
            request_kind,
            ..
        } = ev
            && request_id == rid
        {
            assert_eq!(request_kind, RequestKind::Publish);
            consumed_first = true;
            break;
        }
    }
    assert!(
        consumed_first,
        "最初の REQUEST_OK (Pending→Established) 用 RequestOkReceived が発火すること"
    );

    // REQUEST_UPDATE → REQUEST_OK サイクル: 二つ目の RequestOkReceived が発火する
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, req_ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, req_ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut got = false;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::RequestOkReceived {
            request_id,
            request_kind,
            ..
        } = ev
            && request_id == rid
        {
            assert_eq!(request_kind, RequestKind::Publish);
            got = true;
            break;
        }
    }
    assert!(
        got,
        "PUBLISH 由来の REQUEST_UPDATE_OK 受信時に RequestOkReceived(request_kind=Publish) が発火すること"
    );
}

// ─── Range Filter パラメータスコープ検証 (draft-ietf-moq-transport-23 §3.3.2 (Range Filters)) ────

/// SUBSCRIBE 確立後に TRACK_PROPERTY_FILTER 付き REQUEST_UPDATE が
/// PROTOCOL_VIOLATION で拒否されること
/// (draft-ietf-moq-transport-23 §3.3.2 (Range Filters): TRACK_PROPERTY_FILTER は
/// SUBSCRIBE_TRACKS 専用であり、SUBSCRIBE の REQUEST_UPDATE には出現不可)
#[test]
fn subscribe_request_update_with_track_property_filter_rejected() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_TRACK_PROPERTY_FILTER,
    };
    let (mut client, mut server) = establish_pair();
    // SUBSCRIBE を確立する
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

    // peer が TRACK_PROPERTY_FILTER 付き REQUEST_UPDATE を送ってきたと仮定する。
    // 送信側 API はスコープ検証で拒否するため、ワイヤメッセージを直接構築して受信側に流し込む。
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_TRACK_PROPERTY_FILTER,
        value: MessageParameterValue::LengthPrefixed(vec![]),
    });
    let update = ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
        request_id: rid + 2,
        parameters: params,
    });
    let err = server.recv_stream_message(rid, update).unwrap_err();
    assert_eq!(err.code, SESSION_INVALID_PARAMETER);
    // セッションがクローズされること
    match drain_until_close(&mut server) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_INVALID_PARAMETER),
        _ => unreachable!(),
    }
}

/// SUBSCRIBE 確立後に SUBGROUP_FILTER 付き REQUEST_UPDATE が受理されること (回帰)
/// (draft-ietf-moq-transport-23 §3.3.2 (Range Filters): Range Filter 0x25-0x28 は
/// subscription の REQUEST_UPDATE に出現可能)
#[test]
fn subscribe_request_update_with_subgroup_filter_accepted() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_SUBGROUP_FILTER,
    };
    // 送信側は peer が MAX_FILTER_RANGES を宣言していないと Range Filter を送出できない
    // (draft-ietf-moq-transport-23 §9.1.6)。本テストの主題はパラメータスコープ検証なので、
    // peer (server) 側に上限を宣言させて送出できる状態を作る。
    let (mut client, mut server) =
        establish_pair_with_options(SetupOptions::new(), opts_with(0x06, 1));
    // SUBSCRIBE を確立する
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

    // SUBGROUP_FILTER 付き REQUEST_UPDATE を送信する
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_SUBGROUP_FILTER,
        value: MessageParameterValue::LengthPrefixed(vec![]),
    });
    client
        .send_request_update(rid, params)
        .expect("SUBGROUP_FILTER は SUBSCRIBE の REQUEST_UPDATE で許可される");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    // 受信側でも受理されること
    server
        .recv_stream_message(rid, upd_msg)
        .expect("SUBGROUP_FILTER は SUBSCRIBE の REQUEST_UPDATE で許可される");
}

/// PAUSED 値域外 (2) を含む REQUEST_UPDATE の受信で、`Err` と
/// `CloseSession(INVALID_PARAMETER)` の両方が発生し、`pending_update_params` に保存されず
/// `RequestUpdateReceived` も発火しないこと
///
/// draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): "If an endpoint receives a
/// value outside this range, it MUST close the session with INVALID_PARAMETER."
/// 受信時に値域検証するため、`pending_update_params` への保存 (遅延検証化) が行われない。
#[test]
fn peer_request_update_with_invalid_paused_closes_session() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // client=publisher が PUBLISH を送信、server=subscriber が REQUEST_OK を返して Established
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
    // PAUSED=2 (値域外) を含む REQUEST_UPDATE を client (publisher 役) に直接流し込む
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(2),
    });
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1,
                parameters: params,
            }),
        )
        .expect_err("値域外 PAUSED は PROTOCOL_VIOLATION になる");
    assert_eq!(err.code, SESSION_INVALID_PARAMETER);
    // pending_update_params に保存されないこと (状態非汚染)
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .is_empty(),
        "値域違反時に pending_update_params に保存されないこと"
    );
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_INVALID_PARAMETER),
        other => panic!("CloseSession(INVALID_PARAMETER) が期待されたが {other:?}"),
    }
    // RequestUpdateReceived イベントが発火しないこと
    // (CloseSession を先に消費してから確認する。イベントは CloseSession が最後に積まれる)
    let mut got = false;
    while let Some(ev) = client.poll_event() {
        if matches!(ev, SessionEvent::RequestUpdateReceived { .. }) {
            got = true;
        }
    }
    assert!(!got, "値域違反時に RequestUpdateReceived が発火しないこと");
}

/// client=publisher、server=subscriber の PUBLISH 起点 Established subscription を作る
fn establish_publish_origin_subscriber() -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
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
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established,
        "PUBLISH 起点の subscription が Established であること"
    );
    (client, server, rid)
}

/// PUBLISH 起点の subscriber は publisher からの REQUEST_UPDATE を REQUEST_ERROR で拒否できる
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): publisher も PUBLISH 起点 subscription に
/// REQUEST_UPDATE を送れ、その receiver は subscriber である。subscriber は REQUEST_ERROR を
/// 送り、PUBLISH_DONE を送らない。REQUEST_ERROR 後に publisher が送る PUBLISH_DONE
/// (UPDATE_FAILED) は subscriber が吸収する (§9.5.1 (Updating Subscriptions) / §3.1.2)。
#[test]
fn send_request_error_by_subscriber_on_publish_established_rejects_update() {
    let (mut client, mut server, rid) = establish_publish_origin_subscriber();
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("publisher が REQUEST_UPDATE を送信できること");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("subscriber が REQUEST_UPDATE を受信できること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .len(),
        1,
        "受信した REQUEST_UPDATE が未応答グループとして保持されること"
    );

    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("subscriber が未応答の REQUEST_UPDATE を拒否できること");
    let (error_rid, error_msg, fin) = take_send_on_stream_with_fin(&mut server);
    assert_eq!(error_rid, rid);
    assert!(
        fin,
        "subscriber の REQUEST_ERROR は FIN で最終応答になること"
    );
    let ControlMessage::RequestError(error) = &error_msg else {
        panic!("REQUEST_ERROR が期待されたが {error_msg:?} が送出された");
    };
    assert_eq!(error.error_code, 0x01);

    let mut saw_publish_done = false;
    let mut saw_close = false;
    while let Some(ev) = server.poll_event() {
        match ev {
            SessionEvent::SendOnStream {
                message: ControlMessage::PublishDone(_),
                ..
            } => saw_publish_done = true,
            SessionEvent::CloseSession(_) => saw_close = true,
            _ => {}
        }
    }
    assert!(
        !saw_publish_done,
        "subscriber の REQUEST_ERROR で PUBLISH_DONE を送ってはいけない"
    );
    assert!(!saw_close, "REQUEST_ERROR の拒否でセッションを閉じないこと");
    let subscription = server
        .subscription(rid)
        .expect("subscription が存在すること");
    assert_eq!(subscription.state, SubscriptionState::Terminated);
    assert!(
        subscription.pending_update_params.is_empty(),
        "終端時に未応答グループが解放されること"
    );

    // publisher は REQUEST_ERROR を受けて PUBLISH_DONE(UPDATE_FAILED) を送る
    client
        .recv_stream_message(rid, error_msg)
        .expect("publisher が REQUEST_ERROR を受信できること");
    let (done_rid, done_msg, done_fin) = take_send_on_stream_with_fin(&mut client);
    assert_eq!(done_rid, rid);
    assert!(done_fin, "PUBLISH_DONE が最終応答として FIN されること");
    let ControlMessage::PublishDone(done) = done_msg else {
        panic!("PUBLISH_DONE が期待されたが {done_msg:?} が送出された");
    };
    assert_eq!(
        done.status_code,
        shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED,
        "PUBLISH_DONE が UPDATE_FAILED であること"
    );

    // subscriber は遅延して届く PUBLISH_DONE をセッション終了なく吸収する
    server
        .recv_stream_message(rid, ControlMessage::PublishDone(done))
        .expect("終端済み subscription が PUBLISH_DONE を吸収できること");
    let mut saw_done_event = false;
    while let Some(ev) = server.poll_event() {
        if let SessionEvent::PublishDoneReceived { request_id, .. } = ev {
            assert_eq!(request_id, rid);
            saw_done_event = true;
        }
    }
    assert!(
        saw_done_event,
        "PUBLISH_DONE の受信イベントが発行されること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が残ること")
            .state,
        SubscriptionState::Terminated,
        "PUBLISH_DONE の受信で終端状態が変わらないこと"
    );
}

/// PUBLISH 起点の subscriber でも未応答の REQUEST_UPDATE がなければ REQUEST_ERROR を拒否する
///
/// 応答対象の REQUEST_UPDATE がない `send_request_error` はローカル API の誤用であり、
/// セッション状態・イベント・クレジットを変更せずに `PROTOCOL_VIOLATION` を返す。
#[test]
fn send_request_error_by_subscriber_without_pending_update_errors_without_closing() {
    let (_client, mut server, rid) = establish_publish_origin_subscriber();
    while server.poll_event().is_some() {}
    let err = server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect_err("未応答の REQUEST_UPDATE がない subscriber の REQUEST_ERROR は拒否される");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server.state(),
        SessionState::Established,
        "ローカル API の誤用でセッションを閉じないこと"
    );
    let events = drain_events(&mut server);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::SendOnStream { .. } | SessionEvent::CloseSession(_)
        )),
        "イベントを発行しないこと"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が残ること")
            .state,
        SubscriptionState::Established,
        "subscription の state を変更しないこと"
    );
}

/// FILL_PARAMETERS を含む更新が 1 グループだけなら、その更新への REQUEST_ERROR を送れる
#[test]
fn send_request_error_by_subscriber_with_single_fill_group_is_accepted() {
    let (mut client, mut server, rid) = establish_publish_origin_subscriber();
    client
        .send_request_update(rid, fill_update_params())
        .expect("publisher が FILL_PARAMETERS を含む REQUEST_UPDATE を送信できること");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("subscriber が FILL_PARAMETERS を含む REQUEST_UPDATE を受信できること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .len(),
        1,
        "FILL_PARAMETERS を含む更新が単一グループとして保持されること"
    );
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("単一の FILL_PARAMETERS 更新への REQUEST_ERROR を送れること");
    let (_, error_msg, fin) = take_send_on_stream_with_fin(&mut server);
    assert!(fin, "REQUEST_ERROR が FIN で最終応答になること");
    assert!(
        matches!(error_msg, ControlMessage::RequestError(_)),
        "REQUEST_ERROR が送出されること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "subscriber の REQUEST_ERROR で subscription が終端すること"
    );
}

/// 1 グループに合体した複数の REQUEST_UPDATE は 1 通の REQUEST_ERROR にまとめられる
#[test]
fn send_request_error_by_subscriber_with_coalesced_updates_sends_single_error() {
    let (mut client, mut server, rid) = establish_publish_origin_subscriber();
    for _ in 0..2 {
        client
            .send_request_update(rid, MessageParameters::new())
            .expect("publisher が REQUEST_UPDATE を送信できること");
        let (_, update_msg) = take_send_on_stream(&mut client);
        server
            .recv_stream_message(rid, update_msg)
            .expect("subscriber が REQUEST_UPDATE を受信できること");
    }
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .len(),
        1,
        "通常の REQUEST_UPDATE 2 通が 1 グループに合体すること"
    );
    server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("合体した複数更新を 1 通の REQUEST_ERROR で拒否できること");
    let mut error_count = 0;
    let mut saw_close = false;
    while let Some(ev) = server.poll_event() {
        match ev {
            SessionEvent::SendOnStream {
                message: ControlMessage::RequestError(_),
                ..
            } => error_count += 1,
            SessionEvent::CloseSession(_) => saw_close = true,
            _ => {}
        }
    }
    assert_eq!(error_count, 1, "REQUEST_ERROR は 1 通だけであること");
    assert!(!saw_close, "拒否でセッションを閉じないこと");
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "合体した更新の拒否で subscription が終端すること"
    );
}

/// FILL_PARAMETERS の境界で 2 グループになっている場合は REQUEST_ERROR を拒否する
///
/// draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter): FILL_PARAMETERS を含む
/// REQUEST_UPDATE は他の REQUEST_UPDATE と合体できない。2 グループを 1 通の
/// REQUEST_ERROR にまとめることはできないため、ローカル API の誤用として拒否する。
#[test]
fn send_request_error_by_subscriber_with_multiple_pending_groups_errors() {
    let (mut client, mut server, rid) = establish_publish_origin_subscriber();
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("publisher が 1 通目の REQUEST_UPDATE を送信できること");
    let (_, first) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, first)
        .expect("subscriber が 1 通目の REQUEST_UPDATE を受信できること");
    client
        .send_request_update(rid, fill_update_params())
        .expect("publisher が FILL_PARAMETERS を含む 2 通目を送信できること");
    let (_, second) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, second)
        .expect("subscriber が 2 通目の REQUEST_UPDATE を受信できること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .len(),
        2,
        "FILL_PARAMETERS の境界で 2 グループになること"
    );
    let err = server
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect_err("複数グループへの REQUEST_ERROR は拒否される");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server.state(),
        SessionState::Established,
        "複数グループの拒否でセッションを閉じないこと"
    );
    let events = drain_events(&mut server);
    assert!(
        !events.iter().any(|event| matches!(
            *event,
            SessionEvent::SendOnStream { .. } | SessionEvent::CloseSession(_)
        )),
        "REQUEST_ERROR を送らずイベントも発行しないこと"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が残ること")
            .pending_update_params
            .len(),
        2,
        "pending グループを変更しないこと"
    );
}

/// SUBSCRIBE 起点の subscriber は Established でも REQUEST_ERROR を送れない
///
/// publisher から REQUEST_UPDATE を受け取れない subscriber が `send_request_error` を呼ぶと、
/// 従来どおり `PROTOCOL_VIOLATION` でセッションを閉じる。
#[test]
fn send_request_error_by_subscribe_origin_subscriber_closes_session() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = client
        .send_request_error(
            rid,
            0x01,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect_err("SUBSCRIBE 起点 subscriber の REQUEST_ERROR は拒否される");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client.state(),
        SessionState::Closing,
        "SUBSCRIBE 起点 subscriber の拒否は従来どおりセッションを閉じること"
    );
}

/// REQUEST_UPDATE の相対フィルタが REQUEST_UPDATE_OK の largest 基準で解決される
///
/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters): 相対フィルタは
/// REQUEST_UPDATE_OK の LARGEST_OBJECT で 1 度だけ解決する。{0, 2} まで公開後に
/// RelativeGroup{0} (Next Group) を送ると、OK 到着時の filter_start は {1, 0} になる。
#[test]
fn request_update_relative_filter_resolves_with_current_largest() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    use shiguredo_moqt::stream::subgroup::SubgroupIdMode;
    let (mut client, mut server, rid) = establish_subscribe_track(600);
    // {0, 0} / {0, 1} / {0, 2} を受信して largest を進める
    let stream_id = DataStreamId(210);
    let header = SubgroupHeader {
        track_alias: 600,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    for object_id in 0..=2 {
        server
            .send_subgroup_object(stream_id, object_id, None)
            .expect("テストフィクスチャの前提条件を満たす");
        let obj = DecodedSubgroupObject {
            object_id,
            payload_length: 1,
            status: None,
            properties_bytes: None,
        };
        client
            .recv_subgroup_object(stream_id, &obj)
            .expect("テストフィクスチャの前提条件を満たす");
    }
    // RelativeGroup{0} (Next Group) へ更新する
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    client
        .send_request_update(rid, params)
        .expect("正常な REQUEST_UPDATE は送信できること");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        None,
        "REQUEST_UPDATE_OK を受信するまではフィルタを確定しないこと"
    );
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_UPDATE_OK を受信できること");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 1,
            object_id: 0,
        }),
        "REQUEST_UPDATE_OK の Largest Object 基準で Next Group に解決されること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 1,
            object_id: 0,
        }),
        "publisher 側の適用値も同じ値になること"
    );
}

/// PUBLISH 起点 subscription では subscriber (responder) も REQUEST_UPDATE を送れ、
/// publisher (initiator) がその REQUEST_OK を返せる。responder 側はセッションを閉じずに
/// 受理し、RequestOkReceived(request_kind=Publish) を発火する。送信側では LARGEST_OBJECT が
/// 注入され、受信側では EXPIRES と LARGEST_OBJECT が反映される
/// (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE), §9.19.17 (LARGEST OBJECT Parameter))。
#[test]
fn publish_originated_request_update_ok_round_trip_emits_publish_kind() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_EXPIRES, PARAM_SUBSCRIBER_PRIORITY,
    };
    let (mut client, mut server) = establish_pair();
    // client=publisher が PUBLISH を送信し、server=subscriber が PUBLISH_OK (REQUEST_OK) を返す
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            30,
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
        .expect("PUBLISH を受けた subscriber は PUBLISH_OK を返せること");
    let (_, pubok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, pubok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // PUBLISH_OK 受信で publisher 側にも RequestOkReceived が積まれるため消費しておく
    let mut saw_publish_ok = false;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::RequestOkReceived { request_kind, .. } = ev {
            assert_eq!(request_kind, RequestKind::Publish);
            saw_publish_ok = true;
        }
    }
    assert!(
        saw_publish_ok,
        "PUBLISH_OK 受信で RequestOkReceived が発火すること"
    );

    // publisher (client) が Object を 1 つ送信し、LARGEST_OBJECT の算出元を作る
    let stream_id = DataStreamId(300);
    let header = SubgroupHeader {
        track_alias: 30,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_subgroup_object(stream_id, 2, None)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber (responder) から REQUEST_UPDATE を送る
    let mut upd_params = MessageParameters::new();
    upd_params.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(192),
    });
    server
        .send_request_update(rid, upd_params)
        .expect("PUBLISH 起点の subscriber は REQUEST_UPDATE を送信できること");
    let (_, upd_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, upd_msg)
        .expect("PUBLISH 起点の publisher は REQUEST_UPDATE を受理できること");

    // publisher (initiator) が REQUEST_OK で応答する (従来は responder 専用として拒否されていた)
    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_EXPIRES,
        value: MessageParameterValue::VarInt(5_000),
    });
    client
        .send_request_ok(rid, ok_params, TrackProperties::default())
        .expect("PUBLISH 起点の publisher は REQUEST_UPDATE_OK を送信できること");
    let (_, reqok_msg) = take_send_on_stream(&mut client);
    // REQUEST_OK の送信で受理した REQUEST_UPDATE のパラメータが適用される
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .subscriber_priority,
        Some(192),
        "受理した REQUEST_UPDATE の SUBSCRIBER_PRIORITY が適用されること"
    );
    // LARGEST_OBJECT は自側が観測した最大 Location から自動注入される
    let ControlMessage::RequestOk(ok) = &reqok_msg else {
        unreachable!("REQUEST_OK が送信されること");
    };
    assert_eq!(
        ok.parameters.largest_object(),
        Some((5, 2)),
        "送信した Object の最大 Location が LARGEST_OBJECT として注入されること"
    );

    // responder (subscriber) はセッションクローズせずに受理し、パラメータを反映する
    server
        .recv_stream_message(rid, reqok_msg)
        .expect("PUBLISH 起点の subscriber は REQUEST_UPDATE_OK を受理できること");
    assert_eq!(server.state(), SessionState::Established);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.largest_location,
        Some(Location {
            group_id: 5,
            object_id: 2,
        }),
        "REQUEST_UPDATE_OK の LARGEST_OBJECT が largest_location に保存されること"
    );
    assert!(
        subscription.expires.is_some(),
        "REQUEST_UPDATE_OK の EXPIRES が適用されること"
    );
    let mut got = false;
    while let Some(ev) = server.poll_event() {
        if let SessionEvent::RequestOkReceived {
            request_id,
            request_kind,
            ..
        } = ev
            && request_id == rid
        {
            // PUBLISH 起点では PUBLISH_OK も REQUEST_UPDATE_OK も Publish になる
            assert_eq!(request_kind, RequestKind::Publish);
            got = true;
        }
    }
    assert!(
        got,
        "REQUEST_UPDATE_OK 受理で RequestOkReceived(request_kind=Publish) が発火すること"
    );
}

/// PUBLISH 起点で publisher (initiator) が購読を再開する (PAUSED 1→0)
/// REQUEST_UPDATE に REQUEST_OK を返すと、STOP_SENDING で記録した再オープン禁止が解除される
/// (draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE), §11.3.2 (Closing Subgroup Streams))。
#[test]
fn publish_originated_resume_allows_reopen_of_stopped_by_peer_subgroup() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    // client=publisher が PAUSED=1 の PUBLISH を送信し、server=subscriber が PUBLISH_OK を返す
    let mut pub_params = MessageParameters::new();
    pub_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            31,
            pub_params,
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
    let (_, pubok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, pubok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused
    );

    // publisher (client) がサブグループを開く
    let stream_id = DataStreamId(301);
    let header = SubgroupHeader {
        track_alias: 31,
        group_id: 6,
        subgroup_id: SubgroupIdMode::Explicit(2),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber が STOP_SENDING を送信 → publisher は再オープン禁止を記録する
    // (記録は REQUEST_OK 前の再オープン拒否で、解除は REQUEST_OK 後の再オープン成功で検証する)
    client
        .recv_data_stream_stop_sending(stream_id, None)
        .expect("テストフィクスチャの前提条件を満たす");
    let stream_id2 = DataStreamId(302);
    let err = client
        .send_subgroup_header(stream_id2, rid, &header)
        .unwrap_err();
    assert_eq!(
        err.code, SESSION_PROTOCOL_VIOLATION,
        "REQUEST_OK を送る前は同じサブグループを再オープンできないこと"
    );
    assert_eq!(client.state(), SessionState::Established);

    // subscriber (responder) が REQUEST_UPDATE で PAUSED=0 に変更し購読を再開する
    let mut upd_params = MessageParameters::new();
    upd_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    server
        .send_request_update(rid, upd_params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // publisher (initiator) が REQUEST_OK で合体パラメータを適用 → 購読が再開される
    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("PUBLISH 起点の publisher は REQUEST_UPDATE_OK を送信できること");
    let (_, reqok_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, reqok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "受理した REQUEST_UPDATE の PAUSED が適用されること"
    );

    // publisher (client) が同じサブグループを再オープンできる
    // (再オープン成功自体が再オープン禁止の解除の裏付けになる)
    client
        .send_subgroup_header(stream_id2, rid, &header)
        .expect("購読の再開の受理後は同じサブグループを再オープンできること");
    client
        .send_subgroup_object(stream_id2, 0, None)
        .expect("再オープンした stream ではオブジェクト送信できること");
}

/// PUBLISH 起点で自側 publisher (initiator) が PUBLISH_OK 未受信 (Pending(Publisher)) の間に
/// REQUEST_OK を送ろうとすると拒否される。Pending の PUBLISH_OK は responder である自側
/// subscriber が返す経路であり、状態による限定を外すと自分が送った PUBLISH を自分の応答で
/// 確立扱いにしてしまう。
#[test]
fn publish_originated_publisher_request_ok_in_pending_is_rejected() {
    let (mut client, _server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            32,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, _pub_msg) = take_send_request(&mut client);
    // PUBLISH_OK はまだ受信していない (Pending(Publisher))
    let err = client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Pending,
        "拒否時に subscription が確立扱いにならないこと"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// PUBLISH 起点で自側 subscriber (responder) が PUBLISH_OK 未送信 (Pending(Publisher)) の間に
/// peer publisher から REQUEST_OK を受信すると、自分は REQUEST_UPDATE を送っていないため
/// PROTOCOL_VIOLATION でセッションを閉じる。
#[test]
fn publish_originated_responder_request_ok_in_pending_closes_session() {
    use shiguredo_moqt::message::RequestOk;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            33,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server は PUBLISH を受けた subscriber (responder) で、まだ PUBLISH_OK を返していない
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Pending
    );
    let reqok = ControlMessage::RequestOk(RequestOk {
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::default(),
    });
    let err = server.recv_stream_message(rid, reqok).unwrap_err();
    assert_eq!(err.code, SESSION_ROLE_VIOLATION);
    assert_eq!(
        err.reason, "REQUEST_OK (subscription) received on responder side",
        "responder 側の受信として拒否されること"
    );
    assert_eq!(server.state(), SessionState::Closing);
    match drain_until_close(&mut server) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_ROLE_VIOLATION),
        _ => unreachable!("CloseSession イベントが発行されること"),
    }
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Pending,
        "拒否時に subscription が確立扱いにならないこと"
    );
}

/// SUBSCRIBE 起点で自側 subscriber (initiator) は REQUEST_UPDATE を受け取る側ではないため、
/// Established でも REQUEST_OK を送れない。拒否しても subscription は Established のまま残る。
#[test]
fn subscribe_originated_initiator_request_ok_in_established_is_rejected() {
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // client は SUBSCRIBE の initiator (自側 subscriber) であり、peer publisher は
    // REQUEST_UPDATE を送れないため、client が REQUEST_OK を送る経路は存在しない
    let err = client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        err.reason,
        "request_ok (subscription) can only be sent by responder-role or by the publisher-role of an established PUBLISH subscription",
        "送信資格のガードで拒否されること"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established,
        "拒否時に subscription の状態が変わらないこと"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// PUBLISH 起点で publisher (initiator) が REQUEST_OK を返すと、publisher が受信側として
/// 数える MAX_REQUEST_UPDATES クレジットが回復し、続く REQUEST_UPDATE を受理できる
/// (draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES))。
#[test]
fn publish_originated_request_update_credit_recovers_after_ok() {
    // publisher (client) が MAX_REQUEST_UPDATES=1 を宣言する
    let (mut client, mut server) =
        establish_pair_with_options(opts_with(0x08, 1), SetupOptions::new());
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            34,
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
    let (_, pubok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, pubok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // 1 通目の REQUEST_UPDATE は上限内で受理される
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd1) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, upd1)
        .expect("1 通目は上限内で受理されること");

    // publisher (initiator) が REQUEST_OK を返すとクレジットが回復する
    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("PUBLISH 起点の publisher は REQUEST_UPDATE_OK を送信できること");
    let (_, reqok_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, reqok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // 回復後は 2 通目を送っても MAX_REQUEST_UPDATES 超過にならない
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd2) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, upd2)
        .expect("クレジット回復後は 2 通目を受理できること");
    assert_eq!(client.state(), SessionState::Established);
}

/// publisher が宣言した MAX_REQUEST_UPDATES=1 を超えて subscriber が REQUEST_UPDATE を送ると
/// セッションを閉じる (draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES))。
/// 同じ SETUP を使うクレジット回復テストの前提 (上限が実際に適用されること) を固定する。
#[test]
fn publish_originated_request_update_exceeding_max_closes_session() {
    use shiguredo_moqt::error::SESSION_TOO_MANY_REQUEST_UPDATES;
    // publisher (client) が MAX_REQUEST_UPDATES=1 を宣言する
    let (mut client, mut server) =
        establish_pair_with_options(opts_with(0x08, 1), SetupOptions::new());
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            35,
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
    let (_, pubok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, pubok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // 1 通目は上限内で受理される
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd1) = take_send_on_stream(&mut server);
    let upd1_request_id = request_update_request_id(&upd1);
    client
        .recv_stream_message(rid, upd1)
        .expect("1 通目は上限内で受理されること");

    // REQUEST_OK を返す前に 2 通目が届くと local MAX_REQUEST_UPDATES 超過でセッションを閉じる。
    // peer 側の送信上限 (同じ SETUP 値を共有する) を迂回するため wire メッセージを直接注入する。
    // wire に載せるのは peer (server) が次に使う Request ID である (draft §6.4.2.1)。
    let upd2 = inject_request_update(upd1_request_id + 2, MessageParameters::new());
    let err = client
        .recv_stream_message(rid, upd2)
        .expect_err("応答前の 2 通目は local MAX_REQUEST_UPDATES 超過になること");
    assert_eq!(err.code, SESSION_TOO_MANY_REQUEST_UPDATES);
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_TOO_MANY_REQUEST_UPDATES),
        _ => unreachable!("CloseSession(TOO_MANY_REQUEST_UPDATES) が発行されること"),
    }
}

/// SUBSCRIBE 起点で自側 publisher responder は REQUEST_UPDATE を送らないため、
/// Established で peer から REQUEST_OK を受信すると PROTOCOL_VIOLATION でセッションを閉じる。
#[test]
fn subscribe_originated_responder_request_ok_in_established_closes_session() {
    use shiguredo_moqt::message::RequestOk;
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
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server は SUBSCRIBE の responder (自側 publisher) であり、REQUEST_UPDATE を送る側ではない
    let reqok = ControlMessage::RequestOk(RequestOk {
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::default(),
    });
    let err = server.recv_stream_message(rid, reqok).unwrap_err();
    assert_eq!(err.code, SESSION_ROLE_VIOLATION);
    assert_eq!(
        err.reason, "REQUEST_OK (subscription) received on responder side",
        "responder 側の受信として拒否されること"
    );
    assert_eq!(server.state(), SessionState::Closing);
    match drain_until_close(&mut server) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_ROLE_VIOLATION),
        _ => unreachable!("CloseSession イベントが発行されること"),
    }
}

// ─── 受信順の処理、応答順、fill の非 coalescing ──────────────────
//
// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "REQUEST_UPDATE messages MUST be
// processed in order" / "REQUEST_UPDATE_OKs MUST be returned in the order the
// REQUEST_UPDATEs were received". FILL_PARAMETERS を含む更新は合体できず
// (§9.19.15 (FILL PARAMETERS Parameter))、その前後が coalescing の境界になる。
// 節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。

/// PAUSED 1 個を持つ REQUEST_UPDATE のパラメータを作る
fn paused_update_params(paused: u8) -> MessageParameters {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(paused),
    });
    parameters
}

/// FILL_PARAMETERS (内側は空) 1 個を持つ REQUEST_UPDATE のパラメータを作る
fn fill_update_params() -> MessageParameters {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_FILL_PARAMETERS,
    };
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(MessageParameters::new()),
    });
    parameters
}

/// LOCATION_FILTER 1 個を持つ REQUEST_UPDATE のパラメータを作る
fn location_filter_update_params(filter: LocationFilter) -> MessageParameters {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(filter),
    });
    parameters
}

/// client (subscriber) から REQUEST_UPDATE を送り、server (publisher) に受信させる
fn send_subscription_update(
    client: &mut Session,
    server: &mut Session,
    rid: u64,
    parameters: MessageParameters,
) {
    client
        .send_request_update(rid, parameters)
        .expect("テストフィクスチャの前提条件を満たす");
    let (stream_rid, message) = take_send_on_stream(client);
    assert_eq!(stream_rid, rid, "購読の bidi stream に送ること");
    server
        .recv_stream_message(rid, message)
        .expect("REQUEST_UPDATE の受信に成功すること");
}

/// 指定の SETUP Option で SUBSCRIBE / SUBSCRIBE_OK を確立する
///
/// Range Filter を送るには peer (server) の MAX_FILTER_RANGES 宣言が必要であり
/// (draft-ietf-moq-transport-23 §9.1.6 (MAX FILTER RANGES))、累積上限の判定には
/// server 自身の宣言が必要になる。
fn establish_subscribe_with_setup(
    client_opts: SetupOptions,
    server_opts: SetupOptions,
) -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair_with_options(client_opts, server_opts);
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");
    (client, server, rid)
}

/// FILL_PARAMETERS の境界を挟んでも、先行グループで設定した Range Filter の型は消えない
///
/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): "In REQUEST_UPDATE, Length of 0
/// removes the filter; non-zero replaces it entirely. If a filter parameter is omitted
/// from REQUEST_UPDATE, it is unchanged."
///
/// FILL_PARAMETERS を含む更新は合体できない (§9.19.15 (FILL PARAMETERS Parameter)) ため、
/// 未応答の更新は fill の前後でグループに分かれる。後続グループに現れない型は先行グループの
/// 設定を維持しなければならないが、4 型を丸ごと置き換える実装では消えてしまう。
#[test]
fn range_filter_types_survive_fill_boundary() {
    use shiguredo_moqt::message_parameter::{
        PARAM_OBJECTID_FILTER, PARAM_SUBGROUP_FILTER, RangeFilterSet,
    };

    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());

    // 1 通目: SUBGROUP_FILTER (SetID=0, 0..=1)
    let mut first = MessageParameters::new();
    first.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, first);
    // 2 通目: FILL_PARAMETERS (内側は空)。合体の境界になる
    send_subscription_update(&mut client, &mut server, rid, fill_update_params());
    // 3 通目: OBJECTID_FILTER (SetID=0, 10..=20)
    let mut third = MessageParameters::new();
    third.push(range_filter(PARAM_OBJECTID_FILTER, 0, 10, 20));
    send_subscription_update(&mut client, &mut server, rid, third);

    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.pending_update_params.len(),
        3,
        "fill の前後が境界となり 3 グループになること"
    );
    assert!(
        subscription.pending_update_params[1].has_fill_parameters,
        "2 通目が fill を含むグループであること"
    );

    // 1 通目の応答: SUBGROUP_FILTER だけが適用される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    let subgroup_filter = vec![RangeFilterSet {
        set_id: 0,
        property_type: None,
        ranges: vec![(0, Some(1))],
    }];
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.range_filters.subgroup, subgroup_filter,
        "1 通目の SUBGROUP_FILTER が適用されること"
    );
    assert!(
        subscription.range_filters.object_id.is_empty(),
        "1 通目では OBJECTID_FILTER は設定されていないこと"
    );

    // 2 通目 (fill) の応答: パラメータを持たないため状態は不変
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.range_filters.subgroup, subgroup_filter,
        "fill グループの適用で先行グループの SUBGROUP_FILTER が消えないこと"
    );
    assert!(
        subscription.range_filters.object_id.is_empty(),
        "fill グループ自体は OBJECTID_FILTER を設定しないこと"
    );

    // 3 通目の応答: OBJECTID_FILTER が加わり、SUBGROUP_FILTER も維持される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("3 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.range_filters.subgroup, subgroup_filter,
        "3 通目に現れない SUBGROUP_FILTER が維持されること"
    );
    assert_eq!(
        subscription.range_filters.object_id,
        vec![RangeFilterSet {
            set_id: 0,
            property_type: None,
            ranges: vec![(10, Some(20))],
        }],
        "3 通目の OBJECTID_FILTER が適用されること"
    );
    assert!(
        subscription.pending_update_params.is_empty(),
        "すべてのグループへ応答するとキューが空になること"
    );
}

/// FILL_PARAMETERS の境界を挟んだ Length=0 の更新で、先行グループの型が削除される
///
/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): "In REQUEST_UPDATE, Length of 0
/// removes the filter"。省略 (不変) と Length=0 (削除) を区別する必要がある。
#[test]
fn range_filter_removal_survives_fill_boundary() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_SUBGROUP_FILTER,
    };

    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());

    // 1 通目: SUBGROUP_FILTER (0..=1)
    let mut first = MessageParameters::new();
    first.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, first);
    // 2 通目: FILL_PARAMETERS (境界)
    send_subscription_update(&mut client, &mut server, rid, fill_update_params());
    // 3 通目: SUBGROUP_FILTER を Length=0 で削除
    let mut third = MessageParameters::new();
    third.push(MessageParameter {
        param_type: PARAM_SUBGROUP_FILTER,
        value: MessageParameterValue::LengthPrefixed(vec![]),
    });
    send_subscription_update(&mut client, &mut server, rid, third);

    // 1 通目の応答でフィルタが設定される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .range_filters
            .subgroup
            .is_empty(),
        "1 通目の SUBGROUP_FILTER が適用されること"
    );

    // 2 通目 (fill) の応答では削除されない (省略は不変)
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .range_filters
            .subgroup
            .is_empty(),
        "fill グループの適用でフィルタが削除されないこと"
    );

    // 3 通目の応答 (Length=0) で削除される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("3 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        subscription.range_filters.subgroup.is_empty(),
        "Length=0 の更新で SUBGROUP_FILTER が削除されること"
    );
    assert!(
        subscription.range_filters.is_empty(),
        "他の型も設定されていないこと"
    );
}

/// fill 境界を挟んだ異なる型の Range Filter が応答ごとに適用され、Pass 判定が追随する
///
/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters) の「省略は不変・非ゼロは全置換・
/// Length=0 は削除」と、§3.3.3 (Combining Filters) の
/// "Pass = (NOT Paused) AND Location Filters AND Range Filters" を、publisher 側の
/// 送信 API (`send_subgroup_object`) で検証する。先行グループの型が後続グループの適用で
/// 消えると、通過するはずの Object が `LocalFilterMismatch` で拒否される。
#[test]
fn range_filter_types_apply_in_receive_order_with_pass_evaluation() {
    use shiguredo_moqt::message_parameter::{PARAM_OBJECTID_FILTER, PARAM_SUBGROUP_FILTER};
    use shiguredo_moqt::session::types::SendRequestError;

    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());

    // 1 通目: SUBGROUP_FILTER (0..=1)
    let mut first = MessageParameters::new();
    first.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, first);
    // 2 通目: FILL_PARAMETERS (境界、フィルタは変更しない)
    send_subscription_update(&mut client, &mut server, rid, fill_update_params());
    // 3 通目: OBJECTID_FILTER (10..=20)
    let mut third = MessageParameters::new();
    third.push(range_filter(PARAM_OBJECTID_FILTER, 0, 10, 20));
    send_subscription_update(&mut client, &mut server, rid, third);

    // 受信順に応答する。1 通目で subgroup 0..=1 が適用される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);

    // subgroup 0 は通過し、subgroup 2 は拒否される
    server
        .send_subgroup_header(
            DataStreamId(80),
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: None,
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("subgroup header の送信に成功すること");
    server
        .send_subgroup_object(DataStreamId(80), 1, None)
        .expect("subgroup 0 は SUBGROUP_FILTER を満たすこと");
    server
        .send_subgroup_header(
            DataStreamId(81),
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(2),
                publisher_priority: None,
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("subgroup header の送信に成功すること");
    let err = server
        .send_subgroup_object(DataStreamId(81), 1, None)
        .expect_err("subgroup 2 は SUBGROUP_FILTER を満たさないこと");
    assert!(
        matches!(err, SendRequestError::LocalFilterMismatch),
        "SUBGROUP_FILTER 不一致は LocalFilterMismatch であること: {err:?}"
    );

    // 2 通目 (fill) の応答ではフィルタは不変。subgroup 3 は引き続き拒否される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    server
        .send_subgroup_header(
            DataStreamId(82),
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(3),
                publisher_priority: None,
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("subgroup header の送信に成功すること");
    let err = server
        .send_subgroup_object(DataStreamId(82), 1, None)
        .expect_err("fill の応答後も SUBGROUP_FILTER が維持されること");
    assert!(
        matches!(err, SendRequestError::LocalFilterMismatch),
        "fill の応答でフィルタが消えていないこと: {err:?}"
    );

    // 3 通目の応答で OBJECTID_FILTER が AND される。subgroup 0 でも Object 5 は範囲外
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("3 通目の REQUEST_UPDATE_OK を送れること");
    let _ = take_send_on_stream(&mut server);
    let err = server
        .send_subgroup_object(DataStreamId(80), 5, None)
        .expect_err("Object 5 は OBJECTID_FILTER (10..=20) を満たさないこと");
    assert!(
        matches!(err, SendRequestError::LocalFilterMismatch),
        "OBJECTID_FILTER 不一致は LocalFilterMismatch であること: {err:?}"
    );
    // Object 15 は両方の型を満たす (subgroup 0 AND object 10..=20)
    server
        .send_subgroup_object(DataStreamId(80), 15, None)
        .expect("subgroup 0 と Object 15 は両方のフィルタを満たすこと");
    // subgroup 2 は Object 15 でも SUBGROUP_FILTER を満たさない
    let err = server
        .send_subgroup_object(DataStreamId(81), 15, None)
        .expect_err("subgroup 2 は OBJECTID_FILTER を満たしても拒否されること");
    assert!(
        matches!(err, SendRequestError::LocalFilterMismatch),
        "先行グループの SUBGROUP_FILTER が維持されていること: {err:?}"
    );
}

/// 受理された更新と拒否された更新が混在しても、OK と ERROR が受信順に送出される
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "REQUEST_UPDATE_OKs MUST be returned
/// in the order the REQUEST_UPDATEs were received."
///
/// 1 通目は受理され未応答のまま残り、2 通目は受信時の累積 Range Filter 検証で拒否される。
/// 拒否を即時送出すると 1 通目の OK より先に ERROR が出てしまうため、拒否も受信順の
/// キューに積み、1 通目の OK の直後に ERROR を送出する。
#[test]
fn accepted_and_rejected_updates_respond_in_receive_order() {
    use shiguredo_moqt::error::{PUBLISH_DONE_UPDATE_FAILED, REQUEST_INVALID_FILTER};
    use shiguredo_moqt::message_parameter::{PARAM_OBJECTID_FILTER, PARAM_SUBGROUP_FILTER};

    // 自側 (server) の MAX_FILTER_RANGES=1。2 通目の累積 2 個が上限を超える
    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), opts_with(0x06, 1));

    // 1 通目: SUBGROUP_FILTER 1 Range → 受理
    let mut first = MessageParameters::new();
    first.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, first);
    // 2 通目: OBJECTID_FILTER 1 Range → 単体では上限内だが累積 2 で超過 → 拒否
    let mut second = MessageParameters::new();
    second.push(range_filter(PARAM_OBJECTID_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, second);

    // アプリへ通知されるのは受理した 1 通目だけであり、拒否はまだ送出されない
    let mut received = 0;
    while let Some(event) = server.poll_event() {
        match event {
            SessionEvent::RequestUpdateReceived { request_id, .. } => {
                assert_eq!(request_id, rid);
                received += 1;
            }
            SessionEvent::SendOnStream { message, .. } => {
                panic!("先行グループの応答前に送信してはいけない: {message:?}")
            }
            SessionEvent::CloseSession(err) => panic!("セッションを閉じてはいけない: {err:?}"),
            _ => {}
        }
    }
    assert_eq!(received, 1, "拒否した更新はアプリへ通知しないこと");
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.pending_update_params.len(),
        2,
        "受理グループと拒否グループが受信順に残ること"
    );
    assert!(
        !subscription.pending_update_params[0].is_rejection(),
        "先頭は受理した 1 通目であること"
    );
    assert!(
        subscription.pending_update_params[1].is_rejection(),
        "拒否した 2 通目は拒否グループとして積まれること"
    );

    // 1 通目の OK を送ると、その直後に 2 通目の ERROR が送出される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 通目の REQUEST_UPDATE_OK を送れること");
    let (stream_rid, ok, ok_fin) = take_send_on_stream_with_fin(&mut server);
    assert_eq!(stream_rid, rid);
    assert!(
        matches!(ok, ControlMessage::RequestOk(_)),
        "1 通目の OK が最初に送出されること: {ok:?}"
    );
    assert!(!ok_fin, "REQUEST_UPDATE_OK は stream を閉じないこと");

    let (stream_rid, error, error_fin) = take_send_on_stream_with_fin(&mut server);
    assert_eq!(stream_rid, rid);
    match error {
        ControlMessage::RequestError(err) => assert_eq!(
            err.error_code, REQUEST_INVALID_FILTER,
            "拒否理由は INVALID_FILTER であること"
        ),
        other => panic!("2 番目は REQUEST_ERROR であること: {other:?}"),
    }
    assert!(
        !error_fin,
        "PUBLISH_DONE が続くため REQUEST_ERROR では FIN しないこと"
    );

    let (stream_rid, done, done_fin) = take_send_on_stream_with_fin(&mut server);
    assert_eq!(stream_rid, rid);
    match done {
        ControlMessage::PublishDone(done) => assert_eq!(
            done.status_code, PUBLISH_DONE_UPDATE_FAILED,
            "失敗した更新の購読は UPDATE_FAILED で終端すること"
        ),
        other => panic!("REQUEST_ERROR の後は PUBLISH_DONE であること: {other:?}"),
    }
    assert!(done_fin, "PUBLISH_DONE が最終メッセージで FIN されること");

    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.state,
        SubscriptionState::Terminated,
        "拒否した更新で購読が終端すること"
    );
    assert!(
        subscription.pending_update_params.is_empty(),
        "終端時に未応答グループが解放されること"
    );
}

/// 自側 MAX_REQUEST_UPDATES が 0 でも未応答グループ数に実装上限がある
///
/// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES): 既定値 0 は
/// "the endpoint does not limit REQUEST_UPDATE concurrency" である。しかし
/// FILL_PARAMETERS を含む更新は合体できない (§9.19.15) ため、peer 入力だけで未応答グループが
/// 増え続ける。実装上限を超えたらセッションを閉じ、メモリを有限に保つ。
#[test]
fn pending_update_groups_have_implementation_limit_without_peer_limit() {
    use shiguredo_moqt::error::SESSION_TOO_MANY_REQUEST_UPDATES;
    use shiguredo_moqt::session::types::MAX_PENDING_UPDATE_GROUPS;

    // 既定構成では自側 MAX_REQUEST_UPDATES を宣言しない (0 = 無制限)
    let (mut client, mut server, rid) = establish_subscribe_track(1);
    for expected in 1..=MAX_PENDING_UPDATE_GROUPS {
        send_subscription_update(&mut client, &mut server, rid, fill_update_params());
        assert_eq!(
            server
                .subscription(rid)
                .expect("テストフィクスチャの前提条件を満たす")
                .pending_update_params
                .len(),
            expected,
            "FILL_PARAMETERS を含む更新ごとに未応答グループが増えること"
        );
    }

    // 上限を超える更新はセッションを閉じる
    client
        .send_request_update(rid, fill_update_params())
        .expect("REQUEST_UPDATE の送信に成功すること");
    let (_, update) = take_send_on_stream(&mut client);
    let err = server
        .recv_stream_message(rid, update)
        .expect_err("実装上限を超えた REQUEST_UPDATE は拒否されること");
    assert_eq!(
        err.code, SESSION_TOO_MANY_REQUEST_UPDATES,
        "未応答更新の過多は TOO_MANY_REQUEST_UPDATES で閉じること"
    );
    match drain_until_close(&mut server) {
        SessionEvent::CloseSession(err) => assert_eq!(
            err.code, SESSION_TOO_MANY_REQUEST_UPDATES,
            "CloseSession も同じコードであること"
        ),
        other => panic!("CloseSession が期待されたが {other:?} だった"),
    }
}

/// pause → fill → resume の REQUEST_UPDATE は受信順に処理され、応答も受信順に返る
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は合体後の累積結果のみを適用する
/// ことを許すが、FILL_PARAMETERS を含む更新は合体できない (§9.19.15)。本テストは
/// fill の前後が境界になり、3 つの更新が 3 グループとして受信順に保持されること、
/// REQUEST_UPDATE_OK の個数が受信数と一致し、各 OK で適用される状態が受信順の
/// 中間状態 (pause → fill → resume) になることを固定する。
///
/// fill は PAUSED=1 の時点で処理されるため fill fetch stream を開かない
/// (draft-ietf-moq-transport-23 §3.1.1 (Pausing Subscriptions))。中間の fill が
/// 後続の resume (PAUSED=0) に置き換えられて開設されてはならない。
#[test]
fn request_updates_are_processed_in_receive_order() {
    let (mut client, mut server, rid) = establish_subscribe_track(1);
    send_subscription_update(&mut client, &mut server, rid, paused_update_params(1));
    send_subscription_update(&mut client, &mut server, rid, fill_update_params());
    send_subscription_update(&mut client, &mut server, rid, paused_update_params(0));

    // 受信イベントは 3 件。fill fetch stream は開かない (fill 時点は paused)。
    let mut received = 0;
    let mut opened_fill = 0;
    while let Some(event) = server.poll_event() {
        match event {
            SessionEvent::RequestUpdateReceived { parameters, .. } => {
                received += 1;
                if received == 2 {
                    assert!(
                        parameters.fill_parameters().is_some(),
                        "FILL を運んだメッセージ自体はアプリへ通知されること"
                    );
                }
            }
            SessionEvent::OpenFillFetchStream { .. } => opened_fill += 1,
            SessionEvent::CloseSession(err) => {
                panic!("REQUEST_UPDATE の受信でセッションが閉じてはいけない: {err:?}")
            }
            _ => {}
        }
    }
    assert_eq!(received, 3, "REQUEST_UPDATE ごとに通知されること");
    assert_eq!(
        opened_fill, 0,
        "paused の時点で届いた fill は resume の値で開設されないこと"
    );

    // 3 つの更新が受信順の 3 グループとして保持され、まだ状態は変わっていない
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.pending_update_params.len(),
        3,
        "fill の前後が境界となり 3 グループになること"
    );
    assert_eq!(
        subscription
            .pending_update_params
            .iter()
            .map(|group| group.has_fill_parameters)
            .collect::<Vec<_>>(),
        vec![false, true, false],
        "fill を含むグループだけが境界として印されること"
    );
    assert!(
        subscription
            .pending_update_params
            .iter()
            .all(|group| group.parameters.fill_parameters().is_none()),
        "FILL_PARAMETERS は subscription 状態として保持されないこと"
    );
    assert!(!subscription.paused, "応答前は PAUSED を適用しないこと");

    // 応答ごとに先頭グループが適用され、状態が受信順の中間状態になる
    for (expected_paused, expected_remaining) in [(true, 2_usize), (true, 1), (false, 0)] {
        server
            .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
            .expect("REQUEST_UPDATE_OK の送信に成功すること");
        let (stream_rid, message, fin) = take_send_on_stream_with_fin(&mut server);
        assert_eq!(stream_rid, rid, "購読の bidi stream に応答すること");
        assert!(
            matches!(message, ControlMessage::RequestOk(_)),
            "REQUEST_UPDATE_OK で応答すること: {message:?}"
        );
        assert!(!fin, "REQUEST_UPDATE_OK は request stream を閉じないこと");
        let subscription = server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            subscription.paused, expected_paused,
            "応答したグループまでの PAUSED が適用されること"
        );
        assert_eq!(
            subscription.pending_update_params.len(),
            expected_remaining,
            "応答したグループだけがキューから取り除かれること"
        );
    }
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established,
        "REQUEST_UPDATE_OK の応答で購読は維持されること"
    );
}

/// fill を含む更新は後続の Location Filter と合体せず、応答時点で個別に適用される
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 通常の更新は合体して累積結果のみを
/// 適用できるが、FILL_PARAMETERS を含む更新は合体できない (§9.19.15)。そのため
/// fill + LOCATION_FILTER=X の更新に続く LOCATION_FILTER=Y は別グループになり、
/// fill の応答 (REQUEST_UPDATE_OK) では X が、次の応答で Y が適用される。
/// 合体してしまうと最初の応答で Y が適用され、中間の fill が後続値に置き換わる。
#[test]
fn fill_update_is_not_coalesced_with_later_location_filter() {
    let (mut client, mut server, rid) = establish_subscribe_track(1);
    let filter_x = LocationFilter::AbsoluteRangeWithEnd {
        start: Location {
            group_id: 0,
            object_id: 0,
        },
        end_group_delta: 1,
        end_object: 0,
    };
    let filter_y = LocationFilter::AbsoluteRangeWithEnd {
        start: Location {
            group_id: 0,
            object_id: 0,
        },
        end_group_delta: 2,
        end_object: 0,
    };

    // 1 通目: FILL + LOCATION_FILTER=X、2 通目: LOCATION_FILTER=Y
    let mut first = fill_update_params();
    first.merge_from(&location_filter_update_params(filter_x));
    send_subscription_update(&mut client, &mut server, rid, first);
    // 2 通目は、ローカル送信 API の LOCATION_FILTER 直列化条件を経由せずに直接流し込む。
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1000,
                parameters: location_filter_update_params(filter_y),
            }),
        )
        .expect("2 通目の REQUEST_UPDATE を受信できること");

    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.pending_update_params.len(),
        2,
        "fill の前後が境界となり 2 グループになること"
    );
    assert!(
        subscription.pending_update_params[0].has_fill_parameters,
        "1 通目が fill を含むグループであること"
    );
    assert!(
        !subscription.pending_update_params[1].has_fill_parameters,
        "2 通目は後続の通常グループであること"
    );

    // 1 通目の応答では X が適用され、後続の Y に置き換わらない
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK の送信に成功すること");
    let _ = take_send_on_stream(&mut server);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.filter,
        Some(filter_x),
        "fill を含む更新の応答では受信した時点のフィルタが適用されること"
    );
    assert_eq!(
        subscription.filter_end,
        Some(Location {
            group_id: 1,
            object_id: 0,
        }),
        "解決済みの終端も適用したグループのフィルタに追随すること"
    );

    // 2 通目の応答で Y が適用される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK の送信に成功すること");
    let _ = take_send_on_stream(&mut server);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.filter,
        Some(filter_y),
        "2 通目の応答で後続のフィルタが適用されること"
    );
    assert_eq!(
        subscription.filter_end,
        Some(Location {
            group_id: 2,
            object_id: 0,
        }),
        "解決済みの終端も 2 通目のフィルタに追随すること"
    );
    assert!(
        subscription.pending_update_params.is_empty(),
        "応答したグループがキューから取り除かれること"
    );
}

/// 片方向の FIN は cancel ではなく、未応答の更新と応答経路を維持する
///
/// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure): FIN は
/// 「その方向にもうメッセージを送らない」表明であり request cancellation ではない。
/// したがって responder は FIN の後も REQUEST_UPDATE_OK を返す MUST
/// (§9.5 (REQUEST_UPDATE)) を果たす必要がある。未応答の更新は破棄せず受信順のまま保持し、
/// 応答がすべて返ってから PUBLISH_DONE + FIN で完了させる。
#[test]
fn peer_fin_keeps_pending_updates_until_responses_are_sent() {
    use shiguredo_moqt::message::ReasonPhrase;
    use shiguredo_moqt::session::types::{RequestStreamEnd, TerminationReason};

    let (mut client, mut server, rid) = establish_subscribe_track(1);
    send_subscription_update(&mut client, &mut server, rid, paused_update_params(1));
    send_subscription_update(&mut client, &mut server, rid, fill_update_params());
    send_subscription_update(&mut client, &mut server, rid, paused_update_params(0));
    while server.poll_event().is_some() {}

    // requester (subscriber) の片方向 FIN。server は responder なので request を維持する
    server
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("片方向 FIN の受信に成功すること");
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.state,
        SubscriptionState::Established,
        "requester の FIN だけでは subscription を終端しないこと"
    );
    assert_eq!(
        subscription.pending_update_params.len(),
        3,
        "未応答の更新は FIN の後も保持されること"
    );

    // FIN の後も未応答の更新へ受信順に応答できる
    for expected_paused in [true, true, false] {
        server
            .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
            .expect("片方向 FIN の後も REQUEST_UPDATE_OK を送れること");
        let (stream_rid, message, fin) = take_send_on_stream_with_fin(&mut server);
        assert_eq!(stream_rid, rid);
        assert!(
            matches!(message, ControlMessage::RequestOk(_)),
            "REQUEST_UPDATE_OK で応答すること: {message:?}"
        );
        assert!(!fin, "REQUEST_UPDATE_OK はまだ stream を閉じないこと");
        assert_eq!(
            server
                .subscription(rid)
                .expect("テストフィクスチャの前提条件を満たす")
                .paused,
            expected_paused,
            "FIN の後も応答したグループまでの PAUSED が適用されること"
        );
    }
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .is_empty(),
        "すべての更新へ応答するとキューが空になること"
    );

    // 自側の最終メッセージ (PUBLISH_DONE) + FIN で両方向が閉じ、request が完了する
    server
        .send_publish_done(
            rid,
            0x2,
            0,
            ReasonPhrase::new("done").expect("空でない reason phrase である"),
        )
        .expect("PUBLISH_DONE の送信に成功すること");
    let mut terminated = None;
    while let Some(event) = server.poll_event() {
        if let SessionEvent::RequestTerminated {
            request_id, reason, ..
        } = event
            && request_id == rid
        {
            terminated = Some(reason);
        }
    }
    assert_eq!(
        terminated,
        Some(TerminationReason::PeerStreamFin),
        "両方向の FIN が揃うと request が完了すること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("終端した subscription は cleanup まで残ること")
            .state,
        SubscriptionState::Terminated
    );
}

/// peer の RESET_STREAM (cancel) は未応答の更新を破棄する
///
/// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): cancel は
/// 開いている方向を打ち切る。応答を返す経路が無くなるため、適用待ちの更新を保持し続けない
/// (draft §9.5 (REQUEST_UPDATE) の未応答キューと MAX_REQUEST_UPDATES のクレジットを解放する)。
#[test]
fn peer_cancel_discards_pending_updates() {
    use shiguredo_moqt::session::types::{RequestStreamEnd, TerminationReason};

    let (mut client, mut server, rid) = establish_subscribe_track(1);
    send_subscription_update(&mut client, &mut server, rid, paused_update_params(1));
    send_subscription_update(&mut client, &mut server, rid, fill_update_params());
    while server.poll_event().is_some() {}
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .len(),
        2,
        "cancel の前は未応答の更新が保持されていること"
    );

    server
        .recv_request_stream_closed(
            rid,
            RequestStreamEnd::Reset {
                error_code: Some(0x1),
                reliable_size: None,
            },
        )
        .expect("cancel の受信に成功すること");

    let subscription = server
        .subscription(rid)
        .expect("終端した subscription は cleanup まで残ること");
    assert_eq!(
        subscription.state,
        SubscriptionState::Terminated,
        "cancel で subscription が終端すること"
    );
    assert!(
        subscription.pending_update_params.is_empty(),
        "cancel で未応答の更新が破棄されること"
    );
    let mut terminated = None;
    while let Some(event) = server.poll_event() {
        if let SessionEvent::RequestTerminated {
            request_id, reason, ..
        } = event
            && request_id == rid
        {
            terminated = Some(reason);
        }
    }
    assert_eq!(
        terminated,
        Some(TerminationReason::PeerStreamReset {
            error_code: Some(0x1)
        }),
        "cancel の理由が RequestTerminated で通知されること"
    );
}

/// request_update の送信側は、LOCATION_FILTER 更新の直列化条件を守ること
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 受信側は処理を合体できるため、
/// 未応答の LOCATION_FILTER 更新が 1 件だけになるよう送信側で直列化する。未応答の
/// 更新がある間は LOCATION_FILTER を含む更新を送れず、LOCATION_FILTER 更新が未応答の
/// 間は次の REQUEST_UPDATE を送れない。
#[test]
fn request_update_location_filter_is_serialized() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
        PARAM_PAUSED,
    };
    let (mut client, mut server, rid) = establish_subscribe_track(900);
    let mut pending_filter = MessageParameters::new();
    pending_filter.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
    });
    client
        .send_request_update(rid, pending_filter)
        .expect("REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受信できること");

    // LOCATION_FILTER 更新が未応答の間は次の REQUEST_UPDATE を送れない
    let mut next = MessageParameters::new();
    next.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let err = client
        .send_request_update(rid, next)
        .expect_err("未応答の LOCATION_FILTER 更新中の送信は拒否されること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "拒否された送信で PAUSED が適用されないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter,
        None,
        "拒否された送信でフィルタが適用されないこと"
    );

    // REQUEST_UPDATE_OK を受信するとフィルタが確定し、次の更新を送れる
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("REQUEST_UPDATE_OK を受信できること");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter
            .is_some(),
        "REQUEST_UPDATE_OK でフィルタが確定すること"
    );

    // 通常の更新が未応答の間に LOCATION_FILTER 更新は送れない
    let mut normal = MessageParameters::new();
    normal.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, normal)
        .expect("LOCATION_FILTER を含まない更新は送信できること");
    let mut filter_again = MessageParameters::new();
    filter_again.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
    });
    let err = client
        .send_request_update(rid, filter_again)
        .expect_err("未応答の通常更新中の LOCATION_FILTER 更新は拒否されること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// LARGEST_OBJECT のない REQUEST_UPDATE_OK は既存の largest_location にフォールバックしない
///
/// draft-ietf-moq-transport-23 §3.3.1 / §9.19.17: 相対フィルタは OK の LARGEST_OBJECT で
/// 解決する。SUBSCRIBE_OK で largest_location {5, 3} を保存していても、OK に
/// LARGEST_OBJECT がなければ Largest Object なしの {0, 0} になる。
#[test]
fn request_update_ok_without_largest_does_not_fall_back_to_previous_largest() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LARGEST_OBJECT,
        PARAM_LOCATION_FILTER,
    };
    let (mut client, mut server) = establish_pair();
    let mut subscribe_ok_params = MessageParameters::new();
    subscribe_ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 5,
            object: 3,
        },
    });
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, subscribe) = take_send_request(&mut client);
    server
        .recv_request(subscribe)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 1, subscribe_ok_params, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .largest_location,
        Some(Location {
            group_id: 5,
            object_id: 3,
        }),
        "テスト前提: SUBSCRIBE_OK の LARGEST_OBJECT が保存されていること"
    );

    let mut update_params = MessageParameters::new();
    update_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    client
        .send_request_update(rid, update_params)
        .expect("REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受信できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("REQUEST_UPDATE_OK を受信できること");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(Location {
            group_id: 0,
            object_id: 0,
        }),
        "LARGEST_OBJECT のない OK は既存の largest_location にフォールバックしないこと"
    );
}

/// 合体グループの途中 OK 後に後続 REQUEST_UPDATE が届くと、新しいグループになる
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 合体グループは更新数分の OK を
/// 返す MUST がある。最初の OK で適用済みになったグループに後続更新を合体させず、
/// 残りの OK が揃うまで先行グループを維持する。
#[test]
fn partially_applied_group_starts_new_group() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server, rid) = establish_subscribe_track(910);
    let mut first = MessageParameters::new();
    first.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, first)
        .expect("1 通目の REQUEST_UPDATE を送信できること");
    let (_, update1) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update1)
        .expect("1 通目の REQUEST_UPDATE を受信できること");
    let mut second = MessageParameters::new();
    second.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, second)
        .expect("2 通目の REQUEST_UPDATE を送信できること");
    let (_, update2) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update2)
        .expect("2 通目の REQUEST_UPDATE を受信できること");

    // 1 回目の OK で累積結果 PAUSED=0 が適用され、残数 1 のグループが残る
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 回目の REQUEST_UPDATE_OK を送信できること");
    let (_, ok1) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok1)
        .expect("1 回目の REQUEST_UPDATE_OK を受信できること");
    assert!(
        !server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .paused,
        "1 回目の OK で累積結果が適用されること"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .len(),
        1,
        "合体グループは残数があるためキューに残ること"
    );

    // 適用済みグループの残数がある間に 3 通目が届くと新しいグループになる
    let mut third = MessageParameters::new();
    third.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1000,
                parameters: third,
            }),
        )
        .expect("3 通目の REQUEST_UPDATE を受信できること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params
            .len(),
        2,
        "適用済みグループに合体せず新しいグループが積まれること"
    );

    // 2 回目の OK は先行グループを完了させる。3 通目はまだ適用しない
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 回目の REQUEST_UPDATE_OK を送信できること");
    let (_, ok2) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok2)
        .expect("2 回目の REQUEST_UPDATE_OK を受信できること");
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(!sub.paused, "2 回目の OK では再適用されないこと");
    assert_eq!(
        sub.pending_update_params.len(),
        1,
        "先行グループだけがキューから取り除かれること"
    );

    // 3 回目の OK で 3 通目が適用される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("3 回目の REQUEST_UPDATE_OK を送信できること");
    let _ = take_send_on_stream(&mut server);
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(sub.paused, "3 回目の OK で後続更新が適用されること");
    assert!(sub.pending_update_params.is_empty());
}

/// REQUEST_UPDATE_OK の LARGEST_OBJECT は、要求受信後、応答送信までの最大を使う
///
/// draft-ietf-moq-transport-23 §3.1.4 / §3.3.1: publisher が REQUEST_UPDATE を処理して
/// REQUEST_UPDATE_OK を送る時点の Largest Object が基準になる。要求受信後に Object を
/// 公開した場合、その後の OK に載る最新値で両端が解決しなければならない。
#[test]
fn request_update_ok_uses_largest_at_response_time() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, MessageParameter, MessageParameterValue, PARAM_LOCATION_FILTER,
    };
    use shiguredo_moqt::stream::subgroup::SubgroupIdMode;
    let (mut client, mut server, rid) = establish_subscribe_track(920);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 0,
        }),
    });
    client
        .send_request_update(rid, params)
        .expect("REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受信できること");
    // 要求受信後に Object {1, 0} を公開する
    let stream_id = DataStreamId(220);
    let header = SubgroupHeader {
        track_alias: 920,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(stream_id, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_UPDATE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("REQUEST_UPDATE_OK を受信できること");
    let expected = Location {
        group_id: 2,
        object_id: 0,
    };
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "送信側は応答時点の最新 Largest Object で解決すること"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .filter_start,
        Some(expected),
        "受信側も OK の最新 LARGEST_OBJECT で同じ値に解決すること"
    );
}

/// 合体グループの残り OK が揃うまで、後続の拒否グループの REQUEST_ERROR を送出しない
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 応答は受信順に返す MUST がある。
/// 2 通の通常更新を合体させ、最初の OK の後に 3 通目が累積 Range Filter 超過で拒否された
/// 場合でも、2 通目の OK を返すまでは後続の REQUEST_ERROR を送出してはならない。
#[test]
fn coalesced_group_delays_following_rejection_until_all_oks() {
    use shiguredo_moqt::error::{PUBLISH_DONE_UPDATE_FAILED, REQUEST_INVALID_FILTER};
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_OBJECTID_FILTER, PARAM_PAUSED,
        PARAM_SUBGROUP_FILTER,
    };
    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), opts_with(0x06, 1));

    // 1 通目: 受理される SUBGROUP_FILTER、2 通目: PAUSED=1 (合体)
    let mut first = MessageParameters::new();
    first.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, first);
    let mut second = MessageParameters::new();
    second.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    send_subscription_update(&mut client, &mut server, rid, second);
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .pending_update_params[0]
            .remaining_updates,
        2,
        "2 通の通常更新が 1 グループに合体すること"
    );

    // 1 回目の OK で累積パラメータが適用されるが、グループは残数 1 で残る
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("1 回目の REQUEST_UPDATE_OK を送信できること");
    let (_, ok1, _) = take_send_on_stream_with_fin(&mut server);
    assert!(matches!(ok1, ControlMessage::RequestOk(_)));
    let group = &server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .pending_update_params[0];
    assert_eq!(group.remaining_updates, 1);
    assert!(group.applied);

    // 3 通目: 累積 Range Filter 2 個で MAX_FILTER_RANGES=1 を超えるため拒否される
    let mut third = MessageParameters::new();
    third.push(range_filter(PARAM_OBJECTID_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, third);
    let subscription = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(subscription.pending_update_params.len(), 2);
    assert!(subscription.pending_update_params[1].is_rejection());
    // 先行グループの残り OK が未送出なので REQUEST_ERROR はまだ出ない
    while let Some(event) = server.poll_event() {
        if let SessionEvent::SendOnStream { message, .. } = event {
            panic!("先行グループの残り OK 前に送信してはいけない: {message:?}");
        }
    }

    // 2 回目の OK で先行グループが完了し、その後に REQUEST_ERROR が送出される
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("2 回目の REQUEST_UPDATE_OK を送信できること");
    let (_, ok2, _) = take_send_on_stream_with_fin(&mut server);
    assert!(matches!(ok2, ControlMessage::RequestOk(_)));
    let (_, error, _) = take_send_on_stream_with_fin(&mut server);
    match error {
        ControlMessage::RequestError(err) => assert_eq!(
            err.error_code, REQUEST_INVALID_FILTER,
            "拒否理由は INVALID_FILTER であること"
        ),
        other => panic!("OK の次は REQUEST_ERROR であること: {other:?}"),
    }
    let (_, done, _) = take_send_on_stream_with_fin(&mut server);
    match done {
        ControlMessage::PublishDone(done) => assert_eq!(
            done.status_code, PUBLISH_DONE_UPDATE_FAILED,
            "拒否された更新で購読が UPDATE_FAILED で終端すること"
        ),
        other => panic!("REQUEST_ERROR の次は PUBLISH_DONE であること: {other:?}"),
    }
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
}

/// subscriber の Range Filter 更新は送信時に適用され、追加・置換・削除・省略不変を満たす
#[test]
fn subscriber_range_filter_update_applies_immediately_with_add_replace_delete() {
    use shiguredo_moqt::message_parameter::{
        PARAM_OBJECTID_FILTER, PARAM_PRIORITY_FILTER, PARAM_SUBGROUP_FILTER, RangeFilterSet,
    };

    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());
    let set = |set_id, start, end| RangeFilterSet {
        set_id,
        property_type: None,
        ranges: vec![(start, Some(end))],
    };

    // 追加: SUBGROUP_FILTER 0..=1
    let mut add = MessageParameters::new();
    add.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, add);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在すること")
            .range_filters
            .subgroup,
        vec![set(0, 0, 1)],
        "送信直後に SUBGROUP_FILTER が反映されること"
    );

    // 置換と削除: OBJECTID_FILTER を追加し、SUBGROUP_FILTER を Length 0 で削除
    let mut replace = MessageParameters::new();
    replace.push(range_filter(PARAM_OBJECTID_FILTER, 0, 10, 20));
    replace.push(MessageParameter {
        param_type: PARAM_SUBGROUP_FILTER,
        value: MessageParameterValue::LengthPrefixed(Vec::new()),
    });
    send_subscription_update(&mut client, &mut server, rid, replace);
    let subscription = client
        .subscription(rid)
        .expect("subscription が存在すること");
    assert!(
        subscription.range_filters.subgroup.is_empty(),
        "Length 0 で対象型が削除されること"
    );
    assert_eq!(
        subscription.range_filters.object_id,
        vec![set(0, 10, 20)],
        "非ゼロの指定で置換されること"
    );

    // 別型の追加: 省略した OBJECTID_FILTER は維持する
    let mut add_priority = MessageParameters::new();
    add_priority.push(range_filter(PARAM_PRIORITY_FILTER, 0, 1, 2));
    send_subscription_update(&mut client, &mut server, rid, add_priority);
    let subscription = client
        .subscription(rid)
        .expect("subscription が存在すること");
    assert_eq!(
        subscription.range_filters.object_id,
        vec![set(0, 10, 20)],
        "省略した型の従来値を維持すること"
    );
    assert_eq!(subscription.range_filters.priority, vec![set(0, 1, 2)]);
}

/// Range Filter 更新の検証失敗ではローカル状態を変更しない
#[test]
fn subscriber_range_filter_update_validation_failure_keeps_state() {
    let (mut client, _server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());
    let mut params = MessageParameters::new();
    params.push(range_filter(
        shiguredo_moqt::message_parameter::PARAM_SUBGROUP_FILTER,
        0,
        0,
        1,
    ));
    params.push(MessageParameter {
        param_type: shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID,
        value: MessageParameterValue::VarInt(0),
    });
    assert!(
        client.send_request_update(rid, params).is_err(),
        "scope 違反のパラメータを含む REQUEST_UPDATE は拒否されること"
    );
    assert!(
        client
            .subscription(rid)
            .expect("subscription が存在すること")
            .range_filters
            .is_empty(),
        "検証失敗では Range Filters を更新しないこと"
    );
}

/// FILL_PARAMETERS 内側の Range Filters は購読の range_filters に適用しない
#[test]
fn subscriber_fill_inner_range_filters_do_not_update_subscription() {
    use shiguredo_moqt::message_parameter::{
        PARAM_FILL_PARAMETERS, PARAM_OBJECTID_FILTER, PARAM_SUBGROUP_FILTER,
    };

    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());
    let mut inner = MessageParameters::new();
    inner.push(range_filter(PARAM_OBJECTID_FILTER, 0, 10, 20));
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(inner),
    });
    params.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    send_subscription_update(&mut client, &mut server, rid, params);
    let subscription = client
        .subscription(rid)
        .expect("subscription が存在すること");
    assert_eq!(
        subscription.range_filters.subgroup.len(),
        1,
        "外側の SUBGROUP_FILTER は適用されること"
    );
    assert!(
        subscription.range_filters.object_id.is_empty(),
        "FILL 内側の OBJECTID_FILTER は購読に適用しないこと"
    );
}

/// publisher 側の subscription では subscriber 用の Range Filter 適用を行わない
#[test]
fn publisher_subscription_does_not_apply_outgoing_range_filters() {
    use shiguredo_moqt::message_parameter::PARAM_SUBGROUP_FILTER;

    let (mut client, mut server) =
        establish_pair_with_options(max_filter_options(), max_filter_options());
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            11,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("PUBLISH を送信できること");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("PUBLISH を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("PUBLISH_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("PUBLISH_OK を受理できること");

    let mut params = MessageParameters::new();
    params.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    client
        .send_request_update(rid, params)
        .expect("publisher 側から REQUEST_UPDATE を送信できること");
    assert!(
        client
            .subscription(rid)
            .expect("subscription が存在すること")
            .range_filters
            .is_empty(),
        "publisher 側の subscription には適用しないこと"
    );
}

/// REQUEST_UPDATE_ERROR では即時適用済みの Range Filters を戻さず購読を終端する
#[test]
fn subscriber_range_filter_update_error_terminates_without_rollback() {
    use shiguredo_moqt::message::ReasonPhrase;
    use shiguredo_moqt::message_parameter::PARAM_SUBGROUP_FILTER;

    let (mut client, mut server, rid) =
        establish_subscribe_with_setup(SetupOptions::new(), max_filter_options());
    let mut params = MessageParameters::new();
    params.push(range_filter(PARAM_SUBGROUP_FILTER, 0, 0, 1));
    client
        .send_request_update(rid, params)
        .expect("Range Filter 付き REQUEST_UPDATE を送信できること");
    let (_, message) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, message)
        .expect("REQUEST_UPDATE を受理できること");
    server
        .send_request_error(
            rid,
            0x36,
            100,
            ReasonPhrase::new("invalid filter".to_string()).expect("理由句を作れること"),
            ErrorDetails::new(),
        )
        .expect("REQUEST_ERROR を送信できること");
    let (_, error) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, error)
        .expect("REQUEST_ERROR を受理できること");
    let subscription = client
        .subscription(rid)
        .expect("subscription が存在すること");
    assert_eq!(
        subscription.state,
        SubscriptionState::Terminated,
        "REQUEST_ERROR で購読が終端されること"
    );
    assert_eq!(
        subscription.range_filters.subgroup.len(),
        1,
        "即時適用済みのフィルタはロールバックしないこと"
    );
}
