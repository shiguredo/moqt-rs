//! 鳴らす時刻を決めるスケジューラのテスト
//!
//! 公開 API (`AudioPlayoutScheduler`) の契約を確認する。計画 (schedule) は状態を進めず、
//! 実際に出力へ積んだ開始位置と長さで確定 (commit) して初めて予約位置と実績が進むことを
//! 中心に確かめる。

use shiguredo_moqt::playout::scheduler::{
    AUDIO_PLAYOUT_BACKLOG_US, AUDIO_PLAYOUT_DELAY_US, AUDIO_PLAYOUT_MAX_CONCEAL_US,
    AUDIO_PLAYOUT_MAX_DELAY_US, AUDIO_PLAYOUT_STRETCH_MIN_US, AudioPlayoutBasis,
    AudioPlayoutCommit, AudioPlayoutCommitError, AudioPlayoutConfig, AudioPlayoutDecision,
    AudioPlayoutInput, AudioPlayoutPlan, AudioPlayoutPlay, AudioPlayoutScheduler,
};
use shiguredo_moqt::playout::timeline::{
    PlayoutTimeline, TIMELINE_ARRIVAL_DELAY_US, TIMELINE_AUDIO_DELAY_FLOOR_US, Track,
    audio_arrival_delay_us_with_min,
};

/// 目標あり (守る) の入力を作る
///
/// 到着の基準は今の時刻と同じにし、到着基準の遅れは [`AUDIO_PLAYOUT_DELAY_US`] にする。
/// 到着の基準と到着基準の遅れを変えるときは、作った入力のフィールドを書き換える。
fn input(
    now_us: i64,
    timestamp_us: i64,
    duration_us: i64,
    target_start_us: Option<i64>,
) -> AudioPlayoutInput {
    AudioPlayoutInput {
        now_us,
        arrival_us: now_us,
        timestamp_us: Some(timestamp_us),
        duration_us,
        target_start_us,
        enforce_target: target_start_us.is_some(),
        delay_us: AUDIO_PLAYOUT_DELAY_US,
        arrival_delay_us: AUDIO_PLAYOUT_DELAY_US,
        presentation_delay_us: AUDIO_PLAYOUT_DELAY_US,
        stretch_min_us: None,
    }
}

/// 供給不足のテスト用の入力を作る
///
/// 到着は今と同じ時刻、音の長さは 20 ms、目標を守る指定とし、遅れは `delay_us`、到着
/// 基準の遅れは 100 ms、表示の遅れは 200 ms にする。moqt-js の `timedTarget` に対応する。
fn timed_input(
    now_us: i64,
    timestamp_us: i64,
    target_start_us: i64,
    delay_us: i64,
) -> AudioPlayoutInput {
    AudioPlayoutInput {
        now_us,
        arrival_us: now_us,
        timestamp_us: Some(timestamp_us),
        duration_us: 20_000,
        target_start_us: Some(target_start_us),
        enforce_target: true,
        delay_us,
        arrival_delay_us: 100_000,
        presentation_delay_us: 200_000,
        stretch_min_us: None,
    }
}

/// 予定どおりの 1 フレームを鳴らした後、次のフレームが予定を約 300 ms 過ぎて届く状態を作る
///
/// 媒体は 20 ms ごとに連続し、添字 i のフレームの予定は `1.2 + i * 0.02` 秒である。
/// 戻った時点で、遅着で予約が尽きた最後の時刻は 1.5 秒であり、供給不足はまだ始まっていない。
/// 予算は 200 ms なので、到着から予算の深さを保つ位置は到着 + 200 ms である。
fn start_with_one_late_underrun(scheduler: &mut AudioPlayoutScheduler) {
    let first = scheduler.schedule(timed_input(1_000_000, 0, 1_200_000, 200_000));
    commit_as_planned(scheduler, first, 20_000);
    // 予定 (1.22 秒) を過ぎた 1.5 秒に届く。予約は 1.22 秒で尽きている
    let late = scheduler.schedule(timed_input(1_500_000, 20_000, 1_220_000, 200_000));
    assert_eq!(
        play(late).start_at_us,
        1_510_000,
        "尽きた後の音は書ける最も早い位置へ置くこと"
    );
    assert_eq!(play(late).expand_us, 0, "1 回目の遅着では伸長しないこと");
    commit_as_planned(scheduler, late, 20_000);
}

/// 計画から比べたい値だけを取り出す
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Play {
    start_at_us: i64,
    basis: AudioPlayoutBasis,
    compress_us: i64,
    expand_us: i64,
    total_gap_us: i64,
    conceal_us: i64,
    unrecoverable_gap_us: i64,
}

/// 再生の計画を取り出す (捨てる計画ならテストを失敗させる)
fn play(plan: AudioPlayoutPlan) -> Play {
    match plan.decision() {
        AudioPlayoutDecision::Play {
            start_at_us,
            basis,
            compress_us,
            expand_us,
            total_gap_us,
            conceal_us,
            unrecoverable_gap_us,
        } => Play {
            start_at_us,
            basis,
            compress_us,
            expand_us,
            total_gap_us,
            conceal_us,
            unrecoverable_gap_us,
        },
        AudioPlayoutDecision::Drop => {
            panic!("再生の計画を期待したが、捨てる計画になった")
        }
    }
}

/// 計画した開始位置と、指定した長さで確定する
fn commit_as_planned(
    scheduler: &mut AudioPlayoutScheduler,
    plan: AudioPlayoutPlan,
    played_us: i64,
) -> AudioPlayoutPlay {
    let start_at_us = play(plan).start_at_us;
    scheduler
        .commit(
            plan,
            AudioPlayoutCommit {
                start_at_us,
                played_us,
            },
        )
        .expect("計画した位置と長さで確定できること")
}

/// 目標 100 ms に 20 ms の音を 1 つ確定した状態にする
///
/// 今 0、TIMESTAMP 0、目標 100 ms の音は 100 ms から 120 ms まで鳴る。
fn schedule_queued_sound(scheduler: &mut AudioPlayoutScheduler) {
    let decision = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 100_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "目標の時刻に並べること"
    );
    commit_as_planned(scheduler, decision, 20_000);
    assert_eq!(scheduler.last_end_us(), Some(120_000));
}

