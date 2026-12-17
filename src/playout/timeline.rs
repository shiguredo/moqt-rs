//! 受信した音声と映像を鳴らす・表示する時刻を決める共通の時間軸
//!
//! 送信側の TIMESTAMP (LOC の TIMESTAMP) と受信側の時計を結び、トラックごとの遅れを
//! 足した「鳴らす時刻・表示する時刻」を返す。表示時刻は
//! 「TIMESTAMP + 基準の遅れ + 表示の遅れ」であり、音声と映像で同じ式を使うため、
//! A/V の同期はトラックごとの遅れの差だけで決まる。時計もデバイスも触らず、時刻は
//! すべて呼び出し側が引数で渡す。
//!
//! 同じ render group の track は同じ `targetLatency` を持ち (draft-ietf-moq-msf-02 §5.2.9)、
//! 同時に描画するよう設計されている (§5.2.12)。LOC の TIMESTAMP は Timescale が無ければ
//! Unix epoch マイクロ秒の壁時計である (draft-ietf-moq-loc-05 §2.3.1.1)。どちらも draft で
//! あり、節番号と規定は将来変わり得る。
//!
//! - 基準の遅れ: トラックごとの (復号の出力の時刻 − TIMESTAMP) の直近 10 秒の最小値。
//!   受信側と送信側の時計のずれと、経路と復号の最小遅延を含む。遅れは到着ではなく
//!   復号の出力の時刻で測る (表示できる時刻には復号の時間も含まれるため)
//! - 表示の遅れ: トラックごとの jitter buffer の遅延と、`targetLatency` を総遅延として
//!   使うために必要な待ちの大きい方
//!   - 音声は直近 2 秒の到着の揺らぎの百分位 (上限 [`TIMELINE_ARRIVAL_DELAY_US`]) と、
//!     繰り返す遅着を約 30 秒覚える推定 (上限は表示の遅れの上限) の大きい方を、直近 1 秒
//!     の実出力の先行量の p95 に足し、設定した下限 ([`TimelineConfig::audio_min_delay_us`]、
//!     既定 [`TIMELINE_AUDIO_DELAY_FLOOR_US`]) とも比べた自動予算にする
//!   - `targetLatency` は基準の遅れを差し引いた待ちとして加え、表示の遅れの上限で切る。
//!     基準の遅れが負のときは TIMESTAMP からの相対の下限として扱う
//!   - 映像は到着の揺らぎの百分位を使う。百分位は配信 fps から決め、表示時刻の後に
//!     届くフレームが 1 秒に 1 枚までになる値
//!     ([`playout_delay_percentile`]) と下限の大きい方である
//!   - 追いつき中と停滞後のまとめた復号を分布へ混ぜない。古い観測が窓から消えたら
//!     必要値へ戻す
//! - A/V 同期: 基準を共有できるときは、先行する側を後行側と同じ表示時刻へ揃える
//!   (観測のたび)。合わせる量は「基準の遅れ + 表示の遅れ」の差そのものであり、過去に
//!   足した補償を下限として保持しない。基準を共有できない場合だけ、音声の到着予算へ
//!   [`TIMELINE_SYNC_MIN_DELTA_US`] の許容幅を残して映像を合わせる
//! - 同期の根拠: どちらの合わせ方も、両方のトラックに新しい復号の出力の観測が要る。観測は
//!   フレーム間隔から決まる寿命 ([`TIMELINE_SYNC_OBSERVATION_MIN_LIFETIME_US`] 〜
//!   [`TIMELINE_SYNC_OBSERVATION_MAX_LIFETIME_US`]) で失効し、失効から戻ったトラックは
//!   通常の周期で届くことを確かめ直すまで使わない。停止した相手に向けて足した補償は、
//!   失効した時刻から毎秒 [`TIMELINE_DELAY_DECAY_US_PER_SECOND`] までで戻す。鮮度と保持は、
//!   復号の出力と音声の出力時計の観測だけで進む単調な観測時計で測る
//! - 基準を共有しない判定: 2 つのトラックの基準の差が、表示の遅れの上限から求まる
//!   閾値を超えたときと、差が [`TIMELINE_BASE_DRIFT_US`] を超えて動き続けている
//!   (TIMESTAMP が壁時計からずれている) ときである。共有しない間は、その時点までに
//!   足した分を戻す
//! - 基準を共有できない側が音声のときは、同期をやめずに映像だけを音声の到着基準の遅れ
//!   ([`PlayoutTimeline::audio_arrival_delay_us`]) へ合わせる。合わせないと相対関係を
//!   見る相手がいなくなり、音声と映像が別々の基準で並ぶ
//! - いったん共有をやめたら [`TIMELINE_BASE_UNSHARED_HOLD_US`] の間は戻さない。ただし
//!   解除の原因が去って差が戻った状態が [`TIMELINE_BASE_UNSHARED_RELEASE_US`] 続いたら、
//!   往復の恐れが無いため保持を待たずに戻す
//! - 遅延の内訳 (基準の遅れ、jitter buffer の遅延、足した分、共有できているかとその理由、
//!   差の動き、音声の自動予算) は [`PlayoutTimeline::delay_breakdown`] が返す
//!
//! 時刻の単位はすべてマイクロ秒 (i64) である。moqt-js はミリ秒の浮動小数で計算するが、
//! 本実装はマイクロ秒の整数で計算する。比較はすべてマイクロ秒で厳密に行い、整数化の差は
//! 1 マイクロ秒未満に収める (切り捨て・四捨五入のどちらを使うかは各所のコメントに書く)。
//! 例外は出力の残差の平滑化 (再帰フィルタ) であり、切り捨てを続けると定常状態で下振れが
//! 積もるため四捨五入する (差は 1 マイクロ秒未満)。

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::playout::jitter_estimator::AudioJitterEstimator;
use crate::playout::output_sync::{AudioOutputMediaPosition, AudioOutputSkew};
use crate::playout::window::TimedWindow;

mod config;
mod sync;

/// 基準の遅れを求める直近の窓 (マイクロ秒)
pub const TIMELINE_WINDOW_US: i64 = 10_000_000;

/// 到着の揺らぎを使う窓 (マイクロ秒)
///
/// 時計の基準の 10 秒と分け、一度の停滞を保持し続けない。
pub const TIMELINE_JITTER_WINDOW_US: i64 = 2_000_000;

/// 実出力の先行量の百分位を求める窓 (マイクロ秒)
pub(crate) const TIMELINE_AUDIO_OUTPUT_LEAD_WINDOW_US: i64 = 1_000_000;

/// 到着基準で並べた実出力の深さを使う窓 (マイクロ秒)
pub(crate) const TIMELINE_AUDIO_ARRIVAL_DELAY_WINDOW_US: i64 = 1_000_000;

/// TIMESTAMP と壁時計の関係が基準からこれ以上離れたら基準を取り直す (マイクロ秒)
///
/// 配信元の切り替えや、配信が長く止まったあとの再開で基準が古くなるのを避ける。
pub const TIMELINE_DISCONTINUITY_US: i64 = 2_000_000;

/// 表示時刻の後に届くことを許すフレームの数 (1 秒あたり)
///
/// 表示時刻の後に届いたフレームはその表示周期に描けず、止まりになる。見る側が感じるのは
/// 1 秒あたりの止まりの数であり、同じ割合で遅れを許すと配信 fps が高いほど止まりが
/// 増える。許す数を 1 秒あたりで決め、再生遅延の目標にする揺らぎの百分位を配信 fps から
/// 求める ([`playout_delay_percentile`])。
pub(crate) const TIMELINE_LATE_FRAMES_PER_SECOND: i64 = 1;

/// 再生遅延の目標にする揺らぎの百分位の下限 (100 万分率)
///
/// 配信 fps が低い (20 fps 以下) と 1 秒に 1 枚は 5% を超えるため、95% のフレームは
/// 表示時刻までに届く長さを保つ。経路のまれな大きな遅延の跳ね (数分に数回、300 ms
/// 前後) まで吸収しようとすると、常に大きく遅れて表示することになるため、百分位は
/// 100% にしない。
pub const TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM: i64 = 950_000;

/// 100 万分率で表した 95% の百分位
///
/// 実出力の先行量の p95 に使う。
pub(crate) const TIMELINE_P95_PERCENTILE_PPM: i64 = 950_000;

/// 表示の遅れの上限の既定値 (ミリ秒)
pub const TIMELINE_MAX_PRESENTATION_DELAY_MS: i64 = 500;

/// 映像の表示待ちのキューの上限のうち、揺らぎで一時的に増える分として空けておく枚数
///
/// 表示の遅れは (キューの上限 − この枚数) 枚分のフレーム間隔までに抑える。フレーム
/// 間隔が短いほど長く待てない。
pub const TIMELINE_QUEUE_HEADROOM_FRAMES: usize = 4;

/// 2 つのトラックの基準の遅れの差の閾値の下限 (ミリ秒)
///
/// 閾値が 0 に近いと、同期の制御と解除を往復して基準の学習と並べ直しが繰り返し
/// 起きるため、下限を置く。
pub const TIMELINE_MIN_BASE_DIFFERENCE_MS: i64 = 100;

/// フレーム間隔の中央値を求めるために保持する TIMESTAMP の差の数
pub(crate) const TIMELINE_FRAME_INTERVAL_SAMPLES: usize = 32;

/// 同期の根拠に使う観測の寿命の下限 (マイクロ秒)
///
/// 観測の寿命は「フレーム間隔 × [`TIMELINE_SYNC_OBSERVATION_LIFETIME_FRAMES`]」を
/// この値と [`TIMELINE_SYNC_OBSERVATION_MAX_LIFETIME_US`] の間に切った長さである。
/// 一時的に 1〜2 枚欠けても同期を外さないため、通常は最大の表示予算
/// ([`TIMELINE_MAX_PRESENTATION_DELAY_MS`]) まで待つ。
pub const TIMELINE_SYNC_OBSERVATION_MIN_LIFETIME_US: i64 = 500_000;

/// 同期の根拠に使う観測の寿命の上限 (マイクロ秒)
///
/// 低 fps のときも数周期を許すが、長い無着の許容には上限を置く。フレーム間隔がまだ
/// 分からない 1 枚目もこの長さを許し、低 fps の最初の間隔を測れるようにする。
pub const TIMELINE_SYNC_OBSERVATION_MAX_LIFETIME_US: i64 = 5_000_000;

/// 同期の根拠に使う観測の寿命に含めるフレーム間隔の数
pub const TIMELINE_SYNC_OBSERVATION_LIFETIME_FRAMES: i64 = 3;

/// 実績を A/V のずれの推定に使う期間 (マイクロ秒)
pub const TIMELINE_SKEW_WINDOW_US: i64 = 1_000_000;

/// 出力の残差を平滑化する時定数 (マイクロ秒)
///
/// 単発の予約の揺れを抑え、数フレームで追従する。
/// [`PlayoutTimeline::record_presentation_with_target`] の重み
/// `elapsed / (SMOOTHING + elapsed)` に使う。
const TIMELINE_AUDIO_PLAYOUT_CORRECTION_SMOOTHING_US: i64 = 250_000;

/// 追いつき中かを確かめる間隔 (マイクロ秒)
pub(crate) const TIMELINE_CATCH_UP_CHECK_INTERVAL_US: i64 = 250_000;

/// 追いつき中とみなす、間隔の間の基準の遅れの下がり幅 (マイクロ秒)
///
/// 実時間の 1.1 倍の速さで追いつく場合も 25 ms 下がる。live に追いついた後の経路の
/// 最小の遅延の変化 (数ミリ秒) より十分大きくする。
pub(crate) const TIMELINE_CATCH_UP_MIN_BASE_DROP_US: i64 = 20_000;

/// 基準を共有できない間に、同期の補償を戻す速さ (マイクロ秒 / 秒)
pub const TIMELINE_DELAY_DECAY_US_PER_SECOND: i64 = 20_000;

/// 基準を共有できないときに、音声の到着予算へ残す許容幅 (マイクロ秒)
///
/// 共有する媒体時刻が有効な経路では、先行する側を同じ表示時刻へ揃えるため、固定の先行量を
/// 残さない。この値は、音声の TIMESTAMP が信用できず映像だけを音声の到着基準へ合わせる
/// 場合にだけ使う。合わせる側と合わせられる側が同じ値へ収束しようとして制御が往復するのを
/// 防ぐための幅である。
///
/// libwebrtc の `video/stream_synchronization.cc` の `kMinDeltaMs` は 30 ms であるが、
/// 実リレーで測り直して 5 ms にした (2026-10-15)。実測 (実リレーの同じ条件で、不感帯だけを
/// 30 ms と 5 ms にして交互に 2 回、250 ms ごとに 60 秒観測。ずれは負が「音声が映像より
/// 遅れる」側) では、5 ms にするとずれの絶対値が 49 / 48 ms から 24 / 19 ms になった。
pub const TIMELINE_SYNC_MIN_DELTA_US: i64 = 5_000;

