use super::*;
use shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION;
use shiguredo_moqt::session::types::SendRequestError;

#[test]
fn data_stream_type_before_established_returns_bufferable_error() {
    let mut client = Session::new_client(Transport::WebTransport, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let err = client
        .recv_data_stream_type(DataStreamId(1), FETCH_HEADER_TYPE)
        .unwrap_err();
    assert!(matches!(
        err,
        shiguredo_moqt::session::types::RecvDataStreamError::BeforeSessionEstablished
    ));
    assert_eq!(client.state(), SessionState::LocalSetupSent);
    assert!(client.poll_event().is_some());
}

#[test]
fn unknown_data_stream_type_closes_session() {
    let (mut client, _) = establish_pair();
    let err = client
        .recv_data_stream_type(DataStreamId(1), 0x40)
        .unwrap_err();
    match err {
        shiguredo_moqt::session::types::RecvDataStreamError::Session(err) => {
            assert_eq!(err.code, SESSION_INVALID_STREAM_HEADER);
        }
        other => panic!("予期しないエラー: {other:?}"),
    }
    assert_eq!(client.state(), SessionState::Closing);
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(err) => assert_eq!(err.code, SESSION_INVALID_STREAM_HEADER),
        other => panic!("予期しないイベント: {other:?}"),
    }
}

#[test]
fn subgroup_header_unknown_alias_can_be_retried_after_alias_established() {
    let (mut client, mut server) = establish_pair();
    let stream_id = DataStreamId(10);
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };

    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::UnknownTrackAlias);
    assert_eq!(client.state(), SessionState::Established);

    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 700, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// FirstObjectId モードの空 Subgroup (ヘッダーのみ + FIN、オブジェクト 0 個) が
/// セッションを fail させずに受理される
///
/// 受信側は FIN を「この Subgroup で受信すべき全オブジェクトを受信した」ことの
/// 保証として扱う (draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams) の
/// "An MOQT implementation that processes a stream FIN is assured it has received all
/// objects in a subgroup from the start of the subscription.")。送信側がオブジェクトを
/// 1 つも送らない場合の終了方法は、同節後半が RESET_STREAM_AT を MAY で規定するが、
/// 受信側はワイヤから送信側の意図を判定できないため、FIN 終了を正規の完了として
/// 受理する。アプリは `SubgroupStreamDecoder::finish` が `Ok(())` を返したうえで
/// 本 API を呼ぶ。`SubgroupIdMode::FirstObjectId` の空 Subgroup では subgroup_id が
/// 未解決 (`None`) のまま終端が通知されるが、session は tracker 更新をスキップして
/// 終端を受理し、セッションを fail させない。
/// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
#[test]
fn empty_first_object_id_subgroup_fin_does_not_fail_session() {
    let (mut client, mut server, rid) = establish_subscribe_track(700);
    let stream_id = DataStreamId(10);

    // publisher が FirstObjectId モードで subgroup stream を開き、オブジェクトを送らない
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber がヘッダーを受理し、オブジェクト 0 個のまま FIN で終端を通知する
    // (FirstObjectId モードの stream type は 0x12)
    client
        .recv_data_stream_type(stream_id, 0x12)
        .expect("テストフィクスチャの前提条件を満たす");
    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");

    // セッションは fail しない (CloseSession イベントが発行されない)
    assert_eq!(client.state(), SessionState::Established);
    while let Some(e) = client.poll_event() {
        assert!(
            !matches!(e, SessionEvent::CloseSession(_)),
            "予期しない CloseSession: {e:?}"
        );
    }
    // tracker 状態が汚染されていない (別 Subgroup のヘッダーを正常に受理できる)
    let next_header = SubgroupHeader {
        track_alias: 700,
        group_id: 2,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(11), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(11), &next_header)
            .expect("tracker 非汚染時は新規 Subgroup を受理できること"),
        TrackDataAcceptance::Accepted
    );
}

/// END_OF_GROUP 空 Subgroup (オブジェクト 0 個)+ FIN で Group 終端が記録され、
/// 後から届くオブジェクトが Malformed Track として拒否される
///
/// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header) の END_OF_GROUP bit
/// ("indicates that this subgroup contains the largest Object in the Group") を
/// オブジェクト 0 個に適用すると、この Group には配達すべきオブジェクトが存在しない
/// ことを宣言したことになる。Group 終端は「存在しない最小の Object ID = 0」として
/// 記録し、後から同じ Group に届くオブジェクトは draft §12.1 (Malformed Tracks) の
/// 条件として検出される。
/// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
#[test]
fn end_of_group_empty_subgroup_fin_records_group_end() {
    let (mut client, mut server, rid) = establish_subscribe_track(700);
    let stream_id = DataStreamId(10);

    // publisher が END_OF_GROUP を立てた FirstObjectId モードの空 Subgroup を開く
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: true,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber がヘッダーを受理し、オブジェクト 0 個のまま FIN で終端を通知する
    // (FirstObjectId + END_OF_GROUP の stream type は 0x1A)
    client
        .recv_data_stream_type(stream_id, 0x1A)
        .expect("テストフィクスチャの前提条件を満たす");
    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");

    // Group 終端が「存在しない最小 Object ID = 0」として記録される
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .get(&1),
        Some(&0),
        "空 Group の終端は存在しない最小 Object ID 0 として記録されること"
    );

    // 別 stream で同 Group のオブジェクトを送ると Malformed Track として拒否される
    open_incoming_subgroup(&mut client, DataStreamId(11), 700, 1, 1, false);
    let err = client
        .recv_subgroup_object(DataStreamId(11), &normal_object(0))
        .expect_err("End of Group 以降の object は拒否される");
    assert_eq!(err.reason, "object received after End of Group");
}

/// Zero モードの END_OF_GROUP 空 Subgroup (オブジェクト 0 個)+ FIN で Group 終端が記録される
///
/// FirstObjectId モードと違い subgroup_id が解決済み (Some(0)) のため、
/// `peer_subgroups.mark_fin(…, None)` で final Object が無いことを記録しつつ、
/// ended_groups にも終端が記録される。後から同じ Group に届くオブジェクトは
/// Malformed Track として検出される。
#[test]
fn end_of_group_empty_zero_subgroup_fin_records_group_end() {
    let (mut client, mut server, rid) = establish_subscribe_track(700);
    let stream_id = DataStreamId(10);

    // publisher が END_OF_GROUP を立てた Zero モードの空 Subgroup を開く
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: true,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber がヘッダーを受理し、オブジェクト 0 個のまま FIN で終端を通知する
    // (Zero + END_OF_GROUP の stream type は 0x18)
    client
        .recv_data_stream_type(stream_id, 0x18)
        .expect("テストフィクスチャの前提条件を満たす");
    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");

    // Group 終端が「存在しない最小 Object ID = 0」として記録される
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .get(&1),
        Some(&0),
        "空 Group の終端は存在しない最小 Object ID 0 として記録されること"
    );
}

#[test]
fn object_datagram_unknown_alias_is_reported_without_closing() {
    let (mut client, _) = establish_pair();
    let outcome = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 999,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::UnknownTrackAlias);
    assert_eq!(client.state(), SessionState::Established);
}

/// PRIOR_OBJECT_ID_GAP の二重インスタンスを Session 経由で受信すると malformed 終端する
///
/// draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap): "An Object MUST NOT contain more
/// than one instance of this property." §12.1 (Malformed Tracks) の列挙は網羅ではないため、
/// この条件も malformed に含まれ、該当 subscription を cancel する (セッションは閉じない)。
#[test]
fn duplicate_prior_object_id_gap_terminates_subscription() {
    let (mut client, _server, rid) = establish_subscribe_track(502);
    let stream_id = DataStreamId(13);
    let header = SubgroupHeader {
        track_alias: 502,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    // mutable に PRIOR_OBJECT_ID_GAP、IMMUTABLE_PROPERTIES 内側にも同じ型を置く。
    // delta エンコードは prop_type の昇順を前提とするため、0x0B (IMMUTABLE_PROPERTIES) を先に置く。
    let mut inner = Vec::new();
    shiguredo_moqt::varint::encode(0x3E, &mut inner); // delta (prev 0 -> 0x3E)
    shiguredo_moqt::varint::encode(0, &mut inner); // 値 0
    let mut body = Vec::new();
    shiguredo_moqt::varint::encode(0x0B, &mut body); // delta (prev 0 -> IMMUTABLE_PROPERTIES)
    shiguredo_moqt::varint::encode(inner.len() as u64, &mut body);
    body.extend_from_slice(&inner);
    shiguredo_moqt::varint::encode(0x33, &mut body); // delta (0x0B -> 0x3E)
    shiguredo_moqt::varint::encode(0, &mut body); // 値 0
    let mut properties = Vec::new();
    shiguredo_moqt::varint::encode(body.len() as u64, &mut properties);
    properties.extend_from_slice(&body);

    let err = client
        .recv_subgroup_object(stream_id, &object_with_properties(0, properties))
        .expect_err("二重インスタンスは malformed として拒否されること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // 該当 subscription は Terminated、セッションは維持される
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated,
        "malformed 検出で購読を打ち切ること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "malformed 検出でセッションを閉じないこと"
    );
}

/// GREASE の Property Type が Mandatory Track Property 範囲でも malformed にならない
///
/// draft-ietf-moq-transport-23 §16.8 (Properties) の Table 15 は GREASE の Property Type
/// (`0x7f * N + 0x9D`) を Scope Any として予約しており、N = 128 の 0x401D から N = 256 の
/// 0x7F9D までは §3.7 (Mandatory to Understand Track Properties) の 0x4000-0x7FFF に入る。GREASE 値は
/// IANA 登録された Property ではないため malformed とせず、購読を打ち切らない
/// (§13 (Grease) の "Endpoints MUST NOT close the session solely because they received an
/// unknown value.")。
#[test]
fn grease_object_property_in_mandatory_range_keeps_subscription() {
    let (mut client, _server, rid) = establish_subscribe_track(501);
    let stream_id = DataStreamId(12);
    let header = SubgroupHeader {
        track_alias: 501,
        group_id: 4,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    // 奇数型の GREASE 値 0x401D を Object Property として載せる
    let mut inner = Vec::new();
    shiguredo_moqt::varint::encode(0x401D, &mut inner);
    shiguredo_moqt::varint::encode(1, &mut inner);
    inner.push(0xAB);
    let mut properties = Vec::new();
    shiguredo_moqt::varint::encode(inner.len() as u64, &mut properties);
    properties.extend_from_slice(&inner);

    let outcome = client
        .recv_subgroup_object(stream_id, &object_with_properties(0, properties))
        .expect("GREASE 値の Object Property は拒否されないこと");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);

    // 購読は生きており、malformed 終端のイベントも出ない
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established,
        "GREASE 値の Object Property で購読を打ち切らないこと"
    );
    while let Some(e) = client.poll_event() {
        match e {
            SessionEvent::RequestTerminated {
                reason: TerminationReason::MalformedTrack { .. },
                ..
            } => panic!("GREASE 値の Object Property を malformed として扱った"),
            SessionEvent::StopSendingRequestStream { .. }
            | SessionEvent::ResetRequestStream { .. } => {
                panic!("GREASE 値の Object Property で cancel を発行した")
            }
            SessionEvent::CloseSession(err) => {
                panic!("GREASE 値の Object Property でセッションを閉じた: {err:?}")
            }
            _ => {}
        }
    }
}

/// Malformed Track 検出時はセッションを閉じず該当 Track の subscriber 役 subscription を終端する
///
/// publisher 役の subscription と別 Track の request は対象外である。
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks): "When a subscriber detects a
/// Malformed Track, it MUST cancel any corresponding subscription or fetches for that Track
/// from that publisher (see Section 6.4.2.3), and SHOULD deliver an error to the application."
#[test]
fn subgroup_object_malformed_track_terminates_subscription() {
    let (mut client, _, rid) = establish_subscribe_track(500);
    let stream_id = DataStreamId(11);
    let header = SubgroupHeader {
        track_alias: 500,
        group_id: 3,
        subgroup_id: SubgroupIdMode::Explicit(7),
        publisher_priority: Some(1),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 8,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props
        .encode(&mut encoded)
        .expect("正当なテスト入力の encode は成功する");

    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 10,
                payload_length: 1,
                status: None,
                properties_bytes: Some(encoded),
            },
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    // §12.1 は subscription / fetch 単位の cancel を要求し session error を要求していない
    assert_eq!(
        client.state(),
        SessionState::Established,
        "Malformed Track でセッションを閉じてはいけない"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription が Terminated になること"
    );

    let mut saw_reset = false;
    let mut saw_terminated = false;
    while let Some(e) = client.poll_event() {
        match e {
            SessionEvent::ResetDataStream {
                stream_id: reset_id,
                error_code,
                reliable_size,
                tracking,
            } => {
                assert_eq!(reset_id, stream_id);
                assert_eq!(
                    error_code,
                    shiguredo_moqt::error::STREAM_MALFORMED_TRACK,
                    "MALFORMED_TRACK (0x12) で reset されること"
                );
                assert_eq!(
                    reliable_size, None,
                    "自動発火では RESET_STREAM (reliable_size なし) になること"
                );
                assert_eq!(
                    tracking,
                    shiguredo_moqt::session::types::ResetTracking::Removed,
                    "malformed 検出では追跡を終了すること"
                );
                saw_reset = true;
            }
            SessionEvent::RequestTerminated {
                request_id,
                reason: TerminationReason::MalformedTrack { .. },
                ..
            } => {
                assert_eq!(request_id, rid);
                saw_terminated = true;
            }
            SessionEvent::CloseSession(err) => {
                panic!("セッションを閉じてはいけない: {err:?}")
            }
            _ => {}
        }
    }
    assert!(
        saw_reset,
        "ResetDataStream(MALFORMED_TRACK) が発行されること"
    );
    assert!(
        saw_terminated,
        "RequestTerminated(MalformedTrack) が発行されること (§12.1 の SHOULD)"
    );

    // malformed 終端後に bidi request stream が close しても二重終端せず no-op で吸収される
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("malformed 後の bidi close は no-op で吸収されること");
    let mut terminated_after_close = 0;
    while let Some(e) = client.poll_event() {
        match e {
            SessionEvent::RequestTerminated { request_id, .. } if request_id == rid => {
                terminated_after_close += 1;
            }
            SessionEvent::CloseSession(err) => {
                panic!("セッションを閉じてはいけない: {err:?}")
            }
            _ => {}
        }
    }
    assert_eq!(
        terminated_after_close, 0,
        "malformed 後の bidi close で RequestTerminated は再発行されないこと"
    );
}

#[test]
fn fetch_header_and_stream_close_are_bound_by_stream_id() {
    let (mut client, _) = establish_pair();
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
                    group_id: 1,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let _ = take_send_request(&mut client);

    let stream_id = DataStreamId(12);
    assert_eq!(
        client
            .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす"),
        shiguredo_moqt::stream::DataStreamType::Fetch
    );
    client
        .recv_fetch_header(stream_id, &FetchHeader { request_id: rid })
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Terminated
    );
}

