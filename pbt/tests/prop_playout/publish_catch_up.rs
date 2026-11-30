//! 配信側の音声の追いつきのプロパティテスト
//!
//! 任意の観測列に対して、「キューがはけて読み出しが健全になれば、必ず投入を再開する」こと
//! と、「捨てたフレームは符号化へ渡らない」ことを検証する。追いつきの間は投入しないため
//! 符号化の出力も返らない。集計がずれたまま残ると解除できず、音声が一切送られなくなる。
//!
//! 符号化の出力と投入の対応づけは、任意の長さ (ミリ秒で割り切れない長さ、長さの分から
//! ない出力、時間で捨てた区間を含む) の列に対して、仕様をそのまま書いたモデルと一致する
//! ことを検証する。

use std::cell::Cell;
use std::collections::VecDeque;

use pbt::common::test_runner;
use shiguredo_moqt::playout::publish_catch_up::{
    AudioPublishCatchUp, AudioPublishCatchUpChunk, AudioPublishCatchUpChunkResult,
    AudioPublishCatchUpCoveredRange, AudioPublishCatchUpFrame, AudioPublishCatchUpPolicy,
};

/// TIMESTAMP に足している補正 (マイクロ秒)
const APPLIED_OFFSET_US: i64 = 1_000_000;

/// 読み出しの遅れ `read_lag_ms` で 20 ms のフレームを読む
fn frame(now_ms: i64, timestamp_us: i64, read_lag_ms: i64) -> AudioPublishCatchUpFrame {
    AudioPublishCatchUpFrame {
        now_ms,
        timestamp_us,
        read_wall_clock_us: timestamp_us + APPLIED_OFFSET_US + read_lag_ms * 1_000,
        applied_offset_us: Some(APPLIED_OFFSET_US),
        duration_us: Some(20_000),
    }
}

/// 符号化の出力を返す (長さの分だけキューを消費する)
fn encode(catch_up: &mut AudioPublishCatchUp, timestamp_us: i64, duration_us: i64) {
    catch_up.record_encoded_chunk(AudioPublishCatchUpChunk {
        timestamp_us,
        duration_us: Some(duration_us),
    });
}

/// キューがはけて読み出しが健全になれば、必ず投入を再開すること
#[test]
fn the_catch_up_always_ends_when_the_queue_is_drained() -> noprop::TestResult {
    // 追いつきを始めた場合を通ったことを数える
    let catching_seen = Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut catch_up = AudioPublishCatchUp::new();
        let mut now_ms = 0i64;
        let steps = noprop::sample_usize_in(ctx, 1..=100);
        for _ in 0..steps {
            now_ms += 20;
            // 読み出しの遅れは健全な値・上限の前後・大きな遅れを混ぜる
            let read_lag_ms = noprop::sample_with_boundaries(
                ctx,
                &[0, 10, 60, 100, 500],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..=600) as i64,
            ) as i64;
            let timestamp_us = now_ms * 1_000;
            if catch_up.evaluate(frame(now_ms, timestamp_us, read_lag_ms)) {
                // 出力がすぐ返るかどうかを選ぶ (返らなければキューが伸びる)
                if noprop::sample_bool(ctx) {
                    encode(&mut catch_up, timestamp_us, 20_000);
                }
            } else {
                assert_eq!(
                    catch_up.snapshot().dropped_ms % 20,
                    0,
                    "捨てた長さは 20 ms の倍数であること"
                );
            }
        }
        let stats = catch_up.snapshot();
        if stats.catching_up {
            catching_seen.set(catching_seen.get() + 1);
        }

        // キューをはけさせ、読み出しを健全にする。追いつきの最中でも必ず再開する
        let pending_ms = stats.pending_ms;
        encode(&mut catch_up, 0, pending_ms * 1_000);
        now_ms += 20;
        assert!(
            catch_up.evaluate(frame(now_ms, now_ms * 1_000, 10)),
            "キューをはけさせて読み出しが健全になったら必ず再開すること: {stats:?}"
        );
        let stats = catch_up.snapshot();
        assert!(
            !stats.catching_up,
            "追いつきを終えること: pending_ms={} pending_frames={}",
            stats.pending_ms, stats.pending_frames
        );
        assert_eq!(stats.pending_ms, 20, "投入した 1 フレームだけが残ること");
        Ok(())
    })?;
    Ok(())
}

