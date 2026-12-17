//! 音声の予約の出力順と、媒体上の未確定区間を分ける
//!
//! 後続の音は、まだ届いていない音を待たずに予約する。遅れて届いた音 (遅着) は、既に出力上で
//! 空いている区間に全体が入り、先頭をまだ書ける場合だけ、その空きへ差し込む。それ以外の
//! 古い媒体は、新しい音として末尾へ追記せずに捨てる。出力の位置が進んでも媒体位置が後ろへ
//! 戻る (直前に鳴らした音より古い音を後ろへ並べる) ことを防ぐためである。
//! 復号の前に順序を回復する経路のために、直前に予約した音の確定済み終端から欠落の始点と
//! 後続の始点を求める API も持つ。
//!
//! 予約は計画 ([`AudioReservationOrder::plan`]) と確定 ([`AudioReservationOrder::commit_append`]
//! / [`AudioReservationOrder::commit_repair`]) に分ける。計画は状態を進めない (書けなくなった
//! 空きを捨てるだけである)。呼び出し側が実際に出力へ積んだ後に、実際の開始位置と長さで確定する。
//!
//! 出力の時刻 (`*_at_us`) は [`crate::playout::scheduler::AudioPlayoutScheduler`] の予約と同じ
//! 軸の i64 マイクロ秒、媒体時刻は i64 マイクロ秒である。moqt-js は出力の時刻を秒の浮動小数で
//! 持ち、加減算の誤差だけを 1e-9 秒まで許す。本実装は整数のマイクロ秒で加減算し誤差が無いため、
//! 出力の時刻の許容幅は 0 である。媒体時刻の 1 マイクロ秒の許容幅 (TIMESTAMP や長さの
//! マイクロ秒への丸め) は moqt-js と同じである。
//!
//! # FIFO の出力での使い方
//!
//! moqt-js は AudioWorklet の出力キューへ、まだ描画していない任意の位置に音を差し込める。
//! moqt-rs の出力 (`raw_player`) は FIFO であり、書き込み済みの区間へは差し込めない。
//! 呼び出し側は `writable_from_us` に、直前の予約の終端以降 (FIFO に最後に積んだ音の終端と、
//! 今から予約できる最も早い時刻の大きい方) を渡す。空きは直前の予約の開始で終わるため、
//! 計画のたびにすべての空きが書けなくなって捨てられ、[`AudioReservationPlacement::Repair`] は
//! 起きない。直前に追記した音より古い媒体は [`AudioReservationPlacement::Drop`] になり、
//! 末尾へ追記されない。
//!
//! moqt-js の `src/playout/audioReservationOrder.ts` に対応する。

use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::message::common::Location;
use crate::playout::scheduler::AudioPlayoutBasis;

/// 媒体時刻の丸めとみなす差 (マイクロ秒)
///
/// TIMESTAMP や長さの整数マイクロ秒への丸めを、別の媒体区間への逆行や空きとみなさない。
const MEDIA_ROUNDING_US: i64 = 1;

/// 保持する空きの数の上限
///
/// 超えたら出力上で古い空きから捨てる。
const MAX_OPEN_GAPS: usize = 32;

/// 予約の順序を判定する音の時刻の種類
///
/// moqt-js の `PlayoutTimestampKind` のうち `"none"` 以外に対応する。TIMESTAMP を持たない音は
/// 順序の判定に使わず、[`AudioReservationOrder::plan`] と
/// [`AudioReservationOrder::commit_append`] に `None` を渡す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderedAudioTimestampKind {
    /// 壁時計の TIMESTAMP (TIMESCALE が無い、Unix epoch からのマイクロ秒)
    WallClock,
    /// publisher の媒体時刻 (TIMESCALE がある)
    MediaTime,
}

