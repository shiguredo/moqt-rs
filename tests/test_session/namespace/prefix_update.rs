//! SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の prefix 更新テスト
//!
//! draft-ietf-moq-transport-23 §9.5.2 (Updating Namespace Subscriptions) の
//! REQUEST_UPDATE_OK 確定待ちと、PUBLISH / PUBLISH_SKIPPED の照合を扱う。

use super::*;
use shiguredo_moqt::message::{ErrorDetails, ReasonPhrase, RequestError};

/// SUBSCRIBE_TRACKS の結果として届く PUBLISH メッセージを作る
fn publish_message(
    track_namespace: TrackNamespace,
    track_name: &[u8],
    track_alias: u64,
    request_id: u64,
    parameters: &MessageParameters,
) -> ControlMessage {
    ControlMessage::Publish(Publish {
        request_id,
        track_namespace,
        track_name: track_name.to_vec(),
        track_alias,
        parameters: parameters.clone(),
        track_properties: TrackProperties::new(),
    })
}

/// REQUEST_UPDATE_OK より前の NAMESPACE と NAMESPACE_DONE は適用済み prefix で解釈する
#[test]
fn request_update_prefix_old_namespace_messages_use_applied_prefix() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");
    server
        .send_namespace(rid, ns(&[b"cam"]), MessageParameters::new())
        .expect("NAMESPACE を送信できること");
    let (_, namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, namespace)
        .expect("NAMESPACE を受理できること");
    drain_events(&mut client);

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"live", b"mic"])),
            ),
        )
        .expect("REQUEST_UPDATE を送信できること");
    let events = drain_events(&mut client);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "REQUEST_UPDATE_OK 前は暗黙の NamespaceDoneReceived を発行しない: {events:?}"
    );
    let update = events
        .iter()
        .find_map(|event| match event {
            SessionEvent::SendOnStream {
                request_id,
                message: ControlMessage::RequestUpdate(update),
                ..
            } if *request_id == rid => Some(update.clone()),
            _ => None,
        })
        .expect("REQUEST_UPDATE が送信されること");

    // server はまだ REQUEST_UPDATE を処理していないため、旧 prefix で通知する
    server
        .send_namespace(rid, ns(&[b"mic"]), MessageParameters::new())
        .expect("旧 prefix の NAMESPACE を送信できること");
    let (_, namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, namespace)
        .expect("旧 prefix の NAMESPACE を受理できること");
    server
        .send_namespace_done(rid, ns(&[b"mic"]))
        .expect("旧 prefix の NAMESPACE_DONE を送信できること");
    let (_, done) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done)
        .expect("旧 prefix の NAMESPACE_DONE を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceReceived { request_id, track_namespace, .. }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"mic"])
        )),
        "旧 prefix の NAMESPACE が live/mic として通知されること: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"mic"])
        )),
        "旧 prefix の NAMESPACE_DONE が live/mic として通知されること: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "REQUEST_UPDATE_OK 前は live/cam を終了しない: {events:?}"
    );

    server
        .recv_stream_message(rid, ControlMessage::RequestUpdate(update))
        .expect("REQUEST_UPDATE を受理できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("REQUEST_UPDATE_OK を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "REQUEST_UPDATE_OK で live/cam の NamespaceDoneReceived が発行されること: {events:?}"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live", b"mic"]),
        "REQUEST_UPDATE_OK 後に prefix が確定すること"
    );
}

/// prefix を変更しない REQUEST_UPDATE_OK では prefix と広告中の namespace を変えない
#[test]
fn request_update_without_prefix_keeps_namespace_prefix() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");
    server
        .send_namespace(rid, ns(&[b"cam"]), MessageParameters::new())
        .expect("NAMESPACE を送信できること");
    let (_, namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, namespace)
        .expect("NAMESPACE を受理できること");
    drain_events(&mut client);

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_AUTHORIZATION_TOKEN,
                MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                    token_type: 0,
                    token_value: vec![0x78],
                }),
            ),
        )
        .expect("prefix を変更しない REQUEST_UPDATE を送信できること");
    let events = drain_events(&mut client);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, .. } if *request_id == rid
        )),
        "送信直後は NamespaceDoneReceived を発行しない: {events:?}"
    );
    let update = events
        .iter()
        .find_map(|event| match event {
            SessionEvent::SendOnStream {
                request_id,
                message: ControlMessage::RequestUpdate(update),
                ..
            } if *request_id == rid => Some(update.clone()),
            _ => None,
        })
        .expect("REQUEST_UPDATE が送信されること");
    server
        .recv_stream_message(rid, ControlMessage::RequestUpdate(update))
        .expect("prefix を変更しない REQUEST_UPDATE を受理できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("REQUEST_UPDATE_OK を受理できること");
    let events = drain_events(&mut client);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, .. } if *request_id == rid
        )),
        "prefix を変更しない更新の OK では NamespaceDoneReceived を発行しない: {events:?}"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live"]),
        "prefix を変更しない更新の OK では track_namespace が変わらないこと"
    );
}

