use super::auth_token_cache::AuthTokenCache;
use super::core::Session;
use super::request_id::{
    BoundedRequestIdSet, MAX_TRACKED_REQUEST_ID_GAPS, MAX_TRACKED_REQUEST_IDS, RequestIdGenerator,
    RequestIdTracker,
};
use super::subscription::validation::extract_paused_state;
use super::types::*;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::{SESSION_DUPLICATE_AUTH_TOKEN_ALIAS, SESSION_INVALID_REQUEST_ID};
use crate::message::common::TrackNamespace;
use crate::message_parameter::{
    MessageParameter, MessageParameterValue, MessageParameters, PARAM_LOCATION_FILTER,
};
use crate::{message::common::Location, message_parameter::LocationFilter};

/// FETCH の range 指定 (AbsoluteRangeWithEnd) を持つ MessageParameters を作る
///
/// draft-ietf-moq-transport-23 §9.11 (FETCH): range は LOCATION_FILTER
/// パラメータで指定する。`end.group_id < start.group_id` の場合は delta が
/// 求まらないため panic する (テストフィクスチャの前提)。
fn fetch_range_params(start: Location, end: Location) -> MessageParameters {
    let end_group_delta = end.group_id - start.group_id;
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRangeWithEnd {
            start,
            end_group_delta,
            end_object: end.object_id,
        }),
    });
    params
}

/// FETCH の初回成功応答に載せるパラメータを組み立てる
///
/// draft-ietf-moq-transport-23 §9.3 (REQUEST_OK) / §9.19.17 (LARGEST OBJECT Parameter):
/// FETCH_OK が運べるのは EXPIRES と LARGEST_OBJECT である。応答範囲の終端は
/// LARGEST_OBJECT が要求範囲内ならその値、そうでなければ要求で明示した End Location に
/// なる (§3.2 (Fetch))。
fn fetch_ok_params(largest_object: Location) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.set_largest_object(largest_object.group_id, largest_object.object_id);
    parameters
}

#[test]
fn auth_token_cache_register_and_resolve() {
    let mut cache = AuthTokenCache::new(1024);
    assert!(
        cache
            .try_register(1, 10, vec![1, 2, 3])
            .expect("テストフィクスチャの前提条件を満たす")
    );
    assert_eq!(cache.resolve(1), Some((10, &[1, 2, 3][..])));
    assert_eq!(cache.total_size(), 16 + 3);
}

#[test]
fn auth_token_cache_duplicate_alias() {
    let mut cache = AuthTokenCache::new(1024);
    cache
        .try_register(1, 10, vec![1])
        .expect("テストフィクスチャの前提条件を満たす");
    let err = cache
        .try_register(1, 20, vec![2])
        .expect_err("重複した alias の登録は失敗するはず");
    assert_eq!(err.code, SESSION_DUPLICATE_AUTH_TOKEN_ALIAS);
}

#[test]
fn auth_token_cache_overflow_returns_false() {
    let mut cache = AuthTokenCache::new(16);
    assert!(
        cache
            .try_register(1, 10, vec![])
            .expect("テストフィクスチャの前提条件を満たす")
    );
    assert!(
        !cache
            .try_register(2, 20, vec![0])
            .expect("テストフィクスチャの前提条件を満たす")
    );
}

#[test]
fn auth_token_cache_delete() {
    let mut cache = AuthTokenCache::new(1024);
    cache
        .try_register(1, 10, vec![1, 2, 3])
        .expect("テストフィクスチャの前提条件を満たす");
    cache.delete(1);
    assert!(cache.resolve(1).is_none());
    assert_eq!(cache.total_size(), 0);
}

#[test]
fn request_id_generator_client_yields_even() {
    let mut generator = RequestIdGenerator::new(Role::Client);
    assert_eq!(generator.peek(), 0);
    assert_eq!(generator.next_id(), 0);
    assert_eq!(generator.next_id(), 2);
    assert_eq!(generator.next_id(), 4);
    assert_eq!(generator.peek(), 6);
}

#[test]
fn request_id_generator_server_yields_odd() {
    let mut generator = RequestIdGenerator::new(Role::Server);
    assert_eq!(generator.next_id(), 1);
    assert_eq!(generator.next_id(), 3);
}

/// Request ID の受理判定が「parity が正しく、未使用」と一致すること
///
/// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID) が INVALID_REQUEST_ID を MUST と
/// するのは parity 違反と重複の 2 条件だけであり、到着順は条件に含まれない。
/// 0..=9 の ID からなる長さ 4 以下の全列で、前縁の確定・ストラグラの吸収・
/// 吸収後の重複を網羅する。
#[test]
fn peer_request_tracker_matches_request_id_spec() {
    fn check(role: Role, ids: &[u64]) {
        let parity_base = match role {
            Role::Client => 0,
            Role::Server => 1,
        };
        let mut tracker = RequestIdTracker::new(role);
        let mut seen = alloc::collections::BTreeSet::new();
        for (step, &id) in ids.iter().enumerate() {
            let expected = id % 2 == parity_base && !seen.contains(&id);
            let result = tracker.accept(id);
            assert_eq!(
                result.is_ok(),
                expected,
                "request_id={id} step={step} ids={ids:?} role={role:?}"
            );
            if let Err(err) = result {
                assert_eq!(err.code, SESSION_INVALID_REQUEST_ID);
            }
            if expected {
                seen.insert(id);
            }
        }
        assert_eq!(
            tracker.seen_count(),
            seen.len(),
            "重複を除いた受理数が一致すること: ids={ids:?} role={role:?}"
        );
    }

    for role in [Role::Client, Role::Server] {
        for len in 0..=4usize {
            let combinations = 10usize.pow(len as u32);
            for mut code in 0..combinations {
                let mut ids = Vec::with_capacity(len);
                for _ in 0..len {
                    ids.push((code % 10) as u64);
                    code /= 10;
                }
                check(role, &ids);
            }
        }
    }
}

/// PAUSED パラメータを省略した SUBSCRIBE / PUBLISH は unpaused で始まる
///
/// draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 省略時の既定値は 0
/// (unpaused)。REQUEST_UPDATE / PUBLISH_STATE_NOTIFY の省略だけが現在値の維持である。
#[test]
fn paused_parameter_default_is_unpaused() {
    let params = MessageParameters::new();
    assert!(!extract_paused_state(&params));
}

/// forget_subscription が datagram の object header 提供完了追跡エントリを掃除する
///
/// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability) は object header 提供完了
/// 時刻の保持 (MUST) と timeout 超過での drop (MUST) を規定する。drop 時にエントリを
/// 削除すると同じオブジェクトの再送が新しい object header 提供完了時刻として記録され判定がリセット
/// されるため、本実装では subscription の forget まで保持し、forget 時に掃除する。
#[test]
fn forget_subscription_cleans_datagram_header_complete_entries() {
    use crate::error::REQUEST_INTERNAL_ERROR;
    use crate::message::{ControlMessage, RequestOk, Setup};
    use crate::message_parameter::MessageParameters;
    use crate::parameter::SetupOptions;
    use crate::session::types::SessionState;
    use crate::track_properties::{
        PROP_OBJECT_DELIVERY_TIMEOUT, TrackProperties, TrackProperty, TrackPropertyValue,
    };

    // Session を Established にする (QUIC / client)
    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    // OBJECT_DELIVERY_TIMEOUT=500 を持つ PUBLISH を送信して Pending(Publisher) を作る
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_OBJECT_DELIVERY_TIMEOUT,
        value: TrackPropertyValue::VarInt(500),
    });
    let rid = client
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            track_properties,
        )
        .expect("テストフィクスチャの前提条件を満たす");
    // REQUEST_OK を注入して Established にする
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // datagram を送信して object header 提供完了エントリを作る (timeout が設定されているため)
    client
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    // 他 request のエントリ (掃除対象外) も混在させる。tick 未確定 (None) のエントリも含める
    client
        .timing
        .datagram_header_complete_ms
        .insert((9999, 0, 0), Some(100));
    client
        .timing
        .datagram_header_complete_ms
        .insert((9999, 0, 1), None);
    assert!(
        client
            .timing
            .datagram_header_complete_ms
            .contains_key(&(rid, 0, 0)),
        "datagram 送信で object header 提供完了エントリが作られること"
    );

    // subscription を Terminated にして forget する
    client
        .send_request_error(
            rid,
            REQUEST_INTERNAL_ERROR,
            0,
            crate::message::ReasonPhrase::new("rejected")
                .expect("テストフィクスチャの前提条件を満たす"),
            crate::message::ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = client
        .forget_subscription(rid)
        .expect("cleanup_ready な subscription は forget できること");
    assert_eq!(sub.request_id, rid);
    // 該当 request のエントリのみ掃除され、他 request のエントリは残る
    assert!(
        !client
            .timing
            .datagram_header_complete_ms
            .contains_key(&(rid, 0, 0)),
        "forget_subscription で該当 request の datagram object header 提供完了エントリが掃除されること"
    );
    assert_eq!(
        client.timing.datagram_header_complete_ms.len(),
        2,
        "他 request のエントリは残ること"
    );
}

/// forget 系 API が REQUEST_UPDATE のクレジットカウントエントリを掃除する
///
/// draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES) のクレジット管理に使う
/// `outgoing_request_updates` / `incoming_request_updates` は request の終端時に
/// 掃除されずセッション寿命まで残る。送信側エントリは peer の SETUP の
/// MAX_REQUEST_UPDATES > 0 宣言時のみ、受信側エントリは local の SETUP の
/// MAX_REQUEST_UPDATES > 0 宣言時のみ生成される。
/// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
#[test]
fn forget_subscription_cleans_request_update_credit_entries() {
    use crate::error::REQUEST_INTERNAL_ERROR;
    use crate::message::{ControlMessage, ReasonPhrase, RequestOk, RequestUpdate, Setup};
    use crate::message_parameter::{MessageParameter, MessageParameterValue, PARAM_PAUSED};
    use crate::parameter::{SetupOption, SetupOptionValue, SetupOptions};
    use crate::session::types::SessionState;
    use crate::track_properties::TrackProperties;

    // Session を Established にする (MAX_REQUEST_UPDATES = 1 を local / peer 両方に設定)
    let mut local_opts = SetupOptions::new();
    local_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut peer_opts = SetupOptions::new();
    peer_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut client = Session::new_client(Transport::Quic, local_opts)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup { options: peer_opts }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    // PUBLISH を送信して Pending(Publisher) を作り、REQUEST_OK で Established にする
    let rid = client
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // 送信側エントリ: REQUEST_UPDATE を送信する (subscription で許可される PAUSED を載せる)
    let mut update_params = MessageParameters::new();
    update_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, update_params.clone())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.outgoing_request_updates.contains_key(&rid),
        "REQUEST_UPDATE 送信で outgoing エントリが生成されること"
    );

    // 受信側エントリ: REQUEST_UPDATE を受信する
    // peer (server) が採番する Request ID は奇数であり (draft-ietf-moq-transport-23
    // §6.4.2.1 (Request ID))、購読の Request ID (自側 client の採番) とは別の値になる。
    // 同じ値を載せると重複 Request ID として INVALID_REQUEST_ID で閉じられる。
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: 1,
                parameters: update_params,
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.incoming_request_updates.contains_key(&rid),
        "REQUEST_UPDATE 受信で incoming エントリが生成されること"
    );

    // 他 request のエントリ (掃除対象外) も混在させる
    client.outgoing_request_updates.insert(9999, 1);
    client.incoming_request_updates.insert(9999, 1);

    // subscription を Terminated にして forget する
    client
        .send_request_error(
            rid,
            REQUEST_INTERNAL_ERROR,
            0,
            ReasonPhrase::new("rejected").expect("テストフィクスチャの前提条件を満たす"),
            crate::message::ErrorDetails::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let sub = client
        .forget_subscription(rid)
        .expect("cleanup_ready な subscription は forget できること");
    assert_eq!(sub.request_id, rid);
    // 該当 request のエントリのみ掃除され、他 request のエントリは残る
    assert!(
        !client.outgoing_request_updates.contains_key(&rid),
        "forget_subscription で該当 request の outgoing エントリが掃除されること"
    );
    assert!(
        !client.incoming_request_updates.contains_key(&rid),
        "forget_subscription で該当 request の incoming エントリが掃除されること"
    );
    assert_eq!(
        client.outgoing_request_updates.len(),
        1,
        "他 request の outgoing エントリは残ること"
    );
    assert_eq!(
        client.incoming_request_updates.len(),
        1,
        "他 request の incoming エントリは残ること"
    );
}

