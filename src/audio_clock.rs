//! 音声の TIMESTAMP を配信側の壁時計へ合わせる処理
//!
//! LOC の TIMESTAMP は Timescale を載せないとき、取得した時刻の壁時計 (Unix epoch
//! マイクロ秒) である (draft-ietf-moq-loc-05 §2.3.1.1)。ところがマイクやキャプチャ機器から
//! 届く音声フレームのメディア時刻は `performance.now()` と同じ時計ではない。そのまま
//! 壁時計として送ると、受信側は「音声は数百 ms 遅れて届いている」と解釈し、リップシンクの
//! ために映像をその分だけ遅らせる。
//!
//! そこで音声フレームのメディア時刻の刻み (サンプルの間隔) はそのまま使い、原点 (オフセット)
//! だけを壁時計へ合わせる。オフセットは「読み出した壁時計 - 音声の TIMESTAMP」であり、
//! これは「音声の時計と壁時計のずれ」と「撮ってから読むまでの遅れ (0 以上)」の和である。
//! 遅れの最小値を窓で取ることで、ずれに最小の遅れを足した値を推定する。
//!
//! 窓の最小値は 3 つの動きに追従する。
//!
//! - ゆっくりしたドリフト: 窓が滑るにつれて最小値が動く
//! - 段差: 直近の窓の最小値が適用中の値より [`AUDIO_TIMESTAMP_OFFSET_STEP_US`] 以上
//!   大きくなったら、古い観測を捨ててその値へ取り直す。段差は音声の時計そのものが飛んだ
//!   のであり、遅れが増えたのではない。取り直しを入れるのは、窓が埋まるまで TIMESTAMP が
//!   実際より古いままになり、受信側の再生の目標が過去へずれて音が捨てられるためである。
//! - 読み出しの遅れ: 読み出しが一瞬遅れると、窓がその遅れで入れ替わって最小値が上がる。
//!   そのまま合わせると送る TIMESTAMP が遅れの分だけ動き、受信側は時計がずれたものとして
//!   基準の共有を 30 秒解除する。上がり方が時計のドリフトとして速すぎるとき
//!   ([`AUDIO_TIMESTAMP_OFFSET_MAX_CLOCK_RISE_US_PER_SECOND`]) は
//!   [`AUDIO_TIMESTAMP_OFFSET_RISE_HOLD_US`] だけ保留し、それでも上がったままなら合わせる。
//!   下がる方向は待たずに合わせる
//!
//! この 3 つの規則でも、補正の値は「観測した最大値と最小値の差」の範囲でしか動かない。
//! 段差やドリフトの量そのものは [`AudioTimestampClock::snapshot`] が返す生の観測の統計
//! (現在値・最小・最大・傾き) で確かめる。
//!
//! 時計もデバイスも触らず、フレームのメディア時刻とそのとき読んだ壁時計を引数で受ける。

use crate::playout::window::TimedWindow;

/// 補正に使う観測の窓 (マイクロ秒)
///
/// 短くするほどドリフトと段差への追従が速くなり、経路ではなく読み出しの揺らぎで最小値が
/// 動きやすくなる。音声は 20 ms ごとに読むため、2 秒の窓には約 100 個の観測が入る。
/// 読み出しの揺らぎは数 ms であり、最小値はほぼ一定になる。
pub const AUDIO_TIMESTAMP_OFFSET_WINDOW_US: i64 = 2_000_000;

/// 観測の窓に残す件数の上限
///
/// 60 秒の窓には 20 ms の音声フレームで約 3,000 件入る。窓の時刻は呼び出し側が渡すため、
/// 同じ時刻や極端に短い間隔で記録されると件数が無制限に増え、確保するメモリと走査の
/// 時間が入力の数だけ増える。上限を超えたら古い観測から捨てる。16,384 件は 60 秒の窓を
/// 約 3.7 ms 間隔で埋めた件数であり、音声フレームの間隔としては十分な余裕がある。
pub const AUDIO_TIMESTAMP_MAX_OBSERVATIONS: usize = 16_384;

