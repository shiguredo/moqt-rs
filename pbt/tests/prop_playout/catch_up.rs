//! 受信側の音声の追いつきのプロパティテスト
//!
//! 任意の観測列に対して、遅れが上限の中へ戻れば必ず追いつきが終わること、追いつきを
//! 始めた間隔がクールダウン以上であること、上限が下限以上であること、TIMESTAMP の跳びが
//! 無ければ (次の音が直前の音の終端から始まれば) 音の長さが変わっても飛んだ音を数えない
//! こと、統計が生の遅れと「復号が足している遅れ」を混同しないこと、飛んだ音の長さが媒体上
//! の欠落の長さに一致することを検証する。分岐ごとに到達を数え、検証が空振りしていないことも
//! 確かめる。

use std::cell::Cell;

use pbt::common::test_runner;
use shiguredo_moqt::playout::catch_up::{
    AUDIO_RECEIVE_CATCH_UP_COOLDOWN_MS, AUDIO_RECEIVE_CATCH_UP_MIN_MS, AudioReceiveCatchUp,
    AudioReceiveCatchUpObservation, AudioReceiveCatchUpStats,
};

/// 遅れが上限へ戻れば必ず追いつきが終わり、始めた間隔がクールダウン以上であること
#[test]
fn the_catch_up_always_ends_and_respects_the_cooldown() -> noprop::TestResult {
    // 追いつきを始めた場合と、遅れが上限へ戻った場合の両方を通ったことを数える
    let started_seen = Cell::new(0usize);
    let ended_seen = Cell::new(0usize);
    // 入力の遅れが測れた観測と測れなかった観測の両方を通ったことを数える
    let measured_seen = Cell::new(0usize);
    let unmeasured_seen = Cell::new(0usize);
    // 追いつきの最中に、前の音と長さの違う音を観測したことを数える (直前の終端から測って
    // いなければ、ここで飛んだ音を数えてしまう)
    let length_change_while_catching_up = Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut catch_up = AudioReceiveCatchUp::new();
        let mut now_ms = 0i64;
        // 次の音の TIMESTAMP。直前の音の終端 (TIMESTAMP + 長さ) と同じ値にする
        let mut next_timestamp_us = 0i64;
        let mut previous_duration_ms: Option<i64> = None;
        let mut started_at_ms: Option<i64> = None;
        let records = noprop::sample_usize_in(ctx, 1..=200);
        for _ in 0..records {
            now_ms = now_ms.saturating_add(noprop::sample_with_boundaries(
                ctx,
                &[20, 100, 250, 1_000],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 1..=2_000) as i64,
            ));
            // 遅れは健全な値・上限の前後・大きな跳びを混ぜる
            let lag_ms = noprop::sample_with_boundaries(
                ctx,
                &[0, 20, 60, 100, 200, 500],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..=800) as i64,
            ) as i64;
            // 入力の遅れは、測れない場合・出力の遅れの一部である場合・出力の遅れと同じ場合を
            // 混ぜる。出力の遅れと同じときは「復号が足している遅れ」が 0 になる
            let input_lag_ms = if noprop::sample_bool(ctx) {
                None
            } else if noprop::sample_bool(ctx) {
                Some(noprop::sample_usize_in(ctx, 0..=800) as i64)
            } else {
                Some(lag_ms)
            };
            // 負の遅れ (配信側の時計が先へ進んでいる) は 0 に寄せる
            let decode_lag_ms = input_lag_ms
                .map_or(lag_ms, |input_lag_ms| lag_ms.saturating_sub(input_lag_ms))
                .max(0);
            let duration_ms = if noprop::sample_bool(ctx) { 20 } else { 10 };
            // 復号の出力の TIMESTAMP は投入の順に、直前の音の長さだけ進む (跳びが無い)。
            // 音の長さが変わっても、次の音は直前の音の終端から始まる
            let timestamp_us = next_timestamp_us;
            next_timestamp_us = next_timestamp_us.saturating_add(duration_ms * 1_000);
            let catching_up_before = catch_up.snapshot().catching_up;
            if catching_up_before && previous_duration_ms.is_some_and(|ms| ms != duration_ms) {
                length_change_while_catching_up.set(length_change_while_catching_up.get() + 1);
            }
            previous_duration_ms = Some(duration_ms);

            let decision = catch_up.observe(AudioReceiveCatchUpObservation {
                now_us: now_ms * 1_000,
                lag_us: lag_ms * 1_000,
                input_lag_us: input_lag_ms.map(|input_lag_ms| input_lag_ms * 1_000),
                duration_us: duration_ms * 1_000,
                timestamp_us,
            });
            let stats = catch_up.snapshot();

            // 統計は生の遅れと、引いた値を混同しない
            assert_eq!(
                stats.lag_ms,
                Some(lag_ms),
                "生の出力の遅れを残していない: {stats:?}"
            );
            assert_eq!(
                stats.input_lag_ms, input_lag_ms,
                "入力の遅れを渡したとおりに残していない: {stats:?}"
            );
            assert!(
                decode_lag_ms >= 0,
                "「復号が足している遅れ」が負になった: {decode_lag_ms}"
            );
            assert_eq!(
                stats.decode_lag_ms,
                Some(decode_lag_ms),
                "「復号が足している遅れ」が引いた値と一致しない: {stats:?}"
            );
            assert!(
                stats
                    .max_lag_ms
                    .is_some_and(|max_lag_ms| max_lag_ms >= lag_ms),
                "最大の遅れが生の遅れを下回った: {stats:?}"
            );
            if input_lag_ms.is_some() {
                measured_seen.set(measured_seen.get() + 1);
            } else {
                unmeasured_seen.set(unmeasured_seen.get() + 1);
            }
            assert!(
                stats.limit_ms >= AUDIO_RECEIVE_CATCH_UP_MIN_MS,
                "上限が下限を下回った: {stats:?}"
            );
            assert!(
                stats.skipped_frames == 0,
                "跳びが無いのに飛んだ音を数えた: {stats:?}"
            );
            if decision.rebuild_decoder {
                if let Some(previous_ms) = started_at_ms {
                    assert!(
                        now_ms.saturating_sub(previous_ms) >= AUDIO_RECEIVE_CATCH_UP_COOLDOWN_MS,
                        "クールダウンの間で始めた: previous={previous_ms} now={now_ms}"
                    );
                }
                started_at_ms = Some(now_ms);
                started_seen.set(started_seen.get() + 1);
            }
            // 「復号が足している遅れ」が上限の中へ戻った観測の後は、追いつきが終わっている
            if decode_lag_ms <= stats.limit_ms {
                assert!(
                    !stats.catching_up,
                    "復号が足している遅れが上限の中なのに追いつきが続いている: \
                     lag={lag_ms} decode={decode_lag_ms} {stats:?}"
                );
                ended_seen.set(ended_seen.get() + 1);
            }
        }
        Ok(())
    })?;
    assert!(
        started_seen.get() > 0,
        "追いつきを始める場合を一度も検証していない\n{runner}"
    );
    assert!(
        ended_seen.get() > 0,
        "遅れが上限へ戻る場合を一度も検証していない\n{runner}"
    );
    assert!(
        measured_seen.get() > 0,
        "入力の遅れが測れる場合を一度も検証していない\n{runner}"
    );
    assert!(
        unmeasured_seen.get() > 0,
        "入力の遅れが測れない場合を一度も検証していない\n{runner}"
    );
    assert!(
        length_change_while_catching_up.get() > 0,
        "追いつきの最中に音の長さが変わる場合を一度も検証していない\n{runner}"
    );
    Ok(())
}