/// fetch の forget が REQUEST_UPDATE のクレジットカウントエントリを掃除する
///
/// `forget_subscription_cleans_request_update_credit_entries` の fetch 版。
/// FETCH の REQUEST_UPDATE は subscriber 役のみが送信でき (draft §9.11)、受信は
/// publisher 役限定のため incoming は生成しない。受信側エントリの掃除は publisher 役の
/// subscription テストで検証済み。
/// この節番号・規則は draft 由来であり将来 draft 改定で変わる可能性がある。
#[test]
fn forget_fetch_cleans_request_update_credit_entries() {
    use crate::message::{ControlMessage, RequestOk, Setup, common::Location};
    use crate::message_parameter::MessageParameters;
    use crate::parameter::{SetupOption, SetupOptionValue, SetupOptions};
    use crate::session::types::SessionState;
    use crate::track_properties::TrackProperties;

    // Session を Established にする (MAX_REQUEST_UPDATES = 1 を local / peer 両方に設定)
    let mut local_opts = SetupOptions::new();
    local_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut peer_opts = SetupOptions::new();
    peer_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut client = Session::new_client(Transport::Quic, local_opts)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup { options: peer_opts }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    // FETCH を送信して FETCH_OK で Established にする
    let rid = client
        .send_fetch(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 10,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: fetch_ok_params(Location {
                    group_id: 10,
                    object_id: 0,
                }),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // 送信側エントリ: REQUEST_UPDATE を送信する (FETCH の REQUEST_UPDATE は
    // パラメータなしでも成立する)
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.outgoing_request_updates.contains_key(&rid),
        "REQUEST_UPDATE 送信で outgoing エントリが生成されること"
    );

    // 他 request のエントリ (掃除対象外) も混在させる。受信側エントリ (incoming) は
    // subscriber 役の fetch では REQUEST_UPDATE を受信できないため生成しない
    // (incoming の掃除は publisher 役の subscription テストで検証済み)
    client.outgoing_request_updates.insert(9999, 1);
    client.incoming_request_updates.insert(9999, 1);

    // bidi request stream の FIN は FETCH_OK 受信後の FETCH state を終端させない
    // (draft-ietf-moq-transport-23 §3.2.4)。FETCH データストリームの FIN で
    // Terminated にしてから forget する。
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("bidi request stream を閉じられること");
    client
        .recv_fetch_data_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("FETCH データストリームを閉じられること");
    let fetch = client
        .forget_fetch(rid)
        .expect("Terminated な fetch は forget できること");
    assert_eq!(fetch.request_id, rid);
    // 該当 request のエントリのみ掃除され、他 request のエントリは残る
    assert!(
        !client.outgoing_request_updates.contains_key(&rid),
        "forget_fetch で該当 request の outgoing エントリが掃除されること"
    );
    assert_eq!(
        client.outgoing_request_updates.len(),
        1,
        "他 request の outgoing エントリは残ること"
    );
    assert_eq!(
        client.incoming_request_updates.len(),
        1,
        "他 request の incoming エントリは残ること"
    );
}

/// cleanup 不可状態の subscription では forget してもクレジットエントリが残ること
///
/// `forget_subscription` は cleanup_ready (Terminated かつ drain 終了等) でない限り
/// `None` を返し、掃除も行わない。Established の subscription は REQUEST_UPDATE の
/// 送受信が可能なため、エントリ生成後に forget が失敗しても両エントリが残ることを
/// 検証する。
#[test]
fn forget_subscription_does_not_clean_credit_entries_when_not_cleanup_ready() {
    use crate::message::{ControlMessage, RequestOk, RequestUpdate, Setup};
    use crate::message_parameter::{MessageParameter, MessageParameterValue, PARAM_PAUSED};
    use crate::parameter::{SetupOption, SetupOptionValue, SetupOptions};
    use crate::session::types::SessionState;
    use crate::track_properties::TrackProperties;

    // Session を Established にする (MAX_REQUEST_UPDATES = 1 を local / peer 両方に設定)
    let mut local_opts = SetupOptions::new();
    local_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut peer_opts = SetupOptions::new();
    peer_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut client = Session::new_client(Transport::Quic, local_opts)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup { options: peer_opts }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    // PUBLISH を送信して REQUEST_OK で Established にする (cleanup 不可の状態)
    let rid = client
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // エントリを生成する (送信側: REQUEST_UPDATE 送信、受信側: REQUEST_UPDATE 受信)
    let mut update_params = MessageParameters::new();
    update_params.push(MessageParameter {
        param_type: PARAM_PAUSED,
        value: MessageParameterValue::Uint8(1),
    });
    client
        .send_request_update(rid, update_params.clone())
        .expect("テストフィクスチャの前提条件を満たす");
    // peer (server) が採番する Request ID は奇数であり (draft-ietf-moq-transport-23
    // §6.4.2.1 (Request ID))、購読の Request ID (自側 client の採番) とは別の値になる。
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestUpdate(RequestUpdate {
                request_id: 1,
                parameters: update_params,
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.outgoing_request_updates.contains_key(&rid)
            && client.incoming_request_updates.contains_key(&rid),
        "REQUEST_UPDATE 送受信で両エントリが生成されること"
    );

    // Established のまま forget すると None が返り、エントリは掃除されない
    assert!(
        client.forget_subscription(rid).is_none(),
        "cleanup 不可の subscription は forget できないこと"
    );
    assert!(
        client.outgoing_request_updates.contains_key(&rid)
            && client.incoming_request_updates.contains_key(&rid),
        "forget 失敗時は両エントリが残ること"
    );
}

/// cleanup 不可状態の fetch では forget してもクレジットエントリが残ること
///
/// `forget_fetch` は subscriber 側の fetch が Terminated でない限り `None` を返し、
/// 掃除も行わない。Established の fetch は REQUEST_UPDATE の送信が可能なため、
/// エントリ生成後に forget が失敗しても outgoing エントリが残ることを検証する。
/// incoming エントリは subscriber 役の fetch では生成できないため対象外。
#[test]
fn forget_fetch_does_not_clean_credit_entries_when_not_finished() {
    use crate::message::{ControlMessage, RequestOk, Setup, common::Location};
    use crate::message_parameter::MessageParameters;
    use crate::parameter::{SetupOption, SetupOptionValue, SetupOptions};
    use crate::session::types::SessionState;
    use crate::track_properties::TrackProperties;

    // Session を Established にする (MAX_REQUEST_UPDATES = 1 を local / peer 両方に設定)
    let mut local_opts = SetupOptions::new();
    local_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut peer_opts = SetupOptions::new();
    peer_opts.push(SetupOption {
        option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
        value: SetupOptionValue::VarInt(1),
    });
    let mut client = Session::new_client(Transport::Quic, local_opts)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup { options: peer_opts }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    // FETCH を送信して FETCH_OK で Established にする (cleanup 不可の状態)
    let rid = client
        .send_fetch(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 10,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: fetch_ok_params(Location {
                    group_id: 10,
                    object_id: 0,
                }),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // エントリを生成する (送信側: REQUEST_UPDATE 送信)
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.outgoing_request_updates.contains_key(&rid),
        "REQUEST_UPDATE 送信で outgoing エントリが生成されること"
    );

    // Established のまま forget すると None が返り、エントリは掃除されない
    assert!(
        client.forget_fetch(rid).is_none(),
        "cleanup 不可の fetch は forget できないこと"
    );
    assert!(
        client.outgoing_request_updates.contains_key(&rid),
        "forget 失敗時は outgoing エントリが残ること"
    );
}

/// tick 時の未確定エントリ確定が Pending 集合のみで行われる
///
/// `datagram_header_complete_ms` は forget まで保持されるため件数が増えても
/// tick 走査は Pending (未確定) のみに限定される。tick 前送信は None + Pending 登録、
/// tick で確定して Pending から除去、tick 後送信は直接 Some で Pending 登録なし、
/// 同一オブジェクトの再送は初回時刻を上書きしないことを検証する。
#[test]
fn datagram_pending_entries_determined_on_tick() {
    use crate::message::{ControlMessage, RequestOk, Setup};
    use crate::message_parameter::MessageParameters;
    use crate::parameter::SetupOptions;
    use crate::session::types::SessionState;
    use crate::track_properties::{
        PROP_OBJECT_DELIVERY_TIMEOUT, TrackProperties, TrackProperty, TrackPropertyValue,
    };

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_OBJECT_DELIVERY_TIMEOUT,
        value: TrackPropertyValue::VarInt(500),
    });
    let rid = client
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            track_properties,
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    // tick 前の送信は未確定 (None) で Pending 登録される
    client
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client.timing.datagram_header_complete_ms.get(&(rid, 0, 0)),
        Some(&None),
        "tick 前のエントリは未確定であること"
    );
    assert!(
        client.timing.datagram_pending_ms.contains(&(rid, 0, 0)),
        "tick 前のエントリは Pending 登録されること"
    );

    // tick で確定し Pending から除去される
    client.tick(1_000);
    assert_eq!(
        client.timing.datagram_header_complete_ms.get(&(rid, 0, 0)),
        Some(&Some(1_000)),
        "tick で未確定エントリが確定すること"
    );
    assert!(
        client.timing.datagram_pending_ms.is_empty(),
        "確定後は Pending が空になること"
    );

    // tick 後の送信は直接確定時刻で Pending 登録なし
    client
        .send_object_datagram(rid, 0, 1, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client.timing.datagram_header_complete_ms.get(&(rid, 0, 1)),
        Some(&Some(1_000)),
        "tick 後のエントリは確定時刻で作られること"
    );
    assert!(
        client.timing.datagram_pending_ms.is_empty(),
        "確定済み送信では Pending 登録されないこと"
    );

    // 同一オブジェクトの再送は初回時刻を上書きしない (timeout=500 のため 200ms 後に再送)
    client.tick(1_200);
    client
        .send_object_datagram(rid, 0, 0, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        client.timing.datagram_header_complete_ms.get(&(rid, 0, 0)),
        Some(&Some(1_000)),
        "再送で初回時刻が上書きされないこと"
    );
}

/// subscription 単位の上限超過で最古 Group から丸ごと破棄される
///
/// 長期ライブ配信で追跡エントリが無制限に増加しないこと、破棄後に件数が上限に収まり
/// 新規エントリが記録されることを検証する。破棄範囲の再送は新規扱いで再計時される。
#[test]
fn datagram_tracking_evicts_oldest_group_over_subscription_cap() {
    use super::core::MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION;
    use crate::message::{ControlMessage, RequestOk, Setup};
    use crate::message_parameter::MessageParameters;
    use crate::parameter::SetupOptions;
    use crate::session::types::SessionState;
    use crate::track_properties::{
        PROP_OBJECT_DELIVERY_TIMEOUT, TrackProperties, TrackProperty, TrackPropertyValue,
    };

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(client.state(), SessionState::Established);

    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_OBJECT_DELIVERY_TIMEOUT,
        value: TrackPropertyValue::VarInt(500),
    });
    let rid = client
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            track_properties,
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    client.tick(1_000);

    // 上限いっぱいまで Group 0..MAX を直接登録する (送信経路では時間がかかるため)
    for group_id in 0..MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION as u64 {
        client
            .timing
            .datagram_header_complete_ms
            .insert((rid, group_id, 0), Some(1_000));
    }
    assert_eq!(
        client.timing.datagram_header_complete_ms.len(),
        MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION,
        "上限いっぱいの前提条件を満たすこと"
    );

    // 新規 Group の送信で最古 Group が丸ごと破棄される
    let new_group = MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION as u64;
    client
        .send_object_datagram(rid, new_group, 0, None, None, false)
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        !client
            .timing
            .datagram_header_complete_ms
            .contains_key(&(rid, 0, 0)),
        "上限超過で最古 Group が破棄されること"
    );
    assert!(
        client
            .timing
            .datagram_header_complete_ms
            .contains_key(&(rid, new_group, 0)),
        "新規エントリが記録されること"
    );
    assert_eq!(
        client.timing.datagram_header_complete_ms.len(),
        MAX_DATAGRAM_TRACKING_ENTRIES_PER_SUBSCRIPTION,
        "破棄後は件数が上限に収まること"
    );
}

