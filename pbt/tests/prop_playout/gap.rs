//! 再生の隙間の材料化のプロパティテスト
//!
//! 任意の隙間の長さ・補間の要求・直前の音の形式と中身・今回の音に対して、次を検証する。
//!
//! - 隙間が今回の音と同じ本数で、要求したサンプル数ちょうどで作られること
//! - 補間した長さが要求と隙間の長さの中に収まり、予測したサンプル数と対応すること
//! - 隙間の中身が、moqt-js の出力側補間と同じ予測 (直前の音の末尾 30 ms / 20 ms から作る
//!   続き音、作れないときは最終サンプルの 2 ms、先頭の接続、末尾 2 ms の減衰) を先頭に
//!   写したものであり、残りが無音であること
//! - 隙間の長さを変えても予測は変わらず、今回の音の先頭は欠落が続いた場合に鳴る値から
//!   始まり、2 ms のクロスフェードの外は書き換えないこと (欠落と復帰で同じ波形を読む)
//!
//! 予測した場合、予測できず最終サンプルで代えた場合、直前の音が使えない場合のすべてに
//! 到達したことも確かめる。

use pbt::common::test_runner;
use shiguredo_moqt::playout::expansion::expand_audio;
use shiguredo_moqt::playout::gap::{AUDIO_GAP_FADE_US, materialize};
use shiguredo_moqt::playout::splice_fade::smooth_splice_head;

/// マイクロ秒をサンプル数へ、実装と同じ四捨五入で直す
fn rounded_samples(us: i64, sample_rate: u32) -> usize {
    usize::try_from((us * i64::from(sample_rate) + 500_000) / 1_000_000)
        .expect("サンプル数に収まる")
}

/// 直前の音の 1 チャンネルを作る
///
/// 周期が確かな矩形波 (周期補間の経路)、一様乱数 (線形予測の経路)、末尾 5 ms を完全な
/// 無音にした一様乱数 (無音の続き)、一定値 (予測できないときの減衰の確認) から選ぶ。
fn sample_previous_channel(
    ctx: &mut noprop::TestCaseContext,
    kind: usize,
    frames: usize,
    sample_rate: u32,
) -> Vec<f32> {
    match kind {
        0 => (0..frames)
            .map(|index| if index % 120 < 60 { 0.5 } else { -0.5 })
            .collect(),
        1 | 2 => {
            let mut samples: Vec<f32> = (0..frames)
                .map(|_| noprop::sample_f32_in(ctx, -1.0, 1.0))
                .collect();
            if kind == 2 {
                let silent = rounded_samples(5_000, sample_rate).min(frames);
                samples[frames - silent..].fill(0.0);
            }
            samples
        }
        _ => vec![noprop::sample_f32_in(ctx, -1.0, 1.0); frames],
    }
}

