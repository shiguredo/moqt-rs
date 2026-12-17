//! 音声の再生 (鳴らす時刻) の観測値
//!
//! 受信した音声の「鳴るはずの時刻 (再生予定時刻)」「到着した時刻」「実際に鳴り始める
//! 時刻」を記録し、予定に対する余裕 (間に合ったか) と、鳴らなかった量を出す。
//!
//! 音声の語尾が聞こえないとき、原因が「再生予定に間に合わなかったこと」なのか、それとも
//! 別の段 (受信・復号・音声出力) なのかを数値で切り分けるために使う。累積の数だけでは
//! 「何マイクロ秒分の音が鳴らなかったか」が分からないため、長さも数える。
//!
//! - 時刻はすべて呼び出し側が引数で渡すマイクロ秒である。予定・到着・鳴り始めの計器は
//!   [`AudioPlayoutScheduler`](crate::playout::scheduler::AudioPlayoutScheduler) が決めた
//!   時刻と同じ軸である
//! - 停止台帳 (予約したまま、まだ鳴り終わっていない区間) は、予約と同じ出力の軸で持つ。
//!   区間の開始は [`AudioPlayoutPlay::start_at_us`] であり、鳴り終わった区間を刈る位置は
//!   呼び出し側が同じ軸で「出力が実際に鳴らした位置」として渡す。到着や記録の時刻では刈ら
//!   ないため、出力が止まっている間に時刻だけが進んでも、予約を鳴らしたことにはしない。
//!   刈る位置は単調であり、戻った位置では刈らない
//! - 分布 (p50 / p95 / max) は直近の窓 ([`AUDIO_PLAYOUT_TIMING_WINDOW_US`]) の値から求める
//! - 鳴らなかった量は購読の開始 ([`AudioPlayoutTimingStats::reset`]) からの累積である。
//!   理由ごとに数え、その和は合計に一致する
//! - 既に決まった空きへ後から差し込む音 (差し込み) は、出力の受理が分かるまで停止台帳へ
//!   入れない。送った数と、出力が拒否した数と長さを別に数え、鳴らさなかった音とは分ける
//! - 出力の穴 (補間で埋まらなかった区間) とバッファ境界の段差も累積で数える。穴は
//!   [`AudioPlayoutTimingStats::record_gap`] に「補間で埋まらなかった長さ」と「予約できな
//!   かった長さ」を渡し、出力側が実際に描画した値を測れる場合は
//!   [`AudioPlayoutTimingStats::record_rendered_gap`] と
//!   [`AudioPlayoutTimingStats::record_rendered_boundary`] を使う
//! - 停止時に予約済みの音を鳴らし切るまでの残りは
//!   [`AudioPlayoutTimingStats::pending_us`] と [`AudioPlayoutTimingStats::pending_end_us`]
//!   で読める
//! - 停止台帳と応答を待つ差し込みは、出力の位置を観測できなくても再生時間に比例して
//!   増えないよう、それぞれ [`MAX_PENDING_RESERVATIONS`] 件で打ち切る
//! - 表示のための整形 (UTC の ISO 8601 など) は持たない。記録の時刻は呼び出し側が渡した
//!   軸のままであり、ログの整形は呼び出し側 (example) の責務である

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::playout::scheduler::{AudioPlayoutBasis, AudioPlayoutPlay};
use crate::playout::timeline::percentile_index;
use crate::playout::window::TimedWindow;

/// 分布を求める直近の窓 (マイクロ秒)
pub const AUDIO_PLAYOUT_TIMING_WINDOW_US: i64 = 10_000_000;

/// 残す直近の「鳴らさなかった音」の数
pub const MAX_RECENT_AUDIO_MISSES: usize = 30;

/// 停止台帳の区間と、応答を待つ差し込みの、それぞれの上限の数
///
/// 出力の位置や出力の応答が得られなくても、計器が再生時間に比例して増えないようにする。
/// 停止台帳は上限に達したら古い 4 分の 1 をまとめて捨て (毎回詰め直さない)、応答を待つ
/// 差し込みは上限を超えたら最も古い 1 件を捨てる。
pub const MAX_PENDING_RESERVATIONS: usize = 2_048;

/// 鳴らさなかった理由
///
/// - 並べすぎて捨てた ([`AudioMissReason::Backlog`]。再生が追いついていない)
/// - 順序が逆転した古い音を、未確定の空きへ差し込めなかった
///   ([`AudioMissReason::StaleMedia`])
/// - relay の cache から追いつく途中で鳴らさなかった ([`AudioMissReason::CatchUp`]。意図的な
///   もの)
/// - 鳴らす準備 (詰め・補間・予約) の途中で失敗した ([`AudioMissReason::Error`])
/// - 予約したまま再生を止めた ([`AudioMissReason::Stopped`]。予約済みの音が切り捨てられた)
///
/// 媒体の順序が正しい音は、単なる鳴り遅れだけを理由に捨てることはない
/// ([`AudioPlayoutScheduler`](crate::playout::scheduler::AudioPlayoutScheduler::schedule) を
/// 参照)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMissReason {
    /// 並べすぎて捨てた (再生が追いついていない)
    Backlog,
    /// 順序が逆転した古い音を、未確定の空きへ差し込めなかった
    StaleMedia,
    /// relay の cache から追いつく途中で鳴らさなかった (意図的なもの)
    CatchUp,
    /// 鳴らす準備 (詰め・補間・予約) の途中で失敗した
    Error,
    /// 予約したまま再生を止めた (予約済みの音が切り捨てられた)
    Stopped,
}

/// 理由ごとの、鳴らさなかった音の数と長さの累積
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioMissTotal {
    /// 鳴らさなかった音の数
    pub count: u64,
    /// 鳴らさなかった音の長さの合計 (マイクロ秒)
    pub duration_us: i64,
}

/// 鳴らさなかった理由ごとの累積
///
/// 和は [`AudioPlayoutTimingSnapshot::missed_frames`] と
/// [`AudioPlayoutTimingSnapshot::missed_us`] に一致する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioMissTotals {
    /// 並べすぎて捨てた分
    pub backlog: AudioMissTotal,
    /// 順序が逆転した古い音を差し込めなかった分
    pub stale_media: AudioMissTotal,
    /// relay の cache から追いつく途中で鳴らさなかった分
    pub catch_up: AudioMissTotal,
    /// 鳴らす準備の途中で失敗した分
    pub error: AudioMissTotal,
    /// 予約したまま再生を止めた分
    pub stopped: AudioMissTotal,
}

impl AudioMissTotals {
    /// 理由を指定して読む
    pub fn get(&self, reason: AudioMissReason) -> AudioMissTotal {
        match reason {
            AudioMissReason::Backlog => self.backlog,
            AudioMissReason::StaleMedia => self.stale_media,
            AudioMissReason::CatchUp => self.catch_up,
            AudioMissReason::Error => self.error,
            AudioMissReason::Stopped => self.stopped,
        }
    }

