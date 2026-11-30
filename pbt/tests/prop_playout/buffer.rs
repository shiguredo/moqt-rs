//! 表示時刻に合わせてフレームを選ぶキューのプロパティテスト
//!
//! moqt-js の `src/playout/buffer.prop.ts` の意図を、マイクロ秒の整数で動く
//! [`PlayoutBuffer`] に対して固定する。任意の到着列と選択の列に対して、次の性質を確かめる。
//!
//! - フレームを並べ替えない (描く・捨てる順は積んだ順であり、各フレームは 1 回だけ出る)。
//!   時刻なしのフレームが混ざっても変わらない
//! - 描くフレームは補正前の目標表示時刻から遅れてよい上限以内で、同期補正後の選択目標から
//!   許容幅より未来ではなく、補正前の目標表示時刻から許容幅を超えて遅れたときだけ
//!   `draw_late` が真になる
//! - 同期補正後の選択目標が何であっても、期限内の候補のうち選択目標に最も近いフレームを
//!   描き、それより前のフレームと期限切れのフレームだけを捨てる (moqt-js の
//!   `audioOutputSync.prop.ts` の映像選択の性質)
//! - 揺らぎの p95 が最大の到着列でも、表示間隔が半分にならない

use pbt::common::test_runner;
use shiguredo_moqt::playout::buffer::{MAX_PRESENTATION_LAG_US, PlayoutBuffer};
use shiguredo_moqt::playout::timeline::{PlayoutTimeline, TimelineConfig, Track};

/// テストで使うキューの上限 (TimelineConfig の既定値)
fn max_queued_frames() -> usize {
    TimelineConfig::default().video_queue_limit
}

/// 送信側の壁時計 (Unix epoch マイクロ秒)。メディア時刻 0 のフレームの TIMESTAMP にする
const EPOCH_US: i64 = 1_790_263_445_000_000;

/// 受信側の観測の原点。メディア時刻 0 のフレームが揺らぎ無しで復号の出力へ出る時刻
const LOCAL_ORIGIN_US: i64 = 1_000_000;

/// 30 fps のフレーム間隔 (マイクロ秒)
const FRAME_US: i64 = 1_000_000 / 30;

/// メディア時刻 (マイクロ秒) のフレームの TIMESTAMP (Unix epoch マイクロ秒)
fn timestamp_of(media_us: i64) -> i64 {
    EPOCH_US + media_us
}

/// 同期補正後の選択目標を作る
///
/// 補正しない場合 (補正前の目標と同じ) を混ぜ、補正の上限 (20 ms) を超える目標も含める。
/// 選択の性質は選択目標の値によらず成り立つためである。
fn sample_selection_target_us(ctx: &mut noprop::TestCaseContext, target_us: i64) -> i64 {
    if noprop::sample_bool(ctx) {
        return target_us;
    }
    target_us + noprop::sample_usize_in(ctx, 0..=80_000) as i64 - 40_000
}

