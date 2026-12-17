//! 復号した音声を鳴らす時刻を決める
//!
//! 予約を「計画」と「確定」に分ける。計画 ([`AudioPlayoutScheduler::schedule`]) は音を
//! 鳴らす時刻と、詰める・伸ばす長さと、前の音との隙間だけを返し、状態を進めない。呼び出し
//! 側が実際に PCM を加工して出力へ積めた後に、実際の開始位置と長さで確定
//! ([`AudioPlayoutScheduler::commit`]) する。加工や投入に失敗した計画は次の計画で失効し、
//! 予約位置・時間伸縮・再同期の実績を巻き戻す必要が無い。
//!
//! 時刻基準 (TIMESTAMP から目標の時刻が決まるとき) と到着基準は、目標の作り方だけを変え、
//! 予約の上限・前の音との接続・圧縮と伸長の選択は同じ規則を使う。どちらの基準でも、遅れた
//! という理由だけで音は捨てない。未加工の終端が予約の上限を超える場合だけ捨てる。
//!
//! 時刻はすべて呼び出し側が引数で渡し、デバイス API やタイマーには触れない。単位は i64 の
//! マイクロ秒である。moqt-js は秒の浮動小数で計算するが、本実装はマイクロ秒の整数で計算し、
//! 判定に影響しない 1 マイクロ秒未満の差だけを丸め誤差として許す。
//!
//! 時刻基準では、媒体が連続していて予約が途切れていない間は、目標が後ろへ動いても直前の音の
//! 終端へつなぐ。目標は揺らぎの推定、出力の先行量、基準の遅れ、A/V 同期の補償で動く。動く
//! たびに穴を空けると、欠けていない音に補間の継ぎ目が入り、数 ms の位相の飛びとして聞こえる。
//! 足りない深さは時間伸長で戻す (NetEq の PreemptiveExpand と同じ考え方)。穴を空けるのは、
//! 媒体が実際に欠けたときと、予約が尽きたときだけである。
//!
//! 到着が再生より遅い状態が続き、時刻基準の予定を過ぎて届いた音で予約が尽きることが
//! [`AUDIO_PLAYOUT_STARVATION_US`] のうちに 2 回起きたら、供給不足として扱う。供給不足の間は、
//! 伸縮の合わせ先を「到着 + 予算 ([`AudioPlayoutInput::delay_us`])」と時刻基準の予定の遅い方
//! にする。合わせ先より浅い音は圧縮せず、時間伸長で深さを戻す。合わせ先を超えて溜まった分
//! だけを圧縮する。供給不足の間にまた尽きたときは、次の音を 1 フレーム分
//! ([`AUDIO_PLAYOUT_STARVATION_RESUME_US`]) だけ深く置く。予定を過ぎて届く音が
//! [`AUDIO_PLAYOUT_STARVATION_US`] 無ければ解除する。1 回だけの遅着 (停止の後にまとめて
//! 届く場合を含む) は供給不足にしない。この判定は確定した計画の時刻だけで状態を進め、
//! 計画を作っただけでは [`AudioPlayoutScheduler::starvations`] を増やさない。
//!
//! moqt-js の `src/playout/audioPlayout.ts` (HEAD `2c4bd200`) に対応する。moqt-js は出力側の
//! `AudioWorklet` が実際の欠落を検出して補間するため、計画に補間の予約位置を持たない。
//! moqt-rs の出力 (`raw_player`) は FIFO であり、隙間を書き込みの前に材料化しないと後続が
//! 早く鳴って出力が枯れる。そのため計画には、材料化に使う隙間の全長と、補間してよい長さと、
//! 予約できなかった前置きの長さを moqt-rs 側の追加情報として持たせる。この FIFO のための
//! 追加情報と [`AudioPlayoutScheduler::note_underrun`] が moqt-js との違いである。
//!
//! TIMESTAMP が無い音と、時刻の候補を区別できなかった音
//! ([`AudioPlayoutInput::timestamp_us`] が `None`) は、到着基準でいまの出力の末尾へつなぎ、
//! 媒体時刻と再生時刻の対応 (基準) を残さない。逆順に届いた古い音を捨てるかどうか
//! ([`crate::playout::reservation_order`]) は計画の前に呼び出し側が決め、捨てた音は
//! [`AudioPlayoutScheduler::record_media_drop`] で数える。

/// 再生の遅れの下限 (マイクロ秒)
///
/// 揺らぎから求めた遅れがまだ無いときの値。呼び出し側が `delay_us` へ渡す。共有の時間軸が
/// 使う下限 ([`crate::playout::timeline::TIMELINE_AUDIO_DELAY_FLOOR_US`]) と同じ値であり、
/// 定義は時間軸側に置く (揺らぎから求めた遅れをその値で下限にするため)。ここではその定義を
/// そのまま使う。時間軸の設定で下限を変えた場合、呼び出し側は
/// [`crate::playout::timeline::PlayoutTimeline::config`] の
/// [`crate::playout::timeline::TimelineConfig::audio_min_delay_us`] を使う。
pub const AUDIO_PLAYOUT_DELAY_US: i64 = crate::playout::timeline::TIMELINE_AUDIO_DELAY_FLOOR_US;

/// 並べすぎとみなす余裕 (マイクロ秒)
///
/// 並べすぎの判定は「再生の遅れ + この余裕」で行い、その合計を
/// [`AUDIO_PLAYOUT_MAX_DELAY_US`] (300 ms) に保つ。
pub const AUDIO_PLAYOUT_BACKLOG_US: i64 = AUDIO_PLAYOUT_MAX_DELAY_US - AUDIO_PLAYOUT_DELAY_US;

/// 並べすぎとみなす、再生の遅れの合計の上限 (マイクロ秒)
///
/// moqt-js の `AUDIO_PLAYOUT_MAX_DELAY_SECONDS` に対応する。並べすぎの判定は
/// `max(学習した遅れ, 表示の遅れ) + 余裕` がこの値を超えるかで行う。
pub const AUDIO_PLAYOUT_MAX_DELAY_US: i64 = 300_000;

/// 鳴らす時刻の下限 (今からどれだけ先にするか、マイクロ秒)
///
/// moqt-js の `AUDIO_PLAYOUT_MIN_LEAD_SECONDS` に対応する。描画量子とメッセージの配送の
/// ための先行量であり、実際に投入する直前にも時計を読み直す。moqt-rs の出力は FIFO で
/// あり、この値は「今からこれだけ先に置けば積める」という下限として使う。
pub const AUDIO_PLAYOUT_MIN_LEAD_US: i64 = 10_000;

/// 時間圧縮を始める遅れ (マイクロ秒)
///
/// 目標に対する遅れがこれ未満のときは詰めない。時間圧縮は波形のピッチ周期 (2.5 ms 以上
/// 15 ms 以下) を 1 つ削る操作であり、削る長さは周期で決まって要求では選べない。遅れが
/// 数 ms しかないときに動かすと、削った分だけ「早すぎる」側へ振れ、次の音でまた遅れて
/// 詰める往復になる。往復のたびに周期が 1 つ消えるため、声では粗さ・ざらつきとして聞こえる。
///
/// moqt-js の実測 (2026-10-14、実リレー経由の 60 秒、16 kHz モノラル) では、遅れが約
/// 2.5 ms で安定しているのに 60 秒の再生で 2727 ms を詰めていた。この値にすると
/// 722〜780 ms まで減り、鳴り始めの遅れは 98 ms から 113〜114 ms へ僅かに伸びるだけで
/// あった。時間圧縮を始めるかどうかの閾値そのものであり、A/V 同期の不感帯
/// ([`crate::playout::timeline::TIMELINE_SYNC_MIN_DELTA_US`]) とは独立に決めた値である。
///
/// これは scheduler の既定値であり、時間軸が観測から求めた値
/// ([`crate::playout::timeline::PlayoutTimeline::compression_deadband_us`]) を
/// [`AudioPlayoutInput::stretch_min_us`] で渡すと、時刻基準と到着基準の両方でそちらを使う。
pub const AUDIO_PLAYOUT_STRETCH_MIN_US: i64 = 20_000;

