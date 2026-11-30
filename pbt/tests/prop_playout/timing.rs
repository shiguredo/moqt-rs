//! 音声の再生の観測値のプロパティテスト
//!
//! 任意の記録列 (鳴らすと決めた音・差し込みとその応答・鳴らさなかった音・再生の停止・
//! 停止台帳の問い合わせ・予約残の保持と読み出し・台帳の破棄・リセット) に対して、観測値が
//! 仕様をそのまま書いたモデルと一致することを検証する。分布は直近の窓の中の値だけから求め、
//! 窓の外の記録は分布から落とすが累積には残す。停止台帳は到着や記録の時刻ではなく出力が
//! 鳴らした位置で刈り、戻った位置では刈らない。差し込みは受理が分かるまで台帳へ入れず、
//! 予約 ID で応答と対応づける。累積は減らず、直近の一覧は上限を超えず、リセットで初期状態へ
//! 戻る。分岐ごとに到達を数え、検証が空振りしていないことも確かめる。

use std::cell::Cell;

use pbt::common::test_runner;
use shiguredo_moqt::playout::scheduler::{AudioPlayoutBasis, AudioPlayoutPlay};
use shiguredo_moqt::playout::timing::{
    AUDIO_PLAYOUT_TIMING_WINDOW_US, AudioMissEvent, AudioMissReason, AudioMissTotal,
    AudioMissTotals, AudioPendingCapture, AudioPlayoutGap, AudioPlayoutMiss,
    AudioPlayoutTimingSnapshot, AudioPlayoutTimingStats, MAX_RECENT_AUDIO_MISSES, TimingSummary,
};

/// 記録列の操作。重みは [`OP_WEIGHTS`] と対応する
const OP_PLAY: usize = 0;
const OP_MISS: usize = 1;
const OP_STOPPED: usize = 2;
const OP_RESET: usize = 3;
const OP_BURST: usize = 4;
const OP_REPAIR_SCHEDULED: usize = 5;
const OP_REPAIR_RESULT: usize = 6;
const OP_PENDING: usize = 7;
const OP_CAPTURE: usize = 8;
const OP_READ_CAPTURE: usize = 9;
const OP_CLEAR_RESERVATIONS: usize = 10;
const OP_DISCARD_REPAIRS: usize = 11;

/// 操作の重み。リセットと台帳の破棄は稀に選び、直近の一覧の上限に届くまとまった記録も選ぶ
const OP_WEIGHTS: [u32; 12] = [5, 2, 2, 1, 1, 4, 5, 2, 2, 3, 1, 1];

/// まとめて記録する鳴らさなかった音の数
///
/// 1 ステップずつでは直近の一覧の上限 ([`MAX_RECENT_AUDIO_MISSES`]) に届かないため、
/// 上限を超えて古い方から捨てる分岐へ届く数にする。
const BURST_MISSES: usize = MAX_RECENT_AUDIO_MISSES + 3;

/// 差し込みの予約 ID の上限
///
/// 小さくして、応答を待っている間の同じ ID の送り直しと、応答を待っていない ID への応答を
/// 作る。
const MAX_REPAIR_ID: usize = 2;

/// 理由ごとの累積を並べる順 (公開 API の並びに合わせる)
const REASONS: [AudioMissReason; 5] = [
    AudioMissReason::Backlog,
    AudioMissReason::StaleMedia,
    AudioMissReason::CatchUp,
    AudioMissReason::Error,
    AudioMissReason::Stopped,
];

/// 理由の並びの中の位置
fn reason_index(reason: AudioMissReason) -> usize {
    match reason {
        AudioMissReason::Backlog => 0,
        AudioMissReason::StaleMedia => 1,
        AudioMissReason::CatchUp => 2,
        AudioMissReason::Error => 3,
        AudioMissReason::Stopped => 4,
    }
}

/// 鳴らさなかった音 1 件の記録 (直近の一覧の照合用)
#[derive(Debug, Clone, Copy)]
struct MissRecord {
    at_us: i64,
    reason: AudioMissReason,
    duration_us: i64,
    slack_us: Option<i64>,
}

/// 停止台帳の区間 (出力の軸のマイクロ秒)
#[derive(Debug, Clone, Copy)]
struct Interval {
    start_us: i64,
    end_us: i64,
}

impl Interval {
    /// `position_us` まで鳴った時点で、まだ鳴っていない長さ
    fn remaining_us(self, position_us: i64) -> i64 {
        (self.end_us - self.start_us.max(position_us)).max(0)
    }
}

/// 差し込みの状態 (moqt-js の `PendingAudioRepair.state` と同じ 3 つ)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairState {
    Awaiting,
    Accepted,
    Stopped,
}

/// 記録した差し込み 1 件
#[derive(Debug, Clone, Copy)]
struct Repair {
    id: u64,
    interval: Interval,
    duration_us: i64,
    state: RepairState,
}

/// モデル側の保持した予約残 (moqt-js の `capturePendingMs` が閉じ込める値と同じ)
struct ModelCapture {
    position_us: i64,
    confirmed_us: i64,
    /// 保持した時点で応答を待っていた差し込み ([`TimingModel::repair_records`] の位置)
    repairs: Vec<usize>,
}

/// 記録列から期待される観測値
///
/// 仕様 (窓の外の記録は分布から落とす、累積は理由ごとに数える、直近の一覧は上限を超えたら
/// 古い方から捨てる、停止台帳は出力の位置で刈る、差し込みは受理されてから台帳へ入れる) を
/// そのまま書き、実装とは独立に期待値を求める。記録の数は台帳の上限に届かないため、上限は
/// 書かない。
struct TimingModel {
    /// 分布を求める直近の窓 (マイクロ秒)
    window_us: i64,
    /// 鳴らすと決めた音 (差し込みを含む、古い順)
    plays: Vec<AudioPlayoutPlay>,
    /// 鳴らさなかった音 (古い順)
    misses: Vec<MissRecord>,
    /// 停止台帳
    pending: Vec<Interval>,
    /// 台帳を刈った最も進んだ出力位置
    pruned_position_us: Option<i64>,
    /// 記録した差し込みのすべて (応答を待つ一覧と保持した予約残が位置で指す。保持した
    /// 予約残が後から状態を読むため、reset でも消さない)
    repair_records: Vec<Repair>,
    /// 応答を待つ差し込み (記録した順、`repair_records` の位置)
    awaiting: Vec<usize>,
    /// 理由ごとの累積 (REASONS の並び)
    totals: [AudioMissTotal; 5],
    played_frames: u64,
    played_us: i64,
    repair_scheduled_frames: u64,
    repair_rejected_frames: u64,
    repair_rejected_us: i64,
    arrival_planned_frames: u64,
    missed_frames: u64,
    missed_us: i64,
    /// 予定を過ぎて届いた (余裕が負の) 記録がある
    negative_slack: bool,
}

