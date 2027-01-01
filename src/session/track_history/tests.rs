//! track_history の単体テスト

use super::*;
use crate::message::common::Location;
use alloc::vec;

fn loc(group_id: u64, object_id: u64) -> Location {
    Location {
        group_id,
        object_id,
    }
}

/// 同一 Group 内の gap は Object ID 区間 1 つになる
#[test]
fn gap_in_same_group_is_single_range() {
    let ranges = gap_between_entries(loc(0, 2), loc(0, 5));
    assert_eq!(
        ranges,
        vec![MissingRange::Objects {
            group_id: 0,
            start: 3,
            end: 4,
        }]
    );
}

/// 隣接する entry の間には gap が無い
#[test]
fn adjacent_entries_have_no_gap() {
    assert!(gap_between_entries(loc(0, 2), loc(0, 3)).is_empty());
}

/// 昇順で Group をまたぐ gap は先行 Group の残り、経由 Group、後続 Group の先頭に分かれる
#[test]
fn gap_across_groups_in_ascending_order() {
    let ranges = gap_between_entries(loc(2, 5), loc(5, 3));
    assert_eq!(
        ranges,
        vec![
            MissingRange::Objects {
                group_id: 2,
                start: 6,
                end: u64::MAX,
            },
            MissingRange::Groups { start: 3, end: 4 },
            MissingRange::Objects {
                group_id: 5,
                start: 0,
                end: 2,
            },
        ]
    );
}

/// 降順で Group をまたぐ gap も同じ構造になる (Group ID の数値区間で経由 Group を表す)
#[test]
fn gap_across_groups_in_descending_order() {
    let ranges = gap_between_entries(loc(5, 3), loc(2, 5));
    assert_eq!(
        ranges,
        vec![
            MissingRange::Objects {
                group_id: 5,
                start: 4,
                end: u64::MAX,
            },
            MissingRange::Groups { start: 3, end: 4 },
            MissingRange::Objects {
                group_id: 2,
                start: 0,
                end: 4,
            },
        ]
    );
}

/// 先頭 gap は基準点を含み、最初の entry を含まない
#[test]
fn leading_gap_excludes_first_entry() {
    let ranges = leading_gap(loc(0, 2), loc(0, 5));
    assert_eq!(
        ranges,
        vec![MissingRange::Objects {
            group_id: 0,
            start: 2,
            end: 4,
        }]
    );
}

/// 末尾 gap は最後の entry を含まず、終端を含む
#[test]
fn trailing_gap_includes_upper_bound() {
    let ranges = trailing_gap(loc(0, 2), loc(0, 5));
    assert_eq!(
        ranges,
        vec![MissingRange::Objects {
            group_id: 0,
            start: 3,
            end: 5,
        }]
    );
}

/// End of Range が先頭 entry のときは基準点を含めて marker までを不存在とする
#[test]
fn first_end_of_range_includes_anchor_and_marker() {
    let ranges = first_end_of_range_missing(loc(2, 0), loc(2, 2));
    assert_eq!(
        ranges,
        vec![MissingRange::Objects {
            group_id: 2,
            start: 0,
            end: 2,
        }]
    );
}

/// 降順で Group をまたぐ End of Range は先行 Group の残りから後続 Group の先頭までになる
#[test]
fn end_of_range_region_in_descending_order() {
    let ranges = end_of_range_region(loc(5, 1), loc(3, 2));
    assert_eq!(
        ranges,
        vec![
            MissingRange::Objects {
                group_id: 5,
                start: 2,
                end: u64::MAX,
            },
            MissingRange::Groups { start: 4, end: 4 },
            MissingRange::Objects {
                group_id: 3,
                start: 0,
                end: 2,
            },
        ]
    );
}

/// 降順の末尾 gap は Start の Group の下限から Group の最後までになる
#[test]
fn trailing_gap_in_descending_multi_group() {
    let ranges = trailing_gap(loc(4, 2), loc(2, u64::MAX));
    assert_eq!(
        ranges,
        vec![
            MissingRange::Objects {
                group_id: 4,
                start: 3,
                end: u64::MAX,
            },
            MissingRange::Groups { start: 3, end: 3 },
            MissingRange::Objects {
                group_id: 2,
                start: 0,
                end: u64::MAX,
            },
        ]
    );
}