/// 段差とみなす、適用中の補正からの上振れ (マイクロ秒)
///
/// ドリフトでも「直近の窓の最小値」は「補正の窓の最小値」より大きくなる。その差は
/// ドリフトの速さ × (補正の窓 - 直近の窓) であり、実測した速さ (50 ms/秒 程度) でも
/// 100 ms に届かない。読み出しの遅れが 200 ms 以上ぶれて、その状態が 0.5 秒続くことは
/// 考えにくいため、段差と遅れの増加をこの値で分ける。
pub const AUDIO_TIMESTAMP_OFFSET_STEP_US: i64 = 200_000;

/// 段差を見る直近の窓 (マイクロ秒)
pub const AUDIO_TIMESTAMP_OFFSET_STEP_WINDOW_US: i64 = 500_000;

/// 段差とみなすのに必要な、直近の窓の観測の数
///
/// 音声は 20 ms ごとに届くため、0.5 秒の窓には約 25 個入る。5 個未満では
/// 「たまたま遅れて読めた数個」だけで取り直してしまう。
pub const AUDIO_TIMESTAMP_OFFSET_STEP_MIN_SAMPLES: usize = 5;

/// 床 (窓の最小値) の上がり方を見る直近の窓 (マイクロ秒)
pub const AUDIO_TIMESTAMP_OFFSET_RISE_CHECK_US: i64 = 500_000;

/// 時計のドリフトとして許す、床の上がりの速さ (マイクロ秒 / 秒)
///
/// 実測したドリフトは 20〜50 ms/秒 であり、その 2 倍を置く。これを超える上昇は、時計が
/// 飛んだのではなく読み出しの遅れが増えたものとみなす。
pub const AUDIO_TIMESTAMP_OFFSET_MAX_CLOCK_RISE_US_PER_SECOND: i64 = 100_000;

/// 速すぎる床の上昇を保留する長さ (マイクロ秒)
///
/// 2 秒の窓 ([`AUDIO_TIMESTAMP_OFFSET_WINDOW_US`]) が読み出しの遅れで入れ替わる分と合わせ、
/// 読み出しの遅れが 7 秒未満なら補正を動かさない長さである。読み出しの遅れが定着した場合
/// (機械が遅くなった、読み出しの経路が変わった) は、待った後でその水準へ合わせる。合わせない
/// と、送る TIMESTAMP が実際より古いままになり、受信側の基準の遅れがその分だけ伸びる。
pub const AUDIO_TIMESTAMP_OFFSET_RISE_HOLD_US: i64 = 5_000_000;

/// 傾きを求める短い窓 (マイクロ秒)
pub(crate) const AUDIO_TIMESTAMP_SLOPE_WINDOW_US: i64 = 10_000_000;

/// 傾きを求める長い窓 (マイクロ秒)
pub const AUDIO_TIMESTAMP_SLOPE_LONG_WINDOW_US: i64 = 60_000_000;

/// 窓の中の観測のまとめ
#[derive(Debug, Clone, Copy)]
struct OffsetWindow {
    /// 最小のオフセット (マイクロ秒)
    min_us: i64,
    /// 窓の中の観測の数
    count: usize,
}

/// 記録時に参照する 3 つの窓の最小値と観測の数
///
/// 補正の窓 (直近 2 秒)、段差を見る直近の窓 (直近 0.5 秒)、床の上がり方を見る前の窓
/// (直近の窓より前の 2 秒) を 1 回の走査でまとめて求めるために使う。
#[derive(Debug, Clone, Copy)]
struct RecordWindows {
    /// 補正の窓の最小値と観測の数
    offset: OffsetWindow,
    /// 段差を見る直近の窓の最小値と観測の数
    recent: Option<OffsetWindow>,
    /// 床の上がり方を見る前の窓の最小値
    previous_min_us: Option<i64>,
}

