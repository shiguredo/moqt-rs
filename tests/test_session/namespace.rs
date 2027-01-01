//! namespace 発見・告知 (PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS) のテスト
//!
//! draft-ietf-moq-transport-23 §4 (Namespace Discovery) / §9.13-§9.18 の request と
//! 応答 stream 上のメッセージを、client / server の両ロールで往復させる。

use super::*;
use shiguredo_moqt::error::{
    REQUEST_DOES_NOT_EXIST, SESSION_FIELD_LENGTH_EXCEEDED, SESSION_INVALID_PARAMETER,
    SESSION_INVALID_TRACK_NAMESPACE, SESSION_PROTOCOL_VIOLATION, SESSION_UNEXPECTED_MESSAGE,
};
use shiguredo_moqt::message::{
    Namespace, NamespaceDone, Publish, PublishNamespace, PublishSkipped, RequestError, RequestOk,
    RequestUpdate, SubscribeNamespace, SubscribeTracks,
};
use shiguredo_moqt::message_parameter::{
    PARAM_AUTHORIZATION_TOKEN, PARAM_INCLUDE_PROPERTIES, PARAM_LARGEST_OBJECT, PARAM_PAUSED,
    PARAM_SUBSCRIBE_TRACKS_ID, PARAM_TRACK_NAMESPACE_PREFIX, PARAM_TRACK_PROPERTY_FILTER,
};
use shiguredo_moqt::session::types::{NamespaceRequestState, SendRequestError, SessionEvent};
use shiguredo_moqt::track_properties::{TrackProperty, TrackPropertyValue};

#[path = "namespace/prefix_update.rs"]
mod prefix_update;

#[path = "namespace/subscribe_tracks_update.rs"]
mod subscribe_tracks_update;

/// パラメータ 1 個を追加した空の `MessageParameters` を作る
fn params_with(param_type: u64, value: MessageParameterValue) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter { param_type, value });
    parameters
}

/// 指定数のフィールドで合計バイト長が total になる Track Namespace のフィールド列を作る
fn fields_with_total_length(count: usize, total: usize) -> Vec<Vec<u8>> {
    assert!(count > 0);
    assert!(total >= count);
    let mut fields = vec![vec![b'a'; 1]; count];
    fields[count - 1] = vec![b'a'; total - (count - 1)];
    fields
}

/// ローカル publisher 側の SUBSCRIBE_TRACKS を Established にする
///
/// 返り値の server が responder (publisher) で、`send_publish` の送信側になる。
fn establish_publisher_subscribe_tracks(parameters: MessageParameters) -> (Session, Session, u64) {
    let (mut client, mut server) =
        establish_pair_with_options(SetupOptions::new(), max_filter_options());
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), parameters)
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
    let _ = drain_events(&mut client);
    let _ = drain_events(&mut server);
    (client, server, rid)
}

/// TRACK_PROPERTY_FILTER (SetID 0, Property Type 2, 0..=1) 付きパラメータを作る
fn track_property_filter_params(include_properties: Option<u8>) -> MessageParameters {
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_TRACK_PROPERTY_FILTER,
        value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x02, 0x00, 0x01]),
    });
    if let Some(value) = include_properties {
        params.push(MessageParameter {
            param_type: PARAM_INCLUDE_PROPERTIES,
            value: MessageParameterValue::Uint8(value),
        });
    }
    params
}

/// プロパティ型 2 の値を持つ Track Properties を作る
fn track_properties_with_type2(value: u64) -> TrackProperties {
    let mut props = TrackProperties::new();
    props.push(TrackProperty {
        prop_type: 0x02,
        value: TrackPropertyValue::VarInt(value),
    });
    props
}

/// SUBSCRIBE_NAMESPACE を Established にした client / server / request id を返す
fn establish_established_subscribe_namespace(prefix: Vec<Vec<u8>>) -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(
            TrackNamespace::new(prefix).expect("テストフィクスチャの prefix は正当である"),
            MessageParameters::new(),
        )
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
    let _ = drain_events(&mut client);
    let _ = drain_events(&mut server);
    (client, server, rid)
}

/// SUBSCRIBE_TRACKS を Established にした client / server / request id を返す
fn establish_established_subscribe_tracks(prefix: Vec<Vec<u8>>) -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(
            TrackNamespace::new(prefix).expect("テストフィクスチャの prefix は正当である"),
            MessageParameters::new(),
        )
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
    let _ = drain_events(&mut client);
    let _ = drain_events(&mut server);
    (client, server, rid)
}

/// SUBSCRIBE_NAMESPACE が NAMESPACE / NAMESPACE_DONE を往復し、prefix と suffix が
/// 結合された完全な namespace がアプリへ届く
#[test]
fn subscribe_namespace_lifecycle() {
    let (mut client, mut server) = establish_pair();

    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (sent_rid, message) = take_send_request(&mut client);
    assert_eq!(sent_rid, rid);
    assert!(
        matches!(message, ControlMessage::SubscribeNamespace(_)),
        "SUBSCRIBE_NAMESPACE が SendRequest に載ること: {message:?}"
    );

    // publisher 側は要求をアプリへ通知する
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");
    let received = drain_events(&mut server);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::SubscribeNamespaceReceived { request_id, .. } if *request_id == rid
        )),
        "SubscribeNamespaceReceived が発行されること: {received:?}"
    );

    // REQUEST_OK (SUBSCRIBE_NAMESPACE_OK の別名)
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .state,
        NamespaceRequestState::Established
    );

    // NAMESPACE は prefix と suffix を結合した完全な namespace で通知する
    server
        .send_namespace(rid, ns(&[b"cam"]), MessageParameters::new())
        .expect("NAMESPACE を送信できること");
    let (_, namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, namespace)
        .expect("NAMESPACE を受理できること");
    let received = drain_events(&mut client);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceReceived { request_id, track_namespace, .. }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "prefix と suffix を結合した NamespaceReceived が発行されること: {received:?}"
    );

    // NAMESPACE_DONE メッセージ
    server
        .send_namespace_done(rid, ns(&[b"cam"]))
        .expect("NAMESPACE_DONE を送信できること");
    let (_, done) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, done)
        .expect("NAMESPACE_DONE を受理できること");
    let received = drain_events(&mut client);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "NamespaceDoneReceived が発行されること: {received:?}"
    );

    client
        .forget_namespace_subscription(rid)
        .expect("forget できること");
    server
        .forget_namespace_subscription(rid)
        .expect("forget できること");
    assert!(client.namespace_subscription(rid).is_none());
    assert!(server.namespace_subscription(rid).is_none());
}

/// SUBSCRIBE_TRACKS が PUBLISH と PUBLISH_SKIPPED を往復し、PUBLISH の相関情報を保持する
#[test]
fn subscribe_tracks_lifecycle() {
    let (mut client, mut server) = establish_pair();

    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    let received = drain_events(&mut server);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::SubscribeTracksReceived { request_id, .. } if *request_id == rid
        )),
        "SubscribeTracksReceived が発行されること: {received:?}"
    );

    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    // 結果の PUBLISH は SUBSCRIBE_TRACKS_ID を載せる
    let publish_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            10,
            params_with(
                PARAM_SUBSCRIBE_TRACKS_ID,
                MessageParameterValue::VarInt(rid),
            ),
            TrackProperties::new(),
        )
        .expect("SUBSCRIBE_TRACKS の結果として PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut server);
    client
        .recv_request(publish)
        .expect("PUBLISH を受理できること");
    assert_eq!(
        client
            .subscription(publish_rid)
            .expect("PUBLISH の購読が登録されていること")
            .subscribe_tracks_id,
        Some(rid),
        "SUBSCRIBE_TRACKS_ID が相関情報として保持されること"
    );

    // PUBLISH_SKIPPED は prefix と suffix を結合した完全な namespace で通知する
    // (suffix は要求の prefix の後ろの部分である)
    server
        .send_publish_skipped(rid, ns(&[]), b"mic".to_vec())
        .expect("PUBLISH_SKIPPED を送信できること");
    let (_, message) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, message)
        .expect("PUBLISH_SKIPPED を受理できること");
    let received = drain_events(&mut client);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::PublishSkippedReceived { request_id, track_namespace, track_name }
                if *request_id == rid
                    && track_namespace == &ns(&[b"live"])
                    && track_name == b"mic"
        )),
        "PublishSkippedReceived が発行されること: {received:?}"
    );
}

/// 同じ track の PUBLISH を同じ SUBSCRIBE_TRACKS に対して 2 回送れない
///
/// draft-ietf-moq-transport-23 §9.5.2 (Updating Namespace Subscriptions): "the publisher
/// MUST NOT send another PUBLISH for a Track it already published for that SUBSCRIBE_TRACKS."
#[test]
fn subscribe_tracks_rejects_duplicate_publish() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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

    let parameters = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            10,
            parameters.clone(),
            TrackProperties::new(),
        )
        .expect("1 回目の PUBLISH は送信できること");
    let error = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            11,
            parameters,
            TrackProperties::new(),
        )
        .expect_err("同じ track の 2 回目の PUBLISH は拒否されること");
    assert!(
        matches!(error, SendRequestError::Session(_)),
        "セッション違反として拒否されること: {error:?}"
    );
}

/// PUBLISH_SKIPPED を送った track には PUBLISH を送れない
///
/// draft-ietf-moq-transport-23 §9.18 (PUBLISH_SKIPPED) / §3.6.3 (Skipped Tracks): "The
/// Publisher MUST NOT send a PUBLISH for a Track for a given SUBSCRIBE_TRACKS after
/// PUBLISH_SKIPPED has been sent."
#[test]
fn subscribe_tracks_rejects_publish_after_skipped() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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
        .send_publish_skipped(rid, ns(&[]), b"mic".to_vec())
        .expect("PUBLISH_SKIPPED を送信できること");
    let error = server
        .send_publish(
            ns(&[b"live"]),
            b"mic".to_vec(),
            12,
            params_with(
                PARAM_SUBSCRIBE_TRACKS_ID,
                MessageParameterValue::VarInt(rid),
            ),
            TrackProperties::new(),
        )
        .expect_err("PUBLISH_SKIPPED 後の PUBLISH は拒否されること");
    assert!(
        matches!(error, SendRequestError::Session(_)),
        "セッション違反として拒否されること: {error:?}"
    );
}

