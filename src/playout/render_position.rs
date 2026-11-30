//! 実際に描画した出力サンプルの範囲と、対応する音声の媒体時刻の対応
//!
//! 出力へ実際に描画したサンプルの区間ごとに、その先頭の媒体時刻と、実音か補間かを記録する。
//! 媒体時刻が分からない区間は記録しない。記録した区間は
//! [`crate::playout::output_sync::AudioOutputSync`] へ渡し、出力時計の位置から音声の媒体
//! 時刻を引くのに使う。
//!
//! 出力の位置は i64 のサンプル番号 (出力のサンプルレートで数えた位置)、媒体時刻は i64 の
//! マイクロ秒である。サンプル数からマイクロ秒への換算は 1 回ごとに四捨五入する (ちょうど 0.5 は
//! 大きい側へ丸める)。換算の誤差は 1 回あたり 0.5 マイクロ秒以下である。
//!
//! moqt-js の `src/playout/audioRenderPosition.ts` に対応する。moqt-js は AudioWorklet の
//! 描画量子ごとに呼ぶ。moqt-rs の出力 (`raw_player`) は FIFO であり、呼び出し側が PCM を出力へ
//! 積んだ時点で、積んだ区間を記録する (FIFO に積んだサンプルは後から書き換わらないため、
//! 積んだ時点で描画の内容が決まる)。

use alloc::vec::Vec;
use core::num::NonZeroU32;

/// 描画した音声の種類
///
/// 実音 (`Real`) は元の音声を観測したものであり、補間 (`Concealed`) は欠落中に直前の実音から
/// 推定した媒体位置である。補間は元の音声を観測したものではない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRenderedKind {
    /// 未加工の実音
    Real,
    /// 実音の直後に連続して描画した補間
    Concealed,
}

/// 実際に描画した出力サンプルの半開区間と、その先頭の媒体時刻
///
/// `first_frame` 以上 `end_frame` 未満のサンプルを描画したことを表す。区間の中の位置の
/// 媒体時刻は、先頭の媒体時刻から出力のサンプルレートで進めて求める。媒体時刻が分からない
/// 区間 (未知の区間) は通知しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRenderedPositionSpan {
    /// 媒体時刻の世代 (時間軸が音声の提示時刻の基準を取り直すたびに変わる値)
    pub epoch: u64,
    /// 区間の先頭の出力サンプル位置 (この位置を含む)
    pub first_frame: i64,
    /// 区間の終端の出力サンプル位置 (この位置を含まない)
    pub end_frame: i64,
    /// `first_frame` の媒体時刻 (マイクロ秒、四捨五入)
    pub timestamp_us: i64,
    /// 実音か補間か
    pub kind: AudioRenderedKind,
}

/// 実音の開始位置と、対応する媒体時刻
///
/// 出力のサンプルレートで媒体位置へ換算する基準になる。同じ基準から換算した位置の媒体時刻は
/// `timestamp_us + (位置 - frame) * 1_000_000 / サンプルレート` (マイクロ秒、四捨五入) である。
///
/// moqt-js は端数を含む開始位置 (例えば 24 kHz の音を 48 kHz の出力の 120.25 サンプル目に
/// 置いた位置) を持つ。moqt-rs の FIFO 出力は整数のサンプル位置にだけ積むため、`frame` は
/// 整数のサンプル位置とする。端数の開始位置を持つ出力では、その直後の整数のサンプル位置と、
/// その位置の媒体時刻 (四捨五入) を渡せば、媒体時刻の誤差は 0.5 マイクロ秒以下に収まる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRenderMediaAnchor {
    /// 媒体時刻の世代
    pub epoch: u64,
    /// 基準の出力サンプル位置
    pub frame: i64,
    /// `frame` の媒体時刻 (マイクロ秒)
    pub timestamp_us: i64,
}

