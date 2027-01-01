//! moq-sub バイナリ (main.rs) の単体テスト

use shiguredo_moqt::playout::expansion;

use super::*;

/// 再生ウィンドウのタイトルに購読中の namespace が出ること
///
/// タイトルに固定の名前を出すと、どの namespace を購読しているか分からなくなる。
#[test]
fn player_window_title_includes_namespace() {
    assert_eq!(
        player_window_title("moq-example"),
        "moq-example - MOQT Subscriber",
        "指定した namespace がそのままタイトルへ出ること"
    );
    assert_eq!(
        player_window_title("example.2ecom"),
        "example.2ecom - MOQT Subscriber",
        "エスケープを含む §8.8 表現でもそのままタイトルへ出ること"
    );
}

/// 描画会計のテストで使う時刻付きの表示予定を作る
fn video_presentation(timestamp_us: i64) -> TimedVideoPresentation {
    TimedVideoPresentation {
        timestamp_us,
        planned_us: timestamp_us + 50_000,
        generation: 0,
    }
}

/// 描画差分 1 で、先頭のフレームの TIMESTAMP と投入からの遅れが返ること
#[test]
fn video_accounting_returns_the_rendered_frame_and_its_delay() {
    let mut accounting = VideoPlayoutAccounting::default();
    // プレイヤーを作った直後 (実績 0) を基準にする
    accounting.reset_for_player(5, 0, 0, 0);
    // 2 枚投入し、先頭の 1 枚が 10 ms 後に描画された
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    let observation = accounting.observe(1, 0, 10_000);
    let rendered: Vec<(Option<i64>, u64)> = observation
        .rendered
        .iter()
        .map(|frame| {
            (
                frame.presentation.map(|p| p.timestamp_us),
                frame.enqueue_delay_us,
            )
        })
        .collect();
    assert_eq!(
        rendered,
        vec![(Some(1_000), 10_000)],
        "描画された先頭フレームの TIMESTAMP と、投入から描画までの遅れが返ること"
    );
    assert!(
        !observation.stalled,
        "描画が進んでいるため停止と判定しないこと"
    );
    assert_eq!(
        accounting.rendered_total(),
        1,
        "描画数の累計に観測した分を足すこと"
    );
}

/// 破棄差分で FIFO の先頭が取り除かれ、描画として返らないこと
#[test]
fn video_accounting_removes_the_dropped_frame() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    // 先頭の 1 枚が破棄された。破棄されたフレームは描画されない
    let observation = accounting.observe(0, 1, 10_000);
    assert!(
        observation.rendered.is_empty(),
        "破棄だけでは描画されたフレームが返らないこと"
    );
    // 次の観測で描画されたのは、破棄された先頭ではなく 2 枚目
    let observation = accounting.observe(1, 1, 20_000);
    let rendered: Vec<(Option<i64>, u64)> = observation
        .rendered
        .iter()
        .map(|frame| {
            (
                frame.presentation.map(|p| p.timestamp_us),
                frame.enqueue_delay_us,
            )
        })
        .collect();
    assert_eq!(
        rendered,
        vec![(Some(2_000), 15_000)],
        "破棄されたフレームの次のフレームが描画として返ること"
    );
}

/// 投入時にキュー上限を超えて捨てた分を、破棄差分から二重に取り除かないこと
#[test]
fn video_accounting_subtracts_the_enqueue_drop() {
    let mut accounting = VideoPlayoutAccounting::default();
    // 上限 2 のキューに 3 枚投入すると、3 枚目の投入で先頭が捨てられる
    accounting.reset_for_player(2, 0, 0, 0);
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    accounting.record_enqueue(Some(video_presentation(3_000)), 10_000);
    // プレイヤーは投入時に先頭を 1 枚捨てる。FIFO は既に取り除いているため、
    // ここでさらに取り除くと描画されたフレームの TIMESTAMP を取り違える
    let observation = accounting.observe(0, 1, 10_000);
    assert!(
        observation.rendered.is_empty(),
        "破棄だけでは描画されたフレームが返らないこと"
    );
    let observation = accounting.observe(1, 1, 20_000);
    let rendered: Vec<Option<i64>> = observation
        .rendered
        .iter()
        .map(|frame| frame.presentation.map(|p| p.timestamp_us))
        .collect();
    assert_eq!(
        rendered,
        vec![Some(2_000)],
        "キューに残った先頭のフレームが描画として返ること"
    );
}

/// 壁時計の TIMESTAMP を持たないフレームも、投入から描画までの遅れを数えること
#[test]
fn video_accounting_measures_the_delay_of_a_frame_without_a_timestamp() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    accounting.record_enqueue(None, 1_000);
    let observation = accounting.observe(1, 0, 4_000);
    let rendered: Vec<(Option<i64>, u64)> = observation
        .rendered
        .iter()
        .map(|frame| {
            (
                frame.presentation.map(|p| p.timestamp_us),
                frame.enqueue_delay_us,
            )
        })
        .collect();
    assert_eq!(
        rendered,
        vec![(None, 3_000)],
        "TIMESTAMP が無くても投入からの遅れは返ること"
    );
}

/// プレイヤーを作り直すと実績の基準と FIFO がリセットされること
///
/// 解像度が変わってプレイヤーを作り直すと stats は 0 に戻る。基準を取り直さないと
/// 描画数の差分が負になり、作り直す前のフレームが描画として記録されてしまう。
#[test]
fn video_accounting_resets_for_a_new_player() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    // 解像度が変わってプレイヤーを作り直した。新しいプレイヤーの実績は 0 から始まる
    accounting.reset_for_player(5, 0, 0, 50_000);
    // 作り直す前のフレームは対応付けに残らない
    accounting.record_enqueue(Some(video_presentation(3_000)), 50_000);
    let observation = accounting.observe(1, 0, 60_000);
    let rendered: Vec<(Option<i64>, u64)> = observation
        .rendered
        .iter()
        .map(|frame| {
            (
                frame.presentation.map(|p| p.timestamp_us),
                frame.enqueue_delay_us,
            )
        })
        .collect();
    assert_eq!(
        rendered,
        vec![(Some(3_000), 10_000)],
        "作り直した後に描画されたのは、作り直した後に投入したフレームであること"
    );
}

/// 描画が 1 秒未満しか止まっていなければ停止と判定しないこと
#[test]
fn video_accounting_does_not_detect_a_stall_before_the_timeout() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    let observation = accounting.observe(0, 0, 999_999);
    assert!(
        !observation.stalled,
        "描画が止まっている時間が 1 秒未満なら停止と判定しないこと"
    );
    assert_eq!(
        observation.stalled_for_us, 0,
        "停止していなければ止まっていた時間を報告しないこと"
    );
}

/// 描画が 1 秒以上増えず、その間に 2 フレーム以上投入していれば停止と判定すること
#[test]
fn video_accounting_detects_a_stall_after_the_timeout() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    let observation = accounting.observe(0, 0, 1_000_000);
    assert!(
        observation.stalled,
        "1 秒以上描画が進まず、その間に 2 枚投入していれば停止と判定すること"
    );
    assert_eq!(
        observation.stalled_for_us, 1_000_000,
        "停止していた時間を報告すること"
    );
}

/// 1 秒以上描画が増えていなくても、投入が無ければ停止と判定しないこと
#[test]
fn video_accounting_does_not_detect_a_stall_without_enqueues() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    let observation = accounting.observe(0, 0, 2_000_000);
    assert!(
        !observation.stalled,
        "投入が無ければ描画の機会が来ていないだけかもしれないため、停止と判定しないこと"
    );
}

/// 復帰後にカウンタがリセットされ、復帰回数が増えること
#[test]
fn video_accounting_resets_after_recovery() {
    let mut accounting = VideoPlayoutAccounting::default();
    accounting.reset_for_player(5, 0, 0, 0);
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);
    accounting.record_enqueue(Some(video_presentation(2_000)), 5_000);
    // drain_video の呼び出し直前の実績。drain_video は描画数・破棄数を戻さない
    let observation = accounting.observe(0, 0, 1_000_000);
    assert!(
        observation.stalled,
        "復帰の前提として、1 秒以上描画が進まず 2 枚投入していれば停止と判定されること"
    );
    // drain_video でキューと時計を捨てた直後の状態を記録する
    accounting.note_recovered(0, 0, 1_000_000);
    assert_eq!(accounting.recoveries(), 1, "復帰回数を数えること");
    // 復帰で投入からの経過がリセットされるため、投入が無ければ停止と判定しない
    let observation = accounting.observe(0, 0, 3_000_000);
    assert!(
        !observation.stalled,
        "復帰後に投入が無ければ、時間が経っても停止と判定しないこと"
    );
    // FIFO も空になっているため、復帰前のフレームが描画として記録されないこと
    accounting.record_enqueue(Some(video_presentation(3_000)), 3_000_000);
    let observation = accounting.observe(1, 0, 3_100_000);
    let rendered: Vec<(Option<i64>, u64)> = observation
        .rendered
        .iter()
        .map(|frame| {
            (
                frame.presentation.map(|p| p.timestamp_us),
                frame.enqueue_delay_us,
            )
        })
        .collect();
    assert_eq!(
        rendered,
        vec![(Some(3_000), 100_000)],
        "復帰後に描画されたのは復帰後に投入したフレームであること"
    );
}

/// 描画を観測したフレームだけを時間軸へ記録し、残差を集計すること
///
/// 推定表示時刻ではなく、描画を観測した時刻をそのまま記録する。TIMESTAMP の無い
/// フレームは時間軸へ記録しないが、投入から描画までの遅れは数える。
#[test]
fn record_observed_video_frames_records_only_the_observed_frames() {
    let mut timeline = PlayoutTimeline::new();
    let arrival_us = 10_000_000;
    // 基準の遅れを 0 にし、targetLatency の変更が表示時刻を動かす条件を作る
    let timestamp_us = arrival_us;
    timeline.observe(Track::Video, arrival_us, timestamp_us);
    // 選択後に targetLatency が変わっても、残差の比較先は選択時の予定から動かない
    let expected_us = timeline
        .present_us(Track::Video, timestamp_us)
        .expect("映像の TIMESTAMP を観測したため表示時刻が決まること");
    let generation = timeline.generation();
    timeline.set_target_latency_ms(50);
    assert_ne!(
        timeline.present_us(Track::Video, timestamp_us),
        Some(expected_us)
    );
    let observed_us = arrival_us + 2_000;
    let mut enqueue_delays_us = SampleWindow::default();
    let mut presentation_residuals_us = SampleWindow::default();
    record_observed_video_frames(
        vec![
            RenderedVideoFrame {
                presentation: Some(TimedVideoPresentation {
                    timestamp_us,
                    planned_us: expected_us,
                    generation,
                }),
                enqueue_delay_us: 3_000,
            },
            RenderedVideoFrame {
                presentation: None,
                enqueue_delay_us: 4_000,
            },
        ],
        observed_us,
        &mut timeline,
        &mut enqueue_delays_us,
        &mut presentation_residuals_us,
    );
    assert_eq!(
        enqueue_delays_us.len(),
        2,
        "壁時計の TIMESTAMP の有無によらず、投入から描画までの遅れを数えること"
    );
    assert_eq!(
        enqueue_delays_us
            .percentiles()
            .expect("標本があること")
            .max_us,
        4_000,
        "投入から描画までの遅れの最大値を返すこと"
    );
    assert_eq!(
        presentation_residuals_us.len(),
        1,
        "TIMESTAMP の無いフレームは表示時刻の残差を数えないこと"
    );
    assert_eq!(
        presentation_residuals_us
            .percentiles()
            .expect("標本があること")
            .p50_us,
        observed_us - expected_us,
        "記録した表示時刻と時間軸が決めた表示時刻との差を残差にすること"
    );
    // 描画を観測していない (推定しか無い) ときは何も記録しない
    record_observed_video_frames(
        Vec::new(),
        observed_us,
        &mut timeline,
        &mut enqueue_delays_us,
        &mut presentation_residuals_us,
    );
    assert_eq!(
        enqueue_delays_us.len(),
        2,
        "描画の観測が無ければ投入から描画までの遅れを足さないこと"
    );
    assert_eq!(
        presentation_residuals_us.len(),
        1,
        "描画の観測が無ければ表示の実績を記録しないこと"
    );
}

/// 描画待ちの間に時間軸を取り直しても、旧世代の映像を同期の実績に戻さないこと
#[test]
fn rendered_video_from_a_previous_generation_is_not_synchronized() {
    let mut timeline = PlayoutTimeline::new();
    let mut accounting = VideoPlayoutAccounting::default();
    let mut enqueue_delays_us = SampleWindow::default();
    let mut residuals_us = SampleWindow::default();
    accounting.record_enqueue(Some(video_presentation(1_000)), 0);

    // 旧フレームが SDL のキューに残った状態で、新しい時間軸で音声が鳴った
    timeline.reset();
    timeline.record_presentation(Track::Audio, 1_000, 51_000);
    record_observed_video_frames(
        accounting.observe(1, 0, 3_000).rendered,
        53_000,
        &mut timeline,
        &mut enqueue_delays_us,
        &mut residuals_us,
    );
    assert_eq!(enqueue_delays_us.len(), 1, "描画そのものは観測すること");
    assert_eq!(residuals_us.len(), 0, "旧世代の表示予定とは比較しないこと");
    assert_eq!(
        timeline.skew_us(53_000),
        None,
        "新しい音声と旧世代の映像を比較しないこと"
    );
}

/// 標本が無ければ分布を返さないこと
#[test]
fn sample_window_returns_none_when_empty() {
    let window = SampleWindow::default();
    assert!(
        window.percentiles().is_none(),
        "標本が無ければ None を返すこと"
    );
    assert_eq!(
        percentile_log(None),
        "none",
        "標本が無ければ none と出すこと"
    );
}

/// 標本が 1 件なら p50 / p95 / max はすべてその値になること
#[test]
fn sample_window_returns_the_same_value_for_one_sample() {
    let mut window = SampleWindow::default();
    window.push(1_500);
    let percentiles = window.percentiles().expect("標本があること");
    assert_eq!(
        (percentiles.p50_us, percentiles.p95_us, percentiles.max_us),
        (1_500, 1_500, 1_500),
        "標本が 1 件ならすべて同じ値になること"
    );
}

