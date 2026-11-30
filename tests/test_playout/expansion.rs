//! 出力側で生成する続き音 (expandAudio) と、その数値カーネルのテスト
//!
//! moqt-js の `audioExpansion.test.ts` と `audioPredictorKernel.test.ts` が固定する規則を
//! 移植する。周期が確かな音では周期補間を使い、周期全体を含む今回の実音の音量で制限する。
//! それ以外は線形予測フィルターへ非周期の励振を入れて合成し、末尾 5 ms の音量と励振を使って
//! 欠落が長引くほど減衰させる。
//! カーネルは固定 12 次の積和を JavaScript と同じ計算順序で行い、Float32 へ丸める。

use shiguredo_moqt::playout::expansion::{ExpandAudioError, expand_audio};
use shiguredo_moqt::playout::predictor::{
    AUDIO_PREDICTOR_HISTORY_SIZE, AUDIO_PREDICTOR_MAX_FRAMES, AUDIO_PREDICTOR_ORDER,
    generate_unvoiced,
};
use shiguredo_moqt::playout::stretch::conceal;

/// 1 極フィルタ (係数 0.6) を通した有色雑音を作る (moqt-js の `noise` と同じ合同式)
fn noise(length: usize) -> Vec<f32> {
    let mut state = 731u32;
    let mut previous = 0.0f64;
    (0..length)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            previous = previous * 0.6 + (f64::from(state) / 4_294_967_295.0 - 0.5) * 0.1;
            previous as f32
        })
        .collect()
}

/// RMS を求める
fn rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples
        .iter()
        .map(|sample| f64::from(*sample) * f64::from(*sample))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}

/// ピークを求める
fn peak(samples: &[f32]) -> f64 {
    samples.iter().fold(0.0f64, |maximum, sample| {
        maximum.max(f64::from(sample.abs()))
    })
}

/// 補間できるか (moqt-js の `concealSamples(...).generatedSamples` に当たる)
fn conceal_generated(channels: &[&[f32]], sample_rate: u32, conceal_us: i64) -> isize {
    let target = ((conceal_us * i64::from(sample_rate) + 500_000) / 1_000_000).max(0) as usize;
    let mut output = vec![vec![0.0f32; target]; channels.len()];
    let mut outputs: Vec<&mut [f32]> = output
        .iter_mut()
        .map(|channel| channel.as_mut_slice())
        .collect();
    conceal(channels, &mut outputs, sample_rate, conceal_us)
}

/// 低い有声音の静かな位相を発声の終わりとみなさず、周期音の振幅を保つこと
///
/// 68 Hz の周期 (約 15 ms) に対して、末尾 5 ms は周期の一部にすぎない。倍音の山を含まない
/// 位相の音量で周期補間を制限すると、波形の一部だけで補間全体が弱くなる。周期音の音量は
/// 周期全体を含む今回の実音から求めるため、欠落の中央で真の続きと比べた誤差電力比が
/// -15 dB を下回る (moqt-js の実測は 44.1 / 48 kHz とも約 -24.9 dB)。
#[test]
fn expand_audio_keeps_the_level_of_a_low_voice() {
    let frequency_hz = 68.0;
    for sample_rate in [44_100u32, 48_000] {
        let rate = f64::from(sample_rate);
        let available_frames = (rate * 0.04).round() as usize;
        let history_frames = (rate * 0.03).round() as usize;
        let current_frames = (rate * 0.02).round() as usize;
        // 基本波に第 2 / 第 3 倍音を足した有声音の `frame` 番目のサンプル
        let sample_at = |frame: usize| -> f64 {
            let phase = 2.0 * std::f64::consts::PI * frequency_hz * frame as f64 / rate;
            0.2 * phase.sin() + 0.06 * (2.0 * phase).sin() + 0.03 * (3.0 * phase).sin()
        };
        // 40 ms 鳴った音の末尾 30 ms を履歴、その末尾 20 ms を今回の音にする
        let history: Vec<f32> = (0..history_frames)
            .map(|index| sample_at(available_frames - history_frames + index) as f32)
            .collect();
        let current = &history[history_frames - current_frames..];
        let result = expand_audio(&[current], sample_rate, Some(&[history.as_slice()]))
            .expect("有限の音声は受け付ける");
        let predicted = &result[0];
        assert_eq!(
            predicted.len(),
            (rate * 0.1).round() as usize,
            "100 ms ぶんの続き音を生成すること: sample_rate={sample_rate}"
        );
        let last = history[history_frames - 1];
        assert!(
            (f64::from(predicted[0]) - f64::from(last)).abs() < 0.01,
            "補間の先頭が急に跳ばないこと: sample_rate={sample_rate} first={} last={last}",
            predicted[0]
        );
        // 欠落の 2〜18 ms で、欠落が無かった場合の続きと比べる
        let mut reference_energy = 0.0f64;
        let mut error_energy = 0.0f64;
        let start = (rate * 0.002).round() as usize;
        let end = (rate * 0.018).round() as usize;
        for (index, sample) in predicted.iter().enumerate().take(end).skip(start) {
            let expected = sample_at(available_frames + index);
            reference_energy += expected * expected;
            let error = f64::from(*sample) - expected;
            error_energy += error * error;
        }
        let ratio_db = 10.0 * (error_energy / reference_energy).log10();
        assert!(
            ratio_db < -15.0,
            "低い周期の波形を保つこと: sample_rate={sample_rate} ratio_db={ratio_db}"
        );
    }
}