/// REQUEST_ERROR で確定待ち prefix を適用せず、その後の stream 終端で広告中 namespace を終了する
#[test]
fn request_update_error_discards_prefix_and_stream_end_emits_namespace_done() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");
    server
        .send_namespace(rid, ns(&[b"cam"]), MessageParameters::new())
        .expect("NAMESPACE を送信できること");
    let (_, namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, namespace)
        .expect("NAMESPACE を受理できること");
    drain_events(&mut client);

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"live", b"mic"])),
            ),
        )
        .expect("REQUEST_UPDATE を送信できること");
    drain_events(&mut client);
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestError(RequestError {
                error_code: REQUEST_DOES_NOT_EXIST,
                retry_interval: 0,
                reason: ReasonPhrase::new("rejected").expect("正当な reason phrase である"),
                error_details: ErrorDetails::new(),
            }),
        )
        .expect("REQUEST_ERROR を受理できること");
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .state,
        NamespaceRequestState::Terminated,
        "REQUEST_ERROR で request が終端すること"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live"]),
        "REQUEST_ERROR では確定待ちの prefix を適用しないこと"
    );
    let events = drain_events(&mut client);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, .. } if *request_id == rid
        )),
        "REQUEST_ERROR では暗黙の NamespaceDoneReceived を発行しない: {events:?}"
    );
    assert_eq!(client.state(), SessionState::Established);

    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("request stream の終端を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "REQUEST_ERROR 後の stream 終端でも §4.2.2 の NamespaceDoneReceived が発行されること: {events:?}"
    );
}

/// SUBSCRIBE_TRACKS の prefix 更新中は適用済み、確定待ち、履歴の PUBLISH を照合する
#[test]
fn subscribe_tracks_prefix_update_matches_publish_across_applied_pending_and_history() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");
    let publish_parameters = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );

    // alpha -> beta を確定する
    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
            ),
        )
        .expect("alpha から beta への REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("alpha から beta への REQUEST_UPDATE を受理できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("alpha から beta への REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"beta"]),
        "REQUEST_UPDATE_OK 後に beta が適用されること"
    );
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .parameters
            .track_namespace_prefix(),
        Some(&ns(&[b"beta"])),
        "parameters は送信した要求値を反映すること"
    );

    let old_alpha_1 = publish_message(ns(&[b"alpha"]), b"a1", 10, 1, &publish_parameters);
    client
        .recv_request(old_alpha_1)
        .expect("beta 確定後の旧 alpha prefix の PUBLISH を受理できること");

    // beta -> gamma の確定待ち
    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"gamma"])),
            ),
        )
        .expect("beta から gamma への REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("beta から gamma への REQUEST_UPDATE を受理できること");
    let (_, gamma_ok) = take_send_on_stream(&mut server);
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"beta"]),
        "gamma の REQUEST_UPDATE_OK 前は beta が適用済みのままであること"
    );
    let old_alpha_2 = publish_message(ns(&[b"alpha"]), b"a2", 11, 3, &publish_parameters);
    let beta_1 = publish_message(ns(&[b"beta"]), b"b1", 12, 5, &publish_parameters);
    let gamma_1 = publish_message(ns(&[b"gamma"]), b"c1", 13, 7, &publish_parameters);
    client
        .recv_request(old_alpha_2)
        .expect("確定待ち中の履歴 alpha prefix の PUBLISH を受理できること");
    client
        .recv_request(beta_1)
        .expect("確定待ち中の適用済み beta prefix の PUBLISH を受理できること");
    client
        .recv_request(gamma_1)
        .expect("確定待ち中の新 gamma prefix の PUBLISH を受理できること");

    client
        .recv_stream_message(rid, gamma_ok)
        .expect("beta から gamma への REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"gamma"]),
        "REQUEST_UPDATE_OK 後に gamma が適用されること"
    );

    let old_alpha_3 = publish_message(ns(&[b"alpha"]), b"a3", 14, 9, &publish_parameters);
    let beta_2 = publish_message(ns(&[b"beta"]), b"b2", 15, 11, &publish_parameters);
    client
        .recv_request(old_alpha_3)
        .expect("gamma 確定後の履歴 alpha prefix の PUBLISH を受理できること");
    client
        .recv_request(beta_2)
        .expect("gamma 確定後の履歴 beta prefix の PUBLISH を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .received_published
            .len(),
        6,
        "受理した 6 件の PUBLISH が相関情報として記録されること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// SUBSCRIBE_TRACKS の prefix 更新で PUBLISH_SKIPPED は OK 前は旧 prefix、後は新 prefix を使う
#[test]
fn subscribe_tracks_prefix_update_publish_skipped_uses_applied_prefix() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    server
        .send_publish_skipped(rid, ns(&[]), b"old".to_vec())
        .expect("旧 prefix の PUBLISH_SKIPPED を送信できること");
    let (_, old_skipped) = take_send_on_stream(&mut server);
    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
            ),
        )
        .expect("alpha から beta への REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    client
        .recv_stream_message(rid, old_skipped)
        .expect("REQUEST_UPDATE_OK 前の旧 prefix の PUBLISH_SKIPPED を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::PublishSkippedReceived { request_id, track_namespace, track_name }
                if *request_id == rid
                    && track_namespace == &ns(&[b"alpha"])
                    && track_name == b"old"
        )),
        "旧 prefix で PublishSkippedReceived が発行されること: {events:?}"
    );

    server
        .recv_stream_message(rid, update)
        .expect("alpha から beta への REQUEST_UPDATE を受理できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("alpha から beta への REQUEST_UPDATE_OK を受理できること");
    server
        .send_publish_skipped(rid, ns(&[]), b"new".to_vec())
        .expect("新 prefix の PUBLISH_SKIPPED を送信できること");
    let (_, new_skipped) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, new_skipped)
        .expect("REQUEST_UPDATE_OK 後の新 prefix の PUBLISH_SKIPPED を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::PublishSkippedReceived { request_id, track_namespace, track_name }
                if *request_id == rid
                    && track_namespace == &ns(&[b"beta"])
                    && track_name == b"new"
        )),
        "新 prefix で PublishSkippedReceived が発行されること: {events:?}"
    );
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"beta"])
    );
}