#[test]
fn sound_in_time_plays_at_the_target() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let decision = scheduler.schedule(input(0, 5_000, 20_000, Some(100_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 100_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "目標どおりに鳴らすときは目標の時刻を基準にすること"
    );
    assert_eq!(
        scheduler.last_end_us(),
        None,
        "計画しただけでは予約位置を進めないこと"
    );
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(scheduler.last_end_us(), Some(120_000));
    assert_eq!(scheduler.lateness_us(), 0);
}

#[test]
fn late_sound_without_a_previous_sound_is_not_compressed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    // 目標 100 ms を 60 ms 過ぎて届いた。今 + 10 ms へずらすが、並べてある音が無いため詰めない
    let decision = scheduler.schedule(input(150_000, 5_000, 20_000, Some(100_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 160_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "直前の音が無いときは詰めないこと"
    );
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(
        scheduler.lateness_us(),
        60_000,
        "遅れはそのまま記録すること"
    );
    assert_eq!(scheduler.compressed_us(), 0, "詰めた合計が増えないこと");
}

#[test]
fn lateness_inside_the_stretch_deadband_is_not_compressed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    schedule_queued_sound(&mut scheduler);
    // 前の音の終わり (120 ms) の 5 ms 後を目標にする。不感帯 (20 ms) の内側。
    // 媒体は連続していない (TIMESTAMP が 20 ms 飛んでいる) ため、新しい音は前の終端へ
    // つなぐ継続接続の対象にせず、隙間の判定だけを確かめる
    let decision = scheduler.schedule(input(20_000, 40_000, 20_000, Some(125_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 125_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 5_000,
            conceal_us: 5_000,
            unrecoverable_gap_us: 0,
        },
        "不感帯の内側では詰めないこと"
    );
}

#[test]
fn compression_at_the_stretch_deadband_is_capped_by_half_the_duration() {
    let mut scheduler = AudioPlayoutScheduler::new();
    schedule_queued_sound(&mut scheduler);
    // 前の音の終わり (120 ms) に置くが、目標は 100 ms なので遅れが不感帯と同じ 20 ms
    let decision = scheduler.schedule(input(20_000, 20_000, 20_000, Some(100_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 120_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 10_000,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "不感帯と同じ遅れは詰め始め、音の長さの半分までにすること"
    );
    commit_as_planned(&mut scheduler, decision, 10_000);
    assert_eq!(scheduler.compressed_us(), 10_000);
}

#[test]
fn overlapping_sound_is_appended_to_the_previous_one_and_compressed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    schedule_queued_sound(&mut scheduler);
    // 前の音の終わり (120 ms) より 20 ms 前を目標にする。重ねず、前の音の終わりへ置く
    let decision = scheduler.schedule(input(20_000, 20_000, 20_000, Some(100_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 120_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 10_000,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "重なる音は前の音の終わりへ置き、遅れの分を詰めること"
    );
}

#[test]
fn compression_is_capped_by_the_queue_slack() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 100_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 100_000);
    assert_eq!(scheduler.last_end_us(), Some(200_000));
    // 前の音の終わり (200 ms) の 5 ms 前から積める。遅れは 30 ms だが、詰められるのは 5 ms
    let decision = scheduler.schedule(input(185_000, 100_000, 20_000, Some(170_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 200_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 5_000,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "キューの余裕を超えて詰めないこと"
    );
}

#[test]
fn zero_queue_slack_is_not_compressed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 100_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 100_000);
    // 今 + 最小の余裕 (10 ms) が、ちょうど前の音の終わり (200 ms) に等しい
    let decision = scheduler.schedule(input(190_000, 100_000, 20_000, Some(170_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 200_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "キューの余裕が 0 のときは詰めないこと"
    );
}

#[test]
fn negative_queue_slack_is_not_compressed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 100_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 100_000);
    // 今 + 最小の余裕 (205 ms) が、前の音の終わり (200 ms) より後
    let decision = scheduler.schedule(input(195_000, 100_000, 20_000, Some(170_000)));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 205_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 5_000,
            conceal_us: 0,
            unrecoverable_gap_us: 5_000,
        },
        "キューの余裕が負のときは詰めないこと"
    );
}

#[test]
fn commit_advances_the_position_by_the_actual_start_and_length() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first_plan = scheduler.schedule(input(1_000_000, 0, 20_000, None));
    let first = play(first_plan);
    assert_eq!(first.start_at_us, 1_050_000, "到着 + 下限から鳴らすこと");
    // 実際には 12 ms 遅れて、881 / 44100 秒だけ積めた
    let actual_start_us = first.start_at_us + 12_000;
    let actual_played_us = 19_977;
    let committed = scheduler
        .commit(
            first_plan,
            AudioPlayoutCommit {
                start_at_us: actual_start_us,
                played_us: actual_played_us,
            },
        )
        .expect("実際の値で確定できること");
    assert_eq!(committed.start_at_us, actual_start_us);
    assert_eq!(committed.played_us, actual_played_us);
    let last_end_us = actual_start_us + actual_played_us;
    assert_eq!(scheduler.last_end_us(), Some(last_end_us));
    let next = scheduler.schedule(input(1_000_000, 40_000, 20_000, None));
    assert_eq!(
        play(next).start_at_us,
        last_end_us + 20_000,
        "確定した終端と TIMESTAMP の差から次の位置を決めること"
    );
    assert_eq!(play(next).total_gap_us, 20_000);
}

#[test]
fn failed_plan_does_not_change_the_position() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let failed = scheduler.schedule(input(1_000_000, 0, 20_000, None));
    let accepted = scheduler.schedule(input(1_000_000, 20_000, 20_000, None));
    assert_eq!(
        play(accepted).start_at_us,
        play(failed).start_at_us,
        "確定しなかった計画は位置を進めないこと"
    );
    assert_eq!(scheduler.compressed_us(), 0);
    assert_eq!(scheduler.rebases(), 0);
    // 失効した計画は確定できない
    assert_eq!(
        scheduler.commit(
            failed,
            AudioPlayoutCommit {
                start_at_us: play(failed).start_at_us,
                played_us: 20_000,
            },
        ),
        Err(AudioPlayoutCommitError::NoPendingPlan)
    );
    commit_as_planned(&mut scheduler, accepted, 20_000);
    assert_eq!(
        play(scheduler.schedule(input(1_000_000, 40_000, 20_000, None))).start_at_us,
        1_070_000,
        "確定した計画だけが次の位置へ反映されること"
    );
}

#[test]
fn commit_rejects_an_expired_double_or_invalid_plan() {
    let mut scheduler = AudioPlayoutScheduler::new();
    // 計画を作ってからやり直すと、その計画では確定できない
    let expired = scheduler.schedule(input(0, 0, 20_000, None));
    scheduler.reset();
    assert_eq!(
        scheduler.commit(
            expired,
            AudioPlayoutCommit {
                start_at_us: play(expired).start_at_us,
                played_us: 20_000,
            },
        ),
        Err(AudioPlayoutCommitError::NoPendingPlan),
        "失効した計画では確定できないこと"
    );
    let plan = scheduler.schedule(input(0, 0, 20_000, None));
    let start_at_us = play(plan).start_at_us;
    assert_eq!(
        scheduler.commit(
            plan,
            AudioPlayoutCommit {
                start_at_us: start_at_us - 1,
                played_us: 20_000,
            },
        ),
        Err(AudioPlayoutCommitError::StartBeforePlan),
        "計画より前の開始では確定できないこと"
    );
    assert_eq!(
        scheduler.commit(
            plan,
            AudioPlayoutCommit {
                start_at_us,
                played_us: 0,
            },
        ),
        Err(AudioPlayoutCommitError::EmptyPlayed),
        "長さ 0 では確定できないこと"
    );
    commit_as_planned(&mut scheduler, plan, 20_000);
    assert_eq!(
        scheduler.commit(
            plan,
            AudioPlayoutCommit {
                start_at_us,
                played_us: 20_000,
            },
        ),
        Err(AudioPlayoutCommitError::NoPendingPlan),
        "二重に確定できないこと"
    );
}

#[test]
fn reset_expires_the_plan_but_keeps_the_cumulative_stats() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let old = scheduler.schedule(input(0, 0, 20_000, None));
    scheduler.record_rendered_concealment(10_000, 1);
    scheduler.reset();
    assert_eq!(
        scheduler.commit(
            old,
            AudioPlayoutCommit {
                start_at_us: play(old).start_at_us,
                played_us: 20_000,
            },
        ),
        Err(AudioPlayoutCommitError::NoPendingPlan),
        "やり直すと確定待ちの計画を失効させること"
    );
    assert_eq!(scheduler.concealed_us(), 10_000);
    assert_eq!(scheduler.concealments(), 1);
    assert_eq!(
        play(scheduler.schedule(input(1_000_000, 1_000_000, 20_000, None))).start_at_us,
        1_050_000,
        "やり直した後は到着 + 下限から並べ直すこと"
    );
}

#[test]
fn reset_stats_clears_accumulated_values() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    scheduler.record_rendered_concealment(5_000, 1);
    scheduler.reset_stats();
    assert_eq!(scheduler.drops(), 0);
    assert_eq!(scheduler.rebases(), 0);
    assert_eq!(scheduler.compressed_us(), 0);
    assert_eq!(scheduler.expanded_us(), 0);
    assert_eq!(scheduler.concealed_us(), 0);
    assert_eq!(scheduler.concealments(), 0);
}

