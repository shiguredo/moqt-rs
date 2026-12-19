//! FETCH_OK の後に bidi request stream が FIN で閉じ、その後に FETCH データストリームが
//! 届くケースのテスト

use super::*;
use shiguredo_moqt::session::types::FetchHeaderAcceptance;

/// FETCH を送信し、FETCH_OK を受信して Established にした client と request_id を返す
fn establish_fetch() -> (Session, u64) {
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
                    group_id: 10,
                    object_id: 0,
                },
            ),
        )
        .expect("FETCH を送信できること");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("FETCH を受理できること");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 10,
                object_id: 0,
            })),
            TrackProperties::new(),
        )
        .expect("FETCH_OK を送信できること");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("FETCH_OK を受信できること");
    (client, rid)
}

/// FETCH_OK の後に bidi request stream が FIN で閉じても、遅れて届く FETCH データ
/// ストリームの FETCH_HEADER を受け付けること
///
/// draft-ietf-moq-transport-23 §3.2.4 (Fetch State Management): subscriber は FETCH
/// データストリームが FIN / reset を受けるまで FETCH state を保持する。relay は
/// FETCH_OK の後に bidi request stream を FIN で閉じ、その後に空 range の FETCH データ
/// ストリーム (FETCH_HEADER + FIN) を届けることがある (§3.2.1 (Fetch Object Delivery))。
/// request stream の FIN で fetch を `Terminated` にすると、遅れて届いた FETCH_HEADER を
/// `UNEXPECTED_MESSAGE` で拒否してしまう。
/// この節番号・規則は draft 由来であり将来 draft 改版で変わる可能性がある。
#[test]
fn fetch_data_stream_after_request_stream_fin_is_accepted() {
    let (mut client, rid) = establish_fetch();

    // relay が FETCH_OK の後に bidi request stream を FIN で閉じる
    client
        .recv_request_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("bidi request stream の FIN を受信できること");
    assert_eq!(
        client.state(),
        SessionState::Established,
        "bidi request stream の FIN でセッションが閉じないこと"
    );
    assert_eq!(
        client.fetch_cleanup_ready(rid),
        Some(false),
        "bidi request stream の FIN で fetch が Terminated にならないこと"
    );
    assert_eq!(
        client
            .fetch(rid)
            .expect("テストフィクスチャの前提条件を満たす")
            .state,
        FetchState::Established,
        "bidi request stream の FIN 後も fetch が Established であること"
    );

    // 空 range の応答でも FETCH データストリーム (FETCH_HEADER + FIN) が届く
    let stream_id = DataStreamId(1);
    client
        .recv_data_stream_type(stream_id, FETCH_HEADER_TYPE)
        .expect("FETCH データストリームの種別通知に成功すること");
    assert!(
        matches!(
            client.recv_fetch_header(stream_id, &FetchHeader { request_id: rid }),
            Ok(FetchHeaderAcceptance::Accepted)
        ),
        "bidi request stream の FIN 後に届いた FETCH_HEADER が受理されること"
    );
    client
        .recv_fetch_data_stream_closed(rid, RequestStreamEnd::Fin)
        .expect("FETCH データストリームの FIN を受信できること");
    assert_eq!(
        client.fetch_cleanup_ready(rid),
        Some(true),
        "FETCH データストリームの FIN で fetch を回収できるようになること"
    );
}