/// 音声の TIMESTAMP を壁時計へ合わせる (配信の音声トラックごとに 1 つ持つ)
///
/// 音声フレームを読むたびに [`AudioTimestampClock::record`] を呼び、符号化した chunk の
/// メディア時刻を [`AudioTimestampClock::apply`] で壁時計のマイクロ秒へ換算する。
pub struct AudioTimestampClock {
    /// 直近の観測。時刻の昇順に入る
    observations: TimedWindow,
    /// TIMESTAMP に足している補正 (マイクロ秒)。まだ観測が無ければ `None`
    applied_offset_us: Option<i64>,
    /// 観測した最小値 (マイクロ秒)。補正の取り直しでは消さない
    min_offset_us: Option<i64>,
    /// 観測した最大値 (マイクロ秒)。補正の取り直しでは消さない
    max_offset_us: Option<i64>,
    /// 速すぎる床の上昇を保留し始めた時刻 (マイクロ秒)。保留していなければ `None`
    rise_hold_since_us: Option<i64>,
    /// 観測した数 (セッション中)
    sample_count: u64,
    /// 観測の窓に残している件数 (`observations` の長さと一致させる)
    retained_count: usize,
}

impl AudioTimestampClock {
    /// まだ 1 つも観測していない状態で作る
    pub fn new() -> Self {
        Self {
            observations: TimedWindow::default(),
            applied_offset_us: None,
            min_offset_us: None,
            max_offset_us: None,
            rise_hold_since_us: None,
            sample_count: 0,
            retained_count: 0,
        }
    }

    /// 読み出した音声フレームの対応を記録する (フレームを読むたびに呼ぶ)
    ///
    /// `read_wall_clock_us` は読み出したときの壁時計 (Unix epoch マイクロ秒)、
    /// `audio_timestamp_us` はそのフレームのメディア時刻 (マイクロ秒) である。観測は
    /// 読み出した壁時計の昇順で渡す。窓の外へ出た観測は先頭から捨てる。
    ///
    /// 観測は「読み出した壁時計 - メディア時刻」であり、「音声の時計と壁時計のずれ」と
    /// 「撮ってから読むまでの遅れ (0 以上)」の和である。遅れの最小値を窓で取ることで、
    /// ずれに最小の遅れを足した値を推定する。
    ///
    /// 観測の窓は 60 秒であり、件数は [`AUDIO_TIMESTAMP_MAX_OBSERVATIONS`] を超えない。
    /// 上限を超えた分は古い観測から捨てる。
    pub fn record(&mut self, read_wall_clock_us: i64, audio_timestamp_us: i64) {
        // 窓 (補正の 2 秒・段差の 0.5 秒・傾きの 60 秒) のどれにも入らない古い観測を捨てる。
        // 残すと観測の数だけが増えて走査が遅くなる
        let observation_window_us =
            AUDIO_TIMESTAMP_SLOPE_LONG_WINDOW_US.max(AUDIO_TIMESTAMP_OFFSET_STEP_WINDOW_US);
        self.prune(read_wall_clock_us.saturating_sub(observation_window_us));
        // 件数の上限に達していたら、追加の前に古い観測を捨てて空きを作る。追加の後に
        // 上限を判定すると、同じ時刻の観測だけが並ぶ場合に追加した観測まで消えてしまう
        self.drop_oldest_observations_for_limit();

        let offset_us = read_wall_clock_us.saturating_sub(audio_timestamp_us);
        self.observations.push(read_wall_clock_us, offset_us);
        self.retained_count += 1;
        self.sample_count = self.sample_count.saturating_add(1);
        self.min_offset_us = Some(
            self.min_offset_us
                .map_or(offset_us, |min_offset_us| min_offset_us.min(offset_us)),
        );
        self.max_offset_us = Some(
            self.max_offset_us
                .map_or(offset_us, |max_offset_us| max_offset_us.max(offset_us)),
        );

        self.update_applied_offset(read_wall_clock_us);
    }

    /// 符号化された chunk のメディア時刻を壁時計 (Unix epoch マイクロ秒) へ換算する
    ///
    /// 補正は記録のたびにしか動かないため、同じ補正を当てた chunk どうしの間隔は
    /// `audio_timestamp_us` の間隔そのままになる。補正を当てる前 (観測が 1 つも無い) は
    /// `None` を返し、呼び出し側が従来の換算へ落とせるようにする。LOC の Timestamp は
    /// vi64 で負を表せないため、Unix epoch より前にはしない。
    pub fn apply(&self, audio_timestamp_us: i64) -> Option<i64> {
        let applied_offset_us = self.applied_offset_us?;
        Some(audio_timestamp_us.saturating_add(applied_offset_us).max(0))
    }