#[test]
fn a_batch_of_old_sounds_keeps_the_unprocessed_end_within_the_limit() {
    // 到着基準と時刻基準の両方で、過去 10 秒分を 1 音ずつ流し込む。圧縮の成否を仮定せず、
    // 未加工の終端が上限 (300 ms) を超えないこと
    for timestamp_basis in [false, true] {
        let mut scheduler = AudioPlayoutScheduler::new();
        let now_us = 20_000_000;
        let mut end_us = now_us;
        for index in 0..1_000 {
            let target_start_us = if timestamp_basis {
                Some(10_000_000 + index * 10_000)
            } else {
                None
            };
            let decision =
                scheduler.schedule(input(now_us, index * 10_000, 10_000, target_start_us));
            if decision.decision() == AudioPlayoutDecision::Drop {
                continue;
            }
            let planned = play(decision);
            end_us = planned.start_at_us + 10_000;
            assert!(
                end_us <= now_us + AUDIO_PLAYOUT_MAX_DELAY_US,
                "未加工の終端が上限を超えないこと: end_us={end_us}"
            );
            commit_as_planned(&mut scheduler, decision, 10_000);
        }
        assert!(scheduler.drops() > 0, "過去の音は途中で捨てること");
        assert!(
            matches!(
                scheduler
                    .schedule(input(end_us, 10_000_000, 10_000, None))
                    .decision(),
                AudioPlayoutDecision::Play { .. }
            ),
            "捨てた後も次の音は並べられること"
        );
    }
}

#[test]
fn a_dropped_sound_does_not_move_the_arrival_anchor() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 到着は 240 ms、TIMESTAMP は 10 秒。到着基準の目標は 290 ms になり、長さ 20 ms を
    // 足すと上限 (300 ms) を超えるため捨てる
    let mut request = input(0, 10_000_000, 20_000, None);
    request.arrival_us = 240_000;
    assert_eq!(
        scheduler.schedule(request).decision(),
        AudioPlayoutDecision::Drop,
        "上限を超える音は捨てること"
    );
    assert_eq!(scheduler.rebases(), 0, "捨てた音は基準を動かさないこと");
    assert_eq!(
        play(scheduler.schedule(input(0, 20_000, 20_000, None))).start_at_us,
        70_000,
        "基準は捨てる前のままであること"
    );
}

#[test]
fn applied_compression_is_carried_into_the_next_position_in_both_bases() {
    for timestamp_basis in [false, true] {
        let mut scheduler = AudioPlayoutScheduler::new();
        // 1 つ目はどちらの経路でも時刻基準で 1.2 秒に置く
        let first = scheduler.schedule(input(1_000_000, 0, 20_000, Some(1_200_000)));
        commit_as_planned(&mut scheduler, first, 20_000);
        let second = scheduler.schedule(input(
            1_020_000,
            20_000,
            20_000,
            if timestamp_basis {
                Some(1_070_000)
            } else {
                None
            },
        ));
        assert!(
            play(second).compress_us > 0,
            "目標に遅れた音は詰めること: {second:?}"
        );
        commit_as_planned(&mut scheduler, second, 15_000);
        assert_eq!(
            scheduler.compressed_us(),
            5_000,
            "実際に詰めた長さだけを数えること"
        );
        let third = scheduler.schedule(input(
            1_040_000,
            40_000,
            20_000,
            if timestamp_basis {
                Some(1_090_000)
            } else {
                None
            },
        ));
        assert_eq!(
            play(third).start_at_us,
            1_235_000,
            "確定した長さで次の位置が決まること"
        );
    }
}

#[test]
fn an_arrival_gap_recovery_expands_and_counts_one_rebase() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 200 ms の停止の後。到着基準の目標 (210 ms) より前になるため、伸長して深さを戻す
    let recovery = scheduler.schedule(input(200_000, 20_000, 20_000, None));
    let planned = play(recovery);
    assert_eq!(planned.start_at_us, 210_000);
    assert!(
        planned.expand_us > 0,
        "浅くなった到着基準の深さを戻すこと: {planned:?}"
    );
    commit_as_planned(&mut scheduler, recovery, 25_000);
    assert_eq!(scheduler.expanded_us(), 5_000);
    assert_eq!(scheduler.rebases(), 1, "遅れて届いた音として数えること");
    assert_eq!(
        play(scheduler.schedule(input(220_000, 40_000, 20_000, None))).start_at_us,
        235_000,
        "伸ばした分だけ次の位置が後ろになること"
    );
}

#[test]
fn arrival_based_places_the_first_sound_from_the_arrival_position() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let decision = scheduler.schedule(input(0, 0, 20_000, None));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 50_000,
            basis: AudioPlayoutBasis::Arrival,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "最初の音は到着 + 再生の遅れから並べること"
    );
}

#[test]
fn arrival_based_orders_sounds_by_timestamp() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    let second = scheduler.schedule(input(20_000, 20_000, 20_000, None));
    assert_eq!(
        play(second).start_at_us,
        70_000,
        "TIMESTAMP の差どおりに並べること"
    );
    assert_eq!(play(second).total_gap_us, 0);
}

#[test]
fn arrival_based_uses_the_configured_arrival_delay() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let mut request = input(0, 0, 20_000, None);
    request.arrival_delay_us = 80_000;
    let decision = scheduler.schedule(request);
    assert_eq!(
        play(decision).start_at_us,
        80_000,
        "到着基準の遅れをそのまま使うこと"
    );
}

#[test]
fn arrival_based_rebases_after_a_late_sound() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 予定 (70 ms) より 130 ms 遅れて、205 ms に届いた
    let mut request = input(200_000, 20_000, 20_000, None);
    request.arrival_us = 200_000;
    let decision = scheduler.schedule(request);
    assert_eq!(
        play(decision).start_at_us,
        210_000,
        "今から鳴らせる最も早い時刻へずらすこと"
    );
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(
        scheduler.rebases(),
        1,
        "遅れを基準の取り直しとして数えること"
    );
}

#[test]
fn a_small_resync_jump_is_not_counted_as_a_rebase() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 予定は 70 ms、今 + 最小の余裕は 65 ms。ずらす幅が 10 ms 未満なので数えない
    let mut request = input(55_000, 20_000, 20_000, None);
    request.arrival_us = 55_000;
    let decision = scheduler.schedule(request);
    assert_eq!(play(decision).start_at_us, 70_000);
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(scheduler.rebases(), 0);
}

#[test]
fn arrival_based_rebases_on_a_big_timestamp_jump() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    // TIMESTAMP が 1 秒飛んだ。到着 + 再生の遅れ (70 ms) から並べ直す
    let decision = scheduler.schedule(input(20_000, 1_000_000, 20_000, None));
    assert_eq!(
        play(decision),
        Play {
            start_at_us: 70_000,
            basis: AudioPlayoutBasis::Arrival,
            compress_us: 0,
            expand_us: 0,
            total_gap_us: 0,
            conceal_us: 0,
            unrecoverable_gap_us: 0,
        },
        "到着 + 再生の遅れから並べ直すこと"
    );
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(scheduler.rebases(), 1);
}

#[test]
fn arrival_based_drops_when_the_rebase_cannot_fit() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 到着が 280 ms 遅れ、到着 + 再生の遅れ (330 ms) が上限 (300 ms) を超える
    let mut request = input(0, 1_000_000, 20_000, None);
    request.arrival_us = 280_000;
    assert_eq!(
        scheduler.schedule(request).decision(),
        AudioPlayoutDecision::Drop,
        "並べ直しても上限を超える音は捨てること"
    );
}

