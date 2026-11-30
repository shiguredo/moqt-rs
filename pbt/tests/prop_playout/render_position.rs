//! render_position のプロパティベーステスト
//!
//! moqt-js の `src/playout/audioRenderPosition.test.ts` の意図を、任意の描画の列に対して
//! 固定する。サンプルごとの媒体位置を素朴に求めるモデルと、[`AudioRenderPosition`] が通知した
//! 区間を比べ、次を確かめる。
//!
//! - 実音は渡した基準から媒体時刻を求める
//! - 補間は直前の描画の終端にちょうど続き、直前の基準が残っているときだけ、その基準から
//!   延ばす。出力の位置が飛んだとき、媒体時刻を持たない描画の後、初期化の後は延ばさない
//! - 媒体時刻を持たない描画は通知しない
//! - 出力の位置で連続し、世代、種類、媒体時刻の対応 (基準の直線) が同じ描画は 1 つの区間に
//!   まとめ、それ以外の境界は残す (直線が 1 マイクロ秒ずれるだけでもまとめない)。取り出した
//!   後の描画は新しい区間にする
//! - 区間の先頭の媒体時刻は、基準の直線上の値を四捨五入した値と一致する

use core::num::NonZeroU32;

use pbt::common::test_runner;
use shiguredo_moqt::playout::render_position::{
    AudioRenderMediaAnchor, AudioRenderPosition, AudioRenderPositionSource, AudioRenderedKind,
    AudioRenderedPositionSpan,
};

/// 媒体時刻の直線 (世代と、位置 0 での媒体時刻)
///
/// 0 と 1 は同じ世代で直線が違い、0 と 2 は同じ直線で世代が違う。3 は 0 と同じ世代で、
/// 媒体時刻が 1 マイクロ秒だけずれた別の直線である (1 マイクロ秒のずれでもまとめないこと)。
const STREAMS: [(u64, i64); 4] = [
    (1, 1_000_000_000),
    (1, 2_000_000_000),
    (2, 1_000_000_000),
    (1, 1_000_000_001),
];

/// 最大公約数
fn gcd(left: i64, right: i64) -> i64 {
    if right == 0 {
        left
    } else {
        gcd(right, left % right)
    }
}

/// 直線 `stream` 上の位置 `frame` の媒体時刻を四捨五入した値 (`floor(x + 0.5)`)
///
/// 実装とは別の式 (分母を 2 倍にした整数の切り捨て) で求める。
fn expected_timestamp_us(stream: usize, frame: i64, rate: i64) -> i64 {
    let numerator = 2 * i128::from(frame) * 1_000_000 + i128::from(rate);
    let rounded = numerator.div_euclid(2 * i128::from(rate));
    STREAMS[stream].1 + i64::try_from(rounded).expect("テストの範囲では i64 に収まる")
}

/// モデルが求めた、媒体位置を持つ描画サンプル
#[derive(Debug, Clone, Copy)]
struct RenderedFrame {
    /// 出力サンプル位置
    frame: i64,
    /// 媒体時刻の直線
    stream: usize,
    /// 実音か補間か
    kind: AudioRenderedKind,
}

/// モデルのサンプル列から、通知されるべき区間を求める
///
/// 出力の位置で連続し、直線 (世代と媒体時刻の対応) と種類が同じサンプルを 1 つの区間にする。
fn expected_spans(frames: &[RenderedFrame], rate: i64) -> Vec<AudioRenderedPositionSpan> {
    let mut spans: Vec<(AudioRenderedPositionSpan, usize)> = Vec::new();
    for rendered in frames {
        if let Some((span, stream)) = spans.last_mut()
            && span.end_frame == rendered.frame
            && *stream == rendered.stream
            && span.kind == rendered.kind
        {
            span.end_frame += 1;
            continue;
        }
        spans.push((
            AudioRenderedPositionSpan {
                epoch: STREAMS[rendered.stream].0,
                first_frame: rendered.frame,
                end_frame: rendered.frame + 1,
                timestamp_us: expected_timestamp_us(rendered.stream, rendered.frame, rate),
                kind: rendered.kind,
            },
            rendered.stream,
        ));
    }
    spans.into_iter().map(|(span, _)| span).collect()
}

