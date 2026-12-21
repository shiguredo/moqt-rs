//! PUBLISH_DONE / STOP_SENDING / drain / overrun のテスト

use super::*;

/// PUBLISH 起点 subscription の subscriber は Established で PUBLISH_DONE を受けると FIN する
///
/// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure): responder の FIN は
/// request 完了の合図である。PUBLISH 起点では PUBLISH を受けた subscriber が responder であり、
/// PUBLISH_DONE の受信で自側が送るべきメッセージが無くなる。
#[test]
fn publish_origin_subscriber_finishes_on_publish_done() {
    let (mut client, mut server) = establish_pair();
    // client が PUBLISH を送り、server が受信して subscriber responder になる
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            910,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server (subscriber) が PUBLISH_OK を返して Established にする
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("PUBLISH_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("PUBLISH_OK の受信に成功すること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );

    // PUBLISH_OK の送信直後には FIN しない (publisher が REQUEST_UPDATE を送りうる)
    while let Some(e) = server.poll_event() {
        assert!(
            !matches!(e, SessionEvent::FinishRequestStream { .. }),
            "PUBLISH_OK の時点では FIN しないこと"
        );
    }

    // publisher が PUBLISH_DONE を送る
    server
        .recv_stream_message(
            rid,
            ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
                status_code: 0x2,
                stream_count: 0,
                reason: shiguredo_moqt::message::ReasonPhrase::new("ended")
                    .expect("正当な reason phrase である"),
            }),
        )
        .expect("PUBLISH_DONE の受信に成功すること");

    let mut saw_finish = false;
    let mut saw_done = false;
    while let Some(e) = server.poll_event() {
        match e {
            SessionEvent::FinishRequestStream { request_id } => {
                assert_eq!(request_id, rid);
                saw_finish = true;
            }
            SessionEvent::PublishDoneReceived { request_id, .. } => {
                assert_eq!(request_id, rid);
                saw_done = true;
            }
            _ => {}
        }
    }
    assert!(saw_done, "PublishDoneReceived が発行されること");
    assert!(
        saw_finish,
        "PUBLISH_DONE の受信で responder が送信方向を FIN で閉じること"
    );
}

/// Pending(Publisher) で PUBLISH_DONE を受けても FIN しない
///
/// draft-ietf-moq-transport-23 §6.4.2.2: "An endpoint MUST NOT send a FIN on a direction of a
/// request stream until it has sent all required messages on that direction for its request
/// type." PUBLISH_OK 未送信の状態で FIN すると peer に request 失敗と扱われる。
#[test]
fn publish_origin_subscriber_does_not_finish_in_pending() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            911,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // PUBLISH_OK を送らずに PUBLISH_DONE を受ける
    server
        .recv_stream_message(
            rid,
            ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
                status_code: 0x2,
                stream_count: 0,
                reason: shiguredo_moqt::message::ReasonPhrase::new("ended")
                    .expect("正当な reason phrase である"),
            }),
        )
        .expect("PUBLISH_DONE の受信に成功すること");
    while let Some(e) = server.poll_event() {
        assert!(
            !matches!(e, SessionEvent::FinishRequestStream { .. }),
            "Pending(Publisher) では FIN しないこと"
        );
    }
}

/// 既に Terminated の subscription で PUBLISH_DONE(UPDATE_FAILED) を受けても FIN しない
///
/// この経路は SUBSCRIBE 起点 requester の事象であり、requester 側の FIN は
/// `recv_request_stream_closed` の既存経路が担う。
#[test]
fn terminated_subscription_does_not_finish_on_publish_done() {
    use shiguredo_moqt::error::REQUEST_DOES_NOT_EXIST;
    let (mut client, mut server) = establish_pair();
    // client が PUBLISH を送り、server が subscriber responder になる
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            912,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_OK で Established にする
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(shiguredo_moqt::message::RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    // server (subscriber) が REQUEST_ERROR を返して Terminated にする
    server
        .send_request_error(
            rid,
            REQUEST_DOES_NOT_EXIST,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("no").expect("正当な reason phrase である"),
            ErrorDetails::new(),
        )
        .expect("REQUEST_ERROR の送信に成功すること");
    while server.poll_event().is_some() {}
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );

    // publisher が PUBLISH_DONE(UPDATE_FAILED) を送る
    server
        .recv_stream_message(
            rid,
            ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
                status_code: shiguredo_moqt::error::PUBLISH_DONE_UPDATE_FAILED,
                stream_count: 0,
                reason: shiguredo_moqt::message::ReasonPhrase::new("")
                    .expect("空の reason phrase は常に正当である"),
            }),
        )
        .expect("Terminated (未記録) への PUBLISH_DONE は受理されること");
    while let Some(e) = server.poll_event() {
        assert!(
            !matches!(e, SessionEvent::FinishRequestStream { .. }),
            "既に Terminated の subscription では FIN しないこと"
        );
    }
}