#[test]
fn a_late_sound_keeps_playing_while_the_previous_one_is_sounding() {
    let mut scheduler = AudioPlayoutScheduler::new();
    schedule_queued_sound(&mut scheduler);
    let mut request = input(0, 20_000, 20_000, Some(0));
    request.arrival_us = 0;
    let decision = scheduler.schedule(request);
    assert_eq!(
        play(decision).basis,
        AudioPlayoutBasis::Timestamp,
        "前の音がまだ鳴っている間は到着基準へ並べ直さないこと"
    );
    assert_eq!(play(decision).start_at_us, 120_000);
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(scheduler.rebases(), 0);
}

#[test]
fn a_late_sound_is_rebased_by_arrival_when_the_sound_stopped() {
    let mut scheduler = AudioPlayoutScheduler::new();
    schedule_queued_sound(&mut scheduler);
    // 前の音は 120 ms に鳴り終わっている。目標 (100 ms) を 600 ms 過ぎて届いた
    let mut request = input(700_000, 20_000, 20_000, Some(100_000));
    request.arrival_us = 700_000;
    let decision = scheduler.schedule(request);
    assert_eq!(
        play(decision).basis,
        AudioPlayoutBasis::Arrival,
        "音が途切れたら到着基準へ並べ直すこと"
    );
    assert_eq!(
        play(decision).start_at_us,
        750_000,
        "到着 + 再生の遅れから鳴らすこと"
    );
    commit_as_planned(&mut scheduler, decision, 20_000);
    assert_eq!(scheduler.rebases(), 1);
}

#[test]
fn the_limit_boundary_is_played_and_one_microsecond_over_is_dropped() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, None));
    commit_as_planned(&mut scheduler, first, 20_000);
    let limit_us = AUDIO_PLAYOUT_DELAY_US + AUDIO_PLAYOUT_BACKLOG_US;
    // 今 + 上限ちょうどに終わる音は鳴らす
    // 前の音の終わり (70 ms) から、今 + 上限ちょうどまで鳴る長さ
    let mut request = input(0, 20_000, limit_us - 70_000, None);
    request.arrival_us = 0;
    assert!(
        matches!(
            scheduler.schedule(request).decision(),
            AudioPlayoutDecision::Play { .. }
        ),
        "終端が上限ちょうどの音は鳴らすこと"
    );
    // 1 マイクロ秒でも超えたら捨てる
    let mut request = input(0, 40_000, limit_us - 70_000 + 1, None);
    request.arrival_us = 0;
    assert_eq!(
        scheduler.schedule(request).decision(),
        AudioPlayoutDecision::Drop,
        "終端が上限を超える音は捨てること"
    );
}

#[test]
fn presentation_delay_raises_the_backlog_limit() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 表示の遅れを 400 ms にすると、時刻基準の上限は 400 + 250 ms になる
    let mut request = input(0, 20_000, 20_000, Some(600_000));
    request.presentation_delay_us = 400_000;
    let decision = scheduler.schedule(request);
    assert!(
        matches!(decision.decision(), AudioPlayoutDecision::Play { .. }),
        "表示の遅れが大きいときはその分だけ待てること"
    );
}

#[test]
fn gap_is_reported_in_full_and_only_the_concealment_is_capped() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 前の音の終わり (120 ms) から 150 ms 空けて、270 ms を目標にする。TIMESTAMP も
    // 150 ms 進めて、媒体が実際に欠けた音にする
    let decision = scheduler.schedule(input(20_000, 170_000, 20_000, Some(270_000)));
    let planned = play(decision);
    assert_eq!(
        planned.total_gap_us, 150_000,
        "隙間の全長は切り捨てないこと"
    );
    assert_eq!(
        planned.conceal_us, AUDIO_PLAYOUT_MAX_CONCEAL_US,
        "補間する長さだけを上限で切ること"
    );
    assert_eq!(planned.unrecoverable_gap_us, 0);
}

#[test]
fn a_gap_at_the_minimum_is_not_concealed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 前の音の終わり (120 ms) のちょうど 0.5 ms 後は、前の音の終わりへ揃える。TIMESTAMP
    // も 0.5 ms 進めて、媒体が欠けた音にする
    let decision = scheduler.schedule(input(20_000, 20_500, 20_000, Some(120_500)));
    let planned = play(decision);
    assert_eq!(planned.start_at_us, 120_000);
    assert_eq!(planned.total_gap_us, 0, "1〜2 サンプルの無音を作らないこと");
    assert_eq!(planned.conceal_us, 0);
}

#[test]
fn a_gap_just_above_the_minimum_is_concealed() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // TIMESTAMP を 1 ms 進めた音を、前の音の終わり (120 ms) の 1 ms 後を目標にする
    let decision = scheduler.schedule(input(20_000, 21_000, 20_000, Some(121_000)));
    let planned = play(decision);
    assert_eq!(planned.total_gap_us, 1_000);
    assert_eq!(
        planned.conceal_us, 1_000,
        "下限より長い隙間は補間してよいこと"
    );
}

#[test]
fn a_gap_before_the_lead_is_counted_as_unrecoverable() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 今 (180 ms) + 最小の余裕 (10 ms) まで予約できない。前の音の終わりは 120 ms
    let decision = scheduler.schedule(input(180_000, 20_000, 20_000, Some(300_000)));
    let planned = play(decision);
    assert_eq!(planned.start_at_us, 300_000);
    assert_eq!(planned.total_gap_us, 180_000);
    assert_eq!(
        planned.unrecoverable_gap_us, 70_000,
        "予約できる最も早い時刻より前を数えること"
    );
}

#[test]
fn an_underrun_advances_the_last_end_and_does_not_double_count_the_gap() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 出力が 200 ms まで枯れた
    scheduler.note_underrun(200_000);
    assert_eq!(scheduler.last_end_us(), Some(200_000));
    // 次の音は今 + 最小の余裕から鳴り、枯れた時間を隙間として材料化しない
    let decision = scheduler.schedule(input(200_000, 20_000, 20_000, None));
    let planned = play(decision);
    assert_eq!(planned.start_at_us, 210_000);
    assert_eq!(planned.total_gap_us, 10_000, "今から並べた分だけにすること");
    assert_eq!(
        planned.conceal_us, 0,
        "今 + 最小の余裕より前は補間できないこと"
    );
    assert_eq!(planned.unrecoverable_gap_us, 10_000);
}

#[test]
fn underrun_while_still_sounding_does_nothing() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(100_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    scheduler.note_underrun(110_000);
    assert_eq!(
        scheduler.last_end_us(),
        Some(120_000),
        "鳴っている間は終わりを動かさないこと"
    );
}

#[test]
fn negative_duration_does_not_panic() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let decision = scheduler.schedule(input(0, 0, -1, None));
    // 長さは 0 として扱い、到着 + 下限に置く
    assert_eq!(play(decision).start_at_us, 50_000);
    assert_eq!(
        scheduler.commit(
            decision,
            AudioPlayoutCommit {
                start_at_us: 50_000,
                played_us: 0,
            },
        ),
        Err(AudioPlayoutCommitError::EmptyPlayed),
        "長さ 0 の音は確定できないこと"
    );
}

#[test]
fn custom_config_clamps_negative_values() {
    let scheduler = AudioPlayoutScheduler::with_config(AudioPlayoutConfig { min_lead_us: -1 });
    assert_eq!(
        scheduler.config().min_lead_us,
        0,
        "負の先行量は 0 として扱うこと"
    );
}

