//! subgroup_tracker の単体テスト

use super::*;
use alloc::collections::BTreeSet;

/// 追跡キーの和集合の件数を、3 つの表を走査して求める
fn union_count(tracker: &SubgroupTracker, track_alias: u64) -> usize {
    let mut keys = BTreeSet::new();
    for key in tracker.entries.keys() {
        if key.0 == track_alias {
            keys.insert(*key);
        }
    }
    for key in tracker.priorities.keys() {
        if key.0 == track_alias {
            keys.insert(*key);
        }
    }
    for key in tracker.fin_last_object_ids.keys() {
        if key.0 == track_alias {
            keys.insert(*key);
        }
    }
    keys.len()
}

/// カウンタが 3 つの表のキーの和集合の件数と一致すること
///
/// 同じキーが entries / priorities / fin_last_object_ids の複数に現れても 1 と数える。
#[test]
fn counter_matches_union_of_three_maps() {
    let mut tracker = SubgroupTracker::new();

    // open だけのキー
    tracker
        .open(1, 0, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(1));
    assert_eq!(union_count(&tracker, 1), 1);

    // open → FIN → 優先度記録。同じキーなので件数は増えない
    tracker
        .mark_fin(1, 0, 0, Some(3))
        .expect("テストフィクスチャの前提条件を満たす");
    tracker
        .record_priority(1, 0, 0, 7)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(1));
    assert_eq!(union_count(&tracker, 1), 1);

    // 状態エントリの無いキーの FIN。新しいキーなので増える
    tracker
        .mark_fin(1, 1, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(2));
    assert_eq!(union_count(&tracker, 1), 2);

    // 優先度だけのキー。新しいキーなので増える
    tracker
        .record_priority(1, 2, 0, 9)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(3));
    assert_eq!(union_count(&tracker, 1), 3);

    // 別の Subgroup を open すると増える
    tracker
        .open(1, 3, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(4));
    assert_eq!(union_count(&tracker, 1), 4);
}

