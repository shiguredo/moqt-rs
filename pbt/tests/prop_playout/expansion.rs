//! 未着時に出力する続き音と、その数値カーネルのプロパティテスト
//!
//! 任意の有限 PCM (履歴の有無を含む) に対して、続き音の長さ・有限性・振幅の契約が保たれ、
//! 入力が変更されないことを検証する。続き音は今回の実音のピークを超えない (過去の大きな
//! 発声を補間で持ち上げない)。末尾 5 ms が完全な無音のチャンネルは無音の続き音になり、
//! 非周期の続き音は末尾 5 ms のピークから 6.25 ms で 0.9 倍の速さ以上で減衰する。数値
//! カーネルは出力の上限を守り、容量を超える要求を拒否する。

use pbt::common::test_runner;
use shiguredo_moqt::playout::expansion::{AUDIO_EXPANSION_SECONDS, expand_audio};
use shiguredo_moqt::playout::predictor::{
    AUDIO_PREDICTOR_HISTORY_SIZE, AUDIO_PREDICTOR_MAX_FRAMES, AUDIO_PREDICTOR_ORDER,
    generate_unvoiced,
};
use shiguredo_moqt::playout::stretch::conceal;

/// 補間に対応するサンプルレートと、10 ms 以上の今回の音の長さを選ぶ
///
/// 96 kHz は周期補間に対応しないため、続き音は常に線形予測で作る (生成数はカーネルの上限
/// 9,600 サンプルちょうどになる)。
fn sample_rate_and_length(ctx: &mut noprop::TestCaseContext) -> (u32, usize) {
    match noprop::sample_usize_in(ctx, 0..6) {
        0 => (8_000, noprop::sample_usize_in(ctx, 80..=960)),
        1 => (16_000, noprop::sample_usize_in(ctx, 160..=960)),
        2 => (32_000, noprop::sample_usize_in(ctx, 320..=960)),
        3 => (44_100, noprop::sample_usize_in(ctx, 441..=1_323)),
        4 => (48_000, noprop::sample_usize_in(ctx, 480..=960)),
        _ => (96_000, noprop::sample_usize_in(ctx, 960..=1_920)),
    }
}

/// 任意の有限 PCM を作る (-1.0 以上 1.0 以下)
fn sample_channels(
    ctx: &mut noprop::TestCaseContext,
    length: usize,
    channel_count: usize,
) -> Vec<Vec<f32>> {
    (0..channel_count)
        .map(|_| {
            (0..length)
                .map(|_| noprop::sample_f32_in(ctx, -1.0, 1.0))
                .collect()
        })
        .collect()
}

/// 周期の確かな PCM (チャンネルごとに振幅の違う矩形波) を作る
///
/// 一様乱数だけでは周期補間の経路をほとんど通らないため、周期補間で続き音を作る入力を
/// 混ぜる。周期は 2.5〜20 ms の範囲から選ぶ。
fn sample_periodic_channels(
    ctx: &mut noprop::TestCaseContext,
    length: usize,
    channel_count: usize,
    sample_rate: u32,
) -> Vec<Vec<f32>> {
    let period = noprop::sample_usize_in(
        ctx,
        (sample_rate / 400) as usize..=(sample_rate / 50) as usize,
    );
    (0..channel_count)
        .map(|_| {
            let amplitude = noprop::sample_f32_in(ctx, 0.01, 1.0);
            (0..length)
                .map(|index| {
                    if index % period < period / 2 {
                        amplitude
                    } else {
                        -amplitude
                    }
                })
                .collect()
        })
        .collect()
}

/// ピークを求める
fn peak(samples: &[f32]) -> f64 {
    samples.iter().fold(0.0f64, |maximum, sample| {
        maximum.max(f64::from(sample.abs()))
    })
}

/// 周期補間できるか (続き音が周期補間の経路を通るか)
fn conceals(channels: &[&[f32]], sample_rate: u32) -> bool {
    let target = (f64::from(sample_rate) * AUDIO_EXPANSION_SECONDS).round() as usize;
    let mut output = vec![vec![0.0f32; target]; channels.len()];
    let mut outputs: Vec<&mut [f32]> = output
        .iter_mut()
        .map(|channel| channel.as_mut_slice())
        .collect();
    conceal(channels, &mut outputs, sample_rate, 100_000) > 0
}

