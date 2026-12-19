//! namespace request の REQUEST_UPDATE 確定待ち状態の終端処理を確認する単体テスト
//!
//! `outstanding_updates` は公開フィールドから確認できるが、Terminated 後の
//! `pending_prefix_updates`、`track_prefix_history`、REQUEST_UPDATE クレジットは公開 API から
//! 観測できないため、Session 内部の状態を直接確認する。draft-ietf-moq-transport-23 §9.5
//! (REQUEST_UPDATE)、§9.5.1 (Updating Subscriptions)、§9.5.2 (Updating Namespace
//! Subscriptions)、§6.4.2.2 (Graceful Request Stream Closure)、§6.4.2.3 (Request
//! Cancellation and Rejection) の終端経路を対象にする。

use alloc::vec;

use super::core::Session;
use super::types::{NamespaceRequestState, RequestStreamEnd, Transport};
use crate::error::REQUEST_DOES_NOT_EXIST;
use crate::message::common::TrackNamespace;
use crate::message::{ControlMessage, ErrorDetails, ReasonPhrase, RequestError, RequestOk, Setup};
use crate::message_parameter::{
    AuthorizationToken, MessageParameter, MessageParameterValue, MessageParameters,
    PARAM_AUTHORIZATION_TOKEN, PARAM_PAUSED, PARAM_TRACK_NAMESPACE_PREFIX,
};
use crate::parameter::{
    SETUP_OPTION_MAX_REQUEST_UPDATES, SetupOption, SetupOptionValue, SetupOptions,
};
use crate::track_properties::TrackProperties;

fn ns(fields: &[&[u8]]) -> TrackNamespace {
    TrackNamespace::new(fields.iter().map(|field| field.to_vec()).collect())
        .expect("テストフィクスチャの Track Namespace は正当である")
}

fn prefix_params(prefix: &[u8]) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_TRACK_NAMESPACE_PREFIX,
        value: MessageParameterValue::TrackNamespacePrefix(ns(&[prefix])),
    });
    parameters
}

fn paused_params(paused: u8) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(paused),
    });
    parameters
}

fn auth_params(token_value: u8) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_AUTHORIZATION_TOKEN,
        value: MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
            token_type: 0,
            token_value: vec![token_value],
        }),
    });
    parameters
}

fn request_ok() -> ControlMessage {
    ControlMessage::RequestOk(RequestOk {
        parameters: MessageParameters::new(),
        track_properties: TrackProperties::new(),
    })
}

fn update_error() -> ControlMessage {
    ControlMessage::RequestError(RequestError {
        error_code: REQUEST_DOES_NOT_EXIST,
        retry_interval: 0,
        reason: ReasonPhrase::new("rejected").expect("正当な reason phrase である"),
        error_details: ErrorDetails::new(),
    })
}

fn established_client() -> Session {
    let mut local_options = SetupOptions::new();
    local_options.push(SetupOption {
        option_type: SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(10),
    });
    let mut peer_options = SetupOptions::new();
    peer_options.push(SetupOption {
        option_type: SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(10),
    });
    let mut client = Session::new_client(Transport::Quic, local_options)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: peer_options,
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    client
}