/// 描画した区間の媒体時刻の根拠
///
/// moqt-js の `AudioRenderMediaAnchor | "concealed" | null` に対応する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRenderPositionSource {
    /// 未加工の実音。基準から媒体時刻を求める
    Real(AudioRenderMediaAnchor),
    /// 補間。直前の描画の終端に連続し、直前の基準が残っているときだけ、その基準から媒体時刻を
    /// 延ばす
    Concealed,
    /// 媒体時刻を持たない描画
    ///
    /// 無音、時刻のない実音、時間圧縮や時間伸長で加工した実音、フェードや混合の区間など、
    /// 描画したサンプルと媒体時刻の対応が分からない区間である。直前の基準も失効させる。
    Unknown,
}

/// 未加工の実音から得た媒体位置を記録し、直後に連続する補間へだけ延ばす
///
/// - 実音 ([`AudioRenderPositionSource::Real`]) は、渡した基準から媒体時刻を求める
/// - 補間 ([`AudioRenderPositionSource::Concealed`]) は、直前の描画の終端にちょうど続く
///   場合だけ、直前の基準から媒体時刻を延ばす。出力の位置が飛んだ場合や、直前が媒体時刻を
///   持たない描画だった場合は、推定を失効させて記録しない
/// - 媒体時刻を持たない描画 ([`AudioRenderPositionSource::Unknown`]) は記録せず、推定を
///   失効させる
///
/// 出力の位置で連続し、世代と種類が同じで、媒体時刻の対応 (基準の直線) も同じ区間は 1 つに
/// まとめる。算術と割り当てを描画サンプルごとに行わない。
#[derive(Debug, Clone)]
pub struct AudioRenderPosition {
    /// 出力のサンプルレート
    sample_rate: NonZeroU32,
    /// 補間を延ばす基準 (直前の実音の基準)。失効していれば `None`
    anchor: Option<AudioRenderMediaAnchor>,
    /// 直前の描画の終端。まだ描画していなければ `None`
    end_frame: Option<i64>,
    /// まだ取り出していない区間
    pending: Vec<PendingPositionSpan>,
}

/// 取り出し待ちの区間と、その区間の媒体時刻を求めた基準
#[derive(Debug, Clone, Copy)]
struct PendingPositionSpan {
    /// 通知する区間
    span: AudioRenderedPositionSpan,
    /// 区間の先頭の媒体時刻を求めた基準
    ///
    /// 次の描画を区間へまとめてよいかは、この基準と次の描画の基準が同じ直線上にあるかで
    /// 判定する。丸めた後の区間の先頭の媒体時刻から延ばして比べると、四捨五入の誤差の分だけ
    /// 同じ対応の描画をまとめられなくなったり、違う対応の描画をまとめたりするためである。
    base: AudioRenderMediaAnchor,
}

impl AudioRenderPosition {
    /// 出力のサンプルレートを指定して作る
    pub fn new(sample_rate: NonZeroU32) -> Self {
        Self {
            sample_rate,
            anchor: None,
            end_frame: None,
            pending: Vec::new(),
        }
    }

    /// 出力サンプル位置 `first_frame` 以上 `end_frame` 未満を描画したことを記録する
    ///
    /// 描画した順に、出力の位置が戻らないように呼ぶ。`first_frame >= end_frame` の呼び出しは
    /// 何もしない (直前の基準も変えない)。
    ///
    /// 直前に記録した区間の終端に続き、世代と種類が同じで、媒体時刻の対応が同じ (直前の区間の
    /// 基準と今回の基準が、出力のサンプルレートで決まる同じ直線の上にある) なら、直前の区間を
    /// 延ばす。moqt-js は浮動小数の厳密一致 (同じ基準のオブジェクトか、直前の区間から延ばした
    /// 媒体時刻と一致するか) で判定する。本実装は 2 つの基準が同じ直線上にあるかを整数で
    /// 厳密に判定する (`(媒体時刻の差) × レート = (位置の差) × 1_000_000`)。同じ直線上の基準
    /// からは、どの位置でも同じ規則の四捨五入で同じ媒体時刻になるため、まとめても各位置の
    /// 媒体時刻は変わらない。1 マイクロ秒でもずれた基準はまとめない。
    pub fn record(&mut self, source: AudioRenderPositionSource, first_frame: i64, end_frame: i64) {
        if first_frame >= end_frame {
            return;
        }
        let anchored = match source {
            AudioRenderPositionSource::Real(anchor) => Some((anchor, AudioRenderedKind::Real)),
            // 出力の位置が飛んだ補間は、直前の実音の続きとは言えない
            AudioRenderPositionSource::Concealed if self.end_frame == Some(first_frame) => self
                .anchor
                .map(|anchor| (anchor, AudioRenderedKind::Concealed)),
            AudioRenderPositionSource::Concealed | AudioRenderPositionSource::Unknown => None,
        };
        self.anchor = anchored.map(|(anchor, _)| anchor);
        self.end_frame = Some(end_frame);
        let Some((anchor, kind)) = anchored else {
            return;
        };

        let timestamp_us = timestamp_at(anchor, first_frame, self.sample_rate);
        if let Some(previous) = self.pending.last_mut()
            && previous.span.end_frame == first_frame
            && previous.span.epoch == anchor.epoch
            && previous.span.kind == kind
            && on_same_line(previous.base, anchor, self.sample_rate)
        {
            previous.span.end_frame = end_frame;
            return;
        }
        self.pending.push(PendingPositionSpan {
            span: AudioRenderedPositionSpan {
                epoch: anchor.epoch,
                first_frame,
                end_frame,
                timestamp_us,
                kind,
            },
            base: anchor,
        });
    }