#[test]
fn arrival_delay_helper_clamps_to_the_configured_floor_and_the_upper_limit() {
    assert_eq!(
        audio_arrival_delay_us_with_min(10_000, 30_000),
        30_000,
        "学習した値が下限より小さいときは下限を使うこと"
    );
    assert_eq!(
        audio_arrival_delay_us_with_min(80_000, 30_000),
        80_000,
        "学習した値が下限以上ならそのまま使うこと"
    );
    assert_eq!(
        audio_arrival_delay_us_with_min(500_000, 30_000),
        TIMELINE_ARRIVAL_DELAY_US,
        "上限を超えないこと"
    );
    assert_eq!(
        audio_arrival_delay_us_with_min(10_000, 500_000),
        TIMELINE_ARRIVAL_DELAY_US,
        "下限が上限より大きくても上限で切ること"
    );
}

#[test]
fn the_stretch_deadband_follows_the_input() {
    let mut scheduler = AudioPlayoutScheduler::new();
    schedule_queued_sound(&mut scheduler);
    // 前の音の終わり (120 ms) に置くが、目標は 100 ms なので遅れは 20 ms。不感帯 10 ms なら
    // 詰め始め、音の長さの半分 (10 ms) で切る
    let mut request = input(20_000, 20_000, 20_000, Some(100_000));
    request.stretch_min_us = Some(10_000);
    let decision = scheduler.schedule(request);
    assert_eq!(play(decision).compress_us, 10_000);
}

#[test]
fn a_lateness_beyond_the_maximum_is_still_played_when_the_sound_is_continuous() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 250_000, None));
    commit_as_planned(&mut scheduler, first, 250_000);
    // 前の音は 50 ms から 300 ms まで鳴る。今は 200 ms で、目標は -400 ms なので
    // 500 ms 以上遅れているが、音が続いている間は到着基準へ並べ直さない
    let mut request = input(200_000, 250_000, 20_000, Some(-400_000));
    request.arrival_us = 200_000;
    let decision = scheduler.schedule(request);
    assert_eq!(play(decision).basis, AudioPlayoutBasis::Timestamp);
    assert!(matches!(
        decision.decision(),
        AudioPlayoutDecision::Play { .. }
    ));
}

/// 入力の不感帯が負でも 0 として扱い panic しないこと
///
/// `AudioPlayoutInput::stretch_min_us` を負のまま使うと `-deadband_us` が i64::MIN で
/// overflow する。
#[test]
fn the_stretch_deadband_clamps_negative_input() {
    for deadband in [i64::MIN, -1] {
        let mut scheduler = AudioPlayoutScheduler::new();
        schedule_queued_sound(&mut scheduler);
        let mut request = input(20_000, 20_000, 20_000, Some(100_000));
        request.stretch_min_us = Some(deadband);
        let plan = play(scheduler.schedule(request));
        assert_eq!(
            plan.compress_us, 10_000,
            "不感帯 0 として詰め量を決めること: deadband={deadband}"
        );
        assert_eq!(
            plan.expand_us, 0,
            "timestamp 経路では伸ばさないこと: deadband={deadband}"
        );
    }
}

/// 時刻の候補を区別できない音は出力の末尾へつなぎ、次の音に時刻差の穴を残さないこと
///
/// moqt-js の「曖昧な音は出力の末尾へ並べ、次の音に時刻差の穴を残さない」に対応する。
#[test]
fn an_untimed_sound_is_chained_to_the_output_end_without_an_anchor() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(1_000_000, 0, 20_000, None));
    assert_eq!(play(first).start_at_us, 1_050_000);
    commit_as_planned(&mut scheduler, first, 20_000);

    // 時刻の無い音は目標の時刻を渡されても時刻基準で並べず、直前の音の終わりへつなぐ
    let mut request = input(1_000_000, 0, 20_000, Some(900_000));
    request.timestamp_us = None;
    let untimed = scheduler.schedule(request);
    let planned = play(untimed);
    assert_eq!(
        planned.basis,
        AudioPlayoutBasis::Arrival,
        "時刻の無い音は時刻基準で並べないこと"
    );
    assert_eq!(
        planned.start_at_us, 1_070_000,
        "時刻の無い音は直前の音の終わりへつなぐこと"
    );
    assert_eq!(planned.total_gap_us, 0, "隙間を作らないこと");
    // 加工せずに積んだものとして確定する
    commit_as_planned(&mut scheduler, untimed, 20_000);

    // 直前の音とどの媒体区間が連続するかは分からない。偽の時刻を起点に穴を予約しない
    let next = play(scheduler.schedule(input(1_040_000, 100_000, 20_000, None)));
    assert_eq!(next.start_at_us, 1_090_000, "出力の末尾へつなぐこと");
    assert_eq!(next.total_gap_us, 0, "時刻差の穴を作らないこと");
}

/// 順序が逆転した古い音を捨てた数は、予約を進めず確定待ちの計画も失効させないこと
#[test]
fn a_media_drop_is_counted_without_touching_the_pending_plan() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let plan = scheduler.schedule(input(0, 0, 20_000, None));
    scheduler.record_media_drop();
    assert_eq!(scheduler.drops(), 1, "捨てた音として数えること");
    assert_eq!(scheduler.last_end_us(), None, "予約の位置を進めないこと");
    let played = commit_as_planned(&mut scheduler, plan, 20_000);
    assert_eq!(
        played.start_at_us, 50_000,
        "確定待ちの計画はそのまま確定できること"
    );
}

/// 媒体が連続していれば、目標が後ろへ動いても穴を作らず伸長で深さを戻すこと
///
/// moqt-js の「媒体が連続していれば目標が後ろへ動いても穴を作らず、足りない深さは伸長で
/// 戻す」に対応する。媒体が実際に 1 フレーム欠けた後は、欠けた分の穴を残して目標へ置く。
#[test]
fn continuous_media_connects_to_the_previous_end_and_expands_instead_of_opening_a_hole() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(input(0, 0, 20_000, Some(50_000)));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 目標が 30 ms 後ろへ動いた (揺らぎの推定や同期の補償が増えた) が、媒体は直前の音の
    // 続きである。目標の位置へ置くと、欠けていない音の間に 30 ms の穴ができて補間が入る
    let next = scheduler.schedule(input(20_000, 20_000, 20_000, Some(100_000)));
    let planned = play(next);
    assert_eq!(planned.start_at_us, 70_000, "直前の音の終端へつなぐこと");
    assert_eq!(planned.total_gap_us, 0, "穴を作らないこと");
    assert!(
        planned.expand_us > 0,
        "足りない深さは時間伸長で戻すこと: {planned:?}"
    );
    commit_as_planned(&mut scheduler, next, 20_000 + planned.expand_us);

    // 媒体が実際に 1 フレーム欠けたときは、その長さの穴を残して目標の位置へ置く。つなぐと
    // 欠けた分だけ再生位置が早まり、後から届いた音を差し込む場所も無くなる
    let after_loss = scheduler.schedule(input(60_000, 60_000, 20_000, Some(140_000)));
    let planned = play(after_loss);
    assert_eq!(
        planned.start_at_us, 140_000,
        "欠けた後は目標の位置へ置くこと"
    );
    assert!(
        planned.total_gap_us > 0,
        "欠けた媒体の分の穴を残すこと: {planned:?}"
    );
}

