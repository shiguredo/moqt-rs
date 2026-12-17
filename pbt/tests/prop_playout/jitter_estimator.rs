//! 音声の jitter buffer の予算を決める遅着推定のプロパティテスト
//!
//! 任意の到着列に対して、目標が決まった単位でしか動かず、与えた遅れの幅を超えないこと、
//! 1 回の遅着と戻らない水準の段差では目標を上げないこと、繰り返す遅着はその大きさを覆う
//! ことを検証する。

use pbt::common::test_runner;
use shiguredo_moqt::playout::jitter_estimator::{
    AUDIO_JITTER_PEAK_INTERVAL_US, AUDIO_JITTER_STEP_US, AudioJitterEstimator,
};

/// 音声フレームの間隔 (マイクロ秒)
const FRAME_US: i64 = 20_000;
/// 学習する遅れの上限 (マイクロ秒)。時間軸が渡す値と同じにする
const MAX_JITTER_US: i64 = 500_000;

/// 遅れの幅 `value_us` に対して許す目標の上限
///
/// 刻み 1 つまでは 1 ms 単位、超えたら刻みの倍数へ切り上げる。
fn ceil_to_step(value_us: i64) -> i64 {
    if value_us <= AUDIO_JITTER_STEP_US {
        value_us.saturating_add(999) / 1_000 * 1_000
    } else {
        value_us.saturating_add(AUDIO_JITTER_STEP_US - 1) / AUDIO_JITTER_STEP_US
            * AUDIO_JITTER_STEP_US
    }
}

/// 目標は決まった単位でしか動かず、与えた遅れの幅を超えないこと
#[test]
fn target_stays_on_step_and_never_exceeds_the_observed_spread() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(100, |ctx| {
        let count = noprop::sample_usize_in(ctx, 50..=400);
        let mut estimator = AudioJitterEstimator::new(MAX_JITTER_US);
        let mut at_us = 0i64;
        let mut min_offset_us = i64::MAX;
        let mut max_offset_us = i64::MIN;
        for _ in 0..count {
            let advance_us = noprop::sample_usize_in(ctx, 1..=60) as i64 * 1_000;
            let offset_us = noprop::sample_usize_in(ctx, 0..=400) as i64 * 1_000;
            let regular = noprop::sample_bool(ctx);
            at_us = at_us.saturating_add(advance_us);
            min_offset_us = min_offset_us.min(offset_us);
            max_offset_us = max_offset_us.max(offset_us);
            estimator.observe(at_us, offset_us, regular);
            let Some(target_us) = estimator.target_us() else {
                continue;
            };
            let unit_us = if target_us > AUDIO_JITTER_STEP_US {
                AUDIO_JITTER_STEP_US
            } else {
                1_000
            };
            assert_eq!(
                target_us % unit_us,
                0,
                "刻みを超えたら刻みの倍数、それ以下は 1 ms 単位であること: target_us={target_us}"
            );
            assert!(
                target_us >= 0,
                "目標が負にならないこと: target_us={target_us}"
            );
            assert!(
                target_us <= ceil_to_step(max_offset_us.saturating_sub(min_offset_us)),
                "遅れの幅を超えないこと: target_us={target_us}, max_offset_us={max_offset_us}, min_offset_us={min_offset_us}"
            );
        }
        Ok(())
    })?;
    Ok(())
}

/// 1 回の遅着と戻らない水準の段差では目標を上げないこと
#[test]
fn one_spike_or_a_step_does_not_raise_the_target() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(100, |ctx| {
        let step = noprop::sample_bool(ctx);
        let size_us = noprop::sample_usize_in(ctx, 20..=450) as i64 * 1_000;
        let event_at_ms = noprop::sample_usize_in(ctx, 0..=20_000) as i64;
        let noise_ms = noprop::sample_usize_in(ctx, 0..=5) as i64;
        let event_index = event_at_ms / 20;
        let mut estimator = AudioJitterEstimator::new(MAX_JITTER_US);
        for index in 0..1_500 {
            // 通常の揺らぎは noise_ms 以下の決まった並びにする (乱数を使わず再現できるようにする)
            let noise_ms_at = if noise_ms == 0 {
                0
            } else {
                (index * 7) % (noise_ms + 1)
            };
            let shifted = if step {
                index >= event_index
            } else {
                index == event_index
            };
            let offset_us = (40 + noise_ms_at + if shifted { size_us / 1_000 } else { 0 }) * 1_000;
            estimator.observe(index * FRAME_US + offset_us, offset_us, true);
            let target_us = estimator.target_us().unwrap_or(0);
            assert!(
                target_us <= noise_ms * 1_000,
                "通常の揺らぎの幅を超えないこと: target_us={target_us}, noise_ms={noise_ms}"
            );
        }
        Ok(())
    })?;
    Ok(())
}

/// 繰り返す遅着は、その大きさを覆う目標になること
#[test]
fn repeated_lateness_is_covered_by_the_target() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(60, |ctx| {
        let every_intervals = noprop::sample_usize_in(ctx, 1..=10) as i64;
        let size_us = noprop::sample_usize_in(ctx, 20..=300) as i64 * 1_000;
        let phase = noprop::sample_usize_in(ctx, 0..=24) as i64;
        let mut estimator = AudioJitterEstimator::new(MAX_JITTER_US);
        let frames_per_event = every_intervals * AUDIO_JITTER_PEAK_INTERVAL_US / FRAME_US;
        let mut previous_at_us: Option<i64> = None;
        for index in 0..3_000 {
            let late = index % frames_per_event == phase;
            let scheduled_us = index * FRAME_US + 40_000 + if late { size_us } else { 0 };
            // 遅れた音より後の音は、遅れた音の直後にまとめて届く
            let at_us = scheduled_us
                .max(previous_at_us.map_or(scheduled_us, |previous| previous.saturating_add(100)));
            let bunched = at_us > scheduled_us;
            previous_at_us = Some(at_us);
            estimator.observe(at_us, at_us - index * FRAME_US, !bunched);
        }
        let target_us = estimator
            .target_us()
            .expect("遅着を観測したあとの目標が読めること");
        assert!(
            target_us >= size_us,
            "遅着の大きさを覆うこと: target_us={target_us}, size_us={size_us}"
        );
        assert!(
            target_us <= ceil_to_step(size_us),
            "刻みへの切り上げより増やさないこと: target_us={target_us}, size_us={size_us}"
        );
        Ok(())
    })?;
    Ok(())
}