    /// 記録した区間を描画した順に取り出す
    ///
    /// 取り出しても、次の描画に続く補間の基準は保持する。取り出した後の描画は、直前の区間と
    /// 連続していても新しい区間として通知する。
    pub fn take_positions(&mut self) -> Vec<AudioRenderedPositionSpan> {
        self.pending.drain(..).map(|pending| pending.span).collect()
    }

    /// 取り出していない区間と補間の基準を捨てる
    ///
    /// 出力をやり直すとき (FIFO を空にしたときなど) に呼ぶ。
    pub fn reset(&mut self) {
        self.pending.clear();
        self.anchor = None;
        self.end_frame = None;
    }
}

/// 基準から求めた、出力サンプル位置 `frame` の媒体時刻 (マイクロ秒)
fn timestamp_at(base: AudioRenderMediaAnchor, frame: i64, sample_rate: NonZeroU32) -> i64 {
    base.timestamp_us
        .saturating_add(frames_to_us(frame.saturating_sub(base.frame), sample_rate))
}

/// 2 つの基準が、出力のサンプルレートで決まる同じ直線の上にあるか
///
/// 媒体時刻の差がちょうど位置の差の時間であるかを、整数で厳密に判定する。
fn on_same_line(
    left: AudioRenderMediaAnchor,
    right: AudioRenderMediaAnchor,
    sample_rate: NonZeroU32,
) -> bool {
    let media_us = i128::from(right.timestamp_us) - i128::from(left.timestamp_us);
    let frames = i128::from(right.frame) - i128::from(left.frame);
    media_us * i128::from(sample_rate.get()) == frames * 1_000_000
}

/// 出力のサンプル数をマイクロ秒へ換算する
///
/// 四捨五入する (ちょうど 0.5 マイクロ秒は大きい側へ丸める、つまり `floor(x + 0.5)`)。
/// 負のサンプル数でも同じ規則で丸める。整数を足してから丸めても結果が同じになる
/// (`round(x + n) = round(x) + n`) ため、媒体時刻が整数のマイクロ秒になる 2 つの基準が同じ
/// 直線上にあれば、どちらの基準から換算しても同じ位置で同じ媒体時刻になる。i64 に収まらない
/// 値は飽和させる。
pub(crate) fn frames_to_us(frames: i64, sample_rate: NonZeroU32) -> i64 {
    let rate = i128::from(sample_rate.get());
    let scaled = i128::from(frames) * 1_000_000;
    // 半分を足してから負の無限大の方向へ切り捨てる。奇数のレートでは端数がちょうど 0.5 に
    // ならないため、`rate / 2` の切り捨ては丸めの結果に影響しない
    let rounded = (scaled + rate / 2).div_euclid(rate);
    i64::try_from(rounded).unwrap_or(if rounded > 0 { i64::MAX } else { i64::MIN })
}