/// 目標から離れすぎとみなす量 (マイクロ秒)
///
/// 経路の停止などで目標から大きく離れた音を鳴らすと、その分だけ音が遅れたままになる。
/// ただし鳴り遅れを理由に音は捨てない (捨てると語尾が切れる)。音がまだ鳴っている間は
/// 到着基準へ並べ直さず、遅れたまま鳴らし続ける ([`AudioPlayoutScheduler::schedule`] を
/// 参照)。
pub(crate) const AUDIO_PLAYOUT_MAX_LATENESS_US: i64 = 500_000;

/// 供給不足とみなす間隔 (マイクロ秒)
///
/// 予定を過ぎて届いた音で予約が尽きることが、この間隔のうちに 2 回起きたら供給不足とみなす。
/// 予定を過ぎて届く音がこの長さ無ければ解除する。1 回だけの遅着 (停止の後にまとめて届く
/// 場合を含む) は供給不足にしない。moqt-js の `AUDIO_PLAYOUT_STARVATION_SECONDS` に対応する。
pub const AUDIO_PLAYOUT_STARVATION_US: i64 = 1_000_000;

/// 供給不足の間に予約が尽きたとき、次の音を書ける最も早い位置より深く置く長さ (マイクロ秒)
///
/// Opus の 1 フレーム分 (20 ms) である。補間 1 回がこの分だけ長くなる代わりに、次に届く
/// までの不足を覆える。時間伸長が成立しない音が続いても、届くたびに尽きることを防ぐ。
/// moqt-js の `AUDIO_PLAYOUT_STARVATION_RESUME_SECONDS` に対応する。
pub const AUDIO_PLAYOUT_STARVATION_RESUME_US: i64 = 20_000;

/// 到着基準へ並べ直したとみなす、ずらす幅の下限 (マイクロ秒)
///
/// 予約できる最も早い時刻へずらすだけのとき (出力のバッファが既に到着 + 再生の遅れより
/// 先に進んでいて、音が連続したまま鳴るとき) は、ずらす幅が数ミリ秒以下になる。遅れて
/// 届いた音を到着 + 再生の遅れへ置き直すときは数百ミリ秒になる。音 1 つ (Opus で 20 ms)
/// の半分未満のずれは、媒体時刻が跳んだとはみなさない (基準を取り直した回数に数えない)。
pub(crate) const AUDIO_PLAYOUT_RESYNC_MIN_JUMP_US: i64 = 10_000;

/// 連続予約の丸め誤差を吸収する範囲 (マイクロ秒)
///
/// 前の音の終わりとの差がこれ以下なら、その終わりへ揃えて 1〜2 サンプルの無音を作らない。
/// 0.5 ms は 48 kHz で 24 サンプルである。前の音の終わりが今より過去なら、過去への予約に
/// なるため揃えない。moqt-js の `AUDIO_PLAYOUT_SNAP_SECONDS` に対応する。
pub const AUDIO_PLAYOUT_SNAP_US: i64 = 500;

/// 媒体が連続しているとみなす TIMESTAMP の差 (マイクロ秒)
///
/// 直前に確定した音の計画上の終端 TIMESTAMP と今回の TIMESTAMP の差がこの値以内なら、同じ
/// 媒体が連続しているとみなして予約の終端へつなぐ。整数マイクロ秒への丸めだけを許す幅で
/// あり、moqt-js の `AUDIO_PLAYOUT_CONTIGUOUS_MICROSECONDS` (1 マイクロ秒と 1 µs 未満の
/// 丸め許容) を、整数マイクロ秒で同じ働きをする 1 マイクロ秒として表す。
const AUDIO_PLAYOUT_CONTIGUOUS_US: i64 = 1;

/// 補間する隙間の下限 (マイクロ秒)
///
/// これ以下の隙間は補間しない。以前は 5 ms だったが、実リレーの収録では 5 ms 以下の無音が
/// 27 個 (合計 62.9 ms) あり、その両端の段差がクリックとして聞こえていた。これ以下の隙間は
/// 多くの場合 [`AUDIO_PLAYOUT_SNAP_US`] で前の音の終わりへ揃えられ、穴にならない。
///
/// moqt-js は欠落の判断と補間を出力側 (`AudioWorklet`) が持つため、予約側にこの定数を
/// 持たない。moqt-rs の出力は FIFO であり、隙間を書き込みの前に材料化するため、補間して
/// よい長さを予約側が返す (moqt-rs 固有)。
pub const AUDIO_PLAYOUT_MIN_CONCEAL_US: i64 = 500;

/// 補間する隙間の上限 (マイクロ秒)
///
/// これより長い欠落は補間で埋めきらず、超えた分は無音のまま残す。出力側で生成する続き音の
/// 長さ ([`crate::playout::expansion::AUDIO_EXPANSION_SECONDS`]、100 ms) と同じ値である
/// (moqt-rs 固有。[`AUDIO_PLAYOUT_MIN_CONCEAL_US`] を参照)。
pub const AUDIO_PLAYOUT_MAX_CONCEAL_US: i64 = 100_000;

/// 1 つの音を鳴らすかを決める入力 (すべてマイクロ秒)
#[derive(Debug, Clone, Copy)]
pub struct AudioPlayoutInput {
    /// 今の時刻 ([`AudioPlayoutDecision::Play::start_at_us`] と同じ軸)
    ///
    /// 出力のバッファへ既に積まれた分だけ、実際に鳴る位置より先に進む。到着基準の遅れは
    /// [`AudioPlayoutInput::arrival_us`] から数える。
    pub now_us: i64,
    /// 到着した音がまだ鳴っていない位置 ([`AudioPlayoutInput::now_us`] と同じ軸)
    ///
    /// 呼び出し側が、音が届いた時点で実際に鳴っている位置を渡す。到着基準で並べるときの
    /// 遅れ ([`AudioPlayoutInput::arrival_delay_us`]) はこの位置から数える。`now_us` から
    /// 数えると、実際に鳴るのは「到着 + 到着基準の遅れ + 出力のバッファの分」になる。
    /// 時計の対応が無いときは `now_us` と同じ値を渡す。
    pub arrival_us: i64,
    /// 音の TIMESTAMP。時刻の候補を区別できない音と、TIMESTAMP の無い音は `None`
    ///
    /// `None` の音は時刻基準では並べず、到着基準で直前の音の終わり (まだ無ければ到着 +
    /// 到着基準の遅れ) へつなぐ。確定しても媒体時刻と再生時刻の対応 (基準) を残さない。
    /// 曖昧なラベルから到着順の予約に新たな穴を作らないためである。
    pub timestamp_us: Option<i64>,
    /// 音の長さ (0 以上)
    pub duration_us: i64,
    /// 目標の開始時刻。無いこともある
    pub target_start_us: Option<i64>,
    /// 目標を守るか
    pub enforce_target: bool,
    /// 共有の時間軸が学習した再生の遅れ (揺らぎから求めた音声の遅れ)
    ///
    /// 並べすぎの上限 ([`AUDIO_PLAYOUT_BACKLOG_US`] を足す相手) に使う。到着基準で鳴らす
    /// ときの遅れは [`AudioPlayoutInput::arrival_delay_us`] を使う。供給不足の間は、到着
    /// ([`AudioPlayoutInput::arrival_us`]) にこの値を足した位置を「到着 + 予算」の深さとして
    /// 伸縮の合わせ先と再開位置の上限に使う。
    pub delay_us: i64,
    /// 到着基準で鳴らすときの再生の遅れ (マイクロ秒)
    ///
    /// 呼び出し側が
    /// [`crate::playout::timeline::audio_arrival_delay_us_with_min`] で求めた値 (下限は
    /// 時間軸の設定、上限は [`crate::playout::timeline::TIMELINE_ARRIVAL_DELAY_US`]) を
    /// 渡す。共有の時間軸が学習した遅れをそのまま渡すと、TIMESTAMP が壁時計からずれて
    /// いるトラックではそのずれの分だけ大きく育った値で鳴ってしまう。
    pub arrival_delay_us: i64,
    /// 表示の遅れ (表示時刻に使う遅れ。時間軸が渡す)
    pub presentation_delay_us: i64,
    /// 目標ごとの圧縮の不感帯 (マイクロ秒)
    ///
    /// 呼び出し側が時間軸の
    /// [`crate::playout::timeline::PlayoutTimeline::compression_deadband_us`] で求めた値を
    /// 渡す。時刻基準と到着基準の両方が使い、`None` のときは scheduler の既定値
    /// ([`AUDIO_PLAYOUT_STRETCH_MIN_US`]) を使う。低遅延の指定があるときは、停止後の
    /// 余分な待ちを固定しないよう、呼び出し側が下限の半分 (最小 5 ms、最大 20 ms) に
    /// 抑えた値を渡す。
    pub stretch_min_us: Option<i64>,
}