/// 降順で Group をまたぐ範囲は要求範囲の端で切り詰められる
///
/// 応答の先頭 Group の上限 (End) と末尾 Group の下限 (Start) を超えて不存在を
/// 記録しないことを確認する。
#[test]
fn clamp_uses_request_boundaries_on_both_ends() {
    let start = loc(5, 3);
    let end = loc(8, 2);
    let ranges = clamp_to_request(
        vec![MissingRange::Groups { start: 2, end: 10 }],
        start,
        Some(end),
    );
    assert_eq!(
        ranges,
        vec![
            MissingRange::Objects {
                group_id: 5,
                start: 3,
                end: u64::MAX,
            },
            MissingRange::Objects {
                group_id: 8,
                start: 0,
                end: 2,
            },
            MissingRange::Groups { start: 6, end: 7 },
        ]
    );
}

/// 要求範囲外の Object ID 区間は消える
#[test]
fn clamp_drops_ranges_outside_request() {
    let start = loc(5, 3);
    let end = loc(8, 2);
    assert!(
        clamp_to_request(
            vec![MissingRange::Objects {
                group_id: 5,
                start: 0,
                end: 2,
            }],
            start,
            Some(end),
        )
        .is_empty()
    );
}

/// 応答範囲の終端が未確定なら上限側を切り詰めない
#[test]
fn clamp_does_not_apply_unknown_end() {
    let ranges = clamp_to_request(
        vec![MissingRange::Objects {
            group_id: 0,
            start: 1,
            end: 9,
        }],
        loc(0, 0),
        None,
    );
    assert_eq!(
        ranges,
        vec![MissingRange::Objects {
            group_id: 0,
            start: 1,
            end: 9,
        }]
    );
}

/// 要求範囲が単一 Group に収まるとき、Group 全域は両端の Object ID で切り詰められる
///
/// Group 全域のまま記録すると、要求範囲外の Object ID まで不存在として扱ってしまう。
#[test]
fn clamp_single_group_fills_both_object_bounds() {
    let ranges = clamp_to_request(
        vec![MissingRange::Groups { start: 3, end: 3 }],
        loc(3, 2),
        Some(loc(3, 7)),
    );
    assert_eq!(
        ranges,
        vec![MissingRange::Objects {
            group_id: 3,
            start: 2,
            end: 7,
        }]
    );
}

/// 降順で応答終端が未確定の間は先頭 gap の基準点を返さない
///
/// 要求 Start を基準にすると、FETCH_OK の到着後に届く応答後半の正当な Object を
/// 不存在として記録してしまう。
#[test]
fn leading_anchor_is_deferred_until_end_is_known() {
    let pending = FetchGapContext {
        group_order: FETCH_GROUP_ORDER_DESCENDING,
        has_range_filters: false,
        start: Some(loc(2, 0)),
        end: None,
    };
    assert!(
        pending.leading_anchor().is_none(),
        "応答終端が未確定の降順では基準点を決めない"
    );
    let resolved = FetchGapContext {
        end: Some(loc(5, 2)),
        ..pending
    };
    assert_eq!(
        resolved.leading_anchor(),
        Some(loc(5, 0)),
        "応答終端が確定したら {{End.Group, 0}} を基準にする"
    );
}

/// Group 単位の保持数が上限を超えると、最も古い Group から破棄される
///
/// 破棄した Group の不存在は以後照合できない (検出漏れに倒す既知の制限)。
#[test]
fn group_cap_evicts_oldest_retained_group() {
    let mut history = PeerTrackHistory::new();
    for group_id in 0..MAX_RETAINED_GROUPS_PER_TRACK as u64 {
        history
            .observe_missing(MissingRange::Objects {
                group_id,
                start: 0,
                end: 0,
            })
            .expect("重複しない不存在の記録は成功する");
    }
    assert_eq!(history.retained_groups.len(), MAX_RETAINED_GROUPS_PER_TRACK);

    let newest = MAX_RETAINED_GROUPS_PER_TRACK as u64;
    history
        .observe_missing(MissingRange::Objects {
            group_id: newest,
            start: 0,
            end: 0,
        })
        .expect("上限超過時も新しい Group の記録は成功する");
    assert_eq!(history.retained_groups.len(), MAX_RETAINED_GROUPS_PER_TRACK);
    assert!(
        !history.retained_groups.contains(&0),
        "最古 Group が破棄される"
    );
    assert!(
        history.retained_groups.contains(&newest),
        "新しい Group は保持される"
    );
    // 破棄していない Group の不存在は引き続き検出する
    let err = history
        .observe_object(loc(2, 0), None)
        .expect_err("保持中の Group の不存在は引き続き検出される");
    assert!(matches!(err, MessageError::MalformedTrack(_)));
    // 破棄した Group は既出 Object の照合情報を失う (known limitation)
    history
        .observe_object(loc(0, 0), None)
        .expect("破棄済み Group の Object は照合できず受理される");
}