/// RequestIdTracker は飛び ID の保持数を上限に収め、前縁に近い ID の重複検出を維持する
///
/// draft-ietf-moq-transport-23 §6.4.2.1 (Request ID) が INVALID_REQUEST_ID でのセッション
/// 終了を MUST とするのは parity 違反と重複の 2 条件だけである。上限超過時もセッションを
/// 閉じず、最も遠い index の記録だけを捨てる。前縁に近い index は残るため、前縁が埋まった
/// ときに連続分を吸収でき、重複判定も維持される。
#[test]
fn peer_request_tracker_bounds_out_of_order_ids_and_detects_duplicates() {
    const CAP: u64 = MAX_TRACKED_REQUEST_ID_GAPS as u64;
    // 上限を超える数の飛び ID を、front を確定させずに受理する
    let total = CAP + 64;
    let mut tracker = RequestIdTracker::new(Role::Client);
    for i in 1..=total {
        tracker
            .accept(i * 2)
            .expect("上限を超えても未到達 request_id は受理されること");
    }
    assert_eq!(
        tracker.tracked_gap_count(),
        MAX_TRACKED_REQUEST_ID_GAPS,
        "飛び ID の保持数は上限に収まること"
    );
    assert_eq!(
        tracker.seen_count(),
        total as usize,
        "上限超過で記録を捨てても累計受理数は維持されること"
    );

    // 前縁に近い id (index 1) は残っており、再受信を重複として拒否する
    let err = tracker
        .accept(2)
        .expect_err("保持している id の再受信は重複として拒否されること");
    assert_eq!(err.code, SESSION_INVALID_REQUEST_ID);

    // 最も遠い id は上限超過で記録が捨てられており、再受信は新しい受理になる
    tracker
        .accept(total * 2)
        .expect("記録を捨てた id の再受信は未記録として受理されること");
    assert_eq!(
        tracker.seen_count(),
        total as usize + 1,
        "捨てた id の再受信は累計受理数に数えること"
    );

    // parity 違反は従来どおり拒否される
    let err = tracker.accept(1).expect_err("parity 違反は拒否されること");
    assert_eq!(err.code, SESSION_INVALID_REQUEST_ID);

    // id=0 の受理で front が確定し、残っている連続分を吸収する
    tracker.accept(0).expect("front 確定の受理に成功すること");
    assert_eq!(
        tracker.tracked_gap_count(),
        0,
        "前縁から連続する保持分は吸収されること"
    );
    assert_eq!(
        tracker.seen_count(),
        total as usize + 2,
        "吸収しても累計受理数は維持されること"
    );

    // 吸収後は前縁以下の id が重複として拒否される
    let err = tracker
        .accept(2)
        .expect_err("吸収済み id の再受信は重複として拒否されること");
    assert_eq!(err.code, SESSION_INVALID_REQUEST_ID);
    // 前縁より先の新しい id は受理できる
    tracker
        .accept((CAP + 1) * 2)
        .expect("前縁より先の新しい id は受理されること");
}

/// セッション寿命まで保持する Request ID 集合は古い id から捨てて有界に保つ
///
/// 終端済み / 拒否済み request の遅延通知を吸収する集合が増え続けないことを確認する。
/// 新しい id ほど遅延通知が届く可能性が高いため、上限超過時は小さい id から捨てる。
#[test]
fn bounded_request_id_set_evicts_the_oldest_ids() {
    let mut set = BoundedRequestIdSet::new();
    let total = MAX_TRACKED_REQUEST_IDS as u64 + 10;
    for id in 0..total {
        set.insert(id);
    }
    assert_eq!(
        set.len(),
        MAX_TRACKED_REQUEST_IDS,
        "保持件数は上限に収まること"
    );
    assert!(!set.contains(&0), "最も古い id は上限超過で捨てられること");
    assert!(
        !set.contains(&9),
        "上限を超えた分の古い id は捨てられること"
    );
    assert!(set.contains(&10), "上限内の新しい id は残ること");
    assert!(set.contains(&(total - 1)), "最後に追加した id は残ること");
    assert!(set.remove(&10), "記録済みの id は削除できること");
    assert!(!set.remove(&10), "削除済みの id は二重に削除できないこと");
    assert!(!set.contains(&10), "削除した id は引けないこと");
    // 同じ id の再挿入は件数を増やさない
    set.insert(total - 1);
    assert_eq!(
        set.len(),
        MAX_TRACKED_REQUEST_IDS - 1,
        "重複挿入で件数が増えないこと"
    );
}

