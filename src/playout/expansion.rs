//! 実際の未着時に出力側で生成する、最大 100 ms の続き音
//!
//! 音声が欠落したとき、周期が確かな音では既存の周期補間 ([`conceal`]) を使い、それ以外は
//! 線形予測フィルターへ非周期の励振を入れて続きの音を合成する。周期音の音量は周期全体を
//! 含む区間で、非周期音の音量と励振は末尾の短い区間 (5 ms) で求める。末尾 5 ms が完全な
//! 無音なら、古い音から続き音を作り直さない。時刻や出力デバイスには触れない。
//!
//! 根拠: WebRTC NetEq の `modules/audio_coding/neteq/expand.cc`
//! (コミット `031cc215615895d7ae039d4098c2716d7acf2dc3`) の `Expand::AnalyzeSignal` /
//! `Expand::Process` の有声 / 無声の分離、末尾の短い区間の残差から求める励振の利得
//! (`ar_gain`)、主に無声の場合の減衰 (`mute_slope`) を参考にしている。moqt-js の
//! `audioExpansion.ts` と同じく、上流とビット一致する移植ではない。上流の処理は変更され得る
//! ため、係数だけの一致を互換性の根拠にしない。

use alloc::vec;
use alloc::vec::Vec;

use crate::playout::predictor::{
    AUDIO_PREDICTOR_HISTORY_SIZE, AUDIO_PREDICTOR_ORDER, generate_unvoiced,
};
use crate::playout::stretch::{
    TIME_STRETCH_CONCEAL_END_GAIN, TIME_STRETCH_MAX_CONCEAL_US, conceal, round_positive,
};

/// 生成する続き音の長さ (秒)
///
/// 補間する隙間の長さの上限であり、moqt-js の `AUDIO_EXPANSION_SECONDS` と同じ 100 ms で
/// ある。
pub const AUDIO_EXPANSION_SECONDS: f64 = 0.1;

/// 生成する続き音の長さ (マイクロ秒)
///
/// [`conceal`] へ渡す補間の長さである。[`AUDIO_EXPANSION_SECONDS`] と同じ値を整数で持つ。
const AUDIO_EXPANSION_US: i64 = (AUDIO_EXPANSION_SECONDS * 1_000_000.0) as i64;

/// 周期補間の末尾の振幅 (先頭に対する比)
///
/// moqt-js の `expandAudio` は `concealSamples` へこの値を明示して渡す。moqt-rs の
/// [`conceal`] は末尾の振幅を補間の長さから導き、[`TIME_STRETCH_MAX_CONCEAL_US`] 以上では
/// [`TIME_STRETCH_CONCEAL_END_GAIN`] になる。下のコンパイル時の検査で両者の一致を確かめる。
const AUDIO_EXPANSION_END_GAIN: f32 = 0.5;

// 続き音の長さ (100 ms) で周期補間したときの末尾の振幅が、moqt-js と同じ 0.5 になること
const _: () = assert!(
    AUDIO_EXPANSION_US >= TIME_STRETCH_MAX_CONCEAL_US
        && TIME_STRETCH_CONCEAL_END_GAIN == AUDIO_EXPANSION_END_GAIN
);

/// 非周期音の音量と励振を求める、実音の末尾の長さ (秒)
///
/// 数 ms で終わる摩擦音の末尾を、周期やスペクトルの解析に使う 20〜30 ms と分ける。
/// 上流の `Expand::AnalyzeSignal` も、係数を求める区間とは別に、末尾 128 サンプルの予測残差
/// から励振の利得 (`ar_gain`) を求める。
const RECENT_SIGNAL_SECONDS: f64 = 0.005;

/// 非周期の続き音の既定の減衰で、振幅を [`UNVOICED_DECAY_REFERENCE_GAIN`] まで下げる時間 (秒)
///
/// 上流の `Expand::AnalyzeSignal` は、主に無声 (`voice_mix_factor` が 0.8 以下) の場合に
/// 「mute factor を 6.25 ms 以内に 1.0 から 0.9 へ下げる」下限を `mute_slope` に設ける。
/// 上流はサンプルごとに線形に下げるが、ここでは moqt-js と同じく粒度に依存しない連続した
/// 指数の包絡にする。
const UNVOICED_DECAY_REFERENCE_SECONDS: f64 = 0.006_25;

/// [`UNVOICED_DECAY_REFERENCE_SECONDS`] で下げる先の振幅 (先頭に対する比)
const UNVOICED_DECAY_REFERENCE_GAIN: f64 = 0.9;