/// 標本が複数なら昇順に並べて p50 / p95 / max を求めること
#[test]
fn sample_window_returns_the_percentiles_for_multiple_samples() {
    let mut window = SampleWindow::default();
    for value in [5_000, 1_000, 3_000, 2_000, 4_000] {
        window.push(value);
    }
    let percentiles = window.percentiles().expect("標本があること");
    assert_eq!(
        (percentiles.p50_us, percentiles.p95_us, percentiles.max_us),
        (3_000, 4_000, 5_000),
        "並べ替えた上で p50 / p95 / max を求めること"
    );
    assert_eq!(
        percentile_log(Some(percentiles)),
        "p50=3.0ms p95=4.0ms max=5.0ms",
        "ログ用の文字列はミリ秒で出すこと"
    );
}

/// 表示の選択の計器が、提示しなかった数と遅れて提示した回数を数えること
#[test]
fn video_selection_counters_count_dropped_and_late_frames() {
    let mut counters = VideoSelectionCounters::default();
    counters.record(0, false);
    assert_eq!(
        (counters.not_shown_frames, counters.draw_late_count),
        (0, 0),
        "何も捨てず遅れも無ければ数えないこと"
    );
    counters.record(2, true);
    assert_eq!(
        (counters.not_shown_frames, counters.draw_late_count),
        (2, 1),
        "提示しなかったフレーム数と、遅れて提示した回数を数えること"
    );
    counters.record(1, false);
    assert_eq!(
        (counters.not_shown_frames, counters.draw_late_count),
        (3, 1),
        "累計へ足し、遅れていない回は遅れに数えないこと"
    );
}

/// tick 間隔が無ければ表示周期は初期値になること
#[test]
fn estimate_refresh_us_returns_the_default_for_no_samples() {
    assert_eq!(
        estimate_refresh_us(&VecDeque::new()),
        VIDEO_DEFAULT_REFRESH_US,
        "サンプルが無ければ初期値を使うこと"
    );
}

/// 飛んだ tick が混ざっても、下位 25% は通常の間隔を拾うこと
#[test]
fn estimate_refresh_us_uses_the_lower_quartile() {
    let mut intervals = VecDeque::new();
    for _ in 0..15 {
        intervals.push_back(1_000);
    }
    // メインスレッドが詰まって 1 回飛んだ tick (2 倍の間隔) を混ぜる
    intervals.push_back(2_000);
    assert_eq!(
        estimate_refresh_us(&intervals),
        1_000,
        "2 倍に伸びた 1 回に引っ張られず、通常の間隔を拾うこと"
    );
}

/// 表示周期が tick 間隔から求まり、目標表示時刻と許容幅がその値から決まること
#[test]
fn video_display_period_tracks_the_tick_intervals() {
    let mut display = VideoDisplayPeriod::new();
    assert_eq!(
        display.observe_tick(10_000_000),
        VIDEO_DEFAULT_REFRESH_US,
        "最初の tick は初期値を使うこと"
    );
    assert_eq!(
        display.observe_tick(10_000_800),
        VIDEO_DEFAULT_REFRESH_US,
        "サンプルが 2 つ未満の間は初期値のままにすること"
    );
    assert_eq!(
        display.observe_tick(10_001_600),
        800,
        "2 つの tick 間隔から表示周期を求めること"
    );
    assert_eq!(
        display.target_us(10_001_600),
        10_001_600 + 800,
        "目標表示時刻は tick + 提示遅延 (1 tick) になること"
    );
    assert_eq!(
        display.tolerance_us(),
        400,
        "許容幅は表示周期の半分にすること"
    );
    assert_eq!(
        display.max_late_us(),
        MAX_PRESENTATION_LAG_US + 800,
        "遅れの上限は max(20 ms, 表示周期) + 提示遅延にすること"
    );
}

/// 4 tick 分を超える間隔では表示周期を初期値へ戻すこと
#[test]
fn video_display_period_resets_after_a_long_interval() {
    let mut display = VideoDisplayPeriod::new();
    display.observe_tick(0);
    display.observe_tick(1_000);
    display.observe_tick(2_000);
    assert_eq!(
        display.observe_tick(2_800),
        800,
        "通常の間隔では表示周期を更新すること"
    );
    // 4 ms を超える間隔 (ループの停止) ではサンプルを捨てて初期値へ戻す
    assert_eq!(
        display.observe_tick(10_000),
        VIDEO_DEFAULT_REFRESH_US,
        "4 tick を超える間隔で初期値へ戻すこと"
    );
    assert_eq!(
        display.target_us(10_000),
        11_000,
        "初期値の 1 tick 後ろを目標表示時刻にすること"
    );
}

/// 0 以下の tick 間隔は表示周期の推定に使わないこと
#[test]
fn video_display_period_ignores_non_positive_intervals() {
    let mut display = VideoDisplayPeriod::new();
    display.observe_tick(10_000);
    assert_eq!(
        display.observe_tick(10_000),
        VIDEO_DEFAULT_REFRESH_US,
        "同じ時刻の tick は間隔に数えないこと"
    );
    assert_eq!(
        display.observe_tick(9_999),
        VIDEO_DEFAULT_REFRESH_US,
        "巻き戻った tick は間隔に数えないこと"
    );
    assert_eq!(
        display.observe_tick(10_999),
        VIDEO_DEFAULT_REFRESH_US,
        "有効なサンプルが 2 つ未満の間は初期値のままにすること"
    );
}

/// 表示周期が 20 ms より長いときは、遅れて提示してよい上限を広げること
#[test]
fn video_display_period_widens_the_max_late_for_a_slow_refresh() {
    let display = VideoDisplayPeriod {
        last_tick_us: None,
        intervals_us: VecDeque::new(),
        refresh_us: 33_000,
    };
    assert_eq!(
        display.tolerance_us(),
        16_500,
        "許容幅は表示周期の半分にすること"
    );
    assert_eq!(
        display.max_late_us(),
        33_000 + 33_000,
        "30 fps では表示周期を下限にして 2 tick まで遅れを許すこと"
    );
}

/// テスト用の周期のある音を作る
///
/// 48 kHz のサンプルレートで `frequency_hz` が整数の周期になる (400 Hz なら 120
/// サンプル) ため、時間圧縮と隙間の補間が末尾の周期をそのまま見つけられる。
fn periodic_audio(frequency_hz: f64, sample_rate: u32, length: usize) -> Vec<f32> {
    (0..length)
        .map(|index| {
            let phase =
                2.0 * std::f64::consts::PI * frequency_hz * index as f64 / f64::from(sample_rate);
            (phase.sin() * 0.5) as f32
        })
        .collect()
}

/// S16 の値が f32 を経由して元の値に戻ること
#[test]
fn pcm_i16_and_f32_round_trip() {
    let pcm: Vec<i16> = vec![-32768, -32767, -12345, -1, 0, 1, 12345, 32767];
    let f32_pcm = pcm_i16_to_f32(&pcm);
    assert_eq!(
        f32_pcm.first(),
        Some(&-1.0),
        "-32768 は -1.0 へ正規化すること"
    );
    assert_eq!(
        f32_pcm.get(1).copied(),
        Some(-32767.0 / 32768.0),
        "正規化は 32768 で割ること"
    );
    assert_eq!(pcm_f32_to_i16(&f32_pcm), pcm, "往復で元の値に戻ること");
}

/// 範囲外と非数を S16 へ直すときは飽和させること
#[test]
fn pcm_f32_to_i16_saturates() {
    assert_eq!(
        pcm_f32_to_i16(&[2.0, -2.0, f32::NAN]),
        vec![32767, -32768, 0],
        "範囲外は飽和させ、非数は 0 にすること"
    );
    assert_eq!(
        pcm_f32_to_i16(&[0.5, -0.5]),
        vec![16384, -16384],
        "0.5 は半振幅へ直すこと"
    );
}

/// interleaved とチャンネルごとの波形が往復すること
#[test]
fn pcm_channels_round_trip() {
    let pcm = vec![1.0f32, 2.0, 3.0, 4.0];
    let channels = pcm_f32_to_channels(&pcm, 2);
    assert_eq!(
        channels,
        vec![vec![1.0f32, 3.0], vec![2.0f32, 4.0]],
        "先頭のチャンネルから順に分けること"
    );
    assert_eq!(
        pcm_channels_to_f32(&channels, 2),
        pcm,
        "interleaved へ戻すと元の並びになること"
    );
    // モノラルでは分けずにそのまま扱う
    assert_eq!(pcm_f32_to_channels(&pcm, 1), vec![pcm.clone()]);
    assert_eq!(pcm_f32_to_channels(&pcm, 0), Vec::<Vec<f32>>::new());
}

/// interleaved の端数と、長さの違うチャンネルを切りそろえること
#[test]
fn pcm_channels_drop_the_uneven_tail() {
    assert_eq!(
        pcm_f32_to_channels(&[1.0, 2.0, 3.0], 2),
        vec![vec![1.0f32], vec![2.0f32]],
        "割り切れない端数は捨てること"
    );
    assert_eq!(
        pcm_channels_to_f32(&[vec![1.0f32, 2.0], vec![3.0f32]], 2),
        vec![1.0f32, 3.0],
        "最も短いチャンネルまでに切ること"
    );
    assert_eq!(
        pcm_channels_to_f32(&[], 4),
        Vec::<f32>::new(),
        "チャンネルが無ければ空にすること"
    );
}

/// 音声の長さをフレーム数からマイクロ秒で求めること
#[test]
fn pcm_duration_is_computed_from_the_frames() {
    assert_eq!(
        pcm_duration_us(960, 1, 48_000),
        20_000,
        "モノラルの 960 サンプルは 20 ms であること"
    );
    assert_eq!(
        pcm_duration_us(1_920, 2, 48_000),
        20_000,
        "ステレオではチャンネルぶんで割ること"
    );
    assert_eq!(
        pcm_duration_us(1_921, 2, 48_000),
        20_000,
        "割り切れない端数は切り捨てること"
    );
    assert_eq!(pcm_duration_us(0, 1, 48_000), 0, "空は 0 であること");
    assert_eq!(
        pcm_duration_us(960, 0, 48_000),
        0,
        "チャンネル数 0 は 0 であること"
    );
    assert_eq!(
        pcm_duration_us(960, 1, 0),
        0,
        "サンプルレート 0 は 0 であること"
    );
}

/// サンプル数とマイクロ秒の変換が四捨五入で戻ること
#[test]
fn sample_and_microsecond_conversions_round() {
    assert_eq!(
        us_to_samples(20_000, 48_000),
        960,
        "20 ms は 48 kHz で 960 サンプルであること"
    );
    assert_eq!(
        us_to_samples(10, 48_000),
        0,
        "1 サンプルの半分未満は 0 サンプルへ切り捨てること"
    );
    assert_eq!(
        us_to_samples(11, 48_000),
        1,
        "1 サンプルの半分を超える長さは 1 サンプルへ四捨五入すること"
    );
    assert_eq!(us_to_samples(0, 48_000), 0, "0 は 0 であること");
    assert_eq!(us_to_samples(-1, 48_000), 0, "負の長さは 0 であること");
    assert_eq!(
        us_to_samples(1_000, 0),
        0,
        "サンプルレート 0 は 0 であること"
    );
    assert_eq!(
        samples_to_us(960, 48_000),
        20_000,
        "960 サンプルは 20 ms へ戻ること"
    );
    assert_eq!(
        samples_to_us(1, 48_000),
        21,
        "1 サンプルは四捨五入して 21 us になること"
    );
    assert_eq!(samples_to_us(0, 48_000), 0, "0 サンプルは 0 であること");
    assert_eq!(samples_to_us(960, 0), 0, "サンプルレート 0 は 0 であること");
}

/// マイクロ秒に相当するサンプル数 (四捨五入)
///
/// テストで、詰めた長さから削るサンプル数を求めるときに使う (`samples_to_us` と
/// 逆向きの丸め)。0 以下とサンプルレートが 0 のときは 0 を返す。
fn us_to_samples(us: i64, sample_rate: u32) -> usize {
    if us <= 0 || sample_rate == 0 {
        return 0;
    }
    let scaled = us.saturating_mul(i64::from(sample_rate));
    usize::try_from(scaled.saturating_add(500_000) / 1_000_000).unwrap_or(usize::MAX)
}

/// 直前の音の末尾を周期で繰り返して隙間を材料化すること
///
/// 隙間は要求した全長ぶん材料化され、補間できた長さが concealed_us として返る。
/// 隙間の先頭は直前の音の末尾へ連続し、今回の音は短くならない。直前の音は本番と同じく
/// 30 ms の履歴として渡す。
#[test]
fn apply_audio_playout_materializes_the_gap_from_the_previous_tail() {
    let sample_rate = 48_000;
    // 400 Hz は 48 kHz で 120 サンプル周期であり、末尾の周期がそのまま見つかる
    let period = 120;
    let previous = periodic_audio(400.0, sample_rate, 1_440);
    let previous_tail = previous[1_440 - 1];
    let history = PlayedAudioHistory {
        channels: vec![previous],
        sample_rate,
        media_end_pts_us: 0,
    };
    let audio = audio_frame(960, sample_rate);
    let applied = apply_audio_playout(&audio, Some(&history), None, 0, 0, 20_000, 20_000, 0);
    assert_eq!(
        applied.gap_channels.len(),
        960,
        "20 ms ぶんの隙間を材料化すること"
    );
    assert_eq!(
        applied.concealed_us, 20_000,
        "補間できた長さをマイクロ秒で返すこと"
    );
    assert_eq!(applied.channels[0].len(), 960, "今回の音は短くならないこと");
    assert_eq!(applied.compressed_us, 0, "詰めは要求されていないこと");
    assert_eq!(applied.expanded_us, 0, "伸長は要求されていないこと");
    // 直前の音の末尾と隙間の先頭が連続していること
    assert!(
        (applied.gap_channels[0] - previous_tail).abs() < 0.1,
        "隙間の先頭が直前の音の末尾の続きであること gap={} tail={previous_tail}",
        applied.gap_channels[0]
    );
    // 隙間は末尾の周期を繰り返していること。先頭は直前の音の末尾へ接続する範囲
    // (段差があるときだけ smooth_splice_head が掛かる) を除いて確かめる。隙間 (20 ms) は
    // 続き音 (100 ms) の途中で終わるため、末尾の 2 ms の減衰は隙間に入らないが、
    // 先頭と同じ幅を除いて範囲を対称にしておく
    let fade_frames = 96;
    for index in fade_frames..applied.gap_channels.len() - period - fade_frames {
        let difference = (applied.gap_channels[index] - applied.gap_channels[index + period]).abs();
        assert!(
            difference < 0.05,
            "{index} 番目が周期ぶん後の音と一致すること difference={difference}"
        );
    }
}