#[test]
fn stop_sending_on_subgroup_stream_allows_reopen() {
    let (mut client, _, _) = establish_subscribe_track(500);
    let header = SubgroupHeader {
        track_alias: 500,
        group_id: 9,
        subgroup_id: SubgroupIdMode::Explicit(4),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };

    client
        .recv_data_stream_type(DataStreamId(20), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(20), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    client
        .send_data_stream_stop_sending(DataStreamId(20))
        .expect("テストフィクスチャの前提条件を満たす");

    // draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): STOP_SENDING 後の
    // 再オープンは購読を再開する REQUEST_UPDATE (PAUSED 1→0) の受理後であることが
    // sender 側の SHOULD 条件。
    // 受信側は peer の SHOULD NOT 違反をセッションエラーにせず受理する (本挙動は変更しない)
    client
        .recv_data_stream_type(DataStreamId(21), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(21), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    assert_eq!(client.state(), SessionState::Established);
}

#[test]
fn publish_done_requires_closed_outgoing_subgroup_streams() {
    let (mut client, mut server, rid) = establish_subscribe_track(700);
    let stream_id = DataStreamId(30);
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 2,
        subgroup_id: SubgroupIdMode::Explicit(5),
        publisher_priority: Some(1),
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

    let err = server
        .send_publish_done(
            rid,
            0x2,
            1,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Established
    );

    server
        .send_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = server
        .send_publish_done(
            rid,
            0x2,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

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
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        SubscriptionState::Terminated
    );
}

#[test]
fn outgoing_subgroup_reset_tracks_delivery_timeout_reason() {
    let (_, mut server, rid) = establish_subscribe_track(702);
    let header = SubgroupHeader {
        track_alias: 702,
        group_id: 4,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(32), rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_data_stream_closed(
            DataStreamId(32),
            RequestStreamEnd::Reset {
                error_code: Some(STREAM_DELIVERY_TIMEOUT),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    // reset 終端後は旧 stream id が除去される
    let err = server
        .send_subgroup_object(DataStreamId(32), 0, None)
        .expect_err("終端済み stream への送信は拒否されること");
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    // reset 終端した Subgroup は再オープンできる (Reset は再オープン可)
    server
        .send_subgroup_header(DataStreamId(34), rid, &header)
        .expect("reset 済み Subgroup は再オープンできること");
}

/// publisher は Track Property 設定時に Object Property の MSF_COMPRESSION を送れない
///
/// draft-ietf-moq-msf-02 §12.1 (Compression Signaling): 同じ track で 2 つの機構を
/// 併用してはならない (MUST NOT)。subgroup と datagram の両送信経路で拒否する。
#[test]
fn publisher_rejects_both_compression_signaling() {
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };

    let alias = 713;
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    let (_, mut server, rid) = establish_subscribe_track_with_properties(alias, track_properties);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 4,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(92), rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("encode に成功すること");

    let err = server
        .send_subgroup_object(DataStreamId(92), 0, Some(&encoded))
        .expect_err("Track Property 設定時の Object Property は拒否される");
    assert_eq!(
        err.as_session_error().map(|error| error.code),
        Some(SESSION_PROTOCOL_VIOLATION),
        "subgroup object の併用は ProtocolViolation になること"
    );
    let err = server
        .send_object_datagram(rid, 4, 0, Some(encoded), None, false)
        .expect_err("Track Property 設定時の Object Property は拒否される");
    assert_eq!(
        err.as_session_error().map(|error| error.code),
        Some(SESSION_PROTOCOL_VIOLATION),
        "datagram の併用は ProtocolViolation になること"
    );
    assert_eq!(
        server.state(),
        SessionState::Established,
        "送信拒否でセッションを閉じない"
    );
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "送信拒否で購読を終端しない"
    );
}

/// Track Property が無ければ Object Property の MSF_COMPRESSION を送れる
///
/// draft-ietf-moq-msf-02 §12.1.2 (Compression Signaling): 圧縮が Object ごとに異なる
/// 場合は Track Property を設定せず、圧縮する Object にだけ Object Property を載せる。
#[test]
fn publisher_allows_object_compression_without_track_compression() {
    use shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION;

    let alias = 714;
    let (_, mut server, rid) = establish_subscribe_track(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 4,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(93), rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("encode に成功すること");
    server
        .send_subgroup_object(DataStreamId(93), 0, Some(&encoded))
        .expect("Track Property が無ければ Object Property を送れること");
}

#[test]
fn incoming_subgroup_reset_tracks_delivery_timeout_reason() {
    let (mut client, _, _rid) = establish_subscribe_track(703);
    let header = SubgroupHeader {
        track_alias: 703,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(2),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(DataStreamId(33), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(33), &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    client
        .recv_data_stream_closed(
            DataStreamId(33),
            RequestStreamEnd::Reset {
                error_code: Some(STREAM_DELIVERY_TIMEOUT),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    // reset 終端後は旧 stream id が除去される
    let old_obj = DecodedSubgroupObject {
        object_id: 0,
        payload_length: 1,
        status: None,
        properties_bytes: None,
    };
    client
        .recv_subgroup_object(DataStreamId(33), &old_obj)
        .expect_err("終端済み stream への受信は拒否されること");
    // reset 終端した Subgroup は再オープンできる (Reset は再オープン可)
    client
        .recv_data_stream_type(DataStreamId(35), 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(DataStreamId(35), &header)
            .expect("reset 済み Subgroup は再オープンできること"),
        TrackDataAcceptance::Accepted
    );
}

#[test]
fn outgoing_first_object_id_stream_is_resolved_on_first_object() {
    let (_, mut server, rid) = establish_subscribe_track(701);
    server
        .send_subgroup_header(
            DataStreamId(31),
            rid,
            &SubgroupHeader {
                track_alias: 701,
                group_id: 4,
                subgroup_id: SubgroupIdMode::FirstObjectId,
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(DataStreamId(31), 9, None)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .recv_data_stream_stop_sending(DataStreamId(31), None)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_data_stream_closed(DataStreamId(31), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");

    let err = server
        .send_subgroup_header(
            DataStreamId(32),
            rid,
            &SubgroupHeader {
                track_alias: 701,
                group_id: 4,
                subgroup_id: SubgroupIdMode::Explicit(9),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// Server (publisher) が送信した Object Datagram を Client (subscriber) が受信できる
///
/// `send_object_datagram` は client / server いずれの
/// レシーバでも統合テスト未カバーだった。relay の datagram 転送で Server が踏むため、
/// Server 送信 -> Client 受信の往復を検証する。
#[test]
fn server_send_object_datagram_received_by_client() {
    let alias = 500;
    let (mut client, mut server, rid) = establish_subscribe_track(alias);
    // Server (publisher) が datagram 送信を Session に通知する
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    // Client (subscriber) が同じ track alias の datagram を受信する
    let outcome = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    assert_eq!(client.state(), SessionState::Established);
    assert_eq!(server.state(), SessionState::Established);
}

/// datagram 送信後、publisher subscription の最大位置が更新される
#[test]
fn send_object_datagram_updates_largest_received_location() {
    let (_, mut server, rid) = establish_subscribe_track(501);
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
}

/// 同じ位置を再度送信しても最大位置は変わらない
#[test]
fn send_object_datagram_does_not_change_location_on_duplicate() {
    let (_, mut server, rid) = establish_subscribe_track(502);
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
}

/// 小さい位置から大きい位置へ最大位置が更新される
#[test]
fn send_object_datagram_max_location_from_small_to_large() {
    let (_, mut server, rid) = establish_subscribe_track(503);
    server
        .send_object_datagram(rid, 1, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_object_datagram(rid, 2, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 2,
            object_id: 1,
        })
    );
}

/// 大きい位置の後に小さい位置を送信しても最大位置は維持される
#[test]
fn send_object_datagram_max_location_keeps_large_after_small() {
    let (_, mut server, rid) = establish_subscribe_track(504);
    server
        .send_object_datagram(rid, 2, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_object_datagram(rid, 1, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 2,
            object_id: 1,
        })
    );
}

/// Location の比較は group_id → object_id の辞書順で行われる
#[test]
fn send_object_datagram_max_location_uses_lexicographic_order() {
    let (_, mut server, rid) = establish_subscribe_track(505);
    server
        .send_object_datagram(rid, 2, 10, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
}

/// 非 Normal status (EndOfGroup) の datagram でも最大位置は更新される
#[test]
fn send_object_datagram_updates_location_with_non_normal_status() {
    let (_, mut server, rid) = establish_subscribe_track(506);
    // EndOfGroup = 0x3 (Group の終端)
    server
        .send_object_datagram(rid, 3, 1, None, Some(3), false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
}

/// 検証に失敗した場合は最大位置が更新されない
#[test]
fn send_object_datagram_failure_does_not_update_location() {
    let (_, mut server, rid) = establish_subscribe_track(507);
    // 空スライス (Properties Length varint すら含まない) は契約違反として拒否される
    let err = server
        .send_object_datagram(rid, 3, 1, Some(Vec::new()), None, false)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_MALFORMED_OBJECT)
    );
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(sub.largest_received_location, None);
}

/// Properties Length = 0 と宣言長不一致の properties も送信前に拒否される
///
/// draft-ietf-moq-transport-23 §11.2.1 (Object Datagram): Datagram では Properties Length = 0 は
/// プロトコル違反。公開 API から不正なワイヤを生成しないよう Session 段でも早期に拒否する。
#[test]
fn send_object_datagram_rejects_invalid_properties_length() {
    for (label, properties_data) in [
        ("Length=0", Some(vec![0x00u8])),
        ("宣言長不一致", Some(vec![0x02u8, 0xAA])),
    ] {
        let (_, mut server, rid) = establish_subscribe_track(513);
        let err = server
            .send_object_datagram(rid, 3, 1, properties_data, None, false)
            .unwrap_err();
        assert_eq!(
            err.as_session_error().map(|e| e.code),
            Some(SESSION_MALFORMED_OBJECT),
            "{label}: datagram の Properties 直列化を復号できないため MALFORMED_OBJECT であること"
        );
        assert_eq!(
            server
                .subscription(rid)
                .expect("subscription が存在する")
                .largest_received_location,
            None,
            "{label}: 拒否時に最大位置を更新しないこと"
        );
        assert_eq!(server.state(), SessionState::Established, "ラベル {label}");
    }
}

/// subgroup stream 送信と datagram 送信を混在させた場合も最大位置が正しく合流する
#[test]
fn send_object_datagram_mixed_with_subgroup_stream_updates_location() {
    let (_, mut server, rid) = establish_subscribe_track(508);
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_header(
            DataStreamId(31),
            rid,
            &SubgroupHeader {
                track_alias: 508,
                group_id: 4,
                subgroup_id: SubgroupIdMode::Explicit(1),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subgroup_object(DataStreamId(31), 2, None)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 4,
            object_id: 2,
        })
    );
}

/// publisher role でない subscription では datagram 送信が拒否され最大位置は更新されない
#[test]
fn send_object_datagram_rejected_for_non_publisher_role() {
    let (mut client, mut server) = establish_pair();
    let rid = server
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut server);
    client
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_subscribe_ok(rid, 600, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // server は subscriber role なので send_object_datagram は拒否される
    let err = server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(sub.largest_received_location, None);
}

/// Established 以外の状態では datagram 送信が拒否され最大位置は更新されない
#[test]
fn send_object_datagram_rejected_before_established() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // SUBSCRIBE_OK 送信前は Pending 状態
    let err = server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(sub.largest_received_location, None);
}

/// 非 Normal status に properties を伴う datagram は拒否され最大位置は更新されない
#[test]
fn send_object_datagram_rejected_for_properties_with_non_normal_status() {
    let (_, mut server, rid) = establish_subscribe_track(510);
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(42),
    });
    let properties_data = Some(props.encode().expect("正当な LOC properties である"));
    let err = server
        .send_object_datagram(rid, 3, 1, properties_data, Some(0x3), false)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(sub.largest_received_location, None);
}

/// EndOfTrack (0x4) の datagram でも最大位置は更新される
#[test]
fn send_object_datagram_updates_location_with_end_of_track_status() {
    let (_, mut server, rid) = establish_subscribe_track(511);
    server
        .send_object_datagram(rid, 3, 1, None, Some(0x4), false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
}

/// 非空の properties を伴う Normal status の datagram でも最大位置は更新される
#[test]
fn send_object_datagram_updates_location_with_non_empty_properties() {
    let (_, mut server, rid) = establish_subscribe_track(512);
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(42),
    });
    let properties_data = Some(props.encode().expect("正当な LOC properties である"));
    server
        .send_object_datagram(rid, 3, 1, properties_data, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
}

/// END_OF_GROUP bit を立てた datagram の送信が受理され、最大位置も更新される
///
/// draft-ietf-moq-transport-23 §11.2.1 (Object Datagram): END_OF_GROUP bit は
/// 「同じ Group ID で、この Object ID より大きい Object ID の Object は存在しない」ことを宣言する。
/// 送信 API では `end_of_group` 引数で指定する。
#[test]
fn send_object_datagram_with_end_of_group_is_accepted() {
    let (_, mut server, rid) = establish_subscribe_track(514);
    server
        .send_object_datagram(rid, 3, 1, None, None, true)
        .expect("END_OF_GROUP 付き datagram の送信は受理される");
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 3,
            object_id: 1,
        })
    );
    assert_eq!(server.state(), SessionState::Established);
}

/// STATUS と END_OF_GROUP の同時指定は送信前に拒否され、最大位置は更新されない
///
/// draft-ietf-moq-transport-23 §11.2.1 (Object Datagram) は STATUS (0x20) と END_OF_GROUP (0x02) の
/// 両方が立った Type 値を無効とし、受信側は INVALID_STREAM_HEADER でセッションを閉じる。
/// wire を生成しないよう送信 API でも同じ条件で拒否する。
#[test]
fn send_object_datagram_rejected_for_status_with_end_of_group() {
    for status in [0x0u64, 0x3, 0x4] {
        let (_, mut server, rid) = establish_subscribe_track(515);
        let err = server
            .send_object_datagram(rid, 3, 1, None, Some(status), true)
            .unwrap_err();
        assert_eq!(
            err.as_session_error().map(|e| e.code),
            Some(SESSION_PROTOCOL_VIOLATION),
            "状態 status={status}"
        );
        assert_eq!(
            err.as_session_error().map(|e| e.reason.as_ref()),
            Some("STATUS and END_OF_GROUP cannot both be set"),
            "状態 status={status}"
        );
        assert_eq!(
            server
                .subscription(rid)
                .expect("subscription が存在する")
                .largest_received_location,
            None,
            "status={status}: 拒否時に最大位置を更新しないこと"
        );
        assert_eq!(
            server.state(),
            SessionState::Established,
            "状態 status={status}"
        );
    }
}

/// 受信した END_OF_GROUP bit 付き datagram で Group の終端が記録され、宣言位置より後ろは拒否される
///
/// draft-ietf-moq-transport-23 §11.2.1 (Object Datagram) の END_OF_GROUP bit は
/// §12.1 (Malformed Tracks) 条件 4 の "the final Object in the Group" を宣言する。
/// 受信側は宣言位置の 1 つ先を「存在しない最小の Object ID」として記録し、
/// 宣言位置自身は存在するものとして扱う。
#[test]
fn end_of_group_datagram_marks_group_end_on_subscriber() {
    let alias = 516;
    let (mut client, mut server, rid) = establish_subscribe_track(alias);
    // publisher 側は END_OF_GROUP bit を立てた datagram の送信を Session へ通知する
    server
        .send_object_datagram(rid, 3, 1, None, None, true)
        .expect("END_OF_GROUP 付き datagram の送信は受理される");
    // wire を組み立てて subscriber へ届ける (payload は Normal object なので必須)
    let raw = [
        ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(1),
            properties_data: None,
            end_of_group: true,
            status: None,
        }
        .encode()
        .expect("ObjectDatagram の encode に成功すること"),
        vec![0xAA],
    ]
    .concat();
    let outcome = client
        .recv_datagram(&raw)
        .expect("END_OF_GROUP 付き datagram は受理される");
    assert_eq!(
        outcome,
        DatagramAcceptance::Object(TrackDataAcceptance::Accepted)
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .get(&3),
        Some(&2),
        "宣言位置の 1 つ先が存在しない最小の Object ID として記録されること"
    );
    // 終端を宣言した Object 自身 (同一位置) の再受信は Malformed にしない
    client
        .recv_datagram(&raw)
        .expect("宣言位置自身の再受信は Malformed にしない");

    // 宣言位置より大きい Object ID は §12.1 条件 4 の Malformed Track になる
    let after = [
        ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 2,
            publisher_priority: Some(1),
            properties_data: None,
            end_of_group: false,
            status: None,
        }
        .encode()
        .expect("ObjectDatagram の encode に成功すること"),
        vec![0xBB],
    ]
    .concat();
    let err = client
        .recv_datagram(&after)
        .expect_err("End of Group より後ろの Object は拒否される");
    assert_eq!(err.reason, "object received after End of Group");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "§12.1 の Malformed Track 経路で subscription が終端されること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じない"
    );
}

/// datagram 送信後の REQUEST_UPDATE_OK に LARGEST_OBJECT パラメータが反映される
#[test]
fn send_object_datagram_reflected_in_request_update_ok() {
    let alias = 509;
    let (mut client, mut server, rid) = establish_subscribe_track(alias);

    // publisher 側が datagram を送信
    server
        .send_object_datagram(rid, 3, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");

    // subscriber 側が REQUEST_UPDATE を送信
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, update_msg) = take_send_on_stream(&mut client);

    // publisher 側が REQUEST_UPDATE を受信
    server
        .recv_stream_message(rid, update_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(matches!(
        server.poll_event(),
        Some(SessionEvent::RequestUpdateReceived { .. })
    ));

    // publisher 側が REQUEST_UPDATE_OK を送信
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);

    // REQUEST_UPDATE_OK の LARGEST_OBJECT パラメータに datagram の位置が含まれる
    let request_ok = match ok_msg {
        ControlMessage::RequestOk(ok) => ok,
        other => panic!("RequestOk が期待されたが {other:?} を受け取った"),
    };
    assert_eq!(request_ok.parameters.largest_object(), Some((3, 1)));
}

/// draft-ietf-moq-transport-23 §10.1 / §10.2: per-subgroup delivery timeout オーバーライド
mod per_subgroup_delivery_timeout_override {
    use super::*;
    use shiguredo_moqt::track_properties::{
        PROP_OBJECT_DELIVERY_TIMEOUT, PROP_SUBGROUP_DELIVERY_TIMEOUT,
    };

    /// SUBGROUP_DELIVERY_TIMEOUT の Object Property を含むバイト列を構築する
    fn encode_subgroup_timeout_property(timeout_ms: u64) -> Vec<u8> {
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_SUBGROUP_DELIVERY_TIMEOUT,
            value: ObjectPropertyValue::VarInt(timeout_ms),
        });
        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        buf
    }

    /// OBJECT_DELIVERY_TIMEOUT の Object Property を含むバイト列を構築する
    fn encode_object_timeout_property(timeout_ms: u64) -> Vec<u8> {
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_OBJECT_DELIVERY_TIMEOUT,
            value: ObjectPropertyValue::VarInt(timeout_ms),
        });
        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        buf
    }

    /// subgroup stream を開いて先頭 object を受信するヘルパー
    fn open_subgroup_and_recv_first_object(
        client: &mut Session,
        stream_id: DataStreamId,
        track_alias: u64,
        group_id: u64,
        subgroup_id: u64,
        properties_bytes: Option<Vec<u8>>,
    ) {
        let header = SubgroupHeader {
            track_alias,
            group_id,
            subgroup_id: SubgroupIdMode::Explicit(subgroup_id),
            publisher_priority: Some(1),
            has_properties: properties_bytes.is_some(),
            end_of_group: false,
            first_object: true,
        };
        client
            .recv_data_stream_type(stream_id, 0x14)
            .expect("テストフィクスチャの前提条件を満たす");
        let outcome = client
            .recv_subgroup_header(stream_id, &header)
            .expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(outcome, TrackDataAcceptance::Accepted);
        client
            .recv_subgroup_object(
                stream_id,
                &DecodedSubgroupObject {
                    object_id: 0,
                    payload_length: 1,
                    status: None,
                    properties_bytes,
                },
            )
            .expect("テストフィクスチャの前提条件を満たす");
    }

    #[test]
    fn first_object_subgroup_timeout_overrides_track_level() {
        // 先頭 object に SUBGROUP_DELIVERY_TIMEOUT=100 を付与すると
        // Track-level の 500 を上書きして effective subgroup timeout が 100 になる
        let alias = 600;
        let (mut client, _, rid) = establish_with_track_delivery_timeout(alias);

        open_subgroup_and_recv_first_object(
            &mut client,
            DataStreamId(20),
            alias,
            1,
            0,
            Some(encode_subgroup_timeout_property(100)),
        );

        let (subgroup_timeout, _object_timeout) =
            client.subgroup_effective_delivery_timeout(rid, 1, 0);
        assert_eq!(
            subgroup_timeout,
            Some(100),
            "先頭 object の SUBGROUP_DELIVERY_TIMEOUT が Track-level 値を上書きしなければいけない"
        );
    }

    #[test]
    fn first_object_object_timeout_overrides_track_level() {
        // 先頭 object に OBJECT_DELIVERY_TIMEOUT=200 を付与すると
        // Track-level の 500 を上書きして effective object timeout が 200 になる
        let alias = 601;
        let (mut client, _, rid) = establish_with_track_delivery_timeout(alias);

        open_subgroup_and_recv_first_object(
            &mut client,
            DataStreamId(21),
            alias,
            1,
            0,
            Some(encode_object_timeout_property(200)),
        );

        let (_subgroup_timeout, object_timeout) =
            client.subgroup_effective_delivery_timeout(rid, 1, 0);
        assert_eq!(
            object_timeout,
            Some(200),
            "先頭 object の OBJECT_DELIVERY_TIMEOUT が Track-level 値を上書きしなければいけない"
        );
    }

    #[test]
    fn non_first_object_timeout_is_ignored() {
        // 先頭以外の object に付与された delivery timeout は無視される
        let alias = 602;
        let (mut client, _, rid) = establish_with_track_delivery_timeout(alias);

        // 先頭 object は Property なし
        open_subgroup_and_recv_first_object(&mut client, DataStreamId(22), alias, 1, 0, None);

        // 2 番目の object に OBJECT_DELIVERY_TIMEOUT=100 を付与しても無視される
        client
            .recv_subgroup_object(
                DataStreamId(22),
                &DecodedSubgroupObject {
                    object_id: 1,
                    payload_length: 1,
                    status: None,
                    properties_bytes: Some(encode_object_timeout_property(100)),
                },
            )
            .expect("テストフィクスチャの前提条件を満たす");

        // Track-level の OBJECT_DELIVERY_TIMEOUT=500 が維持され、100 に上書きされていないこと
        let (_subgroup_timeout, object_timeout) =
            client.subgroup_effective_delivery_timeout(rid, 1, 0);
        assert_eq!(
            object_timeout,
            Some(500),
            "先頭以外の object の delivery timeout は無視され Track-level 値が維持されなければいけない"
        );
    }

    #[test]
    fn no_object_property_uses_track_level() {
        // Object Property がない場合は Track Property の値が使用される (回帰)
        let alias = 603;
        let (mut client, _, rid) = establish_with_track_delivery_timeout(alias);

        open_subgroup_and_recv_first_object(&mut client, DataStreamId(23), alias, 1, 0, None);

        let (subgroup_timeout, object_timeout) =
            client.subgroup_effective_delivery_timeout(rid, 1, 0);
        assert_eq!(
            object_timeout,
            Some(500),
            "Object Property なしで Track Property の値が使用されなければいけない"
        );
        assert_eq!(
            subgroup_timeout, None,
            "SUBGROUP_DELIVERY_TIMEOUT の Track Property は設定していないため None"
        );
    }

    #[test]
    fn multiple_subgroups_have_independent_timeouts() {
        // 同一 subscription 内で複数 subgroup が異なる timeout を持つ場合の独立性
        // 注意: 同一 (group_id, object_id) を異なる subgroup で受信すると §7.1 により
        // Malformed Track になるため、group_id を分ける
        let alias = 604;
        let (mut client, _, rid) = establish_with_track_delivery_timeout(alias);

        // subgroup (1, 0): SUBGROUP_DELIVERY_TIMEOUT は 100
        open_subgroup_and_recv_first_object(
            &mut client,
            DataStreamId(24),
            alias,
            1,
            0,
            Some(encode_subgroup_timeout_property(100)),
        );

        // subgroup (2, 1): SUBGROUP_DELIVERY_TIMEOUT は 300
        open_subgroup_and_recv_first_object(
            &mut client,
            DataStreamId(25),
            alias,
            2,
            1,
            Some(encode_subgroup_timeout_property(300)),
        );

        // 各 subgroup が独立した値を返すこと
        let (timeout_a, _) = client.subgroup_effective_delivery_timeout(rid, 1, 0);
        let (timeout_b, _) = client.subgroup_effective_delivery_timeout(rid, 2, 1);
        assert_eq!(
            timeout_a,
            Some(100),
            "subgroup (1, 0) は自身の override 値 100 を返さなければいけない"
        );
        assert_eq!(
            timeout_b,
            Some(300),
            "subgroup (2, 1) は自身の override 値 300 を返さなければいけない"
        );
    }

    #[test]
    fn stream_close_removes_override_entry() {
        // subgroup stream 終端後にエントリが削除され Track-level にフォールバックする
        let alias = 605;
        let (mut client, _, rid) = establish_with_track_delivery_timeout(alias);

        open_subgroup_and_recv_first_object(
            &mut client,
            DataStreamId(26),
            alias,
            1,
            0,
            Some(encode_object_timeout_property(100)),
        );

        // 終端前は override が有効
        let (_, object_timeout) = client.subgroup_effective_delivery_timeout(rid, 1, 0);
        assert_eq!(object_timeout, Some(100));

        // stream を閉じる
        client
            .recv_data_stream_closed(DataStreamId(26), RequestStreamEnd::Fin)
            .expect("テストフィクスチャの前提条件を満たす");

        // 終端後はエントリが削除され Track-level にフォールバック
        let (_, object_timeout_after) = client.subgroup_effective_delivery_timeout(rid, 1, 0);
        assert_eq!(
            object_timeout_after,
            Some(500),
            "stream 終端後は Track-level 値にフォールバックしなければいけない"
        );
    }
}

