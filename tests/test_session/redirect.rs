//! REDIRECT Error Detail の Track Name 検証のテスト
//!
//! draft-ietf-moq-transport-23 §9.4.2.1 (REDIRECT) は、namespace-scoped request の
//! Redirect target で Track Name が空であることを求め、track-scoped request では
//! §2.4.1 (Track Naming) により 1 バイト以上を求める。request 種別を知っている
//! Session 層が、ワイヤ decode 経由と直接 API の両方で正しく検証することを確認する。

use super::*;
use shiguredo_moqt::error::{
    REQUEST_REDIRECT, SESSION_INVALID_FIELD, SESSION_MALFORMED_MESSAGE, SESSION_PROTOCOL_VIOLATION,
    SESSION_ROLE_VIOLATION, SESSION_UNEXPECTED_MESSAGE,
};
use shiguredo_moqt::message::{
    ControlMessage, ErrorDetail, ErrorDetails, ReasonPhrase, Redirect, RequestError,
};
use shiguredo_moqt::message_parameter::MessageParameters;
use shiguredo_moqt::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE;
use shiguredo_moqt::session::types::{
    FetchState, NamespaceRequestState, SessionError, SessionEvent, SessionState, SubscriptionState,
};
use shiguredo_moqt::track_properties::TrackProperties;

/// REDIRECT を返す request 種別
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestCase {
    SubscribeNamespace,
    PublishNamespace,
    SubscribeTracks,
    Subscribe,
    Publish,
    Fetch,
    TrackStatus,
}

impl RequestCase {
    const NAMESPACE_SCOPED: [Self; 3] = [
        Self::SubscribeNamespace,
        Self::PublishNamespace,
        Self::SubscribeTracks,
    ];
    const TRACK_SCOPED: [Self; 4] = [
        Self::Subscribe,
        Self::Publish,
        Self::Fetch,
        Self::TrackStatus,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::SubscribeNamespace => "SUBSCRIBE_NAMESPACE",
            Self::PublishNamespace => "PUBLISH_NAMESPACE",
            Self::SubscribeTracks => "SUBSCRIBE_TRACKS",
            Self::Subscribe => "SUBSCRIBE",
            Self::Publish => "PUBLISH",
            Self::Fetch => "FETCH",
            Self::TrackStatus => "TRACK_STATUS",
        }
    }

    fn send(self, client: &mut Session) -> u64 {
        match self {
            Self::SubscribeNamespace => client
                .send_subscribe_namespace(ns(&[b"live"]), MessageParameters::new())
                .expect("SUBSCRIBE_NAMESPACE を送信できること"),
            Self::PublishNamespace => client
                .send_publish_namespace(ns(&[b"live"]), MessageParameters::new())
                .expect("PUBLISH_NAMESPACE を送信できること"),
            Self::SubscribeTracks => client
                .send_subscribe_tracks(ns(&[b"live"]), MessageParameters::new())
                .expect("SUBSCRIBE_TRACKS を送信できること"),
            Self::Subscribe => client
                .send_subscribe(ns(&[b"live"]), b"track".to_vec(), MessageParameters::new())
                .expect("SUBSCRIBE を送信できること"),
            Self::Publish => client
                .send_publish(
                    ns(&[b"live"]),
                    b"track".to_vec(),
                    1,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .expect("PUBLISH を送信できること"),
            Self::Fetch => client
                .send_fetch(
                    ns(&[b"live"]),
                    b"track".to_vec(),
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
                .expect("FETCH を送信できること"),
            Self::TrackStatus => client
                .send_track_status(ns(&[b"live"]), b"track".to_vec(), MessageParameters::new())
                .expect("TRACK_STATUS を送信できること"),
        }
    }
}

/// REDIRECT Detail を 1 つ持つ Error Details を作る
fn redirect_details(connect_uri: &[u8], track_name: &[u8]) -> ErrorDetails {
    let mut details = ErrorDetails::new();
    details.push(ErrorDetail::Redirect(Redirect {
        connect_uri: connect_uri.to_vec(),
        track_namespace: ns(&[b"redirect"]),
        track_name: track_name.to_vec(),
    }));
    details
}

/// REDIRECT の REQUEST_ERROR メッセージを作る
fn redirect_message(track_name: &[u8]) -> ControlMessage {
    ControlMessage::RequestError(RequestError {
        error_code: REQUEST_REDIRECT,
        retry_interval: 0,
        reason: ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
        error_details: redirect_details(&[], track_name),
    })
}

/// メッセージを encode して decode し、ワイヤ経由と同じオブジェクトにする
fn through_wire(message: ControlMessage) -> ControlMessage {
    let wire = message
        .encode(DEFAULT_MAX_CONTROL_MESSAGE_SIZE)
        .expect("REDIRECT の REQUEST_ERROR を encode できること");
    let (decoded, consumed) = ControlMessage::decode(&wire).expect("decode できること");
    assert_eq!(consumed, wire.len(), "wire 全体を消費すること");
    decoded
}

/// client が開始した request を server に受理させ、client を応答待ちにする
fn start_pending_request(case: RequestCase) -> (Session, Session, u64) {
    let (mut client, mut server) = establish_pair();
    let rid = case.send(&mut client);
    let (_, request) = take_send_request(&mut client);
    server
        .recv_request(request)
        .expect("server が request を受理できること");
    (client, server, rid)
}

/// client の request を Established まで進め、server に初期応答を送らせる
fn start_established_request(case: RequestCase) -> (Session, Session, u64) {
    let (mut client, mut server, rid) = start_pending_request(case);
    match case {
        RequestCase::Subscribe => server
            .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
            .expect("SUBSCRIBE_OK を送信できること"),
        RequestCase::Fetch => server
            .send_fetch_ok(rid, MessageParameters::new(), TrackProperties::new())
            .expect("FETCH_OK を送信できること"),
        RequestCase::Publish
        | RequestCase::SubscribeNamespace
        | RequestCase::PublishNamespace
        | RequestCase::SubscribeTracks
        | RequestCase::TrackStatus => server
            .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
            .expect("REQUEST_OK を送信できること"),
    }
    let (_, response) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, response)
        .expect("client が初期応答を受理できること");
    (client, server, rid)
}

