//! output_sync のプロパティベーステスト
//!
//! moqt-js の `src/playout/audioOutputSync.test.ts` / `audioOutputSync.prop.ts` の意図を、
//! 整数のサンプル番号とマイクロ秒で動く [`AudioOutputSync`] に対して固定する。
//!
//! - 任意の通知の列でも、未知の区間を補外せず、同一世代の媒体位置を後ろへ戻さず、補間は
//!   実音の直後に連続する場合だけ延ばす
//! - 描画の位置の記録 ([`AudioRenderPosition`]) から渡した通常の列では、描画した実音と補間の
//!   すべての位置で媒体時刻を引ける (四捨五入の誤差は 1 マイクロ秒の許容幅に収まる)
//! - 映像の選択目標の補正は、表示周期の半分と 20 ms の小さい方を超えず、音声の位置へ近づく
//!   方向にだけ動く

use core::num::NonZeroU32;

use pbt::common::test_runner;
use shiguredo_moqt::playout::output_sync::{
    AUDIO_OUTPUT_HISTORY_US, AudioOutputSync, VIDEO_SELECTION_MAX_CORRECTION_US,
    video_selection_target_us,
};
use shiguredo_moqt::playout::render_position::{
    AudioRenderMediaAnchor, AudioRenderPosition, AudioRenderPositionSource, AudioRenderedKind,
    AudioRenderedPositionSpan,
};

/// サンプル数をマイクロ秒へ四捨五入する (`floor(x + 0.5)`、実装とは別の式で求める)
fn frames_to_us(frames: i64, rate: i64) -> i64 {
    let numerator = 2 * i128::from(frames) * 1_000_000 + i128::from(rate);
    i64::try_from(numerator.div_euclid(2 * i128::from(rate)))
        .expect("テストの範囲では i64 に収まる")
}

/// 保持する長さ (出力のサンプル数)。250 ms をサンプル数へ切り上げる
fn history_frames(rate: i64) -> i64 {
    (AUDIO_OUTPUT_HISTORY_US * rate + 999_999) / 1_000_000
}

/// `min..=max` の i64 を作る
fn sample_i64_in(ctx: &mut noprop::TestCaseContext, min: i64, max: i64) -> i64 {
    min + noprop::sample_u64_in(ctx, 0..=(max - min) as u64) as i64
}

/// 位置の範囲 `frames` を引いて、補外しない・戻さない・補間は実音の続きだけ、を確かめる
///
/// `candidates` は現在の世代で取り込まれ得る通知である。`trimmed` が真なら、履歴の長さや
/// 件数で古い区間を捨てた可能性があるため、補間の連続性を確かめない。
fn check_positions(
    sync: &AudioOutputSync,
    epoch: u64,
    candidates: &[AudioRenderedPositionSpan],
    frames: core::ops::Range<i64>,
    trimmed: bool,
    rate: i64,
) {
    let us_per_frame_floor = 1_000_000 / rate;
    let us_per_frame_ceil = (1_000_000 + rate - 1) / rate;
    let mut last_found: Option<(i64, i64)> = None;
    for frame in frames {
        assert_eq!(
            sync.position_at(frame, epoch + 10),
            None,
            "別の世代で位置を引けた: frame={frame}"
        );
        let Some(position) = sync.position_at(frame, epoch) else {
            continue;
        };
        // 補外しない: 現在の世代の通知のどれかに含まれ、その区間から延ばした媒体時刻と一致する
        assert!(
            candidates.iter().any(|span| {
                span.first_frame <= frame
                    && frame < span.end_frame
                    && span.kind == position.kind
                    && (span.timestamp_us + frames_to_us(frame - span.first_frame, rate)
                        - position.timestamp_us)
                        .abs()
                        <= 1
            }),
            "通知の区間に無い位置を引けた: frame={frame} position={position:?}"
        );
        // 媒体位置を戻さない (間に引けない位置があっても)
        if let Some((last_frame, last_us)) = last_found {
            assert!(
                position.timestamp_us >= last_us,
                "媒体位置が戻った: frame={last_frame}->{frame} {last_us}->{}",
                position.timestamp_us
            );
        }
        if position.kind == AudioRenderedKind::Concealed && !trimmed {
            // 補間は 1 つ前の位置から連続して延ばしたものだけ。帰納的に、連続した列の先頭は
            // 実音である
            let previous = sync.position_at(frame - 1, epoch);
            let Some(previous) = previous else {
                panic!("連続する列の先頭が補間になった: frame={frame}");
            };
            let step_us = position.timestamp_us - previous.timestamp_us;
            assert!(
                (us_per_frame_floor - 1..=us_per_frame_ceil + 1).contains(&step_us),
                "補間の媒体時刻が連続しない: frame={frame} step={step_us}"
            );
        }
        last_found = Some((frame, position.timestamp_us));
    }
}

