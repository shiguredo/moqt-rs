//! 出力時計の位置に対応する音声の媒体時刻を保持し、映像の選択目標を補正する
//!
//! [`crate::playout::render_position::AudioRenderPosition`] が記録した「実際に描画した区間」
//! だけを保持し、出力時計の位置 (出力のサンプル番号) から音声の媒体時刻を引く。引けた媒体
//! 時刻を映像の提示時刻へ換算し、[`video_selection_target_us`] で映像を選ぶ周期の目標だけを
//! 補正する。共有の目標遅延、映像の破棄期限、音声の予約は書き換えない。
//!
//! 出力の位置は i64 のサンプル番号、媒体時刻は i64 のマイクロ秒である。サンプル数から
//! マイクロ秒への換算は四捨五入する。moqt-js は出力時計の位置を浮動小数のフレーム位置で
//! 引くが、moqt-rs の出力 (`raw_player`) の位置は整数のサンプル数 (積んだサンプルの累積数、
//! 鳴った位置は `total_samples_played`) であり、整数のサンプル番号で引く。
//!
//! moqt-js の `src/playout/audioOutputSync.ts` に対応する。

use alloc::collections::VecDeque;
use core::num::NonZeroU32;

use crate::playout::render_position::{AudioRenderedKind, AudioRenderedPositionSpan, frames_to_us};

/// 出力時計の位置に対応する音声の媒体時刻
///
/// 補間 ([`AudioRenderedKind::Concealed`]) は元の音声を観測したものではない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioOutputMediaPosition {
    /// 実音か補間か
    pub kind: AudioRenderedKind,
    /// 媒体時刻 (マイクロ秒)
    pub timestamp_us: i64,
}

/// 同じ提示時刻で照合した A/V の差と、照合に使った音声位置の根拠
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioOutputSkew {
    /// 音声の媒体時刻 − 映像の媒体時刻 (マイクロ秒)。正なら音声が先行している
    pub skew_us: i64,
    /// 照合に使った音声位置の種類
    pub audio_kind: AudioRenderedKind,
}

/// 描画した区間を保持する長さ (マイクロ秒)
///
/// 出力時計の先行量と、直近に提示した映像との照合に必要な範囲だけを保持する。呼び出し側は、
/// 現在時刻からこれより古い提示時刻を照会しない (moqt-js の `AUDIO_OUTPUT_HISTORY_MS`)。
pub const AUDIO_OUTPUT_HISTORY_US: i64 = 250_000;

/// 保持する区間の数の上限
///
/// 短い区間が続いても保持量が増え続けないよう、長さに加えて件数でも制限する。
const MAX_HISTORY_SPANS: usize = 256;

/// 媒体時刻の連続を判定するときの許容幅 (マイクロ秒)
///
/// moqt-js の 1 マイクロ秒は、媒体時刻を epoch からの時刻へ換算するときの浮動小数の丸めを
/// 吸収する。本実装では、区間の先頭の媒体時刻と、そこから延ばした位置の媒体時刻を、それぞれ
/// マイクロ秒へ四捨五入する (各 0.5 マイクロ秒以下の誤差)。同じ基準から求めた 2 つの値の差は
/// 整数で最大 1 マイクロ秒ずれるため、同じ 1 マイクロ秒の許容幅で吸収できる。
const MEDIA_CONTINUITY_US: i64 = 1;

/// 映像の選択目標を補正する量の上限 (マイクロ秒)
///
/// 補正の上限は、表示周期の半分とこの値の小さい方である。
pub const VIDEO_SELECTION_MAX_CORRECTION_US: i64 = 20_000;

/// 実際に描画した出力サンプルの区間だけを保持し、出力時計の位置から媒体時刻を引く
///
/// - 未知の区間を補外しない。保持している区間の外 (未描画の未来、区間の間の穴、古い世代) の
///   位置には媒体時刻を返さない
/// - 補間の区間は、直前に保持した区間の終端にちょうど続き、媒体時刻も連続する場合だけ使う。
///   出力時計を取り直した後や通知が欠けた後は、同じ出力時計で確認した実音から再開する
/// - 同じ世代の媒体位置を後ろへ戻さない。送信側の時刻補正や直前の推定位置が実音の先頭より
///   先行していた場合は、まだ前進していない前半だけを観測から除く
/// - 保持するのは最新の区間の終端から [`AUDIO_OUTPUT_HISTORY_US`] の範囲と、最大 256 区間
///   までである
#[derive(Debug, Clone)]
pub struct AudioOutputSync {
    /// 出力のサンプルレート
    sample_rate: NonZeroU32,
    /// 保持する長さ (出力のサンプル数)
    history_frames: i64,
    /// 保持している区間 (出力の位置の順)
    spans: VecDeque<AudioRenderedPositionSpan>,
    /// 保持している区間の世代。まだ記録していないか、消した後は `None`
    epoch: Option<u64>,
    /// これより前から始まる区間は取り込まない (出力時計を取り直した位置)
    first_usable_frame: i64,
}