/// PUBLISH_NAMESPACE が REQUEST_OK で Established になる
#[test]
fn publish_namespace_lifecycle() {
    let (mut client, mut server) = establish_pair();
    let rid = server
        .send_publish_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("PUBLISH_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut server);
    client
        .recv_request(message)
        .expect("PUBLISH_NAMESPACE を受理できること");
    let received = drain_events(&mut client);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::PublishNamespaceReceived { request_id, .. } if *request_id == rid
        )),
        "PublishNamespaceReceived が発行されること: {received:?}"
    );

    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("PUBLISH_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, ok)
        .expect("PUBLISH_NAMESPACE_OK を受理できること");
    assert_eq!(
        server
            .publish_namespace_request(rid)
            .expect("告知が登録されていること")
            .state,
        NamespaceRequestState::Established
    );
}

/// NAMESPACE より先の NAMESPACE_DONE は UNEXPECTED_MESSAGE でセッションを閉じる
///
/// draft-ietf-moq-transport-23 §4.2: "If a subscriber receives a NAMESPACE_DONE before the
/// corresponding NAMESPACE, it MUST close the session with UNEXPECTED_MESSAGE."
#[test]
fn namespace_done_before_namespace_closes_session() {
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

    let error = client
        .recv_stream_message(
            rid,
            ControlMessage::NamespaceDone(NamespaceDone {
                track_namespace_suffix: ns(&[b"cam"]),
            }),
        )
        .expect_err("対応する NAMESPACE が無い NAMESPACE_DONE は拒否されること");
    assert_eq!(
        error.code, SESSION_UNEXPECTED_MESSAGE,
        "UNEXPECTED_MESSAGE で閉じること"
    );
    assert_eq!(client.state(), SessionState::Closing);
}

/// prefix 更新の REQUEST_UPDATE で新しい prefix に一致しない namespace は暗黙に終了する
///
/// draft-ietf-moq-transport-23 §9.5.2 (Updating Namespace Subscriptions): "For a
/// SUBSCRIBE_NAMESPACE, the REQUEST_OK implies a NAMESPACE_DONE for each advertised
/// namespace that no longer matches the prefix."
#[test]
fn request_update_prefix_ends_non_matching_namespace() {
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
    server
        .send_namespace(rid, ns(&[b"mic", b"cam"]), MessageParameters::new())
        .expect("新しい prefix に一致する NAMESPACE を送信できること");
    let (_, matching_namespace) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, matching_namespace)
        .expect("新しい prefix に一致する NAMESPACE を受理できること");
    drain_events(&mut client);

    // 送信直後は prefix を適用せず、REQUEST_UPDATE_OK を待つ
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
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live"]),
        "REQUEST_UPDATE_OK 前は適用済み prefix が変わらないこと"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .parameters
            .track_namespace_prefix(),
        Some(&ns(&[b"live", b"mic"])),
        "parameters は送信した要求値を反映すること"
    );

    // peer は prefix を更新する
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
        .expect("REQUEST_UPDATE を受理できること");
    assert_eq!(
        server
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live", b"mic"]),
        "publisher 側の prefix が更新されること"
    );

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
        "REQUEST_UPDATE_OK で新しい prefix に一致しない namespace の NamespaceDoneReceived: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                    if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
            ))
            .count(),
        1,
        "終了対象の NamespaceDoneReceived は一度だけ発行されること: {events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"mic", b"cam"])
        )),
        "新しい prefix に一致する namespace は終了しないこと: {events:?}"
    );
    assert!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .received_namespaces
            .contains(ns(&[b"live", b"mic", b"cam"]).fields())
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live", b"mic"]),
        "REQUEST_UPDATE_OK 後に適用済み prefix が更新されること"
    );
}

/// SUBSCRIBE_NAMESPACE に許可されないパラメータを載せると INVALID_PARAMETER で閉じる
///
/// draft-ietf-moq-transport-23 §9.14 (SUBSCRIBE_NAMESPACE): "The only parameter that can
/// appear ... is AUTHORIZATION_TOKEN."
#[test]
fn subscribe_namespace_rejects_out_of_scope_parameter() {
    let (_client, mut server) = establish_pair();
    let message = ControlMessage::SubscribeNamespace(SubscribeNamespace {
        request_id: 0,
        track_namespace: ns(&[b"live"]),
        parameters: params_with(PARAM_PAUSED, MessageParameterValue::Uint8(1)),
    });
    let error = server
        .recv_request(message)
        .expect_err("許可されないパラメータは拒否されること");
    match error {
        shiguredo_moqt::session::types::RecvRequestError::Session(err) => {
            assert_eq!(err.code, SESSION_INVALID_PARAMETER);
        }
        other => panic!("Session エラーであること: {other:?}"),
    }
    assert_eq!(server.state(), SessionState::Closing);
}

/// 予約名前空間 `.` への namespace request は DOES_NOT_EXIST で拒否する
///
/// draft-ietf-moq-transport-23 §2.4.3 (Reserved Namespaces)
#[test]
fn namespace_request_rejects_reserved_namespace() {
    let (_client, mut server) = establish_pair();
    let message = ControlMessage::SubscribeTracks(SubscribeTracks {
        request_id: 0,
        track_namespace: ns(&[b"."]),
        parameters: MessageParameters::new(),
    });
    server
        .recv_request(message)
        .expect("拒否は Result::Ok であること");
    let (rid, response, fin) = take_send_on_stream_with_fin(&mut server);
    assert_eq!(rid, 0);
    match response {
        ControlMessage::RequestError(err) => {
            assert_eq!(err.error_code, REQUEST_DOES_NOT_EXIST);
        }
        other => panic!("REQUEST_ERROR が期待された: {other:?}"),
    }
    assert!(fin, "拒否は FIN で閉じること");
    assert_eq!(
        server.state(),
        SessionState::Established,
        "セッションは維持されること"
    );
}

/// 送信側の予約名前空間は API で拒否する
#[test]
fn outgoing_namespace_request_rejects_reserved_namespace() {
    let (mut client, _server) = establish_pair();
    assert!(
        client
            .send_subscribe_namespace(ns(&[b"."]), MessageParameters::new())
            .is_err(),
        "`.` への SUBSCRIBE_NAMESPACE は送信できないこと"
    );
    assert!(
        client
            .send_subscribe_tracks(ns(&[b".session"]), MessageParameters::new())
            .is_err(),
        "`.session` への SUBSCRIBE_TRACKS は送信できないこと"
    );
    assert!(
        client
            .send_publish_namespace(ns(&[b"."]), MessageParameters::new())
            .is_err(),
        "`.` への PUBLISH_NAMESPACE は送信できないこと"
    );
}

/// namespace request は stop_sending で終端できる
#[test]
fn namespace_request_can_be_cancelled() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");

    client
        .stop_sending(rid)
        .expect("SUBSCRIBE_NAMESPACE を cancel できること");
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .state,
        NamespaceRequestState::Terminated
    );
}

/// namespace request の close は 1 回だけ RequestTerminated を発行する
///
/// RESET_STREAM と STOP_SENDING の両方を観測しても、2 回目の close が二重終端にならないことを
/// PUBLISH_NAMESPACE / SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS の 3 種で確認する。
#[test]
fn namespace_request_close_is_idempotent() {
    for kind in 0..3 {
        let (mut client, mut server) = establish_pair();
        let rid = match kind {
            0 => client.send_publish_namespace(ns(&[b"live"]), MessageParameters::new()),
            1 => client.send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new()),
            _ => client.send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new()),
        }
        .expect("namespace request を送信できること");
        let (_, message) = take_send_request(&mut client);
        server
            .recv_request(message)
            .expect("namespace request を受理できること");
        let reset = RequestStreamEnd::Reset {
            error_code: Some(0x1),
            reliable_size: None,
        };
        client
            .recv_request_stream_closed(rid, reset)
            .expect("1 回目の close を受理できること");
        let first_events = drain_events(&mut client);
        assert_eq!(
            first_events
                .iter()
                .filter(|event| matches!(event, SessionEvent::RequestTerminated { .. }))
                .count(),
            1,
            "1 回目の close で RequestTerminated が 1 回発行されること"
        );
        client
            .recv_request_stream_closed(rid, reset)
            .expect("2 回目の close は no-op で受理されること");
        let second_events = drain_events(&mut client);
        assert!(
            !second_events
                .iter()
                .any(|event| matches!(event, SessionEvent::RequestTerminated { .. })),
            "2 回目の close で RequestTerminated を追加発行しないこと"
        );
        assert_eq!(
            client.state(),
            SessionState::Established,
            "close でセッションを閉じないこと"
        );
        let state = match kind {
            0 => {
                client
                    .publish_namespace_request(rid)
                    .expect("PUBLISH_NAMESPACE が残ること")
                    .state
            }
            1 => {
                client
                    .namespace_subscription(rid)
                    .expect("SUBSCRIBE_NAMESPACE が残ること")
                    .state
            }
            _ => {
                client
                    .track_subscription(rid)
                    .expect("SUBSCRIBE_TRACKS が残ること")
                    .state
            }
        };
        assert_eq!(
            state,
            NamespaceRequestState::Terminated,
            "namespace request が Terminated になること"
        );
    }
}

/// response-only のメッセージが Session API へ来ると UNEXPECTED_MESSAGE で閉じる
///
/// NAMESPACE / NAMESPACE_DONE / PUBLISH_SKIPPED は request stream の先頭に置けない。
#[test]
fn response_only_message_as_request_closes_session() {
    let (_client, mut server) = establish_pair();
    let error = server
        .recv_request(ControlMessage::Namespace(Namespace {
            track_namespace_suffix: ns(&[b"cam"]),
            parameters: MessageParameters::new(),
        }))
        .expect_err("NAMESPACE を request の先頭としては受理しないこと");
    match error {
        shiguredo_moqt::session::types::RecvRequestError::Session(err) => {
            assert_eq!(err.code, SESSION_UNEXPECTED_MESSAGE);
        }
        other => panic!("Session エラーであること: {other:?}"),
    }
    assert_eq!(server.state(), SessionState::Closing);
}