/// request を Established にして空の REQUEST_UPDATE を送り、応答待ちにする
fn start_established_update_request(case: RequestCase) -> (Session, Session, u64) {
    let (mut client, server, rid) = start_established_request(case);
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("REQUEST_UPDATE を送信できること");
    (client, server, rid)
}

/// Established の request に REQUEST_UPDATE を配送した server を返す
fn start_established_update_request_at_server(case: RequestCase) -> (Session, u64) {
    let (mut client, mut server, rid) = start_established_update_request(case);
    let (_, update) = take_send_on_stream(&mut client);
    server
        .recv_stream_message(rid, update)
        .expect("server が REQUEST_UPDATE を受理できること");
    drain_events(&mut server);
    (server, rid)
}

/// PUBLISH を Established にし、subscriber 側の server から REQUEST_UPDATE を client に届ける
fn start_established_publish_update_request_for_client() -> (Session, u64) {
    let (mut client, mut server, rid) = start_established_request(RequestCase::Publish);
    server
        .send_request_update(rid, MessageParameters::new())
        .expect("subscriber 側が PUBLISH の REQUEST_UPDATE を送信できること");
    let (_, update) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, update)
        .expect("client が REQUEST_UPDATE を受理できること");
    drain_events(&mut client);
    (client, rid)
}

/// 追跡されていない request に対して REDIRECT を届ける
fn deliver_untracked_redirect(
    client: &mut Session,
    message: ControlMessage,
) -> Result<(), SessionError> {
    client.recv_stream_message(0, message)
}