/// PUBLISH_DONE 送信 → subscriber 側で Terminated 遷移と PublishDoneReceived イベント発行
#[test]
fn publish_done_full_cycle() {
    let (mut client, mut server) = establish_pair();
    // Server が publisher のペンディングを用意 (Client は subscriber)
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 2, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    server
        .send_publish_done(
            rid,
            0x2,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    let mut got_event = false;
    while let Some(e) = client.poll_event() {
        if let SessionEvent::PublishDoneReceived { status_code, .. } = e {
            assert_eq!(status_code, 0x2);
            got_event = true;
        }
    }
    assert!(got_event);
}

/// 認可失効で購読を終える PUBLISH_DONE の EXPIRED_AUTH_TOKEN (0x7) がそのまま通知されること
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "A publisher that ends a subscription
/// because the authorization token that authorized it has expired SHOULD send PUBLISH_DONE
/// with status code EXPIRED_AUTH_TOKEN." §12.4 (Publish Done Codes) は同コードを 0x7 と定義し、
/// §16.12.3 (PUBLISH_DONE Codes) のレジストリに載る。受信側の正規化
/// (`normalize_publish_done_code`) で INTERNAL_ERROR (0x0) に落ちないため、アプリは
/// 「認可が失効した」原因を保持したまま再認可などの判断に使える。
#[test]
fn publish_done_expired_auth_token_is_not_normalized() {
    use shiguredo_moqt::error::{PUBLISH_DONE_EXPIRED_AUTH_TOKEN, normalize_publish_done_code};

    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 2, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    server
        .send_publish_done(
            rid,
            PUBLISH_DONE_EXPIRED_AUTH_TOKEN,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("auth token expired")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut got_status = None;
    while let Some(e) = client.poll_event() {
        if let SessionEvent::PublishDoneReceived { status_code, .. } = e {
            got_status = Some(status_code);
        }
    }
    assert_eq!(got_status, Some(PUBLISH_DONE_EXPIRED_AUTH_TOKEN));
    assert_eq!(
        normalize_publish_done_code(PUBLISH_DONE_EXPIRED_AUTH_TOKEN),
        PUBLISH_DONE_EXPIRED_AUTH_TOKEN,
        "EXPIRED_AUTH_TOKEN は正規化で INTERNAL_ERROR に落ちないこと"
    );
}

#[test]
fn publish_done_drain_waits_for_timeout_and_open_stream_close() {
    let (mut client, mut server) = establish_pair();
    client.tick(1_000);

    let rid = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            delivery_timeout_params(100),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(
            rid,
            9,
            MessageParameters::new(),
            track_properties_with_delivery_timeout(40),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .delivery_timeouts
            .effective_object_ms,
        Some(40)
    );

    let header = SubgroupHeader {
        track_alias: 9,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(40), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(40), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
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

    // publisher 側で 1 本の subgroup stream を開閉し published_stream_count を 1 にする
    // (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): announce する stream_count は publisher が実際に開いた本数と一致する必要がある)
    let publisher_stream = DataStreamId(100);
    server
        .send_subgroup_header(publisher_stream, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_data_stream_closed(publisher_stream, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .published_count,
        1
    );

    server
        .send_publish_done(
            rid,
            0x2,
            1,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(subscription.state, SubscriptionState::Terminated);
    let publish_done = subscription
        .publish_done
        .as_ref()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(publish_done.drain.duration_ms, 40);
    assert_eq!(publish_done.drain.deadline_ms, Some(1_040));
    assert!(!publish_done.drain.expired);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    assert!(client.forget_subscription(rid).is_none());

    client
        .recv_data_stream_closed(DataStreamId(40), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    // 終端後は索引から除去される (二重終端は unknown stream id で fail する)
    let err = client
        .recv_data_stream_closed(DataStreamId(40), RequestStreamEnd::Fin)
        .expect_err("終端済み stream の再終端は fail すること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));

    client.tick(1_039);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    client.tick(1_040);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
    assert!(client.forget_subscription(rid).is_some());
}

/// PUBLISH_DONE 受信時点で stream_count を超過していれば、drain timer を待たずに
/// open stream が全て閉じた瞬間に cleanup_ready になる
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// "A subscriber MAY discard subscription state earlier, at the cost of potentially not
/// delivering some late objects to the application." (早期破棄の MAY) /
/// "If a subscriber receives more streams for a subscription than specified in Stream Count,
/// it MAY close the session with a PROTOCOL_VIOLATION." (overrun 時の session close MAY)
#[test]
fn publish_done_overrun_allows_early_cleanup_after_open_streams_close() {
    let (mut client, mut server) = establish_pair();
    client.tick(1_000);

    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 9, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // publisher が 1 本の subgroup stream を開く
    let header = SubgroupHeader {
        track_alias: 9,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(40), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(40), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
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

    // PUBLISH_DONE で stream_count=0 を宣言する → 既存の 1 本で overrun が確定
    server
        .send_publish_done(
            rid,
            0x2,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun)
    );
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    assert!(client.forget_subscription(rid).is_none());

    // open stream が閉じれば drain timer を待たずに回収可能
    client
        .recv_data_stream_closed(DataStreamId(40), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    // 終端後は索引から除去される (二重終端は unknown stream id で fail する)
    let err = client
        .recv_data_stream_closed(DataStreamId(40), RequestStreamEnd::Fin)
        .expect_err("終端済み stream の再終端は fail すること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
    assert!(client.forget_subscription(rid).is_some());
}

/// stream_count_overrun 確定後に open stream が閉じると GOAWAY drain blocker から外れる
#[test]
fn publish_done_overrun_removes_goaway_drain_blocker() {
    let (mut client, mut server) = establish_pair();
    client.tick(1_000);

    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 9, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // client が GOAWAY を送信して draining を開始
    client
        .send_goaway(Vec::new(), 10_000)
        .expect("テストフィクスチャの前提条件を満たす");
    let snapshot = client.goaway_drain_snapshot();
    assert!(
        snapshot.blocking_subscription_request_ids.contains(&rid),
        "確立済み subscription が GOAWAY drain blocker になること"
    );
    assert!(!snapshot.ready());

    // publisher が 1 本の subgroup stream を開いてから PUBLISH_DONE stream_count=0 を送る
    let header = SubgroupHeader {
        track_alias: 9,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(40), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(40), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    server
        .send_publish_done(
            rid,
            0x2,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // open stream が残っている間はまだ blocker
    let snapshot = client.goaway_drain_snapshot();
    assert!(
        snapshot.blocking_subscription_request_ids.contains(&rid),
        "open stream 残存時は GOAWAY drain blocker が外れないこと"
    );
    assert!(!snapshot.ready());

    // open stream が閉じれば overrun により即座に blocker から外れる
    client
        .recv_data_stream_closed(DataStreamId(40), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    let snapshot = client.goaway_drain_snapshot();
    assert!(
        !snapshot.blocking_subscription_request_ids.contains(&rid),
        "overrun 確定後に open stream が閉じると GOAWAY drain blocker から外れること"
    );
    assert!(snapshot.ready());
}

#[test]
fn effective_delivery_timeout_uses_min_non_zero_values() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            delivery_timeout_params(300),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .delivery_timeouts
            .effective_object_ms,
        Some(300)
    );
    server
        .send_subscribe_ok(
            rid,
            12,
            MessageParameters::new(),
            track_properties_with_delivery_timeout(100),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .delivery_timeouts
            .publisher_object_ms,
        Some(100)
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .delivery_timeouts
            .effective_object_ms,
        Some(100)
    );
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription.delivery_timeouts.subscriber_object_ms,
        Some(300)
    );
    assert_eq!(
        subscription.delivery_timeouts.publisher_object_ms,
        Some(100)
    );
    assert_eq!(
        subscription.delivery_timeouts.effective_object_ms,
        Some(100)
    );
}

#[test]
fn effective_delivery_timeout_uses_non_zero_value_when_other_side_is_zero() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), delivery_timeout_params(0))
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(
            rid,
            13,
            MessageParameters::new(),
            track_properties_with_delivery_timeout(250),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(subscription.delivery_timeouts.subscriber_object_ms, Some(0));
    assert_eq!(
        subscription.delivery_timeouts.publisher_object_ms,
        Some(250)
    );
    assert_eq!(
        subscription.delivery_timeouts.effective_object_ms,
        Some(250)
    );
}

#[test]
fn publish_done_tracks_stream_count_overrun() {
    let (mut client, mut server, rid) = establish_subscribe_track(10);

    // publisher 側で 1 本の subgroup stream を開閉し published_stream_count を 1 にする
    // (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): announce する stream_count は publisher が実際に開いた本数と一致する必要がある)
    let publisher_stream = DataStreamId(100);
    let publisher_header = SubgroupHeader {
        track_alias: 10,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(publisher_stream, rid, &publisher_header)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_data_stream_closed(publisher_stream, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .published_count,
        1
    );

    server
        .send_publish_done(
            rid,
            0x2,
            1,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun)
    );

    let first_header = SubgroupHeader {
        track_alias: 10,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(41), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(41), &first_header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun)
    );

    let second_header = SubgroupHeader {
        track_alias: 10,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(42), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(42), &second_header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun)
    );
}

/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// subscriber が sentinel を受信した場合、後続で subgroup stream を多数受信しても
/// `publish_done.stream_count_overrun` は `false` を維持する
/// (sentinel = publisher が exact 数を表明していないため比較対象が存在しない)。
#[test]
fn peer_publish_done_with_sentinel_does_not_set_overrun() {
    let (mut client, _server, rid) = establish_subscribe_track(804);
    // 受信側の overrun 判定のみを検証するため PublishDone を直接組み立てる
    // (送信側の stream_count 検証は send_publish_done_* テストと PBT が担保する)
    let done = ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
        status_code: 0x2,
        stream_count: PUBLISH_DONE_STREAM_COUNT_UNKNOWN,
        reason: shiguredo_moqt::message::ReasonPhrase::new("ended")
            .expect("テストフィクスチャの前提条件を満たす"),
    });
    client
        .recv_stream_message(rid, done)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun)
    );

    // sentinel 受信後に subgroup stream を 2 本受信しても overrun フラグは立たない
    for (sg_id, stream_id_value) in [(0u64, 70u64), (1u64, 71u64)] {
        let header = SubgroupHeader {
            track_alias: 804,
            group_id: 1,
            subgroup_id: SubgroupIdMode::Explicit(sg_id),
            publisher_priority: Some(1),
            has_properties: false,
            end_of_group: false,
            first_object: false,
        };
        client
            .recv_data_stream_type(DataStreamId(stream_id_value), 0x14)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            client
                .recv_subgroup_header(DataStreamId(stream_id_value), &header)
                .expect("テストフィクスチャの前提条件を満たす"),
            TrackDataAcceptance::Accepted
        );
    }
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun)
    );
}

