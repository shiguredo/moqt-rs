use super::*;

use shiguredo_moqt::c4m::cat::{CatToken, MOQT_AUTH_TOKEN_TYPE_CAT};
use shiguredo_moqt::c4m::{CLAIM_MOQT, MoqtAction, MoqtClaim, MoqtScope, cbor};
use shiguredo_moqt::error::{SESSION_CONTROL_MESSAGE_TIMEOUT, SESSION_PROTOCOL_VIOLATION};
use shiguredo_moqt::session::types::RequestKind;
use shiguredo_moqt::session::types::SessionError;
use shiguredo_moqt::stream::decoder::{DecodedFetchEntry, FetchStreamDecoder};

/// 共通ヘルパが、渡したトークンをすべて入力順に付与すること
///
/// PUBLISH (`publish_track`) / PUBLISH_NAMESPACE (`publish_namespace`) /
/// SUBSCRIBE (`subscribe_track_inner`) / REQUEST_UPDATE (`send_request_update`) は
/// `with_auth_parameters` の単一経路で
/// トークンを付与する。本テストはその共通ヘルパの契約 (呼び出し側のパラメータを保持し、
/// トークンを入力順に末尾へ追加し、0 件なら追加しない) を固定する。各送信経路が
/// 本ヘルパを呼ぶこと自体は送信に I/O を要するためここでは固定できない。
///
/// C4M のクレームをデコードできない Token Value でも付与する (付与漏れを作らない側に
/// 倒す)。
#[test]
fn with_auth_parameters_attaches_all_tokens_in_order() {
    // C4M (CAT) として解釈できない Token Value 2 件
    for value in [&[0xff, 0x00][..], &[0x01, 0x02, 0x03][..]] {
        assert!(
            CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, value).is_err(),
            "テストフィクスチャは C4M (CAT) として解釈できないこと"
        );
    }
    let tokens = vec![
        AuthorizationToken::cat_use_value(&[0xff, 0x00]),
        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
    ];
    let mut base = MessageParameters::new();
    base.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(192),
    });
    let parameters = with_auth_parameters(base, &tokens);
    assert_eq!(
        parameters.len(),
        3,
        "呼び出し側のパラメータと AUTHORIZATION_TOKEN 2 件になること"
    );
    assert_eq!(
        parameters.as_slice()[0].param_type,
        PARAM_SUBSCRIBER_PRIORITY,
        "呼び出し側のパラメータを保持すること"
    );

    let token_values: Vec<&[u8]> = parameters.as_slice()[1..]
        .iter()
        .map(|parameter| match &parameter.value {
            MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                token_type,
                token_value,
            }) => {
                assert_eq!(*token_type, MOQT_AUTH_TOKEN_TYPE_CAT, "Token Type は CAT");
                token_value.as_slice()
            }
            other => panic!("UseValue でない: {other:?}"),
        })
        .collect();
    assert_eq!(
        token_values,
        vec![&[0xff, 0x00][..], &[0x01, 0x02, 0x03][..]],
        "デコードできないトークンも入力順にすべて付与すること"
    );

    // トークンが無いときは呼び出し側のパラメータだけを送る
    let mut base = MessageParameters::new();
    base.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(192),
    });
    let parameters = with_auth_parameters(base, &[]);
    assert_eq!(parameters.len(), 1, "トークンが無ければ追加しないこと");
    assert_eq!(
        parameters.as_slice()[0].param_type,
        PARAM_SUBSCRIBER_PRIORITY,
        "呼び出し側のパラメータだけになること"
    );
}

/// SUBSCRIBER_PRIORITY は明示値を保持し、未指定時だけ既定値を追加すること
#[test]
fn with_default_subscriber_priority_preserves_explicit_value() {
    let mut explicit = MessageParameters::new();
    explicit.push(MessageParameter {
        param_type: PARAM_SUBSCRIBER_PRIORITY,
        value: MessageParameterValue::Uint8(192),
    });
    let parameters = with_default_subscriber_priority(explicit);
    assert_eq!(parameters.len(), 1, "明示値を重複追加しないこと");
    assert_eq!(
        parameters.as_slice()[0].value,
        MessageParameterValue::Uint8(192),
        "明示値を上書きしないこと"
    );

    let parameters = with_default_subscriber_priority(MessageParameters::new());
    assert_eq!(parameters.len(), 1, "未指定時は既定値を追加すること");
    assert_eq!(
        parameters.as_slice()[0].value,
        MessageParameterValue::Uint8(DEFAULT_SUBSCRIBER_PRIORITY),
        "既定値 128 を追加すること"
    );
}