/// 音の長さが変わっても、直前の音の終端から次の音の TIMESTAMP までの欠落だけを数えること
///
/// 追いつきの最中に、長さの変わる音と媒体上の欠落を任意に並べる。飛んだ長さの合計は欠落の
/// 長さの合計 (丸めの許容 1 ms 以下の欠落を除く) に一致し、飛んだ音の数は、欠落ごとに
/// 「欠落が次の音の長さの何個分かを四捨五入した数 (1 以上)」を足した数に一致する。
#[test]
fn skipped_audio_matches_the_media_gaps_with_variable_lengths() -> noprop::TestResult {
    // 丸めの許容 (1 ms) 以下の欠落、許容を超える欠落、欠落の無い場合の到達を数える
    let small_gap_seen = Cell::new(0usize);
    let skipped_gap_seen = Cell::new(0usize);
    let length_change_seen = Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut catch_up = AudioReceiveCatchUp::new();
        // 遅れ 20 ms の健全な観測で床を決め、床 + 100 ms を超える遅れで追いつきを始める。
        // 追いつきを始める音の長さも任意に選ぶ
        let origin_us = 1_800_000_000_000_000i64;
        catch_up.observe(observation(0, 20, 20_000, origin_us));
        let first_duration_us = sample_duration_us(ctx);
        assert!(
            catch_up
                .observe(observation(200, 200, first_duration_us, origin_us + 20_000))
                .rebuild_decoder,
            "床から 100 ms を超えたら始めること"
        );

        // 追いつきの間の欠落を、観測するたびに足し合わせる
        let mut media_end_us = origin_us + 20_000 + first_duration_us;
        let mut previous_duration_us = first_duration_us;
        let mut expected_skipped_us = 0i64;
        let mut expected_frames = 0u64;
        let frames = noprop::sample_usize_in(ctx, 2..=40);
        for index in 0..frames {
            let duration_us = sample_duration_us(ctx);
            // 欠落の長さ。丸めの許容 (1 ms) の前後と、音の長さより長い欠落を混ぜる
            let gap_us = noprop::sample_with_boundaries(
                ctx,
                &[0, 500, 1_000, 1_001, 2_500],
                noprop::Ratio::one_nth(3),
                |ctx| noprop::sample_usize_in(ctx, 2..=100) as i64 * 1_000,
            );
            let timestamp_us = media_end_us + gap_us;
            // 観測の時刻は床の窓とクールダウンの中に保つ (追いつきを続けたまま測る)
            catch_up.observe(observation(
                201 + index as i64,
                200,
                duration_us,
                timestamp_us,
            ));
            if gap_us > 1_000 {
                expected_skipped_us += gap_us;
                // 欠落が今回の音の長さの何個分かを四捨五入する (0.5 は切り上げる)。
                // 欠落を確認できたときは 1 以上として数える
                let rounded = (gap_us * 2 + duration_us) / (duration_us * 2);
                expected_frames += rounded.max(1) as u64;
                skipped_gap_seen.set(skipped_gap_seen.get() + 1);
            } else {
                small_gap_seen.set(small_gap_seen.get() + 1);
            }
            if duration_us != previous_duration_us {
                length_change_seen.set(length_change_seen.get() + 1);
            }
            let stats = catch_up.snapshot();
            check_skipped(&stats, expected_skipped_us, expected_frames);
            media_end_us = timestamp_us + duration_us;
            previous_duration_us = duration_us;
        }
        Ok(())
    })?;
    assert!(
        small_gap_seen.get() > 0,
        "丸めの許容以下の欠落を一度も検証していない\n{runner}"
    );
    assert!(
        skipped_gap_seen.get() > 0,
        "丸めの許容を超える欠落を一度も検証していない\n{runner}"
    );
    assert!(
        length_change_seen.get() > 0,
        "音の長さが変わる場合を一度も検証していない\n{runner}"
    );
    Ok(())
}

