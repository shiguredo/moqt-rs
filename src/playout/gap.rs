//! 再生の隙間を埋める音の材料化
//!
//! 音声の出力が FIFO (積んだ順に鳴らす) の場合 (`raw_player` のように PTS を再生時刻に
//! 使わない出力)、隙間を無音としても積まなければ、後続の音がその分だけ早く鳴り、出力が
//! 枯れて段差になる。そこで隙間の全長ぶん (要求した隙間のサンプル数ちょうど) の音を必ず
//! 作り、続き音 ([`crate::playout::expansion::expand_audio`]) で埋める。それもできなかった分は無音で埋める。
//!
//! 続き音の扱いは moqt-js の出力側補間 (`AudioRenderConcealer` の `predict` /
//! `fadeExpansionTail` / 実音への復帰) と同じである。moqt-js は出力を描画しながら欠落を
//! 見つけるが、moqt-rs は書き込みの前に隙間を材料化する。この違いのため、隙間と今回の音の
//! 先頭をまとめて作る。
//!
//! 1. 予測: 直前の音の末尾 30 ms を履歴、その末尾 20 ms を解析の対象にして最大 100 ms の
//!    続き音を作る。作れないとき (補間しない要求、短すぎる履歴、対応外のサンプルレート) は、
//!    直前の音の最終サンプルを 2 ms 並べた音を予測の代わりにする。予測した音の先頭に、
//!    直前の音の自然な変化幅を超える段差があるときだけ
//!    [`smooth_splice_head`] で接続する
//! 2. 予測の末尾 2 ms を、隙間へ写す前に 0 へ向けて減衰させる。欠落が続いた場合と今回の
//!    音へ復帰した場合で同じ減衰済みの波形を読むため、補間の上限付近で復帰しても段差が
//!    出ない。予測より長い隙間でも、予測の終わりで段差を作らずに無音へ移る
//! 3. 隙間: 先頭から予測を写し、残りは無音にする
//! 4. 復帰: 予測のうち隙間の直後に当たる 2 ms (予測の範囲外は 0) と今回の音の先頭を
//!    クロスフェードする。予測が隙間を覆いきれないときは、同じ式で 0 からの立ち上がりになる
//!
//! 根拠: moqt-js `src/playout/audioRenderConcealer.ts`。moqt-js は WebRTC NetEq
//! (コミット `031cc215615895d7ae039d4098c2716d7acf2dc3`) の `neteq_impl.cc` と `merge.cc` に
//! ある出力側の判断を参考にしているが、上流の移植ではない。
//!
//! 時刻や出力デバイスには触れない。サンプルは呼び出し側が渡す。

use alloc::vec;
use alloc::vec::Vec;

use crate::playout::expansion;
use crate::playout::splice_fade::smooth_splice_head;

/// 隙間の境界をフェードする長さ (マイクロ秒)
///
/// 予測の末尾を 0 へ落とす長さであり、今回の音の先頭を予測 (または 0) からクロスフェード
/// する長さでもある。予測できないときに直前の音の最終サンプルから 0 へ落とす長さもこの値
/// である。短すぎると段差が残り、長すぎると隙間の音 (補間した音) を削りすぎる。
pub const AUDIO_GAP_FADE_US: i64 = 2_000;

/// 材料化する隙間の 1 チャンネルあたりの sample 数の上限
///
/// 48 kHz で 10 秒に当たる。`gap_us` は呼び出し側が渡す値であり、隙間の長さに上限を
/// 置かないと `gap_us` と `sample_rate` から決まる sample 数だけチャンネルごとに
/// メモリを確保してしまう。これを超える隙間は音声の欠落として長すぎ、無音を積むだけでも
/// 再生の遅れを広げるため、材料化しない ([`materialize`] は空を返す)。
pub const AUDIO_GAP_MAX_SAMPLES: usize = 480_000;

/// 材料化する隙間の全チャンネル合計の sample 数の上限
///
/// 8 チャンネル × 48 kHz で 10 秒に当たる。チャンネル数は呼び出し側が渡す値であるため、
/// 1 チャンネルあたりの上限だけでは `channels × samples` の確保を抑えきれない。合計も
/// 上限で抑え、これを超える隙間は [`materialize`] が空を返す。
pub const AUDIO_GAP_MAX_TOTAL_SAMPLES: usize = 3_840_000;