/// 補間できない隙間も無音で全長ぶん材料化されること
///
/// 隙間を空けたままにすると、後続の音がその分だけ早く鳴って段差になる。直前の音が
/// 無い (最初の音の前) ときも、要求された全長を無音で埋める。
#[test]
fn apply_audio_playout_fills_an_unconcealable_gap_with_silence() {
    let audio = audio_frame(960, 48_000);
    let applied = apply_audio_playout(&audio, None, None, 0, 0, 10_000, 10_000, 0);
    assert_eq!(
        applied.gap_channels.len(),
        480,
        "補間できなくても 10 ms ぶんの隙間を材料化すること"
    );
    assert_eq!(
        applied.concealed_us, 0,
        "補間できなかったため補間した長さは 0 であること"
    );
    assert!(
        applied.gap_channels.iter().all(|sample| *sample == 0.0),
        "補間できない隙間は無音で埋めること"
    );
    // 隙間が無ければ材料化しない
    let applied = apply_audio_playout(&audio, None, None, 0, 0, 0, 0, 0);
    assert!(
        applied.gap_channels.is_empty(),
        "隙間が無いときは材料化しないこと"
    );
}

/// 要求された長さだけ時間伸長すること
///
/// 再同期で浅くなった到着基準の深さを戻すため、直前の実音を重ねて 1 周期ぶん伸ばす。
/// 伸ばした長さはマイクロ秒で返し、実際に積む波形も長くなる。履歴には本番と同じく
/// 直前の実音の末尾 30 ms を渡す。
#[test]
fn apply_audio_playout_expands_the_sound() {
    let sample_rate = 48_000;
    let audio = audio_frame(960, sample_rate);
    // 直前の実音 (400 Hz、30 ms) を履歴として渡し、媒体時刻がつながっている状態にする
    let history = PlayedAudioHistory {
        channels: vec![periodic_audio(400.0, sample_rate, 1_440)],
        sample_rate,
        media_end_pts_us: 0,
    };
    let applied = apply_audio_playout(&audio, Some(&history), None, 0, 5_000, 0, 0, 0);
    assert!(
        applied.expanded_us > 0,
        "周期のある音では要求された長さの範囲で伸びること expanded_us={}",
        applied.expanded_us
    );
    assert!(
        applied.expanded_us <= 5_000,
        "要求した長さを超えて伸ばさないこと expanded_us={}",
        applied.expanded_us
    );
    assert!(
        applied.channels[0].len() > 960,
        "伸びた分だけ今回の音が長くなること length={}",
        applied.channels[0].len()
    );
    assert_eq!(
        applied.compressed_us, 0,
        "伸長と圧縮は同時に要求されないこと"
    );
    // 履歴のサンプルレートが違うときは伸ばさない
    let mismatched = PlayedAudioHistory {
        channels: vec![periodic_audio(400.0, sample_rate, 1_440)],
        sample_rate: 16_000,
        media_end_pts_us: 0,
    };
    let applied = apply_audio_playout(&audio, Some(&mismatched), None, 0, 5_000, 0, 0, 0);
    assert_eq!(
        applied.expanded_us, 0,
        "履歴のサンプルレートが違う音は伸長に使わないこと"
    );
}

/// 周期単位の伸縮を使えないサンプルレートでも、連続した実音なら線形補間で長さを変えること
///
/// 96 kHz は周期解析の表に無い。それでも直前の実音の履歴があり、チャンネル数と
/// サンプルレートが合っていれば、`stretch_for_playout` の最大 2.5 % のフォールバックが
/// 働く。実際に変わった長さを計器へ渡せるよう、返り値の変化量と波形の長さが一致すること
/// を確かめる。
#[test]
fn apply_audio_playout_falls_back_to_linear_stretch_without_periodic_stretch() {
    let sample_rate = 96_000;
    // 10 ms (960 サンプル) の音。フォールバックの上限は 960 * 0.025 = 24 サンプル
    let audio = audio_frame(960, sample_rate);
    let history = PlayedAudioHistory {
        channels: vec![periodic_audio(400.0, sample_rate, 2_880)],
        sample_rate,
        media_end_pts_us: 0,
    };
    let compressed = apply_audio_playout(&audio, Some(&history), None, 5_000, 0, 0, 0, 0);
    assert_eq!(
        compressed.compressed_us, 250,
        "24 サンプルを 96 kHz のマイクロ秒へ直した長さを返すこと"
    );
    assert_eq!(
        compressed.expanded_us, 0,
        "圧縮だけを要求したときに伸長は動かないこと"
    );
    assert_eq!(
        compressed.channels[0].len(),
        936,
        "要求の上限ではなく、短い音の 2.5 % だけ削ること"
    );
    let expanded = apply_audio_playout(&audio, Some(&history), None, 0, 5_000, 0, 0, 0);
    assert_eq!(
        expanded.expanded_us, 250,
        "線形補間で伸ばした長さを返すこと"
    );
    assert_eq!(
        expanded.compressed_us, 0,
        "伸長だけを要求したときに圧縮は動かないこと"
    );
    assert_eq!(
        expanded.channels[0].len(),
        984,
        "要求の上限ではなく、短い音の 2.5 % だけ伸ばすこと"
    );
    // 履歴が無い音は連続した実音とみなせないため、非対応レートではフォールバックしない
    let without_history = apply_audio_playout(&audio, None, None, 5_000, 0, 0, 0, 0);
    assert_eq!(without_history.compressed_us, 0);
    assert_eq!(without_history.channels[0].len(), 960);
}

/// 隙間が無く媒体時刻が大きく飛んだとき、直前の音の末尾へ先頭を接続すること
///
/// 予約に穴が無いまま媒体時刻が飛ぶと、波形の継ぎ目が段差になる。直前の音の末尾から
/// 2 ms かけて今回の音へ移ることで、段差を聴感上消す。
#[test]
fn apply_audio_playout_splices_the_head_when_the_media_gap_is_large() {
    let sample_rate = 48_000;
    let audio = audio_frame(960, sample_rate);
    let original = pcm_f32_to_channels(&pcm_i16_to_f32(&audio.pcm), 1);
    // 400 Hz の音は先頭が 0 である。直前の音の末尾を 0.8 にしておくと、続けて鳴らすと
    // 0.8 から 0 へ落ちる段差になる
    let history = DecodedAudioHistory {
        channels: vec![vec![0.8f32; 480]],
        sample_rate,
    };
    // 音の長さの半分 (10 ms) 以上の媒体時刻の飛びがあり、予約の隙間は無い
    let applied = apply_audio_playout(&audio, None, Some(&history), 0, 0, 0, 0, 15_000);
    assert!(
        (applied.channels[0][0] - 0.8).abs() < 1e-6,
        "先頭が直前の音の末尾から始まること first={}",
        applied.channels[0][0]
    );
    assert_eq!(
        applied.channels[0][96], original[0][96],
        "接続フェードの後ろは元の波形のままであること"
    );
    // 媒体時刻の飛びが小さいときは接続しない
    let applied = apply_audio_playout(&audio, None, Some(&history), 0, 0, 0, 0, 1_000);
    assert_eq!(
        applied.channels[0][0], original[0][0],
        "媒体時刻の飛びが小さいときは先頭を接続しないこと"
    );
}

/// 接続フェードを掛ける条件が「隙間なし」と「半フレーム以上の飛び」であること
#[test]
fn should_smooth_splice_requires_an_uncovered_media_gap() {
    assert!(
        should_smooth_splice(0, 10_000, 20_000),
        "隙間が無く、音の長さの半分の飛びがあれば接続すること"
    );
    assert!(
        !should_smooth_splice(10_000, 10_000, 20_000),
        "隙間を材料化するときは接続しないこと"
    );
    assert!(
        !should_smooth_splice(0, 9_999, 20_000),
        "音の長さの半分未満の飛びでは接続しないこと"
    );
    assert!(
        should_smooth_splice(0, 12_000, 20_000),
        "音の長さの半分を超える飛びでは接続すること"
    );
}

/// 実音の履歴が末尾 30 ms だけを保つこと
///
/// 空の入力、ちょうど 30 ms、30 ms を超える入力、サンプルレート変更、チャンネル数変更、
/// 媒体時刻の飛びの境界を確かめる。
#[test]
fn push_history_keeps_the_last_thirty_milliseconds() {
    let sample_rate = 48_000;
    let max_us = AUDIO_HISTORY_US;
    // 30 ms は 48 kHz で 1,440 サンプル、20 ms は 960 サンプルである
    assert_eq!(history_sample_count(max_us, sample_rate), 1_440);
    assert_eq!(history_sample_count(20_000, sample_rate), 960);
    assert_eq!(history_sample_count(0, sample_rate), 0);
    assert_eq!(history_sample_count(max_us, 0), 0);

    // 空の音は履歴を作らない
    let mut history = None;
    push_history(&mut history, &[], sample_rate, 0, 20_000, max_us);
    assert!(history.is_none(), "空の音では履歴を作らないこと");

    // 30 ms 未満の音はそのまま残る
    let first = vec![vec![0.1f32; 960]];
    push_history(&mut history, &first, sample_rate, 0, 20_000, max_us);
    let kept = history.as_ref().expect("履歴を作ること");
    assert_eq!(kept.channels[0].len(), 960, "30 ms 未満はそのまま残ること");
    assert_eq!(kept.media_end_pts_us, 20_000, "媒体終端を覚えること");

    // さらに 20 ms を足すと、末尾 30 ms だけが残る (先頭 10 ms が落ちる)
    let second = vec![vec![0.2f32; 960]];
    push_history(&mut history, &second, sample_rate, 20_000, 40_000, max_us);
    let kept = history.as_ref().expect("履歴を更新すること");
    assert_eq!(kept.channels[0].len(), 1_440, "末尾 30 ms に切り詰めること");
    assert!(
        (kept.channels[0][0] - 0.1).abs() < f32::EPSILON,
        "残る先頭は前の音の 10 ms 目であること"
    );
    assert!(
        (kept.channels[0][479] - 0.1).abs() < f32::EPSILON,
        "前の音の末尾まで残ること"
    );
    assert!(
        (kept.channels[0][480] - 0.2).abs() < f32::EPSILON,
        "そのあとは後に足した音であること"
    );

    // サンプルレートが変わったら捨てる
    push_history(
        &mut history,
        &[vec![0.3f32; 480]],
        16_000,
        40_000,
        70_000,
        max_us,
    );
    let kept = history
        .as_ref()
        .expect("新しいサンプルレートで作り直すこと");
    assert_eq!(kept.sample_rate, 16_000, "新しいサンプルレートになること");
    assert_eq!(kept.channels[0].len(), 480, "前の履歴を引き継がないこと");

    // チャンネル数が変わったら捨てる
    let mut history = None;
    push_history(
        &mut history,
        &[vec![0.1f32; 480]],
        sample_rate,
        0,
        20_000,
        max_us,
    );
    push_history(
        &mut history,
        &[vec![0.2f32; 480], vec![0.2f32; 480]],
        sample_rate,
        20_000,
        40_000,
        max_us,
    );
    let kept = history
        .as_ref()
        .expect("チャンネル数が変わったら作り直すこと");
    assert_eq!(kept.channels.len(), 2, "新しいチャンネル数になること");

    // 媒体時刻が飛んだら捨てる
    let mut history = None;
    push_history(
        &mut history,
        &[vec![0.1f32; 960]],
        sample_rate,
        0,
        20_000,
        max_us,
    );
    push_history(
        &mut history,
        &[vec![0.2f32; 960]],
        sample_rate,
        40_000,
        60_000,
        max_us,
    );
    let kept = history.as_ref().expect("媒体時刻が飛んだら作り直すこと");
    assert_eq!(
        kept.channels[0].len(),
        960,
        "媒体時刻が飛んだら前の履歴を捨てること"
    );
    assert!(
        (kept.channels[0][0] - 0.2).abs() < f32::EPSILON,
        "飛んだあとの音だけを残すこと"
    );
}

/// 30 ms の履歴があると、20 ms では周期補間できなかった音を履歴で再試行できること
///
/// 90 Hz は 48 kHz で 533.3 サンプル周期である。20 ms (960 サンプル) の末尾では探索
/// できる最大のずらし幅 (4 kHz で 41 サンプル = 492 サンプル) より長く、周期を推定
/// できない。30 ms (1,440 サンプル) なら探索範囲 (60 サンプル = 720 サンプル) に入る
/// ため、履歴を使った再試行で周期補間ができる。
#[test]
fn expand_audio_retries_with_the_thirty_millisecond_history() {
    let sample_rate = 48_000;
    let history = periodic_audio(90.0, sample_rate, 1_440);
    let current = &history[960..];
    // 20 ms だけでは周期補間できない。履歴を渡すと 30 ms で再試行して周期補間する
    let without_history = expansion::expand_audio(&[current], sample_rate, None)
        .expect("20 ms の音は補間の対象であること");
    let with_history =
        expansion::expand_audio(&[current], sample_rate, Some(&[history.as_slice()]))
            .expect("30 ms の履歴を渡しても補間できること");
    // 30 ms の履歴に対する周期補間 (conceal) と一致することを確かめる
    let mut reference = [vec![0.0f32; 4_800]];
    let mut destination: Vec<&mut [f32]> = reference
        .iter_mut()
        .map(|channel| channel.as_mut_slice())
        .collect();
    let filled = stretch::conceal(
        &[history.as_slice()],
        &mut destination,
        sample_rate,
        100_000,
    );
    assert!(filled > 0, "30 ms の履歴では周期補間できること");
    let difference = with_history[0]
        .iter()
        .zip(&reference[0])
        .map(|(with_history, reference)| (with_history - reference).abs())
        .fold(0.0f32, f32::max);
    assert!(
        difference < 1e-3,
        "履歴を使った補間が 30 ms の周期補間と一致すること difference={difference}"
    );
    // 履歴が無いときは周期補間にならず、結果が変わる
    let difference = without_history[0]
        .iter()
        .zip(&with_history[0])
        .map(|(without_history, with_history)| (without_history - with_history).abs())
        .fold(0.0f32, f32::max);
    assert!(
        difference > 0.05,
        "20 ms だけのときは線形予測になり、履歴を使った補間と変わること difference={difference}"
    );
}