/// 予約の順序を判定する音
///
/// 種類が違う時刻どうしは比べない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderedAudioMedia {
    /// 時刻の種類
    pub kind: OrderedAudioTimestampKind,
    /// 音の先頭の媒体時刻 (マイクロ秒)
    pub timestamp_us: i64,
    /// 音の長さ (マイクロ秒、0 以上)
    pub duration_us: i64,
    /// サンプルレート (Hz)
    pub sample_rate: u32,
    /// チャンネル数
    pub channel_count: usize,
    /// 媒体時刻の世代 (時間軸が音声の提示時刻の基準を取り直すたびに変わる値)
    pub epoch: u64,
    /// 音を運んだ Object の位置。分からなければ `None`
    ///
    /// 位置は (group_id, object_id) の辞書順で比べる ([`Location`] の順序)。
    pub location: Option<Location>,
}

/// 欠落の後に続く音の、順序回復に使う時刻情報
///
/// 復号の前に欠落を待つ期限を求めるための入力であり、[`OrderedAudioMedia`] のうち種類、
/// 先頭の媒体時刻、世代だけを使う。それ以外の形式や位置は順序の判定に使わない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRecoverySuccessor {
    /// 時刻の種類
    pub kind: OrderedAudioTimestampKind,
    /// 後続の音の先頭の媒体時刻 (マイクロ秒)
    pub timestamp_us: i64,
    /// 媒体時刻の世代
    pub epoch: u64,
}

/// 予約の配置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioReservationPlacement {
    /// 新しい音として末尾へ予約する。予約した後に [`AudioReservationOrder::commit_append`] で
    /// 確定する
    Append,
    /// 鳴らさずに捨てる (既に出した位置の音、または差し込める空きが無い古い音)
    Drop,
    /// 既に空いている区間へ差し込む。差し込んだ後に
    /// [`AudioReservationOrder::commit_repair`] で確定する
    Repair(AudioReservationRepair),
}

/// 空きへ差し込む計画
///
/// [`AudioReservationOrder::plan`] だけが作る。差し込む空きを識別子で持ち、確定するまでに
/// 空きが書けなくなった場合や、同じ計画を二重に確定した場合は確定できない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioReservationRepair {
    /// 差し込む空きの識別子
    gap_id: u64,
    /// 差し込む位置 (出力の時刻、マイクロ秒)
    start_at_us: i64,
    /// 差し込んだ音の終端 (出力の時刻、マイクロ秒)
    end_at_us: i64,
    /// 空きの手前の予約の基準
    basis: AudioPlayoutBasis,
    /// 差し込む音の先頭の媒体時刻 (マイクロ秒)
    media_start_us: i64,
    /// 差し込む音の終端の媒体時刻 (マイクロ秒)
    media_end_us: i64,
    /// 差し込む音の Object の位置
    location: Option<Location>,
}

impl AudioReservationRepair {
    /// 差し込む位置 (出力の時刻、マイクロ秒)
    pub fn start_at_us(&self) -> i64 {
        self.start_at_us
    }

    /// 差し込んだ音の終端 (出力の時刻、マイクロ秒)
    pub fn end_at_us(&self) -> i64 {
        self.end_at_us
    }

    /// 空きを作った予約 (空きの直後の音) の基準
    ///
    /// 計器へ差し込んだ音を記録するときに使う。
    pub fn basis(&self) -> AudioPlayoutBasis {
        self.basis
    }
}

/// 差し込みを確定できなかった理由
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioReservationRepairError {
    /// 差し込む空きがもう無い (書けなくなって捨てた、上限を超えて捨てた、時刻の基準を
    /// 取り直した、または既に確定した)
    GapNotOpen,
}

impl core::fmt::Display for AudioReservationRepairError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::GapNotOpen => write!(
                f,
                "cannot commit an expired or already committed audio repair"
            ),
        }
    }
}

impl core::error::Error for AudioReservationRepairError {}

