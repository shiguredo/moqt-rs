//! session types の単体テスト

use super::{
    BoundedSuffixSet, DeadlineTimer, DeliveryTimeoutState, HashMap,
    MAX_ENDED_GROUPS_PER_SUBSCRIPTION, ReceivedNamespaceSet, StreamCountState, Subscription,
    SubscriptionInitiator, SubscriptionPublishDone, SubscriptionState, TrackKeySet, TrackNamespace,
    TrackRole,
};
use crate::message::ReasonPhrase;
use alloc::vec;

/// 最小限のフィールドだけ埋めた Subscription を作る (cleanup_ready 専用)
fn terminated_subscription_with_publish_done(
    drain_expired: bool,
    stream_count_overrun: bool,
    open_incoming_subgroup_stream_count: u64,
) -> Subscription {
    let mut sub = Subscription {
        state: SubscriptionState::Terminated,
        stream_counts: StreamCountState {
            published_count: 0,
            incoming_subgroup_count: 0,
            open_incoming_subgroup_count: open_incoming_subgroup_stream_count,
        },
        publish_done: Some(SubscriptionPublishDone {
            status_code: 0x2,
            stream_count: 0,
            reason: ReasonPhrase::new("ended").expect("正当な reason phrase である"),
            drain: DeadlineTimer::new(100, Some(0)),
            stream_count_overrun,
        }),
        ..Subscription::new_pending(
            1,
            SubscriptionInitiator::Subscriber,
            TrackRole::Subscriber,
            TrackNamespace::new(vec![b"live".to_vec()]).expect("正当な namespace である"),
            b"cam".to_vec(),
            Some(1),
            DeliveryTimeoutState {
                subscriber_object_ms: None,
                subscriber_subgroup_ms: None,
                publisher_object_ms: None,
                publisher_subgroup_ms: None,
                effective_object_ms: None,
                effective_subgroup_ms: None,
                subgroup_overrides: HashMap::new(),
            },
        )
    };
    sub.publish_done
        .as_mut()
        .expect("terminated_subscription_with_publish_done は publish_done を設定すること")
        .drain
        .expired = drain_expired;
    sub
}

#[test]
fn cleanup_ready_true_when_overrun_and_no_open_streams() {
    let sub = terminated_subscription_with_publish_done(false, true, 0);
    assert!(
        sub.cleanup_ready(),
        "overrun 確定時に open stream がなければ drain timer を待たずに回収できる"
    );
}

#[test]
fn cleanup_ready_false_when_overrun_but_open_streams_remain() {
    let sub = terminated_subscription_with_publish_done(false, true, 1);
    assert!(
        !sub.cleanup_ready(),
        "overrun 確定時でも open stream が残っていれば回収しない"
    );
}

#[test]
fn cleanup_ready_true_when_drain_expired_and_no_open_streams() {
    let sub = terminated_subscription_with_publish_done(true, false, 0);
    assert!(
        sub.cleanup_ready(),
        "drain timer 満了後に open stream がなければ回収できる"
    );
}

#[test]
fn cleanup_ready_false_when_drain_not_expired_nor_overrun() {
    let sub = terminated_subscription_with_publish_done(false, false, 0);
    assert!(
        !sub.cleanup_ready(),
        "drain timer 未満かつ overrun でもない場合は回収しない"
    );
}

#[test]
fn cleanup_ready_true_when_terminated_without_publish_done() {
    let mut sub = terminated_subscription_with_publish_done(false, false, 0);
    sub.publish_done = None;
    assert!(
        sub.cleanup_ready(),
        "PUBLISH_DONE を受信していない Terminated subscription は即座に回収できる"
    );
}

#[test]
fn cleanup_ready_false_when_not_terminated() {
    let mut sub = terminated_subscription_with_publish_done(true, true, 0);
    sub.state = SubscriptionState::Established;
    assert!(
        !sub.cleanup_ready(),
        "Terminated 以外の subscription は回収できない"
    );
}

#[test]
fn zero_duration_is_immediately_expired() {
    // duration_ms == 0 は即期限切れとして扱う。
    // EXPIRES=0 は呼び出し側で正規化して渡すため、ここでは 0 のまま検証する。
    let timer = DeadlineTimer::new(0, Some(1000));
    assert_eq!(timer.duration_ms, 0);
    assert_eq!(timer.since_ms, Some(1000));
    assert_eq!(timer.deadline_ms, Some(1000));
    assert!(timer.expired);
}