/// 遅着で予約が尽きることが続く間は、圧縮を止めて到着から予算の深さへ戻すこと
///
/// moqt-js の「遅着で予約が尽きることが続く間は、圧縮を止めて到着から予算の深さへ戻す」に
/// 対応する。1 回だけの遅着では従来どおり予定へ戻すために圧縮を求め、2 回目から供給不足と
/// して扱う。尽きた直後の音は 1 フレーム分だけ深く置き、予算が浅いときは予算より深く置かない。
#[test]
fn repeated_late_underruns_stop_compression_and_restore_the_arrival_depth() {
    let mut scheduler = AudioPlayoutScheduler::new();
    start_with_one_late_underrun(&mut scheduler);
    // 1 回目の遅着と一緒に届いた続きは、従来どおり予定へ戻すために圧縮を求める
    let first_clump = scheduler.schedule(timed_input(1_500_000, 40_000, 1_240_000, 200_000));
    assert!(
        play(first_clump).compress_us > 0,
        "1 回だけの遅着では予定へ戻すこと: {:?}",
        play(first_clump)
    );
    commit_as_planned(&mut scheduler, first_clump, 20_000);
    assert_eq!(scheduler.starvations(), 0);

    // 100 ms 後に再び予約が尽きてから届く。到着が再生に追い付いていない (供給不足)。
    // 書ける最も早い位置 (1.61 秒) へ置くと、次に届くまでにまた尽きる
    let second = scheduler.schedule(timed_input(1_600_000, 60_000, 1_260_000, 200_000));
    let planned = play(second);
    assert_eq!(
        planned.start_at_us, 1_630_000,
        "1 フレーム分だけ深く置くこと"
    );
    assert_eq!(planned.total_gap_us, 80_000);
    assert_eq!(planned.compress_us, 0);
    assert_eq!(
        planned.expand_us, 20_000,
        "尽きた直後の音から伸長を求めること"
    );
    commit_as_planned(&mut scheduler, second, 25_000);
    assert_eq!(scheduler.starvations(), 1);

    // 溜まっていた続きがまとめて届く。時刻基準の予定は過去にあるが、到着から予算の深さ
    // (1.6 + 0.2 = 1.8 秒) に届くまでは圧縮せず、伸長を求める。伸長は成立しなかったとする
    let mut compressed_at: Option<i64> = None;
    for index in 4..16 {
        let decision = scheduler.schedule(timed_input(
            1_600_000,
            index * 20_000,
            1_200_000 + index * 20_000,
            200_000,
        ));
        let planned = play(decision);
        assert_eq!(
            planned.total_gap_us, 0,
            "連続する媒体の間に穴を作らないこと: {planned:?}"
        );
        if planned.start_at_us < 1_800_000 - 20_000 {
            assert_eq!(
                planned.compress_us, 0,
                "深さが足りない間は圧縮しないこと: {planned:?}"
            );
            assert!(
                planned.expand_us > 0,
                "深さが足りない間は伸長を求めること: {planned:?}"
            );
        }
        if planned.compress_us > 0 && compressed_at.is_none() {
            compressed_at = Some(planned.start_at_us);
        }
        commit_as_planned(&mut scheduler, decision, 20_000);
    }
    // 予算の深さ (1.8 秒) を不感帯 (20 ms) 以上超えた最初の音 (1.835 秒) から圧縮する
    assert_eq!(
        compressed_at,
        Some(1_835_000),
        "予算を超えた分から圧縮を始めること"
    );

    // 供給不足の間にまた尽きた。予算が 25 ms しか無いときは、予算の深さ (1.9 + 0.025 秒) を
    // 超えてまで深くは置かない
    let shallow = scheduler.schedule(timed_input(1_900_000, 320_000, 1_520_000, 25_000));
    assert_eq!(
        play(shallow).start_at_us,
        1_925_000,
        "予算より深く置かないこと"
    );
    assert_eq!(
        scheduler.starvations(),
        1,
        "続いている間は 1 回と数えること"
    );
}

/// 遅着直後に予約の先行量だけが少し不足しても、供給不足にしないこと
///
/// moqt-js の「遅着直後に予約の先行量だけが少し不足しても、供給不足にしない」に対応する。
#[test]
fn small_lead_shortfall_right_after_a_late_underrun_is_not_starvation() {
    let mut scheduler = AudioPlayoutScheduler::new();
    start_with_one_late_underrun(&mut scheduler);
    // 前回の音は 1.53 秒まで残っている。書き込みの先行量には 1 ms 足りないが、
    // ここで再び尽きたとみなすと、20 ms の補間と伸長を自ら作ってしまう
    let next = scheduler.schedule(timed_input(1_521_000, 40_000, 1_240_000, 200_000));
    let planned = play(next);
    assert_eq!(planned.start_at_us, 1_531_000);
    assert_eq!(planned.total_gap_us, 1_000);
    assert_eq!(planned.expand_us, 0);
    commit_as_planned(&mut scheduler, next, 20_000);
    assert_eq!(scheduler.starvations(), 0);
}

/// 1 秒を超えて離れた遅着は供給不足とみなさないこと
///
/// moqt-js の「1 秒を超えて離れた遅着は供給不足とみなさない」に対応する。
#[test]
fn late_sound_more_than_one_second_after_the_last_underrun_is_not_starvation() {
    let mut scheduler = AudioPlayoutScheduler::new();
    start_with_one_late_underrun(&mut scheduler);
    // 1.1 秒後に、媒体が飛んだ後の音が予定 (2.3 秒) を過ぎて届く。予約は尽きている
    let second = scheduler.schedule(timed_input(2_600_000, 1_100_000, 2_300_000, 200_000));
    assert_eq!(play(second).start_at_us, 2_610_000);
    assert_eq!(play(second).expand_us, 0, "伸長を求めないこと");
    commit_as_planned(&mut scheduler, second, 20_000);
    let clump = scheduler.schedule(timed_input(2_600_000, 1_120_000, 2_320_000, 200_000));
    assert!(
        play(clump).compress_us > 0,
        "従来どおり圧縮で予定へ戻すこと: {:?}",
        play(clump)
    );
    assert_eq!(scheduler.starvations(), 0);
}

/// 遅着が 1 秒無ければ供給不足を解除し、時刻基準の目標だけへ戻すこと
///
/// moqt-js の「遅着が 1 秒無ければ供給不足を解除し、時刻基準の目標だけへ戻す」に対応する。
#[test]
fn starvation_is_released_after_one_second_without_late_sounds() {
    let mut scheduler = AudioPlayoutScheduler::new();
    start_with_one_late_underrun(&mut scheduler);
    let second = scheduler.schedule(timed_input(1_600_000, 40_000, 1_240_000, 200_000));
    assert!(
        play(second).expand_us > 0,
        "2 回目の遅着で供給不足に入ること: {:?}",
        play(second)
    );
    commit_as_planned(&mut scheduler, second, 20_000);

    // 最後の遅着 (1.6 秒) から 0.8 秒後。予定には間に合っているが、到着からの深さは
    // 50 ms しか無い。解除までは到着から予算の深さを保つ
    let held = scheduler.schedule(timed_input(2_400_000, 2_000_000, 2_450_000, 200_000));
    assert_eq!(
        play(held).start_at_us,
        2_450_000,
        "間に合った音は予定の位置へ置くこと"
    );
    assert!(
        play(held).expand_us > 0,
        "解除までは深さを戻すこと: {:?}",
        play(held)
    );
    commit_as_planned(&mut scheduler, held, 20_000);

    // 最後の遅着から 1.1 秒後。同じ深さでも、時刻基準の目標どおりなら伸縮しない
    let released = scheduler.schedule(timed_input(2_700_000, 2_300_000, 2_750_000, 200_000));
    assert_eq!(play(released).start_at_us, 2_750_000);
    assert_eq!(
        play(released).expand_us,
        0,
        "解除後は時刻基準の目標だけを使うこと"
    );
    assert_eq!(play(released).compress_us, 0);
}