    /// いま使っている補正 (マイクロ秒)。まだ決まっていなければ `None`
    pub fn applied_us(&self) -> Option<i64> {
        self.applied_offset_us
    }

    /// 観測の統計 (現在値、最小、最大、10 秒と 60 秒の傾き)
    ///
    /// 値はすべて「読み出した壁時計 - 音声の TIMESTAMP」の生の観測である (補正を当てる
    /// 前の値)。まだ観測が無ければ `None`。傾きは観測が窓を埋めていなくても、観測がある
    /// 範囲で求める (傾きを出せるだけの幅が無いときは `None`)。
    pub fn snapshot(&self) -> Option<AudioTimestampOffsetStats> {
        let (_, current_us) = self.observations.latest()?;
        Some(AudioTimestampOffsetStats {
            current_us,
            min_us: self.min_offset_us.unwrap_or(current_us),
            max_us: self.max_offset_us.unwrap_or(current_us),
            slope_10s_us_per_second: self.slope_us_per_second(AUDIO_TIMESTAMP_SLOPE_WINDOW_US),
            slope_60s_us_per_second: self.slope_us_per_second(AUDIO_TIMESTAMP_SLOPE_LONG_WINDOW_US),
            applied_us: self.applied_offset_us,
            samples: self.sample_count,
        })
    }

    /// 観測と補正を消す (配信のやり直し)
    pub fn reset(&mut self) {
        self.observations.clear();
        self.applied_offset_us = None;
        self.min_offset_us = None;
        self.max_offset_us = None;
        self.rise_hold_since_us = None;
        self.sample_count = 0;
        self.retained_count = 0;
    }

    /// 補正を窓の最小値へ合わせる。段差なら窓を取り直し、速すぎる上昇は保留する
    ///
    /// 窓の最小値へ合わせるのは、ゆっくりしたドリフトでも補正が止まらないようにするためで
    /// ある (窓が滑るにつれて最小値が動く)。段差 (時計そのものが飛んだ) のときだけ、2 秒の
    /// 窓が埋まるのを待たずに直近の窓から取り直す。待つと、その間だけ TIMESTAMP が実際より
    /// 古くなり、受信側の再生の目標が過去へずれて音が捨てられる。
    ///
    /// 段差に届かない上昇でも、時計のドリフトとして速すぎるなら読み出しの遅れが増えたので
    /// あり、合わせると受信側が時計のずれとみなす。保留して
    /// [`AUDIO_TIMESTAMP_OFFSET_RISE_HOLD_US`] だけ待ち、それでも上がったままなら合わせる。
    /// 下がる方向 (より早く読めた) は待たずに合わせる。補正が実際より大きくなる (TIMESTAMP が
    /// 実際より新しくなる) と、受信側の再生の目標が過去になって音が捨てられるためである。
    fn update_applied_offset(&mut self, read_wall_clock_us: i64) {
        let Some(windows) = self.record_windows(read_wall_clock_us) else {
            return;
        };
        if let Some(applied_us) = self.applied_offset_us {
            // 段差かどうか。直近の窓がすべて適用中の値より上にあるときだけ取り直す
            if let Some(recent) = windows.recent
                && recent.count >= AUDIO_TIMESTAMP_OFFSET_STEP_MIN_SAMPLES
                && recent.min_us.saturating_sub(applied_us) >= AUDIO_TIMESTAMP_OFFSET_STEP_US
            {
                self.applied_offset_us = Some(recent.min_us);
                self.rise_hold_since_us = None;
                // 古い観測を捨てる。残すと次の記録でまた古い床へ戻ってしまう
                self.prune(
                    read_wall_clock_us.saturating_sub(AUDIO_TIMESTAMP_OFFSET_STEP_WINDOW_US),
                );
                return;
            }
            // 床が上がるとき。ドリフトならゆっくりであり、読み出しの遅れの増加なら一過性で
            // ある。速すぎる上昇は読み出しの遅れとみなし、保留して待つ
            if windows.offset.min_us > applied_us {
                if let Some(rise_hold_since_us) = self.rise_hold_since_us {
                    if read_wall_clock_us.saturating_sub(rise_hold_since_us)
                        < AUDIO_TIMESTAMP_OFFSET_RISE_HOLD_US
                    {
                        return;
                    }
                } else if self
                    .rise_is_too_fast_for_clock(windows.offset.min_us, windows.previous_min_us)
                {
                    self.rise_hold_since_us = Some(read_wall_clock_us);
                    return;
                }
            }
        }

        // 床へ合わせる。下がる方向は待たずに合わせる
        self.rise_hold_since_us = None;
        self.applied_offset_us = Some(windows.offset.min_us);
    }