// ─── recv_datagram の type 分岐 (draft-ietf-moq-transport-23 §11) ────────────

/// Padding Datagram (draft-ietf-moq-transport-23 §11.5.2 (Padding Datagrams)) の raw バイト列
///
/// 先頭に type varint、続けて `length` バイトの 0x00 を並べる。
fn padding_datagram_bytes(length: usize) -> Vec<u8> {
    let mut raw = Vec::new();
    shiguredo_moqt::varint::encode(shiguredo_moqt::stream::PADDING_DATAGRAM_TYPE, &mut raw);
    raw.extend(core::iter::repeat_n(0x00, length));
    raw
}

/// 未知の datagram type を受信するとセッションを閉じる
///
/// draft-ietf-moq-transport-23 §11: "An endpoint that receives an unknown datagram type
/// MUST close the session with INVALID_STREAM_HEADER."
///
/// `0x10` は bit4 が立っており §11.2.1 の `0b00X0XXXX` の形に合わない。
/// draft-ietf-moq-transport-23 §11.2.1 は無効 Type 値に対して INVALID_STREAM_HEADER を規定する。
#[test]
fn recv_datagram_unknown_type_closes_session() {
    let (mut client, _server) = establish_pair();
    // type=0x10 (bit4 が立っている) + 適当な後続バイト
    let err = client
        .recv_datagram(&[0x10, 0x00, 0x00, 0x00])
        .expect_err("未知 datagram type はセッションを閉じる");
    assert_eq!(err.code, SESSION_INVALID_STREAM_HEADER);
    assert_eq!(
        err.reason, "unknown datagram type",
        "ヘッダ本体の不正ではなく type の不正として区別されること"
    );
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_INVALID_STREAM_HEADER),
        other => panic!("CloseSession(INVALID_STREAM_HEADER) が期待されたが {other:?}"),
    }
}

/// STATUS と END_OF_GROUP を同時指定した type もセッションを閉じる
///
/// draft-ietf-moq-transport-23 §11.2.1: "Values with both the STATUS bit (0x20) and
/// END_OF_GROUP bit (0x02) set." 具体値 (0x22、0x23、0x26、0x27、0x2A、0x2B、0x2E、0x2F) は上記からの導出。
#[test]
fn recv_datagram_status_with_end_of_group_closes_session() {
    for type_id in [0x22u8, 0x23, 0x26, 0x27, 0x2A, 0x2B, 0x2E, 0x2F] {
        let (mut client, _server) = establish_pair();
        let err = client
            .recv_datagram(&[type_id, 0x00, 0x00, 0x00])
            .expect_err("STATUS + END_OF_GROUP の type は拒否される");
        assert_eq!(
            err.code, SESSION_INVALID_STREAM_HEADER,
            "型 type={type_id:#x}"
        );
        assert_eq!(
            err.reason, "unknown datagram type",
            "type={type_id:#x}: 無効 type として扱われること"
        );
        assert!(
            matches!(
                drain_until_close(&mut client),
                SessionEvent::CloseSession(_)
            ),
            "type={type_id:#x}: セッションが閉じること"
        );
    }
}

/// Padding Datagram は既知 type として破棄される
///
/// draft-ietf-moq-transport-23 §11.5.2: "The receiver MUST discard all data received in a
/// padding datagram."
#[test]
fn recv_datagram_padding_is_discarded() {
    let (mut client, _server) = establish_pair();
    let outcome = client
        .recv_datagram(&padding_datagram_bytes(16))
        .expect("Padding Datagram は受理される");
    assert_eq!(outcome, DatagramAcceptance::Padding);
    assert_eq!(
        client.state(),
        SessionState::Established,
        "Padding でセッションが閉じてはいけない"
    );
}