/// 実際に先行する側へ足してよい補償量 (マイクロ秒)
///
/// 基準の差には [`TIMELINE_MAX_COMPENSATED_DIFFERENCE_US`] の保護を掛け、同じ方向の
/// 既知のバッファ差は別に補償する。バッファが基準の差を相殺している場合、その分を
/// さらに予算へ足すことはしない。先行側は必ず両方を合成した実際の表示時刻から決める。
///
/// `buffer_difference_us` は「音声の自分の遅れ − 映像の自分の遅れ」である。
pub fn sync_compensation_limit_us(base_difference_us: i64, buffer_difference_us: i64) -> i64 {
    // JS の Math.sign(base + buffer) * buffer と同じ結果を、乗算を使わずに求める
    let total_difference_us = base_difference_us.saturating_add(buffer_difference_us);
    let allowance_us = if total_difference_us > 0 {
        buffer_difference_us.max(0)
    } else if total_difference_us < 0 {
        buffer_difference_us.saturating_neg().max(0)
    } else {
        0
    };
    TIMELINE_MAX_COMPENSATED_DIFFERENCE_US.saturating_add(allowance_us)
}

/// 音声の再生の遅れの下限の既定値 (マイクロ秒)
///
/// 到着基準で並べるときも、共有の時間軸で並べるときも、これより短くは並べない。揺らぎと
/// 実出力の先行量の合計がこの値を下回る間は、この値が自動予算になる。呼び出し側が
/// [`TimelineConfig::audio_min_delay_us`] で変えられる。基準を共有できないときは、映像を
/// この「到着 + 下限」へ合わせる ([`audio_arrival_delay_us`]) ため、値がずれると A/V の
/// 合わせ先がずれる。
///
/// 2026-10-15 の実リレーの実測 (60 秒の配信と購読、下限だけを変えて交互に 3 回) で決めた。
/// 適用中の目標は、当時の揺らぎの学習が下限を超えていなければ下限そのものになる:
///
/// | 下限 | 適用中の目標 | 鳴り始め p50 | 時間圧縮 / 60 秒 | 補間 | 基準の取り直し |
/// | --- | --- | --- | --- | --- | --- |
/// | 80 ms | 80 ms | 78.6〜95.3 ms | 5〜9 ms | 0〜17 ms | 0 |
/// | 50 ms | 50 ms | 45.6〜67.7 ms | 32〜65 ms | 0〜8 ms | 0 |
/// | 30 ms | 30〜40 ms | 34.6〜56.8 ms | 496〜1143 ms | 0〜48 ms | 3 回中 1 回で 2 |
///
/// 当時は直近 2 秒の揺らぎの百分位だけで予算を決めており、揺らぎの学習が下限を超えると
/// そちらが使われた (実測では jitter 100〜140 ms のとき適用中の目標は上限の 100 ms に
/// なり、下限の値は効かない)。現在は繰り返す遅着を約 30 秒覚える推定を別に持ち、その
/// 推定と実出力の先行量の和は表示の遅れの上限まで使う。下限は経路が静かなときに遅延を
/// 積まないための値である。50 ms は時間圧縮を 60 秒で 65 ms 以下 (鳴らす音の 0.1 % 程度) に
/// 保ったまま 80 ms より 30 ms 低く、30 ms は圧縮が 1 桁増えるため採らない。
pub const TIMELINE_AUDIO_DELAY_FLOOR_US: i64 = 50_000;

/// 時間圧縮を始める遅れの下限 (マイクロ秒)
///
/// [`PlayoutTimeline::compression_deadband_us`] が返す値の下限である。moqt-js の
/// `compressionDeadbandSeconds` の 0.005 秒に対応する。
pub const TIMELINE_MIN_COMPRESSION_DEADBAND_US: i64 = 5_000;

/// 音声の直近 2 秒の揺らぎと実出力の先行量の和の上限 (マイクロ秒)
///
/// 直近 2 秒の百分位は、経路の遅れの水準が上がった直後や TIMESTAMP の段差でも大きくなる。
/// その分を無制限に予算へ入れないための上限である。繰り返す遅着は、この上限とは別に
/// [`AudioJitterEstimator`] が約 30 秒の履歴から求め、表示の遅れの上限まで使う。
/// 呼び出し側 (音声を鳴らす時刻を決めるとき) と時間軸 (映像を合わせるとき) の両方が
/// [`audio_arrival_delay_us`] を使う。値がずれると A/V の合わせ先がずれる。
pub const TIMELINE_ARRIVAL_DELAY_US: i64 = 100_000;

/// 2 つのトラックの基準の差が、この幅を超えて動いたら時計がずれているとみなす (マイクロ秒)
///
/// 差が大きいだけなら「経路と復号の遅い側」であり、同期の制御で合わせられる。しかし差が
/// 動き続ける場合は経路の遅れではなく、片方の TIMESTAMP が壁時計からずれていくことを
/// 意味する。ずれ続ける差を合わせると、もう片方の表示の遅れが上限まで伸びて戻せない。
///
/// 実時間に対する時計の進み方の違いは 500 ppm (毎秒 0.5 ms) 未満であり、経路と復号の
/// 最小遅延の差も毎秒ミリ秒の桁でしか動かない。したがってこの幅 (5 秒で 50 ms = 毎秒
/// 10 ms) を超える動きは時計のずれとみなしてよい。
pub const TIMELINE_BASE_DRIFT_US: i64 = 50_000;

/// 基準の差の動きを見る窓 (マイクロ秒)
pub const TIMELINE_BASE_DRIFT_WINDOW_US: i64 = 5_000_000;

/// A/V 同期で補償する基準の差の上限 (マイクロ秒)
///
/// 基準には経路の最小遅延だけでなく、送信側の時計のずれも含まれる。後者に際限なく
/// 合わせないため、基準の差にだけ保護を掛ける。自分で決めたバッファの差と、出力の時計で
/// 測った残差は別に補償する ([`sync_compensation_limit_us`])。最終的な待ち時間はキューと
/// 表示の上限で切る。
pub const TIMELINE_MAX_COMPENSATED_DIFFERENCE_US: i64 = 100_000;

/// いったん基準を共有しないと決めた後、判定を戻さない時間 (マイクロ秒)
///
/// 閾値は「表示の遅れの上限 − そのトラックの遅延」で決まるため、jitter buffer の目標
/// 遅延が段差で動くたびに閾値も動く。往復のたびに、足した分を戻して (間に合わない
/// フレームを捨てる) すぐ足し直す (表示が待って止まる) ことになるため、しばらくは
/// 戻さない。
pub const TIMELINE_BASE_UNSHARED_HOLD_US: i64 = 30_000_000;

/// 解除の原因が去って差が戻った状態が、この時間続いたら保持を解除する (マイクロ秒)
///
/// 保持は「差が同じ水準のままで、表示の遅れの上限から決まる閾値だけが動く」場合に必要で
/// ある ([`TIMELINE_BASE_UNSHARED_HOLD_US`])。逆に、解除の原因が去って差が戻ったなら、
/// 同じ水準へ留まる理由は無い。戻ったかどうかは、動きの判定が解けていること・直近に
/// 往復していないこと・差が閾値の内側にあること・差が水準へ戻っていることで見る
/// (`can_release_unshared_hold`)。
///
/// 実測 (CI の 4 vCPU の runner) では、購読の直後に relay の cache から届いた分を
/// まとめて復号している間だけ差が 1 秒近く開き、復号が実時間に追いつくと 5 ms 前後へ
/// 戻った。この一過性の動きで解除した後、30 秒の保持がそのまま効き、25 秒の観測が
/// すべて解除のままになった。続ける時間は、実リレーの観測が解除の判断を待たない長さ
/// (差の記録の間隔の 8 回分) にする。
pub const TIMELINE_BASE_UNSHARED_RELEASE_US: i64 = 2_000_000;

/// 基準の差がこれ以下の変化なら「動いていない」とみなす幅 (マイクロ秒)
pub const TIMELINE_BASE_DIFFERENCE_QUIET_US: i64 = 5_000;

/// 動きが止まってから、落ち着いた水準を観測したとみなすまでの時間 (マイクロ秒)
///
/// 購読の直後は、relay の cache から届いた分と購読を始めるまでにたまった分をまとめて
/// 復号しており、基準の遅れが数百 ms から数秒動く。この動きを時計のずれとみなすと、
/// 共有を解除したままにしてしまう。
pub const TIMELINE_BASE_DIFFERENCE_SETTLE_US: i64 = 3_000_000;

/// 最初の記録から、動きが続いていても水準を決めるまでの時間 (マイクロ秒)
///
/// 動き続ける差 (ドリフト) のために、水準を観測するまでの待ちに上限を置く。
pub const TIMELINE_BASE_DIFFERENCE_START_US: i64 = 10_000_000;

/// 1 回の記録で水準から離れたとみなす幅 (マイクロ秒)
///
/// 段差はここに現れ、経路と復号の乱れは数十 ms ずつしか動かない (乱れは窓の最小値が
/// 入れ替わることで現れるため)。
pub const TIMELINE_BASE_DIFFERENCE_JUMP_US: i64 = 150_000;

/// 水準から離れたまま、時計のずれとみなすまでに要求する時間 (マイクロ秒)
///
/// 離れた幅が元へ戻れば、その動きは一過性 (読み出しが一瞬遅れた、経路が一瞬つまずいた)
/// であったと分かる。持続を確かめてから解除する。
pub const TIMELINE_BASE_DRIFT_CONFIRM_US: i64 = 6_000_000;

/// 待たずに時計のずれとみなす、水準からの離れ幅 (マイクロ秒)
///
/// この大きさでは、時計のずれと読み出しの遅れを見分けられない。ただし参照 (表示時刻が
/// 使う基準の差) が同じ向きに [`TIMELINE_BASE_DRIFT_US`] を超えて動いていることを
/// 確かめる。確かめないと、経路と復号の乱れを時計のずれとみなして解除し、しかも水準が
/// 乱れの側で取られると解除が解けなくなる。
pub const TIMELINE_BASE_DRIFT_STEP_US: i64 = 200_000;

/// 基準の差を記録する間隔 (マイクロ秒)
pub const TIMELINE_BASE_DIFFERENCE_SAMPLE_INTERVAL_US: i64 = 250_000;

/// 基準の差の動きを見るときに使う、直近の基準を求める窓 (マイクロ秒)
///
/// 窓全体 ([`TIMELINE_WINDOW_US`]) の最小値は、TIMESTAMP が壁時計から遅れていくときも
/// 窓が埋まるまで動かない。短い窓で取り直すことで、合わせる側の遅れが上限へ伸びる前に
/// 動きを見つける。短くするほど経路と復号の乱れの影響を受けやすいため、待たずに判定
/// する段差では窓全体の差を参照する ([`TIMELINE_BASE_DRIFT_STEP_US`])。
pub const TIMELINE_BASE_DIFFERENCE_RECENT_WINDOW_US: i64 = 2_000_000;

/// 到着基準で並べるときの再生の遅れを求める (マイクロ秒)
///
/// 学習した遅れを下限 [`TIMELINE_AUDIO_DELAY_FLOOR_US`] と上限
/// [`TIMELINE_ARRIVAL_DELAY_US`] の間に切る。呼び出し側 (音声を鳴らす時刻を決めるとき)
/// と時間軸 (基準を共有できないときに映像を合わせるとき) の両方がこれを使う。値が
/// ずれると A/V の合わせ先がずれる。
pub fn audio_arrival_delay_us(learned_delay_us: i64) -> i64 {
    audio_arrival_delay_us_with_min(learned_delay_us, TIMELINE_AUDIO_DELAY_FLOOR_US)
}

/// 下限を指定して、到着基準で並べるときの再生の遅れを求める (マイクロ秒)
///
/// `minimum_delay_us` は呼び出し側が設定した待ち時間の下限である
/// ([`TimelineConfig::audio_min_delay_us`])。学習した遅れが下限を下回る間は下限を使い、
/// 上回れば学習した値を使う。上限は [`TIMELINE_ARRIVAL_DELAY_US`] で変えない。moqt-js の
/// `audioArrivalPlayoutDelayMs` の第 2 引数に対応する。
///
/// 下限が負のときは 0 として扱う。上限より大きいときは上限へ切る (音声の到着基準の待ちを
/// 上限より長くしない)。
pub fn audio_arrival_delay_us_with_min(learned_delay_us: i64, minimum_delay_us: i64) -> i64 {
    let minimum_delay_us = minimum_delay_us.clamp(0, TIMELINE_ARRIVAL_DELAY_US);
    learned_delay_us.clamp(minimum_delay_us, TIMELINE_ARRIVAL_DELAY_US)
}