/// 初期応答待ちの request へ REDIRECT を届け、client と結果を返す
fn deliver_initial_redirect(
    case: RequestCase,
    via_wire: bool,
    track_name: &[u8],
) -> (Session, Result<(), SessionError>) {
    let (mut client, _server, rid) = start_pending_request(case);
    let message = redirect_message(track_name);
    let message = if via_wire {
        through_wire(message)
    } else {
        message
    };
    let result = client.recv_stream_message(rid, message);
    (client, result)
}

/// Established で REQUEST_UPDATE の応答待ちの request へ REDIRECT を届ける
fn deliver_update_redirect(
    case: RequestCase,
    via_wire: bool,
    track_name: &[u8],
) -> (Session, Result<(), SessionError>) {
    let (mut client, _server, rid) = start_established_update_request(case);
    let message = redirect_message(track_name);
    let message = if via_wire {
        through_wire(message)
    } else {
        message
    };
    let result = client.recv_stream_message(rid, message);
    (client, result)
}

/// namespace-scoped request では空の Track Name を受理し、空でなければ INVALID_FIELD
#[test]
fn namespace_scoped_redirect_validates_track_name() {
    for case in RequestCase::NAMESPACE_SCOPED {
        for via_wire in [false, true] {
            let (client, result) = deliver_initial_redirect(case, via_wire, &[]);
            assert!(
                result.is_ok(),
                "{} の空の Track Name の REDIRECT が受理されること (wire={via_wire}): {result:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Established,
                "{} の受理後もセッションが維持されること (wire={via_wire})",
                case.label()
            );

            let (client, result) = deliver_initial_redirect(case, via_wire, b"track");
            let error =
                result.expect_err("namespace-scoped request の非空 Track Name は拒否されること");
            assert_eq!(
                error.code,
                SESSION_INVALID_FIELD,
                "{} の非空 Track Name は INVALID_FIELD であること (wire={via_wire}): {error:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Closing,
                "{} の非空 Track Name はセッションを閉じること (wire={via_wire})",
                case.label()
            );
        }
    }
}

/// track-scoped request では空の Track Name を PROTOCOL_VIOLATION で拒否し、空でなければ受理
#[test]
fn track_scoped_redirect_validates_track_name() {
    for case in RequestCase::TRACK_SCOPED {
        for via_wire in [false, true] {
            let (client, result) = deliver_initial_redirect(case, via_wire, &[]);
            let error = result.expect_err("track-scoped request の空 Track Name は拒否されること");
            assert_eq!(
                error.code,
                SESSION_PROTOCOL_VIOLATION,
                "{} の空 Track Name は PROTOCOL_VIOLATION であること (wire={via_wire}): {error:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Closing,
                "{} の空 Track Name はセッションを閉じること (wire={via_wire})",
                case.label()
            );

            let (client, result) = deliver_initial_redirect(case, via_wire, b"track");
            assert!(
                result.is_ok(),
                "{} の非空 Track Name の REDIRECT が受理されること (wire={via_wire}): {result:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Established,
                "{} の受理後もセッションが維持されること (wire={via_wire})",
                case.label()
            );
        }
    }
}