    /// 理由を指定して書き換える (記録の内部で使う)
    fn get_mut(&mut self, reason: AudioMissReason) -> &mut AudioMissTotal {
        match reason {
            AudioMissReason::Backlog => &mut self.backlog,
            AudioMissReason::StaleMedia => &mut self.stale_media,
            AudioMissReason::CatchUp => &mut self.catch_up,
            AudioMissReason::Error => &mut self.error,
            AudioMissReason::Stopped => &mut self.stopped,
        }
    }
}

/// 鳴らさなかった 1 件の記録 (時刻は [`AudioPlayoutScheduler`] と同じ軸のマイクロ秒)
///
/// [`AudioPlayoutTimingStats::record_miss`] へ渡す。
///
/// [`AudioPlayoutScheduler`]: crate::playout::scheduler::AudioPlayoutScheduler
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutMiss {
    /// 鳴らさなかった時刻
    pub at_us: i64,
    /// 鳴らさなかった理由
    pub reason: AudioMissReason,
    /// 鳴らさなかった音の長さ (マイクロ秒)
    pub duration_us: i64,
    /// 再生予定時刻。予定が無ければ None
    pub target_us: Option<i64>,
    /// 到着した時刻。分からなければ None
    pub arrival_us: Option<i64>,
}

/// 補間で埋まらなかった隙間 1 件の記録
///
/// [`AudioPlayoutTimingStats::record_gap`] へ渡す。`unrecoverable_us` は
/// `uncovered_us` に含まれる長さである。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioPlayoutGap {
    /// 補間で埋まらなかった長さ (マイクロ秒)。0 以下は記録しない
    pub uncovered_us: i64,
    /// そのうち、予約できる最も早い時刻より前だった長さ (マイクロ秒)
    pub unrecoverable_us: i64,
}

/// 直近に鳴らさなかった音 1 件の記録
///
/// [`AudioPlayoutTimingSnapshot::recent_misses`] に古い順で残る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioMissEvent {
    /// 鳴らさなかった時刻 (記録に渡した軸のマイクロ秒)
    ///
    /// 壁時計へ換算するのは呼び出し側の責務である (このモジュールは時刻の軸を知らない)。
    pub at_us: i64,
    /// 鳴らさなかった理由
    pub reason: AudioMissReason,
    /// 鳴らさなかった音の長さ (マイクロ秒)
    pub duration_us: i64,
    /// そのときの、予定に対する余裕 (マイクロ秒)。予定が無ければ None
    pub slack_us: Option<i64>,
}

/// drain を始めた時点の予約残
///
/// [`AudioPlayoutTimingStats::capture_pending_us`] が返し、
/// [`AudioPlayoutTimingStats::captured_pending_us`] で読む。取得した時点の出力位置と、
/// そのときの停止台帳の残りを保持する。応答を待っていた差し込みは、後から受理が分かった
/// 分だけを読むときに足す (受理が分かった時点ではなく、取得した時点の出力位置で残りを
/// 求める)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPendingCapture {
    /// 取得した時点の出力位置 (マイクロ秒)
    position_us: i64,
    /// 取得した時点の停止台帳の残り (マイクロ秒)
    confirmed_us: i64,
    /// 取得した時点で応答を待っていた差し込み
    repairs: Vec<CapturedRepair>,
}

/// 予約残を取得した時点で応答を待っていた差し込み 1 件
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapturedRepair {
    /// 差し込みを記録した順の通し番号 (呼び出し側の予約 ID とは別)
    serial: u64,
    /// 差し込みの区間
    interval: ReservationInterval,
}

/// 分布の要約 (マイクロ秒)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingSummary {
    /// 中央値
    pub p50: i64,
    /// 95 パーセンタイル
    pub p95: i64,
    /// 最大値
    pub max: i64,
}

/// 値の分布を p50 / p95 / max に要約する
///
/// 百分位は nearest-rank 法 (昇順に並べて `ceil(p * n)` 番目) で求める。値が無ければ None。
/// 渡した値は並べ替えない (呼び出し側が窓の値を持ち続けるため)。
pub fn summarize_timings(values: &[i64]) -> Option<TimingSummary> {
    if values.is_empty() {
        return None;
    }
    // 昇順に並べた複製から分位点を取る。渡した値は並べ替えない
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let length = sorted.len();
    // 百分位の添字の求め方 (nearest-rank 法) は映像の表示の遅れと同じにする
    Some(TimingSummary {
        p50: sorted[percentile_index(length, 500)],
        p95: sorted[percentile_index(length, 950)],
        max: sorted[percentile_index(length, 1_000)],
    })
}

