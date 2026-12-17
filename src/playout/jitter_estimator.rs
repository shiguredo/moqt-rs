//! 音声の到着に繰り返し現れる一時的な遅着から、jitter buffer が吸収すべき遅れを求める
//!
//! 音声は 1 フレームの遅着がそのまま 1 回の補間 (可聴の乱れ) になる。映像と同じ
//! 「1 秒に 1 フレームの遅着を許す百分位」を直近 2 秒の窓へ掛けると、毎秒 1 回の遅着を
//! 設計として受け入れることになり、遅着が止まると 2 秒で忘れる。実会議の統計では、約 2 %
//! の音声フレームが 50〜65 ms 遅れて届く経路でこの状態になり、補間と時間圧縮を繰り返して
//! いた。
//!
//! そこで WebRTC NetEq の UnderrunOptimizer と同じ統計を使う。上流の移植ではなく、考え方の
//! 採用である。上流の方式は将来変わり得る。
//!
//! - 区間 (`AUDIO_JITTER_PEAK_INTERVAL_US`) ごとの遅れの最大値を 1 つの標本にする。
//!   フレーム単位の百分位は「遅着するフレームの割合」を決めるが、聞こえるのは
//!   「乱れる区間の割合」であるため、区間の最大値で数える
//! - 標本は区間が進むたびに `AUDIO_JITTER_FORGET_FACTOR` 倍へ減衰させる。重みの合計は
//!   約 59 区間 (約 30 秒) 分であり、毎秒 1 回の遅着も 10 秒に 1 回の遅着も同じ分布に残る
//! - 重み付きの `AUDIO_JITTER_QUANTILE` 分位を目標にする。重みの 5 % に満たない
//!   まれな停滞 (目安として 12 秒に 1 回より少ないもの) のために常時の待ちを増やさない
//! - 目標は `AUDIO_JITTER_STEP_US` の倍数へ切り上げる。分位そのものを目標にすると、
//!   定義上 5 % の区間は目標を超える。同じ大きさの遅着が並ぶ経路では、切り上げた分が
//!   その並びの幅を吸収する。目標が数 ms ずつ動いて再生位置を動かすことも防ぐ
//! - ただし分位が刻み 1 つ以下のときは切り上げず、1 ms 単位の値をそのまま使う。揺らぎが
//!   ほぼ無い経路の分位は 1〜2 ms であり、これを刻みへ切り上げると、低遅延の設定や
//!   先行量の大きい出力で待ちが約 9 ms 増える。この範囲の目標の動きは予約側の不感帯
//!   (5 ms 以上) の内側であり、再生位置を動かさない
//! - 下げるときは、分位が刻みの半分を下回るまで 1 つ上の刻みに留まる。分位は標本の値を
//!   飛び移るため、刻みの境界をまたぐ 2 つの値の間を往復すると、目標と再生位置
//!   (時間圧縮と時間伸長) も往復する。上げる向きは待たない
//!
//! 上流と違う点は次のとおりである。
//!
//! - 遅れは、直前と当該の 2 区間の最小値から測る (上流は直近 2 秒の最小値)。一時的な
//!   遅着は、遅れた音の後に溜まった音がまとめて届き、同じ区間の中で元の水準へ戻る。
//!   経路の遅れの水準が上がったまま戻らない場合と、TIMESTAMP の段差 (実測では到着が
//!   乱れないまま 445 ms ずれた) では、区間の最小値も一緒に上がるため、標本は多くても
//!   2 つしか大きくならない。水準の変化は基準の遅れが吸収するものであり、ここで覚えると、
//!   その大きさの待ちを約 30 秒持ち続け、映像も同じだけ遅らせてしまう
//! - 記録が約 30 秒分に満たない間は、足りない分を遅れ 0 の標本として数える。分位を
//!   動かすには常に重みの 5 % (新しい標本で 3〜4 つ) が必要になり、起動直後の 1 回の
//!   停滞や、上の 2 つの標本だけで目標が跳ねない
//! - 直近 4 秒で 3 区間に現れた遅着は、減衰で分位にわずかに届かなくても覆う。逆に通常の
//!   出力が 32 秒分続いて一度も現れない大きさは、古い経路の遅れとして忘れる
//!
//! ブラウザ API に依存せず、時刻は引数で受ける。単位はマイクロ秒である。

use alloc::vec::Vec;
use core::cmp::Reverse;