/// Established で REQUEST_UPDATE の応答待ちの request でも Track Name を種別検証する
///
/// TRACK_STATUS は REQUEST_UPDATE を受け付けないため、初期応答待ちの上のテストで確認する。
#[test]
fn established_update_request_redirect_validates_track_name() {
    for case in RequestCase::NAMESPACE_SCOPED {
        for via_wire in [false, true] {
            let (client, result) = deliver_update_redirect(case, via_wire, &[]);
            assert!(
                result.is_ok(),
                "{} の空の Track Name の REDIRECT が受理されること (wire={via_wire}): {result:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Established,
                "{} の受理後もセッションが維持されること (wire={via_wire})",
                case.label()
            );

            let (client, result) = deliver_update_redirect(case, via_wire, b"track");
            let error =
                result.expect_err("namespace-scoped request の非空 Track Name は拒否されること");
            assert_eq!(
                error.code,
                SESSION_INVALID_FIELD,
                "{} の非空 Track Name は INVALID_FIELD であること (wire={via_wire}): {error:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Closing,
                "{} の非空 Track Name はセッションを閉じること (wire={via_wire})",
                case.label()
            );
        }
    }

    for case in RequestCase::TRACK_SCOPED {
        if case == RequestCase::TrackStatus {
            continue;
        }
        for via_wire in [false, true] {
            let (client, result) = deliver_update_redirect(case, via_wire, &[]);
            let error = result.expect_err("track-scoped request の空 Track Name は拒否されること");
            assert_eq!(
                error.code,
                SESSION_PROTOCOL_VIOLATION,
                "{} の空 Track Name は PROTOCOL_VIOLATION であること (wire={via_wire}): {error:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Closing,
                "{} の空 Track Name はセッションを閉じること (wire={via_wire})",
                case.label()
            );

            let (client, result) = deliver_update_redirect(case, via_wire, b"track");
            assert!(
                result.is_ok(),
                "{} の非空 Track Name の REDIRECT が受理されること (wire={via_wire}): {result:?}",
                case.label()
            );
            assert_eq!(
                client.state(),
                SessionState::Established,
                "{} の受理後もセッションが維持されること (wire={via_wire})",
                case.label()
            );
        }
    }
}

/// PUBLISH は publisher 側 requester が REQUEST_UPDATE を拒否する側になり、Track Name を検証する
#[test]
fn send_request_error_for_established_publish_validates_redirect_track_name() {
    let (mut client, rid) = start_established_publish_update_request_for_client();
    let error = client
        .send_request_error(
            rid,
            REQUEST_REDIRECT,
            0,
            ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
            redirect_details(&[], &[]),
        )
        .expect_err("track-scoped request の空 Track Name は送信前に拒否されること");
    assert_eq!(error.code, SESSION_PROTOCOL_VIOLATION);
    assert!(
        request_is_established(RequestCase::Publish, &client, rid),
        "PUBLISH は拒否時に状態遷移しないこと"
    );
    assert_eq!(client.state(), SessionState::Established);
    assert_no_events(&mut client);

    let (mut client, rid) = start_established_publish_update_request_for_client();
    let result = client.send_request_error(
        rid,
        REQUEST_REDIRECT,
        0,
        ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
        redirect_details(&[], b"track"),
    );
    assert!(
        result.is_ok(),
        "PUBLISH の非空 Track Name の REDIRECT を送信できること: {result:?}"
    );
    assert!(
        !request_is_established(RequestCase::Publish, &client, rid),
        "PUBLISH は REQUEST_ERROR 送信で応答済みになること"
    );
    let events = drain_events(&mut client);
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::SendOnStream {
                request_id,
                message: ControlMessage::RequestError(_),
                ..
            } if *request_id == rid
        )),
        "PUBLISH の REQUEST_ERROR が送信されること: {events:?}"
    );
}