#[test]
fn non_zero_duration_is_not_expired_until_tick() {
    // duration_ms > 0 の DeadlineTimer は tick() までは期限切れにならない。
    let timer = DeadlineTimer::new(100, Some(1000));
    assert_eq!(timer.duration_ms, 100);
    assert_eq!(timer.since_ms, Some(1000));
    assert_eq!(timer.deadline_ms, Some(1100));
    assert!(!timer.expired);
}

#[test]
fn zero_duration_with_no_now_is_immediately_expired() {
    // now_ms = None の場合も duration_ms == 0 は即期限切れとして扱う。
    let timer = DeadlineTimer::new(0, None);
    assert_eq!(timer.duration_ms, 0);
    assert_eq!(timer.since_ms, None);
    assert_eq!(timer.deadline_ms, None);
    assert!(timer.expired);
}

#[test]
fn zero_duration_stays_expired_after_tick() {
    // duration_ms == 0 の DeadlineTimer は tick() 後も期限切れのまま。
    let mut timer = DeadlineTimer::new(0, None);
    timer.tick(2_000);
    assert!(timer.expired);
    assert_eq!(timer.since_ms, None);
    assert_eq!(timer.deadline_ms, None);
}

#[test]
fn non_zero_duration_with_no_now_starts_unticked() {
    // now_ms = None の場合、tick() までは since_ms / deadline_ms が None のままとなる。
    let timer = DeadlineTimer::new(100, None);
    assert_eq!(timer.duration_ms, 100);
    assert_eq!(timer.since_ms, None);
    assert_eq!(timer.deadline_ms, None);
    assert!(!timer.expired);
}

/// `ended_groups` は上限を超えると最も古い Group (最小の Group ID) から破棄されること
#[test]
fn ended_groups_are_capped_and_oldest_is_evicted() {
    let mut sub = terminated_subscription_with_publish_done(true, false, 0);
    // 同じ Group への再記録は小さい方 (手前の終端) を残す
    sub.record_ended_group(5, 10);
    sub.record_ended_group(5, 3);
    sub.record_ended_group(5, 8);
    assert_eq!(
        sub.ended_groups.get(&5),
        Some(&3),
        "同じ Group では最も小さい終端位置を残すこと"
    );

    let mut sub = terminated_subscription_with_publish_done(true, false, 0);
    for group_id in 0..=MAX_ENDED_GROUPS_PER_SUBSCRIPTION as u64 {
        sub.record_ended_group(group_id, 0);
    }
    assert_eq!(
        sub.ended_groups.len(),
        MAX_ENDED_GROUPS_PER_SUBSCRIPTION,
        "保持する Group 数は上限に収まること"
    );
    assert!(
        !sub.ended_groups.contains_key(&0),
        "最も古い Group (最小の Group ID) は破棄されること"
    );
    assert!(
        sub.ended_groups
            .contains_key(&(MAX_ENDED_GROUPS_PER_SUBSCRIPTION as u64)),
        "新しい Group は保持されること"
    );
}

/// 受信済み namespace は suffix だけを保持し、prefix 更新で新しい prefix 基準へ付け替わること
#[test]
fn received_namespace_set_rekeys_suffixes_on_prefix_update() {
    let mut set = ReceivedNamespaceSet::new(&[b"live".to_vec(), b"mic".to_vec()]);
    assert!(set.insert(&[b"live".to_vec(), b"mic".to_vec(), b"cam".to_vec()]));
    assert!(set.insert(&[
        b"live".to_vec(),
        b"mic".to_vec(),
        b"mic2".to_vec(),
        b"cam".to_vec(),
    ]));
    assert_eq!(set.len(), 2);
    assert!(
        set.contains(&[b"live".to_vec(), b"mic".to_vec(), b"cam".to_vec()]),
        "完全な namespace で照合できること"
    );

    // prefix を [live, mic, mic2] へ広げる。cam は新 prefix と一致しないため終了する
    let ended = set.rekey(&[b"live".to_vec(), b"mic".to_vec(), b"mic2".to_vec()]);
    assert_eq!(
        ended,
        vec![vec![b"live".to_vec(), b"mic".to_vec(), b"cam".to_vec()]],
        "新しい prefix と一致しない namespace だけが完全名で返ること"
    );
    assert_eq!(set.len(), 1, "一致する namespace だけが残ること");
    assert!(
        set.contains(&[
            b"live".to_vec(),
            b"mic".to_vec(),
            b"mic2".to_vec(),
            b"cam".to_vec(),
        ]),
        "一致する namespace は新しい prefix 基準でも照合できること"
    );
    assert!(
        !set.contains(&[b"live".to_vec(), b"mic".to_vec(), b"cam".to_vec()]),
        "終了した namespace は含まれないこと"
    );
    assert_eq!(
        set.take_full(),
        vec![vec![
            b"live".to_vec(),
            b"mic".to_vec(),
            b"mic2".to_vec(),
            b"cam".to_vec(),
        ]],
        "終端処理で完全な namespace を組み立てられること"
    );
    assert!(set.is_empty(), "取り出した後は空になること");
}

