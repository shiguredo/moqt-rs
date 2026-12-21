//! SUBSCRIBE_TRACKS の更新・終了通知のテスト

use super::*;

/// SUBSCRIBE_TRACKS の REQUEST_UPDATE を送り、publisher 側の更新イベントを返す
fn apply_subscribe_tracks_update(
    client: &mut Session,
    server: &mut Session,
    rid: u64,
    parameters: MessageParameters,
) -> SessionEvent {
    client
        .send_request_update(rid, parameters)
        .expect("REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(client);
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受理できること");
    let (_, ok) = take_send_on_stream(server);
    client
        .recv_stream_message(rid, ok)
        .expect("REQUEST_UPDATE_OK を受理できること");
    drain_events(server)
        .into_iter()
        .find(|event| {
            matches!(
                event,
                SessionEvent::SubscribeTracksUpdated { request_id, .. } if *request_id == rid
            )
        })
        .expect("SubscribeTracksUpdated が発行されること")
}

/// SUBSCRIBE_TRACKS の prefix / PAUSED / TRACK_PROPERTY_FILTER 更新が現在値を通知すること
#[test]
fn subscribe_tracks_update_emits_current_prefix_and_parameters() {
    let (mut client, mut server, rid) =
        establish_publisher_subscribe_tracks(MessageParameters::new());

    let event = apply_subscribe_tracks_update(
        &mut client,
        &mut server,
        rid,
        params_with(
            PARAM_TRACK_NAMESPACE_PREFIX,
            MessageParameterValue::TrackNamespacePrefix(ns(&[b"beta"])),
        ),
    );
    match event {
        SessionEvent::SubscribeTracksUpdated {
            track_namespace,
            parameters,
            ..
        } => {
            assert_eq!(
                track_namespace,
                ns(&[b"beta"]),
                "prefix 更新が track_namespace に反映されること"
            );
            assert_eq!(
                parameters.track_namespace_prefix(),
                Some(&ns(&[b"beta"])),
                "累積パラメータにも現在の prefix が残ること"
            );
        }
        other => panic!("SubscribeTracksUpdated を期待したが {other:?} だった"),
    }

    let event = apply_subscribe_tracks_update(
        &mut client,
        &mut server,
        rid,
        params_with(PARAM_PAUSED, MessageParameterValue::Uint8(1)),
    );
    match event {
        SessionEvent::SubscribeTracksUpdated {
            track_namespace,
            parameters,
            ..
        } => {
            assert_eq!(
                track_namespace,
                ns(&[b"beta"]),
                "prefix を運ばない更新でも現在の prefix を返すこと"
            );
            assert_eq!(
                parameters.paused(),
                Some(1),
                "PAUSED の更新が累積パラメータに反映されること"
            );
        }
        other => panic!("SubscribeTracksUpdated を期待したが {other:?} だった"),
    }

    let event = apply_subscribe_tracks_update(
        &mut client,
        &mut server,
        rid,
        track_property_filter_params(None),
    );
    match event {
        SessionEvent::SubscribeTracksUpdated {
            track_namespace,
            parameters,
            ..
        } => {
            assert_eq!(
                track_namespace,
                ns(&[b"beta"]),
                "filter 更新でも現在の prefix を返すこと"
            );
            assert!(
                !parameters.track_property_filter_passes(&track_properties_with_type2(2)),
                "TRACK_PROPERTY_FILTER の更新が累積パラメータに反映されること"
            );
        }
        other => panic!("SubscribeTracksUpdated を期待したが {other:?} だった"),
    }

    let mut composite = params_with(
        PARAM_TRACK_NAMESPACE_PREFIX,
        MessageParameterValue::TrackNamespacePrefix(ns(&[b"gamma"])),
    );
    composite.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    composite.push(MessageParameter {
        param_type: PARAM_TRACK_PROPERTY_FILTER,
        value: MessageParameterValue::LengthPrefixed(Vec::new()),
    });
    let event = apply_subscribe_tracks_update(&mut client, &mut server, rid, composite);
    match event {
        SessionEvent::SubscribeTracksUpdated {
            track_namespace,
            parameters,
            ..
        } => {
            assert_eq!(
                track_namespace,
                ns(&[b"gamma"]),
                "複合更新の prefix が track_namespace に反映されること"
            );
            assert_eq!(
                parameters.paused(),
                Some(0),
                "複合更新の PAUSED が累積パラメータに反映されること"
            );
            assert!(
                parameters.track_property_filter_passes(&track_properties_with_type2(2)),
                "Length 0 の TRACK_PROPERTY_FILTER が削除されること"
            );
            assert!(
                !parameters
                    .as_slice()
                    .iter()
                    .any(|parameter| parameter.param_type == PARAM_TRACK_PROPERTY_FILTER),
                "Length 0 の TRACK_PROPERTY_FILTER パラメータ自体が残らないこと"
            );
        }
        other => panic!("SubscribeTracksUpdated を期待したが {other:?} だった"),
    }
}

/// 拒否された SUBSCRIBE_TRACKS の REQUEST_UPDATE では更新イベントを発行しないこと
#[test]
fn subscribe_tracks_update_rejected_does_not_emit_updated() {
    let (_client, mut server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: rid + 2,
                parameters: params_with(
                    PARAM_TRACK_NAMESPACE_PREFIX,
                    MessageParameterValue::TrackNamespacePrefix(ns(&[b"."])),
                ),
            }),
        )
        .expect("予約 namespace への更新を拒否できること");
    let (_, error) = take_send_on_stream(&mut server);
    assert!(
        matches!(error, ControlMessage::RequestError(_)),
        "拒否応答が REQUEST_ERROR であること"
    );
    let events = drain_events(&mut server);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::SubscribeTracksUpdated { .. })),
        "拒否した REQUEST_UPDATE では SubscribeTracksUpdated を発行しないこと: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "Session の自動拒否では SubscribeTracksTerminated を 1 回発行すること"
    );
    server
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("自動拒否後の peer FIN を受理できること");
    assert!(
        !drain_events(&mut server)
            .iter()
            .any(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. })),
        "自動拒否後の peer FIN で終了通知を再発行しないこと"
    );
}