/// 隙間の材料化へ渡す履歴が 30 ms あると、20 ms では補間できなかった音を補間できること
///
/// 90 Hz の音では 20 ms の履歴だけでは周期補間できず線形予測になる。30 ms の履歴を
/// 渡すと周期補間になるため、材料化した隙間の音が変わる。
#[test]
fn apply_audio_playout_uses_the_thirty_millisecond_history_for_the_gap() {
    let sample_rate = 48_000;
    let long = periodic_audio(90.0, sample_rate, 1_440);
    let short = long[960..].to_vec();
    let audio = audio_frame(960, sample_rate);
    let long_history = PlayedAudioHistory {
        channels: vec![long],
        sample_rate,
        media_end_pts_us: 0,
    };
    let short_history = PlayedAudioHistory {
        channels: vec![short],
        sample_rate,
        media_end_pts_us: 0,
    };
    let applied_long =
        apply_audio_playout(&audio, Some(&long_history), None, 0, 0, 20_000, 20_000, 0);
    let applied_short =
        apply_audio_playout(&audio, Some(&short_history), None, 0, 0, 20_000, 20_000, 0);
    assert_eq!(
        applied_long.gap_channels.len(),
        960,
        "30 ms の履歴でも隙間を材料化すること"
    );
    assert_eq!(
        applied_short.gap_channels.len(),
        960,
        "20 ms の履歴でも隙間を材料化すること"
    );
    let difference = applied_long
        .gap_channels
        .iter()
        .zip(&applied_short.gap_channels)
        .map(|(long, short)| (long - short).abs())
        .fold(0.0f32, f32::max);
    assert!(
        difference > 0.05,
        "30 ms の履歴では周期補間、20 ms では線形予測になり、隙間の音が変わること difference={difference}"
    );
}

/// 積んだ位置の対応から、いま鳴っているサンプルの PTS と予定が求まること
#[test]
fn audio_playout_position_follows_the_played_samples() {
    let mut position = AudioPlayoutPosition::new();
    // 0 サンプル目から 20 ms (48 kHz で 960 サンプル) の音を PTS 1_000_000、
    // 予約した開始予定 1_100_000 で積む
    position.record(
        0,
        1_000_000,
        960,
        Some(PlannedAudio {
            epoch: 0,
            target_us: Some(1_100_000),
            basis: AudioPlayoutBasis::Timestamp,
            decoded_arrival_us: 1_000_000,
        }),
    );
    let sounding = position
        .sounding(0, 48_000)
        .expect("まだ鳴っていなくても先頭の値が分かること");
    assert_eq!(
        sounding.pts_us, 1_000_000,
        "まだ鳴っていなければ積んだ先頭の PTS になること"
    );
    assert_eq!(
        sounding
            .planned
            .as_ref()
            .and_then(|planned| planned.target_us),
        Some(1_100_000),
        "まだ鳴っていなければ予約した開始予定になること"
    );
    let sounding = position
        .sounding(480, 48_000)
        .expect("480 サンプル鳴った位置が分かること");
    assert_eq!(
        sounding.pts_us, 1_010_000,
        "480 サンプル (10 ms) 鳴れば PTS も 10 ms 進むこと"
    );
    assert_eq!(
        sounding
            .planned
            .as_ref()
            .and_then(|planned| planned.target_us),
        Some(1_110_000),
        "予定も鳴っている位置の分だけ進むこと"
    );
    // 次の音を続けて積む
    position.record(
        960,
        1_020_000,
        960,
        Some(PlannedAudio {
            epoch: 0,
            target_us: Some(1_120_000),
            basis: AudioPlayoutBasis::Timestamp,
            decoded_arrival_us: 1_020_000,
        }),
    );
    assert_eq!(
        position
            .sounding(960, 48_000)
            .map(|sounding| sounding.pts_us),
        Some(1_020_000),
        "次の音の先頭の PTS になること"
    );
    assert_eq!(
        position.sounding(1_440, 48_000).map(|sounding| (
            sounding.pts_us,
            sounding
                .planned
                .as_ref()
                .and_then(|planned| planned.target_us)
        )),
        Some((1_030_000, Some(1_130_000))),
        "次の音の途中も PTS と予定が追従すること"
    );
    assert!(
        position.sounding(1_920, 48_000).is_none(),
        "すべて鳴り終えたら分からないこと"
    );
}

/// 予定を持たない音 (隙間) では予定が None になること
#[test]
fn audio_playout_position_reports_no_plan_for_a_gap() {
    let mut position = AudioPlayoutPosition::new();
    // 隙間の音は開始予定を持たない
    position.record(0, 1_000_000, 480, None);
    let sounding = position
        .sounding(240, 48_000)
        .expect("隙間の音でも鳴っている位置は分かること");
    assert_eq!(sounding.pts_us, 1_005_000, "PTS は進むこと");
    assert!(
        sounding.planned.is_none(),
        "予定を持たない音は予定を返さないこと"
    );
}

/// 再開後の先頭の音に出力位置が達するまで、先頭を捨てず実績も返さないこと
#[test]
fn audio_playout_position_waits_for_the_first_tracked_sample() {
    let mut position = AudioPlayoutPosition::new();
    position.record(
        5_000,
        2_000_000,
        960,
        Some(PlannedAudio {
            epoch: 0,
            target_us: Some(2_100_000),
            basis: AudioPlayoutBasis::Arrival,
            decoded_arrival_us: 2_000_000,
        }),
    );
    // 停止前に積んだ音がまだ鳴っている。新しい対応の先頭はその後に鳴る
    assert!(
        position.sounding(4_999, 48_000).is_none(),
        "新しい対応より前の位置は分からないこと"
    );
    assert_eq!(
        position.sounding(5_000, 48_000).map(|sounding| (
            sounding.pts_us,
            sounding
                .planned
                .as_ref()
                .and_then(|planned| planned.target_us)
        )),
        Some((2_000_000, Some(2_100_000))),
        "新しい対応へ着いたら保持していた音から求めること"
    );
}

/// chunk が次へ進んだときだけ時間軸へ記録すること
///
/// 鳴っているサンプルは同じ chunk の中で動き続けるため、毎ループ記録すると同じ音を
/// 何度も上書きしてしまう。
#[test]
fn sounding_audio_is_recorded_once_per_chunk() {
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.position.record(
        0,
        1_000_000,
        960,
        Some(PlannedAudio {
            epoch: 0,
            target_us: Some(1_100_000),
            basis: AudioPlayoutBasis::Timestamp,
            decoded_arrival_us: 1_000_000,
        }),
    );
    let first = assembly
        .next_sounding_to_record(480, 48_000)
        .expect("最初は記録すること");
    let planned = first.planned.as_ref().expect("予定を持つ音であること");
    assert_eq!(first.pts_us, 1_010_000);
    assert_eq!(planned.target_us, Some(1_110_000));
    assert!(
        assembly.next_sounding_to_record(600, 48_000).is_none(),
        "同じ chunk の間は記録しないこと"
    );
    // 次の音へ進んだら記録する
    assembly.position.record(
        960,
        1_020_000,
        960,
        Some(PlannedAudio {
            epoch: 0,
            target_us: Some(1_120_000),
            basis: AudioPlayoutBasis::Timestamp,
            decoded_arrival_us: 1_020_000,
        }),
    );
    let second = assembly
        .next_sounding_to_record(1_100, 48_000)
        .expect("次の chunk へ進んだら記録すること");
    assert_eq!(second.pts_us, 1_022_917);
    assert_eq!(
        second
            .planned
            .as_ref()
            .and_then(|planned| planned.target_us),
        Some(1_122_917)
    );
}

/// 旧世代の PCM が出力に残っても、同期の残差と到着基準の深さを復活させないこと
#[test]
fn audio_output_ignores_reservations_from_a_previous_generation() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.position.record(
        0,
        1_000_000,
        960,
        Some(PlannedAudio {
            epoch: timeline.audio_presentation_epoch(),
            target_us: Some(1_040_000),
            basis: AudioPlayoutBasis::Arrival,
            decoded_arrival_us: 1_020_000,
        }),
    );
    timeline.reset();
    // 同じ SDL の出力なので、次の世代の音は積んである旧世代の音の後ろに置く
    assembly.position.record(
        960,
        1_020_000,
        960,
        Some(PlannedAudio {
            epoch: timeline.audio_presentation_epoch(),
            target_us: Some(1_070_000),
            basis: AudioPlayoutBasis::Timestamp,
            decoded_arrival_us: 1_025_000,
        }),
    );
    assembly.observe_audio_output(&mut timeline, 480, 48_000, 1_080_000, 10_000);
    assert_eq!(timeline.delay_breakdown().audio_playout_correction_us, 0);
    assert_eq!(assembly.last_arrival_depth_us, None);
    assembly.observe_audio_output(&mut timeline, 960, 48_000, 1_090_000, 20_000);
    assert_eq!(
        timeline.delay_breakdown().audio_playout_correction_us,
        20_000,
        "現在の世代の音からは予定と実績の差を記録すること"
    );
}

/// 出力の停止を単調時計で判定し、復帰時も旧時計の位置や予算を使わないこと
#[test]
fn audio_output_invalidates_old_observations_when_clock_stalls() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let epoch = timeline.audio_presentation_epoch();
    let wall_us = 1_000_000;
    let sample_rate = 48_000;
    assembly.track_output(
        sample_rate,
        AudioRenderPositionSource::Real(AudioRenderMediaAnchor {
            epoch,
            frame: 0,
            timestamp_us: 900_000,
        }),
        0,
        960,
        epoch,
    );
    assembly.observe_audio_output(&mut timeline, 480, sample_rate, wall_us, 0);
    timeline.observe_audio_output_lead(30_000, wall_us);
    timeline.record_presentation_with_target(
        Track::Audio,
        910_000,
        wall_us,
        Some(wall_us - 20_000),
    );
    assert!(
        assembly
            .output_media_position_at(wall_us, 0, epoch)
            .is_some()
    );

    // 壁時計が先へ飛んでも、単調時計で期限未満なら観測を残す
    assembly.observe_audio_output(
        &mut timeline,
        480,
        sample_rate,
        wall_us + 1_000_000,
        AUDIO_OUTPUT_STALL_US - 1,
    );
    assert_eq!(timeline.audio_delay_stats().output_lead_us, Some(30_000));
    // 壁時計が戻っても、単調時計が期限に達したら古い観測を失効させる
    assembly.observe_audio_output(
        &mut timeline,
        480,
        sample_rate,
        wall_us,
        AUDIO_OUTPUT_STALL_US,
    );
    assert_eq!(timeline.audio_delay_stats().output_lead_us, None);
    assert_eq!(timeline.delay_breakdown().audio_playout_correction_us, 0);

    assembly.observe_audio_output(
        &mut timeline,
        481,
        sample_rate,
        wall_us,
        AUDIO_OUTPUT_STALL_US + 1,
    );
    assert!(
        assembly
            .output_media_position_at(wall_us, AUDIO_OUTPUT_STALL_US + 1, epoch)
            .is_none(),
        "出力位置の進行が戻っても、古い対応から媒体位置を引かないこと"
    );
}

/// 実出力の先行量が、積んだまま鳴っていない長さから予約の先行量を引いた残差になること
#[test]
fn output_lead_measures_the_committed_lead() {
    // 積んだまま鳴っていない長さ = (4_800 - 960) サンプル = 80 ms、予約の先行量 = 40 ms
    assert_eq!(
        output_lead_us(4_800, 960, 48_000, Some(10_040_000), 10_000_000),
        Some(40_000),
        "積んだまま鳴っていない長さから予約の先行量を引いた残差を返すこと"
    );
    // 予約の終端より手前までしか積んでいなければ、残差は 0 である
    assert_eq!(
        output_lead_us(1_440, 960, 48_000, Some(10_010_000), 10_000_000),
        Some(0),
        "予約の先行量が積んだ長さを超えるときは 0 にすること"
    );
    // 鳴り終えた数が積んだ数を超えても負にしない
    assert_eq!(
        output_lead_us(960, 4_800, 48_000, Some(10_000_000), 10_000_000),
        Some(0),
        "鳴り終えた数が積んだ数を超えても負にしないこと"
    );
    assert_eq!(
        output_lead_us(4_800, 960, 0, Some(10_040_000), 10_000_000),
        None,
        "サンプルレートが 0 なら測れないこと"
    );
    assert_eq!(
        output_lead_us(4_800, 960, 48_000, None, 10_000_000),
        None,
        "まだ 1 音も並べていなければ測れないこと"
    );
}

/// drain の待ち時間が、残りの予約と余裕から決まり上限で切られること
#[test]
fn audio_drain_requests_the_remaining_reservation() {
    let now_us = 10_000_000;
    assert_eq!(
        drain_requested_us(Some(now_us + 50_000), now_us),
        150_000,
        "残りの予約に余裕 (100 ms) を足した時間を待つこと"
    );
    assert_eq!(
        drain_requested_us(None, now_us),
        100_000,
        "予約が無ければ余裕だけを待ち時間にすること"
    );
    assert_eq!(
        drain_requested_us(Some(now_us + 1_000_000), now_us),
        300_000,
        "上限 (300 ms) で切ること"
    );
    assert_eq!(
        drain_requested_us(Some(now_us - 50_000), now_us),
        100_000,
        "既に鳴り終えていれば余裕だけを待つこと"
    );
}