/// 遅れの最大値を 1 つの標本にまとめる区間 (マイクロ秒)
pub const AUDIO_JITTER_PEAK_INTERVAL_US: i64 = 500_000;

/// 区間が 1 つ進むたびに過去の標本へ掛ける重み
///
/// 約 59 区間 (約 30 秒) の記憶になる。
pub const AUDIO_JITTER_FORGET_FACTOR: f64 = 0.983;

/// 目標にする、区間の最大値の重み付き分位
pub const AUDIO_JITTER_QUANTILE: f64 = 0.95;

/// 目標を切り上げる刻み (マイクロ秒)
///
/// 分位がこの値以下のときは切り上げず、1 ms 単位で使う。
pub const AUDIO_JITTER_STEP_US: i64 = 10_000;

/// 減衰が釣り合ったときの重みの合計
///
/// 記録がこれに満たない分は遅れ 0 として数える。
const FULL_WEIGHT: f64 = 1.0 / (1.0 - AUDIO_JITTER_FORGET_FACTOR);

/// 重みがこれを下回った標本は分位へ影響しないため捨てる (約 270 区間後)
const MIN_PEAK_WEIGHT: f64 = 0.01;

/// 直近の繰り返しと、経路が改善したことを確認する有効区間数
const REPEAT_INTERVALS: usize = 4_000 / 500;
const RECOVERY_INTERVALS: usize = 32_000 / 500;

/// 確定した区間の最大の遅れ
#[derive(Debug, Clone, Copy)]
struct Peak {
    /// 区間の最大の遅れ (マイクロ秒)
    jitter_us: i64,
    /// 分位での重み。確定した直後が 1 で、区間が進むたびに減衰する
    weight: f64,
}

/// 進行中の区間
#[derive(Debug, Clone, Copy)]
struct OpenInterval {
    /// 区間の始まり (マイクロ秒)
    started_at_us: i64,
    /// 区間に届いたすべての出力の「復号の出力の時刻 - TIMESTAMP」の最小値 (マイクロ秒)
    min_offset_us: i64,
    /// 通常の周期で届いた出力の同じ値の最大値 (マイクロ秒)。まだ無ければ `None`
    max_offset_us: Option<i64>,
}

/// 繰り返す一時的な遅着から、音声の jitter buffer が吸収すべき遅れを求める
///
/// 復号の出力を [`AudioJitterEstimator::observe`] で記録し、[`AudioJitterEstimator::target_us`]
/// で吸収すべき遅れを読む。時刻は呼び出し側が渡し、時計も I/O も扱わない。
#[derive(Debug)]
pub struct AudioJitterEstimator {
    /// 学習する遅れの上限 (マイクロ秒)
    max_jitter_us: i64,
    /// 確定した区間の標本 (古い順)
    peaks: Vec<Peak>,
    /// 進行中の区間が加わる前に、直近の確定済みの分布を一度だけ評価した値 (マイクロ秒)
    closed_quantile_us: i64,
    /// 直近で繰り返した遅着の大きさ (マイクロ秒)
    repeated_us: i64,
    /// 直近で 2 番目に大きい遅れ (マイクロ秒)
    second_largest_us: i64,
    /// 進行中の区間
    open: Option<OpenInterval>,
    /// 直前の区間の最小値 (マイクロ秒)。区間が連続していなければ `None`
    previous_min_offset_us: Option<i64>,
    /// 直前に返した目標 (マイクロ秒)。下げる向きの往復を防ぐために持つ
    last_target_us: Option<i64>,
}

impl AudioJitterEstimator {
    /// 学習する遅れの上限 (マイクロ秒) を指定して作る
    ///
    /// 上限を超える遅れは再生遅延では吸収できないため、分布へ入れない。
    pub fn new(max_jitter_us: i64) -> Self {
        Self {
            max_jitter_us,
            peaks: Vec::new(),
            closed_quantile_us: 0,
            repeated_us: 0,
            second_largest_us: 0,
            open: None,
            previous_min_offset_us: None,
            last_target_us: None,
        }
    }