/// 投入に失敗した計画と reset の前の遅着は、供給不足の判定に数えないこと
///
/// moqt-js の「投入に失敗した計画と reset の前の遅着は、供給不足の判定に数えない」に対応する。
#[test]
fn uncommitted_plans_and_late_sounds_before_reset_are_not_counted_as_starvation() {
    let mut scheduler = AudioPlayoutScheduler::new();
    let first = scheduler.schedule(timed_input(1_000_000, 0, 1_200_000, 200_000));
    commit_as_planned(&mut scheduler, first, 20_000);
    // 遅着で予約が尽きた音の計画を作るが、投入に失敗して確定しない
    let _failed = scheduler.schedule(timed_input(1_500_000, 20_000, 1_220_000, 200_000));
    // 同じ音を 100 ms 後に計画し直す。確定した遅着はまだ無いため、これが 1 回目である
    let retried = scheduler.schedule(timed_input(1_600_000, 20_000, 1_220_000, 200_000));
    assert_eq!(
        play(retried).expand_us,
        0,
        "確定していない遅着を数えないこと"
    );
    commit_as_planned(&mut scheduler, retried, 20_000);

    // 出力を作り直す。作り直した後の最初の音は、前の予約が無いため尽きた扱いにならない
    scheduler.reset();
    let restarted = scheduler.schedule(timed_input(1_700_000, 400_000, 1_600_000, 200_000));
    commit_as_planned(&mut scheduler, restarted, 20_000);
    // reset の前の遅着 (1.6 秒) から 1 秒以内に尽きても、作り直した後では 1 回目である
    let after_reset = scheduler.schedule(timed_input(1_900_000, 420_000, 1_620_000, 200_000));
    assert_eq!(play(after_reset).start_at_us, 1_910_000);
    assert_eq!(
        play(after_reset).expand_us,
        0,
        "reset の前の遅着を数えないこと"
    );
    assert_eq!(scheduler.starvations(), 0);
}

/// reset は供給不足の回数を残し、reset_stats は回数を消すこと
///
/// moqt-js の reset は累積統計を消さない。moqt-rs は累積統計だけを消す reset_stats を
/// 別に持つため、その契約を確かめる。
#[test]
fn reset_keeps_the_starvation_count_while_reset_stats_clears_it() {
    let mut scheduler = AudioPlayoutScheduler::new();
    start_with_one_late_underrun(&mut scheduler);
    let second = scheduler.schedule(timed_input(1_600_000, 40_000, 1_240_000, 200_000));
    commit_as_planned(&mut scheduler, second, 20_000);
    assert_eq!(scheduler.starvations(), 1);
    scheduler.reset();
    assert_eq!(
        scheduler.starvations(),
        1,
        "reset は供給不足とみなした回数を残すこと"
    );
    scheduler.reset_stats();
    assert_eq!(
        scheduler.starvations(),
        0,
        "reset_stats は供給不足とみなした回数を消すこと"
    );
}

/// 供給不足の受け入れ条件を確かめる到着列の、音声 1 フレームの長さ (マイクロ秒)
const STARVATION_AUDIO_FRAME_US: i64 = 20_000;
/// 経路が細っていないときの、到着 - TIMESTAMP (マイクロ秒)
const STARVATION_BASE_LAG_US: i64 = 15_000;
/// 模擬する長さ (マイクロ秒)
const STARVATION_SCENARIO_US: i64 = 110_000_000;
/// 細りが始まる時刻 (マイクロ秒)
///
/// 1 回目で予算が遅れを学習し、2 回目以降を受け入れ条件にする。
const STARVATION_THIN_STARTS_US: [i64; 3] = [30_000_000, 60_000_000, 90_000_000];
/// 1 回の細りの長さ (マイクロ秒)
const STARVATION_THIN_US: i64 = 4_000_000;
/// 細っている間と、その後に溜まった分が届く間の、かたまりの間隔 (マイクロ秒)
const STARVATION_CLUMP_INTERVAL_US: i64 = 100_000;
/// 細っている間に 1 かたまりで届くフレーム数 (実時間の 80 %)
const STARVATION_THIN_CLUMP_FRAMES: usize = 4;
/// 溜まった分が届く間に 1 かたまりで届くフレーム数 (実時間の 160 %)
const STARVATION_BURST_CLUMP_FRAMES: usize = 8;
/// 1 回の時間伸縮で動かせる長さ (マイクロ秒)。有声音の周期 1 つ分
const STARVATION_STRETCH_PERIOD_US: i64 = 6_000;

/// フレームごとの到着時刻 (マイクロ秒) を作る
///
/// 添字 i のフレームは `i * 20` ms に送られ、経路が細っていなければ 15 ms 後に届く。細りの
/// 間は 100 ms ごとに 4 フレームだけ届き、細りが終わると 100 ms ごとに 8 フレームずつ届いて
/// 追い付く。乱数を使わず、同じ入力で同じ結果になるようにする。
fn generate_starvation_arrivals() -> Vec<i64> {
    let frames = usize::try_from(STARVATION_SCENARIO_US / STARVATION_AUDIO_FRAME_US)
        .expect("模擬するフレーム数が usize に収まる");
    let mut arrivals = Vec::new();
    let mut next = 0usize;
    let mut behind = false;
    let mut now_us = 0i64;
    while next < frames {
        let thinning = STARVATION_THIN_STARTS_US
            .iter()
            .any(|start_us| now_us >= *start_us && now_us < *start_us + STARVATION_THIN_US);
        if thinning {
            behind = true;
        }
        if !behind {
            while next < frames
                && (next as i64)
                    .saturating_mul(STARVATION_AUDIO_FRAME_US)
                    .saturating_add(STARVATION_BASE_LAG_US)
                    <= now_us
            {
                arrivals.push(now_us);
                next += 1;
            }
            now_us += 1_000;
            continue;
        }
        if now_us % STARVATION_CLUMP_INTERVAL_US != 0 {
            now_us += 1_000;
            continue;
        }
        let clump_frames = if thinning {
            STARVATION_THIN_CLUMP_FRAMES
        } else {
            STARVATION_BURST_CLUMP_FRAMES
        };
        let mut count = 0usize;
        while count < clump_frames
            && next < frames
            && (next as i64)
                .saturating_mul(STARVATION_AUDIO_FRAME_US)
                .saturating_add(STARVATION_BASE_LAG_US)
                <= now_us
        {
            // 同じかたまりの音も、復号の出力は少しずつ遅れて届く
            arrivals.push(now_us + count as i64 * 300);
            next += 1;
            count += 1;
        }
        // 送られた分をすべて届け終えたら、元の経路へ戻る
        if !thinning
            && (next >= frames
                || (next as i64)
                    .saturating_mul(STARVATION_AUDIO_FRAME_US)
                    .saturating_add(STARVATION_BASE_LAG_US)
                    > now_us)
        {
            behind = false;
        }
        now_us += 1_000;
    }
    arrivals
}

/// 予約した 1 フレームの記録
#[derive(Debug, Clone, Copy)]
struct PlayedFrame {
    /// 届いた時刻 (マイクロ秒)
    arrival_us: i64,
    /// 直前の予約の終端からの穴 (マイクロ秒)。0 なら穴は無い
    gap_us: i64,
    /// 時刻基準の予定からの遅れ (マイクロ秒)
    lateness_us: i64,
    /// 実際に成立した伸縮 (マイクロ秒)。正が伸長、負が圧縮
    stretch_us: i64,
    /// この音までに供給不足とみなした回数 (累積)
    starvations: u64,
}