/// 表示時刻を決める相手
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    /// 音声
    Audio,
    /// 映像
    Video,
}

impl Track {
    /// 配列の添字
    fn index(self) -> usize {
        match self {
            Self::Audio => 0,
            Self::Video => 1,
        }
    }
}

/// 2 つのトラックで基準を共有できているか、できていない理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsharedReason {
    /// 共有している (どちらも TIMESTAMP を使えている)
    None,
    /// 現在の基準が足りない (どちらかを観測していない、観測が失効したか失効から戻った
    /// 直後である、表示の遅れがまだ決まっていない)
    Unobserved,
    /// 基準の差が表示の遅れの上限を超えている (上限では合わせられない)
    Difference,
    /// 基準の差が動き続けている (TIMESTAMP が壁時計からずれている)
    Drift,
    /// 直前にやめた判定を保持している (閾値が動いても往復させない)
    Hold,
}

/// 到着と出力時計から求めた、音声の再生予算の内訳
///
/// 未観測の値は `None` とする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutDelayStats {
    /// 直近 2 秒の到着の揺らぎの百分位 (マイクロ秒)。未観測なら None
    pub jitter_us: Option<i64>,
    /// 繰り返す一時的な遅着から求めた、吸収すべき遅れ (マイクロ秒)。未観測なら None
    ///
    /// 500 ms の区間ごとの遅れの最大値を約 30 秒覚え、その 95 百分位を 10 ms 刻みへ
    /// 切り上げた値である。10 ms 以下のときは切り上げず、1 ms 単位の値になる
    /// ([`crate::playout::jitter_estimator::AudioJitterEstimator`])。
    pub peak_jitter_us: Option<i64>,
    /// 今予約できる最早位置の先行量の p95 (マイクロ秒)。有効な出力時計が未観測なら None
    pub output_lead_us: Option<i64>,
    /// 自動予算 (マイクロ秒)。catalog の明示下限と同期の補償は別に扱う
    pub target_us: i64,
}

/// トラックごとの表示時刻の内訳 (遅延の解析に使う)
///
/// 表示時刻 = TIMESTAMP + 基準の遅れ + 表示の遅れ であり、表示の遅れは jitter buffer の
/// 遅延と `target_latency` の総遅延から基準の遅れを差し引いた待ちの大きい方に、同期の
/// 制御が足した分を加えて上限で切った値である。どこで遅れが生じているかを分けるために、
/// この 3 つを別々に出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackBreakdown {
    /// 基準の遅れ (マイクロ秒)。送受信の時計のずれと、経路と復号の最小遅延。未観測なら None
    pub base_delay_us: Option<i64>,
    /// jitter buffer の遅延 (マイクロ秒)。音声は到着の揺らぎと実出力の先行量から求めた
    /// 予算、映像は到着の揺らぎの百分位。未観測なら None
    ///
    /// `target_latency` と同期の制御が足した分は含まない。
    pub jitter_delay_us: Option<i64>,
    /// 同期の制御が足した分 (マイクロ秒)。0 以上
    pub sync_extra_delay_us: i64,
    /// 表示の遅れ (マイクロ秒)。TIMESTAMP から表示時刻までの差そのものである。上限で
    /// 切った後の値であり、そのトラックの TIMESTAMP を使わないとき (未観測、または基準が
    /// ずれている) は None
    pub presentation_delay_us: Option<i64>,
    /// 表示の遅れの上限 (マイクロ秒)。切り下げが起きているかはこの値との比較で分かる
    pub presentation_delay_cap_us: i64,
}

/// 音声と映像の遅延の内訳 (遅延の解析に使う)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelayBreakdown {
    /// 音声の内訳
    pub audio: TrackBreakdown,
    /// 映像の内訳
    pub video: TrackBreakdown,
    /// 音声の予定から実際の出力までの残差 (マイクロ秒)。映像の合わせ先にだけ足す
    pub audio_playout_correction_us: i64,
    /// 基準の差「音声 − 映像」(マイクロ秒)。どちらかに新しい観測が無ければ None
    ///
    /// 新しい観測の条件は [`UnsharedReason::Unobserved`] と同じである。
    pub base_difference_us: Option<i64>,
    /// 直近の窓 ([`TIMELINE_BASE_DIFFERENCE_RECENT_WINDOW_US`]) の最小値で見た基準の差
    /// (マイクロ秒)
    ///
    /// 動きの判定 (`base_difference_deviation_us`) に使う値である。
    pub base_difference_recent_us: Option<i64>,
    /// 動きの判定に使っている水準 (マイクロ秒)。まだ決まっていなければ None
    pub base_difference_settled_us: Option<i64>,
    /// 動きの判定に使う水準からの隔たり (マイクロ秒)。水準がまだ無ければ None
    pub base_difference_deviation_us: Option<i64>,
    /// 2 つのトラックで基準を共有しているか
    pub sharing_bases: bool,
    /// 共有できていない理由
    pub unshared_reason: UnsharedReason,
    /// 直近の基準の差の動き (マイクロ秒 / 秒)。まだ履歴が無ければ None
    ///
    /// 整数除算の切り捨てで求めるため、負の値は 0 の方向へ丸める。ログと解析のための値で
    /// あり、時計のずれの判定 ([`DelayBreakdown::base_difference_deviation_us`] と
    /// [`DelayBreakdown::base_drift_limit_us`]) には使わない。
    pub base_drift_us_per_second: Option<i64>,
    /// 時計のずれとみなす、基準の差の水準からの隔たりの幅 (マイクロ秒)
    ///
    /// [`DelayBreakdown::base_drift_us_per_second`] と並ぶが**次元が違う** (あちらは動きの
    /// 速さ、こちらは隔たりの幅)。判定が使うのは隔たりの幅であり、動きの速さは計器と
    /// して出すだけで判定には使わない。
    pub base_drift_limit_us: i64,
    /// 保持を早く解除する条件 (解除のきっかけが去って差が戻った状態) が続いている時間
    /// (マイクロ秒)。数えていなければ None
    pub base_unshared_return_us: Option<i64>,
    /// jitter buffer の遅延を切り下げる上限 (マイクロ秒)
    pub presentation_delay_cap_us: i64,
    /// 音声の到着と実出力の時計から求めた自動予算の内訳
    pub audio_delay: AudioPlayoutDelayStats,
}

/// 時間軸の設定
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineConfig {
    /// 映像の表示待ちのキューの上限 (枚)
    ///
    /// 時間軸はこの値から表示の遅れの上限 (キューが吸収できる長さ) を求める。実際に
    /// フレームを積む [`crate::playout::buffer::PlayoutBuffer`] の上限とは独立しており、
    /// 呼び出し側が同じ値を渡す ([`crate::playout::buffer::PlayoutBuffer::new`])。片方だけを
    /// 変えると、表示の遅れの上限と実際に保持できる枚数が食い違う。
    pub video_queue_limit: usize,
    /// 表示の遅れの上限 (ミリ秒)
    pub max_presentation_delay_ms: i64,
    /// MSF の `targetLatency` (ミリ秒、draft-ietf-moq-msf-02 §5.2.9 (Target latency))。
    ///
    /// エンコーダーに入った時刻から表示するまでの総遅延であり、基準の遅れを差し引いた分を
    /// 待つ。基準の遅れが負のときは総遅延として解釈できないため、TIMESTAMP からの相対の
    /// 下限として扱う。0 以下のときは使わない (moqt-js の null に相当する)
    pub target_latency_ms: i64,
    /// 音声の待ち時間の下限 (マイクロ秒)
    ///
    /// 到着基準で並べるときの再生の遅れの下限である。揺らぎと実出力の先行量から求めた値が
    /// これを下回る間は、この値を使う。moqt-js の `audio.minDelayMs` (0〜100 ms、既定
    /// 50 ms) に対応する。0 にすると経路が静かなときに待たないが、揺らぎを吸収できず音が
    /// 途切れ得る。上限は [`TIMELINE_ARRIVAL_DELAY_US`] である。
    pub audio_min_delay_us: i64,
}

impl Default for TimelineConfig {
    fn default() -> Self {
        Self {
            video_queue_limit: 24,
            max_presentation_delay_ms: TIMELINE_MAX_PRESENTATION_DELAY_MS,
            target_latency_ms: 0,
            audio_min_delay_us: TIMELINE_AUDIO_DELAY_FLOOR_US,
        }
    }
}

/// 昇順に並べた値の nearest-rank 法の百分位の添字を求める
///
/// `numerator_milli` は百分位を 1000 分率で表した値 (950 なら 0.95)。添字は
/// `ceil(numerator_milli * 個数 / 1000) - 1` を 0 以上 `count` 未満に切った値である。
/// 音声の再生の観測値 (`crate::playout::timing`) が同じ求め方を使う。
pub(crate) fn percentile_index(count: usize, numerator_milli: i64) -> usize {
    if count == 0 {
        return 0;
    }
    let scaled = numerator_milli.saturating_mul(count as i64);
    let ceil = (scaled + 999) / 1_000;
    (ceil.max(1) as usize - 1).min(count - 1)
}

/// 昇順に並べた値の nearest-rank 法の百分位 (100 万分率) を求める
///
/// `ceil(numerator_ppm * 個数 / 1_000_000) - 1` 番目を返す。空なら 0。
fn percentile_ppm(sorted: &[i64], numerator_ppm: i64) -> i64 {
    if sorted.is_empty() {
        return 0;
    }
    let scaled = numerator_ppm.saturating_mul(sorted.len() as i64);
    let ceil = (scaled + 999_999) / 1_000_000;
    let index = (ceil.max(1) as usize - 1).min(sorted.len() - 1);
    sorted[index]
}

/// 再生遅延の目標にする揺らぎの百分位 (100 万分率)
///
/// 表示時刻の後に届くフレームが 1 秒に 1 枚までに
/// なる百分位 `1 - フレーム間隔 × 枚数 / 1 秒` と下限の大きい方。30 fps で約 96.7%、
/// 60 fps で約 98.3%、120 fps で約 99.2% になる。フレーム間隔が不明、または 0 以下なら
/// 下限 ([`TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM`]) を返す。
pub fn playout_delay_percentile(frame_interval_us: Option<i64>) -> i64 {
    match frame_interval_us {
        Some(frame_interval_us) if frame_interval_us > 0 => {
            let numerator_ppm =
                1_000_000 - frame_interval_us.saturating_mul(TIMELINE_LATE_FRAMES_PER_SECOND);
            numerator_ppm.max(TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM)
        }
        _ => TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM,
    }
}

/// 表示待ちのキューが吸収できる表示の遅れ (マイクロ秒)
///
/// (キューの上限 − 余裕) 枚分のフレーム間隔。フレーム間隔が分からないときは上限
/// ([`TIMELINE_MAX_PRESENTATION_DELAY_MS`]) を返す。
pub fn playout_queue_cap_us(max_queued_frames: usize, frame_interval_us: Option<i64>) -> i64 {
    let Some(frame_interval_us) = frame_interval_us else {
        return TIMELINE_MAX_PRESENTATION_DELAY_MS.saturating_mul(1_000);
    };
    (max_queued_frames.saturating_sub(TIMELINE_QUEUE_HEADROOM_FRAMES) as i64)
        .max(0)
        .saturating_mul(frame_interval_us)
}

/// 追いつき中の確認点
#[derive(Debug, Clone, Copy)]
struct CatchUpCheckpoint {
    /// 確認した時刻 (マイクロ秒)
    at_us: i64,
    /// 確認したときの基準の遅れ (マイクロ秒)
    base_us: i64,
    /// 不規則な遅着でもう 1 期間だけ確認し直したか
    rechecked: bool,
}