/// 音声の再生の観測値
///
/// [`AudioPlayoutTimingStats::snapshot`] が返す。時刻はすべて記録に渡した軸のマイクロ秒で
/// あり、分布は直近の窓 ([`AUDIO_PLAYOUT_TIMING_WINDOW_US`]) の値から求める。何も記録して
/// いないときの観測値は `Default` で作れる (すべて None、0、空になる)。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AudioPlayoutTimingSnapshot {
    /// 直近に鳴らすと決めた音の再生予定時刻 (マイクロ秒)。予定を決められなければ None
    pub last_target_us: Option<i64>,
    /// 直近に鳴らすと決めた音の到着時刻 (マイクロ秒)
    pub last_arrival_us: Option<i64>,
    /// 直近に鳴らすと決めた音が鳴り始める時刻 (マイクロ秒)
    pub last_start_us: Option<i64>,
    /// 直近に鳴らすと決めた音の、予定に対する余裕 (マイクロ秒。負なら予定を過ぎて届いた)
    pub last_slack_us: Option<i64>,
    /// 直近に鳴らすと決めた音の、到着から鳴り始めるまでの時間 (マイクロ秒)
    pub last_start_delay_us: Option<i64>,
    /// 直近に鳴らすと決めた音の、予定からどれだけ過ぎて鳴るか (マイクロ秒)
    pub last_lateness_us: Option<i64>,
    /// 予定に対する余裕 (予定 - 到着) の分布 (直近の窓、マイクロ秒)
    ///
    /// 負なら、届いた時点ですでに予定を過ぎている (間に合っていない)。
    pub slack_us: Option<TimingSummary>,
    /// 到着から鳴り始めるまでの時間の分布 (直近の窓、マイクロ秒)
    pub start_delay_us: Option<TimingSummary>,
    /// 予定からどれだけ過ぎて鳴るかの分布 (直近の窓、マイクロ秒)。0 なら予定どおり
    pub lateness_us: Option<TimingSummary>,
    /// 鳴らすと決めた音の数 (累積。到着基準で鳴らした音と、出力へ送った差し込みを含む)
    pub played_frames: u64,
    /// 鳴らすと決めた音の長さの合計 (マイクロ秒、累積)
    ///
    /// 詰め・伸長を適用した後の長さである。出力へ送った差し込みを含み、出力が拒否した
    /// 差し込みの分を引かない (拒否された分は
    /// [`AudioPlayoutTimingSnapshot::repair_rejected_us`] で読む)。
    pub played_us: i64,
    /// 既に決まった空きへ差し込むために出力へ送った音の数 (累積)
    ///
    /// 送った数であり、出力が実際に描画した数ではない。
    pub repair_scheduled_frames: u64,
    /// 出力が拒否を返した差し込みの数 (累積)
    ///
    /// 予約しないまま捨てた音 ([`AudioPlayoutTimingSnapshot::missed_frames`]) や、停止で
    /// 切り捨てた音 ([`AudioMissReason::Stopped`]) とは分ける。
    pub repair_rejected_frames: u64,
    /// 出力が受理しなかった差し込みの媒体の長さの合計 (マイクロ秒、累積)
    pub repair_rejected_us: i64,
    /// 到着基準の計画で鳴らした音の数 (累積)
    ///
    /// 到着基準になるのは、時間軸の再生予定時刻を使えなかった音 (基準がまだ無い、基準が
    /// ずれている、目標から離れすぎて基準を取り直した) だけではない。予定を決められても
    /// 使わなかった音 (呼び出し側が `enforce_target` を false にしたとき。配信が終わった
    /// あとに保持している音を吐き出すときなど) も到着基準で鳴らす。したがって、この数だけ
    /// では「時間軸が目標を決められていない」と読めない。予定を決められた音が 1 つも無ければ
    /// [`AudioPlayoutTimingSnapshot::slack_us`] と
    /// [`AudioPlayoutTimingSnapshot::lateness_us`] のどちらも None になるため、時間軸が予定を
    /// 決められているかはその 2 つで読む。
    pub arrival_planned_frames: u64,
    /// 鳴らさなかった音の数 (累積)
    ///
    /// 出力が拒否した差し込みは含まない
    /// ([`AudioPlayoutTimingSnapshot::repair_rejected_frames`] で読む)。
    pub missed_frames: u64,
    /// [`AudioPlayoutTimingSnapshot::missed_frames`] に数えた音の長さの合計 (マイクロ秒、累積)
    pub missed_us: i64,
    /// 鳴らさなかった理由ごとの数と長さ (累積)
    pub missed_by_reason: AudioMissTotals,
    /// 直近に鳴らさなかった音 (古い順、最大 [`MAX_RECENT_AUDIO_MISSES`] 件)
    pub recent_misses: Vec<AudioMissEvent>,
    /// 補間で埋まらなかった区間の回数 (累積)
    ///
    /// 呼び出し側が、隙間の全長から実際に補間で埋めた長さを引いた残りを
    /// [`AudioPlayoutTimingStats::record_gap`] で数える。出力が FIFO の場合、隙間を積まない
    /// と後続の音がその分だけ早く鳴るため、隙間は必ず材料化する。出力側が実際に描画した
    /// 未補間区間を測れる場合は [`AudioPlayoutTimingStats::record_rendered_gap`] でも数える。
    /// この数だけでは「どれだけ音が欠けたか」は分からないため、長さも数える。moqt-js の
    /// `gapCount` に対応する
    pub gaps: u64,
    /// 補間で埋まらなかった区間の長さの合計 (マイクロ秒、累積)
    pub gap_total_us: i64,
    /// 補間で埋まらなかった区間の長さの最大 (マイクロ秒)
    pub gap_max_us: i64,
    /// 未補間区間のうち、予約できる最も早い時刻より前だった区間の回数 (累積)
    ///
    /// moqt-rs だけが持つ計器である。moqt-rs の出力 (raw_player へ書き込む経路) は FIFO で
    /// あり、隙間は書き込みの前に材料化し、補間する長さは予約の時点で決める。そのため、
    /// 補間できなかった理由のうち「予約できる最も早い時刻に間に合わなかった」分をここで
    /// 内訳として読む。[`AudioPlayoutTimingStats::record_gap`] だけが数え、出力側が描画した
    /// 未補間区間 ([`AudioPlayoutTimingStats::record_rendered_gap`]) は数えない。moqt-js は
    /// 予約の時点で補間を決める経路を撤去したため、この計器 (`unrecoverableGapCount`) を
    /// 持たない
    pub unrecoverable_gaps: u64,
    /// 未補間区間のうち、予約できる最も早い時刻より前だった長さの合計 (マイクロ秒、累積)
    pub unrecoverable_gap_total_us: i64,
    /// 出力の切り替え位置の段差が大きかった回数 (累積)
    ///
    /// 呼び出し側が実際に書き込んだ PCM の境界で測る。moqt-js の
    /// `boundaryStepCount` に対応する
    pub boundary_step_count: u64,
    /// バッファ境界の段差の最大 (PCM の振幅。0〜1)
    pub boundary_step_max: f32,
    /// 出力が枯れた回数 (累積)
    ///
    /// 呼び出し側が枯れが明けたときに 1 回だけ
    /// [`AudioPlayoutTimingStats::record_underrun`] で数える。アンダーランは事後には埋められ
    /// ないため、再生予算を増やす根拠として読む。
    pub underruns: u64,
    /// 出力が枯れた長さの合計 (マイクロ秒、累積)
    pub underrun_total_us: i64,
    /// 出力が枯れた長さの最大 (マイクロ秒)
    pub underrun_max_us: i64,
    /// 周期単位の時間圧縮と補間を使えないサンプルレートで、鳴らす組み立てへ渡した音の数 (累積)
    ///
    /// 4 kHz へ間引くフィルタの表 (8 kHz / 16 kHz / 32 kHz / 48 kHz) に無いサンプルレート
    /// では、ピッチの周期を求められないため周期単位の時間圧縮も補間も働かない。24 kHz と
    /// 44.1 kHz は解析用の信号だけを 48 kHz の格子へ換算して周期を求めるため使える。落ちずに
    /// 「操作しない」を返すので、この数が増えていることで気付く。ただし周期単位の伸縮が
    /// 使えない音でも、連続した実音の履歴があれば `stretch_for_playout` の線形補間が働く
    /// (この数は周期単位の伸縮が使えないことを表す)
    /// ([`is_time_stretch_available`](crate::playout::stretch::is_time_stretch_available))。
    /// 0 なら使えている。受信側の待ち行列 (example の jitter buffer) の溢れで捨てられた音は、
    /// この数える位置へ届かないため含まない
    pub stretch_unavailable_frames: u64,
}

/// 記録した時刻の順に並んだ値の列 (マイクロ秒)
///
/// 共通の [`TimedWindow`] に保持と切り捨てを委ねる。窓の境界は従来どおり含む
/// (prune は `min_at_us` より前だけを捨てる)。
#[derive(Debug, Default)]
struct TimedValues {
    window: TimedWindow,
}

impl TimedValues {
    /// 値を記録する
    fn push(&mut self, at_us: i64, value_us: i64) {
        self.window.push(at_us, value_us);
    }

    /// `at_us` が `min_at_us` より前の値を捨てる (境界を含む)
    fn prune(&mut self, min_at_us: i64) {
        self.window.prune(min_at_us);
    }