impl AudioOutputSync {
    /// 出力のサンプルレートを指定して作る
    pub fn new(output_sample_rate: NonZeroU32) -> Self {
        // moqt-js は `250 ms × レート / 1000` を浮動小数のまま持ち、整数の終端と比べる。
        // 整数の終端 e について `e <= last - x` は `e <= last - ceil(x)` と同じであるため、
        // 切り上げた整数で持てば同じ判定になる
        let history_frames =
            (AUDIO_OUTPUT_HISTORY_US * i64::from(output_sample_rate.get()) + 999_999) / 1_000_000;
        Self {
            sample_rate: output_sample_rate,
            history_frames,
            spans: VecDeque::new(),
            epoch: None,
            first_usable_frame: 0,
        }
    }

    /// 描画した区間を取り込む
    ///
    /// `epoch` は時間軸の現在の音声の世代である。保持している世代と違えば、保持している区間を
    /// すべて捨ててから取り込む。各区間は次の順で判定する。
    ///
    /// - 世代が `epoch` と違う区間、[`AudioOutputSync::clear`] で指定した位置より前から
    ///   始まる区間、空の区間 (`first_frame >= end_frame`) は取り込まない
    /// - 直前に保持した区間の終端より前から始まる区間 (出力の位置が戻る区間) は取り込まない。
    ///   保持している区間が無いときは 0 より前から始まる区間を取り込まない
    /// - 補間の区間は、直前に保持した区間の終端にちょうど続き、直前の区間を終端まで延ばした
    ///   媒体時刻との差が 1 マイクロ秒以内の場合だけ取り込む
    /// - 実音の区間は、直前に保持した区間を終端まで延ばした媒体時刻より 1 マイクロ秒を超えて
    ///   古い先頭を持つ場合、その媒体時刻へ追いつくまでの前半を除いて取り込む (全体が
    ///   追いつかなければ取り込まない)
    ///
    /// moqt-js は空の区間を検査しない。本実装は空の区間を通知の誤りとして取り込まない
    /// ([`crate::playout::render_position::AudioRenderPosition`] は空の区間を通知しない)。
    pub fn record(&mut self, spans: &[AudioRenderedPositionSpan], epoch: u64) {
        if self.epoch != Some(epoch) {
            self.spans.clear();
            self.epoch = Some(epoch);
        }
        for &span in spans {
            if span.first_frame >= span.end_frame
                || span.epoch != epoch
                || span.first_frame < self.first_usable_frame
            {
                continue;
            }
            let previous = self.spans.back().copied();
            if span.first_frame < previous.map_or(0, |previous| previous.end_frame) {
                continue;
            }
            match (span.kind, previous) {
                (AudioRenderedKind::Concealed, None) => {}
                (AudioRenderedKind::Concealed, Some(previous)) => {
                    // 時計を取り直した後や通知が欠けた後は、同じ出力時計で確認した実音から
                    // 再開する
                    let difference_us = self
                        .timestamp_at(previous, previous.end_frame)
                        .saturating_sub(span.timestamp_us)
                        .saturating_abs();
                    if previous.end_frame == span.first_frame
                        && difference_us <= MEDIA_CONTINUITY_US
                    {
                        self.spans.push_back(span);
                    }
                }
                (AudioRenderedKind::Real, None) => self.spans.push_back(span),
                (AudioRenderedKind::Real, Some(previous)) => {
                    // 送信側の時刻補正や直前の推定位置が実音の先頭に先行した場合は、同一
                    // 世代の媒体位置を後ろへ戻さない。まだ前進していない前半だけを観測から除く
                    let difference_us = self
                        .timestamp_at(previous, previous.end_frame)
                        .saturating_sub(span.timestamp_us);
                    if difference_us <= MEDIA_CONTINUITY_US {
                        self.spans.push_back(span);
                        continue;
                    }
                    let first_frame = span
                        .first_frame
                        .saturating_add(self.us_to_frames_ceil(difference_us));
                    if first_frame < span.end_frame {
                        self.spans.push_back(AudioRenderedPositionSpan {
                            first_frame,
                            timestamp_us: self.timestamp_at(span, first_frame),
                            ..span
                        });
                    }
                }
            }
        }
        let Some(last) = self.spans.back() else {
            return;
        };
        let earliest_frame = last.end_frame.saturating_sub(self.history_frames);
        while self.spans.len() > MAX_HISTORY_SPANS
            || self
                .spans
                .front()
                .is_some_and(|span| span.end_frame <= earliest_frame)
        {
            self.spans.pop_front();
        }
    }