/// 追跡されていない request の REDIRECT は必須 Detail と role を先に検証し、Track Name をスキップする
#[test]
fn untracked_redirect_checks_detail_and_role_before_unexpected() {
    // 必須 Detail の欠落は UNEXPECTED_MESSAGE より先に MALFORMED_MESSAGE になる
    let (mut client, _server) = establish_pair();
    let missing_detail = ControlMessage::RequestError(RequestError {
        error_code: REQUEST_REDIRECT,
        retry_interval: 0,
        reason: ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
        error_details: ErrorDetails::new(),
    });
    let error = deliver_untracked_redirect(&mut client, missing_detail)
        .expect_err("追跡されていない request の必須 Detail 欠落は拒否されること");
    assert_eq!(error.code, SESSION_MALFORMED_MESSAGE);

    // 追跡されていない request では Track Name を検証せず、空でも非空でも UNEXPECTED_MESSAGE
    for track_name in [b"".as_slice(), b"track".as_slice()] {
        for via_wire in [false, true] {
            let (mut client, _server) = establish_pair();
            let message = redirect_message(track_name);
            let message = if via_wire {
                through_wire(message)
            } else {
                message
            };
            let error = deliver_untracked_redirect(&mut client, message)
                .expect_err("追跡されていない request は UNEXPECTED_MESSAGE になること");
            assert_eq!(
                error.code, SESSION_UNEXPECTED_MESSAGE,
                "Track Name の検証をスキップすること (wire={via_wire})"
            );
        }
    }

    // server が追跡されていない request で非ゼロ Connect URI を受けると ROLE_VIOLATION
    for via_wire in [false, true] {
        let (_client, mut server) = establish_pair();
        let message = ControlMessage::RequestError(RequestError {
            error_code: REQUEST_REDIRECT,
            retry_interval: 0,
            reason: ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
            error_details: redirect_details(b"moqt://relay.example/", b"track"),
        });
        let message = if via_wire {
            through_wire(message)
        } else {
            message
        };
        let error = server.recv_stream_message(0, message).expect_err(
            "server が追跡されていない request で非ゼロ Connect URI を受けたら拒否すること",
        );
        assert_eq!(
            error.code, SESSION_ROLE_VIOLATION,
            "Connect URI の role 検証 (wire={via_wire})"
        );
    }
}

/// 送信側 send_request_error は request 種別に応じて REDIRECT の Track Name を検証する
#[test]
fn send_request_error_validates_redirect_track_name_by_request_type() {
    for case in RequestCase::NAMESPACE_SCOPED {
        let (_client, mut server, rid) = start_pending_request(case);
        drain_events(&mut server);
        let result = server.send_request_error(
            rid,
            REQUEST_REDIRECT,
            0,
            ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
            redirect_details(&[], &[]),
        );
        assert!(
            result.is_ok(),
            "{} の空 Track Name の REDIRECT を送信できること: {result:?}",
            case.label()
        );
        assert!(
            !request_is_pending(case, &server, rid),
            "{} は REQUEST_ERROR 送信で応答済みになること",
            case.label()
        );
        let events = drain_events(&mut server);
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionEvent::SendOnStream {
                    request_id,
                    message: ControlMessage::RequestError(_),
                    ..
                } if *request_id == rid
            )),
            "{} の REQUEST_ERROR が送信されること: {events:?}",
            case.label()
        );

        let (_client, mut server, rid) = start_pending_request(case);
        drain_events(&mut server);
        let error = server
            .send_request_error(
                rid,
                REQUEST_REDIRECT,
                0,
                ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
                redirect_details(&[], b"track"),
            )
            .expect_err("namespace-scoped request の非空 Track Name は送信前に拒否されること");
        assert_eq!(
            error.code,
            SESSION_INVALID_FIELD,
            "{} の非空 Track Name は SESSION_INVALID_FIELD であること: {error:?}",
            case.label()
        );
        assert!(
            request_is_pending(case, &server, rid),
            "{} は拒否時に状態遷移しないこと",
            case.label()
        );
        assert_eq!(
            server.state(),
            SessionState::Established,
            "{} は拒否時にセッションを維持すること",
            case.label()
        );
        assert_no_events(&mut server);
    }

    for case in RequestCase::TRACK_SCOPED {
        let (_client, mut server, rid) = start_pending_request(case);
        drain_events(&mut server);
        let error = server
            .send_request_error(
                rid,
                REQUEST_REDIRECT,
                0,
                ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
                redirect_details(&[], &[]),
            )
            .expect_err("track-scoped request の空 Track Name は送信前に拒否されること");
        assert_eq!(
            error.code,
            SESSION_PROTOCOL_VIOLATION,
            "{} の空 Track Name は SESSION_PROTOCOL_VIOLATION であること: {error:?}",
            case.label()
        );
        assert!(
            request_is_pending(case, &server, rid),
            "{} は拒否時に状態遷移しないこと",
            case.label()
        );
        assert_eq!(
            server.state(),
            SessionState::Established,
            "{} は拒否時にセッションを維持すること",
            case.label()
        );
        assert_no_events(&mut server);

        let (_client, mut server, rid) = start_pending_request(case);
        drain_events(&mut server);
        let result = server.send_request_error(
            rid,
            REQUEST_REDIRECT,
            0,
            ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
            redirect_details(&[], b"track"),
        );
        assert!(
            result.is_ok(),
            "{} の非空 Track Name の REDIRECT を送信できること: {result:?}",
            case.label()
        );
        assert!(
            !request_is_pending(case, &server, rid),
            "{} は REQUEST_ERROR 送信で応答済みになること",
            case.label()
        );
        let events = drain_events(&mut server);
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionEvent::SendOnStream {
                    request_id,
                    message: ControlMessage::RequestError(_),
                    ..
                } if *request_id == rid
            )),
            "{} の REQUEST_ERROR が送信されること: {events:?}",
            case.label()
        );
    }
}