/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// published_stream_count == 0 では sentinel を送れず PROTOCOL_VIOLATION になる
#[test]
fn send_publish_done_rejects_sentinel_without_streams() {
    let (_client, mut server, rid) = establish_subscribe_track(810);
    let err = server
        .send_publish_done(
            rid,
            0x2,
            PUBLISH_DONE_STREAM_COUNT_UNKNOWN,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect_err("0 stream では sentinel を送れないこと");
    assert_eq!(
        err.code, SESSION_PROTOCOL_VIOLATION,
        "sentinel は PROTOCOL_VIOLATION で拒否されること"
    );
}

/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// published_stream_count == 0 では stream_count == 0 が許可される
#[test]
fn send_publish_done_accepts_zero_without_streams() {
    let (_client, mut server, rid) = establish_subscribe_track(811);
    server
        .send_publish_done(
            rid,
            0x2,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("0 stream では 0 が許可されること");
}

/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// published_stream_count > 0 では sentinel が許可される
#[test]
fn send_publish_done_accepts_sentinel_with_streams() {
    let (_client, mut server, rid) = establish_subscribe_track(812);
    let pre_stream_id = DataStreamId(89);
    server
        .send_subgroup_header(
            pre_stream_id,
            rid,
            &SubgroupHeader {
                track_alias: 812,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_data_stream_closed(pre_stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_publish_done(
            rid,
            0x2,
            PUBLISH_DONE_STREAM_COUNT_UNKNOWN,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("stream を開いていれば sentinel が許可されること");
}

/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// exact 数不明時の sentinel は `2^64 - 1` (`u64::MAX`) である。
#[test]
fn publish_done_stream_count_unknown_is_u64_max() {
    assert_eq!(
        PUBLISH_DONE_STREAM_COUNT_UNKNOWN,
        u64::MAX,
        "sentinel は draft-ietf-moq-transport-23 §9.9 の 2^64 - 1 であること"
    );
}

/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// `stream_count = u64::MAX` の PUBLISH_DONE を受信でき、subscriber 側で
/// stream 数が `u64::MAX` として届き overrun は立たない。
#[test]
fn peer_publish_done_with_u64_max_does_not_set_overrun() {
    let (mut client, _server, rid) = establish_subscribe_track(805);
    // 受信側の overrun 判定のみを検証するため PublishDone を直接組み立てる
    // (送信側の stream_count 検証は send_publish_done_* テストと PBT が担保する)
    let done = ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
        status_code: 0x2,
        stream_count: u64::MAX,
        reason: shiguredo_moqt::message::ReasonPhrase::new("ended")
            .expect("テストフィクスチャの前提条件を満たす"),
    });
    client
        .recv_stream_message(rid, done)
        .expect("テストフィクスチャの前提条件を満たす");
    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription
            .publish_done
            .as_ref()
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_count,
        u64::MAX,
        "u64::MAX が Session 間で round-trip すること"
    );
    assert!(
        !subscription
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun),
        "sentinel 受信時は overrun を立てないこと"
    );

    // sentinel 受信後に subgroup stream を受信しても overrun フラグは立たない
    let header = SubgroupHeader {
        track_alias: 805,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(72), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(72), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .is_some_and(|p| p.stream_count_overrun),
        "後発 stream 受信後も sentinel の overrun は立たないこと"
    );
}

/// subscriber 側の STOP_SENDING 通知で subscription が Terminated になる
/// (I/O 層が QUIC STOP_SENDING を発行したことを session に通知)
#[test]
fn stop_sending_terminates_subscription() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, m) = take_send_request(&mut client);
    server
        .recv_request(m)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 3, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    client
        .stop_sending(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
    // draft-ietf-moq-transport-23 §3.1.2: REQUEST_ERROR → 即時破棄可能
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
}

/// draft-ietf-moq-transport-23 §3.1 (Subscriptions): STOP_SENDING は Pending (Subscriber) or Established から。
/// Pending(Publisher) (自側 my_role=Subscriber で peer initiated via PUBLISH) からは不可。
#[test]
fn stop_sending_in_pending_publisher_errors() {
    let (mut client, mut server) = establish_pair();
    // server が PUBLISH 送信、client は Pending(Publisher) な subscriber responder
    let rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut server);
    client
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_publisher()
    );
    let err = client.stop_sending(rid).unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // 状態は遷移していない (Terminated になっていない)
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_publisher()
    );
}