/// 出力が返らない記録を捨てるまでの時間 (ミリ秒)。公開されていないため値を写す
const PENDING_TIMEOUT_MS: i64 = 5_000;

/// 対応づけのモデルの、出力が返っていない投入 1 つ
#[derive(Debug, Clone, Copy)]
struct ModelFrame {
    /// 投入の TIMESTAMP
    timestamp_us: i64,
    /// 残りの先頭
    start_us: i64,
    /// 投入の終端
    end_us: i64,
    /// 残りの長さ
    remaining_us: i64,
    /// 読み出した時刻 (ミリ秒)
    read_at_ms: i64,
}

/// 符号化の出力と投入の対応づけのモデル
///
/// 出力は投入の順に返るため FIFO で先頭から消費する。時間で捨てた記録の長さは破棄区間と
/// して残し、後から届いた出力はまず破棄区間を覆う (対応なし)。破棄区間を越えた分だけ記録を
/// 消費する。長さの分からない出力は、破棄区間を覆っている間は直前に読んだフレームの長さ、
/// それ以外は先頭の記録の残り 1 つ分とみなす。長さ 0 の出力は記録を消費しない。
#[derive(Default)]
struct MappingModel {
    frames: VecDeque<ModelFrame>,
    pruned_us: i64,
    last_frame_us: i64,
}

impl MappingModel {
    /// フレームを読んで投入する (方針は `keep` のため捨てない)
    fn evaluate(&mut self, now_ms: i64, timestamp_us: i64, duration_us: Option<i64>) {
        if let Some(duration_us) = duration_us.filter(|duration_us| *duration_us > 0) {
            self.last_frame_us = duration_us;
        }
        // 出力が返らないまま期限を過ぎた記録は、残りの長さを破棄区間へ移す
        while self
            .frames
            .front()
            .is_some_and(|frame| frame.read_at_ms < now_ms - PENDING_TIMEOUT_MS)
        {
            let frame = self.frames.pop_front().expect("先頭の記録がある");
            self.pruned_us += frame.remaining_us;
        }
        self.frames.push_back(ModelFrame {
            timestamp_us,
            start_us: timestamp_us,
            end_us: timestamp_us + self.last_frame_us,
            remaining_us: self.last_frame_us,
            read_at_ms: now_ms,
        });
    }

    /// 記録の先頭から `length_us` を消費し、消費した範囲を返す
    fn consume(&mut self, length_us: i64) -> Option<AudioPublishCatchUpCoveredRange> {
        let start_us = self.frames.front()?.start_us;
        let mut end_us = start_us;
        let mut remain_us = length_us;
        while remain_us > 0 {
            let Some(frame) = self.frames.front_mut() else {
                break;
            };
            if frame.remaining_us <= remain_us {
                remain_us -= frame.remaining_us;
                end_us = frame.end_us;
                self.frames.pop_front();
            } else {
                frame.start_us += remain_us;
                frame.remaining_us -= remain_us;
                end_us = frame.start_us;
                remain_us = 0;
            }
        }
        Some(AudioPublishCatchUpCoveredRange { start_us, end_us })
    }

    /// 符号化の出力を記録したときに返るはずの結果
    fn record_encoded_chunk(&mut self, duration_us: Option<i64>) -> AudioPublishCatchUpChunkResult {
        let duration_us = duration_us.map(|duration_us| duration_us.max(0));
        if self.pruned_us > 0 {
            let chunk_us = duration_us.unwrap_or(self.last_frame_us);
            let from_pruned_us = chunk_us.min(self.pruned_us);
            self.pruned_us -= from_pruned_us;
            let covered = if chunk_us > from_pruned_us {
                self.consume(chunk_us - from_pruned_us)
            } else {
                None
            };
            return AudioPublishCatchUpChunkResult {
                timestamp_us: None,
                covered,
            };
        }
        let Some(first) = self.frames.front().copied() else {
            return AudioPublishCatchUpChunkResult {
                timestamp_us: None,
                covered: None,
            };
        };
        let covered = self.consume(duration_us.unwrap_or(first.remaining_us));
        AudioPublishCatchUpChunkResult {
            timestamp_us: Some(first.timestamp_us),
            covered,
        }
    }

