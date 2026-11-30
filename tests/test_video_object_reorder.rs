//! `VideoObjectReorderBuffer` の単体テスト
//!
//! 期限と容量の境界、途中からの購読、Prior Object ID Gap、FETCH で渡した履歴からの引き継ぎ
//! など、PBT の任意入力では狙って踏みにくい境界を固定した列で確かめる。moqt-js の
//! `groupObjectOrderer.test.ts` に対応する (時刻はマイクロ秒に換算している)。

use shiguredo_moqt::video_decode_order::VideoObjectSkipReason;
use shiguredo_moqt::video_object_reorder::{
    VIDEO_OBJECT_REORDER_MAX_PENDING, VIDEO_OBJECT_REORDER_MAX_PENDING_BYTES,
    VIDEO_OBJECT_REORDER_MAX_WAIT_US, VideoObjectReorderBuffer, VideoObjectReorderConfig,
    VideoObjectReorderResult, VideoObjectToReorder,
};

/// 期限だけを指定した並べ替えを作る (容量は既定値)
fn buffer_with_wait(max_wait_us: i64) -> VideoObjectReorderBuffer<&'static str> {
    VideoObjectReorderBuffer::with_config(VideoObjectReorderConfig {
        max_wait_us,
        ..VideoObjectReorderConfig::default()
    })
}

/// 受信した時刻に、その時刻を今として 1 つ渡す
///
/// `is_key_frame` を省略する呼び出しのために、Object ID 0 をキーフレームとする補助は
/// 使わない (途中からの購読で非ゼロ ID のキーフレームを確かめるため、呼び出し側が明示する)。
fn push(
    buffer: &mut VideoObjectReorderBuffer<&'static str>,
    location: (u64, u64),
    is_key_frame: bool,
    prior_object_id_gap: u64,
    received_at_us: i64,
    bytes: usize,
    now_us: i64,
) -> VideoObjectReorderResult<&'static str> {
    buffer.push(
        VideoObjectToReorder {
            group_id: location.0,
            object_id: location.1,
            is_key_frame,
            prior_object_id_gap,
            bytes,
            received_at_us,
            value: "",
        },
        now_us,
    )
}

/// 受信した時刻を今として、1 バイト、Prior Object ID Gap 0 の Object を渡す
fn push_at(
    buffer: &mut VideoObjectReorderBuffer<&'static str>,
    location: (u64, u64),
    is_key_frame: bool,
    at_us: i64,
) -> VideoObjectReorderResult<&'static str> {
    push(buffer, location, is_key_frame, 0, at_us, 1, at_us)
}

/// 渡した Object の位置
fn ready(result: &VideoObjectReorderResult<&'static str>) -> Vec<(u64, u64)> {
    result
        .ready
        .iter()
        .map(|object| (object.group_id, object.object_id))
        .collect()
}

/// 捨てた Object の位置と理由
fn dropped(
    result: &VideoObjectReorderResult<&'static str>,
) -> Vec<(u64, u64, VideoObjectSkipReason)> {
    result
        .dropped
        .iter()
        .map(|object| (object.group_id, object.object_id, object.reason))
        .collect()
}

/// 既定の上限が moqt-js と同じ値であること
#[test]
fn default_limits_match_moqt_js() {
    let config = VideoObjectReorderConfig::default();
    assert_eq!(config.max_wait_us, 20_000, "期限は 20 ms であること");
    assert_eq!(config.max_objects, 32, "件数の上限は 32 であること");
    assert_eq!(
        config.max_bytes,
        4 * 1024 * 1024,
        "バイト数の上限は 4 MiB であること"
    );
    assert_eq!(VIDEO_OBJECT_REORDER_MAX_WAIT_US, config.max_wait_us);
    assert_eq!(VIDEO_OBJECT_REORDER_MAX_PENDING, config.max_objects);
    assert_eq!(VIDEO_OBJECT_REORDER_MAX_PENDING_BYTES, config.max_bytes);
}