/// drain が予約の鳴り終わりか待ち時間の上限で終わること
#[test]
fn audio_drain_finishes_on_the_reservation_or_the_timeout() {
    let started_us = 10_000_000;
    assert!(
        drain_finished(
            started_us + 20_000,
            started_us,
            150_000,
            Some(10_010_000),
            10_020_000,
            960,
            960,
        ),
        "出力が予約の終端まで鳴らし、出力キューも空なら終えること"
    );
    assert!(
        !drain_finished(
            started_us + 20_000,
            started_us,
            150_000,
            Some(10_100_000),
            10_020_000,
            960,
            960,
        ),
        "予約の終端がまだ先なら終えないこと"
    );
    // 壁時計は予約の終端を過ぎていても、出力が鳴らした位置がそこへ届いていなければ
    // 鳴り終わったことにしない (出力が止まっている間)
    assert!(
        !drain_finished(
            started_us + 20_000,
            started_us,
            150_000,
            Some(10_010_000),
            10_005_000,
            960,
            960,
        ),
        "出力の位置が予約の終端に届いていなければ終えないこと"
    );
    assert!(
        !drain_finished(
            started_us + 20_000,
            started_us,
            150_000,
            Some(10_010_000),
            10_020_000,
            1_920,
            960,
        ),
        "出力キューが空でなければ終えないこと"
    );
    assert!(
        drain_finished(
            started_us + 150_000,
            started_us,
            150_000,
            Some(10_500_000),
            10_000_000,
            1_920,
            960,
        ),
        "待ち時間の上限に達したら終えること"
    );
}

/// 出力が鳴らした位置を、最後の予約の終わりから積んだまま鳴っていない長さを引いて求めること
#[test]
fn output_position_subtracts_the_queued_samples_from_the_reservation_end() {
    // 48 kHz で 4800 サンプル積み、960 サンプル鳴らした。残りの 3840 サンプルは 80 ms
    assert_eq!(
        output_position_us(Some(10_100_000), 4_800, 960, 48_000),
        Some(10_020_000),
        "予約の終わりから残りの 80 ms を引いた位置であること"
    );
    assert_eq!(
        output_position_us(Some(10_100_000), 960, 4_800, 48_000),
        Some(10_100_000),
        "鳴らした数が積んだ数を超えても予約の終わりより先へ進めないこと"
    );
    assert_eq!(
        output_position_us(None, 4_800, 960, 48_000),
        None,
        "まだ 1 音も並べていなければ求めないこと"
    );
    assert_eq!(
        output_position_us(Some(10_100_000), 4_800, 960, 0),
        None,
        "サンプルレートが 0 なら求めないこと"
    );
}

/// 出力の時刻に鳴るサンプルの位置を、鳴らした数から経過時間の分だけ進めて四捨五入すること
#[test]
fn output_frame_at_rounds_the_elapsed_samples() {
    assert_eq!(
        output_frame_at(960, 48_000, 10_000_000, 10_010_000),
        1_440,
        "10 ms 先は 480 サンプル先であること"
    );
    assert_eq!(
        output_frame_at(960, 48_000, 10_000_000, 9_990_000),
        480,
        "10 ms 前は 480 サンプル前であること"
    );
    // 48 kHz の 1 サンプルは約 20.8 µs。10 µs は 0.48 サンプルで 0 に、11 µs は
    // 0.528 サンプルで 1 に丸める (負の向きも同じ大きさに丸める)
    assert_eq!(output_frame_at(960, 48_000, 0, 10), 960);
    assert_eq!(output_frame_at(960, 48_000, 0, 11), 961);
    assert_eq!(output_frame_at(960, 48_000, 0, -11), 959);
}

/// TIMESTAMP の種類が壁時計のときだけ時間軸へ渡すこと
#[test]
fn wall_clock_timestamp_is_used_only_for_wall_clock_frames() {
    let frame = |timestamp_kind: TimestampKind, timestamp_us: Option<i64>| DecodedVideoFrame {
        y: Vec::new(),
        u: Vec::new(),
        v: Vec::new(),
        width: 0,
        height: 0,
        timestamp_us,
        timestamp_kind,
        decoded_us: 0,
    };
    assert_eq!(
        wall_clock_timestamp(&frame(TimestampKind::WallClock, Some(1_000))),
        Some(1_000),
        "壁時計の TIMESTAMP はそのまま使うこと"
    );
    assert_eq!(
        wall_clock_timestamp(&frame(TimestampKind::MediaTime, Some(1_000))),
        None,
        "メディア時刻の TIMESTAMP は時間軸へ渡さないこと"
    );
    assert_eq!(
        wall_clock_timestamp(&frame(TimestampKind::None, None)),
        None,
        "TIMESTAMP が無ければ渡さないこと"
    );
    assert_eq!(
        wall_clock_timestamp(&frame(TimestampKind::WallClock, None)),
        None,
        "壁時計の種類でも TIMESTAMP が無ければ渡さないこと"
    );

    let mut audio = audio_frame(960, 48_000);
    audio.pts_us = 1_234_567;
    assert_eq!(
        wall_clock_pts(&audio),
        Some(1_234_567),
        "壁時計の TIMESTAMP を持つ音は PTS を使うこと"
    );
    audio.timestamp_kind = TimestampKind::MediaTime;
    assert_eq!(
        wall_clock_pts(&audio),
        None,
        "メディア時刻の音は時間軸へ渡さないこと"
    );
}

/// 隙間の音を積むときの PTS を求めること
///
/// 直前の音を積んでいればその媒体終端を使う。まだ一度も積んでいなければ、今回の音の
/// PTS から隙間の全長だけ戻した値にする。
#[test]
fn gap_start_pts_uses_the_previous_media_end() {
    assert_eq!(
        gap_start_pts_us(Some(1_020_000), 1_030_000, 10_000),
        1_020_000,
        "直前の音の媒体終端を使うこと"
    );
    assert_eq!(
        gap_start_pts_us(None, 1_030_000, 10_000),
        1_020_000,
        "直前の音が無ければ今回の音の PTS から隙間の全長だけ戻すこと"
    );
    assert_eq!(
        gap_start_pts_us(None, 10_000, 20_000),
        -10_000,
        "隙間が音の先頭より前になるときは負の PTS になること"
    );
}

/// 出力が枯れた長さの判定が境界で正しいこと
///
/// まだ 1 音も並べていないとき (None) と、最後に並べた音の終わりより前 (負) は枯れて
/// いない。許容ちょうどから枯れたものとして数える。
#[test]
fn underrun_us_checks_the_boundaries() {
    let allowance = AUDIO_UNDERRUN_ALLOWANCE_US;
    assert_eq!(
        underrun_us(None, 10_000_000),
        None,
        "まだ 1 音も並べていなければ枯れていないこと"
    );
    assert_eq!(
        underrun_us(Some(10_000_500), 10_000_500),
        None,
        "最後の音の終わりちょうどでは枯れていないこと"
    );
    assert_eq!(
        underrun_us(Some(10_001_000), 10_000_000),
        None,
        "最後の音の終わりより前 (負) は枯れていないこと"
    );
    assert_eq!(
        underrun_us(Some(10_000_000 - (allowance - 1)), 10_000_000),
        None,
        "許容未満は枯れていないこと"
    );
    assert_eq!(
        underrun_us(Some(10_000_000 - allowance), 10_000_000),
        Some(allowance),
        "許容ちょうどから枯れたものとして数えること"
    );
    assert_eq!(
        underrun_us(Some(9_950_000), 10_000_000),
        Some(50_000),
        "過ぎた長さを枯れた長さとして返すこと"
    );
}

/// 再生開始の判定が最初の音の開始時刻で切り替わること
#[test]
fn should_start_playback_waits_for_the_first_start_time() {
    assert!(
        !should_start_playback(None, 10_000_000),
        "まだ音を積んでいなければ開始しないこと"
    );
    assert!(
        !should_start_playback(Some(10_000_001), 10_000_000),
        "最初の音の開始時刻の前は開始しないこと"
    );
    assert!(
        should_start_playback(Some(10_000_000), 10_000_000),
        "最初の音の開始時刻ちょうどで開始すること"
    );
    assert!(
        should_start_playback(Some(9_999_999), 10_000_000),
        "最初の音の開始時刻を過ぎたら開始すること"
    );
}

/// 計器が未補間の隙間とアンダーランの枯れた長さを数えること
///
/// 隙間は補間で埋まらなかった長さ (uncovered) で数え、予約できなかった前置きは
/// unrecoverable として別に数える。アンダーランは枯れている間の検出 (毎ループ) では
/// なく、枯れが明けたときに 1 回だけ数える。
#[test]
fn playout_assembly_counts_the_uncovered_gaps_and_the_underruns() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    // 隙間の全長は 20 ms、補間できたのは 10 ms、予約できなかった前置きは 5 ms という
    // 組み立てを反映する
    let arrangement = AudioPlayoutArrangement {
        start_at_us: now_us + 10_000,
        basis: AudioPlayoutBasis::Timestamp,
        duration_us: 20_000,
        target_start_us: Some(now_us + 10_000),
        arrival_us: now_us,
        compress_us: 0,
        expand_us: 0,
        conceal_us: 10_000,
        total_gap_us: 20_000,
        unrecoverable_gap_us: 5_000,
    };
    let applied = AppliedAudioPlayout {
        channels: pcm_f32_to_channels(&pcm_i16_to_f32(&audio.pcm), 1),
        gap_channels: vec![0.0; 480],
        concealed_us: 10_000,
        predicted_samples: 480,
        merged_head_samples: 96,
        head_spliced: false,
        compressed_us: 0,
        expanded_us: 0,
    };
    let play = AudioPlayoutPlay {
        arrival_us: now_us,
        target_start_us: Some(now_us + 10_000),
        start_at_us: now_us + 10_000,
        played_us: 20_000,
        basis: AudioPlayoutBasis::Timestamp,
    };
    assembly.commit(&audio, &arrangement, applied, true, play, now_us, now_us);
    let snapshot = assembly.snapshot(now_us);
    assert_eq!(snapshot.gaps, 1, "隙間を材料化したことを数えること");
    assert_eq!(
        snapshot.gap_total_us, 10_000,
        "補間で埋まらなかった長さだけを合計すること"
    );
    assert_eq!(
        snapshot.gap_max_us, 10_000,
        "補間で埋まらなかった最長の長さを記録すること"
    );
    assert_eq!(
        snapshot.unrecoverable_gaps, 1,
        "予約できなかった前置きを数えること"
    );
    assert_eq!(
        snapshot.unrecoverable_gap_total_us, 5_000,
        "予約できなかった前置きの長さを合計すること"
    );

    // 枯れている間は毎ループ検出されるが、明けたときに 1 回だけ数える
    assembly.note_underrun(5_000, 10_020_000);
    assembly.note_underrun(1_000, 10_021_000);
    let snapshot = assembly.snapshot(now_us);
    assert_eq!(snapshot.underruns, 0, "枯れている間はまだ計上しないこと");
    assembly.end_underrun(10_040_000);
    let snapshot = assembly.snapshot(now_us);
    assert_eq!(snapshot.underruns, 1, "枯れた区間を 1 回だけ数えること");
    assert_eq!(
        snapshot.underrun_total_us, 25_000,
        "枯れ始め (10_015_000) から明ける (10_040_000) までの長さを合計すること"
    );
    assert_eq!(
        snapshot.underrun_max_us, 25_000,
        "最長の枯れた区間を記録すること"
    );
    // 続けて枯れが無いループで呼んでも二重に数えない
    assembly.end_underrun(10_041_000);
    assert_eq!(
        assembly.snapshot(now_us).underruns,
        1,
        "枯れていないときに呼んで二重に数えないこと"
    );
}

/// テスト用のモノラルの音声フレームを作る (S16 interleaved)
///
/// TIMESTAMP は壁時計として扱う。テストは時間軸へ観測して予算を学ばせるためである。
fn audio_frame(frames: usize, sample_rate: u32) -> DecodedAudioFrame {
    let pcm: Vec<i16> = periodic_audio(400.0, sample_rate, frames)
        .into_iter()
        .map(|sample| (sample * 32768.0) as i16)
        .collect();
    DecodedAudioFrame {
        pcm,
        sample_rate,
        channels: 1,
        pts_us: 0,
        location: None,
        arrival_us: 0,
        decoded_us: 0,
        timestamp_kind: TimestampKind::WallClock,
    }
}