/// live に追いつくまでの間かを決める
///
/// [`TIMELINE_CATCH_UP_CHECK_INTERVAL_US`] ごとに基準の遅れの下がり幅を見て、
/// [`TIMELINE_CATCH_UP_MIN_BASE_DROP_US`] より小さければ追いついたとみなす。不規則な
/// 遅着の最中ならもう 1 期間だけ確認し、周期的な揺らぎで学習を止め続けることを防ぐ。
/// 起動直後に処理が止まると、最小値が動かないまま古い出力だけが返ることがある。その
/// 最初の遅着で完了すると、解消した停滞を通常の jitter として保持してしまう。一度
/// 追いついたら、基準を取り直すまで追いつき中に戻らない (live の揺らぎは学習する)。
fn is_catching_up(
    state: &mut TrackState,
    now_us: i64,
    base_us: i64,
    offset_us: i64,
    regular_arrival: bool,
) -> bool {
    if !state.catching_up {
        return false;
    }
    let Some(checkpoint) = state.catch_up_checkpoint else {
        state.catch_up_checkpoint = Some(CatchUpCheckpoint {
            at_us: now_us,
            base_us,
            rechecked: false,
        });
        return true;
    };
    if now_us.saturating_sub(checkpoint.at_us) < TIMELINE_CATCH_UP_CHECK_INTERVAL_US {
        return true;
    }
    // 最小の経路より 1 フレーム分を超えて古く、到着間隔も長い出力はまだ追いつき中である。
    // 遅い経路でも媒体の周期で届く場合は、通常の学習へ進める。
    let delayed_arrival = !regular_arrival
        && offset_us.saturating_sub(base_us)
            > TIMELINE_CATCH_UP_MIN_BASE_DROP_US.max(state.frame_interval_us().unwrap_or(0));
    if checkpoint.base_us.saturating_sub(base_us) >= TIMELINE_CATCH_UP_MIN_BASE_DROP_US {
        state.catch_up_checkpoint = Some(CatchUpCheckpoint {
            at_us: now_us,
            base_us,
            rechecked: false,
        });
        return true;
    }
    // 最小値が動かない不規則な遅着では、1 期間だけ確認し直す。周期的な揺らぎしか
    // 観測できない経路でも、その都度延期して初期学習を止め続けない。
    if delayed_arrival && !checkpoint.rechecked {
        state.catch_up_checkpoint = Some(CatchUpCheckpoint {
            at_us: now_us,
            base_us,
            rechecked: true,
        });
        return true;
    }
    state.catching_up = false;
    state.catch_up_checkpoint = None;
    false
}

/// トラック 1 つぶんの状態
#[derive(Debug)]
struct TrackState {
    /// (復号の出力の時刻 − TIMESTAMP) の窓 (直近 10 秒)。基準を求める
    offsets: TimedWindow,
    /// 揺らぎの学習に使う (復号の出力の時刻 − TIMESTAMP) の窓 (直近 2 秒)
    learning_offsets: TimedWindow,
    /// 基準の遅れ (マイクロ秒)
    base_us: Option<i64>,
    /// 自分の揺らぎから求めた jitter buffer の遅延 (マイクロ秒)
    ///
    /// 音声は到着の揺らぎ (直近 2 秒の百分位と繰り返す遅着の推定の大きい方) と実出力の
    /// 先行量の合計を、下限と上限 (`TIMELINE_MAX_PRESENTATION_DELAY_MS`) の間に切った値である。
    /// 映像は揺らぎの百分位を上限で切った値である。`target_latency` と同期の制御の分を
    /// 含まない。
    delay_us: Option<i64>,
    /// 直近の観測の復号の出力の時刻 (マイクロ秒)
    last_arrival_us: Option<i64>,
    /// 直近の観測の TIMESTAMP (マイクロ秒)
    last_timestamp_us: Option<i64>,
    /// 他のトラックと合わせる根拠に使える、直近の観測。まだ観測していなければ None
    sync_observation: Option<SyncObservation>,
    /// 直近のフレーム間隔 (TIMESTAMP の差、マイクロ秒) の窓
    frame_intervals_us: VecDeque<i64>,
    /// live に追いつくまでの間か
    catching_up: bool,
    /// 追いつき中の確認点
    catch_up_checkpoint: Option<CatchUpCheckpoint>,
}

impl TrackState {
    /// 観測の無い状態で作る
    fn new() -> Self {
        Self {
            offsets: TimedWindow::default(),
            learning_offsets: TimedWindow::default(),
            base_us: None,
            delay_us: None,
            last_arrival_us: None,
            last_timestamp_us: None,
            sync_observation: None,
            frame_intervals_us: VecDeque::new(),
            catching_up: true,
            catch_up_checkpoint: None,
        }
    }

    /// 直近のフレーム間隔の中央値 (マイクロ秒)。まだ分からなければ None
    fn frame_interval_us(&self) -> Option<i64> {
        if self.frame_intervals_us.is_empty() {
            return None;
        }
        let mut sorted: Vec<i64> = self.frame_intervals_us.iter().copied().collect();
        // 整数なので通常の比較で並べ替える
        sorted.sort_unstable();
        Some(sorted[percentile_index(sorted.len(), 500)])
    }
}

/// 他のトラックと合わせる根拠に使える、媒体時刻が進んだ観測
///
/// 同期の根拠は両方のトラックの観測が新しいときだけ使う
/// ([`PlayoutTimeline::sync_observations_fresh`])。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyncObservation {
    /// 観測した時刻 (復号の出力の時刻、マイクロ秒)
    at_us: i64,
    /// 同期の根拠として使える期限 (マイクロ秒)。観測時計がこの時刻に達したら失効する
    expires_at_us: i64,
    /// 観測した TIMESTAMP (マイクロ秒)
    timestamp_us: i64,
    /// 失効から戻った後で、通常の周期で届くことをまだ確かめていないか
    recovering: bool,
}

/// 直近に表示すると決めた実績
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PresentationRecord {
    /// 表示した TIMESTAMP (マイクロ秒)
    timestamp_us: i64,
    /// 実際に表示する (鳴らす) 時刻 (受信側の壁時計、マイクロ秒)
    presented_wall_clock_us: i64,
}

/// 到着基準で予約した実出力の深さの観測
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioArrivalDelayObservation {
    /// 深さ (マイクロ秒)
    delay_us: i64,
    /// 観測した時刻 (復号の出力の時刻、マイクロ秒)
    at_us: i64,
}

/// 音声と映像に共通の再生時刻を決める
///
/// 観測のたびに [`PlayoutTimeline::observe`] を呼び、鳴らす・表示する時刻を
/// [`PlayoutTimeline::present_us`] で求める。A/V 同期の制御も観測のたびに動く。
/// 音声の再生の実出力は [`PlayoutTimeline::observe_audio_output_lead`] と
/// [`PlayoutTimeline::observe_audio_arrival_delay`] で記録する。
#[derive(Debug)]
pub struct PlayoutTimeline {
    /// 設定
    config: TimelineConfig,
    /// 音声と映像の状態
    tracks: [TrackState; 2],
    /// 到着の揺らぎの百分位 (音声)。未観測なら None
    audio_jitter_us: Option<i64>,
    /// 繰り返す一時的な遅着から求めた、吸収すべき遅れ (音声)。未観測なら None
    audio_peak_jitter_us: Option<i64>,
    /// 繰り返す一時的な遅着を区間ごとの最大値から求める推定器
    audio_peak_jitter: AudioJitterEstimator,
    /// 有効な学習が続き始めた時刻 (マイクロ秒)。10 秒の基準窓の古さとは区別する
    audio_learning_since_us: Option<i64>,
    /// 到着基準で予約した実出力の深さの直近の観測
    audio_arrival_delay_observation: Option<AudioArrivalDelayObservation>,
    /// 実出力の先行量の p95 (マイクロ秒)。有効な出力時計が未観測なら None
    audio_output_lead_us: Option<i64>,
    /// 実出力の先行量の窓 (直近 1 秒)
    audio_output_leads: TimedWindow,
    /// 同期の観測時計 (マイクロ秒)。まだ観測していなければ None
    ///
    /// 復号の出力 ([`PlayoutTimeline::observe`]) と、現在の時刻で採った音声の観測
    /// (実出力の先行量と到着基準の深さ) だけで進め、逆行する入力では進めない。過去や
    /// 未来の表示の実績では動かさない。観測の鮮度、共有解除の保持、補償を戻す速さは
    /// この時計で測る。
    sync_input_clock_us: Option<i64>,
    /// 同期の相手を失って補償を戻し始める時刻 (マイクロ秒)。同期の根拠があれば None
    ///
    /// 観測が疎でも、同期していた間の時間を補償を戻す予算に使わない。
    sync_decay_not_before_us: Option<i64>,
    /// 同期の制御が各トラックへ足した遅延 (マイクロ秒)。0 以上
    sync_extra_us: [i64; 2],
    /// 直前に同期の制御を行った時刻 (マイクロ秒)。まだ行っていなければ None
    last_sync_us: Option<i64>,
    /// 基準を共有しないと決めた直近の時刻と、そのときの側 (マイクロ秒、トラック)。
    /// 往復を防ぐ
    last_unshared_at_us: Option<i64>,
    /// 基準を共有しないと決めた直近の側
    last_unshared_track: Option<Track>,
    /// その前の解除の時刻 (マイクロ秒)。直近に共有と解除を往復しているかを見るために
    /// 持つ。保持が満了して戻した場合も含める (往復の検出に使う)
    previous_unshared_at_us: Option<i64>,
    /// 差が戻った状態 (閾値の内側で動かない) になってからの時刻 (マイクロ秒)
    unshared_returned_since_us: Option<i64>,
    /// 直前に同期の制御に使った「自分の遅延の下限」(マイクロ秒)
    last_own_floor_us: Option<[i64; 2]>,
    /// 2 つのトラックの基準の差の直近の履歴 (マイクロ秒)。動きの速さを出すために使う
    base_differences: TimedWindow,
    /// 直前に基準の差を記録した時刻 (マイクロ秒)。まだ記録していなければ None
    last_base_difference_at_us: Option<i64>,
    /// 直前に記録した基準の差 (マイクロ秒)。短い窓の最小値の差であり、動きの判定が
    /// 使う値である
    base_difference_value_us: Option<i64>,
    /// 差が離れ始めたときの、表示時刻が使う基準の差 (マイクロ秒)
    base_difference_deviation_reference_us: Option<i64>,
    /// 直前に記録したときの、表示時刻が使う基準の差 (マイクロ秒)。離れ始めの参照に使う
    last_reference_us: Option<i64>,
    /// 差が動いていないときの水準 (マイクロ秒)。一過性の動きを見分ける基準になる
    settled_base_difference_us: Option<i64>,
    /// 差がその水準から [`TIMELINE_BASE_DRIFT_US`] を超えて離れたままになっている始まりの
    /// 時刻 (マイクロ秒)
    base_difference_deviation_since_us: Option<i64>,
    /// 差が動かなくなってからの時刻 (マイクロ秒)。動いていれば None
    base_difference_quiet_since_us: Option<i64>,
    /// 差を最初に記録した時刻 (マイクロ秒)
    base_difference_first_at_us: Option<i64>,
    /// 直近の記録で求めた、差が動き続けているかどうか。判定は記録のたびに 1 回だけ行う
    base_difference_drifted_value: bool,
    /// 使う `targetLatency` (ミリ秒)。0 は使わない
    target_latency_ms: i64,
    /// 上限に収まらず切り下げた分 (マイクロ秒)
    limited_us: i64,
    /// 基準を取り直した回数
    generation: u64,
    /// 音声の表示の世代。音声のトラックを消すたびに進む
    audio_presentation_epoch: u64,
    /// 直近の表示の実績
    presented: [Option<PresentationRecord>; 2],
    /// 最後に提示した映像が時刻付きか
    ///
    /// 時刻なしで提示した映像は、音声の出力位置との照合に使わない。
    latest_video_presentation_is_timed: bool,
    /// 予約時の予定と実際の出力の差 (マイクロ秒)
    ///
    /// 予定そのものを測り直すと、補償した分が再び残差へ入るため、平滑化した値だけを
    /// 持つ。映像の合わせ先にだけ足し、音声の表示時刻には含めない。
    audio_playout_correction_us: i64,
    /// 有効な出力時計で残差を測れた最後の時刻 (受信側の壁時計、マイクロ秒)
    audio_playout_correction_at_us: Option<i64>,
}

impl PlayoutTimeline {
    /// 既定の設定で作る
    pub fn new() -> Self {
        Self::with_config(TimelineConfig::default())
    }