/// SUBSCRIBE_TRACKS の peer REQUEST_ERROR で終了通知が 1 回だけ発行されること
#[test]
fn subscribe_tracks_terminated_on_peer_request_error() {
    let (mut client, mut server, rid) =
        establish_publisher_subscribe_tracks(MessageParameters::new());
    server
        .send_request_error(
            rid,
            REQUEST_DOES_NOT_EXIST,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("rejected")
                .expect("正当な reason phrase である"),
            shiguredo_moqt::message::ErrorDetails::new(),
        )
        .expect("REQUEST_ERROR を送信できること");
    let (_, error) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, error)
        .expect("REQUEST_ERROR を受信できること");
    let events = drain_events(&mut client);
    let terminated_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::SubscribeTracksTerminated { request_id } if *request_id == rid
            )
        })
        .expect("SubscribeTracksTerminated が発行されること");
    let error_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::RequestErrorReceived { request_id, .. } if *request_id == rid
            )
        })
        .expect("RequestErrorReceived が発行されること");
    assert!(
        terminated_pos < error_pos,
        "SubscribeTracksTerminated は RequestErrorReceived より前に届くこと: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "peer REQUEST_ERROR で SubscribeTracksTerminated が 1 回発行されること"
    );
    assert!(
        !drain_events(&mut server)
            .iter()
            .any(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. })),
        "アプリの send_request_error では終了通知を発行しないこと"
    );

    // 終了通知の直後に forget し、その後に peer FIN / RESET_STREAM が届いても閉じない
    client
        .forget_track_subscription(rid)
        .expect("SUBSCRIBE_TRACKS を破棄できること");
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("終端済み request の FIN を no-op で吸収できること");
    client
        .recv_request_stream_closed(
            rid,
            RequestStreamEnd::Reset {
                error_code: Some(0x1),
                reliable_size: None,
            },
        )
        .expect("終端済み request の RESET_STREAM を no-op で吸収できること");
    assert_eq!(client.state(), SessionState::Established);
}