/// 分岐ごとの到達を数えるゲート
///
/// 検証が空振りしていないことを確かめるために使う。1 つでも false のままなら、生成器が
/// その分岐へ到達していない。
#[derive(Default)]
struct Gates {
    /// 時間軸の計画で鳴らした音
    timestamp_basis: Cell<bool>,
    /// 到着基準の計画で鳴らした音
    arrival_basis: Cell<bool>,
    /// 余裕の分かる鳴らさなかった音
    miss_slack_known: Cell<bool>,
    /// 余裕の分からない鳴らさなかった音
    miss_slack_unknown: Cell<bool>,
    /// 予定を過ぎて届いた (余裕が負の) 記録
    negative_slack: Cell<bool>,
    /// 残りの長さを数えた停止
    stopped_counted: Cell<bool>,
    /// 数える音の無かった停止
    stopped_not_counted: Cell<bool>,
    /// 記録の時刻は区間の終端を過ぎているが、出力がまだ鳴らしていない区間を数えた停止
    stopped_while_output_stalled: Cell<bool>,
    /// 刈った位置より戻った出力位置 (刈らない)
    position_went_back: Cell<bool>,
    /// 刈った位置より前に鳴り終わるため、台帳へ追加しなかった区間
    append_ignored: Cell<bool>,
    /// 受理されて台帳へ入った差し込み
    repair_accepted: Cell<bool>,
    /// 拒否された差し込み
    repair_rejected: Cell<bool>,
    /// 停止の後に届いたため、台帳へ戻さなかった受理
    repair_accepted_after_stop: Cell<bool>,
    /// 停止の後に届いた拒否
    repair_rejected_after_stop: Cell<bool>,
    /// 応答を待っていない ID への応答
    repair_result_unknown: Cell<bool>,
    /// 応答を待っている間の同じ ID の送り直し
    repair_replaced: Cell<bool>,
    /// 同じ長さの別の差し込みが応答を待っている間の応答
    repair_same_length_result: Cell<bool>,
    /// 保持した後に受理が分かった差し込みを足した予約残
    capture_counted_accepted: Cell<bool>,
    /// 保持した後に停止した差し込みを足さなかった予約残
    capture_skipped_stopped: Cell<bool>,
    /// 残りのある台帳の問い合わせ
    pending_nonzero: Cell<bool>,
    /// 区間のある台帳の破棄
    cleared_with_pending: Cell<bool>,
    /// 応答を待つ差し込みのある破棄
    discarded_with_awaiting: Cell<bool>,
    /// 窓の中に値のある分布
    window_values: Cell<bool>,
    /// 窓の外へ落とした値のある分布
    pruned_values: Cell<bool>,
    /// 記録はあるが窓の中に値が無い分布
    empty_window_with_records: Cell<bool>,
    /// 直近の一覧が上限に届いた
    recent_limit: Cell<bool>,
    /// 5 つの理由すべてを数えた
    all_reasons: Cell<bool>,
}

impl TimingModel {
    /// 何も記録していない状態で作る
    fn new(window_us: i64) -> Self {
        Self {
            window_us,
            plays: Vec::new(),
            misses: Vec::new(),
            pending: Vec::new(),
            pruned_position_us: None,
            repair_records: Vec::new(),
            awaiting: Vec::new(),
            totals: [AudioMissTotal::default(); 5],
            played_frames: 0,
            played_us: 0,
            repair_scheduled_frames: 0,
            repair_rejected_frames: 0,
            repair_rejected_us: 0,
            arrival_planned_frames: 0,
            missed_frames: 0,
            missed_us: 0,
            negative_slack: false,
        }
    }

    /// 鳴らすと決めた音の予定と長さを数える (通常の音と差し込みで共通)
    fn record_plan(&mut self, play: AudioPlayoutPlay) {
        self.played_frames += 1;
        self.played_us += play.played_us.max(0);
        if play.basis == AudioPlayoutBasis::Arrival {
            self.arrival_planned_frames += 1;
        }
        if play
            .target_start_us
            .is_some_and(|target_us| target_us < play.arrival_us)
        {
            self.negative_slack = true;
        }
        self.plays.push(play);
    }

    /// 出力が `position_us` まで鳴らした時点で、鳴り終わった区間を落とす
    fn prune(&mut self, gates: &Gates, position_us: i64) {
        if self
            .pruned_position_us
            .is_some_and(|pruned_us| position_us <= pruned_us)
        {
            if self
                .pruned_position_us
                .is_some_and(|pruned_us| position_us < pruned_us)
            {
                gates.position_went_back.set(true);
            }
            return;
        }
        self.pruned_position_us = Some(position_us);
        self.pending
            .retain(|interval| interval.end_us > position_us);
    }

    /// 台帳へ区間を追加する (刈った位置より前に鳴り終わる区間は追加しない)
    fn append(&mut self, gates: &Gates, interval: Interval) {
        if self
            .pruned_position_us
            .is_some_and(|pruned_us| interval.end_us <= pruned_us)
        {
            gates.append_ignored.set(true);
            return;
        }
        self.pending.push(interval);
    }

    /// 鳴らすと決めた音を記録する
    fn record_play(&mut self, gates: &Gates, play: AudioPlayoutPlay, position_us: i64) {
        self.record_plan(play);
        self.prune(gates, position_us);
        self.append(
            gates,
            Interval {
                start_us: play.start_at_us,
                end_us: play.start_at_us + play.played_us.max(0),
            },
        );
    }