/// 出力上の空き (媒体上の未確定区間)
#[derive(Debug, Clone, Copy)]
struct OpenGap {
    /// 識別子。空きを作るたびに増える
    id: u64,
    /// 空きを作った予約の基準
    basis: AudioPlayoutBasis,
    /// 空きの手前の音の終端の媒体時刻 (マイクロ秒)
    media_after_us: i64,
    /// 空きの直後の音の先頭の媒体時刻 (マイクロ秒)
    media_before_us: i64,
    /// 空きの先頭 (出力の時刻、マイクロ秒)
    start_at_us: i64,
    /// 空きの終端 (出力の時刻、マイクロ秒)
    end_at_us: i64,
    /// 媒体時刻の世代
    epoch: u64,
    /// 空きの手前の音の Object の位置
    after_location: Option<Location>,
    /// 空きの直後の音の Object の位置
    before_location: Option<Location>,
}

/// 最後に末尾へ予約した音
#[derive(Debug, Clone, Copy)]
struct LatestReservation {
    /// 音
    media: OrderedAudioMedia,
    /// 予約の終端 (出力の時刻、マイクロ秒)
    end_at_us: i64,
}

/// 予約の出力順と、媒体上の未確定区間を分ける
///
/// - 後続の音は、まだ届いていない音を待たずに予約する。後続の予約の手前に残った媒体上の
///   隙間は、出力上の空きとして最大 32 個まで覚える
/// - 遅着は、既に空いている区間に全体が入り、先頭をまだ書ける場合だけ採用する。物理的な
///   空きが音より短い場合は、波形を無理に詰めない (端数の丸めの分だけ収める)
/// - 時刻の種類が同じで、Object の位置か媒体時刻が前へ進む音だけを末尾へ追記する。Object の
///   位置が分かれば位置を優先する (壁時計の補正で別の Object の時刻ラベルは前後し得るため)。
///   既に出した位置の音は捨てる
/// - 時刻だけでは時間軸の段差と古い Object の遅着を区別できないため、基準を自動では捨てない。
///   直前の音の位置が分からなくても、呼び出し側が時間軸の段差を検出し、既知の位置が前へ
///   進んだ音は追記する
///
/// moqt-rs の FIFO の出力での使い方はモジュールの説明を参照すること。
#[derive(Debug, Clone, Default)]
pub struct AudioReservationOrder {
    /// 最後に末尾へ予約した音。時刻の基準を取り直すと `None`
    latest: Option<LatestReservation>,
    /// 最後に末尾へ予約した、位置の分かる音の位置。購読をやり直すまで巻き戻さない
    latest_location: Option<Location>,
    /// 最後に時刻のある音を予約した後に、時刻の無い音を予約したか
    untimed_since_latest: bool,
    /// 出力上の空き (出力の時刻の順)
    gaps: Vec<OpenGap>,
    /// 次に作る空きの識別子
    ///
    /// 状態を初期化しても戻さない。初期化の前に作った差し込みの計画が、初期化の後に作った
    /// 空きと一致しないようにするためである。
    next_gap_id: u64,
}

impl AudioReservationOrder {
    /// 空の状態で作る
    pub fn new() -> Self {
        Self::default()
    }

    /// 欠落の直前の予約が現世代にあるときだけ、復号前に使える出力上の始点を返す
    ///
    /// 欠落の直前に確定した音が `preceding` の位置にあり、後続の `successor` と同じ種類・
    /// 世代であり、時間軸が不明な音を挟んでいないときだけ、直前の音の確定済み終端
    /// (予約した出力時刻、マイクロ秒) を返す。欠落が 1 音分を超える場合や、時刻の逆行、
    /// 位置・世代・種類が合わない場合は `None` を返す。
    ///
    /// 戻り値は欠落した音の再生位置であり、後続の音を置ける位置は
    /// [`AudioReservationOrder::successor_start_us`] で求める。
    pub fn missing_start_us(
        &self,
        preceding: Location,
        successor: &AudioRecoverySuccessor,
    ) -> Option<i64> {
        let latest = self.latest?;
        if self.untimed_since_latest
            || compare_located(latest.media.location, Some(preceding)) != Some(Ordering::Equal)
            || latest.media.epoch != successor.epoch
            || latest.media.kind != successor.kind
        {
            return None;
        }
        let gap_us = successor
            .timestamp_us
            .saturating_sub(media_end_us(&latest.media));
        let max_gap_us = latest
            .media
            .duration_us
            .saturating_mul(2)
            .saturating_add(MEDIA_ROUNDING_US);
        (gap_us > MEDIA_ROUNDING_US && gap_us <= max_gap_us).then_some(latest.end_at_us)
    }