/// 鳴らす時刻を決めるのに使った計画
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlayoutBasis {
    /// 時間軸が TIMESTAMP から決めた目標の時刻に従う
    Timestamp,
    /// 目標の時刻を使えない、または守れないため、到着から一定の遅れで鳴らす
    Arrival,
}

/// 鳴らすと決めた音の値 (すべてマイクロ秒)
///
/// [`AudioPlayoutScheduler::commit`] が返す。音声の再生の観測値
/// ([`crate::playout::timing::AudioPlayoutTimingStats`]) へ渡す値であり、予定に対する
/// 余裕 (再生予定時刻 - 到着) と到着から鳴り始めるまでの時間 (鳴り始める時刻 - 到着) は
/// ここから求められる。長さは実際に出力へ積んだ PCM の長さであり、時間圧縮と時間伸長を
/// 適用した後の値である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutPlay {
    /// 到着した音がまだ鳴っていない位置 ([`AudioPlayoutInput::arrival_us`])
    pub arrival_us: i64,
    /// 目標の開始時刻 ([`AudioPlayoutInput::target_start_us`])。無いこともある
    pub target_start_us: Option<i64>,
    /// 実際に鳴り始める時刻
    pub start_at_us: i64,
    /// 実際に鳴る長さ (0 より大きい)
    pub played_us: i64,
    /// 鳴らす時刻を決めるのに使った計画
    pub basis: AudioPlayoutBasis,
}

/// PCM を加工して出力へ積んだ後に、計画を確定する値 (すべてマイクロ秒)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutCommit {
    /// 実際に鳴り始める時刻。計画した開始時刻より前にはできない
    ///
    /// 呼び出し側が出力の空きに合わせて開始を後ろへ押し直したときは、押し直した後の値
    /// (実際に積んだ位置) を渡す。時間伸長を適用した場合は、伸ばした分の先頭が計画より
    /// 前になることがあるため、押し直した後の値を渡すこと。
    pub start_at_us: i64,
    /// 実際に鳴る長さ (0 より大きい)
    ///
    /// 時間圧縮や時間伸長を適用した後の、実際に積んだ PCM の長さである。計画の長さとの
    /// 差が、詰めた量・伸ばした量として累積へ入る。
    pub played_us: i64,
}

/// 計画を確定できなかった理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlayoutCommitError {
    /// 確定できる計画が無い (まだ計画していない、次の計画で失効した、または確定済み)
    NoPendingPlan,
    /// 実際の開始時刻が計画より前である
    StartBeforePlan,
    /// 実際に鳴る長さが 0 以下である
    EmptyPlayed,
}

/// 鳴らす時刻の計画
///
/// [`AudioPlayoutScheduler::schedule`] が返す。計画の内容は [`AudioPlayoutPlan::decision`] で
/// 読み、実際に出力へ積んだ後に [`AudioPlayoutPlan`] をそのまま
/// [`AudioPlayoutScheduler::commit`] へ渡す。計画ごとに識別子を持つため、確定する前に次の
/// 音を計画した場合や、やり直した場合、同じ計画を二重に確定した場合は、古い計画では
/// 確定できない (計画の取り違えを防ぐ)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutPlan {
    /// 計画の識別子。schedule のたびに増える
    sequence: u64,
    /// 計画の内容
    decision: AudioPlayoutDecision,
}

impl AudioPlayoutPlan {
    /// 計画の内容 (鳴らす時刻・詰める長さ・隙間、または捨てる)
    pub fn decision(&self) -> AudioPlayoutDecision {
        self.decision
    }
}

/// 鳴らす時刻と詰める長さと隙間 (マイクロ秒)、または捨てる
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlayoutDecision {
    /// 鳴らす計画。実行して [`AudioPlayoutScheduler::commit`] で確定する
    Play {
        /// 鳴らす時刻 (今と同じ軸のマイクロ秒)
        start_at_us: i64,
        /// 鳴らす時刻を決めるのに使った計画。到着基準 ([`AudioPlayoutBasis::Arrival`]) の
        /// ときは、時間軸の再生予定時刻に従っていない (予定そのものは観測値として渡してよい)
        basis: AudioPlayoutBasis,
        /// 波形の周期で詰めてよい長さ (マイクロ秒)。0 なら詰めない
        ///
        /// 合わせ先からの遅れと音の長さの半分とキューの余裕 (直前の音の終わり − (今 +
        /// [`AudioPlayoutConfig::min_lead_us`])) の最小値であり、遅れが不感帯未満のとき、
        /// キューの余裕が 0 以下のとき、隙間を挟む到着基準の音では 0 である。合わせ先は
        /// 時刻基準では予定の開始時刻、到着基準では到着 + 再生の遅れ、供給不足の間は
        /// 「到着 + 予算」と予定の遅い方である。実際に詰められるかは波形しだいであり、
        /// 詰めた後に、実際に積んだ長さで [`AudioPlayoutScheduler::commit`] を呼ぶ。
        compress_us: i64,
        /// 到着基準の深さを戻すために伸長してよい長さ (マイクロ秒)。0 なら伸長しない
        ///
        /// 到着基準では、予定が到着 + 再生の遅れより不感帯以上に前になっているときに要求
        /// する。時刻基準では、媒体が連続していて目標が後ろへ動いた音と、供給不足の間の音
        /// だけを対象にし、合わせ先が開始位置より不感帯以上に後ろにあるときに要求する。
        /// 伸長してよい長さは音の長さと予約の上限までに抑える。実際に伸ばした後に、
        /// 伸ばした長さで [`AudioPlayoutScheduler::commit`] を呼ぶ。
        expand_us: i64,
        /// 前の音の終わりから今回の開始までの隙間の全長 (マイクロ秒)。0 なら隙間が無い
        ///
        /// 下限でも上限でも切り捨てない。呼び出し側が隙間を必ず材料化する
        /// ([`crate::playout::gap::materialize`]) ために、材料化する長さそのものを返す。
        /// moqt-js の `totalGapSeconds` に対応する。moqt-js の出力側 (`AudioWorklet`) は
        /// 実際の欠落を検出して補間するため、予約器が返す隙間を材料化する長さとしてこの
        /// 値を使わない。moqt-rs は FIFO へ積む前に隙間を材料化するため、この値と補間して
        /// よい長さ ([`AudioPlayoutDecision::Play::conceal_us`]) を契約に含める。
        total_gap_us: i64,
        /// 隙間のうち、補間してよい長さ (マイクロ秒)。0 なら補間しない
        ///
        /// 予約できる最も早い時刻から今回の開始までを、上限
        /// ([`AUDIO_PLAYOUT_MAX_CONCEAL_US`]) で切った値である。moqt-rs の出力は FIFO
        /// であり、材料化するのは全長 ([`AudioPlayoutDecision::Play::total_gap_us`]) だが、
        /// 続き音で埋めるのはこの長さまでにする。隙間の判断と補間を出力側が持つ moqt-js
        /// には対応する値が無く、moqt-rs 固有である。
        conceal_us: i64,
        /// 隙間のうち、予約できる最も早い時刻より前で補間できない長さ (マイクロ秒)
        ///
        /// 既に過去の分と、未来でも余裕に満たない分を含む。moqt-rs の出力は FIFO であり、
        /// 隙間は先頭から連続して材料化できるため、材料化の置き場所には使わない。計器に
        /// 残すときだけ使う。moqt-js は予約時に隙間を判定する経路を持たないため、この値も
        /// moqt-rs 固有である。
        unrecoverable_gap_us: i64,
    },
    /// 並べる音が溜まりすぎている (再生が追いついていない) ため捨てる
    ///
    /// 予約の上限を超える音だけを捨てる。媒体の順序が逆転した古い音を捨てるかどうかは
    /// 計画の前に呼び出し側が決める ([`crate::playout::reservation_order`])。
    Drop,
}