/// サンプルレートの下限 (Hz)
///
/// これ未満のレートは補間の対応範囲外であり、素の PCM をそのまま鳴らす。
const AUDIO_EXPANSION_MIN_SAMPLE_RATE: u32 = 8_000;

/// サンプルレートの上限 (Hz)
///
/// これより高いレートも補間の対応範囲外であり、素の PCM をそのまま鳴らす。
const AUDIO_EXPANSION_MAX_SAMPLE_RATE: u32 = 96_000;

/// 続き音を生成できなかった理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandAudioError {
    /// サンプルレートが 0、チャンネルの長さが揃っていない、または有限でないサンプルがある
    InvalidInput,
}

impl core::fmt::Display for ExpandAudioError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidInput => write!(
                f,
                "expand audio: expected finite audio channels with equal lengths and a positive sample rate"
            ),
        }
    }
}

impl core::error::Error for ExpandAudioError {}

/// 区間の音量
#[derive(Debug, Clone, Copy)]
struct SignalLevel {
    /// 二乗平均平方根
    rms: f64,
    /// 絶対値の最大
    peak: f64,
}

/// `samples[start..end]` の RMS とピークを求める
///
/// 一時配列を作らず、元の順序で集計する。区間が空のときは RMS とピークが 0 になる
/// (moqt-js と同じく、0 除算を避けるため分母を 1 以上にする)。`start <= end <= samples.len()`
/// であること。
fn signal_level(samples: &[f32], start: usize, end: usize) -> SignalLevel {
    let mut energy = 0.0f64;
    let mut peak = 0.0f64;
    for sample in &samples[start..end] {
        let value = f64::from(*sample);
        energy += value * value;
        peak = peak.max(value.abs());
    }
    // no_std には f64::sqrt が無いため libm を使う (正しく丸めた平方根であり、moqt-js の
    // Math.sqrt と同じ値になる)
    SignalLevel {
        rms: libm::sqrt(energy / (end - start).max(1) as f64),
        peak,
    }
}

/// 長い履歴の自己相関から、安定性を制約した線形予測係数を求める
///
/// Levinson-Durbin 法で 12 次の係数を求める。反射係数は ±0.98 に制限し、フィルターが発散
/// しないようにする。
fn predictor(samples: &[f32]) -> [f64; AUDIO_PREDICTOR_ORDER] {
    let mut correlations = [0.0f64; AUDIO_PREDICTOR_ORDER + 1];
    for (lag, correlation) in correlations.iter_mut().enumerate() {
        let mut sum = 0.0f64;
        for index in lag..samples.len() {
            sum += f64::from(samples[index]) * f64::from(samples[index - lag]);
        }
        *correlation = sum;
    }
    let mut error = correlations[0] * 1.0001;
    let mut coefficients = [0.0f64; AUDIO_PREDICTOR_ORDER];
    for order in 0..AUDIO_PREDICTOR_ORDER {
        // moqt-js の `error > 1e-20` と同じく、NaN でも打ち切る
        if error.is_nan() || error <= 1e-20 {
            break;
        }
        let mut residual = correlations[order + 1];
        for index in 0..order {
            residual -= coefficients[index] * correlations[order - index];
        }
        let reflection = (residual / error).clamp(-0.98, 0.98);
        let previous = coefficients;
        for index in 0..order {
            coefficients[index] = previous[index] - reflection * previous[order - index - 1];
        }
        coefficients[order] = reflection;
        error *= 1.0 - reflection * reflection;
    }
    coefficients
}

/// 実音の末尾 `samples[start..]` の予測残差から、励振の大きさ (残差の RMS) を求める
///
/// 解析履歴全体の残差ではなく、末尾の残差を使う。`start` より前のサンプルは予測の履歴に
/// だけ使い、`samples` の先頭より前は 0 とみなす (moqt-js の `?? 0` と同じ)。
/// `start < samples.len()` であること。
fn recent_innovation(
    samples: &[f32],
    start: usize,
    coefficients: &[f64; AUDIO_PREDICTOR_ORDER],
) -> f64 {
    let mut energy = 0.0f64;
    for index in start..samples.len() {
        let mut residual = f64::from(samples[index]);
        for (order, coefficient) in coefficients.iter().enumerate() {
            let previous = index
                .checked_sub(order + 1)
                .map_or(0.0, |position| f64::from(samples[position]));
            residual -= coefficient * previous;
        }
        energy += residual * residual;
    }
    libm::sqrt(energy / (samples.len() - start) as f64)
}