/// `moqt` クレームを 1 つ持つ C4M トークンを CBOR の COSE_Mac0 形式で組み立てる
///
/// 署名検証は行わないため署名は任意のバイト列でよい。ヘッダの `alg` は
/// RFC 9052 §3.1 の HMAC 256/256 (5) を使う。MOQT の AUTHORIZATION_TOKEN の
/// Token Value は CBOR の CWT だけを受理する (draft-ietf-moq-c4m-02 §8.2.1) ため、
/// compact 形式ではなく COSE_Mac0 の CBOR を返す。
fn cbor_c4m_token(scope: MoqtScope) -> Vec<u8> {
    let protected = cbor::encode(&cbor::Value::Map(vec![(
        cbor::Value::integer(1),
        cbor::Value::integer(5),
    )]))
    .expect("protected ヘッダをエンコードできる");
    let moqt = MoqtClaim::new()
        .scope(scope)
        .encode()
        .expect("moqt クレームをエンコードできる");
    let payload = cbor::encode(&cbor::Value::Map(vec![(
        cbor::Value::integer(CLAIM_MOQT),
        moqt,
    )]))
    .expect("クレームをエンコードできる");
    let message = cbor::Value::Array(vec![
        cbor::Value::ByteString(protected),
        cbor::Value::Map(Vec::new()),
        cbor::Value::ByteString(payload),
        cbor::Value::ByteString(vec![0x00]),
    ]);
    cbor::encode(&cbor::Value::Tag(17, Box::new(message)))
        .expect("COSE_Mac0 の CBOR をエンコードできる")
}

/// 送信経路のアクションを認可しない有効な C4M トークンでも選別せずに付与すること
///
/// draft-ietf-moq-msf-02 §11.5.3 (Presenting Authorization): track に紐づくトークンは
/// AUTHORIZATION TOKEN パラメータを受け付ける制御メッセージへ MUST 付与する。
/// C4M の `moqt` クレーム (draft-ietf-moq-c4m-02 §2.1) がメッセージのアクションを
/// 認可しないトークンでも、client 側で選別すると付与漏れになるため選別しない。
/// 以前は FETCH の送信経路だけがクレームで選別しており、認可しないトークンが
/// その経路から落ちていた (本 fixture のトークンは FETCH だけを認可する)。
#[test]
fn with_auth_parameters_attaches_c4m_token_outside_action_scope() {
    // 残る送信経路 (PUBLISH / PUBLISH_NAMESPACE / SUBSCRIBE / REQUEST_UPDATE) の
    // いずれも認可しないスコープ
    let token_value = cbor_c4m_token(MoqtScope::new([MoqtAction::Fetch]));
    let decoded = CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, &token_value)
        .expect("テストフィクスチャはデコードできる C4M トークンであること");
    assert!(
        decoded
            .claims()
            .authorize(MoqtAction::Fetch, &[&b"ns"[..]], b"catalog"),
        "テストフィクスチャは FETCH を認可する"
    );
    for action in [
        MoqtAction::PublishNamespace,
        MoqtAction::Subscribe,
        MoqtAction::Publish,
        MoqtAction::RequestUpdate,
    ] {
        assert!(
            !decoded
                .claims()
                .authorize(action, &[&b"ns"[..]], b"catalog"),
            "テストフィクスチャは送信経路のアクションを認可しない"
        );
    }

    // 送信経路の共通ヘルパはクレームで選別せず付与する
    let parameters = with_auth_parameters(
        MessageParameters::new(),
        &[AuthorizationToken::cat_use_value(&token_value)],
    );
    assert_eq!(
        parameters.len(),
        1,
        "送信経路のアクションを認可しないトークンでも付与すること"
    );
    match &parameters.as_slice()[0] {
        MessageParameter {
            param_type,
            value:
                MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                    token_type,
                    token_value: parameter_value,
                }),
        } => {
            assert_eq!(
                *param_type, PARAM_AUTHORIZATION_TOKEN,
                "AUTHORIZATION_TOKEN パラメータとして付与すること"
            );
            assert_eq!(*token_type, MOQT_AUTH_TOKEN_TYPE_CAT, "Token Type は CAT");
            assert_eq!(
                parameter_value, &token_value,
                "テストフィクスチャのトークンがそのまま付与されること"
            );
        }
        other => panic!("UseValue の AUTHORIZATION_TOKEN でない: {other:?}"),
    }
}

/// セッション終了もアプリが観測する notable イベントである
///
/// 終了理由 (`ClientEvent::Session(CloseSession)`) をアプリがログに残せるようにする。
#[test]
fn close_session_is_notable_event() {
    let event = SessionEvent::CloseSession(SessionError::new(
        SESSION_PROTOCOL_VIOLATION,
        "protocol violation",
    ));
    assert!(
        is_notable_event(&event),
        "CloseSession は notable であること"
    );
}

/// peer 起点のセッション終了もアプリが観測する notable イベントである
///
/// `CloseSession` と同じく、アプリが終了コードと理由をログに残せるようにする。
#[test]
fn peer_closed_is_notable_event() {
    let event = SessionEvent::PeerClosed(SessionError::new(
        SESSION_CONTROL_MESSAGE_TIMEOUT,
        "control message timeout",
    ));
    assert!(is_notable_event(&event), "PeerClosed は notable であること");
}

/// 受信 data stream の STOP_SENDING 指示は、待機中のタスクを起こす
///
/// Session の DATA_STREAM_TIMEOUT で指示が届いたとき、受信タスクが `stream.receive_chunk()`
/// と併せて待っている future が完了すること (待機中の取りこぼしが無いこと)。
#[tokio::test]
async fn stop_sending_signals_wakes_waiter() {
    let signals = StopSendingSignals::default();
    let wait = async {
        assert_eq!(
            signals.wait(1).await,
            0x1,
            "待機中のタスクへ指示された error code が返ること"
        );
    };
    let request = async {
        // 待機が登録された後に指示する
        tokio::task::yield_now().await;
        signals.request(1, 0x1);
    };
    tokio::join!(wait, request);
}

