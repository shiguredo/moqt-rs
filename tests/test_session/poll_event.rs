//! Session のイベントキュー操作のテスト
//!
//! has_pending_events がキューを消費せずに存在だけを返し、poll_event が 1 件ずつ
//! 取り出す契約を固定する。

use super::*;

/// 初期状態のセッションは SETUP の送信イベントを持つ
///
/// has_pending_events を何度呼んでもキューが変化しないことを確認する。
#[test]
fn has_pending_events_does_not_consume_queued_events() {
    let mut client = Session::new_client(Transport::Quic, SetupOptions::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.has_pending_events(),
        "SETUP の送信イベントが積まれていること"
    );
    assert!(
        client.has_pending_events(),
        "呼び出してもキューが空にならないこと"
    );

    let first = client
        .poll_event()
        .expect("SETUP の送信イベントを取り出せること");
    assert!(
        matches!(first, SessionEvent::SendControl { .. }),
        "最初のイベントは SETUP の送信であること: {first:?}"
    );
    while client.poll_event().is_some() {}
    assert!(
        !client.has_pending_events(),
        "すべて取り出した後はイベントが無いこと"
    );
    assert!(
        client.poll_event().is_none(),
        "空のキューからはイベントを取り出せないこと"
    );
    assert_eq!(
        client.state(),
        SessionState::LocalSetupSent,
        "イベントの取り出しで状態が変わらないこと"
    );
}

/// 送信 API が積んだイベントも has_pending_events で観測でき、取り出しで消える
#[test]
fn has_pending_events_tracks_events_pushed_by_send_api() {
    let (mut client, _server) = establish_pair();
    while client.poll_event().is_some() {}
    assert!(
        !client.has_pending_events(),
        "イベントをすべて取り出した後は空であること"
    );

    client
        .send_subscribe(ns(&[b"live"]), b"cam".to_vec(), MessageParameters::new())
        .expect("テストフィクスチャの前提条件を満たす");
    assert!(
        client.has_pending_events(),
        "送信 API が積んだイベントが観測できること"
    );
    assert!(
        client.has_pending_events(),
        "観測するだけではイベントが消えないこと"
    );
    let event = client.poll_event().expect("積んだイベントを取り出せること");
    assert!(
        matches!(event, SessionEvent::SendRequest { .. }),
        "SUBSCRIBE の送信イベントが積まれていること: {event:?}"
    );
    assert!(
        !client.has_pending_events(),
        "唯一のイベントを取り出した後は空であること"
    );
}