/// 任意の操作の列で、描く・捨てる順が積んだ順のままであり、各フレームが 1 回だけ出ること
#[test]
fn selection_conserves_frames_and_keeps_order() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        // 壁時計の TIMESTAMP を持つ場合、持たない場合、フレームごとに混ざる場合を試す
        // (0: すべて持つ、1: すべて持たない、2: 混ざる)
        let timestamp_mode = noprop::sample_usize_in(ctx, 0..=2);
        let mut timeline = PlayoutTimeline::new();
        let max_queued_frames = noprop::sample_usize_in(ctx, 1..=max_queued_frames());
        let mut buffer = PlayoutBuffer::new(max_queued_frames, Track::Video);
        let mut removed: Vec<u64> = Vec::new();
        let mut enqueued = 0u64;
        let mut local_us = LOCAL_ORIGIN_US;
        let mut media_us = 0i64;
        for _ in 0..noprop::sample_usize_in(ctx, 1..=80) {
            let enqueue = noprop::sample_bool(ctx);
            if enqueue {
                media_us += FRAME_US;
                // 復号の出力の時刻は前のフレームより早くならない
                local_us = (local_us + FRAME_US).max(LOCAL_ORIGIN_US + media_us);
                let with_timestamp = match timestamp_mode {
                    0 => true,
                    1 => false,
                    _ => noprop::sample_bool(ctx),
                };
                if with_timestamp {
                    timeline.observe(Track::Video, EPOCH_US + local_us, timestamp_of(media_us));
                    removed.extend(buffer.enqueue(
                        enqueued,
                        Some(timestamp_of(media_us)),
                        &timeline,
                    ));
                } else {
                    removed.extend(buffer.enqueue(enqueued, None, &timeline));
                }
                enqueued += 1;
                assert!(
                    buffer.len() <= max_queued_frames,
                    "キューの上限を超えた: len={} max={max_queued_frames}",
                    buffer.len()
                );
            } else {
                local_us += noprop::sample_usize_in(ctx, 0..=200_000) as i64;
                let target_us = EPOCH_US + local_us;
                // 負の値は呼び出し側の誤りである (debug ビルドでは debug_assert! で停止する)
                // ため、ここでは非負の値だけを使う
                let tolerance_us = noprop::sample_usize_in(ctx, 0..=FRAME_US as usize) as i64;
                let max_late_us =
                    noprop::sample_usize_in(ctx, 0..=MAX_PRESENTATION_LAG_US as usize) as i64;
                let selection_target_us = sample_selection_target_us(ctx, target_us);
                let selection = buffer.select_nearest(
                    target_us,
                    tolerance_us,
                    max_late_us,
                    selection_target_us,
                    &timeline,
                );
                removed.extend(selection.dropped);
                if let Some(draw) = selection.draw {
                    removed.push(draw);
                }
            }
        }
        removed.extend(buffer.clear());
        assert_eq!(
            removed,
            (0..enqueued).collect::<Vec<u64>>(),
            "描く・捨てる順が積んだ順のままではない"
        );
        Ok(())
    })?;
    Ok(())
}