/// スケジューラの決めた隙間と詰めが音声へ適用されること
///
/// 実際のスケジューラに決定させた値で組み立てる。再生機器は使わない。
#[test]
fn playout_applies_the_gap_and_the_compression() {
    let sample_rate = 48_000;
    let mut scheduler = AudioPlayoutScheduler::new();
    // 直前の音 (30 ms) を鳴らし終えた状態にする
    let previous = PlayedAudioHistory {
        channels: vec![periodic_audio(400.0, sample_rate, 1_440)],
        sample_rate,
        media_end_pts_us: 0,
    };

    // 1 つ目は目標の時刻にそのまま鳴る (詰めも隙間も無し)
    let first = scheduler.schedule(AudioPlayoutInput {
        now_us: 990_000,
        arrival_us: 990_000,
        timestamp_us: Some(0),
        duration_us: 20_000,
        target_start_us: Some(1_000_000),
        enforce_target: true,
        delay_us: 80_000,
        arrival_delay_us: 80_000,
        presentation_delay_us: 80_000,
        stretch_min_us: None,
    });
    assert_eq!(
        first.decision(),
        AudioPlayoutDecision::Play {
            start_at_us: 1_000_000,
            basis: AudioPlayoutBasis::Timestamp,
            compress_us: 0,
            expand_us: 0,
            conceal_us: 0,
            total_gap_us: 0,
            unrecoverable_gap_us: 0,
        },
        "1 つ目は目標の時刻にそのまま鳴ること"
    );
    scheduler
        .commit(
            first,
            AudioPlayoutCommit {
                start_at_us: 1_000_000,
                played_us: 20_000,
            },
        )
        .expect("1 つ目の音を確定できること");

    // 2 つ目は 30 ms 後の TIMESTAMP なので、1 つ目の終わり (1_020_000) から
    // 10 ms の隙間が空く
    let second = scheduler.schedule(AudioPlayoutInput {
        now_us: 1_010_000,
        arrival_us: 1_010_000,
        timestamp_us: Some(30_000),
        duration_us: 20_000,
        target_start_us: Some(1_030_000),
        enforce_target: true,
        delay_us: 80_000,
        arrival_delay_us: 80_000,
        presentation_delay_us: 80_000,
        stretch_min_us: None,
    });
    let AudioPlayoutDecision::Play {
        compress_us: 0,
        conceal_us,
        total_gap_us,
        unrecoverable_gap_us,
        ..
    } = second.decision()
    else {
        panic!("2 つ目は鳴ると決まること decision={second:?}");
    };
    assert_eq!(
        total_gap_us, 10_000,
        "1 つ目の終わりから 10 ms の隙間が空くこと"
    );
    assert_eq!(conceal_us, 10_000, "隙間は補間してよい長さであること");
    assert_eq!(
        unrecoverable_gap_us, 0,
        "予約できる時刻より前の前置きは無いこと"
    );
    let audio = audio_frame(960, sample_rate);
    let applied = apply_audio_playout(
        &audio,
        Some(&previous),
        None,
        0,
        0,
        total_gap_us,
        conceal_us,
        0,
    );
    assert_eq!(applied.concealed_us, 10_000, "隙間を 10 ms 補間すること");
    assert_eq!(
        applied.gap_channels.len(),
        480,
        "材料化した隙間は 10 ms ぶんであること"
    );
    assert_eq!(applied.compressed_us, 0, "詰めは要求されていないこと");
    assert_eq!(applied.channels[0].len(), 960, "音は短くならないこと");
    scheduler.record_rendered_concealment(applied.concealed_us, 1);
    assert_eq!(
        scheduler.concealed_us(),
        10_000,
        "実際に補間した長さを返すこと"
    );
    scheduler
        .commit(
            second,
            AudioPlayoutCommit {
                start_at_us: 1_030_000,
                played_us: 20_000,
            },
        )
        .expect("2 つ目の音を確定できること");

    // 3 つ目は目標を過ぎて届く。直前の音の終わり (1_050_000) へ繋げて、遅れの分だけ詰める。
    // キューの余裕 = 1_050_000 − (1_030_000 + 10_000) = 10_000 の範囲で詰める
    let third = scheduler.schedule(AudioPlayoutInput {
        now_us: 1_030_000,
        arrival_us: 1_030_000,
        timestamp_us: Some(50_000),
        duration_us: 20_000,
        target_start_us: Some(1_020_000),
        enforce_target: true,
        delay_us: 80_000,
        arrival_delay_us: 80_000,
        presentation_delay_us: 80_000,
        stretch_min_us: None,
    });
    let AudioPlayoutDecision::Play {
        compress_us,
        total_gap_us,
        ..
    } = third.decision()
    else {
        panic!("3 つ目は鳴ると決まること decision={third:?}");
    };
    assert!(compress_us > 0, "目標を過ぎた分だけ詰めること");
    assert_eq!(
        total_gap_us, 0,
        "前の音の終わりへ繋がるため隙間は空かないこと"
    );
    let applied = apply_audio_playout(&audio, Some(&previous), None, compress_us, 0, 0, 0, 0);
    assert!(
        applied.compressed_us > 0,
        "実際に削れた長さを返すこと compressed_us={}",
        applied.compressed_us
    );
    assert!(
        applied.channels[0].len() < 960,
        "音を周期 1 つ分だけ短くすること length={}",
        applied.channels[0].len()
    );
    assert!(
        applied.gap_channels.is_empty(),
        "隙間が空かないときは材料化しないこと"
    );
    let played_us = samples_to_us(applied.channels[0].len(), sample_rate);
    scheduler
        .commit(
            third,
            AudioPlayoutCommit {
                start_at_us: 1_050_000,
                played_us,
            },
        )
        .expect("3 つ目の音を確定できること");
    assert_eq!(
        scheduler.compressed_us(),
        20_000 - played_us,
        "実際に削れた長さを返すこと"
    );
    assert_eq!(
        scheduler.compressed_us(),
        applied.compressed_us,
        "波形から削れた長さと予約の差が一致すること"
    );
}

/// 圧縮と隙間の材料化を同時に適用し、長さの合計が合うこと
///
/// 詰めた今回の音と隙間の長さの合計が「元の音の長さ + 隙間 - 詰めた長さ」になること。
/// どちらか片方だけを適用したときの長さの勘定がずれると、後続の音がその分だけ早く
/// 鳴るか遅れて鳴る。
#[test]
fn playout_applies_the_compression_and_the_gap_together() {
    let sample_rate = 48_000;
    let previous = PlayedAudioHistory {
        channels: vec![periodic_audio(400.0, sample_rate, 1_440)],
        sample_rate,
        media_end_pts_us: 0,
    };
    let audio = audio_frame(960, sample_rate);
    let applied = apply_audio_playout(&audio, Some(&previous), None, 10_000, 0, 10_000, 10_000, 0);
    assert_eq!(
        applied.gap_channels.len(),
        480,
        "隙間は要求どおり 10 ms ぶん材料化すること"
    );
    assert_eq!(
        applied.concealed_us, 10_000,
        "周期のある音から隙間を補間すること"
    );
    assert!(
        applied.compressed_us > 0,
        "要求した分のうち周期 1 つぶんを削ること compressed_us={}",
        applied.compressed_us
    );
    assert!(
        applied.channels[0].len() < 960,
        "圧縮した分だけ今回の音が短くなること length={}",
        applied.channels[0].len()
    );
    let played_us = samples_to_us(applied.channels[0].len(), sample_rate)
        + samples_to_us(applied.gap_channels.len(), sample_rate);
    assert_eq!(
        played_us,
        20_000 + 10_000 - applied.compressed_us,
        "詰めた音と隙間の合計が、元の長さ + 隙間 - 詰めた長さになること              current={} gap={} compressed_us={}",
        applied.channels[0].len(),
        applied.gap_channels.len(),
        applied.compressed_us,
    );
}

/// テスト用に、隙間を材料化せずに詰めだけを適用した結果を作る
///
/// 組み立てへ渡す値は、実際に音声へ適用した長さと同じ形にする。再生機器へ積む代わりに
/// この値をそのまま `commit` へ渡す。
fn applied_audio(audio: &DecodedAudioFrame, compressed_us: i64) -> AppliedAudioPlayout {
    let mut channels =
        pcm_f32_to_channels(&pcm_i16_to_f32(&audio.pcm), usize::from(audio.channels));
    let removed_samples = us_to_samples(compressed_us, audio.sample_rate);
    for channel in &mut channels {
        let remaining = channel.len().saturating_sub(removed_samples);
        channel.truncate(remaining);
    }
    AppliedAudioPlayout {
        channels,
        gap_channels: Vec::new(),
        concealed_us: 0,
        predicted_samples: 0,
        merged_head_samples: 0,
        head_spliced: false,
        compressed_us,
        expanded_us: 0,
    }
}

/// テスト用に、時間軸が決めた目標の時刻へ 1 つ鳴らすと予約して計器へ記録する
///
/// 再生機器を使わないため、詰めも伸長も隙間の材料化も無し (`compressed_us` と
/// `expanded_us` は 0) として反映する。
fn commit_one_play(
    assembly: &mut AudioPlayoutAssembly,
    timeline: &mut PlayoutTimeline,
    audio: &DecodedAudioFrame,
    now_us: i64,
) -> AudioPlayoutPlay {
    let (arrangement, plan) = assembly
        .arrange(timeline, audio, now_us, now_us, true)
        .expect("目標の時刻に鳴ると決まること");
    let applied = applied_audio(audio, 0);
    let AudioPlayoutDecision::Play { start_at_us, .. } = plan.decision() else {
        panic!("鳴ると決まること");
    };
    let played_us = samples_to_us(
        applied.channels.first().map_or(0, Vec::len),
        audio.sample_rate,
    );
    let play = assembly
        .scheduler
        .commit(
            plan,
            AudioPlayoutCommit {
                start_at_us,
                played_us,
            },
        )
        .expect("鳴らした音を確定できること");
    assembly.commit(audio, &arrangement, applied, false, play, now_us, now_us);
    play
}

/// 組み立てが、鳴らすと決めた音を実際に詰めた長さで計器へ記録すること
#[test]
fn playout_assembly_records_the_play_in_the_stats() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let sample_rate = 48_000;
    let arrival_us = 10_000_000;
    // 到着の記録は受信側 (run_raw_player) が行う
    timeline.observe(Track::Audio, arrival_us, 0);
    let audio = audio_frame(960, sample_rate);
    let target_us = timeline
        .present_us(Track::Audio, audio.pts_us)
        .expect("観測したので音声の目標が決まること");
    // 先に 1 つ鳴る音を並べておく。詰めるにはキューの余裕 (直前の音の終わり −
    // (今 + 最小の余裕)) が要り、直前の音が無いときは詰めないためである。この音は目標の
    // 時刻 (target_us) に間に合い、target_us + 20 ms まで鳴る。計器へは記録しない
    let (queued, queued_plan) = assembly
        .arrange(
            &mut timeline,
            &audio,
            target_us - 10_000,
            target_us - 10_000,
            true,
        )
        .expect("先に並べる音が鳴ると決まること");
    assert_eq!(queued.duration_us, 20_000, "先に並べる音の長さを返すこと");
    let AudioPlayoutDecision::Play {
        start_at_us: queued_start_us,
        ..
    } = queued_plan.decision()
    else {
        panic!("先に並べる音が鳴ると決まること");
    };
    assembly
        .scheduler
        .commit(
            queued_plan,
            AudioPlayoutCommit {
                start_at_us: queued_start_us,
                played_us: 20_000,
            },
        )
        .expect("先に並べる音を確定できること");
    // 目標の時刻に届いた音を、その時刻に予約する。直前の音の終わり (target_us + 20 ms) へ
    // 繋がるため、今から鳴らせる最も早い時刻ではなくその終わりへずれる。ずれは 20 ms で
    // あり、音の長さの半分 (10 ms) とキューの余裕 (10 ms) の小さい方の 10 ms だけ詰める
    // 要求が出る
    let (arrangement, plan) = assembly
        .arrange(&mut timeline, &audio, target_us, target_us, true)
        .expect("目標に間に合う音は鳴ると決まること");
    assert_eq!(arrangement.duration_us, 20_000, "音の長さを返すこと");
    let AudioPlayoutDecision::Play {
        start_at_us,
        compress_us,
        ..
    } = plan.decision()
    else {
        panic!("鳴ると決まること");
    };
    assert_eq!(compress_us, 10_000, "目標を過ぎた分だけ詰めること");
    // 実際に詰められた長さは要求より短い (波形の周期でしか削れない)。実際の長さだけを
    // 記録すること
    let applied = applied_audio(&audio, 5_000);
    let played_us = samples_to_us(
        applied.channels.first().map_or(0, Vec::len),
        audio.sample_rate,
    );
    let play = assembly
        .scheduler
        .commit(
            plan,
            AudioPlayoutCommit {
                start_at_us,
                played_us,
            },
        )
        .expect("詰めた後の長さで確定できること");
    assembly.commit(
        &audio,
        &arrangement,
        applied,
        false,
        play,
        target_us,
        target_us,
    );
    let snapshot = assembly.snapshot(target_us);
    assert_eq!(snapshot.played_frames, 1, "鳴らすと決めた音を計上すること");
    assert_eq!(
        snapshot.missed_frames, 0,
        "鳴らした音を鳴らさなかったことにしないこと"
    );
    assert_eq!(
        snapshot.played_us, 15_000,
        "実際に詰めた長さを反映した鳴る長さを記録すること"
    );
    assert_eq!(
        snapshot.last_target_us,
        Some(target_us),
        "鳴るはずの時刻を記録すること"
    );
    assert_eq!(
        snapshot.last_arrival_us,
        Some(target_us),
        "到着の基準を記録すること"
    );
    assert_eq!(
        snapshot.last_slack_us,
        Some(0),
        "予定に対する余裕を記録すること"
    );
    assert_eq!(
        snapshot.last_start_delay_us,
        Some(20_000),
        "到着から鳴り始めるまでを記録すること"
    );
    assert_eq!(
        snapshot.last_lateness_us,
        Some(20_000),
        "予定からどれだけ過ぎて鳴るかを記録すること"
    );
}

/// 時間圧縮と補間を周期単位では使えないサンプルレートの音だけを計器へ数えること
///
/// 96 kHz は 4 kHz へ間引くフィルタの表に無く、周期単位の時間圧縮も補間も働かない。
/// 計器の名前は moqt-js と同じだが、周期を使えない音でも線形補間へ落ちるため、
/// 「周期単位の伸縮が使えない」ことを表す。表にある 48 kHz と 24 kHz の音は数えない
/// (24 kHz と 44.1 kHz は解析用の換算に対応したため使える)。数えるだけで鳴らし方
/// (予約が返るか) を変えない。
#[test]
fn playout_assembly_counts_only_the_stretch_unavailable_sample_rates() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let arrival_us = 10_000_000;
    // 到着の記録は受信側 (run_raw_player) が行う
    timeline.observe(Track::Audio, arrival_us, 0);
    // 96 kHz の音 (10 ms で 960 サンプル) を受け取ると数える
    let audio = audio_frame(960, 96_000);
    let arrangement = assembly.arrange(&mut timeline, &audio, arrival_us, arrival_us, true);
    assert!(
        arrangement.is_some(),
        "数えるだけで鳴らし方 (予約の有無) を変えないこと"
    );
    assert_eq!(
        assembly.snapshot(arrival_us).stretch_unavailable_frames,
        1,
        "時間圧縮と補間を使えないサンプルレートの音を数えること"
    );
    // 表にある 48 kHz の音は数えない (鳴らし方も変わらない)
    let audio = audio_frame(960, 48_000);
    let arrangement = assembly.arrange(&mut timeline, &audio, arrival_us, arrival_us, true);
    assert!(
        arrangement.is_some(),
        "使えるサンプルレートの音も同じく鳴らすこと"
    );
    assert_eq!(
        assembly.snapshot(arrival_us).stretch_unavailable_frames,
        1,
        "時間圧縮と補間を使えるサンプルレートの音は数えないこと"
    );
    // 24 kHz は解析用の信号を 48 kHz の格子へ換算して周期を求めるため数えない
    let audio = audio_frame(960, 24_000);
    let arrangement = assembly.arrange(&mut timeline, &audio, arrival_us, arrival_us, true);
    assert!(arrangement.is_some(), "24 kHz の音も同じく鳴らすこと");
    assert_eq!(
        assembly.snapshot(arrival_us).stretch_unavailable_frames,
        1,
        "24 kHz の音は数えないこと"
    );
}