/// Track Alias ごとに独立して数えること
#[test]
fn counters_are_independent_per_track_alias() {
    let mut tracker = SubgroupTracker::new();
    tracker
        .open(1, 0, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    tracker
        .open(2, 0, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(1));
    assert_eq!(tracker.counts.get(&2).copied(), Some(1));
    assert_eq!(union_count(&tracker, 1), 1);
    assert_eq!(union_count(&tracker, 2), 1);
}

/// 上限超過時に終端済みキーをまとめて破棄し、Open のキーを残すこと
#[test]
fn prune_removes_terminal_keys_and_keeps_open_keys() {
    let mut tracker = SubgroupTracker::new();
    // Open のキー
    tracker
        .open(1, 0, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    // 状態エントリが終端したキー
    tracker
        .open(1, 1, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    tracker
        .mark_fin(1, 1, 0, Some(5))
        .expect("テストフィクスチャの前提条件を満たす");
    // 優先度だけの終端済みキー
    tracker
        .record_priority(1, 2, 0, 11)
        .expect("テストフィクスチャの前提条件を満たす");
    // FIN 記録だけの終端済みキー
    tracker
        .mark_fin(1, 3, 0, Some(2))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(4));

    tracker.enforce_limit_with(1, 1);

    assert_eq!(
        tracker.get(1, 0, 0),
        Some(&SubgroupStreamState::Open),
        "Open のキーは破棄しないこと"
    );
    assert_eq!(tracker.get(1, 1, 0), None, "終端済みキーは破棄すること");
    assert!(
        !tracker.priorities.contains_key(&(1, 2, 0)),
        "優先度だけのキーも破棄すること"
    );
    assert!(
        !tracker.fin_last_object_ids.contains_key(&(1, 3, 0)),
        "FIN 記録だけのキーも破棄すること"
    );
    assert_eq!(tracker.counts.get(&1).copied(), Some(1));
    assert_eq!(union_count(&tracker, 1), 1);
}

/// Open のキーだけで上限を超える場合も古いキーから破棄して有界にすること
///
/// 全件が Open のまま増え続けると、上限を超えても保持量が減らない。終端済みキーが
/// 無い場合は `(group_id, subgroup_id)` の小さい Open キーから破棄する。
#[test]
fn open_keys_are_evicted_when_the_limit_is_exceeded() {
    let mut tracker = SubgroupTracker::new();
    for subgroup_id in 0..3 {
        tracker
            .open(1, 0, subgroup_id)
            .expect("テストフィクスチャの前提条件を満たす");
    }
    assert_eq!(tracker.counts.get(&1).copied(), Some(3));
    tracker.enforce_limit_with(1, 1);
    assert_eq!(
        tracker.counts.get(&1).copied(),
        Some(1),
        "Open のキーだけでも上限に収まること"
    );
    assert_eq!(union_count(&tracker, 1), 1);
    assert_eq!(tracker.get(1, 0, 0), None, "古い Open キーから破棄すること");
    assert_eq!(tracker.get(1, 0, 1), None, "古い Open キーから破棄すること");
    assert_eq!(
        tracker.get(1, 0, 2),
        Some(&SubgroupStreamState::Open),
        "新しい Open キーを残すこと"
    );
    // 破棄された Open キーは未知キーとして再オープンできる
    tracker.enforce_limit_with(1, 2);
    tracker
        .open(1, 0, 0)
        .expect("破棄された Open キーは未知キーとして再オープンできること");
    assert_eq!(tracker.get(1, 0, 0), Some(&SubgroupStreamState::Open));
}

/// 破棄されたキーは未知キーとして扱われること
#[test]
fn pruned_key_is_treated_as_unknown() {
    let mut tracker = SubgroupTracker::new();
    // Open のキーを 1 つ残す
    tracker
        .open(1, 0, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    // 終端済みのキー
    tracker
        .open(1, 1, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    tracker
        .mark_fin(1, 1, 0, Some(5))
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(2));

    tracker.enforce_limit_with(1, 1);
    assert_eq!(
        tracker.get(1, 1, 0),
        None,
        "破棄されたキーの状態は観測できないこと"
    );
    assert_eq!(
        tracker.check_object_after_fin(1, 1, 0, 6),
        None,
        "破棄された FIN 記録との条件 2 の比較は行わないこと"
    );

    // 未知キーとして再オープンでき、以前の終端状態は影響しない
    tracker
        .open(1, 1, 0)
        .expect("破棄されたキーは再オープンできること");
    assert_eq!(tracker.get(1, 1, 0), Some(&SubgroupStreamState::Open));
    assert_eq!(tracker.counts.get(&1).copied(), Some(2));
}

/// 同じ FIN を繰り返しても件数が増えないこと
#[test]
fn repeated_fin_with_same_last_object_does_not_increment_counter() {
    let mut tracker = SubgroupTracker::new();
    tracker
        .mark_fin(1, 0, 0, Some(4))
        .expect("最初の FIN は成功すること");
    tracker
        .mark_fin(1, 0, 0, Some(4))
        .expect("同じ最終 Object ID の FIN は成功すること");
    assert_eq!(tracker.counts.get(&1).copied(), Some(1));
    assert_eq!(union_count(&tracker, 1), 1);
}

/// remove_track_alias がカウンタも削除すること
#[test]
fn remove_track_alias_removes_counter() {
    let mut tracker = SubgroupTracker::new();
    tracker
        .open(1, 0, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    tracker
        .mark_fin(1, 1, 0, Some(1))
        .expect("テストフィクスチャの前提条件を満たす");
    tracker
        .record_priority(2, 0, 0, 3)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tracker.counts.get(&1).copied(), Some(2));

    tracker.remove_track_alias(1);

    assert_eq!(tracker.counts.get(&1), None);
    assert!(
        !tracker.open_keys.contains_key(&1),
        "alias 削除で Open の順序索引も消えること"
    );
    assert!(
        !tracker.terminal_keys.contains_key(&1),
        "alias 削除で終端済みの順序索引も消えること"
    );
    assert_eq!(union_count(&tracker, 1), 0);
    assert_eq!(
        tracker.counts.get(&2).copied(),
        Some(1),
        "別の alias の件数は残ること"
    );
}
/// 固定の操作列で、再オープン可否と終端理由の優先順位を確認する
///
/// draft-ietf-moq-transport-23 §2.2 (Subgroups) / §11.3.2 (Closing Subgroup Streams):
/// FIN 後の終端理由は上書きせず、reset / STOP_SENDING からの再オープンは許可する。
#[test]
fn fixed_operations_match_state_transitions() {
    let mut tracker = SubgroupTracker::new();
    let key = (1, 2, 3);

    tracker
        .open(key.0, key.1, key.2)
        .expect("初回 open は成功する");
    assert_eq!(
        tracker.get(key.0, key.1, key.2),
        Some(&SubgroupStreamState::Open)
    );
    assert!(
        tracker.open(key.0, key.1, key.2).is_err(),
        "Open 中の同一キーは拒否される"
    );

    tracker.mark_reset(key.0, key.1, key.2, Some(10));
    assert_eq!(
        tracker.get(key.0, key.1, key.2),
        Some(&SubgroupStreamState::Reset {
            reliable_size: Some(10)
        })
    );
    tracker
        .open(key.0, key.1, key.2)
        .expect("reset 後は再オープンできる");

    tracker
        .mark_fin(key.0, key.1, key.2, Some(5))
        .expect("FIN の記録は成功する");
    assert_eq!(
        tracker.get(key.0, key.1, key.2),
        Some(&SubgroupStreamState::ClosedFin)
    );
    tracker.mark_reset(key.0, key.1, key.2, None);
    tracker.mark_stop_sending(key.0, key.1, key.2);
    assert_eq!(
        tracker.get(key.0, key.1, key.2),
        Some(&SubgroupStreamState::ClosedFin),
        "FIN 後の reset / STOP_SENDING は終端理由を上書きしない"
    );
    assert!(
        tracker.open(key.0, key.1, key.2).is_err(),
        "FIN 後は再オープンできない"
    );
}

/// 同一キーの 2 回目の FIN で最終 Object ID が異なると Malformed Track になる
#[test]
fn fin_with_different_last_object_is_malformed() {
    let mut tracker = SubgroupTracker::new();
    tracker
        .mark_fin(1, 2, 3, Some(5))
        .expect("初回 FIN は成功する");
    assert!(
        tracker.mark_fin(1, 2, 3, Some(6)).is_err(),
        "最終 Object ID が異なる FIN は拒否される"
    );
    assert_eq!(
        tracker.check_object_after_fin(1, 2, 3, 6),
        Some("malformed track: Object ID larger than final Object in FINed Subgroup")
    );
    assert_eq!(tracker.check_object_after_fin(1, 2, 3, 5), None);
}

#[test]
fn open_then_fin_then_different_subgroup_ok() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_fin(1, 10, 0, Some(5))
        .expect("テストフィクスチャの前提条件を満たす");
    // 異なる subgroup_id は独立
    t.open(1, 10, 1)
        .expect("テストフィクスチャの前提条件を満たす");
    // 異なる group_id は独立
    t.open(1, 11, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    // 異なる track_alias は独立
    t.open(2, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
}

#[test]
fn reopen_after_fin_violation() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_fin(1, 10, 0, Some(3))
        .expect("テストフィクスチャの前提条件を満たす");
    let err = t.open(1, 10, 0).unwrap_err();
    assert!(
        matches!(err, MessageError::ProtocolViolation(_)),
        "再オープン禁止違反は §12.1 の条件ではなく ProtocolViolation になる: {err:?}"
    );
}

#[test]
fn reopen_after_reset_allowed() {
    // draft-ietf-moq-transport-23 §2.2 (Subgroups): "unless one of the streams was reset
    // prematurely" — Reset からの再オープンは許可される
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_reset(1, 10, 0, Some(1024));
    t.open(1, 10, 0)
        .expect("Reset 後の再オープンは許可されること");
    // 再オープン後は Open 状態になっている
    assert_eq!(t.get(1, 10, 0), Some(&SubgroupStreamState::Open));
}

#[test]
fn reopen_after_stop_sending_allowed() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_stop_sending(1, 10, 0);
    // draft-ietf-moq-transport-23 Appendix A.6 (Since draft-ietf-moq-transport-17)
    // (REQUEST_UPDATE forward 0→1): StoppedByPeer は can_reopen() → 再オープン可能
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    // 再オープン後は Open 状態になっている
    assert_eq!(t.get(1, 10, 0), Some(&SubgroupStreamState::Open));
    // 再度終端後は通常どおり再オープン禁止
    t.mark_fin(1, 10, 0, Some(7))
        .expect("テストフィクスチャの前提条件を満たす");
    let err = t.open(1, 10, 0).unwrap_err();
    assert!(
        matches!(err, MessageError::ProtocolViolation(_)),
        "再オープン禁止違反は §12.1 の条件ではなく ProtocolViolation になる: {err:?}"
    );
}

#[test]
fn concurrent_open_violation() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    let err = t.open(1, 10, 0).unwrap_err();
    assert!(
        matches!(err, MessageError::ProtocolViolation(_)),
        "再オープン禁止違反は §12.1 の条件ではなく ProtocolViolation になる: {err:?}"
    );
}

#[test]
fn mark_without_open_is_noop() {
    let mut t = SubgroupTracker::new();
    // open 無しでの終端マークは状態エントリを作らない (FIN の最終 Object ID だけは記録する)
    t.mark_fin(1, 10, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_reset(1, 10, 0, None);
    t.mark_stop_sending(1, 10, 0);
    assert_eq!(t.get(1, 10, 0), None, "状態エントリは作られないこと");
    // open は成功する (状態エントリが無いため)
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
}

/// 状態エントリの無いキーの FIN は、状態エントリを作らずに最終 Object ID を記録すること
///
/// draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) 条件 2 (FIN 済み Subgroup の最終 Object
/// 超過) と条件 3 (複数 FIN の最終 Object 不一致) の検出には、状態エントリが無くても最終
/// Object ID の記録が要る。
#[test]
fn mark_fin_on_unknown_key_records_only_final_object_id() {
    let mut t = SubgroupTracker::new();
    t.mark_fin(1, 10, 0, Some(5))
        .expect("状態エントリの無いキーの FIN は成功すること");
    assert_eq!(t.get(1, 10, 0), None, "状態エントリは作られないこと");
    assert!(
        t.check_object_after_fin(1, 10, 0, 6).is_some(),
        "記録した最終 Object ID を超える Object は条件 2 で Malformed になること"
    );
    assert!(
        t.check_object_after_fin(1, 10, 0, 5).is_none(),
        "最終 Object ID 以下の Object は条件 2 に当たらないこと"
    );
    // 過去の FIN と最終 Object ID が異なる FIN は、状態エントリが無くても条件 3 で拒否する
    assert!(
        matches!(
            t.mark_fin(1, 10, 0, Some(7)),
            Err(MessageError::MalformedTrack(_))
        ),
        "最終 Object ID の異なる FIN は MalformedTrack になること"
    );
    assert_eq!(t.get(1, 10, 0), None, "拒否時も状態エントリを作らないこと");
    assert!(
        t.check_object_after_fin(1, 10, 0, 6).is_some(),
        "拒否時は最終 Object ID の記録を更新しないこと"
    );
    // 状態エントリが無いため open は成功する
    t.open(1, 10, 0)
        .expect("状態エントリの無いキーは open できること");
}

/// FIN の後に RESET を記録しても ClosedFin のままで、再オープンを許さないこと
///
/// draft-ietf-moq-transport-23 §11.3.2 (Closing Subgroup Streams): "If the application
/// receives all data on the stream and the FIN, it can ignore any subsequent reset."
/// 正常終了の事実を reset で上書きすると、§2.2 (Subgroups) が禁じる FIN 後の再オープンと
/// 最終 Object ID 以下の Object の再受理を許してしまう。
#[test]
fn reset_after_fin_keeps_closed_fin() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_fin(1, 10, 0, Some(5))
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_reset(1, 10, 0, None);
    t.mark_reset(1, 10, 0, Some(64));
    assert_eq!(
        t.get(1, 10, 0),
        Some(&SubgroupStreamState::ClosedFin),
        "FIN 後の RESET は ClosedFin を上書きしないこと"
    );
    assert!(
        matches!(t.open(1, 10, 0), Err(MessageError::ProtocolViolation(_))),
        "FIN 後の RESET を挟んでも再オープンは拒否すること"
    );
}

/// FIN の後に STOP_SENDING を記録しても ClosedFin のままで、再オープンを許さないこと
#[test]
fn stop_sending_after_fin_keeps_closed_fin() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_fin(1, 10, 0, Some(5))
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_stop_sending(1, 10, 0);
    assert_eq!(
        t.get(1, 10, 0),
        Some(&SubgroupStreamState::ClosedFin),
        "FIN 後の STOP_SENDING は ClosedFin を上書きしないこと"
    );
    assert!(
        matches!(t.open(1, 10, 0), Err(MessageError::ProtocolViolation(_))),
        "FIN 後の STOP_SENDING を挟んでも再オープンは拒否すること"
    );
}