    /// 差し込みを送ったことを記録する
    fn record_repair_scheduled(
        &mut self,
        gates: &Gates,
        id: u64,
        play: AudioPlayoutPlay,
        position_us: i64,
    ) {
        self.repair_scheduled_frames += 1;
        self.record_plan(play);
        self.prune(gates, position_us);
        let duration_us = play.played_us.max(0);
        let index = self.repair_records.len();
        self.repair_records.push(Repair {
            id,
            interval: Interval {
                start_us: play.start_at_us,
                end_us: play.start_at_us + duration_us,
            },
            duration_us,
            state: RepairState::Awaiting,
        });
        // 応答を待っている同じ ID は、記録した順の位置を保ったまま置き換える
        match self
            .awaiting
            .iter_mut()
            .find(|awaiting| self.repair_records[**awaiting].id == id)
        {
            Some(awaiting) => {
                *awaiting = index;
                gates.repair_replaced.set(true);
            }
            None => self.awaiting.push(index),
        }
    }

    /// 差し込みへの応答を記録する
    fn record_repair_result(&mut self, gates: &Gates, id: u64, accepted: bool) {
        let Some(position) = self
            .awaiting
            .iter()
            .position(|index| self.repair_records[*index].id == id)
        else {
            gates.repair_result_unknown.set(true);
            return;
        };
        let index = self.awaiting.remove(position);
        let repair = self.repair_records[index];
        if self
            .awaiting
            .iter()
            .any(|other| self.repair_records[*other].duration_us == repair.duration_us)
        {
            gates.repair_same_length_result.set(true);
        }
        if !accepted {
            if repair.state == RepairState::Stopped {
                gates.repair_rejected_after_stop.set(true);
            }
            gates.repair_rejected.set(true);
            self.repair_rejected_frames += 1;
            self.repair_rejected_us += repair.duration_us;
            return;
        }
        if repair.state != RepairState::Awaiting {
            gates.repair_accepted_after_stop.set(true);
            return;
        }
        gates.repair_accepted.set(true);
        self.repair_records[index].state = RepairState::Accepted;
        self.append(gates, repair.interval);
    }

    /// 鳴らさなかった音を記録する (台帳は刈らない)
    fn record_miss(&mut self, miss: AudioPlayoutMiss) {
        let slack_us = match (miss.target_us, miss.arrival_us) {
            (Some(target_us), Some(arrival_us)) => Some(target_us - arrival_us),
            _ => None,
        };
        self.add_miss(miss.at_us, miss.reason, miss.duration_us, slack_us);
    }

    /// 鳴らさずに再生を止めた分を記録する
    fn record_stopped(&mut self, gates: &Gates, at_us: i64, position_us: i64) {
        self.prune(gates, position_us);
        let pending = std::mem::take(&mut self.pending);
        let mut counted = false;
        for interval in pending {
            let remaining_us = interval.remaining_us(position_us);
            if remaining_us <= 0 {
                continue;
            }
            counted = true;
            if interval.end_us <= at_us {
                gates.stopped_while_output_stalled.set(true);
            }
            self.add_miss(at_us, AudioMissReason::Stopped, remaining_us, None);
        }
        if counted {
            gates.stopped_counted.set(true);
        } else {
            gates.stopped_not_counted.set(true);
        }
        for index in &self.awaiting {
            self.repair_records[*index].state = RepairState::Stopped;
        }
    }

    /// 台帳のまだ鳴り終わっていない長さ
    fn pending_us(&mut self, gates: &Gates, position_us: i64) -> i64 {
        self.prune(gates, position_us);
        self.pending
            .iter()
            .map(|interval| interval.remaining_us(position_us))
            .sum()
    }

    /// 台帳で最後に鳴り終わる位置
    fn pending_end_us(&mut self, gates: &Gates, position_us: i64) -> Option<i64> {
        self.prune(gates, position_us);
        self.pending.iter().map(|interval| interval.end_us).max()
    }

    /// 予約残を保持する
    fn capture(&mut self, gates: &Gates, position_us: i64) -> ModelCapture {
        let confirmed_us = self.pending_us(gates, position_us);
        let repairs = self
            .awaiting
            .iter()
            .copied()
            .filter(|index| self.repair_records[*index].state == RepairState::Awaiting)
            .collect();
        ModelCapture {
            position_us,
            confirmed_us,
            repairs,
        }
    }

    /// 保持した予約残を読む (保持した後に受理が分かった差し込みを、保持した位置で足す)
    fn captured_pending_us(&self, gates: &Gates, capture: &ModelCapture) -> i64 {
        let mut total_us = capture.confirmed_us;
        for index in &capture.repairs {
            let repair = self.repair_records[*index];
            match repair.state {
                RepairState::Accepted => {
                    let remaining_us = repair.interval.remaining_us(capture.position_us);
                    if remaining_us > 0 {
                        gates.capture_counted_accepted.set(true);
                    }
                    total_us += remaining_us;
                }
                RepairState::Stopped => gates.capture_skipped_stopped.set(true),
                RepairState::Awaiting => {}
            }
        }
        total_us
    }

    /// 応答を待っている差し込みがあるか (停止した差し込みは含まない)
    fn has_unconfirmed_repairs(&self) -> bool {
        self.awaiting
            .iter()
            .any(|index| self.repair_records[*index].state == RepairState::Awaiting)
    }

    /// 台帳を出力の座標ごと捨てる
    fn clear_reservations(&mut self, gates: &Gates) {
        if !self.pending.is_empty() {
            gates.cleared_with_pending.set(true);
        }
        self.pending.clear();
        self.pruned_position_us = None;
        self.discard_repairs(gates);
    }

    /// 応答を待つ差し込みを捨てる (保持した予約残からは、受理されないまま見える)
    fn discard_repairs(&mut self, gates: &Gates) {
        if !self.awaiting.is_empty() {
            gates.discarded_with_awaiting.set(true);
        }
        self.awaiting.clear();
    }

    /// 記録をすべて捨てる (保持した予約残が指す差し込みの本体は残す)
    fn reset(&mut self, gates: &Gates) {
        self.plays.clear();
        self.misses.clear();
        self.clear_reservations(gates);
        self.totals = [AudioMissTotal::default(); 5];
        self.played_frames = 0;
        self.played_us = 0;
        self.repair_scheduled_frames = 0;
        self.repair_rejected_frames = 0;
        self.repair_rejected_us = 0;
        self.arrival_planned_frames = 0;
        self.missed_frames = 0;
        self.missed_us = 0;
        self.negative_slack = false;
    }