/// Object Datagram は decode して既存経路へ委譲される
#[test]
fn recv_datagram_object_delegates_to_object_path() {
    let alias = 777;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let raw = ObjectDatagram {
        track_alias: alias,
        group_id: 3,
        object_id: 1,
        publisher_priority: Some(7),
        properties_data: None,
        end_of_group: false,
        status: None,
    }
    .encode()
    .expect("ObjectDatagram の encode に成功すること");
    // Normal object は payload 必須 (§11.2.1: zero-length は Normal status を明示する形しか許されない)
    let raw = [raw, vec![0xAA]].concat();

    let outcome = client
        .recv_datagram(&raw)
        .expect("既知 Track Alias の Object Datagram は受理される");
    assert_eq!(
        outcome,
        DatagramAcceptance::Object(TrackDataAcceptance::Accepted)
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// datagram_writer と同じ組み立て (LocProperties::encode() → ObjectDatagram → encode →
/// recv_datagram) で受信が受理され、Malformed Track にならないこと
///
/// draft-ietf-moq-transport-23 §11.1.2 (Object Properties): Properties は
/// Properties Length + Key-Value-Pairs。`LocProperties::encode()` の Length 込み出力を
/// そのまま ObjectDatagram に渡す。
#[test]
fn datagram_writer_style_object_datagram_is_accepted() {
    let alias = 611;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    // writer 側 (publisher) の組み立て
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(1234),
    });
    let encoded_props = props.encode().expect("正当な LOC properties である");
    let raw = ObjectDatagram {
        track_alias: alias,
        group_id: 5,
        object_id: 1,
        publisher_priority: Some(7),
        properties_data: Some(encoded_props),
        end_of_group: false,
        status: None,
    }
    .encode()
    .expect("ObjectDatagram の encode に成功すること");
    // Normal object は payload 必須 (§11.2.1: zero-length は Normal status を明示する形しか許されない)
    let raw = [raw, vec![0xAA]].concat();

    let outcome = client
        .recv_datagram(&raw)
        .expect("Length 込み Properties の datagram は受理される");
    assert_eq!(
        outcome,
        DatagramAcceptance::Object(TrackDataAcceptance::Accepted)
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// 未知 Track Alias は §11.2 に従いセッションを閉じずに報告される
///
/// type は既知なので §11 の MUST の対象外であり、`recv_object_datagram` と同じ扱いになる。
#[test]
fn recv_datagram_unknown_alias_is_reported_without_closing() {
    let (mut client, _server) = establish_pair();
    let raw = ObjectDatagram {
        track_alias: 999,
        group_id: 3,
        object_id: 1,
        publisher_priority: Some(7),
        properties_data: None,
        end_of_group: false,
        status: None,
    }
    .encode()
    .expect("ObjectDatagram の encode に成功すること");
    // Normal object は payload 必須 (§11.2.1: zero-length は Normal status を明示する形しか許されない)
    let raw = [raw, vec![0xAA]].concat();

    let outcome = client
        .recv_datagram(&raw)
        .expect("未知 Track Alias はセッションを閉じない");
    assert_eq!(
        outcome,
        DatagramAcceptance::Object(TrackDataAcceptance::UnknownTrackAlias)
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// type は既知だがヘッダ本体が壊れている場合は別 reason でセッションを閉じる
#[test]
fn recv_datagram_malformed_object_header_closes_session() {
    let (mut client, _server) = establish_pair();
    // type=0x00 (有効) だが Track Alias 以降が足りない
    let err = client
        .recv_datagram(&[0x00])
        .expect_err("ヘッダ本体が不足していればセッションを閉じる");
    assert_eq!(err.code, SESSION_MALFORMED_OBJECT);
    assert_eq!(
        err.reason, "unexpected end of buffer",
        "unknown type ではなくヘッダ本体の途中終端として区別されること"
    );
}

/// 空の datagram は type varint を読めないためセッションを閉じる
#[test]
fn recv_datagram_empty_closes_session() {
    let (mut client, _server) = establish_pair();
    let err = client
        .recv_datagram(&[])
        .expect_err("type varint が読めなければセッションを閉じる");
    assert_eq!(err.code, SESSION_INVALID_STREAM_HEADER);
    assert_eq!(err.reason, "datagram type varint could not be decoded");
}

// ─── mid-object の FIN (draft-ietf-moq-transport-23 §11.3 (Subgroup Streams)) ────────────

/// subgroup stream の raw バイト列を組み立てる
///
/// SUBGROUP_HEADER + Object 1 件 (payload 4 バイト) を返す。
fn subgroup_stream_bytes(track_alias: u64) -> (SubgroupHeader, Vec<u8>) {
    let header = SubgroupHeader {
        track_alias,
        group_id: 3,
        subgroup_id: SubgroupIdMode::Explicit(7),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    let mut raw = header.encode();
    shiguredo_moqt::stream::subgroup::SubgroupObject {
        object_id_delta: 0,
        payload_length: 4,
        status: None,
    }
    .encode(false, None, &mut raw)
    .expect("SubgroupObject の encode に成功すること");
    raw.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    (header, raw)
}

/// Object 境界での FIN は従来どおり受理される
///
/// 実 decoder の `finish()` が `Ok(())` を返すことを確認したうえで
/// `recv_data_stream_closed` を呼ぶ (アプリケーションの正常系フロー)。
#[test]
fn object_boundary_fin_is_accepted() {
    let alias = 820;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(31);
    let (header, raw) = subgroup_stream_bytes(alias);

    client
        .recv_data_stream_type(stream_id, raw[0] as u64)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("subgroup header の通知に成功すること");

    // 実 decoder に stream 全体を流し込み、Object 境界で終わっていることを確認する
    let mut decoder = shiguredo_moqt::stream::decoder::SubgroupStreamDecoder::new();
    decoder.push(&raw);
    decoder
        .try_decode_header()
        .expect("header の decode に成功すること")
        .expect("header が得られること");
    let object = decoder
        .try_decode_object()
        .expect("object の decode に成功すること")
        .expect("object が得られること");
    let payload = decoder
        .try_read_payload()
        .expect("payload が揃っているので取り出せること");
    assert_eq!(payload.len(), object.payload_length as usize);
    decoder
        .finish()
        .expect("Object 境界で終わっているので finish は成功する");

    client
        .recv_subgroup_object(stream_id, &object)
        .expect("object の通知に成功すること");
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("Object 境界での FIN は受理される");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "Object 境界での FIN でセッションが閉じてはいけない"
    );
}

/// payload 途中での graceful FIN は TRUNCATED_OBJECT でセッションを閉じる
///
/// draft-ietf-moq-transport-23 §11.3: "If a stream ends gracefully (i.e., the stream
/// terminates with a FIN) in the middle of a serialized Object, the receiver SHOULD
/// close the session with TRUNCATED_OBJECT."
#[test]
fn mid_payload_fin_closes_session() {
    let alias = 821;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(32);
    let (header, raw) = subgroup_stream_bytes(alias);

    client
        .recv_data_stream_type(stream_id, raw[0] as u64)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("subgroup header の通知に成功すること");

    // payload を 1 バイト欠いた状態で stream が終わったことにする
    let mut decoder = shiguredo_moqt::stream::decoder::SubgroupStreamDecoder::new();
    decoder.push(&raw[..raw.len() - 1]);
    decoder
        .try_decode_header()
        .expect("header の decode に成功すること")
        .expect("header が得られること");
    decoder
        .try_decode_object()
        .expect("object の decode に成功すること")
        .expect("object が得られること");
    assert!(
        decoder.try_read_payload().is_none(),
        "payload が 1 バイト足りないので読み出せない"
    );
    decoder
        .finish()
        .expect_err("payload が足りないので finish は UnexpectedEof になる");

    let err = client
        .report_mid_object_fin(stream_id)
        .expect_err("mid-object FIN はセッションを閉じる");
    assert_eq!(err.code, SESSION_TRUNCATED_OBJECT);
    assert_eq!(
        err.reason,
        "data stream finished in the middle of a serialized object"
    );
    match drain_until_close(&mut client) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_TRUNCATED_OBJECT),
        other => panic!("CloseSession(TRUNCATED_OBJECT) が期待されたが {other:?}"),
    }
}

/// Object ヘッダ途中での graceful FIN も TRUNCATED_OBJECT でセッションを閉じる
#[test]
fn mid_object_header_fin_closes_session() {
    let alias = 822;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(33);
    let (header, raw) = subgroup_stream_bytes(alias);

    client
        .recv_data_stream_type(stream_id, raw[0] as u64)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("subgroup header の通知に成功すること");

    // Object ヘッダの手前までしか届いていない状態を作る
    let header_len = header.encode().len();
    let mut decoder = shiguredo_moqt::stream::decoder::SubgroupStreamDecoder::new();
    decoder.push(&raw[..header_len + 1]);
    decoder
        .try_decode_header()
        .expect("header の decode に成功すること")
        .expect("header が得られること");
    decoder
        .finish()
        .expect_err("Object ヘッダ途中なので finish は UnexpectedEof になる");

    let err = client
        .report_mid_object_fin(stream_id)
        .expect_err("mid-object FIN はセッションを閉じる");
    assert_eq!(err.code, SESSION_TRUNCATED_OBJECT);
    assert!(matches!(
        drain_until_close(&mut client),
        SessionEvent::CloseSession(_)
    ));
}

/// recv_data_stream_closed を先に呼んでいても report_mid_object_fin はセッションを閉じる
///
/// アプリケーションが FIN 通知と decoder 検査のどちらを先に行うかで結果が変わらないこと。
#[test]
fn report_mid_object_fin_after_stream_closed_still_closes_session() {
    let alias = 823;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(34);
    let (header, raw) = subgroup_stream_bytes(alias);

    client
        .recv_data_stream_type(stream_id, raw[0] as u64)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("subgroup header の通知に成功すること");
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("FIN 通知が先に来ても受理される");

    let err = client
        .report_mid_object_fin(stream_id)
        .expect_err("登録解除済みでもセッションを閉じる");
    assert_eq!(err.code, SESSION_TRUNCATED_OBJECT);
    assert!(matches!(
        drain_until_close(&mut client),
        SessionEvent::CloseSession(_)
    ));
}

/// header 未受信 (AwaitingHeader) での FIN は mid-object ではないので受理される
///
/// draft-ietf-moq-transport-23 §11.3 の mid-object は「シリアライズ途中の Object」であり、
/// ヘッダを 1 バイトも受け取らずに終わった stream は該当しない。境界条件の確認。
#[test]
fn awaiting_header_fin_is_accepted() {
    let (mut client, _server, _rid) = establish_subscribe_track(824);
    let stream_id = DataStreamId(35);
    client
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("stream type の通知に成功すること");
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("header 未受信での FIN は受理される");
    assert_eq!(client.state(), SessionState::Established);
}

// ─── Malformed Track の Track 単位終端 (draft §12.1) ─────────────────

/// Malformed Track を検出しても別 Track の subscription は生き残る
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は「該当 Track の subscription /
/// fetch を cancel する」ことだけを要求しており、セッションや別 Track の request には影響しない。
#[test]
fn malformed_track_keeps_other_track_subscriptions_alive() {
    let (mut client, mut server) = establish_pair();
    // 2 本の subscription を別 Track / 別 alias で確立する
    let mut rids = Vec::new();
    for (name, alias) in [(b"cam".as_slice(), 600u64), (b"mic".as_slice(), 601)] {
        let rid = client
            .send_subscribe(ns(&[b"live"]), name.to_vec(), MessageParameters::new())
            .expect("SUBSCRIBE の送信に成功すること");
        let (_, sub_msg) = take_send_request(&mut client);
        server
            .recv_request(sub_msg)
            .expect("SUBSCRIBE の受信に成功すること");
        server
            .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
            .expect("SUBSCRIBE_OK の送信に成功すること");
        let (_, ok_msg) = take_send_on_stream(&mut server);
        client
            .recv_stream_message(rid, ok_msg)
            .expect("SUBSCRIBE_OK の受信に成功すること");
        rids.push(rid);
    }

    // 1 本目 (alias 600) で Malformed Track を起こす
    let stream_id = DataStreamId(21);
    let header = SubgroupHeader {
        track_alias: 600,
        group_id: 3,
        subgroup_id: SubgroupIdMode::Explicit(7),
        publisher_priority: Some(1),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("subgroup header の通知に成功すること");
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 8,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("1 つ目の object は受理される");
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props.encode(&mut encoded).expect("encode に成功すること");
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 10,
                payload_length: 1,
                status: None,
                properties_bytes: Some(encoded),
            },
        )
        .expect_err("Malformed Track として拒否される");

    assert_eq!(
        client
            .subscription(rids[0])
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated"
    );
    assert_eq!(
        client
            .subscription(rids[1])
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "別 Track の subscription は Established のまま生き残ること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// 同一 Track への subscription を subscriber 役 (client) として確立して request_id を返す
///
/// fill fetch stream の遅延到着を検証するため、draft-ietf-moq-transport-23 §3.4.1
/// (Opening and Closing Fill Fetch Streams) が前提とする FILL_PARAMETERS を購読に載せる。
fn establish_subscription_as_subscriber(
    client: &mut Session,
    server: &mut Session,
    track_name: &[u8],
    alias: u64,
) -> u64 {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: shiguredo_moqt::message_parameter::PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(MessageParameters::new()),
    });
    let rid =
        send_and_recv_subscribe_with_parameters(client, server, &[b"live"], track_name, parameters);
    complete_subscribe(client, server, rid, alias);
    rid
}

/// server (subscriber) から client (publisher) への subscription を確立して request_id を返す
fn establish_subscription_as_publisher(
    client: &mut Session,
    server: &mut Session,
    track_name: &[u8],
    alias: u64,
) -> u64 {
    let rid = server
        .send_subscribe(
            ns(&[b"live"]),
            track_name.to_vec(),
            MessageParameters::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(server);
    client
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(client);
    server
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    rid
}

/// publisher 役が Track に 1 Object を publish する
///
/// FETCH は Objects 未公開の Track に対して INVALID_RANGE になるため、
/// FETCH を確立する前に publisher の Largest Object を作る必要がある。
/// 送信した subgroup stream は終端せず、後続テストの受信には影響しない。
fn publish_one_object_on_track(
    session: &mut Session,
    request_id: u64,
    alias: u64,
    stream_id: DataStreamId,
) {
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(0),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    session
        .send_subgroup_header(stream_id, request_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    session
        .send_subgroup_object(stream_id, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// 同一 Track への FETCH を subscriber 役 (client) として確立して request_id を返す
///
/// 前提: 同じ Track の publisher 役 subscription が確立済みで、
/// `publish_one_object_on_track` により Largest Object (group 1, object 0) が公開済みであること
/// (FETCH は Objects 未公開の Track では INVALID_RANGE になる)。
fn establish_fetch_as_subscriber(
    client: &mut Session,
    server: &mut Session,
    track_name: &[u8],
) -> u64 {
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            track_name.to_vec(),
            MessageParameters::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 1,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    rid
}

/// 同一 Track への FETCH を publisher 役で確立して request_id を返す
///
/// 前提: 同じ Track の publisher 役 subscription が確立済みで、
/// `publish_one_object_on_track` により Largest Object (group 1, object 0) が公開済みであること。
fn establish_fetch_as_publisher(
    client: &mut Session,
    server: &mut Session,
    track_name: &[u8],
) -> u64 {
    let rid = server
        .send_fetch(
            ns(&[b"live"]),
            track_name.to_vec(),
            MessageParameters::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(server);
    client
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 1,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(client);
    server
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    rid
}

/// Malformed Track 条件 1 (Publisher Priority 不一致) を公開 API で起こす
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 1 は、同一 Subgroup ID の
/// 直前 Object と Publisher Priority が異なる場合を Malformed とする。1 本目の stream を
/// RESET で終端して再オープンを許可し、2 本目の header で Priority を変える。
fn trigger_malformed_priority_mismatch(
    client: &mut Session,
    alias: u64,
    stream1: DataStreamId,
    stream2: DataStreamId,
) {
    let header1 = SubgroupHeader {
        track_alias: alias,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream1, header1.encode()[0] as u64)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(stream1, &header1)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );
    client
        .recv_subgroup_object(
            stream1,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_closed(
            stream1,
            RequestStreamEnd::Reset {
                error_code: Some(1),
                reliable_size: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");

    let header2 = SubgroupHeader {
        publisher_priority: Some(2),
        ..header1
    };
    client
        .recv_data_stream_type(stream2, header2.encode()[0] as u64)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = client
        .recv_subgroup_header(stream2, &header2)
        .expect_err("同一 Subgroup の Publisher Priority 変更は Malformed Track になる");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// Malformed Track 検出時に同じ Track の全 subscription を cancel する
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は "cancel any corresponding
/// subscription or fetches for that Track" を MUST とする。draft-23 §3.1 (Subscriptions) も
/// 同一 Track への複数同時 subscription を許可するため、検出した request だけでは足りない。
/// subscription の登録順で最初の候補 (rid1) が header を受理するため、rid1 が検出対象になる。
#[test]
fn malformed_track_cancels_all_subscriptions_on_same_track() {
    let (mut client, mut server) = establish_pair();
    let alias = 620;
    let rid1 = establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    let rid2 = establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(31), DataStreamId(32));

    let (events, reset_stream_ids) = drain_malformed_events_by_request(&mut client);
    assert_eq!(
        client
            .subscription(rid1)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "malformed を検出した subscription が Terminated になること"
    );
    assert_eq!(
        client
            .subscription(rid2)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "同じ Track の sibling subscription も Terminated になること"
    );
    assert_eq!(
        reset_stream_ids,
        vec![DataStreamId(32)],
        "検出した data stream の ResetDataStream が 1 回だけ発行されること"
    );
    for rid in [rid1, rid2] {
        let (cancels, kinds) = events
            .get(&rid)
            .expect("malformed イベントが発行されること");
        assert_eq!(
            cancels,
            &vec!["stop_sending", "reset"],
            "rid={rid}: STOP_SENDING → RESET_STREAM の順で 1 回ずつ発行されること"
        );
        assert_eq!(
            kinds,
            &vec![RequestKind::Subscribe],
            "rid={rid}: RequestTerminated の種別が Subscribe であること"
        );
    }
    assert_eq!(client.state(), SessionState::Established);
}

/// Malformed Track 検出時に同じ Track の FETCH も cancel する
#[test]
fn malformed_track_cancels_same_track_fetch() {
    let (mut client, mut server) = establish_pair();
    let alias = 621;
    let subscription_rid =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    publish_one_object_on_track(&mut server, subscription_rid, alias, DataStreamId(39));
    let fetch_rid = establish_fetch_as_subscriber(&mut client, &mut server, b"cam");

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(33), DataStreamId(34));

    let (events, reset_stream_ids) = drain_malformed_events_by_request(&mut client);
    assert_eq!(
        client
            .subscription(subscription_rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
    assert_eq!(
        client.fetch(fetch_rid).expect("fetch が存在する").state,
        FetchState::Terminated,
        "同じ Track の FETCH も Terminated になること"
    );
    let (cancels, kinds) = events
        .get(&fetch_rid)
        .expect("FETCH の malformed イベントが発行されること");
    assert_eq!(
        cancels,
        &vec!["stop_sending", "reset"],
        "FETCH に STOP_SENDING → RESET_STREAM の順で 1 回ずつ発行されること"
    );
    assert_eq!(
        kinds,
        &vec![RequestKind::Fetch],
        "FETCH の RequestTerminated 種別が Fetch であること"
    );
    assert_eq!(reset_stream_ids, vec![DataStreamId(34)]);
    assert_eq!(client.state(), SessionState::Established);
}

/// malformed track でローカル終端した pending FETCH への遅延 FETCH_OK は吸収する
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) の検出で同じ Track の FETCH も
/// 終端されるが、publisher が cancel を観測する前に送った FETCH_OK は正当に届く。
/// 終端済み request への応答は MUST 検証だけを行い、状態遷移とイベント発行をしない
/// (`Session::is_locally_terminated_request` の吸収経路)。
#[test]
fn malformed_track_absorbs_late_fetch_ok_on_terminated_fetch() {
    let (mut client, mut server) = establish_pair();
    let alias = 625;
    let subscription_rid =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    publish_one_object_on_track(&mut server, subscription_rid, alias, DataStreamId(41));
    // FETCH_OK / REQUEST_ERROR をまだ受けていない pending FETCH を作る
    let fetch_rid = client
        .send_fetch(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(37), DataStreamId(38));
    assert_eq!(
        client.fetch(fetch_rid).expect("fetch が存在する").state,
        FetchState::Terminated,
        "malformed 検出で同じ Track の FETCH もローカル終端されること"
    );

    client
        .recv_stream_message(
            fetch_rid,
            ControlMessage::RequestOk(shiguredo_moqt::message::RequestOk {
                parameters: fetch_ok_params(Some(Location {
                    group_id: 1,
                    object_id: 0,
                })),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("終端済み fetch への遅延 FETCH_OK が吸収されること");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "遅延応答でセッションを閉じないこと"
    );
    assert_eq!(
        client.fetch(fetch_rid).expect("fetch が存在する").state,
        FetchState::Terminated,
        "吸収した応答で状態を Established に戻さないこと"
    );
}

/// malformed track でローカル終端した FETCH への遅延 FETCH 応答 stream は破棄対象として吸収する
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) の検出で同じ Track の FETCH も cancel
/// されるが、publisher が cancel を観測する前に開いた FETCH 応答 stream は正当に届く。
/// bidi request stream の reset は送信方向だけを閉じるため
/// (draft-ietf-moq-transport-23 §6.4.2.2 (Graceful Request Stream Closure))、data stream は
/// 別 stream であり到着順の保証もない。ローカル終端済み (`rejected_request_ids` に記録済み) の
/// request への遅延 FETCH_HEADER は破棄対象 stream として登録し、以後の受信と終端通知を
/// no-op で吸収する。
#[test]
fn malformed_track_absorbs_late_fetch_data_stream_on_terminated_fetch() {
    use shiguredo_moqt::session::types::FetchHeaderAcceptance;

    let (mut client, mut server) = establish_pair();
    let alias = 628;
    let subscription_rid =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    publish_one_object_on_track(&mut server, subscription_rid, alias, DataStreamId(45));
    let fetch_rid = establish_fetch_as_subscriber(&mut client, &mut server, b"cam");

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(46), DataStreamId(47));
    assert_eq!(
        client.fetch(fetch_rid).expect("fetch が存在する").state,
        FetchState::Terminated,
        "malformed 検出で同じ Track の FETCH もローカル終端されること"
    );

    // publisher が cancel を観測する前に開いた FETCH 応答 stream が遅延して届く
    let stream_id = DataStreamId(48);
    client
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_fetch_header(
                stream_id,
                &FetchHeader {
                    request_id: fetch_rid
                }
            )
            .expect("終端済み fetch への遅延 FETCH_HEADER が受理されること"),
        FetchHeaderAcceptance::Accepted,
        "破棄対象 stream として受理すること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "遅延 data stream でセッションを閉じないこと"
    );

    // 破棄対象 stream として終端 (FIN) も吸収する
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("破棄対象 stream の終端通知が吸収されること");
    assert_eq!(client.state(), SessionState::Established);
}

/// Malformed Track 検出時に別 Track と publisher 役の subscription は影響を受けない
#[test]
fn malformed_track_keeps_other_track_and_publisher_role_requests() {
    let (mut client, mut server) = establish_pair();
    let alias = 622;
    let subscriber_rid =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    // 同じ Track を client が publisher 役としても購読する (別 role のため対象外)
    let publisher_rid = establish_subscription_as_publisher(&mut client, &mut server, b"cam", 623);
    // 別 Track の subscription も影響を受けない
    let rid = establish_subscription_as_subscriber(&mut client, &mut server, b"mic", 624);

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(35), DataStreamId(36));

    let (events, _) = drain_malformed_events_by_request(&mut client);
    assert_eq!(
        client
            .subscription(subscriber_rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
    assert_eq!(
        client
            .subscription(publisher_rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "publisher 役の subscription は対象外であること"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "別 Track の subscription は影響を受けないこと"
    );
    assert!(!events.contains_key(&publisher_rid));
    assert!(!events.contains_key(&rid));
    assert_eq!(client.state(), SessionState::Established);
}

/// Malformed Track 検出時に別 Track と publisher 役の FETCH は影響を受けない
#[test]
fn malformed_track_keeps_other_track_and_publisher_role_fetches() {
    let (mut client, mut server) = establish_pair();
    let alias = 625;
    let subscriber_rid =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    // 同じ Track の publisher 役 subscription と、client が応答する FETCH
    let publisher_rid = establish_subscription_as_publisher(&mut client, &mut server, b"cam", 626);
    publish_one_object_on_track(&mut client, publisher_rid, 626, DataStreamId(40));
    let publisher_fetch_rid = establish_fetch_as_publisher(&mut client, &mut server, b"cam");
    // 別 Track の subscription と FETCH
    let other_rid = establish_subscription_as_subscriber(&mut client, &mut server, b"mic", 627);
    publish_one_object_on_track(&mut server, other_rid, 627, DataStreamId(41));
    let other_fetch_rid = establish_fetch_as_subscriber(&mut client, &mut server, b"mic");

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(42), DataStreamId(43));

    let (events, reset_stream_ids) = drain_malformed_events_by_request(&mut client);
    assert_eq!(
        client
            .subscription(subscriber_rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
    assert_eq!(
        client
            .subscription(publisher_rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "publisher 役の subscription は対象外であること"
    );
    assert_eq!(
        client
            .fetch(publisher_fetch_rid)
            .expect("fetch が存在する")
            .state,
        FetchState::Established,
        "publisher 役の FETCH は対象外であること"
    );
    assert_eq!(
        client
            .subscription(other_rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established
    );
    assert_eq!(
        client
            .fetch(other_fetch_rid)
            .expect("fetch が存在する")
            .state,
        FetchState::Established,
        "別 Track の FETCH は影響を受けないこと"
    );
    assert!(!events.contains_key(&publisher_fetch_rid));
    assert!(!events.contains_key(&other_fetch_rid));
    assert_eq!(reset_stream_ids, vec![DataStreamId(43)]);
    assert_eq!(client.state(), SessionState::Established);
}

/// Malformed Track 検出時に drain 中の sibling は二重終端せず破棄対象へ移す
#[test]
fn malformed_track_clears_draining_sibling_without_duplicate_termination() {
    let (mut client, mut server) = establish_pair();
    let detecting_alias = 628;
    let draining_alias = 629;
    // header の帰属先が rid_detecting になるよう先に確立する
    let rid_detecting =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", detecting_alias);
    let rid_draining =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", draining_alias);

    // rid_draining へ PUBLISH_DONE を送り drain 状態にする
    server
        .send_publish_done(
            rid_draining,
            shiguredo_moqt::error::PUBLISH_DONE_TRACK_ENDED,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid_draining, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client
            .subscription(rid_draining)
            .expect("subscription が存在する")
            .publish_done
            .is_some(),
        "PUBLISH_DONE 受信直後は drain 中であること"
    );

    trigger_malformed_priority_mismatch(
        &mut client,
        detecting_alias,
        DataStreamId(44),
        DataStreamId(45),
    );

    let (events, reset_stream_ids) = drain_malformed_events_by_request(&mut client);
    assert_eq!(
        client
            .subscription(rid_detecting)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
    assert_eq!(
        client
            .subscription(rid_draining)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
    assert!(
        !events.contains_key(&rid_draining),
        "drain 中の sibling には終端イベントを重複発行しないこと"
    );
    assert_eq!(
        client
            .subscription(rid_draining)
            .expect("subscription が存在する")
            .publish_done,
        None,
        "malformed 検出後は drain を解除して破棄対象に移ること"
    );
    assert_eq!(reset_stream_ids, vec![DataStreamId(45)]);

    // drain 解除後は同 alias の遅延 datagram が破棄されること
    let acceptance = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: draining_alias,
            group_id: 1,
            object_id: 0,
            publisher_priority: Some(0),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("遅延 datagram は破棄として受理されること");
    assert_eq!(
        acceptance,
        TrackDataAcceptance::Discarded,
        "drain 解除後の遅延 datagram が破棄されること"
    );

    // PUBLISH_DONE より後に開かれる fill fetch stream は live な stream として受理され
    // (破棄対象化は subscription の破棄時)、セッションを閉じないこと
    client
        .recv_data_stream_type(DataStreamId(46), FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_fetch_header(
            DataStreamId(46),
            &FetchHeader {
                request_id: rid_draining,
            },
        )
        .expect("遅延 fill FETCH_HEADER は破棄対象として受理されること");
    // アプリが subscription を破棄した後も、開設済み fill stream の終端通知は no-op で
    // 吸収され、セッションを閉じない
    client
        .forget_subscription(rid_draining)
        .expect("drain 解除済みの subscription は破棄できること");
    client
        .recv_data_stream_closed(DataStreamId(46), RequestStreamEnd::Fin)
        .expect("破棄後の fill stream FIN は no-op で吸収されること");
    client
        .recv_request_stream_closed(rid_draining, RequestStreamEnd::Fin)
        .expect("破棄後の bidi request stream close は no-op で吸収されること");
    assert_eq!(client.state(), SessionState::Established);
}

/// drain 解除した sibling は request stream close 後も遅延 fill stream を受理する
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE): PUBLISH_DONE は late-opening stream より
/// 先に届きうる。request stream の close が先に届いても、同じ subscription の遅延 fill fetch
/// stream は引き続き受理し、アプリが subscription を破棄した後の終端通知も no-op で吸収する。
#[test]
fn malformed_track_drain_cleared_sibling_tolerates_late_fill_after_close() {
    let (mut client, mut server) = establish_pair();
    let detecting_alias = 630;
    let draining_alias = 631;
    let _rid_detecting =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", detecting_alias);
    let rid_draining =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", draining_alias);

    // rid_draining を drain 状態にしてから、rid_detecting 側で malformed を検出する
    server
        .send_publish_done(
            rid_draining,
            shiguredo_moqt::error::PUBLISH_DONE_TRACK_ENDED,
            0,
            shiguredo_moqt::message::ReasonPhrase::new("ended")
                .expect("テストフィクスチャの前提条件を満たす"),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, done_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid_draining, done_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    trigger_malformed_priority_mismatch(
        &mut client,
        detecting_alias,
        DataStreamId(50),
        DataStreamId(51),
    );

    // request stream close が先に届いても遅延 fill fetch stream を受理すること
    client
        .recv_request_stream_closed(rid_draining, RequestStreamEnd::Fin)
        .expect("request stream close は受理されること");
    client
        .recv_data_stream_type(DataStreamId(52), FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_fetch_header(
            DataStreamId(52),
            &FetchHeader {
                request_id: rid_draining,
            },
        )
        .expect("request stream close 後の遅延 fill FETCH_HEADER が受理されること");

    // 破棄後は開設済み fill stream の終端通知を no-op で吸収すること
    client
        .forget_subscription(rid_draining)
        .expect("drain 解除済みの subscription は破棄できること");
    client
        .recv_data_stream_closed(DataStreamId(52), RequestStreamEnd::Fin)
        .expect("破棄後の fill stream FIN は no-op で吸収されること");
    assert_eq!(client.state(), SessionState::Established);
}

/// データストリーム終端済みの sibling FETCH には malformed の cancel を発行しない
///
/// FETCH 応答の data stream が FIN で終端すると fetch は `Terminated` になる。この状態の
/// sibling は cancel で止める対象が残っていないため、malformed 検出時もイベントを発行しない
/// (`terminate_request_for_malformed_track` の FETCH 分岐)。
#[test]
fn malformed_track_does_not_cancel_data_stream_finished_fetch() {
    let (mut client, mut server) = establish_pair();
    let alias = 632;
    let subscription_rid =
        establish_subscription_as_subscriber(&mut client, &mut server, b"cam", alias);
    publish_one_object_on_track(&mut server, subscription_rid, alias, DataStreamId(53));
    let fetch_rid = establish_fetch_as_subscriber(&mut client, &mut server, b"cam");

    // FETCH 応答の data stream を開いて LARGEST_OBJECT の位置まで Object を送り、FIN で
    // 終端して fetch を Terminated にする。空の応答で FIN すると、要求範囲全体が
    // 不存在と確定し (draft-ietf-moq-transport-23 §3.2.2 (Gaps in a Fetch Stream))、
    // 後続の同一 Track の Object 受信が Malformed Track 条件 10 と衝突するため、
    // 応答範囲の終端に実在する Object を 1 つ含める。
    server
        .send_fetch_header(DataStreamId(54), fetch_rid)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_type(DataStreamId(54), FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_fetch_header(
            DataStreamId(54),
            &FetchHeader {
                request_id: fetch_rid,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_object(
            DataStreamId(54),
            &Location {
                group_id: 1,
                object_id: 0,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_fetch_entry(DataStreamId(54), &fetch_object_entry(1, 0))
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_data_stream_closed(DataStreamId(54))
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_closed(DataStreamId(54), RequestStreamEnd::Fin)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client.fetch(fetch_rid).expect("fetch が存在する").state,
        FetchState::Terminated,
        "data stream FIN で fetch が Terminated になること"
    );

    trigger_malformed_priority_mismatch(&mut client, alias, DataStreamId(55), DataStreamId(56));

    let (events, _) = drain_malformed_events_by_request(&mut client);
    assert!(
        !events.contains_key(&fetch_rid),
        "終端済み FETCH には malformed の cancel イベントを発行しないこと"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// datagram 経路の Malformed Track も同じ Track の subscription を終端する
///
/// datagram は stream を持たないので `ResetDataStream` は発行されない。
#[test]
fn malformed_track_via_datagram_terminates_subscription() {
    let alias = 610;
    let (mut client, _server, rid) = establish_subscribe_track(alias);

    client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 8,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("1 つ目の datagram は受理される");

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props.encode(&mut encoded).expect("encode に成功すること");
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 10,
            publisher_priority: Some(7),
            properties_data: Some(encoded),
            end_of_group: false,
            status: None,
        })
        .expect_err("Malformed Track として拒否される");
    assert_eq!(
        err.reason, "PRIOR_OBJECT_ID_GAP covers a previously received object",
        "二重 Length による decode 失敗ではなく PRIOR_OBJECT_ID_GAP 経路で拒否されること"
    );

    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
    assert_eq!(client.state(), SessionState::Established);

    let mut saw_terminated = false;
    while let Some(e) = client.poll_event() {
        match e {
            SessionEvent::ResetDataStream { .. } => {
                panic!("datagram には reset 対象の stream が無い")
            }
            SessionEvent::RequestTerminated {
                reason: TerminationReason::MalformedTrack { reason },
                ..
            } => {
                assert_eq!(
                    reason,
                    "PRIOR_OBJECT_ID_GAP covers a previously received object"
                );
                saw_terminated = true;
            }
            SessionEvent::CloseSession(err) => panic!("セッションを閉じてはいけない: {err:?}"),
            _ => {}
        }
    }
    assert!(
        saw_terminated,
        "RequestTerminated(MalformedTrack) が発行されること"
    );
}

/// Track Property と Object Property の両方に MSF_COMPRESSION があると Malformed Track
///
/// draft-ietf-moq-msf-02 §12.1 (Compression Signaling): publisher は同じ track で
/// Track Property と Object Property の両方を使ってはならない (MUST NOT)。subscriber は
/// Track Property を優先せず、購読を cancel する。
#[test]
fn subgroup_object_with_both_compression_signaling_is_malformed_track() {
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };

    let alias = 711;
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    let (mut client, _server, rid) =
        establish_subscribe_track_with_properties(alias, track_properties);
    open_incoming_subgroup(&mut client, DataStreamId(90), alias, 3, 0, false);

    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("encode に成功すること");
    let err = client
        .recv_subgroup_object(DataStreamId(90), &object_with_properties(1, encoded))
        .expect_err("MSF_COMPRESSION の併用は Malformed Track として拒否される");
    assert_eq!(
        err.reason, "track and object MSF_COMPRESSION are both set",
        "§12.1 の併用禁止を理由にすること"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "Malformed Track で購読が終端されること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じない"
    );
}

/// datagram でも MSF_COMPRESSION の併用を Malformed Track として拒否する
#[test]
fn datagram_object_with_both_compression_signaling_is_malformed_track() {
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };

    let alias = 712;
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    let (mut client, _server, rid) =
        establish_subscribe_track_with_properties(alias, track_properties);

    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("encode に成功すること");
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 8,
            publisher_priority: Some(7),
            properties_data: Some(encoded),
            end_of_group: false,
            status: None,
        })
        .expect_err("MSF_COMPRESSION の併用は Malformed Track として拒否される");
    assert_eq!(
        err.reason, "track and object MSF_COMPRESSION are both set",
        "§12.1 の併用禁止を理由にすること"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "Malformed Track で購読が終端されること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じない"
    );
}

// ─── EndOfGroup / EndOfTrack の意味論 (draft §11.1.1 / §11.3.1 / §11.2.1) ─────

/// subgroup stream を開いて object を 1 件流すヘルパー
fn open_incoming_subgroup(
    client: &mut Session,
    stream_id: DataStreamId,
    track_alias: u64,
    group_id: u64,
    subgroup_id: u64,
    end_of_group: bool,
) {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: SubgroupIdMode::Explicit(subgroup_id),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, header.encode()[0] as u64)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("subgroup header の通知に成功すること");
}

/// End of Group を宣言した位置より後ろの同 Group Object は拒否される
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 4: "An Object is received in a Group
/// whose Object ID is larger than the final Object in the Group. The final Object in a Group is the
/// Object with Status END_OF_GROUP, ..." であるため、終端を宣言した Object 自身 (同一位置) は
/// Malformed にせず、条件 6 の内容比較に委ねる (§11.1.1 の "greater than or equal to" は、宣言後に
/// 存在しない Object を述べたものと解釈する。§2.1.2 (Object States) は Gone / Unknown と記録した
/// Object の受信を誤りとしないが、不存在と確定した Object の受信は §12.1 の条件 10 が malformed とする)。
#[test]
fn object_after_end_of_group_status_is_rejected() {
    let alias = 700;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(80), alias, 3, 0, false);

    client
        .recv_subgroup_object(DataStreamId(80), &normal_object(1))
        .expect("終端前の object は受理される");
    client
        .recv_subgroup_object(DataStreamId(80), &status_object(5, 0x3))
        .expect("End of Group マーカーは受理される");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .get(&3),
        Some(&6),
        "終端を宣言した Object 自身は存在するものとして 1 つ先の 6 が記録されること"
    );

    // 別 stream で同 Group の object_id >= 6 を送る
    open_incoming_subgroup(&mut client, DataStreamId(81), alias, 3, 1, false);
    let err = client
        .recv_subgroup_object(DataStreamId(81), &normal_object(6))
        .expect_err("End of Group 以降の object は拒否される");
    assert_eq!(err.reason, "object received after End of Group");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "§12.1 の Malformed Track 経路で subscription が終端されること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じない"
    );
}

/// End of Group を宣言した Object 自身を同一内容で再受信しても Malformed にしない
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 4 は "larger than the final Object" だけを
/// Malformed とするため、final Object 自身の重複は条件 6 の内容比較 (同一内容なら受理) に委ねる。
#[test]
fn duplicate_object_at_end_of_group_position_is_accepted() {
    let alias = 704;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(88), alias, 3, 0, false);

    client
        .recv_subgroup_object(DataStreamId(88), &status_object(5, 0x3))
        .expect("End of Group マーカーは受理される");
    // 同じ stream / 同じ Subgroup で同一内容の End of Group status を再送する
    client
        .recv_subgroup_object(DataStreamId(88), &status_object(5, 0x3))
        .expect("同一内容の重複は Malformed にしない");

    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "同一内容の重複で subscription を終端しないこと"
    );
    let (cancels, resets, terminated) = drain_malformed_events(&mut client, rid, None);
    assert_eq!(
        (cancels.len(), resets, terminated),
        (0, 0, 0),
        "Malformed Track のイベントを発行しないこと"
    );
}

/// End of Group を宣言した位置で内容が異なる重複は Malformed Track になる (条件 6)
///
/// 別 Subgroup から同じ位置へ届いた同一 Object は `ObjectFieldTracker` が Subgroup ID の差異を
/// 検出する (draft-ietf-moq-transport-23 §7.1 (Caching Relays))。
#[test]
fn duplicate_object_at_end_of_group_position_from_different_subgroup_is_rejected() {
    let alias = 705;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(89), alias, 3, 0, false);
    client
        .recv_subgroup_object(DataStreamId(89), &status_object(5, 0x3))
        .expect("End of Group マーカーは受理される");

    // 同じ位置を別 Subgroup から送る (Subgroup ID が異なる重複)
    open_incoming_subgroup(&mut client, DataStreamId(90), alias, 3, 1, false);
    let err = client
        .recv_subgroup_object(DataStreamId(90), &status_object(5, 0x3))
        .expect_err("内容が異なる同一位置の重複は拒否される");
    assert_eq!(
        err.reason,
        "malformed track: duplicate Object with different Subgroup ID"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
}

/// 終端宣言と同じ位置に通常 Object が先に到着してから終端宣言が届く順序も Malformed になる
///
/// 条件 6 が status の有無 (payload の比較キー) の差異として検出する。
#[test]
fn data_object_then_end_of_group_status_at_same_position_is_rejected() {
    let alias = 706;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(91), alias, 3, 0, false);
    client
        .recv_subgroup_object(DataStreamId(91), &normal_object(5))
        .expect("通常 Object は受理される");

    // 同じ位置に End of Group status が届く (status の有無が異なる重複)
    let err = client
        .recv_subgroup_object(DataStreamId(91), &status_object(5, 0x3))
        .expect_err("同一位置で内容が異なる Object は拒否される");
    assert_eq!(
        err.reason,
        "malformed track: duplicate Object with different Payload"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
}

/// 終端宣言の後に同じ位置へ通常 Object が届く順序も Malformed になる
///
/// 条件 6 が status の有無 (payload の比較キー) の差異として検出する。
#[test]
fn end_of_group_status_then_data_object_at_same_position_is_rejected() {
    let alias = 708;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(94), alias, 3, 0, false);
    client
        .recv_subgroup_object(DataStreamId(94), &status_object(5, 0x3))
        .expect("End of Group マーカーは受理される");

    // 同じ位置に通常 Object が届く (status の有無が異なる重複)
    let err = client
        .recv_subgroup_object(DataStreamId(94), &normal_object(5))
        .expect_err("同一位置で内容が異なる Object は拒否される");
    assert_eq!(
        err.reason,
        "malformed track: duplicate Object with different Payload"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
}

/// End of Track を宣言した Object 自身を同一内容で再受信しても Malformed にしない
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 5 も "larger than the final Object" である。
#[test]
fn duplicate_object_at_end_of_track_position_is_accepted() {
    let alias = 707;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(92), alias, 3, 0, false);
    client
        .recv_subgroup_object(DataStreamId(92), &status_object(7, 0x4))
        .expect("End of Track マーカーは受理される");
    client
        .recv_subgroup_object(DataStreamId(92), &status_object(7, 0x4))
        .expect("同一内容の重複は Malformed にしない");

    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "同一内容の重複で subscription を終端しないこと"
    );
    // 宣言位置より後ろは従来どおり拒否される
    open_incoming_subgroup(&mut client, DataStreamId(93), alias, 3, 1, false);
    let err = client
        .recv_subgroup_object(DataStreamId(93), &normal_object(8))
        .expect_err("End of Track 以降の object は拒否される");
    assert_eq!(err.reason, "object received after End of Track");
}

/// End of Group より小さい Object ID は引き続き受理される (境界)
#[test]
fn object_before_end_of_group_is_accepted() {
    let alias = 701;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(82), alias, 3, 0, false);
    client
        .recv_subgroup_object(DataStreamId(82), &status_object(5, 0x3))
        .expect("End of Group マーカーは受理される");

    open_incoming_subgroup(&mut client, DataStreamId(83), alias, 3, 1, false);
    client
        .recv_subgroup_object(DataStreamId(83), &normal_object(4))
        .expect("End of Group より小さい Object ID は受理される");
}

/// End of Track を宣言した位置より後ろの Object は拒否される
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 5: "An Object is received whose Group
/// and Object ID are larger than the final Object in the Track. The final Object in a Track is the
/// Object with Status END_OF_TRACK ..." であるため、終端を宣言した Object 自身 (同一位置) は
/// Malformed にしない (同じ位置の重複は条件 6 の内容比較に委ねる)。
#[test]
fn object_after_end_of_track_status_is_rejected() {
    let alias = 702;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(84), alias, 3, 0, false);
    client
        .recv_subgroup_object(DataStreamId(84), &status_object(7, 0x4))
        .expect("End of Track マーカーは受理される");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .end_of_track,
        Some(Location {
            group_id: 3,
            object_id: 7
        })
    );

    // より後ろの Group の object も拒否される
    open_incoming_subgroup(&mut client, DataStreamId(85), alias, 4, 0, false);
    let err = client
        .recv_subgroup_object(DataStreamId(85), &normal_object(0))
        .expect_err("End of Track 以降の object は拒否される");
    assert_eq!(err.reason, "object received after End of Track");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated
    );
}

/// End of Track より前の Location は受理される (境界)
#[test]
fn object_before_end_of_track_is_accepted() {
    let alias = 703;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(86), alias, 5, 0, false);
    client
        .recv_subgroup_object(DataStreamId(86), &status_object(7, 0x4))
        .expect("End of Track マーカーは受理される");

    open_incoming_subgroup(&mut client, DataStreamId(87), alias, 4, 0, false);
    client
        .recv_subgroup_object(DataStreamId(87), &normal_object(999))
        .expect("End of Track より前の Group は受理される");
}

/// SUBGROUP_HEADER の END_OF_GROUP bit + FIN で Group 終端が確定する
///
/// draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header): "indicates that this subgroup contains
/// the largest Object in the Group. When set to 1, the subscriber can infer the final Object in
/// the Group when the data stream is terminated by a FIN."
#[test]
fn end_of_group_header_bit_with_fin_sets_group_end() {
    let alias = 704;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(88), alias, 3, 0, true);
    client
        .recv_subgroup_object(DataStreamId(88), &normal_object(2))
        .expect("object は受理される");

    // FIN 前は終端が確定していない
    assert!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .is_empty(),
        "FIN 前は Group 終端が確定しない"
    );

    client
        .recv_data_stream_closed(DataStreamId(88), RequestStreamEnd::Fin)
        .expect("FIN の通知に成功すること");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .get(&3),
        Some(&3),
        "最終 Object ID 2 の 1 つ後ろ (3) が存在しない最小 ID になること"
    );

    // 以降その Group に object_id >= 3 は来られない
    open_incoming_subgroup(&mut client, DataStreamId(89), alias, 3, 1, false);
    client
        .recv_subgroup_object(DataStreamId(89), &normal_object(3))
        .expect_err("Group 終端後の object は拒否される");
}

