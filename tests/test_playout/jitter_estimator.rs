//! 音声の jitter buffer の予算を決める遅着推定のテスト

use shiguredo_moqt::playout::jitter_estimator::{
    AUDIO_JITTER_PEAK_INTERVAL_US, AudioJitterEstimator,
};

/// 音声フレームの間隔 (マイクロ秒)
const FRAME_US: i64 = 20_000;
/// 遅着が無いときの「復号の出力の時刻 - TIMESTAMP」(マイクロ秒)
const LEVEL_US: i64 = 40_000;

/// 区間ごとに 1 フレームだけ `late_us` 遅れる到着を `frames` フレーム分与える
///
/// 区間の中ほど (`AUDIO_JITTER_PEAK_INTERVAL_US / FRAME_US / 2`) の 1 フレームだけを
/// 遅らせる。区間の境界に掛からないようにするためである。
///
/// # Returns
/// 次に与えるフレームの番号
fn feed(estimator: &mut AudioJitterEstimator, from_index: i64, frames: i64, late_us: i64) -> i64 {
    let frames_per_interval = AUDIO_JITTER_PEAK_INTERVAL_US / FRAME_US;
    for index in from_index..from_index + frames {
        let offset_us = LEVEL_US
            + if index % frames_per_interval == 10 {
                late_us
            } else {
                0
            };
        estimator.observe(index * FRAME_US + offset_us, offset_us, true);
    }
    from_index + frames
}

/// 遅着が止まっても約 30 秒は覚えており、十分に経てば忘れること
#[test]
fn target_remembers_repeated_lateness_for_about_thirty_seconds() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    let mut index = feed(&mut estimator, 0, 3_000, 60_000);
    assert_eq!(
        estimator.target_us(),
        Some(60_000),
        "繰り返す 60 ms の遅着を覆うこと"
    );

    // 遅着が止まった直後に下げると、次の遅着で再び補間が入る。重みは 30 秒で約 1/e になる
    index = feed(&mut estimator, index, 1_500, 0);
    assert_eq!(
        estimator.target_us(),
        Some(60_000),
        "30 秒後もまだ覚えていること"
    );

    // すべての区間が遅れていた場合、減衰だけでは約 90 秒かかる。通常の到着が
    // 約 30 秒続いた後は、古い経路の遅着が再生位置を押し続けないようにする。
    index = feed(&mut estimator, index, 150, 0);
    assert_eq!(
        estimator.target_us(),
        Some(0),
        "通常の到着だけが続いたら待ちを戻すこと"
    );
    feed(&mut estimator, index, 25, 60_000);
    assert_eq!(
        estimator.target_us(),
        Some(0),
        "単発の遅着で以前の経路の分布を復活させないこと"
    );
}

/// 通常の周期でない出力だけでは、経路の改善に数えないこと
#[test]
fn irregular_outputs_do_not_count_as_recovery() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    let index = feed(&mut estimator, 0, 3_000, 120_000);
    for offset_us in (0..100_000_000).step_by(FRAME_US as usize) {
        estimator.observe(index * FRAME_US + offset_us + LEVEL_US, LEVEL_US, false);
    }
    assert_eq!(
        estimator.target_us(),
        Some(120_000),
        "通常の出力が無い区間は経路の改善に数えないこと"
    );
}

/// 10 秒ごとに続く遅着を、直近 2 秒の窓ではなく長い分布で覚えていること
#[test]
fn target_remembers_lateness_that_repeats_every_ten_seconds() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    let mut index = 0;
    for _ in 0..18 {
        index = feed(&mut estimator, index, 25, 60_000);
        index = feed(&mut estimator, index, 475, 0);
    }
    index = feed(&mut estimator, index, 25, 60_000);
    assert_eq!(
        estimator.target_us(),
        Some(60_000),
        "10 秒ごとの遅着を長い分布で覚えていること"
    );
    feed(&mut estimator, index, 150, 0);
    assert_eq!(
        estimator.target_us(),
        Some(60_000),
        "遅着が止まった直後の 3 秒では忘れないこと"
    );
}

/// 短時間に繰り返す遅着は 3 回目の予約から覆うこと
#[test]
fn target_covers_lateness_that_repeats_three_times() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    let mut index = feed(&mut estimator, 0, 500, 0);
    for count in 1..=3 {
        index = feed(&mut estimator, index, 25, 120_000);
        let expected = if count < 3 { 0 } else { 120_000 };
        assert_eq!(
            estimator.target_us(),
            Some(expected),
            "繰り返す遅着は 3 回目から覆うこと: count={count}"
        );
        index = feed(&mut estimator, index, 50, 0);
    }
}

/// 下げるときは、分位が刻みの半分を下回るまで 1 つ上の刻みに留まること
#[test]
fn target_steps_down_only_after_the_quantile_leaves_the_upper_half() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    let mut index = feed(&mut estimator, 0, 3_000, 28_000);
    assert_eq!(estimator.target_us(), Some(30_000));

    // 分位が 28 ms から 19 ms へ下がる。切り上げた値は 20 ms だが、刻みの上半分 (15 ms 超) に
    // いる間は 30 ms に留まる。境界のすぐ下の値で目標と再生位置を往復させないためである
    index = feed(&mut estimator, index, 9_000, 19_000);
    assert_eq!(
        estimator.target_us(),
        Some(30_000),
        "刻みの上半分では下げないこと"
    );

    // 14 ms まで下がれば刻みの下半分に入るため、20 ms へ下げる
    feed(&mut estimator, index, 9_000, 14_000);
    assert_eq!(
        estimator.target_us(),
        Some(20_000),
        "刻みの下半分へ入ったら下げること"
    );
}

/// 追いつき中の古い出力は遅着として学習せず、水準の判定にだけ使うこと
#[test]
fn catching_up_outputs_are_not_learned_as_lateness() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    let mut index = 0;
    while index * FRAME_US < 60_000_000 {
        // 4 フレームに 1 つ、通常の周期でない出力 (追いつき中の古い音) が 300 ms 遅れて出る
        let catching_up = index % 4 == 3;
        let offset_us = LEVEL_US + if catching_up { 300_000 } else { 0 };
        estimator.observe(index * FRAME_US + offset_us, offset_us, !catching_up);
        index += 1;
    }
    assert_eq!(
        estimator.target_us(),
        Some(0),
        "通常の周期の出力に遅れが無ければ待ちを足さないこと"
    );
}

/// 1 ms 以下の揺らぎは 1 ms 単位に切り上げ、10 ms を超えたら 10 ms 刻みにすること
#[test]
fn target_uses_millisecond_and_step_rounding() {
    let mut estimator = AudioJitterEstimator::new(500_000);
    feed(&mut estimator, 0, 500, 500);
    assert_eq!(
        estimator.target_us(),
        Some(1_000),
        "10 ms 以下は 1 ms 単位で切り上げること"
    );

    let mut estimator = AudioJitterEstimator::new(500_000);
    feed(&mut estimator, 0, 3_000, 11_000);
    assert_eq!(
        estimator.target_us(),
        Some(20_000),
        "10 ms を超えたら 10 ms 刻みへ切り上げること"
    );
}