/// 鳴らす時刻の決定の設定
///
/// 並べすぎの余裕は [`AUDIO_PLAYOUT_BACKLOG_US`]、圧縮の不感帯の既定値は
/// [`AUDIO_PLAYOUT_STRETCH_MIN_US`] で固定であり、設定では変えない (moqt-js も設定から外した)。
/// 不感帯は音ごとに [`AudioPlayoutInput::stretch_min_us`] で渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutConfig {
    /// 鳴らす時刻の下限 (今からどれだけ先にするか、マイクロ秒)
    ///
    /// 実投入の直前に時計を読み直す場合は、計画と投入で同じ配送余裕を使う。別の余裕を
    /// 足すと、不要な待ちが常に残る。
    pub min_lead_us: i64,
}

impl Default for AudioPlayoutConfig {
    fn default() -> Self {
        Self {
            min_lead_us: AUDIO_PLAYOUT_MIN_LEAD_US,
        }
    }
}

/// 基準: この timestamp の音をこの時刻に鳴らす
#[derive(Debug, Clone, Copy)]
struct PlayoutAnchor {
    time_us: i64,
    timestamp_us: i64,
    /// 直前に確定した音の媒体上の終端 (計画の TIMESTAMP + 計画の長さ)
    ///
    /// 次の音が続きかどうかの判定に使う。実際に出力へ積んだ長さではなく、計画の長さを
    /// 足す。伸縮や押し直しで再生位置が動いても、媒体上の終端は計画の TIMESTAMP と長さで
    /// 決まるためである。
    end_timestamp_us: i64,
}

/// 1 つの音に対する供給不足の判定
///
/// 確定するまでは予約器の状態を変えず、確定したときにだけ状態と回数を進める。
#[derive(Debug, Clone, Copy)]
struct StarvationJudgement {
    /// 時刻基準の予定を過ぎて届いた音か
    late: bool,
    /// 予定を過ぎて届き、予約も尽きていた音か
    late_underrun: bool,
    /// この音を供給不足の状態として並べるか
    starving: bool,
}

/// 伸縮の量を決める入力 (すべてマイクロ秒)
#[derive(Debug, Clone, Copy)]
struct StretchInput {
    /// 開始位置と合わせ先の差。正なら合わせ先より遅い
    error_us: i64,
    /// この差までは波形を加工しない
    deadband_us: i64,
    /// 加工する前の音の長さ
    duration_us: i64,
    /// 書ける最も早い位置より先に残っている予約の長さ。圧縮で削れる上限
    slack_us: i64,
    /// 伸長しても予約の上限を越えない長さ
    room_us: i64,
    /// 合わせ先より遅い音を圧縮してよいか
    may_compress: bool,
    /// 合わせ先より早い音を伸長してよいか
    may_expand: bool,
}

/// 合わせ先との差から、圧縮と伸長の量を決める
///
/// 同じ誤差の符号で圧縮と伸長を排他的に選ぶ。圧縮は音の半分と予約の余裕まで、伸長は音の
/// 長さと予約の上限までに抑える。浅いキューは、停止を挟まずに伸長で深さを戻す。moqt-js の
/// `planStretch` に対応し、秒の浮動小数の比較をマイクロ秒の整数の比較に置き換える。
fn plan_stretch(input: StretchInput) -> (i64, i64) {
    let compress_us =
        if input.may_compress && input.error_us >= input.deadband_us && input.slack_us > 0 {
            input
                .error_us
                .min(input.duration_us / 2)
                .min(input.slack_us)
                .max(0)
        } else {
            0
        };
    // 伸長の判断は `-error` で行うが、`error_us == i64::MIN` でも溢れないように
    // 飽和した符号反転を使う
    let early_us = input.error_us.saturating_neg();
    let expand_us = if input.may_expand && early_us > input.deadband_us {
        early_us.min(input.duration_us).min(input.room_us)
    } else {
        0
    };
    (compress_us, expand_us)
}

/// 確定待ちの計画
#[derive(Debug, Clone, Copy)]
struct PendingPlayout {
    /// 計画の識別子
    sequence: u64,
    /// 計画 (呼び出し側へ返した値)
    decision: AudioPlayoutDecision,
    /// 到着した音がまだ鳴っていない位置
    arrival_us: i64,
    /// 入力の目標の開始時刻
    target_start_us: Option<i64>,
    /// 音の TIMESTAMP。区別できない音と TIMESTAMP の無い音は None
    timestamp_us: Option<i64>,
    /// 計画に使った音の長さ (0 以上)
    duration_us: i64,
    /// 目標にした時刻 (timestamp 経路なら目標の開始、到着基準なら到着 + 遅れ)
    target_us: i64,
    /// この計画で基準を取り直したか (確定したときだけ回数へ入れる)
    rebased: bool,
    /// 計画を作った時刻。供給不足の判定は確定した計画の時刻だけで進める
    now_us: i64,
    /// この音に対する供給不足の判定。確定するまで予約器の状態は変えない
    starvation: StarvationJudgement,
}