/// Established で REQUEST_UPDATE の応答待ちの request でも送信側 Track Name 検証が働く
///
/// TRACK_STATUS は REQUEST_UPDATE を受け付けない。PUBLISH は publisher 側 requester が
/// REQUEST_ERROR を送るため、別テストで検証する。
#[test]
fn send_request_error_for_established_update_validates_redirect_track_name() {
    for case in RequestCase::NAMESPACE_SCOPED {
        let (mut server, rid) = start_established_update_request_at_server(case);
        let result = server.send_request_error(
            rid,
            REQUEST_REDIRECT,
            0,
            ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
            redirect_details(&[], &[]),
        );
        assert!(
            result.is_ok(),
            "{} の空 Track Name の REDIRECT を送信できること: {result:?}",
            case.label()
        );
        assert!(
            !request_is_established(case, &server, rid),
            "{} は REQUEST_ERROR 送信で応答済みになること",
            case.label()
        );
        let events = drain_events(&mut server);
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionEvent::SendOnStream {
                    request_id,
                    message: ControlMessage::RequestError(_),
                    ..
                } if *request_id == rid
            )),
            "{} の REQUEST_ERROR が送信されること: {events:?}",
            case.label()
        );

        let (mut server, rid) = start_established_update_request_at_server(case);
        let error = server
            .send_request_error(
                rid,
                REQUEST_REDIRECT,
                0,
                ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
                redirect_details(&[], b"track"),
            )
            .expect_err("namespace-scoped request の非空 Track Name は送信前に拒否されること");
        assert_eq!(
            error.code,
            SESSION_INVALID_FIELD,
            "{} の非空 Track Name は SESSION_INVALID_FIELD であること: {error:?}",
            case.label()
        );
        assert!(
            request_is_established(case, &server, rid),
            "{} は拒否時に状態遷移しないこと",
            case.label()
        );
        assert_eq!(
            server.state(),
            SessionState::Established,
            "{} は拒否時にセッションを維持すること",
            case.label()
        );
        assert_no_events(&mut server);
    }

    for case in RequestCase::TRACK_SCOPED {
        if matches!(case, RequestCase::TrackStatus | RequestCase::Publish) {
            continue;
        }
        let (mut server, rid) = start_established_update_request_at_server(case);
        let error = server
            .send_request_error(
                rid,
                REQUEST_REDIRECT,
                0,
                ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
                redirect_details(&[], &[]),
            )
            .expect_err("track-scoped request の空 Track Name は送信前に拒否されること");
        assert_eq!(
            error.code,
            SESSION_PROTOCOL_VIOLATION,
            "{} の空 Track Name は SESSION_PROTOCOL_VIOLATION であること: {error:?}",
            case.label()
        );
        assert!(
            request_is_established(case, &server, rid),
            "{} は拒否時に状態遷移しないこと",
            case.label()
        );
        assert_eq!(
            server.state(),
            SessionState::Established,
            "{} は拒否時にセッションを維持すること",
            case.label()
        );
        assert_no_events(&mut server);

        let (mut server, rid) = start_established_update_request_at_server(case);
        let result = server.send_request_error(
            rid,
            REQUEST_REDIRECT,
            0,
            ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
            redirect_details(&[], b"track"),
        );
        assert!(
            result.is_ok(),
            "{} の非空 Track Name の REDIRECT を送信できること: {result:?}",
            case.label()
        );
        assert!(
            !request_is_established(case, &server, rid),
            "{} は REQUEST_ERROR 送信で応答済みになること",
            case.label()
        );
        let events = drain_events(&mut server);
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionEvent::SendOnStream {
                    request_id,
                    message: ControlMessage::RequestError(_),
                    ..
                } if *request_id == rid
            )),
            "{} の REQUEST_ERROR が送信されること: {events:?}",
            case.label()
        );
    }
}