/// SUBSCRIBE_TRACKS の REQUEST_ERROR は合体した複数更新と確定待ち prefix をまとめて破棄する
#[test]
fn subscribe_tracks_prefix_update_error_clears_pending_prefix() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    client
        .send_request_update(
            rid,
            params_with(PARAM_PAUSED, MessageParameterValue::Uint8(1)),
        )
        .expect("PAUSED=1 の REQUEST_UPDATE を送信できること");
    client
        .send_request_update(
            rid,
            params_with(PARAM_PAUSED, MessageParameterValue::Uint8(0)),
        )
        .expect("PAUSED=0 の REQUEST_UPDATE を送信できること");
    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
            ),
        )
        .expect("beta への REQUEST_UPDATE を送信できること");
    drain_events(&mut client);
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestError(RequestError {
                error_code: REQUEST_DOES_NOT_EXIST,
                retry_interval: 0,
                reason: ReasonPhrase::new("rejected").expect("正当な reason phrase である"),
                error_details: ErrorDetails::new(),
            }),
        )
        .expect("合体した REQUEST_ERROR を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .state,
        NamespaceRequestState::Terminated,
        "REQUEST_ERROR で request が終端すること"
    );
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"alpha"]),
        "REQUEST_ERROR では確定待ちの beta を適用しないこと"
    );
    assert_eq!(client.state(), SessionState::Established);

    let publish_parameters = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let delayed_publish = publish_message(ns(&[b"beta"]), b"delayed", 20, 1, &publish_parameters);
    client
        .recv_request(delayed_publish)
        .expect("終端後の遅延 PUBLISH を相関付けずに受理できること");
    assert!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .received_published
            .is_empty(),
        "終端した SUBSCRIBE_TRACKS の相関情報へ PUBLISH を記録しないこと"
    );
}

/// SUBSCRIBE_TRACKS のローカル cancel 後は確定待ち prefix の PUBLISH を相関付けない
#[test]
fn subscribe_tracks_prefix_update_stop_sending_clears_pending_prefix() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
            ),
        )
        .expect("beta への REQUEST_UPDATE を送信できること");
    drain_events(&mut client);
    client
        .stop_sending(rid)
        .expect("SUBSCRIBE_TRACKS をローカル cancel できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .state,
        NamespaceRequestState::Terminated
    );
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"alpha"]),
        "cancel 後も適用済み prefix は alpha のままであること"
    );

    let publish_parameters = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let delayed_publish = publish_message(ns(&[b"beta"]), b"delayed", 21, 1, &publish_parameters);
    client
        .recv_request(delayed_publish)
        .expect("cancel 後の遅延 PUBLISH を相関付けずに受理できること");
    assert!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .received_published
            .is_empty(),
        "cancel した SUBSCRIBE_TRACKS の相関情報へ PUBLISH を記録しないこと"
    );
}