/// 先着の delta から開始位置を推測せず、期限内のキーフレームと連続分をすぐに渡すこと
#[test]
fn a_late_key_frame_releases_the_held_delta_immediately() {
    let mut buffer = buffer_with_wait(10_000);
    // 各 Object が別の Subgroup に載ると、購読開始が Group の先頭でも delta が先に届き得る
    assert!(
        ready(&push_at(&mut buffer, (1, 1), false, 100_000)).is_empty(),
        "キーフレームより先に届いた delta は保留すること"
    );
    assert_eq!(
        buffer.hold_deadline_us(),
        Some(110_000),
        "期限は受信から 10 ms であること"
    );
    assert_eq!(
        ready(&push_at(&mut buffer, (1, 0), true, 105_000)),
        vec![(1, 0), (1, 1)],
        "キーフレームが届いたら保留した delta を続けて渡すこと"
    );
    assert_eq!(
        buffer.hold_deadline_us(),
        None,
        "保留が無ければ期限も無いこと"
    );
    // 順番が揃っていれば保留の期限を新たに作らない
    assert_eq!(
        ready(&push_at(&mut buffer, (1, 2), false, 106_000)),
        vec![(1, 2)]
    );
    assert_eq!(buffer.hold_deadline_us(), None);
}

/// 中間の欠けを期限まで待ち、期限の後は参照不明の delta と既に渡したキーを通さないこと
#[test]
fn the_deadline_is_not_extended_and_expires_at_the_boundary() {
    let mut buffer = buffer_with_wait(10_000);
    assert_eq!(ready(&push_at(&mut buffer, (1, 0), true, 0)), vec![(1, 0)]);
    assert!(ready(&push_at(&mut buffer, (1, 2), false, 5_000)).is_empty());
    assert!(ready(&push_at(&mut buffer, (1, 3), false, 14_000)).is_empty());
    assert_eq!(
        buffer.hold_deadline_us(),
        Some(15_000),
        "後続の到着は最初に定めた期限を延ばさないこと"
    );
    let before = buffer.expire(14_999);
    assert!(
        before.ready.is_empty() && before.dropped.is_empty(),
        "期限の 1 µs 前には何も捨てないこと"
    );
    let expired = buffer.expire(15_000);
    assert!(expired.ready.is_empty(), "期限で何も渡さないこと");
    assert_eq!(
        dropped(&expired),
        vec![
            (1, 2, VideoObjectSkipReason::MissingReference),
            (1, 3, VideoObjectSkipReason::MissingReference),
        ],
        "期限と同時刻に保留を参照不明として捨てること"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
    assert_eq!(buffer.pending_len(), 0);
    assert_eq!(buffer.pending_bytes(), 0);

    let late = push_at(&mut buffer, (1, 1), false, 16_000);
    assert!(
        ready(&late).is_empty(),
        "期限の後に届いた欠けで回復しないこと"
    );
    assert_eq!(
        dropped(&late),
        vec![(1, 1, VideoObjectSkipReason::MissingReference)]
    );
    assert_eq!(
        dropped(&push_at(&mut buffer, (1, 0), true, 17_000)),
        vec![(1, 0, VideoObjectSkipReason::Stale)],
        "既に渡したキーフレームの再受信は古いとして捨てること"
    );
    assert_eq!(
        ready(&push_at(&mut buffer, (1, 4), true, 18_000)),
        vec![(1, 4)],
        "新しいキーフレームから再開すること"
    );
    assert_eq!(
        ready(&push_at(&mut buffer, (1, 5), false, 19_000)),
        vec![(1, 5)]
    );
}

/// 期限の確定が遅れて呼ばれても、期限と同時刻に届いた参照で保留を回復させないこと
#[test]
fn a_reference_arriving_at_the_deadline_does_not_revive_the_hold() {
    let mut buffer = buffer_with_wait(10_000);
    push_at(&mut buffer, (1, 0), true, 0);
    push_at(&mut buffer, (1, 2), false, 5_000);
    let too_late = push_at(&mut buffer, (1, 1), false, 15_000);
    assert!(
        ready(&too_late).is_empty(),
        "期限と同時刻の参照では渡さないこと"
    );
    assert_eq!(
        dropped(&too_late),
        vec![
            (1, 2, VideoObjectSkipReason::MissingReference),
            (1, 1, VideoObjectSkipReason::MissingReference),
        ],
        "期限切れの保留と、届いた参照の両方を捨てること"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
}

/// 途中からの購読でも、Object ID が 0 でない独立したキーフレームは古い先頭を待たないこと
#[test]
fn a_non_zero_key_frame_starts_decoding_without_the_group_prefix() {
    let mut buffer = buffer_with_wait(10_000);
    // 順番だけでは復号の起点にならない。実際に独立したキーが届いた時点ですぐ再開する
    assert!(ready(&push_at(&mut buffer, (7, 7), false, 0)).is_empty());
    assert!(ready(&push_at(&mut buffer, (7, 9), false, 2_000)).is_empty());
    let resumed = push_at(&mut buffer, (7, 8), true, 3_000);
    assert_eq!(
        ready(&resumed),
        vec![(7, 8), (7, 9)],
        "キーフレームと、その後に連続する保留を渡すこと"
    );
    assert_eq!(
        dropped(&resumed),
        vec![(7, 7, VideoObjectSkipReason::MissingReference)],
        "キーフレームより前の delta は使えないため捨てること"
    );
    assert_eq!(
        dropped(&push_at(&mut buffer, (7, 0), false, 4_000)),
        vec![(7, 0, VideoObjectSkipReason::Stale)],
        "渡した位置より前の Object は古いとして捨てること"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
}

/// Prior Object ID Gap が次の期待位置まで覆う場合だけ、欠けを待たないこと
#[test]
fn the_prior_object_id_gap_must_reach_the_expected_object() {
    let mut buffer = buffer_with_wait(10_000);
    push_at(&mut buffer, (1, 0), true, 0);
    // Object 5 の Gap 1 は 4 だけを覆う。1 と 2 の非存在は Object 3 の到着まで分からない
    assert!(
        ready(&push(&mut buffer, (1, 5), false, 1, 1_000, 1, 1_000)).is_empty(),
        "覆われない欠けがある間は保留すること"
    );
    assert_eq!(
        ready(&push(&mut buffer, (1, 3), false, 2, 2_000, 1, 2_000)),
        vec![(1, 3), (1, 5)],
        "Object 3 の Gap 2 で 1 と 2 の非存在が分かれば、続けて渡すこと"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
}

/// 保留中の重複と、上限の直前の回収は容量を使わず、超過したときは保留をすべて捨てること
#[test]
fn duplicates_and_immediate_releases_do_not_use_the_capacity() {
    let mut buffer = VideoObjectReorderBuffer::with_config(VideoObjectReorderConfig {
        max_wait_us: 10_000,
        max_objects: 2,
        max_bytes: 4,
    });
    push(&mut buffer, (1, 0), true, 0, 0, 1, 0);
    push(&mut buffer, (1, 2), false, 0, 1_000, 2, 1_000);
    push(&mut buffer, (1, 3), false, 0, 2_000, 2, 2_000);
    assert_eq!(buffer.pending_bytes(), 4);
    assert_eq!(buffer.hold_deadline_us(), Some(11_000));
    let duplicate = push(&mut buffer, (1, 2), false, 0, 3_000, 10, 3_000);
    assert_eq!(
        dropped(&duplicate),
        vec![(1, 2, VideoObjectSkipReason::Stale)],
        "保留中の Object の重複は古いとして捨てること"
    );
    assert_eq!(buffer.pending_bytes(), 4, "重複で容量を使わないこと");
    assert_eq!(
        buffer.hold_deadline_us(),
        Some(11_000),
        "重複で期限を変えないこと"
    );
    // 容量を満たしたままでも、すぐに渡せる Object を保留として数えない
    assert_eq!(
        ready(&push(&mut buffer, (1, 1), false, 0, 4_000, 10, 4_000)),
        vec![(1, 1), (1, 2), (1, 3)]
    );
    assert_eq!(buffer.pending_len(), 0);

    let oversized = push(&mut buffer, (1, 6), false, 0, 5_000, 5, 5_000);
    assert_eq!(
        dropped(&oversized),
        vec![(1, 6, VideoObjectSkipReason::MissingReference)],
        "バイト数の上限を超える Object は保留せず捨てること"
    );
    assert_eq!(buffer.pending_bytes(), 0);
    assert_eq!(buffer.hold_deadline_us(), None);
    assert!(
        ready(&push(&mut buffer, (1, 4), false, 0, 6_000, 1, 6_000)).is_empty(),
        "容量の超過の後は次のキーフレームまで delta を通さないこと"
    );
}

/// バイト数が小さくても件数の超過で止め、次の Group のキーフレームには待ちを足さないこと
#[test]
fn the_object_limit_discards_and_the_next_group_starts_without_waiting() {
    let mut buffer = VideoObjectReorderBuffer::with_config(VideoObjectReorderConfig {
        max_wait_us: 10_000,
        max_objects: 2,
        max_bytes: 100,
    });
    push_at(&mut buffer, (1, 0), true, 0);
    push_at(&mut buffer, (1, 2), false, 1_000);
    push_at(&mut buffer, (1, 3), false, 2_000);
    let overflow = push_at(&mut buffer, (1, 4), false, 3_000);
    assert_eq!(
        dropped(&overflow).len(),
        3,
        "件数の上限を超えたら保留と今回の Object をすべて捨てること"
    );
    assert_eq!(buffer.pending_len(), 0);
    assert_eq!(
        ready(&push_at(&mut buffer, (2, 0), true, 4_000)),
        vec![(2, 0)]
    );
    assert_eq!(
        dropped(&push_at(&mut buffer, (1, 1), false, 5_000)),
        vec![(1, 1, VideoObjectSkipReason::Stale)],
        "古い Group の Object は古いとして捨てること"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
}

/// FETCH で順序どおりに渡した履歴は待たずに引き継ぎ、ライブだけを並べ替えること
#[test]
fn a_fetched_prefix_is_continued_by_the_live_objects() {
    let mut buffer = buffer_with_wait(10_000);
    // 履歴は独立したフレームと、非存在が明示された欠けを含む
    assert!(buffer.observe_fill(8, 0, true, 0, 0).ready.is_empty());
    assert!(buffer.observe_fill(8, 3, false, 2, 0).ready.is_empty());
    assert_eq!(buffer.hold_deadline_us(), None);
    assert!(
        ready(&push_at(&mut buffer, (8, 5), false, 3_000)).is_empty(),
        "履歴の後の欠けは保留すること"
    );
    assert_eq!(
        dropped(&push_at(&mut buffer, (8, 3), false, 4_000)),
        vec![(8, 3, VideoObjectSkipReason::Stale)],
        "履歴で渡した位置はライブの保留に入れないこと"
    );
    assert_eq!(
        ready(&push_at(&mut buffer, (8, 4), false, 5_000)),
        vec![(8, 4), (8, 5)]
    );
}

/// 履歴に説明できない欠けがあれば参照を引き継がず、時刻を進めなくてもキーフレームへ移ること
#[test]
fn an_unexplained_gap_in_the_fetched_prefix_waits_for_a_key_frame() {
    let mut buffer = buffer_with_wait(10_000);
    buffer.observe_fill(8, 0, true, 0, 0);
    buffer.observe_fill(8, 2, false, 0, 0);
    assert_eq!(buffer.hold_deadline_us(), None);
    let unresolved = push_at(&mut buffer, (8, 3), false, 3_000);
    assert!(ready(&unresolved).is_empty());
    assert_eq!(
        dropped(&unresolved),
        vec![(8, 3, VideoObjectSkipReason::MissingReference)],
        "欠けた履歴の後の delta は待たずに捨てること"
    );
    assert_eq!(
        ready(&push_at(&mut buffer, (8, 4), true, 4_000)),
        vec![(8, 4)]
    );
}

/// 履歴より先に届いたライブの delta は、履歴で参照が揃った時点で渡すこと
///
/// moqt-js は初回補完の間はライブを別の段で止めるため、履歴の記録で保留を扱わない。
/// 本実装はライブと FETCH が並行して届くため、履歴の記録で連続した保留を取り出す。
#[test]
fn a_fetched_prefix_releases_the_live_objects_held_before_it() {
    let mut buffer = buffer_with_wait(10_000);
    assert!(
        ready(&push_at(&mut buffer, (8, 2), false, 0)).is_empty(),
        "履歴より先に届いたライブの delta は保留すること"
    );
    assert!(buffer.observe_fill(8, 0, true, 0, 0).ready.is_empty());
    let continued = buffer.observe_fill(8, 1, false, 0, 0);
    assert_eq!(
        ready(&continued),
        vec![(8, 2)],
        "履歴で参照が揃ったら保留を渡すこと"
    );
    assert_eq!(buffer.hold_deadline_us(), None);

    // 履歴が新しい Group へ移ったら、古い Group の保留は持ち越さない
    assert!(ready(&push_at(&mut buffer, (8, 4), false, 1_000)).is_empty());
    let moved = buffer.observe_fill(9, 0, true, 0, 0);
    assert_eq!(
        dropped(&moved),
        vec![(8, 4, VideoObjectSkipReason::MissingReference)],
        "新しい Group へ移るときは古い Group の保留を捨てること"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
}

/// Group が切り替わっても、別の段で経過した待ちをもう一度足さないこと
#[test]
fn the_deadline_counts_from_the_reception_across_a_group_switch() {
    let mut buffer = buffer_with_wait(10_000);
    push_at(&mut buffer, (1, 0), true, 0);
    push_at(&mut buffer, (1, 2), false, 1_000);
    // 受信は 2 ms だが、別の段で待って 20 ms に渡された。期限は受信から数える
    let released = push(&mut buffer, (2, 1), false, 0, 2_000, 1, 20_000);
    assert!(ready(&released).is_empty());
    assert_eq!(
        dropped(&released),
        vec![
            (1, 2, VideoObjectSkipReason::MissingReference),
            (2, 1, VideoObjectSkipReason::MissingReference),
        ],
        "期限を過ぎた保留と、受信から期限を過ぎた delta を捨てること"
    );
    assert_eq!(buffer.hold_deadline_us(), None);
    buffer.reset();
    assert_eq!(buffer.pending_len(), 0);
    assert_eq!(
        ready(&push_at(&mut buffer, (1, 0), true, 21_000)),
        vec![(1, 0)],
        "reset の後は以前の位置を持ち越さないこと"
    );
}

/// Object ID が u64 の最大値でも、連続の判定が桁あふれしないこと
#[test]
fn object_ids_at_the_u64_limit_are_continuous() {
    let mut buffer = buffer_with_wait(10_000);
    assert_eq!(
        ready(&push_at(&mut buffer, (1, u64::MAX - 1), true, 0)),
        vec![(1, u64::MAX - 1)]
    );
    assert_eq!(
        ready(&push_at(&mut buffer, (1, u64::MAX), false, 1_000)),
        vec![(1, u64::MAX)],
        "u64 の最大値の delta も連続として渡すこと"
    );
    assert_eq!(
        dropped(&push_at(&mut buffer, (1, u64::MAX), false, 2_000)),
        vec![(1, u64::MAX, VideoObjectSkipReason::Stale)],
        "最大値の再受信は古いとして捨てること"
    );
}

/// 負の期限は 0 として扱い、欠けを待たないこと
#[test]
fn a_negative_wait_is_treated_as_no_wait() {
    let mut buffer = buffer_with_wait(-1);
    assert_eq!(buffer.config().max_wait_us, 0, "負の期限は 0 にすること");
    push_at(&mut buffer, (1, 0), true, 0);
    assert_eq!(
        dropped(&push_at(&mut buffer, (1, 2), false, 0)),
        vec![(1, 2, VideoObjectSkipReason::MissingReference)],
        "期限が 0 なら欠けを待たずに捨てること"
    );
}