/// END_OF_GROUP bit が立っていても RESET なら Group 終端は確定しない
///
/// §11.3.1 は "when the data stream is terminated by a FIN" と FIN に限定している。
#[test]
fn end_of_group_header_bit_with_reset_does_not_set_group_end() {
    let alias = 705;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    open_incoming_subgroup(&mut client, DataStreamId(90), alias, 3, 0, true);
    client
        .recv_subgroup_object(DataStreamId(90), &normal_object(2))
        .expect("object は受理される");
    client
        .recv_data_stream_closed(
            DataStreamId(90),
            RequestStreamEnd::Reset {
                error_code: Some(0),
                reliable_size: None,
            },
        )
        .expect("RESET の通知に成功すること");

    assert!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .is_empty(),
        "RESET では Group 終端が確定しないこと"
    );
}

/// datagram の END_OF_GROUP bit が状態に反映される
///
/// draft-ietf-moq-transport-23 §11.2.1 (Object Datagram): "no Object with the same Group ID and
/// an Object ID greater than the Object ID in this datagram exists."
#[test]
fn datagram_end_of_group_bit_sets_group_end() {
    let alias = 706;
    let (mut client, _server, rid) = establish_subscribe_track(alias);

    client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 4,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: true,
            status: None,
        })
        .expect("END_OF_GROUP bit 付き datagram は受理される");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .ended_groups
            .get(&3),
        Some(&5),
        "宣言位置 4 の 1 つ後ろ (5) が存在しない最小 ID になること"
    );

    // object_id 4 はまだ有効、5 は拒否される
    client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 4,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("宣言位置自身は存在しうる");
    client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 3,
            object_id: 5,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect_err("宣言位置より大きい Object ID は拒否される");
}

// ─── Stream Reset のエラーコード (draft §12.5 / §11.3.2) ────────────

/// 理由からエラーコードへの対応表が draft-ietf-moq-transport-23 §12.5 と一致する
#[test]
fn data_stream_reset_reason_maps_to_spec_codes() {
    use shiguredo_moqt::error::{
        STREAM_CANCELLED, STREAM_DELIVERY_TIMEOUT, STREAM_EXCESSIVE_LOAD,
        STREAM_EXPIRED_AUTH_TOKEN, STREAM_GOING_AWAY, STREAM_INTERNAL_ERROR,
        STREAM_MALFORMED_TRACK, STREAM_SESSION_CLOSED, STREAM_TOO_FAR_BEHIND,
    };
    use shiguredo_moqt::session::types::DataStreamResetReason as R;
    assert_eq!(R::InternalError.error_code(), STREAM_INTERNAL_ERROR);
    assert_eq!(R::Cancelled.error_code(), STREAM_CANCELLED);
    assert_eq!(R::DeliveryTimeout.error_code(), STREAM_DELIVERY_TIMEOUT);
    assert_eq!(R::SessionClosed.error_code(), STREAM_SESSION_CLOSED);
    assert_eq!(R::GoingAway.error_code(), STREAM_GOING_AWAY);
    assert_eq!(R::TooFarBehind.error_code(), STREAM_TOO_FAR_BEHIND);
    assert_eq!(R::ExpiredAuthToken.error_code(), STREAM_EXPIRED_AUTH_TOKEN);
    assert_eq!(R::ExcessiveLoad.error_code(), STREAM_EXCESSIVE_LOAD);
    assert_eq!(R::MalformedTrack.error_code(), STREAM_MALFORMED_TRACK);
}