    /// 設定を決めて作る
    ///
    /// 負のミリ秒の値は 0 として扱う。`target_latency_ms` は音声と映像の表示の遅れの
    /// 総遅延の目標になり、`set_target_latency_ms` で設定した場合と同じ処理で適用する。
    /// 0 以下は使わない。
    pub fn with_config(mut config: TimelineConfig) -> Self {
        config.max_presentation_delay_ms = config.max_presentation_delay_ms.max(0);
        config.target_latency_ms = config.target_latency_ms.max(0);
        config.audio_min_delay_us = config
            .audio_min_delay_us
            .clamp(0, TIMELINE_ARRIVAL_DELAY_US);
        let target_latency_ms = config.target_latency_ms;
        let mut timeline = Self {
            config,
            tracks: [TrackState::new(), TrackState::new()],
            audio_jitter_us: None,
            audio_peak_jitter_us: None,
            audio_peak_jitter: AudioJitterEstimator::new(
                TIMELINE_MAX_PRESENTATION_DELAY_MS.saturating_mul(1_000),
            ),
            audio_learning_since_us: None,
            audio_arrival_delay_observation: None,
            audio_output_lead_us: None,
            audio_output_leads: TimedWindow::default(),
            sync_input_clock_us: None,
            sync_decay_not_before_us: None,
            sync_extra_us: [0, 0],
            last_sync_us: None,
            last_unshared_at_us: None,
            last_unshared_track: None,
            previous_unshared_at_us: None,
            unshared_returned_since_us: None,
            last_own_floor_us: None,
            base_differences: TimedWindow::default(),
            last_base_difference_at_us: None,
            base_difference_value_us: None,
            base_difference_deviation_reference_us: None,
            last_reference_us: None,
            settled_base_difference_us: None,
            base_difference_deviation_since_us: None,
            base_difference_quiet_since_us: None,
            base_difference_first_at_us: None,
            base_difference_drifted_value: false,
            target_latency_ms,
            limited_us: 0,
            generation: 0,
            audio_presentation_epoch: 0,
            presented: [None, None],
            latest_video_presentation_is_timed: false,
            audio_playout_correction_us: 0,
            audio_playout_correction_at_us: None,
        };
        // `set_target_latency_ms` と同じ処理で、構築直後の `limited_us` と
        // `config().target_latency_ms` を揃える
        timeline.apply_target_latency_ms(target_latency_ms);
        timeline
    }

    /// 使っている設定
    pub fn config(&self) -> TimelineConfig {
        self.config
    }

    /// 復号の出力を 1 つ記録する
    ///
    /// `wall_clock_us` は復号の出力の時刻 (受信側の壁時計)、`timestamp_us` はその
    /// データの TIMESTAMP (どちらもマイクロ秒)。TIMESTAMP が飛んだとき
    /// ([`PlayoutTimeline::has_timestamp_discontinuity`]) は、配信元の切り替えとみなして
    /// 基準を取り直す (世代を進める)。
    ///
    /// 直前に学習した観測より媒体時刻が進んでいない出力と、壁時計が戻った出力は学習に
    /// 使わず、同期の根拠の期限も延ばさない。失効した後に、期限より前の壁時計で届いた
    /// 出力も同じである。
    pub fn observe(&mut self, track: Track, wall_clock_us: i64, timestamp_us: i64) {
        // 戻ってきたフレームで観測を更新する前に、直前の期限が既に過ぎていないか確かめる
        self.advance_sync_input_clock(wall_clock_us);
        let offset_us = wall_clock_us.saturating_sub(timestamp_us);
        if self.has_timestamp_discontinuity(track, wall_clock_us, timestamp_us) {
            // 共有の時間軸ごと取り直す。両方のトラックが同じだけ動くため同期は保たれる
            self.reset();
        }
        // 出力時計が代用へ切り替わると、実出力の先行量の新しい観測は届かない。フレームの
        // 到着で時刻が進む場合も、古い観測を窓から外して予算へ反映する
        self.refresh_audio_output_lead(wall_clock_us);
        let index = track.index();
        // 時計の段差を取り直した後で、古い復号の出力を学習から外す。同じ媒体時刻の到着を
        // 窓へ入れ続けると、正常な最小値が窓から消え、戻ってきた出力を時計の段差と
        // 取り違える。他の入力で観測時計が期限を過ぎた後に、期限より前の壁時計で届いた
        // 出力も、失効したトラックが戻ってきた根拠にしない
        if let Some(previous) = self.tracks[index].sync_observation
            && (timestamp_us <= previous.timestamp_us
                || wall_clock_us < previous.at_us
                || (self.sync_input_clock_us.unwrap_or(wall_clock_us) >= previous.expires_at_us
                    && wall_clock_us < previous.expires_at_us))
        {
            self.update_sync_delays();
            self.update_limited_us();
            return;
        }

        // フレーム間隔を更新し、揺らぎの学習に使うかを決める
        let mut learns = false;
        let mut regular_arrival = false;
        {
            let state = &mut self.tracks[index];
            if let (Some(last_timestamp_us), Some(last_arrival_us)) =
                (state.last_timestamp_us, state.last_arrival_us)
            {
                let interval_us = timestamp_us.saturating_sub(last_timestamp_us);
                if interval_us > 0 {
                    state.frame_intervals_us.push_back(interval_us);
                    while state.frame_intervals_us.len() > TIMELINE_FRAME_INTERVAL_SAMPLES {
                        state.frame_intervals_us.pop_front();
                    }
                }
                let arrival_interval_us = wall_clock_us.saturating_sub(last_arrival_us);
                // まとまって届いた観測 (前の観測から、現フレームの TIMESTAMP 間隔の半分
                // 未満) は学習に使わない。間隔の中央値ではなく現フレームの間隔で判定する
                learns = arrival_interval_us.saturating_mul(2) >= interval_us;
                // まとめた出力とは逆に、長い停止の最初の出力も通常の周期とは区別する。
                // 媒体の欠落で両方の間隔が同じだけ開く場合は、通常の到着として扱う
                regular_arrival = interval_us > 0
                    && learns
                    && arrival_interval_us <= interval_us.saturating_mul(2);
            }
        }
        let frame_interval_us = {
            let state = &mut self.tracks[index];
            state.last_timestamp_us = Some(timestamp_us);
            state.last_arrival_us = Some(wall_clock_us);
            state.frame_interval_us()
        };
        self.record_sync_observation(track, wall_clock_us, timestamp_us, frame_interval_us);
        let base_us = {
            let state = &mut self.tracks[index];
            // 基準の遅れ (直近 10 秒の最小値) を更新する
            state.offsets.push(wall_clock_us, offset_us);
            state
                .offsets
                .prune(wall_clock_us.saturating_sub(TIMELINE_WINDOW_US));
            // 今入れた観測は窓の端 (`wall_clock_us`) にあり、切り捨てられない
            state
                .offsets
                .min_value()
                .expect("the offsets window keeps the observation just pushed")
        };
        self.tracks[index].base_us = Some(base_us);
        self.record_base_difference(wall_clock_us);

        // 学習の窓を更新する。音声は窓が空になったら学習の開始を忘れる
        let state = &mut self.tracks[index];
        state
            .learning_offsets
            .prune(wall_clock_us.saturating_sub(TIMELINE_JITTER_WINDOW_US));
        if track == Track::Audio && state.learning_offsets.oldest().is_none() {
            self.audio_learning_since_us = None;
        }
        // 追いつき中の出力と、停滞後にまとめて復号した分を経路の分布へ混ぜない
        let catching_up = is_catching_up(state, wall_clock_us, base_us, offset_us, regular_arrival);
        let learned = learns && !catching_up;
        if learned {
            state.learning_offsets.push(wall_clock_us, offset_us);
        }
        state
            .learning_offsets
            .prune(wall_clock_us.saturating_sub(TIMELINE_JITTER_WINDOW_US));

        // 揺らぎ (基準からの遅れ) の百分位を求める。表示の遅れの上限を超える揺らぎは
        // 吸収できないため、分位点へ入れる前に除外する
        let jitters: Vec<i64> = state
            .learning_offsets
            .sorted_values()
            .into_iter()
            .map(|offset_us| offset_us.saturating_sub(base_us).max(0))
            .filter(|jitter_us| {
                *jitter_us <= TIMELINE_MAX_PRESENTATION_DELAY_MS.saturating_mul(1_000)
            })
            .collect();
        let percentile = playout_delay_percentile(frame_interval_us);
        let jitter_us = percentile_ppm(&jitters, percentile);
        if track == Track::Audio {
            self.audio_jitter_us = if jitters.is_empty() {
                None
            } else {
                Some(jitter_us)
            };
            if self.audio_jitter_us.is_none() {
                self.audio_learning_since_us = None;
            } else if self.audio_learning_since_us.is_none() {
                self.audio_learning_since_us = Some(wall_clock_us);
            }
            // 水準 (区間の最小値) はすべての出力から、遅れの最大値は学習する出力だけから求める
            self.audio_peak_jitter
                .observe(wall_clock_us, offset_us, learned);
            self.audio_peak_jitter_us = self.audio_peak_jitter.target_us();
            self.update_audio_delay();
        } else {
            // 古い分布が窓から消えたら必要値へ戻す。上限超過しか残らない空の分布は、
            // 正常な 0 ms の観測ではないため、直前の値を保つ
            let target_us = if jitters.is_empty() {
                self.tracks[index].delay_us.unwrap_or(0)
            } else {
                jitter_us
            };
            self.tracks[index].delay_us = Some(target_us.min(self.delay_cap_us(frame_interval_us)));
        }

        self.update_sync_delays();
        self.update_limited_us();
    }

    /// 復号の出力を観測として加えずに、現在の基準から TIMESTAMP が飛んだかを判定する
    ///
    /// [`PlayoutTimeline::observe`] が基準を取り直す (世代を進める) 条件と同じである。
    /// 呼び出し側が観測の前に、予約済みの音声の扱いを決めるために使う。次の順に判定する。
    ///
    /// - 直前に学習した観測より前の壁時計の出力は、飛びとみなさない
    /// - 直前に学習した観測と同じか古い TIMESTAMP は、TIMESTAMP の後退量に「直前の観測
    ///   からの経過時間とフレーム間隔の小さい方」を足した値が [`TIMELINE_DISCONTINUITY_US`]
    ///   未満なら飛びとみなさない。同じ媒体位置が届き続けても、到着と TIMESTAMP の差が
    ///   開くだけで時計は変わっていないため、逆向きの取り直しには TIMESTAMP 自体の段差を
    ///   求める
    /// - それ以外は、(壁時計 − TIMESTAMP) が基準から [`TIMELINE_DISCONTINUITY_US`] 以上
    ///   離れていれば飛びとみなす。基準がまだ無ければ飛びではない
    pub fn has_timestamp_discontinuity(
        &self,
        track: Track,
        wall_clock_us: i64,
        timestamp_us: i64,
    ) -> bool {
        let state = &self.tracks[track.index()];
        if let Some(previous) = state.sync_observation {
            if wall_clock_us < previous.at_us {
                return false;
            }
            if timestamp_us <= previous.timestamp_us {
                let backwards_us = previous.timestamp_us.saturating_sub(timestamp_us);
                // 1 周期後に 2 秒戻す補正なら、TIMESTAMP の差は実際の補正量より 1 周期短い。
                // その 1 周期分だけを媒体の進行として足し、長い無着の時間の全体は足さない。
                // 経過時間は上で直前の観測より後に限っているため 0 以上である
                let step_us = wall_clock_us
                    .saturating_sub(previous.at_us)
                    .min(state.frame_interval_us().unwrap_or(0));
                if backwards_us == 0
                    || backwards_us.saturating_add(step_us) < TIMELINE_DISCONTINUITY_US
                {
                    return false;
                }
            }
        }
        state.base_us.is_some_and(|base_us| {
            wall_clock_us
                .saturating_sub(timestamp_us)
                .saturating_sub(base_us)
                .saturating_abs()
                >= TIMELINE_DISCONTINUITY_US
        })
    }

    /// 実出力の時計から、今予約できる最早時刻までの先行量を記録する
    ///
    /// moqt-js の `observeAudioOutputLead` に対応する。負の値は 0 として扱う。先行量は
    /// 直近 1 秒の p95 を使い、観測が窓から消えたら未観測へ戻す (新しい観測が無くても、
    /// 時刻の進む入口で古い観測を捨てる)。
    pub fn observe_audio_output_lead(&mut self, lead_us: i64, wall_clock_us: i64) {
        self.advance_sync_input_clock(wall_clock_us);
        self.audio_output_leads.push(wall_clock_us, lead_us.max(0));
        self.refresh_audio_output_lead(wall_clock_us);
        self.update_sync_delays();
    }

    /// 実出力の先行量の窓と、そこから求める値を同時に更新する
    ///
    /// 時刻が進む入口で呼ぶ。窓が空になったら未観測 (None) へ戻し、音声の自動予算を
    /// 求め直す。
    fn refresh_audio_output_lead(&mut self, wall_clock_us: i64) {
        self.audio_output_leads
            .prune(wall_clock_us.saturating_sub(TIMELINE_AUDIO_OUTPUT_LEAD_WINDOW_US));
        let values = self.audio_output_leads.sorted_values();
        self.audio_output_lead_us = if values.is_empty() {
            None
        } else {
            Some(percentile_ppm(&values, TIMELINE_P95_PERCENTILE_PPM))
        };
        self.update_audio_delay();
    }