/// RESET と STOP_SENDING の相互の上書きは後勝ちであること
#[test]
fn reset_and_stop_sending_overwrite_each_other() {
    let mut t = SubgroupTracker::new();
    t.open(1, 10, 0)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_stop_sending(1, 10, 0);
    t.mark_reset(1, 10, 0, Some(8));
    assert_eq!(
        t.get(1, 10, 0),
        Some(&SubgroupStreamState::Reset {
            reliable_size: Some(8)
        }),
        "STOP_SENDING の後の RESET は Reset にすること"
    );
    t.mark_stop_sending(1, 10, 0);
    assert_eq!(
        t.get(1, 10, 0),
        Some(&SubgroupStreamState::StoppedByPeer),
        "RESET の後の STOP_SENDING は StoppedByPeer にすること"
    );
}

#[test]
fn can_reopen_true_for_stopped_by_peer_and_reset() {
    assert!(!SubgroupStreamState::Open.can_reopen());
    assert!(!SubgroupStreamState::ClosedFin.can_reopen());
    // draft-ietf-moq-transport-23 §2.2: premature reset は再オープン可能
    assert!(
        SubgroupStreamState::Reset {
            reliable_size: None
        }
        .can_reopen()
    );
    assert!(SubgroupStreamState::StoppedByPeer.can_reopen());
}