/// draft-ietf-moq-transport-23 §3.1 (Subscriptions): PUBLISH_DONE は Pending (Publisher) or Established から。
/// Pending(Subscriber) (peer が SUBSCRIBE の initiator で自側 my_role=Publisher responder)
/// からは送信不可。
#[test]
fn send_publish_done_in_pending_subscriber_errors() {
    let (mut client, mut server) = establish_pair();
    // client が SUBSCRIBE 送信、server は Pending(Subscriber) な publisher responder
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_subscriber()
    );
    let err = server
        .send_publish_done(
            rid,
            0,
            0,
            shiguredo_moqt::message::ReasonPhrase::new(String::new())
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_subscriber()
    );
}

/// 受信側: Pending(Subscriber) 状態 (自側 my_role=Subscriber, 自側が initiator) で
/// peer から PUBLISH_DONE を受信することは state machine 上ありえない
/// (publisher は Pending(Publisher)/Established からしか送れない)。受信時は
/// PROTOCOL_VIOLATION でセッションを閉じる。
#[test]
fn peer_publish_done_in_pending_subscriber_closes_session() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // client 側は Pending(Subscriber) のまま SUBSCRIBE_OK を受信していない
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .is_pending_subscriber()
    );
    let done = ControlMessage::PublishDone(shiguredo_moqt::message::PublishDone {
        status_code: 0,
        stream_count: 0,
        reason: shiguredo_moqt::message::ReasonPhrase::new(String::new())
            .expect("テストフィクスチャの前提条件を満たす"),
    });
    let err = client.recv_stream_message(rid, done).unwrap_err();
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    assert_eq!(client.state(), SessionState::Closing);
}