    /// 欠けた音の次に置く後続を、まだ予約できる出力時刻を返す
    ///
    /// 欠けを復号へ渡す期限ではなく、その後続の復号を始められる期限を求める。欠けた音の
    /// 再生位置を過ぎても、後続の再生位置までに復号れば順序を戻せるためである。欠けた音が
    /// 1 音分を超える場合や、位置・世代・種類が合わない場合は `None` を返す。
    ///
    /// 単位は出力の時刻 (マイクロ秒) である。
    pub fn successor_start_us(
        &self,
        preceding: Location,
        successor: &AudioRecoverySuccessor,
    ) -> Option<i64> {
        let start_us = self.missing_start_us(preceding, successor)?;
        let latest = self.latest?;
        let gap_us = successor
            .timestamp_us
            .saturating_sub(media_end_us(&latest.media));
        Some(start_us.saturating_add(gap_us))
    }

    /// 音の配置を計画する
    ///
    /// `media` は順序を判定する音である。TIMESTAMP を持たない音、または時刻の対応を使えない音
    /// は `None` を渡し、常に [`AudioReservationPlacement::Append`] になる。
    /// `writable_from_us` は、出力へまだ書ける最も早い時刻 (出力の時刻、マイクロ秒) である。
    /// 終端がこれ以前の空きは書けないため捨てる。`timestamp_discontinuity` は、呼び出し側が
    /// 時間軸の段差 (壁時計の TIMESTAMP の跳び) を検出したかである。
    ///
    /// 状態は書けなくなった空きを捨てるだけで、予約の順序は進めない。
    pub fn plan(
        &mut self,
        media: Option<&OrderedAudioMedia>,
        writable_from_us: i64,
        timestamp_discontinuity: bool,
    ) -> AudioReservationPlacement {
        let expired = self
            .gaps
            .iter()
            .take_while(|gap| gap.end_at_us <= writable_from_us)
            .count();
        self.gaps.drain(..expired);
        let Some(media) = media else {
            return AudioReservationPlacement::Append;
        };
        let location_order = compare_located(media.location, self.latest_location);
        if location_order == Some(Ordering::Equal) {
            return AudioReservationPlacement::Drop;
        }
        let Some(latest) = self.latest.filter(|latest| latest.media.kind == media.kind) else {
            return if location_order == Some(Ordering::Less) {
                AudioReservationPlacement::Drop
            } else {
                AudioReservationPlacement::Append
            };
        };

        let start_us = media.timestamp_us;
        let stop_us = media_end_us(media);
        let previous_end_us = media_end_us(&latest.media);
        // 壁時計補正で別の Object の時刻ラベルは前後し得る。両方の位置が分かれば位置を
        // 優先する。直前の出力の位置が不明でも、時間軸の段差と既知の位置の前進が両方あれば
        // 再開する。時刻だけでは段差と古い Object の遅着を区別できないので、基準を自動では
        // 捨てない
        let advances_location = location_order == Some(Ordering::Greater)
            && (timestamp_discontinuity
                || (latest.media.location.is_some() && !self.untimed_since_latest));
        let advances_timestamp = location_order != Some(Ordering::Less)
            && start_us > latest.media.timestamp_us
            && stop_us > previous_end_us;
        if advances_location || advances_timestamp {
            return AudioReservationPlacement::Append;
        }

        if !same_format(media, &latest.media) {
            return AudioReservationPlacement::Drop;
        }
        for gap in &self.gaps {
            if gap.epoch != media.epoch
                || start_us < gap.media_after_us.saturating_sub(MEDIA_ROUNDING_US)
                || stop_us > gap.media_before_us.saturating_add(MEDIA_ROUNDING_US)
                || matches!(
                    compare_located(media.location, gap.after_location),
                    Some(Ordering::Less | Ordering::Equal)
                )
                || matches!(
                    compare_located(media.location, gap.before_location),
                    Some(Ordering::Greater | Ordering::Equal)
                )
            {
                continue;
            }
            let desired_us = gap
                .start_at_us
                .saturating_add(start_us.saturating_sub(gap.media_after_us).max(0));
            let last_start_us = gap.end_at_us.saturating_sub(media.duration_us);
            // 端数の場合だけ既存の穴へ収める。物理的な隙間が短い場合は波形を無理に詰めない。
            // moqt-js の許容幅は媒体時刻の丸め (1 マイクロ秒) と秒の加減算の誤差 (1e-9 秒)
            // の和である。整数のマイクロ秒には加減算の誤差が無いため、媒体時刻の丸めだけになる
            if desired_us.saturating_sub(last_start_us) > MEDIA_ROUNDING_US {
                continue;
            }
            let start_at_us = desired_us.min(last_start_us).max(gap.start_at_us);
            let end_at_us = start_at_us.saturating_add(media.duration_us);
            // 先頭をまだ書け、全体が空きに入る場合だけ採用する (moqt-js の 1e-9 秒の許容幅は
            // 整数のマイクロ秒では 0 になる)
            if start_at_us >= writable_from_us && end_at_us <= gap.end_at_us {
                return AudioReservationPlacement::Repair(AudioReservationRepair {
                    gap_id: gap.id,
                    start_at_us,
                    end_at_us,
                    basis: gap.basis,
                    media_start_us: start_us,
                    media_end_us: stop_us,
                    location: media.location,
                });
            }
        }
        AudioReservationPlacement::Drop
    }