    /// 窓の中の値 (古い順)
    fn current(&self) -> Vec<i64> {
        self.window.values_vec()
    }

    /// 記録をすべて捨てる
    fn clear(&mut self) {
        self.window.clear();
    }
}

/// 直近に鳴らすと決めた音の値 (観測値へ出す形)
#[derive(Debug, Clone, Copy)]
struct LastPlayRecord {
    /// 再生予定時刻。予定が無ければ None
    target_us: Option<i64>,
    /// 到着した時刻
    arrival_us: i64,
    /// 鳴り始める時刻
    start_us: i64,
    /// 予定に対する余裕。予定が無ければ None
    slack_us: Option<i64>,
    /// 到着から鳴り始めるまでの時間
    start_delay_us: i64,
    /// 予定からどれだけ過ぎて鳴るか。予定が無ければ None
    lateness_us: Option<i64>,
}

/// 停止台帳の、まだ鳴り終わっていない予約の区間 (出力の軸のマイクロ秒)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReservationInterval {
    /// 鳴り始める位置
    start_us: i64,
    /// 鳴り終わる位置
    end_us: i64,
}

impl ReservationInterval {
    /// `position_us` まで鳴った時点で、まだ鳴っていない長さ (マイクロ秒)
    ///
    /// 鳴り始めていなければ区間の全長、鳴り始めていれば残りの長さ、鳴り終わっていれば 0
    /// である。
    fn remaining_us(self, position_us: i64) -> i64 {
        self.end_us
            .saturating_sub(self.start_us.max(position_us))
            .max(0)
    }
}

/// 応答を待つ差し込みの状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairState {
    /// 出力の応答を待っている
    Awaiting,
    /// 応答の前に再生を止めた (後から受理が届いても停止台帳へ戻さない)
    Stopped,
}

/// 出力の応答を待つ差し込み 1 件
#[derive(Debug, Clone, Copy)]
struct PendingRepair {
    /// 呼び出し側の予約 ID
    repair_id: u64,
    /// 記録した順の通し番号 ([`AudioPendingCapture`] が差し込みを指すために使う)
    serial: u64,
    /// 差し込みの区間 (出力の軸)
    interval: ReservationInterval,
    /// 差し込んだ媒体の長さ (マイクロ秒)
    duration_us: i64,
    /// 応答を待っているか
    state: RepairState,
    /// 応答を待っている間に予約残を取得されたか
    ///
    /// 取得された差し込みだけ、受理を [`AudioPlayoutTimingStats::accepted_repair_serials`]
    /// に残す (取得されていなければ、後から受理を読む者がいない)。
    captured: bool,
}

/// 音声の再生の観測を記録し、観測値を求める
///
/// トラックごとに 1 つ持つ。[`AudioPlayoutScheduler`] が鳴らすと決めた音を
/// [`AudioPlayoutTimingStats::record_play`] で、既に決まった空きへの差し込みを
/// [`AudioPlayoutTimingStats::record_repair_scheduled`] と
/// [`AudioPlayoutTimingStats::record_repair_result`] で、鳴らさなかった音を
/// [`AudioPlayoutTimingStats::record_miss`] で、再生を止めた分を
/// [`AudioPlayoutTimingStats::record_stopped`] で記録し、観測値は
/// [`AudioPlayoutTimingStats::snapshot`] で読む。
///
/// [`AudioPlayoutScheduler`]: crate::playout::scheduler::AudioPlayoutScheduler
#[derive(Debug)]
pub struct AudioPlayoutTimingStats {
    /// 分布を求める直近の窓 (マイクロ秒)
    window_us: i64,
    /// 予定に対する余裕 (予定 - 到着)
    slacks_us: TimedValues,
    /// 到着から鳴り始めるまでの時間
    start_delays_us: TimedValues,
    /// 予定からどれだけ過ぎて鳴るか
    latenesses_us: TimedValues,
    /// 直近に鳴らすと決めた音の値
    last_play: Option<LastPlayRecord>,
    /// 停止台帳。同じ出力の、まだ鳴り終わっていない予約の区間 (記録した順)
    ///
    /// 鳴り始めていても終わっていない区間を含む。鳴らさずに止めた分
    /// ([`AudioPlayoutTimingStats::record_stopped`]) と、鳴らし切るまでの残り
    /// ([`AudioPlayoutTimingStats::pending_us`]) を数えるために持つ。出力を取り直すときは
    /// 座標ごと捨てる ([`AudioPlayoutTimingStats::clear_reservations`])。
    pending: Vec<ReservationInterval>,
    /// 停止台帳を刈った最も進んだ出力位置。まだ刈っていなければ None
    ///
    /// 戻った位置では刈らず、これより前に鳴り終わる区間は台帳へ追加しない。
    pruned_position_us: Option<i64>,
    /// 出力の応答を待つ差し込み (記録した順)
    awaiting_repairs: VecDeque<PendingRepair>,
    /// 次の差し込みに付ける通し番号
    ///
    /// [`AudioPlayoutTimingStats::reset`] でも戻さない。戻すと、reset より前に取得した
    /// [`AudioPendingCapture`] が後の差し込みを指してしまう。
    next_repair_serial: u64,
    /// 予約残を取得された後に受理が分かった差し込みの通し番号 (古い順)
    ///
    /// [`AudioPlayoutTimingStats::captured_pending_us`] が、取得した時点で応答を待っていた
    /// 差し込みのうち受理されたものを探すために持つ。最大 [`MAX_PENDING_RESERVATIONS`] 件で
    /// あり、超えたら古い方から捨てる。
    accepted_repair_serials: VecDeque<u64>,
    /// 鳴らすと決めた音の数
    played_frames: u64,
    /// 鳴らすと決めた音の長さの合計
    played_us: i64,
    /// 出力へ送った差し込みの数
    repair_scheduled_frames: u64,
    /// 出力が拒否した差し込みの数
    repair_rejected_frames: u64,
    /// 出力が拒否した差し込みの長さの合計
    repair_rejected_us: i64,
    /// 到着基準の計画で鳴らした音の数
    arrival_planned_frames: u64,
    /// 鳴らさなかった音の数
    missed_frames: u64,
    /// 鳴らさなかった音の長さの合計
    missed_us: i64,
    /// 鳴らさなかった理由ごとの数と長さ
    missed_totals: AudioMissTotals,
    /// 直近に鳴らさなかった音 (古い順)
    recent_misses: Vec<AudioMissEvent>,
    /// 補間で埋まらなかった区間の回数
    gaps: u64,
    /// 補間で埋まらなかった区間の長さの合計
    gap_total_us: i64,
    /// 補間で埋まらなかった区間の長さの最大
    gap_max_us: i64,
    /// 予約できる最も早い時刻より前だった未補間区間の回数
    unrecoverable_gaps: u64,
    /// 予約できる最も早い時刻より前だった未補間区間の長さの合計
    unrecoverable_gap_total_us: i64,
    /// 出力の切り替え位置の段差が大きかった回数
    boundary_step_count: u64,
    /// バッファ境界の段差の最大
    boundary_step_max: f32,
    /// 出力が枯れた回数
    underruns: u64,
    /// 出力が枯れた長さの合計
    underrun_total_us: i64,
    /// 出力が枯れた長さの最大
    underrun_max_us: i64,
    /// 時間圧縮と補間を使えないサンプルレートで受け取った音の数
    stretch_unavailable_frames: u64,
}