    /// 床の上がり方が、時計のドリフトとして速すぎるかどうか
    ///
    /// 直近の窓 ([`AUDIO_TIMESTAMP_OFFSET_RISE_CHECK_US`]) より前の窓の最小値との差を、
    /// [`AUDIO_TIMESTAMP_OFFSET_MAX_CLOCK_RISE_US_PER_SECOND`] から求めた上限と比べる。
    /// 超えるなら読み出しの遅れが増えたのであり、時計が飛んだのではない。前の窓が無ければ
    /// 速くないものとする (比べる相手が無い)。
    fn rise_is_too_fast_for_clock(&self, window_min_us: i64, previous_min_us: Option<i64>) -> bool {
        let Some(previous_min_us) = previous_min_us else {
            return false;
        };
        let limit_us = AUDIO_TIMESTAMP_OFFSET_MAX_CLOCK_RISE_US_PER_SECOND
            .saturating_mul(AUDIO_TIMESTAMP_OFFSET_RISE_CHECK_US)
            / 1_000_000;
        window_min_us.saturating_sub(previous_min_us) > limit_us
    }

    /// 記録時に参照する 3 つの窓の最小値と観測の数を 1 回の走査で求める
    ///
    /// 補正の窓は `[now - 2s, now]`、段差の窓は `[now - 0.5s, now]`、床の上がり方を見る
    /// 前の窓は `[now - 2.5s, now - 0.5s]` (いずれも両端を含む) である。観測は読み出した
    /// 壁時計の昇順に入るため、新しい方から古い方へ 1 回走査し、前の窓の外へ出た時点で
    /// 打ち切る。補正の窓の観測が無ければ `None` を返す。
    fn record_windows(&self, read_wall_clock_us: i64) -> Option<RecordWindows> {
        let window_since_us = read_wall_clock_us.saturating_sub(AUDIO_TIMESTAMP_OFFSET_WINDOW_US);
        let recent_since_us =
            read_wall_clock_us.saturating_sub(AUDIO_TIMESTAMP_OFFSET_STEP_WINDOW_US);
        let previous_until_us =
            read_wall_clock_us.saturating_sub(AUDIO_TIMESTAMP_OFFSET_RISE_CHECK_US);
        let previous_since_us = previous_until_us.saturating_sub(AUDIO_TIMESTAMP_OFFSET_WINDOW_US);
        // 3 つの窓のうち最も古い端まで走査する。定数の関係が変わっても窓を取りこぼさない
        let scan_since_us = previous_since_us.min(window_since_us).min(recent_since_us);

        let mut offset: Option<OffsetWindow> = None;
        let mut recent: Option<OffsetWindow> = None;
        let mut previous_min_us: Option<i64> = None;
        for (observation_us, offset_us) in self.observations.iter().rev() {
            if observation_us < scan_since_us {
                break;
            }
            if observation_us > read_wall_clock_us {
                continue;
            }
            if observation_us >= window_since_us {
                offset = Some(match offset {
                    Some(window) => OffsetWindow {
                        min_us: window.min_us.min(offset_us),
                        count: window.count + 1,
                    },
                    None => OffsetWindow {
                        min_us: offset_us,
                        count: 1,
                    },
                });
            }
            if observation_us >= recent_since_us {
                recent = Some(match recent {
                    Some(window) => OffsetWindow {
                        min_us: window.min_us.min(offset_us),
                        count: window.count + 1,
                    },
                    None => OffsetWindow {
                        min_us: offset_us,
                        count: 1,
                    },
                });
            }
            if observation_us >= previous_since_us && observation_us <= previous_until_us {
                previous_min_us =
                    Some(previous_min_us.map_or(offset_us, |min_us| min_us.min(offset_us)));
            }
        }
        offset.map(|offset| RecordWindows {
            offset,
            recent,
            previous_min_us,
        })
    }

