//! FETCH の REQUEST_UPDATE / REQUEST_ERROR テスト
//!
//! FETCH 確立後の REQUEST_UPDATE → REQUEST_OK サイクル、
//! REQUEST_ERROR 受信時の状態維持、RequestOkReceived イベント発火を扱う。

use super::*;

/// FETCH 確立後は REQUEST_UPDATE → REQUEST_OK をやり取りできる
#[test]
fn fetch_request_update_full_cycle() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_SUBSCRIBER_PRIORITY,
    };
    use shiguredo_moqt::session::types::FetchState;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(7),
    });
    client
        .send_request_update(rid, params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut got_update = false;
    while let Some(ev) = server.poll_event() {
        if let SessionEvent::RequestUpdateReceived { request_id, .. } = ev
            && request_id == rid
        {
            got_update = true;
            break;
        }
    }
    assert!(
        got_update,
        "FETCH の RequestUpdateReceived イベントが期待された"
    );

    server
        .send_request_ok(
            rid,
            MessageParameters::new(),
            shiguredo_moqt::track_properties::TrackProperties::default(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, reqok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, reqok)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Established
    );
    assert_eq!(
        server
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Established
    );
}

/// FETCH 確立後の REQUEST_ERROR は update 失敗応答として扱い、両側の fetch を
/// `Terminated` に遷移させる
///
/// draft-ietf-moq-transport-23 §3.2.4: "A FETCH_ERROR indicates that both endpoints can
/// immediately remove state." および "A subscriber keeps FETCH state until it cancels
/// the request (see Section 6.4.2.3), receives FETCH_ERROR, or the FETCH data stream
/// receives a FIN or is reset." REQUEST_UPDATE 失敗応答の REQUEST_ERROR も「REQUEST_ERROR
/// を受信した」ことに変わりはない。§9.5.1 の MUST でデータストリームはリセット済みの
/// ため、`Established` のまま維持すると再配信不能な状態と状態機械が矛盾する。
#[test]
fn fetch_request_error_in_established_transitions_to_terminated() {
    use shiguredo_moqt::message::{ReasonPhrase, common::Location};
    use shiguredo_moqt::session::types::FetchState;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // publisher 側の REQUEST_UPDATE 失敗応答送信で Terminated に遷移する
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
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Terminated,
        "REQUEST_UPDATE 失敗応答の送信で publisher 側が Terminated に遷移すること"
    );
    let (_, err_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, err_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Terminated,
        "REQUEST_UPDATE 失敗応答の受信で subscriber 側が Terminated に遷移すること"
    );
    // Terminated 遷移後の再 REQUEST_UPDATE はエラーになる (Established 要求)
    let err = client
        .send_request_update(rid, MessageParameters::new())
        .expect_err("Terminated 遷移後の REQUEST_UPDATE はエラーになること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // 両側とも forget_fetch が可能になる (fetch_finished が Terminated で true)
    let f = server
        .forget_fetch(rid)
        .expect("Terminated な fetch は破棄できること");
    assert_eq!(f.request_id, rid);
    assert!(
        client.forget_fetch(rid).is_some(),
        "Terminated な fetch は subscriber 側でも破棄できること"
    );
}

/// FETCH 確立後に REQUEST_UPDATE_OK を受信すると RequestOkReceived(request_kind=Fetch) が発火する
#[test]
fn fetch_request_update_ok_emits_request_ok_received_event_with_kind_fetch() {
    use shiguredo_moqt::message::common::Location;
    // FETCH → FETCH_OK で確立し、その後に REQUEST_UPDATE → REQUEST_OK を受信する。
    // 初回応答 (FETCH_OK) は FetchOkReceived を発火し、REQUEST_UPDATE_OK は
    // RequestOkReceived(request_kind=Fetch) を発火する。ここでは後者を検証する。
    let (mut client, mut server) = establish_pair();
    let start = Location {
        group_id: 0,
        object_id: 0,
    };
    let end = Location {
        group_id: 10,
        object_id: 0,
    };
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(start, end),
        )
        .expect("FETCH の送信に成功すること");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("FETCH の受信に成功すること");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 10,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client.fetch(rid).expect("fetch が存在すること").state,
        FetchState::Established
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

    // FETCH の REQUEST_UPDATE_OK 受信時に RequestOkReceived(request_kind=Fetch) が発火する
    let mut got = false;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::RequestOkReceived {
            request_id,
            request_kind,
            ..
        } = ev
            && request_id == rid
        {
            assert_eq!(request_kind, RequestKind::Fetch);
            got = true;
            break;
        }
    }
    assert!(
        got,
        "FETCH の REQUEST_UPDATE_OK 受信時に RequestOkReceived(request_kind=Fetch) が発火すること"
    );
}