/// forget_subscription で Track Alias が再利用できる
#[test]
fn forget_subscription_allows_track_alias_reuse() {
    let (_, mut server) = establish_pair();
    server
        .recv_request(ControlMessage::Subscribe(
            shiguredo_moqt::message::Subscribe {
                request_id: 0,

                track_namespace: ns(&[b"live"]),
                track_name: b"cam".to_vec(),
                parameters: MessageParameters::new(),
            },
        ))
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(0, 42, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let _ = take_send_on_stream(&mut server);
    server
        .send_publish_done(
            0,
            0,
            0,
            shiguredo_moqt::message::ReasonPhrase::new(String::new())
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let _ = take_send_on_stream(&mut server);
    server
        .forget_subscription(0)
        .expect("テストフィクスチャの前提条件を満たす");

    // 同じ alias=42 を別 Track で再利用
    let rid2 = server
        .send_publish(
            ns(&[b"other"]),
            b"cam2".to_vec(),
            42,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid2)
            .expect("テストフィクスチャの前提条件を満たす")
            .track_alias,
        Some(42)
    );
}

// ─── 受信 fill fetch stream の Stream Count 集計 (draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE)) ─────

/// drain timer 40ms を持つ subscription を確立する
///
/// 返り値は (subscriber, publisher, request_id)。
fn establish_fill_test_subscription() -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
    client.tick(1_000);
    let rid = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            delivery_timeout_params(100),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(
            rid,
            9,
            MessageParameters::new(),
            track_properties_with_delivery_timeout(40),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    (client, server, rid)
}

/// subscriber が fill fetch stream の受信を開始する
fn recv_fill_fetch_header(client: &mut Session, stream_id: DataStreamId, request_id: u64) {
    client
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_fetch_header(stream_id, &FetchHeader { request_id })
        .expect("fill 用 FETCH_HEADER は受理されること");
}

/// publisher が fill fetch stream を `count` 本開いて閉じ、published_count を `count` にする
///
/// `send_publish_done` は宣言する stream_count と published_count の一致を要求するため、
/// テストで fill 込みの Stream Count を検証するには publisher 側の実数を作る必要がある。
fn publish_and_close_fill_streams(server: &mut Session, rid: u64, stream_base: u64, count: u64) {
    for offset in 0..count {
        let stream_id = DataStreamId(stream_base + offset);
        server
            .send_fill_fetch_header(stream_id, rid)
            .expect("テストフィクスチャの前提条件を満たす");
        server
            .send_fetch_data_stream_closed(stream_id)
            .expect("テストフィクスチャの前提条件を満たす");
    }
}

/// publisher が PUBLISH_DONE を送り subscriber が受信する
fn send_and_recv_publish_done(
    server: &mut Session,
    client: &mut Session,
    rid: u64,
    stream_count: u64,
) {
    server
        .send_publish_done(
            rid,
            0x2,
            stream_count,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(server);
    client
        .recv_stream_message(rid, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// 受信 fill fetch stream は Stream Count 集計と cleanup_ready の open 判定に含まれる
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): Stream Count は fill fetch stream を含み、
/// "destroys subscription state once all open streams for the subscription have closed" の
/// open stream 判定にも fill を含む。
#[test]
fn fill_fetch_streams_count_toward_stream_count_and_cleanup() {
    let (mut client, mut server, rid) = establish_fill_test_subscription();

    // fill fetch stream を 2 本受信して open のままにする
    recv_fill_fetch_header(&mut client, DataStreamId(300), rid);
    recv_fill_fetch_header(&mut client, DataStreamId(301), rid);
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .incoming_subgroup_count,
        2,
        "Stream Count の集計に fill fetch stream を含むこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .open_incoming_subgroup_count,
        2
    );

    // fill 込みの exact 数 2 を宣言した PUBLISH_DONE は overrun しない
    publish_and_close_fill_streams(&mut server, rid, 400, 2);
    send_and_recv_publish_done(&mut server, &mut client, rid, 2);
    let overrun = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .publish_done
        .as_ref()
        .expect("PUBLISH_DONE を記録済み")
        .stream_count_overrun;
    assert!(!overrun, "fill を含む exact 数では overrun しないこと");

    // drain timer 満了後も open の fill stream が残る間は回収できない
    client.tick(1_040);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    // 1 本 FIN で閉じても、まだ open stream が残る間は回収できない
    client
        .recv_data_stream_closed(DataStreamId(300), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .open_incoming_subgroup_count,
        1
    );
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    // 2 本目を閉じると回収できる
    client
        .recv_data_stream_closed(DataStreamId(301), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
}

/// fill fetch stream を STOP_SENDING で cancel すると open 数が減り回収できる
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
/// "A subscriber can cancel a fill fetch stream independently using STOP_SENDING."
#[test]
fn fill_fetch_stream_stop_sending_decrements_open_count() {
    let (mut client, mut server, rid) = establish_fill_test_subscription();

    recv_fill_fetch_header(&mut client, DataStreamId(310), rid);
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .incoming_subgroup_count,
        1
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .open_incoming_subgroup_count,
        1
    );
    publish_and_close_fill_streams(&mut server, rid, 410, 1);
    send_and_recv_publish_done(&mut server, &mut client, rid, 1);
    // drain timer が未満了で overrun も無い間は回収できない
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));

    client
        .send_data_stream_stop_sending(DataStreamId(310))
        .expect("fill fetch stream の STOP_SENDING は受理されること");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .open_incoming_subgroup_count,
        0
    );
    // drain timer 満了で回収できる
    client.tick(1_040);
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
}