/// 任意の通知の列で、未知の区間を補外せず、媒体位置を戻さず、補間を実音の続きに限ること
///
/// 通知は、出力の位置が戻る区間、空の区間、別の世代の区間、媒体時刻が前後に跳ぶ区間、
/// 連続しない補間を含む。出力時計の取り直し ([`AudioOutputSync::clear`]) と世代の切り替えも
/// 混ぜる。各操作の後に直近の位置を、最後に現在の世代の通知の範囲の全位置を引いて、次を
/// 確かめる。
///
/// - 引けた位置は、現在の世代で、取り直した位置より後から始まる通知の区間のどれかに含まれ、
///   種類が一致し、媒体時刻はその区間から延ばした値と 1 マイクロ秒以内で一致する
///   (補外しない、古い世代や取り直す前の通知を使わない)
/// - 引けた位置を出力の位置の順に並べると、媒体時刻は戻らない (同一世代の媒体位置を
///   後ろへ戻さない)
/// - 補間の位置は、1 つ前の位置も引けて、媒体時刻の差が 1 サンプル分 (丸めを含む) である。
///   出力の位置で連続した列の先頭は必ず実音になるため、補間は実音から連続して延ばしたもの
///   だけになる。履歴の長さや件数で古い区間を捨てた場合は、この性質を確かめない
/// - 別の世代を指定すると引けない
#[test]
fn positions_never_extrapolate_or_go_backward() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let rate = noprop::sample_choice(ctx, &[16_000i64, 44_100, 48_000, 96_000]);
        let sample_rate = NonZeroU32::new(rate as u32).expect("0 ではないレート");
        let mut sync = AudioOutputSync::new(sample_rate);

        // モデル: 保持している世代と、その世代で取り込まれ得る通知
        let mut model_epoch: Option<u64> = None;
        let mut first_usable_frame = 0i64;
        let mut candidates: Vec<AudioRenderedPositionSpan> = Vec::new();
        let mut frame_cursor = sample_i64_in(ctx, 0, 2_000);
        let mut media_cursor = 1_000_000_000i64;
        let mut current_epoch = 1u64;

        for _ in 0..noprop::sample_usize_in(ctx, 1..=12) {
            if noprop::sample_usize_in(ctx, 0..=7) == 0 {
                // 出力時計の取り直し
                let frame = frame_cursor + sample_i64_in(ctx, -300, 300);
                sync.clear(frame);
                first_usable_frame = first_usable_frame.max(frame);
                model_epoch = None;
                candidates.clear();
            } else {
                if noprop::sample_usize_in(ctx, 0..=7) == 0 {
                    current_epoch = noprop::sample_u64_in(ctx, 1..=3);
                }
                let mut spans = Vec::new();
                let mut previous: Option<AudioRenderedPositionSpan> = None;
                for _ in 0..noprop::sample_usize_in(ctx, 1..=4) {
                    let first_frame = frame_cursor + sample_i64_in(ctx, -60, 120);
                    let length = sample_i64_in(ctx, -2, 150);
                    let end_frame = first_frame + length;
                    let kind = if noprop::sample_bool(ctx) {
                        AudioRenderedKind::Real
                    } else {
                        AudioRenderedKind::Concealed
                    };
                    // 媒体時刻は、直前の区間から連続させる場合と、前後へ跳ぶ場合を混ぜる
                    let timestamp_us = match (previous, noprop::sample_usize_in(ctx, 0..=2)) {
                        (Some(previous), 0) => {
                            previous.timestamp_us
                                + frames_to_us(first_frame - previous.first_frame, rate)
                                + sample_i64_in(ctx, -2, 2)
                        }
                        _ => media_cursor + sample_i64_in(ctx, -30_000, 30_000),
                    };
                    let epoch = if noprop::sample_usize_in(ctx, 0..=7) == 0 {
                        current_epoch + 1
                    } else {
                        current_epoch
                    };
                    let span = AudioRenderedPositionSpan {
                        epoch,
                        first_frame,
                        end_frame,
                        timestamp_us,
                        kind,
                    };
                    spans.push(span);
                    previous = Some(span);
                    frame_cursor = frame_cursor.max(end_frame);
                    media_cursor = media_cursor.max(timestamp_us);
                }
                sync.record(&spans, current_epoch);
                if model_epoch != Some(current_epoch) {
                    model_epoch = Some(current_epoch);
                    candidates.clear();
                }
                candidates.extend(spans.iter().copied().filter(|span| {
                    span.epoch == current_epoch && span.first_frame >= first_usable_frame
                }));
            }

            let Some(epoch) = model_epoch else {
                // 取り直した後は、どの世代でも引けない
                for frame in frame_cursor - 500..frame_cursor + 10 {
                    assert_eq!(
                        sync.position_at(frame, current_epoch),
                        None,
                        "取り直した後に位置を引けた: frame={frame}"
                    );
                }
                continue;
            };
            let trimmed = candidates.len() > 256
                || candidates
                    .iter()
                    .any(|span| span.end_frame <= frame_cursor - history_frames(rate));
            check_positions(
                &sync,
                epoch,
                &candidates,
                frame_cursor - 600..frame_cursor + 10,
                trimmed,
                rate,
            );
        }
        // 最後に、現在の世代の通知の範囲をすべて確かめる
        if let Some(epoch) = model_epoch
            && let Some(first) = candidates.iter().map(|span| span.first_frame).min()
        {
            let trimmed = candidates.len() > 256
                || candidates
                    .iter()
                    .any(|span| span.end_frame <= frame_cursor - history_frames(rate));
            check_positions(
                &sync,
                epoch,
                &candidates,
                first - 10..frame_cursor + 10,
                trimmed,
                rate,
            );
        }
        Ok(())
    })?;
    Ok(())
}