/// publisher 側の outgoing subgroup stream を開く
fn open_outgoing_subgroup(
    server: &mut Session,
    rid: u64,
    stream_id: DataStreamId,
    alias: u64,
    group_id: u64,
    subgroup_id: u64,
) {
    server
        .send_subgroup_header(
            stream_id,
            rid,
            &SubgroupHeader {
                track_alias: alias,
                group_id,
                subgroup_id: SubgroupIdMode::Explicit(subgroup_id),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("subgroup header の送信に成功すること");
}

/// アプリ起点の cancel は `STREAM_CANCELLED` (0x1) で reset される
///
/// draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes): "CANCELLED (0x1): The stream
/// was cancelled by either endpoint."
#[test]
fn cancel_uses_stream_cancelled_code() {
    let alias = 800;
    let (_client, mut server, rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(95);
    open_outgoing_subgroup(&mut server, rid, stream_id, alias, 3, 0);
    while server.poll_event().is_some() {}

    server
        .reset_outgoing_data_stream(stream_id, DataStreamResetReason::Cancelled)
        .expect("cancel に成功すること");

    let mut saw_reset = false;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::ResetDataStream {
            stream_id: reset_id,
            error_code,
            reliable_size,
            tracking: _,
        } = e
        {
            assert_eq!(reset_id, stream_id);
            assert_eq!(
                error_code,
                shiguredo_moqt::error::STREAM_CANCELLED,
                "CANCELLED (0x1) が使われること"
            );
            assert_eq!(
                reliable_size, None,
                "旧 API では RESET_STREAM (reliable_size なし) になること"
            );
            saw_reset = true;
        }
    }
    assert!(saw_reset, "ResetDataStream が発行されること");
}

/// RESET_STREAM_AT の reliable_size はイベントに反映され、追跡状態も終端する
///
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams)
#[test]
fn reset_at_propagates_reliable_size_to_event_and_tracker() {
    let alias = 802;
    let (_client, mut server, rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(96);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 3,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    while server.poll_event().is_some() {}

    server
        .reset_outgoing_data_stream_at(stream_id, DataStreamResetReason::Cancelled, Some(42))
        .expect("reset_at に成功すること");

    let mut saw_reset = false;
    while let Some(e) = server.poll_event() {
        if let SessionEvent::ResetDataStream {
            stream_id: reset_id,
            error_code,
            reliable_size,
            tracking: _,
        } = e
        {
            assert_eq!(reset_id, stream_id);
            assert_eq!(
                error_code,
                shiguredo_moqt::error::STREAM_CANCELLED,
                "CANCELLED (0x1) が使われること"
            );
            assert_eq!(
                reliable_size,
                Some(42),
                "指定した reliable_size がイベントに反映されること"
            );
            saw_reset = true;
        }
    }
    assert!(
        saw_reset,
        "RESET_STREAM_AT では reliable_size 付きの ResetDataStream が発行されること"
    );
    // 追跡状態も終端している (旧 stream id が除去され、同一 Subgroup を再オープンできる)
    let err = server
        .send_subgroup_object(stream_id, 0, None)
        .expect_err("終端済み stream への送信は拒否されること");
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    server
        .send_subgroup_header(DataStreamId(97), rid, &header)
        .expect("reset 済み Subgroup は再オープンできること");
}

/// reset だけでは subscription 状態が壊れない
///
/// uni stream の早期終了は MOQT application state に影響しない
/// (draft-ietf-moq-transport-23 §6.4.1 (Unidirectional Streams)。旧 draft-20 の
/// Stream Cancellation 節は draft-21 で削除された)
#[test]
fn reset_does_not_affect_subscription_state() {
    let alias = 801;
    let (_client, mut server, rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(96);
    open_outgoing_subgroup(&mut server, rid, stream_id, alias, 3, 0);

    server
        .reset_outgoing_data_stream(stream_id, DataStreamResetReason::Cancelled)
        .expect("cancel に成功すること");

    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "reset で subscription が終了してはいけない"
    );
    assert_eq!(server.state(), SessionState::Established);

    // 同一 subscription で別 subgroup stream を開き直して送信できること
    let next_stream = DataStreamId(97);
    open_outgoing_subgroup(&mut server, rid, next_stream, alias, 3, 1);
    server
        .send_subgroup_object(next_stream, 0, None)
        .expect("reset 後も同一 subscription で送信できること");
}

/// 生のコード指定もできる
#[test]
fn reset_with_raw_code_is_supported() {
    let alias = 803;
    let (_client, mut server, rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(99);
    open_outgoing_subgroup(&mut server, rid, stream_id, alias, 3, 0);
    while server.poll_event().is_some() {}

    server
        .reset_outgoing_data_stream_with_code(stream_id, 0xABCD)
        .expect("生コード指定の reset に成功すること");

    let mut codes = Vec::new();
    while let Some(e) = server.poll_event() {
        if let SessionEvent::ResetDataStream { error_code, .. } = e {
            codes.push(error_code);
        }
    }
    assert_eq!(codes, vec![0xABCD]);
}

/// ローカル専用コードは wire に流さず STREAM_INTERNAL_ERROR に置換される
///
/// SESSION_LOCAL_FILTER_MISMATCH / SESSION_LOCAL_DATAGRAM_TIMEOUT を error_code に渡しても
/// RESET_STREAM には STREAM_INTERNAL_ERROR を載せる。reliable_size の有無もそのままイベントへ
/// 反映されることを固定する。
#[test]
fn reset_at_with_code_replaces_local_error_code() {
    use shiguredo_moqt::error::{
        SESSION_LOCAL_DATAGRAM_TIMEOUT, SESSION_LOCAL_FILTER_MISMATCH, STREAM_INTERNAL_ERROR,
    };

    for (index, (local_code, reliable_size)) in [
        (SESSION_LOCAL_FILTER_MISMATCH, Some(42)),
        (SESSION_LOCAL_DATAGRAM_TIMEOUT, None),
    ]
    .into_iter()
    .enumerate()
    {
        let alias = 805 + index as u64;
        let (_client, mut server, rid) = establish_subscribe_track(alias);
        let stream_id = DataStreamId(100 + index as u64);
        open_outgoing_subgroup(&mut server, rid, stream_id, alias, 3, 0);
        while server.poll_event().is_some() {}

        server
            .reset_outgoing_data_stream_at_with_code(stream_id, local_code, reliable_size)
            .expect("ローカル専用コードでも reset できること");
        let events = drain_events(&mut server);
        let reset = events.iter().find_map(|event| match event {
            SessionEvent::ResetDataStream {
                stream_id: id,
                error_code,
                reliable_size: size,
                ..
            } if *id == stream_id => Some((*error_code, *size)),
            _ => None,
        });
        assert_eq!(
            reset,
            Some((STREAM_INTERNAL_ERROR, reliable_size)),
            "ローカル専用コードは STREAM_INTERNAL_ERROR に置換され reliable_size は維持されること"
        );
    }
}

/// 未知の stream id を reset しようとするとエラーになる
#[test]
fn reset_unknown_stream_is_rejected() {
    let (_client, mut server, _rid) = establish_subscribe_track(804);
    let err = server
        .reset_outgoing_data_stream(DataStreamId(9999), DataStreamResetReason::Cancelled)
        .expect_err("未知の stream id は拒否される");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

// ─── 条件 1: 同一 Subgroup ID の Publisher Priority 不一致 ─────────────────

/// 同一 Subgroup キーの 2 本目の stream で Publisher Priority を変えると Malformed Track
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 1:
/// "An Object with a particular Subgroup ID is received, but its Publisher Priority is
/// different from that of the previous Object with the same Subgroup ID."
#[test]
fn condition1_priority_mismatch_terminates_subscription() {
    let alias = 810u64;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    // 1 本目: priority = 10
    let stream1 = DataStreamId(30);
    let header1 = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(5),
        publisher_priority: Some(10),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream1, 0x14)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream1, &header1)
        .expect("1 本目の header は受理される");
    client
        .recv_subgroup_object(
            stream1,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("object の受信に成功すること");
    // STOP_SENDING で停止 → StoppedByPeer になり再オープン可能 (peer publisher 側は
    // PAUSED 1→0 まで再オープンを抑止すべきだが、受信側 tracker は SHOULD NOT 違反を
    // セッションエラーにせず StoppedByPeer からの再オープンを受理する)
    client
        .send_data_stream_stop_sending(stream1)
        .expect("STOP_SENDING に成功すること");

    // 2 本目: 同一 Subgroup キーだが priority = 99 (不一致)
    let stream2 = DataStreamId(31);
    let header2 = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(5),
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream2, 0x14)
        .expect("stream type の通知に成功すること");
    let err = client
        .recv_subgroup_header(stream2, &header2)
        .expect_err("条件 1: priority 不一致は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );
    // draft §12.1 MUST: subscription に対応する bidi request stream を cancel する
    let (cancels, reset_data_streams, malformed_terminations) =
        drain_malformed_events(&mut client, rid, Some(stream2));
    assert_eq!(
        cancels,
        vec!["stop_sending", "reset"],
        "受信方向 → 送信方向の順で STREAM_MALFORMED_TRACK の cancel を発行すること"
    );
    assert_eq!(
        reset_data_streams, 1,
        "malformed を運んだ stream を reset すること"
    );
    assert_eq!(
        malformed_terminations, 1,
        "RequestTerminated(MalformedTrack) を 1 件発行すること"
    );
}

// ─── 条件 6/7: 重複 Object のフィールド不一致 ─────────────────

/// 同一 (Group ID, Object ID) を subgroup stream と datagram の両方で受信すると
/// Delivery Mode 不一致で Malformed Track (条件 7)
///
/// draft-ietf-moq-transport-23 §7.1 (Caching Relays):
/// "An endpoint that receives a duplicate Object with a different Delivery Mode,
/// Subgroup ID, Priority or Payload MUST treat the track as Malformed."
#[test]
fn condition7_delivery_mode_mismatch_terminates_subscription() {
    let alias = 820u64;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    // subgroup stream で (group=0, object=0) を受信
    let stream_id = DataStreamId(40);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("header の受信に成功すること");
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("object の受信に成功すること");

    // datagram で同一 (group=0, object=0) を受信 → Delivery Mode 不一致
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 0,
            object_id: 0,
            publisher_priority: Some(128),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect_err("条件 7: Delivery Mode 不一致は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );
}

/// 同一 Track / 同一 Group 内で別々の Object を subgroup と datagram に分けても Malformed にならない
///
/// draft-ietf-moq-transport-23 §2.1.1 (Object Fields):
/// "The Original Publisher establishes an Object's Delivery Mode by how it first transmits
/// the Object."
/// draft-ietf-moq-transport-23 §2.1 (Objects):
/// "An Original Publisher MAY use both Subgroups and Datagrams within a Group or Track."
#[test]
fn different_objects_mixed_subgroup_and_datagram_is_not_malformed() {
    let alias = 821u64;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    // subgroup stream で (group=0, object=0) を受信
    let stream_id = DataStreamId(41);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("header の受信に成功すること");
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("object 0 の受信に成功すること");

    // datagram で (group=0, object=1) を受信 → 別 Object なので Malformed にならない
    let outcome = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 0,
            object_id: 1,
            publisher_priority: Some(128),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("別 Object の datagram は受理されること");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "subscription は Established のまま"
    );
}

/// 同一 (Group ID, Object ID) を同一経路 (datagram) で 2 回受信し Priority が異なると
/// Malformed Track (条件 6)
#[test]
fn condition6_priority_mismatch_on_duplicate_datagram_terminates_subscription() {
    let alias = 822u64;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    // 1 回目: priority = 100
    let outcome = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 1,
            object_id: 5,
            publisher_priority: Some(100),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("1 回目の datagram は受理されること");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);

    // 2 回目: 同一 (group=1, object=5) だが priority = 200 (不一致)
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 1,
            object_id: 5,
            publisher_priority: Some(200),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect_err("条件 6: Priority 不一致は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );
    // draft §12.1 MUST: datagram 経路 (stream_id なし) でも bidi request stream を cancel する
    let (cancels, reset_data_streams, malformed_terminations) =
        drain_malformed_events(&mut client, rid, None);
    assert_eq!(
        cancels,
        vec!["stop_sending", "reset"],
        "受信方向 → 送信方向の順で STREAM_MALFORMED_TRACK の cancel を発行すること"
    );
    assert_eq!(
        reset_data_streams, 0,
        "datagram 経路では ResetDataStream を発行しないこと"
    );
    assert_eq!(
        malformed_terminations, 1,
        "RequestTerminated(MalformedTrack) を 1 件発行すること"
    );
}

/// 同一 (Group ID, Object ID) を同一 priority で 2 回受信しても Malformed にならない (正当な重複)
#[test]
fn duplicate_object_with_same_fields_is_not_malformed() {
    let alias = 823u64;
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    // 同一フィールドで 2 回受信 → 正当な重複 (relay の再送等)
    for _ in 0..2 {
        let outcome = client
            .recv_object_datagram(&ObjectDatagram {
                track_alias: alias,
                group_id: 2,
                object_id: 3,
                publisher_priority: Some(50),
                properties_data: None,
                end_of_group: false,
                status: None,
            })
            .expect("同一フィールドの重複は受理されること");
        assert_eq!(outcome, TrackDataAcceptance::Accepted);
    }
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "subscription は Established のまま"
    );
}

/// フレーミングは正しいが KVP が不正な Object Properties のバイト列を作る
///
/// 必須トラックプロパティ (0x4000-0x7FFF) を Object Property として載せる
/// (draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track Properties): "An Object received with a
/// Mandatory Track Property as an Object Property is malformed")。この範囲を Object scope に
/// 載せた直列化は `ObjectProperties::encode` がローカル入力の検証として拒否するため、wire
/// 表現を手組みする。Properties Length は実データと一致させ、入口のフレーミング検証は通過
/// させたうえで、Object Properties のデコードで初めて失敗させる。
fn malformed_object_properties_blob() -> Vec<u8> {
    let mut kvps = Vec::new();
    shiguredo_moqt::varint::encode(0x4000, &mut kvps); // delta = 0x4000 (偶数型)
    shiguredo_moqt::varint::encode(1, &mut kvps); // varint 値
    let mut block = Vec::new();
    shiguredo_moqt::varint::encode(kvps.len() as u64, &mut block);
    block.extend_from_slice(&kvps);
    block
}

/// CODEC_STRING (0x11) が不正な UTF-8 の Object Properties を subgroup Object で受信すると
/// SESSION_MALFORMED_KEY_VALUE でセッションを閉じること
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 受信側が Type を理解する
/// 場合、Value が定義された serialization と一致しなければ MALFORMED_KEY_VALUE (0x6) で
/// セッションを閉じる (MUST)。CODEC_STRING の値は UTF-8 文字列
/// (draft-ietf-moq-loc-05 §2.3.1.3 (Codec String)) であるため、不正な UTF-8 は 0x6 に写る。
#[test]
fn subgroup_object_with_invalid_codec_string_properties_requires_malformed_key_value() {
    use shiguredo_moqt::error::SESSION_MALFORMED_KEY_VALUE;
    use shiguredo_moqt::loc::PROP_CODEC_STRING;

    let alias = 843u64;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(74);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(10),
        has_properties: true,
        end_of_group: false,
        first_object: true,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut kvps = Vec::new();
    shiguredo_moqt::varint::encode(PROP_CODEC_STRING, &mut kvps);
    shiguredo_moqt::varint::encode(1, &mut kvps);
    kvps.push(0xFF); // 不正な UTF-8
    let mut block = Vec::new();
    shiguredo_moqt::varint::encode(kvps.len() as u64, &mut block);
    block.extend_from_slice(&kvps);

    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 4,
                status: None,
                properties_bytes: Some(block),
            },
        )
        .expect_err("不正な UTF-8 の CODEC_STRING は MALFORMED_KEY_VALUE");
    assert_eq!(
        err.code, SESSION_MALFORMED_KEY_VALUE,
        "KVP の直列化不整合は MALFORMED_KEY_VALUE (0x6) に写ること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "data plane のエラーは戻り値で通知し、セッション終了は呼び出し側が行うこと"
    );
}

/// フレーミングは正しいが KVP が不正な Object Properties を subgroup Object で受信すると
/// Malformed Track として subscription が終端される
///
/// `ObjectProperties::decode_exact` は KVP 層の失敗要因を原因を保ったまま返すため、
/// Object scope の必須 Track Property は draft-ietf-moq-transport-23 §12.1
/// (Malformed Tracks) の `MalformedTrack` として購読の終端になる。
#[test]
fn subgroup_object_with_malformed_properties_kvp_terminates_subscription() {
    let alias = 842u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(73);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(10),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 4,
                status: None,
                properties_bytes: Some(malformed_object_properties_blob()),
            },
        )
        .expect_err("不正な Object Properties は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        err.reason, "mandatory property in object scope",
        "Object scope の必須 Track Property として Malformed Track にすること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );

    // draft §12.1 MUST: bidi request stream と malformed を運んだ data stream を cancel する
    let (cancels, reset_data_streams, malformed_terminations) =
        drain_malformed_events(&mut client, rid, Some(stream_id));
    assert_eq!(
        cancels,
        vec!["stop_sending", "reset"],
        "受信方向 → 送信方向の順で STREAM_MALFORMED_TRACK の cancel を発行すること"
    );
    assert_eq!(
        reset_data_streams, 1,
        "malformed を運んだ stream を reset すること"
    );
    assert_eq!(
        malformed_terminations, 1,
        "RequestTerminated(MalformedTrack) を 1 件発行すること"
    );
}

/// Object Properties の宣言長より後ろに余分なバイトがあると Malformed Track として
/// subscription が終端される
///
/// draft-ietf-moq-transport-23 §11.1.2 (Object Properties): "Object Properties are serialized as
/// a length in bytes followed by Key-Value-Pairs (see Figure 4)." のとおり、Properties Length は
/// 実データ長と一致しなければならない。subgroup 受信 API は datagram 経路のような入口検証を
/// 持たないため、この拒否は `ObjectProperties::decode_exact` が担う。
#[test]
fn subgroup_object_with_trailing_bytes_in_properties_terminates_subscription() {
    let alias = 849u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(75);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(10),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // 正当な Properties の後ろに余分な 1 バイトを足す
    let mut properties_bytes = encode_properties([ObjectProperty {
        prop_type: PROP_OBJECT_DELIVERY_TIMEOUT,
        value: ObjectPropertyValue::VarInt(100),
    }]);
    properties_bytes.push(0x00);

    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 4,
                status: None,
                properties_bytes: Some(properties_bytes),
            },
        )
        .expect_err("宣言長より後ろに余分なバイトがある Object Properties は Malformed Track");
    assert_eq!(err.code, SESSION_MALFORMED_OBJECT);
    assert_eq!(
        err.reason, "object properties length does not match its contents",
        "MALFORMED_OBJECT として扱うこと"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );
    // draft §12.1 MUST: bidi request stream と malformed を運んだ data stream を cancel する
    let (cancels, reset_data_streams, malformed_terminations) =
        drain_malformed_events(&mut client, rid, Some(stream_id));
    assert_eq!(
        cancels,
        vec!["stop_sending", "reset"],
        "受信方向 → 送信方向の順で STREAM_MALFORMED_TRACK の cancel を発行すること"
    );
    assert_eq!(
        reset_data_streams, 1,
        "malformed を運んだ stream を reset すること"
    );
    assert_eq!(
        malformed_terminations, 1,
        "RequestTerminated(MalformedTrack) を 1 件発行すること"
    );
}

/// フレーミングは正しいが KVP が不正な Object Properties を datagram で受信すると
/// Malformed Track として subscription が終端される
#[test]
fn datagram_with_malformed_properties_kvp_terminates_subscription() {
    let alias = 843u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 0,
            object_id: 0,
            publisher_priority: Some(50),
            properties_data: Some(malformed_object_properties_blob()),
            end_of_group: false,
            status: None,
        })
        .expect_err("不正な Object Properties は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        err.reason, "mandatory property in object scope",
        "Object scope の必須 Track Property として Malformed Track にすること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );

    // draft §12.1 MUST: datagram 経路 (stream_id なし) でも bidi request stream を cancel する
    let (cancels, reset_data_streams, malformed_terminations) =
        drain_malformed_events(&mut client, rid, None);
    assert_eq!(
        cancels,
        vec!["stop_sending", "reset"],
        "受信方向 → 送信方向の順で STREAM_MALFORMED_TRACK の cancel を発行すること"
    );
    assert_eq!(
        reset_data_streams, 0,
        "datagram 経路では ResetDataStream を発行しないこと"
    );
    assert_eq!(
        malformed_terminations, 1,
        "RequestTerminated(MalformedTrack) を 1 件発行すること"
    );
}

// ─── datagram の OBJECT_DELIVERY_TIMEOUT 判定 (draft §5.2) ────────────────────

/// Track Property に OBJECT_DELIVERY_TIMEOUT=500 を持つ publisher subscription を確立する
///
/// SUBSCRIBE_OK の Track Properties に OBJECT_DELIVERY_TIMEOUT=500 を載せることで、
/// publisher (server) 側の effective_object_ms を 500 に設定する。
fn establish_with_track_delivery_timeout(alias: u64) -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(
            rid,
            alias,
            MessageParameters::new(),
            track_properties_with_delivery_timeout(500),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    (client, server, rid)
}

/// tick 前に送信した datagram が最初の tick 後の再送で誤 drop されない
///
/// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): "the MOQT
/// implementation MUST retain the time at which the last header byte of every object
/// has been either received from the upstream subscription, or provided by the original
/// publisher application."
/// sans-I/O の Session は tick まで時刻を知らないため、object header 提供完了時刻は最初の tick で
/// 確定する (提供時刻の近似)。tick 未到達のエントリを 0 として記録すると、最初の tick が
/// timeout 以上 (例: 500ms に対し 60,000ms) の場合に経過時間を過大評価して誤 drop する。
/// この近似は経過時間を過小評価する方向 (誤 drop は起きない代わりに、真の timeout 超過
/// datagram の drop 判定が最大 1 tick 遅れる)。
#[test]
fn datagram_sent_before_first_tick_is_not_dropped_after_tick() {
    let (_client, mut server, rid) = establish_with_track_delivery_timeout(800);
    // tick を一切呼ばずに datagram を送信する (object header 提供完了時刻は未確定)
    server
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    // 最初の tick が timeout (500ms) を大きく超える 60,000ms で到達する
    server.tick(60_000);
    // 再送は経過時間 0 と判定され、誤 drop されない
    server
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect("tick 前送信の datagram が最初の tick 後に誤 drop されないこと");
    assert_eq!(server.state(), SessionState::Established);
    // object header 提供完了時刻は最初の tick で確定したまま継続して経過時間が評価される
    // (成功送信でも object header 提供完了時刻はリセットされない)
    server.tick(60_500);
    let err = server
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect_err("確定後の経過 500ms >= 500ms で drop されること");
    assert!(matches!(err, SendRequestError::LocalDatagramTimeout));
}

/// tick 後に送信した datagram は timeout 超過で drop され、drop 後の再送も再度 drop される
///
/// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): "For datagrams,
/// the implementation MUST drop the datagrams if the time elapsed
/// exceeds OBJECT_DELIVERY_TIMEOUT." 起点は object header の最終バイト。
/// drop 時はエントリを削除しないため、同じオブジェクトの
/// 再送は subscription の forget まで再び drop され続ける。drop 時は送信されないため、
/// publisher 側の最大位置も更新されない。
#[test]
fn datagram_sent_after_tick_is_dropped_after_timeout() {
    let (_client, mut server, rid) = establish_with_track_delivery_timeout(801);
    server.tick(100);
    server
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    // 経過 500ms >= 500ms (境界): 再送は drop される
    server.tick(600);
    let err = server
        .send_object_datagram(rid, 0, 0, None, None, false)
        .unwrap_err();
    assert!(matches!(err, SendRequestError::LocalDatagramTimeout));
    // drop 後もエントリが残るため、再送は再度 drop される
    let err = server
        .send_object_datagram(rid, 0, 0, None, None, false)
        .unwrap_err();
    assert!(matches!(err, SendRequestError::LocalDatagramTimeout));
    // drop 時は送信されないため、最大位置は初回送信時のまま更新されない
    let sub = server
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        sub.largest_received_location,
        Some(Location {
            group_id: 0,
            object_id: 0,
        }),
        "drop 時は最大位置が更新されないこと"
    );
    assert_eq!(server.state(), SessionState::Established);
}

// ─── Subgroup 単位 priority と重複 Object 検証 (draft-ietf-moq-transport-23 §12.1 条件 1 / §7.1 (Caching Relays)) ─────

/// FirstObjectId の先頭 Object 解決時、Subgroup 単位で記録された priority と同じ priority で
/// subgroup を再オープンしても Malformed にならない
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 1 は Subgroup 単位の
/// Publisher Priority の一致を求める。購読単位の直近値は並行 Subgroup の header で上書きされる。
#[test]
fn first_object_id_subgroup_reopen_with_same_priority_is_not_malformed() {
    let alias = 830u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);

    // stream A: FirstObjectId / priority 10 (先頭 Object はまだ処理しない)
    let stream_a = DataStreamId(40);
    let header_a = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(10),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_a, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_a, &header_a)
        .expect("1 本目の header は受理される");

    // stream B: FirstObjectId / priority 99 → 購読単位の直近値が 99 に上書きされる
    let stream_b = DataStreamId(41);
    let header_b = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_b, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_b, &header_b)
        .expect("2 本目の header は受理される");

    // stream A の先頭 Object (ID 5) → subgroup 5 の priority は stream A の 10 で記録される
    client
        .recv_subgroup_object(
            stream_a,
            &DecodedSubgroupObject {
                object_id: 5,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("先頭 Object の受信に成功すること");
    // STOP_SENDING で停止 → StoppedByPeer になり subgroup 5 を再オープン可能にする
    client
        .send_data_stream_stop_sending(stream_a)
        .expect("STOP_SENDING に成功すること");

    // subgroup 5 を priority 10 で再オープンしても Malformed にならない
    let stream_c = DataStreamId(42);
    let header_c = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(10),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_c, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_c, &header_c)
        .expect("再オープンの header は受理される");
    client
        .recv_subgroup_object(
            stream_c,
            &DecodedSubgroupObject {
                object_id: 5,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("Subgroup 単位の priority が一致するため Malformed にならない");
    assert_eq!(client.state(), SessionState::Established);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established
    );
}

/// FirstObjectId の先頭 Object 解決時、Subgroup 単位で記録された priority と異なる priority で
/// subgroup を再オープンすると §12.1 条件 1 の Malformed として subscription が終端される
#[test]
fn first_object_id_subgroup_reopen_with_different_priority_terminates_subscription() {
    let alias = 831u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);

    // stream A: FirstObjectId / priority 10 (先頭 Object はまだ処理しない)
    let stream_a = DataStreamId(50);
    let header_a = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(10),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_a, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_a, &header_a)
        .expect("1 本目の header は受理される");

    // stream B: FirstObjectId / priority 99 → 購読単位の直近値が 99 に上書きされる
    let stream_b = DataStreamId(51);
    let header_b = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_b, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_b, &header_b)
        .expect("2 本目の header は受理される");

    // stream A の先頭 Object (ID 5) → subgroup 5 の priority は stream A の 10 で記録される
    client
        .recv_subgroup_object(
            stream_a,
            &DecodedSubgroupObject {
                object_id: 5,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("先頭 Object の受信に成功すること");
    // STOP_SENDING で停止 → StoppedByPeer になり subgroup 5 を再オープン可能にする
    client
        .send_data_stream_stop_sending(stream_a)
        .expect("STOP_SENDING に成功すること");

    // subgroup 5 を priority 99 で再オープンすると §12.1 条件 1 の Malformed
    // (購読単位の直近値 99 を記録する旧実装では一致して検出漏れになる)
    let stream_c = DataStreamId(52);
    let header_c = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_c, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_c, &header_c)
        .expect("再オープンの header は受理される");
    let err = client
        .recv_subgroup_object(
            stream_c,
            &DecodedSubgroupObject {
                object_id: 5,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect_err("Subgroup 単位の priority 不一致は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );
    // draft §12.1 MUST: 先頭 Object 解決経路でも bidi request stream を cancel する
    let (cancels, reset_data_streams, malformed_terminations) =
        drain_malformed_events(&mut client, rid, Some(stream_c));
    assert_eq!(
        cancels,
        vec!["stop_sending", "reset"],
        "受信方向 → 送信方向の順で STREAM_MALFORMED_TRACK の cancel を発行すること"
    );
    assert_eq!(
        reset_data_streams, 1,
        "malformed を運んだ stream を reset すること"
    );
    assert_eq!(
        malformed_terminations, 1,
        "RequestTerminated(MalformedTrack) を 1 件発行すること"
    );
}

/// 同一 (group, object) を異なる Subgroup ID で受信すると §7.1 (Caching Relays) の
/// Malformed として subscription が終端される
///
/// `observe_object_fields_with_content` は Delivery Mode → Subgroup ID → Priority の順に比較する。
#[test]
fn duplicate_object_with_different_subgroup_id_terminates_subscription() {
    let alias = 832u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);

    // stream A: FirstObjectId / priority 10 (先頭 Object はまだ処理しない)
    let stream_a = DataStreamId(60);
    let header_a = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(10),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_a, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_a, &header_a)
        .expect("1 本目の header は受理される");

    // stream B: FirstObjectId / priority 99 → 購読単位の直近値が 99 に上書きされる
    let stream_b = DataStreamId(61);
    let header_b = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_b, 0x12)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_b, &header_b)
        .expect("2 本目の header は受理される");

    // stream A の先頭 Object (ID 0) → (group 0, object 0) は priority 10 で記録される
    client
        .recv_subgroup_object(
            stream_a,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("先頭 Object の受信に成功すること");

    // stream C: Explicit(1) / priority 99 で同一 Object (ID 0) を受信 → Subgroup ID 不一致で
    // §7.1 の Malformed
    let stream_c = DataStreamId(62);
    let header_c = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_c, 0x14)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_c, &header_c)
        .expect("3 本目の header は受理される");
    let err = client
        .recv_subgroup_object(
            stream_c,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect_err("重複 Object の Subgroup ID 不一致は Malformed Track");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        err.reason,
        "malformed track: duplicate Object with different Subgroup ID"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "該当 subscription は Terminated になること"
    );
}