/// 時間軸から音声の予算と実出力の先行量を読めること
///
/// 予算は到着の揺らぎと実出力の先行量から決まり、下限と表示の遅れの上限の間に切られる。
/// 学習が済んでいない間は下限 (50 ms) になる。
#[test]
fn playout_assembly_reports_the_audio_delay_budget() {
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, 10_000_000, 0);
    let stats = timeline.audio_delay_stats();
    assert_eq!(
        stats.jitter_us, None,
        "まだ揺らぎを学習していなければ None であること"
    );
    assert_eq!(
        stats.target_us, 50_000,
        "学習が済むまでは予算の下限 (50 ms) になること"
    );
    // 実出力の先行量を 30 ms として観測する
    timeline.observe_audio_output_lead(30_000, 10_010_000);
    let stats = timeline.audio_delay_stats();
    assert_eq!(
        stats.output_lead_us,
        Some(30_000),
        "実出力の先行量が予算の内訳に入ること"
    );
    assert_eq!(
        stats.target_us, 50_000,
        "揺らぎが無ければ 30 ms は下限へ切り上げられること"
    );
}

/// 並べすぎで鳴らさないと決めた音を、理由付きで計器へ渡すこと
#[test]
fn playout_assembly_records_the_backlog_miss() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let arrival_us = 10_000_000;
    timeline.observe(Track::Audio, arrival_us, 0);
    // 目標が今から大きく先になる (並べすぎの上限を超える) TIMESTAMP の音を作る
    let mut audio = audio_frame(960, 48_000);
    audio.pts_us = 5_000_000;
    assert!(
        assembly
            .arrange(&mut timeline, &audio, arrival_us, arrival_us, true)
            .is_none(),
        "並べすぎの音は鳴らさないと決まること"
    );
    let snapshot = assembly.snapshot(arrival_us);
    assert_eq!(
        snapshot.played_frames, 0,
        "鳴らさなかった音を鳴らしたことにしないこと"
    );
    assert_eq!(snapshot.missed_frames, 1, "鳴らさなかった音を計上すること");
    assert_eq!(
        snapshot.missed_us, 20_000,
        "鳴らさなかった長さを計上すること"
    );
    assert_eq!(
        snapshot.missed_by_reason.backlog,
        AudioMissTotal {
            count: 1,
            duration_us: 20_000,
        },
        "並べすぎとして理由別に数えること"
    );
    assert_eq!(
        snapshot.recent_misses.first().map(|miss| miss.reason),
        Some(AudioMissReason::Backlog),
        "直近の捨ての理由が並べすぎであること"
    );
}

/// 鳴らす準備に失敗した音を、理由付きで計器へ記録すること
#[test]
fn playout_assembly_records_the_error_miss() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    let (arrangement, _) = assembly
        .arrange(&mut timeline, &audio, now_us, now_us, true)
        .expect("目標の時刻に鳴ると決まること");
    // 再生機器へ積む要求が失敗した場合に相当する
    assembly.record_error(&arrangement, now_us);
    let snapshot = assembly.snapshot(now_us);
    assert_eq!(
        snapshot.played_frames, 0,
        "積めなかった音を鳴らしたことにしないこと"
    );
    assert_eq!(
        snapshot.missed_by_reason.error,
        AudioMissTotal {
            count: 1,
            duration_us: 20_000,
        },
        "準備の失敗として理由別に数えること"
    );
}

/// 再生を止めたときに、予約したまま鳴らなかった音を記録すること
///
/// 再生機器を閉じると予約済みの音は鳴らないまま切り捨てられる。ここで数えないと
/// この分はどの統計にも現れない。
#[test]
fn playout_assembly_records_the_stopped_audio() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    let play = commit_one_play(&mut assembly, &mut timeline, &audio, now_us);
    assert!(
        play.start_at_us > now_us,
        "まだ鳴り始めていない音を予約していること"
    );
    // 鳴り始める前に止める。予約した長さの全体が鳴らなかった分になる
    assembly.record_stopped(now_us, now_us);
    assert_eq!(
        assembly.snapshot(now_us).missed_by_reason.stopped,
        AudioMissTotal {
            count: 1,
            duration_us: 20_000,
        },
        "予約したまま鳴り始めなかった音を止めた分として数えること"
    );
    // 鳴り始めている音は、残りの長さだけを数える
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    timeline.observe(Track::Audio, now_us, 0);
    let play = commit_one_play(&mut assembly, &mut timeline, &audio, now_us);
    assembly.record_stopped(play.start_at_us + 10_000, play.start_at_us + 10_000);
    assert_eq!(
        assembly.snapshot(now_us).missed_by_reason.stopped,
        AudioMissTotal {
            count: 1,
            duration_us: 10_000,
        },
        "鳴り始めている音は残りの長さだけを数えること"
    );
}

/// 再同期後の伸長を確定し、実際に積んだ長さで予約の終端を確定すること
///
/// 到着基準で再同期した直後は、遅れて到着した音を伸ばして深さを戻す。実際に伸ばした
/// 長さを返し、積んだ波形の長さで予約の終端を確定する。
#[test]
fn playout_assembly_confirms_the_expansion_and_the_playout_end() {
    let sample_rate = 48_000;
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    // 音声だけの購読として、目標の時刻ではなく到着基準で並ばせる
    assembly.set_audio_only(true);
    let first_arrival_us = 10_000_000;
    let audio = audio_frame(960, sample_rate);
    let (_, first_plan) = assembly
        .arrange(
            &mut timeline,
            &audio,
            first_arrival_us,
            first_arrival_us,
            true,
        )
        .expect("1 音目は到着基準で鳴ると決まること");
    let AudioPlayoutDecision::Play {
        start_at_us: first_start_us,
        ..
    } = first_plan.decision()
    else {
        panic!("1 音目は鳴ると決まること");
    };
    assembly
        .scheduler
        .commit(
            first_plan,
            AudioPlayoutCommit {
                start_at_us: first_start_us,
                played_us: 20_000,
            },
        )
        .expect("1 音目を確定できること");
    // 2 音目は到着が遅れ、到着基準へ再同期したうえで伸長を要求する
    let second_arrival_us = first_arrival_us + 160_000;
    let mut second = audio_frame(960, sample_rate);
    second.pts_us = 20_000;
    let (arrangement, second_plan) = assembly
        .arrange(
            &mut timeline,
            &second,
            second_arrival_us,
            second_arrival_us,
            true,
        )
        .expect("2 音目も到着基準で鳴ると決まること");
    let AudioPlayoutDecision::Play {
        start_at_us,
        expand_us,
        ..
    } = second_plan.decision()
    else {
        panic!("2 音目は鳴ると決まること");
    };
    assert!(
        expand_us > 0,
        "再同期の直後は伸長を要求すること expand_us={expand_us}"
    );
    // 実際に 2.5 ms (120 サンプル) 伸びたものとして確定する
    let mut applied = applied_audio(&second, 0);
    for channel in &mut applied.channels {
        channel.extend(std::iter::repeat_n(0.0f32, 120));
    }
    applied.expanded_us = 2_500;
    let played_us = samples_to_us(applied.channels.first().map_or(0, Vec::len), sample_rate);
    let play = assembly
        .scheduler
        .commit(
            second_plan,
            AudioPlayoutCommit {
                start_at_us,
                played_us,
            },
        )
        .expect("伸ばした後の長さで確定できること");
    let expected_end_us = play.start_at_us.saturating_add(play.played_us);
    assembly.commit(
        &second,
        &arrangement,
        applied,
        false,
        play,
        second_arrival_us,
        second_arrival_us,
    );
    assert_eq!(
        assembly.scheduler.expanded_us(),
        2_500,
        "実際に伸ばした長さを累積へ反映すること"
    );
    assert_eq!(
        assembly.scheduler.last_end_us(),
        Some(expected_end_us),
        "実際に積んだ長さで予約の終端を確定すること"
    );
}

/// 計器と時間軸の値がログの文字列に出ること
#[test]
fn audio_playout_log_reports_the_instrument() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    commit_one_play(&mut assembly, &mut timeline, &audio, now_us);
    // 理由別の捨て (並べすぎ) も混ぜる
    let mut late_audio = audio_frame(960, 48_000);
    late_audio.pts_us = 5_000_000;
    assert!(
        assembly
            .arrange(&mut timeline, &late_audio, now_us, now_us, true)
            .is_none(),
        "並べすぎの音は鳴らさないと決まること"
    );
    let line = assembly.log_fields(&timeline, now_us);
    for key in [
        "audio_only=",
        "jitter_ms=",
        "peak_jitter_ms=",
        "output_lead_ms=",
        "target_ms=",
        "deadband_ms=",
        "expanded_ms=",
        "starvations=",
        "gaps=",
        "gap_ms=",
        "gap_max_ms=",
        "unrecoverable_gaps=",
        "unrecoverable_gap_ms=",
        "underruns=",
        "underrun_ms=",
        "arrival_depth_ms=",
        "last_target_us=",
        "last_arrival_us=",
        "last_start_us=",
        "slack_p50_p95=",
        "start_delay_p50_p95=",
        "lateness_p50_p95=",
        "missed_backlog=",
        "missed_stopped=",
        "audio_playout_correction=",
        "drain=",
    ] {
        assert!(line.contains(key), "ログに {key} が出ること line={line}");
    }
}

/// 音声だけの購読では、ログにその状態と 50 ms の予算が出ること
#[test]
fn audio_playout_log_reports_the_audio_only_budget() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.set_audio_only(true);
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    commit_one_play(&mut assembly, &mut timeline, &audio, now_us);
    let line = assembly.log_fields(&timeline, now_us);
    assert!(
        line.contains("audio_only=true"),
        "音声だけの購読であることがログに出ること line={line}"
    );
    assert!(
        line.contains("target_ms=50"),
        "音声だけの購読でも予算の下限 (50 ms) を使うこと line={line}"
    );
    assert!(
        line.contains("deadband_ms=20"),
        "揺らぎの学習が済むまでは既定の不感帯 (20 ms) を使うこと line={line}"
    );
}

/// 音声だけの購読では、到着基準の再生の遅れを 50 ms に固定すること
///
/// 映像に合わせる相手がいないため、揺らぎと先行量から学習した値ではなく、固定の
/// 50 ms を使う。
#[test]
fn playout_assembly_uses_the_audio_only_arrival_floor() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.set_audio_only(true);
    let arrival_us = 10_000_000;
    timeline.observe(Track::Audio, arrival_us, 0);
    let audio = audio_frame(960, 48_000);
    let (arrangement, plan) = assembly
        .arrange(&mut timeline, &audio, arrival_us, arrival_us, false)
        .expect("音声だけの購読でも鳴ると決まること");
    assert_eq!(
        arrangement.start_at_us, 10_050_000,
        "到着 + 50 ms から鳴らすこと (学習した値ではなく下限を使う)"
    );
    let AudioPlayoutDecision::Play { basis, .. } = plan.decision() else {
        panic!("鳴ると決まること");
    };
    assert_eq!(
        basis,
        AudioPlayoutBasis::Arrival,
        "音声だけの購読では到着基準で並べること"
    );
}

/// 音声の到着の揺らぎと実出力の先行量を時間軸へ学習させる
///
/// 100 ms 間隔で 60 音を観測する。オフセット (到着の壁時計 − TIMESTAMP) を 0 と 40 ms で
/// 交互に振り、基準 (10 秒窓の最小値) から 40 ms の揺らぎを作る。最後に実出力の先行量を
/// 30 ms として観測する。
fn learn_audio_delay(timeline: &mut PlayoutTimeline) -> i64 {
    let start_us = 10_000_000;
    let interval_us = 100_000;
    let base_offset_us = 10_000_000;
    let jitter_us = 40_000;
    for index in 0..60i64 {
        let arrival_us = start_us + index * interval_us;
        let offset_us = base_offset_us + if index % 2 == 0 { 0 } else { jitter_us };
        timeline.observe(Track::Audio, arrival_us, arrival_us - offset_us);
    }
    timeline.observe_audio_output_lead(30_000, start_us + 59 * interval_us);
    timeline
        .playout_delay_us()
        .expect("揺らぎと先行量を学習したので予算が決まること")
}

/// 予約済みより古い媒体の音は、新しい音の後ろへ追記せず古い媒体として捨てること
///
/// 出力は FIFO であり、積んだ区間へは差し込めない。古い音を追記すると媒体位置が戻る
/// ため、スケジューラの捨てた数と計器の `StaleMedia` に数えて捨てる。
#[test]
fn playout_assembly_drops_older_media_as_stale() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let now_us = 10_000_000;
    let mut newer = audio_frame(960, 48_000);
    newer.pts_us = 40_000;
    let media = assembly
        .admit_media(&mut timeline, &newer, 20_000, now_us)
        .expect("最初の音は追記してよいこと");
    let play = commit_one_play(&mut assembly, &mut timeline, &newer, now_us);
    assembly.reservations.commit_append(
        media.as_ref(),
        play.start_at_us,
        play.played_us,
        play.basis,
    );

    // 予約した音より前の媒体時刻の音が後から届いた
    let mut older = audio_frame(960, 48_000);
    older.pts_us = 0;
    assert!(
        assembly
            .admit_media(&mut timeline, &older, 20_000, now_us)
            .is_none(),
        "予約済みより古い媒体は捨てること"
    );
    assert_eq!(
        assembly.scheduler.drops(),
        1,
        "スケジューラの捨てた数に入れること"
    );
    assert_eq!(
        assembly.snapshot(now_us).missed_by_reason.stale_media,
        AudioMissTotal {
            count: 1,
            duration_us: 20_000,
        },
        "古い媒体として計器へ数えること"
    );
    assert_eq!(
        assembly.scheduler.last_end_us(),
        Some(play.start_at_us + play.played_us),
        "捨てた音で予約の位置を進めないこと"
    );

    // 予約した音の後に続く媒体は追記してよい
    let mut next = audio_frame(960, 48_000);
    next.pts_us = 60_000;
    assert!(
        assembly
            .admit_media(&mut timeline, &next, 20_000, now_us)
            .is_some(),
        "続く媒体は追記してよいこと"
    );
}