fn track_with_history_and_pending() -> (Session, u64) {
    let mut client = established_client();
    let rid = client
        .send_subscribe_tracks(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    client
        .recv_stream_message(rid, request_ok())
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");
    client
        .send_request_update(rid, prefix_params(b"beta"))
        .expect("beta への REQUEST_UPDATE を送信できること");
    client
        .recv_stream_message(rid, request_ok())
        .expect("beta への REQUEST_UPDATE_OK を受理できること");
    client
        .send_request_update(rid, paused_params(1))
        .expect("PAUSED=1 の REQUEST_UPDATE を送信できること");
    client
        .send_request_update(rid, paused_params(0))
        .expect("PAUSED=0 の REQUEST_UPDATE を送信できること");
    client
        .send_request_update(rid, prefix_params(b"gamma"))
        .expect("gamma への REQUEST_UPDATE を送信できること");
    assert_eq!(
        client
            .track_subscription(rid)
            .expect("購読が登録されていること")
            .track_namespace,
        ns(&[b"beta"])
    );
    assert!(
        client
            .pending_prefix_updates
            .get(&rid)
            .is_some_and(|queue| queue.len() == 3)
    );
    assert!(
        client
            .track_prefix_history
            .get(&rid)
            .is_some_and(|history| history.contains(&ns(&[b"alpha"])))
    );
    assert!(
        client.outgoing_request_updates.contains_key(&rid),
        "REQUEST_UPDATE の送信でクレジット会計の entry ができること"
    );
    (client, rid)
}

fn namespace_with_pending() -> (Session, u64) {
    let mut client = established_client();
    let rid = client
        .send_subscribe_namespace(ns(&[b"alpha"]), MessageParameters::new())
        .expect("SUBSCRIBE_NAMESPACE を送信できること");
    client
        .recv_stream_message(rid, request_ok())
        .expect("SUBSCRIBE_NAMESPACE_OK を受理できること");
    client
        .send_request_update(rid, auth_params(0x78))
        .expect("AUTHORIZATION_TOKEN の REQUEST_UPDATE を送信できること");
    client
        .send_request_update(rid, auth_params(0x79))
        .expect("2 通目の AUTHORIZATION_TOKEN の REQUEST_UPDATE を送信できること");
    client
        .send_request_update(rid, prefix_params(b"beta"))
        .expect("beta への REQUEST_UPDATE を送信できること");
    assert!(
        client
            .pending_prefix_updates
            .get(&rid)
            .is_some_and(|queue| queue.len() == 3)
    );
    assert!(
        client.outgoing_request_updates.contains_key(&rid),
        "REQUEST_UPDATE の送信でクレジット会計の entry ができること"
    );
    (client, rid)
}

fn assert_track_cleanup(client: &Session, rid: u64) {
    assert!(!client.pending_prefix_updates.contains_key(&rid));
    assert!(!client.track_prefix_history.contains_key(&rid));
    assert!(!client.outgoing_request_updates.contains_key(&rid));
    let entry = client
        .track_subscription(rid)
        .expect("購読が登録されていること");
    assert_eq!(entry.state, NamespaceRequestState::Terminated);
    assert_eq!(
        entry.outstanding_updates, 3,
        "outstanding_updates の既存の終端時挙動をこの issue では変更しないこと"
    );
}

fn assert_namespace_cleanup(client: &Session, rid: u64) {
    assert!(!client.pending_prefix_updates.contains_key(&rid));
    assert!(!client.outgoing_request_updates.contains_key(&rid));
    let entry = client
        .namespace_subscription(rid)
        .expect("購読が登録されていること");
    assert_eq!(entry.state, NamespaceRequestState::Terminated);
    assert_eq!(
        entry.outstanding_updates, 3,
        "outstanding_updates の既存の終端時挙動をこの issue では変更しないこと"
    );
}

/// REQUEST_ERROR で SUBSCRIBE_TRACKS の確定待ち prefix と履歴、クレジットを破棄する
#[test]
fn track_prefix_update_error_clears_pending_and_history() {
    let (mut client, rid) = track_with_history_and_pending();
    client
        .recv_stream_message(rid, update_error())
        .expect("REQUEST_ERROR を受理できること");
    assert_track_cleanup(&client, rid);
}

/// request stream の終端で SUBSCRIBE_TRACKS の確定待ち prefix と履歴、クレジットを破棄する
#[test]
fn track_prefix_update_stream_end_clears_pending_and_history() {
    let (mut client, rid) = track_with_history_and_pending();
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("request stream の終端を受理できること");
    assert_track_cleanup(&client, rid);
}

/// ローカル cancel で SUBSCRIBE_TRACKS の確定待ち prefix と履歴、クレジットを破棄する
#[test]
fn track_prefix_update_cancel_clears_pending_and_history() {
    let (mut client, rid) = track_with_history_and_pending();
    client
        .stop_sending(rid)
        .expect("SUBSCRIBE_TRACKS をキャンセルできること");
    assert_track_cleanup(&client, rid);
}

/// forget で SUBSCRIBE_TRACKS の確定待ち prefix と履歴、クレジットを破棄する
#[test]
fn track_prefix_update_forget_clears_pending_and_history() {
    let (mut client, rid) = track_with_history_and_pending();
    client
        .forget_track_subscription(rid)
        .expect("SUBSCRIBE_TRACKS を forget できること");
    assert!(!client.pending_prefix_updates.contains_key(&rid));
    assert!(!client.track_prefix_history.contains_key(&rid));
    assert!(!client.outgoing_request_updates.contains_key(&rid));
    assert!(client.track_subscription(rid).is_none());
}

/// REQUEST_ERROR で SUBSCRIBE_NAMESPACE の確定待ち prefix とクレジットを破棄する
#[test]
fn namespace_prefix_update_error_clears_pending() {
    let (mut client, rid) = namespace_with_pending();
    client
        .recv_stream_message(rid, update_error())
        .expect("REQUEST_ERROR を受理できること");
    assert_namespace_cleanup(&client, rid);
}

/// request stream の終端で SUBSCRIBE_NAMESPACE の確定待ち prefix とクレジットを破棄する
#[test]
fn namespace_prefix_update_stream_end_clears_pending() {
    let (mut client, rid) = namespace_with_pending();
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("request stream の終端を受理できること");
    assert_namespace_cleanup(&client, rid);
}

/// ローカル cancel で SUBSCRIBE_NAMESPACE の確定待ち prefix とクレジットを破棄する
#[test]
fn namespace_prefix_update_cancel_clears_pending() {
    let (mut client, rid) = namespace_with_pending();
    client
        .stop_sending(rid)
        .expect("SUBSCRIBE_NAMESPACE をキャンセルできること");
    assert_namespace_cleanup(&client, rid);
}

/// forget で SUBSCRIBE_NAMESPACE の確定待ち prefix とクレジットを破棄する
#[test]
fn namespace_prefix_update_forget_clears_pending() {
    let (mut client, rid) = namespace_with_pending();
    client
        .forget_namespace_subscription(rid)
        .expect("SUBSCRIBE_NAMESPACE を forget できること");
    assert!(!client.pending_prefix_updates.contains_key(&rid));
    assert!(!client.outgoing_request_updates.contains_key(&rid));
    assert!(client.namespace_subscription(rid).is_none());
}