impl AudioPlayoutTimingStats {
    /// 既定の窓 ([`AUDIO_PLAYOUT_TIMING_WINDOW_US`]) で作る
    pub fn new() -> Self {
        Self::with_window_us(AUDIO_PLAYOUT_TIMING_WINDOW_US)
    }

    /// 窓を指定して作る
    ///
    /// `window_us` は分布を求める直近の窓 (マイクロ秒) である。0 以上を渡すこと。
    pub fn with_window_us(window_us: i64) -> Self {
        Self {
            window_us,
            slacks_us: TimedValues::default(),
            start_delays_us: TimedValues::default(),
            latenesses_us: TimedValues::default(),
            last_play: None,
            pending: Vec::new(),
            pruned_position_us: None,
            awaiting_repairs: VecDeque::new(),
            next_repair_serial: 0,
            accepted_repair_serials: VecDeque::new(),
            played_frames: 0,
            played_us: 0,
            repair_scheduled_frames: 0,
            repair_rejected_frames: 0,
            repair_rejected_us: 0,
            arrival_planned_frames: 0,
            missed_frames: 0,
            missed_us: 0,
            missed_totals: AudioMissTotals::default(),
            recent_misses: Vec::new(),
            gaps: 0,
            gap_total_us: 0,
            gap_max_us: 0,
            unrecoverable_gaps: 0,
            unrecoverable_gap_total_us: 0,
            boundary_step_count: 0,
            boundary_step_max: 0.0,
            underruns: 0,
            underrun_total_us: 0,
            underrun_max_us: 0,
            stretch_unavailable_frames: 0,
        }
    }

    /// 鳴らした音の実績を 1 つ記録する
    ///
    /// `play` は [`crate::playout::scheduler::AudioPlayoutScheduler::commit`] が返す値である。
    /// 時間圧縮・時間伸長・サンプルへの丸めを適用して出力へ積んだ後に記録すること。
    /// 余裕と遅れは、時間軸が決めた再生予定時刻との差である。到着基準で鳴らした音でも、
    /// 時間軸が予定を決めていればその予定との差を記録する (音が予定よりどれだけ遅れて
    /// 鳴っているかを読むため)。到着から鳴り始めるまでの時間は、予定の有無に関係なく
    /// 記録する。
    ///
    /// 停止台帳には `[start_at_us, start_at_us + played_us)` の区間を入れる。
    /// `output_position_us` は、予約と同じ出力の軸で出力が実際に鳴らした位置であり、
    /// これより前に鳴り終わった区間を台帳から刈る (到着の時刻では刈らない)。台帳の区間は
    /// `pending_us` / `pending_end_us` と、停止時に切った長さ (`record_stopped`) の元になる。
    pub fn record_play(&mut self, play: AudioPlayoutPlay, output_position_us: i64) {
        let duration_us = play.played_us.max(0);
        self.record_play_plan(play, duration_us);
        let interval = self.reservation_interval(play.start_at_us, duration_us, output_position_us);
        self.append_pending(interval);
    }

    /// 既に決まった空きへの差し込みを出力へ送ったことを記録する
    ///
    /// `repair_id` は、出力の応答 ([`AudioPlayoutTimingStats::record_repair_result`]) と
    /// 対応づけるための呼び出し側の予約 ID である。同じ長さの差し込みが続いても取り違え
    /// ないよう、長さや位置ではなくこの ID で引く。応答を待っている間に同じ ID を渡すと、
    /// 前の記録を置き換える。
    ///
    /// `play` の `played_us` は送った媒体の長さであり、`start_at_us` は差し込む空きの開始
    /// (出力の軸) である。`basis` には、差し込む空きを作ったときの計画を渡す (遅れて届いた
    /// ことをきっかけに開始を決め直したわけではないため)。鳴らすと決めた音の数と長さ
    /// ([`AudioPlayoutTimingSnapshot::played_frames`] / `played_us`) と分布は送った時点で
    /// 記録し、停止台帳へは出力の受理が分かるまで入れない。
    ///
    /// 応答を待つ差し込みは [`MAX_PENDING_RESERVATIONS`] 件までであり、超えたら最も古い
    /// 記録を捨てる (捨てた記録への応答は無視する)。
    pub fn record_repair_scheduled(
        &mut self,
        repair_id: u64,
        play: AudioPlayoutPlay,
        output_position_us: i64,
    ) {
        let duration_us = play.played_us.max(0);
        self.repair_scheduled_frames = self.repair_scheduled_frames.saturating_add(1);
        self.record_play_plan(play, duration_us);
        let interval = self.reservation_interval(play.start_at_us, duration_us, output_position_us);
        let repair = PendingRepair {
            repair_id,
            serial: self.next_repair_serial,
            interval,
            duration_us,
            state: RepairState::Awaiting,
            captured: false,
        };
        self.next_repair_serial = self.next_repair_serial.saturating_add(1);
        // 同じ ID の記録は、記録した順の位置を保ったまま置き換える
        if let Some(existing) = self
            .awaiting_repairs
            .iter_mut()
            .find(|existing| existing.repair_id == repair_id)
        {
            *existing = repair;
        } else {
            self.awaiting_repairs.push_back(repair);
        }
        if self.awaiting_repairs.len() > MAX_PENDING_RESERVATIONS {
            self.awaiting_repairs.pop_front();
        }
    }

    /// 差し込みへの出力の応答を記録する
    ///
    /// 受理された差し込みだけを停止台帳へ入れる。ただし、応答の前に再生を止めていた
    /// ([`AudioPlayoutTimingStats::record_stopped`]) 差し込みと、受理が分かった時点で既に
    /// 鳴り終わっている差し込みは入れない。拒否された差し込みは
    /// [`AudioPlayoutTimingSnapshot::repair_rejected_frames`] と `repair_rejected_us` に
    /// だけ数え、鳴らさなかった音には数えない (停止の後に届いた拒否も数える)。
    ///
    /// 応答を待っていない ID (既に応答した、捨てた、
    /// [`AudioPlayoutTimingStats::discard_unconfirmed_repairs`] の後に届いた) は無視する。
    pub fn record_repair_result(&mut self, repair_id: u64, accepted: bool) {
        let Some(index) = self
            .awaiting_repairs
            .iter()
            .position(|repair| repair.repair_id == repair_id)
        else {
            return;
        };
        let Some(repair) = self.awaiting_repairs.remove(index) else {
            return;
        };
        if !accepted {
            self.repair_rejected_frames = self.repair_rejected_frames.saturating_add(1);
            self.repair_rejected_us = self.repair_rejected_us.saturating_add(repair.duration_us);
            return;
        }
        if repair.state != RepairState::Awaiting {
            // 停止の期限を過ぎてから届いた受理で、次の停止へ予約を戻さない
            return;
        }
        if repair.captured {
            self.accepted_repair_serials.push_back(repair.serial);
            if self.accepted_repair_serials.len() > MAX_PENDING_RESERVATIONS {
                self.accepted_repair_serials.pop_front();
            }
        }
        self.append_pending(repair.interval);
    }