/// 位置の進んだ時計の段差を、直前に時刻の無い音があっても観測すること
#[test]
fn located_audio_rebases_the_timeline_after_a_timestamp_step() {
    use shiguredo_moqt::message::common::Location;

    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let mut audio = audio_frame(960, 48_000);
    let first_pts_us = 10_000_000;
    let duration_us = 20_000;
    for object_id in 0..3 {
        audio.pts_us = first_pts_us + object_id as i64 * duration_us;
        audio.decoded_us = audio.pts_us + 10_000;
        audio.location = Some(Location {
            group_id: 1,
            object_id,
        });
        let media = assembly
            .admit_media(&mut timeline, &audio, duration_us, audio.decoded_us)
            .expect("位置が進む音は追記すること");
        assembly.reservations.commit_append(
            media.as_ref(),
            audio.decoded_us + 50_000,
            duration_us,
            AudioPlayoutBasis::Timestamp,
        );
    }

    // 時刻の無い入力で直前の予約には位置が残らないが、配送済みの位置は比較に使える
    audio.timestamp_kind = TimestampKind::None;
    audio.location = Some(Location {
        group_id: 1,
        object_id: 3,
    });
    audio.decoded_us += duration_us;
    let untimed = assembly
        .admit_media(&mut timeline, &audio, duration_us, audio.decoded_us)
        .expect("時刻の無い音は追記すること");
    assembly.reservations.commit_append(
        untimed.as_ref(),
        audio.decoded_us + 50_000,
        duration_us,
        AudioPlayoutBasis::Arrival,
    );

    // 時計の補正で TIMESTAMP だけが 2.5 秒戻る。後続の Object なので再基準化できる
    audio.timestamp_kind = TimestampKind::WallClock;
    audio.location = Some(Location {
        group_id: 1,
        object_id: 4,
    });
    audio.decoded_us += duration_us;
    audio.pts_us = audio.decoded_us - 10_000 - 2_500_000;
    let old_epoch = timeline.audio_presentation_epoch();
    let media = assembly
        .admit_media(&mut timeline, &audio, duration_us, audio.decoded_us)
        .flatten()
        .expect("配送順の進んだ時計の段差は追記すること");
    assert_eq!(
        media.epoch,
        old_epoch + 1,
        "予約には観測後の世代を付けること"
    );
    assembly.reservations.commit_append(
        Some(&media),
        audio.decoded_us + 50_000,
        duration_us,
        AudioPlayoutBasis::Timestamp,
    );

    // 古い Object が遅着した。補正前の TIMESTAMP の方が大きくても再基準化しない
    audio.location = Some(Location {
        group_id: 1,
        object_id: 2,
    });
    audio.pts_us = first_pts_us + 2 * duration_us;
    audio.decoded_us += duration_us;
    assert!(
        assembly
            .admit_media(&mut timeline, &audio, duration_us, audio.decoded_us)
            .is_none()
    );
    assert_eq!(
        timeline.audio_presentation_epoch(),
        media.epoch,
        "遅着は観測しないこと"
    );
}

/// 映像を選ぶ目標を、その提示時刻に鳴る音声の媒体位置で補正すること
///
/// 補正は表示周期の半分と 20 ms の小さい方までであり、出力が止まっている間と
/// `targetLatency` を指定しているときは補正しない。
#[test]
fn video_selection_target_follows_the_sounding_audio_position() {
    let mut timeline = PlayoutTimeline::new();
    // 音声と映像を同じ経路の遅れ (50 ms) で 20 ms ごとに観測し、基準を共有させる
    let base_offset_us = 50_000;
    let mut wall_us = 10_000_000;
    for _ in 0..100 {
        timeline.observe(Track::Audio, wall_us, wall_us - base_offset_us);
        timeline.observe(Track::Video, wall_us, wall_us - base_offset_us);
        wall_us += 20_000;
    }
    assert!(timeline.sharing_bases(), "基準を共有していること");

    let mut assembly = AudioPlayoutAssembly::new();
    assembly.started = true;
    let epoch = timeline.audio_presentation_epoch();
    // 出力の位置 0 から 100 ms 分 (48 kHz で 4800 サンプル)、媒体時刻 5 秒から始まる
    // 未加工の実音を積んだ
    let media_start_us = 5_000_000;
    assembly.track_output(
        48_000,
        AudioRenderPositionSource::Real(AudioRenderMediaAnchor {
            epoch,
            frame: 0,
            timestamp_us: media_start_us,
        }),
        0,
        4_800,
        epoch,
    );
    // 960 サンプル (20 ms) を鳴らし終えた
    let refresh_us = 16_000;
    let played_samples = 960;
    // 1 ms 先 (48 サンプル先) の目標に鳴るのは、媒体時刻 5 秒 + 21 ms の音である。
    // その媒体時刻の映像の提示時刻より 3 ms 前を目標にする
    let audio_presentation_us = timeline
        .present_us(Track::Video, media_start_us + 21_000)
        .expect("映像の提示時刻が決まること");
    let target_us = audio_presentation_us - 3_000;
    let now_us = target_us - 1_000;
    let monotonic_us = 10_000;
    assembly.observe_audio_output(&mut timeline, played_samples, 48_000, now_us, monotonic_us);
    assert_eq!(
        assembly.video_selection_target_us(&timeline, target_us, refresh_us, monotonic_us, false),
        audio_presentation_us,
        "鳴っている音声の媒体位置に合う提示時刻へ寄せること"
    );
    // 補正の上限は表示周期の半分 (8 ms)
    let far_target_us = audio_presentation_us + 30_000;
    let far_now_us = far_target_us - 1_000;
    let far_monotonic_us = monotonic_us + 33_000;
    assembly.observe_audio_output(
        &mut timeline,
        played_samples + 1,
        48_000,
        far_now_us,
        far_monotonic_us,
    );
    assert_eq!(
        assembly.video_selection_target_us(
            &timeline,
            far_target_us,
            refresh_us,
            far_monotonic_us,
            false
        ),
        far_target_us - 8_000,
        "補正は表示周期の半分までにすること"
    );
    // 出力の再生位置が 250 ms 以上進んでいなければ補正しない
    assert_eq!(
        assembly.video_selection_target_us(
            &timeline,
            far_target_us,
            refresh_us,
            far_monotonic_us + AUDIO_OUTPUT_STALL_US,
            false,
        ),
        far_target_us,
        "出力が止まっている間は補正しないこと"
    );
    // targetLatency の指定が 0 ms でも、音声出力による選択補正は行わない
    timeline.set_target_latency_ms(0);
    assert_eq!(
        assembly.video_selection_target_us(
            &timeline,
            far_target_us,
            refresh_us,
            far_monotonic_us,
            true
        ),
        far_target_us,
        "targetLatency の指定があるときは補正しないこと"
    );
}

/// 映像を購読しているときは、揺らぎと先行量から学習した予算で目標の時刻を守ること
#[test]
fn playout_assembly_uses_the_learned_audio_delay() {
    let mut timeline = PlayoutTimeline::new();
    // 揺らぎ 40 ms と実出力の先行量 30 ms から、予算は 70 ms になる
    let learned_us = learn_audio_delay(&mut timeline);
    assert_eq!(
        learned_us, 70_000,
        "揺らぎと先行量を足した予算になること actual={learned_us}"
    );
    let mut assembly = AudioPlayoutAssembly::new();
    let audio = audio_frame(960, 48_000);
    let now_us = 10_000_000;
    let (arrangement, _) = assembly
        .arrange(&mut timeline, &audio, now_us, now_us, true)
        .expect("目標の時刻に鳴ると決まること");
    assert_eq!(
        arrangement.basis,
        AudioPlayoutBasis::Timestamp,
        "映像を購読しているときは目標の時刻を守ること"
    );
    assert_eq!(
        arrangement.target_start_us,
        Some(10_070_000),
        "TIMESTAMP の基準の遅れ (10 s) に予算 (70 ms) を足した時刻が目標になること"
    );
    assert_eq!(
        arrangement.start_at_us, 10_070_000,
        "目標の時刻から鳴らすこと"
    );
}

/// 音声だけの購読では、目標の時刻を守らず到着基準で並べること
#[test]
fn playout_assembly_does_not_enforce_the_target_for_audio_only() {
    let arrival_us = 10_000_000;
    let audio = audio_frame(960, 48_000);

    // 映像を購読しているときは目標の時刻を守る
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    timeline.observe(Track::Audio, arrival_us, 0);
    let (arrangement, plan) = assembly
        .arrange(&mut timeline, &audio, arrival_us, arrival_us, true)
        .expect("映像を購読していれば鳴ると決まること");
    let AudioPlayoutDecision::Play { basis, .. } = plan.decision() else {
        panic!("鳴ると決まること");
    };
    assert_eq!(
        basis,
        AudioPlayoutBasis::Timestamp,
        "映像を購読しているときは目標の時刻を守ること"
    );
    assert_eq!(
        arrangement.start_at_us, 10_050_000,
        "目標の時刻 (基準の遅れ + 予算の下限) から鳴らすこと"
    );

    // 音声だけの購読では到着基準で並べる
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.set_audio_only(true);
    timeline.observe(Track::Audio, arrival_us, 0);
    let (arrangement, plan) = assembly
        .arrange(&mut timeline, &audio, arrival_us, arrival_us, true)
        .expect("音声だけの購読でも鳴ると決まること");
    let AudioPlayoutDecision::Play { basis, .. } = plan.decision() else {
        panic!("鳴ると決まること");
    };
    assert_eq!(
        basis,
        AudioPlayoutBasis::Arrival,
        "音声だけの購読では目標の時刻を守らないこと"
    );
    assert_eq!(
        arrangement.start_at_us, 10_050_000,
        "到着 + 50 ms の下限から鳴らすこと"
    );
}

/// 到着基準の最初の音が、到着 (今) から予算の 50 ms 後ろへ置かれること
///
/// scheduler の `arrival_us` は `now_us` と同じ壁時計の軸である。到着の基準に媒体の
/// PTS を渡すと基準と表示の遅れの分だけ過去の値になり、最初の音が最小の余裕 (10 ms)
/// まで押し上げられる。到着基準の遅れ・余裕・予定からの遅れが予算 (50 ms) と整合する
/// ことを確かめる。
#[test]
fn playout_assembly_places_the_arrival_based_sound_by_the_budget() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.set_audio_only(true);
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    let play = commit_one_play(&mut assembly, &mut timeline, &audio, now_us);
    assert_eq!(
        play.basis,
        AudioPlayoutBasis::Arrival,
        "音声だけの購読では到着基準で並べること"
    );
    assert_eq!(
        play.arrival_us, now_us,
        "到着の基準が今の壁時計であること (媒体の PTS ではない)"
    );
    assert_eq!(
        play.start_at_us,
        now_us + 50_000,
        "到着から予算の 50 ms 後ろへ置くこと (最小の余裕 10 ms へ押し上げられない)"
    );
    let snapshot = assembly.snapshot(now_us);
    assert_eq!(
        snapshot.last_slack_us,
        Some(50_000),
        "予定に対する余裕が到着の予算 (50 ms) と一致すること"
    );
    assert_eq!(
        snapshot.last_start_delay_us,
        Some(50_000),
        "到着から鳴り始めるまでが到着の予算 (50 ms) と一致すること"
    );
    assert_eq!(
        snapshot.last_lateness_us,
        Some(0),
        "到着基準の予算どおりに並ぶため、予定からの遅れは 0 であること"
    );
}

/// 履歴には実際に鳴らした実音だけを残し、材料化した隙間の音は入れないこと
#[test]
fn playout_assembly_does_not_remember_the_materialized_gap() {
    let mut timeline = PlayoutTimeline::new();
    let mut assembly = AudioPlayoutAssembly::new();
    let now_us = 10_000_000;
    timeline.observe(Track::Audio, now_us, 0);
    let audio = audio_frame(960, 48_000);
    let (arrangement, _) = assembly
        .arrange(&mut timeline, &audio, now_us, now_us, true)
        .expect("目標の時刻に鳴ると決まること");
    // 実音 20 ms と、材料化した隙間の音 (目印として -123.0 を入れる) を渡す
    let applied = AppliedAudioPlayout {
        channels: pcm_f32_to_channels(&pcm_i16_to_f32(&audio.pcm), 1),
        gap_channels: vec![-123.0f32; 480],
        concealed_us: 0,
        predicted_samples: 0,
        merged_head_samples: 0,
        head_spliced: false,
        compressed_us: 0,
        expanded_us: 0,
    };
    let play = AudioPlayoutPlay {
        arrival_us: now_us,
        target_start_us: Some(now_us + 10_000),
        start_at_us: now_us + 10_000,
        played_us: 20_000,
        basis: AudioPlayoutBasis::Timestamp,
    };
    assembly.commit(&audio, &arrangement, applied, true, play, now_us, now_us);
    let history = assembly
        .real_audio_history
        .as_ref()
        .expect("実音を履歴へ残すこと");
    assert_eq!(history.channels[0].len(), 960, "実音 20 ms だけを残すこと");
    assert_eq!(
        history.media_end_pts_us, 20_000,
        "実音の媒体終端を履歴の終端にすること"
    );
    assert!(
        history.channels[0].iter().all(|sample| *sample != -123.0),
        "材料化した隙間の音を履歴へ入れないこと"
    );
}

/// 鳴らせない復号出力を、時間軸へ観測する前に失敗として数えること
#[test]
fn empty_decoded_audio_is_rejected_before_observation() {
    let now_us = 10_000_000;
    let audio = audio_frame(960, 48_000);
    assert!(has_audio_frames(&audio), "通常の音声は鳴らせること");

    let mut empty = audio_frame(960, 48_000);
    empty.pcm.clear();
    assert!(!has_audio_frames(&empty), "空の PCM は鳴らせないこと");

    let mut no_channels = audio_frame(960, 48_000);
    no_channels.channels = 0;
    assert!(
        !has_audio_frames(&no_channels),
        "チャンネル数 0 は鳴らせないこと"
    );

    let mut no_rate = audio_frame(960, 48_000);
    no_rate.sample_rate = 0;
    assert!(
        !has_audio_frames(&no_rate),
        "サンプルレート 0 は鳴らせないこと"
    );

    // 空の復号出力は、長さ 0 の失敗として件数だけを記録する
    let mut assembly = AudioPlayoutAssembly::new();
    assembly.record_invalid_decode(now_us);
    let snapshot = assembly.snapshot(now_us);
    assert_eq!(
        snapshot.played_frames, 0,
        "鳴らせない音を鳴らしたことにしないこと"
    );
    assert_eq!(snapshot.missed_frames, 1, "鳴らせない音を計上すること");
    assert_eq!(
        snapshot.missed_by_reason.error,
        AudioMissTotal {
            count: 1,
            duration_us: 0,
        },
        "長さが分からない失敗として理由別に数えること"
    );
}