/// fill 込みの実数より少ない Stream Count を宣言すると overrun を検出する
#[test]
fn fill_fetch_stream_overrun_detected() {
    let (mut client, mut server, rid) = establish_fill_test_subscription();

    recv_fill_fetch_header(&mut client, DataStreamId(320), rid);
    // 実数 1 (fill) に対し stream_count=0 を宣言する
    send_and_recv_publish_done(&mut server, &mut client, rid, 0);
    let overrun = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .publish_done
        .as_ref()
        .expect("PUBLISH_DONE を記録済み")
        .stream_count_overrun;
    assert!(overrun, "fill 取りこぼしによる過少申告を検出すること");

    // overrun 確定でも open fill stream が残る間は回収できない
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    // RESET で閉じると drain timer を待たずに回収できる
    client
        .recv_data_stream_closed(
            DataStreamId(320),
            RequestStreamEnd::Reset {
                error_code: Some(0),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
}

/// PUBLISH_DONE の後に遅延到着した fill fetch stream を受理し、overrun を検出する
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): "Because PUBLISH_DONE is sent on a
/// request stream, it is likely to arrive at the receiver before late-arriving objects,
/// and often even late-opening streams."
#[test]
fn late_fill_fetch_header_after_publish_done_is_accepted() {
    let (mut client, mut server, rid) = establish_fill_test_subscription();

    // 実数 0 を宣言した PUBLISH_DONE を受信する
    send_and_recv_publish_done(&mut server, &mut client, rid, 0);
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .expect("PUBLISH_DONE を記録済み")
            .stream_count_overrun
    );

    // drain 中に fill fetch stream が遅延到着しても受理し、Stream Count 集計に加算する
    recv_fill_fetch_header(&mut client, DataStreamId(330), rid);
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .incoming_subgroup_count,
        1
    );
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .expect("PUBLISH_DONE を記録済み")
            .stream_count_overrun,
        "遅延 fill stream の加算で過少申告を検出すること"
    );
    // open 中の遅延 fill stream が残る間は回収できない
    assert_eq!(client.subscription_cleanup_ready(rid), Some(false));
    // FIN で閉じると overrun 確定により drain timer を待たず回収できる
    client
        .recv_data_stream_closed(DataStreamId(330), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.subscription_cleanup_ready(rid), Some(true));
}

