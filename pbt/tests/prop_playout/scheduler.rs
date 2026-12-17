//! 鳴らす時刻の決定のプロパティテスト
//!
//! 任意の入力列で、計画 (schedule) の値が契約の範囲に収まり、実際に出力へ積んだ開始位置と
//! 長さで確定 (commit) した後の予約位置と統計が実測と一致することを検証する。時刻基準と
//! 到着基準の両方、捨てる決定、詰める決定、伸ばす決定、予約できない前置きを含む隙間、
//! 前の音の終わりへ揃える決定は、入力の偶然に頼らず `tests/test_playout/scheduler.rs` の
//! 固定した境界で確かめる。
//!
//! 供給不足の判定と時刻基準の継続接続も呼び出し側で同じ規則の状態を追い、確定した音だけが
//! 状態と回数 (`AudioPlayoutScheduler::starvations`) を進めることを検証する。計画しただけの音、
//! 捨てた音、確定しなかった音は状態を進めない。継続接続と供給不足の伸長、時刻基準の伸長の
//! 分岐は、生成器が到達したことを回数で確かめる。

use pbt::common::test_runner;
use shiguredo_moqt::playout::scheduler::{
    AUDIO_PLAYOUT_BACKLOG_US, AUDIO_PLAYOUT_DELAY_US, AUDIO_PLAYOUT_MAX_CONCEAL_US,
    AUDIO_PLAYOUT_MIN_CONCEAL_US, AUDIO_PLAYOUT_MIN_LEAD_US, AUDIO_PLAYOUT_SNAP_US,
    AUDIO_PLAYOUT_STARVATION_US, AUDIO_PLAYOUT_STRETCH_MIN_US, AudioPlayoutBasis,
    AudioPlayoutCommit, AudioPlayoutDecision, AudioPlayoutInput, AudioPlayoutScheduler,
};
use shiguredo_moqt::playout::timeline::{TIMELINE_ARRIVAL_DELAY_US, TIMELINE_AUDIO_DELAY_FLOOR_US};

/// 媒体が連続しているとみなす TIMESTAMP の差 (マイクロ秒)
///
/// scheduler の非公開定数と同じ値であり、直前に確定した音の計画上の終端 TIMESTAMP との差が
/// この値以内なら継続接続の対象になる。
const CONTIGUOUS_TIMESTAMP_US: i64 = 1;