    /// 出力サンプル位置 `frame` の媒体時刻を返す
    ///
    /// `epoch` が保持している世代と違うとき、`frame` を含む区間を保持していないとき (未描画の
    /// 未来、区間の間の穴、履歴より古い位置) は `None` を返す。最後の値で埋めたり、付近の
    /// 区間から補外したりしない。
    pub fn position_at(&self, frame: i64, epoch: u64) -> Option<AudioOutputMediaPosition> {
        if self.epoch != Some(epoch) {
            return None;
        }
        // 後ろから探す。`frame` 以前から始まる最後の区間に含まれなければ、穴か未来である
        let span = self
            .spans
            .iter()
            .rev()
            .find(|span| frame >= span.first_frame)?;
        if frame >= span.end_frame {
            return None;
        }
        Some(AudioOutputMediaPosition {
            kind: span.kind,
            timestamp_us: self.timestamp_at(*span, frame),
        })
    }

    /// 保持している区間を捨て、`first_usable_frame` より前から始まる区間を以後取り込まない
    ///
    /// 同じ出力で出力時計を取り直したとき (出力をやり直した、時計の対応が失効したなど) に
    /// 呼ぶ。遅れて届く古い描画の通知を取り込まないためである。取り込まない位置は戻さない
    /// (以前より小さい値を渡しても、以前の値のままにする)。
    pub fn clear(&mut self, first_usable_frame: i64) {
        self.spans.clear();
        self.epoch = None;
        self.first_usable_frame = self.first_usable_frame.max(first_usable_frame);
    }

    /// 区間の先頭から延ばした、出力サンプル位置 `frame` の媒体時刻 (マイクロ秒)
    fn timestamp_at(&self, span: AudioRenderedPositionSpan, frame: i64) -> i64 {
        span.timestamp_us.saturating_add(frames_to_us(
            frame.saturating_sub(span.first_frame),
            self.sample_rate,
        ))
    }

    /// 正のマイクロ秒を、それ以上の長さになる最小の出力サンプル数へ換算する (切り上げ)
    fn us_to_frames_ceil(&self, us: i64) -> i64 {
        let rate = i128::from(self.sample_rate.get());
        let frames = (i128::from(us) * rate + 999_999) / 1_000_000;
        i64::try_from(frames).unwrap_or(i64::MAX)
    }
}

/// 音声の出力位置から、映像を選ぶ周期の目標を補正する
///
/// - `base_target_us`: 補正前の目標表示時刻 (この周期の提示時刻)
/// - `audio_media_presentation_us`: 目標表示時刻に出力している音声の媒体時刻
///   ([`AudioOutputSync::position_at`]) を、映像の提示時刻へ換算した値
///   ([`crate::playout::timeline::PlayoutTimeline::present_us`] に
///   [`crate::playout::timeline::Track::Video`] と媒体時刻を渡した値)。引けなければ `None`
/// - `refresh_us`: 表示周期 (マイクロ秒)
///
/// 補正量は、音声の位置と補正前の目標の差を `±min(表示周期の半分, 20 ms)` で切った値である。
/// 音声の位置が無ければ補正しない。0 以下の表示周期では補正しない (moqt-js は表示周期が正で
/// あることを前提にする)。表示周期の半分は整数のマイクロ秒へ切り捨てる (moqt-js は浮動小数の
/// まま比べるため、奇数の表示周期では上限が 0.5 マイクロ秒小さい)。
///
/// 補正するのは選択する周期の目標だけである。共有の目標遅延や映像のフレームの破棄期限は
/// 書き換えない ([`crate::playout::buffer::PlayoutBuffer::select_nearest`] には、補正前の
/// 目標と補正後の目標を別々に渡す)。
pub fn video_selection_target_us(
    base_target_us: i64,
    audio_media_presentation_us: Option<i64>,
    refresh_us: i64,
) -> i64 {
    let Some(audio_media_presentation_us) = audio_media_presentation_us else {
        return base_target_us;
    };
    let limit_us = (refresh_us / 2).clamp(0, VIDEO_SELECTION_MAX_CORRECTION_US);
    let correction_us = audio_media_presentation_us
        .saturating_sub(base_target_us)
        .clamp(-limit_us, limit_us);
    base_target_us.saturating_add(correction_us)
}