/// 描画の位置の記録から渡した通常の列では、描画した実音と補間のすべての位置を引けること
///
/// FIFO の出力へ積む順に、実音 (20 ms の倍数)、補間、媒体時刻を持たない描画、出力の位置の
/// 飛びを並べ、任意の長さに分けて [`AudioRenderPosition`] へ記録する。任意の時点で区間を
/// 取り出して [`AudioOutputSync`] へ渡す。実音の媒体時刻は、直前に引ける位置の終端の媒体時刻
/// 以上にする (前へ進む列)。保持する長さを超えない範囲で、次を確かめる。
///
/// - 実音の位置は実音として、その音の基準から求めた媒体時刻で引ける
/// - 実音の直後に連続する補間の位置は補間として、直前の実音の基準から延ばした媒体時刻で引ける
/// - 媒体時刻を持たない描画、その後の補間、位置が飛んだ後の補間、描画していない位置は引けない
///
/// 媒体時刻は、区間の先頭と区間の中で 2 回四捨五入するため、1 マイクロ秒の誤差を許す。
#[test]
fn rendered_positions_are_found_for_forward_streams() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let rate = noprop::sample_choice(ctx, &[8_000i64, 16_000, 44_100, 48_000]);
        let sample_rate = NonZeroU32::new(rate as u32).expect("0 ではないレート");
        let epoch = 7u64;
        let block_frames = rate / 50;
        let mut position = AudioRenderPosition::new(sample_rate);
        let mut sync = AudioOutputSync::new(sample_rate);

        let start_frame = sample_i64_in(ctx, 0, 1_000);
        let limit_frame = start_frame + history_frames(rate) - 1;
        let mut cursor = start_frame;
        // 各位置で引けるべき媒体位置
        let mut expected: Vec<Option<(AudioRenderedKind, i64)>> = Vec::new();
        // 補間を延ばす基準と、直前の描画の終端
        let mut anchor: Option<AudioRenderMediaAnchor> = None;
        let mut anchored_end: Option<i64> = None;
        // 直前に引ける位置の終端の媒体時刻 (次の実音はこれ以上にする)
        let mut media_floor_us = 1_790_000_000_000_000i64;
        let quantum = sample_i64_in(ctx, 128, 1_024);

        loop {
            let segment = noprop::sample_weighted_index(ctx, &[4, 2, 1, 1]);
            let length = match segment {
                0 => block_frames * sample_i64_in(ctx, 1, 3),
                1 => sample_i64_in(ctx, 1, rate / 10),
                2 => sample_i64_in(ctx, 1, rate / 20),
                _ => sample_i64_in(ctx, 1, 100),
            };
            if cursor + length > limit_frame {
                break;
            }
            let first_frame = cursor;
            let end_frame = cursor + length;
            let source = match segment {
                0 => {
                    let timestamp_us = if noprop::sample_bool(ctx) {
                        media_floor_us
                    } else {
                        media_floor_us + sample_i64_in(ctx, 0, 50_000)
                    };
                    let real = AudioRenderMediaAnchor {
                        epoch,
                        frame: first_frame,
                        timestamp_us,
                    };
                    anchor = Some(real);
                    AudioRenderPositionSource::Real(real)
                }
                1 => {
                    if anchored_end != Some(first_frame) {
                        anchor = None;
                    }
                    AudioRenderPositionSource::Concealed
                }
                2 => {
                    anchor = None;
                    AudioRenderPositionSource::Unknown
                }
                _ => {
                    // 出力の位置が飛ぶ (描画しない)
                    anchor = None;
                    expected.extend((first_frame..end_frame).map(|_| None));
                    cursor = end_frame;
                    continue;
                }
            };
            let kind = match source {
                AudioRenderPositionSource::Concealed => AudioRenderedKind::Concealed,
                _ => AudioRenderedKind::Real,
            };
            for frame in first_frame..end_frame {
                expected.push(anchor.map(|anchor| {
                    (
                        kind,
                        anchor.timestamp_us + frames_to_us(frame - anchor.frame, rate),
                    )
                }));
            }
            if let Some(anchor) = anchor {
                anchored_end = Some(end_frame);
                media_floor_us = anchor.timestamp_us + frames_to_us(end_frame - anchor.frame, rate);
            } else {
                anchored_end = None;
            }

            // 描画の量子ごとに分けて記録し、任意の時点で取り出して渡す
            let mut frame = first_frame;
            while frame < end_frame {
                let piece_end = ((frame / quantum + 1) * quantum).min(end_frame);
                position.record(source, frame, piece_end);
                if noprop::sample_usize_in(ctx, 0..=7) == 0 {
                    sync.record(&position.take_positions(), epoch);
                }
                frame = piece_end;
            }
            cursor = end_frame;
        }
        sync.record(&position.take_positions(), epoch);

        for (offset, expected) in expected.iter().enumerate() {
            let frame = start_frame + offset as i64;
            let actual = sync.position_at(frame, epoch);
            match (expected, actual) {
                (None, None) => {}
                (Some((kind, timestamp_us)), Some(actual)) => {
                    assert_eq!(actual.kind, *kind, "種類が違う: frame={frame}");
                    assert!(
                        (actual.timestamp_us - timestamp_us).abs() <= 1,
                        "媒体時刻が 1 マイクロ秒を超えてずれた: frame={frame} actual={} expected={timestamp_us}",
                        actual.timestamp_us
                    );
                }
                _ => panic!(
                    "引ける位置がモデルと違う: rate={rate} frame={frame} expected={expected:?} actual={actual:?}"
                ),
            }
        }
        assert_eq!(
            sync.position_at(cursor, epoch),
            None,
            "描画していない未来の位置を引けた"
        );
        Ok(())
    })?;
    Ok(())
}