/// 音を鳴らす時刻を決める (音声トラックごとに 1 つ持つ)
///
/// [`AudioPlayoutScheduler::schedule`] にいま届いた音の情報を渡し、返った計画を実行して、
/// 実際に出力へ積んだ開始位置と長さで [`AudioPlayoutScheduler::commit`] を呼ぶ。計画だけを
/// 作って確定しなかった場合、予約位置も実績も変わらない。
///
/// moqt-rs の出力は FIFO であり、出力が枯れている間は前の音の終わりを今へ進める必要が
/// ある。そのため moqt-js には無い [`AudioPlayoutScheduler::note_underrun`] を持つ。
///
/// 供給不足の判定と時刻基準の継続接続は moqt-js の `AudioPlayoutScheduler` と同じ規則を使う。
/// 供給不足の判定は [`AudioPlayoutInput::now_us`] と [`AudioPlayoutInput::target_start_us`]、
/// 直前の音の終わりで行い、確定した計画の時刻だけで状態を進める。moqt-rs では
/// [`AudioPlayoutScheduler::note_underrun`] が枯れている間の終わりを今へ進めるため、
/// 出力が枯れた後の音は継続接続にならず、遅着した音として供給不足の判定を受ける。
pub struct AudioPlayoutScheduler {
    /// 設定
    config: AudioPlayoutConfig,
    /// 到着基準で並べるときの、TIMESTAMP と再生時刻の対応
    anchor: Option<PlayoutAnchor>,
    /// 直前に確定した音の終わり
    last_end_us: Option<i64>,
    /// 確定待ちの計画。次の計画・確定・やり直しで失効する
    pending: Option<PendingPlayout>,
    /// 次に返す計画の識別子
    next_sequence: u64,
    /// 目標に対して今どれだけ遅れているか
    lateness_us: i64,
    rebase_count: u64,
    drop_count: u64,
    compressed_us: i64,
    expanded_us: i64,
    /// 出力側が実際に補間した合計
    concealed_us: i64,
    /// 出力側が補間を始めた回数
    conceal_count: u64,
    /// 予定を過ぎて届いた音で予約が尽きた、最後の時刻
    last_late_underrun_at_us: Option<i64>,
    /// 予定を過ぎて届いた音を確定した、最後の時刻
    last_late_at_us: Option<i64>,
    /// 供給不足の状態にあるか
    starving: bool,
    /// 供給不足とみなした回数。続いている間は 1 回と数える
    starvation_count: u64,
}

impl AudioPlayoutScheduler {
    /// 設定の既定値で作る
    pub fn new() -> Self {
        Self::with_config(AudioPlayoutConfig::default())
    }

    /// 設定を決めて作る
    ///
    /// 負の値は 0 として扱う。
    pub fn with_config(mut config: AudioPlayoutConfig) -> Self {
        config.min_lead_us = config.min_lead_us.max(0);
        Self {
            config,
            anchor: None,
            last_end_us: None,
            pending: None,
            next_sequence: 0,
            lateness_us: 0,
            rebase_count: 0,
            drop_count: 0,
            compressed_us: 0,
            expanded_us: 0,
            concealed_us: 0,
            conceal_count: 0,
            last_late_underrun_at_us: None,
            last_late_at_us: None,
            starving: false,
            starvation_count: 0,
        }
    }

    /// 使っている設定
    pub fn config(&self) -> AudioPlayoutConfig {
        self.config
    }