    /// 鳴らさなかった 1 件を累積と直近の一覧へ加える
    fn add_miss(
        &mut self,
        at_us: i64,
        reason: AudioMissReason,
        duration_us: i64,
        slack_us: Option<i64>,
    ) {
        let duration_us = duration_us.max(0);
        self.missed_frames += 1;
        self.missed_us += duration_us;
        let total = &mut self.totals[reason_index(reason)];
        total.count += 1;
        total.duration_us += duration_us;
        if slack_us.is_some_and(|slack_us| slack_us < 0) {
            self.negative_slack = true;
        }
        self.misses.push(MissRecord {
            at_us,
            reason,
            duration_us,
            slack_us,
        });
    }

    /// 公開 API の並びの理由別累積
    fn totals_snapshot(&self) -> AudioMissTotals {
        AudioMissTotals {
            backlog: self.totals[reason_index(AudioMissReason::Backlog)],
            stale_media: self.totals[reason_index(AudioMissReason::StaleMedia)],
            catch_up: self.totals[reason_index(AudioMissReason::CatchUp)],
            error: self.totals[reason_index(AudioMissReason::Error)],
            stopped: self.totals[reason_index(AudioMissReason::Stopped)],
        }
    }

    /// 直近の一覧に残るはずの記録 (古い順、最大 `MAX_RECENT_AUDIO_MISSES` 件)
    fn recent_misses(&self) -> Vec<AudioMissEvent> {
        let start = self.misses.len().saturating_sub(MAX_RECENT_AUDIO_MISSES);
        self.misses[start..]
            .iter()
            .map(|miss| AudioMissEvent {
                at_us: miss.at_us,
                reason: miss.reason,
                duration_us: miss.duration_us,
                slack_us: miss.slack_us,
            })
            .collect()
    }

    /// 到着から鳴り始めるまでの時間の列 (記録の時刻, 値)。古い順
    fn start_delay_series(&self) -> Vec<(i64, i64)> {
        self.plays
            .iter()
            .map(|play| (play.arrival_us, play.start_at_us - play.arrival_us))
            .collect()
    }

    /// 予定に対する余裕の列 (記録の時刻, 値)。予定の無い音は入れない
    fn slack_series(&self) -> Vec<(i64, i64)> {
        self.plays
            .iter()
            .filter_map(|play| {
                play.target_start_us
                    .map(|target_us| (play.arrival_us, target_us - play.arrival_us))
            })
            .collect()
    }

    /// 予定からどれだけ過ぎて鳴るかの列 (記録の時刻, 値)。予定の無い音は入れない。
    /// 前の音の終わりへ揃えるスナップで予定より早く鳴ることがあるため、0 で丸める
    fn lateness_series(&self) -> Vec<(i64, i64)> {
        self.plays
            .iter()
            .filter_map(|play| {
                play.target_start_us
                    .map(|target_us| (play.arrival_us, (play.start_at_us - target_us).max(0)))
            })
            .collect()
    }
}

/// nearest-rank 法 (昇順に並べて `ceil(p * n)` 番目) で分布を要約する
///
/// 期待値は実装とは別に、仕様をそのまま書いて求める。
fn nearest_rank_summary(values: &[i64]) -> Option<TimingSummary> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let index = |numerator: usize, denominator: usize| {
        (sorted.len() * numerator).div_ceil(denominator).max(1) - 1
    };
    Some(TimingSummary {
        p50: sorted[index(1, 2)],
        p95: sorted[index(19, 20)],
        max: sorted[index(1, 1)],
    })
}

/// 分布が窓の中の値だけから求めた要約と一致し、値域の順序を守ることを確かめる
///
/// `min_at_us` 以降の値を窓の中とみなす。戻り値は (窓の中の値の数, 窓の外の値の数)。
fn check_distribution(
    summary: &Option<TimingSummary>,
    series: &[(i64, i64)],
    min_at_us: i64,
    label: &str,
) -> (usize, usize) {
    let values: Vec<i64> = series
        .iter()
        .filter(|(at_us, _)| *at_us >= min_at_us)
        .map(|(_, value_us)| *value_us)
        .collect();
    let expected = nearest_rank_summary(&values);
    assert_eq!(
        summary, &expected,
        "{label}: 窓の中の値の要約と一致しない: min_at_us={min_at_us}"
    );
    if let Some(summary) = summary {
        // 分布の値域: 窓の中の値の範囲に収まり、p50 <= p95 <= max であること
        let min_value = values.iter().min().copied().expect("窓の中に値がある");
        let max_value = values.iter().max().copied().expect("窓の中に値がある");
        assert!(
            min_value <= summary.p50
                && summary.p50 <= summary.p95
                && summary.p95 <= summary.max
                && summary.max <= max_value,
            "{label}: 分布の値域が崩れた: {summary:?} values=[{min_value}, {max_value}]"
        );
    }
    (values.len(), series.len() - values.len())
}