    /// 末尾へ予約した音を確定する
    ///
    /// [`AudioReservationOrder::plan`] が [`AudioReservationPlacement::Append`] を返した音を、
    /// 実際に出力へ積んだ開始位置 `start_at_us` と長さ `played_us` (時間圧縮や時間伸長の後の
    /// 長さ、マイクロ秒) で確定する。`basis` は予約の基準である。`media` の `epoch` には、
    /// 予約した時点の時間軸の世代を入れる。
    ///
    /// 直前の音と同じ種類・世代・形式の音で、媒体時刻が 1 マイクロ秒を超えて空き、出力上も
    /// 直前の予約の終端より後ろから始まるなら、その間を空きとして覚える。それ以外の音は空きを
    /// すべて捨てる。`media` が `None` (時刻が分からない実音) のときも空きを捨てる。時刻が
    /// 分からない実音をまたいで、過去の媒体と出力の対応を引き伸ばさないためである。
    pub fn commit_append(
        &mut self,
        media: Option<&OrderedAudioMedia>,
        start_at_us: i64,
        played_us: i64,
        basis: AudioPlayoutBasis,
    ) {
        let Some(media) = media else {
            self.gaps.clear();
            self.untimed_since_latest = true;
            return;
        };
        match self.latest {
            Some(latest)
                if latest.media.kind == media.kind
                    && latest.media.epoch == media.epoch
                    && media.timestamp_us > latest.media.timestamp_us
                    && same_format(&latest.media, media)
                    && !self.untimed_since_latest =>
            {
                let media_after_us = media_end_us(&latest.media);
                let media_before_us = media.timestamp_us;
                if media_before_us.saturating_sub(media_after_us) > MEDIA_ROUNDING_US
                    && start_at_us > latest.end_at_us
                {
                    let id = self.allocate_gap_id();
                    self.gaps.push(OpenGap {
                        id,
                        basis,
                        media_after_us,
                        media_before_us,
                        start_at_us: latest.end_at_us,
                        end_at_us: start_at_us,
                        epoch: media.epoch,
                        after_location: latest.media.location,
                        before_location: media.location,
                    });
                }
            }
            _ => self.gaps.clear(),
        }
        self.limit_gaps();
        self.latest = Some(LatestReservation {
            media: *media,
            end_at_us: start_at_us.saturating_add(played_us),
        });
        if media.location.is_some() {
            self.latest_location = media.location;
        }
        self.untimed_since_latest = false;
    }