/// track の集合は prefix を共有しつつ完全名で照合でき、別 prefix からの重複も検出すること
#[test]
fn track_key_set_detects_duplicates_across_prefixes() {
    let mut set = TrackKeySet::default();
    let full = vec![b"alpha".to_vec(), b"cam".to_vec()];
    assert!(
        set.insert(&full, b"video", &[b"alpha".to_vec()]),
        "初回の登録は成功すること"
    );
    assert!(
        !set.insert(&full, b"video", &[b"alpha".to_vec()]),
        "同じ prefix からの重複は拒否されること"
    );
    assert!(
        !set.insert(&full, b"video", &[b"alpha".to_vec(), b"cam".to_vec()]),
        "より長い prefix で分割しても同じ完全名の重複を検出すること"
    );
    assert_eq!(set.len(), 1);
    assert!(
        set.contains(&(full.clone(), b"video".to_vec())),
        "完全名で照合できること"
    );
    assert!(
        !set.contains(&(full, b"audio".to_vec())),
        "track name が異なる場合は含まれないこと"
    );

    // 別 prefix の track は追加できる
    assert!(set.insert(
        &[b"beta".to_vec(), b"cam".to_vec()],
        b"video",
        &[b"beta".to_vec()]
    ));
    assert_eq!(set.len(), 2);
}

/// 完全名を削除すると空の prefix bucket と総バイト数も解放されること
#[test]
fn track_key_set_remove_releases_empty_bucket() {
    let mut set = TrackKeySet::default();
    let prefix = vec![b"alpha".to_vec()];
    let full = vec![b"alpha".to_vec(), b"cam".to_vec()];
    assert!(set.insert(&full, b"video", &prefix));
    assert!(
        set.remove(&full, b"video"),
        "登録済みの完全名を削除できること"
    );
    assert!(set.is_empty(), "削除後は空になること");
    assert_eq!(set.len(), 0);
    assert_eq!(
        set.total_bytes, 0,
        "prefix bucket の分も総バイト数から引くこと"
    );
}

/// track の集合は総バイト上限を超えると古い要素から破棄されること
#[test]
fn track_key_set_is_bounded_by_total_bytes() {
    let mut set = TrackKeySet::default();
    let prefix = vec![b"p".to_vec()];
    let full = vec![b"p".to_vec(), b"s".to_vec()];
    let entries = 300_u32;
    for index in 0..entries {
        // 4,096 バイトの track name を 300 件登録すると 1 MiB を超える
        let mut track_name = vec![b'x'; 4096];
        track_name[..4].copy_from_slice(&index.to_be_bytes());
        assert!(
            set.insert(&full, &track_name, &prefix),
            "上限内に収まる間は登録できること"
        );
    }
    assert!(
        set.len() < entries as usize,
        "総バイト上限により全件は保持されないこと"
    );
    // 最後に登録した要素は残り、最初に登録した要素は破棄される
    let mut latest = vec![b'x'; 4096];
    latest[..4].copy_from_slice(&(entries - 1).to_be_bytes());
    assert!(
        set.contains_full(&full, &latest),
        "最後に登録した要素は保持されること"
    );
    let mut oldest = vec![b'x'; 4096];
    oldest[..4].copy_from_slice(&0_u32.to_be_bytes());
    assert!(
        !set.contains_full(&full, &oldest),
        "最初に登録した要素は破棄されること"
    );
}

/// suffix 集合の追加・削除・全消去の基本動作
#[test]
fn bounded_suffix_set_inserts_and_removes() {
    let mut set = BoundedSuffixSet::default();
    let suffix = vec![b"cam".to_vec()];
    assert!(set.insert(suffix.clone()));
    assert!(!set.insert(suffix.clone()), "重複は false を返すこと");
    assert!(set.contains(&suffix));
    assert_eq!(set.len(), 1);
    assert!(set.remove(&suffix));
    assert!(!set.remove(&suffix), "削除済みは false を返すこと");
    assert!(set.is_empty());
    assert!(set.insert(suffix));
    set.clear();
    assert!(set.is_empty(), "clear で空になること");
}