    /// 鳴らさなかった音を記録する
    ///
    /// 音が捨てられた時刻で数える。予定と到着の両方が分かるときだけ、捨てた時点の余裕を
    /// 残す。停止台帳は刈らない (捨てた時刻は出力が鳴らした位置ではないため)。
    pub fn record_miss(&mut self, miss: AudioPlayoutMiss) {
        let slack_us = match (miss.target_us, miss.arrival_us) {
            (Some(target_us), Some(arrival_us)) => Some(target_us.saturating_sub(arrival_us)),
            _ => None,
        };
        self.add_miss(miss.at_us, miss.reason, miss.duration_us, slack_us);
    }

    /// 鳴らさずに再生を止めた分を記録する
    ///
    /// 予約済みでまだ鳴り始めていない音は、音声の出力を閉じる (再生の停止、購読の解除) と
    /// 鳴らないまま切り捨てられる。ここで数えないと、この分はどの統計にも現れない。既に
    /// 鳴り始めている音は、残りの長さだけを数える。
    ///
    /// `at_us` は記録の時刻 ([`AudioMissEvent::at_us`] に残る) であり、`position_us` は
    /// 予約と同じ出力の軸で出力が実際に鳴らした位置である。残りは `position_us` で求める。
    /// 停止台帳は空になり、応答を待っている差し込みは、後から受理が届いても台帳へ戻さない
    /// (拒否が届けば [`AudioPlayoutTimingSnapshot::repair_rejected_frames`] に数える)。
    pub fn record_stopped(&mut self, at_us: i64, position_us: i64) {
        self.prune_pending(position_us);
        // 数えながら一覧を書き換えられないため、いったん取り出す
        let pending = core::mem::take(&mut self.pending);
        for interval in &pending {
            let remaining_us = interval.remaining_us(position_us);
            if remaining_us <= 0 {
                continue;
            }
            self.add_miss(at_us, AudioMissReason::Stopped, remaining_us, None);
        }
        for repair in &mut self.awaiting_repairs {
            repair.state = RepairState::Stopped;
        }
    }

    /// 観測値を求める
    ///
    /// 窓は `now_us` から遡る。窓の外に出た記録は分布から落とすが、累積の数と長さと直近の
    /// 値は残る。
    pub fn snapshot(&mut self, now_us: i64) -> AudioPlayoutTimingSnapshot {
        self.prune(now_us);
        let mut snapshot = AudioPlayoutTimingSnapshot::default();
        if let Some(play) = &self.last_play {
            snapshot.last_target_us = play.target_us;
            snapshot.last_arrival_us = Some(play.arrival_us);
            snapshot.last_start_us = Some(play.start_us);
            snapshot.last_slack_us = play.slack_us;
            snapshot.last_start_delay_us = Some(play.start_delay_us);
            snapshot.last_lateness_us = play.lateness_us;
        }
        snapshot.slack_us = summarize_timings(&self.slacks_us.current());
        snapshot.start_delay_us = summarize_timings(&self.start_delays_us.current());
        snapshot.lateness_us = summarize_timings(&self.latenesses_us.current());
        snapshot.played_frames = self.played_frames;
        snapshot.played_us = self.played_us;
        snapshot.repair_scheduled_frames = self.repair_scheduled_frames;
        snapshot.repair_rejected_frames = self.repair_rejected_frames;
        snapshot.repair_rejected_us = self.repair_rejected_us;
        snapshot.arrival_planned_frames = self.arrival_planned_frames;
        snapshot.missed_frames = self.missed_frames;
        snapshot.missed_us = self.missed_us;
        snapshot.missed_by_reason = self.missed_totals;
        snapshot.recent_misses = self.recent_misses.clone();
        snapshot.gaps = self.gaps;
        snapshot.gap_total_us = self.gap_total_us;
        snapshot.gap_max_us = self.gap_max_us;
        snapshot.unrecoverable_gaps = self.unrecoverable_gaps;
        snapshot.unrecoverable_gap_total_us = self.unrecoverable_gap_total_us;
        snapshot.boundary_step_count = self.boundary_step_count;
        snapshot.boundary_step_max = self.boundary_step_max;
        snapshot.underruns = self.underruns;
        snapshot.underrun_total_us = self.underrun_total_us;
        snapshot.underrun_max_us = self.underrun_max_us;
        snapshot.stretch_unavailable_frames = self.stretch_unavailable_frames;
        snapshot
    }

    /// 時間圧縮と補間を使えないサンプルレートの音を 1 つ数える
    ///
    /// 4 kHz へ間引くフィルタの表に無いサンプルレート (96 kHz など) では、ピッチの
    /// 周期を求められないため周期単位の時間圧縮も補間も働かない。24 kHz と 44.1 kHz は
    /// 解析用の信号だけを 48 kHz の格子へ換算して周期を求めるため使える。落ちずに
    /// 「操作しない」を返すので、この数が増えていることで気付く。鳴らす側が、復号した音を
    /// 鳴らす組み立てへ渡す時点で
    /// [`is_time_stretch_available`](crate::playout::stretch::is_time_stretch_available) を
    /// 確かめて呼ぶ。数えるだけで鳴らし方は変えない
    pub fn record_stretch_unavailable(&mut self) {
        self.stretch_unavailable_frames += 1;
    }

    /// 出力の穴として残した区間を 1 つ記録する
    ///
    /// 呼び出し側が、隙間の全長から実際に補間で埋めた長さを引いた残りを渡す。予約できる
    /// 最も早い時刻より前だった長さは `unrecoverable_us` として別に数える
    /// (`unrecoverable_us` は `uncovered_us` に含まれる)。0 以下の長さは数えない。購読の
    /// 開始 ([`AudioPlayoutTimingStats::reset`]) からの累積である。
    ///
    /// moqt-rs だけが持つ記録である。moqt-rs の出力は FIFO であり、隙間は書き込みの前に
    /// 材料化し、補間する長さは予約の時点で決めるため、その時点の値をここで数える。moqt-js
    /// は出力側で実際の欠落だけを補間するようになり、予約の時点で数える `recordGap` を
    /// 撤去した (出力側が描画した値は [`AudioPlayoutTimingStats::record_rendered_gap`] で
    /// 数える)。
    pub fn record_gap(&mut self, gap: AudioPlayoutGap) {
        let uncovered_us = gap.uncovered_us.max(0);
        if uncovered_us == 0 {
            return;
        }
        self.gaps += 1;
        self.gap_total_us = self.gap_total_us.saturating_add(uncovered_us);
        self.gap_max_us = self.gap_max_us.max(uncovered_us);
        let unrecoverable_us = uncovered_us.min(gap.unrecoverable_us.max(0));
        if unrecoverable_us > 0 {
            self.unrecoverable_gaps += 1;
            self.unrecoverable_gap_total_us = self
                .unrecoverable_gap_total_us
                .saturating_add(unrecoverable_us);
        }
    }