/// 隙間を埋めた結果
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MaterializedGap {
    /// チャンネルごとの隙間の音
    ///
    /// 本数は `current` の本数と同じであり、各チャンネルの長さは要求した隙間のサンプル数で
    /// ある。補間できなかった分は 0 で埋まっている。
    pub channels: Vec<Vec<f32>>,
    /// 補間で埋めた長さ (マイクロ秒)。補間しなかったときは 0
    ///
    /// [`MaterializedGap::predicted_samples`] をマイクロ秒へ四捨五入した値を、要求した補間の
    /// 長さ (`conceal_us`) と隙間の長さ (`gap_us`) で切った値である。計器へ記録する補間の
    /// 長さに使う。
    pub concealed_us: i64,
    /// 隙間の先頭のうち、続き音 (予測した波形) で埋めたサンプル数
    ///
    /// 隙間の先頭からこのサンプル数が予測した音である。末尾 2 ms は 0 へ向けて減衰している。
    /// 予測できず直前の音の最終サンプルから 0 へ落とした 2 ms は予測に数えない (0 になる)。
    /// 残り (このサンプル数から隙間の終わりまで) は、予測を持たない音 (減衰か無音) である。
    /// `conceal_us` が予測の長さより短いときは、[`MaterializedGap::concealed_us`] より長い
    /// 時間に当たる。
    pub predicted_samples: usize,
    /// 今回の音 (`current`) の先頭で書き換えたサンプル数
    ///
    /// 隙間の予測 (または 0) から今回の音へクロスフェードしたサンプル数である。各チャンネルで
    /// [`AUDIO_GAP_FADE_US`] のサンプル数とそのチャンネルの長さの小さい方を書き換え、ここには
    /// その最大値を入れる。隙間を作らなかった (空を返した) ときは 0。
    pub merged_head_samples: usize,
}

/// マイクロ秒をサンプル数へ四捨五入する (0 以下のときは None)
///
/// `no_std` には `f64::round` が無いため、0.5 サンプルを足してから切り捨てる
/// (0 以上の値では四捨五入と同じ)。0 サンプルに丸まる長さは None にする。
fn rounded_samples(us: i64, sample_rate: u32) -> Option<usize> {
    if us <= 0 || sample_rate == 0 {
        return None;
    }
    // マイクロ秒 x サンプルレート を 1_000_000 で割るとサンプル数になる。先に掛けてから
    // 割ることで、整数の整除で丸まる順序を一定にする
    let scaled = us.saturating_mul(i64::from(sample_rate));
    let samples = usize::try_from(scaled.saturating_add(500_000) / 1_000_000).ok()?;
    (samples > 0).then_some(samples)
}

/// 隙間の長さ (サンプル数) を求める (作れないときは None)
///
/// マイクロ秒をサンプル数へ四捨五入する。1 サンプルに満たない長さでも 1 サンプルにする
/// (隙間は必ず材料化し、無音でも積む必要があるため)。長さが 0 以下、またはサンプルレートが
/// 0 のときは None。
fn gap_samples(gap_us: i64, sample_rate: u32) -> Option<usize> {
    if gap_us <= 0 || sample_rate == 0 {
        return None;
    }
    Some(rounded_samples(gap_us, sample_rate).unwrap_or(1))
}

/// フェードの長さ (サンプル数) を求める
///
/// [`AUDIO_GAP_FADE_US`] をサンプル数へ四捨五入する。サンプルレートが極端に低いときでも
/// フェードが 0 にならないよう、1 サンプル以上にする (moqt-js の
/// `Math.max(1, Math.round(sampleRate * 0.002))` と同じ)。
fn fade_samples(sample_rate: u32) -> usize {
    rounded_samples(AUDIO_GAP_FADE_US, sample_rate)
        .unwrap_or(1)
        .max(1)
}

/// サンプル数をマイクロ秒へ四捨五入する
///
/// `sample_rate` は 1 以上であること。
fn samples_to_us(samples: usize, sample_rate: u32) -> i64 {
    let samples = i64::try_from(samples).unwrap_or(i64::MAX);
    // 0.5 マイクロ秒を足してから割る (0 以上の値では四捨五入と同じ)
    samples
        .saturating_mul(1_000_000)
        .saturating_add(i64::from(sample_rate) / 2)
        / i64::from(sample_rate)
}