/// requester の FIN 後に FETCH の REQUEST_UPDATE を REQUEST_ERROR で拒否すると、
/// REQUEST_ERROR → ResetDataStream → RequestTerminated の順でイベントが出ること
///
/// 単独の REQUEST_ERROR は最終メッセージ (FIN) であり、peer の FIN を受信済みなら送信と同時に
/// request の終端が確定する。draft-ietf-moq-transport-23 §9.5.1 の自動 reset ("When a REQUEST_UPDATE fails for a FETCH, the
/// publisher MUST reset the FETCH data stream.") も同じ API 呼び出しで積むため、
/// `RequestTerminated` はその後に出なければならない。逆順だと、アプリは終端を観測した後に
/// data stream の reset を指示される。
#[test]
fn request_error_update_failure_after_requester_fin_terminates_last() {
    use shiguredo_moqt::message::{ReasonPhrase, common::Location};
    use shiguredo_moqt::session::types::RequestStreamEnd;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let stream_id = DataStreamId(150);
    server
        .send_fetch_header(stream_id, rid)
        .expect("FETCH_HEADER の送信に成功すること");
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // requester は REQUEST_UPDATE の後に送るものが無いため FIN で送信方向を閉じる
    server
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("requester の FIN は responder の request を終端しないこと");
    // 先に積まれたイベントを捨て、REQUEST_ERROR の送信で積まれるイベントだけを見る
    drain_events(&mut server);

    server
        .send_request_error(
            rid,
            0x42,
            0,
            ReasonPhrase::new("update failed".to_string())
                .expect("テストフィクスチャの前提条件を満たす"),
            ErrorDetails::new(),
        )
        .expect("requester の FIN 後でも REQUEST_ERROR を送れること");
    let events = drain_events(&mut server);
    let error_index = event_position(&events, "FIN 付きの REQUEST_ERROR", |e| {
        matches!(
            e,
            SessionEvent::SendOnStream {
                request_id,
                message: ControlMessage::RequestError(_),
                fin: true,
            } if *request_id == rid
        )
    });
    let reset_index = event_position(&events, "FETCH data stream の ResetDataStream", |e| {
        matches!(
            e,
            SessionEvent::ResetDataStream { stream_id: id, .. } if *id == stream_id
        )
    });
    let terminated_index = event_position(&events, "RequestTerminated(PeerStreamFin)", |e| {
        matches!(
            e,
            SessionEvent::RequestTerminated {
                request_id,
                kind: RequestKind::Fetch,
                reason: TerminationReason::PeerStreamFin,
            } if *request_id == rid
        )
    });
    assert!(
        error_index < reset_index,
        "REQUEST_ERROR は自動 reset より先に出ること (ワイヤ順序): {events:?}"
    );
    assert!(
        reset_index < terminated_index,
        "RequestTerminated は自動 reset より後に出ること: {events:?}"
    );
    assert_eq!(
        terminated_index,
        events.len() - 1,
        "RequestTerminated は当該 request の最後のイベントであること: {events:?}"
    );
}