/// 重複 Object の priority 検証にも stream の Subgroup 単位 priority が使われる
///
/// 購読単位の直近値 (stream T の 99) を重複 Object 検証に使うと、stream S の同一 Object を
/// 再受信したときに 10 と 99 の不一致で Malformed を誤検出する
/// (draft-ietf-moq-transport-23 §7.1 (Caching Relays))。
#[test]
fn duplicate_object_priority_check_uses_stream_subgroup_priority() {
    let alias = 833u64;
    let (mut client, _server, rid) = establish_subscribe_track(alias);

    // stream S: Explicit(0) / priority 10 で (0, 0) を受理する
    let stream_s = DataStreamId(70);
    let header_s = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(10),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_s, 0x14)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_s, &header_s)
        .expect("header の受信に成功すること");
    client
        .recv_subgroup_object(
            stream_s,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("object の受信に成功すること");

    // stream T: Explicit(1) / priority 99 → 購読単位の直近値が 99 に上書きされる
    let stream_t = DataStreamId(71);
    let header_t = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(1),
        publisher_priority: Some(99),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_t, 0x14)
        .expect("stream type の通知に成功すること");
    client
        .recv_subgroup_header(stream_t, &header_t)
        .expect("header の受信に成功すること");

    // stream S の同一 Object を再受信しても、Subgroup 単位の priority が一致するため受理される
    client
        .recv_subgroup_object(
            stream_s,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("Subgroup 単位の priority が一致するため Malformed にならない");
    assert_eq!(client.state(), SessionState::Established);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established
    );
}

// ─── STOP_SENDING 後の Subgroup 再オープン (draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams)) ─────

/// PAUSED=1 の SUBSCRIBE を確立し `(client, server, rid)` を返す
///
/// draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 1 は paused。
/// paused な購読では publisher が Object を送らない (§3.1.1 (Pausing Subscriptions))。
fn establish_paused_subscription(alias: u64) -> (Session, Session, u64) {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let (mut client, mut server) = establish_pair();
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), params)
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");
    (client, server, rid)
}

/// REQUEST_UPDATE を送受信し、publisher に REQUEST_OK を返させて購読を再開させる
///
/// draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): PAUSED=0 は unpaused。
/// STOP_SENDING 後の再オープンは、購読を再開する REQUEST_UPDATE (PAUSED 1→0) が
/// 受理された場合のみ許可される (draft-ietf-moq-transport-23 §11.3.2)。
fn resume_subscription(client: &mut Session, server: &mut Session, rid: u64) {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(0),
    });
    client
        .send_request_update(rid, params)
        .expect("REQUEST_UPDATE の送信に成功すること");
    let (_, upd_msg) = take_send_on_stream(client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("REQUEST_UPDATE の受信に成功すること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_OK の受信に成功すること");
    assert!(
        !server
            .subscription(rid)
            .expect("subscription が存在する")
            .paused,
        "REQUEST_UPDATE の PAUSED=0 で publisher 側の購読が再開されること"
    );
}

/// STOP_SENDING を受けた Subgroup の再オープンは購読を再開する REQUEST_UPDATE の受理後のみ可能
#[test]
fn stop_sending_requires_resume_before_reopen() {
    let alias = 840u64;
    let (mut client, mut server, rid) = establish_paused_subscription(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(60), rid, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(60), None)
        .expect("STOP_SENDING の通知に成功すること");

    // 購読の再開前の再オープンは拒否され、セッションは閉じない
    let err = server
        .send_subgroup_header(DataStreamId(61), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );

    // PAUSED を含まない REQUEST_UPDATE の受理では解除されない
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("REQUEST_UPDATE の送信に成功すること");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("REQUEST_UPDATE の受信に成功すること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_OK の受信に成功すること");
    let err = server
        .send_subgroup_header(DataStreamId(61), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // 停止エントリは PAUSED 1→0 の REQUEST_OK 適用まで残る。解除は REQUEST_OK を送る
    // `send_ok_for_subscription` が行うため、ここでは受信のみで OK を送らない段階では
    // 再オープンできないことも確認する
    let mut resume_params = MessageParameters::new();
    resume_params.push({
        use shiguredo_moqt::message_parameter::{
            MessageParameter, MessageParameterValue, PARAM_PAUSED,
        };
        MessageParameter {
            param_type: PARAM_PAUSED,
            value: MessageParameterValue::Uint8(0),
        }
    });
    client
        .send_request_update(rid, resume_params)
        .expect("REQUEST_UPDATE の送信に成功すること");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("REQUEST_UPDATE の受信に成功すること");
    let err = server
        .send_subgroup_header(DataStreamId(61), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // 購読を再開する REQUEST_OK を適用すると再オープンできる
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_OK の受信に成功すること");
    server
        .send_subgroup_header(DataStreamId(61), rid, &header)
        .expect("購読の再開後は再オープンできること");
}

/// STOP_SENDING と一緒に受信したエラーコードが参照 API から取得できる
///
/// draft-ietf-webtrans-http3-16 §4.4 (Resetting Data Streams) は予約コードポイント
/// (0x1f * N + 0x21) を remap の対象から除外し (MUST)、WT_APPLICATION_ERROR の範囲外の
/// コードはアプリケーションエラーコードへ写さずに配送する (SHOULD) と定める。そのため
/// コード無しは内側の `None`、停止していない Subgroup は外側の `None` で表す。
/// 停止エントリは購読を再開する REQUEST_UPDATE の受理で破棄される。
#[test]
fn stop_sending_error_code_is_reported_for_stopped_subgroup() {
    let alias = 842u64;
    let (mut client, mut server, rid) = establish_paused_subscription(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 6,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(70), rid, &header)
        .expect("header の送信に成功すること");
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 6, None),
        None,
        "STOP_SENDING を受けていない Subgroup は外側が None であること"
    );
    server
        .recv_data_stream_stop_sending(DataStreamId(70), Some(0x1))
        .expect("STOP_SENDING の通知に成功すること");
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 6, None),
        Some(Some(0x1)),
        "FirstObjectId モードの未解決 subgroup_id でも受信したコードが保持されること"
    );
    assert!(
        server.outgoing_subgroup_reopen_blocked(alias, 6, None),
        "送信前に再オープン禁止を判定できること"
    );

    // コード無しで受信した場合は内側が None になる (解決済み subgroup_id の経路)
    let no_code_header = SubgroupHeader {
        track_alias: alias,
        group_id: 7,
        subgroup_id: SubgroupIdMode::Explicit(5),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(71), rid, &no_code_header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(71), None)
        .expect("STOP_SENDING の通知に成功すること");
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 7, Some(5)),
        Some(None),
        "アプリケーションエラーコード無しは内側の None で表すこと"
    );

    resume_subscription(&mut client, &mut server, rid);
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 6, None),
        None,
        "購読の再開 (PAUSED 1→0) の受理で停止エントリが破棄されること"
    );
    assert!(
        !server.outgoing_subgroup_reopen_blocked(alias, 6, None),
        "購読の再開後は再オープン禁止が解除されること"
    );
}

/// 未知の outgoing stream への STOP_SENDING はセッションを閉じずに拒否される
///
/// I/O 層が STOP_SENDING の観測を終端通知より先に渡す順序は保証されない。終端通知が
/// 先に届いた stream への STOP_SENDING は、Session が終端時に保持した識別情報から
/// 再オープン禁止を記録して `Ok(())` で吸収する
/// (`stop_sending_after_data_stream_closed_records_reopen_prohibition` を参照)。
/// 一度も開いていない stream id は保持情報も無いため、従来どおり拒否される。
/// Session はこの経路で `fail()` を呼ばず、example が該当ストリームの終端として吸収できる
/// ことを固定する。
#[test]
fn recv_data_stream_stop_sending_for_unknown_stream_does_not_close_session() {
    let (_client, mut server, _rid) = establish_subscribe_track(843);
    let err = server
        .recv_data_stream_stop_sending(DataStreamId(999), Some(0x1))
        .expect_err("未知の stream id は拒否されること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server.state(),
        SessionState::Established,
        "セッションは閉じないこと"
    );
}

/// `forget_subscription` は再オープン禁止と終端済み stream の保持情報を同時に破棄する
///
/// 保持情報の寿命を既存の再オープン禁止エントリと揃える契約を、破棄前後で後着の
/// STOP_SENDING の扱いが変わることで固定する。破棄前は自動 reset 済みの stream id を
/// 保持情報から吸収し、破棄後は一度も開いていない stream と同じく拒否する
/// (セッションは閉じない)。
#[test]
fn forget_subscription_discards_terminated_outgoing_subgroup_retention() {
    let alias = 848u64;
    let (_client, mut server, rid) = establish_paused_subscription(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    let stream_id = DataStreamId(102);
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("header の送信に成功すること");

    // subscriber が bidi request stream を RESET_STREAM で cancel する。open な outgoing
    // subgroup stream は Session が自動 reset し
    // (`reset_open_outgoing_subgroup_streams`)、終端済み stream の保持情報が残る。
    server
        .recv_request_stream_closed(
            rid,
            RequestStreamEnd::Reset {
                error_code: Some(0x1),
                reliable_size: None,
            },
        )
        .expect("request stream の終端通知に成功すること");
    assert_eq!(
        server
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Terminated,
        "cancel で subscription が Terminated になること"
    );

    // 自動 reset 後の後着 STOP_SENDING は保持情報から再オープン禁止を記録し Ok で吸収される
    server
        .recv_data_stream_stop_sending(stream_id, Some(0x1))
        .expect("自動 reset 済み stream への STOP_SENDING は Ok で吸収されること");
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 5, Some(3)),
        Some(Some(0x1)),
        "自動 reset 経路でも保持情報から停止エントリを記録すること"
    );

    // subscription の破棄で停止エントリと保持情報をまとめて破棄する
    assert!(
        server.forget_subscription(rid).is_some(),
        "Terminated 後の subscription を破棄できること"
    );
    let err = server
        .recv_data_stream_stop_sending(stream_id, Some(0x1))
        .expect_err("破棄後は保持情報も残らないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server.state(),
        SessionState::Established,
        "未知 stream の拒否でセッションを閉じないこと"
    );
}

/// 停止時の購読が unpaused の場合は再開遷移がないため再オープンできない
#[test]
fn stop_sending_with_unpaused_subscription_blocks_reopen_without_resume() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    let alias = 841u64;
    let (mut client, mut server, rid) = establish_subscribe_track(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(62), rid, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(62), None)
        .expect("STOP_SENDING の通知に成功すること");

    // 既定の unpaused (PAUSED=0) のままで再開遷移がないため再オープン不可
    let err = server
        .send_subgroup_header(DataStreamId(63), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // unpaused から PAUSED=1 (paused) に変える REQUEST_UPDATE を受理しても解除されない
    // (購読の再開 (1→0) ではないため)
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, params)
        .expect("REQUEST_UPDATE の送信に成功すること");
    let (_, upd_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, upd_msg)
        .expect("REQUEST_UPDATE の受信に成功すること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::default())
        .expect("REQUEST_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("REQUEST_OK の受信に成功すること");
    let err = server
        .send_subgroup_header(DataStreamId(63), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(server.state(), SessionState::Established);

    // 停止していない別 Subgroup は影響を受けない (キー精度の確認)
    let other_header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(4),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(63), rid, &other_header)
        .expect("停止していない Subgroup は開けること");

    // 別 Group の同一 Subgroup ID も開ける (キーの group_id 次元の確認)
    let other_group_header = SubgroupHeader {
        track_alias: alias,
        group_id: 6,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(64), rid, &other_group_header)
        .expect("停止していない Group は開けること");
}

/// STOP_SENDING 後に reset で終端しても再オープン禁止は残り、購読の再開で解除される
#[test]
fn stop_sending_then_reset_still_blocks_reopen_until_resume() {
    let alias = 842u64;
    let (mut client, mut server, rid) = establish_paused_subscription(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(64), rid, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(64), None)
        .expect("STOP_SENDING の通知に成功すること");
    // §11.3.2 の SHOULD に従って reset しても STOP_SENDING の再オープン禁止は残る
    server
        .send_data_stream_closed(
            DataStreamId(64),
            RequestStreamEnd::Reset {
                error_code: Some(0),
                reliable_size: None,
            },
        )
        .expect("reset に成功すること");
    let err = server
        .send_subgroup_header(DataStreamId(65), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    resume_subscription(&mut client, &mut server, rid);
    server
        .send_subgroup_header(DataStreamId(65), rid, &header)
        .expect("購読の再開後は再オープンできること");
}

/// 終端通知が STOP_SENDING の観測より先に届いても再オープン禁止が記録される
///
/// I/O 層が STOP_SENDING の観測を終端通知より先に渡す順序は保証されない。アプリが
/// cancel を検知して `send_data_stream_closed(Reset)` を先に呼んだ場合、後着の
/// STOP_SENDING は `data_streams.outgoing` に stream が無い。Session は終端時に保持した
/// `(request_id, track_alias, group_id, subgroup_id)` から再オープン禁止
/// (`stopped_outgoing_subgroups`) を記録し、`Ok(())` で吸収する。
///
/// 購読を再開する REQUEST_UPDATE (PAUSED 1→0) の受理で停止エントリと保持情報が破棄され、
/// 再オープンできること、破棄後に旧 stream id への STOP_SENDING が未知 stream として
/// 拒否されること (保持情報の寿命) も固定する。
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams)。
#[test]
fn stop_sending_after_data_stream_closed_records_reopen_prohibition() {
    let alias = 847u64;
    let (mut client, mut server, rid) = establish_paused_subscription(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    let stream_id = DataStreamId(100);
    server
        .send_subgroup_header(stream_id, rid, &header)
        .expect("header の送信に成功すること");

    // 終端通知 (RESET) が先。アプリが cancel を検知して自分の writer を終端した経路である
    server
        .send_data_stream_closed(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(DataStreamResetReason::Cancelled.error_code()),
                reliable_size: None,
            },
        )
        .expect("終端通知に成功すること");

    // 後着の STOP_SENDING は保持情報から再オープン禁止を記録し、Ok(()) で吸収される
    server
        .recv_data_stream_stop_sending(stream_id, Some(0x1))
        .expect("終端済み stream への STOP_SENDING は Ok で吸収されること");
    assert_eq!(
        server.state(),
        SessionState::Established,
        "終端済み stream への STOP_SENDING でセッションを閉じないこと"
    );
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 5, Some(3)),
        Some(Some(0x1)),
        "保持情報から (track_alias, group_id, subgroup_id) を復元して停止エントリを記録すること"
    );
    assert!(
        server.outgoing_subgroup_reopen_blocked(alias, 5, Some(3)),
        "後着の STOP_SENDING でも再オープン禁止が記録されること"
    );

    // 購読の再開前の再オープンは拒否され、セッションは閉じない
    let err = server
        .send_subgroup_header(DataStreamId(101), rid, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(server.state(), SessionState::Established);

    // PAUSED 1→0 の REQUEST_UPDATE 受理で停止エントリと保持情報が破棄され、再オープンできる
    resume_subscription(&mut client, &mut server, rid);
    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid, alias, 5, Some(3)),
        None,
        "購読の再開で停止エントリが破棄されること"
    );
    assert!(
        !server.outgoing_subgroup_reopen_blocked(alias, 5, Some(3)),
        "購読の再開で再オープン禁止が解除されること"
    );
    server
        .send_subgroup_header(DataStreamId(101), rid, &header)
        .expect("購読の再開後は再オープンできること");

    // 保持情報も停止エントリと同じ契機で破棄されているため、旧 stream id への後着の
    // STOP_SENDING は未知 stream として拒否される (セッションは閉じない)
    let err = server
        .recv_data_stream_stop_sending(stream_id, Some(0x1))
        .expect_err("購読の再開後は旧 stream id の保持情報も残らないこと");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        server.state(),
        SessionState::Established,
        "未知 stream の拒否でセッションを閉じないこと"
    );
}

/// FirstObjectId の subgroup_id 解決経路でも購読の再開まで再オープンできない
#[test]
fn first_object_id_stop_sending_blocks_resolution_until_resume() {
    let alias = 843u64;
    let (mut client, mut server, rid) = establish_paused_subscription(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(66), rid, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(66), None)
        .expect("STOP_SENDING の通知に成功すること");

    // 先頭 Object による subgroup_id 解決経路が拒否され、セッションは閉じない
    let err = server
        .send_subgroup_object(DataStreamId(66), 0, None)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    assert_eq!(server.state(), SessionState::Established);

    resume_subscription(&mut client, &mut server, rid);
    server
        .send_subgroup_object(DataStreamId(66), 0, None)
        .expect("購読の再開後は subgroup_id を解決できること");
}