/// 有限の倍精度値を、JavaScript のビット演算と同じ 32 bit の整数へ変換する
///
/// moqt-js は `state ^ Math.round(Math.abs(value) * 1e7)` を計算する。ビット演算は値を
/// ToInt32 (0 方向へ切り捨てて 2^32 で割った余り) に直すため、同じ変換をここでも行う。
/// 0 と NaN、負の値は 0 にする (呼び出し側は絶対値を渡す)。
fn to_uint32(value: f64) -> u32 {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }
    // 正の値では libm::round (0.5 は 0 から遠い方へ丸める) が Math.round と同じになる。
    // 2^52 以上の値はそのまま返るため、usize へ直して飽和させずに 2^32 で割った余りを取れる
    let rounded = libm::round(value);
    // 2^32 で割った余りを取ってから整数へ直す (値が 2^32 以上でも折り返す)
    (rounded % 4_294_967_296.0) as u32
}

/// 無声成分を周期的に繰り返さず、過去のスペクトルを使って合成する
///
/// 係数は `reference` (長い解析履歴) から求め、励振の大きさは `current` (今回の実音) の
/// 末尾 `recent_frames` サンプルの予測残差から求める。予測フィルターの初期履歴は `current`
/// の末尾である。音量の上限と基準は末尾の音量 (`activity`) であり、その直前の同じ長さの
/// 区間より小さくなっていればその減衰の傾きを引き継ぐ。減衰は `default_decay` 以下にする
/// (定常音でも予測を続けるほど音量を下げ、増幅はしない)。
///
/// `current.len()` は `recent_frames` 以上、`recent_frames` は 1 以上であること。
fn unvoiced(
    reference: &[f32],
    current: &[f32],
    frames: usize,
    recent_frames: usize,
    activity: SignalLevel,
    default_decay: f64,
) -> Vec<f32> {
    let SignalLevel { rms, peak } = activity;
    if rms < 1e-8 {
        return vec![0.0f32; frames];
    }
    let recent_start = current.len() - recent_frames;
    let coefficients = predictor(reference);
    let innovation = recent_innovation(current, recent_start, &coefficients);
    let earlier_rms = signal_level(
        current,
        recent_start.saturating_sub(recent_frames),
        recent_start,
    )
    .rms;
    // 実音が減衰中ならその傾き (末尾の区間の長さあたりの比) を 1 サンプルあたりへ直して
    // 引き継ぐ。no_std には f64::powf が無いため libm::pow を使う
    let decay = default_decay.min(if earlier_rms > rms {
        libm::pow(rms / earlier_rms, 1.0 / recent_frames as f64)
    } else {
        1.0
    });
    // 予測の初期履歴は今回の実音の末尾にする (末尾が最新になるよう並べる)。上流も
    // `ar_filter_state` を解析した音の末尾で初期化する
    let mut history = [0.0f64; AUDIO_PREDICTOR_HISTORY_SIZE];
    for index in 0..AUDIO_PREDICTOR_ORDER {
        history[AUDIO_PREDICTOR_HISTORY_SIZE - 1 - index] = current
            .len()
            .checked_sub(1 + index)
            .map_or(0.0, |position| f64::from(current[position]));
    }
    // 同一チャンネルは同じ励振、逆相チャンネルは逆の励振にして定位を変えない
    let polarity = reference
        .iter()
        .find(|value| value.abs() > 1e-8)
        .map_or(1.0, |value| if *value < 0.0 { -1.0 } else { 1.0 });
    // 励振の乱数の種は、解析履歴の絶対値の並びから決める (同じ音には同じ励振)
    let mut state = 2_166_136_261u32;
    for value in reference {
        state = (state ^ to_uint32(f64::from(value.abs()) * 1e7)).wrapping_mul(16_777_619);
    }
    let mut result = generate_unvoiced(
        &coefficients,
        &history,
        frames,
        state,
        innovation,
        peak,
        polarity,
    )
    .expect("100 ms at 96 kHz or below fits within AUDIO_PREDICTOR_MAX_FRAMES");
    let generated_rms = signal_level(&result, 0, result.len()).rms;
    // フィルターの過渡で直前の実音より音量を増やさない。そのあとはサンプルごとに減衰させる
    let mut gain = if generated_rms > rms {
        rms / generated_rms
    } else {
        1.0
    };
    for sample in result.iter_mut() {
        *sample = (f64::from(*sample) * gain) as f32;
        gain *= decay;
    }
    result
}