    /// 音を鳴らす時刻の計画を作る
    ///
    /// `timestamp_us` か `target_start_us` が無い、または `enforce_target` が false のときは
    /// 到着基準の並べ方を使う。目標から離れすぎた音も捨てず、直前の音がまだ鳴っている
    /// (`last_end_us > now_us`) 間は遅れたまま鳴らし続け、音が途切れているときだけ到着
    /// 基準へ並べ直す (並べ直すと媒体時刻が跳び、鳴っている音の続きが前へずれるため)。
    ///
    /// 返した計画は、次の [`AudioPlayoutScheduler::schedule`]・
    /// [`AudioPlayoutScheduler::commit`]・[`AudioPlayoutScheduler::reset`] のどれかで
    /// 失効する。計画を作っただけでは予約位置も統計も変わらない。
    ///
    /// 予約の上限は、時刻基準では「学習した遅れ」と「表示の遅れ」の大きい方に
    /// [`AUDIO_PLAYOUT_BACKLOG_US`] を足した値、到着基準では到着基準の遅れに同じ余裕を
    /// 足した値である。時間圧縮できるかどうかに関係なく、未加工の音の終端がこの
    /// 上限を超える音は捨てる。上限を「実際に詰めた後」ではなく「詰める前」で見るのは、
    /// 圧縮が成立しない波形でも保持量が増えすぎないようにするためである。
    ///
    /// 時刻基準では、直前の音の計画上の媒体終端と TIMESTAMP がずれの許容範囲
    /// (`AUDIO_PLAYOUT_CONTIGUOUS_US`) に収まり、直前の音の終わりが今から積める最も
    /// 早い時刻より先にある間は、媒体が連続しているとみなす。その間は目標が後ろへ動いても
    /// 直前の音の終端へつなぎ、目標との差を時間伸長で戻す。目標から離れすぎた音を到着
    /// 基準へ並べ直す判定は従来どおりで、並べ直した後の音は継続接続の対象にしない。
    ///
    /// 供給不足の判定は時刻基準で並べる音にだけ進める。予定を過ぎて届いた音で予約が
    /// 尽きることが [`AUDIO_PLAYOUT_STARVATION_US`] のうちに続いたら供給不足とし、
    /// 到着が再生に追い付くまで伸縮の合わせ先を「到着 + 予算」と予定の遅い方にして、
    /// 尽きた直後の音を 1 フレーム分だけ深く置く。判定は計画に記録し、確定した音の時刻で
    /// だけ状態と回数を進めるため、計画しただけの音は影響しない。
    pub fn schedule(&mut self, input: AudioPlayoutInput) -> AudioPlayoutPlan {
        // 前の計画は実行されなかったものとして失効させる。計画は実投入の確定後だけ進める
        self.pending = None;
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        let previous_end_us = self.last_end_us;
        let duration_us = input.duration_us.max(0);
        let earliest_us = input
            .now_us
            .saturating_add(self.config.min_lead_us)
            .max(previous_end_us.unwrap_or(i64::MIN));
        // 到着した音がまだ鳴っていない位置から、到着基準の再生の遅れだけ後ろに置いた時刻
        let arrival_target_us = input.arrival_us.saturating_add(input.arrival_delay_us);

        // 目標を守れるなら時刻基準、守れないなら到着基準で始める。時刻の候補を区別できない
        // 音は目標の時刻を持っていても時刻基準で並べない
        let mut basis = if input.timestamp_us.is_some()
            && input.enforce_target
            && input.target_start_us.is_some()
        {
            AudioPlayoutBasis::Timestamp
        } else {
            AudioPlayoutBasis::Arrival
        };
        // 並べすぎの上限。時刻基準では表示時刻に使う遅れ、到着基準では到着の遅れを使う
        let mut limit_us = match basis {
            AudioPlayoutBasis::Timestamp => input
                .delay_us
                .max(input.presentation_delay_us)
                .saturating_add(AUDIO_PLAYOUT_BACKLOG_US),
            AudioPlayoutBasis::Arrival => input
                .arrival_delay_us
                .saturating_add(AUDIO_PLAYOUT_BACKLOG_US),
        };
        // 時刻基準で並べない音は、供給不足の判定を進めも解除もしない。判定は現在の状態を
        // 引き継ぎ、確定しても状態を変えない (late も late_underrun も偽のまま)
        let mut starvation = StarvationJudgement {
            late: false,
            late_underrun: false,
            starving: self.starving,
        };

        let mut rebased = false;
        let desired_us = match basis {
            AudioPlayoutBasis::Timestamp => {
                let target_start_us = input
                    .target_start_us
                    .expect("the timestamp basis requires a target start");
                // 並べ直す前の予定に対して、この音の供給不足を判定する
                starvation = self.judge_starvation(input.now_us, target_start_us, previous_end_us);
                // 共有時刻が大きく外れ、出力も途切れていた場合だけ到着の基準を取り直す
                if earliest_us.saturating_sub(target_start_us) > AUDIO_PLAYOUT_MAX_LATENESS_US
                    && previous_end_us.is_none_or(|previous_end_us| previous_end_us <= input.now_us)
                {
                    basis = AudioPlayoutBasis::Arrival;
                    limit_us = input
                        .arrival_delay_us
                        .saturating_add(AUDIO_PLAYOUT_BACKLOG_US);
                    rebased = true;
                    arrival_target_us
                } else {
                    target_start_us
                }
            }
            AudioPlayoutBasis::Arrival => {
                // TIMESTAMP が進んだ音は、基準からの差でそのまま並べる。基準が無い音、戻った
                // 音、時刻の候補を区別できなかった音は、いまの出力の末尾 (前の音のすぐ後ろ) へ
                // つなぐ (媒体時刻が巻き戻っても前の音へ重ねない)。まだ何も鳴らしていなければ
                // 到着 + 到着基準の遅れに置く
                let desired_us = match (self.anchor, input.timestamp_us) {
                    (Some(anchor), Some(timestamp_us)) if timestamp_us > anchor.timestamp_us => {
                        anchor
                            .time_us
                            .saturating_add(timestamp_us.saturating_sub(anchor.timestamp_us))
                    }
                    _ => previous_end_us.unwrap_or(arrival_target_us),
                };
                if desired_us > input.now_us.saturating_add(limit_us) {
                    // TIMESTAMP が大きく飛んだ。確定するまでは基準を変更しない
                    rebased = true;
                    arrival_target_us
                } else {
                    desired_us
                }
            }
        };
        if basis == AudioPlayoutBasis::Arrival
            && input
                .now_us
                .saturating_add(self.config.min_lead_us)
                .saturating_sub(desired_us)
                >= AUDIO_PLAYOUT_RESYNC_MIN_JUMP_US
        {
            // 予約できる最も早い時刻が予定より 10 ms 以上先である。遅れて届いた音として
            // 数え、確定したら再同期の回数へ入れる
            rebased = true;
        }

        // 欠けていない媒体の続きを、まだ鳴り終えていない予約の終端へ書ける状態。直前の音の
        // 計画上の終端 TIMESTAMP との差が丸めの許容範囲なら、同じ媒体の続きとみなす
        let continuous = basis == AudioPlayoutBasis::Timestamp
            && previous_end_us.is_some_and(|previous_end_us| previous_end_us >= earliest_us)
            && self.anchor.is_some_and(|anchor| {
                input.timestamp_us.is_some_and(|timestamp_us| {
                    timestamp_us
                        .saturating_sub(anchor.end_timestamp_us)
                        .saturating_abs()
                        <= AUDIO_PLAYOUT_CONTIGUOUS_US
                })
            });
        // 供給不足の間は、時刻基準の予定が過去にあっても到着から予算の深さを保つ
        let protects_depth = basis == AudioPlayoutBasis::Timestamp && starvation.starving;
        // 到着から予算の深さを保つ位置。供給不足の間は伸縮の合わせ先と再開位置の上限に使う
        let depth_target_us = input.arrival_us.saturating_add(input.delay_us);
        // 尽きることが続いている間は、深さ 0 から再開しない。予算の深さは超えないため、
        // 予算が 1 フレーム分より浅いときは予算の位置で止める
        let resume_at_us = (protects_depth && starvation.late_underrun).then(|| {
            input
                .now_us
                .saturating_add(self.config.min_lead_us)
                .saturating_add(AUDIO_PLAYOUT_STARVATION_RESUME_US)
                .min(depth_target_us)
        });
        // 予定が過去でも、今から積める最も早い時刻へずらして鳴らす。音は捨てない
        let mut start_at_us = desired_us.max(earliest_us);
        if let Some(resume_at_us) = resume_at_us {
            start_at_us = start_at_us.max(resume_at_us);
        }
        // 前の音の終わりとの差が丸めの範囲なら、その終わりへ揃えて 1〜2 サンプルの無音を
        // 作らない。前の音の終わりが今より過去なら、過去への予約になるため揃えない。
        // 媒体が連続している音は、目標が後ろへ動いても終わりを今より過去にしない
        // (継続接続は直前の音の終わりが今 + 最小の余裕より先にあるときだけ成立する)
        if let Some(previous_end_us) = previous_end_us
            && (continuous
                || (previous_end_us >= input.now_us
                    && start_at_us.saturating_sub(previous_end_us) <= AUDIO_PLAYOUT_SNAP_US))
        {
            start_at_us = previous_end_us;
        }
        // 圧縮の成否に関係なく、未加工の終端で上限を検査する
        if start_at_us
            .saturating_add(duration_us)
            .saturating_sub(input.now_us)
            > limit_us
        {
            self.drop_count = self.drop_count.saturating_add(1);
            return AudioPlayoutPlan {
                sequence,
                decision: AudioPlayoutDecision::Drop,
            };
        }

        let total_gap_us = previous_end_us.map_or(0, |previous_end_us| {
            start_at_us.saturating_sub(previous_end_us).max(0)
        });
        // 目標にした時刻。時刻基準は時間軸が決めた予定、到着基準は到着 + 再生の遅れ
        let target_us = match basis {
            AudioPlayoutBasis::Timestamp => desired_us,
            AudioPlayoutBasis::Arrival => arrival_target_us,
        };
        // 伸縮の合わせ先。供給不足の間は、時刻基準の予定が過去にあっても到着から予算の
        // 深さを保つため、「到着 + 予算」と予定の遅い方にする
        let stretch_target_us = if protects_depth {
            target_us.max(depth_target_us)
        } else {
            target_us
        };
        // キューの余裕 = 直前の音の終わり − (今 + 最小の余裕)。既に並べてある音のうち、
        // 予約できる最も早い時刻より先に置かれている分である。詰めるとこの音の終わりが
        // 早くなり、次に並べる音の下限がその分だけ前へ動く
        let slack_us = previous_end_us.map_or(0, |previous_end_us| {
            previous_end_us
                .saturating_sub(input.now_us)
                .saturating_sub(self.config.min_lead_us)
                .max(0)
        });
        // 入力側の不感帯は負値を 0 として扱う。負のまま `-deadband_us` を計算すると
        // i64::MIN で debug ビルドが overflow し、release では符号が反転する。
        let deadband_us = input
            .stretch_min_us
            .unwrap_or(AUDIO_PLAYOUT_STRETCH_MIN_US)
            .max(0);
        // 詰める量は「合わせ先からの遅れ」「音の長さの半分」「キューの余裕」の最小値にする。
        // 到着基準では、隙間を挟む音 (遅れて届いた音) は詰めない。隙間を埋める音と重なると
        // 継ぎ目が崩れるためである。浅いキューは停止を挟まずに伸ばし、同じ誤差の符号で
        // 圧縮と伸長を排他的に選ぶ。伸ばせる量は、詰めすぎて上限を超えない範囲にする
        let (compress_us, expand_us) = plan_stretch(StretchInput {
            error_us: start_at_us.saturating_sub(stretch_target_us),
            deadband_us,
            duration_us,
            slack_us,
            room_us: input
                .now_us
                .saturating_add(limit_us)
                .saturating_sub(start_at_us)
                .saturating_sub(duration_us)
                .max(0),
            may_compress: basis == AudioPlayoutBasis::Timestamp || total_gap_us == 0,
            // 時刻基準では、穴を空けずに終端へつないだ音と、供給不足の間の音だけが
            // 合わせ先より早くなる
            may_expand: basis == AudioPlayoutBasis::Arrival || continuous || protects_depth,
        });
        let (total_gap_us, conceal_us, unrecoverable_gap_us) =
            self.concealment_of(input.now_us, previous_end_us, start_at_us, total_gap_us);
        let decision = AudioPlayoutDecision::Play {
            start_at_us,
            basis,
            compress_us,
            expand_us,
            total_gap_us,
            conceal_us,
            unrecoverable_gap_us,
        };
        self.pending = Some(PendingPlayout {
            sequence,
            decision,
            arrival_us: input.arrival_us,
            target_start_us: input.target_start_us,
            timestamp_us: input.timestamp_us,
            duration_us,
            target_us,
            rebased,
            now_us: input.now_us,
            starvation,
        });
        AudioPlayoutPlan { sequence, decision }
    }