    /// 到着基準で予約した実出力の深さを記録する
    ///
    /// 目標の予算と混同せず、映像の同期先へ使う。`None` を渡すと観測を捨てる
    /// (出力を止めたときなど)。moqt-js の `observeAudioArrivalDelay` に対応する。
    /// 同期の観測時計を進め、古い実出力の先行量を窓から外す。
    pub fn observe_audio_arrival_delay(&mut self, delay_us: Option<i64>, wall_clock_us: i64) {
        self.advance_sync_input_clock(wall_clock_us);
        self.refresh_audio_output_lead(wall_clock_us);
        self.audio_arrival_delay_observation =
            delay_us.map(|delay_us| AudioArrivalDelayObservation {
                delay_us: delay_us
                    .clamp(0, TIMELINE_MAX_PRESENTATION_DELAY_MS.saturating_mul(1_000)),
                at_us: wall_clock_us,
            });
        self.update_sync_delays();
    }

    /// 到着の分布が揃うまでは既存の不感帯を保ち、静かな経路だけ細かく回復する
    ///
    /// 時間圧縮を始める遅れ (マイクロ秒) を返す。音声の揺らぎの学習が
    /// [`TIMELINE_JITTER_WINDOW_US`] ぶん続いていれば、揺らぎの大きさまで細かく詰める。
    /// 返り値は `min(default_us, max(`[`TIMELINE_MIN_COMPRESSION_DEADBAND_US`]`,
    /// audio_jitter_us))` である。
    /// moqt-js の `compressionDeadbandSeconds` に対応する (あちらは秒の浮動小数で返す)。
    ///
    /// 次のどれかに当たるときは `default_us` をそのまま返す。
    ///
    /// - 音声の揺らぎをまだ学習していない (`audio_learning_since_us` が無い)
    /// - 音声の到着をまだ観測していない
    /// - 学習が [`TIMELINE_JITTER_WINDOW_US`] ぶん続いていない (窓が埋まっていない)
    /// - 音声の揺らぎが無い (`audio_jitter_us` が無い)
    pub fn compression_deadband_us(&self, default_us: i64) -> i64 {
        let audio = &self.tracks[Track::Audio.index()];
        let Some(learning_since_us) = self.audio_learning_since_us else {
            return default_us;
        };
        let Some(last_arrival_us) = audio.last_arrival_us else {
            return default_us;
        };
        if last_arrival_us.saturating_sub(learning_since_us) < TIMELINE_JITTER_WINDOW_US {
            return default_us;
        }
        let Some(audio_jitter_us) = self.audio_jitter_us else {
            return default_us;
        };
        // 目標は繰り返す遅着の推定でも動く。静かな経路とは、どちらの揺らぎも小さい経路である
        let jitter_us = audio_jitter_us.max(self.audio_peak_jitter_us.unwrap_or(0));
        default_us.min(jitter_us.max(TIMELINE_MIN_COMPRESSION_DEADBAND_US))
    }

    /// 既に届く音の揺らぎに、出力バッファの先行量を一度だけ足す
    ///
    /// 予約の締切は可聴時刻より出力の先行量だけ手前にあるため、揺らぎを吸収できる深さは
    /// 「予算 - 先行量」である。揺らぎは 2 つの見方で求め、大きい方を使う。
    ///
    /// - 繰り返す一時的な遅着 (`audio_peak_jitter_us`): 先行量を足して
    ///   `TIMELINE_MAX_PRESENTATION_DELAY_MS` まで使う。合計を 100 ms で切ると、先行量が
    ///   34 ms の出力では 66 ms を超える遅着を吸収できず、遅着のたびに補間と時間圧縮を
    ///   繰り返す
    /// - 直近 2 秒の百分位 (`audio_jitter_us`): 先行量を足して
    ///   `TIMELINE_ARRIVAL_DELAY_US` までに限る。経路の遅れの水準が上がった直後、基準の
    ///   遅れ (直近 10 秒の最小値) が追い付くまでの間は、すべての音がこの値だけ遅れて
    ///   届く。TIMESTAMP の段差も同じ形で現れるため、こちらは広げない
    fn update_audio_delay(&mut self) {
        if self.tracks[Track::Audio.index()].base_us.is_none() {
            return;
        }
        // 実出力の先行量は呼び出し側の値であり上限が無い。通常の加算では i64 の境界で
        // panic (debug) / 折り返し (release) するため、飽和加算してから切る。
        let output_lead_us = self.audio_output_lead_us.unwrap_or(0);
        let recent_us = self
            .audio_jitter_us
            .unwrap_or(0)
            .saturating_add(output_lead_us)
            .min(TIMELINE_ARRIVAL_DELAY_US);
        let peak_us = self
            .audio_peak_jitter_us
            .unwrap_or(0)
            .saturating_add(output_lead_us);
        self.tracks[Track::Audio.index()].delay_us = Some(
            recent_us
                .max(peak_us)
                .max(self.config.audio_min_delay_us)
                .clamp(
                    self.config.audio_min_delay_us,
                    TIMELINE_MAX_PRESENTATION_DELAY_MS.saturating_mul(1_000),
                ),
        );
    }

    /// 音声の待ちを増やす根拠と、共有の時間軸へ適用する予算
    pub fn audio_delay_stats(&self) -> AudioPlayoutDelayStats {
        AudioPlayoutDelayStats {
            jitter_us: self.audio_jitter_us,
            peak_jitter_us: self.audio_peak_jitter_us,
            output_lead_us: self.audio_output_lead_us,
            target_us: self
                .playout_delay_us()
                .unwrap_or(self.config.audio_min_delay_us),
        }
    }

    /// 使う `targetLatency` を決める (ミリ秒。使わないときは 0)
    ///
    /// 同じ render group の track は同じ値でなければならない (draft-ietf-moq-msf-02
    /// §5.2.9) ため、音声と映像で 1 つの値を使う。解決の規則は呼び出し側が持ち、ここへは
    /// 確定した値だけを渡す。値はエンコーダーに入った時刻から表示するまでの総遅延であり、
    /// 基準の遅れを差し引いた分が 2 つのトラックの表示の遅れの目標になる。0 以下は
    /// 使わない意味であり、moqt-js の null に相当する。
    /// 設定した値は [`PlayoutTimeline::config`] の `target_latency_ms` にも反映する。
    pub fn set_target_latency_ms(&mut self, target_latency_ms: i64) {
        self.apply_target_latency_ms(target_latency_ms);
    }

    /// `targetLatency` を適用する
    ///
    /// [`PlayoutTimeline::with_config`] と [`PlayoutTimeline::set_target_latency_ms`] で
    /// 共通に使う。0 以下は 0 に丸め、`config` と表示の遅れの計算に同じ値を反映する。
    fn apply_target_latency_ms(&mut self, target_latency_ms: i64) {
        let target_latency_ms = target_latency_ms.max(0);
        self.target_latency_ms = target_latency_ms;
        self.config.target_latency_ms = target_latency_ms;
        // 総遅延の目標は 2 つのトラックの表示の遅れの待ちになる。片方だけがこの待ちに
        // 当たることがあるため、差が開いていればその場で合わせ直す (次の観測を待つと、
        // その間だけ表示時刻の差が開いたままになる)。過去の補償を保持せず、現在の必要量を
        // 計算する。下限が変わると閾値も動くため、合わせる前に共有をやめる側の判定を更新する
        let natural_us = if self.update_unshared_stream().is_none() {
            self.sync_natural_presentation_us()
        } else {
            None
        };
        if let Some(natural_us) = natural_us {
            self.align_sync_extras(natural_us);
        }
        self.update_limited_us();
    }

    /// 使っている `targetLatency` (ミリ秒)。0 は使っていない
    pub fn target_latency_ms(&self) -> i64 {
        self.target_latency_ms
    }

    /// 上限に収まらず切り下げた分 (マイクロ秒)
    pub fn target_latency_limited_us(&self) -> i64 {
        self.limited_us
    }

    /// 表示の遅れ (マイクロ秒)。TIMESTAMP から表示時刻までの差そのものである
    ///
    /// 基準の遅れを含む。映像を観測していなければ音声の値、どちらも無ければ None。
    /// 時計のずれの分だけ負にもなる。moqt-js の `presentationDelayMs` に対応し、ログや
    /// 解析のように「TIMESTAMP から表示までどれだけ待つか」を読むために使う。
    ///
    /// 基準の遅れを含まない jitter buffer の遅延は、トラックを指定する
    /// [`PlayoutTimeline::presentation_extra_delay_us`] (音声) と
    /// [`PlayoutTimeline::video_delay_us`] (映像) で読む。スケジューラへ渡す値は
    /// そちらである (時計がずれている間も表示の並べ方は決まっているため)。
    pub fn presentation_delay_us(&self) -> Option<i64> {
        self.presentation_delay_us_of(Track::Video)
            .or_else(|| self.presentation_delay_us_of(Track::Audio))
    }

    /// 音声の jitter buffer の遅延 (マイクロ秒)。まだ観測していなければ None
    ///
    /// 音声の自動予算 (上限適用後) である。直近 2 秒の到着の揺らぎ (先行量との和は 100 ms
    /// まで) と繰り返す遅着の推定の大きい方に、出力時計で測った実出力の先行量を足す。
    /// 下限は [`TIMELINE_AUDIO_DELAY_FLOOR_US`] であり、100 ms を超えるのは、繰り返す
    /// 遅着と先行量の和がそれを求めるときだけである (`update_audio_delay`)。過去の穴や
    /// 時間圧縮を理由に、別の上限を広げない。
    /// moqt-js の `playoutDelayMs` に対応する。
    ///
    /// 壁時計の TIMESTAMP を持たない音を到着基準で並べるときの再生の遅れに使う。
    /// `target_latency` と同期の制御による下限は含まない
    /// ([`PlayoutTimeline::presentation_extra_delay_us`] を使う)。
    ///
    /// トラックを指定して再生の遅れを返す [`crate::playout::buffer::PlayoutBuffer::playout_delay_us`] とは異なり、
    /// このメソッドは音声の自動予算だけを返す。
    pub fn playout_delay_us(&self) -> Option<i64> {
        let own_delay_us = self.tracks[Track::Audio.index()].delay_us?;
        Some(own_delay_us.min(self.presentation_cap_us()))
    }

    /// 音声の表示の遅れのうち、基準の遅れを除いた分 (マイクロ秒)
    ///
    /// 自分の jitter buffer の遅延と、`target_latency` を総遅延として満たす待ちの大きい方に、
    /// 同期の制御が足した分 ([`TrackBreakdown::sync_extra_delay_us`]) を加えた値であり、
    /// 上限で切る。まだ観測していなければ None。
    ///
    /// [`PlayoutTimeline::presentation_delay_us`] が基準の遅れを含むのに対し、こちらは
    /// 含まない。名前の "extra" は「基準の遅れを除いた分」の意味であり、同期の制御が
    /// 足した分だけを指すのではない。moqt-js の `presentationExtraDelayMs` に対応し、
    /// 音声を鳴らす時刻を決めるスケジューラへ渡す値である。時計がずれている
    /// (TIMESTAMP を使えない) 間も、音声の並べ方はこの値で決まる。
    pub fn presentation_extra_delay_us(&self) -> Option<i64> {
        self.delay_us_of(Track::Audio)
    }

    /// 映像の jitter buffer の遅延 (マイクロ秒)
    ///
    /// 映像の表示待ちのキューが保持する長さである。`target_latency` を総遅延として満たす
    /// 待ちと同期の制御が足した分を含む。まだ観測していなければ None。
    pub fn video_delay_us(&self) -> Option<i64> {
        self.delay_us_of(Track::Video)
    }

    /// 目標の表示時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    ///
    /// `timestamp_us` はそのデータの TIMESTAMP (Unix epoch マイクロ秒)。
    /// moqt-js の `presentationWallClockMicros` に対応する。このトラックの TIMESTAMP を
    /// 使わない (基準がまだ無い、または基準がずれている) ときは None。
    pub fn present_us(&self, track: Track, timestamp_us: i64) -> Option<i64> {
        let delay_us = self.presentation_delay_us_of(track)?;
        Some(timestamp_us.saturating_add(delay_us))
    }