    /// 配信のやり直し
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// 出力が返っていない長さの合計
    fn pending_us(&self) -> i64 {
        self.frames.iter().map(|frame| frame.remaining_us).sum()
    }
}

/// 任意の長さの投入と出力の列で、出力が覆う投入と消費した範囲がモデルと一致すること
///
/// フレームと出力の長さはミリ秒で割り切れない値を含む。時間で捨てた区間 (破棄区間) を
/// 覆う出力は対応なし (TIMESTAMP が `None`) になり、区間を越えた分だけ記録を消費する。
/// 区間を覆い終えた後の出力は元の記録に当たり、長さが実質 0 の記録は残らない。
#[test]
fn encoded_chunks_map_to_the_inputs_like_the_model() -> noprop::TestResult {
    // 到達を数える分岐
    let pruned_inside = Cell::new(0usize);
    let pruned_exact = Cell::new(0usize);
    let pruned_crossing = Cell::new(0usize);
    let pruned_unknown_length = Cell::new(0usize);
    let partial_consume = Cell::new(0usize);
    let multi_consume = Cell::new(0usize);
    let unknown_length = Cell::new(0usize);
    let zero_length = Cell::new(0usize);
    let no_record = Cell::new(0usize);
    let reset_with_pruned = Cell::new(0usize);
    let mut runner = test_runner()?;
    runner.run(512, |ctx| {
        let mut catch_up = AudioPublishCatchUp::with_policy(AudioPublishCatchUpPolicy::Keep);
        let mut model = MappingModel::default();
        let mut now_ms = 0i64;
        let mut timestamp_us = 0i64;
        let steps = noprop::sample_usize_in(ctx, 1..=40);
        for _ in 0..steps {
            match noprop::sample_weighted_index(ctx, &[5, 6, 1]) {
                0 => {
                    // 時刻は小さく進むか、期限を越えて進む (記録を破棄区間へ移す)
                    now_ms += noprop::sample_with_boundaries(
                        ctx,
                        &[0, PENDING_TIMEOUT_MS + 1],
                        noprop::Ratio::one_nth(4),
                        |ctx| noprop::sample_usize_in(ctx, 0..=30) as i64,
                    );
                    let duration_us = if noprop::sample_weighted_index(ctx, &[5, 1]) == 0 {
                        Some(sample_length_us(ctx))
                    } else {
                        None
                    };
                    assert!(
                        catch_up.evaluate(AudioPublishCatchUpFrame {
                            now_ms,
                            timestamp_us,
                            read_wall_clock_us: timestamp_us,
                            applied_offset_us: Some(0),
                            duration_us,
                        }),
                        "`keep` では捨てないこと"
                    );
                    model.evaluate(now_ms, timestamp_us, duration_us);
                    timestamp_us += model.last_frame_us;
                }
                1 => {
                    // 長さは任意の値に加えて、いまの状態の境目 (破棄区間をちょうど覆う長さ、
                    // 破棄区間と先頭の記録をちょうど覆う長さ) も選ぶ
                    let head_us = model.frames.front().map_or(0, |frame| frame.remaining_us);
                    let duration_us = match noprop::sample_weighted_index(ctx, &[6, 1, 1, 1, 1]) {
                        0 => Some(sample_length_us(ctx)),
                        1 => Some(0),
                        2 => None,
                        3 => Some(model.pruned_us),
                        _ => Some(model.pruned_us + head_us),
                    };
                    let pruned_before_us = model.pruned_us;
                    let frames_before = model.frames.len();
                    // 破棄区間を覆うときに充てる長さ (長さの分からない出力は直前のフレーム)
                    let chunk_us = duration_us.map_or(model.last_frame_us, |us| us.max(0));
                    let expected = model.record_encoded_chunk(duration_us);
                    let actual = catch_up.record_encoded_chunk(AudioPublishCatchUpChunk {
                        timestamp_us: 0,
                        duration_us,
                    });
                    assert_eq!(
                        actual, expected,
                        "出力が覆う投入と消費した範囲がモデルと一致しない: duration_us={duration_us:?}"
                    );
                    // 到達した分岐を数える
                    if pruned_before_us > 0 {
                        if chunk_us == pruned_before_us {
                            pruned_exact.set(pruned_exact.get() + 1);
                        } else if chunk_us < pruned_before_us {
                            pruned_inside.set(pruned_inside.get() + 1);
                        } else if expected.covered.is_some() {
                            pruned_crossing.set(pruned_crossing.get() + 1);
                        }
                        if duration_us.is_none() {
                            pruned_unknown_length.set(pruned_unknown_length.get() + 1);
                        }
                    } else if frames_before == 0 {
                        no_record.set(no_record.get() + 1);
                    } else {
                        let consumed = frames_before - model.frames.len();
                        if duration_us == Some(0) {
                            zero_length.set(zero_length.get() + 1);
                        } else if duration_us.is_none() {
                            unknown_length.set(unknown_length.get() + 1);
                        } else if consumed == 0 {
                            partial_consume.set(partial_consume.get() + 1);
                        } else if consumed > 1 {
                            multi_consume.set(multi_consume.get() + 1);
                        }
                    }
                }
                _ => {
                    if model.pruned_us > 0 {
                        reset_with_pruned.set(reset_with_pruned.get() + 1);
                    }
                    catch_up.reset();
                    model.reset();
                }
            }
            let stats = catch_up.snapshot();
            assert_eq!(
                stats.pending_frames,
                model.frames.len() as u64,
                "出力が返っていない記録の数がモデルと一致しない"
            );
            assert_eq!(
                stats.pending_ms,
                model.pending_us() / 1_000,
                "出力が返っていない長さがモデルと一致しない"
            );
        }
        Ok(())
    })?;
    for (seen, label) in [
        (&pruned_inside, "破棄区間の中に収まる出力"),
        (&pruned_exact, "破棄区間をちょうど覆う出力"),
        (&pruned_crossing, "破棄区間を越えて記録を消費する出力"),
        (&pruned_unknown_length, "破棄区間を覆う長さの分からない出力"),
        (&partial_consume, "記録を部分的に消費する出力"),
        (&multi_consume, "複数の記録を覆う出力"),
        (&unknown_length, "長さの分からない出力"),
        (&zero_length, "長さ 0 の出力"),
        (&no_record, "記録の無いときの出力"),
        (&reset_with_pruned, "破棄区間を残したままの reset"),
    ] {
        assert!(seen.get() > 0, "{label}を一度も検証していない\n{runner}");
    }
    Ok(())
}