/// 周期補間の続き音を、周期全体を含む今回の実音の RMS とピークで制限する
///
/// 末尾の短い区間だけで制限すると、低い周期音で周期の谷を発声の終わりと誤認し、補間全体が
/// 弱くなる。そのため音量は `channels` (今回の実音) 全体で求め、`recent_levels` (末尾
/// 5 ms の音量) は、ピークが 0 のチャンネルを無音にする判定だけに使う。
fn constrain_periodic_level(
    expansion: Vec<Vec<f32>>,
    channels: &[&[f32]],
    recent_levels: &[SignalLevel],
) -> Vec<Vec<f32>> {
    let mut output = Vec::new();
    for (index, samples) in expansion.into_iter().enumerate() {
        let Some(channel) = channels.get(index) else {
            output.push(vec![0.0f32; samples.len()]);
            continue;
        };
        if recent_levels
            .get(index)
            .is_some_and(|level| level.peak == 0.0)
        {
            output.push(vec![0.0f32; samples.len()]);
            continue;
        }
        let current = signal_level(channel, 0, channel.len());
        let expanded = signal_level(&samples, 0, samples.len());
        let scale = 1.0f64
            .min(if expanded.rms > 0.0 {
                current.rms / expanded.rms
            } else {
                1.0
            })
            .min(if expanded.peak > 0.0 {
                current.peak / expanded.peak
            } else {
                1.0
            });
        if scale >= 1.0 {
            output.push(samples);
            continue;
        }
        let scaled = samples
            .iter()
            .map(|sample| (f64::from(*sample) * scale) as f32)
            .collect();
        output.push(scaled);
    }
    output
}

/// 周期補間で続きの音を作る (作れないときは None)
///
/// 補間の長さは [`AUDIO_EXPANSION_SECONDS`] であり、末尾の振幅は
/// [`AUDIO_EXPANSION_END_GAIN`] まで下げる。`channels` はすべて同じ長さであること。
fn periodic_expansion(channels: &[&[f32]], sample_rate: u32) -> Option<Vec<Vec<f32>>> {
    let target = round_positive(f64::from(sample_rate) * AUDIO_EXPANSION_SECONDS);
    if target == 0 {
        return None;
    }
    let mut output = vec![vec![0.0f32; target]; channels.len()];
    let mut destinations: Vec<&mut [f32]> = output
        .iter_mut()
        .map(|channel| channel.as_mut_slice())
        .collect();
    let filled = conceal(channels, &mut destinations, sample_rate, AUDIO_EXPANSION_US);
    (filled > 0).then_some(output)
}