/// publisher 側の SUBSCRIBE_TRACKS も peer REQUEST_ERROR で終了通知を受けること
#[test]
fn subscribe_tracks_terminated_on_peer_request_error_for_publisher() {
    let (mut _client, mut server, rid) =
        establish_publisher_subscribe_tracks(MessageParameters::new());
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestError(RequestError {
                error_code: REQUEST_DOES_NOT_EXIST,
                retry_interval: 0,
                reason: shiguredo_moqt::message::ReasonPhrase::new("rejected")
                    .expect("正当な reason phrase である"),
                error_details: shiguredo_moqt::message::ErrorDetails::new(),
            }),
        )
        .expect("publisher 側で REQUEST_ERROR を受理できること");
    let events = drain_events(&mut server);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "publisher 側でも SubscribeTracksTerminated が 1 回発行されること"
    );
}

/// SUBSCRIBE_TRACKS の peer RESET_STREAM / FIN で終了通知が 1 回だけ発行されること
#[test]
fn subscribe_tracks_terminated_on_peer_stream_end() {
    for end in [
        RequestStreamEnd::Reset {
            error_code: Some(0x1),
            reliable_size: None,
        },
        RequestStreamEnd::Fin,
    ] {
        let (mut client, _server, rid) =
            establish_publisher_subscribe_tracks(MessageParameters::new());
        client
            .recv_request_stream_closed(rid, end)
            .expect("peer stream 終端を受理できること");
        let events = drain_events(&mut client);
        let terminated_pos = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    SessionEvent::SubscribeTracksTerminated { request_id }
                        if *request_id == rid
                )
            })
            .expect("SubscribeTracksTerminated が発行されること");
        let request_terminated_pos = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    SessionEvent::RequestTerminated { request_id, .. } if *request_id == rid
                )
            })
            .expect("RequestTerminated が発行されること");
        assert!(
            terminated_pos < request_terminated_pos,
            "SubscribeTracksTerminated は RequestTerminated より前に届くこと: {events:?}"
        );
        if matches!(end, RequestStreamEnd::Fin) {
            let finish_pos = events
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        SessionEvent::FinishRequestStream { request_id } if *request_id == rid
                    )
                })
                .expect("requester 側の FIN 指示が発行されること");
            assert!(
                finish_pos < terminated_pos,
                "FinishRequestStream は SubscribeTracksTerminated より前に届くこと: {events:?}"
            );
        }
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
                .count(),
            1,
            "peer stream 終端で SubscribeTracksTerminated が 1 回発行されること: {events:?}"
        );
        client
            .recv_request_stream_closed(rid, end)
            .expect("2 回目の終端を no-op で吸収できること");
        assert!(
            !drain_events(&mut client)
                .iter()
                .any(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. })),
            "2 回目の終端で再発行しないこと"
        );
    }
}

/// responder 側 (publisher) の SUBSCRIBE_TRACKS も peer RESET_STREAM で終了通知を受けること
#[test]
fn subscribe_tracks_terminated_on_responder_reset() {
    let (_client, mut server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    server
        .recv_request_stream_closed(
            rid,
            RequestStreamEnd::Reset {
                error_code: Some(0x1),
                reliable_size: None,
            },
        )
        .expect("responder 側で RESET_STREAM を受理できること");
    let events = drain_events(&mut server);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "responder 側でも SubscribeTracksTerminated が 1 回発行されること: {events:?}"
    );
}

/// SUBSCRIBE_TRACKS の GOAWAY timeout で終了通知が 1 回だけ発行されること
#[test]
fn subscribe_tracks_terminated_on_goaway_timeout() {
    let (_client, mut server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    server.tick(1_000);
    server
        .send_goaway_on_request_stream(rid, Vec::new(), 100)
        .expect("request stream GOAWAY を送信できること");
    let (_, _) = take_send_on_stream(&mut server);
    server.tick(1_100);
    let events = drain_events(&mut server);
    let reset_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::ResetRequestStream { request_id, .. } if *request_id == rid
            )
        })
        .expect("ResetRequestStream が発行されること");
    let terminated_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::SubscribeTracksTerminated { request_id } if *request_id == rid
            )
        })
        .expect("SubscribeTracksTerminated が発行されること");
    let request_terminated_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::RequestTerminated { request_id, .. } if *request_id == rid
            )
        })
        .expect("RequestTerminated が発行されること");
    assert!(
        reset_pos < terminated_pos && terminated_pos < request_terminated_pos,
        "ResetRequestStream → SubscribeTracksTerminated → RequestTerminated の順であること: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "GOAWAY timeout で SubscribeTracksTerminated が 1 回発行されること: {events:?}"
    );
}