/// 追跡されていない request ID への send_request_error は Track Name を検証せず not found にする
#[test]
fn send_request_error_for_untracked_request_skips_track_name_validation() {
    for track_name in [b"".as_slice(), b"track".as_slice()] {
        let (_client, mut server) = establish_pair();
        drain_events(&mut server);
        let error = server
            .send_request_error(
                999,
                REQUEST_REDIRECT,
                0,
                ReasonPhrase::new("redirect").expect("正当な reason phrase である"),
                redirect_details(&[], track_name),
            )
            .expect_err("追跡されていない request ID は送信前に拒否されること");
        assert_eq!(
            error.code, SESSION_PROTOCOL_VIOLATION,
            "未知の request ID は既存どおり SESSION_PROTOCOL_VIOLATION であること"
        );
        assert_eq!(
            error.reason.as_ref(),
            "request_id not found for send_request_error",
            "未知の request ID では Track Name 検証ではなく not found エラーになること"
        );
        assert_eq!(
            server.state(),
            SessionState::Established,
            "拒否時にセッションが維持されること"
        );
        assert_no_events(&mut server);
    }
}

/// request がまだ応答待ちかを request 種別ごとに確認する
fn request_is_pending(case: RequestCase, session: &Session, rid: u64) -> bool {
    match case {
        RequestCase::SubscribeNamespace => session
            .namespace_subscription(rid)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Pending),
        RequestCase::PublishNamespace => session
            .publish_namespace_request(rid)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Pending),
        RequestCase::SubscribeTracks => session
            .track_subscription(rid)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Pending),
        RequestCase::Subscribe | RequestCase::Publish => session
            .subscription(rid)
            .is_some_and(|entry| entry.state == SubscriptionState::Pending),
        RequestCase::Fetch => session
            .fetch(rid)
            .is_some_and(|entry| entry.state == FetchState::Pending),
        RequestCase::TrackStatus => session
            .track_status_request(rid)
            .is_some_and(|entry| entry.response.is_none() && !entry.terminated),
    }
}

/// request が Established かを request 種別ごとに確認する
fn request_is_established(case: RequestCase, session: &Session, rid: u64) -> bool {
    match case {
        RequestCase::SubscribeNamespace => session
            .namespace_subscription(rid)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Established),
        RequestCase::PublishNamespace => session
            .publish_namespace_request(rid)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Established),
        RequestCase::SubscribeTracks => session
            .track_subscription(rid)
            .is_some_and(|entry| entry.state == NamespaceRequestState::Established),
        RequestCase::Subscribe | RequestCase::Publish => session
            .subscription(rid)
            .is_some_and(|entry| entry.state == SubscriptionState::Established),
        RequestCase::Fetch => session
            .fetch(rid)
            .is_some_and(|entry| entry.state == FetchState::Established),
        RequestCase::TrackStatus => session
            .track_status_request(rid)
            .is_some_and(|entry| entry.response.is_some() && !entry.terminated),
    }
}

/// イベントが発行されていないことを確認する
fn assert_no_events(session: &mut Session) {
    if let Some(event) = session.poll_event() {
        panic!("拒否時にイベントが積まれないこと: {event:?}");
    }
}