/// Group 上限は既出 Object と Prior Gap の Group 単位状態にも適用される
#[test]
fn group_cap_limits_object_and_property_groups() {
    let mut history = PeerTrackHistory::new();
    for group_id in 0..MAX_RETAINED_GROUPS_PER_TRACK as u64 {
        history
            .observe_object(loc(group_id, 0), None)
            .expect("重複しない Object の記録は成功する");
    }
    assert_eq!(history.retained_groups.len(), MAX_RETAINED_GROUPS_PER_TRACK);
    assert_eq!(
        history.properties.seen_object_group_count(),
        MAX_RETAINED_GROUPS_PER_TRACK
    );

    history
        .observe_object(loc(MAX_RETAINED_GROUPS_PER_TRACK as u64, 0), None)
        .expect("上限超過時も新しい Group の Object は受理される");
    assert_eq!(history.retained_groups.len(), MAX_RETAINED_GROUPS_PER_TRACK);
    assert_eq!(
        history.properties.seen_object_group_count(),
        MAX_RETAINED_GROUPS_PER_TRACK
    );
    assert!(
        !history.existing.objects.contains_key(&0),
        "最古 Group の既出 Object が破棄される"
    );
}

/// 不存在後の Object は MalformedTrack になる
#[test]
fn object_in_missing_range_is_rejected() {
    let mut history = PeerTrackHistory::new();
    history
        .observe_missing(MissingRange::Objects {
            group_id: 0,
            start: 1,
            end: 3,
        })
        .expect("不存在の記録は既出 Object と重ならなければ成功する");
    let err = history
        .observe_object(loc(0, 2), None)
        .expect_err("不存在区間内の Object は拒否される");
    assert!(matches!(err, MessageError::MalformedTrack(_)));
}

/// 既出 Object を覆う不存在通知は MalformedTrack になる (逆順の矛盾)
#[test]
fn missing_range_covering_existing_object_is_rejected() {
    let mut history = PeerTrackHistory::new();
    history
        .observe_object(loc(1, 4), None)
        .expect("最初の Object は受理される");
    let err = history
        .observe_missing(MissingRange::Groups { start: 0, end: 2 })
        .expect_err("既出 Object を含む Group 全域の不存在は拒否される");
    assert!(matches!(err, MessageError::MalformedTrack(_)));
    let err = history
        .observe_missing(MissingRange::Objects {
            group_id: 1,
            start: 4,
            end: 9,
        })
        .expect_err("同一 Location を含む不存在は拒否される");
    assert!(matches!(err, MessageError::MalformedTrack(_)));
}

/// 参照カウントが 0 になったときだけ破棄対象になる
#[test]
fn history_is_released_after_last_reference() {
    let mut history = PeerTrackHistory::new();
    history.acquire();
    history.acquire();
    assert!(!history.release());
    assert!(history.release());
}

/// `missing.groups` の区間数が上限を超えると、最も古い区間から破棄されること
///
/// FETCH の End of Non-Existent Range が非隣接な Group 区間を大量に生成しても、
/// `RangeSet` の区間数上限で保持量が有界化されることを固定する。
#[test]
fn missing_group_ranges_are_bounded_and_oldest_is_evicted() {
    use crate::object_properties::MAX_RANGE_SET_ENTRIES;

    let mut history = PeerTrackHistory::new();
    // 非隣接な単一 Group 区間を上限 + 1 個記録する (0, 2, 4, ...)
    for index in 0..=MAX_RANGE_SET_ENTRIES as u64 {
        let group_id = index * 2;
        history
            .observe_missing(MissingRange::Groups {
                start: group_id,
                end: group_id,
            })
            .expect("既出 Object と重ならない不存在の記録は成功する");
    }
    assert_eq!(
        history.missing.groups.len(),
        MAX_RANGE_SET_ENTRIES,
        "missing.groups の区間数は上限に収まること"
    );
    // 最も古い区間は破棄され、その Group の Object は照合できず受理される (既知の制限)
    history
        .observe_object(loc(0, 0), None)
        .expect("破棄済みの不存在区間は照合できない");
    // 残っている新しい区間の Object は拒否される
    let err = history
        .observe_object(loc(MAX_RANGE_SET_ENTRIES as u64 * 2, 0), None)
        .expect_err("保持中の不存在区間内の Object は拒否される");
    assert!(matches!(err, MessageError::MalformedTrack(_)));
}