/// 指示が待機より先に届いても取りこぼさない
///
/// 受信タスクが読み取りに入る前に Session が指示を出した場合 (tick が先に走った場合) でも、
/// 後から待機を始めたタスクが指示を観測できること。
#[tokio::test]
async fn stop_sending_signals_keeps_request_before_wait() {
    let signals = StopSendingSignals::default();
    signals.request(7, 0x2);
    assert_eq!(
        signals.wait(7).await,
        0x2,
        "指示済みの stream では待機が即座に完了すること"
    );
}

/// 登録を破棄した stream の待機は、破棄前の指示を引き継がない
///
/// `clear_data_stream_stop_sending` は登録を破棄するだけであり、以後の待機は新しい登録を
/// 作る (受信タスクが終了した stream の指示を後から別のタスクが拾わないこと)。
#[tokio::test]
async fn stop_sending_signals_clear_drops_registration() {
    let signals = StopSendingSignals::default();
    signals.request(9, 0x1);
    signals.clear(9);
    let wait = signals.wait(9);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), wait)
            .await
            .is_err(),
        "登録破棄後の待機は新しい登録を待ち続けること"
    );
}

/// PUBLISH_DONE はアプリが観測する notable イベントである
#[test]
fn publish_done_is_notable_event() {
    let event = SessionEvent::PublishDoneReceived {
        request_id: 0,
        status_code: 0x2,
        stream_count: u64::MAX,
        reason: ReasonPhrase::new("").expect("空の理由句は有効である"),
    };
    assert!(is_notable_event(&event));
}

/// GOAWAY はアプリが観測する notable イベントである
#[test]
fn goaway_is_notable_event() {
    let event = SessionEvent::GoawayReceived {
        new_session_uri: Vec::new(),
        timeout: 5000,
        on_request_stream: None,
    };
    assert!(is_notable_event(&event));
}

/// ResetDataStream はアプリが観測する notable イベントである
///
/// I/O 層 (example) がワイヤの RESET_STREAM と Session への終端通知を行うため、
/// アプリまで届ける必要がある。
#[test]
fn reset_data_stream_is_notable_event() {
    let event = SessionEvent::ResetDataStream {
        stream_id: shiguredo_moqt::session::types::DataStreamId(3),
        error_code: 0x2,
        reliable_size: None,
        tracking: shiguredo_moqt::session::types::ResetTracking::Removed,
    };
    assert!(is_notable_event(&event));
}

/// REQUEST_ERROR の受信はアプリが観測する notable イベントである
///
/// 自側が発行した FETCH の拒否は他の経路では観測できず、Retry Interval と Error Details
/// (REDIRECT を含む) もこのイベントにだけ載る。
#[test]
fn request_error_is_notable_event() {
    let event = SessionEvent::RequestErrorReceived {
        request_id: 4,
        error_code: 0x10,
        retry_interval: 0,
        reason: ReasonPhrase::new("not found").expect("理由句は有効である"),
        error_details: shiguredo_moqt::message::ErrorDetails::new(),
    };
    assert!(is_notable_event(&event));
}

/// Malformed Track による request の終端はアプリが観測する notable イベントである
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は、Malformed Track を検出した
/// 購読者にアプリへのエラー通知を SHOULD とする。Session は該当 Track の購読 / FETCH を
/// cancel し、`RequestTerminated` を発行するため、これをアプリへ配送する。
#[test]
fn malformed_track_termination_is_notable_event() {
    let event = SessionEvent::RequestTerminated {
        request_id: 7,
        kind: RequestKind::Subscribe,
        reason: TerminationReason::MalformedTrack {
            reason: "non-existent range covers a received object",
        },
    };
    assert!(
        is_notable_event(&event),
        "MalformedTrack の終端は notable であること"
    );
}

/// SUBSCRIBE_TRACKS の更新はアプリが観測する notable イベントである
///
/// publisher アプリが prefix / PAUSED / TRACK_PROPERTY_FILTER の変化に追随して
/// PUBLISH の送信先を判断するため、更新内容を配送する。
#[test]
fn subscribe_tracks_updated_is_notable_event() {
    let event = SessionEvent::SubscribeTracksUpdated {
        request_id: 9,
        track_namespace: TrackNamespace::new(vec![b"live".to_vec()]).expect("名前空間を作れること"),
        parameters: MessageParameters::new(),
    };
    assert!(
        is_notable_event(&event),
        "SubscribeTracksUpdated は notable であること"
    );
}

/// SUBSCRIBE_TRACKS の終了はアプリが観測する notable イベントである
///
/// 終了した要求へ PUBLISH を送り続けないよう、publisher アプリへ配送する。
#[test]
fn subscribe_tracks_terminated_is_notable_event() {
    let event = SessionEvent::SubscribeTracksTerminated { request_id: 9 };
    assert!(
        is_notable_event(&event),
        "SubscribeTracksTerminated は notable であること"
    );
}

/// peer の FIN / RESET_STREAM による購読終端はアプリが観測する notable イベントである
#[test]
fn peer_stream_termination_is_notable_event() {
    for kind in [RequestKind::Subscribe, RequestKind::Publish] {
        let event = SessionEvent::RequestTerminated {
            request_id: 7,
            kind,
            reason: TerminationReason::PeerStreamFin,
        };
        assert!(
            is_notable_event(&event),
            "peer の FIN による購読終端は notable であること: {kind:?}"
        );
    }
}