    /// 復号出力を 1 つ記録する
    ///
    /// 水準 (区間の最小値) はすべての出力から求める。停滞の後にまとめて届いた後続が、
    /// 元の水準へ戻ったことを示すためである。遅れの最大値は `regular` の出力だけから
    /// 求める。停滞の後は最初に届いた出力が最も遅れているため、それだけで停滞の長さを
    /// 学習できる。追いつき中の古い出力は遅着ではないため、最大値に使わない。
    ///
    /// `at_us` は復号の出力の時刻、`offset_us` は「復号の出力の時刻 - TIMESTAMP」である。
    /// `regular` は通常の周期で届いた出力か (まとめて届いた後続と追いつき中は `false`)。
    pub fn observe(&mut self, at_us: i64, offset_us: i64, regular: bool) {
        if let Some(open) = self.open {
            if at_us < open.started_at_us {
                // 時計が戻った。進行中の区間は長さを決められないため、確定させずに取り直す
                self.open = None;
                self.previous_min_offset_us = None;
            } else if at_us - open.started_at_us >= AUDIO_JITTER_PEAK_INTERVAL_US {
                self.close(open);
                // 区間 1 つ分より長く何も届かなかった。古い水準を次の区間の起点にしない
                self.previous_min_offset_us =
                    if at_us - open.started_at_us >= 2 * AUDIO_JITTER_PEAK_INTERVAL_US {
                        None
                    } else {
                        Some(open.min_offset_us)
                    };
            }
        }
        let open = self.open.get_or_insert(OpenInterval {
            started_at_us: at_us,
            min_offset_us: offset_us,
            max_offset_us: None,
        });
        open.min_offset_us = open.min_offset_us.min(offset_us);
        if regular {
            open.max_offset_us = Some(
                open.max_offset_us
                    .map_or(offset_us, |max| max.max(offset_us)),
            );
        }
    }

    /// 吸収すべき遅れ (マイクロ秒)。まだ何も記録していなければ `None`
    ///
    /// 進行中の区間は、確定した分布の分位を上げる場合だけ含める。区間の始めは最大値が
    /// まだ小さく、そのまま含めると区間のたびに目標が下がって戻る。上げる向きは待たない:
    /// 遅着は届いた時点で予約に穴を作っており、その音から深さを取り直せる。
    pub fn target_us(&mut self) -> Option<i64> {
        let open_jitter_us = self.open.as_ref().and_then(|open| self.jitter_of(open));
        if self.peaks.is_empty() && open_jitter_us.is_none() {
            return None;
        }
        let mut quantile_us = self.closed_quantile_us;
        if let Some(open_jitter_us) = open_jitter_us
            && open_jitter_us > quantile_us
        {
            let mut samples = self.peaks.clone();
            samples.push(Peak {
                jitter_us: open_jitter_us,
                weight: 1.0,
            });
            quantile_us = weighted_quantile(&samples, AUDIO_JITTER_QUANTILE);
        }
        // 水準の段差が作る大きな標本は最大 2 つ。3 つ目を受けて初めて、3 つに共通する
        // 遅れまで広げる。進行中の標本が小さい間は確定済みの目標を維持する。
        quantile_us = quantile_us
            .max(self.repeated_us)
            .max(self.second_largest_us.min(open_jitter_us.unwrap_or(0)));
        let stepped_us = quantile_us.saturating_add(AUDIO_JITTER_STEP_US - 1)
            / AUDIO_JITTER_STEP_US
            * AUDIO_JITTER_STEP_US;
        // 刻み 1 つ以下の揺らぎへ、刻み 1 つ分の待ちを足さない
        let mut target_us = if quantile_us <= AUDIO_JITTER_STEP_US {
            quantile_us.saturating_add(999) / 1_000 * 1_000
        } else {
            stepped_us
        };
        if let Some(last) = self.last_target_us
            && last > AUDIO_JITTER_STEP_US
            && stepped_us < last
            && stepped_us > 0
            && quantile_us > stepped_us - AUDIO_JITTER_STEP_US / 2
        {
            // 刻みを超える目標から下げるとき、刻みの上半分にいる間は 1 つ上に留まる。2 つ以上
            // 離れていれば、その手前までは下げる。遅れが全く無い (分位が 0 の) ときは、留まる
            // 理由が無いため 0 まで下げる
            target_us = last.min(stepped_us + AUDIO_JITTER_STEP_US);
        }
        self.last_target_us = Some(target_us);
        Some(target_us)
    }