    /// 空きへ差し込んだ音を確定する
    ///
    /// [`AudioReservationOrder::plan`] が返した [`AudioReservationRepair`] を、出力へ積んだ後に
    /// 渡す。使った媒体だけを空きから取り除き、前後に残る空きは元の対応と期限のまま残す
    /// (延ばさない)。
    ///
    /// # エラー
    ///
    /// 差し込む空きが既に無い (計画の後に書けなくなった、上限を超えて捨てた、時刻の基準を
    /// 取り直した、または同じ計画を既に確定した) ときは
    /// [`AudioReservationRepairError::GapNotOpen`] を返し、状態を変えない。
    pub fn commit_repair(
        &mut self,
        repair: AudioReservationRepair,
    ) -> Result<(), AudioReservationRepairError> {
        let index = self
            .gaps
            .iter()
            .position(|gap| gap.id == repair.gap_id)
            .ok_or(AudioReservationRepairError::GapNotOpen)?;
        let gap = self.gaps[index];
        let mut remaining = Vec::new();
        if repair.media_start_us.saturating_sub(gap.media_after_us) > MEDIA_ROUNDING_US
            && repair.start_at_us > gap.start_at_us
        {
            let id = self.allocate_gap_id();
            remaining.push(OpenGap {
                id,
                media_before_us: repair.media_start_us,
                end_at_us: repair.start_at_us,
                before_location: repair.location.or(gap.before_location),
                ..gap
            });
        }
        if gap.media_before_us.saturating_sub(repair.media_end_us) > MEDIA_ROUNDING_US
            && gap.end_at_us > repair.end_at_us
        {
            let id = self.allocate_gap_id();
            remaining.push(OpenGap {
                id,
                media_after_us: repair.media_end_us,
                start_at_us: repair.end_at_us,
                after_location: repair.location.or(gap.after_location),
                ..gap
            });
        }
        self.gaps.splice(index..=index, remaining);
        self.limit_gaps();
        Ok(())
    }

    /// 時刻の基準だけを使い直す
    ///
    /// 最後に予約した音と空きを捨てる。既知の Object の位置は巻き戻さない (時間軸の基準を
    /// 取り直しても、既に出した位置の音を再び追記しない)。
    pub fn reset_timestamp_order(&mut self) {
        self.latest = None;
        self.gaps.clear();
        self.untimed_since_latest = false;
    }

    /// 時刻の基準と既知の Object の位置をどちらも捨てる (購読をやり直すとき)
    pub fn reset(&mut self) {
        self.reset_timestamp_order();
        self.latest_location = None;
    }

    /// 新しい空きの識別子を割り当てる
    fn allocate_gap_id(&mut self) -> u64 {
        let id = self.next_gap_id;
        self.next_gap_id = self.next_gap_id.wrapping_add(1);
        id
    }

    /// 空きの数を上限に収める (出力上で古い空きから捨てる)
    fn limit_gaps(&mut self) {
        if self.gaps.len() > MAX_OPEN_GAPS {
            let excess = self.gaps.len() - MAX_OPEN_GAPS;
            self.gaps.drain(..excess);
        }
    }
}

/// 音の終端の媒体時刻 (マイクロ秒)
fn media_end_us(media: &OrderedAudioMedia) -> i64 {
    media.timestamp_us.saturating_add(media.duration_us)
}

/// サンプルレートとチャンネル数が同じか
fn same_format(left: &OrderedAudioMedia, right: &OrderedAudioMedia) -> bool {
    left.sample_rate == right.sample_rate && left.channel_count == right.channel_count
}

/// 両方の位置が分かるときだけ比べる
fn compare_located(left: Option<Location>, right: Option<Location>) -> Option<Ordering> {
    Some(left?.cmp(&right?))
}