    /// 表示した、または鳴らし始めた実績を記録する
    ///
    /// `timestamp_us` は表示した (鳴らし始めた) TIMESTAMP (Unix epoch マイクロ秒)、
    /// `presented_wall_clock_us` は実際に表示した (鳴らし始めた) 時刻 (Unix epoch
    /// マイクロ秒)。音声では、予約した時刻ではなく、出力が実際にその音を鳴らし始めた
    /// 位置を渡すこと。映像では時刻付きの提示として記録する
    /// ([`PlayoutTimeline::audio_output_skew`] の照合に使う)。
    pub fn record_presentation(
        &mut self,
        track: Track,
        timestamp_us: i64,
        presented_wall_clock_us: i64,
    ) {
        self.record_presentation_with_target(track, timestamp_us, presented_wall_clock_us, None);
    }

    /// 表示した実績と、音声の予定を記録する
    ///
    /// `target_wall_clock_us` は音声の予定 (受信側の壁時計、マイクロ秒)。
    /// 出力の時計が有効なときだけ渡す。映像では無視する。音声では、予定より遅れた分
    /// (`presented_wall_clock_us - target_wall_clock_us`、0 以上
    /// [`TIMELINE_MAX_PRESENTATION_DELAY_MS`] 以下) を 250 ms の時定数で平滑化し、
    /// [`PlayoutTimeline::delay_breakdown`] の `audio_playout_correction_us` と、映像の
    /// 合わせ先へ反映する。
    ///
    /// 実績は同期の目標に反映するが、同期の観測時計は進めない。過去に描画した音声の通知や、
    /// 次の表示の機会に映る映像の時刻は、現在の時刻ではないためである。
    pub fn record_presentation_with_target(
        &mut self,
        track: Track,
        timestamp_us: i64,
        presented_wall_clock_us: i64,
        target_wall_clock_us: Option<i64>,
    ) {
        if track == Track::Audio
            && let Some(target_wall_clock_us) = target_wall_clock_us
        {
            // 出力の都合で予定より遅れた分を、映像の合わせ先へ反映する。残差そのものを
            // 平滑化し、既に補償した映像の遅延を入力へ戻さない。250 ms の時定数で瞬間的な
            // 予約の揺れを抑える。最初の出力と長い停止の後は、その場で対応を作り直す
            let elapsed_us = self
                .audio_playout_correction_at_us
                .map(|at_us| presented_wall_clock_us.saturating_sub(at_us));
            let residual_us = presented_wall_clock_us
                .saturating_sub(target_wall_clock_us)
                .max(0)
                .min(TIMELINE_MAX_PRESENTATION_DELAY_MS.saturating_mul(1_000));
            self.audio_playout_correction_us = match elapsed_us {
                Some(elapsed_us) if elapsed_us <= TIMELINE_SKEW_WINDOW_US => {
                    // JS の `correction += weight * (residual - correction)`、
                    // `weight = elapsed / (SMOOTHING + elapsed)` を、重み付き平均の式
                    // `(correction * SMOOTHING + residual * elapsed) / (SMOOTHING + elapsed)`
                    // で整数に写す。差分へ掛ける形にすると、差分が小さいときに丸めで
                    // 0 に収束せず残るため、この形にする。再帰フィルタなので切り捨てを
                    // 続けると定常状態で下振れが積もる (20 ms 間隔で約 7 µs)。四捨五入して
                    // 偏りを無くす (JS の浮動小数との差は 1 マイクロ秒未満)
                    let elapsed_us = elapsed_us.max(0);
                    let denominator_us =
                        TIMELINE_AUDIO_PLAYOUT_CORRECTION_SMOOTHING_US.saturating_add(elapsed_us);
                    let numerator_us = self
                        .audio_playout_correction_us
                        .saturating_mul(TIMELINE_AUDIO_PLAYOUT_CORRECTION_SMOOTHING_US)
                        .saturating_add(residual_us.saturating_mul(elapsed_us));
                    // 0 以上であるため、分母の半分を足して切り捨てれば四捨五入になる
                    numerator_us
                        .saturating_add(denominator_us / 2)
                        .saturating_div(denominator_us)
                }
                // 最初の出力と、前回から 1 秒以上空いた (停止の後の) 出力は、その場で
                // 作り直す
                _ => residual_us,
            };
            self.audio_playout_correction_at_us = Some(presented_wall_clock_us);
        }
        let record = PresentationRecord {
            timestamp_us,
            presented_wall_clock_us,
        };
        self.presented[track.index()] = Some(record);
        if track == Track::Video {
            self.latest_video_presentation_is_timed = true;
        }
        // 実績の時刻は過去にも未来にもなり得るため、鮮度や補償を戻す予算の時計を進めない
        self.update_sync_delays();
    }

    /// 同期ずれの推定値 (マイクロ秒)。映像の表示が音声より遅れていれば正
    ///
    /// 直近に表示した音声と映像それぞれの「表示時刻 − TIMESTAMP」の差を取る。両方が
    /// [`TIMELINE_SKEW_WINDOW_US`] 以内の実績を持つときだけ値を返す。`now_us` は受信側の
    /// 壁時計の現在時刻であり、実績の鮮度はこの時刻で測る。実績の新しい方だけを基準に
    /// すると、両方の出力が止まった後も過去の値が失効しないためである。捨てた音と write
    /// しなかったフレームは実績に含めないため、捨てが続くと実績が古くなり None になる。
    pub fn skew_us(&self, now_us: i64) -> Option<i64> {
        let audio = self.presented[Track::Audio.index()]?;
        let video = self.presented[Track::Video.index()]?;
        // 描画した音声にも出力待ちがあるため、実績間の距離と現在からの鮮度を検査する
        let latest_us = now_us
            .max(audio.presented_wall_clock_us)
            .max(video.presented_wall_clock_us);
        if latest_us.saturating_sub(audio.presented_wall_clock_us) > TIMELINE_SKEW_WINDOW_US
            || latest_us.saturating_sub(video.presented_wall_clock_us) > TIMELINE_SKEW_WINDOW_US
        {
            return None;
        }
        let audio_offset_us = audio
            .presented_wall_clock_us
            .saturating_sub(audio.timestamp_us);
        let video_offset_us = video
            .presented_wall_clock_us
            .saturating_sub(video.timestamp_us);
        Some(video_offset_us.saturating_sub(audio_offset_us))
    }

    /// 最後に提示した映像と、その提示時刻に対応する音声の媒体時刻を照合する
    ///
    /// `position_at` は映像の提示時刻 (受信側の壁時計、Unix epoch マイクロ秒) を受け取り、
    /// その時刻に出力した音声の媒体位置を返す (分からなければ None)。返り値の
    /// [`AudioOutputSkew::skew_us`] は「音声の媒体時刻 − 映像の TIMESTAMP」であり、正なら
    /// 音声が先行している。`now_us` は受信側の壁時計の現在時刻である。
    ///
    /// 次のときは None を返す (`position_at` は呼ばない)。
    ///
    /// - 映像の実績が無い、または最後に提示した映像が時刻なしである
    ///   ([`PlayoutTimeline::record_untimed_video_presentation`])
    /// - 映像の提示時刻が `now_us` より未来である
    /// - 映像の提示時刻が `now_us` から [`TIMELINE_SKEW_WINDOW_US`] より前である
    ///
    /// `position_at` が None を返したときも None を返す。[`PlayoutTimeline::skew_us`] が
    /// 別々の実績の差を取るのに対し、こちらは同じ提示時刻での対応を取る。どちらも物理
    /// 出力の測定ではない。
    pub fn audio_output_skew(
        &self,
        now_us: i64,
        position_at: impl FnOnce(i64) -> Option<AudioOutputMediaPosition>,
    ) -> Option<AudioOutputSkew> {
        if !self.latest_video_presentation_is_timed {
            return None;
        }
        let video = self.presented[Track::Video.index()]?;
        if video.presented_wall_clock_us > now_us
            || now_us.saturating_sub(video.presented_wall_clock_us) > TIMELINE_SKEW_WINDOW_US
        {
            return None;
        }
        let audio = position_at(video.presented_wall_clock_us)?;
        Some(AudioOutputSkew {
            skew_us: audio.timestamp_us.saturating_sub(video.timestamp_us),
            audio_kind: audio.kind,
        })
    }

    /// 時刻なしで映像を提示したことを記録する
    ///
    /// 時刻なしの映像 (TIMESTAMP を使わず到着順に出したフレーム) は音声の出力位置との
    /// 照合に使わない。次に時刻付きの映像を記録するまで
    /// [`PlayoutTimeline::audio_output_skew`] は None を返す。[`PlayoutTimeline::skew_us`]
    /// が使う実績は変えない (最後に時刻付きで提示した値を残す)。
    pub fn record_untimed_video_presentation(&mut self) {
        self.latest_video_presentation_is_timed = false;
    }

    /// 2 つのトラックで基準を共有しているか
    ///
    /// 共有できないのは、どちらかに新しい観測が無いときと、基準の差が
    /// 「遅い側を待つ」ことで合わせられないときである (差が表示の遅れの上限を超えている、
    /// または差が動き続けている = TIMESTAMP が壁時計からずれている)。理由は
    /// [`PlayoutTimeline::delay_breakdown`] の `unshared_reason` に出る。
    pub fn sharing_bases(&self) -> bool {
        self.unshared_reason() == UnsharedReason::None
    }

    /// 基準を共有できていない理由
    ///
    /// 未観測 (どちらかに新しい観測が無い、どちらかの基準か表示の遅れがまだ無い) を先に
    /// 見る。差と動きの判定は基準がそろってから意味を持つ (差が 0 であるとも、動きが
    /// 無いとも言えない)。動きは差より先に見る。動き続けている差は経路の遅れではなく
    /// 時計のずれであり、合わせることをやめる原因そのものであるため、差の大きさより先に
    /// 知りたい。
    ///
    /// 新しい観測とは、フレーム間隔から決まる寿命 ([`TIMELINE_SYNC_OBSERVATION_MIN_LIFETIME_US`]
    /// 〜 [`TIMELINE_SYNC_OBSERVATION_MAX_LIFETIME_US`]) の内にあり、失効から戻った後なら
    /// 通常の周期で届くことを確かめ直した観測である。
    pub fn unshared_reason(&self) -> UnsharedReason {
        let audio = &self.tracks[Track::Audio.index()];
        let video = &self.tracks[Track::Video.index()];
        if !self.sync_observations_fresh()
            || audio.base_us.is_none()
            || video.base_us.is_none()
            || audio.delay_us.is_none()
            || video.delay_us.is_none()
        {
            return UnsharedReason::Unobserved;
        }
        if self.base_difference_drifted() {
            return UnsharedReason::Drift;
        }
        if self
            .current_base_difference_us()
            .unwrap_or(0)
            .saturating_abs()
            > self.base_difference_limit_us()
        {
            return UnsharedReason::Difference;
        }
        // 直前にやめた判定を保持している (閾値が動いても往復させない)
        if self.held_unshared_stream().is_some() {
            return UnsharedReason::Hold;
        }
        UnsharedReason::None
    }

    /// 音声と映像の遅延の内訳 (遅延の解析に使う)
    ///
    /// 「表示の遅れがどこで生じているか」と「2 つのトラックを同じ時計として扱えている
    /// か」を 1 つの値にまとめる。表示時刻そのものは [`PlayoutTimeline::present_us`] が
    /// 返す。
    pub fn delay_breakdown(&self) -> DelayBreakdown {
        // 動きの判定に使っている水準と、そこからの隔たり。水準がまだ無ければ隔たりも無い
        let settled_us = self.settled_base_difference_us;
        let value_us = self.base_difference_value_us;
        let reason = self.unshared_reason();
        DelayBreakdown {
            audio: self.track_breakdown(Track::Audio),
            video: self.track_breakdown(Track::Video),
            audio_playout_correction_us: self.audio_playout_correction_us,
            base_difference_us: if self.sync_observations_fresh() {
                self.current_base_difference_us()
            } else {
                None
            },
            base_difference_recent_us: value_us,
            base_difference_settled_us: settled_us,
            base_difference_deviation_us: match (settled_us, value_us) {
                (Some(settled_us), Some(value_us)) => {
                    Some(value_us.saturating_sub(settled_us).saturating_abs())
                }
                _ => None,
            },
            sharing_bases: reason == UnsharedReason::None,
            unshared_reason: reason,
            base_drift_us_per_second: self.base_drift_us_per_second(),
            base_drift_limit_us: TIMELINE_BASE_DRIFT_US,
            base_unshared_return_us: self.base_unshared_return_us(),
            presentation_delay_cap_us: self.presentation_cap_us(),
            audio_delay: self.audio_delay_stats(),
        }
    }