/// alias を共有する別 subscription の再開では再オープン禁止が解除されない
#[test]
fn shared_alias_resume_does_not_unlock_other_subscription() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };
    const ALIAS: u64 = 844;
    let (mut client, mut server) = establish_pair();
    let mut sub_params = MessageParameters::new();
    sub_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let rid1 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), sub_params.clone())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg1) = take_send_request(&mut client);
    server
        .recv_request(sub_msg1)
        .expect("SUBSCRIBE の受信に成功すること");
    let rid2 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), sub_params)
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg2) = take_send_request(&mut client);
    server
        .recv_request(sub_msg2)
        .expect("SUBSCRIBE の受信に成功すること");
    // 同一 Track の 2 subscription に同じ alias を割り当てる
    for sub_rid in [rid1, rid2] {
        server
            .send_subscribe_ok(
                sub_rid,
                ALIAS,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .expect("SUBSCRIBE_OK の送信に成功すること");
        let (_, ok_msg) = take_send_on_stream(&mut server);
        client
            .recv_stream_message(sub_rid, ok_msg)
            .expect("SUBSCRIBE_OK の受信に成功すること");
    }

    // rid1 の Subgroup を開いて STOP_SENDING を受ける
    let header = SubgroupHeader {
        track_alias: ALIAS,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(80), rid1, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(80), None)
        .expect("STOP_SENDING の通知に成功すること");

    // rid2 の購読再開を受理しても rid1 の禁止は解除されない
    resume_subscription(&mut client, &mut server, rid2);
    let err = server
        .send_subgroup_header(DataStreamId(81), rid1, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // alias を共有する rid2 経由でも同一 Subgroup は再オープンできない
    let err = server
        .send_subgroup_header(DataStreamId(82), rid2, &header)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // rid1 の購読再開で解除される
    resume_subscription(&mut client, &mut server, rid1);
    server
        .send_subgroup_header(DataStreamId(81), rid1, &header)
        .expect("rid1 の購読再開後は再オープンできること");
}

/// 解決済み Subgroup の STOP_SENDING は別の未解決 FirstObjectId stream の同一 ID 解決も拒否する
#[test]
fn first_object_id_resolved_stopped_subgroup_blocks_other_stream_resolution() {
    let alias = 846u64;
    let (_client, mut server, rid) = establish_subscribe_track(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    // stream A で Object ID 3 を送り、subgroup 3 を解決する
    server
        .send_subgroup_header(DataStreamId(67), rid, &header)
        .expect("header の送信に成功すること");
    server
        .send_subgroup_object(DataStreamId(67), 3, None)
        .expect("subgroup_id の解決に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(67), None)
        .expect("STOP_SENDING の通知に成功すること");

    // stream B (未解決 FirstObjectId) で同じ Object ID 3 を送ると subgroup 3 の停止に当たる
    server
        .send_subgroup_header(DataStreamId(68), rid, &header)
        .expect("header の送信に成功すること");
    let err = server
        .send_subgroup_object(DataStreamId(68), 3, None)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_PROTOCOL_VIOLATION)
    );
    assert_eq!(server.state(), SessionState::Established);

    // 停止していない Object ID 4 は解決できる
    server
        .send_subgroup_object(DataStreamId(68), 4, None)
        .expect("停止していない Subgroup は解決できること");
}

/// 停止の再オープン禁止は track_alias 単位であり、別 alias の同一 Subgroup には影響しない
#[test]
fn stop_sending_does_not_block_same_subgroup_on_different_alias() {
    let (mut client, mut server) = establish_pair();
    let rid1 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg1) = take_send_request(&mut client);
    server
        .recv_request(sub_msg1)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid1, 910, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg1) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid1, ok_msg1)
        .expect("SUBSCRIBE_OK の受信に成功すること");
    let rid2 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg2) = take_send_request(&mut client);
    server
        .recv_request(sub_msg2)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid2, 911, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg2) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid2, ok_msg2)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    // alias 910 の (group 5, subgroup 3) を開いて STOP_SENDING を受ける
    let header1 = SubgroupHeader {
        track_alias: 910,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(100), rid1, &header1)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(100), None)
        .expect("STOP_SENDING の通知に成功すること");
    let err = server
        .send_subgroup_header(DataStreamId(101), rid1, &header1)
        .unwrap_err();
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);

    // 別 alias 911 の同一 (group 5, subgroup 3) は停止の影響を受けない
    let header2 = SubgroupHeader {
        track_alias: 911,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(102), rid2, &header2)
        .expect("別 alias の同一 Subgroup は開けること");
}

/// forget_subscription で停止エントリが破棄され、alias 再利用後の同一 Subgroup を開ける
#[test]
fn forget_subscription_discards_stopped_subgroups() {
    let alias = 920u64;
    let (mut client, mut server, rid) = establish_subscribe_track(alias);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 5,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(110), rid, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(110), None)
        .expect("STOP_SENDING の通知に成功すること");

    // subscriber (client) が cancel し、publisher (server) が stream 終端で Terminated → forget する
    client
        .stop_sending(rid)
        .expect("stop_sending に成功すること");
    server
        .recv_request_stream_closed(
            rid,
            RequestStreamEnd::Reset {
                error_code: Some(0),
                reliable_size: None,
            },
        )
        .expect("request stream 終端の通知に成功すること");
    server
        .forget_subscription(rid)
        .expect("cleanup_ready な subscription を破棄できること");

    // 新規 SUBSCRIBE に同じ alias を割り当て、同一 Subgroup を開ける
    let rid2 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE の送信に成功すること");
    let (_, sub_msg2) = take_send_request(&mut client);
    server
        .recv_request(sub_msg2)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(
            rid2,
            alias,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg2) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid2, ok_msg2)
        .expect("SUBSCRIBE_OK の受信に成功すること");
    server
        .send_subgroup_header(DataStreamId(111), rid2, &header)
        .expect("forget 済みの停止エントリに妨げられないこと");
}

/// FIN で閉じた subgroup stream に後から届く RESET_STREAM を無視する
///
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): "A sender might send all
/// objects in a Subgroup and the FIN on a QUIC stream, and then reset the stream. In this
/// case, the receiving application would receive the FIN if and only if all objects were
/// received. If the application receives all data on the stream and the FIN, it can ignore
/// any subsequent reset."
///
/// QUIC では FIN 送信後も RESET_STREAM を送れるため、FIN の終端通知の後に同じ stream id の
/// RESET が届いてもセッションを閉じない。
#[test]
fn reset_after_fin_on_subgroup_stream_is_ignored() {
    let (mut client, _server, _rid) = establish_subscribe_track(700);
    let stream_id = DataStreamId(10);

    // publisher が subgroup stream を開いて 1 object 送り、FIN で閉じる
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: true,
    };
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("FIN の終端通知は受理される");

    // FIN の後に同じ stream の RESET_STREAM が届いても無視する
    client
        .recv_data_stream_closed(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(shiguredo_moqt::error::STREAM_CANCELLED),
                reliable_size: None,
            },
        )
        .expect("FIN 後の reset は無視される");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "FIN 後の reset でセッションを閉じない"
    );
}

/// reset だけを受けた stream への再終端通知は従来どおりプロトコル違反にする
///
/// FIN を受けていない stream の終端を再度通知するのは、対応する stream が存在しない
/// 終端通知であり、未知 stream id の終端として扱う (誤りの検出を弱めない)。
#[test]
fn second_close_after_reset_is_still_protocol_violation() {
    let (mut client, _server, _rid) = establish_subscribe_track(700);
    let stream_id = DataStreamId(11);

    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: true,
    };
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    let outcome = client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(outcome, TrackDataAcceptance::Accepted);
    client
        .recv_data_stream_closed(
            stream_id,
            RequestStreamEnd::Reset {
                error_code: Some(shiguredo_moqt::error::STREAM_CANCELLED),
                reliable_size: None,
            },
        )
        .expect("reset の終端通知は受理される");

    let err = client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect_err("reset 済み stream への再終端通知は拒否される");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
}

/// 既知でない status (0x5) は wire 生成前に拒否され、最大位置も更新されない
///
/// draft-ietf-moq-transport-23 §11.1.1 (Object Status):
/// "If an endpoint receives any other value, it SHOULD close the session with
/// INVALID_OBJECT_STATUS (Section 12.2)."
#[test]
fn send_object_datagram_rejected_for_unknown_status() {
    let (_, mut server, rid) = establish_subscribe_track(512);
    let err = server
        .send_object_datagram(rid, 3, 1, None, Some(0x5), false)
        .unwrap_err();
    assert_eq!(
        err.as_session_error().map(|e| e.code),
        Some(SESSION_INVALID_OBJECT_STATUS)
    );
    // 拒否時は状態を汚染しない (未送信の Object を観測済みにしない)
    let sub = server.subscription(rid).expect("subscription が存在する");
    assert_eq!(sub.largest_received_location, None);
}

/// 既知 status (0x0 / 0x3 / 0x4) と None は従来どおり送信でき、最大位置が更新される
#[test]
fn send_object_datagram_accepts_known_status_values() {
    for status in [None, Some(0x0), Some(0x3), Some(0x4)] {
        let (_, mut server, rid) = establish_subscribe_track(513);
        server
            .send_object_datagram(rid, 3, 1, None, status, false)
            .expect("既知 status は送信できる");
        let sub = server.subscription(rid).expect("subscription が存在する");
        assert_eq!(
            sub.largest_received_location,
            Some(Location {
                group_id: 3,
                object_id: 1
            }),
            "status={status:?} でも最大位置は更新される"
        );
    }
}

// ============================================================================
// recv_object_datagram の入口検証 (draft-ietf-moq-transport-23 §11.1.1 / §11.1.2 / §11.2.1)
// ============================================================================
//
// wire 経路 (`recv_datagram` → `ObjectDatagram::decode`) が行う検証を、decode 済みまたは
// 手組みの `ObjectDatagram` を受け取る `recv_object_datagram` の入口でも行い、
// 違反時は wire 経路と同じ SESSION_PROTOCOL_VIOLATION でセッションを閉じる。

/// 検証用の properties blob (Properties Length + LOC TIMESTAMP) を作る
fn valid_datagram_properties_blob() -> Vec<u8> {
    let mut props = LocProperties::new();
    props.push(LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(42),
    });
    props.encode().expect("正当な LOC properties である")
}

/// 未知 status (0x5) の hand-built datagram は拒否され、購読状態も更新されない
#[test]
fn recv_object_datagram_rejects_unknown_status() {
    let (mut client, _, rid) = establish_subscribe_track(520);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 520,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: Some(0x5),
        })
        .expect_err("未知 status は拒否される");
    assert_eq!(err.code, SESSION_INVALID_OBJECT_STATUS);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .largest_received_location,
        None,
        "拒否時に subscription 状態を汚染しない"
    );
}

/// STATUS と END_OF_GROUP の同時指定は拒否される
#[test]
fn recv_object_datagram_rejects_status_with_end_of_group() {
    let (mut client, _, _) = establish_subscribe_track(521);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 521,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: true,
            // End of Group (0x3、Group の終端)
            status: Some(0x3),
        })
        .expect_err("STATUS と END_OF_GROUP の同時指定は拒否される");
    assert_eq!(err.code, SESSION_INVALID_STREAM_HEADER);
}

/// 非 Normal status への Properties 付与は拒否される
#[test]
fn recv_object_datagram_rejects_properties_on_non_normal_status() {
    let (mut client, _, _) = establish_subscribe_track(522);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 522,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            properties_data: Some(valid_datagram_properties_blob()),
            end_of_group: false,
            // End of Track (0x4、Track の終端)
            status: Some(0x4),
        })
        .expect_err("非 Normal status の Properties は拒否される");
    assert_eq!(err.code, SESSION_INVALID_OBJECT_STATUS);
}

/// Properties blob の宣言長と実データ長の不一致は拒否される
#[test]
fn recv_object_datagram_rejects_malformed_properties_blob() {
    let (mut client, _, _) = establish_subscribe_track(523);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 523,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            // 宣言長 2 に対してデータが 1 バイトしかない
            properties_data: Some(vec![0x02, 0x01]),
            end_of_group: false,
            status: None,
        })
        .expect_err("Properties blob の長さ不一致は拒否される");
    assert_eq!(err.code, SESSION_MALFORMED_OBJECT);
}

/// Properties Length = 0 の blob は拒否される
#[test]
fn recv_object_datagram_rejects_zero_length_properties_blob() {
    let (mut client, _, _) = establish_subscribe_track(524);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 524,
            group_id: 3,
            object_id: 1,
            publisher_priority: Some(7),
            properties_data: Some(vec![0x00]),
            end_of_group: false,
            status: None,
        })
        .expect_err("Properties Length = 0 は拒否される");
    assert_eq!(err.code, SESSION_MALFORMED_OBJECT);
}

/// 登録済みの stream へ同じ subgroup header を再登録すると拒否され、セッションは閉じない
///
/// カタログの Subgroup stream を二重に登録しないという example 側の前提は、この拒否が
/// エラーを返すだけでセッションを壊さないことを根拠にしている。
#[test]
fn re_subgroup_header_for_registered_stream_is_rejected() {
    let (mut client, mut server) = establish_pair();
    let stream_id = DataStreamId(10);
    let header = SubgroupHeader {
        track_alias: 700,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(3),
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };

    // track alias を確立してから header を登録する
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam1".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(rid, 700, MessageParameters::new(), TrackProperties::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_data_stream_type(stream_id, 0x14)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("テストフィクスチャの前提条件を満たす"),
        TrackDataAcceptance::Accepted
    );

    // 同じ stream へ再登録する
    let err = client
        .recv_subgroup_header(stream_id, &header)
        .expect_err("登録済みの stream への再登録は拒否されること");
    assert_eq!(
        err.code, SESSION_UNEXPECTED_MESSAGE,
        "再登録は SESSION_UNEXPECTED_MESSAGE で拒否されること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "再登録の拒否でセッションが閉じないこと"
    );
}

/// IMMUTABLE_PROPERTIES の内側の Audio Level 値域違反を subgroup Object で受信すると
/// SESSION_MALFORMED_KEY_VALUE でセッションを閉じること
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、受信側が Type を理解する
/// 場合、Value が定義された serialization と一致しなければ MALFORMED_KEY_VALUE (0x6) で
/// セッションを閉じることを MUST とする。Audio Level は 0-255 の varint である
/// (draft-ietf-moq-loc-05 §2.3.3.2 (Audio Level))。
#[test]
fn subgroup_object_with_invalid_inner_audio_level_requires_malformed_key_value() {
    use shiguredo_moqt::error::SESSION_MALFORMED_KEY_VALUE;
    use shiguredo_moqt::loc::PROP_AUDIO_LEVEL;
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    let alias = 844u64;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(75);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(10),
        has_properties: true,
        end_of_group: false,
        first_object: true,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    // IMMUTABLE_PROPERTIES の内側に Audio Level 256 を置く
    let mut inner = Vec::new();
    shiguredo_moqt::varint::encode(PROP_AUDIO_LEVEL, &mut inner);
    shiguredo_moqt::varint::encode(256, &mut inner);
    let mut kvps = Vec::new();
    shiguredo_moqt::varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvps);
    shiguredo_moqt::varint::encode(inner.len() as u64, &mut kvps);
    kvps.extend_from_slice(&inner);
    let mut block = Vec::new();
    shiguredo_moqt::varint::encode(kvps.len() as u64, &mut block);
    block.extend_from_slice(&kvps);

    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 4,
                status: None,
                properties_bytes: Some(block),
            },
        )
        .expect_err("内側の Audio Level 値域違反は MALFORMED_KEY_VALUE");
    assert_eq!(
        err.code, SESSION_MALFORMED_KEY_VALUE,
        "LOC 固有の値域違反は MALFORMED_KEY_VALUE (0x6) に写ること"
    );
    assert_eq!(
        client.state(),
        SessionState::Established,
        "data plane のエラーは戻り値で通知し、セッション終了は呼び出し側が行うこと"
    );
}

/// 未サポートの MSF_COMPRESSION 値は当該 Object を処理しない
///
/// draft-ietf-moq-msf-02 §12.1.1 / §12.1.2: 2 以上の値は MUST NOT attempt to process。
/// datagram 経路では Object を FilteredOut として捨て、track は継続する。
#[test]
fn datagram_unsupported_compression_value_is_filtered_out() {
    use shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION;

    // Object Property が未サポート値
    let (mut client, _server, rid) = establish_subscribe_track(715);
    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("encode に成功すること");
    let acceptance = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 715,
            group_id: 1,
            object_id: 0,
            publisher_priority: Some(7),
            properties_data: Some(encoded),
            end_of_group: false,
            status: None,
        })
        .expect("未サポート値は Object 単位で捨てる");
    assert_eq!(acceptance, TrackDataAcceptance::FilteredOut);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "track は継続すること"
    );
    assert_eq!(client.state(), SessionState::Established);

    // Track Property が未サポート値
    use shiguredo_moqt::track_properties::{TrackProperty, TrackPropertyValue};
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(2),
    });
    let (mut client, _server, _rid) =
        establish_subscribe_track_with_properties(716, track_properties);
    let acceptance = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 716,
            group_id: 1,
            object_id: 0,
            publisher_priority: Some(7),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("未サポートの Track Property は payload を処理しない");
    assert_eq!(acceptance, TrackDataAcceptance::FilteredOut);
}

/// 未サポートの MSF_COMPRESSION 値の subgroup Object は受理しない
///
/// draft-ietf-moq-msf-02 §12.1.1 / §12.1.2: 2 以上の値は MUST NOT attempt to process。
/// Object を捨て、track とセッションは継続する。
#[test]
fn subgroup_unsupported_compression_value_is_ignored() {
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };

    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(2),
    });
    let (mut client, _server, rid) =
        establish_subscribe_track_with_properties(717, track_properties);
    open_incoming_subgroup(&mut client, DataStreamId(94), 717, 1, 0, false);
    client
        .recv_subgroup_object(DataStreamId(94), &normal_object(0))
        .expect("未サポートの Track Property は Object を受理しない");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "track は継続すること"
    );

    let (mut client, _server, rid) = establish_subscribe_track(718);
    open_incoming_subgroup(&mut client, DataStreamId(95), 718, 1, 0, false);
    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("encode に成功すること");
    client
        .recv_subgroup_object(DataStreamId(95), &object_with_properties(0, encoded))
        .expect("未サポートの Object Property は Object を受理しない");
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在する")
            .state,
        SubscriptionState::Established,
        "track は継続すること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// alias を共有する別 subscription の停止エントリも送信前判定に含めること
///
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): Subgroup の同一性は
/// `(track_alias, group_id, subgroup_id)` であるため、同じ alias を使う別 request からも
/// 同じ Subgroup は再オープンできない。
#[test]
fn reopen_blocked_includes_entries_from_other_requests_sharing_the_alias() {
    use shiguredo_moqt::message_parameter::{
        MessageParameter, MessageParameterValue, PARAM_PAUSED,
    };

    let alias = 843u64;
    let (mut client, mut server, rid1) = establish_paused_subscription(alias);
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    let rid2 = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), params)
        .expect("2 本目の SUBSCRIBE の送信に成功すること");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("2 本目の SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(
            rid2,
            alias,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("同じ alias の SUBSCRIBE_OK の送信に成功すること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid2, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 8,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(1),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(DataStreamId(72), rid2, &header)
        .expect("header の送信に成功すること");
    server
        .recv_data_stream_stop_sending(DataStreamId(72), Some(0x2))
        .expect("STOP_SENDING の通知に成功すること");

    assert_eq!(
        server.stopped_outgoing_subgroup_error_code(rid1, alias, 8, None),
        None,
        "コード参照 API は記録した request_id のエントリだけを返すこと"
    );
    assert!(
        server.outgoing_subgroup_reopen_blocked(alias, 8, None),
        "別 request の停止エントリでも再オープン禁止と判定すること"
    );
}

/// Object Properties の内側 KVP の宣言 Length がブロック残りを超えるバイト列を作る
fn object_properties_with_inner_kvp_length_overflow() -> Vec<u8> {
    let mut kvps = Vec::new();
    // delta=3 (未知の奇数 Type), Length=5, 実体なし
    shiguredo_moqt::varint::encode(3, &mut kvps);
    shiguredo_moqt::varint::encode(5, &mut kvps);
    let mut block = Vec::new();
    shiguredo_moqt::varint::encode(kvps.len() as u64, &mut block);
    block.extend_from_slice(&kvps);
    block
}

/// subgroup Object の Object Properties 内 KVP Length 超過は
/// SESSION_MALFORMED_KEY_VALUE になる
#[test]
fn subgroup_object_with_inner_kvp_length_overflow_requires_malformed_key_value() {
    use shiguredo_moqt::error::SESSION_MALFORMED_KEY_VALUE;

    let alias = 845u64;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let stream_id = DataStreamId(76);
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(10),
        has_properties: true,
        end_of_group: false,
        first_object: true,
    };
    client
        .recv_data_stream_type(stream_id, 0x15)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_subgroup_header(stream_id, &header)
        .expect("テストフィクスチャの前提条件を満たす");

    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 0,
                payload_length: 4,
                status: None,
                properties_bytes: Some(object_properties_with_inner_kvp_length_overflow()),
            },
        )
        .expect_err("内側 KVP Length 超過は MALFORMED_KEY_VALUE");
    assert_eq!(err.code, SESSION_MALFORMED_KEY_VALUE);
    assert_eq!(client.state(), SessionState::Established);
}

/// datagram の Object Properties 内 KVP Length 超過は SESSION_MALFORMED_KEY_VALUE になる
#[test]
fn datagram_with_inner_kvp_length_overflow_requires_malformed_key_value() {
    use shiguredo_moqt::error::SESSION_MALFORMED_KEY_VALUE;

    let alias = 846u64;
    let (mut client, _server, _rid) = establish_subscribe_track(alias);
    let err = client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: alias,
            group_id: 0,
            object_id: 0,
            publisher_priority: Some(50),
            properties_data: Some(object_properties_with_inner_kvp_length_overflow()),
            end_of_group: false,
            status: None,
        })
        .expect_err("datagram の内側 KVP Length 超過は MALFORMED_KEY_VALUE");
    assert_eq!(err.code, SESSION_MALFORMED_KEY_VALUE);
    assert_eq!(client.state(), SessionState::Established);
}