/// 購読索引の登録・削除ヘルパの契約を検証する
///
/// `register_subscription` は `subscriptions` と `subscriptions_by_track` を同時に更新し、
/// `remove_subscription_track_index` は 1 件削除では key を残し、最後の 1 件で key ごと消し、
/// 未知 key では no-op になる。`subscriptions_by_track` は pub(super) のため
/// integration test からは観測できず、ここで固定する。
#[test]
fn register_and_remove_subscription_track_index_contracts() {
    use crate::message::{ControlMessage, Setup};
    use crate::parameter::SetupOptions;

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");

    let key = (
        TrackNamespace::new(vec![b"live".to_vec()]).expect("テストフィクスチャの前提条件を満たす"),
        b"cam".to_vec(),
        TrackRole::Subscriber,
    );
    let rid1 = client
        .send_subscribe(key.0.clone(), key.1.clone(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let rid2 = client
        .send_subscribe(key.0.clone(), key.1.clone(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    // register_subscription が subscriptions と subscriptions_by_track を同時に更新する
    assert!(client.subscription(rid1).is_some());
    assert!(client.subscription(rid2).is_some());
    assert_eq!(
        client.aliases.subscriptions_by_track.get(&key),
        Some(&vec![rid1, rid2])
    );

    // 1 件削除では同じ key の他 subscription が残る
    client.remove_subscription_track_index(rid1, &key);
    assert_eq!(
        client.aliases.subscriptions_by_track.get(&key),
        Some(&vec![rid2])
    );

    // 最後の 1 件削除で key ごと消える
    client.remove_subscription_track_index(rid2, &key);
    assert!(client.aliases.subscriptions_by_track.get(&key).is_none());

    // 未知 key への削除は no-op
    client.remove_subscription_track_index(rid1, &key);
    assert!(client.aliases.subscriptions_by_track.get(&key).is_none());
}

// ─── ローカル専用エラーコードの wire 流出防止 ──────────────────────

/// SETUP を交換して Established にした client / server ペアを返す
fn establish_pair_for_local_code_tests() -> (Session, Session) {
    use crate::parameter::SetupOptions;

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let mut server = Session::new_server(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let c_setup = take_send_control_for_local_code_tests(&mut client);
    let s_setup = take_send_control_for_local_code_tests(&mut server);
    server
        .recv_control(c_setup)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(s_setup)
        .expect("テストフィクスチャの前提条件を満たす");
    (client, server)
}

fn take_send_control_for_local_code_tests(s: &mut Session) -> crate::message::ControlMessage {
    while let Some(e) = s.poll_event() {
        if let SessionEvent::SendControl(msg) = e {
            return msg;
        }
    }
    panic!("SendControl イベントが期待されたが発行されなかった");
}

fn take_send_request_for_local_code_tests(s: &mut Session) -> crate::message::ControlMessage {
    while let Some(e) = s.poll_event() {
        if let SessionEvent::SendRequest { message, .. } = e {
            return message;
        }
    }
    panic!("SendRequest イベントが期待されたが発行されなかった");
}

fn take_send_on_stream_for_local_code_tests(s: &mut Session) -> crate::message::ControlMessage {
    while let Some(e) = s.poll_event() {
        if let SessionEvent::SendOnStream { message, .. } = e {
            return message;
        }
    }
    panic!("SendOnStream イベントが期待されたが発行されなかった");
}

/// publisher 役 subscription を 1 本確立した server を返す
fn establish_publisher_subscription_for_local_code_tests() -> (Session, Session, u64) {
    use crate::track_properties::TrackProperties;

    let (mut client, mut server) = establish_pair_for_local_code_tests();
    let rid = client
        .send_subscribe(
            TrackNamespace::new(vec![b"live".to_vec()]).expect("有効な namespace"),
            b"cam".to_vec(),
            MessageParameters::new(),
        )
        .expect("SUBSCRIBE に成功すること");
    let sub_msg = take_send_request_for_local_code_tests(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK に成功すること");
    let _ = take_send_on_stream_for_local_code_tests(&mut server);
    (client, server, rid)
}

/// close はローカル専用コードを SESSION_INTERNAL_ERROR に置換する
#[test]
fn close_replaces_local_error_code_with_internal_error() {
    use crate::error::{SESSION_INTERNAL_ERROR, SESSION_LOCAL_FILTER_MISMATCH};
    let (mut client, _server) = establish_pair_for_local_code_tests();
    client.close(SESSION_LOCAL_FILTER_MISMATCH, "local filter mismatch");
    let mut code = None;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::CloseSession(err) = ev {
            code = Some(err.code);
        }
    }
    assert_eq!(
        code,
        Some(SESSION_INTERNAL_ERROR),
        "close はローカルコードを SESSION_INTERNAL_ERROR に置換すること"
    );
}

/// fail はローカル専用コードを SESSION_INTERNAL_ERROR に置換する
#[test]
fn fail_replaces_local_error_code_with_internal_error() {
    use crate::error::{SESSION_INTERNAL_ERROR, SESSION_LOCAL_DATAGRAM_TIMEOUT};
    let (mut client, _server) = establish_pair_for_local_code_tests();
    client.fail(SessionError::new(
        SESSION_LOCAL_DATAGRAM_TIMEOUT,
        "local datagram timeout",
    ));
    let mut code = None;
    while let Some(ev) = client.poll_event() {
        if let SessionEvent::CloseSession(err) = ev {
            code = Some(err.code);
        }
    }
    assert_eq!(code, Some(SESSION_INTERNAL_ERROR));
}

/// send_request_error はローカル専用コードを REQUEST_INTERNAL_ERROR に置換する
#[test]
fn send_request_error_replaces_local_error_code_with_request_internal_error() {
    use crate::error::{REQUEST_INTERNAL_ERROR, SESSION_LOCAL_FILTER_MISMATCH};
    use crate::message::ReasonPhrase;
    let (_client, mut server, rid) = establish_publisher_subscription_for_local_code_tests();
    server
        .send_request_error(
            rid,
            SESSION_LOCAL_FILTER_MISMATCH,
            0,
            ReasonPhrase::new("local filter mismatch").expect("有効な reason"),
            crate::message::ErrorDetails::new(),
        )
        .expect("REQUEST_ERROR の送信に成功すること");
    match take_send_on_stream_for_local_code_tests(&mut server) {
        crate::message::ControlMessage::RequestError(e) => {
            assert_eq!(e.error_code, REQUEST_INTERNAL_ERROR);
        }
        other => panic!("RequestError が期待される: {other:?}"),
    }
}

/// send_publish_done はローカル専用コードを PUBLISH_DONE_INTERNAL_ERROR に置換する
#[test]
fn send_publish_done_replaces_local_error_code_with_publish_done_internal_error() {
    use crate::error::{PUBLISH_DONE_INTERNAL_ERROR, SESSION_LOCAL_FILTER_MISMATCH};
    use crate::message::ReasonPhrase;
    let (_client, mut server, rid) = establish_publisher_subscription_for_local_code_tests();
    server
        .send_publish_done(
            rid,
            SESSION_LOCAL_FILTER_MISMATCH,
            0,
            ReasonPhrase::new("local filter mismatch").expect("有効な reason"),
        )
        .expect("PUBLISH_DONE の送信に成功すること");
    match take_send_on_stream_for_local_code_tests(&mut server) {
        crate::message::ControlMessage::PublishDone(pd) => {
            assert_eq!(pd.status_code, PUBLISH_DONE_INTERNAL_ERROR);
        }
        other => panic!("PublishDone が期待される: {other:?}"),
    }
}

/// reset_outgoing_data_stream_with_code はローカル専用コードを STREAM_INTERNAL_ERROR に置換する
#[test]
fn reset_with_code_replaces_local_error_code_with_stream_internal_error() {
    use crate::error::{SESSION_LOCAL_FILTER_MISMATCH, STREAM_INTERNAL_ERROR};
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};
    let (_client, mut server, rid) = establish_publisher_subscription_for_local_code_tests();
    let stream_id = DataStreamId(50);
    server
        .send_subgroup_header(
            stream_id,
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("SUBGROUP_HEADER の送信に成功すること");
    server
        .reset_outgoing_data_stream_with_code(stream_id, SESSION_LOCAL_FILTER_MISMATCH)
        .expect("RESET_STREAM の送信に成功すること");
    let mut error_code = None;
    while let Some(ev) = server.poll_event() {
        if let SessionEvent::ResetDataStream {
            error_code: code, ..
        } = ev
        {
            error_code = Some(code);
        }
    }
    assert_eq!(error_code, Some(STREAM_INTERNAL_ERROR));

    // reset_outgoing_data_stream_at_with_code 経由でも同じ置換が行われる
    let at_stream_id = DataStreamId(51);
    server
        .send_subgroup_header(
            at_stream_id,
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 1,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("SUBGROUP_HEADER の送信に成功すること");
    server
        .reset_outgoing_data_stream_at_with_code(
            at_stream_id,
            SESSION_LOCAL_FILTER_MISMATCH,
            Some(0),
        )
        .expect("RESET_STREAM_AT の送信に成功すること");
    let mut error_code = None;
    while let Some(ev) = server.poll_event() {
        if let SessionEvent::ResetDataStream {
            error_code: code, ..
        } = ev
        {
            error_code = Some(code);
        }
    }
    assert_eq!(error_code, Some(STREAM_INTERNAL_ERROR));
}

/// ローカル variant は `as_session_error()` が `None` を返す
#[test]
fn local_send_request_error_has_no_session_error() {
    use super::types::SendRequestError;
    assert!(
        SendRequestError::LocalFilterMismatch
            .as_session_error()
            .is_none()
    );
    assert!(
        SendRequestError::LocalDatagramTimeout
            .as_session_error()
            .is_none()
    );
    assert!(
        SendRequestError::PeerGoawayReceived
            .as_session_error()
            .is_none()
    );
}

/// 受信 subgroup Object のフィルタテスト用に client / server を指定の SetupOptions で
/// Established にする
fn establish_pair_for_data_tests(
    client_opts: crate::parameter::SetupOptions,
    server_opts: crate::parameter::SetupOptions,
) -> (Session, Session) {
    let mut client = Session::new_client(Transport::WebTransport, client_opts)
        .expect("テストフィクスチャの前提条件を満たす");
    let mut server = Session::new_server(Transport::WebTransport, server_opts)
        .expect("テストフィクスチャの前提条件を満たす");
    let c_setup = take_send_control_for_local_code_tests(&mut client);
    let s_setup = take_send_control_for_local_code_tests(&mut server);
    server
        .recv_control(c_setup)
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(s_setup)
        .expect("テストフィクスチャの前提条件を満たす");
    (client, server)
}

/// MAX_FILTER_RANGES を宣言する server 用 SetupOptions を作る
fn max_filter_options_for_data_tests() -> crate::parameter::SetupOptions {
    use crate::parameter::{SETUP_OPTION_MAX_FILTER_RANGES, SetupOption, SetupOptionValue};

    let mut opts = crate::parameter::SetupOptions::new();
    opts.push(SetupOption {
        option_type: SETUP_OPTION_MAX_FILTER_RANGES,
        value: SetupOptionValue::VarInt(8),
    });
    opts
}

/// 1 つの Range を持つ Range Filter パラメータを作る (param_type, set_id, start, end)
fn object_range_filter_for_data_tests(
    param_type: u64,
    set_id: u8,
    start: u64,
    end: u64,
) -> MessageParameter {
    let mut bytes = vec![set_id];
    crate::varint::encode(start, &mut bytes);
    crate::varint::encode(end - start, &mut bytes);
    MessageParameter {
        param_type,
        value: MessageParameterValue::LengthPrefixed(bytes),
    }
}

/// client (subscriber) の subscription を 1 本 Established にする
fn establish_subscriber_subscription_for_data_tests(
    client: &mut Session,
    server: &mut Session,
    alias: u64,
    parameters: MessageParameters,
) -> u64 {
    use crate::track_properties::TrackProperties;

    let rid = client
        .send_subscribe(
            TrackNamespace::new(vec![b"live".to_vec()]).expect("有効な namespace"),
            b"cam".to_vec(),
            parameters,
        )
        .expect("SUBSCRIBE に成功すること");
    let sub_msg = take_send_request_for_local_code_tests(client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(rid, alias, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK に成功すること");
    let ok_msg = take_send_on_stream_for_local_code_tests(server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");
    rid
}

/// Malformed Track 検出時は同じ Track の全 subscription を終端すること
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 2 は FIN 済み Subgroup への
/// 最終 Object ID 超過を Malformed とする。同一 Subgroup の再オープンは禁止されるため
/// この条件は公開 API の通常手順では到達しない防御的検出であり、tracker に FIN 状態を
/// 直接記録して帰属先の決定ロジックを検証する。帰属先の subscription だけでなく、
/// 同じ Track の stream 所有者も sibling として終端される。
#[test]
fn malformed_object_after_fin_terminates_all_track_subscriptions() {
    use crate::error::{SESSION_PROTOCOL_VIOLATION, STREAM_MALFORMED_TRACK};
    use crate::message_parameter::PARAM_OBJECTID_FILTER;
    use crate::stream::decoder::DecodedSubgroupObject;
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};

    let (mut client, mut server) = establish_pair_for_data_tests(
        crate::parameter::SetupOptions::new(),
        max_filter_options_for_data_tests(),
    );
    // rid1 は Object ID [0, 9] のみ通し、rid2 は unfiltered で Object ID=50 が帰属する
    let mut params1 = MessageParameters::new();
    params1.push(object_range_filter_for_data_tests(
        PARAM_OBJECTID_FILTER,
        0,
        0,
        9,
    ));
    let rid1 =
        establish_subscriber_subscription_for_data_tests(&mut client, &mut server, 5000, params1);
    let rid2 = establish_subscriber_subscription_for_data_tests(
        &mut client,
        &mut server,
        5000,
        MessageParameters::new(),
    );

    // header は最初の候補 rid1 に受理される
    let stream_id = DataStreamId(900);
    let header = SubgroupHeader {
        track_alias: 5000,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(7),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, header.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("subgroup header の受理に成功すること"),
        TrackDataAcceptance::Accepted
    );

    // FIN 済み Subgroup の最終 Object ID を tracker に記録する (再オープン禁止により
    // 公開 API の通常手順では到達しない状態を直接作る)
    client
        .peer_subgroups
        .mark_fin(5000, 0, 7, Some(5))
        .expect("FIN 状態の記録に成功すること");

    // Object ID=50 は rid1 が不合格、rid2 が合格する。Malformed 検出はフィルタ判定より
    // 優先され、同じ Track の rid2 と rid1 がともに終端される
    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 50,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect_err("FIN 済み Subgroup への Object は Malformed Track になること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client
            .subscription(rid2)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "Object の帰属先 rid2 が Terminated になること"
    );
    assert_eq!(
        client
            .subscription(rid1)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "同じ Track の stream 所有者 rid1 も Terminated になること"
    );
    // 検出した data stream の ResetDataStream が 1 回だけ発行されること
    let mut reset_data_streams = 0;
    while let Some(event) = client.poll_event() {
        match event {
            SessionEvent::ResetDataStream {
                stream_id: reset_stream_id,
                error_code,
                ..
            } => {
                assert_eq!(
                    reset_stream_id, stream_id,
                    "ResetDataStream の対象 stream_id が一致すること"
                );
                assert_eq!(error_code, STREAM_MALFORMED_TRACK);
                reset_data_streams += 1;
            }
            SessionEvent::CloseSession(err) => panic!("CloseSession が発行された: {err:?}"),
            _ => {}
        }
    }
    assert_eq!(
        reset_data_streams, 1,
        "検出した data stream の ResetDataStream が 1 回だけ発行されること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// フィルタ不通過 Object でも Malformed Track (条件 2) が FilteredOut より優先されること
///
/// Malformed の検出はフィルタ判定に依存させない。公開 API では再オープン禁止により
/// 到達しないため、tracker に FIN 状態を直接記録して検証する。
#[test]
fn malformed_after_fin_takes_precedence_over_filtered_out() {
    use crate::error::SESSION_PROTOCOL_VIOLATION;
    use crate::message_parameter::PARAM_OBJECTID_FILTER;
    use crate::stream::decoder::DecodedSubgroupObject;
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};

    let (mut client, mut server) = establish_pair_for_data_tests(
        crate::parameter::SetupOptions::new(),
        max_filter_options_for_data_tests(),
    );
    // Object ID [0, 9] のみ通すため、Object ID=50 はフィルタ不通過になる
    let mut params = MessageParameters::new();
    params.push(object_range_filter_for_data_tests(
        PARAM_OBJECTID_FILTER,
        0,
        0,
        9,
    ));
    let rid =
        establish_subscriber_subscription_for_data_tests(&mut client, &mut server, 5001, params);

    let stream_id = DataStreamId(901);
    let header = SubgroupHeader {
        track_alias: 5001,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, header.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("subgroup header の受理に成功すること"),
        TrackDataAcceptance::Accepted
    );

    client
        .peer_subgroups
        .mark_fin(5001, 0, 0, Some(5))
        .expect("FIN 状態の記録に成功すること");

    // フィルタ不通過で本来 FilteredOut になる Object でも Malformed を優先して Err にする
    let err = client
        .recv_subgroup_object(
            stream_id,
            &DecodedSubgroupObject {
                object_id: 50,
                payload_length: 1,
                status: None,
                properties_bytes: None,
            },
        )
        .expect_err("フィルタ不通過でも Malformed Track は Err になること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client
            .subscription(rid)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "Malformed として subscription が Terminated になること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// FIN 時の `mark_fin` 失敗 (条件 3) で同じ Track の全 subscription が終端されること
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 3 は同一 Subgroup が複数
/// stream で FIN され最終 Object が異なる場合を Malformed とする。公開 API では
/// 再オープン禁止により通常手順で到達しないため、tracker に 1 回目の FIN を直接記録して
/// 検証する。終端対象は Object を受理した帰属先に加えて、同じ Track の stream 所有者も含む。
#[test]
fn malformed_mark_fin_failure_terminates_all_track_subscriptions() {
    use crate::error::{SESSION_PROTOCOL_VIOLATION, STREAM_MALFORMED_TRACK};
    use crate::message_parameter::PARAM_OBJECTID_FILTER;
    use crate::stream::decoder::DecodedSubgroupObject;
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};

    let (mut client, mut server) = establish_pair_for_data_tests(
        crate::parameter::SetupOptions::new(),
        max_filter_options_for_data_tests(),
    );
    // rid1 は Object ID [0, 9] のみ通し、Object ID=50 は rid2 (unfiltered) に帰属する
    let mut params1 = MessageParameters::new();
    params1.push(object_range_filter_for_data_tests(
        PARAM_OBJECTID_FILTER,
        0,
        0,
        9,
    ));
    let rid1 =
        establish_subscriber_subscription_for_data_tests(&mut client, &mut server, 5002, params1);
    let rid2 = establish_subscriber_subscription_for_data_tests(
        &mut client,
        &mut server,
        5002,
        MessageParameters::new(),
    );

    let stream_id = DataStreamId(902);
    let header = SubgroupHeader {
        track_alias: 5002,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, header.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("subgroup header の受理に成功すること"),
        TrackDataAcceptance::Accepted
    );
    assert_eq!(
        client
            .recv_subgroup_object(
                stream_id,
                &DecodedSubgroupObject {
                    object_id: 50,
                    payload_length: 1,
                    status: None,
                    properties_bytes: None,
                },
            )
            .expect("Object 受信に失敗しないこと"),
        TrackDataAcceptance::Accepted,
        "Object ID=50 は rid2 に帰属すること"
    );

    // 同一 Subgroup の 1 回目の FIN (最終 Object ID=5) を tracker に直接記録する
    // (再オープン禁止により公開 API の通常手順では到達しない状態を直接作る)
    client
        .peer_subgroups
        .mark_fin(5002, 0, 0, Some(5))
        .expect("FIN 状態の記録に成功すること");

    // 2 回目の FIN が異なる最終 Object ID=50 を主張するため条件 3 で Malformed になる。
    // 検出経路は FIN のため ResetDataStream は発行されず、同じ Track の rid2 と rid1 が
    // ともに終端される
    let err = client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect_err("同一 Subgroup の最終 Object 不一致は Malformed Track になること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client
            .subscription(rid2)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "Malformed の終端対象が Object の帰属先 rid2 になること"
    );
    assert_eq!(
        client
            .subscription(rid1)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "同じ Track の stream 所有者 rid1 も Terminated になること"
    );
    // stream は incoming から除去済みなので、mark_fin 失敗の終端経路でも所有者の
    // open 中の受信 stream 数が戻っている必要がある (残ると cleanup_ready が張り付く)
    assert_eq!(
        client
            .subscription(rid1)
            .expect("subscription が存在すること")
            .stream_counts
            .open_incoming_subgroup_count,
        0,
        "mark_fin 失敗の終端経路でも所有者 rid1 の open 中の受信 stream 数が戻ること"
    );

    // FIN 経路で検出したため ResetDataStream は発行されず、rid1 / rid2 の両方へ
    // cancel と RequestTerminated が 1 回ずつ発行されること
    let mut reset_data_streams = 0;
    let mut cancels = vec![];
    let mut terminations = vec![];
    while let Some(event) = client.poll_event() {
        match event {
            SessionEvent::ResetDataStream { .. } => reset_data_streams += 1,
            SessionEvent::StopSendingRequestStream {
                request_id,
                error_code,
            } => {
                assert_eq!(
                    error_code, STREAM_MALFORMED_TRACK,
                    "request_id={request_id} の STOP_SENDING error code が STREAM_MALFORMED_TRACK であること"
                );
                cancels.push((request_id, "stop_sending"));
            }
            SessionEvent::ResetRequestStream {
                request_id,
                error_code,
            } => {
                assert_eq!(
                    error_code, STREAM_MALFORMED_TRACK,
                    "request_id={request_id} の RESET_STREAM error code が STREAM_MALFORMED_TRACK であること"
                );
                cancels.push((request_id, "reset"));
            }
            SessionEvent::RequestTerminated {
                request_id,
                reason: TerminationReason::MalformedTrack { .. },
                ..
            } => terminations.push(request_id),
            SessionEvent::CloseSession(err) => panic!("CloseSession が発行された: {err:?}"),
            _ => {}
        }
    }
    assert_eq!(
        reset_data_streams, 0,
        "FIN で検出した malformed 終端では ResetDataStream を発行しないこと"
    );
    terminations.sort_unstable();
    let mut expected = vec![rid1, rid2];
    expected.sort_unstable();
    // request ごとに STOP_SENDING → RESET_STREAM の順で 1 回ずつであること
    for rid in [rid1, rid2] {
        let kinds: Vec<&'static str> = cancels
            .iter()
            .filter(|(request_id, _)| *request_id == rid)
            .map(|(_, kind)| *kind)
            .collect();
        assert_eq!(
            kinds,
            vec!["stop_sending", "reset"],
            "rid={rid} に STOP_SENDING → RESET_STREAM の順で 1 回ずつ発行されること"
        );
    }
    assert_eq!(
        terminations, expected,
        "rid1 / rid2 のそれぞれに RequestTerminated が 1 回ずつ発行されること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

/// キャンセル済み所有者の FIN 破棄分岐でも tracker を終端状態にし、条件 3 不一致で
/// `mark_fin` が失敗した場合は reset として同一 Subgroup の再オープンを妨げないこと
///
/// 公開 API の通常手順では同一 Subgroup の FIN 済み再オープンは禁止されるため、
/// tracker に 1 回目の FIN を直接記録して条件 3 不一致を成立させる。
#[test]
fn discarded_fin_marks_tracker_terminal_and_allows_reopen() {
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};
    use crate::subgroup_tracker::SubgroupStreamState;

    let (mut client, mut server) = establish_pair_for_data_tests(
        crate::parameter::SetupOptions::new(),
        max_filter_options_for_data_tests(),
    );
    // rid1 (最初の候補) が stream 所有者、rid2 が再オープン時の受理先になる
    let rid1 = establish_subscriber_subscription_for_data_tests(
        &mut client,
        &mut server,
        5003,
        MessageParameters::new(),
    );
    let rid2 = establish_subscriber_subscription_for_data_tests(
        &mut client,
        &mut server,
        5003,
        MessageParameters::new(),
    );

    // 同一 Subgroup の過去の FIN (最終 Object ID=5) を、header 受理より前に tracker へ記録する。
    // 状態エントリの無いキーの FIN として最終 Object ID だけが残り、後で header を受理した
    // stream は Open になる (Session の経路で到達できる状態)
    client
        .peer_subgroups
        .mark_fin(5003, 0, 0, Some(5))
        .expect("FIN の記録に成功すること");
    assert_eq!(
        client.peer_subgroups.get(5003, 0, 0),
        None,
        "状態エントリの無いキーの FIN は状態エントリを作らないこと"
    );

    let stream_id = DataStreamId(903);
    let header = SubgroupHeader {
        track_alias: 5003,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_id, header.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("subgroup header の受理に成功すること"),
        TrackDataAcceptance::Accepted
    );

    // stream 所有者 rid1 をキャンセルする。stream は Object の帰属実績が無いため
    // FIN は破棄分岐に入る
    client
        .stop_sending(rid1)
        .expect("Established の subscription は stop_sending できること");

    // stream は Object を 1 つも受信していないため last_object_id は None になり、
    // 記録済みの Some(5) と不一致で mark_fin は Err になる (状態は Open のまま)。
    // 破棄分岐は状態が Open のまま残らないよう reset として終端状態にする
    client
        .recv_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("破棄対象 stream の FIN は Err にならないこと");
    assert!(
        matches!(
            client.peer_subgroups.get(5003, 0, 0),
            Some(SubgroupStreamState::Reset { .. })
        ),
        "mark_fin 失敗時は reset として終端状態になること"
    );

    // 同一 Subgroup の再オープン: rid1 はキャンセル済みなので rid2 が受理する。
    // 破棄分岐が tracker を終端状態にしていなければ Open 衝突で session close になる
    let stream_id2 = DataStreamId(904);
    client
        .recv_data_stream_type(stream_id2, header.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_id2, &header)
            .expect("同一 Subgroup の再オープンが session close せず受理されること"),
        TrackDataAcceptance::Accepted
    );
    assert_eq!(client.state(), SessionState::Established);
    assert_eq!(
        client
            .subscription(rid2)
            .expect("subscription が存在すること")
            .stream_counts
            .incoming_subgroup_count,
        1,
        "再オープンした stream が帰属先 rid2 に紐づくこと"
    );
}

/// 帰属先を forget した後の FIN が生きた所有者へフォールバックし、Group 終端の記録と
/// Malformed 終端の対象が死んだ帰属先にならないこと
///
/// 共有 Track Alias では Object の帰属先が stream 所有者と異なりうる。帰属先を forget すると
/// `last_attributed_request_id` が死んだ request_id を指したまま残るため、生存判定で
/// 所有者へフォールバックしないと END_OF_GROUP の記録が失われ、`mark_fin` 失敗時の
/// Malformed 終端も死んだ request_id への no-op になる。条件 3 の `mark_fin` 失敗は
/// 公開 API の通常手順では到達しないため、tracker に FIN 状態を直接記録して検証する。
#[test]
fn stale_attribution_falls_back_to_live_owner_on_fin() {
    use crate::error::SESSION_PROTOCOL_VIOLATION;
    use crate::message_parameter::PARAM_OBJECTID_FILTER;
    use crate::stream::decoder::DecodedSubgroupObject;
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};

    let (mut client, mut server) = establish_pair_for_data_tests(
        crate::parameter::SetupOptions::new(),
        max_filter_options_for_data_tests(),
    );
    // rid1 は Object ID [0, 9] のみ通すため header は rid1 に紐づき、Object ID=50 は
    // 2 番目の候補 rid2 (unfiltered) に帰属する
    let mut params1 = MessageParameters::new();
    params1.push(object_range_filter_for_data_tests(
        PARAM_OBJECTID_FILTER,
        0,
        0,
        9,
    ));
    let rid1 =
        establish_subscriber_subscription_for_data_tests(&mut client, &mut server, 5004, params1);
    let rid2 = establish_subscriber_subscription_for_data_tests(
        &mut client,
        &mut server,
        5004,
        MessageParameters::new(),
    );

    // stream A: END_OF_GROUP + FIN を通常処理させ、Group 終端の記録先を検証する
    let stream_a = DataStreamId(905);
    let header_a = SubgroupHeader {
        track_alias: 5004,
        group_id: 0,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: true,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_a, header_a.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_a, &header_a)
            .expect("subgroup header の受理に成功すること"),
        TrackDataAcceptance::Accepted
    );

    // stream B: mark_fin 失敗 (条件 3) の終端対象を検証する
    let stream_b = DataStreamId(906);
    let header_b = SubgroupHeader {
        track_alias: 5004,
        group_id: 1,
        subgroup_id: SubgroupIdMode::Explicit(0),
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: true,
        first_object: false,
    };
    client
        .recv_data_stream_type(stream_b, header_b.encode()[0] as u64)
        .expect("subgroup stream type の通知に成功すること");
    assert_eq!(
        client
            .recv_subgroup_header(stream_b, &header_b)
            .expect("subgroup header の受理に成功すること"),
        TrackDataAcceptance::Accepted
    );

    // 両 stream の Object ID=50 は unfiltered の rid2 に帰属する
    for stream_id in [stream_a, stream_b] {
        assert_eq!(
            client
                .recv_subgroup_object(
                    stream_id,
                    &DecodedSubgroupObject {
                        object_id: 50,
                        payload_length: 1,
                        status: None,
                        properties_bytes: None,
                    },
                )
                .expect("Object 受信に失敗しないこと"),
            TrackDataAcceptance::Accepted,
            "Object ID=50 は rid2 に帰属すること"
        );
    }

    // 帰属先 rid2 だけをキャンセルして forget する (rid1 は Established のまま)。
    // 以後 last_attributed_request_id は死んだ rid2 を指したままになる
    client
        .stop_sending(rid2)
        .expect("Established の subscription は stop_sending できること");
    client
        .forget_subscription(rid2)
        .expect("キャンセル由来 Terminated は cleanup_ready で forget できること");

    // stream A: 死んだ rid2 ではなく生きた所有者 rid1 に Group 終端 (50 の次 = 51) が
    // 記録される
    client
        .recv_data_stream_closed(stream_a, RequestStreamEnd::Fin)
        .expect("帰属先回収後の END_OF_GROUP + FIN も正常終端すること");
    assert_eq!(
        client
            .subscription(rid1)
            .expect("所有者 rid1 が存在すること")
            .ended_groups
            .get(&0),
        Some(&51),
        "Group 終端が死んだ帰属先ではなく生きた所有者へ記録されること"
    );

    // stream B: 同一 Subgroup の 1 回目の FIN (最終 Object ID=5) を tracker に直接記録し、
    // 2 回目の FIN の最終 Object ID=50 との不一致で条件 3 の mark_fin 失敗を成立させる。
    // 終端対象は死んだ rid2 ではなく生きた所有者 rid1 になる
    client
        .peer_subgroups
        .mark_fin(5004, 1, 0, Some(5))
        .expect("FIN 状態の記録に成功すること");
    let err = client
        .recv_data_stream_closed(stream_b, RequestStreamEnd::Fin)
        .expect_err("同一 Subgroup の最終 Object 不一致は Malformed Track になること");
    assert_eq!(err.code, SESSION_PROTOCOL_VIOLATION);
    assert_eq!(
        client
            .subscription(rid1)
            .expect("所有者 rid1 が存在すること")
            .state,
        SubscriptionState::Terminated,
        "Malformed の終端対象が生きた所有者 rid1 になること"
    );
    assert_eq!(
        client
            .subscription(rid1)
            .expect("所有者 rid1 が存在すること")
            .stream_counts
            .open_incoming_subgroup_count,
        0,
        "mark_fin 失敗の終端経路でも所有者 rid1 の open 中の受信 stream 数が戻ること"
    );
    assert_eq!(client.state(), SessionState::Established);
}

// ============================================================================
// publisher の REQUEST_UPDATE 失敗応答 (REQUEST_ERROR) で
// PUBLISH_DONE (UPDATE_FAILED) を送る (§9.5.1 の MUST)
// ============================================================================

/// PUBLISH 起点 subscription を Established にした client (自側 = publisher) を作る
fn establish_self_publisher_subscription() -> (Session, u64) {
    use crate::message::{ControlMessage, RequestOk, Setup};
    use crate::parameter::SetupOptions;
    use crate::track_properties::TrackProperties;

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    let rid = client
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()]).expect("有効な namespace"),
            b"cam".to_vec(),
            1,
            MessageParameters::new(),
            TrackProperties::new(),
        )
        .expect("PUBLISH に成功すること");
    // REQUEST_OK (PUBLISH_OK) を注入して Established にする
    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestOk(RequestOk {
                parameters: MessageParameters::new(),
                track_properties: TrackProperties::new(),
            }),
        )
        .expect("REQUEST_OK の受信に成功すること");
    (client, rid)
}

/// peer REQUEST_ERROR を注入する (§9.4.1 (REQUEST_ERROR Message Format))
fn inject_request_error(client: &mut Session, rid: u64) {
    use crate::error::REQUEST_INTERNAL_ERROR;
    use crate::message::{ControlMessage, ReasonPhrase, RequestError};

    client
        .recv_stream_message(
            rid,
            ControlMessage::RequestError(RequestError {
                error_code: REQUEST_INTERNAL_ERROR,
                retry_interval: 0,
                reason: ReasonPhrase::new("update failed").expect("有効な reason"),
                error_details: crate::message::ErrorDetails::new(),
            }),
        )
        .expect("REQUEST_ERROR の受信に成功すること");
}

/// 自側 publisher の REQUEST_UPDATE 失敗応答で PUBLISH_DONE (UPDATE_FAILED) を送る
///
/// draft-ietf-moq-transport-23 §9.5.1 (Updating Subscriptions):
/// "When a REQUEST_UPDATE is unsuccessful, the publisher MUST also terminate the
///  subscription by sending a PUBLISH_DONE with error code UPDATE_FAILED."
#[test]
fn publisher_request_update_error_sends_publish_done_update_failed() {
    use crate::error::PUBLISH_DONE_UPDATE_FAILED;
    use crate::message::ControlMessage;

    let (mut client, rid) = establish_self_publisher_subscription();
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("REQUEST_UPDATE の送信に成功すること");
    // 送信イベント (REQUEST_UPDATE) を捨てる
    while client.poll_event().is_some() {}

    inject_request_error(&mut client, rid);

    // PUBLISH_DONE (UPDATE_FAILED、stream count 0、FIN 付き) が 1 回だけ発行される
    let mut publish_done = None;
    let mut publish_done_count = 0;
    while let Some(event) = client.poll_event() {
        if let SessionEvent::SendOnStream {
            message: ControlMessage::PublishDone(done),
            fin,
            ..
        } = event
        {
            publish_done_count += 1;
            publish_done = Some((done.status_code, done.stream_count, fin));
        }
    }
    assert_eq!(publish_done_count, 1);
    assert_eq!(publish_done, Some((PUBLISH_DONE_UPDATE_FAILED, 0, true)));
}

/// open 中の outgoing data stream がある間は PUBLISH_DONE を保留し、
/// 全 stream 終端後に 1 回だけ送る
///
/// draft-ietf-moq-transport-23 §9.9 (PUBLISH_DONE):
/// "A sender MUST NOT send PUBLISH_DONE until it has closed all streams it will
///  ever open, and has no further datagrams to send, for a subscription."
#[test]
fn publisher_request_update_error_defers_publish_done_until_streams_close() {
    use crate::error::PUBLISH_DONE_UPDATE_FAILED;
    use crate::message::ControlMessage;
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};

    let (mut client, rid) = establish_self_publisher_subscription();
    let stream_id = DataStreamId(50);
    client
        .send_subgroup_header(
            stream_id,
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 0,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(1),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("SUBGROUP_HEADER の送信に成功すること");
    client
        .send_request_update(rid, MessageParameters::new())
        .expect("REQUEST_UPDATE の送信に成功すること");
    while client.poll_event().is_some() {}

    inject_request_error(&mut client, rid);

    // open 中の outgoing stream が残っている間は PUBLISH_DONE を送らない
    let mut publish_done_count = 0;
    while let Some(event) = client.poll_event() {
        if let SessionEvent::SendOnStream {
            message: ControlMessage::PublishDone(_),
            ..
        } = event
        {
            publish_done_count += 1;
        }
    }
    assert_eq!(publish_done_count, 0);

    // 全 stream が終端すると 1 回だけ送られる (stream count は開設数 1)
    client
        .send_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("data stream の終端通知に成功すること");
    let mut publish_done = None;
    while let Some(event) = client.poll_event() {
        if let SessionEvent::SendOnStream {
            message: ControlMessage::PublishDone(done),
            fin,
            ..
        } = event
        {
            publish_done_count += 1;
            publish_done = Some((done.status_code, done.stream_count, fin));
        }
    }
    assert_eq!(publish_done_count, 1);
    assert_eq!(publish_done, Some((PUBLISH_DONE_UPDATE_FAILED, 1, true)));
}

/// `Session` は subscription の実効 group 順序を `ObjectFieldTracker` の生成時に渡す
///
/// draft-ietf-moq-transport-23 §5.1.1: `GROUP_ORDER` parameter (§9.19.8) が優先され、
/// 指定が無ければ `DEFAULT_PUBLISHER_GROUP_ORDER` Track Property (§10.5)、どちらも無ければ
/// Ascending (0x1)。順序は group の変化に応じた prune と、保持量の上限超過時の破棄方向に使う。
#[test]
fn peer_object_fields_tracker_uses_subscription_group_order() {
    use crate::message::{ControlMessage, Publish, Setup};
    use crate::message_parameter::{MessageParameter, MessageParameterValue, PARAM_GROUP_ORDER};
    use crate::parameter::SetupOptions;
    use crate::stream::decoder::DecodedSubgroupObject;
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};
    use crate::track_properties::{
        PROP_DEFAULT_PUBLISHER_GROUP_ORDER, TrackProperties, TrackProperty, TrackPropertyValue,
    };

    // draft-ietf-moq-transport-23 §5.1.1: GROUP_ORDER parameter (§9.19.8) が優先され、
    // 指定が無ければ DEFAULT_PUBLISHER_GROUP_ORDER Track Property (§10.5)、
    // どちらも無ければ Ascending (0x1) になる。0x2 は Descending。
    for (track_property, parameter, expected_ascending) in [
        (None, None, true),
        (Some(0x2), None, false),
        (None, Some(0x2), false),
        (Some(0x1), Some(0x2), false),
    ] {
        let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
            .expect("テストフィクスチャの前提条件を満たす");
        client
            .recv_control(ControlMessage::Setup(Setup {
                options: SetupOptions::new(),
            }))
            .expect("テストフィクスチャの前提条件を満たす");

        // peer publisher からの PUBLISH を受けて subscriber 役になる (server 側の採番は奇数)
        let mut track_properties = TrackProperties::new();
        if let Some(value) = track_property {
            track_properties.push(TrackProperty {
                prop_type: PROP_DEFAULT_PUBLISHER_GROUP_ORDER,
                value: TrackPropertyValue::VarInt(value),
            });
        }
        let mut parameters = MessageParameters::new();
        if let Some(value) = parameter {
            parameters.push(MessageParameter {
                param_type: PARAM_GROUP_ORDER,
                value: MessageParameterValue::Uint8(value),
            });
        }
        let rid = 1_u64;
        client
            .recv_request(ControlMessage::Publish(Publish {
                request_id: rid,
                track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                    .expect("テストフィクスチャの前提条件を満たす"),
                track_name: b"cam".to_vec(),
                track_alias: 1,
                parameters,
                track_properties,
            }))
            .expect("PUBLISH の受理に成功すること");
        client
            .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
            .expect("PUBLISH_OK の送信に成功すること");

        // peer から subgroup 経由で Object が届く
        let stream_id = DataStreamId(11);
        let header = SubgroupHeader {
            track_alias: 1,
            group_id: 0,
            subgroup_id: SubgroupIdMode::Explicit(0),
            publisher_priority: Some(128),
            has_properties: false,
            end_of_group: false,
            first_object: false,
        };
        client
            .recv_data_stream_type(stream_id, header.encode()[0] as u64)
            .expect("subgroup stream type の通知に成功すること");
        client
            .recv_subgroup_header(stream_id, &header)
            .expect("subgroup header の受理に成功すること");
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
            .expect("Object の受理に成功すること");

        let tracker = client
            .peer_object_fields
            .get(&rid)
            .expect("tracker が生成されること");
        assert_eq!(
            tracker.is_ascending(),
            expected_ascending,
            "GROUP_ORDER {parameter:?} / Track Property {track_property:?} の実効順序が tracker に反映されること"
        );
    }
}

/// datagram 経路でも subscription の実効 group 順序が `ObjectFieldTracker` に渡る
///
/// draft-ietf-moq-transport-23 §5.1.1: `GROUP_ORDER` parameter (§9.19.8) が `DEFAULT_PUBLISHER_GROUP_ORDER`
/// Track Property (§10.5) より優先されるため、datagram のみを受信する subscription でも同じ順序になる。
#[test]
fn peer_object_fields_tracker_uses_subscription_group_order_on_datagram_path() {
    use crate::message::{ControlMessage, Publish, Setup};
    use crate::message_parameter::{MessageParameter, MessageParameterValue, PARAM_GROUP_ORDER};
    use crate::parameter::SetupOptions;
    use crate::stream::datagram::ObjectDatagram;
    use crate::track_properties::TrackProperties;

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");

    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_GROUP_ORDER,
        value: MessageParameterValue::Uint8(0x2),
    });
    let rid = 1_u64;
    client
        .recv_request(ControlMessage::Publish(Publish {
            request_id: rid,
            track_namespace: TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            track_name: b"cam".to_vec(),
            track_alias: 1,
            parameters,
            track_properties: TrackProperties::new(),
        }))
        .expect("PUBLISH の受理に成功すること");
    client
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("PUBLISH_OK の送信に成功すること");

    client
        .recv_object_datagram(&ObjectDatagram {
            track_alias: 1,
            group_id: 0,
            object_id: 0,
            publisher_priority: Some(128),
            properties_data: None,
            end_of_group: false,
            status: None,
        })
        .expect("datagram の受理に成功すること");

    assert!(
        !client
            .peer_object_fields
            .get(&rid)
            .expect("tracker が生成されること")
            .is_ascending(),
        "datagram 経路でも GROUP_ORDER = 0x2 (Descending) が tracker に反映されること"
    );
}

/// request 終端時に REQUEST_UPDATE の未応答キューとクレジット会計を解放する
///
/// draft-ietf-moq-transport-23 §9.5 (REQUEST_UPDATE) は、受信側が未応答の更新を
/// 受信順に保持し、更新ごとに 1 つの応答を返すことを求める。§6.4.2.2 (Graceful Request
/// Stream Closure) の片方向 FIN は cancel ではないため、request を維持する経路では
/// 未応答の更新と MAX_REQUEST_UPDATES (§9.1.7) のクレジットを保持しなければならない。
/// §6.4.2.3 (Request Cancellation and Rejection) の cancel と、両方向の FIN による
/// request の完了では応答経路が無くなるため、キューとクレジットを解放する。
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
#[test]
fn request_termination_releases_pending_updates_and_credit() {
    use crate::message::{ControlMessage, ReasonPhrase, RequestOk, RequestUpdate, Setup};
    use crate::message_parameter::{MessageParameter, MessageParameterValue, PARAM_PAUSED};
    use crate::parameter::{SetupOption, SetupOptionValue, SetupOptions};
    use crate::session::types::{RequestStreamEnd, TerminationReason};
    use crate::track_properties::TrackProperties;

    /// local の MAX_REQUEST_UPDATES を `max` にして Established な client を作る
    ///
    /// PUBLISH を送って REQUEST_OK を受けるため、受信した REQUEST_UPDATE は peer
    /// subscriber からの更新になる (draft §9.5 の第 2 のケース)。
    fn established_publish_client(max: u64) -> (Session, u64, u64) {
        let mut local_opts = SetupOptions::new();
        local_opts.push(SetupOption {
            option_type: crate::parameter::SETUP_OPTION_MAX_REQUEST_UPDATES,
            value: SetupOptionValue::VarInt(max),
        });
        let mut client = Session::new_client(Transport::Quic, local_opts)
            .expect("テストフィクスチャの前提条件を満たす");
        client
            .recv_control(ControlMessage::Setup(Setup {
                options: SetupOptions::new(),
            }))
            .expect("テストフィクスチャの前提条件を満たす");
        // 異なる Track の PUBLISH 2 本 (cancel 用と完了用) を確立する
        let mut rids = Vec::new();
        for (alias, name) in [(1_u64, b"cam-a".to_vec()), (2_u64, b"cam-b".to_vec())] {
            let rid = client
                .send_publish(
                    TrackNamespace::new(vec![b"live".to_vec()])
                        .expect("テストフィクスチャの前提条件を満たす"),
                    name,
                    alias,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .expect("テストフィクスチャの前提条件を満たす");
            client
                .recv_stream_message(
                    rid,
                    ControlMessage::RequestOk(RequestOk {
                        parameters: MessageParameters::new(),
                        track_properties: TrackProperties::new(),
                    }),
                )
                .expect("PUBLISH_OK の受信に成功すること");
            rids.push(rid);
        }
        (client, rids[0], rids[1])
    }

    /// PAUSED 1 個を持つ REQUEST_UPDATE を作る
    fn update(update_request_id: u64, paused: u8) -> ControlMessage {
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_PAUSED,
            value: MessageParameterValue::Uint8(paused),
        });
        ControlMessage::RequestUpdate(RequestUpdate {
            request_id: update_request_id,
            parameters,
        })
    }

    /// FILL_PARAMETERS 1 個 (内側は空) を持つ REQUEST_UPDATE を作る
    ///
    /// FILL_PARAMETERS を含む更新は coalescing の境界になるため、未応答の更新が
    /// 2 グループとして保持されることを観測できる。
    fn fill_update(update_request_id: u64) -> ControlMessage {
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: crate::message_parameter::PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::FillParameters(MessageParameters::new()),
        });
        ControlMessage::RequestUpdate(RequestUpdate {
            request_id: update_request_id,
            parameters,
        })
    }

    let (mut client, cancel_rid, complete_rid) = established_publish_client(2);

    // 2 本の subscription それぞれに REQUEST_UPDATE を 2 通ずつ受信させる
    for (rid, ids) in [(cancel_rid, [1_u64, 3_u64]), (complete_rid, [5, 7])] {
        client
            .recv_stream_message(rid, update(ids[0], 0))
            .expect("REQUEST_UPDATE の受信に成功すること");
        client
            .recv_stream_message(rid, fill_update(ids[1]))
            .expect("REQUEST_UPDATE (FILL) の受信に成功すること");
        let subscription = client
            .subscription(rid)
            .expect("subscription が存在すること");
        assert_eq!(
            subscription.pending_update_params.len(),
            2,
            "未応答の更新は受信順に 2 グループ保持されること"
        );
        assert_eq!(
            client.incoming_request_updates.get(&rid),
            Some(&2),
            "未応答の更新のクレジットが 2 消費されていること"
        );
    }

    // cancel 側: 片方向 FIN では request を維持し、キューとクレジットを保持する
    client
        .recv_request_stream_closed(cancel_rid, RequestStreamEnd::Fin)
        .expect("片方向 FIN の受信に成功すること");
    assert_eq!(
        client
            .subscription(cancel_rid)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Established,
        "片方向 FIN は cancel ではないため subscription を終端しないこと"
    );
    assert_eq!(
        client
            .subscription(cancel_rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .len(),
        2,
        "片方向 FIN の後も未応答の更新を保持すること"
    );
    assert_eq!(
        client.incoming_request_updates.get(&cancel_rid),
        Some(&2),
        "片方向 FIN の後もクレジットを保持すること"
    );

    // cancel 側: RESET_STREAM でキューとクレジットを解放する
    client
        .recv_request_stream_closed(
            cancel_rid,
            RequestStreamEnd::Reset {
                error_code: Some(0x1),
                reliable_size: None,
            },
        )
        .expect("cancel の受信に成功すること");
    assert_eq!(
        client
            .subscription(cancel_rid)
            .expect("subscription が存在すること")
            .state,
        SubscriptionState::Terminated,
        "cancel で subscription が終端すること"
    );
    assert!(
        client
            .subscription(cancel_rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .is_empty(),
        "cancel で未応答の更新が解放されること"
    );
    assert!(
        !client.incoming_request_updates.contains_key(&cancel_rid),
        "cancel でクレジット会計が解放されること"
    );

    // 完了側: 片方向 FIN の後に応答してから PUBLISH_DONE + FIN で完了させる
    client
        .recv_request_stream_closed(complete_rid, RequestStreamEnd::Fin)
        .expect("片方向 FIN の受信に成功すること");
    for _ in 0..2 {
        client
            .send_request_ok(
                complete_rid,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .expect("片方向 FIN の後も未応答の更新へ応答できること");
    }
    assert!(
        client
            .subscription(complete_rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .is_empty(),
        "すべての更新へ応答するとキューが空になること"
    );
    assert!(
        !client.incoming_request_updates.contains_key(&complete_rid)
            || client.incoming_request_updates.get(&complete_rid) == Some(&0),
        "応答ごとにクレジットが回復していること"
    );

    // クレジットを残したまま完了させ、キューとクレジットが残らないことを確認するため
    // もう 1 通受信してから PUBLISH_DONE + FIN で終端する
    client
        .recv_stream_message(complete_rid, update(9, 1))
        .expect("REQUEST_UPDATE の受信に成功すること");
    assert_eq!(
        client.incoming_request_updates.get(&complete_rid),
        Some(&1),
        "未応答の更新のクレジットが残っていること"
    );
    client
        .send_publish_done(
            complete_rid,
            0x2,
            0,
            ReasonPhrase::new("done").expect("空でない reason phrase である"),
        )
        .expect("PUBLISH_DONE の送信に成功すること");
    assert!(
        client
            .subscription(complete_rid)
            .expect("subscription が存在すること")
            .pending_update_params
            .is_empty(),
        "request 完了で未応答の更新が解放されること"
    );
    assert!(
        !client.incoming_request_updates.contains_key(&complete_rid),
        "request 完了でクレジット会計が解放されること"
    );
    // 両方向の FIN が揃ったため RequestTerminated (PeerStreamFin) が発行される
    let mut terminated = None;
    while let Some(event) = client.poll_event() {
        if let SessionEvent::RequestTerminated {
            request_id, reason, ..
        } = event
            && request_id == complete_rid
        {
            terminated = Some(reason);
        }
    }
    assert_eq!(
        terminated,
        Some(TerminationReason::PeerStreamFin),
        "完了で RequestTerminated (PeerStreamFin) が発行されること"
    );
}

/// `send_subgroup_object` の送信直前チェックが期限超過の再送を拒否する
///
/// draft-ietf-moq-transport-23 §5.2 (Delivery Timeouts and Data Reliability): "The
/// implementation SHOULD check object delivery timeouts before retransmitting object data if
/// the underlying transport implementation allows." tick が先に検出する場合と異なり、tick を
/// 挟まずに提供完了時刻だけが古い状態を作り、送信直前チェック単体の振る舞いを固定する
/// (sans-I/O の時間は `last_tick_ms` で進むため、この状態は通常の API 呼び出しでは作れない)。
#[test]
fn send_subgroup_object_rejects_expired_resend_before_tick() {
    use crate::error::STREAM_DELIVERY_TIMEOUT;
    use crate::message::{ControlMessage, Setup};
    use crate::message_parameter::MessageParameters;
    use crate::parameter::SetupOptions;
    use crate::session::types::{
        DataStreamId, RequestStreamEnd, ResetTracking, SendRequestError, SessionEvent, SessionState,
    };
    use crate::stream::subgroup::{SubgroupHeader, SubgroupIdMode};
    use crate::track_properties::{
        PROP_OBJECT_DELIVERY_TIMEOUT, TrackProperties, TrackProperty, TrackPropertyValue,
    };

    // Session を Established にし、publisher 役の subscription を Established にする
    let mut publisher = Session::new_server(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    let mut subscriber = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    publisher
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    subscriber
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(publisher.state(), SessionState::Established);

    // client から SUBSCRIBE を送り、server が SUBSCRIBE_OK で確立する
    let rid = subscriber
        .send_subscribe(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            MessageParameters::new(),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let subscribe = {
        let mut found = None;
        while let Some(e) = subscriber.poll_event() {
            if let SessionEvent::SendRequest { message, .. } = e {
                found = Some(message);
                break;
            }
        }
        found.expect("SendRequest が発行されること")
    };
    publisher
        .recv_request(subscribe)
        .expect("SUBSCRIBE を受理できること");
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_OBJECT_DELIVERY_TIMEOUT,
        value: TrackPropertyValue::VarInt(100),
    });
    publisher
        .send_subscribe_ok(rid, 1, MessageParameters::new(), track_properties)
        .expect("SUBSCRIBE_OK を送信できること");
    while publisher.poll_event().is_some() {}

    // 時間を進めてから subgroup stream を開き、先頭 Object を送る
    publisher.tick(1_000);
    let stream_id = DataStreamId(10);
    publisher
        .send_subgroup_header(
            stream_id,
            rid,
            &SubgroupHeader {
                track_alias: 1,
                group_id: 1,
                subgroup_id: SubgroupIdMode::Explicit(0),
                publisher_priority: Some(128),
                has_properties: false,
                end_of_group: false,
                first_object: false,
            },
        )
        .expect("SUBGROUP_HEADER を送信できること");
    publisher
        .send_subgroup_object(stream_id, 0, None)
        .expect("初回送信は成功すること");
    while publisher.poll_event().is_some() {}

    // tick を挟まずに「提供完了時刻だけが古い」状態を作る
    publisher.tick(1_100);
    publisher
        .timing
        .object_delivery_header_complete_ms
        .insert((stream_id, 0), Some(1_000));
    // tick を戻して経過時間だけを大きくする (送信直前チェック単体を検証するため)
    publisher.timing.last_tick_ms = Some(1_100);

    let err = publisher
        .send_subgroup_object(stream_id, 0, None)
        .expect_err("期限超過の再送は拒否されること");
    assert_eq!(err, SendRequestError::LocalSubgroupTimeout);
    let mut resets = Vec::new();
    while let Some(e) = publisher.poll_event() {
        if let SessionEvent::ResetDataStream {
            stream_id: sid,
            error_code,
            reliable_size,
            tracking,
        } = e
        {
            resets.push((sid, error_code, reliable_size, tracking));
        }
    }
    assert_eq!(
        resets,
        vec![(
            stream_id,
            STREAM_DELIVERY_TIMEOUT,
            None,
            ResetTracking::Retained
        )],
        "送信直前に DELIVERY_TIMEOUT で reset し、追跡は保持されること"
    );
    // 追跡が保持されているため、I/O 層の終端通知を受理できる
    publisher
        .send_data_stream_closed(stream_id, RequestStreamEnd::Fin)
        .expect("reset 後の終端通知は受理されること");
}

/// 同じ cancel の 2 回目の request stream 終端通知は no-op にすること
///
/// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection) の cancel は
/// 受信方向の RESET_STREAM と送信方向の STOP_SENDING が対で届く。I/O 層が二重通知を
/// 抑止しなくても、2 回目でセッションを閉じないことを固定する。
#[test]
fn duplicate_request_stream_close_is_absorbed() {
    use crate::message::{ControlMessage, Setup};
    use crate::parameter::SetupOptions;
    use crate::session::types::RequestStreamEnd;

    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    client
        .recv_control(ControlMessage::Setup(Setup {
            options: SetupOptions::new(),
        }))
        .expect("テストフィクスチャの前提条件を満たす");
    let request_id = client
        .send_fetch(
            TrackNamespace::new(vec![b"live".to_vec()])
                .expect("テストフィクスチャの前提条件を満たす"),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 10,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");

    let end = RequestStreamEnd::Reset {
        error_code: Some(0x1),
        reliable_size: None,
    };
    client
        .recv_request_stream_closed(request_id, end)
        .expect("1 回目の終端通知は成功すること");
    client
        .recv_request_stream_closed(request_id, end)
        .expect("2 回目の終端通知は no-op であること");

    // 一度も登録していない request の終端通知は従来どおり違反である
    let err = client
        .recv_request_stream_closed(9_999, end)
        .expect_err("未知の request id の終端通知は違反になること");
    assert_eq!(err.code, crate::error::SESSION_PROTOCOL_VIOLATION);
}

/// PUBLISH 受信側の fill 文脈は解決済み filter_start と既定 GROUP_ORDER を保持する
#[test]
fn publish_fill_context_uses_resolved_filter_and_largest() {
    use crate::message_parameter::{
        LocationFilter, PARAM_FILL_PARAMETERS, PARAM_LARGEST_OBJECT, PARAM_LOCATION_FILTER,
    };
    use crate::track_properties::{
        PROP_DEFAULT_PUBLISHER_GROUP_ORDER, TrackProperties, TrackProperty, TrackPropertyValue,
    };

    let (mut client, mut server) = establish_pair_for_local_code_tests();
    let mut params = MessageParameters::new();
    params.push(MessageParameter {
        param_type: PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(MessageParameters::new()),
    });
    params.push(MessageParameter {
        param_type: PARAM_LOCATION_FILTER,
        value: MessageParameterValue::LocationFilter(LocationFilter::RelativeGroup {
            start_group: 5,
        }),
    });
    params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 5,
            object: 0,
        },
    });
    let mut props = TrackProperties::new();
    props.push(TrackProperty {
        prop_type: PROP_DEFAULT_PUBLISHER_GROUP_ORDER,
        value: TrackPropertyValue::VarInt(2),
    });
    let pub_rid = server
        .send_publish(
            TrackNamespace::new(vec![b"live".to_vec()]).expect("有効な namespace"),
            b"cam".to_vec(),
            1,
            params,
            props,
        )
        .expect("PUBLISH に成功すること");
    let publish_msg = take_send_request_for_local_code_tests(&mut server);
    client
        .recv_request(publish_msg)
        .expect("PUBLISH の受信に成功すること");

    let context = client
        .fill_gap_context(pub_rid)
        .expect("PUBLISH 由来の fill 文脈が確定していること");
    assert_eq!(
        context.start,
        Some(Location {
            group_id: 1,
            object_id: 0,
        }),
        "PUBLISH の LARGEST_OBJECT で解決した filter_start を fill 文脈に使うこと"
    );
    assert_eq!(
        context.end,
        Some(Location {
            group_id: 5,
            object_id: 0,
        }),
        "PUBLISH の LARGEST_OBJECT を fill 文脈の終端に使うこと"
    );
    assert_eq!(
        context.group_order, 2,
        "PUBLISH の Track Properties の既定 GROUP_ORDER を fill 文脈に使うこと"
    );
}

/// REQUEST_UPDATE_OK の最終 LARGEST_OBJECT を subscriber の fill 文脈に使う
#[test]
fn request_update_fill_context_uses_final_largest_object() {
    use crate::message_parameter::{PARAM_FILL_PARAMETERS, PARAM_LARGEST_OBJECT};
    use crate::track_properties::TrackProperties;

    let (mut client, mut server) = establish_pair_for_local_code_tests();
    let sub_rid = client
        .send_subscribe(
            TrackNamespace::new(vec![b"live".to_vec()]).expect("有効な namespace"),
            b"cam".to_vec(),
            MessageParameters::new(),
        )
        .expect("SUBSCRIBE に成功すること");
    let sub_msg = take_send_request_for_local_code_tests(&mut client);
    server
        .recv_request(sub_msg)
        .expect("SUBSCRIBE の受信に成功すること");
    server
        .send_subscribe_ok(sub_rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK に成功すること");
    let ok_msg = take_send_on_stream_for_local_code_tests(&mut server);
    client
        .recv_stream_message(sub_rid, ok_msg)
        .expect("SUBSCRIBE_OK の受信に成功すること");

    let mut fill_params = MessageParameters::new();
    fill_params.push(MessageParameter {
        param_type: PARAM_FILL_PARAMETERS,
        value: MessageParameterValue::FillParameters(MessageParameters::new()),
    });
    client
        .send_request_update(sub_rid, fill_params)
        .expect("REQUEST_UPDATE の送信に成功すること");
    let update_msg = take_send_on_stream_for_local_code_tests(&mut client);
    let update_rid = match &update_msg {
        crate::message::ControlMessage::RequestUpdate(update) => update.request_id,
        other => panic!("RequestUpdate が期待される: {other:?}"),
    };
    server
        .recv_stream_message(sub_rid, update_msg)
        .expect("REQUEST_UPDATE の受信に成功すること");

    let mut ok_params = MessageParameters::new();
    ok_params.push(MessageParameter {
        param_type: PARAM_LARGEST_OBJECT,
        value: MessageParameterValue::Location {
            group: 5,
            object: 0,
        },
    });
    server
        .send_request_ok(sub_rid, ok_params, TrackProperties::new())
        .expect("REQUEST_UPDATE_OK に成功すること");
    let update_ok = take_send_on_stream_for_local_code_tests(&mut server);
    client
        .recv_stream_message(sub_rid, update_ok)
        .expect("REQUEST_UPDATE_OK の受信に成功すること");

    let context = client
        .fill_gap_context(update_rid)
        .expect("REQUEST_UPDATE_OK 由来の fill 文脈が確定していること");
    assert_eq!(
        context.end,
        Some(Location {
            group_id: 5,
            object_id: 0,
        }),
        "REQUEST_UPDATE_OK の最終 LARGEST_OBJECT を fill 文脈の終端に使うこと"
    );
}

/// SUBSCRIBE_TRACKS の破棄と遅延 close で request 単位の内部集合を回収すること
#[test]
fn subscribe_tracks_forget_and_late_close_clear_request_state() {
    use crate::track_properties::TrackProperties;

    let (mut client, mut server) = establish_pair_for_local_code_tests();
    let namespace = TrackNamespace::new(vec![b"live".to_vec()])
        .expect("テストフィクスチャの名前空間は正当である");
    let rid = client
        .send_subscribe_tracks(namespace, MessageParameters::new())
        .expect("SUBSCRIBE_TRACKS を送信できること");
    let request = take_send_request_for_local_code_tests(&mut client);
    server
        .recv_request(request)
        .expect("SUBSCRIBE_TRACKS を受理できること");
    server
        .send_request_ok(rid, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_TRACKS_OK を送信できること");
    let ok = take_send_on_stream_for_local_code_tests(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_TRACKS_OK を受理できること");

    // 遅延 close 吸収用の集合に id を入れてから破棄する
    client.peer_fin_received.insert(rid);
    client.local_fin_sent.insert(rid);
    client.rejected_request_ids.insert(rid);
    client
        .forget_track_subscription(rid)
        .expect("SUBSCRIBE_TRACKS を破棄できること");
    assert!(!client.peer_fin_received.contains(&rid));
    assert!(!client.local_fin_sent.contains(&rid));
    assert!(!client.rejected_request_ids.contains(&rid));

    // terminated_request_streams による no-op close でも同じ集合を回収する
    client.terminated_request_streams.insert(rid);
    client.peer_fin_received.insert(rid);
    client.local_fin_sent.insert(rid);
    client.rejected_request_ids.insert(rid);
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("終端済み request の close を no-op で吸収できること");
    assert!(!client.peer_fin_received.contains(&rid));
    assert!(!client.local_fin_sent.contains(&rid));
    assert!(!client.rejected_request_ids.contains(&rid));
    assert!(
        client.terminated_request_streams.contains(&rid),
        "terminated_request_streams は遅延 close の吸収用に保持すること"
    );
}

/// drain 中 malformed subscription の rejected_request_ids を close で消さないこと
#[test]
fn drain_malformed_subscription_keeps_rejected_request_id_until_forget() {
    use crate::track_properties::TrackProperties;

    let (mut client, mut server) = establish_pair_for_local_code_tests();
    let namespace = TrackNamespace::new(vec![b"live".to_vec()])
        .expect("テストフィクスチャの名前空間は正当である");
    let rid = client
        .send_subscribe(namespace, b"cam".to_vec(), MessageParameters::new())
        .expect("SUBSCRIBE を送信できること");
    let request = take_send_request_for_local_code_tests(&mut client);
    server
        .recv_request(request)
        .expect("SUBSCRIBE を受理できること");
    server
        .send_subscribe_ok(rid, 1, MessageParameters::new(), TrackProperties::new())
        .expect("SUBSCRIBE_OK を送信できること");
    let ok = take_send_on_stream_for_local_code_tests(&mut server);
    client
        .recv_stream_message(rid, ok)
        .expect("SUBSCRIBE_OK を受理できること");

    // PUBLISH_DONE 受信後に malformed track で終端した subscription を再現する
    let subscription = client
        .subscriptions
        .get_mut(&rid)
        .expect("subscription が存在すること");
    subscription.state = SubscriptionState::Terminated;
    subscription.publish_done = None;
    client.request_streams.remove(&rid);
    client.terminated_request_streams.insert(rid);
    client.rejected_request_ids.insert(rid);

    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("1 回目の close を no-op で吸収できること");
    assert!(
        client.rejected_request_ids.contains(&rid),
        "subscription が存続する間は遅延 fill stream 受理用の記録を残すこと"
    );

    client.subscriptions.remove(&rid);
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("2 回目の close を no-op で吸収できること");
    assert!(
        !client.rejected_request_ids.contains(&rid),
        "subscription の破棄後は rejected_request_ids を回収すること"
    );
}