/// FETCH の FIN による終端は従来どおり notable ではない
#[test]
fn fetch_termination_is_not_notable_event() {
    let event = SessionEvent::RequestTerminated {
        request_id: 7,
        kind: RequestKind::Fetch,
        reason: TerminationReason::PeerStreamFin,
    };
    assert!(
        !is_notable_event(&event),
        "FETCH の FIN による終端は notable ではないこと"
    );
}

/// 自側 cancel による request 終端は notable ではない
#[test]
fn other_termination_is_not_notable_event() {
    let event = SessionEvent::RequestTerminated {
        request_id: 7,
        kind: RequestKind::Subscribe,
        reason: TerminationReason::LocalCancel,
    };
    assert!(
        !is_notable_event(&event),
        "自側 cancel による終端は notable ではないこと"
    );
}

/// アプリが観測しないイベントは notable ではない
#[test]
fn established_is_not_notable_event() {
    assert!(!is_notable_event(&SessionEvent::Established));
}

/// fill 配信の指示がアプリへ配送されること
///
/// `SessionEvent::OpenFillFetchStream` は「FILL_PARAMETERS 付き SUBSCRIBE / REQUEST_UPDATE
/// を処理した publisher、または FILL_PARAMETERS 付き PUBLISH を送る publisher が uni
/// stream を開く」指示であり (draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill
/// Fetch Streams))、ここで捨てると fill に応答できない。
#[test]
fn open_fill_fetch_stream_is_notable_event() {
    assert!(
        is_notable_event(&SessionEvent::OpenFillFetchStream {
            request_id: 1,
            subscription_request_id: 1,
            start: Location {
                group_id: 1,
                object_id: 0,
            },
            end: Location {
                group_id: 1,
                object_id: 0,
            },
            group_order: 1,
            has_range_filters: false,
        }),
        "fill 配信の指示はアプリへ配送すること"
    );
}

/// `SendOnStream` の判定が no-op と送信を正しく分けること
///
/// FIN / RESET 済みの request では送信半が台帳に無い。Session は同一 request へ 2 度目の
/// fin 付き送信を発行し得るため、この経路は no-op のままにして example を停止させない
/// (判定が `Skip` のときは encode も送信もしない)。送信半があるときは台帳から取り出さずに
/// 送信し、`fin` のときだけ送信の完了後に台帳から取り出す。
#[test]
fn send_on_stream_plan_skips_closed_requests() {
    assert_eq!(
        plan_send_on_stream(false, false),
        SendOnStreamStep::Skip,
        "送信半が無い request への送信は no-op にすること"
    );
    assert_eq!(
        plan_send_on_stream(false, true),
        SendOnStreamStep::Skip,
        "FIN / RESET 済みの request への 2 度目の fin 付き送信も no-op にすること"
    );
    assert_eq!(
        plan_send_on_stream(true, false),
        SendOnStreamStep::Send { fin: false },
        "送信半があるときは送信の判定にすること (台帳から取り出さない)"
    );
    assert_eq!(
        plan_send_on_stream(true, true),
        SendOnStreamStep::Send { fin: true },
        "fin のときは送信の判定にすること (送信後に台帳から取り出す)"
    );
}

// ─── 対応 PUBLISH の受理待ちの保留 ─────────────────────────