/// namespace 系 request の受信テーブルを forget で除去できる
#[test]
fn namespace_request_forget_lifecycle() {
    let (mut client, mut server) = establish_pair();

    // PUBLISH_NAMESPACE メッセージ
    let rid = client
        .send_publish_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("PUBLISH_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("PUBLISH_NAMESPACE を受理できること");
    assert!(client.publish_namespace_request(rid).is_some());
    assert!(server.publish_namespace_request(rid).is_some());
    client
        .forget_publish_namespace(rid)
        .expect("forget できること");
    server
        .forget_publish_namespace(rid)
        .expect("forget できること");
    assert!(client.publish_namespace_request(rid).is_none());
    assert!(server.publish_namespace_request(rid).is_none());

    // SUBSCRIBE_TRACKS メッセージ
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    assert!(client.track_subscription(rid).is_some());
    assert!(server.track_subscription(rid).is_some());
    client
        .forget_track_subscription(rid)
        .expect("forget できること");
    server
        .forget_track_subscription(rid)
        .expect("forget できること");
    assert!(client.track_subscription(rid).is_none());
    assert!(server.track_subscription(rid).is_none());
}

/// 受信側の PUBLISH が SUBSCRIBE_TRACKS の prefix と一致しないと PROTOCOL_VIOLATION になる
#[test]
fn subscribe_tracks_publish_with_mismatched_prefix_closes_session() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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

    // 要求の prefix と一致しない namespace の PUBLISH を直接渡す
    let publish = ControlMessage::Publish(Publish {
        request_id: 1,
        track_namespace: ns(&[b"other"]),
        track_name: b"cam".to_vec(),
        track_alias: 5,
        parameters: params_with(
            PARAM_SUBSCRIBE_TRACKS_ID,
            MessageParameterValue::VarInt(rid),
        ),
        track_properties: TrackProperties::new(),
    });
    let error = client
        .recv_request(publish)
        .expect_err("prefix と一致しない PUBLISH は拒否されること");
    match error {
        shiguredo_moqt::session::types::RecvRequestError::Session(err) => {
            assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
        }
        other => panic!("Session エラーであること: {other:?}"),
    }
}

/// 受信側の PUBLISH_SKIPPED の重複は冪等に扱う (仕様違反ではない)
#[test]
fn duplicate_publish_skipped_is_idempotent() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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

    let skipped = ControlMessage::PublishSkipped(PublishSkipped {
        track_namespace_suffix: ns(&[]),
        track_name: b"mic".to_vec(),
    });
    client
        .recv_stream_message(rid, skipped.clone())
        .expect("1 回目の PUBLISH_SKIPPED は受理できること");
    let received = drain_events(&mut client);
    assert!(
        received.iter().any(|event| matches!(
            event,
            SessionEvent::PublishSkippedReceived { request_id, .. } if *request_id == rid
        )),
        "1 回目の PublishSkippedReceived が発行されること: {received:?}"
    );
    client
        .recv_stream_message(rid, skipped)
        .expect("同じ track の PUBLISH_SKIPPED の重複は受理されること");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "重複でセッションを閉じないこと"
    );
    let received = drain_events(&mut client);
    assert!(
        !received
            .iter()
            .any(|event| matches!(event, SessionEvent::PublishSkippedReceived { .. })),
        "重複の PublishSkippedReceived は発行しないこと: {received:?}"
    );
}

/// PUBLISH_NAMESPACE の受信も予約名前空間を DOES_NOT_EXIST で拒否する
#[test]
fn publish_namespace_rejects_reserved_namespace() {
    let (_client, mut server) = establish_pair();
    let message = ControlMessage::PublishNamespace(PublishNamespace {
        request_id: 0,
        track_namespace: ns(&[b"."]),
        parameters: MessageParameters::new(),
    });
    server
        .recv_request(message)
        .expect("拒否は Result::Ok であること");
    let (_, response, fin) = take_send_on_stream_with_fin(&mut server);
    match response {
        ControlMessage::RequestError(err) => assert_eq!(err.error_code, REQUEST_DOES_NOT_EXIST),
        other => panic!("REQUEST_ERROR が期待された: {other:?}"),
    }
    assert!(fin);
}

/// NAMESPACE の送受信で suffix の上限超過は INVALID_TRACK_NAMESPACE になる
#[test]
fn namespace_suffix_overflow_closes_session() {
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

    // 32 フィールドの prefix に 1 フィールドの suffix を足すと 33 フィールドになる
    let prefix: Vec<Vec<u8>> = (0..32).map(|i| format!("f{i}").into_bytes()).collect();
    let long_rid = client
        .send_subscribe_namespace(
            TrackNamespace::new(prefix).expect("32 フィールドの prefix は正当である"),
            MessageParameters::new(),
        )
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, long_message) = take_send_request(&mut client);
    server
        .recv_request(long_message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");
    server
        .send_request_ok(long_rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_NAMESPACE_OK を送信できること");
    let (_, long_ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(long_rid, long_ok)
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");

    let error = client
        .recv_stream_message(
            long_rid,
            ControlMessage::Namespace(Namespace {
                track_namespace_suffix: ns(&[b"x"]),
                parameters: MessageParameters::new(),
            }),
        )
        .expect_err("33 フィールドになる suffix は拒否されること");
    assert_eq!(
        error.code,
        shiguredo_moqt::error::SESSION_INVALID_TRACK_NAMESPACE
    );
}

/// 応答 stream の RequestOk は EXPIRES だけを許可する
#[test]
fn namespace_ok_rejects_out_of_scope_parameter() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_NAMESPACE を受理できること");

    // PAUSED は namespace の OK では許可されない
    let error = server
        .send_request_ok(
            rid,
            params_with(PARAM_PAUSED, MessageParameterValue::Uint8(1)),
            TrackProperties::new(),
        )
        .expect_err("許可されないパラメータを持つ OK は送信できないこと");
    assert_eq!(error.code, SESSION_PROTOCOL_VIOLATION);
}

/// SUBSCRIBE_NAMESPACE の応答 stream が終端したら広告中の namespace を暗黙に終了する
///
/// draft-ietf-moq-transport-23 §4.2.2 (Namespace Subscription State Management): "When a
/// subscriber receives a stream reset or FIN on a SUBSCRIBE_NAMESPACE response stream, it
/// SHOULD treat this as though each active namespace received a NAMESPACE_DONE."
#[test]
fn subscribe_namespace_stream_end_implies_namespace_done() {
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
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("stream 終端を受理できること");
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::NamespaceDoneReceived { request_id, track_namespace }
                if *request_id == rid && track_namespace == &ns(&[b"live", b"cam"])
        )),
        "stream 終端で暗黙の NamespaceDoneReceived が発行されること: {events:?}"
    );
}

/// SUBSCRIBE_TRACKS の INCLUDE_PROPERTIES=0 は resulting PUBLISH の Track Properties を空にする
///
/// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter): SUBSCRIBE_TRACKS の
/// INCLUDE_PROPERTIES=0 は "whether the resulting PUBLISH messages include Track Properties" を
/// 指定し、Track Properties は存在するが空にする SHOULD。
#[test]
fn subscribe_tracks_include_properties_zero_empties_publish_properties() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(
            ns(&[b"live"]),
            params_with(PARAM_INCLUDE_PROPERTIES, MessageParameterValue::Uint8(0)),
        )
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

    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: 0x02, // OBJECT_DELIVERY_TIMEOUT
        value: TrackPropertyValue::VarInt(1000),
    });
    let publish_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            10,
            params_with(
                PARAM_SUBSCRIBE_TRACKS_ID,
                MessageParameterValue::VarInt(rid),
            ),
            properties,
        )
        .expect("PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut server);
    client
        .recv_request(publish)
        .expect("PUBLISH を受理できること");
    assert!(
        client
            .subscription(publish_rid)
            .expect("購読が登録されていること")
            .peer_track_properties
            .as_slice()
            .is_empty(),
        "INCLUDE_PROPERTIES=0 の resulting PUBLISH は Track Properties が空であること"
    );
}

/// SUBSCRIBE_NAMESPACE の REQUEST_UPDATE が REQUEST_UPDATE_OK で応答されること
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): "The receiver of a REQUEST_UPDATE
/// MUST respond with exactly one REQUEST_UPDATE_OK or REQUEST_UPDATE_ERROR message"。
/// namespace 系 request の更新は Session が機械的に適用して成功応答を自動送出する。
#[test]
fn request_update_for_subscribe_namespace_is_acknowledged() {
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

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"live", b"mic"])),
            ),
        )
        .expect("REQUEST_UPDATE を送信できること");
    let (update_stream_id, update) = take_send_on_stream(&mut client);
    assert_eq!(update_stream_id, rid, "元の request stream に送ること");
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受理できること");

    let (ack_stream_id, ack) = take_send_on_stream(&mut server);
    assert_eq!(ack_stream_id, rid, "元の request stream に応答すること");
    match &ack {
        ControlMessage::RequestOk(ok) => {
            assert!(ok.parameters.is_empty(), "更新応答はパラメータなしでよい");
            assert!(
                ok.track_properties.is_empty(),
                "namespace request の OK は Track Properties を持たない"
            );
        }
        other => panic!("REQUEST_UPDATE_OK が送出されること: {other:?}"),
    }
    client
        .recv_stream_message(rid, ack)
        .expect("REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("購読が登録されていること")
            .state,
        NamespaceRequestState::Established,
        "更新応答後も Established のままであること"
    );
}