/// REQUEST_UPDATE 失敗応答で fetch が `Terminated` に遷移し、
/// draft-ietf-moq-transport-23 §9.5.1 の "When a REQUEST_UPDATE fails for a FETCH, the
/// publisher MUST reset the FETCH data stream." (MUST) が Session から自動発火されること。
///
/// ワイヤ順序は REQUEST_ERROR (bidi) → RESET_STREAM (uni data) で、SessionEvent の
/// 発行順序でも同じになる (subscription 側の PUBLISH_DONE 遅延 push と対称)。
/// error code は §12.5 (Stream Reset Error Codes) の `CANCELLED` (0x1)。
/// 自動 reset により outgoing_fetch から stream エントリが除去され、
/// `data_stream_finished` が立つため終端通知なしでも `forget_fetch` が可能になる (draft §3.2.4)。
#[test]
fn request_error_update_failure_transitions_to_terminated_and_auto_resets_data_stream() {
    use shiguredo_moqt::error::STREAM_CANCELLED;
    use shiguredo_moqt::message::{ReasonPhrase, common::Location};
    use shiguredo_moqt::session::types::FetchState;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let stream_id = DataStreamId(150);
    server
        .send_fetch_header(stream_id, rid)
        .expect("FETCH_HEADER の送信に成功すること");
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_UPDATE を REQUEST_ERROR で拒否する (Terminated に遷移する)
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
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Terminated,
        "REQUEST_UPDATE 失敗応答では fetch が Terminated に遷移すること"
    );

    // Session から REQUEST_ERROR → ResetDataStream の順に発行されること (ワイヤ順序保持)
    // REQUEST_ERROR 単独が最終のため FIN 付き (§6.4.2.3)
    let mut err_rid = None;
    let mut err_fin = None;
    let mut err_msg = None;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::SendOnStream {
            request_id,
            message,
            fin,
        } = e
        {
            err_rid = Some(request_id);
            err_fin = Some(fin);
            err_msg = Some(message);
            break;
        }
    }
    assert_eq!(err_rid, Some(rid));
    assert_eq!(err_fin, Some(true), "最終応答には FIN が付くこと");
    assert!(
        matches!(err_msg, Some(ControlMessage::RequestError(_))),
        "最初は REQUEST_ERROR であること"
    );
    let err_msg = err_msg.expect("REQUEST_ERROR が発行されること");
    let mut saw_reset = false;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::ResetDataStream {
            stream_id: sid,
            error_code,
            reliable_size,
            tracking: _,
        } = e
        {
            assert_eq!(sid, stream_id);
            assert_eq!(
                error_code, STREAM_CANCELLED,
                "仕様 (draft §12.5): CANCELLED (0x1)"
            );
            assert_eq!(
                reliable_size, None,
                "自動発火では RESET_STREAM (reliable_size なし) になること"
            );
            saw_reset = true;
            break;
        }
    }
    assert!(
        saw_reset,
        "Session から ResetDataStream イベントが自動発行されること (draft §9.5.1 MUST)"
    );

    // client (subscriber) に REQUEST_ERROR を配送
    client
        .recv_stream_message(rid, err_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // 自動 reset により outgoing FETCH stream は既に掃除されている
    // (掃除済み stream の終端通知は unknown stream id で fail する)
    let err = server
        .send_fetch_data_stream_closed(stream_id)
        .expect_err("自動 reset で除去済みの stream は終端通知できないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // Terminated + data_stream_finished により終端通知なしでも破棄可能 (draft §3.2.4)
    assert!(
        server.fetch_cleanup_ready(rid) == Some(true),
        "自動 reset 後の fetch は終端通知なしでも破棄可能になること"
    );
    let f = server
        .forget_fetch(rid)
        .expect("終端通知なしでも破棄できること");
    assert_eq!(f.request_id, rid);
}

/// `Terminated` の fetch に peer publisher から REQUEST_UPDATE が届くと、
/// `validate_fetch_request_update` の role 判定で UNEXPECTED_MESSAGE になり、セッションが
/// 閉じること
///
/// draft-ietf-moq-transport-23 §9.5: REQUEST_UPDATE を送れるのは元 request の sender と
/// PUBLISH 起点 subscription の subscriber である。FETCH の requester (subscriber) が
/// publisher から受けるケースはこれに当てはまらない。`Terminated` の fetch に対する
/// 有効な送信者からの state 検証は
/// `tests/test_session/auth_token.rs` の
/// `request_update_for_terminated_fetch_with_duplicate_tokens_closes_session` が担う。
#[test]
fn terminated_fetch_rejects_late_request_update() {
    use shiguredo_moqt::message::{ReasonPhrase, common::Location};
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_UPDATE → REQUEST_ERROR で Terminated に遷移させる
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
    client
        .recv_stream_message(rid, err_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // Terminated の fetch にワイヤ REQUEST_UPDATE を直接注入する
    // (validate_fetch_request_update が role 判定で拒否し、self.fail でセッションを閉じる)
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: rid + 1,
                parameters: MessageParameters::new(),
            }),
        )
        .expect_err("Terminated の fetch への REQUEST_UPDATE は拒否されること");
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_UNEXPECTED_MESSAGE),
        other => panic!("CloseSession(UNEXPECTED_MESSAGE) が期待されたが {other:?}"),
    }
}