/// 到着列を、時間軸とスケジューラを本物のまま繋いで流す
///
/// moqt-js の `audioPlayoutStarvation.test.ts` の `runScenario` に対応する。moqt-js は
/// 出力時計の対応 (`AudioClockBridge`) を本物のまま繋ぐが、moqt-rs には対応する公開 API が
/// 無いため、到着と今の時刻を同じ壁時計にし、実出力の先行量の観測は渡さない (moqt-rs の
/// 受信側と同じ)。時間伸縮は「周期 1 つ分 (6 ms) だけ、4 フレームに 3 回成立する」とする。
/// 実装が 1 回に動かせるのは周期 1 つ分であり、周期が確かでない音では成立しないためである。
fn run_starvation_scenario(arrivals: &[i64]) -> (Vec<PlayedFrame>, u64) {
    let mut timeline = PlayoutTimeline::new();
    let mut scheduler = AudioPlayoutScheduler::new();
    let mut frames = Vec::new();
    let mut next_video_index = 0i64;
    for (index, &arrival_us) in arrivals.iter().enumerate() {
        let send_us = index as i64 * STARVATION_AUDIO_FRAME_US;
        while next_video_index * 1_000_000 <= send_us * 30 {
            let video_send_us = next_video_index * 1_000_000 / 30;
            timeline.observe(Track::Video, arrival_us, video_send_us - 2_000);
            next_video_index += 1;
        }
        let timestamp_us = send_us;
        timeline.observe(Track::Audio, arrival_us, timestamp_us);
        let target_start_us = timeline.present_us(Track::Audio, timestamp_us);
        let min_delay_us = timeline.config().audio_min_delay_us;
        let delay_us = timeline
            .playout_delay_us()
            .unwrap_or(TIMELINE_AUDIO_DELAY_FLOOR_US)
            .max(min_delay_us);
        let arrival_delay_us = if target_start_us.is_some() {
            audio_arrival_delay_us_with_min(delay_us, min_delay_us)
        } else {
            min_delay_us
        };
        let presentation_delay_us = timeline
            .presentation_extra_delay_us()
            .unwrap_or(min_delay_us);
        let default_deadband_us = AUDIO_PLAYOUT_STRETCH_MIN_US.min((min_delay_us / 2).max(5_000));
        let stretch_min_us = timeline.compression_deadband_us(default_deadband_us);
        let plan = scheduler.schedule(AudioPlayoutInput {
            now_us: arrival_us,
            arrival_us,
            timestamp_us: Some(timestamp_us),
            duration_us: STARVATION_AUDIO_FRAME_US,
            target_start_us,
            enforce_target: target_start_us.is_some(),
            delay_us,
            arrival_delay_us,
            presentation_delay_us,
            stretch_min_us: Some(stretch_min_us),
        });
        let AudioPlayoutDecision::Play {
            start_at_us,
            basis,
            compress_us,
            expand_us,
            total_gap_us,
            ..
        } = plan.decision()
        else {
            continue;
        };
        // 周期 1 つ分に届かない要求と、4 フレームに 1 回の周期が確かでない音では成立しない
        let stretchable = index % 4 != 3;
        let compress_applied_us = if stretchable && compress_us >= STARVATION_STRETCH_PERIOD_US {
            STARVATION_STRETCH_PERIOD_US
        } else {
            0
        };
        let expand_applied_us = if stretchable && expand_us >= STARVATION_STRETCH_PERIOD_US {
            STARVATION_STRETCH_PERIOD_US
        } else {
            0
        };
        let played_us = STARVATION_AUDIO_FRAME_US - compress_applied_us + expand_applied_us;
        let play = scheduler
            .commit(
                plan,
                AudioPlayoutCommit {
                    start_at_us,
                    played_us,
                },
            )
            .expect("模擬した音を計画の位置と長さで確定できること");
        frames.push(PlayedFrame {
            arrival_us,
            gap_us: total_gap_us,
            lateness_us: scheduler.lateness_us(),
            stretch_us: expand_applied_us - compress_applied_us,
            starvations: scheduler.starvations(),
        });
        timeline.observe_audio_arrival_delay(
            if basis == AudioPlayoutBasis::Arrival {
                Some(play.start_at_us.saturating_sub(arrival_us))
            } else {
                None
            },
            arrival_us,
        );
    }
    (frames, scheduler.drops())
}

/// 到着が再生より遅い状態が続くときの音声再生の受け入れ条件
///
/// moqt-js の `audioPlayoutStarvation.test.ts` の 3 つの受け入れ条件に対応する。実会議の
/// 到着の再生ではなく、実測の分布に似せて作った到着列で確かめる。
#[test]
fn thinning_arrivals_do_not_repeat_concealment_and_return_to_the_timeline_target() {
    let arrivals = generate_starvation_arrivals();
    let (frames, _drops) = run_starvation_scenario(&arrivals);
    // 予算が遅れを学習した後の細り (2 回目と 3 回目)。溜まった分が届き終わるまでを含める
    for start_us in STARVATION_THIN_STARTS_US.iter().skip(1) {
        let from_us = *start_us;
        let to_us = *start_us + STARVATION_THIN_US + 3_000_000;
        let mut holes_per_second = std::collections::BTreeMap::<i64, usize>::new();
        for frame in &frames {
            if frame.arrival_us < from_us || frame.arrival_us >= to_us || frame.gap_us <= 0 {
                continue;
            }
            let second = frame.arrival_us / 1_000_000;
            *holes_per_second.entry(second).or_insert(0) += 1;
        }
        let max_per_second = holes_per_second
            .values()
            .copied()
            .fold(0usize, |max, count| max.max(count));
        let total: usize = holes_per_second.values().sum();
        assert!(
            max_per_second < 5,
            "1 秒に 5 回以上の補間が入る秒が無いこと: start_us={start_us} max_per_second={max_per_second} total={total}"
        );
        assert!(
            total <= 12,
            "1 回の細りの補間が 12 回以下であること: start_us={start_us} total={total}"
        );
    }
    // 細りが終わって溜まった音が届いた後は、時刻基準の予定へ戻る
    for start_us in STARVATION_THIN_STARTS_US {
        let from_us = start_us + STARVATION_THIN_US + 10_000_000;
        let to_us = start_us + STARVATION_THIN_US + 15_000_000;
        let settled: Vec<&PlayedFrame> = frames
            .iter()
            .filter(|frame| frame.arrival_us >= from_us && frame.arrival_us < to_us)
            .collect();
        assert!(
            settled.len() > 200,
            "細りの後の区間に十分な音があること: start_us={start_us} frames={}",
            settled.len()
        );
        let max_lateness_us = settled
            .iter()
            .map(|frame| frame.lateness_us)
            .max()
            .unwrap_or(0);
        assert!(
            max_lateness_us < AUDIO_PLAYOUT_STRETCH_MIN_US,
            "細りの後の予定からの遅れが不感帯未満であること: start_us={start_us} max_lateness_us={max_lateness_us}"
        );
        assert!(
            settled
                .iter()
                .all(|frame| frame.gap_us == 0 && frame.stretch_us == 0),
            "予定へ戻った後は、穴も伸縮も無いこと: start_us={start_us}"
        );
    }
    // 到着が乱れていない間は、供給不足とみなさず、伸縮もしない
    let first_thin_us = STARVATION_THIN_STARTS_US[0];
    // 開始直後の 2 秒は、基準と到着の分布がまだ揃っていない
    let quiet: Vec<&PlayedFrame> = frames
        .iter()
        .filter(|frame| frame.arrival_us >= 2_000_000 && frame.arrival_us < first_thin_us)
        .collect();
    assert!(
        quiet.len() > 1_000,
        "乱れていない区間に十分な音があること: frames={}",
        quiet.len()
    );
    assert_eq!(
        quiet.last().map(|frame| frame.starvations),
        Some(0),
        "到着が乱れていない間は供給不足とみなさないこと"
    );
    assert!(
        quiet
            .iter()
            .all(|frame| frame.gap_us == 0 && frame.stretch_us == 0),
        "到着が乱れていない間は、穴も伸縮も無いこと"
    );
    // 細りは 3 回あり、それぞれを 1 回の供給不足として扱う
    assert_eq!(
        frames.last().map(|frame| frame.starvations),
        Some(STARVATION_THIN_STARTS_US.len() as u64),
        "細りをそれぞれ 1 回の供給不足として数えること"
    );
}