/// アプリ自身の stop_sending / forget では SUBSCRIBE_TRACKS の終了通知を発行しないこと
#[test]
fn subscribe_tracks_terminated_not_emitted_for_local_end() {
    let (mut client, _server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    client
        .stop_sending(rid)
        .expect("SUBSCRIBE_TRACKS をローカル cancel できること");
    assert!(
        !drain_events(&mut client)
            .iter()
            .any(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. })),
        "stop_sending では終了通知を発行しないこと"
    );

    let (mut client, _server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    client
        .forget_track_subscription(rid)
        .expect("SUBSCRIBE_TRACKS を破棄できること");
    assert!(
        !drain_events(&mut client)
            .iter()
            .any(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. })),
        "forget_track_subscription では終了通知を発行しないこと"
    );
}

/// Pending 状態の SUBSCRIBE_TRACKS でも終了通知と保留 FIN の扱いが正しいこと
#[test]
fn subscribe_tracks_terminated_in_pending_state() {
    // requester (subscriber) が Pending のまま peer REQUEST_ERROR を受ける
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_error(
            rid,
            REQUEST_DOES_NOT_EXIST,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("rejected")
                .expect("正当な reason phrase である"),
            shiguredo_moqt::message::ErrorDetails::new(),
        )
        .expect("REQUEST_ERROR を送信できること");
    let (_, error) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, error)
        .expect("Pending の REQUEST_ERROR を受理できること");
    assert_eq!(
        drain_events(&mut client)
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "Pending の peer REQUEST_ERROR で終了通知が 1 回発行されること"
    );

    // responder (publisher) が Pending のまま peer RESET_STREAM を受ける
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .recv_request_stream_closed(
            rid,
            RequestStreamEnd::Reset {
                error_code: Some(0x1),
                reliable_size: None,
            },
        )
        .expect("Pending の RESET_STREAM を受理できること");
    assert_eq!(
        drain_events(&mut server)
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "Pending の peer RESET_STREAM で終了通知が 1 回発行されること"
    );

    // responder (publisher) が Pending のまま peer FIN を受けても保留する
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("Pending の FIN を保留できること");
    assert!(
        !drain_events(&mut server)
            .iter()
            .any(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. })),
        "Pending の peer FIN だけでは終了通知を発行しないこと"
    );
}

/// peer FIN を先に処理した後の自動拒否でも終了通知を 1 回発行すること
#[test]
fn subscribe_tracks_terminated_on_update_rejection_after_peer_fin() {
    let (_client, mut server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    server
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("responder 側で peer FIN を保留できること");
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: rid + 2,
                parameters: params_with(
                    PARAM_TRACK_NAMESPACE_PREFIX,
                    MessageParameterValue::TrackNamespacePrefix(ns(&[b"."])),
                ),
            }),
        )
        .expect("予約 namespace への更新を拒否できること");
    let events = drain_events(&mut server);
    let terminated_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::SubscribeTracksTerminated { request_id } if *request_id == rid
            )
        })
        .expect("SubscribeTracksTerminated が発行されること: {events:?}");
    let request_terminated_pos = events
        .iter()
        .position(|event| {
            matches!(
                event,
                SessionEvent::RequestTerminated { request_id, .. } if *request_id == rid
            )
        })
        .expect("RequestTerminated が発行されること");
    assert!(
        terminated_pos < request_terminated_pos,
        "SubscribeTracksTerminated は RequestTerminated より前に届くこと: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, SessionEvent::SubscribeTracksTerminated { .. }))
            .count(),
        1,
        "自動拒否と peer FIN の競合でも終了通知が 1 回だけ発行されること"
    );
}