/// subscriber 側で REQUEST_ERROR (REQUEST_UPDATE 失敗応答) 受信後に届くデータストリームの
/// RESET が、`recv_data_stream_closed` の dispatch ガード (fetch が `Terminated` なら無視)
/// により吸収されること
///
/// draft-ietf-moq-transport-23 §9.5.1: "When a REQUEST_UPDATE fails for a FETCH, the
/// publisher MUST reset the FETCH data stream." 失敗応答の受信で fetch は `Terminated` に
/// 遷移済みのため、後から届く RESET は `recv_data_stream_closed` の Fetch 分岐の dispatch
/// ガード (`src/session/data.rs`。`Terminated` なら `Ok(())` で無視) により吸収される。
#[test]
fn terminated_fetch_absorbs_reset_via_recv_data_stream_closed() {
    use shiguredo_moqt::message::{ReasonPhrase, common::Location};
    use shiguredo_moqt::session::types::FetchState;
    use shiguredo_moqt::stream::fetch::FetchHeader;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // subscriber (client) 側に FETCH データストリームを配送する
    // (IncomingDataStream::Fetch エントリを作る。RESET 吸収の検証に必要)
    let stream_id = DataStreamId(131);
    client
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_fetch_header(stream_id, &FetchHeader { request_id: rid })
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_UPDATE → REQUEST_ERROR で Terminated に遷移させる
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
    client
        .recv_stream_message(rid, err_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Terminated,
        "REQUEST_UPDATE 失敗応答の受信で subscriber 側が Terminated に遷移すること"
    );
    // 後から届く RESET は recv_data_stream_closed 経由で吸収される
    client
        .recv_data_stream_closed(
            stream_id,
            shiguredo_moqt::session::types::RequestStreamEnd::Reset {
                error_code: Some(0x0d),
                reliable_size: None,
            },
        )
        .expect("Terminated の fetch への RESET は吸収されること");
    // セッションが fail していないこと
    assert_eq!(client.state(), SessionState::Established);
}