/// フレームと出力の長さ (マイクロ秒) を選ぶ
///
/// ミリ秒で割り切れない長さ (1 µs、2.5 ms、1.024 ms など) と、20 ms / 60 ms の倍数を混ぜる。
fn sample_length_us(ctx: &mut noprop::TestCaseContext) -> i64 {
    noprop::sample_with_boundaries(
        ctx,
        &[1, 1_024, 2_500, 8_000, 10_000, 20_000, 39_998, 60_000],
        noprop::Ratio::one_nth(2),
        |ctx| noprop::sample_usize_in(ctx, 1..=40_000) as i64,
    )
}

/// 観測した回数が、符号化した回数と捨てた回数の和に一致すること
#[test]
fn every_frame_is_either_encoded_or_dropped() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let mut catch_up = AudioPublishCatchUp::new();
        let mut now_ms = 0i64;
        let mut encoded = 0u64;
        let steps = noprop::sample_usize_in(ctx, 1..=200);
        for _ in 0..steps {
            now_ms += 20;
            let timestamp_us = now_ms * 1_000;
            let read_lag_ms = noprop::sample_with_boundaries(
                ctx,
                &[0, 10, 60, 100, 500],
                noprop::Ratio::one_nth(4),
                |ctx| noprop::sample_usize_in(ctx, 0..=600) as i64,
            ) as i64;
            if catch_up.evaluate(frame(now_ms, timestamp_us, read_lag_ms)) {
                encoded += 1;
                // 出力が返るかどうかを選ぶ
                if noprop::sample_bool(ctx) {
                    encode(&mut catch_up, timestamp_us, 20_000);
                }
            }
        }
        let stats = catch_up.snapshot();
        assert_eq!(
            encoded + stats.dropped_frames,
            steps as u64,
            "すべてのフレームが符号化か棄却のどちらかであること: {stats:?}"
        );
        assert_eq!(
            stats.dropped_ms,
            stats.dropped_frames as i64 * 20,
            "捨てた長さが数と一致すること: {stats:?}"
        );
        Ok(())
    })?;
    Ok(())
}