/// SUBSCRIBE_TRACKS の REQUEST_UPDATE で PAUSED を受理すること
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) の "SUBSCRIBE_TRACKS:
/// AUTHORIZATION_TOKEN, PAUSED, TRACK_PROPERTY_FILTER, TRACK_NAMESPACE_PREFIX"。
#[test]
fn request_update_for_subscribe_tracks_accepts_paused() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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
        .expect("SUBSCRIBE_TRACKS の REQUEST_UPDATE に PAUSED を載せられること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("PAUSED 付き REQUEST_UPDATE を受理できること");
    assert_eq!(
        server
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .parameters
            .paused(),
        Some(1),
        "PAUSED が今後の PUBLISH 用の初期状態へ反映されること"
    );
    let (_, ack) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ack)
        .expect("REQUEST_UPDATE_OK を受理できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"live"]),
        "prefix を変更しない更新の OK では track_namespace が変わらないこと"
    );
}

/// SUBSCRIBE_TRACKS の REQUEST_UPDATE で TRACK_PROPERTY_FILTER を受理すること
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) の SUBSCRIBE_TRACKS 許可集合。
/// Range Filter であるため、peer が MAX_FILTER_RANGES を宣言したセッションで検証する。
#[test]
fn request_update_for_subscribe_tracks_accepts_track_property_filter() {
    let (mut client, mut server) = establish_pair_with_options(
        opts_with(shiguredo_moqt::parameter::SETUP_OPTION_MAX_FILTER_RANGES, 1),
        opts_with(shiguredo_moqt::parameter::SETUP_OPTION_MAX_FILTER_RANGES, 1),
    );
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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
                PARAM_TRACK_PROPERTY_FILTER,
                MessageParameterValue::LengthPrefixed(Vec::new()),
            ),
        )
        .expect("TRACK_PROPERTY_FILTER 付き更新を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("TRACK_PROPERTY_FILTER 付き更新を受理できること");
    let (_, ack) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ack)
        .expect("REQUEST_UPDATE_OK を受理できること");
}

/// PUBLISH_NAMESPACE の REQUEST_UPDATE で AUTHORIZATION_TOKEN を受理すること
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) の "PUBLISH_NAMESPACE:
/// AUTHORIZATION_TOKEN"。publisher が認可トークンを更新する経路である。
#[test]
fn request_update_for_publish_namespace_accepts_authorization_token() {
    let (mut client, mut server) = establish_pair();
    let rid = server
        .send_publish_namespace(ns(&[b"live"]), MessageParameters::new())
        .expect("PUBLISH_NAMESPACE を送信できること");
    let (_, message) = take_send_request(&mut server);
    client
        .recv_request(message)
        .expect("PUBLISH_NAMESPACE を受理できること");
    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("PUBLISH_NAMESPACE_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, ok)
        .expect("PUBLISH_NAMESPACE_OK を受理できること");
    assert_eq!(
        server
            .publish_namespace_request(rid)
            .expect("告知が登録されていること")
            .state,
        NamespaceRequestState::Established
    );

    server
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
        .expect("PUBLISH_NAMESPACE の REQUEST_UPDATE に AUTHORIZATION_TOKEN を載せられること");
    let (_, update) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, update)
        .expect("AUTHORIZATION_TOKEN 付き REQUEST_UPDATE を受理できること");
    assert_eq!(
        client
            .publish_namespace_request(rid)
            .expect("告知が登録されていること")
            .state,
        NamespaceRequestState::Established
    );
    let (_, ack) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, ack)
        .expect("REQUEST_UPDATE_OK を受理できること");
}

/// namespace 系 request の REQUEST_UPDATE_OK が LARGEST_OBJECT を受理すること
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK) の "REQUEST_UPDATE_OK: EXPIRES,
/// LARGEST_OBJECT"。初回応答の EXPIRES だけを許可する集合とは区別する。
#[test]
fn namespace_update_ok_accepts_largest_object() {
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

    client
        .send_request_update(
            rid,
            params_with(
                PARAM_TRACK_NAMESPACE_PREFIX,
                MessageParameterValue::TrackNamespacePrefix(ns(&[b"live", b"mic"])),
            ),
        )
        .expect("REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受理できること");

    let mut ok_parameters = MessageParameters::new();
    ok_parameters.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 1,
            object: 2,
        },
    });
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: ok_parameters,
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("REQUEST_UPDATE_OK の LARGEST_OBJECT を受理できること");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "受理後もセッションが Established であること"
    );
}

/// namespace 系 request の REQUEST_UPDATE で予約名前空間を拒否すること
///
/// draft-ietf-moq-transport-23 §2.4.3 (Reserved Namespaces): `.` 単独への request は
/// DOES_NOT_EXIST で拒否する。REQUEST_UPDATE の失敗時は bidi stream を閉じる (§9.5.1) が、
/// セッション全体は閉じない。
#[test]
fn namespace_update_to_reserved_prefix_is_rejected_without_closing_session() {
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

    // 送信 API は予約名前空間への更新をローカルで拒否するため、wire メッセージを直接作る。
    // request_id は peer (client) が採番する次の偶数値 2 とする。
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_TRACK_NAMESPACE_PREFIX,
        value: MessageParameterValue::TrackNamespacePrefix(ns(&[b"."])),
    });
    server
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: 2,
                parameters,
            }),
        )
        .expect("予約名前空間への更新はセッションを閉じず REQUEST_ERROR にする");
    assert_eq!(
        server.state(),
        SessionState::Established,
        "セッションは Established のままであること"
    );
    let (_, error, fin) = take_send_on_stream_with_fin(&mut server);
    match error {
        ControlMessage::RequestError(error) => {
            assert_eq!(
                error.error_code, REQUEST_DOES_NOT_EXIST,
                "予約名前空間は DOES_NOT_EXIST で拒否すること"
            );
        }
        other => panic!("REQUEST_ERROR が送出されること: {other:?}"),
    }
    assert!(fin, "REQUEST_UPDATE の失敗では bidi stream を閉じること");
}

/// namespace 系 REQUEST_UPDATE_OK の受信で CONTROL_MESSAGE_TIMEOUT が解除されること
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE): 更新は応答を受けるまで outstanding で
/// あり、応答受信後は制御メッセージ応答待ちタイマーを残してはならない。
#[test]
fn namespace_update_response_clears_control_message_deadline() {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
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

    // 更新の応答待ちにだけタイマーを掛ける。初期応答は既に受信済みで解除されている。
    client.set_control_message_timeout_ms(Some(10));
    client
        .send_request_update(
            rid,
            params_with(PARAM_PAUSED, MessageParameterValue::Uint8(1)),
        )
        .expect("REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("REQUEST_UPDATE を受理できること");
    let (_, ack) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ack)
        .expect("REQUEST_UPDATE_OK を受理できること");

    client.tick(1000);
    assert_eq!(
        client.state(),
        SessionState::Established,
        "応答済みの更新の期限でセッションを閉じないこと"
    );
}

/// INCLUDE_PROPERTIES=0 でも resulting PUBLISH に MSF_COMPRESSION を残す
///
/// draft-ietf-moq-msf-02 §12.1.1 は PUBLISH に MSF_COMPRESSION を含めることを MUST と
/// するため、SUBSCRIBE_TRACKS の INCLUDE_PROPERTIES=0 による空化よりも優先する。
#[test]
fn subscribe_tracks_include_properties_zero_keeps_publish_msf_compression() {
    use shiguredo_moqt::msf::MsfCompression;
    use shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION;

    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_subscribe_tracks(
            ns(&[b"live"]),
            params_with(PARAM_INCLUDE_PROPERTIES, MessageParameterValue::Uint8(0)),
        )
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

    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    properties.push(TrackProperty {
        prop_type: 0x02, // OBJECT_DELIVERY_TIMEOUT
        value: TrackPropertyValue::VarInt(1000),
    });
    let publish_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            10,
            params_with(
                PARAM_SUBSCRIBE_TRACKS_ID,
                MessageParameterValue::VarInt(rid),
            ),
            properties,
        )
        .expect("PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut server);
    client
        .recv_request(publish)
        .expect("PUBLISH を受理できること");
    let subscription = client
        .subscription(publish_rid)
        .expect("購読が登録されていること");
    assert_eq!(
        subscription
            .peer_msf_compression()
            .expect("値 1 はサポートされる"),
        Some(MsfCompression::Gzip),
        "MSF_COMPRESSION は INCLUDE_PROPERTIES=0 でも保持されること"
    );
    assert_eq!(
        subscription.peer_track_properties.find_varint(0x02),
        None,
        "MSF_COMPRESSION 以外の Track Property は空化されること"
    ); // 受信側が PUBLISH_OK を返し、送信側で Object Property の MSF_COMPRESSION との
    // 併用を拒否できるようにする。
    client
        .send_request_ok(
            publish_rid,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("PUBLISH_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(publish_rid, ok_msg)
        .expect("PUBLISH_OK を受理できること");
    let stream = DataStreamId(901);
    let header = shiguredo_moqt::stream::subgroup::SubgroupHeader {
        track_alias: 10,
        group_id: 0,
        subgroup_id: shiguredo_moqt::stream::subgroup::SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream, publish_rid, &header)
        .expect("PUBLISH の subgroup を開けること");
    let mut object_properties = shiguredo_moqt::object_properties::ObjectProperties::new();
    object_properties.push(shiguredo_moqt::object_properties::ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: shiguredo_moqt::object_properties::ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("Object Properties を encode できること");
    let err = server
        .send_subgroup_object(stream, 0, Some(&encoded))
        .expect_err("Track Property と Object Property の MSF_COMPRESSION 併用は拒否されること");
    assert!(
        matches!(
            err,
            shiguredo_moqt::session::types::SendRequestError::Session(ref e)
                if e.reason == "track and object MSF_COMPRESSION are both set"
        ),
        "併用を拒否する既存エラーが返ること: {err:?}"
    );
}

/// NAMESPACE 受信エラー時に受信状態とイベントが変化しないことを確認する
fn assert_namespace_receive_error(
    client: &mut Session,
    rid: u64,
    suffix: TrackNamespace,
    expected: u64,
) {
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::Namespace(Namespace {
                track_namespace_suffix: suffix,
                parameters: MessageParameters::new(),
            }),
        )
        .expect_err("NAMESPACE の長さまたは構造エラーが返ること");
    assert_eq!(err.code, expected);
    assert!(
        !drain_events(client)
            .iter()
            .any(|event| matches!(event, SessionEvent::NamespaceReceived { .. })),
        "受信エラー時に NamespaceReceived を発行しないこと"
    );
    assert!(
        client
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .received_namespaces
            .is_empty(),
        "受信エラー時に received_namespaces を更新しないこと"
    );
}

/// NAMESPACE_DONE 受信エラー時に既存の受信状態を保持しイベントを発行しない
fn assert_namespace_done_receive_error(
    client: &mut Session,
    rid: u64,
    valid_suffix: TrackNamespace,
    invalid_suffix: TrackNamespace,
    expected: u64,
) {
    client
        .recv_stream_message(
            rid,
            ControlMessage::Namespace(Namespace {
                track_namespace_suffix: valid_suffix.clone(),
                parameters: MessageParameters::new(),
            }),
        )
        .expect("対応する NAMESPACE を先に受理できること");
    let registered = client
        .namespace_subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .received_namespaces
        .clone();
    assert_eq!(registered.len(), 1);
    let _ = drain_events(client);
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::NamespaceDone(NamespaceDone {
                track_namespace_suffix: invalid_suffix,
            }),
        )
        .expect_err("NAMESPACE_DONE の長さまたは構造エラーが返ること");
    assert_eq!(err.code, expected);
    assert!(
        !drain_events(client)
            .iter()
            .any(|event| matches!(event, SessionEvent::NamespaceDoneReceived { .. })),
        "受信エラー時に NamespaceDoneReceived を発行しないこと"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .received_namespaces,
        registered,
        "受信エラー時に既存の受信済み namespace を保持すること"
    );
}

/// NAMESPACE 受信で合成後の長さとフィールド数の優先順位を守る
#[test]
fn namespace_receive_rejects_combined_length_with_field_priority() {
    // 4,096 バイト超過だけのケース
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(1, 4095));
    assert_namespace_receive_error(
        &mut client,
        rid,
        ns(&[b"xx"]),
        SESSION_FIELD_LENGTH_EXCEEDED,
    );

    // 33 フィールドかつ 4,096 バイト超では長さ超過を優先する
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(32, 4096));
    assert_namespace_receive_error(&mut client, rid, ns(&[b"x"]), SESSION_FIELD_LENGTH_EXCEEDED);

    // 33 フィールドだが 4,096 バイト以下なら構造エラー
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(32, 32));
    assert_namespace_receive_error(
        &mut client,
        rid,
        ns(&[b"x"]),
        SESSION_INVALID_TRACK_NAMESPACE,
    );
}