/// FETCH の REQUEST_UPDATE_OK に、publish 観測済み Track の LARGEST_OBJECT が自動補完されること
///
/// draft-ietf-moq-transport-23 §9.19.17 (LARGEST OBJECT Parameter): "If the sending endpoint
/// has published or received any Objects in the Track, it MUST include this parameter."
#[test]
fn fetch_request_update_ok_includes_auto_largest_object() {
    use shiguredo_moqt::message::common::Location;
    let (mut client, mut server, sub_rid) = establish_subscribe_track(511);
    // publisher 役 subscription で Object を送信し、Track 最大を観測させる
    server
        .send_object_datagram(sub_rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");

    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam1".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, request_ok_msg) = take_send_on_stream(&mut server);
    let request_ok = match request_ok_msg {
        ControlMessage::RequestOk(ok) => ok,
        other => panic!("RequestOk が期待されたが {other:?} を受け取った"),
    };
    assert_eq!(
        request_ok.parameters.largest_object(),
        Some((3, 1)),
        "publish 観測済み Track の REQUEST_UPDATE_OK に LARGEST_OBJECT が載ること"
    );
}

/// FETCH の REQUEST_UPDATE_OK の LARGEST_OBJECT は利用者指定値を下げないこと
#[test]
fn fetch_request_update_ok_does_not_lower_largest_object() {
    use shiguredo_moqt::message::common::Location;
    let (mut client, mut server, sub_rid) = establish_subscribe_track(512);
    server
        .send_object_datagram(sub_rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");

    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam1".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 9,
                    object_id: 9,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 9,
                object_id: 9,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // 観測最大 (3,1) より大きい指定値はそのまま
    let mut larger = MessageParameters::new();
    larger.set_largest_object(9, 9);
    server
        .send_request_ok(rid, larger, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, request_ok_msg) = take_send_on_stream(&mut server);
    let request_ok = match request_ok_msg {
        ControlMessage::RequestOk(ok) => ok,
        other => panic!("RequestOk が期待されたが {other:?} を受け取った"),
    };
    assert_eq!(
        request_ok.parameters.largest_object(),
        Some((9, 9)),
        "観測最大より大きい指定値はそのまま載ること"
    );

    // 観測最大より小さい指定値は観測最大へ引き上げる (指定値を下げない)
    let mut smaller = MessageParameters::new();
    smaller.set_largest_object(1, 0);
    server
        .send_request_ok(rid, smaller, TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, request_ok_msg) = take_send_on_stream(&mut server);
    let request_ok = match request_ok_msg {
        ControlMessage::RequestOk(ok) => ok,
        other => panic!("RequestOk が期待されたが {other:?} を受け取った"),
    };
    assert_eq!(
        request_ok.parameters.largest_object(),
        Some((3, 1)),
        "観測最大より小さい指定値は観測最大へ引き上げられること"
    );
}

/// publish 観測がない Track の FETCH REQUEST_UPDATE_OK には LARGEST_OBJECT を自動補完しないこと
#[test]
fn fetch_request_update_ok_without_publish_observation_has_no_largest_object() {
    use shiguredo_moqt::message::common::Location;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"unpublished".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 0,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, update_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, request_ok_msg) = take_send_on_stream(&mut server);
    let request_ok = match request_ok_msg {
        ControlMessage::RequestOk(ok) => ok,
        other => panic!("RequestOk が期待されたが {other:?} を受け取った"),
    };
    assert_eq!(
        request_ok.parameters.largest_object(),
        None,
        "publish 観測がない Track では自動補完されないこと"
    );
}

/// FETCH の REQUEST_UPDATE は受信順に処理され、応答が同数・同順で返る
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): FETCH の REQUEST_UPDATE が運べる
/// パラメータは AUTHORIZATION_TOKEN / SUBSCRIBER_PRIORITY だけであり (同節の列挙)、
/// 受信側は受信順に処理して更新ごとに 1 つの REQUEST_UPDATE_OK / REQUEST_UPDATE_ERROR を
/// 返す。応答は同じ bidi stream 上を順に流れ、Request ID を持たないため、
/// 呼び出し順がそのまま受信順の応答になる。QUEUE を持たない FETCH でも順序と個数が
/// 保たれることを固定する。
#[test]
fn fetch_request_updates_return_ok_in_receive_order() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_SUBSCRIBER_PRIORITY,
    };
    use shiguredo_moqt::session::types::FetchState;

    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 5,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    // SUBSCRIBER_PRIORITY だけが異なる 3 通を、応答を待たずに受信させる
    let priorities = [7_u8, 9, 11];
    for priority in priorities {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(priority),
        });
        client
            .send_request_update(rid, params)
            .expect("テストフィクスチャの前提条件を満たす");
        let (stream_rid, upd_msg) = take_send_on_stream(&mut client);
        assert_eq!(stream_rid, rid);
        server
            .recv_stream_message(rid, upd_msg)
            .expect("テストフィクスチャの前提条件を満たす");
    }

    // 受信イベントは受信順に 3 件、各イベントの優先度も送信順になる
    let mut seen = Vec::new();
    while let Some(event) = server.poll_event() {
        match event {
            SessionEvent::RequestUpdateReceived { parameters, .. } => {
                seen.push(parameters.subscriber_priority());
            }
            SessionEvent::CloseSession(err) => {
                panic!("REQUEST_UPDATE の受信でセッションが閉じてはいけない: {err:?}")
            }
            _ => {}
        }
    }
    assert_eq!(
        seen,
        priorities
            .iter()
            .map(|value| Some(*value))
            .collect::<Vec<_>>(),
        "REQUEST_UPDATE は受信順に通知されること"
    );
    assert_eq!(
        server
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .subscriber_priority,
        Some(11),
        "最後に受信した SUBSCRIBER_PRIORITY が適用されること"
    );

    // 応答は受信した更新と同数・同順で 3 通返る
    for _ in 0..priorities.len() {
        server
            .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
            .expect("REQUEST_UPDATE_OK の送信に成功すること");
        let (stream_rid, ok) = take_send_on_stream(&mut server);
        assert_eq!(stream_rid, rid);
        assert!(
            matches!(ok, ControlMessage::RequestOk(_)),
            "REQUEST_UPDATE_OK で応答すること: {ok:?}"
        );
        client
            .recv_stream_message(rid, ok)
            .expect("REQUEST_UPDATE_OK の受信に成功すること");
    }
    assert_eq!(
        server
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Established,
        "応答後も FETCH は Established のままであること"
    );
}

/// Established の FETCH で local subscriber が peer publisher から REQUEST_UPDATE を受けると
/// UNEXPECTED_MESSAGE でセッションを閉じる
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): REQUEST_UPDATE を送れるのは元 request
/// の sender だけで、FETCH の requester (subscriber) が publisher から受けるのは権限のない
/// 送信者に当たる。Terminated の state 検証とは独立に role 判定を固定する。
#[test]
fn established_fetch_rejects_request_update_from_publisher() {
    use shiguredo_moqt::error::SESSION_UNEXPECTED_MESSAGE;

    use shiguredo_moqt::message::common::Location;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 0,
                    object_id: 5,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 0,
                object_id: 5,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(shiguredo_moqt::message::RequestUpdate {
                request_id: 1,
                parameters: MessageParameters::new(),
            }),
        )
        .expect_err(
            "FETCH の requester が publisher から REQUEST_UPDATE を受けるのは拒否されること",
        );
    assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_UNEXPECTED_MESSAGE),
        other => panic!("CloseSession(UNEXPECTED_MESSAGE) が期待されたが {other:?}"),
    }
}