/// 観測値がモデルと一致し、不変条件を守ることを確かめ、到達した分岐を数える
fn check_snapshot(
    gates: &Gates,
    snapshot: &AudioPlayoutTimingSnapshot,
    model: &TimingModel,
    now_us: i64,
) {
    // 累積 (モデルの数え直しと一致すること)
    assert_eq!(
        snapshot.played_frames, model.played_frames,
        "鳴らすと決めた音の数が一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.played_us, model.played_us,
        "鳴らすと決めた音の長さが一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.repair_scheduled_frames, model.repair_scheduled_frames,
        "送った差し込みの数が一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.repair_rejected_frames, model.repair_rejected_frames,
        "拒否された差し込みの数が一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.repair_rejected_us, model.repair_rejected_us,
        "拒否された差し込みの長さが一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.arrival_planned_frames, model.arrival_planned_frames,
        "到着基準で鳴らした音の数が一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.missed_frames, model.missed_frames,
        "鳴らさなかった音の数が一致しない: now_us={now_us}"
    );
    assert_eq!(
        snapshot.missed_us, model.missed_us,
        "鳴らさなかった音の長さが一致しない: now_us={now_us}"
    );

    // 理由ごとの累積と、その和が合計に一致すること
    let mut counted = 0u64;
    let mut counted_us = 0i64;
    for reason in REASONS {
        let total = model.totals[reason_index(reason)];
        assert_eq!(
            snapshot.missed_by_reason.get(reason),
            total,
            "理由別の累積が一致しない: reason={reason:?} now_us={now_us}"
        );
        counted += total.count;
        counted_us += total.duration_us;
    }
    assert_eq!(
        snapshot.missed_by_reason,
        model.totals_snapshot(),
        "理由別の累積の並びが一致しない: now_us={now_us}"
    );
    assert_eq!(
        counted, snapshot.missed_frames,
        "理由別の件数の和が合計に一致しない: now_us={now_us}"
    );
    assert_eq!(
        counted_us, snapshot.missed_us,
        "理由別の長さの和が合計に一致しない: now_us={now_us}"
    );

    // 直近の一覧は上限を超えず、記録の末尾と一致すること
    assert!(
        snapshot.recent_misses.len() <= MAX_RECENT_AUDIO_MISSES,
        "直近の一覧が上限を超えた: len={} now_us={now_us}",
        snapshot.recent_misses.len()
    );
    assert_eq!(
        snapshot.recent_misses,
        model.recent_misses(),
        "直近の一覧が一致しない: now_us={now_us}"
    );

    // 直近に鳴らすと決めた音の値 (差し込みを含む)
    match model.plays.last() {
        Some(play) => {
            assert_eq!(
                snapshot.last_target_us, play.target_start_us,
                "直近の再生予定時刻が一致しない: now_us={now_us}"
            );
            assert_eq!(
                snapshot.last_arrival_us,
                Some(play.arrival_us),
                "直近の到着時刻が一致しない: now_us={now_us}"
            );
            assert_eq!(
                snapshot.last_start_us,
                Some(play.start_at_us),
                "直近に鳴り始める時刻が一致しない: now_us={now_us}"
            );
            assert_eq!(
                snapshot.last_slack_us,
                play.target_start_us
                    .map(|target_us| target_us - play.arrival_us),
                "直近の余裕が一致しない: now_us={now_us}"
            );
            assert_eq!(
                snapshot.last_start_delay_us,
                Some(play.start_at_us - play.arrival_us),
                "直近の鳴るまでの時間が一致しない: now_us={now_us}"
            );
            assert_eq!(
                snapshot.last_lateness_us,
                play.target_start_us
                    .map(|target_us| (play.start_at_us - target_us).max(0)),
                "直近の遅れが一致しない: now_us={now_us}"
            );
        }
        None => {
            assert_eq!(
                snapshot.last_target_us, None,
                "鳴らしていなければ直近の再生予定時刻は無い: now_us={now_us}"
            );
            assert_eq!(snapshot.last_arrival_us, None);
            assert_eq!(snapshot.last_start_us, None);
            assert_eq!(snapshot.last_slack_us, None);
            assert_eq!(snapshot.last_start_delay_us, None);
            assert_eq!(snapshot.last_lateness_us, None);
        }
    }

    // 分布 (窓の中の値だけから求めること)
    let min_at_us = now_us - model.window_us;
    let (delay_in, delay_out) = check_distribution(
        &snapshot.start_delay_us,
        &model.start_delay_series(),
        min_at_us,
        "到着から鳴り始めるまでの時間",
    );
    let (slack_in, slack_out) = check_distribution(
        &snapshot.slack_us,
        &model.slack_series(),
        min_at_us,
        "予定に対する余裕",
    );
    let (lateness_in, lateness_out) = check_distribution(
        &snapshot.lateness_us,
        &model.lateness_series(),
        min_at_us,
        "予定からの遅れ",
    );

    // 到達した分岐を数える (検証と同じ場所で数える)
    if snapshot.played_frames > snapshot.arrival_planned_frames {
        gates.timestamp_basis.set(true);
    }
    if snapshot.arrival_planned_frames > 0 {
        gates.arrival_basis.set(true);
    }
    if model.misses.iter().any(|miss| miss.slack_us.is_some()) {
        gates.miss_slack_known.set(true);
    }
    if model.misses.iter().any(|miss| miss.slack_us.is_none()) {
        gates.miss_slack_unknown.set(true);
    }
    if model.negative_slack {
        gates.negative_slack.set(true);
    }
    if delay_in > 0 || slack_in > 0 || lateness_in > 0 {
        gates.window_values.set(true);
    }
    if delay_out > 0 || slack_out > 0 || lateness_out > 0 {
        gates.pruned_values.set(true);
    }
    if (delay_in == 0 && delay_out > 0)
        || (slack_in == 0 && slack_out > 0)
        || (lateness_in == 0 && lateness_out > 0)
    {
        gates.empty_window_with_records.set(true);
    }
    if snapshot.recent_misses.len() == MAX_RECENT_AUDIO_MISSES {
        gates.recent_limit.set(true);
    }
    if REASONS
        .iter()
        .all(|reason| snapshot.missed_by_reason.get(*reason).count > 0)
    {
        gates.all_reasons.set(true);
    }
}

/// 予定の有無と計画の種類を独立に選んだ、鳴らすと決めた音を作る
///
/// 到着は今の時刻である。鳴り始める位置 (停止台帳の区間の開始) は、出力が鳴らした位置の
/// 少し前から先までで選ぶ (既に鳴り終わった区間も作る)。長さは同じ値が続きやすいように
/// 選ぶ (同じ長さの差し込みを予約 ID で取り違えないことを確かめるため)。
fn sample_play(
    ctx: &mut noprop::TestCaseContext,
    now_us: i64,
    position_us: i64,
) -> AudioPlayoutPlay {
    // 予定は到着の前後から選ぶ (過去の予定は余裕を負にする)
    let target_start_us = if noprop::sample_bool(ctx) {
        Some(
            now_us
                + noprop::sample_with_boundaries(
                    ctx,
                    &[-100_000, -1_000, 0, 1_000, 100_000],
                    noprop::Ratio::one_nth(4),
                    |ctx| noprop::sample_usize_in(ctx, 0..=200_000) as i64 - 100_000,
                ),
        )
    } else {
        None
    };
    let start_at_us = position_us
        + noprop::sample_with_boundaries(
            ctx,
            &[-30_000, 0, 20_000],
            noprop::Ratio::one_nth(4),
            |ctx| noprop::sample_usize_in(ctx, 0..=130_000) as i64 - 30_000,
        );
    AudioPlayoutPlay {
        arrival_us: now_us,
        target_start_us,
        start_at_us,
        played_us: noprop::sample_with_boundaries(
            ctx,
            &[0, 20_000],
            noprop::Ratio::one_nth(2),
            |ctx| noprop::sample_usize_in(ctx, 0..=50_000) as i64 - 1_000,
        ),
        // 到着基準と時間軸の目標の両方を選ぶ
        basis: if noprop::sample_bool(ctx) {
            AudioPlayoutBasis::Timestamp
        } else {
            AudioPlayoutBasis::Arrival
        },
    }
}