    /// 時刻基準の予定に対して、この音を供給不足の状態として並べるかを判定する
    ///
    /// 遅着で予約が尽きることが [`AUDIO_PLAYOUT_STARVATION_US`] のうちに続いたら始める。
    /// 予定を過ぎて届く音が続く間と、止んでから同じ長さの間は保つ。判定は現在の状態を
    /// 読むだけで変えず、[`AudioPlayoutScheduler::commit`] で確定したときにだけ反映する。
    fn judge_starvation(
        &self,
        now_us: i64,
        desired_us: i64,
        previous_end_us: Option<i64>,
    ) -> StarvationJudgement {
        let writable_us = now_us.saturating_add(self.config.min_lead_us);
        let late = writable_us > desired_us;
        // 予約の先行量が少し足りなくても、まだ鳴っている間は供給不足に数えない。遅着の
        // 直後は書き込める最も早い時刻に並ぶため、描画量子の端数だけで再び尽きたと判定
        // すると、不要な 1 フレーム分の待ちと伸長が入る。既に供給不足なら、小さな隙間も
        // 繰り返さないよう先行量の不足時点で深さを戻す
        let late_underrun = late
            && previous_end_us.is_some_and(|previous_end_us| {
                if self.starving {
                    writable_us.saturating_sub(previous_end_us) > AUDIO_PLAYOUT_SNAP_US
                } else {
                    now_us >= previous_end_us
                }
            });
        // 判定に使う時刻は確定した計画の時刻だけである (計画しただけの音では進まない)
        let recent = |at_us: Option<i64>| {
            at_us.is_some_and(|at_us| now_us.saturating_sub(at_us) <= AUDIO_PLAYOUT_STARVATION_US)
        };
        let starving = (late_underrun && recent(self.last_late_underrun_at_us))
            || (self.starving && (late || recent(self.last_late_at_us)));
        StarvationJudgement {
            late,
            late_underrun,
            starving,
        }
    }

    /// 計画を、実際に出力へ積んだ開始位置と長さで確定する
    ///
    /// 呼び出し側は、時間圧縮・時間伸長・サンプルへの丸めを適用して出力へ積んだ後に呼ぶ。
    /// この時点で初めて、予約位置、TIMESTAMP と再生時刻の対応、累積統計が進む。開始位置が
    /// 計画より前、長さが 0 以下、または確定できる計画が無いときは、何も変えずにエラーを
    /// 返す。確定できる計画が無いのは、計画した後に別の音を計画したか、やり直したか、
    /// 既に確定した場合である。
    ///
    /// 予約する時刻を押し直した場合は、押し直した後の開始位置を渡すこと。押し直した分は
    /// 次に並べる音の下限へ引き継がれる。
    pub fn commit(
        &mut self,
        plan: AudioPlayoutPlan,
        actual: AudioPlayoutCommit,
    ) -> Result<AudioPlayoutPlay, AudioPlayoutCommitError> {
        let Some(pending) = self
            .pending
            .as_ref()
            .filter(|pending| pending.sequence == plan.sequence)
        else {
            return Err(AudioPlayoutCommitError::NoPendingPlan);
        };
        if actual.played_us <= 0 {
            return Err(AudioPlayoutCommitError::EmptyPlayed);
        }
        if actual.start_at_us < pending.decision_start_at_us() {
            return Err(AudioPlayoutCommitError::StartBeforePlan);
        }
        let pending = self
            .pending
            .take()
            .expect("the pending plan was checked above");
        let last_end_us = actual.start_at_us.saturating_add(actual.played_us);
        self.last_end_us = Some(last_end_us);
        // 今の媒体先頭に、加工後の長さの差を加えた一点を持つ。次の媒体位置からの差分だけで、
        // 圧縮・伸長・投入時の押し直しと本当の媒体欠落を同時に表せる。時刻の候補を区別
        // できなかった音では対応を残さない (次の音は出力の末尾へつなぐ)
        self.anchor = pending.timestamp_us.map(|timestamp_us| PlayoutAnchor {
            time_us: last_end_us.saturating_sub(pending.duration_us),
            timestamp_us,
            // 媒体上の終端は計画の TIMESTAMP と計画の長さで決まる。実際に積んだ長さを
            // 足すと、伸縮した音の終端が媒体上でずれる
            end_timestamp_us: timestamp_us.saturating_add(pending.duration_us),
        });
        self.compressed_us = self
            .compressed_us
            .saturating_add(pending.duration_us.saturating_sub(actual.played_us).max(0));
        self.expanded_us = self
            .expanded_us
            .saturating_add(actual.played_us.saturating_sub(pending.duration_us).max(0));
        self.lateness_us = actual.start_at_us.saturating_sub(pending.target_us).max(0);
        if pending.rebased {
            self.rebase_count = self.rebase_count.saturating_add(1);
        }
        // 供給不足の状態と判定の時刻は、確定した計画の時刻だけで進める。計画しただけで
        // 確定しなかった音は、状態も回数も変えない
        if pending.starvation.late_underrun {
            self.last_late_underrun_at_us = Some(pending.now_us);
        }
        if pending.starvation.late {
            self.last_late_at_us = Some(pending.now_us);
        }
        if pending.starvation.starving && !self.starving {
            self.starvation_count = self.starvation_count.saturating_add(1);
        }
        self.starving = pending.starvation.starving;
        Ok(AudioPlayoutPlay {
            arrival_us: pending.arrival_us,
            target_start_us: pending.target_start_us,
            start_at_us: actual.start_at_us,
            played_us: actual.played_us,
            basis: match pending.decision {
                AudioPlayoutDecision::Play { basis, .. } => basis,
                AudioPlayoutDecision::Drop => {
                    unreachable!("a pending plan is always a play decision")
                }
            },
        })
    }

    /// 出力側が実際に補間した量と、補間を始めた回数を反映する
    ///
    /// 要求を経由せずに出力側が補間した量を数える。負の長さは無視する。moqt-rs では
    /// 隙間を出力へ書き込む前に材料化するため、実際に材料化できた長さを渡す。
    pub fn record_rendered_concealment(&mut self, concealed_us: i64, count: u64) {
        if concealed_us < 0 {
            return;
        }
        self.concealed_us = self.concealed_us.saturating_add(concealed_us);
        self.conceal_count = self.conceal_count.saturating_add(count);
    }

    /// 未確定の区間へ戻せなかった古い音を、捨てた音として数える
    ///
    /// 媒体の順序が逆転した古い音は、新しい音の後ろへ追記しない (媒体位置が戻るため)。
    /// 呼び出し側が [`crate::playout::reservation_order`] で捨てると決めた音を、通常の予約を
    /// 進めずに [`AudioPlayoutScheduler::drops`] へだけ数える。確定待ちの計画は失効させない。
    pub fn record_media_drop(&mut self) {
        self.drop_count = self.drop_count.saturating_add(1);
    }