/// 直前の音の末尾 30 ms (予測の履歴) を切り出す (使えないときは None)
///
/// 予測には全チャンネルが同じ長さで空でないことが必要である。チャンネル数が今回の音と違う
/// ときも、予測した音をどのチャンネルへ書くか決められないため使わない。有限でない
/// サンプルを含む履歴は、続き音と接続の値を有限に保てないため使わない (無音から立ち上げる)。
fn history_window(previous: &[Vec<f32>], channels: usize, sample_rate: u32) -> Option<Vec<&[f32]>> {
    if previous.len() != channels || previous.is_empty() {
        return None;
    }
    let length = previous[0].len();
    if length == 0 || previous.iter().any(|channel| channel.len() != length) {
        return None;
    }
    // moqt-js の履歴の上限 `Math.round(sampleRate * 0.03)` と同じ長さを切り出す
    let history_length = rounded_samples(30_000, sample_rate)
        .unwrap_or(1)
        .max(1)
        .min(length);
    let history: Vec<&[f32]> = previous
        .iter()
        .map(|channel| &channel[length - history_length..])
        .collect();
    if history
        .iter()
        .any(|channel| channel.iter().any(|sample| !sample.is_finite()))
    {
        return None;
    }
    Some(history)
}

/// 隙間を埋める予測
struct Prediction {
    /// チャンネルごとの予測した音 (末尾の減衰と先頭の接続を済ませたもの)
    ///
    /// 直前の音が使えないときは空である (隙間は無音、今回の音は 0 から立ち上がる)。
    channels: Vec<Vec<f32>>,
    /// 予測した波形か (予測できず、直前の最終サンプルの 2 ms で代えたときは false)
    has_prediction: bool,
}

/// 直前の音から隙間を埋める予測を作る (moqt-js の `predict` と `fadeExpansionTail`)
///
/// `conceals` が true のときだけ [`expansion::expand_audio`] で続き音を作る。続き音が無い
/// ときは、直前の音の最終サンプルを `fade` サンプル並べた音を予測の代わりにする。どちらも
/// 先頭を [`smooth_splice_head`] で直前の音へ接続し、末尾 `fade` サンプルを 0 へ向けて
/// 減衰させる。
fn predict(
    previous: Option<&[Vec<f32>]>,
    channels: usize,
    sample_rate: u32,
    conceals: bool,
    fade: usize,
) -> Prediction {
    let Some(history) =
        previous.and_then(|previous| history_window(previous, channels, sample_rate))
    else {
        return Prediction {
            channels: Vec::new(),
            has_prediction: false,
        };
    };
    let mut expansion = Vec::new();
    if conceals {
        // 履歴の末尾 20 ms を解析の対象にする (moqt-js の `Math.round(sampleRate * 0.02)`)
        let current_length = rounded_samples(20_000, sample_rate)
            .unwrap_or(1)
            .max(1)
            .min(history[0].len());
        let current: Vec<&[f32]> = history
            .iter()
            .map(|channel| &channel[channel.len() - current_length..])
            .collect();
        // 履歴は有限であることを確かめてあるため、失敗するのはサンプルレートが 0 のときだけ
        // である。そのときも予測できない場合と同じ扱いにする
        expansion =
            expansion::expand_audio(&current, sample_rate, Some(&history)).unwrap_or_default();
    }
    let has_prediction = expansion.first().is_some_and(|channel| !channel.is_empty());
    if !has_prediction {
        // 予測できないときは、直前の値を短く 0 へ落とす接続にする (下の末尾の減衰で
        // 最終サンプルから 0 への直線になる)
        expansion = history
            .iter()
            .map(|channel| vec![channel[channel.len() - 1]; fade])
            .collect();
    }
    // 通常の周期予測は、自然な変化幅を超える段差があるときだけ直前の音へ接続する
    let expansion_slices: Vec<&[f32]> = expansion.iter().map(Vec::as_slice).collect();
    let mut expansion = smooth_splice_head(&history, &expansion_slices, sample_rate);
    fade_expansion_tail(&mut expansion, fade);
    Prediction {
        channels: expansion,
        has_prediction,
    }
}

/// 予測の末尾 `fade` サンプルを 0 へ向けて減衰させる (moqt-js の `fadeExpansionTail`)
///
/// 末尾から `remaining` 番目 (1 始まり) のサンプルに `remaining / fade` を掛ける。最後の
/// サンプルは `1 / fade` 倍になり、予測の直後 (0) へ段差なく繋がる。予測が `fade` より
/// 短いときは、全体を同じ重みで落とす。
fn fade_expansion_tail(expansion: &mut [Vec<f32>], fade: usize) {
    for samples in expansion.iter_mut() {
        let length = samples.len();
        for remaining in (1..=fade.min(length)).rev() {
            let index = length - remaining;
            samples[index] = (f64::from(samples[index]) * (remaining as f64 / fade as f64)) as f32;
        }
    }
}