/// NAMESPACE 受信で 4,096 バイトちょうどは受理する
#[test]
fn namespace_receive_accepts_combined_length_boundary() {
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(1, 4095));
    client
        .recv_stream_message(
            rid,
            ControlMessage::Namespace(Namespace {
                track_namespace_suffix: ns(&[b"a"]),
                parameters: MessageParameters::new(),
            }),
        )
        .expect("合成後 4,096 バイトちょうどは受理すること");
    assert!(
        drain_events(&mut client)
            .iter()
            .any(|event| matches!(event, SessionEvent::NamespaceReceived { .. })),
        "受理時に NamespaceReceived を発行すること"
    );
    assert_eq!(
        client
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .received_namespaces
            .len(),
        1
    );
}

/// NAMESPACE_DONE 受信でも合成後の長さとフィールド数の優先順位を守る
#[test]
fn namespace_done_receive_rejects_combined_length_with_field_priority() {
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(1, 4095));
    assert_namespace_done_receive_error(
        &mut client,
        rid,
        ns(&[b"a"]),
        ns(&[b"xx"]),
        SESSION_FIELD_LENGTH_EXCEEDED,
    );

    // 32 フィールド 4,096 バイトの prefix に空 suffix を受信し、33 フィールドかつ
    // 4,097 バイトの NAMESPACE_DONE を拒否する。
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(32, 4096));
    assert_namespace_done_receive_error(
        &mut client,
        rid,
        ns(&[]),
        ns(&[b"x"]),
        SESSION_FIELD_LENGTH_EXCEEDED,
    );

    // 31 フィールドの prefix に 1 フィールドの NAMESPACE、続けて 2 フィールドの
    // NAMESPACE_DONE を受信し、33 フィールドの構造エラーを返す。
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(31, 31));
    assert_namespace_done_receive_error(
        &mut client,
        rid,
        ns(&[b"a"]),
        ns(&[b"x", b"y"]),
        SESSION_INVALID_TRACK_NAMESPACE,
    );
}

/// NAMESPACE_DONE 受信で 4,096 バイトちょうどは受理する
#[test]
fn namespace_done_receive_accepts_combined_length_boundary() {
    let (mut client, _server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(1, 4095));
    client
        .recv_stream_message(
            rid,
            ControlMessage::Namespace(Namespace {
                track_namespace_suffix: ns(&[b"a"]),
                parameters: MessageParameters::new(),
            }),
        )
        .expect("対応する NAMESPACE を受理できること");
    let _ = drain_events(&mut client);
    client
        .recv_stream_message(
            rid,
            ControlMessage::NamespaceDone(NamespaceDone {
                track_namespace_suffix: ns(&[b"a"]),
            }),
        )
        .expect("合成後 4,096 バイトちょうどの NAMESPACE_DONE は受理すること");
    assert!(
        drain_events(&mut client)
            .iter()
            .any(|event| matches!(event, SessionEvent::NamespaceDoneReceived { .. })),
        "受理時に NamespaceDoneReceived を発行すること"
    );
    assert!(
        client
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .received_namespaces
            .is_empty()
    );
}

/// NAMESPACE の送信で長さエラー時に状態とイベントを変更しない
#[test]
fn send_namespace_rejects_combined_length_without_state_change() {
    let (mut _client, mut server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(1, 4095));
    let err = server
        .send_namespace(rid, ns(&[b"xx"]), MessageParameters::new())
        .expect_err("合成後 4,097 バイトは送信できないこと");
    assert_eq!(err.code, SESSION_FIELD_LENGTH_EXCEEDED);
    assert!(
        server
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .sent_suffixes
            .is_empty(),
        "失敗時に sent_suffixes を更新しないこと"
    );
    assert!(
        server.poll_event().is_none(),
        "失敗時にイベントを発行しないこと"
    );

    let (mut _client, mut server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(32, 32));
    let err = server
        .send_namespace(rid, ns(&[b"x"]), MessageParameters::new())
        .expect_err("33 フィールドは送信できないこと");
    assert_eq!(err.code, SESSION_INVALID_TRACK_NAMESPACE);
    assert!(
        server
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .sent_suffixes
            .is_empty()
    );
    assert!(server.poll_event().is_none());

    // 33 フィールドかつ 4,097 バイトでは長さ超過を優先する
    let (mut _client, mut server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(32, 4096));
    let err = server
        .send_namespace(rid, ns(&[b"x"]), MessageParameters::new())
        .expect_err("33 フィールドでも 4,097 バイトは送信できないこと");
    assert_eq!(err.code, SESSION_FIELD_LENGTH_EXCEEDED);
    assert!(
        server
            .namespace_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .sent_suffixes
            .is_empty()
    );
    assert!(server.poll_event().is_none());

    // 4,096 バイトちょうどは受理する
    let (mut _client, mut server, rid) =
        establish_established_subscribe_namespace(fields_with_total_length(1, 4095));
    server
        .send_namespace(rid, ns(&[b"x"]), MessageParameters::new())
        .expect("4,096 バイトちょうどは送信できること");
    let (_, message) = take_send_on_stream(&mut server);
    assert!(matches!(message, ControlMessage::Namespace(_)));
}

/// PUBLISH_SKIPPED 受信で Full Track Name の長さとフィールド数の優先順位を守る
#[test]
fn publish_skipped_receive_rejects_full_track_name_with_priority() {
    // 33 フィールドかつ Full Track Name 4,097 バイト
    let (mut client, _server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(32, 32));
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::PublishSkipped(PublishSkipped {
                track_namespace_suffix: ns(&[b"x"]),
                track_name: vec![b'a'; 4064],
            }),
        )
        .expect_err("33 フィールドでも Full Track Name 4,097 バイトは拒否すること");
    assert_eq!(err.code, SESSION_FIELD_LENGTH_EXCEEDED);
    let events = drain_events(&mut client);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::PublishSkippedReceived { .. })),
        "受信エラー時に PublishSkippedReceived を発行しないこと"
    );
    assert!(
        client
            .track_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .received_skipped
            .is_empty()
    );

    // 33 フィールドかつ Full Track Name が 4,096 バイト以下
    let (mut client, _server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(32, 32));
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::PublishSkipped(PublishSkipped {
                track_namespace_suffix: ns(&[b"x"]),
                track_name: vec![b'a'; 1],
            }),
        )
        .expect_err("33 フィールドは拒否すること");
    assert_eq!(err.code, SESSION_INVALID_TRACK_NAMESPACE);

    // namespace は 4,096 バイトで Full Track Name が 4,097 バイトの場合も長さ超過
    let (mut client, _server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(1, 4095));
    let err = client
        .recv_stream_message(
            rid,
            ControlMessage::PublishSkipped(PublishSkipped {
                track_namespace_suffix: ns(&[b"x"]),
                track_name: vec![b'a'; 1],
            }),
        )
        .expect_err("Full Track Name 4,097 バイトは拒否すること");
    assert_eq!(err.code, SESSION_FIELD_LENGTH_EXCEEDED);

    // 4,096 バイトちょうどは受理する
    let (mut client, _server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(1, 4094));
    client
        .recv_stream_message(
            rid,
            ControlMessage::PublishSkipped(PublishSkipped {
                track_namespace_suffix: ns(&[b"x"]),
                track_name: vec![b'a'; 1],
            }),
        )
        .expect("Full Track Name 4,096 バイトちょうどは受理すること");
    let events = drain_events(&mut client);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::PublishSkippedReceived { .. })),
        "受理時に PublishSkippedReceived を発行すること"
    );
}