/// 実際の未着時に出力側で生成する、最大 100 ms の続き音を作る
///
/// `channels` は今回の実音 (チャンネルごと)、`history` は直前の音の履歴である。履歴は
/// チャンネル数が同じで、今回の音より長いときだけ解析に使う (省略したときと使えないときは
/// `channels` を履歴として使う)。
///
/// 1. 全チャンネルの末尾 5 ms が完全な無音なら、全チャンネル 0 の続き音を返す (古い摩擦音を
///    使い直さない)
/// 2. 周期が確かな音では [`conceal`] の周期補間を使う (今回の音で周期を求められないときは
///    履歴で再試行する)。音量は今回の実音全体の RMS とピークで制限し、末尾 5 ms のピークが
///    0 のチャンネルは無音にする
/// 3. それ以外は線形予測で非周期の続き音を合成する。係数は履歴から、励振の大きさと音量の
///    上限は今回の実音の末尾 5 ms から求め、サンプルごとに減衰させる
///
/// # 戻り値
///
/// 生成した続き音 (チャンネルごと、長さは `sample_rate * 0.1` を四捨五入したサンプル数)。
/// 補間を作らない場合は空になる。空になるのは、チャンネルが無いか空のとき、サンプルレートが
/// 8 kHz 未満か 96 kHz を超えるとき、今回の音が 10 ms 未満のとき。
///
/// # エラー
///
/// サンプルレートが 0、`channels` の長さが揃っていない、`channels` または `history` に有限で
/// ないサンプルがあるときは [`ExpandAudioError::InvalidInput`] を返す。
pub fn expand_audio(
    channels: &[&[f32]],
    sample_rate: u32,
    history: Option<&[&[f32]]>,
) -> Result<Vec<Vec<f32>>, ExpandAudioError> {
    if channels.is_empty() || channels[0].is_empty() {
        return Ok(Vec::new());
    }
    if sample_rate == 0
        || channels.iter().any(|channel| {
            channel.len() != channels[0].len() || channel.iter().any(|sample| !sample.is_finite())
        })
    {
        return Err(ExpandAudioError::InvalidInput);
    }
    // moqt-js は履歴を検査しないが、有限でない履歴は係数と励振を NaN にする。続き音が有限で
    // あることを保つため、今回の音と同じく拒否する
    if history.is_some_and(|history| {
        history
            .iter()
            .any(|channel| channel.iter().any(|sample| !sample.is_finite()))
    }) {
        return Err(ExpandAudioError::InvalidInput);
    }
    // 実音の再生は補間の対応範囲で制限しない。範囲外は従来どおり素の PCM を鳴らす
    if !(AUDIO_EXPANSION_MIN_SAMPLE_RATE..=AUDIO_EXPANSION_MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Ok(Vec::new());
    }
    if (channels[0].len() as f64) < f64::from(sample_rate) * 0.01 {
        return Ok(Vec::new());
    }
    let frames = round_positive(f64::from(sample_rate) * AUDIO_EXPANSION_SECONDS);
    // 今回の音は 10 ms 以上あるため、末尾 5 ms は必ず今回の音の中に収まる
    let recent_frames = round_positive(f64::from(sample_rate) * RECENT_SIGNAL_SECONDS);
    let levels: Vec<SignalLevel> = channels
        .iter()
        .map(|channel| {
            signal_level(
                channel,
                channel.len().saturating_sub(recent_frames),
                channel.len(),
            )
        })
        .collect();
    // 無音の続きは無音として扱う。長さは他の続き音と同じにし、補間の長さの扱いを変えない
    if levels.iter().all(|level| level.peak == 0.0) {
        return Ok(vec![vec![0.0f32; frames]; channels.len()]);
    }
    // 解析には長い方の履歴を使う。今回の音が短いときも過去のスペクトルを使える
    let reference_history = history.filter(|history| {
        history.len() == channels.len()
            && history
                .first()
                .is_some_and(|channel| channel.len() > channels[0].len())
    });
    let reference = reference_history.unwrap_or(channels);
    // 周期が確かな音は、その周期を使って繋ぎ、長い欠落の間は振幅を下げる
    let mut periodic = periodic_expansion(channels, sample_rate);
    if periodic.is_none()
        && let Some(history) = reference_history
    {
        periodic = periodic_expansion(history, sample_rate);
    }
    if let Some(expansion) = periodic {
        return Ok(constrain_periodic_level(expansion, channels, &levels));
    }
    // 6.25 ms で 0.9 倍になる 1 サンプルあたりの減衰。no_std には f64::powf が無いため
    // libm::pow を使う
    let default_decay = libm::pow(
        UNVOICED_DECAY_REFERENCE_GAIN,
        1.0 / (f64::from(sample_rate) * UNVOICED_DECAY_REFERENCE_SECONDS),
    );
    let expansion = channels
        .iter()
        .zip(&levels)
        .enumerate()
        .map(|(index, (channel, activity))| {
            let reference = reference.get(index).copied().unwrap_or(*channel);
            unvoiced(
                reference,
                channel,
                frames,
                recent_frames,
                *activity,
                default_decay,
            )
        })
        .collect();
    Ok(expansion)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_level_of_a_constant_signal_is_its_absolute_value() {
        let samples = vec![-0.5f32; 100];
        let level = signal_level(&samples, 0, samples.len());
        assert!((level.rms - 0.5).abs() < 1e-6);
        assert!((level.peak - 0.5).abs() < 1e-6);
        // 区間を指定したときは、その区間だけを集計する
        let mut mixed = vec![0.0f32; 100];
        mixed[90..].fill(0.25);
        let tail = signal_level(&mixed, 90, 100);
        assert!((tail.rms - 0.25).abs() < 1e-6, "末尾の区間だけの RMS");
        // 空の区間は 0 になる (0 除算をしない)
        let empty = signal_level(&mixed, 50, 50);
        assert_eq!((empty.rms, empty.peak), (0.0, 0.0));
    }

    #[test]
    fn to_uint32_wraps_like_javascript_bit_operations() {
        // 2^32 以上は折り返す (JavaScript の ToInt32 と同じ)
        assert_eq!(to_uint32(4_294_967_296.0), 0);
        assert_eq!(to_uint32(4_294_967_297.0), 1);
        // 2^64 を超える値も飽和させずに折り返す (2^64 + 4096 の余りは 4096)
        assert_eq!(to_uint32(18_446_744_073_709_555_712.0), 4_096);
        // 負の値と 0 は 0 にする (呼び出し側は絶対値を渡す)
        assert_eq!(to_uint32(0.0), 0);
        assert_eq!(to_uint32(-1.0), 0);
        // 端数は四捨五入する (0.5 は切り上げる)
        assert_eq!(to_uint32(1.5), 2);
        // 0.5 に最も近い 0.5 未満の値は 0 へ丸める (0.5 を足して切り捨てると 1 になる)
        assert_eq!(to_uint32(0.499_999_999_999_999_94), 0);
    }
}