    /// 出力側が実際に描画した未補間区間を反映する
    ///
    /// 補間を予約した長さではなく、出力が実際に描画した未補間の長さと回数と最大を渡す。
    /// 同じ未補間区間が続いた通知では、回数を 0 にして長さと最大だけを更新する。
    /// moqt-rs の現行の出力は `raw_player` へ書き込む前の隙間の材料化であり、この計器は
    /// 呼び出し側が実際に書き込んだ PCM を測ったときに使う。予約の時点の判定ではないため、
    /// 予約できなかった区間の計器 (`unrecoverable_gaps`) には数えない。負の長さは無視する。
    /// moqt-js の `recordRenderedGap` に対応する。
    pub fn record_rendered_gap(&mut self, uncovered_us: i64, count: u64, maximum_us: i64) {
        if uncovered_us < 0 || maximum_us < 0 {
            return;
        }
        self.gaps = self.gaps.saturating_add(count);
        self.gap_total_us = self.gap_total_us.saturating_add(uncovered_us);
        self.gap_max_us = self.gap_max_us.max(maximum_us);
    }

    /// 出力側が描画したバッファ境界の段差を反映する
    ///
    /// 段差の最大 (PCM の振幅。0〜1) と、記録した回数を渡す。負の値は無視する。
    /// moqt-js の `recordRenderedBoundary` に対応する。
    pub fn record_rendered_boundary(&mut self, maximum: f32, count: u64) {
        if !maximum.is_finite() || maximum < 0.0 {
            return;
        }
        self.boundary_step_max = self.boundary_step_max.max(maximum);
        self.boundary_step_count = self.boundary_step_count.saturating_add(count);
    }

    /// 停止台帳で最後に鳴り終わる予約の位置 (マイクロ秒)。鳴り終わっていない予約が無ければ
    /// None
    ///
    /// 停止時に「あとどれだけ待てば予約済みが鳴り終わるか」を決めるのに使う。位置は予約と
    /// 同じ出力の軸であり、`position_us` はその軸で出力が実際に鳴らした位置である。応答を
    /// 待っている差し込みは含まない。moqt-js の `pendingEndMs` に対応する。
    pub fn pending_end_us(&mut self, position_us: i64) -> Option<i64> {
        self.prune_pending(position_us);
        self.pending.iter().map(|interval| interval.end_us).max()
    }

    /// 停止台帳の、まだ鳴り終わっていない長さ (マイクロ秒)
    ///
    /// 停止した時点で切ることになる量である。`position_us` は予約と同じ出力の軸で出力が
    /// 実際に鳴らした位置である。応答を待っている差し込みは含まない
    /// ([`AudioPlayoutTimingStats::capture_pending_us`] を参照)。moqt-js の `pendingMs` に
    /// 対応する。
    pub fn pending_us(&mut self, position_us: i64) -> i64 {
        self.prune_pending(position_us);
        self.pending.iter().fold(0i64, |total_us, interval| {
            total_us.saturating_add(interval.remaining_us(position_us))
        })
    }

    /// drain を始めた時点の出力位置と予約残を保持する
    ///
    /// 停止台帳の残り ([`AudioPlayoutTimingStats::pending_us`]) と、いま応答を待っている
    /// 差し込みを保持した値を返す。返した値を
    /// [`AudioPlayoutTimingStats::captured_pending_us`] へ渡すと、応答を待っていた差し込みの
    /// うち、その時点までに受理が分かった分を足して読める。moqt-js の `capturePendingMs`
    /// (読み出す関数を返す) に対応する。
    pub fn capture_pending_us(&mut self, position_us: i64) -> AudioPendingCapture {
        let confirmed_us = self.pending_us(position_us);
        let mut repairs = Vec::new();
        for repair in &mut self.awaiting_repairs {
            if repair.state != RepairState::Awaiting {
                continue;
            }
            repair.captured = true;
            repairs.push(CapturedRepair {
                serial: repair.serial,
                interval: repair.interval,
            });
        }
        AudioPendingCapture {
            position_us,
            confirmed_us,
            repairs,
        }
    }

    /// [`AudioPlayoutTimingStats::capture_pending_us`] で保持した予約残を読む (マイクロ秒)
    ///
    /// 保持した時点の停止台帳の残りに、保持した時点で応答を待っていた差し込みのうち、
    /// 呼んだ時点までに受理が分かったものの残りを足す。差し込みの残りは、受理が分かった
    /// 時点ではなく保持した時点の出力位置で求める。応答の前に再生を止めた差し込み、拒否
    /// された差し込み、応答を待たずに捨てた差し込み
    /// ([`AudioPlayoutTimingStats::discard_unconfirmed_repairs`]、上限を超えて捨てた記録) は
    /// 足さない。保持した後に受理が分かった差し込みは、直近の
    /// [`MAX_PENDING_RESERVATIONS`] 件まで遡って探す。
    pub fn captured_pending_us(&self, capture: &AudioPendingCapture) -> i64 {
        capture
            .repairs
            .iter()
            .filter(|repair| self.accepted_repair_serials.contains(&repair.serial))
            .fold(capture.confirmed_us, |total_us, repair| {
                total_us.saturating_add(repair.interval.remaining_us(capture.position_us))
            })
    }

    /// 出力の応答を待っている差し込みがあるか
    ///
    /// 応答の前に再生を止めた ([`AudioPlayoutTimingStats::record_stopped`]) 差し込みは
    /// 含まない。drain は、これが false になるまで待つ。
    pub fn has_unconfirmed_repairs(&self) -> bool {
        self.awaiting_repairs
            .iter()
            .any(|repair| repair.state == RepairState::Awaiting)
    }

    /// 停止台帳を出力の座標ごと捨てる
    ///
    /// 別の出力へ停止台帳の座標を持ち越さないために、出力を取り直すときに呼ぶ。刈った位置も
    /// 忘れ、応答を待っている差し込みも捨てる
    /// ([`AudioPlayoutTimingStats::discard_unconfirmed_repairs`])。累積や予定時刻の計器は
    /// そのまま残す。
    pub fn clear_reservations(&mut self) {
        self.pending.clear();
        self.pruned_position_us = None;
        self.discard_unconfirmed_repairs();
    }

    /// 応答を待っている差し込みを捨てる
    ///
    /// 出力を手放した後に届く応答で停止台帳を更新しないために呼ぶ。捨てた差し込みへの応答は
    /// 受理でも拒否でも無視する。
    pub fn discard_unconfirmed_repairs(&mut self) {
        self.awaiting_repairs.clear();
    }