/// 予定と到着を独立に選んだ、鳴らさなかった音を作る (余裕の有無を作る)
fn sample_miss(ctx: &mut noprop::TestCaseContext, now_us: i64) -> AudioPlayoutMiss {
    AudioPlayoutMiss {
        at_us: now_us,
        // 5 つの理由を満遍なく選ぶ (理由ごとの累積の一致を確かめる)
        reason: REASONS[noprop::sample_weighted_index(ctx, &[1, 1, 1, 1, 1])],
        duration_us: noprop::sample_usize_in(ctx, 0..=50_000) as i64,
        target_us: if noprop::sample_bool(ctx) {
            Some(
                now_us
                    + noprop::sample_with_boundaries(
                        ctx,
                        &[-100_000, -1_000, 0, 1_000, 100_000],
                        noprop::Ratio::one_nth(4),
                        |ctx| noprop::sample_usize_in(ctx, 0..=200_000) as i64 - 100_000,
                    ),
            )
        } else {
            None
        },
        arrival_us: if noprop::sample_bool(ctx) {
            Some(now_us - noprop::sample_usize_in(ctx, 0..=50_000) as i64)
        } else {
            None
        },
    }
}

/// 出力が鳴らした位置を進める
///
/// 止まったまま (出力が止まっている)、少しずつ進む、大きく進む、まれに戻る (古い観測) を
/// 選ぶ。
fn advance_position(ctx: &mut noprop::TestCaseContext, position_us: i64) -> i64 {
    match noprop::sample_weighted_index(ctx, &[3, 4, 1, 1]) {
        0 => position_us,
        1 => position_us + noprop::sample_usize_in(ctx, 1..=40_000) as i64,
        2 => position_us + noprop::sample_usize_in(ctx, 40_000..=500_000) as i64,
        _ => position_us - noprop::sample_usize_in(ctx, 1..=30_000) as i64,
    }
}