/// PUBLISH_SKIPPED の送信で長さエラー時に状態とイベントを変更しない
#[test]
fn send_publish_skipped_rejects_full_track_name_without_state_change() {
    // 33 フィールドかつ Full Track Name 4,097 バイト
    let (mut _client, mut server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(32, 32));
    let err = server
        .send_publish_skipped(rid, ns(&[b"x"]), vec![b'a'; 4064])
        .expect_err("33 フィールドでも Full Track Name 4,097 バイトは送信できないこと");
    assert_eq!(err.code, SESSION_FIELD_LENGTH_EXCEEDED);
    assert!(
        server
            .track_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .sent_skipped
            .is_empty()
    );
    assert!(
        server.poll_event().is_none(),
        "失敗時にイベントを発行しないこと"
    );

    // 33 フィールドかつ Full Track Name が 4,096 バイト以下
    let (mut _client, mut server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(32, 32));
    let err = server
        .send_publish_skipped(rid, ns(&[b"x"]), vec![b'a'; 1])
        .expect_err("33 フィールドは送信できないこと");
    assert_eq!(err.code, SESSION_INVALID_TRACK_NAMESPACE);
    assert!(
        server
            .track_subscription(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .sent_skipped
            .is_empty()
    );
    assert!(server.poll_event().is_none());

    // 4,096 バイトちょうどは受理する
    let (mut _client, mut server, rid) =
        establish_established_subscribe_tracks(fields_with_total_length(1, 4094));
    server
        .send_publish_skipped(rid, ns(&[b"x"]), vec![b'a'; 1])
        .expect("Full Track Name 4,096 バイトちょうどは送信できること");
    let (_, message) = take_send_on_stream(&mut server);
    assert!(matches!(message, ControlMessage::PublishSkipped(_)));
}

/// SUBSCRIBE_TRACKS の TRACK_PROPERTY_FILTER を通過しない PUBLISH は送信しない
#[test]
fn send_publish_rejects_track_property_filter_mismatch() {
    use shiguredo_moqt::session::types::SendRequestError;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let err = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            track_properties_with_type2(5),
        )
        .expect_err("TRACK_PROPERTY_FILTER を満たさない PUBLISH は送信できないこと");
    assert!(matches!(err, SendRequestError::LocalFilterMismatch));
    assert!(
        server.poll_event().is_none(),
        "フィルタ不通過ではイベントを発行しないこと"
    );
    assert!(
        server
            .track_subscription(rid)
            .expect("SUBSCRIBE_TRACKS が存在すること")
            .sent_published
            .is_empty(),
        "フィルタ不通過では sent_published を更新しないこと"
    );
}

/// SUBSCRIBE_TRACKS の TRACK_PROPERTY_FILTER を通過する PUBLISH は送出する
#[test]
fn send_publish_accepts_track_property_filter_match() {
    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let pub_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            track_properties_with_type2(1),
        )
        .expect("TRACK_PROPERTY_FILTER を満たす PUBLISH は送信できること");
    let events = drain_events(&mut server);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::SendRequest { request_id, .. } if *request_id == pub_rid)),
        "通過した PUBLISH の SendRequest を発行すること"
    );
    assert!(
        server
            .track_subscription(rid)
            .expect("SUBSCRIBE_TRACKS が存在すること")
            .sent_published
            .contains(&(ns(&[b"live"]).fields().to_vec(), b"cam".to_vec())),
        "通過した PUBLISH を sent_published に記録すること"
    );
}

/// INCLUDE_PROPERTIES=0 でも空化前の Track Properties でフィルタを評価する
#[test]
fn send_publish_filter_uses_track_properties_before_include_properties_zero() {
    use shiguredo_moqt::session::types::SendRequestError;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(Some(0)));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    // 空化前の値 0 はフィルタ (0..=1) を満たす
    server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params.clone(),
            track_properties_with_type2(0),
        )
        .expect("空化前の Track Properties がフィルタを満たせば送出できること");

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(Some(0)));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let err = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            track_properties_with_type2(5),
        )
        .expect_err("空化前の値がフィルタを満たさなければ送出しないこと");
    assert!(matches!(err, SendRequestError::LocalFilterMismatch));
}

/// 接続検証の違反は TRACK_PROPERTY_FILTER の不通過に置き換わらない
#[test]
fn send_publish_protocol_violation_precedes_track_property_filter() {
    use shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let first_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"ok".to_vec(),
            1,
            params.clone(),
            track_properties_with_type2(1),
        )
        .expect("フィルタを満たす最初の PUBLISH は送信できること");
    let _ = drain_events(&mut server);
    let err = server
        .send_publish(
            ns(&[b"other"]),
            b"bad".to_vec(),
            2,
            params,
            track_properties_with_type2(5),
        )
        .expect_err("prefix が一致しない PUBLISH は送信できないこと");
    assert_eq!(
        err.as_session_error()
            .expect("SessionError が返ること")
            .code,
        SESSION_PROTOCOL_VIOLATION,
        "接続検証の違反は LocalFilterMismatch に置き換わらないこと"
    );
    let events = drain_events(&mut server);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::SendRequest { .. })),
        "接続違反では PUBLISH の送信イベントを発行しないこと"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::CloseSession(e) if e.code == SESSION_PROTOCOL_VIOLATION)),
        "接続違反では SESSION_PROTOCOL_VIOLATION でセッションを閉じること"
    );
    assert!(
        server.subscription(first_rid + 2).is_none(),
        "接続違反では次の Request ID の subscription を作らないこと"
    );
    let sent = &server
        .track_subscription(rid)
        .expect("SUBSCRIBE_TRACKS が存在すること")
        .sent_published;
    assert!(sent.contains(&(ns(&[b"live"]).fields().to_vec(), b"ok".to_vec())));
    assert!(!sent.contains(&(ns(&[b"other"]).fields().to_vec(), b"bad".to_vec())));
}

/// PUBLISH_SKIPPED 後の PUBLISH 違反はフィルタ不通過より優先する
#[test]
fn send_publish_after_skipped_violation_precedes_track_property_filter() {
    use shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let first_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"ok".to_vec(),
            1,
            params.clone(),
            track_properties_with_type2(1),
        )
        .expect("フィルタを満たす最初の PUBLISH は送信できること");
    let _ = drain_events(&mut server);
    server
        .send_publish_skipped(rid, ns(&[]), b"bad".to_vec())
        .expect("PUBLISH_SKIPPED を送信できること");
    let _ = drain_events(&mut server);
    let err = server
        .send_publish(
            ns(&[b"live"]),
            b"bad".to_vec(),
            2,
            params,
            track_properties_with_type2(5),
        )
        .expect_err("PUBLISH_SKIPPED 後の PUBLISH は拒否されること");
    assert_eq!(
        err.as_session_error()
            .expect("SessionError が返ること")
            .code,
        SESSION_PROTOCOL_VIOLATION
    );
    let events = drain_events(&mut server);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::SendRequest { .. })),
        "PUBLISH_SKIPPED 後の違反では PUBLISH を発行しないこと"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::CloseSession(e) if e.code == SESSION_PROTOCOL_VIOLATION)),
        "PUBLISH_SKIPPED 後の違反では SESSION_PROTOCOL_VIOLATION でセッションを閉じること"
    );
    assert!(
        server.subscription(first_rid + 2).is_none(),
        "PUBLISH_SKIPPED 後の違反では次の Request ID の subscription を作らないこと"
    );
    let sent = &server
        .track_subscription(rid)
        .expect("SUBSCRIBE_TRACKS が存在すること")
        .sent_published;
    assert!(sent.contains(&(ns(&[b"live"]).fields().to_vec(), b"ok".to_vec())));
    assert!(!sent.contains(&(ns(&[b"live"]).fields().to_vec(), b"bad".to_vec())));
}

/// 重複 PUBLISH の違反はフィルタ不通過より優先する
#[test]
fn send_publish_duplicate_violation_precedes_track_property_filter() {
    use shiguredo_moqt::error::SESSION_PROTOCOL_VIOLATION;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let first_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params.clone(),
            track_properties_with_type2(1),
        )
        .expect("1 回目の PUBLISH は通過すること");
    let _ = drain_events(&mut server);
    let err = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            2,
            params,
            track_properties_with_type2(5),
        )
        .expect_err("同じ Track の重複 PUBLISH は拒否されること");
    assert_eq!(
        err.as_session_error()
            .expect("SessionError が返ること")
            .code,
        SESSION_PROTOCOL_VIOLATION
    );
    assert!(
        !drain_events(&mut server)
            .iter()
            .any(|event| matches!(event, SessionEvent::SendRequest { .. })),
        "重複 PUBLISH の違反では PUBLISH を発行しないこと"
    );
    assert_eq!(
        server
            .track_subscription(rid)
            .expect("SUBSCRIBE_TRACKS が存在すること")
            .sent_published
            .len(),
        1,
        "重複 PUBLISH の違反では sent_published を増やさないこと"
    );
    assert!(
        server.subscription(first_rid + 2).is_none(),
        "重複 PUBLISH の違反では次の Request ID の subscription を作らないこと"
    );
}

/// 自側が Subscriber の TrackSubscription ではフィルタを適用しない
#[test]
fn send_publish_for_subscriber_track_subscription_skips_track_property_filter() {
    let (mut client, mut server) =
        establish_pair_with_options(max_filter_options(), SetupOptions::new());
    let rid = server
        .send_subscribe_tracks(ns(&[b"live"]), track_property_filter_params(None))
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut server);
    client
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");
    assert_eq!(
        server
            .track_subscription(rid)
            .expect("TrackSubscription が存在すること")
            .my_role,
        TrackRole::Subscriber
    );
    let _ = drain_events(&mut server);

    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let pub_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            track_properties_with_type2(5),
        )
        .expect("Subscriber の TrackSubscription にフィルタを適用しないこと");
    let events = drain_events(&mut server);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::SendRequest { request_id, message } if *request_id == pub_rid
                && matches!(message, ControlMessage::Publish(_))
        )),
        "Subscriber の TrackSubscription でも通常の PUBLISH を送出すること"
    );
}

