//! INCLUDE_PROPERTIES パラメータのテスト
//!
//! draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
//! Parameter Type 0x35 (uint8) は SUBSCRIBE / TRACK_STATUS / FETCH /
//! SUBSCRIBE_TRACKS に出現可能。0 を指定すると OK 応答または resulting PUBLISH の
//! Track Properties は存在するが空になる (SHOULD)。許容値は 0 / 1 (default 1) であり、
//! 範囲外受信時は MUST close the session with PROTOCOL_VIOLATION。
//!
//! 節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。

use super::*;
use shiguredo_moqt::message_parameter::PARAM_INCLUDE_PROPERTIES;

/// INCLUDE_PROPERTIES=0 付きのパラメータ群を構築する
fn include_properties_params(value: u8) -> MessageParameters {
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_INCLUDE_PROPERTIES,
        value: MessageParameterValue::Uint8(value),
    });
    params
}

/// 非空の Track Properties を構築する (空化の検証用)
fn non_empty_track_properties() -> TrackProperties {
    track_properties_with_dynamic_groups()
}

/// SUBSCRIBE + INCLUDE_PROPERTIES=0 → SUBSCRIBE_OK の Track Properties が空になる
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter)
#[test]
fn subscribe_include_properties_zero_empties_subscribe_ok() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            include_properties_params(0),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    // publisher 側は要求値を保持する
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .include_properties,
        Some(0)
    );
    server
        .send_subscribe_ok(
            rid,
            5,
            MessageParameters::new(),
            non_empty_track_properties(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::SubscribeOk(ref ok) => {
            assert!(
                ok.track_properties.is_empty(),
                "INCLUDE_PROPERTIES=0 では SUBSCRIBE_OK の Track Properties が空になること"
            );
        }
        other => panic!("SUBSCRIBE_OK が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// SUBSCRIBE の INCLUDE_PROPERTIES 省略時 (default 1) は Track Properties が含まれる
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter)
#[test]
fn subscribe_include_properties_omitted_keeps_properties() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .include_properties,
        None
    );
    server
        .send_subscribe_ok(
            rid,
            5,
            MessageParameters::new(),
            non_empty_track_properties(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::SubscribeOk(ref ok) => {
            assert!(
                !ok.track_properties.is_empty(),
                "省略時 (default 1) は SUBSCRIBE_OK の Track Properties が含まれること"
            );
        }
        other => panic!("SUBSCRIBE_OK が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// SUBSCRIBE の INCLUDE_PROPERTIES=1 (明示) は Track Properties が含まれる
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
/// default 1 と明示 1 は同等に扱う。
#[test]
fn subscribe_include_properties_one_keeps_properties() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            include_properties_params(1),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(
            rid,
            5,
            MessageParameters::new(),
            non_empty_track_properties(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::SubscribeOk(ref ok) => {
            assert!(
                !ok.track_properties.is_empty(),
                "明示 1 では SUBSCRIBE_OK の Track Properties が含まれること"
            );
        }
        other => panic!("SUBSCRIBE_OK が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// FETCH + INCLUDE_PROPERTIES=0 → FETCH_OK の Track Properties が空になる
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter)
#[test]
fn fetch_include_properties_zero_empties_fetch_ok() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::LocationFilter;
    use shiguredo_moqt::message_parameter::PARAM_LOCATION_FILTER;
    let (mut client, mut server) = establish_pair();
    // range {0, 0} - {5, 0} を LOCATION_FILTER で指定する
    let mut params = include_properties_params(0);
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 5,
            end_object: 0,
        }),
    });
    let rid = client
        .send_fetch(ns(&[b"live"]), b"cam".to_vec(), params)
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .include_properties,
        Some(0)
    );
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 5,
                object_id: 0,
            })),
            non_empty_track_properties(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::RequestOk(ref ok) => {
            assert!(
                ok.track_properties.is_empty(),
                "INCLUDE_PROPERTIES=0 では FETCH_OK の Track Properties が空になること"
            );
        }
        other => panic!("FETCH_OK が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// 値域外 INCLUDE_PROPERTIES の SUBSCRIBE 受信は INVALID_PARAMETER でセッションを閉じる
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
/// 値域外の値は "MUST close the session with INVALID_PARAMETER"。
/// ワイヤデコード層は値域外を弾くため、セッション層に到達するのはアプリが
/// MessageParameters を直接構築して渡した場合のみ。
#[test]
fn subscribe_with_invalid_include_properties_closes_session() {
    let (_client, mut server) = establish_pair();
    let err = server
        .recv_request(ControlMessage::Subscribe(
            shiguredo_moqt::message::Subscribe {
                track_namespace: ns(&[b"live"]),
                track_name: b"cam".to_vec(),
                request_id: 0,
                parameters: include_properties_params(2),
            },
        ))
        .expect_err("値域外 INCLUDE_PROPERTIES は INVALID_PARAMETER になる");
    assert_eq!(
        err.as_session_error()
            .expect("Session エラーであること")
            .code,
        SESSION_INVALID_PARAMETER
    );
    match drain_until_close(&mut server) {
        SessionEvent::CloseSession(e) => assert_eq!(e.code, SESSION_INVALID_PARAMETER),
        other => panic!("CloseSession(INVALID_PARAMETER) が期待されたが {other:?}"),
    }
}

/// 値域外 INCLUDE_PROPERTIES を含む send_subscribe はエラーを返し、セッションは閉じない
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
/// MUST クローズは受信側の義務であり、送信側の検証はエラーを返すだけ。
/// 検証失敗後も正常な送信が継続できること (状態非汚染) を確認する。
#[test]
fn send_subscribe_with_invalid_include_properties_returns_error_without_closing() {
    let (mut client, _server) = establish_pair();
    let err = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            include_properties_params(2),
        )
        .unwrap_err();
    assert_eq!(
        err.as_session_error()
            .expect("Session エラーであること")
            .code,
        SESSION_INVALID_PARAMETER
    );
    // セッションは閉じない (CloseSession イベントが発行されない)
    while let Some(e) = client.poll_event() {
        assert!(
            !matches!(e, SessionEvent::CloseSession(_)),
            "送信側の検証エラーでセッションは閉じないこと"
        );
    }
    // 状態非汚染: 検証エラー後も正常な SUBSCRIBE が送信できる
    let rid = client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("検証エラー後も正常な送信ができること");
    let (sent_rid, _) = take_send_request(&mut client);
    assert_eq!(sent_rid, rid);
}

/// 値域外 INCLUDE_PROPERTIES の FETCH / TRACK_STATUS / SUBSCRIBE_TRACKS 受信は
/// INVALID_PARAMETER でセッションを閉じる
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
/// 受信経路は独立配線のため、SUBSCRIBE 代表に加えて FETCH と TRACK_STATUS も検証する。
#[test]
fn invalid_include_properties_closes_session_for_fetch_and_track_status() {
    use shiguredo_moqt::message::{Fetch, TrackStatus};
    use shiguredo_moqt::session::types::SessionState;
    let cases: Vec<(&str, ControlMessage)> = vec![
        (
            "FETCH",
            ControlMessage::Fetch(Fetch {
                request_id: 0,
                track_namespace: ns(&[b"live"]),
                track_name: b"cam".to_vec(),
                parameters: include_properties_params(2),
            }),
        ),
        (
            "TRACK_STATUS",
            ControlMessage::TrackStatus(TrackStatus {
                request_id: 0,
                track_namespace: ns(&[b"live"]),
                track_name: b"cam".to_vec(),
                parameters: include_properties_params(2),
            }),
        ),
    ];
    for (label, msg) in cases {
        let (_client, mut server) = establish_pair();
        let err = server.recv_request(msg).expect_err(&format!(
            "{label} の値域外 INCLUDE_PROPERTIES は INVALID_PARAMETER になる"
        ));
        assert_eq!(
            err.as_session_error()
                .expect("Session エラーであること")
                .code,
            SESSION_INVALID_PARAMETER,
            "{label} のエラーコードが INVALID_PARAMETER であること"
        );
        assert_eq!(
            server.state(),
            SessionState::Closing,
            "{label} の受信後にセッションが閉じること"
        );
        match drain_until_close(&mut server) {
            SessionEvent::CloseSession(e) => assert_eq!(
                e.code, SESSION_INVALID_PARAMETER,
                "{label} の CloseSession コードが INVALID_PARAMETER であること"
            ),
            other => panic!("CloseSession(INVALID_PARAMETER) が期待されたが {other:?}"),
        }
    }
}

/// MSF_COMPRESSION を含む Track Properties を構築する
///
/// draft-ietf-moq-msf-02 §12.1.1 の MSF_COMPRESSION (0x78) と、空化で落ちる
/// DYNAMIC_GROUPS を併せ持つ。
fn track_properties_with_msf_compression() -> TrackProperties {
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };
    let mut properties = non_empty_track_properties();
    properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    properties
}