/// 選択目標の補正は範囲内で、音声の位置へ近づく方向にだけ動くこと
///
/// moqt-js の `audioOutputSync.prop.ts` の補正の性質に対応する。補正量は
/// `min(表示周期の半分, 20 ms)` を超えず、音声の位置が無ければ 0 である。音声の位置があれば、
/// 補正後の目標は補正前より音声の位置へ近く、音声の位置を越えない。差が上限以内なら音声の
/// 位置そのものになる。
#[test]
fn selection_correction_is_bounded_and_moves_toward_the_audio() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(512, |ctx| {
        let base_us = sample_i64_in(ctx, -10_000, 110_000) + 1_790_000_000_000_000;
        let audio_delta_us = if noprop::sample_bool(ctx) {
            Some(sample_i64_in(ctx, -100_000, 100_000))
        } else {
            None
        };
        // 0 以下の表示周期も含める (補正しない)
        let refresh_us = sample_i64_in(ctx, -1_000, 67_000);
        let target_us = video_selection_target_us(
            base_us,
            audio_delta_us.map(|delta_us| base_us + delta_us),
            refresh_us,
        );
        let correction_us = target_us - base_us;
        let limit_us = (refresh_us / 2).clamp(0, VIDEO_SELECTION_MAX_CORRECTION_US);
        assert!(
            correction_us.abs() <= limit_us,
            "補正が上限を超えた: correction={correction_us} refresh={refresh_us}"
        );
        match audio_delta_us {
            None => assert_eq!(correction_us, 0, "音声の位置が無ければ補正しないこと"),
            Some(delta_us) => {
                assert!(
                    correction_us.abs() <= delta_us.abs()
                        && correction_us.signum() * delta_us.signum() >= 0,
                    "音声の位置を越える、または逆へ補正した: correction={correction_us} delta={delta_us}"
                );
                if delta_us.abs() <= limit_us {
                    assert_eq!(correction_us, delta_us, "上限以内なら音声の位置へ合わせること");
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}