#[test]
fn records_match_the_model_and_stay_within_the_window() -> noprop::TestResult {
    let gates = Gates::default();
    let reset_with_records = Cell::new(false);
    let recorded_after_reset = Cell::new(false);
    let mut runner = test_runner()?;
    runner.run(1024, |ctx| {
        // 窓は 0 (境目だけ) から既定の 10 秒まで、境界を含めて選ぶ
        let window_us = noprop::sample_with_boundaries(
            ctx,
            &[
                0,
                1_000,
                AUDIO_PLAYOUT_TIMING_WINDOW_US / 10,
                AUDIO_PLAYOUT_TIMING_WINDOW_US,
            ],
            noprop::Ratio::one_nth(4),
            |ctx| {
                noprop::sample_usize_in(ctx, 1..=(AUDIO_PLAYOUT_TIMING_WINDOW_US as usize)) as i64
            },
        );
        let mut stats = AudioPlayoutTimingStats::with_window_us(window_us);
        let mut model = TimingModel::new(window_us);
        let mut now_us = noprop::sample_usize_in(ctx, 0..1_000_000) as i64;
        // 出力が鳴らした位置 (予約と同じ出力の軸)。記録の時刻とは独立に進む
        let mut position_us = now_us;
        // 保持した予約残 (実装の値とモデルの値の組)
        let mut captures: Vec<(AudioPendingCapture, ModelCapture)> = Vec::new();
        let mut previous = AudioPlayoutTimingSnapshot::default();
        let mut reset_at: Option<usize> = None;
        for step in 0..noprop::sample_usize_in(ctx, 1..=48) {
            // 時刻は窓より大きく進むこともある (窓の外の記録を作る)
            now_us += noprop::sample_with_boundaries(
                ctx,
                &[0, 1_000, 100_000, AUDIO_PLAYOUT_TIMING_WINDOW_US],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..=2_000_000) as i64,
            );
            position_us = advance_position(ctx, position_us);
            let had_records = model.played_frames > 0 || model.missed_frames > 0;
            let op = noprop::sample_weighted_index(ctx, &OP_WEIGHTS);
            match op {
                OP_PLAY => {
                    let play = sample_play(ctx, now_us, position_us);
                    stats.record_play(play, position_us);
                    model.record_play(&gates, play, position_us);
                }
                OP_REPAIR_SCHEDULED => {
                    let id = noprop::sample_usize_in(ctx, 0..=MAX_REPAIR_ID) as u64;
                    let play = sample_play(ctx, now_us, position_us);
                    stats.record_repair_scheduled(id, play, position_us);
                    model.record_repair_scheduled(&gates, id, play, position_us);
                }
                OP_REPAIR_RESULT => {
                    // 応答を待っていない ID (MAX_REPAIR_ID + 1) も選ぶ
                    let id = noprop::sample_usize_in(ctx, 0..=MAX_REPAIR_ID + 1) as u64;
                    let accepted = noprop::sample_bool(ctx);
                    stats.record_repair_result(id, accepted);
                    model.record_repair_result(&gates, id, accepted);
                }
                OP_MISS => {
                    let miss = sample_miss(ctx, now_us);
                    stats.record_miss(miss);
                    model.record_miss(miss);
                }
                OP_STOPPED => {
                    stats.record_stopped(now_us, position_us);
                    model.record_stopped(&gates, now_us, position_us);
                }
                OP_PENDING => {
                    // 問い合わせも台帳を刈るため、モデルにも同じ問い合わせをする
                    let expected_us = model.pending_us(&gates, position_us);
                    assert_eq!(
                        stats.pending_us(position_us),
                        expected_us,
                        "台帳の残りがモデルと一致しない: position_us={position_us}"
                    );
                    if expected_us > 0 {
                        gates.pending_nonzero.set(true);
                    }
                    assert_eq!(
                        stats.pending_end_us(position_us),
                        model.pending_end_us(&gates, position_us),
                        "台帳の最後の終端がモデルと一致しない: position_us={position_us}"
                    );
                }
                OP_CAPTURE => {
                    let capture = stats.capture_pending_us(position_us);
                    let model_capture = model.capture(&gates, position_us);
                    assert_eq!(
                        stats.captured_pending_us(&capture),
                        model_capture.confirmed_us,
                        "保持した直後の予約残が台帳の残りと一致しない: position_us={position_us}"
                    );
                    captures.push((capture, model_capture));
                }
                OP_READ_CAPTURE => {
                    if !captures.is_empty() {
                        let index = noprop::sample_usize_in(ctx, 0..captures.len());
                        let (capture, model_capture) = &captures[index];
                        assert_eq!(
                            stats.captured_pending_us(capture),
                            model.captured_pending_us(&gates, model_capture),
                            "保持した予約残がモデルと一致しない: index={index}"
                        );
                    }
                }
                OP_CLEAR_RESERVATIONS => {
                    stats.clear_reservations();
                    model.clear_reservations(&gates);
                }
                OP_DISCARD_REPAIRS => {
                    stats.discard_unconfirmed_repairs();
                    model.discard_repairs(&gates);
                }
                OP_BURST => {
                    // 直近の一覧の上限を超えるまで、鳴らさなかった音をまとめて記録する
                    for _ in 0..BURST_MISSES {
                        let miss = sample_miss(ctx, now_us);
                        stats.record_miss(miss);
                        model.record_miss(miss);
                    }
                }
                _ => {
                    stats.reset();
                    model.reset(&gates);
                }
            }
            if op == OP_RESET {
                if had_records {
                    reset_with_records.set(true);
                }
                reset_at = Some(step);
            } else if reset_at.is_some() {
                recorded_after_reset.set(true);
            }

            assert_eq!(
                stats.has_unconfirmed_repairs(),
                model.has_unconfirmed_repairs(),
                "応答を待つ差し込みの有無がモデルと一致しない: step={step}"
            );
            let snapshot = stats.snapshot(now_us);
            if op != OP_RESET {
                // 累積は減らないこと
                assert!(
                    snapshot.played_frames >= previous.played_frames,
                    "鳴らすと決めた音の数が減った: step={step} now_us={now_us}"
                );
                assert!(
                    snapshot.played_us >= previous.played_us,
                    "鳴らすと決めた音の長さが減った: step={step} now_us={now_us}"
                );
                assert!(
                    snapshot.repair_rejected_frames >= previous.repair_rejected_frames,
                    "拒否された差し込みの数が減った: step={step} now_us={now_us}"
                );
                assert!(
                    snapshot.arrival_planned_frames >= previous.arrival_planned_frames,
                    "到着基準で鳴らした音の数が減った: step={step} now_us={now_us}"
                );
                assert!(
                    snapshot.missed_frames >= previous.missed_frames,
                    "鳴らさなかった音の数が減った: step={step} now_us={now_us}"
                );
                assert!(
                    snapshot.missed_us >= previous.missed_us,
                    "鳴らさなかった音の長さが減った: step={step} now_us={now_us}"
                );
            }
            check_snapshot(&gates, &snapshot, &model, now_us);
            previous = snapshot;
        }
        Ok(())
    })?;

    // 到達した分岐を確かめる。0 のままなら検証が空振りしている
    for (seen, label) in [
        (&gates.timestamp_basis, "時間軸の計画で鳴らした音"),
        (&gates.arrival_basis, "到着基準で鳴らした音"),
        (&gates.miss_slack_known, "余裕の分かる鳴らさなかった音"),
        (
            &gates.miss_slack_unknown,
            "余裕の分からない鳴らさなかった音",
        ),
        (&gates.negative_slack, "予定を過ぎて届いた音"),
        (&gates.stopped_counted, "残りの長さを数える停止"),
        (&gates.stopped_not_counted, "数える音の無い停止"),
        (
            &gates.stopped_while_output_stalled,
            "出力がまだ鳴らしていない区間を、記録の時刻が過ぎた後に数える停止",
        ),
        (&gates.position_went_back, "刈った位置より戻った出力位置"),
        (&gates.append_ignored, "既に鳴り終わった区間の追加"),
        (&gates.repair_accepted, "受理されて台帳へ入る差し込み"),
        (&gates.repair_rejected, "拒否された差し込み"),
        (&gates.repair_accepted_after_stop, "停止の後に届いた受理"),
        (&gates.repair_rejected_after_stop, "停止の後に届いた拒否"),
        (
            &gates.repair_result_unknown,
            "応答を待っていない ID への応答",
        ),
        (
            &gates.repair_replaced,
            "応答を待っている間の同じ ID の送り直し",
        ),
        (
            &gates.repair_same_length_result,
            "同じ長さの別の差し込みが応答を待っている間の応答",
        ),
        (
            &gates.capture_counted_accepted,
            "保持した後に受理が分かった差し込みを足す予約残",
        ),
        (
            &gates.capture_skipped_stopped,
            "保持した後に停止した差し込みを足さない予約残",
        ),
        (&gates.pending_nonzero, "残りのある台帳の問い合わせ"),
        (&gates.cleared_with_pending, "区間のある台帳の破棄"),
        (
            &gates.discarded_with_awaiting,
            "応答を待つ差し込みのある破棄",
        ),
        (&gates.window_values, "窓の中に値のある分布"),
        (&gates.pruned_values, "窓の外へ落とす値のある分布"),
        (
            &gates.empty_window_with_records,
            "記録はあるが窓の中に値が無い分布",
        ),
        (
            &gates.recent_limit,
            "直近の一覧が上限に届くまで記録した場合",
        ),
        (
            &gates.all_reasons,
            "鳴らさなかった理由を 5 つとも数えた場合",
        ),
        (&reset_with_records, "記録を入れた後のリセット"),
        (&recorded_after_reset, "リセットの後に記録を入れ直す場合"),
    ] {
        assert!(seen.get(), "{label}を通っていない\n{runner}");
    }
    Ok(())
}