/// Track Properties の検証違反はフィルタ不通過より優先する
#[test]
fn send_publish_invalid_track_properties_precedes_track_property_filter() {
    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let mut props = TrackProperties::new();
    props.push(TrackProperty {
        prop_type: 0x02,
        value: TrackPropertyValue::VarInt(5),
    });
    props.push(TrackProperty {
        prop_type: 0x02,
        value: TrackPropertyValue::VarInt(6),
    });
    let err = server
        .send_publish(ns(&[b"live"]), b"cam".to_vec(), 1, params, props)
        .expect_err("Track Properties の検証違反は拒否されること");
    assert!(
        err.as_session_error().is_some(),
        "フィルタ不通過ではなく Track Properties の検証エラーを返すこと: {err:?}"
    );
}

/// 不正な PAUSED は TRACK_PROPERTY_FILTER の不通過より先に拒否する
#[test]
fn send_publish_invalid_paused_precedes_track_property_filter() {
    use shiguredo_moqt::error::SESSION_INVALID_PARAMETER;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let mut params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(2),
    });
    let err = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            track_properties_with_type2(5),
        )
        .expect_err("不正な PAUSED は拒否されること");
    assert_eq!(
        err.as_session_error()
            .expect("SessionError が返ること")
            .code,
        SESSION_INVALID_PARAMETER
    );
}

/// Track Properties の不正は接続違反より先に拒否する
#[test]
fn send_publish_invalid_track_properties_precedes_connection_violation() {
    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let mut props = TrackProperties::new();
    props.push(TrackProperty {
        prop_type: 0x02,
        value: TrackPropertyValue::VarInt(5),
    });
    props.push(TrackProperty {
        prop_type: 0x02,
        value: TrackPropertyValue::VarInt(6),
    });
    let err = server
        .send_publish(ns(&[b"other"]), b"cam".to_vec(), 1, params, props)
        .expect_err("Track Properties の不正は拒否されること");
    assert_eq!(
        err.as_session_error()
            .expect("SessionError が返ること")
            .reason,
        "invalid track properties in PUBLISH",
        "接続違反より Track Properties の検証を先に返すこと"
    );
}

/// フィルタ不通過では Request ID、subscription、Track Alias を消費しない
#[test]
fn send_publish_filter_mismatch_keeps_request_id_and_alias_state() {
    use shiguredo_moqt::session::types::SendRequestError;

    let (_client, mut server, rid) =
        establish_publisher_subscribe_tracks(track_property_filter_params(None));
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let first_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"ok".to_vec(),
            1,
            params.clone(),
            track_properties_with_type2(1),
        )
        .expect("フィルタを満たす最初の PUBLISH は送信できること");
    let _ = drain_events(&mut server);

    let err = server
        .send_publish(
            ns(&[b"live"]),
            b"bad".to_vec(),
            2,
            params.clone(),
            track_properties_with_type2(5),
        )
        .expect_err("フィルタを満たさない PUBLISH は送信できないこと");
    assert!(matches!(err, SendRequestError::LocalFilterMismatch));
    assert!(
        server.subscription(first_rid + 2).is_none(),
        "フィルタ不通過では次の Request ID の subscription を作らないこと"
    );
    assert!(
        !server
            .track_subscription(rid)
            .expect("SUBSCRIBE_TRACKS が存在すること")
            .sent_published
            .contains(&(ns(&[b"live"]).fields().to_vec(), b"bad".to_vec())),
        "フィルタ不通過の Track を sent_published に記録しないこと"
    );
    assert!(
        server.poll_event().is_none(),
        "フィルタ不通過ではイベントを発行しないこと"
    );

    // 同じ Track Alias 2 を再利用できることと、Request ID が消費されていないこと
    let next_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"after".to_vec(),
            2,
            params,
            track_properties_with_type2(0),
        )
        .expect("失敗後に同じ Track Alias と次の Request ID を使えること");
    assert_eq!(
        next_rid,
        first_rid + 2,
        "フィルタ不通過で Request ID を消費しないこと"
    );
}

/// SUBSCRIBE_TRACKS 由来の PUBLISH は初期 timeout と Range Filters を引き継ぐ
#[test]
fn subscribe_tracks_publish_inherits_initial_parameters() {
    use shiguredo_moqt::message_parameter::{
        LocationFilter, PARAM_LOCATION_FILTER, PARAM_OBJECT_DELIVERY_TIMEOUT,
        PARAM_OBJECTID_FILTER, PARAM_SUBGROUP_DELIVERY_TIMEOUT,
    };
    use shiguredo_moqt::track_properties::{TrackProperty, TrackPropertyValue};

    let (mut client, mut server) =
        establish_pair_with_options(SetupOptions::new(), max_filter_options());
    let mut sub_params = MessageParameters::new();
    sub_params.push(MessageParameter {
        param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(200),
    });
    sub_params.push(MessageParameter {
        param_type: PARAM_SUBGROUP_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(100),
    });
    sub_params.push(range_filter(PARAM_OBJECTID_FILTER, 0, 0, 1));
    sub_params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart {
            start: Location {
                group_id: 0,
                object_id: 0,
            },
        }),
    });
    let tracks_rid = client
        .send_subscribe_tracks(ns(&[b"live"]), sub_params)
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut client);
    server
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(tracks_rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(tracks_rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    // PUBLISH の timeout は PUBLISH の値 (30) を優先し、publisher Track Property は 50 にする
    let mut pub_params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(tracks_rid),
    );
    pub_params.push(MessageParameter {
        param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(30),
    });
    let mut props = TrackProperties::new();
    props.push(TrackProperty {
        prop_type: 0x02,
        value: TrackPropertyValue::VarInt(50),
    });
    props.push(TrackProperty {
        prop_type: 0x06,
        value: TrackPropertyValue::VarInt(60),
    });
    let pub_rid = server
        .send_publish(ns(&[b"live"]), b"cam".to_vec(), 1, pub_params, props)
        .expect("SUBSCRIBE_TRACKS 由来の PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut server);
    match &publish {
        ControlMessage::Publish(p) => {
            assert_eq!(
                p.parameters.object_delivery_timeout(),
                Some(30),
                "PUBLISH の object timeout が wire に載ること"
            );
            assert_eq!(
                p.parameters.subgroup_delivery_timeout(),
                Some(100),
                "SUBSCRIBE_TRACKS の subgroup timeout が PUBLISH の wire に補われること"
            );
            assert!(
                matches!(
                    p.parameters.location_filter_update(),
                    Ok(
                        shiguredo_moqt::message_parameter::LocationFilterUpdate::Set(
                            shiguredo_moqt::message_parameter::LocationFilter::AbsoluteStart { .. }
                        )
                    )
                ),
                "SUBSCRIBE_TRACKS の LOCATION_FILTER が PUBLISH の wire に補われること"
            );
            assert!(
                p.parameters
                    .as_slice()
                    .iter()
                    .all(|param| param.param_type != PARAM_OBJECTID_FILTER),
                "Range Filters は PUBLISH の wire に載らないこと"
            );
        }
        other => panic!("PUBLISH が期待される: {other:?}"),
    }
    client
        .recv_request(publish)
        .expect("PUBLISH を受理できること");

    for (label, session) in [("publisher", &server), ("subscriber", &client)] {
        let sub = session
            .subscription(pub_rid)
            .expect("PUBLISH の subscription が存在すること");
        assert_eq!(
            sub.delivery_timeouts.subscriber_object_ms,
            Some(30),
            "{label}: PUBLISH の timeout が SUBSCRIBE_TRACKS より優先されること"
        );
        assert_eq!(
            sub.delivery_timeouts.subscriber_subgroup_ms,
            Some(100),
            "{label}: SUBSCRIBE_TRACKS の subgroup timeout を引き継ぐこと"
        );
        assert_eq!(
            sub.delivery_timeouts.effective_object_ms,
            Some(30),
            "{label}: publisher Track Property 50 と subscriber 30 の小さい方になること"
        );
        assert_eq!(
            sub.delivery_timeouts.effective_subgroup_ms,
            Some(60),
            "{label}: publisher Track Property 60 と subscriber 100 の小さい方になること"
        );
        assert_eq!(
            sub.range_filters.object_id.len(),
            1,
            "{label}: SUBSCRIBE_TRACKS の Range Filters を引き継ぐこと"
        );
        assert!(
            sub.filter.is_some(),
            "{label}: SUBSCRIBE_TRACKS の LOCATION_FILTER を引き継ぐこと"
        );
    }

    // クライアントが PUBLISH_OK を返して購読を Established にし、publisher 側の
    // 引き継いだ Range Filters が Object 送信判定に使われることを確認する。
    client
        .send_request_ok(pub_rid, MessageParameters::new(), TrackProperties::new())
        .expect("PUBLISH_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(pub_rid, ok)
        .expect("PUBLISH_OK を受理できること");
    let stream = DataStreamId(900);
    let header = shiguredo_moqt::stream::subgroup::SubgroupHeader {
        track_alias: 1,
        group_id: 0,
        subgroup_id: shiguredo_moqt::stream::subgroup::SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream, pub_rid, &header)
        .expect("PUBLISH の subgroup を開けること");
    server
        .send_subgroup_object(stream, 0, None)
        .expect("Range Filter を満たす Object 0 を送信できること");
    let err = server
        .send_subgroup_object(stream, 2, None)
        .expect_err("Range Filter を満たさない Object 2 は送信できないこと");
    assert!(
        matches!(
            err,
            shiguredo_moqt::session::types::SendRequestError::LocalFilterMismatch
        ),
        "引き継いだ Range Filter で送信が拒否されること: {err:?}"
    );
}

/// 対応する SUBSCRIBE_TRACKS がない PUBLISH は timeout と Range Filters を保持しない
#[test]
fn send_publish_without_subscribe_tracks_keeps_legacy_timeout_and_filters() {
    use shiguredo_moqt::message_parameter::PARAM_OBJECT_DELIVERY_TIMEOUT;

    let (_client, mut server) = establish_pair();
    let mut params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(999),
    );
    params.push(MessageParameter {
        param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(30),
    });
    let pub_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            TrackProperties::new(),
        )
        .expect("対応要求のない SUBSCRIBE_TRACKS_ID 付き PUBLISH は受理されること");
    let subscription = server
        .subscription(pub_rid)
        .expect("subscription が存在すること");
    assert_eq!(
        subscription.delivery_timeouts.subscriber_object_ms, None,
        "対応要求がない場合は timeout を保持しないこと"
    );
    assert!(
        subscription.range_filters.is_empty(),
        "対応要求がない場合は Range Filters を保持しないこと"
    );
}