/// Stream Count の累計は close で減算されず、close 済み + 遅延到着の合計で overrun を判定する
#[test]
fn fill_fetch_stream_overrun_counts_closed_and_late_streams() {
    let (mut client, mut server, rid) = establish_fill_test_subscription();

    // 1 本目は PUBLISH_DONE 前に FIN で閉じる (累計のみ残る)
    recv_fill_fetch_header(&mut client, DataStreamId(340), rid);
    client
        .recv_data_stream_closed(DataStreamId(340), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .incoming_subgroup_count,
        1
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .stream_counts
            .open_incoming_subgroup_count,
        0
    );

    // 実数 1 を宣言した PUBLISH_DONE は overrun しない
    publish_and_close_fill_streams(&mut server, rid, 420, 1);
    send_and_recv_publish_done(&mut server, &mut client, rid, 1);
    assert!(
        !client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .expect("PUBLISH_DONE を記録済み")
            .stream_count_overrun
    );

    // drain 中に 2 本目の fill が遅延到着すると累計 2 > 1 で overrun になる
    // (累計を close で減算する実装では 1 のままとなり、この過少申告を検出できない)
    recv_fill_fetch_header(&mut client, DataStreamId(341), rid);
    assert!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .publish_done
            .as_ref()
            .expect("PUBLISH_DONE を記録済み")
            .stream_count_overrun,
        "close 済み fill の累計を保持して overrun を判定すること"
    );
}

/// requester の FIN 後に responder が拒否した場合も、保留 PUBLISH_DONE の送信で
/// request が終端する
///
/// draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure) は FIN を方向ごとの
/// 終端として定義し cancel と区別するため、requester の FIN では request を終端しない。
/// §9.9 (PUBLISH_DONE) の MUST NOT により open 中の outgoing data stream がある間は
/// PUBLISH_DONE を保留し、全 stream 終端後に送る。その送信が自側の送信方向を閉じるため、
/// 保留経路でも peer FIN 受信済みなら `RequestTerminated(PeerStreamFin)` が発行される。
#[test]
fn pending_publish_done_flush_terminates_request_after_requester_fin() {
    use shiguredo_moqt::error::REQUEST_INVALID_FILTER;
    use shiguredo_moqt::message::RequestUpdate;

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

    // 保留の条件を作るため open 中の outgoing subgroup stream を 1 本持つ
    // (PUBLISH_DONE は全 stream 終端まで送れない)
    server
        .send_subgroup_header(
            DataStreamId(1),
            sub_rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(128),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // requester (subscriber) が送信方向を FIN で閉じる
    server
        .recv_request_stream_closed(sub_rid, RequestStreamEnd::Fin)
        .expect("requester の FIN は responder の subscription を終端しないこと");
    assert_eq!(
        server
            .subscription(sub_rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established,
        "requester の FIN 後も responder 側の subscription は Established を維持すること"
    );

    // Range Filter 1 個を持つ REQUEST_UPDATE を MAX_FILTER_RANGES=0 の peer へ送るため、
    // REQUEST_UPDATE を直接注入して INVALID_FILTER で拒否させる
    let mut rejected = MessageParameters::new();
    rejected.push(one_range_subgroup_filter_with_set_id(0));
    server
        .recv_stream_message(
            sub_rid,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: sub_rid + 2,
                parameters: rejected,
            }),
        )
        .expect("INVALID_FILTER 拒否は Result::Ok (セッションは維持)");
    let mut saw_rejection = false;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::SendOnStream {
            message: ControlMessage::RequestError(err),
            fin,
            ..
        } = e
        {
            assert_eq!(err.error_code, REQUEST_INVALID_FILTER);
            assert!(
                !fin,
                "PUBLISH_DONE が続くため REQUEST_ERROR では FIN しない"
            );
            saw_rejection = true;
        }
    }
    assert!(
        saw_rejection,
        "INVALID_FILTER の REQUEST_ERROR が発行されること"
    );

    // 最後の outgoing stream を終端すると保留 PUBLISH_DONE が FIN 付きで送られ、
    // そこで request の終端が確定する
    server
        .send_data_stream_closed(DataStreamId(1), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, msg, fin) = take_send_on_stream_with_fin(&mut server);
    assert!(matches!(msg, ControlMessage::PublishDone(_)));
    assert!(fin, "PUBLISH_DONE は FIN で送られること");
    let mut got = false;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::RequestTerminated {
            request_id,
            kind: RequestKind::Subscribe,
            reason: TerminationReason::PeerStreamFin,
        } = e
        {
            assert_eq!(request_id, sub_rid);
            got = true;
        }
    }
    assert!(
        got,
        "保留 PUBLISH_DONE の flush でも RequestTerminated(PeerStreamFin) が発行されること"
    );
}