/// 任意の描画の列で、通知した区間がサンプルごとのモデルから求めた区間と一致すること
#[test]
fn rendered_spans_match_the_per_sample_model() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let rate = noprop::sample_choice(ctx, &[8_000i64, 16_000, 44_100, 48_000, 96_000]);
        let sample_rate = NonZeroU32::new(rate as u32).expect("0 ではないレート");
        // 基準の媒体時刻が整数のマイクロ秒になる位置の間隔
        let anchor_step = rate / gcd(rate, 1_000_000);
        let mut position = AudioRenderPosition::new(sample_rate);

        // モデルの状態: 補間を延ばす直線、直前の描画の終端、取り出し待ちのサンプル
        let mut model_stream: Option<usize> = None;
        let mut model_end: Option<i64> = None;
        let mut pending: Vec<RenderedFrame> = Vec::new();
        let mut cursor = noprop::sample_usize_in(ctx, 0..=10_000) as i64;

        let operations = noprop::sample_usize_in(ctx, 1..=40);
        for step in 0..=operations {
            // 最後は必ず取り出して比べる
            let operation = if step == operations {
                1
            } else {
                noprop::sample_weighted_index(ctx, &[8, 2, 1])
            };
            match operation {
                0 => {
                    // 描画。出力の位置は戻らない。まれに位置が飛ぶ、または空の範囲を渡す
                    let jump = if noprop::sample_usize_in(ctx, 0..=3) == 0 {
                        noprop::sample_usize_in(ctx, 1..=500) as i64
                    } else {
                        0
                    };
                    let first_frame = cursor + jump;
                    let length = if noprop::sample_usize_in(ctx, 0..=15) == 0 {
                        0
                    } else {
                        noprop::sample_usize_in(ctx, 1..=600) as i64
                    };
                    let end_frame = first_frame + length;
                    let (source, stream) = match noprop::sample_weighted_index(ctx, &[4, 3, 2]) {
                        0 => {
                            // 基準は描画の先頭以前で、媒体時刻が整数になる直線上の位置に置く
                            let stream = noprop::sample_usize_in(ctx, 0..=3);
                            let back = noprop::sample_usize_in(ctx, 0..=3) as i64;
                            let frame = first_frame.div_euclid(anchor_step) * anchor_step
                                - back * anchor_step;
                            let timestamp_us = STREAMS[stream].1 + frame * 1_000_000 / rate;
                            let anchor = AudioRenderMediaAnchor {
                                epoch: STREAMS[stream].0,
                                frame,
                                timestamp_us,
                            };
                            (AudioRenderPositionSource::Real(anchor), Some(stream))
                        }
                        1 => (AudioRenderPositionSource::Concealed, None),
                        _ => (AudioRenderPositionSource::Unknown, None),
                    };
                    position.record(source, first_frame, end_frame);
                    if length == 0 {
                        // 空の範囲は何も変えない
                        continue;
                    }
                    cursor = end_frame;
                    let kind = match source {
                        AudioRenderPositionSource::Concealed => AudioRenderedKind::Concealed,
                        _ => AudioRenderedKind::Real,
                    };
                    model_stream = match source {
                        AudioRenderPositionSource::Real(_) => stream,
                        AudioRenderPositionSource::Concealed if model_end == Some(first_frame) => {
                            model_stream
                        }
                        _ => None,
                    };
                    model_end = Some(end_frame);
                    if let Some(stream) = model_stream {
                        pending.extend((first_frame..end_frame).map(|frame| RenderedFrame {
                            frame,
                            stream,
                            kind,
                        }));
                    }
                }
                1 => {
                    // 取り出し。補間の基準は残る
                    let actual = position.take_positions();
                    let expected = expected_spans(&pending, rate);
                    assert_eq!(
                        actual, expected,
                        "通知した区間がモデルと一致しない: rate={rate}"
                    );
                    pending.clear();
                }
                _ => {
                    // 初期化。取り出していない区間と補間の基準を捨てる
                    position.reset();
                    pending.clear();
                    model_stream = None;
                    model_end = None;
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}