    /// トラックごとの表示時刻の内訳
    fn track_breakdown(&self, track: Track) -> TrackBreakdown {
        let state = &self.tracks[track.index()];
        TrackBreakdown {
            base_delay_us: state.base_us,
            jitter_delay_us: state.delay_us,
            sync_extra_delay_us: self.sync_extra_us[track.index()],
            presentation_delay_us: self.presentation_delay_us_of(track),
            presentation_delay_cap_us: self.presentation_cap_us(),
        }
    }

    /// 1 つのトラックの基準と学習と実績だけを消す。世代は進めない
    ///
    /// 音声の再生を止めたときなど、そのトラックを観測していない状態に戻す。表示時刻の式は
    /// 残ったトラックの値だけで決まるようになる。世代を進めると、既に積んでいる映像
    /// フレームの表示時刻が決められなくなり、到着順に落ちてしまう。
    ///
    /// 音声を消すと [`PlayoutTimeline::audio_presentation_epoch`] を進め、出力時計に
    /// 結び付いた観測も捨てる ([`PlayoutTimeline::discard_audio_output_observations`])。
    /// 映像を消すと、最後の提示を時刻なしとして扱う
    /// ([`PlayoutTimeline::record_untimed_video_presentation`])。
    ///
    /// 同期が足していた分は即座に 0 に戻す。残ったトラックの表示時刻が前に動くため、その
    /// トラックのキューに積んだフレームは表示時刻を過ぎ、目標表示時刻に最も近い 1 枚以外が
    /// 捨てられ得る。
    /// 消えたトラックの遅延を引きずり続けるより、この副作用を受け入れる。
    pub fn reset_track(&mut self, track: Track) {
        self.tracks[track.index()] = TrackState::new();
        match track {
            Track::Audio => {
                self.audio_presentation_epoch = self.audio_presentation_epoch.saturating_add(1);
                self.audio_jitter_us = None;
                self.audio_peak_jitter.reset();
                self.audio_peak_jitter_us = None;
                self.audio_learning_since_us = None;
                self.discard_audio_output_observations();
            }
            Track::Video => {
                self.presented[Track::Video.index()] = None;
                self.record_untimed_video_presentation();
            }
        }
        // 同期の制御の状態も、そのトラックの観測が無い状態に戻す。基準の遅延
        // (target_latency) は呼び出し側が決めた値であり、残す。もう片方に足した分は、
        // 消したトラックとの差を合わせるためのものなので残さない (残すと、消えたトラック
        // の遅延を引きずり続ける)
        self.sync_extra_us = [0, 0];
        self.last_sync_us = None;
        self.last_own_floor_us = None;
        self.sync_decay_not_before_us = None;
        // 基準の差の履歴も消す (片方の基準が無い状態の差に意味は無い)
        self.clear_base_difference_observations();
        // 学習を消すとキューの上限 (フレーム間隔) も変わるため、切り下げた分を取り直す
        self.update_limited_us();
    }

    /// 音声の出力時計を取り直したとき、古い対応で求めた観測を捨てる
    ///
    /// 音声の表示の実績、出力の残差、到着基準の深さ、実出力の先行量を捨て、音声の自動
    /// 予算を求め直す。到着の揺らぎの学習と基準は残す (トラックごと消すときは
    /// [`PlayoutTimeline::reset_track`] を使う)。
    pub fn discard_audio_output_observations(&mut self) {
        self.presented[Track::Audio.index()] = None;
        self.audio_playout_correction_us = 0;
        self.audio_playout_correction_at_us = None;
        self.audio_arrival_delay_observation = None;
        self.audio_output_lead_us = None;
        self.audio_output_leads.clear();
        self.update_audio_delay();
    }

    /// 音声の表示の世代
    ///
    /// [`PlayoutTimeline::reset_track`] で音声を消すたびに 1 進む
    /// ([`PlayoutTimeline::reset`] と、TIMESTAMP の飛びによる取り直しを含む)。非同期に
    /// 届く音声の描画の通知が、消す前の基準へ戻さないように、通知を作ったときの世代と
    /// 比べるために使う。moqt-js の `audioPresentationEpoch` に対応する。
    pub fn audio_presentation_epoch(&self) -> u64 {
        self.audio_presentation_epoch
    }

    /// 基準と学習をすべて消す。次の観測で作り直す (TIMESTAMP の飛び、購読のやり直し)
    ///
    /// 世代と音声の表示の世代を進める。
    pub fn reset(&mut self) {
        self.generation = self.generation.saturating_add(1);
        for track in [Track::Audio, Track::Video] {
            self.reset_track(track);
        }
    }

    /// 基準を取り直した回数
    ///
    /// 取り直すと、それより前に積んだフレームの表示時刻は新しい基準では決められない
    /// (飛びの分だけ未来になる)。積む側が世代を見て、古いフレームを到着順に扱えるように
    /// する。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 表示の遅れの上限 (マイクロ秒)
    fn presentation_cap_us(&self) -> i64 {
        config::presentation_cap_us(
            &self.config,
            self.tracks[Track::Video.index()].frame_interval_us(),
        )
    }

    /// 音声を到着基準で並べるときの再生の遅れ (マイクロ秒)。まだ観測していなければ None
    ///
    /// 音声の TIMESTAMP が信用できないとき (基準を共有できないとき) に、映像を合わせる
    /// 先の時刻である。有効な実出力時計による新鮮な予約の深さを使う。まだ実値が無い
    /// 場合だけ予定の予算 ([`audio_arrival_delay_us`]) へフォールバックする。
    pub fn audio_arrival_delay_us(&self) -> Option<i64> {
        let now_us = match (
            self.tracks[Track::Audio.index()].last_arrival_us,
            self.tracks[Track::Video.index()].last_arrival_us,
        ) {
            (Some(audio_us), Some(video_us)) => audio_us.max(video_us),
            (Some(audio_us), None) => audio_us,
            (None, Some(video_us)) => video_us,
            (None, None) => i64::MIN,
        };
        if let Some(observation) = self.audio_arrival_delay_observation
            && now_us.saturating_sub(observation.at_us) <= TIMELINE_AUDIO_ARRIVAL_DELAY_WINDOW_US
        {
            return Some(observation.delay_us);
        }
        let playout_delay_us = self.playout_delay_us()?;
        Some(audio_arrival_delay_us_with_min(
            playout_delay_us,
            self.config.audio_min_delay_us,
        ))
    }

    /// トラックの表示の遅れ (マイクロ秒)。TIMESTAMP から表示時刻までの差であり、基準の
    /// 遅れと jitter buffer の遅延の和。まだ基準が無ければ None
    fn presentation_delay_us_of(&self, track: Track) -> Option<i64> {
        let state = &self.tracks[track.index()];
        let base_us = state.base_us?;
        // 基準が大きく離れているときは、大きい方のトラックの TIMESTAMP は壁時計から
        // ずれているとみなし、表示時刻を返さない (使う側が到着基準の再生へフォールバック
        // する)。表示時刻を返すと、ずれた分だけ未来の時刻になり、そのトラックがすべて
        // 捨てられる
        if self.drifted_stream() == Some(track) {
            return None;
        }
        let delay_us = self.delay_us_of(track)?;
        Some(base_us.saturating_add(delay_us))
    }

    /// トラックの jitter buffer の遅延 (マイクロ秒)。自分の揺らぎから求めた値と
    /// `target_latency` を総遅延として満たす待ちの大きい方に、同期の制御が足した分を
    /// 加えた値であり、上限 ([`PlayoutTimeline::presentation_cap_us`]) で切る。まだ観測
    /// していなければ None
    fn delay_us_of(&self, track: Track) -> Option<i64> {
        let uncapped_us = self.uncapped_delay_us_of(track)?;
        Some(uncapped_us.min(self.presentation_cap_us()))
    }

    /// 上限を掛ける前の jitter buffer の遅延 (マイクロ秒)
    ///
    /// 同期が足した分を含む。観測が無ければ None。
    fn uncapped_delay_us_of(&self, track: Track) -> Option<i64> {
        let natural_us = self.natural_delay_us_of(track)?;
        // 同期が足した分は、自分の下限の上に乗る
        Some(natural_us.saturating_add(self.sync_extra_us[track.index()]))
    }

    /// 同期が足した分を含まない、トラックの表示の遅れの待ち (マイクロ秒)
    ///
    /// 自分の jitter buffer の遅延と、`target_latency` を総遅延として満たすために必要な
    /// 待ちの大きい方である。`target_latency` はエンコーダーに入った時刻から表示するまでの
    /// 壁時計の差であり (draft-ietf-moq-msf-02 §5.2.9)、基準の遅れ (TIMESTAMP から復号の
    /// 出力までの最小の遅れ) はその中に含まれる。したがって必要とする待ちは
    /// `target_latency - 基準の遅れ` になる。
    ///
    /// 基準の遅れが負のとき (TIMESTAMP が受信側の壁時計より未来) は、送受信の時計の対応が
    /// 総遅延の定義に使えない。そのときは従来どおり、`target_latency` を TIMESTAMP からの
    /// 相対の下限として扱う。基準の遅れが目標以上に大きいとき (UNIX 時刻と相対時刻の
    /// 混同や、経路が目標より遅い場合) は目標の時刻を既に過ぎているため、負の待ちを作らず、
    /// 自分の jitter buffer の遅延だけを使う。
    ///
    /// 観測が無ければ None。
    fn natural_delay_us_of(&self, track: Track) -> Option<i64> {
        let own_delay_us = self.tracks[track.index()].delay_us?;
        if self.target_latency_ms <= 0 {
            return Some(own_delay_us);
        }
        let base_us = self.tracks[track.index()].base_us?;
        let target_us = self.target_latency_ms.saturating_mul(1_000);
        // 早く届く側のキューだけが上限に当たると、別々に切り下げた分がそのまま同期ずれに
        // なる。両方を観測している間は、両方のキューに収まる総遅延を共通の目標とする。
        let target_us = if self.sync_observations_fresh() {
            target_us.min(self.target_latency_cap_us())
        } else {
            target_us
        };
        Some(own_delay_us.max(target_us.saturating_sub(base_us.max(0))))
    }

    /// 最も早く届くトラックの待ちが最長になる総遅延の上限 (マイクロ秒)
    ///
    /// 未観測、停止中のトラックは除く。基準の遅れは、早く届く側 (小さい値) を使う。
    fn target_latency_cap_us(&self) -> i64 {
        let audio_us = self
            .sync_observation_fresh(Track::Audio)
            .then_some(self.tracks[Track::Audio.index()].base_us)
            .flatten();
        let video_us = self
            .sync_observation_fresh(Track::Video)
            .then_some(self.tracks[Track::Video.index()].base_us)
            .flatten();
        let earliest_us = match (audio_us, video_us) {
            (Some(audio_us), Some(video_us)) => audio_us.min(video_us),
            (Some(audio_us), None) => audio_us,
            (None, Some(video_us)) => video_us,
            (None, None) => 0,
        };
        earliest_us
            .max(0)
            .saturating_add(self.presentation_cap_us())
    }

    /// 1 つのトラックに、同期の根拠に使える新しい観測があるか
    fn sync_observation_fresh(&self, track: Track) -> bool {
        let Some(now_us) = self.sync_input_clock_us else {
            return false;
        };
        self.tracks[track.index()]
            .sync_observation
            .is_some_and(|observation| {
                !observation.recovering && now_us < observation.expires_at_us
            })
    }

    /// 上限に収まらず切り下げた分を更新する
    ///
    /// `target_latency` は基準の遅れを含む総遅延であるため、切り下げた分は
    /// `target_latency - (基準の遅れ + 上限)` になる。基準の遅れの分を二重に数えない。
    /// 総遅延として解釈できるトラックが無いとき (未観測、または基準の遅れが負) は、従来どおり
    /// 基準の遅れを 0 として上限との差を出す。
    fn update_limited_us(&mut self) {
        if self.target_latency_ms <= 0 {
            // target_latency を使っていないときは切り下げも起きない
            self.limited_us = 0;
            return;
        }
        self.limited_us = self
            .target_latency_ms
            .saturating_mul(1_000)
            .saturating_sub(self.target_latency_cap_us())
            .max(0);
    }

    /// キューが吸収できる長さで切った表示の遅れの上限 (マイクロ秒)
    fn delay_cap_us(&self, frame_interval_us: Option<i64>) -> i64 {
        config::presentation_cap_us(&self.config, frame_interval_us)
    }
}

impl Default for PlayoutTimeline {
    fn default() -> Self {
        Self::new()
    }
}