/// PUBLISH 起点 publisher 役で自側 REQUEST_UPDATE の失敗応答を受けた後、peer FIN が届いても
/// PUBLISH_DONE(UPDATE_FAILED) と request の終端が失われない
///
/// QUIC の FIN はその方向の最終データであるため (RFC 9000 §4.5)、peer から届く順序は
/// 「REQUEST_ERROR → FIN」に限られる。draft-ietf-moq-transport-23 §9.5.1 (Updating
/// Subscriptions): "When a REQUEST_UPDATE is unsuccessful, the publisher MUST also terminate
/// the subscription by sending a PUBLISH_DONE with error code UPDATE_FAILED." この経路は
/// `Session::handle_err_for_subscription` が PUBLISH_DONE を直接 push し、その送信で自側の
/// 送信方向が閉じる。peer FIN は遅延対象ではないため (§6.4.2.2 (Graceful Request Stream
/// Closure) の FIN は方向ごとの終端)、到着時点で request の終端が確定する。
#[test]
fn update_failed_publish_done_then_peer_fin_terminates_request() {
    use shiguredo_moqt::error::{PUBLISH_DONE_UPDATE_FAILED, REQUEST_INVALID_FILTER};
    use shiguredo_moqt::message::{ReasonPhrase, RequestError};

    let (mut client, mut server) = establish_pair();
    let rid = establish_publish_sender_as_established(&mut client, &mut server, 21);

    // 自側 REQUEST_UPDATE を送り、その失敗応答 (REQUEST_ERROR) を受ける
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("REQUEST_UPDATE を送れること");
    let (_, update_msg, _) = take_send_on_stream_with_fin(&mut server);
    assert!(matches!(update_msg, ControlMessage::RequestUpdate(_)));
    // このテストは open 中の outgoing stream を作っていないため、PUBLISH_DONE(UPDATE_FAILED) は
    // 保留されず直接 push される
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestError(RequestError {
                error_code: REQUEST_INVALID_FILTER,
                retry_interval: 0,
                reason: ReasonPhrase::new("rejected").expect("正当な reason phrase である"),
                error_details: ErrorDetails::new(),
            }),
        )
        .expect("REQUEST_ERROR を受理すること");
    let (_, msg, fin) = take_send_on_stream_with_fin(&mut server);
    let ControlMessage::PublishDone(done) = msg else {
        panic!("PUBLISH_DONE が送られること");
    };
    assert_eq!(done.status_code, PUBLISH_DONE_UPDATE_FAILED);
    assert!(fin, "PUBLISH_DONE は FIN で送られること");
    // この時点では peer FIN を受信していないため終端は確定しない
    let mut terminated_early = false;
    while let Some(e) = server.poll_event() {
        if matches!(e, SessionEvent::RequestTerminated { .. }) {
            terminated_early = true;
        }
    }
    assert!(
        !terminated_early,
        "自側の送信方向を閉じただけでは RequestTerminated を発行しないこと"
    );

    // 後から peer (subscriber) の FIN が届くと request の終端が確定する
    server
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("peer の FIN を受理すること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated,
        "終端済み subscription は Terminated のままであること"
    );
    let mut got = false;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::RequestTerminated {
            request_id,
            kind: RequestKind::Publish,
            reason: TerminationReason::PeerStreamFin,
        } = e
        {
            assert_eq!(request_id, rid);
            got = true;
        }
    }
    assert!(
        got,
        "peer FIN の到着で RequestTerminated(PeerStreamFin) が発行されること"
    );
}

/// Pending(Publisher) で PUBLISH_DONE を送った後に遅延 PUBLISH_OK が届いても閉じないこと
///
/// draft-ietf-moq-transport-23 §3.1 (Subscriptions) は Pending(Publisher) からの
/// PUBLISH_DONE を許可する。publisher が PUBLISH_DONE を送った後に、subscriber が
/// PUBLISH_DONE を観測する前に送った PUBLISH_OK が遅延して届くことは正当であり、
/// SESSION_UNEXPECTED_MESSAGE でセッションを閉じてはならない。
#[test]
fn late_publish_ok_after_publish_done_is_absorbed() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            912,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, pub_msg) = take_send_request(&mut client);
    server
        .recv_request(pub_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // client (publisher) が PUBLISH_OK を待たずに PUBLISH_DONE を送る
    client
        .send_publish_done(
            rid,
            0x2,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("正当な reason phrase である"),
        )
        .expect("Pending(Publisher) から PUBLISH_DONE を送れること");
    let (_, done_msg) = take_send_on_stream(&mut client);

    // subscriber は PUBLISH_DONE を観測する前に PUBLISH_OK を送る
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("PUBLISH_OK を送れること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    // 続けて REQUEST_UPDATE も送る (PUBLISH_DONE と競合した in-flight 更新)
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("REQUEST_UPDATE を送れること");
    let (_, update_msg) = take_send_on_stream(&mut server);

    // client に PUBLISH_OK と REQUEST_UPDATE が遅延して届く。ここでセッションを閉じず、
    // 応答を吸収すること
    client
        .recv_stream_message(rid, ok_msg)
        .expect("遅延 PUBLISH_OK を吸収できること");
    client
        .recv_stream_message(rid, update_msg)
        .expect("遅延 REQUEST_UPDATE を吸収できること");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "遅延 PUBLISH_OK でセッションが閉じないこと"
    );
    let mut saw_close = false;
    while let Some(e) = client.poll_event() {
        if matches!(e, SessionEvent::CloseSession(_)) {
            saw_close = true;
        }
    }
    assert!(!saw_close, "CloseSession が発行されないこと");

    // 後から PUBLISH_DONE を subscriber が観測しても状態は整合する
    server
        .recv_stream_message(rid, done_msg)
        .expect("PUBLISH_DONE を受信できること");
}