/// INCLUDE_PROPERTIES=0 でも SUBSCRIBE_OK に MSF_COMPRESSION を残す
///
/// draft-ietf-moq-transport-23 §9.19.22 の空化は SHOULD、draft-ietf-moq-msf-02
/// §12.1.1 の MSF_COMPRESSION は MUST include であるため、MSF の MUST を優先する。
#[test]
fn subscribe_include_properties_zero_keeps_msf_compression() {
    use shiguredo_moqt::msf::MsfCompression;

    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe(
            ns(&[b"live"]),
            b"cam".to_vec(),
            include_properties_params(0),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, sub_msg) = take_send_request(&mut client);
    server
        .recv_request(sub_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_subscribe_ok(
            rid,
            5,
            MessageParameters::new(),
            track_properties_with_msf_compression(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::SubscribeOk(ref ok) => {
            assert_eq!(
                ok.track_properties.msf_compression(),
                Some(1),
                "MSF_COMPRESSION は INCLUDE_PROPERTIES=0 でも保持されること"
            );
            assert_eq!(
                ok.track_properties.dynamic_groups(),
                None,
                "MSF_COMPRESSION 以外の Track Property は空化されること"
            );
        }
        other => panic!("SUBSCRIBE_OK が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .peer_msf_compression()
            .expect("値 1 はサポートされる"),
        Some(MsfCompression::Gzip)
    );
}

/// INCLUDE_PROPERTIES=0 でも FETCH_OK に MSF_COMPRESSION を残す
#[test]
fn fetch_include_properties_zero_keeps_msf_compression() {
    use shiguredo_moqt::message::common::Location;
    use shiguredo_moqt::message_parameter::LocationFilter;
    use shiguredo_moqt::message_parameter::PARAM_LOCATION_FILTER;
    use shiguredo_moqt::msf::MsfCompression;

    let (mut client, mut server) = establish_pair();
    let mut params = include_properties_params(0);
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRangeWithEnd {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
            end_group_delta: 5,
            end_object: 0,
        }),
    });
    let rid = client
        .send_fetch(ns(&[b"live"]), b"cam".to_vec(), params)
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
            track_properties_with_msf_compression(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::RequestOk(ref ok) => {
            assert_eq!(
                ok.track_properties.msf_compression(),
                Some(1),
                "MSF_COMPRESSION は INCLUDE_PROPERTIES=0 でも保持されること"
            );
            assert_eq!(
                ok.track_properties.dynamic_groups(),
                None,
                "MSF_COMPRESSION 以外の Track Property は空化されること"
            );
        }
        other => panic!("FETCH_OK が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .peer_msf_compression()
            .expect("値 1 はサポートされる"),
        Some(MsfCompression::Gzip)
    );
}

/// MSF_COMPRESSION と IMMUTABLE_PROPERTIES を含む Track Properties を構築する
///
/// draft-ietf-moq-msf-02 §12.1.1 の MSF_COMPRESSION (0x78) と、空化で落ちる
/// DYNAMIC_GROUPS を併せ持つ。IMMUTABLE_PROPERTIES (0x0B) の内側には
/// DEFAULT_PUBLISHER_PRIORITY (0x0E) を入れて、内側ごと残ることを確認できるようにする。
fn track_properties_with_msf_compression_and_immutable() -> TrackProperties {
    use shiguredo_moqt::track_properties::{
        PROP_DEFAULT_PUBLISHER_PRIORITY, PROP_IMMUTABLE_PROPERTIES, PROP_MSF_COMPRESSION,
        TrackProperty, TrackPropertyValue,
    };
    let mut inner = TrackProperties::new();
    inner.push(TrackProperty {
        prop_type: PROP_DEFAULT_PUBLISHER_PRIORITY,
        value: TrackPropertyValue::VarInt(7),
    });
    let mut inner_bytes = Vec::new();
    inner
        .encode(&mut inner_bytes)
        .expect("IMMUTABLE_PROPERTIES の内側は encode 可能であること");

    let mut properties = non_empty_track_properties();
    properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    properties.push(TrackProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: TrackPropertyValue::Bytes(inner_bytes),
    });
    properties
}