/// 隙間とアンダーランの計器が、記録した回数・合計・最大と一致すること
///
/// 補間で埋まらなかった長さと、そのうち予約できなかった長さを別々に数える。0 以下の
/// 長さは記録しない。出力側が描画した未補間区間は隙間に数えるが、予約できなかった区間には
/// 数えない。累積はリセットでのみ 0 に戻り、途中の分布の窓には依存しない。
#[test]
fn gap_and_underrun_counters_match_the_records() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut stats = AudioPlayoutTimingStats::new();
        let mut gaps = 0u64;
        let mut gap_total_us = 0i64;
        let mut gap_max_us = 0i64;
        let mut unrecoverable_gaps = 0u64;
        let mut unrecoverable_gap_total_us = 0i64;
        let mut underruns = 0u64;
        let mut underrun_total_us = 0i64;
        let mut underrun_max_us = 0i64;
        let mut boundary_step_count = 0u64;
        let mut boundary_step_max = 0.0f32;
        let mut now_us = 0i64;
        for _ in 0..noprop::sample_usize_in(ctx, 1..=16) {
            now_us += noprop::sample_usize_in(ctx, 0..=5_000_000) as i64;
            match noprop::sample_usize_in(ctx, 0..4) {
                0 => {
                    // 補間で埋まらなかった長さと、予約できなかった長さ。0 と負は記録しない
                    let uncovered_us = noprop::sample_with_boundaries(
                        ctx,
                        &[0, 1, 5_000, 100_001],
                        noprop::Ratio::one_nth(3),
                        |ctx| noprop::sample_usize_in(ctx, 0..=200_000) as i64 - 2,
                    );
                    let unrecoverable_us = noprop::sample_with_boundaries(
                        ctx,
                        &[0, 1, 5_000],
                        noprop::Ratio::one_nth(3),
                        |ctx| noprop::sample_usize_in(ctx, 0..=100_000) as i64,
                    );
                    stats.record_gap(AudioPlayoutGap {
                        uncovered_us,
                        unrecoverable_us,
                    });
                    if uncovered_us > 0 {
                        gaps += 1;
                        gap_total_us += uncovered_us;
                        gap_max_us = gap_max_us.max(uncovered_us);
                        let unrecoverable_us = uncovered_us.min(unrecoverable_us.max(0));
                        if unrecoverable_us > 0 {
                            unrecoverable_gaps += 1;
                            unrecoverable_gap_total_us += unrecoverable_us;
                        }
                    }
                }
                1 => {
                    // 出力が枯れた長さ。0 と負は記録しない
                    let underrun_us = noprop::sample_with_boundaries(
                        ctx,
                        &[0, 1, 10_000],
                        noprop::Ratio::one_nth(3),
                        |ctx| noprop::sample_usize_in(ctx, 0..=200_000) as i64 - 2,
                    );
                    stats.record_underrun(underrun_us);
                    if underrun_us > 0 {
                        underruns += 1;
                        underrun_total_us += underrun_us;
                        underrun_max_us = underrun_max_us.max(underrun_us);
                    }
                }
                2 => {
                    // 出力側が描画した未補間区間と、バッファ境界の段差。描画した区間は予約の
                    // 時点の判定ではないため、予約できなかった区間には数えない
                    let uncovered_us = noprop::sample_usize_in(ctx, 0..=100_000) as i64;
                    let count = noprop::sample_usize_in(ctx, 0..=3) as u64;
                    let maximum_us = noprop::sample_usize_in(ctx, 0..=100_000) as i64;
                    stats.record_rendered_gap(uncovered_us, count, maximum_us);
                    gaps += count;
                    gap_total_us += uncovered_us;
                    gap_max_us = gap_max_us.max(maximum_us);
                    let maximum = noprop::sample_usize_in(ctx, 0..=100) as f32 / 100.0;
                    let boundary_count = noprop::sample_usize_in(ctx, 0..=3) as u64;
                    stats.record_rendered_boundary(maximum, boundary_count);
                    boundary_step_count += boundary_count;
                    boundary_step_max = boundary_step_max.max(maximum);
                }
                _ => {
                    // 購読のやり直しでは累積を 0 に戻す
                    stats.reset();
                    gaps = 0;
                    gap_total_us = 0;
                    gap_max_us = 0;
                    unrecoverable_gaps = 0;
                    unrecoverable_gap_total_us = 0;
                    underruns = 0;
                    underrun_total_us = 0;
                    underrun_max_us = 0;
                    boundary_step_count = 0;
                    boundary_step_max = 0.0;
                }
            }
            let snapshot = stats.snapshot(now_us);
            assert_eq!(snapshot.gaps, gaps, "隙間の回数が記録と違う");
            assert_eq!(
                snapshot.gap_total_us, gap_total_us,
                "隙間の合計が記録と違う"
            );
            assert_eq!(snapshot.gap_max_us, gap_max_us, "隙間の最大が記録と違う");
            assert_eq!(
                snapshot.unrecoverable_gaps, unrecoverable_gaps,
                "予約できなかった区間の回数が記録と違う"
            );
            assert_eq!(
                snapshot.unrecoverable_gap_total_us, unrecoverable_gap_total_us,
                "予約できなかった区間の合計が記録と違う"
            );
            assert_eq!(
                snapshot.underruns, underruns,
                "アンダーランの回数が記録と違う"
            );
            assert_eq!(
                snapshot.underrun_total_us, underrun_total_us,
                "アンダーランの合計が記録と違う"
            );
            assert_eq!(
                snapshot.underrun_max_us, underrun_max_us,
                "アンダーランの最大が記録と違う"
            );
            assert_eq!(
                snapshot.boundary_step_count, boundary_step_count,
                "境界の段差の回数が記録と違う"
            );
            assert!(
                (snapshot.boundary_step_max - boundary_step_max).abs() < 1e-6,
                "境界の段差の最大が記録と違う"
            );
        }
        Ok(())
    })?;
    Ok(())
}