    /// 窓の中の最小の観測。無ければ `None`
    fn min_observation_between(&self, since_us: i64, until_us: i64) -> Option<(i64, i64)> {
        let mut best: Option<(i64, i64)> = None;
        for (read_wall_clock_us, offset_us) in self.observations.iter().rev() {
            if read_wall_clock_us < since_us {
                break;
            }
            if read_wall_clock_us > until_us {
                continue;
            }
            if best.is_none_or(|(_, best_offset_us)| offset_us < best_offset_us) {
                best = Some((read_wall_clock_us, offset_us));
            }
        }
        best
    }

    /// 窓の傾き (マイクロ秒 / 秒)
    ///
    /// 窓を前半と後半に分け、それぞれの最小の観測の差から求める。両端とも最小値 (床) を
    /// 使うため、読み出しの遅れの揺らぎを受けにくい。観測がまだ窓を埋めていないときは、
    /// 観測がある範囲で求める (傾きを出せるだけの幅が無いときは `None`)。
    fn slope_us_per_second(&self, window_us: i64) -> Option<i64> {
        let (latest_us, _) = self.observations.latest()?;
        let (oldest_us, _) = self.observations.oldest()?;
        let since_us = latest_us.saturating_sub(window_us).max(oldest_us);
        let middle_us = since_us + (latest_us - since_us) / 2;
        let (older_us, older_offset_us) = self.min_observation_between(since_us, middle_us)?;
        let (newer_us, newer_offset_us) = self.min_observation_between(middle_us, latest_us)?;
        let span_us = newer_us.saturating_sub(older_us);
        if span_us <= 0 {
            return None;
        }
        // 傾きは「離れた 2 つの床の差 ÷ 経過時間」である。i64 の積で桁あふれしないよう
        // i128 で計算し、i64 に収まらない値は飽和させる
        let difference_us = i128::from(newer_offset_us) - i128::from(older_offset_us);
        let slope_us_per_second = difference_us * 1_000_000 / i128::from(span_us);
        match i64::try_from(slope_us_per_second) {
            Ok(slope_us_per_second) => Some(slope_us_per_second),
            Err(_) => Some(if slope_us_per_second.is_negative() {
                i64::MIN
            } else {
                i64::MAX
            }),
        }
    }

    /// 指定した時刻より古い観測を先頭から捨てる
    ///
    /// 古い観測は `VecDeque::pop_front` で捨てる (moqt-js の head インデックスは配列を
    /// 詰め直さないための工夫であり、`VecDeque` が同じ役割を果たす)。
    fn prune(&mut self, oldest_us: i64) {
        let removed = self
            .observations
            .iter()
            .take_while(|(at_us, _)| *at_us < oldest_us)
            .count();
        self.observations.prune(oldest_us);
        self.retained_count = self.retained_count.saturating_sub(removed);
    }

    /// 観測の件数が上限に達していたら、古い観測をまとめて捨てて空きを作る
    ///
    /// [`AudioTimestampClock::record`] が新しい観測を追加する前に呼ぶ。同じ時刻の観測が
    /// 複数あるときは、その時刻の観測をまとめて捨てる (`TimedWindow` は先頭から時刻で
    /// 切るため)。すべての観測が同じ時刻ならすべてを捨て、直後の追加で 1 件になる。
    fn drop_oldest_observations_for_limit(&mut self) {
        while self.retained_count >= AUDIO_TIMESTAMP_MAX_OBSERVATIONS {
            let Some((oldest_us, _)) = self.observations.oldest() else {
                // 観測が無いのに件数が残っていることは無いが、念のため 0 に揃える
                self.retained_count = 0;
                return;
            };
            let removed = self
                .observations
                .iter()
                .take_while(|(at_us, _)| *at_us <= oldest_us)
                .count();
            self.observations.prune_excluding(oldest_us);
            self.retained_count = self.retained_count.saturating_sub(removed);
        }
    }
}