/// 隙間を埋める音を作る
///
/// `previous` は直前の音のチャンネルごとの音声 (moqt-js の出力側補間の履歴に当たる直前の
/// 実音)、`current` はこれから鳴らす音のチャンネルごとの音声である。`current` の先頭は、
/// 予測のうち隙間の直後に当たる部分からのクロスフェード (予測が無い部分は 0 からの
/// 立ち上がり) で書き換える (そのため `&mut` で受け取る)。
///
/// 長さは `gap_us` をサンプル数へ四捨五入した長さ (1 サンプル以上) であり、返る
/// [`MaterializedGap::channels`] は `current` と同じ本数のチャンネルを持つ。隙間の音は
/// 先頭から予測で埋め、残りは無音にする。予測は `previous` があり、チャンネル数などの
/// 形式が合うときだけ作る。続き音を作るのは補間を要求した (`conceal_us` が正の) ときだけで
/// あり、それ以外は直前の音の最終サンプルから 0 へ 2 ms で落とす。
///
/// # 戻り値
///
/// 隙間の音と、補間できた長さ、予測で埋めたサンプル数、今回の音の先頭で書き換えたサンプル数。
/// `gap_us` が 0 以下、`sample_rate` が 0、`current` が空のときは、空の
/// [`MaterializedGap`] を返す (`current` も書き換えない)。
///
/// 隙間の音は `channels × samples` の大きさになるため、1 チャンネルあたり
/// [`AUDIO_GAP_MAX_SAMPLES`] sample、全チャンネル合計で
/// [`AUDIO_GAP_MAX_TOTAL_SAMPLES`] sample を超える隙間は作らない。その場合も空の
/// [`MaterializedGap`] を返し、`current` を書き換えない。
pub fn materialize(
    previous: Option<&[Vec<f32>]>,
    current: &mut [&mut [f32]],
    sample_rate: u32,
    gap_us: i64,
    conceal_us: i64,
) -> MaterializedGap {
    let Some(length) = gap_samples(gap_us, sample_rate) else {
        return MaterializedGap::default();
    };
    if current.is_empty() {
        return MaterializedGap::default();
    }
    let channels = current.len();
    // 隙間の音を確保する前に sample 数を上限で抑える。上限を超える隙間は作れない入力と
    // して扱い、予測の作成や Vec の確保を行わずに空を返す
    let total_samples = length.checked_mul(channels);
    if length > AUDIO_GAP_MAX_SAMPLES
        || total_samples.is_none_or(|total| total > AUDIO_GAP_MAX_TOTAL_SAMPLES)
    {
        return MaterializedGap::default();
    }
    let fade = fade_samples(sample_rate);
    // 補間しない要求 (conceal_us <= 0) のときは続き音を作らない
    let conceal_us = conceal_us.min(gap_us);
    let prediction = predict(previous, channels, sample_rate, conceal_us > 0, fade);

    // 隙間: 先頭から予測を写し、残りは無音にする
    let mut gap = MaterializedGap {
        channels: (0..channels).map(|_| vec![0.0f32; length]).collect(),
        ..MaterializedGap::default()
    };
    let filled = prediction
        .channels
        .first()
        .map_or(0, |channel| channel.len().min(length));
    for (destination, source) in gap.channels.iter_mut().zip(&prediction.channels) {
        destination[..filled].copy_from_slice(&source[..filled]);
    }
    if prediction.has_prediction && filled > 0 {
        gap.predicted_samples = filled;
        // 補間した長さは、要求した補間の長さを上限に記録する (スケジューラの契約を変えない)
        gap.concealed_us = samples_to_us(filled, sample_rate).min(conceal_us);
    }

    // 復帰: moqt-js の実音の描画と同じく、予測の [length, length + fade) と今回の音を
    // `realGain = 1 - mergeRemaining / fade` で混ぜる。予測の範囲外は 0 として混ぜるため、
    // 予測が隙間を覆いきれないときは 0 からの立ち上がりになる。今回の音が 2 ms より短い
    // ときは、その長さで混ぜ終える (次の音へ混ぜる途中の重みを持ち越せないため)
    for (index, channel) in current.iter_mut().enumerate() {
        let merge = fade.min(channel.len());
        let source = prediction
            .channels
            .get(index)
            .map_or(&[][..], Vec::as_slice);
        for (offset, sample) in channel.iter_mut().take(merge).enumerate() {
            let real_gain = 1.0 - (merge - offset) as f64 / merge as f64;
            let predicted = length
                .checked_add(offset)
                .and_then(|position| source.get(position))
                .map_or(0.0, |value| f64::from(*value));
            *sample = (f64::from(*sample) * real_gain + predicted * (1.0 - real_gain)) as f32;
        }
        gap.merged_head_samples = gap.merged_head_samples.max(merge);
    }

    gap
}