    /// 出力が枯れた区間を 1 つ記録する
    ///
    /// 呼び出し側が枯れが明けたときに 1 回だけ、枯れていた長さ (`underrun_us`) で呼ぶ。
    /// 0 以下の長さは枯れていないため数えない。アンダーランは事後には埋められないため、
    /// 長さは再生予算を増やす根拠として読む。購読の開始
    /// ([`AudioPlayoutTimingStats::reset`]) からの累積である。
    pub fn record_underrun(&mut self, underrun_us: i64) {
        let underrun_us = underrun_us.max(0);
        if underrun_us == 0 {
            return;
        }
        self.underruns += 1;
        self.underrun_total_us = self.underrun_total_us.saturating_add(underrun_us);
        self.underrun_max_us = self.underrun_max_us.max(underrun_us);
    }

    /// 記録をすべて捨てて初期状態に戻す (購読のやり直し)
    ///
    /// 停止台帳と応答を待つ差し込みも捨てる ([`AudioPlayoutTimingStats::clear_reservations`])。
    /// reset より前に取得した [`AudioPendingCapture`] は、reset までに受理が分かった差し込み
    /// だけを足す (reset の後に届いた応答は無視するため)。
    pub fn reset(&mut self) {
        self.slacks_us.clear();
        self.start_delays_us.clear();
        self.latenesses_us.clear();
        self.last_play = None;
        self.clear_reservations();
        self.played_frames = 0;
        self.played_us = 0;
        self.repair_scheduled_frames = 0;
        self.repair_rejected_frames = 0;
        self.repair_rejected_us = 0;
        self.arrival_planned_frames = 0;
        self.missed_frames = 0;
        self.missed_us = 0;
        self.missed_totals = AudioMissTotals::default();
        self.recent_misses.clear();
        self.gaps = 0;
        self.gap_total_us = 0;
        self.gap_max_us = 0;
        self.unrecoverable_gaps = 0;
        self.unrecoverable_gap_total_us = 0;
        self.boundary_step_count = 0;
        self.boundary_step_max = 0.0;
        self.underruns = 0;
        self.underrun_total_us = 0;
        self.underrun_max_us = 0;
        self.stretch_unavailable_frames = 0;
    }

    /// 鳴らすと決めた音の予定と長さを、数と分布へ記録する
    ///
    /// 通常の音と差し込みの両方で使う。停止台帳は別に扱う (差し込みは受理が分かるまで
    /// 台帳へ入れないため)。
    fn record_play_plan(&mut self, play: AudioPlayoutPlay, duration_us: i64) {
        let start_delay_us = play.start_at_us.saturating_sub(play.arrival_us);
        let slack_us = play
            .target_start_us
            .map(|target_us| target_us.saturating_sub(play.arrival_us));
        // 前の音の終わりへ揃えるスナップで、音が予定より最大 0.5 ms 早く鳴ることがある。
        // scheduler の遅れ (AudioPlayoutScheduler::lateness_us) と同じく 0 で丸める
        let lateness_us = play
            .target_start_us
            .map(|target_us| play.start_at_us.saturating_sub(target_us).max(0));
        self.start_delays_us.push(play.arrival_us, start_delay_us);
        if play.basis == AudioPlayoutBasis::Arrival {
            // 到着基準の計画に載せた音である (時間軸が予定を決めていても使っていない)
            self.arrival_planned_frames = self.arrival_planned_frames.saturating_add(1);
        }
        if let (Some(slack_us), Some(lateness_us)) = (slack_us, lateness_us) {
            self.slacks_us.push(play.arrival_us, slack_us);
            self.latenesses_us.push(play.arrival_us, lateness_us);
        }
        self.last_play = Some(LastPlayRecord {
            target_us: play.target_start_us,
            arrival_us: play.arrival_us,
            start_us: play.start_at_us,
            slack_us,
            start_delay_us,
            lateness_us,
        });
        self.played_frames = self.played_frames.saturating_add(1);
        self.played_us = self.played_us.saturating_add(duration_us);
    }

    /// 停止台帳へ入れる区間を作る
    ///
    /// 鳴り終わった予約を落とすときも、新しい予約と同じ出力の座標 (`output_position_us`) を
    /// 使う。
    fn reservation_interval(
        &mut self,
        start_us: i64,
        duration_us: i64,
        output_position_us: i64,
    ) -> ReservationInterval {
        self.prune_pending(output_position_us);
        ReservationInterval {
            start_us,
            end_us: start_us.saturating_add(duration_us),
        }
    }

    /// 窓より古い記録を分布から落とす
    fn prune(&mut self, now_us: i64) {
        let min_at_us = now_us.saturating_sub(self.window_us);
        self.slacks_us.prune(min_at_us);
        self.start_delays_us.prune(min_at_us);
        self.latenesses_us.prune(min_at_us);
    }

    /// 出力が `position_us` まで鳴らした時点で、鳴り終わった予約を停止台帳から落とす
    ///
    /// 刈った位置より戻った位置では刈らない (出力の位置は単調に進むため、戻った値は古い
    /// 観測である)。
    fn prune_pending(&mut self, position_us: i64) {
        if self
            .pruned_position_us
            .is_some_and(|pruned_us| position_us <= pruned_us)
        {
            return;
        }
        self.pruned_position_us = Some(position_us);
        self.pending
            .retain(|interval| interval.end_us > position_us);
    }

    /// 停止台帳へ区間を追加する
    ///
    /// 刈った位置より前に鳴り終わる区間 (受理が描画より遅く届いた差し込みなど) は追加
    /// しない。台帳が上限 ([`MAX_PENDING_RESERVATIONS`]) に達していたら、古い 4 分の 1 を
    /// まとめて捨ててから追加する (出力の位置を観測できない場合だけの保護であり、毎回は
    /// 詰め直さない)。
    fn append_pending(&mut self, interval: ReservationInterval) {
        if self
            .pruned_position_us
            .is_some_and(|pruned_us| interval.end_us <= pruned_us)
        {
            return;
        }
        if self.pending.len() >= MAX_PENDING_RESERVATIONS {
            self.pending.drain(..MAX_PENDING_RESERVATIONS / 4);
        }
        self.pending.push(interval);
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
        self.missed_us = self.missed_us.saturating_add(duration_us);
        let total = self.missed_totals.get_mut(reason);
        total.count += 1;
        total.duration_us = total.duration_us.saturating_add(duration_us);
        self.recent_misses.push(AudioMissEvent {
            at_us,
            reason,
            duration_us,
            slack_us,
        });
        // 上限を超えたら古い方から捨てる
        if self.recent_misses.len() > MAX_RECENT_AUDIO_MISSES {
            self.recent_misses.remove(0);
        }
    }
}

impl Default for AudioPlayoutTimingStats {
    fn default() -> Self {
        Self::new()
    }
}