/// 隙間は要求した長さで作られ、予測・減衰・復帰の契約を満たす
#[test]
fn materialized_gaps_follow_the_contract() -> noprop::TestResult {
    // 予測した場合、最終サンプルで代えた場合、直前の音が使えない場合を通ったことを数える
    let predicted_seen = std::cell::Cell::new(0usize);
    let fallback_seen = std::cell::Cell::new(0usize);
    let unusable_seen = std::cell::Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let sample_rate = [8_000u32, 16_000, 32_000, 44_100, 48_000]
            [noprop::sample_usize_in(ctx, 0..5)];
        let gap_us = noprop::sample_with_boundaries(
            ctx,
            &[0, 1, 4_999, 5_000, 5_001, 99_750, 100_000, 100_001],
            noprop::Ratio::one_nth(3),
            |ctx| noprop::sample_usize_in(ctx, 0..=200_000) as i64,
        );
        let conceal_us = noprop::sample_with_boundaries(
            ctx,
            &[-1, 0, 1, 5_000, 100_000, 100_001],
            noprop::Ratio::one_nth(3),
            |ctx| noprop::sample_usize_in(ctx, 0..=200_000) as i64,
        );
        let channels = noprop::sample_usize_in(ctx, 1..=2);
        // 今回の音のチャンネルは長さを変える (クロスフェードはチャンネルごとの長さで切る)
        let original: Vec<Vec<f32>> = (0..channels)
            .map(|_| {
                let length = noprop::sample_usize_in(ctx, 0..=2_000);
                (0..length)
                    .map(|_| noprop::sample_f32_in(ctx, -1.0, 1.0))
                    .collect()
            })
            .collect();
        // 直前の音は、ある / ない、形式が合う / 合わない (チャンネル数・長さ) を混ぜる
        let previous = if noprop::sample_bool(ctx) {
            let previous_channels = if noprop::sample_ratio(ctx, noprop::Ratio::one_nth(4)) {
                channels + 1
            } else {
                channels
            };
            let frames = noprop::sample_with_boundaries(
                ctx,
                &[0, 1, 119, 120, 479, 480, 1_440, 4_800],
                noprop::Ratio::one_nth(3),
                |ctx| noprop::sample_usize_in(ctx, 0..=4_800),
            );
            let uniform = !noprop::sample_ratio(ctx, noprop::Ratio::one_nth(4));
            let kind = noprop::sample_usize_in(ctx, 0..4);
            Some(
                (0..previous_channels)
                    .map(|channel| {
                        let frames = if uniform { frames } else { frames + channel };
                        sample_previous_channel(ctx, kind, frames, sample_rate)
                    })
                    .collect::<Vec<Vec<f32>>>(),
            )
        } else {
            None
        };

        let materialize_with = |gap_us: i64| {
            let mut current = original.clone();
            let mut channel_slices: Vec<&mut [f32]> = current
                .iter_mut()
                .map(|channel| channel.as_mut_slice())
                .collect();
            let gap = materialize(
                previous.as_deref(),
                &mut channel_slices,
                sample_rate,
                gap_us,
                conceal_us,
            );
            (gap, current)
        };
        let (gap, current) = materialize_with(gap_us);

        // 作れない入力では空を返し、今回の音を書き換えない
        if gap_us <= 0 {
            assert!(
                gap.channels.is_empty(),
                "隙間の長さが 0 以下なら空を返すこと: gap_us={gap_us}"
            );
            assert_eq!(gap.concealed_us, 0);
            assert_eq!(gap.predicted_samples, 0);
            assert_eq!(gap.merged_head_samples, 0);
            assert_eq!(current, original, "空を返すときは今回の音を書き換えないこと");
            return Ok(());
        }
        // 今回の音と同じ本数・要求した長さの隙間になる
        let length = rounded_samples(gap_us, sample_rate).max(1);
        assert_eq!(
            gap.channels.len(),
            channels,
            "チャンネル数が今回の音と違う: gap_us={gap_us} sample_rate={sample_rate}"
        );
        for channel in &gap.channels {
            assert_eq!(
                channel.len(),
                length,
                "隙間の長さが要求と違う: gap_us={gap_us} sample_rate={sample_rate}"
            );
            assert!(
                channel.iter().all(|sample| sample.is_finite()),
                "隙間の音が有限でない: gap_us={gap_us}"
            );
        }
        // 補間した長さは要求と隙間の長さの中に収まり、予測したときだけ正になる
        assert!(
            gap.concealed_us >= 0 && gap.concealed_us <= conceal_us.min(gap_us).max(0),
            "補間した長さが要求の外: concealed_us={} conceal_us={conceal_us} gap_us={gap_us}",
            gap.concealed_us
        );
        assert_eq!(
            gap.concealed_us > 0,
            gap.predicted_samples > 0,
            "補間した長さと予測したサンプル数が対応すること: gap_us={gap_us} conceal_us={conceal_us}"
        );
        assert!(gap.predicted_samples <= length);

        // 期待する予測を、公開 API (expand_audio / smooth_splice_head) から組み立てる。
        // gap::materialize は直前の音の末尾 30 ms を履歴、その末尾 20 ms を解析の対象にする
        let fade = rounded_samples(AUDIO_GAP_FADE_US, sample_rate).max(1);
        let usable = previous.as_deref().filter(|previous| {
            previous.len() == channels
                && !previous[0].is_empty()
                && previous
                    .iter()
                    .all(|channel| channel.len() == previous[0].len())
        });
        let expected: Option<(Vec<Vec<f32>>, bool)> = usable.map(|previous| {
            let history_length =
                rounded_samples(30_000, sample_rate).min(previous[0].len());
            let current_length = rounded_samples(20_000, sample_rate).min(history_length);
            let history: Vec<&[f32]> = previous
                .iter()
                .map(|channel| &channel[channel.len() - history_length..])
                .collect();
            let window: Vec<&[f32]> = history
                .iter()
                .map(|channel| &channel[channel.len() - current_length..])
                .collect();
            let mut raw = if conceal_us.min(gap_us) > 0 {
                expand_audio(&window, sample_rate, Some(&history))
                    .expect("有限の音声は受け付ける")
            } else {
                Vec::new()
            };
            let has_prediction = !raw.is_empty();
            if !has_prediction {
                raw = history
                    .iter()
                    .map(|channel| vec![channel[channel.len() - 1]; fade])
                    .collect();
            }
            let raw_slices: Vec<&[f32]> = raw.iter().map(Vec::as_slice).collect();
            let mut prediction = smooth_splice_head(&history, &raw_slices, sample_rate);
            // 末尾から remaining 番目に remaining / fade を掛ける
            for samples in &mut prediction {
                let total = samples.len();
                for remaining in 1..=fade.min(total) {
                    let index = total - remaining;
                    samples[index] =
                        (f64::from(samples[index]) * (remaining as f64 / fade as f64)) as f32;
                }
            }
            (prediction, has_prediction)
        });
        match &expected {
            Some((_, true)) => predicted_seen.set(predicted_seen.get() + 1),
            Some((_, false)) => fallback_seen.set(fallback_seen.get() + 1),
            None => unusable_seen.set(unusable_seen.get() + 1),
        }

        // 予測より長い隙間で、予測の全体と、その後ろの無音を確かめる
        let (long, _) = materialize_with(gap_us + 200_000);
        let long_length = long.channels[0].len();
        for (channel_index, channel) in long.channels.iter().enumerate() {
            let prediction = expected
                .as_ref()
                .map_or(&[][..], |(prediction, _)| prediction[channel_index].as_slice());
            assert!(prediction.len() < long_length);
            assert_eq!(
                &channel[..prediction.len()],
                prediction,
                "隙間の先頭が予測であること: channel={channel_index} gap_us={gap_us} conceal_us={conceal_us} sample_rate={sample_rate}"
            );
            assert!(
                channel[prediction.len()..].iter().all(|sample| *sample == 0.0),
                "予測の後ろは無音であること: channel={channel_index} gap_us={gap_us}"
            );
        }
        let expected_predicted = match &expected {
            Some((prediction, true)) => prediction[0].len().min(length),
            _ => 0,
        };
        assert_eq!(
            gap.predicted_samples, expected_predicted,
            "予測したサンプル数は予測の波形を写した長さであること: gap_us={gap_us} conceal_us={conceal_us}"
        );

        // 隙間の長さを変えても予測は変わらない (短い隙間は長い隙間の先頭と同じ)
        for (short, long) in gap.channels.iter().zip(&long.channels) {
            assert_eq!(
                short[..],
                long[..length],
                "隙間の長さで予測が変わらないこと: gap_us={gap_us}"
            );
        }
        // 今回の音の先頭は、欠落が続いた場合に鳴る値から 2 ms で今回の音へ移る
        let mut merged_head_samples = 0;
        for (channel_index, (merged, original)) in current.iter().zip(&original).enumerate() {
            let merge = fade.min(original.len());
            merged_head_samples = merged_head_samples.max(merge);
            if merge > 0 {
                assert_eq!(
                    merged[0], long.channels[channel_index][length],
                    "今回の音の先頭が、欠落が続いた場合の値であること: channel={channel_index} gap_us={gap_us}"
                );
            }
            for offset in 0..merge {
                let continued = long.channels[channel_index][length + offset];
                let lower = continued.min(original[offset]);
                let upper = continued.max(original[offset]);
                assert!(
                    lower <= merged[offset] && merged[offset] <= upper,
                    "クロスフェードは予測と今回の音の間にあること: channel={channel_index} offset={offset} merged={} continued={continued} original={}",
                    merged[offset],
                    original[offset]
                );
            }
            assert_eq!(
                merged[merge..],
                original[merge..],
                "クロスフェードの外は今回の音のままであること: channel={channel_index}"
            );
        }
        assert_eq!(
            gap.merged_head_samples, merged_head_samples,
            "今回の音の先頭で書き換えたサンプル数を返すこと"
        );
        Ok(())
    })?;
    assert!(
        predicted_seen.get() > 0,
        "予測した場合を通っていない\n{runner}"
    );
    assert!(
        fallback_seen.get() > 0,
        "予測できず最終サンプルで代えた場合を通っていない\n{runner}"
    );
    assert!(
        unusable_seen.get() > 0,
        "直前の音が使えない場合を通っていない\n{runner}"
    );
    Ok(())
}