/// 自側が Subscriber の TrackSubscription を指す PUBLISH には初期値を適用しない
#[test]
fn send_publish_for_subscriber_track_subscription_does_not_inherit_initial_parameters() {
    use shiguredo_moqt::message_parameter::{PARAM_OBJECT_DELIVERY_TIMEOUT, PARAM_OBJECTID_FILTER};

    let (mut client, mut server) =
        establish_pair_with_options(max_filter_options(), SetupOptions::new());
    let mut sub_params = MessageParameters::new();
    sub_params.push(MessageParameter {
        param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(200),
    });
    sub_params.push(range_filter(PARAM_OBJECTID_FILTER, 0, 0, 1));
    let rid = server
        .send_subscribe_tracks(ns(&[b"live"]), sub_params)
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let (_, message) = take_send_request(&mut server);
    client
        .recv_request(message)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let pub_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            TrackProperties::new(),
        )
        .expect("Subscriber の TrackSubscription を指す PUBLISH も送信できること");
    let sub = server
        .subscription(pub_rid)
        .expect("subscription が存在すること");
    assert_eq!(
        sub.delivery_timeouts.subscriber_object_ms, None,
        "role が一致しない TrackSubscription の timeout を引き継がないこと"
    );
    assert!(
        sub.range_filters.is_empty(),
        "role が一致しない TrackSubscription の Range Filters を引き継がないこと"
    );
}

/// 受信側で Publisher の TrackSubscription を指す PUBLISH には初期値を適用しない
#[test]
fn receive_publish_for_publisher_track_subscription_does_not_inherit_initial_parameters() {
    use shiguredo_moqt::message_parameter::{PARAM_OBJECT_DELIVERY_TIMEOUT, PARAM_OBJECTID_FILTER};

    let (mut client, mut server) =
        establish_pair_with_options(max_filter_options(), max_filter_options());
    let mut sub_params = MessageParameters::new();
    sub_params.push(MessageParameter {
        param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(200),
    });
    sub_params.push(range_filter(PARAM_OBJECTID_FILTER, 0, 0, 1));
    let rid = client
        .send_subscribe_tracks(ns(&[b"live"]), sub_params)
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

    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    let pub_rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            TrackProperties::new(),
        )
        .expect("PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut client);
    server
        .recv_request(publish)
        .expect("通常の PUBLISH として受理できること");
    let sub = server
        .subscription(pub_rid)
        .expect("subscription が存在すること");
    assert_eq!(
        sub.delivery_timeouts.subscriber_object_ms, None,
        "受信側で role が一致しない TrackSubscription の timeout を引き継がないこと"
    );
    assert!(
        sub.range_filters.is_empty(),
        "受信側で role が一致しない TrackSubscription の Range Filters を引き継がないこと"
    );
}

/// SUBSCRIBE_TRACKS_ID のない PUBLISH を受信しても timeout と Range Filters を保持しない
#[test]
fn receive_publish_without_subscribe_tracks_keeps_legacy_timeout_and_filters() {
    use shiguredo_moqt::message_parameter::PARAM_OBJECT_DELIVERY_TIMEOUT;

    let (mut client, mut server) = establish_pair();
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
        value: MessageParameterValue::VarInt(30),
    });
    let pub_rid = client
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params,
            TrackProperties::new(),
        )
        .expect("SUBSCRIBE_TRACKS_ID なしの PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut client);
    server
        .recv_request(publish)
        .expect("PUBLISH を受理できること");
    let sub = server
        .subscription(pub_rid)
        .expect("subscription が存在すること");
    assert_eq!(
        sub.delivery_timeouts.subscriber_object_ms, None,
        "SUBSCRIBE_TRACKS_ID がない場合は timeout を保持しないこと"
    );
    assert!(
        sub.range_filters.is_empty(),
        "SUBSCRIBE_TRACKS_ID がない場合は Range Filters を保持しないこと"
    );
}

/// MSF_COMPRESSION の Track Property を持つ PUBLISH は Object Property との併用を拒否する
#[test]
fn publish_with_msf_compression_rejects_object_property_compression() {
    use shiguredo_moqt::object_properties::{
        ObjectProperties, ObjectProperty, ObjectPropertyValue,
    };
    use shiguredo_moqt::track_properties::{
        PROP_MSF_COMPRESSION, TrackProperty, TrackPropertyValue,
    };

    let (mut client, mut server) = establish_pair();
    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(1),
    });
    let publish_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            10,
            MessageParameters::new(),
            properties,
        )
        .expect("MSF_COMPRESSION 付き PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut server);
    client
        .recv_request(publish)
        .expect("PUBLISH を受理できること");
    client
        .send_request_ok(
            publish_rid,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("PUBLISH_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(publish_rid, ok)
        .expect("PUBLISH_OK を受理できること");

    let stream = DataStreamId(902);
    let header = shiguredo_moqt::stream::subgroup::SubgroupHeader {
        track_alias: 10,
        group_id: 0,
        subgroup_id: shiguredo_moqt::stream::subgroup::SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream, publish_rid, &header)
        .expect("PUBLISH の subgroup を開けること");
    server
        .send_subgroup_object(stream, 0, None)
        .expect("Object Property を持たない Object は送信できること");
    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("Object Properties を encode できること");
    let err = server
        .send_subgroup_object(stream, 1, Some(&encoded))
        .expect_err("MSF_COMPRESSION の併用は拒否されること");
    assert!(
        matches!(
            err,
            shiguredo_moqt::session::types::SendRequestError::Session(ref e)
                if e.reason == "track and object MSF_COMPRESSION are both set"
        ),
        "既存の併用エラーが返ること: {err:?}"
    );
}

/// MSF_COMPRESSION の Track Property がない PUBLISH では Object Property を送信できる
#[test]
fn publish_without_msf_compression_allows_object_property_compression() {
    use shiguredo_moqt::object_properties::{
        ObjectProperties, ObjectProperty, ObjectPropertyValue,
    };
    use shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION;

    let (mut client, mut server) = establish_pair();
    let publish_rid = server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            10,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("MSF_COMPRESSION なしの PUBLISH を送信できること");
    let (_, publish) = take_send_request(&mut server);
    client
        .recv_request(publish)
        .expect("PUBLISH を受理できること");
    client
        .send_request_ok(
            publish_rid,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("PUBLISH_OK を送信できること");
    let (_, ok) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(publish_rid, ok)
        .expect("PUBLISH_OK を受理できること");

    let stream = DataStreamId(903);
    let header = shiguredo_moqt::stream::subgroup::SubgroupHeader {
        track_alias: 10,
        group_id: 0,
        subgroup_id: shiguredo_moqt::stream::subgroup::SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: false,
        first_object: false,
    };
    server
        .send_subgroup_header(stream, publish_rid, &header)
        .expect("PUBLISH の subgroup を開けること");
    let mut object_properties = ObjectProperties::new();
    object_properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded = Vec::new();
    object_properties
        .encode(&mut encoded)
        .expect("Object Properties を encode できること");
    server
        .send_subgroup_object(stream, 0, Some(&encoded))
        .expect("Track Property がなければ Object Property を送信できること");
}

/// clear_subscribe_tracks_sent_published は対象 Track の送信済み記録だけを外す
///
/// 動的 Track の終了後に同じ Full Track Name を再 PUBLISH できるよう、PUBLISH と
/// PUBLISH_SKIPPED の記録を消し、要求自体と他の Track の記録は残すことを固定する。
#[test]
fn clear_subscribe_tracks_sent_published_allows_republish() {
    let (_client, mut server, rid) = establish_publisher_subscribe_tracks(MessageParameters::new());
    let params = params_with(
        PARAM_SUBSCRIBE_TRACKS_ID,
        MessageParameterValue::VarInt(rid),
    );
    server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            1,
            params.clone(),
            TrackProperties::new(),
        )
        .expect("最初の PUBLISH を送信できること");
    let _ = drain_events(&mut server);
    server
        .send_publish_skipped(rid, ns(&[]), b"stay".to_vec())
        .expect("PUBLISH_SKIPPED を送信できること");
    let _ = drain_events(&mut server);

    // 対象外の Track の記録は残り、指定した Track の記録だけが消える
    server.clear_subscribe_tracks_sent_published(ns(&[b"live"]).fields(), b"stay");
    {
        let entry = server
            .track_subscription(rid)
            .expect("SUBSCRIBE_TRACKS が存在すること");
        assert!(
            entry
                .sent_published
                .contains(&(ns(&[b"live"]).fields().to_vec(), b"cam".to_vec())),
            "対象外の Track の sent_published は残ること"
        );
        assert!(
            !entry
                .sent_skipped
                .contains(&(ns(&[b"live"]).fields().to_vec(), b"stay".to_vec())),
            "指定した Track の sent_skipped は消えること"
        );
    }

    server.clear_subscribe_tracks_sent_published(ns(&[b"live"]).fields(), b"cam");
    {
        let entry = server.track_subscription(rid).expect("要求自体は残ること");
        assert!(
            entry.sent_published.is_empty(),
            "指定した Track の sent_published は消えること"
        );
        assert!(
            entry.sent_skipped.is_empty(),
            "指定した Track の sent_skipped も消えたままであること"
        );
    }

    // 同じ Full Track Name を再 PUBLISH できる
    server
        .send_publish(
            ns(&[b"live"]),
            b"cam".to_vec(),
            2,
            params,
            TrackProperties::new(),
        )
        .expect("記録を消した後の再 PUBLISH は受理されること");
    assert!(
        server
            .track_subscription(rid)
            .expect("SUBSCRIBE_TRACKS が存在すること")
            .sent_published
            .contains(&(ns(&[b"live"]).fields().to_vec(), b"cam".to_vec())),
        "再 PUBLISH が新しい記録として残ること"
    );
}