#[test]
fn expand_audio_generates_unvoiced_sound_when_the_period_is_unknown() {
    // 周期を推定できない音でも、元のスペクトルと振幅を使う非周期の補間を生成する
    let input = noise(1_440);
    assert_eq!(
        conceal_generated(&[input.as_slice()], 48_000, 100_000),
        0,
        "周期反復では補間できない入力を使うこと"
    );
    let result = expand_audio(&[input.as_slice()], 48_000, None).expect("有限の音声は受け付ける");
    let expanded = &result[0];
    assert_eq!(expanded.len(), 4_800, "100 ms ぶんを生成すること");
    assert!(
        expanded.iter().all(|sample| sample.is_finite()),
        "生成した音は有限であること"
    );
    // 単発の欠落の接続に使う最初の 20 ms は残すが、予測が長引いても同じ強さの非周期音を
    // 鳴らし続けない (moqt-js の実測では最後の 20 ms が約 7.6 dB 下がる)
    let first_level = rms(&expanded[..960]);
    assert!(
        first_level > rms(&input) * 0.5,
        "短い欠落を無音で置き換えないこと: {} 対 {}",
        first_level,
        rms(&input)
    );
    let last_level = rms(&expanded[expanded.len() - 960..]);
    assert!(
        last_level < first_level * 0.3,
        "長い欠落では短い欠落より予測の非周期音を減衰させること: {} 対 {}",
        last_level,
        first_level
    );
    assert!(
        peak(expanded) <= peak(&input) + 1e-6,
        "予測音で過去のピークを超えないこと: {} 対 {}",
        peak(expanded),
        peak(&input)
    );
    // 最後の 20 ms で元の 20 ms を周期的に繰り返していないこと
    let mut product = 0.0f64;
    let mut energy = 0.0f64;
    for index in 960..expanded.len() {
        product += f64::from(expanded[index]) * f64::from(expanded[index - 960]);
        energy += f64::from(expanded[index]) * f64::from(expanded[index]);
    }
    assert!(
        (product / energy).abs() < 0.2,
        "無声成分を周期的に繰り返さないこと: {}",
        product / energy
    );
}

#[test]
fn expand_audio_keeps_channel_relations() {
    // 同一と逆相のチャンネルを、異なる雑音へばらさない
    let input = noise(1_440);
    let opposite: Vec<f32> = input.iter().map(|sample| -*sample).collect();
    let result = expand_audio(
        &[input.as_slice(), input.as_slice(), opposite.as_slice()],
        48_000,
        None,
    )
    .expect("有限の音声は受け付ける");
    assert_eq!(result[0], result[1], "同一のチャンネルは同じ音になること");
    for (left, right) in result[0].iter().zip(&result[2]) {
        assert!(
            (f64::from(*left) + f64::from(*right)).abs() < 1e-6,
            "逆相のチャンネルは逆相のままであること"
        );
    }
}

/// 摩擦音のあとに末尾 5 ms だけ静かになったチャンネルから、欠落時に雑音を作り直さないこと
///
/// 20 ms と 30 ms の解析範囲には摩擦音が残っている。解析範囲全体の音量で励振を決めると、
/// 無音に入った直後の欠落で過去の摩擦音の音量が戻る (moqt-js の実測で -29.79 dBFS)。
/// 非周期音の音量と励振は末尾 5 ms から求めるため、静かになったチャンネルは末尾の音量を
/// 超えず、完全な無音なら無音のままになる。もう片方で続いている非周期音は消さない。
#[test]
fn expand_audio_does_not_recreate_noise_after_the_tail_falls_silent() {
    let sample_rate = 48_000;
    let recent_frames = 240;
    let packet_frames = 960;
    let active = noise(1_440);
    let length = active.len();
    for quiet_gain in [0.0f64, 0.01] {
        let mut fading = active.clone();
        for sample in &mut fading[length - recent_frames..] {
            *sample = (f64::from(*sample) * quiet_gain) as f32;
        }
        let tail = &fading[length - recent_frames..];
        let result = expand_audio(
            &[
                &fading[length - packet_frames..],
                &active[length - packet_frames..],
            ],
            sample_rate,
            Some(&[fading.as_slice(), active.as_slice()]),
        )
        .expect("有限の音声は受け付ける");
        let (quiet, unchanged) = (&result[0], &result[1]);
        assert_eq!(
            quiet.len(),
            unchanged.len(),
            "片側の静音で出力の長さを変えないこと"
        );
        assert!(
            rms(&quiet[..packet_frames]) <= rms(tail),
            "静音に入った直後の欠落で過去の音量を戻さないこと: quiet_gain={quiet_gain} {} 対 {}",
            rms(&quiet[..packet_frames]),
            rms(tail)
        );
        assert!(
            rms(&unchanged[..packet_frames]) > rms(&active[length - recent_frames..]) * 0.5,
            "もう片側で続く非周期音まで消さないこと: quiet_gain={quiet_gain}"
        );
    }
}