/// SETUP を交換して Established にした client 側の Session を作る
fn established_client_session() -> Arc<StdMutex<Session>> {
    use shiguredo_moqt::parameter::SetupOptions;

    let mut client = Session::new_client(MoqtTransport::WebTransport, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let mut server = Session::new_server(MoqtTransport::WebTransport, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let client_setup = take_send_control(&mut client);
    let server_setup = take_send_control(&mut server);
    server
        .recv_control(client_setup)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(server_setup)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "テストフィクスチャの前提条件を満たす"
    );
    Arc::new(StdMutex::new(client))
}

/// 初期イベントの SETUP を取り出す
fn take_send_control(session: &mut Session) -> ControlMessage {
    while let Some(event) = session.poll_event() {
        if let SessionEvent::SendControl(message) = event {
            return message;
        }
    }
    panic!("SendControl イベントが期待されたが発行されなかった");
}

/// 保留集合と Session を共有するデータプレーンハンドルを作る
/// テスト用の最小の FETCH Object entry を作る
fn test_fetch_entry() -> DecodedFetchEntry {
    use shiguredo_moqt::stream::decoder::DecodedFetchObject;

    DecodedFetchEntry::Object(DecodedFetchObject {
        group_id: 0,
        subgroup_id: 0,
        object_id: 0,
        publisher_priority: 128,
        is_datagram_origin: false,
        payload_length: 0,
        properties_bytes: None,
    })
}

fn test_data_plane() -> (DataPlaneHandle, Arc<StdMutex<PendingFillHeaders>>) {
    let session = established_client_session();
    let pending = Arc::new(StdMutex::new(PendingFillHeaders::new()));
    let handle = DataPlaneHandle::new(
        session,
        Arc::new(StopSendingSignals::default()),
        Arc::clone(&pending),
    );
    (handle, pending)
}

/// 先着した初回 fill は PUBLISH の受理後に Session へ再通知され、受理されること
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams): PUBLISH を
/// 送った publisher は初回 fill の fill fetch stream を開く。PUBLISH の bidi stream と fill の
/// uni stream の到着順序は保証されないため、先着した fill は Session が受理できるまで
/// 保留する。受理後は entry の処理へ進める (stream の終端通知が通る)。
#[tokio::test]
async fn pending_fetch_header_is_accepted_after_publish() {
    use shiguredo_moqt::message::{Publish, common::TrackNamespace};
    use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

    let (handle, pending) = test_data_plane();
    let stream_id = DataStreamId(7);
    let publish_request_id = 1;
    handle
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    let registration = handle
        .recv_fetch_header(
            stream_id,
            &FetchHeader {
                request_id: publish_request_id,
            },
        )
        .expect("未知の Request ID でもセッションを閉じないこと");
    let pending_header = match registration {
        FetchHeaderRegistration::Pending(pending_header) => pending_header,
        other => panic!("PUBLISH の受理待ちとして保留すること: {other:?}"),
    };
    assert_eq!(
        lock_pending_fill_headers(&pending).state.len(),
        1,
        "保留が 1 件登録されること"
    );

    // PUBLISH が Session に受理されたら、制御メッセージの処理側が通知する
    {
        let mut session = lock_session(&handle.session);
        session
            .recv_request(ControlMessage::Publish(Publish {
                request_id: publish_request_id,
                track_namespace: TrackNamespace::new(vec![b"prop".to_vec()])
                    .expect("正当な namespace である"),
                track_name: b"fill".to_vec(),
                track_alias: 1,
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }))
            .expect("FILL_PARAMETERS の有無によらず PUBLISH を受理できること");
    }
    handle.notify_publish_accepted(publish_request_id);
    assert_eq!(
        handle.wait_fetch_header_registration(pending_header).await,
        FetchHeaderResolution::Accepted,
        "PUBLISH の受理後に FETCH_HEADER が受理されること"
    );
    assert!(
        lock_pending_fill_headers(&pending).state.is_empty(),
        "受理した保留は残らないこと"
    );
    handle
        .recv_fetch_entry(stream_id, &test_fetch_entry())
        .expect("受理した stream の entry 通知が通ること");
    handle
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("受理した stream の終端通知が通ること");
}

/// 期限を過ぎた保留は破棄され、Session の会計が解放されること
///
/// 保留は接続ごとの資源であるため期限を設ける。期限超過時は stream を Session の会計から
/// 外し (STOP_SENDING 相当)、DATA_STREAM_TIMEOUT の監視と open 数が残らないようにする。
#[tokio::test(start_paused = true)]
async fn pending_fetch_header_expires_and_releases_accounting() {
    use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

    let (handle, pending) = test_data_plane();
    let stream_id = DataStreamId(8);
    handle
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    let registration = handle
        .recv_fetch_header(stream_id, &FetchHeader { request_id: 1 })
        .expect("未知の Request ID でもセッションを閉じないこと");
    let pending_header = match registration {
        FetchHeaderRegistration::Pending(pending_header) => pending_header,
        other => panic!("PUBLISH の受理待ちとして保留すること: {other:?}"),
    };
    // PUBLISH が届かないまま期限を過ぎる (start_paused により時計が進む)
    assert_eq!(
        handle.wait_fetch_header_registration(pending_header).await,
        FetchHeaderResolution::Discarded,
        "期限超過で破棄されること"
    );
    assert!(
        lock_pending_fill_headers(&pending).state.is_empty(),
        "破棄した保留は残らないこと"
    );
    // Session の会計から外れているため、終端通知は unknown stream id になる
    assert!(
        handle
            .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
            .is_err(),
        "会計を解放済みの stream の終端通知は拒否されること"
    );
}