/// 続き音は 0 または 100 ms ちょうどの長さで、有限で、今回の実音のピークを超えず、入力を
/// 変更しない。末尾 5 ms が無音のチャンネルは無音になり、非周期の続き音は減衰する
#[test]
fn expand_is_finite_and_bounded_by_the_current_level() -> noprop::TestResult {
    // 周期補間の経路と非周期の経路の両方を通ったことを数える
    let periodic_seen = std::cell::Cell::new(0usize);
    let unvoiced_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let (sample_rate, length) = sample_rate_and_length(ctx);
        let channel_count = noprop::sample_usize_in(ctx, 1..=2);
        // 履歴は今回の音の前に最大 10 ms を足したもの (今回の音は履歴の末尾である)
        let earlier = noprop::sample_usize_in(ctx, 0..=(sample_rate / 100) as usize);
        let mut history = if noprop::sample_ratio(ctx, noprop::Ratio::one_nth(3)) {
            sample_periodic_channels(ctx, earlier + length, channel_count, sample_rate)
        } else {
            sample_channels(ctx, earlier + length, channel_count)
        };
        // 末尾 5 ms を完全な無音にしたチャンネルを混ぜる (無音へ戻った直後の欠落)
        let recent_frames = (f64::from(sample_rate) * 0.005).round() as usize;
        for channel in &mut history {
            if noprop::sample_ratio(ctx, noprop::Ratio::one_nth(3)) {
                let total = channel.len();
                channel[total - recent_frames..].fill(0.0);
            }
        }
        let saved = history.clone();
        let channels: Vec<&[f32]> = history.iter().map(|channel| &channel[earlier..]).collect();
        let history_slices: Vec<&[f32]> = history.iter().map(Vec::as_slice).collect();
        let use_history = noprop::sample_bool(ctx);
        let expansion = expand_audio(
            &channels,
            sample_rate,
            use_history.then_some(history_slices.as_slice()),
        )
        .expect("有限の音声は受け付ける");
        let expected = (f64::from(sample_rate) * AUDIO_EXPANSION_SECONDS).round() as usize;
        assert_eq!(
            expansion.len(),
            channel_count,
            "対応するレートと長さでは続き音を作ること: sample_rate={sample_rate}"
        );
        // 非周期の経路か (今回の音でも、今回の音より長い履歴でも周期補間できない)
        let periodic = conceals(&channels, sample_rate)
            || (use_history && earlier > 0 && conceals(&history_slices, sample_rate));
        let unvoiced = !periodic;
        if unvoiced {
            unvoiced_seen.set(unvoiced_seen.get() + 1);
        } else {
            periodic_seen.set(periodic_seen.get() + 1);
        }
        // 6.25 ms で 0.9 倍になる既定の減衰 (1 サンプルあたり)
        let default_decay = 0.9f64.powf(1.0 / (f64::from(sample_rate) * 0.006_25));
        for (index, channel) in expansion.iter().enumerate() {
            assert_eq!(
                channel.len(),
                expected,
                "100 ms ちょうどの長さを生成すること: sample_rate={sample_rate}"
            );
            assert!(
                channel.iter().all(|sample| sample.is_finite()),
                "生成した音が有限であること"
            );
            assert!(
                peak(channel) <= peak(channels[index]) + 1e-6,
                "今回の実音のピークを超えないこと: index={index}"
            );
            let recent = &channels[index][channels[index].len() - recent_frames..];
            if peak(recent) == 0.0 {
                assert!(
                    channel.iter().all(|sample| *sample == 0.0),
                    "末尾 5 ms が無音なら無音の続き音にすること: index={index} sample_rate={sample_rate}"
                );
            }
            if unvoiced {
                // 末尾 5 ms のピークを上限に、サンプルごとに既定の減衰以上で下がる
                let mut bound = peak(recent);
                for (position, sample) in channel.iter().enumerate() {
                    assert!(
                        f64::from(sample.abs()) <= bound * (1.0 + 1e-6) + 1e-12,
                        "非周期の続き音が減衰すること: index={index} position={position} sample={sample} bound={bound} sample_rate={sample_rate}"
                    );
                    bound *= default_decay;
                }
            }
        }
        assert_eq!(history, saved, "入力を変更しないこと");
        Ok(())
    })?;
    assert!(
        periodic_seen.get() > 0,
        "周期補間の経路を通っていない\n{runner}"
    );
    assert!(
        unvoiced_seen.get() > 0,
        "非周期の経路を通っていない\n{runner}"
    );
    Ok(())
}

/// 同じ入力からは同じ続き音ができる (励振の種は入力から決まる)
#[test]
fn expand_is_deterministic() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(64, |ctx| {
        let length = noprop::sample_usize_in(ctx, 480..=1_440);
        let channels = sample_channels(ctx, length, 1);
        let references: Vec<&[f32]> = channels.iter().map(|channel| channel.as_slice()).collect();
        let first = expand_audio(&references, 48_000, None).expect("有限の音声は受け付ける");
        let second = expand_audio(&references, 48_000, None).expect("有限の音声は受け付ける");
        assert_eq!(first, second, "同じ入力なら同じ続き音になること");
        Ok(())
    })?;
    Ok(())
}

/// 数値カーネルは出力の上限を守り、容量を超える要求と不正な入力長を拒否する
#[test]
fn generate_unvoiced_respects_the_limit() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let coefficients: [f64; AUDIO_PREDICTOR_ORDER] =
            core::array::from_fn(|_| noprop::sample_f64_in(ctx, -0.99, 0.99));
        let history: [f64; AUDIO_PREDICTOR_HISTORY_SIZE] =
            core::array::from_fn(|_| noprop::sample_f64_in(ctx, -1.0, 1.0));
        let frames = match noprop::sample_usize_in(ctx, 0..4) {
            0 => 0,
            1 => 1,
            2 => AUDIO_PREDICTOR_MAX_FRAMES,
            _ => noprop::sample_usize_in(ctx, 0..=AUDIO_PREDICTOR_MAX_FRAMES),
        };
        let innovation = noprop::sample_f64_in(ctx, 0.0, 1.0);
        let limit = noprop::sample_f64_in(ctx, 0.0, 2.0);
        let output =
            generate_unvoiced(&coefficients, &history, frames, 731, innovation, limit, 1.0)
                .expect("容量内の要求は成功する");
        assert_eq!(output.len(), frames);
        for sample in &output {
            assert!(sample.is_finite(), "出力が有限であること");
            assert!(
                f64::from(sample.abs()) <= limit + 1e-6,
                "出力が上限を超えないこと: sample={sample} limit={limit}"
            );
        }
        // 容量を超える要求は拒否する
        assert!(
            generate_unvoiced(
                &coefficients,
                &history,
                AUDIO_PREDICTOR_MAX_FRAMES + 1,
                731,
                innovation,
                limit,
                1.0,
            )
            .is_none(),
            "固定領域を超える要求を拒否すること"
        );
        Ok(())
    })?;
    Ok(())
}