#[test]
fn expand_audio_does_not_create_sound_from_silence() {
    // 無音から勝手に音を作らない
    let silent_input = vec![0.0f32; 1_440];
    let silent =
        expand_audio(&[silent_input.as_slice()], 48_000, None).expect("有限の音声は受け付ける");
    assert_eq!(silent.len(), 1);
    assert!(silent[0].iter().all(|sample| *sample == 0.0));
    // 空の入力は空を返す
    assert!(
        expand_audio(&[], 48_000, None)
            .expect("空の入力は受け付ける")
            .is_empty()
    );
    // 壊れた入力 (有限でないサンプル) は拒否する
    let broken: Vec<f32> = noise(1_440).into_iter().map(|_| f32::NAN).collect();
    assert_eq!(
        expand_audio(&[broken.as_slice()], 48_000, None),
        Err(ExpandAudioError::InvalidInput)
    );
    // サンプルレートが 0 のときも拒否する
    let invalid_rate_input = noise(1_440);
    assert_eq!(
        expand_audio(&[invalid_rate_input.as_slice()], 0, None),
        Err(ExpandAudioError::InvalidInput)
    );
    // 解析に使う履歴に有限でないサンプルがあるときも拒否する
    let current = noise(960);
    let broken_history = vec![f32::INFINITY; 1_440];
    assert_eq!(
        expand_audio(
            &[current.as_slice()],
            48_000,
            Some(&[broken_history.as_slice()])
        ),
        Err(ExpandAudioError::InvalidInput)
    );
}

#[test]
fn expand_audio_skips_unsupported_rates() {
    // 補間に未対応の有効なレートは、実音を再生できるよう補間だけを省く
    for sample_rate in [3_000u32, 192_000] {
        let input = noise(960);
        assert_eq!(
            expand_audio(&[input.as_slice()], sample_rate, None).expect("有効なレートは受け付ける"),
            Vec::<Vec<f32>>::new(),
            "sample_rate={sample_rate} では補間しないこと"
        );
    }
}

#[test]
fn generate_unvoiced_follows_the_first_order_decay() {
    // 1 次の減衰の解析解と一致し、次の呼び出しで既存の結果を上書きしない
    let mut coefficients = [0.0f64; AUDIO_PREDICTOR_ORDER];
    coefficients[0] = 0.5;
    let mut history = [0.0f64; AUDIO_PREDICTOR_HISTORY_SIZE];
    history[AUDIO_PREDICTOR_HISTORY_SIZE - 1] = 0.25;
    let first =
        generate_unvoiced(&coefficients, &history, 64, 731, 0.0, 1.0, 1.0).expect("生成できる");
    // 解析解は 0.25 * 0.5^(index + 1) である
    let mut expected = 0.125f32;
    for (index, sample) in first.iter().enumerate() {
        assert_eq!(
            *sample, expected,
            "index={index} が解析解と一致すること: {sample} 対 {expected}"
        );
        expected *= 0.5;
    }
    // 履歴を変えて呼び直すと、結果は変わるが前回の結果は所有権ごと残る
    history[AUDIO_PREDICTOR_HISTORY_SIZE - 1] = 0.5;
    let second =
        generate_unvoiced(&coefficients, &history, 64, 731, 0.0, 1.0, 1.0).expect("生成できる");
    for (index, sample) in second.iter().enumerate() {
        let first_value = first[index];
        assert_eq!(
            *sample,
            first_value * 2.0,
            "index={index} が 2 倍になること"
        );
    }
    assert_eq!(first[0], 0.125, "前回の結果を上書きしないこと");
}

#[test]
fn generate_unvoiced_rejects_inputs_over_the_fixed_capacity() {
    // 固定領域を超える入力を拒否し、失敗後も正常な演算を行える
    let coefficients = [0.0f64; AUDIO_PREDICTOR_ORDER];
    let history = [0.0f64; AUDIO_PREDICTOR_HISTORY_SIZE];
    assert!(
        generate_unvoiced(
            &coefficients,
            &history,
            AUDIO_PREDICTOR_MAX_FRAMES + 1,
            731,
            0.1,
            0.3,
            1.0,
        )
        .is_none(),
        "固定領域を超える要求を拒否すること"
    );
    let output = generate_unvoiced(&coefficients, &history, 128, 731, 0.1, 0.3, 1.0)
        .expect("上限内の生成は成功する");
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert!(
        output.iter().all(|sample| sample.abs() <= 0.3),
        "上限を超えないこと"
    );
    assert!(
        output.iter().any(|sample| *sample != 0.0),
        "失敗を無音で隠さないこと"
    );
}