    /// 記録をすべて消す (基準の取り直し、購読のやり直し)
    pub fn reset(&mut self) {
        self.peaks.clear();
        self.closed_quantile_us = 0;
        self.repeated_us = 0;
        self.second_largest_us = 0;
        self.open = None;
        self.previous_min_offset_us = None;
        self.last_target_us = None;
    }

    /// 区間の最大の遅れ (マイクロ秒)
    ///
    /// 通常の周期の出力がまだ無いか、吸収できない大きさなら `None`。直前の区間の最小値も
    /// 起点に含める。遅着が区間の境界をまたいでも、遅れる前の水準から測るためである。
    fn jitter_of(&self, interval: &OpenInterval) -> Option<i64> {
        let max_offset_us = interval.max_offset_us?;
        let baseline_us = interval.min_offset_us.min(
            self.previous_min_offset_us
                .unwrap_or(interval.min_offset_us),
        );
        let jitter_us = max_offset_us - baseline_us;
        (jitter_us <= self.max_jitter_us).then_some(jitter_us)
    }

    /// 進行中の区間を確定し、それより古い標本を減衰させる
    fn close(&mut self, open: OpenInterval) {
        let jitter_us = self.jitter_of(&open);
        self.open = None;
        // 通常の周期の出力が無かった区間は、遅着があったとも無かったとも言えない
        let Some(jitter_us) = jitter_us else {
            return;
        };
        for peak in &mut self.peaks {
            peak.weight *= AUDIO_JITTER_FORGET_FACTOR;
        }
        while self
            .peaks
            .first()
            .is_some_and(|peak| peak.weight < MIN_PEAK_WEIGHT)
        {
            self.peaks.remove(0);
        }
        self.peaks.push(Peak {
            jitter_us,
            weight: 1.0,
        });

        // 減衰だけでは、すべての区間で遅れていた経路が改善しても約 90 秒待たされる。
        // 分位の結果だけを制限すると単発の遅着で古い分布が復活するため、標本自体を抑える。
        // 10 秒おきの遅着など、続いている遅れの重みはそのまま残す。
        let first_recent = self.peaks.len().saturating_sub(RECOVERY_INTERVALS);
        if first_recent > 0 {
            let recent_max_us = self.peaks[first_recent..]
                .iter()
                .map(|peak| peak.jitter_us)
                .max()
                .unwrap_or(0);
            for peak in &mut self.peaks[..first_recent] {
                peak.jitter_us = peak.jitter_us.min(recent_max_us);
            }
        }
        self.closed_quantile_us = weighted_quantile(&self.peaks, AUDIO_JITTER_QUANTILE);
        let recent_start = self.peaks.len().saturating_sub(REPEAT_INTERVALS);
        let recent: Vec<i64> = self.peaks[recent_start..]
            .iter()
            .map(|peak| peak.jitter_us)
            .collect();
        let mut sorted_recent = recent.clone();
        sorted_recent.sort_by_key(|peak| Reverse(*peak));
        self.repeated_us = sorted_recent.get(2).copied().unwrap_or(0);
        // JS の `recent.slice(1 - REPEAT_INTERVALS)` と同じく、8 区間揃っているときだけ
        // 最も古い 1 区間を除く。8 区間未満ではすべてを対象にする。
        let skip = usize::from(recent.len() == REPEAT_INTERVALS);
        let mut tail = recent[skip..].to_vec();
        tail.sort_by_key(|peak| Reverse(*peak));
        self.second_largest_us = tail.get(1).copied().unwrap_or(0);
    }
}

/// 重み付きの分位 (nearest-rank 法)
///
/// 重みの合計が `FULL_WEIGHT` に満たない分は、遅れ 0 の標本として先に数える。小さい方から
/// 重みを足し、合計の `ratio` に達した最初の値を返す。
fn weighted_quantile(samples: &[Peak], ratio: f64) -> i64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by_key(|peak| peak.jitter_us);
    let recorded: f64 = sorted.iter().map(|sample| sample.weight).sum();
    let total = recorded.max(FULL_WEIGHT);
    // 浮動小数点の誤差で、最後の標本まで足しても閾値に届かないことを避ける
    let threshold = total * ratio - total * 1e-12;
    let mut accumulated = total - recorded;
    if accumulated >= threshold {
        return 0;
    }
    for sample in &sorted {
        accumulated += sample.weight;
        if accumulated >= threshold {
            return sample.jitter_us;
        }
    }
    sorted.last().map(|sample| sample.jitter_us).unwrap_or(0)
}