/// 計画は鳴らす時刻と詰める・伸ばす長さと隙間の契約を満たす。
/// 確定は実際の開始位置と長さだけを予約位置と統計と供給不足の状態へ反映する。
#[test]
fn play_decisions_are_bounded_and_commits_match_the_actual_values() -> noprop::TestResult {
    // 到達を数える。どれかが 0 のままなら、生成器がその分岐へ到達しておらず検証が
    // 空振りしている
    let timestamp_basis_seen = std::cell::Cell::new(0usize);
    let arrival_basis_seen = std::cell::Cell::new(0usize);
    let dropped_seen = std::cell::Cell::new(0usize);
    let compressed_seen = std::cell::Cell::new(0usize);
    let expanded_seen = std::cell::Cell::new(0usize);
    let partial_concealment_seen = std::cell::Cell::new(0usize);
    let untimed_seen = std::cell::Cell::new(0usize);
    let late_underrun_seen = std::cell::Cell::new(0usize);
    let starving_seen = std::cell::Cell::new(0usize);
    let continuous_seen = std::cell::Cell::new(0usize);
    let timestamp_expanded_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut scheduler = AudioPlayoutScheduler::new();
        let mut now_us = noprop::sample_usize_in(ctx, 0..1_000) as i64 * 1_000;
        let mut expected_compressed_us = 0i64;
        let mut expected_expanded_us = 0i64;
        let mut expected_concealed_us = 0i64;
        let mut expected_concealments = 0u64;
        // 直前に確定した音の終わりを呼び出し側でも持つ
        let mut previous_end_us: Option<i64> = None;
        // 直前に確定した音の計画上の媒体終端 (TIMESTAMP + 計画の長さ)。継続接続の判定を
        // 呼び出し側でも持つ。TIMESTAMP の無い音を確定すると消える
        let mut anchor_end_timestamp_us: Option<i64> = None;
        // 供給不足の判定に使う最後の時刻と状態。確定した音の時刻だけで進める
        let mut last_late_underrun_at_us: Option<i64> = None;
        let mut last_late_at_us: Option<i64> = None;
        let mut starving = false;
        let mut expected_starvations = 0u64;
        for _ in 0..noprop::sample_usize_in(ctx, 1..16) {
            now_us += noprop::sample_usize_in(ctx, 0..100) as i64 * 1_000;
            // 時刻の候補を区別できない音 (None) もときどき混ぜる。直前の音の計画上の終端へ
            // TIMESTAMP が続く音も混ぜ、継続接続の分岐へ到達させる。丸めの許容差の内外を
            // 含めるため、差を小さな境界から選ぶ
            let random_timestamp_us = noprop::sample_usize_in(ctx, 0..1_000_000) as i64;
            let timestamp_us = if noprop::sample_usize_in(ctx, 0..8) == 0 {
                None
            } else {
                Some(match anchor_end_timestamp_us {
                    Some(anchor_end_us) if noprop::sample_bool(ctx) => {
                    let offset_us = noprop::sample_with_boundaries(
                        ctx,
                        &[-20_000i64, -2, -1, 0, 1, 2, 20_000],
                        noprop::Ratio::one_nth(3),
                        |ctx| noprop::sample_usize_in(ctx, 0..40_000) as i64 - 20_000,
                    );
                    anchor_end_us.saturating_add(offset_us).max(0)
                    }
                    _ => random_timestamp_us,
                })
            };
            let duration_us = noprop::sample_usize_in(ctx, 1..50) as i64 * 1_000;
            // 目標は今の時刻の前後の幅から選ぶ。過去にある目標は鳴り遅れの分岐 (到着基準へ
            // 並べ直す分岐と、音が鳴っている間は遅れたまま鳴らす分岐) と供給不足の分岐を、
            // 先にある目標は並べすぎの分岐を踏む
            let target_offset_us = noprop::sample_with_boundaries(
                ctx,
                &[-500_000, -100_000, 0, 100_000, 500_000],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..1_200) as i64 * 1_000 - 600_000,
            );
            let target_start_us = if noprop::sample_bool(ctx) {
                Some(now_us + target_offset_us)
            } else {
                None
            };
            // 到着の基準は今の時刻の前後の幅から選ぶ。到着 + 到着基準の遅れが予約できる
            // 最も早い時刻より前になる場合は、ずらすだけの分岐 (10 ms 未満なら数えない)
            // を踏む
            let arrival_offset_us = noprop::sample_with_boundaries(
                ctx,
                &[-200_000, -100_000, -80_000, 0, 80_000],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..600) as i64 * 1_000 - 300_000,
            );
            let arrival_us = now_us + arrival_offset_us;
            // 到着基準の遅れは [50 ms, 100 ms] の境界を必ず含める (呼び出し側が
            // `audio_arrival_delay_us` で求めた値)
            let arrival_delay_us = noprop::sample_with_boundaries(
                ctx,
                &[TIMELINE_AUDIO_DELAY_FLOOR_US, TIMELINE_ARRIVAL_DELAY_US],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..200) as i64 * 1_000,
            );
            // 目標ごとの不感帯。時刻基準と到着基準の両方が使う
            let stretch_min_us = if noprop::sample_bool(ctx) {
                Some(noprop::sample_usize_in(ctx, 0..=30_000) as i64)
            } else {
                None
            };
            let input = AudioPlayoutInput {
                now_us,
                arrival_us,
                timestamp_us,
                duration_us,
                target_start_us,
                enforce_target: noprop::sample_bool(ctx),
                delay_us: AUDIO_PLAYOUT_DELAY_US,
                arrival_delay_us,
                presentation_delay_us: AUDIO_PLAYOUT_DELAY_US,
                stretch_min_us,
            };
            // 時刻基準で並べる音だけ供給不足の判定を進める。判定は確定するまで状態を
            // 変えず、commit と同じ時刻・同じ規則で呼び出し側でも求める
            let initial_timestamp_basis =
                timestamp_us.is_some() && input.enforce_target && target_start_us.is_some();
            let (judged_late, judged_late_underrun, judged_starving) =
                if initial_timestamp_basis {
                    let target_start_us =
                        target_start_us.expect("時刻基準なら目標の開始時刻がある");
                    let writable_us = now_us.saturating_add(AUDIO_PLAYOUT_MIN_LEAD_US);
                    let late = writable_us > target_start_us;
                    // 予約の先行量が少し足りなくても、まだ鳴っている間は供給不足に数えない。
                    // 既に供給不足なら、小さな隙間も繰り返さないよう先行量の不足時点で
                    // 深さを戻す
                    let late_underrun = late
                        && previous_end_us.is_some_and(|previous_end_us| {
                            if starving {
                                writable_us.saturating_sub(previous_end_us)
                                    > AUDIO_PLAYOUT_SNAP_US
                            } else {
                                now_us >= previous_end_us
                            }
                        });
                    let recent = |at_us: Option<i64>| {
                        at_us.is_some_and(|at_us| {
                            now_us.saturating_sub(at_us) <= AUDIO_PLAYOUT_STARVATION_US
                        })
                    };
                    let starving_now = (late_underrun && recent(last_late_underrun_at_us))
                        || (starving && (late || recent(last_late_at_us)));
                    (late, late_underrun, starving_now)
                } else {
                    // 時刻基準で並べない音は判定を進めも解除もしない
                    (false, false, starving)
                };
            assert_eq!(
                scheduler.starvations(),
                expected_starvations,
                "供給不足の回数が確定した音のモデルと一致しない: now_us={now_us}"
            );
            let drops_before = scheduler.drops();
            let plan = scheduler.schedule(input);
            // 計画しただけの音は供給不足の回数を変えない
            assert_eq!(
                scheduler.starvations(),
                expected_starvations,
                "計画しただけでは供給不足の回数が変わらない: now_us={now_us}"
            );
            match plan.decision() {
                AudioPlayoutDecision::Play {
                    start_at_us,
                    basis,
                    compress_us,
                    expand_us,
                    total_gap_us,
                    conceal_us,
                    unrecoverable_gap_us,
                } => {
                    // どちらの基準で並べたかを数える (検証と同じ場所で数える)
                    match basis {
                        AudioPlayoutBasis::Timestamp => {
                            timestamp_basis_seen.set(timestamp_basis_seen.get() + 1);
                        }
                        AudioPlayoutBasis::Arrival => {
                            arrival_basis_seen.set(arrival_basis_seen.get() + 1);
                        }
                    }
                    // 目標を守ると指定していても、目標か TIMESTAMP が無ければ到着基準になる。
                    // また、目標から離れすぎて音が途切れていれば、到着基準へ並べ直す
                    if !initial_timestamp_basis {
                        assert_eq!(
                            basis,
                            AudioPlayoutBasis::Arrival,
                            "目標を使えないときは到着基準で並べる: start_at_us={start_at_us}"
                        );
                    }
                    if input.timestamp_us.is_none() {
                        untimed_seen.set(untimed_seen.get() + 1);
                    }
                    // 継続接続: 媒体が連続していて予約が途切れていない音は、直前の音の計画上の
                    // 終端 TIMESTAMP を基準にして、予約の終端へつなぐ
                    let earliest_us = now_us
                        .saturating_add(AUDIO_PLAYOUT_MIN_LEAD_US)
                        .max(previous_end_us.unwrap_or(i64::MIN));
                    let continuous = basis == AudioPlayoutBasis::Timestamp
                        && previous_end_us
                            .is_some_and(|previous_end_us| previous_end_us >= earliest_us)
                        && input.timestamp_us.is_some_and(|timestamp_us| {
                            anchor_end_timestamp_us.is_some_and(|anchor_end_us| {
                                timestamp_us
                                    .saturating_sub(anchor_end_us)
                                    .saturating_abs()
                                    <= CONTIGUOUS_TIMESTAMP_US
                            })
                        });
                    if continuous {
                        continuous_seen.set(continuous_seen.get() + 1);
                    }
                    // 供給不足の間は、時刻基準の予定が過去にあっても到着から予算の深さを保つ
                    let protects_depth =
                        basis == AudioPlayoutBasis::Timestamp && judged_starving;
                    let depth_target_us = arrival_us.saturating_add(input.delay_us);
                    // 目標にした時刻。時刻基準は入力の目標の開始時刻、到着基準は到着 +
                    // 再生の遅れである
                    let target_us = if basis == AudioPlayoutBasis::Timestamp {
                        target_start_us.expect("時刻基準なら目標の開始時刻がある")
                    } else {
                        arrival_us.saturating_add(arrival_delay_us)
                    };
                    // 伸縮の合わせ先。供給不足の間は「到着 + 予算」と予定の遅い方にする
                    let stretch_target_us = if protects_depth {
                        target_us.max(depth_target_us)
                    } else {
                        target_us
                    };
                    let error_us = start_at_us.saturating_sub(stretch_target_us);
                    let deadband_us =
                        stretch_min_us.unwrap_or(AUDIO_PLAYOUT_STRETCH_MIN_US).max(0);
                    let slack_us = previous_end_us.map_or(0, |previous_end_us| {
                        previous_end_us
                            .saturating_sub(now_us)
                            .saturating_sub(AUDIO_PLAYOUT_MIN_LEAD_US)
                            .max(0)
                    });
                    let limit_us = if basis == AudioPlayoutBasis::Timestamp {
                        input
                            .delay_us
                            .max(input.presentation_delay_us)
                            .saturating_add(AUDIO_PLAYOUT_BACKLOG_US)
                    } else {
                        input
                            .arrival_delay_us
                            .saturating_add(AUDIO_PLAYOUT_BACKLOG_US)
                    };
                    let room_us = now_us
                        .saturating_add(limit_us)
                        .saturating_sub(start_at_us)
                        .saturating_sub(duration_us)
                        .max(0);
                    let may_compress =
                        basis == AudioPlayoutBasis::Timestamp || total_gap_us == 0;
                    let may_expand = basis == AudioPlayoutBasis::Arrival
                        || continuous
                        || protects_depth;
                    // snap は開始を前の音の終わりへ最大 AUDIO_PLAYOUT_SNAP_US だけ手前へ
                    // 戻すことがある
                    assert!(
                        start_at_us >= now_us + AUDIO_PLAYOUT_MIN_LEAD_US - AUDIO_PLAYOUT_SNAP_US,
                        "鳴らす時刻が今 + 下限より大きく前になった: start_at_us={start_at_us} now_us={now_us}"
                    );
                    if continuous {
                        // 媒体が連続する音は目標の位置ではなく直前の音の終端へつなぐ
                        let previous_end_us =
                            previous_end_us.expect("継続接続には直前の音の終わりがある");
                        assert_eq!(
                            start_at_us, previous_end_us,
                            "継続接続の音が直前の音の終端へつながっていない: start_at_us={start_at_us} previous_end_us={previous_end_us}"
                        );
                    } else if basis == AudioPlayoutBasis::Timestamp {
                        // 時刻基準で目標が残っているときは、目標から snap の分だけ手前までに
                        // 留まる (継続接続の音は目標より前に置く)
                        assert!(
                            start_at_us >= target_us.saturating_sub(AUDIO_PLAYOUT_SNAP_US),
                            "snap で目標より大きく手前に鳴った: start_at_us={start_at_us} target_us={target_us}"
                        );
                    }
                    assert!(
                        compress_us >= 0,
                        "詰める長さが負になった: compress_us={compress_us}"
                    );
                    assert!(
                        compress_us <= duration_us / 2,
                        "詰める長さが音の半分を超えた: compress_us={compress_us} duration_us={duration_us}"
                    );
                    // 詰めるのは、圧縮してよい音で、合わせ先からの遅れが不感帯に届いたときだけ
                    // である
                    assert!(
                        compress_us == 0 || may_compress,
                        "圧縮してよい音でないのに詰めた: compress_us={compress_us} basis={basis:?} total_gap_us={total_gap_us} start_at_us={start_at_us}"
                    );
                    if compress_us > 0 {
                        assert!(
                            error_us >= deadband_us,
                            "不感帯の中で詰めた: compress_us={compress_us} error_us={error_us} deadband_us={deadband_us} start_at_us={start_at_us} stretch_target_us={stretch_target_us} stretch_min_us={stretch_min_us:?} basis={basis:?} now_us={now_us} arrival_us={arrival_us} arrival_delay_us={arrival_delay_us} protects_depth={protects_depth}"
                        );
                        assert!(
                            compress_us <= slack_us,
                            "詰める長さがキューの余裕を超えた: compress_us={compress_us} slack_us={slack_us} start_at_us={start_at_us} previous_end_us={previous_end_us:?} now_us={now_us}"
                        );
                        compressed_seen.set(compressed_seen.get() + 1);
                    }
                    // 隙間の全長は、直前の音の終わりから今回の開始までである
                    let expected_gap_us = previous_end_us.map_or(0, |previous_end_us| {
                        start_at_us.saturating_sub(previous_end_us).max(0)
                    });
                    assert_eq!(
                        total_gap_us, expected_gap_us,
                        "隙間の全長が開始と直前の音の終わりの差でない: start_at_us={start_at_us} previous_end_us={previous_end_us:?}"
                    );
                    assert!(
                        (0..=total_gap_us).contains(&unrecoverable_gap_us),
                        "予約できない長さが全長を超えた: total={total_gap_us} unrecoverable={unrecoverable_gap_us}"
                    );
                    assert!(
                        conceal_us >= 0
                            && conceal_us <= total_gap_us.saturating_sub(unrecoverable_gap_us),
                        "補間する長さが予約できる区間を超えた: total={total_gap_us} unrecoverable={unrecoverable_gap_us} conceal={conceal_us}"
                    );
                    assert!(
                        conceal_us <= AUDIO_PLAYOUT_MAX_CONCEAL_US,
                        "補間する長さが上限を超えた: conceal_us={conceal_us}"
                    );
                    if conceal_us > 0 {
                        assert!(
                            conceal_us > AUDIO_PLAYOUT_MIN_CONCEAL_US,
                            "下限以下の区間を補間しようとした: conceal_us={conceal_us}"
                        );
                    }
                    if unrecoverable_gap_us > 0 {
                        partial_concealment_seen.set(partial_concealment_seen.get() + 1);
                    }
                    // 伸長は到着基準、継続接続、供給不足の時刻基準だけで要求し、音の長さ以内
                    // である
                    assert!(
                        expand_us >= 0 && expand_us <= duration_us,
                        "伸長の長さが音の長さを超えた: expand_us={expand_us} duration_us={duration_us}"
                    );
                    assert!(
                        expand_us == 0 || may_expand,
                        "伸長してよい音でないのに伸長を要求した: expand_us={expand_us} basis={basis:?} continuous={continuous} protects_depth={protects_depth} start_at_us={start_at_us}"
                    );
                    if expand_us > 0 {
                        let early_us = stretch_target_us.saturating_sub(start_at_us);
                        assert!(
                            early_us > deadband_us,
                            "不感帯の中で伸長を要求した: expand_us={expand_us} early_us={early_us} deadband_us={deadband_us} start_at_us={start_at_us} stretch_target_us={stretch_target_us} stretch_min_us={stretch_min_us:?} basis={basis:?} continuous={continuous} protects_depth={protects_depth} now_us={now_us} arrival_us={arrival_us} arrival_delay_us={arrival_delay_us}"
                        );
                        assert!(
                            expand_us <= early_us,
                            "伸長の長さが合わせ先との差を超えた: expand_us={expand_us} early_us={early_us} start_at_us={start_at_us} stretch_target_us={stretch_target_us}"
                        );
                        assert!(
                            expand_us <= room_us,
                            "伸長の長さが予約の上限を超えた: expand_us={expand_us} room_us={room_us} start_at_us={start_at_us} duration_us={duration_us} limit_us={limit_us}"
                        );
                        if basis == AudioPlayoutBasis::Timestamp {
                            timestamp_expanded_seen.set(timestamp_expanded_seen.get() + 1);
                        }
                        expanded_seen.set(expanded_seen.get() + 1);
                    }
                    assert_eq!(
                        scheduler.drops(),
                        drops_before,
                        "鳴らす決定では捨てた数が増えない: start_at_us={start_at_us}"
                    );

                    // 実際に積んだ値として、詰める要求の半分を詰め、伸ばす要求の半分を
                    // 伸ばした長さで確定する (呼び出し側の適用結果を模した値ではなく、
                    // 確定がその値だけを反映することの検証である)
                    let applied_compress_us = compress_us / 2;
                    let applied_expand_us = expand_us / 2;
                    let played_us = duration_us
                        .saturating_sub(applied_compress_us)
                        .saturating_add(applied_expand_us);
                    let play = scheduler
                        .commit(
                            plan,
                            AudioPlayoutCommit {
                                start_at_us,
                                played_us,
                            },
                        )
                        .expect("計画した開始位置と正の長さで確定できること");
                    expected_compressed_us += duration_us.saturating_sub(played_us).max(0);
                    expected_expanded_us += played_us.saturating_sub(duration_us).max(0);
                    assert_eq!(scheduler.compressed_us(), expected_compressed_us);
                    assert_eq!(scheduler.expanded_us(), expected_expanded_us);
                    assert_eq!(play.start_at_us, start_at_us);
                    assert_eq!(play.played_us, played_us);
                    assert_eq!(play.arrival_us, input.arrival_us);
                    assert_eq!(play.target_start_us, input.target_start_us);
                    assert_eq!(play.basis, basis);
                    previous_end_us = Some(start_at_us.saturating_add(played_us));
                    assert_eq!(scheduler.last_end_us(), previous_end_us);

                    // 確定した音だけが供給不足の状態と判定の時刻を進める。計画しただけ、
                    // 捨てた音、確定しなかった音はモデルの状態も変えていない
                    if judged_late_underrun {
                        last_late_underrun_at_us = Some(now_us);
                        late_underrun_seen.set(late_underrun_seen.get() + 1);
                    }
                    if judged_late {
                        last_late_at_us = Some(now_us);
                    }
                    if judged_starving && !starving {
                        expected_starvations = expected_starvations.saturating_add(1);
                    }
                    if judged_starving {
                        starving_seen.set(starving_seen.get() + 1);
                    }
                    starving = judged_starving;
                    // 基準の媒体終端も確定した音の計画の長さで更新する
                    anchor_end_timestamp_us = input
                        .timestamp_us
                        .map(|timestamp_us| timestamp_us.saturating_add(duration_us));
                    assert_eq!(
                        scheduler.starvations(),
                        expected_starvations,
                        "確定した音の供給不足の回数がモデルと一致しない: now_us={now_us} judged_late={judged_late} judged_late_underrun={judged_late_underrun} judged_starving={judged_starving}"
                    );

                    // 隙間の半分を材料化したものとして、実際に補間した長さを記録する
                    let concealed_us = (total_gap_us / 2).min(conceal_us);
                    if concealed_us > 0 {
                        expected_concealed_us += concealed_us;
                        expected_concealments += 1;
                        scheduler.record_rendered_concealment(concealed_us, 1);
                    }
                }
                AudioPlayoutDecision::Drop => {
                    assert_eq!(
                        scheduler.drops(),
                        drops_before + 1,
                        "捨てた決定では捨てた数が 1 増える"
                    );
                    // 捨てた音は予約位置も実績も供給不足の状態も変えない。前の音の終わりも
                    // 動かない
                    assert_eq!(scheduler.last_end_us(), previous_end_us);
                    assert_eq!(
                        scheduler.starvations(),
                        expected_starvations,
                        "捨てた音は供給不足の回数を変えない: now_us={now_us}"
                    );
                    // 捨てた計画は確定できない
                    assert!(
                        scheduler
                            .commit(
                                plan,
                                AudioPlayoutCommit {
                                    start_at_us: now_us,
                                    played_us: duration_us,
                                },
                            )
                            .is_err(),
                        "捨てた計画を確定できてしまった"
                    );
                    dropped_seen.set(dropped_seen.get() + 1);
                }
            }
            assert_eq!(scheduler.concealed_us(), expected_concealed_us);
            assert_eq!(scheduler.concealments(), expected_concealments);
        }
        Ok(())
    })?;
    assert!(
        timestamp_basis_seen.get() > 0,
        "時刻基準で並べた決定に到達していない\n{runner}"
    );
    assert!(
        arrival_basis_seen.get() > 0,
        "到着基準で並べた決定に到達していない\n{runner}"
    );
    assert!(
        dropped_seen.get() > 0,
        "並べすぎで捨てる決定に到達していない\n{runner}"
    );
    assert!(
        compressed_seen.get() > 0,
        "詰める決定に到達していない\n{runner}"
    );
    assert!(
        expanded_seen.get() > 0,
        "時間伸長を要求する決定に到達していない\n{runner}"
    );
    assert!(
        timestamp_expanded_seen.get() > 0,
        "時刻基準で時間伸長を要求する決定に到達していない\n{runner}"
    );
    assert!(
        partial_concealment_seen.get() > 0,
        "予約できない隙間を含む決定に到達していない\n{runner}"
    );
    assert!(
        untimed_seen.get() > 0,
        "時刻の無い音を並べる決定に到達していない\n{runner}"
    );
    assert!(
        late_underrun_seen.get() > 0,
        "遅着で予約が尽きた判定に到達していない\n{runner}"
    );
    assert!(
        starving_seen.get() > 0,
        "供給不足の状態に到達していない\n{runner}"
    );
    assert!(
        continuous_seen.get() > 0,
        "媒体が連続した音の継続接続に到達していない\n{runner}"
    );
    Ok(())
}