#[test]
fn mark_stop_sending_sets_stopped_by_peer_flag() {
    let mut t = SubgroupTracker::new();
    t.open(1, 5, 3)
        .expect("テストフィクスチャの前提条件を満たす");
    t.mark_stop_sending(1, 5, 3);
    assert_eq!(t.get(1, 5, 3), Some(&SubgroupStreamState::StoppedByPeer));
}

/// 追跡キー数が上限を超えたとき、終端済みキーがまとめて破棄されること
///
/// 上限ちょうどまで FIN 済みキーを保持し、上限を超える 1 件を追加した時点で、当該 alias の
/// 終端済みキーが 3 つの表から削除される。破棄されたキーは未知キーとして扱われ、
/// 再オープン、優先度の初回記録、FIN の再記録ができ、条件 2/3 の比較は行われない。
#[test]
fn terminal_keys_are_pruned_when_limit_is_exceeded() {
    let limit = MAX_TRACKED_SUBGROUP_KEYS_PER_TRACK_ALIAS;
    let mut tracker = SubgroupTracker::new();

    // 上限ちょうどまで FIN 済みキーを作る。この時点では上限を超えないため破棄されない
    for subgroup_id in 0..limit as u64 {
        tracker
            .open(1, 0, subgroup_id)
            .expect("テストフィクスチャの前提条件を満たす");
        tracker
            .record_priority(1, 0, subgroup_id, 3)
            .expect("テストフィクスチャの前提条件を満たす");
        tracker
            .mark_fin(1, 0, subgroup_id, Some(subgroup_id))
            .expect("テストフィクスチャの前提条件を満たす");
    }
    assert_eq!(
        tracker.get(1, 0, 0),
        Some(&SubgroupStreamState::ClosedFin),
        "上限ちょうどの時点では終端済みキーを保持すること"
    );

    // 新しい Open のキーで上限を超える。終端済みキーはまとめて破棄される
    tracker
        .open(1, 0, limit as u64)
        .expect("上限を超えるキーの open は成功すること");
    assert_eq!(
        tracker.get(1, 0, 0),
        None,
        "破棄された終端済みキーは観測できないこと"
    );
    assert_eq!(
        tracker.get(1, 0, limit as u64),
        Some(&SubgroupStreamState::Open),
        "Open のキーは破棄しないこと"
    );
    assert_eq!(
        tracker.check_object_after_fin(1, 0, 0, u64::MAX),
        None,
        "破棄された FIN 記録との条件 2 の比較は行わないこと"
    );
    // 破棄されたキーへの終端マークは状態エントリが無いため no-op
    tracker.mark_reset(1, 0, 0, Some(10));
    tracker.mark_stop_sending(1, 0, 0);
    assert_eq!(tracker.get(1, 0, 0), None);

    // 破棄されたキーは未知キーとして再オープンできる
    tracker
        .open(1, 0, 0)
        .expect("破棄されたキーは再オープンできること");
    assert_eq!(tracker.get(1, 0, 0), Some(&SubgroupStreamState::Open));

    // 破棄前の優先度 (3) は失われ、新しい優先度を初回記録として受理する
    tracker
        .record_priority(1, 0, 0, 9)
        .expect("破棄後の最初の優先度記録は成功すること");
    assert!(
        matches!(
            tracker.record_priority(1, 0, 0, 10),
            Err(MessageError::MalformedTrack(_))
        ),
        "破棄後の 2 回目の記録は条件 1 で拒否すること"
    );

    // 破棄前の最終 Object ID (0) は失われ、異なる最終 Object ID の FIN を受理する
    tracker
        .mark_fin(1, 0, 0, Some(999))
        .expect("破棄後の FIN は条件 3 の比較を行わないこと");
}