/// INCLUDE_PROPERTIES=0 でも TRACK_STATUS_OK に MSF_COMPRESSION と IMMUTABLE_PROPERTIES を残す
///
/// draft-ietf-moq-transport-23 §9.12 (TRACK_STATUS): "the publisher responds with a
/// TRACK_STATUS_OK with the same parameters and Track Properties it would have set in a
/// SUBSCRIBE_OK." / §9.19.22 (INCLUDE_PROPERTIES Parameter): 空化は SHOULD /
/// draft-ietf-moq-msf-02 §12.1.1 (MSF_COMPRESSION Track Property): MSF_COMPRESSION は
/// MUST include。TRACK_STATUS_OK は SUBSCRIBE_OK と同じく MSF_COMPRESSION と
/// IMMUTABLE_PROPERTIES を残し、他の Track Property だけを空化する。
#[test]
fn track_status_include_properties_zero_keeps_msf_compression() {
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_track_status(
            ns(&[b"live"]),
            b"cam".to_vec(),
            include_properties_params(0),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ts_msg) = take_send_request(&mut client);
    server
        .recv_request(ts_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .track_status_request(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .include_properties,
        Some(0)
    );
    server
        .send_request_ok(
            rid,
            MessageParameters::new(),
            track_properties_with_msf_compression_and_immutable(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (send_rid, ok_msg, fin) = take_send_on_stream_with_fin(&mut server);
    assert_eq!(send_rid, rid);
    assert!(
        fin,
        "TRACK_STATUS_OK の送信後に bidi stream を FIN で閉じること"
    );
    match ok_msg {
        ControlMessage::RequestOk(ref ok) => {
            assert_eq!(
                ok.track_properties.msf_compression(),
                Some(1),
                "MSF_COMPRESSION は INCLUDE_PROPERTIES=0 でも保持されること"
            );
            assert_eq!(
                ok.track_properties.dynamic_groups(),
                None,
                "MSF_COMPRESSION と IMMUTABLE_PROPERTIES 以外の Track Property は空化されること"
            );
            assert!(
                ok.track_properties
                    .as_slice()
                    .iter()
                    .any(|property| property.prop_type == PROP_IMMUTABLE_PROPERTIES),
                "IMMUTABLE_PROPERTIES は INCLUDE_PROPERTIES=0 でも保持されること"
            );
            assert_eq!(
                ok.track_properties.default_publisher_priority(),
                Some(7),
                "IMMUTABLE_PROPERTIES の内側の値は保持されること"
            );
            assert_eq!(
                ok.track_properties.len(),
                2,
                "空化後は MSF_COMPRESSION と IMMUTABLE_PROPERTIES の 2 件だけが残ること"
            );
        }
        other => panic!("REQUEST_OK (TRACK_STATUS_OK) が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(matches!(
        client
            .track_status_request(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .response,
        Some(shiguredo_moqt::session::types::TrackStatusResponse::Ok { .. })
    ));
    // 受信側も TRACK_STATUS_OK の Track Properties を検証・保持し、MSF_COMPRESSION を
    // そのままイベントで渡す (draft-ietf-moq-msf-02 §12.1.1: "Subscribers MUST check for
    // this property in the corresponding message before processing the track payload.")
    let mut received_track_properties = None;
    while let Some(event) = client.poll_event() {
        if let SessionEvent::RequestOkReceived {
            request_id,
            track_properties,
            ..
        } = event
            && request_id == rid
        {
            received_track_properties = Some(track_properties);
        }
    }
    let received =
        received_track_properties.expect("TRACK_STATUS_OK の RequestOkReceived が発行されること");
    assert_eq!(
        received.msf_compression(),
        Some(1),
        "受信側も TRACK_STATUS_OK の MSF_COMPRESSION を保持すること"
    );
}

/// TRACK_STATUS の INCLUDE_PROPERTIES 省略時 (default 1) は Track Properties をすべて含む
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter): 省略時の既定値は 1
/// であり、TRACK_STATUS_OK の Track Properties は空化されない。
#[test]
fn track_status_include_properties_omitted_keeps_properties() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_track_status(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ts_msg) = take_send_request(&mut client);
    server
        .recv_request(ts_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        server
            .track_status_request(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .include_properties,
        None
    );
    server
        .send_request_ok(
            rid,
            MessageParameters::new(),
            track_properties_with_msf_compression_and_immutable(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    match ok_msg {
        ControlMessage::RequestOk(ref ok) => {
            assert_eq!(
                ok.track_properties.len(),
                3,
                "省略時 (default 1) は Track Properties が空化されず 3 件残ること"
            );
            assert_eq!(ok.track_properties.msf_compression(), Some(1));
            assert_eq!(ok.track_properties.dynamic_groups(), Some(1));
        }
        other => panic!("REQUEST_OK (TRACK_STATUS_OK) が期待されたが {other:?} を受け取った"),
    }
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
}