/// 入力の遅れを測れない、遅れ `lag_ms` の観測を作る
fn observation(
    now_ms: i64,
    lag_ms: i64,
    duration_us: i64,
    timestamp_us: i64,
) -> AudioReceiveCatchUpObservation {
    AudioReceiveCatchUpObservation {
        now_us: now_ms * 1_000,
        lag_us: lag_ms * 1_000,
        input_lag_us: None,
        duration_us,
        timestamp_us,
    }
}

/// 音の長さ (マイクロ秒) を選ぶ
///
/// ミリ秒で割り切れない長さ (2.5 ms、AAC の 23.22 ms) と、3〜60 ms の整数ミリ秒を混ぜる。
fn sample_duration_us(ctx: &mut noprop::TestCaseContext) -> i64 {
    noprop::sample_with_boundaries(
        ctx,
        &[2_500, 20_000, 23_220],
        noprop::Ratio::one_nth(3),
        |ctx| noprop::sample_usize_in(ctx, 3..=60) as i64 * 1_000,
    )
}

/// 飛んだ音の統計が、欠落の合計と一致し、追いつきを続けていることを確かめる
fn check_skipped(stats: &AudioReceiveCatchUpStats, expected_skipped_us: i64, expected_frames: u64) {
    assert!(
        stats.catching_up,
        "観測の窓の中で追いつきを続けていること: {stats:?}"
    );
    // 統計のミリ秒は、マイクロ秒の合計を 0.5 を切り上げて丸めた値である (欠落は正)
    assert_eq!(
        stats.skipped_ms,
        (expected_skipped_us + 500) / 1_000,
        "音の長さが変わっても、飛んだ長さが媒体上の欠落の合計と一致すること: {stats:?}"
    );
    assert_eq!(
        stats.skipped_frames, expected_frames,
        "飛んだ音の数が欠落ごとの推定の合計と一致すること: {stats:?}"
    );
    if expected_skipped_us == 0 {
        assert_eq!(
            stats.skipped_frames, 0,
            "欠落が無ければ飛んだ音の数を増やさないこと: {stats:?}"
        );
    }
}