/// 描くフレームは補正前の目標表示時刻から遅れてよい上限以内で、選択目標から許容幅より
/// 未来ではなく、補正前の目標表示時刻から許容幅を超えて遅れたときだけ `draw_late` が真に
/// なること
#[test]
fn drawn_frames_stay_within_the_tolerance_or_the_lag_limit() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let mut timeline = PlayoutTimeline::new();
        let mut buffer = PlayoutBuffer::new(max_queued_frames(), Track::Video);
        let mut enqueued = 0u64;
        let mut local_us = LOCAL_ORIGIN_US;
        for _ in 0..noprop::sample_usize_in(ctx, 1..=60) {
            let enqueue = noprop::sample_bool(ctx);
            if enqueue {
                let media_us = enqueued as i64 * FRAME_US;
                // 到着の揺らぎ (§0〜40 ms) を混ぜる。基準の取り直しは起こさない
                let jitter_us = noprop::sample_usize_in(ctx, 0..=40_000) as i64;
                local_us = (local_us + FRAME_US).max(LOCAL_ORIGIN_US + media_us + jitter_us);
                timeline.observe(Track::Video, EPOCH_US + local_us, timestamp_of(media_us));
                buffer.enqueue(
                    local_us - LOCAL_ORIGIN_US,
                    Some(timestamp_of(media_us)),
                    &timeline,
                );
                enqueued += 1;
            } else {
                local_us += noprop::sample_usize_in(ctx, 0..=200_000) as i64;
                let target_us = EPOCH_US + local_us;
                let tolerance_us = noprop::sample_usize_in(ctx, 0..=FRAME_US as usize) as i64;
                let max_late_us =
                    noprop::sample_usize_in(ctx, 0..=MAX_PRESENTATION_LAG_US as usize) as i64;
                let selection_target_us = sample_selection_target_us(ctx, target_us);
                let selection = buffer.select_nearest(
                    target_us,
                    tolerance_us,
                    max_late_us,
                    selection_target_us,
                    &timeline,
                );
                if let Some(presentation_us) = selection.draw_presentation_us {
                    // 逃げ道でも、補正前の目標から遅れてよい上限より古いフレームは描かない
                    // (同期補正で期限は変わらない)
                    assert!(
                        presentation_us >= target_us.saturating_sub(max_late_us),
                        "遅れてよい上限より古いフレームを描いた: presentation={presentation_us} target={target_us} max_late={max_late_us}"
                    );
                    // 選択目標から許容幅より未来のフレームは描かない
                    assert!(
                        presentation_us <= selection_target_us.saturating_add(tolerance_us),
                        "選択目標から許容幅より未来のフレームを描いた: presentation={presentation_us} selection={selection_target_us} tolerance={tolerance_us}"
                    );
                    // 遅れたかどうかは補正前の目標で決まる
                    assert_eq!(
                        selection.draw_late,
                        presentation_us < target_us.saturating_sub(tolerance_us),
                        "遅れたかどうかが補正前の目標との関係と一致しない: presentation={presentation_us} target={target_us} tolerance={tolerance_us}"
                    );
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// 揺らぎの p95 が最大の到着列でも、表示間隔が半分にならず、フレームを捨てないこと
///
/// moqt-js の `buffer.prop.ts` の「p95 が最大の揺らぎでも表示間隔が半分にならない」に
/// 対応する。3 枚に 1 枚が遅れて届き、復号の出力もその分だけ後ろへずれた到着列を作り、
/// 1 ms ごとの選択で表示周期ごとに 1 枚ずつ選ばれることを確かめる。
#[test]
fn jittery_arrivals_do_not_halve_the_presentation_interval() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(16, |ctx| {
        let jitter_us = noprop::sample_usize_in(ctx, 5_000..=150_000) as i64;
        let frames = noprop::sample_usize_in(ctx, 100..=160) as i64;
        let mut timeline = PlayoutTimeline::new();
        let mut buffer = PlayoutBuffer::new(frames as usize, Track::Video);
        // 3 枚に 1 枚が `jitter_us` 遅れて届く。復号は順に行うため、遅れは 1 フレームずつ
        // 解消される (moqt-js の buffer.test.ts と同じ到着列の作り方)
        let mut arrivals: Vec<(i64, i64)> = Vec::new();
        let mut delayed_us = 0i64;
        for index in 0..frames {
            delayed_us = (delayed_us - FRAME_US).max(if index % 3 == 2 { jitter_us } else { 0 });
            arrivals.push((
                LOCAL_ORIGIN_US + index * FRAME_US + delayed_us,
                index * FRAME_US,
            ));
        }
        let mut draws: Vec<(i64, i64)> = Vec::new();
        let mut dropped_after_warmup = 0usize;
        let mut next = 0usize;
        let mut tick_us = 0i64;
        let end_us = frames * FRAME_US + 100_000;
        while tick_us < end_us {
            while next < arrivals.len() && arrivals[next].0 - LOCAL_ORIGIN_US <= tick_us {
                let (local_us, media_us) = arrivals[next];
                timeline.observe(Track::Video, EPOCH_US + local_us, timestamp_of(media_us));
                buffer.enqueue(next as i64, Some(timestamp_of(media_us)), &timeline);
                next += 1;
            }
            let selection = buffer.select_nearest(
                EPOCH_US + tick_us,
                FRAME_US / 4,
                MAX_PRESENTATION_LAG_US,
                EPOCH_US + tick_us,
                &timeline,
            );
            if next >= 30 && !selection.dropped.is_empty() {
                dropped_after_warmup += selection.dropped.len();
            }
            if let Some(draw) = selection.draw
                && draw >= 30
            {
                draws.push((draw, tick_us));
            }
            tick_us += 1_000;
        }
        assert!(
            draws.len() > 30,
            "選択の列が短すぎる: draws={}",
            draws.len()
        );
        for pair in draws.windows(2) {
            assert_eq!(
                pair[1].0 - pair[0].0,
                1,
                "表示の順序が飛んだ: {:?} -> {:?}",
                pair[0],
                pair[1]
            );
            let interval_us = pair[1].1 - pair[0].1;
            // 選択の刻みは 1 ms で、許容幅 (frameMs / 4) の分だけ前後し得る
            assert!(
                interval_us >= FRAME_US - 9_000,
                "表示間隔が半分になった: interval_us={interval_us}"
            );
            assert!(
                interval_us <= FRAME_US + 9_000,
                "表示間隔が 1 フレームを超えた: interval_us={interval_us}"
            );
        }
        assert_eq!(
            dropped_after_warmup, 0,
            "揺らぎの定常状態でフレームを捨てた"
        );
        // 揺らぎは µs に丸めた TIMESTAMP の差から求めるため、1 ms の丸めを許す
        let playout_delay_us = buffer.playout_delay_us(&timeline).unwrap_or(-1);
        assert!(
            (playout_delay_us - jitter_us).saturating_abs() <= 1_000,
            "再生遅延が揺らぎと一致しない: {playout_delay_us} jitter={jitter_us}"
        );
        Ok(())
    })?;
    Ok(())
}

/// 同期補正後の選択目標が何であっても、期限内の候補のうち選択目標に最も近いフレームを描くこと
///
/// moqt-js の `audioOutputSync.prop.ts` の「映像選択は許容した候補の中で距離を最小にする」に
/// 対応する。候補は、補正前の目標表示時刻から遅れてよい上限以内 (破棄の期限) で、選択目標から
/// 許容幅より未来ではないフレームである。候補を独立に並べて、選択目標との距離が最小で、同じ
/// 距離なら先に積んだものを期待値にする。キューは媒体時刻の順で、同じ時刻も許す。
///
/// 捨てるフレームは、描いたフレームより前のフレームすべて (描かなければ期限切れのフレーム
/// だけ) であることも確かめる。映像を遅らせる補正でも期限切れのフレームは戻らず、早める
/// 補正でも期限内のフレームを早く捨てないこと (moqt-js の buffer.test.ts の
/// 「音声に合わせる選択目標は映像の破棄期限を変えない」) を含む。
#[test]
fn selection_picks_the_candidate_nearest_to_the_selection_target() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(512, |ctx| {
        let mut timeline = PlayoutTimeline::new();
        timeline.observe(Track::Video, EPOCH_US + LOCAL_ORIGIN_US, timestamp_of(0));
        let mut buffer = PlayoutBuffer::new(max_queued_frames(), Track::Video);
        let count = noprop::sample_usize_in(ctx, 1..=max_queued_frames());
        let mut media_times: Vec<i64> = (0..count)
            .map(|_| noprop::sample_usize_in(ctx, 0..=100_000) as i64)
            .collect();
        media_times.sort_unstable();
        let mut presentations = Vec::new();
        for (index, media_us) in media_times.iter().enumerate() {
            buffer.enqueue(index, Some(timestamp_of(*media_us)), &timeline);
            presentations.push(
                buffer
                    .presentation_time_us(Some(timestamp_of(*media_us)), &timeline)
                    .expect("観測済みのトラックの表示時刻が決まる"),
            );
        }
        let origin_us = presentations[0] - media_times[0];
        // 補正前の目標、選択目標、許容幅、遅れてよい上限を独立に選ぶ
        let target_us = origin_us + noprop::sample_usize_in(ctx, 0..=120_000) as i64 - 10_000;
        let selection_target_us = sample_selection_target_us(ctx, target_us);
        let tolerance_us = noprop::sample_usize_in(ctx, 0..=34_000) as i64;
        let max_late_us = noprop::sample_usize_in(ctx, 0..=67_000) as i64;

        let expected = presentations
            .iter()
            .enumerate()
            .filter(|(_, presentation_us)| {
                target_us - max_late_us <= **presentation_us
                    && **presentation_us <= selection_target_us + tolerance_us
            })
            .min_by_key(|(index, presentation_us)| {
                ((**presentation_us - selection_target_us).abs(), *index)
            })
            .map(|(index, _)| index);
        let selection = buffer.select_nearest(
            target_us,
            tolerance_us,
            max_late_us,
            selection_target_us,
            &timeline,
        );
        assert_eq!(
            selection.draw, expected,
            "選択目標に最も近い候補を描かなかった: target={target_us} selection={selection_target_us} tolerance={tolerance_us} max_late={max_late_us} presentations={presentations:?}"
        );
        let expected_dropped: Vec<usize> = match expected {
            Some(index) => (0..index).collect(),
            None => (0..count)
                .filter(|index| presentations[*index] < target_us - max_late_us)
                .collect(),
        };
        assert_eq!(
            selection.dropped, expected_dropped,
            "捨てるフレームが期限と選んだ位置から決まらない: target={target_us} selection={selection_target_us} max_late={max_late_us} presentations={presentations:?}"
        );
        if let Some(index) = expected {
            assert_eq!(selection.draw_presentation_us, Some(presentations[index]));
            assert_eq!(
                selection.draw_late,
                presentations[index] < target_us - tolerance_us,
                "遅れたかどうかは補正前の目標で決まること"
            );
        }
        Ok(())
    })?;
    Ok(())
}