    /// 直前に確定した音の終わり (今と同じ軸のマイクロ秒)
    ///
    /// まだ一度も確定していなければ None。次に鳴らす音の隙間の起点であり、出力が枯れて
    /// いるかどうかを呼び出し側が判定するのにも使う
    /// ([`AudioPlayoutScheduler::note_underrun`])。購読のやり直し
    /// ([`AudioPlayoutScheduler::reset`]) で消える。
    pub fn last_end_us(&self) -> Option<i64> {
        self.last_end_us
    }

    /// 出力が枯れていることを知らせる (枯れている間、呼び出し側が呼ぶ)
    ///
    /// 前に確定した音の終わり (`last_end_us`) が今より前 (出力が枯れている) ときは、終わりを
    /// 今へ進め、現在の遅れを 0 にする。枯れた時間は音として鳴っていないため、次の音の
    /// 隙間として数え直すと、実際には無音だった時間を補間で埋めようとする (二重に材料化
    /// する)。終わりを今へ進めることで、次の音の隙間は今から並べた分だけになる。
    ///
    /// 枯れていないときは何もしない。枯れている間は毎回呼んでよい (呼ぶたびに終わりを
    /// 今へ進める)。計器へ枯れた長さを記録するのは呼び出し側の責務であり、枯れが明けた
    /// ときに 1 回だけ記録する
    /// ([`crate::playout::timing::AudioPlayoutTimingStats::record_underrun`])。
    pub fn note_underrun(&mut self, now_us: i64) {
        let Some(last_end_us) = self.last_end_us else {
            return;
        };
        if last_end_us >= now_us {
            return;
        }
        self.last_end_us = Some(now_us);
        self.lateness_us = 0;
    }

    /// 基準と前の音の終わりと確定待ちの計画と供給不足の状態を消す (購読のやり直し)
    ///
    /// 累積統計は消さない。供給不足の状態と判定の時刻を消すため、やり直す前の遅着は
    /// やり直した後の供給不足の判定に影響しない。供給不足とみなした回数
    /// ([`AudioPlayoutScheduler::starvations`]) は累積統計として残る。
    pub fn reset(&mut self) {
        self.anchor = None;
        self.last_end_us = None;
        self.pending = None;
        self.lateness_us = 0;
        self.last_late_underrun_at_us = None;
        self.last_late_at_us = None;
        self.starving = false;
    }

    /// 累積統計と現在の遅れを消す
    ///
    /// 供給不足の状態と判定の時刻は消さない。次に確定する音の判定へ引き継ぐ
    /// (`moqt-js` に対応するメソッドは無く、moqt-rs 固有)。
    pub fn reset_stats(&mut self) {
        self.rebase_count = 0;
        self.drop_count = 0;
        self.compressed_us = 0;
        self.expanded_us = 0;
        self.concealed_us = 0;
        self.conceal_count = 0;
        self.lateness_us = 0;
        self.starvation_count = 0;
    }

    /// 基準を取り直した回数
    ///
    /// 計画しただけでは増えない。確定したときに、その計画が基準を取り直していた場合だけ
    /// 増える。
    pub fn rebases(&self) -> u64 {
        self.rebase_count
    }

    /// 捨てた音の数
    ///
    /// 予約の上限を超えて捨てた音 ([`AudioPlayoutDecision::Drop`]) と、順序が逆転した古い音
    /// ([`AudioPlayoutScheduler::record_media_drop`]) の合計である。
    pub fn drops(&self) -> u64 {
        self.drop_count
    }

    /// 実際に詰めた合計 (マイクロ秒)
    ///
    /// 計画の長さと確定した長さの差のうち、短くなった分である。要求した量ではなく、実際に
    /// 鳴る長さの差だけを数える。
    pub fn compressed_us(&self) -> i64 {
        self.compressed_us
    }

    /// 実際に伸ばした合計 (マイクロ秒)
    ///
    /// 計画の長さと確定した長さの差のうち、長くなった分である。
    pub fn expanded_us(&self) -> i64 {
        self.expanded_us
    }

    /// 実際に補間した合計 (マイクロ秒)
    pub fn concealed_us(&self) -> i64 {
        self.concealed_us
    }

    /// 実際に補間した回数 (補間を始めた音の数)
    pub fn concealments(&self) -> u64 {
        self.conceal_count
    }

    /// 目標に対して今どれだけ遅れているか (マイクロ秒)
    ///
    /// 確定した音の開始位置と目標の差である。時刻基準と到着基準の両方で更新する。
    pub fn lateness_us(&self) -> i64 {
        self.lateness_us
    }

    /// 供給不足とみなした回数
    ///
    /// 続いている間は 1 回と数える。供給不足は時刻基準の予定を過ぎて届いた音で予約が
    /// 尽きることが [`AUDIO_PLAYOUT_STARVATION_US`] のうちに 2 回起きたときに始まり、
    /// 予定を過ぎて届く音が同じ長さ無ければ解除する。計画しただけでは増えず、確定した
    /// 計画で状態が供給不足へ入ったときにだけ増える。
    /// [`AudioPlayoutScheduler::reset_stats`] で消え、[`AudioPlayoutScheduler::reset`] では
    /// 消えない。
    pub fn starvations(&self) -> u64 {
        self.starvation_count
    }

    /// 前の音の終わりと今回の開始の間から、隙間の全長と補間してよい長さを求める
    ///
    /// 隙間を「材料化する全長」「補間してよい長さ (`conceal_us`、上限
    /// [`AUDIO_PLAYOUT_MAX_CONCEAL_US`] で切る)」「予約できなかった前置き」に分ける。
    /// 下限 ([`AUDIO_PLAYOUT_MIN_CONCEAL_US`]) 以下の隙間は補間しない。
    fn concealment_of(
        &self,
        now_us: i64,
        previous_end_us: Option<i64>,
        start_at_us: i64,
        total_gap_us: i64,
    ) -> (i64, i64, i64) {
        let Some(previous_end_us) = previous_end_us else {
            return (0, 0, 0);
        };
        if total_gap_us <= 0 {
            return (0, 0, 0);
        }
        // 補間バッファを予約できる最も早い時刻。前の音の終わりが今 + 余裕より前でも、
        // 今回の音の開始がその先なら、未来の分だけは補間できる
        let reservable_start_us =
            previous_end_us.max(now_us.saturating_add(self.config.min_lead_us));
        let unrecoverable_gap_us = reservable_start_us
            .saturating_sub(previous_end_us)
            .min(total_gap_us)
            .max(0);
        if total_gap_us <= AUDIO_PLAYOUT_MIN_CONCEAL_US {
            // 下限以下の隙間は補間しない。揃えられなかった分は無音として残る
            return (total_gap_us, 0, unrecoverable_gap_us);
        }
        // 予約できる区間 = 予約できる先頭から開始まで (上限で切る)
        let conceal_us = start_at_us
            .saturating_sub(reservable_start_us)
            .clamp(0, AUDIO_PLAYOUT_MAX_CONCEAL_US);
        if conceal_us <= AUDIO_PLAYOUT_MIN_CONCEAL_US {
            return (total_gap_us, 0, unrecoverable_gap_us);
        }
        (total_gap_us, conceal_us, unrecoverable_gap_us)
    }
}

impl PendingPlayout {
    /// 計画した開始時刻
    fn decision_start_at_us(&self) -> i64 {
        match self.decision {
            AudioPlayoutDecision::Play { start_at_us, .. } => start_at_us,
            AudioPlayoutDecision::Drop => {
                unreachable!("a pending plan is always a play decision")
            }
        }
    }
}

impl Default for AudioPlayoutScheduler {
    fn default() -> Self {
        Self::new()
    }
}