impl Default for AudioTimestampClock {
    fn default() -> Self {
        Self::new()
    }
}

/// 観測の統計 (配信側の Publisher 統計とログに出す)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioTimestampOffsetStats {
    /// 直近に観測した「読み出しの壁時計 - 音声の TIMESTAMP」(マイクロ秒)
    pub current_us: i64,
    /// 観測した最小値 (マイクロ秒)。補正の取り直しでは消えない
    pub min_us: i64,
    /// 観測した最大値 (マイクロ秒)。補正の取り直しでは消えない
    pub max_us: i64,
    /// 直近 10 秒の傾き (マイクロ秒 / 秒)。一定なら 0、ずれ続けるなら 0 から離れる。
    /// 傾きを出せるだけの幅が無ければ `None`
    pub slope_10s_us_per_second: Option<i64>,
    /// 直近 60 秒の傾き (マイクロ秒 / 秒)。傾きを出せるだけの幅が無ければ `None`
    pub slope_60s_us_per_second: Option<i64>,
    /// TIMESTAMP に足している補正 (マイクロ秒)。まだ決まっていなければ `None`
    pub applied_us: Option<i64>,
    /// 観測した数
    pub samples: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 観測が上限を超えたら古い観測を捨て、残す件数と実体が一致すること
    #[test]
    fn retained_observations_are_bounded_by_the_limit() {
        let mut clock = AudioTimestampClock::new();
        let base_us = 1_000_000i64;
        let total = AUDIO_TIMESTAMP_MAX_OBSERVATIONS + 10;
        for index in 0..total {
            // 1 ms 間隔で記録する。60 秒の窓には収まるが件数の上限を超える
            let read_us = base_us + index as i64 * 1_000;
            clock.record(read_us, read_us - 5_000);
        }
        assert_eq!(
            clock.retained_count, AUDIO_TIMESTAMP_MAX_OBSERVATIONS,
            "残す件数が上限であること"
        );
        assert_eq!(
            clock.observations.iter().count(),
            clock.retained_count,
            "残す件数と窓の実体が一致すること"
        );
        let (oldest_us, _) = clock.observations.oldest().expect("観測が残っていること");
        assert_eq!(oldest_us, base_us + 10 * 1_000, "古い観測から捨てること");
        let (latest_us, _) = clock.observations.latest().expect("観測が残っていること");
        assert_eq!(
            latest_us,
            base_us + (total as i64 - 1) * 1_000,
            "直近の観測が残ること"
        );
    }

    /// すべての観測が同じ時刻でも、上限を超えたら古い観測を捨てて直近の 1 件を残すこと
    #[test]
    fn duplicate_timestamps_keep_the_newest_observation() {
        let mut clock = AudioTimestampClock::new();
        let read_us = 1_000_000i64;
        let total = AUDIO_TIMESTAMP_MAX_OBSERVATIONS * 2 + 1;
        for _ in 0..total {
            clock.record(read_us, read_us - 5_000);
        }
        assert_eq!(
            clock.retained_count, 1,
            "同じ時刻の古い観測をまとめて捨て、直近の 1 件だけを残すこと"
        );
        assert_eq!(
            clock.observations.latest(),
            Some((read_us, 5_000)),
            "直近の観測が残ること"
        );
        assert_eq!(
            clock.sample_count, total as u64,
            "観測数は記録した全件を数えること"
        );
    }

    /// 時刻で窓の外へ出た観測を捨てても、残す件数が実体と一致すること
    #[test]
    fn pruning_old_observations_keeps_the_retained_count() {
        let mut clock = AudioTimestampClock::new();
        // 30 秒間隔で記録し、60 秒の窓をまたがせる
        for index in 0..5 {
            let read_us = 1_000_000 + index as i64 * 30_000_000;
            clock.record(read_us, read_us - 5_000);
        }
        assert_eq!(
            clock.retained_count, 3,
            "60 秒の窓に残る 3 件だけが残ること"
        );
        assert_eq!(
            clock.observations.iter().count(),
            clock.retained_count,
            "残す件数と窓の実体が一致すること"
        );
    }
}