/// 保留が上限に達したら、それ以上の FETCH_HEADER は受理せずに会計を解放すること
///
/// PUBLISH を送らずに fill だけを開く peer で保留が無制限に増えないよう件数の上限を設ける。
/// 上限超過時は stream を Session の会計から外し、呼び出し側に破棄させる。
#[tokio::test]
async fn pending_fetch_headers_are_capped() {
    use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

    let (handle, pending) = test_data_plane();
    for index in 0..MAX_PENDING_FILL_HEADERS {
        let stream_id = DataStreamId(100 + index as u64);
        handle
            .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let registration = handle
            .recv_fetch_header(
                stream_id,
                &FetchHeader {
                    request_id: 2 * index as u64 + 1,
                },
            )
            .expect("未知の Request ID でもセッションを閉じないこと");
        assert!(
            matches!(registration, FetchHeaderRegistration::Pending(_)),
            "上限までは保留すること"
        );
    }
    assert_eq!(
        lock_pending_fill_headers(&pending).state.len(),
        MAX_PENDING_FILL_HEADERS,
        "上限まで保留されること"
    );
    let overflow_stream = DataStreamId(100 + MAX_PENDING_FILL_HEADERS as u64);
    handle
        .recv_data_stream_type(overflow_stream, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    let registration = handle
        .recv_fetch_header(overflow_stream, &FetchHeader { request_id: 9999 })
        .expect("上限超過でもセッションを閉じないこと");
    assert!(
        matches!(registration, FetchHeaderRegistration::Rejected),
        "上限超過では保留せず破棄させること"
    );
    assert_eq!(
        lock_pending_fill_headers(&pending).state.len(),
        MAX_PENDING_FILL_HEADERS,
        "上限超過分は保留に加えないこと"
    );
    assert!(
        handle
            .recv_data_stream_closed(overflow_stream, RequestStreamEnd::Fin)
            .is_err(),
        "上限超過で会計を解放済みの stream の終端通知は拒否されること"
    );
}

/// PUBLISH を処理しても要求が未登録のままなら、保留を破棄して会計を解放すること
///
/// PUBLISH が REQUEST_ERROR で拒否された場合などは、fill の帰属先 subscription が
/// 存在しない。保留を残すと期限まで資源と会計を占有するため、再通知の時点で破棄する。
#[tokio::test]
async fn pending_fetch_header_is_discarded_when_publish_is_not_accepted() {
    use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

    let (handle, pending) = test_data_plane();
    let stream_id = DataStreamId(9);
    handle
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    let registration = handle
        .recv_fetch_header(stream_id, &FetchHeader { request_id: 3 })
        .expect("未知の Request ID でもセッションを閉じないこと");
    let pending_header = match registration {
        FetchHeaderRegistration::Pending(pending_header) => pending_header,
        other => panic!("PUBLISH の受理待ちとして保留すること: {other:?}"),
    };
    // PUBLISH が受理されていない状態で通知する
    handle.notify_publish_accepted(3);
    assert_eq!(
        handle.wait_fetch_header_registration(pending_header).await,
        FetchHeaderResolution::Discarded,
        "未登録のままなら破棄されること"
    );
    assert!(
        lock_pending_fill_headers(&pending).state.is_empty(),
        "破棄した保留は残らないこと"
    );
    assert!(
        handle
            .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
            .is_err(),
        "会計を解放済みの stream の終端通知は拒否されること"
    );
}

/// 指定の Request ID の PUBLISH を Session に受理させる
///
/// Track は Request ID ごとに変え、同一 publisher が同じ Track を重複して
/// 公開しないようにする (fill の帰属先だけが Request ID で決まればよい)。
fn accept_publish(session: &Arc<StdMutex<Session>>, request_id: u64) {
    use shiguredo_moqt::message::{Publish, common::TrackNamespace};

    let namespace = TrackNamespace::new(vec![b"prop".to_vec()]).expect("正当な namespace である");
    let mut session = lock_session(session);
    session
        .recv_request(ControlMessage::Publish(Publish {
            request_id,
            track_namespace: namespace,
            track_name: format!("fill-{request_id}").into_bytes(),
            track_alias: request_id,
            parameters: MessageParameters::new(),
            track_properties: TrackProperties::new(),
        }))
        .expect("FILL_PARAMETERS の有無によらず PUBLISH を受理できること");
}

/// 登録結果が最終的に受理されることを検証する
///
/// PUBLISH の受理が先なら最初から `Accepted`、保留が先なら `Pending` を経て
/// `Accepted` になる。どちらの順序でも fill を失わないことが本テストの主張である。
async fn assert_fetch_header_eventually_accepted(
    handle: &DataPlaneHandle,
    registration: FetchHeaderRegistration,
    label: &str,
) {
    match registration {
        FetchHeaderRegistration::Accepted => {}
        FetchHeaderRegistration::Pending(pending_header) => {
            assert_eq!(
                handle.wait_fetch_header_registration(pending_header).await,
                FetchHeaderResolution::Accepted,
                "{label}: 保留した fill が PUBLISH の受理で解決されること"
            );
        }
        FetchHeaderRegistration::Rejected => {
            panic!("{label}: 保留の上限に達してはならない")
        }
    }
}

/// PUBLISH の受理通知と保留の挿入が競合しても先着 fill を取りこぼさないこと
///
/// draft-ietf-moq-transport-23 §3.4.1 (Opening and Closing Fill Fetch Streams):
/// PUBLISH の bidi stream と初回 fill の uni stream の到着順序は保証されない。
/// `recv_fetch_header` の Session 判定 (要求が未登録) と保留の挿入の間に制御側が
/// PUBLISH を受理して `notify_publish_accepted` を呼ぶと、通知側は保留を見つけられず
/// 先着 fill が期限まで解決されない。挿入後に Session へ再通知することで、
/// 「通知が先」「挿入が先」「同時」のどの順序でも最終的に受理されることを固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_fetch_header_insert_and_notify_race_keeps_fill() {
    use shiguredo_moqt::stream::FETCH_HEADER_TYPE;

    let (handle, pending) = test_data_plane();

    // 1) PUBLISH の受理と通知が保留の挿入より先に起きる順序。
    //    受理済みのため最初の Session 判定で受理し、保留は作らない
    let accepted_stream = DataStreamId(20);
    handle
        .recv_data_stream_type(accepted_stream, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    accept_publish(&handle.session, 11);
    handle.notify_publish_accepted(11);
    let registration = handle
        .recv_fetch_header(accepted_stream, &FetchHeader { request_id: 11 })
        .expect("受理済みの PUBLISH の fill でセッションを閉じないこと");
    assert_fetch_header_eventually_accepted(&handle, registration, "PUBLISH が先").await;

    // 2) 保留の挿入後に PUBLISH の受理と通知が起きる順序。
    //    先着した fill は保留され、PUBLISH の受理で解決される
    let pending_stream = DataStreamId(21);
    handle
        .recv_data_stream_type(pending_stream, FETCH_HEADER_TYPE)
        .expect("テストフィクスチャの前提条件を満たす");
    let registration = handle
        .recv_fetch_header(pending_stream, &FetchHeader { request_id: 13 })
        .expect("未知の Request ID でもセッションを閉じないこと");
    assert!(
        matches!(registration, FetchHeaderRegistration::Pending(_)),
        "PUBLISH の受理前は保留すること"
    );
    accept_publish(&handle.session, 13);
    handle.notify_publish_accepted(13);
    assert_fetch_header_eventually_accepted(&handle, registration, "fill が先").await;

    // 3) 挿入と受理通知を別スレッドで同時に走らせる順序。
    //    どの interleaving でも fill を失わないことを複数回固定する
    for iteration in 0..32u64 {
        // peer (server) が開始する request の Request ID は奇数である
        let request_id = 101 + 2 * iteration;
        let stream_id = DataStreamId(1000 + iteration);
        handle
            .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
            .expect("テストフィクスチャの前提条件を満たす");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let control = {
            let handle = handle.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            tokio::task::spawn_blocking(move || {
                barrier.wait();
                accept_publish(&handle.session, request_id);
                handle.notify_publish_accepted(request_id);
            })
        };
        barrier.wait();
        let registration = handle
            .recv_fetch_header(stream_id, &FetchHeader { request_id })
            .expect("同時到着の fill でセッションを閉じないこと");
        assert_fetch_header_eventually_accepted(&handle, registration, "同時到着").await;
        control.await.expect("制御側のタスクが正常に終了すること");
    }
    assert!(
        lock_pending_fill_headers(&pending).state.is_empty(),
        "解決済みの保留が残らないこと"
    );
    assert_eq!(
        lock_session(&handle.session).state(),
        SessionState::Established,
        "fill の受理でセッションが終了しないこと"
    );
}

// ─── FetchResponseWriter の End of Range ─────────────────────

/// 実 QUIC を使うテストの上限時間 (ハングを失敗として観測する)
const FETCH_RESPONSE_WRITER_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// テスト本体を上限時間で実行する
async fn run_fetch_response_writer_test(future: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(FETCH_RESPONSE_WRITER_TEST_TIMEOUT, future)
        .await
        .expect("上限時間以内に完了すること");
}

/// publisher 役の Session と実 QUIC の送信ストリームから FetchResponseWriter を組み立てる
///
/// FetchResponseWriter は送信ストリームを保持するため、transport をモックせず
/// peer_harness の in-process QUIC サーバーへ接続してクライアント側の uni stream を
/// 1 本開く。Session は peer からの SUBSCRIBE を受理した publisher 役を用意し、
/// その stream を fill fetch stream として登録する。`write_end_of_*` は登録済みの
/// stream を要求するため、この登録が前提になる。FETCH_HEADER を書いた直後の状態の
/// writer を返す。
async fn test_fill_fetch_response_writer() -> (
    crate::peer_harness::TestPeer,
    crate::quic::Connection,
    FetchResponseWriter,
) {
    use shiguredo_moqt::message::{Setup, Subscribe};
    use shiguredo_moqt::parameter::SetupOptions;

    // 実 transport の送信ストリームを得る。QUIC のハンドシェイクは client と server の
    // 両方を並行に poll しないと進まないため tokio::join! で同時に待つ
    let mut server = crate::peer_harness::TestPeerServer::start()
        .await
        .expect("テスト用の QUIC サーバーを起動できること");
    let addr = server.local_addr();
    let multipath = crate::multipath::MultipathOptions::default();
    let (connection, peer) = tokio::join!(
        crate::quic::connect(addr, "localhost", None, true, &multipath),
        server.accept(),
    );
    let (connection, _stop_sending_rx) =
        connection.expect("テスト用の QUIC サーバーへ接続できること");
    let peer = peer.expect("テスト用の QUIC サーバーが接続を受理できること");
    // 接続の close guard を生かすため Connection を保持したままにする
    let (connection, _acceptor) = connection.split();
    let stream = crate::transport::SendStream::Quic(
        connection
            .open_send_stream_wait()
            .await
            .expect("テスト用の uni stream を開けること"),
    );
    let stream_id = DataStreamId(stream.stream_id());

    // publisher 役の Session を確立し、peer からの SUBSCRIBE を受理して
    // fill fetch stream を登録する
    let mut publisher = Session::new_server(MoqtTransport::WebTransport, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    publisher
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    publisher
        .recv_request(ControlMessage::Subscribe(Subscribe {
            request_id: 0,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            track_name: b"video".to_vec(),
            parameters: MessageParameters::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    publisher
        .send_fill_fetch_header(stream_id, 0)
        .expect("テストフィクスチャの前提条件を満たす");

    let data_plane = DataPlaneHandle::new(
        Arc::new(StdMutex::new(publisher)),
        Arc::new(StopSendingSignals::default()),
        Arc::new(StdMutex::new(PendingFillHeaders::new())),
    );
    let mut writer = FetchResponseWriter {
        stream,
        data_plane,
        stream_id,
        encoder: FetchStreamEncoder::new(0),
    };
    // open_fill_fetch_response と同じ順序で FETCH_HEADER を先に書く
    let header = writer.encoder.encode_header();
    writer
        .stream
        .send(header)
        .await
        .expect("FETCH_HEADER を書けること");
    (peer, connection, writer)
}

/// FETCH 応答 stream のバイト列を header と entry 列にデコードする
fn decode_fetch_response_entries(bytes: &[u8]) -> Vec<DecodedFetchEntry> {
    let mut decoder = FetchStreamDecoder::new();
    decoder.push(bytes);
    let header = decoder
        .try_decode_header()
        .expect("FETCH_HEADER を decode できること")
        .expect("FETCH_HEADER があること");
    assert_eq!(
        header.request_id, 0,
        "FETCH_HEADER の Request ID が一致すること"
    );
    let mut entries = Vec::new();
    while let Some(entry) = decoder
        .try_decode_entry()
        .expect("entry を decode できること")
    {
        entries.push(entry);
    }
    entries
}

/// End of Gone Range が種類と Location を保ってデコードされることを検証する
fn assert_end_of_gone_range_entry(bytes: &[u8], location: Location) {
    assert_eq!(
        decode_fetch_response_entries(bytes),
        vec![DecodedFetchEntry::EndOfGoneRange {
            group_id: location.group_id,
            object_id: location.object_id,
        }],
        "End of Gone Range が書かれること"
    );
}

/// 3 種の End of Range が書かれ、peer がそれぞれの種類と Location にデコードできること
///
/// End of Range は直前の entry からの区間を示すため、最初の entry として書いた
/// Location がそのまま絶対値として復号されることを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn fetch_response_writer_writes_end_of_range_variants() {
    run_fetch_response_writer_test(async {
        let location = Location {
            group_id: 1,
            object_id: 2,
        };

        // End of Non-Existent Range
        let (mut peer, _connection, mut writer) = test_fill_fetch_response_writer().await;
        writer
            .write_end_of_non_existent_range(location)
            .await
            .expect("End of Non-Existent Range を書けること");
        writer.finish().await.expect("応答を FIN で閉じられること");
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("応答 stream を読めること");
        assert_eq!(
            decode_fetch_response_entries(&bytes),
            vec![DecodedFetchEntry::EndOfNonExistentRange {
                group_id: location.group_id,
                object_id: location.object_id,
            }],
            "End of Non-Existent Range が書かれること"
        );

        // End of Unknown Range
        let (mut peer, _connection, mut writer) = test_fill_fetch_response_writer().await;
        writer
            .write_end_of_unknown_range(location)
            .await
            .expect("End of Unknown Range を書けること");
        writer.finish().await.expect("応答を FIN で閉じられること");
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("応答 stream を読めること");
        assert_eq!(
            decode_fetch_response_entries(&bytes),
            vec![DecodedFetchEntry::EndOfUnknownRange {
                group_id: location.group_id,
                object_id: location.object_id,
            }],
            "End of Unknown Range が書かれること"
        );

        // End of Gone Range
        let (mut peer, _connection, mut writer) = test_fill_fetch_response_writer().await;
        writer
            .write_end_of_gone_range(location)
            .await
            .expect("End of Gone Range を書けること");
        writer.finish().await.expect("応答を FIN で閉じられること");
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("応答 stream を読めること");
        assert_end_of_gone_range_entry(&bytes, location);
    })
    .await;
}

/// 直前の Location 以前を指す End of Range は 3 種とも拒否され、stream へ書かないこと
///
/// 同一 Group で直前の Location と同じ Object ID を指す End of Range は表現できない
/// (draft-ietf-moq-transport-23 §11.4.2.1 (ID Decoding))。3 種すべてでエンコード違反が
/// エラーとして返り、失敗した呼び出しがバイト列を追加しないことを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn fetch_response_writer_rejects_end_of_range_in_the_past() {
    run_fetch_response_writer_test(async {
        let location = Location {
            group_id: 1,
            object_id: 2,
        };
        let (mut peer, _connection, mut writer) = test_fill_fetch_response_writer().await;
        // 最初の End of Range は直前の entry が無いため成功する
        writer
            .write_end_of_gone_range(location)
            .await
            .expect("最初の End of Gone Range を書けること");

        // 直前と同じ Location を指す 3 種の End of Range は順序違反で拒否される
        let non_existent = writer
            .write_end_of_non_existent_range(location)
            .await
            .expect_err("直前と同じ Location の End of Non-Existent Range を拒否すること");
        let unknown = writer
            .write_end_of_unknown_range(location)
            .await
            .expect_err("直前と同じ Location の End of Unknown Range を拒否すること");
        let gone = writer
            .write_end_of_gone_range(location)
            .await
            .expect_err("直前と同じ Location の End of Gone Range を拒否すること");
        for (label, error) in [
            ("non-existent", non_existent),
            ("unknown", unknown),
            ("gone", gone),
        ] {
            let TransportError::Internal(message) = &error else {
                panic!("{label}: エンコード失敗は TransportError::Internal であること: {error:?}");
            };
            assert!(
                message.contains("fetch end of range encode"),
                "{label}: End of Range のエンコード失敗であることが分かること: {message}"
            );
            assert!(
                message.contains("must be after the prior location within the same group"),
                "{label}: 順序違反の理由が含まれること: {message}"
            );
        }

        // 失敗した 3 回は stream へバイト列を書かない。FIN 後に読めるのは最初の 1 件だけ
        writer.finish().await.expect("応答を FIN で閉じられること");
        let bytes = peer
            .recv_uni_data_stream()
            .await
            .expect("応答 stream を読めること");
        assert_end_of_gone_range_entry(&bytes, location);
    })
    .await;
}