/// 履歴へ移った旧 prefix でも同じ Track の重複 PUBLISH は拒否する
#[test]
fn subscribe_tracks_prefix_update_rejects_duplicate_publish_in_history() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
            ),
        )
        .expect("alpha から beta への REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("alpha から beta への REQUEST_UPDATE を受理できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("alpha から beta への REQUEST_UPDATE_OK を受理できること");

    let publish_parameters = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let first = publish_message(ns(&[b"alpha"]), b"dup", 30, 1, &publish_parameters);
    client
        .recv_request(first)
        .expect("履歴 alpha prefix の最初の PUBLISH を受理できること");
    let second = publish_message(ns(&[b"alpha"]), b"dup", 31, 3, &publish_parameters);
    let error = client
        .recv_request(second)
        .expect_err("同じ Track の 2 回目の PUBLISH は拒否されること");
    match error {
        shiguredo_moqt::session::types::RecvRequestError::Session(err) => {
            assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
        }
        other => panic!("Session エラーであること: {other:?}"),
    }
}

/// SUBSCRIBE_TRACKS の確定待ちキューは prefix を変更しない更新を含めて送信順に消費する
#[test]
fn subscribe_tracks_prefix_update_ok_preserves_order_with_unchanged_update() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    client
        .send_request_update(
            rid,
            params_with(PARAM_PAUSED, MessageParameterValue::Uint8(1)),
        )
        .expect("PAUSED の REQUEST_UPDATE を送信できること");
    let (_, paused_update) = take_send_on_stream(&mut client);
    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
            ),
        )
        .expect("beta への REQUEST_UPDATE を送信できること");
    let (_, prefix_update) = take_send_on_stream(&mut client);
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"alpha"]),
        "REQUEST_UPDATE_OK 前は適用済み prefix が変わらないこと"
    );
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .parameters
            .track_namespace_prefix(),
        Some(&ns(&[b"beta"])),
        "parameters は送信した要求値を反映すること"
    );

    server
        .recv_stream_message(rid, paused_update)
        .expect("PAUSED の REQUEST_UPDATE を受理できること");
    let (_, paused_ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, paused_ok)
        .expect("PAUSED の REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"alpha"]),
        "prefix を変更しない更新の OK では prefix が変わらないこと"
    );

    server
        .recv_stream_message(rid, prefix_update)
        .expect("beta への REQUEST_UPDATE を受理できること");
    let (_, prefix_ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, prefix_ok)
        .expect("beta への REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"beta"]),
        "2 通目の OK で beta が適用されること"
    );
}

/// SUBSCRIBE_NAMESPACE の確定待ちキューは prefix を変更しない更新を含めて送信順に消費する
#[test]
fn request_update_prefix_ok_preserves_order_with_unchanged_update() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");
    server
        .send_namespace(rid, ns(&[b"cam"]), MessageParameters::new())
        .expect("NAMESPACE を送信できること");
    let (_, namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, namespace)
        .expect("NAMESPACE を受理できること");
    drain_events(&mut client);

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_AUTHORIZATION_TOKEN,
                MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                    token_type: 0,
                    token_value: vec![0x78],
                }),
            ),
        )
        .expect("AUTHORIZATION_TOKEN の REQUEST_UPDATE を送信できること");
    let (_, token_update) = take_send_on_stream(&mut client);
    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"live", b"mic"])),
            ),
        )
        .expect("live/mic への REQUEST_UPDATE を送信できること");
    let (_, prefix_update) = take_send_on_stream(&mut client);
    assert!(
        !drain_events(&mut client).iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, .. } if *request_id == rid
        )),
        "REQUEST_UPDATE_OK 前は NamespaceDoneReceived を発行しないこと"
    );

    server
        .recv_stream_message(rid, token_update)
        .expect("AUTHORIZATION_TOKEN の REQUEST_UPDATE を受理できること");
    let (_, token_ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, token_ok)
        .expect("AUTHORIZATION_TOKEN の REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live"]),
        "prefix を変更しない更新の OK では prefix が変わらないこと"
    );
    assert!(
        !drain_events(&mut client).iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, .. } if *request_id == rid
        )),
        "prefix を変更しない更新の OK では NamespaceDoneReceived を発行しないこと"
    );

    server
        .recv_stream_message(rid, prefix_update)
        .expect("live/mic への REQUEST_UPDATE を受理できること");
    let (_, prefix_ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, prefix_ok)
        .expect("live/mic への REQUEST_UPDATE_OK を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "2 通目の OK で新しい prefix に一致しない namespace が終了すること: {events:?}"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live", b"mic"]),
        "2 通目の OK で live/mic が適用されること"
    );
}
