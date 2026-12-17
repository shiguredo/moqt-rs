//! 音声と映像の共通の時間軸のテスト
//!
//! moqt-js の `timeline.test.ts` / `timelineLowLatency.test.ts` の意図を、マイクロ秒の
//! 整数で動く [`PlayoutTimeline`] の公開 API に対して固定する。表示時刻の式
//! (TIMESTAMP + 基準の遅れ + 表示の遅れ)、音声の自動予算 (直近 2 秒の揺らぎの百分位と
//! 繰り返す遅着の推定の大きい方に直近 1 秒の実出力先行量の p95 を足し、下限と表示の遅れの
//! 上限の間に切る)、`targetLatency` を総遅延として扱う計算、A/V 同期の不感帯と補償の上限、
//! 基準を共有しない判定 (差・ドリフト・保持)、追いつきの除外、同期の根拠の鮮度 (失効、
//! 戻ってきたトラックの確かめ直し、停止した相手への補償の戻し方)、音声の出力位置との
//! 照合を確かめる。
//!
//! PBT (観測の任意の列に対する不変条件) は `pbt/tests/prop_playout/timeline.rs` が固定する。

use shiguredo_moqt::playout::output_sync::{AudioOutputMediaPosition, AudioOutputSkew};
use shiguredo_moqt::playout::render_position::AudioRenderedKind;
use shiguredo_moqt::playout::timeline::{
    PlayoutTimeline, TIMELINE_ARRIVAL_DELAY_US, TIMELINE_AUDIO_DELAY_FLOOR_US,
    TIMELINE_BASE_DIFFERENCE_RECENT_WINDOW_US, TIMELINE_BASE_DRIFT_CONFIRM_US,
    TIMELINE_BASE_DRIFT_US, TIMELINE_BASE_UNSHARED_HOLD_US, TIMELINE_BASE_UNSHARED_RELEASE_US,
    TIMELINE_DISCONTINUITY_US, TIMELINE_JITTER_WINDOW_US, TIMELINE_MAX_COMPENSATED_DIFFERENCE_US,
    TIMELINE_MAX_PRESENTATION_DELAY_MS, TIMELINE_MIN_BASE_DIFFERENCE_MS,
    TIMELINE_MIN_COMPRESSION_DEADBAND_US, TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM,
    TIMELINE_QUEUE_HEADROOM_FRAMES, TIMELINE_SKEW_WINDOW_US, TIMELINE_SYNC_MIN_DELTA_US,
    TIMELINE_SYNC_OBSERVATION_MIN_LIFETIME_US, TIMELINE_WINDOW_US, TimelineConfig, Track,
    UnsharedReason, audio_arrival_delay_us, playout_delay_percentile, playout_queue_cap_us,
    sync_compensation_limit_us,
};

/// 送信側の壁時計 (Unix epoch マイクロ秒)。メディア時刻 0 の TIMESTAMP にする
const EPOCH_US: i64 = 1_790_263_445_000_000;

/// 30 fps のフレーム間隔 (マイクロ秒)
const FRAME_US: i64 = 1_000_000 / 30;

/// 120 fps のフレーム間隔 (マイクロ秒)
const FAST_FRAME_US: i64 = 1_000_000 / 120;

/// 表示待ちのキューの上限 (枚)。[`TimelineConfig`] の既定値と同じ値にする
const MAX_QUEUED_FRAMES: usize = 24;

/// 丸めの差を許す幅 (マイクロ秒)
///
/// moqt-js はミリ秒の浮動小数、本実装はマイクロ秒の整数で計算する。判定に影響しない
/// 1 マイクロ秒未満の差と、テストが与えたフレーム間隔と実装が測った間隔の差だけを許す。
const TOLERANCE_US: i64 = 10;

/// 音声の TIMESTAMP が壁時計から遅れる速さ (毎秒マイクロ秒)。実測 (336 秒で 16027 ms)
const DRIFT_US_PER_SECOND: i64 = 48_000;

/// メディア時刻のフレームの TIMESTAMP (Unix epoch マイクロ秒)
fn timestamp_of(media_us: i64) -> i64 {
    EPOCH_US + media_us
}

/// 表示時刻を求める時間軸を作る
fn create_timeline() -> PlayoutTimeline {
    PlayoutTimeline::new()
}

/// 表示時刻 (Unix epoch マイクロ秒) を求める
fn wall_us_of(timeline: &PlayoutTimeline, track: Track, media_us: i64) -> i64 {
    timeline
        .present_us(track, timestamp_of(media_us))
        .expect("表示時刻が決まること")
}

/// 2 つのトラックの表示の遅れの差 (マイクロ秒)
fn presentation_delay_gap_us(timeline: &PlayoutTimeline) -> i64 {
    let breakdown = timeline.delay_breakdown();
    breakdown
        .audio
        .presentation_delay_us
        .expect("音声の表示の遅れが決まること")
        - breakdown
            .video
            .presentation_delay_us
            .expect("映像の表示の遅れが決まること")
}

/// 音声も映像も同一の時刻に観測する (揺らぎ 0)
fn observe_pair(timeline: &mut PlayoutTimeline, wall_us: i64, media_us: i64) {
    timeline.observe(Track::Audio, wall_us, timestamp_of(media_us));
    timeline.observe(Track::Video, wall_us, timestamp_of(media_us));
}

/// 音声と映像の到着列 (どちらも揺らぎ 0、音声は 5 個に 1 個が 40 ms 遅れ) を与える
///
/// 音声は 20 ms ごと (Opus)、映像は 30 fps。`duration_us` の間、実時間どおりに届く。
fn observe_both_streams(timeline: &mut PlayoutTimeline, duration_us: i64) {
    let mut arrivals: Vec<(i64, Track, i64)> = Vec::new();
    let mut index = 0i64;
    while index * 20_000 < duration_us {
        let media_us = index * 20_000;
        let jitter_us = if index % 5 == 4 { 40_000 } else { 0 };
        arrivals.push((EPOCH_US + media_us + jitter_us, Track::Audio, media_us));
        index += 1;
    }
    let mut index = 0i64;
    while index * FRAME_US < duration_us {
        let media_us = index * FRAME_US;
        arrivals.push((EPOCH_US + media_us, Track::Video, media_us));
        index += 1;
    }
    arrivals.sort_by_key(|(at_us, _, _)| *at_us);
    for (at_us, track, media_us) in arrivals {
        timeline.observe(track, at_us, timestamp_of(media_us));
    }
}

/// 音声 50 fps と映像 30 fps の到着列を 10 秒分与える
///
/// `extra_delay_us` はトラックとフレーム番号から追加の到着遅れを返す。到着は単調に進め、
/// 復号の出力は各トラックの媒体順を守る。音声には実出力の先行量 43 ms も与える。
fn drive_low_latency(timeline: &mut PlayoutTimeline, extra_delay_us: impl Fn(Track, usize) -> i64) {
    let mut events: Vec<(i64, Track, i64)> = Vec::new();
    for (track, frequency) in [(Track::Audio, 50usize), (Track::Video, 30usize)] {
        let mut previous_arrival_us = i64::MIN / 2;
        for index in 0..frequency * 10 {
            let media_us = 1_000_000 + index as i64 * 1_000_000 / frequency as i64;
            let arrival_us = (previous_arrival_us + 100)
                .max(EPOCH_US + media_us + 20_000 + extra_delay_us(track, index));
            previous_arrival_us = arrival_us;
            events.push((arrival_us, track, media_us));
        }
    }
    events.sort_by_key(|(arrival_us, _, _)| *arrival_us);
    for (arrival_us, track, media_us) in events {
        timeline.observe(track, arrival_us, timestamp_of(media_us));
        if track == Track::Audio {
            timeline.observe_audio_output_lead(43_000, arrival_us);
        }
    }
}

/// 音声の TIMESTAMP だけが壁時計から遅れていく到着列を与える (実測)
///
/// 音声と映像はどちらも揺らぎ 0 で同じ時刻に届く。音声の TIMESTAMP だけが毎秒
/// [`DRIFT_US_PER_SECOND`] ずつ壁時計から遅れる。返り値は最後に観測したメディア時刻。
fn observe_drifted_streams(timeline: &mut PlayoutTimeline, frame_us: i64, duration_us: i64) -> i64 {
    let mut media_us = 0i64;
    while media_us < duration_us {
        let observed_at_us = EPOCH_US + media_us;
        timeline.observe(Track::Video, observed_at_us, timestamp_of(media_us));
        // 音声の TIMESTAMP は毎秒 [`DRIFT_US_PER_SECOND`] ずつ古くなる。整数の切り捨てで
        // 1 µs 未満の差が出るが、判定に影響しない
        let drift_us = media_us.saturating_mul(DRIFT_US_PER_SECOND) / 1_000_000;
        timeline.observe(
            Track::Audio,
            observed_at_us,
            timestamp_of(media_us.saturating_sub(drift_us)),
        );
        media_us += frame_us;
    }
    media_us
}

/// 音声の開始時は 50 ms の下限を使い、映像はその不感帯の手前まで待つこと
#[test]
fn starts_without_a_delay() {
    let timeline = create_timeline();
    assert_eq!(timeline.present_us(Track::Video, timestamp_of(0)), None);
    assert_eq!(timeline.present_us(Track::Audio, timestamp_of(0)), None);
    assert_eq!(timeline.presentation_delay_us(), None);
    assert_eq!(timeline.playout_delay_us(), None);
    assert_eq!(timeline.video_delay_us(), None);
    assert_eq!(timeline.presentation_extra_delay_us(), None);
    assert_eq!(timeline.audio_delay_stats().jitter_us, None);
    assert_eq!(timeline.audio_delay_stats().output_lead_us, None);
    assert_eq!(
        timeline.audio_delay_stats().target_us,
        TIMELINE_AUDIO_DELAY_FLOOR_US,
        "未観測でも自動予算の計器は下限を返すこと"
    );
    let breakdown = timeline.delay_breakdown();
    assert!(!breakdown.sharing_bases);
    assert_eq!(breakdown.unshared_reason, UnsharedReason::Unobserved);
    assert_eq!(breakdown.base_difference_us, None);
    assert_eq!(breakdown.base_difference_recent_us, None);
    assert_eq!(breakdown.base_drift_us_per_second, None);
}

/// 最初の観測で TIMESTAMP + 基準の遅れ + 表示の遅れになること
#[test]
fn first_observation_uses_the_audio_floor_for_both_tracks() {
    let mut timeline = create_timeline();
    observe_pair(&mut timeline, EPOCH_US, 0);

    assert_eq!(
        timeline.playout_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US),
        "出力時計が未観測でも音声は下限を使うこと"
    );
    assert_eq!(
        timeline.video_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US),
        "映像も基準を共有できるときは同じ表示時刻へ揃えること"
    );
    assert_eq!(
        wall_us_of(&timeline, Track::Audio, 0),
        EPOCH_US + TIMELINE_AUDIO_DELAY_FLOOR_US
    );
    assert_eq!(
        wall_us_of(&timeline, Track::Video, 0),
        EPOCH_US + TIMELINE_AUDIO_DELAY_FLOOR_US
    );
    assert_eq!(
        timeline.presentation_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US),
        "内訳の遅れは映像を優先して返すこと"
    );
}

/// TIMESTAMP の差どおりに表示時刻が進むこと
#[test]
fn present_time_follows_the_timestamp() {
    let mut timeline = create_timeline();
    // 復号の出力が TIMESTAMP より 9 秒遅れている
    timeline.observe(Track::Audio, 10_000_000, 1_000_000);
    // 表示時刻 = TIMESTAMP + 基準の遅れ (9 秒) + 表示の遅れ (50 ms)
    assert_eq!(
        timeline.present_us(Track::Audio, 1_000_000),
        Some(10_050_000)
    );
    assert_eq!(
        timeline.presentation_extra_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US)
    );
    // TIMESTAMP が 20 ms 進めば表示時刻も 20 ms 進む
    assert_eq!(
        timeline.present_us(Track::Audio, 1_020_000),
        Some(10_070_000)
    );
    // 観測が無いトラックの表示時刻は返らない
    assert_eq!(timeline.present_us(Track::Video, 1_000_000), None);
}

/// 揺らぎの観測で映像の表示の遅れが決まること (配信 fps 依存の百分位)
#[test]
fn video_delay_comes_from_the_jitter_percentile() {
    // 音声は観測しない (同期の制御を働かせない)
    let mut timeline = create_timeline();
    // 追いつき中の学習を終えるため、揺らぎ 0 のフレームで確認の間隔を超える
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        timeline.observe(Track::Video, EPOCH_US + media_us, timestamp_of(media_us));
    }
    assert_eq!(timeline.video_delay_us(), Some(0), "揺らぎ 0 なら遅れない");
    // 100 ms 遅れて届いたフレームが 2 枚あり、2 秒の窓の百分位が 100 ms になる
    for index in 30..32i64 {
        let media_us = index * FRAME_US;
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us + 100_000,
            timestamp_of(media_us),
        );
    }
    assert_eq!(
        timeline.video_delay_us(),
        Some(100_000),
        "窓の百分位 (100 ms) になる"
    );
    assert_eq!(wall_us_of(&timeline, Track::Video, 0), EPOCH_US + 100_000);
}

/// 音声は到着の揺らぎと実出力の先行量の合計から予算を決めること
#[test]
fn audio_budget_adds_the_jitter_and_the_output_lead() {
    // 20 ms ごとに届き、5 個に 1 個が 40 ms 遅れて届く (揺らぎの百分位が 40 ms)
    let mut timeline = create_timeline();
    for index in 0..200i64 {
        let media_us = index * 20_000;
        let jitter_us = if index % 5 == 4 { 40_000 } else { 0 };
        timeline.observe(
            Track::Audio,
            EPOCH_US + media_us + jitter_us,
            timestamp_of(media_us),
        );
    }
    // 実出力の先行量が未観測なら、揺らぎ 40 ms は下限 50 ms に切られる
    assert_eq!(
        timeline.playout_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US)
    );
    assert_eq!(
        timeline.audio_delay_stats().jitter_us,
        Some(40_000),
        "媒体時刻からの到着の幅を測ること"
    );
    assert_eq!(timeline.audio_delay_stats().output_lead_us, None);
    // 実出力の先行量を記録すると、揺らぎと足した 83 ms が予算になる
    let now_us = EPOCH_US + 200 * 20_000;
    timeline.observe_audio_output_lead(43_000, now_us);
    let stats = timeline.audio_delay_stats();
    assert_eq!(stats.output_lead_us, Some(43_000));
    assert_eq!(stats.jitter_us, Some(40_000));
    assert_eq!(
        stats.target_us, 83_000,
        "直近 2 秒の揺らぎと実出力の先行量の合計になること"
    );
    assert_eq!(timeline.playout_delay_us(), Some(83_000));

    // 先行量が i64 の上限でも飽和し、表示の遅れの上限へ切られる
    timeline.observe_audio_output_lead(i64::MAX, now_us + 1_000_000);
    assert_eq!(
        timeline.audio_delay_stats().output_lead_us,
        Some(i64::MAX),
        "観測値はそのまま記録されること"
    );
    assert_eq!(
        timeline.audio_delay_stats().target_us,
        TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000,
        "飽和した合計は表示の遅れの上限へ clamp されること"
    );
    assert_eq!(
        timeline.playout_delay_us(),
        Some(TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000),
        "表示の遅れも上限を超えないこと"
    );
}

/// 繰り返す遅着があるときは、直近 2 秒の揺らぎの上限 100 ms を超えて予算を広げること
#[test]
fn audio_budget_covers_repeated_lateness_above_the_arrival_cap() {
    let mut timeline = create_timeline();
    let mut previous_arrival_us = 0i64;
    for index in 0..3_000i64 {
        let media_us = index * 20_000;
        // 20 ms の音声が 25 フレーム (500 ms) に 1 回、80 ms 遅れて届く。遅れた後続は
        // まとめて届き、次の通常の到着で水準へ戻る
        let offset_us = 40_000 + if index % 25 == 10 { 80_000 } else { 0 };
        let scheduled_us = EPOCH_US + media_us + offset_us;
        let arrival_us = scheduled_us.max(previous_arrival_us + 100);
        previous_arrival_us = arrival_us;
        timeline.observe(Track::Audio, arrival_us, timestamp_of(media_us));
    }
    timeline.observe_audio_output_lead(43_000, previous_arrival_us);
    let stats = timeline.audio_delay_stats();
    assert_eq!(
        stats.peak_jitter_us,
        Some(80_000),
        "繰り返す 80 ms の遅着を推定すること"
    );
    assert_eq!(
        stats.target_us, 123_000,
        "遅着の推定と出力の先行量を足した予算にすること"
    );
    assert_eq!(timeline.playout_delay_us(), Some(123_000));
}

/// 揺らぎがほぼ無い経路では、出力の先行量が下限を超えていても刻み 1 つ分の待ちを足さないこと
#[test]
fn small_jitter_does_not_add_a_full_step_to_the_audio_budget() {
    // 低遅延の設定 (下限 10 ms) では、出力の先行量 43 ms がそのまま予算の土台になる
    let mut timeline = PlayoutTimeline::with_config(TimelineConfig {
        audio_min_delay_us: 10_000,
        ..TimelineConfig::default()
    });
    // 到着のタイマーの揺れに相当する、幅 1.2 ms の小さな揺らぎだけを与える
    drive_low_latency(&mut timeline, |track, index| {
        if track == Track::Audio {
            (index % 7) as i64 * 200
        } else {
            0
        }
    });
    let delay = timeline.audio_delay_stats();
    assert!(
        delay.target_us >= 43_000,
        "出力の先行量より手前を目標にしないこと: {}",
        delay.target_us
    );
    // 揺らぎの推定を 10 ms 刻みへ切り上げると 53 ms になり、静かな経路の待ちが約 9 ms
    // 増える。1 ms 単位で測った幅までに留める
    assert!(
        delay.target_us <= 45_010,
        "測った揺らぎの幅 (1 ms 単位) までしか足さないこと: {}",
        delay.target_us
    );
}

/// 毎秒 1 回の遅着が続く経路では、遅着と出力の先行量の和を 100 ms で切らないこと
#[test]
fn late_frames_every_second_raise_the_audio_budget_above_the_arrival_cap() {
    let mut timeline = create_timeline();
    // 音声の 50 フレームに 1 つ (2 %) が 65 ms 遅れ、後続はその直後にまとめて届く
    drive_low_latency(&mut timeline, |track, index| {
        if track == Track::Audio && index % 50 == 25 {
            65_000
        } else {
            0
        }
    });
    let delay = timeline.audio_delay_stats();
    assert_eq!(
        delay.peak_jitter_us,
        Some(70_000),
        "繰り返す遅着を 10 ms 刻みで覆うこと"
    );
    // 予約の締切は可聴時刻より出力の先行量 (43 ms) だけ手前にある。合計を 100 ms で切ると
    // 遅着を吸収できる深さは 57 ms しか残らず、65 ms の遅着は毎回締切を過ぎて補間になる
    assert_eq!(
        delay.target_us, 113_000,
        "出力 43 ms を足し、100 ms を超えても確保すること"
    );
}

/// 一定の遅れは基準へ入るため、揺らぎの予算は上がらないこと
#[test]
fn audio_budget_keeps_the_floor_for_a_steady_delay() {
    let mut timeline = create_timeline();
    for index in 0..200i64 {
        let media_us = index * 20_000;
        timeline.observe(
            Track::Audio,
            EPOCH_US + media_us + 40_000,
            timestamp_of(media_us),
        );
    }
    assert_eq!(
        timeline.audio_delay_stats().jitter_us,
        Some(0),
        "一定の遅れは基準に入り、揺らぎにならない"
    );
    assert_eq!(
        timeline.playout_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US)
    );
}

/// ずれが生じたら、先行する側 (ここでは映像) の遅れを後行側へ揃えること
#[test]
fn sync_raises_the_late_video_to_the_audio_delay() {
    let mut timeline = create_timeline();
    observe_both_streams(&mut timeline, 12_000_000);
    let audio_delay_us = timeline.playout_delay_us().expect("音声を観測している");
    let video_delay_us = timeline.video_delay_us().expect("映像を観測している");
    assert_eq!(audio_delay_us, TIMELINE_AUDIO_DELAY_FLOOR_US);
    assert_eq!(
        video_delay_us, TIMELINE_AUDIO_DELAY_FLOOR_US,
        "映像の遅れが音声の遅れまで上がること"
    );
    // 同時刻の表示時刻の差は無くなる
    let difference_us = wall_us_of(&timeline, Track::Audio, 11_000_000)
        - wall_us_of(&timeline, Track::Video, 11_000_000);
    assert_eq!(difference_us, 0);
}

/// 音声が先行していても、映像と同じ表示時刻へ揃えること
///
/// 映像は 5 枚に 1 枚が 100 ms 遅れて出力される。復号の出力は前のフレームを追い越さない
/// ため、遅れたフレームの後ろの 3 枚は遅れたフレームの直後にまとめて出力される (まとめた
/// 出力は学習しない)。後ろのフレームに追い越させると、遅れたフレームは媒体時刻の戻った
/// 出力として学習から外れ、映像の遅れが生じない。
#[test]
fn sync_raises_the_leading_audio_to_the_video_delay() {
    // 音声は揺らぎ 0 (予算は下限の 50 ms)、映像は 5 枚に 1 枚が 100 ms 遅れて出力される
    let mut arrivals: Vec<(i64, Track, i64)> = Vec::new();
    let mut index = 0i64;
    while index * 20_000 < 12_000_000 {
        let media_us = index * 20_000;
        arrivals.push((EPOCH_US + media_us, Track::Audio, media_us));
        index += 1;
    }
    let mut index = 0i64;
    // 直前の映像の出力時刻。出力の順を保ち、まとめた出力は 100 µs ずつ空ける
    let mut available_us = 0i64;
    while index * FRAME_US < 12_000_000 {
        let media_us = index * FRAME_US;
        let jitter_us = if index % 5 == 4 { 100_000 } else { 0 };
        available_us = (available_us + 100).max(media_us + jitter_us);
        arrivals.push((EPOCH_US + available_us, Track::Video, media_us));
        index += 1;
    }
    arrivals.sort_by_key(|(at_us, _, _)| *at_us);
    let mut timeline = create_timeline();
    for (at_us, track, media_us) in arrivals {
        timeline.observe(track, at_us, timestamp_of(media_us));
    }

    let audio_delay_us = timeline.playout_delay_us().expect("音声を観測している");
    let video_delay_us = timeline.video_delay_us().expect("映像を観測している");
    assert_eq!(audio_delay_us, TIMELINE_AUDIO_DELAY_FLOOR_US);
    assert!(video_delay_us > audio_delay_us, "映像の方が遅いこと");
    // 音声へ足す分は「映像の表示の遅れ - 音声の表示の遅れ」になる
    let breakdown = timeline.delay_breakdown();
    assert_eq!(
        breakdown.audio.sync_extra_delay_us,
        video_delay_us - audio_delay_us,
        "音声が先行していても映像の表示時刻まで詰めること"
    );
}

/// targetLatency と再生遅延の大きい方を使うこと
#[test]
fn target_latency_is_the_lower_bound_for_both_tracks() {
    let mut timeline = create_timeline();
    timeline.set_target_latency_ms(300);
    observe_pair(&mut timeline, EPOCH_US, 0);
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        timeline.observe(Track::Video, EPOCH_US + media_us, timestamp_of(media_us));
    }
    assert_eq!(timeline.target_latency_ms(), 300);
    assert_eq!(
        timeline.presentation_extra_delay_us(),
        Some(300_000),
        "自動の音声予算 50 ms より targetLatency を優先すること"
    );
    assert_eq!(timeline.video_delay_us(), Some(300_000));
    assert_eq!(timeline.presentation_delay_us(), Some(300_000));
    assert_eq!(wall_us_of(&timeline, Track::Audio, 0), EPOCH_US + 300_000);
    assert_eq!(wall_us_of(&timeline, Track::Video, 0), EPOCH_US + 300_000);
    assert_eq!(timeline.target_latency_limited_us(), 0, "上限に収まること");
    // 再生遅延より小さい targetLatency を渡しても、遅い方 (再生遅延) を使う
    timeline.set_target_latency_ms(10);
    assert_eq!(timeline.target_latency_ms(), 10);
    assert_eq!(
        timeline.presentation_extra_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US)
    );
    // 0 を渡すと「使わない」の意味になる
    timeline.set_target_latency_ms(0);
    assert_eq!(timeline.target_latency_ms(), 0);
}

/// 下限が変わったらその場で表示時刻を合わせ直すこと
#[test]
fn target_latency_change_realigns_immediately() {
    let mut timeline = create_timeline();
    // 音声の表示の遅れ (下限の 50 ms) に映像も揃えており、差は無い
    observe_pair(&mut timeline, EPOCH_US, 0);
    assert_eq!(presentation_delay_gap_us(&timeline), 0);

    // 音声の下限より大きい targetLatency を渡すと、両方の下限が 300 ms になる。映像に
    // 足していた分はそのままでは差になるため、その場で合わせ直す
    timeline.set_target_latency_ms(300);
    let difference_us =
        wall_us_of(&timeline, Track::Audio, 0) - wall_us_of(&timeline, Track::Video, 0);
    assert!(
        difference_us.saturating_abs() <= TIMELINE_SYNC_MIN_DELTA_US + TOLERANCE_US,
        "下限の変更で表示時刻の差が開いたままにならないこと: {difference_us}"
    );
    assert!(
        timeline.presentation_extra_delay_us().unwrap_or(0) >= 300_000,
        "音声の表示の遅れが新しい下限を下回らないこと"
    );
    assert!(timeline.video_delay_us().unwrap_or(0) >= 300_000);
}

/// 送受信の時計が合っているときは、targetLatency をエンコーダーからの総遅延として使うこと
#[test]
fn target_latency_is_total_latency_when_clocks_agree() {
    let mut timeline = create_timeline();
    let base_us = 80_000;
    // 音声と映像の復号の出力が、どちらも TIMESTAMP の 80 ms 後に出る
    for index in 0..200i64 {
        let media_us = index * 20_000;
        timeline.observe(
            Track::Audio,
            EPOCH_US + media_us + base_us,
            timestamp_of(media_us),
        );
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us + base_us,
            timestamp_of(media_us),
        );
    }
    timeline.set_target_latency_ms(200);

    assert_eq!(
        timeline.presentation_delay_us(),
        Some(200_000),
        "表示の遅れは総遅延の 200 ms になること"
    );
    assert_eq!(
        timeline.presentation_extra_delay_us(),
        Some(120_000),
        "基準の遅れを除いた待ちは 120 ms になること"
    );
    assert_eq!(
        timeline.video_delay_us(),
        Some(120_000),
        "映像の待ちも 120 ms になること"
    );
    assert_eq!(
        timeline.target_latency_limited_us(),
        0,
        "上限に収まるため切り下げないこと"
    );
    assert_eq!(
        wall_us_of(&timeline, Track::Video, 3_000_000),
        EPOCH_US + 3_200_000
    );
    assert_eq!(
        wall_us_of(&timeline, Track::Audio, 3_000_000),
        EPOCH_US + 3_200_000
    );
}

/// 経路と復号の最小の遅れが目標より大きいときは、自然な遅れを短くしないこと
#[test]
fn target_latency_does_not_shorten_natural_delay_when_path_is_slower() {
    let mut timeline = create_timeline();
    let base_us = 300_000;
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us + base_us,
            timestamp_of(media_us),
        );
    }
    timeline.set_target_latency_ms(200);
    assert_eq!(
        timeline.video_delay_us(),
        Some(0),
        "映像の揺らぎは 0 ms であること"
    );
    assert_eq!(
        timeline.presentation_delay_us(),
        Some(base_us),
        "表示の遅れは基準の遅れ 300 ms のままであること"
    );
    assert_eq!(
        timeline.target_latency_limited_us(),
        0,
        "遅い経路は切り下げではないこと"
    );
}

/// 基準の遅れが負のときは、targetLatency を総遅延として使わないこと
#[test]
fn target_latency_falls_back_to_relative_when_base_delay_is_negative() {
    let mut timeline = create_timeline();
    let clock_ahead_us = 500_000;
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        // TIMESTAMP が受信側の壁時計より 500 ms 未来 (送受信で時計が合っていない)
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us,
            timestamp_of(media_us + clock_ahead_us),
        );
    }
    timeline.set_target_latency_ms(200);
    assert_eq!(
        timeline.video_delay_us(),
        Some(200_000),
        "相対の下限として邪魔をしないこと"
    );
    assert_eq!(
        timeline.presentation_delay_us(),
        Some(-clock_ahead_us + 200_000),
        "時計のずれの分だけ負の表示の遅れになること"
    );
    assert_eq!(
        wall_us_of(&timeline, Track::Video, clock_ahead_us),
        EPOCH_US + 200_000,
        "到着から 200 ms 後に表示すること"
    );
}

/// 基準の遅れが目標より巨大なときは、目標を上乗せせず自然な遅れで表示すること
#[test]
fn target_latency_does_not_wait_when_base_delay_exceeds_target() {
    for mode in 0..3 {
        let mut timeline = create_timeline();
        for index in 0..30i64 {
            let media_us = index * FRAME_US;
            let (wall_us, timestamp_us) = match mode {
                // 配信開始からの相対時刻 (マイクロ秒) を送る
                0 => (EPOCH_US + media_us, media_us),
                // 秒単位の UNIX 時刻をマイクロ秒として解釈した場合
                1 => (EPOCH_US + media_us, EPOCH_US / 1_000_000),
                // 受信側の時計が送信側より 5 秒進んでいる
                _ => (EPOCH_US + media_us + 5_000_000, timestamp_of(media_us)),
            };
            timeline.observe(Track::Video, wall_us, timestamp_us);
        }
        timeline.set_target_latency_ms(200);
        assert_eq!(
            timeline.video_delay_us(),
            Some(0),
            "mode={mode}: 目標の時刻を過ぎているため待ちを足さないこと"
        );
        assert_eq!(
            timeline.target_latency_limited_us(),
            0,
            "mode={mode}: 切り下げとして数えないこと"
        );
        assert!(
            timeline
                .presentation_delay_us()
                .is_some_and(|delay_us| delay_us > 1_000_000),
            "mode={mode}: 基準の遅れを表示の遅れとして返すこと"
        );
    }
}

/// 基準の遅れが違っても、総遅延の目標は同じ壁時計の時刻を指すこと
#[test]
fn target_latency_aligns_different_base_delays_to_the_same_wall_clock() {
    let mut timeline = create_timeline();
    for index in 0..200i64 {
        let media_us = index * 20_000;
        timeline.observe(
            Track::Audio,
            EPOCH_US + media_us + 20_000,
            timestamp_of(media_us),
        );
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us + 80_000,
            timestamp_of(media_us),
        );
    }
    timeline.set_target_latency_ms(200);
    assert_eq!(
        wall_us_of(&timeline, Track::Audio, 3_000_000),
        EPOCH_US + 3_200_000
    );
    assert_eq!(
        wall_us_of(&timeline, Track::Video, 3_000_000),
        EPOCH_US + 3_200_000
    );
    let breakdown = timeline.delay_breakdown();
    assert_eq!(breakdown.audio.sync_extra_delay_us, 0);
    assert_eq!(breakdown.video.sync_extra_delay_us, 0);
}

/// 揺らぎの吸収に必要な待ちが目標より大きいときは、目標のために待ちを削らないこと
#[test]
fn target_latency_does_not_cut_the_jitter_buffer_wait() {
    let mut timeline = create_timeline();
    // 映像は 5 枚に 1 枚 100 ms 遅れて届く。基準の遅れは 0 ms、揺らぎの遅れは 100 ms
    for index in 0..120i64 {
        let media_us = index * FRAME_US;
        let jitter_us = if index % 5 == 4 { 100_000 } else { 0 };
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us + jitter_us,
            timestamp_of(media_us),
        );
    }
    timeline.set_target_latency_ms(50);
    assert_eq!(timeline.video_delay_us(), Some(100_000));
    assert_eq!(timeline.presentation_delay_us(), Some(100_000));
}

/// 経路差があるときは、両方のキューに収まる同じ時刻へ切り下げること
#[test]
fn target_latency_is_limited_so_both_queues_fit_the_same_time() {
    for audio_first in [true, false] {
        let mut timeline = create_timeline();
        timeline.set_target_latency_ms(570);
        for index in 0..60i64 {
            let media_us = index * FRAME_US;
            let (audio_base_us, video_base_us) = if audio_first {
                (20_000, 80_000)
            } else {
                (80_000, 20_000)
            };
            timeline.observe(
                Track::Audio,
                EPOCH_US + media_us + audio_base_us,
                timestamp_of(media_us),
            );
            timeline.observe(
                Track::Video,
                EPOCH_US + media_us + video_base_us,
                timestamp_of(media_us),
            );
        }
        assert_eq!(wall_us_of(&timeline, Track::Audio, 0), EPOCH_US + 520_000);
        assert_eq!(wall_us_of(&timeline, Track::Video, 0), EPOCH_US + 520_000);
        assert_eq!(
            timeline.target_latency_limited_us(),
            50_000,
            "audio_first={audio_first}: 両方のキューに収まる上限まで切り下げること"
        );

        // 先に届く側が停止したら、残った側は自分の上限まで使える
        let remaining = if audio_first {
            Track::Video
        } else {
            Track::Audio
        };
        for index in 60..180i64 {
            let media_us = index * FRAME_US;
            timeline.observe(
                remaining,
                EPOCH_US + media_us + 80_000,
                timestamp_of(media_us),
            );
        }
        assert_eq!(
            wall_us_of(&timeline, remaining, 0),
            EPOCH_US + 570_000,
            "audio_first={audio_first}: 残った側の目標を制限しないこと"
        );
        assert_eq!(timeline.target_latency_limited_us(), 0);
    }
}

/// 上限で切り下げた分から基準の遅れを差し引くこと
#[test]
fn target_latency_limit_subtracts_base_delay() {
    let mut timeline = create_timeline();
    let base_us = 80_000;
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        timeline.observe(
            Track::Video,
            EPOCH_US + media_us + base_us,
            timestamp_of(media_us),
        );
    }
    timeline.set_target_latency_ms(5_000);
    // 30 fps のキューは 666 ms を吸収できるが、上限は 500 ms である。表示の遅れは
    // 基準の 80 ms と上限の 500 ms の和になり、目標との差は 4,420 ms である
    assert_eq!(
        timeline.presentation_delay_us(),
        Some(base_us + TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000)
    );
    assert_eq!(
        timeline.target_latency_limited_us(),
        5_000_000 - base_us - TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000
    );
}

/// キュー由来の上限で targetLatency を切り下げ、切り下げた分を計器に出すこと
#[test]
fn queue_cap_limits_the_target_latency() {
    let mut timeline = create_timeline();
    // 120 fps のフレーム間隔を覚えさせる。キューが吸収できる長さは (上限 - 余裕) 枚分
    for index in 0..60i64 {
        let media_us = index * FAST_FRAME_US;
        timeline.observe(Track::Video, EPOCH_US + media_us, timestamp_of(media_us));
    }
    let queue_cap_us = (MAX_QUEUED_FRAMES - TIMELINE_QUEUE_HEADROOM_FRAMES) as i64 * FAST_FRAME_US;
    assert!(queue_cap_us < TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000);
    timeline.set_target_latency_ms(4_000);
    assert_eq!(timeline.presentation_delay_us(), Some(queue_cap_us));
    assert_eq!(
        timeline.target_latency_limited_us(),
        4_000_000 - queue_cap_us,
        "切り下げた分が読めること"
    );
    // 基準の遅れには上限を掛けない。音声と映像は同じ値に切り下げられるため同じ表示時刻
    // になる
    timeline.observe(Track::Audio, EPOCH_US, timestamp_of(0));
    assert_eq!(
        wall_us_of(&timeline, Track::Audio, 1_000_000),
        wall_us_of(&timeline, Track::Video, 1_000_000),
        "切り下げても同じ表示時刻になること"
    );
}

/// 上限が既定値のときはその値で切り下げること
#[test]
fn max_presentation_delay_caps_the_target_latency() {
    let mut timeline = create_timeline();
    // フレーム間隔を覚えていない間は、キュー由来の上限が既定値 (500 ms) になる
    timeline.observe(Track::Video, EPOCH_US, timestamp_of(0));
    timeline.set_target_latency_ms(5_000);
    assert_eq!(
        timeline.presentation_delay_us(),
        Some(TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000)
    );
    assert_eq!(
        timeline.target_latency_limited_us(),
        5_000_000 - TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000
    );
}

/// 表示の遅れは時計のずれの分だけ負になりうること
#[test]
fn presentation_delay_can_be_negative() {
    // 音声は観測しない (同期の制御を働かせない)
    let mut timeline = create_timeline();
    // 受信側の壁時計では EPOCH のときに、TIMESTAMP が 5 秒先のフレームが届く
    timeline.observe(Track::Video, EPOCH_US, timestamp_of(5_000_000));
    assert_eq!(timeline.presentation_delay_us(), Some(-5_000_000));
    // 表示時刻 = TIMESTAMP + 負の遅れ = 受信側の壁時計
    assert_eq!(wall_us_of(&timeline, Track::Video, 5_000_000), EPOCH_US);
}

/// 基準が大きく離れたトラックの表示時刻を返さないこと
#[test]
fn drifted_track_has_no_presentation_time() {
    let mut timeline = create_timeline();
    // 音声の基準が 1 秒、映像の基準が 2 秒 (閾値 450 ms を超える)
    timeline.observe(Track::Audio, EPOCH_US, timestamp_of(0) - 1_000_000);
    timeline.observe(Track::Video, EPOCH_US, timestamp_of(0) - 2_000_000);
    assert!(!timeline.sharing_bases());
    assert_eq!(timeline.unshared_reason(), UnsharedReason::Difference);
    assert!(
        timeline
            .present_us(Track::Audio, timestamp_of(0) - 1_000_000)
            .is_some()
    );
    assert!(
        timeline
            .present_us(Track::Video, timestamp_of(0) - 2_000_000)
            .is_none(),
        "遅れている側の表示時刻は返さないこと"
    );
    assert!(timeline.presentation_extra_delay_us().is_some());
}

/// 音声の TIMESTAMP がドリフトしたら共有せず、映像を到着基準の時刻へ合わせること
#[test]
fn audio_drift_unshares_and_video_follows_the_arrival_delay() {
    for frame_us in [FRAME_US, FRAME_US / 2] {
        let mut timeline = create_timeline();
        // 120 秒
        let media_us = observe_drifted_streams(&mut timeline, frame_us, 120_000_000);
        assert!(
            !timeline.sharing_bases(),
            "frame_us={frame_us}: 基準を共有しないこと"
        );
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Drift);
        // ずれた側 (音声) は表示時刻を返さず、到着基準の再生へ落ちる
        assert!(
            timeline
                .present_us(Track::Audio, timestamp_of(media_us))
                .is_none(),
            "frame_us={frame_us}: ずれた側の表示時刻を返さないこと"
        );
        // 映像は自分の基準を使い、表示時刻が「観測の時刻 + 上限」に収まる
        let video_present_us = wall_us_of(&timeline, Track::Video, media_us);
        assert!(
            video_present_us
                <= EPOCH_US + media_us + TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000 + TOLERANCE_US,
            "frame_us={frame_us}: 映像の表示時刻が未来へ伸びないこと: {video_present_us}"
        );
        // 映像の遅れは、音声の到着基準の遅れから不感帯を引いた値になる
        let video_delay_us = timeline.video_delay_us().expect("映像の遅れが決まること");
        let arrival_delay_us = timeline
            .audio_arrival_delay_us()
            .expect("音声の到着基準の遅れが決まること");
        assert_eq!(
            video_delay_us,
            arrival_delay_us - TIMELINE_SYNC_MIN_DELTA_US,
            "frame_us={frame_us}: 映像を音声の到着基準の時刻へ合わせること"
        );
        assert!(
            timeline.playout_delay_us().unwrap_or(0) >= arrival_delay_us,
            "frame_us={frame_us}: 音声の遅れが上限を超えないこと"
        );
        // 実際に鳴るのは「到着 + 到着基準の遅れ」である。映像が音声より遅れないこと
        let audio_plays_at_us = EPOCH_US + media_us + arrival_delay_us;
        let video_shows_at_us = EPOCH_US + video_present_us - EPOCH_US;
        assert!(
            video_shows_at_us.saturating_sub(audio_plays_at_us) <= TIMELINE_SYNC_MIN_DELTA_US,
            "frame_us={frame_us}: 映像が音声より遅れて表示されないこと"
        );
    }
}

/// ドリフトは差が閾値に達する前に、動き続けていることで検出すること
#[test]
fn audio_drift_is_detected_before_the_difference_threshold() {
    let mut timeline = create_timeline();
    // 閾値に達する前に検出できていれば、映像へ足した分は動きの幅の中に留まる
    observe_drifted_streams(&mut timeline, FRAME_US, 20_000_000);
    assert!(!timeline.sharing_bases(), "基準を共有しないこと");
    // 検出した後は、映像へ足す先が音声の到着基準の遅れ (上限 100 ms) に変わる
    assert!(
        timeline.video_delay_us().unwrap_or(0)
            <= TIMELINE_ARRIVAL_DELAY_US - TIMELINE_SYNC_MIN_DELTA_US + TOLERANCE_US,
        "映像へ足した分が到着基準の上限の中に収まること"
    );
    // 動きの速さが入力と同じ値になる
    let drift_us_per_second = timeline
        .delay_breakdown()
        .base_drift_us_per_second
        .expect("履歴ができている");
    assert!(
        (drift_us_per_second - DRIFT_US_PER_SECOND).saturating_abs() < 1_000,
        "動きの速さが入力と同じであること: {drift_us_per_second}"
    );
}

/// 基準の差が大きくても相手側へ足す分は上限までにすること
#[test]
fn large_base_difference_is_compensated_only_up_to_the_limit() {
    let mut timeline = create_timeline();
    // 音声だけが TIMESTAMP より 300 ms 遅れて届き (定常)、5 秒目から TIMESTAMP が
    // さらに 150 ms 古くなる。差が動き続ける場合 (ドリフト) と同じ条件にする
    let audio_frame_us = 20_000;
    let mut next_video_us = 0i64;
    for wall_us in (0..20_000_000).step_by(audio_frame_us as usize) {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let step_us = if wall_us < 5_000_000 { 0 } else { 150_000 };
        let audio_timestamp_us = EPOCH_US + wall_us - 300_000 - step_us;
        timeline.observe(Track::Audio, EPOCH_US + wall_us, audio_timestamp_us);
    }
    let breakdown = timeline.delay_breakdown();
    assert!(
        breakdown
            .base_difference_us
            .unwrap_or(0)
            .saturating_sub(450_000)
            .saturating_abs()
            <= 1_000,
        "差が開いていること: {:?}",
        breakdown.base_difference_us
    );
    // 映像へ足すのは上限まで。残りの差は A/V のずれとして残す
    assert!(
        breakdown.video.sync_extra_delay_us <= TIMELINE_MAX_COMPENSATED_DIFFERENCE_US,
        "映像へ足す分が上限を超えないこと: {}",
        breakdown.video.sync_extra_delay_us
    );
    assert!(
        timeline.video_delay_us().unwrap_or(i64::MAX)
            <= TIMELINE_MAX_COMPENSATED_DIFFERENCE_US + 1_000,
        "映像の表示の遅れが上限を超えないこと"
    );
}

/// 音声の TIMESTAMP に段差があっても、映像へ足す遅延は上限までにすること
#[test]
fn audio_timestamp_step_does_not_grow_the_audio_budget() {
    let mut timeline = create_timeline();
    let audio_frame_us = 20_000;
    let step_at_us = 5_000_000;
    let step_us = 600_000;
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 10_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        // 段差の後は、音声の TIMESTAMP だけが 600 ms 古くなる (到着は変わらない)
        let audio_timestamp_us = if wall_us < step_at_us {
            EPOCH_US + wall_us
        } else {
            EPOCH_US + wall_us - step_us
        };
        timeline.observe(Track::Audio, EPOCH_US + wall_us, audio_timestamp_us);
        wall_us += audio_frame_us;
    }
    // 未来へ進む時計の段差を、恒常的な待ちへ移さない
    assert!(
        timeline.playout_delay_us().unwrap_or(i64::MAX) <= 100_000,
        "音声の予算が段差で無制限に育たないこと: {:?}",
        timeline.playout_delay_us()
    );
    assert!(
        timeline.delay_breakdown().video.sync_extra_delay_us
            <= TIMELINE_MAX_COMPENSATED_DIFFERENCE_US,
        "映像へ足す分が上限を超えないこと"
    );
    assert!(
        timeline.video_delay_us().unwrap_or(i64::MAX)
            <= TIMELINE_MAX_COMPENSATED_DIFFERENCE_US + 1_000,
        "映像の表示待ちが上限に留まること"
    );
}

/// 2 つのトラックの表示時刻が同じになること
#[test]
fn presentation_times_meet_at_the_same_time() {
    let mut timeline = create_timeline();
    observe_both_streams(&mut timeline, 30_000_000);
    let difference_us = wall_us_of(&timeline, Track::Audio, 29_000_000)
        - wall_us_of(&timeline, Track::Video, 29_000_000);
    assert_eq!(difference_us, 0, "共有できる基準では同じ時刻に揃うこと");
}

/// 一過性の基準のずれでは共有をやめないこと
#[test]
fn transient_basis_move_does_not_unshare() {
    let mut timeline = create_timeline();
    // 5 秒目から 3 秒間、音声の TIMESTAMP だけが 95 ms 新しくなる (到着は変わらない)
    let mut reasons = Vec::new();
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 20_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shift_us = if (5_000_000..8_000_000).contains(&wall_us) {
            95_000
        } else {
            0
        };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us + shift_us),
        );
        reasons.push(timeline.unshared_reason());
        wall_us += 20_000;
    }
    assert!(
        !reasons.contains(&UnsharedReason::Drift),
        "一過性の動きを時計のずれと判定しないこと"
    );
    assert!(timeline.sharing_bases(), "観測の後も基準を共有していること");
}

/// cache 由来の音声が古い媒体位置から追いつく間は同期を失効させ、再観測から共有を戻すこと
///
/// CI の実リレーでは、購読直後のまとめた復号が済むと音声と映像の基準の差は 5 ms 前後へ
/// 戻った。媒体位置が巻き戻った音声は、巻き戻る前の位置を越えるまで学習せず、同期の根拠も
/// 失効する。追いついた後に、古い差を根拠にした解除の保持で共有を妨げないこと。
#[test]
fn stale_audio_positions_expire_and_reobservation_restores_sharing() {
    let mut timeline = create_timeline();
    // 5 秒目に音声の基準が 900 ms 開き、3 秒かけて実時間に追いつく。音声の TIMESTAMP を
    // 古い側へずらすと、受信側の「到着 - TIMESTAMP」= 基準の遅れはその分だけ大きくなる
    let excursion_start_us = 5_000_000;
    let catch_up_us = 3_000_000;
    let excursion_us = 900_000;
    let audio_frame_us = 20_000;
    let mut next_video_us = 0i64;
    let mut samples: Vec<(i64, UnsharedReason)> = Vec::new();
    let mut wall_us = 0i64;
    while wall_us < 25_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shifted_us = if wall_us < excursion_start_us {
            0
        } else {
            let progress =
                (wall_us - excursion_start_us).min(catch_up_us) as f64 / catch_up_us as f64;
            // 音声の TIMESTAMP を古い側へずらす (基準の遅れが開く)。切り捨てで 1 µs 未満の
            // 差が出るが判定に影響しない
            -((excursion_us as f64) * (1.0 - progress)) as i64
        };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us + shifted_us),
        );
        samples.push((wall_us, timeline.unshared_reason()));
        wall_us += audio_frame_us;
    }

    // 媒体時刻が進まない期間は、壁時計のずれによる解除の保持ではなく観測の失効になる
    assert!(
        samples
            .iter()
            .any(|(_, reason)| *reason == UnsharedReason::Unobserved),
        "古い媒体位置を復号し続けても同期が失効すること"
    );
    assert!(
        !samples
            .iter()
            .any(|(_, reason)| *reason == UnsharedReason::Hold),
        "古い差を根拠に解除を保持しないこと"
    );
    // 追いついた後は共有を戻す。戻さないと、30 秒の保持が満了するまで音声が共有の時間軸で
    // 並ばない (実リレーの観測は 25 秒であり、すべて解除のままになる)
    assert!(
        timeline.sharing_bases(),
        "一過性の動きが去った後は共有を戻すこと"
    );
    let expired_index = samples
        .iter()
        .position(|(_, reason)| *reason == UnsharedReason::Unobserved)
        .expect("同期が失効すること");
    let released_at_us = samples[expired_index + 1..]
        .iter()
        .find(|(_, reason)| *reason == UnsharedReason::None)
        .map(|(at_us, _)| *at_us)
        .expect("観測の間に共有が戻ること");
    assert!(
        released_at_us
            <= excursion_start_us
                + catch_up_us
                + TIMELINE_BASE_UNSHARED_RELEASE_US
                + audio_frame_us,
        "差が戻ってから解除の条件が続く時間のうちに戻すこと: {released_at_us}"
    );
    assert!(
        released_at_us < excursion_start_us + TIMELINE_BASE_UNSHARED_HOLD_US,
        "保持の満了 (30 秒) を待たずに戻すこと: {released_at_us}"
    );
}

/// 2 つのトラックの到着列を作り、映像の復号の出力だけを遅らせる
///
/// 音声は 20 ms ごと (Opus)、映像は 30 fps で、映像の復号の出力だけが `lag_us_of` の分だけ
/// 遅れる。遅れは映像の基準 (復号の出力 − TIMESTAMP) を大きくする。遅れたフレームの
/// 追い越しも含め、両トラックを実際の出力時刻の順に観測する。返り値は 1 秒ごとの共有
/// できない理由である。
fn observe_video_decoder_lag(
    timeline: &mut PlayoutTimeline,
    duration_us: i64,
    lag_us_of: impl Fn(i64) -> i64,
) -> Vec<UnsharedReason> {
    let mut arrivals: Vec<(i64, Track, i64)> = Vec::new();
    let mut media_us = 0i64;
    while media_us < duration_us {
        arrivals.push((media_us, Track::Audio, media_us));
        media_us += 20_000;
    }
    let mut index = 0i64;
    while index * FRAME_US < duration_us {
        let media_us = index * FRAME_US;
        arrivals.push((media_us + lag_us_of(media_us), Track::Video, media_us));
        index += 1;
    }
    // 出力時刻の順に並べる。同じ時刻は追加した順 (音声が先) のままにする (安定ソート)
    arrivals.sort_by_key(|(at_us, _, _)| *at_us);
    let mut arrivals = arrivals.into_iter().peekable();
    let mut reasons = Vec::new();
    let mut sample_us = 0i64;
    while sample_us < duration_us {
        while let Some((at_us, track, media_us)) =
            arrivals.next_if(|(at_us, _, _)| *at_us <= sample_us)
        {
            timeline.observe(track, EPOCH_US + at_us, timestamp_of(media_us));
        }
        reasons.push(timeline.unshared_reason());
        sample_us += 1_000_000;
    }
    reasons
}

/// 映像の復号がのこぎり波で遅れても共有をやめないこと
#[test]
fn decoder_sawtooth_does_not_unshare() {
    let mut timeline = create_timeline();
    // 5 秒ごとに 1000 ms まで遅れ、次の観測で戻る (のこぎり波)
    let reasons = observe_video_decoder_lag(&mut timeline, 40_000_000, |media_us| {
        (media_us % 5_000_000) * 1_000_000 / 5_000_000
    });
    let unshared = reasons
        .iter()
        .filter(|reason| **reason != UnsharedReason::None)
        .count();
    assert_eq!(unshared, 0, "復号の乱れを時計のずれと判定しないこと");
    assert!(timeline.sharing_bases(), "観測の後も基準を共有していること");
}

/// 復号の遅れが去った後に解除が残らないこと
#[test]
fn decoder_lag_gone_leaves_no_unshared_hold() {
    let mut timeline = create_timeline();
    // 10 秒目まではのこぎり波で遅れ (判定を始める水準の決定がこの期間に入る)、以後は
    // 遅れない
    let reasons = observe_video_decoder_lag(&mut timeline, 60_000_000, |media_us| {
        if media_us >= 10_000_000 {
            0
        } else {
            (media_us % 5_000_000) * 1_000_000 / 5_000_000
        }
    });
    let after_settled = reasons
        .iter()
        .skip(10)
        .filter(|reason| **reason != UnsharedReason::None)
        .count();
    assert_eq!(after_settled, 0, "復号の遅れが去った後に解除が残らないこと");
}

/// 購読の直後の過渡では共有をやめないこと
#[test]
fn startup_transient_does_not_unshare() {
    let mut timeline = create_timeline();
    // 音声の復号が 150 ms 遅れて始まり、2 秒かけて実時間に追いつく (cache から届いた分を
    // まとめて復号している間)
    let catch_up_us = 150_000;
    let catch_up_duration_us = 2_000_000;
    let mut reasons = Vec::new();
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 25_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shift_us = if wall_us < catch_up_duration_us {
            -(catch_up_us * (catch_up_duration_us - wall_us) / catch_up_duration_us)
        } else {
            0
        };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us + shift_us),
        );
        reasons.push(timeline.unshared_reason());
        wall_us += 20_000;
    }
    assert!(
        !reasons.contains(&UnsharedReason::Drift),
        "購読の直後の過渡を時計のずれと判定しないこと"
    );
    assert!(
        timeline.sharing_bases(),
        "追いついた後は基準を共有していること"
    );
}

/// 戻らない基準のずれは共有をやめること (判定は持続の確認を待つ)
#[test]
fn persistent_difference_unshares_after_the_confirm_window() {
    let mut timeline = create_timeline();
    let excursion_start_us = 5_000_000;
    let excursion_us = 95_000;
    let mut reasons = Vec::new();
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 20_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shift_us = if wall_us >= excursion_start_us {
            excursion_us
        } else {
            0
        };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us + shift_us),
        );
        reasons.push(timeline.unshared_reason());
        wall_us += 20_000;
    }
    let drift_index = reasons
        .iter()
        .position(|reason| *reason == UnsharedReason::Drift)
        .expect("戻らないずれを時計のずれと判定すること");
    // 判定は離れた幅が続いた時間を待ってからである。一瞬の動きで解除しないための待ち
    assert!(
        (drift_index as i64) * 20_000 >= excursion_start_us + TIMELINE_BASE_DRIFT_CONFIRM_US,
        "離れた幅が続いた時間を待ってから判定すること: drift_index={drift_index}"
    );
    assert!(
        !timeline.sharing_bases(),
        "ずれた側があるときは基準を共有しないこと"
    );
}

/// 差が動き続けている間は保持を解除しないこと
#[test]
fn moving_difference_keeps_the_hold() {
    let mut timeline = create_timeline();
    // 5 秒目から、音声の TIMESTAMP が毎秒 [`DRIFT_US_PER_SECOND`] ずつ壁計から遅れる
    let excursion_start_us = 5_000_000;
    let mut reasons = Vec::new();
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 60_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shift_us = if wall_us < excursion_start_us {
            0
        } else {
            -(DRIFT_US_PER_SECOND * (wall_us - excursion_start_us) / 1_000_000)
        };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us + shift_us),
        );
        reasons.push(timeline.unshared_reason());
        wall_us += 20_000;
    }
    assert!(
        reasons.contains(&UnsharedReason::Drift),
        "動き続けるずれを時計のずれと判定すること"
    );
    // 保持の満了 (30 秒) を過ぎても解除しない。解除の条件を数えていないことでも確かめる
    assert!(
        !timeline.sharing_bases(),
        "差が動き続けている間は共有しないこと"
    );
    assert_eq!(
        timeline.delay_breakdown().base_unshared_return_us,
        None,
        "動きが去っていないため解除の条件を数えないこと"
    );
}

/// 段差の後の差が動かないまま保持されること
#[test]
fn unshared_hold_prevents_flapping() {
    let mut timeline = create_timeline();
    // 5 秒目に音声の TIMESTAMP が 150 ms 古くなる (段差)。以後は動かない
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 15_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shift_us = if wall_us < 5_000_000 { 0 } else { 150_000 };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us + shift_us),
        );
        wall_us += 20_000;
    }
    assert!(!timeline.sharing_bases(), "保持の間は基準を共有しないこと");
}

/// 保持を早く解除する条件が続いている時間を読めること
#[test]
fn unshared_return_is_reported_while_counting() {
    let mut timeline = create_timeline();
    // 一過性の動きで解除した後、差が戻った状態が続くと解除の条件を数え始める
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    while wall_us < 20_000_000 {
        while next_video_us <= wall_us {
            timeline.observe(
                Track::Video,
                EPOCH_US + next_video_us,
                timestamp_of(next_video_us),
            );
            next_video_us += FRAME_US;
        }
        let shift_us = if (5_000_000..8_000_000).contains(&wall_us) {
            900_000
        } else {
            0
        };
        timeline.observe(
            Track::Audio,
            EPOCH_US + wall_us,
            timestamp_of(wall_us - shift_us),
        );
        wall_us += 20_000;
    }
    assert!(
        timeline.sharing_bases(),
        "一過性の動きが去れば共有へ戻ること"
    );
    assert_eq!(
        timeline.delay_breakdown().base_unshared_return_us,
        None,
        "解除した後は数えていないこと"
    );
}

/// 閾値だけが動いた解除でも、閾値が戻れば解除を早めること
#[test]
fn threshold_only_unshare_is_released() {
    let mut timeline = create_timeline();
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    let observe_until = |timeline: &mut PlayoutTimeline,
                         next_video_us: &mut i64,
                         wall_us: &mut i64,
                         until_us: i64|
     -> Vec<(i64, UnsharedReason)> {
        let mut reasons = Vec::new();
        while *wall_us < until_us {
            while *next_video_us <= *wall_us {
                timeline.observe(
                    Track::Video,
                    EPOCH_US + *next_video_us,
                    timestamp_of(*next_video_us),
                );
                *next_video_us += FRAME_US;
            }
            // 音声の基準だけ 400 ms 遅らせる
            timeline.observe(
                Track::Audio,
                EPOCH_US + *wall_us,
                timestamp_of(*wall_us - 300_000),
            );
            reasons.push((*wall_us, timeline.unshared_reason()));
            *wall_us += 20_000;
        }
        reasons
    };

    // 差 400 ms は、閾値 (表示の遅れの上限 500 ms - 音声の表示の遅れ 50 ms = 450 ms) の
    // 内側である
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 10_000_000);
    assert!(timeline.sharing_bases(), "差が閾値の内側なら共有すること");
    // targetLatency を上げると閾値が下がり、差が変わらないまま解除される
    timeline.set_target_latency_ms(450);
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 11_000_000);
    assert!(!timeline.sharing_bases(), "閾値を超えたら共有しないこと");
    assert_eq!(timeline.unshared_reason(), UnsharedReason::Difference);
    // 閾値を戻すと差は再び閾値の内側になる。直ちには戻さないが、解除の条件が続けば解除する
    timeline.set_target_latency_ms(0);
    let reasons = observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 20_000_000);
    let released_at_us = reasons
        .iter()
        .find(|(_, reason)| *reason == UnsharedReason::None)
        .map(|(at_us, _)| *at_us)
        .expect("閾値が戻った後に解除すること");
    assert!(
        released_at_us <= 11_000_000 + TIMELINE_BASE_UNSHARED_RELEASE_US + 1_000_000,
        "解除の条件が続いた後に解除すること: {released_at_us}"
    );
    assert!(
        timeline.sharing_bases(),
        "閾値が戻って差が水準のままなら解除すること"
    );
}

/// 閾値が行き来する間は解除を早めないこと
#[test]
fn repeated_unshare_within_the_hold_is_kept() {
    let mut timeline = create_timeline();
    let mut next_video_us = 0i64;
    let mut wall_us = 0i64;
    let observe_until = |timeline: &mut PlayoutTimeline,
                         next_video_us: &mut i64,
                         wall_us: &mut i64,
                         until_us: i64| {
        while *wall_us < until_us {
            while *next_video_us <= *wall_us {
                timeline.observe(
                    Track::Video,
                    EPOCH_US + *next_video_us,
                    timestamp_of(*next_video_us),
                );
                *next_video_us += FRAME_US;
            }
            timeline.observe(
                Track::Audio,
                EPOCH_US + *wall_us,
                timestamp_of(*wall_us - 300_000),
            );
            *wall_us += 20_000;
        }
    };
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 10_000_000);
    // 1 回目の解除と、閾値が戻った後の早期解除
    timeline.set_target_latency_ms(450);
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 11_000_000);
    timeline.set_target_latency_ms(0);
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 20_000_000);
    assert!(timeline.sharing_bases(), "1 回目は解除すること");
    // 2 回目の解除 (往復)。差は同じ水準のまま閾値だけが動く
    timeline.set_target_latency_ms(450);
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 21_000_000);
    assert!(!timeline.sharing_bases(), "2 回目も解除されること");
    // 閾値を戻しても、直近に解除しているため解除を早めない
    timeline.set_target_latency_ms(0);
    observe_until(&mut timeline, &mut next_video_us, &mut wall_us, 31_000_000);
    assert!(!timeline.sharing_bases(), "往復している間は保持すること");
    assert_eq!(
        timeline.delay_breakdown().base_unshared_return_us,
        None,
        "解除の条件を数えないこと (往復している)"
    );
}

/// 解除のきっかけが去っても、往復している間は 30 秒の保持が満了するまで共有しないこと
///
/// 早期解除 (差が戻った状態が 2 秒続いたら戻す) は、直近に共有と解除を往復している間は
/// 働かない。その場合は 30 秒の保持の満了だけで共有が戻る。以前のテストは映像の観測を
/// 止めていたため、記録が止まった後の状態を確かめておらず、満了そのものを検証していな
/// かった。
#[test]
fn hold_expires_after_the_full_hold_window() {
    let mut timeline = create_timeline();
    let step_us = 20_000;
    let mut wall_us = 0i64;
    // 音声の TIMESTAMP だけ 300 ms 古い状態で観測する (基準の差が 300 ms ある)
    let observe_until = |timeline: &mut PlayoutTimeline, wall_us: &mut i64, until_us: i64| {
        while *wall_us < until_us {
            timeline.observe(Track::Video, EPOCH_US + *wall_us, timestamp_of(*wall_us));
            timeline.observe(
                Track::Audio,
                EPOCH_US + *wall_us,
                timestamp_of(*wall_us - 300_000),
            );
            *wall_us += step_us;
        }
    };

    // 10 秒: 差 300 ms は閾値 (20 ms ごとに観測しているためキューが吸収できる長さは
    // 400 ms、そこから音声の遅れ 50 ms を引いた 350 ms) の内側であり、共有している
    observe_until(&mut timeline, &mut wall_us, 10_000_000);
    assert!(timeline.sharing_bases(), "差が閾値の内側なら共有すること");

    // 1 回目の解除: targetLatency を上げると閾値が下がり、差 300 ms が閾値 100 ms を超える
    timeline.set_target_latency_ms(450);
    observe_until(&mut timeline, &mut wall_us, 11_000_000);
    assert_eq!(timeline.unshared_reason(), UnsharedReason::Difference);
    // 閾値を戻すと差は内側へ戻り、2 秒の早期解除で共有が戻る
    timeline.set_target_latency_ms(0);
    observe_until(&mut timeline, &mut wall_us, 14_000_000);
    assert!(
        timeline.sharing_bases(),
        "1 回目は原因が去って 2 秒で早期解除されること"
    );

    // 2 回目の解除: 直近の解除から 30 秒以内のため、以後は早期解除が働かない
    timeline.set_target_latency_ms(450);
    observe_until(&mut timeline, &mut wall_us, 15_000_000);
    assert_eq!(
        timeline.unshared_reason(),
        UnsharedReason::Difference,
        "2 回目の解除が始まること"
    );
    timeline.set_target_latency_ms(0);
    // 原因 (閾値の低下) は去っているが、往復しているため早期解除は働かない
    observe_until(&mut timeline, &mut wall_us, 20_000_000);
    assert!(!timeline.sharing_bases(), "往復している間は保持すること");
    assert_eq!(timeline.unshared_reason(), UnsharedReason::Hold);

    // 2 回目の解除の 29 秒後はまだ保持している
    observe_until(&mut timeline, &mut wall_us, 15_000_000 + 29_000_000);
    assert_eq!(
        timeline.unshared_reason(),
        UnsharedReason::Hold,
        "30 秒の保持が満了する 1 秒前はまだ保持すること"
    );
    assert!(!timeline.sharing_bases());

    // 2 回目の解除の 31 秒後は、保持が満了して共有が戻る
    observe_until(&mut timeline, &mut wall_us, 15_000_000 + 31_000_000);
    assert!(
        timeline.sharing_bases(),
        "30 秒の保持が満了して共有が戻ること"
    );
}

/// 映像の学習分布が上限超過だけになっても、空を遅延 0 として適用しないこと
#[test]
fn only_over_cap_jitter_keeps_the_previous_video_delay() {
    let mut timeline = PlayoutTimeline::new();
    for index in 0..160i64 {
        let media_us = index * 50_000;
        // 基準の 0 ms は 10 秒窓へ残すが、2 秒の学習窓は 40 ms だけにしておく
        let jitter_us = if index < 40 {
            0
        } else if index < 100 {
            40_000
        } else {
            600_000
        };
        timeline.observe(
            Track::Video,
            media_us + 20_000 + jitter_us,
            EPOCH_US + media_us,
        );
        if index >= 100 {
            assert_eq!(
                timeline.video_delay_us(),
                Some(40_000),
                "有効な観測が無い間は直前値を保つこと: index={index}"
            );
        }
    }
}

/// 圧縮の不感帯は有効な学習の 1,999 ms まで保ち、2,000 ms で下限へ移ること
#[test]
fn compression_deadband_follows_the_learning_window() {
    let mut timeline = PlayoutTimeline::new();
    assert_eq!(
        timeline.compression_deadband_us(20_000),
        20_000,
        "未観測なら初期値を保つこと"
    );
    let mut learned_at_us = 0i64;
    let mut at_us = 0i64;
    while at_us < 1_000_000 {
        timeline.observe(Track::Audio, at_us, at_us);
        if timeline.audio_delay_stats().jitter_us.is_some() {
            learned_at_us = at_us;
            break;
        }
        at_us += 20_000;
    }
    assert!(learned_at_us > 0, "実際に初期学習を終えてから窓を測ること");
    let mut at_us = learned_at_us + 20_000;
    while at_us < learned_at_us + 1_999_000 {
        timeline.observe(Track::Audio, at_us, at_us);
        at_us += 20_000;
    }
    timeline.observe(
        Track::Audio,
        learned_at_us + 1_999_000,
        learned_at_us + 1_999_000,
    );
    assert_eq!(
        timeline.compression_deadband_us(20_000),
        20_000,
        "1,999 ms までは初期値を保つこと"
    );
    timeline.observe(
        Track::Audio,
        learned_at_us + 2_000_000,
        learned_at_us + 2_000_000,
    );
    assert_eq!(
        timeline.compression_deadband_us(20_000),
        TIMELINE_MIN_COMPRESSION_DEADBAND_US,
        "2,000 ms で下限へ移ること"
    );
}

/// 到着基準の同期先は目標値で代用せず、実際の深さとその回復に追従すること
#[test]
fn audio_arrival_delay_observation_drives_the_sync() {
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, 1_000_000, 1_000_000);
    timeline.observe(Track::Video, 1_000_000, 1_000_000);
    assert_eq!(timeline.audio_arrival_delay_us(), Some(50_000));
    timeline.observe_audio_arrival_delay(Some(10_000), 1_000_000);
    assert_eq!(
        timeline.audio_arrival_delay_us(),
        Some(10_000),
        "再同期直後の浅い実出力を隠さないこと"
    );
    timeline.observe_audio_arrival_delay(Some(50_000), 1_100_000);
    assert_eq!(
        timeline.audio_arrival_delay_us(),
        Some(50_000),
        "深さが戻った後は実値を使うこと"
    );
    timeline.reset_track(Track::Audio);
    assert_eq!(
        timeline.audio_arrival_delay_us(),
        None,
        "出力を止めた後へ古い実値を持ち越さないこと"
    );
}

/// 映像の一時的な遅延が消えたら、同期用の待ちを保持せず通常の予算へ戻すこと
#[test]
fn temporary_video_delay_is_released() {
    let mut timeline = create_timeline();
    let mut available_us = 0i64;
    let mut maximum_delay_us = 0i64;
    for index in 0..400i64 {
        let media_us = index * FRAME_US;
        let extra_us = if (100..150).contains(&index) {
            120_000
        } else {
            0
        };
        available_us = (available_us + 100).max(media_us + extra_us);
        timeline.observe(
            Track::Video,
            EPOCH_US + available_us,
            timestamp_of(media_us),
        );
        maximum_delay_us = maximum_delay_us.max(timeline.video_delay_us().unwrap_or(0));
    }
    assert!(
        maximum_delay_us >= 100_000,
        "実際に遅れている間は到着を待つこと: {maximum_delay_us}"
    );
    assert!(
        timeline.video_delay_us().unwrap_or(i64::MAX) <= TOLERANCE_US,
        "過去の遅れを引きずらないこと: {:?}",
        timeline.video_delay_us()
    );
}

/// 音声の残差が周期的に上下しても共通の遅延を積み上げないこと
#[test]
fn the_shared_floor_does_not_accumulate_the_playout_residual() {
    let mut timeline = PlayoutTimeline::new();
    for index in 0..1_000i64 {
        let at_us = 1_000_000 + index * 20_000;
        timeline.observe(Track::Audio, at_us, at_us);
        timeline.observe(Track::Video, at_us, at_us);
        let target_us = timeline
            .present_us(Track::Audio, at_us)
            .expect("音声の基準がある");
        let residual_us = if (index / 50) % 2 == 0 { 80_000 } else { 0 };
        timeline.record_presentation_with_target(
            Track::Audio,
            at_us,
            target_us + residual_us,
            Some(target_us),
        );
        // 開始時を含む音声の自然な遅れ (50 ms) と残差の最大 (80 ms) の和までに留まること
        assert!(
            timeline.video_delay_us().unwrap_or(i64::MAX) <= 130_010,
            "補償した遅延を再び足さないこと: index={index}"
        );
    }
}

/// 映像は音声の実際の出力時刻へ追従し、同じ残差で遅延を積み上げないこと
#[test]
fn the_video_follows_the_actual_audio_output() {
    let mut timeline = PlayoutTimeline::new();
    for index in 0..100i64 {
        let at_us = 1_000_000 + index * 20_000;
        timeline.observe(Track::Audio, at_us, at_us);
        timeline.observe(Track::Video, at_us, at_us);
        let target_us = timeline
            .present_us(Track::Audio, at_us)
            .expect("音声の基準がある");
        let actual_us = target_us + 20_000;
        timeline.record_presentation_with_target(Track::Audio, at_us, actual_us, Some(target_us));
        let video_present_us = timeline
            .present_us(Track::Video, at_us)
            .expect("映像の基準がある");
        assert!(
            (actual_us - video_present_us).saturating_abs() <= 5_010,
            "音声の実際の出力時刻へ映像が追従すること: index={index}"
        );
        assert!(
            timeline.video_delay_us().unwrap_or(i64::MAX) <= 100_000,
            "残差を繰り返し加算しないこと: index={index}"
        );
    }
    timeline.reset_track(Track::Audio);
    assert_eq!(
        timeline.delay_breakdown().audio_playout_correction_us,
        0,
        "停止で出力の実績を消すこと"
    );
}

/// 出力時計の対応が途切れたら古い残差を失効させること
#[test]
fn lost_output_clock_expires_the_residual() {
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, 1_000_000, 1_000_000);
    timeline.observe(Track::Video, 1_000_000, 1_000_000);
    // 予定 (1_050_000) より 20 ms 遅れて鳴った
    timeline.record_presentation_with_target(Track::Audio, 1_000_000, 1_070_000, Some(1_050_000));
    // 音声の予約は続くが、target を渡さないため残差の時刻は更新されない
    timeline.record_presentation(Track::Audio, 2_100_000, 2_170_000);
    timeline.observe(Track::Video, 2_200_000, 2_200_000);
    assert_eq!(
        timeline.delay_breakdown().audio_playout_correction_us,
        0,
        "最後の有効な対応から 1 秒で失効すること"
    );
}

/// 学習に使うかの判定は、中央値ではなく現フレームの TIMESTAMP 間隔で行うこと
#[test]
fn learns_uses_the_current_frame_interval() {
    let mut timeline = PlayoutTimeline::new();
    let mut wall_us = 10_000_000;
    let mut timestamp_us = 1_000_000;
    // 40 ms 間隔で届く映像を 30 枚流し、間隔の中央値を 40 ms にし、追いつきを終わらせる
    for _ in 0..30 {
        timeline.observe(Track::Video, wall_us, timestamp_us);
        wall_us += 40_000;
        timestamp_us += 40_000;
    }
    // 以降は 40 ms 間隔のフレームの後に、TIMESTAMP が 10 ms しか進んでいないフレームが
    // 19 ms 後に届く組を繰り返す。現フレームの間隔 (10 ms) の半分 (5 ms) 以上なので
    // 学習し、9 ms の遅れとして目標に現れる。中央値 (40 ms) の半分 (20 ms) 未満なので、
    // 中央値で判定すると学習しない
    for _ in 0..10 {
        // 間隔の長いフレーム (40 ms、到着は 31 ms 後) で中央値を保つ
        wall_us += 31_000;
        timestamp_us += 40_000;
        timeline.observe(Track::Video, wall_us, timestamp_us);
        // 間隔の短いフレーム (10 ms、到着は 19 ms 後)
        wall_us += 19_000;
        timestamp_us += 10_000;
        timeline.observe(Track::Video, wall_us, timestamp_us);
    }
    assert_eq!(
        timeline.video_delay_us(),
        Some(9_000),
        "現フレームの間隔で学習を判定し、9 ms の遅れを学習すること"
    );
}

/// まとまって届いたフレーム (cache の再生) を表示の遅れの目標に使わないこと
#[test]
fn cache_replay_is_not_learned() {
    // 30 fps のフレームが 2 ms 間隔で 90 枚 (メディア時刻で 3 秒分) 届く
    let mut timeline = create_timeline();
    for index in 0..90i64 {
        let media_us = index * FRAME_US;
        timeline.observe(
            Track::Video,
            EPOCH_US + index * 2_000,
            timestamp_of(media_us),
        );
    }
    assert_eq!(timeline.video_delay_us(), Some(0));
}

/// live に追いつくまでに届いた揺らぎは学習しないこと
#[test]
fn catch_up_arrivals_are_not_learned() {
    let mut timeline = PlayoutTimeline::new();
    // 基準の遅れが 250 ms ごとに 20 ms 以上下がる (live へ追いついている最中) 観測を続ける。
    // 遅れは大きいが、これは経路の揺らぎではない
    for index in 0..30i64 {
        let wall_us = 10_000_000 + index * 33_333 + 100_000;
        let timestamp_us = 1_000_000 + index * 53_333;
        timeline.observe(Track::Video, wall_us, timestamp_us);
    }
    assert_eq!(
        timeline.video_delay_us(),
        Some(0),
        "追いつき中は学習しないこと"
    );
    // 追いついた後に届いた揺らぎは学習する
    let mut wall_us = 11_000_000;
    let mut timestamp_us = 2_599_990;
    for index in 0..100i64 {
        let jitter_us = if index % 10 == 0 { 40_000 } else { 0 };
        wall_us += 33_333;
        timestamp_us += 33_333;
        timeline.observe(Track::Video, wall_us + jitter_us, timestamp_us);
    }
    assert_eq!(
        timeline.video_delay_us(),
        Some(40_000),
        "追いついた後の揺らぎだけを学習すること"
    );
}

/// 音声の開始時の揺らぎが 40 ms でも、出力の先行量が未観測なら下限を使うこと
#[test]
fn audio_budget_floor_holds_until_the_output_clock_arrives() {
    let mut timeline = PlayoutTimeline::new();
    for index in 0..200i64 {
        let media_us = index * 20_000;
        let jitter_us = if index % 5 == 4 { 40_000 } else { 0 };
        timeline.observe(
            Track::Audio,
            EPOCH_US + media_us + jitter_us,
            timestamp_of(media_us),
        );
    }
    assert_eq!(timeline.audio_delay_stats().jitter_us, Some(40_000));
    assert_eq!(timeline.playout_delay_us(), Some(50_000));
    // 音声の再開では旧 Context の出力先行量を捨てる
    timeline.reset_track(Track::Audio);
    assert_eq!(timeline.audio_delay_stats().output_lead_us, None);
    assert_eq!(timeline.audio_delay_stats().target_us, 50_000);
}

/// 実績から A/V のずれが読めること
#[test]
fn skew_uses_fresh_presentations() {
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, 1_000_000, 1_000_000);
    timeline.observe(Track::Video, 1_000_000, 1_000_000);
    let timestamp_us = timestamp_of(1_000_000);
    let delay_us = timeline
        .presentation_delay_us()
        .expect("表示の遅れが決まる");
    let presented_us = timestamp_us + delay_us;
    let now_us = presented_us + 30_000;
    // 片方だけでは推定しない
    timeline.record_presentation(Track::Audio, timestamp_us, presented_us);
    assert_eq!(timeline.skew_us(now_us), None);
    timeline.record_presentation(Track::Video, timestamp_us, presented_us);
    assert_eq!(timeline.skew_us(now_us), Some(0), "同じ差ならずれは 0");
    // 映像だけ 30 ms 遅らせると正のずれになる
    timeline.record_presentation(Track::Video, timestamp_us, presented_us + 30_000);
    assert_eq!(timeline.skew_us(now_us), Some(30_000));
    // 1 秒より古い実績は使わない
    timeline.record_presentation(Track::Audio, timestamp_us, presented_us - 2_000_000);
    assert_eq!(timeline.skew_us(now_us), None);
}

/// reset は基準と学習と実績を消し、targetLatency は残すこと
#[test]
fn reset_clears_everything_but_the_target_latency() {
    let mut timeline = create_timeline();
    observe_pair(&mut timeline, EPOCH_US, 0);
    timeline.set_target_latency_ms(300);
    let timestamp_us = timestamp_of(1_000_000);
    let presented_us = timeline
        .present_us(Track::Audio, timestamp_us)
        .expect("表示時刻が決まる");
    timeline.record_presentation(Track::Audio, timestamp_us, presented_us);
    timeline.record_presentation(Track::Video, timestamp_us, presented_us);
    assert_eq!(timeline.skew_us(presented_us), Some(0));
    let generation = timeline.generation();
    let epoch = timeline.audio_presentation_epoch();

    timeline.reset();
    assert_eq!(timeline.generation(), generation + 1);
    assert_eq!(
        timeline.audio_presentation_epoch(),
        epoch + 1,
        "音声の表示の世代も進めること"
    );
    assert_eq!(timeline.presentation_delay_us(), None);
    assert_eq!(timeline.playout_delay_us(), None);
    assert_eq!(timeline.skew_us(presented_us), None);
    assert_eq!(timeline.present_us(Track::Video, timestamp_of(0)), None);
    // targetLatency は呼び出し側が決めた値であり、reset では消さない
    assert_eq!(timeline.target_latency_ms(), 300);
    // 次の観測で作り直す
    timeline.observe(Track::Video, EPOCH_US, timestamp_of(0));
    assert_eq!(timeline.presentation_delay_us(), Some(300_000));
}

/// 音声だけを消すと映像だけの値になり、世代は進まないこと
#[test]
fn reset_stream_keeps_the_other_track_and_the_generation() {
    let mut timeline = create_timeline();
    timeline.observe(Track::Audio, EPOCH_US, timestamp_of(0));
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        timeline.observe(Track::Video, EPOCH_US + media_us, timestamp_of(media_us));
    }
    assert_eq!(
        timeline.playout_delay_us(),
        Some(TIMELINE_AUDIO_DELAY_FLOOR_US)
    );
    // 音声の実績 (同期ずれの推定に使う) も作っておく
    let timestamp_us = timestamp_of(1_000_000);
    let presented_us = timeline
        .present_us(Track::Video, timestamp_us)
        .expect("映像の表示時刻が決まる");
    timeline.record_presentation(Track::Audio, timestamp_us, presented_us);
    timeline.record_presentation(Track::Video, timestamp_us, presented_us);
    assert_eq!(timeline.skew_us(presented_us), Some(0));
    let generation = timeline.generation();
    let epoch = timeline.audio_presentation_epoch();

    timeline.reset_track(Track::Audio);

    // 音声の値は消える
    assert_eq!(timeline.playout_delay_us(), None);
    // 映像の表示の遅れは揺らぎ 0 のまま (音声の遅延を含まない)
    assert_eq!(timeline.video_delay_us(), Some(0));
    assert_eq!(wall_us_of(&timeline, Track::Video, 0), EPOCH_US);
    assert_eq!(
        wall_us_of(&timeline, Track::Video, 1_000_000),
        EPOCH_US + 1_000_000
    );
    // 消したトラックの実績は残らない
    assert_eq!(timeline.skew_us(presented_us), None, "音声の実績を消すこと");
    // 世代は進めない
    assert_eq!(timeline.generation(), generation, "世代を進めないこと");
    // 音声の表示の世代は進め、古い描画の通知を新しい基準と区別できるようにする
    assert_eq!(
        timeline.audio_presentation_epoch(),
        epoch + 1,
        "音声の表示の世代を進めること"
    );
    // 映像を消しても音声の表示の世代は進めない
    timeline.reset_track(Track::Video);
    assert_eq!(timeline.audio_presentation_epoch(), epoch + 1);
}

/// TIMESTAMP が飛んだら基準を取り直すこと
#[test]
fn timestamp_jump_starts_a_new_generation() {
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, EPOCH_US, timestamp_of(0));
    let generation = timeline.generation();
    // TIMESTAMP が 3 秒進んだフレームが届く
    let jump_us = 3_000_000;
    assert!(jump_us >= TIMELINE_DISCONTINUITY_US);
    timeline.observe(
        Track::Audio,
        EPOCH_US + 2 * FRAME_US,
        timestamp_of(2 * FRAME_US + jump_us),
    );
    assert_eq!(timeline.generation(), generation + 1, "取り直すこと");
    // 取り直した後も表示時刻が求まる
    assert!(
        timeline
            .present_us(Track::Audio, timestamp_of(2 * FRAME_US + jump_us))
            .is_some()
    );
}

/// 戻った TIMESTAMP の飛びは、TIMESTAMP の後退量に 1 フレーム分の進行だけを足して判定すること
///
/// 1 フレーム後に壁時計からのずれをちょうど 2 秒戻す補正では、TIMESTAMP の差は補正量より
/// 1 フレーム分短い。その 1 フレームは媒体の進行として足すが、長い無着の時間の全体は
/// 足さない。判定は観測を加えないため、何度呼んでも状態は変わらない。
#[test]
fn backward_timestamp_counts_only_one_frame_of_progress() {
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, 3_000_000, 3_000_000);
    timeline.observe(Track::Audio, 3_020_000, 3_020_000);
    // TIMESTAMP の差は 1,980 ms だが、壁時計からのずれはちょうど 2 秒変わる
    assert!(
        timeline.has_timestamp_discontinuity(Track::Audio, 3_040_000, 1_040_000),
        "1 フレームの進行を含めて 2 秒戻った時刻を飛びとみなすこと"
    );
    assert!(
        !timeline.has_timestamp_discontinuity(Track::Audio, 3_040_000, 1_040_001),
        "2 秒に 1 µs 足りない戻りは飛びとみなさないこと"
    );
    // 500 ms の無着の後は壁時計からのずれが 2 秒を超えるが、足す進行は 1 フレーム (20 ms)
    // までであり、TIMESTAMP 自体の後退量で判定する
    assert!(
        !timeline.has_timestamp_discontinuity(Track::Audio, 3_520_000, 1_041_000),
        "長い無着の時間を媒体の進行とみなさないこと"
    );
    assert!(timeline.has_timestamp_discontinuity(Track::Audio, 3_520_000, 1_040_000));
    // 同じ媒体位置が届き続けても、到着と TIMESTAMP の差が開くだけで時計は変わっていない
    assert!(
        !timeline.has_timestamp_discontinuity(Track::Audio, 13_020_000, 3_020_000),
        "同じ媒体位置を飛びとみなさないこと"
    );
    // 直前の観測より前の壁時計の出力は飛びとみなさない
    assert!(
        !timeline.has_timestamp_discontinuity(Track::Audio, 3_019_999, 1_000_000_000),
        "壁時計の戻った出力を飛びとみなさないこと"
    );

    // 判定どおりに観測すると基準を取り直し、音声の表示の世代も進む
    let generation = timeline.generation();
    let epoch = timeline.audio_presentation_epoch();
    timeline.observe(Track::Audio, 3_040_000, 1_040_000);
    assert_eq!(timeline.generation(), generation + 1, "基準を取り直すこと");
    assert_eq!(timeline.audio_presentation_epoch(), epoch + 1);
}

/// 負の設定値は 0 として扱うこと
#[test]
fn negative_config_values_are_clamped() {
    let config = TimelineConfig {
        max_presentation_delay_ms: -100,
        target_latency_ms: -50,
        ..TimelineConfig::default()
    };
    let mut timeline = PlayoutTimeline::with_config(config);
    timeline.observe(Track::Audio, 10_000_000, 1_000_000);
    assert_eq!(timeline.target_latency_ms(), 0);
    assert_eq!(
        timeline.presentation_extra_delay_us(),
        Some(0),
        "上限が 0 なら表示の遅れも 0"
    );
    assert_eq!(timeline.target_latency_limited_us(), 0);
}

/// 再生遅延の目標にする百分位が配信 fps から決まること
#[test]
fn playout_delay_percentile_follows_the_frame_rate() {
    assert_eq!(
        playout_delay_percentile(None),
        TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM,
        "フレーム間隔が不明なら下限を使うこと"
    );
    assert_eq!(
        playout_delay_percentile(Some(0)),
        TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM
    );
    assert_eq!(
        playout_delay_percentile(Some(-1)),
        TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM
    );
    // 30 fps (33.3 ms) で約 96.7%
    assert_eq!(playout_delay_percentile(Some(FRAME_US)), 966_667);
    // 120 fps (8.3 ms) で約 99.2%
    assert_eq!(playout_delay_percentile(Some(FAST_FRAME_US)), 991_667);
    // 10 fps (100 ms) は下限の 95% に切られる
    assert_eq!(
        playout_delay_percentile(Some(100_000)),
        TIMELINE_MIN_PLAYOUT_DELAY_PERCENTILE_PPM
    );
}

/// 表示待ちのキューが吸収できる表示の遅れが枚数から決まること
#[test]
fn playout_queue_cap_follows_the_queue_size() {
    assert_eq!(
        playout_queue_cap_us(MAX_QUEUED_FRAMES, None),
        TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000,
        "フレーム間隔が不明なら上限を返すこと"
    );
    assert_eq!(
        playout_queue_cap_us(MAX_QUEUED_FRAMES, Some(FRAME_US)),
        (MAX_QUEUED_FRAMES - TIMELINE_QUEUE_HEADROOM_FRAMES) as i64 * FRAME_US
    );
    assert_eq!(
        playout_queue_cap_us(TIMELINE_QUEUE_HEADROOM_FRAMES, Some(FRAME_US)),
        0,
        "余裕分しか無ければ 0 になること"
    );
    assert_eq!(
        playout_queue_cap_us(0, Some(FRAME_US)),
        0,
        "上限が 0 でも負にならないこと"
    );
}

/// 音声を到着基準で並べるときの再生の遅れが下限と上限の間に切られること
#[test]
fn audio_arrival_delay_clamps_between_floor_and_cap() {
    assert_eq!(
        TIMELINE_AUDIO_DELAY_FLOOR_US, 50_000,
        "音声の再生の遅れの下限は 50 ms であること"
    );
    assert_eq!(
        audio_arrival_delay_us(TIMELINE_AUDIO_DELAY_FLOOR_US),
        TIMELINE_AUDIO_DELAY_FLOOR_US,
        "下限ちょうどの遅れはそのまま使うこと"
    );
    assert_eq!(
        audio_arrival_delay_us(TIMELINE_AUDIO_DELAY_FLOOR_US - 1),
        TIMELINE_AUDIO_DELAY_FLOOR_US,
        "下限を下回る遅れは下限まで上げること"
    );
    assert_eq!(audio_arrival_delay_us(0), TIMELINE_AUDIO_DELAY_FLOOR_US);
    assert_eq!(audio_arrival_delay_us(90_000), 90_000);
    assert_eq!(audio_arrival_delay_us(1_000_000), TIMELINE_ARRIVAL_DELAY_US);
    assert_eq!(
        audio_arrival_delay_us(TIMELINE_ARRIVAL_DELAY_US),
        TIMELINE_ARRIVAL_DELAY_US,
        "上限ちょうどの遅れはそのまま使うこと"
    );
}

/// 補償の予算は基準の差だけを保護し、同じ向きのバッファ差は別に足すこと
#[test]
fn sync_compensation_limit_protects_only_the_base_difference() {
    assert_eq!(
        TIMELINE_MAX_COMPENSATED_DIFFERENCE_US, 100_000,
        "基準の差の保護は 100 ms であること"
    );
    for (base_difference_us, buffer_difference_us, expected_us) in [
        // バッファ差が基準の差と同方向なら、その全額を予算へ足す
        (0, 80_000, 180_000),
        (130_000, 80_000, 180_000),
        // 全体が負でバッファ差も負なら、逆向きのバッファ差を足す (JS の
        // Math.sign(base + buffer) * buffer)
        (0, -80_000, 180_000),
        (-130_000, -80_000, 180_000),
        // バッファが基準の差を相殺している (全体が正だがバッファは負) なら、足さない
        (200_000, -80_000, 100_000),
        (0, 0, 100_000),
    ] {
        assert_eq!(
            sync_compensation_limit_us(base_difference_us, buffer_difference_us),
            expected_us,
            "base={base_difference_us} buffer={buffer_difference_us} の補償の予算"
        );
    }
}

/// 基準の差が閾値を超えたら共有せず、大きい側は表示時刻を返さないこと
#[test]
fn sharing_bases_follows_the_difference_limit() {
    // 30 fps のフレーム間隔を覚えさせる (キューが吸収できる長さが上限の 500 ms を超える)
    let mut timeline = create_timeline();
    for index in 0..30i64 {
        let media_us = index * FRAME_US;
        timeline.observe(Track::Video, EPOCH_US + media_us, timestamp_of(media_us));
    }
    // 閾値は表示の遅れの上限 (500 ms) から音声の表示の遅れ (下限の 50 ms) を引いた 450 ms
    timeline.observe(
        Track::Audio,
        EPOCH_US
            + (TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000 - TIMELINE_AUDIO_DELAY_FLOOR_US + 1_000),
        timestamp_of(0),
    );
    assert!(!timeline.sharing_bases(), "閾値を超えたら共有しないこと");
    assert_eq!(timeline.unshared_reason(), UnsharedReason::Difference);
}

/// 閾値の下限を下回る差でも共有しないこと
#[test]
fn sharing_bases_use_the_difference_floor() {
    let mut timeline = create_timeline();
    timeline.observe(Track::Video, EPOCH_US, timestamp_of(0));
    timeline.observe(Track::Audio, EPOCH_US + 150_000, timestamp_of(0));
    // キューが吸収できる 500 ms から targetLatency の 450 ms を引くと 50 ms になり、
    // 下限の 100 ms を使う。差 150 ms は閾値を超える
    timeline.set_target_latency_ms(TIMELINE_MAX_PRESENTATION_DELAY_MS - 50);
    assert_eq!(TIMELINE_MIN_BASE_DIFFERENCE_MS, 100);
    assert!(!timeline.sharing_bases());
    // 差が下限の内側なら共有する
    let mut shared = create_timeline();
    shared.observe(Track::Video, EPOCH_US, timestamp_of(0));
    shared.observe(
        Track::Audio,
        EPOCH_US + TIMELINE_MIN_BASE_DIFFERENCE_MS * 1_000,
        timestamp_of(0),
    );
    shared.set_target_latency_ms(TIMELINE_MAX_PRESENTATION_DELAY_MS - 50);
    assert!(shared.sharing_bases(), "差が下限の内側なら共有すること");
}

/// 遅延の内訳が表示の遅れの内訳と一致すること
#[test]
fn delay_breakdown_splits_basis_jitter_and_sync() {
    let mut timeline = create_timeline();
    observe_pair(&mut timeline, EPOCH_US, 0);
    let breakdown = timeline.delay_breakdown();
    assert!(breakdown.sharing_bases);
    assert_eq!(breakdown.unshared_reason, UnsharedReason::None);
    assert_eq!(breakdown.base_drift_limit_us, TIMELINE_BASE_DRIFT_US);
    assert_eq!(
        breakdown.presentation_delay_cap_us,
        TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000
    );
    for track in [breakdown.audio, breakdown.video] {
        let base_us = track.base_delay_us.expect("基準の遅れが決まる");
        let jitter_us = track.jitter_delay_us.expect("jitter buffer の遅延が決まる");
        // 表示の遅れ = 基準の遅れ + max(jitter buffer の遅延, targetLatency) + 同期の分
        assert_eq!(
            track.presentation_delay_us.expect("表示の遅れが決まる"),
            base_us
                + jitter_us.max(timeline.target_latency_ms() * 1_000)
                + track.sync_extra_delay_us
        );
    }
    assert_eq!(
        breakdown.base_difference_us.expect("差が決まる"),
        breakdown.audio.base_delay_us.expect("音声の基準がある")
            - breakdown.video.base_delay_us.expect("映像の基準がある")
    );
    assert_eq!(
        breakdown.audio_delay.target_us,
        TIMELINE_AUDIO_DELAY_FLOOR_US
    );
}

/// 動きの判定に使う直近の窓が公開されていること
#[test]
fn delay_breakdown_reports_the_recent_window() {
    assert_eq!(TIMELINE_BASE_DIFFERENCE_RECENT_WINDOW_US, 2_000_000);
    assert_eq!(TIMELINE_JITTER_WINDOW_US, 2_000_000);
    assert_eq!(TIMELINE_WINDOW_US, 10_000_000);
}

/// メディア時刻ごとの揺らぎ (マイクロ秒) の列を作る決定論的な擬似乱数
///
/// moqt-js の `timeline.test.ts` の `jitterSequence` と同じく、同じ seed から同じ列を
/// 作る (JS と同じ倍精度の計算で剰余を取る)。2% が 40 ms、0.1% が 200 ms 遅れ、それ以外は
/// 0 ms である。
fn jitter_sequence(count: usize, seed: f64) -> Vec<i64> {
    let mut values = Vec::with_capacity(count);
    let mut state = seed;
    for _ in 0..count {
        state = (state * 1_103_515_245.0 + 12_345.0) % 2_147_483_648.0;
        let roll = state / 2_147_483_648.0;
        if roll < 0.02 {
            values.push(40_000);
        } else if roll > 0.999 {
            values.push(200_000);
        } else {
            values.push(0);
        }
    }
    values
}

/// 120 秒の到着列を作る (音声 20 ms、映像 30 fps、どちらも揺らぎあり)
///
/// 返り値は観測の時刻の順に並べた (観測の時刻, トラック, メディア時刻) の列である。
/// 音声と映像の揺らぎは別の seed から作る (moqt-js の `buildArrivals` と同じ)。
fn build_jittered_arrivals() -> Vec<(i64, Track, i64)> {
    let duration_us = 120_000_000i64;
    let audio_frame_us = 20_000i64;
    let audio_count = (duration_us / audio_frame_us) as usize;
    let video_count = (duration_us / FRAME_US) as usize;
    let audio_jitter = jitter_sequence(audio_count, 7.0);
    let video_jitter = jitter_sequence(video_count, 11.0);
    let mut arrivals: Vec<(i64, Track, i64)> = Vec::new();
    for (index, jitter_us) in audio_jitter.iter().enumerate() {
        let media_us = index as i64 * audio_frame_us;
        arrivals.push((EPOCH_US + media_us + jitter_us, Track::Audio, media_us));
    }
    for (index, jitter_us) in video_jitter.iter().enumerate() {
        let media_us = index as i64 * FRAME_US;
        arrivals.push((EPOCH_US + media_us + jitter_us, Track::Video, media_us));
    }
    arrivals.sort_by_key(|(at_us, _, _)| *at_us);
    arrivals
}

/// 時計の対応付けの不感帯と表示の遅れを与えても、同期ずれの推定がその予算に収まること
///
/// moqt-js の `timeline.test.ts` の「recordPresentation: 出力観測が揺れても skewMs が予算内に
/// 収まる」を、moqt-rs の実装に合わせて導出し直したものである。moqt-rs の記録値は最初から
/// 「描画を観測した時刻」であり write 時刻ではないため、moqt-js のような write の系統誤差は
/// 無い。代わりに、映像の実績には 1 回の表示の機会の遅れ (呼び出し側のループ周期) が乗る。
/// ここではその遅れを 1 ms として与え、定常状態の推定が
/// 「音声の時計の対応付けの不感帯 (30 ms) + 表示の遅れ (1 ms) + A/V 同期の不感帯 (5 ms)」に
/// 収まることを確かめる。
///
/// 逃げ道 (`draw_late`) の最悪値 (`MAX_PRESENTATION_LAG_US` + ループ周期) は、時間軸の
/// テストではなく buffer の不変条件
/// (`tests/test_playout/buffer.rs::select_nearest_never_draws_older_than_the_lag_limit`) が
/// 固定する。
#[test]
fn skew_stays_within_the_clock_deadband_and_the_display_delay_budget() {
    // 音声の時計の対応付けの不感帯 (30 ms)
    const AUDIO_CLOCK_DEADBAND_US: i64 = 30_000;
    // 1 回の表示の機会の遅れ。1 ms ループの 1 周期 (実測は 1〜3 ms)
    const DISPLAY_DELAY_US: i64 = 1_000;
    let mut timeline = create_timeline();
    let arrivals = build_jittered_arrivals();
    let mut max_skew_us = 0i64;
    let mut last_skew_us = None;
    for (index, (at_us, track, media_us)) in arrivals.iter().enumerate() {
        let timestamp_us = timestamp_of(*media_us);
        timeline.observe(*track, *at_us, timestamp_us);
        let presentation_us = timeline
            .present_us(*track, timestamp_us)
            .expect("表示時刻が決まること");
        // 音声は時計の対応付けの不感帯 (30 ms) まで、映像は 1 回の表示の機会の遅れ
        // (1 ms) だけずらして実績を記録する (映像をずらさないと、実装が許す表示の遅れが
        // 予算から消えてテストが実装より甘くなる)
        let deviation_us = match track {
            Track::Audio => AUDIO_CLOCK_DEADBAND_US * (index % 2) as i64,
            Track::Video => DISPLAY_DELAY_US,
        };
        timeline.record_presentation(
            *track,
            timestamp_us,
            presentation_us.saturating_add(deviation_us),
        );
        if let Some(skew_us) = timeline.skew_us(*at_us) {
            max_skew_us = max_skew_us.max(skew_us.saturating_abs());
            last_skew_us = Some(skew_us);
        }
    }
    // 音声の目標遅延が段差で上がった直後は、次の観測で同期の制御が合わせるまで映像が
    // 先行する。定常状態では不感帯と表示の遅れの予算に収まる
    let last_skew_us = last_skew_us.expect("最後の同期ずれが求められること");
    assert!(
        last_skew_us.saturating_abs()
            <= AUDIO_CLOCK_DEADBAND_US + DISPLAY_DELAY_US + TIMELINE_SYNC_MIN_DELTA_US,
        "定常状態のずれが不感帯 + 表示の遅れの予算を超えた: {last_skew_us}"
    );
    assert!(
        max_skew_us <= TIMELINE_MAX_PRESENTATION_DELAY_MS * 1_000,
        "推移中のずれが表示の遅れの上限を超えた: {max_skew_us}"
    );
}

/// 出力の残差の平滑化は四捨五入すること
///
/// 切り捨てを続けると、再帰フィルタの定常状態で下振れが積もる (レビュー M-2)。
/// 1 µs の残差を入れた後に残差 0 の記録が来たとき、切り捨てなら 0 µs、四捨五入なら
/// 1 µs になる値で固定する。
#[test]
fn the_output_residual_is_rounded_to_the_nearest_microsecond() {
    let mut timeline = PlayoutTimeline::new();
    let timestamp_us = timestamp_of(0);
    timeline.observe(Track::Audio, EPOCH_US, timestamp_us);
    timeline.observe(Track::Video, EPOCH_US, timestamp_us);
    let audio_target_us = timeline
        .present_us(Track::Audio, timestamp_us)
        .expect("音声の表示時刻が決まる");
    // 最初の記録は残差そのもの (平滑化前) になる。1 µs 遅れて鳴った
    timeline.record_presentation_with_target(
        Track::Audio,
        timestamp_us,
        audio_target_us + 1,
        Some(audio_target_us),
    );
    assert_eq!(
        timeline.delay_breakdown().audio_playout_correction_us,
        1,
        "最初の残差をそのまま使うこと"
    );
    // 19.999 ms 後に残差 0 で鳴った。(1 µs * 250 ms) / (250 ms + 19.999 ms) = 0.926 µs
    // であり、切り捨てなら 0、四捨五入なら 1 になる
    let later_target_us = audio_target_us + 20_000;
    timeline.record_presentation_with_target(
        Track::Audio,
        timestamp_us,
        later_target_us,
        Some(later_target_us),
    );
    assert_eq!(
        timeline.delay_breakdown().audio_playout_correction_us,
        1,
        "平滑化は四捨五入すること (切り捨てなら 0 になる)"
    );
}

/// 音声の待ち時間の下限を設定で変えられること
///
/// moqt-js の `audio.minDelayMs` (0〜100 ms、既定 50 ms) に対応する。揺らぎと実出力の
/// 先行量が下限を下回る間は下限を使い、映像も同じ表示時刻へ揃う。
#[test]
fn audio_min_delay_changes_the_audio_floor() {
    let mut timeline = PlayoutTimeline::with_config(TimelineConfig {
        audio_min_delay_us: 20_000,
        ..TimelineConfig::default()
    });
    observe_pair(&mut timeline, EPOCH_US, 0);
    assert_eq!(timeline.playout_delay_us(), Some(20_000));
    assert_eq!(
        timeline.audio_delay_stats().target_us,
        20_000,
        "未観測の予算の計器も設定した下限を返すこと"
    );
    assert_eq!(wall_us_of(&timeline, Track::Audio, 0), EPOCH_US + 20_000);
    assert_eq!(
        wall_us_of(&timeline, Track::Video, 0),
        EPOCH_US + 20_000,
        "映像も同じ下限へ揃うこと"
    );

    // 負の値は 0 として扱い、揺らぎが無ければ待たない
    let mut timeline = PlayoutTimeline::with_config(TimelineConfig {
        audio_min_delay_us: -1,
        ..TimelineConfig::default()
    });
    observe_pair(&mut timeline, EPOCH_US, 0);
    assert_eq!(timeline.config().audio_min_delay_us, 0);
    assert_eq!(timeline.playout_delay_us(), Some(0));
    assert_eq!(wall_us_of(&timeline, Track::Audio, 0), EPOCH_US);
}

/// 音声の待ち時間の下限を再生の遅れから上限へ切ること
#[test]
fn audio_min_delay_is_capped_by_the_arrival_limit() {
    let timeline = PlayoutTimeline::with_config(TimelineConfig {
        audio_min_delay_us: TIMELINE_ARRIVAL_DELAY_US + 1,
        ..TimelineConfig::default()
    });
    assert_eq!(
        timeline.config().audio_min_delay_us,
        TIMELINE_ARRIVAL_DELAY_US
    );
}

/// `with_config` と `set_target_latency_ms` で targetLatency の適用が一致すること
///
/// 構築直後の `target_latency_limited_us` と `config().target_latency_ms`、同じ観測列を
/// 与えた後の表示の遅れが一致する。正の値 (表示の遅れの上限を超える値を含む) と 0 以下を
/// 確認する。
#[test]
fn with_config_and_setter_apply_target_latency_identically() {
    for target in [90i64, 600, 0, -100] {
        let mut from_config = PlayoutTimeline::with_config(TimelineConfig {
            target_latency_ms: target,
            ..TimelineConfig::default()
        });
        let mut from_setter = PlayoutTimeline::new();
        from_setter.set_target_latency_ms(target);

        let expected = target.max(0);
        assert_eq!(
            from_config.target_latency_ms(),
            expected,
            "with_config の target_latency_ms: target={target}"
        );
        assert_eq!(
            from_config.config().target_latency_ms,
            expected,
            "with_config の config().target_latency_ms: target={target}"
        );
        assert_eq!(
            from_setter.target_latency_ms(),
            expected,
            "setter の target_latency_ms: target={target}"
        );
        assert_eq!(
            from_setter.config().target_latency_ms,
            expected,
            "setter の config().target_latency_ms: target={target}"
        );
        assert_eq!(
            from_config.target_latency_limited_us(),
            from_setter.target_latency_limited_us(),
            "構築直後の切り下げが一致すること: target={target}"
        );

        // 同じ観測列を与える
        for timeline in [&mut from_config, &mut from_setter] {
            observe_pair(timeline, EPOCH_US, 0);
            for index in 0..30i64 {
                let media_us = index * FRAME_US;
                timeline.observe(Track::Video, EPOCH_US + media_us, timestamp_of(media_us));
            }
        }

        assert_eq!(
            from_config.presentation_delay_us(),
            from_setter.presentation_delay_us(),
            "presentation_delay_us が一致すること: target={target}"
        );
        assert_eq!(
            from_config.presentation_extra_delay_us(),
            from_setter.presentation_extra_delay_us(),
            "presentation_extra_delay_us が一致すること: target={target}"
        );
        assert_eq!(
            from_config.video_delay_us(),
            from_setter.video_delay_us(),
            "video_delay_us が一致すること: target={target}"
        );
        assert_eq!(
            from_config.target_latency_limited_us(),
            from_setter.target_latency_limited_us(),
            "観測後の切り下げが一致すること: target={target}"
        );
        assert_eq!(
            from_config.audio_delay_stats().target_us,
            from_setter.audio_delay_stats().target_us,
            "audio_delay_stats().target_us が一致すること: target={target}"
        );
    }
}

/// 同期の根拠の鮮度 (失効、戻ってきたトラックの確かめ直し、停止した相手への補償の戻し方)
///
/// moqt-js の `timelineLowLatency.test.ts` と `timeline.test.ts` の同期の鮮度のテストに
/// 対応する。両方のトラックの観測は、フレーム間隔から決まる寿命
/// ([`TIMELINE_SYNC_OBSERVATION_MIN_LIFETIME_US`] 〜) で失効し、失効したら新しい補償を
/// 足さずに、足した分を失効した時刻から毎秒 20 ms までで戻す。寿命の長さそのものは PBT
/// (`sync_observation_lifetime_follows_the_frame_interval`) が固定する。
mod freshness {
    use super::*;

    /// 復号の出力を観測する (`at_us` は出力の時刻、`media_us` は媒体時刻。どちらも EPOCH
    /// からのマイクロ秒)
    fn observe_at(timeline: &mut PlayoutTimeline, track: Track, at_us: i64, media_us: i64) {
        timeline.observe(track, EPOCH_US + at_us, timestamp_of(media_us));
    }

    /// 映像が止まったら、音声へ足した補償は失効した時刻から毎秒の速さで戻すこと
    ///
    /// 次の表示の機会に映る映像の実績は観測時計を進めず、期限も延ばさない。失効した時点で
    /// 予約を急に詰めず、失効より前の時間は戻す予算に数えない。
    #[test]
    fn stopped_video_decays_the_audio_compensation_from_the_expiry() {
        let mut timeline = create_timeline();
        // 基準が音声 0 ms、映像 130 ms の定常状態を作り、5 秒を最後に映像を止める
        for at_us in (0..=5_000_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, at_us);
            observe_at(&mut timeline, Track::Video, at_us, at_us - 130_000);
        }
        assert_eq!(
            timeline.delay_breakdown().audio.sync_extra_delay_us,
            80_000,
            "音声を映像と同じ表示時刻まで遅らせること"
        );

        // 映像の最後の観測の寿命は 500 ms (20 ms 間隔の 3 倍を下限へ切った値) である
        let expires_at_us = 5_000_000 + TIMELINE_SYNC_OBSERVATION_MIN_LIFETIME_US;
        observe_at(
            &mut timeline,
            Track::Audio,
            expires_at_us - 1_000,
            expires_at_us - 1_000,
        );
        timeline.record_presentation(
            Track::Video,
            timestamp_of(4_870_000),
            EPOCH_US + expires_at_us + 15_000,
        );
        assert!(
            timeline.sharing_bases(),
            "期限に達する前は同期を保ち、未来の表示の実績で期限を過ぎたとみなさないこと"
        );
        observe_at(&mut timeline, Track::Audio, expires_at_us, expires_at_us);
        assert!(
            !timeline.sharing_bases(),
            "期限に達したら新たな同期の補償を止めること"
        );
        assert_eq!(
            timeline.delay_breakdown().audio.sync_extra_delay_us,
            80_000,
            "失効した時点で予約を急に詰めないこと"
        );

        // 失効から次の制御までの 500 ms だけ、毎秒 20 ms の予算を使う
        observe_at(&mut timeline, Track::Audio, 6_000_000, 6_000_000);
        assert_eq!(timeline.delay_breakdown().audio.sync_extra_delay_us, 70_000);
        for at_us in (6_020_000..=60_000_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, at_us);
        }
        let breakdown = timeline.delay_breakdown();
        assert!(!breakdown.sharing_bases);
        assert_eq!(breakdown.audio.sync_extra_delay_us, 0, "補償を戻し切ること");
        assert_eq!(
            breakdown.audio.presentation_delay_us,
            Some(TIMELINE_AUDIO_DELAY_FLOOR_US),
            "音声だけの予算へ戻ること"
        );
    }

    /// 音声が止まっても映像に明示した待ちは保持し、戻ってきたばかりの音声では増やさないこと
    #[test]
    fn explicit_video_wait_is_kept_and_recovering_audio_adds_no_wait() {
        let mut timeline = create_timeline();
        timeline.set_target_latency_ms(90);
        for at_us in (0..=1_000_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, at_us - 80_000);
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        assert_eq!(timeline.delay_breakdown().video.sync_extra_delay_us, 40_000);

        // 音声の観測は 1.5 秒で失効する。そこから 1 秒分 (20 ms) だけ戻す。利用者が指定した
        // 90 ms は同期のための余分な待ちではないため戻さない
        for at_us in (1_020_000..=2_500_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        assert_eq!(timeline.delay_breakdown().video.sync_extra_delay_us, 20_000);
        assert!(!timeline.sharing_bases());
        for at_us in (2_520_000..=5_500_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        observe_at(&mut timeline, Track::Video, 5_510_000, 5_510_000);
        assert_eq!(
            timeline.video_delay_us(),
            Some(90_000),
            "明示した待ちを保つこと"
        );
        assert_eq!(timeline.target_latency_ms(), 90);
        assert_eq!(timeline.target_latency_limited_us(), 0);

        // 古い描画の実績が届いても、音声のトラックが続けて復号されている証拠にはならない
        timeline.record_presentation(Track::Audio, timestamp_of(920_000), EPOCH_US + 1_200_000);
        assert!(!timeline.sharing_bases());
        // まとめて届いた復号の出力だけでは共有を戻さず、通常の周期を確かめ直す
        observe_at(&mut timeline, Track::Audio, 5_520_000, 5_420_000);
        observe_at(&mut timeline, Track::Audio, 5_520_000, 5_440_000);
        assert!(
            !timeline.sharing_bases(),
            "まとめて届いた出力で共有を戻さないこと"
        );
        assert_eq!(
            timeline.video_delay_us(),
            Some(90_000),
            "戻ってきたばかりの音声に合わせて待ちを増やさないこと"
        );
        observe_at(&mut timeline, Track::Audio, 5_540_000, 5_460_000);
        assert!(
            timeline.sharing_bases(),
            "戻ってきた後の通常の到着で基準を共有すること"
        );
        assert_eq!(timeline.delay_breakdown().video.sync_extra_delay_us, 40_000);
    }

    /// 音声の到着基準へ合わせていた映像も、音声の観測が失効したら待ちを増やさないこと
    #[test]
    fn expired_audio_does_not_raise_the_arrival_aligned_video() {
        let mut timeline = PlayoutTimeline::with_config(TimelineConfig {
            max_presentation_delay_ms: 150,
            ..TimelineConfig::default()
        });
        // 大きい基準の差で音声を到着基準にし、映像には初期の到着予算 (下限の 50 ms) から
        // 許容幅を引いた待ちが入る
        for at_us in (0..=1_000_000).step_by(20_000) {
            timeline.observe(Track::Audio, at_us, at_us - 200_000);
            timeline.observe(Track::Video, at_us, at_us);
        }
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Difference);
        assert_eq!(
            timeline.delay_breakdown().video.sync_extra_delay_us,
            TIMELINE_AUDIO_DELAY_FLOOR_US - TIMELINE_SYNC_MIN_DELTA_US
        );
        timeline.observe(Track::Video, 1_500_000, 1_500_000);
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Unobserved);

        // 古い予約の観測と現在の時計を混ぜても、止まった音声を同期の相手として戻さない。
        // 戻す速さは毎秒 20 ms であり、失効 (1.5 秒) から 300 ms で 6 ms 戻る
        timeline.observe_audio_arrival_delay(Some(130_000), 1_800_000);
        assert_eq!(
            timeline.delay_breakdown().video.sync_extra_delay_us,
            39_000,
            "深い到着基準の観測に合わせて待ちを増やさないこと"
        );
        timeline.observe_audio_arrival_delay(Some(130_000), 1_600_000);
        assert_eq!(
            timeline.delay_breakdown().video.sync_extra_delay_us,
            39_000,
            "観測時計を戻さないこと"
        );
        timeline.observe(Track::Video, 1_900_000, 1_900_000);
        assert_eq!(timeline.delay_breakdown().video.sync_extra_delay_us, 37_000);
    }

    /// 失効した映像を、古い観測や描画の通知で同期へ戻さないこと
    #[test]
    fn expired_video_is_not_revived_by_old_outputs_or_presentations() {
        let mut timeline = create_timeline();
        for at_us in (0..=1_000_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, at_us);
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        for at_us in (1_020_000..=1_600_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, at_us);
        }
        // 失効したトラックに、期限 (1.5 秒) より前の壁時計で未観測の媒体時刻を渡しても、
        // 戻ってきたとは扱わない
        observe_at(&mut timeline, Track::Video, 1_499_000, 1_499_000);
        assert!(!timeline.sharing_bases(), "期限より前の出力で戻さないこと");
        observe_at(&mut timeline, Track::Video, 1_600_000, 1_600_000);
        timeline.record_presentation(Track::Video, timestamp_of(1_600_000), EPOCH_US + 1_630_000);
        assert!(
            !timeline.sharing_bases(),
            "戻ってきた 1 枚と未来の表示の実績だけで共有を戻さないこと"
        );
        observe_at(&mut timeline, Track::Video, 1_620_000, 1_620_000);
        assert!(
            timeline.sharing_bases(),
            "通常の周期を確かめ直したら共有を戻すこと"
        );
    }

    /// 媒体時刻が同じか戻った出力では、同期の相手の期限を延ばさず、時計の段差ともみなさないこと
    #[test]
    fn stuck_media_time_does_not_extend_the_sync_deadline() {
        let mut timeline = create_timeline();
        for at_us in (0..=1_000_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, at_us);
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        // 音声の出力が届いても、媒体時刻が進まなければ共有の根拠は 1 秒目の観測のままである
        let stuck_media_us = |at_us: i64| {
            if at_us % 40_000 == 0 {
                1_000_000
            } else {
                999_000
            }
        };
        for at_us in (1_020_000..1_500_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, stuck_media_us(at_us));
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        assert!(timeline.sharing_bases(), "期限の前は共有を保つこと");
        observe_at(&mut timeline, Track::Audio, 1_500_000, 1_000_000);
        observe_at(&mut timeline, Track::Video, 1_500_000, 1_500_000);
        assert!(!timeline.sharing_bases(), "期限を延ばさないこと");
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Unobserved);

        // 基準の窓 (10 秒) を超えても、進まない出力で正常な基準を置き換えない
        let generation = timeline.generation();
        let epoch = timeline.audio_presentation_epoch();
        for at_us in (1_520_000..=14_000_000).step_by(20_000) {
            observe_at(&mut timeline, Track::Audio, at_us, stuck_media_us(at_us));
            observe_at(&mut timeline, Track::Video, at_us, at_us);
        }
        assert_eq!(
            timeline.audio_presentation_epoch(),
            epoch,
            "同じ位置に留まっても時計の段差としないこと"
        );
        assert_eq!(timeline.generation(), generation);
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Unobserved);
        observe_at(&mut timeline, Track::Audio, 14_020_000, 14_020_000);
        observe_at(&mut timeline, Track::Video, 14_020_000, 14_020_000);
        assert_eq!(
            timeline.audio_presentation_epoch(),
            epoch,
            "戻ってきた出力を時計の段差と取り違えないこと"
        );
        assert!(
            !timeline.sharing_bases(),
            "1 回の進行で戻ったと確定しないこと"
        );
        observe_at(&mut timeline, Track::Audio, 14_040_000, 14_040_000);
        assert!(timeline.sharing_bases(), "通常の周期で戻ったら共有すること");
    }

    /// 片側が止まっている間に保持が満了しても、両側を観測し直してから共有すること
    ///
    /// 保持の満了は同期の観測時計で測るため、音声だけの観測でも満了する。満了しても、
    /// 止まった相手とは同期しない。
    #[test]
    fn hold_expires_while_one_track_stops_but_sharing_needs_both() {
        let mut timeline = PlayoutTimeline::with_config(TimelineConfig {
            max_presentation_delay_ms: 150,
            ..TimelineConfig::default()
        });
        // 5 秒: 両方を観測して基準を揃える
        for media_us in (0..5_000_000).step_by(FRAME_US as usize) {
            observe_at(&mut timeline, Track::Video, media_us, media_us);
            observe_at(&mut timeline, Track::Audio, media_us, media_us);
        }
        // 12 秒: 音声の TIMESTAMP だけ 130 ms 古くする。窓 (10 秒) が埋まると差が現れ、持続の
        // 確認 (6 秒) も過ぎるため、共有をやめて保持が始まる
        for media_us in (5_000_000..17_000_000).step_by(FRAME_US as usize) {
            observe_at(&mut timeline, Track::Video, media_us, media_us);
            observe_at(&mut timeline, Track::Audio, media_us, media_us - 130_000);
        }
        // 2 秒: 戻す。差は閾値の内側へ戻るが、保持はまだ残っている
        for media_us in (17_000_000..19_000_000).step_by(FRAME_US as usize) {
            observe_at(&mut timeline, Track::Video, media_us, media_us);
            observe_at(&mut timeline, Track::Audio, media_us, media_us);
        }
        assert!(!timeline.sharing_bases(), "保持の間は共有しないこと");
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Hold);

        // 音声の観測で観測時計は進み保持は満了するが、同期には両側の新しい観測が要る
        let silent_until_us = 19_000_000 + TIMELINE_BASE_UNSHARED_HOLD_US + 100_000;
        for media_us in (19_000_000..silent_until_us).step_by(FRAME_US as usize) {
            observe_at(&mut timeline, Track::Audio, media_us, media_us);
        }
        assert_eq!(timeline.unshared_reason(), UnsharedReason::Unobserved);
        assert!(
            !timeline.sharing_bases(),
            "保持が満了しても止まった相手とは同期しないこと"
        );
        for media_us in [silent_until_us, silent_until_us + FRAME_US] {
            observe_at(&mut timeline, Track::Audio, media_us, media_us);
            observe_at(&mut timeline, Track::Video, media_us, media_us);
        }
        assert!(
            timeline.sharing_bases(),
            "過去の保持を戻ってきた後の同期へ残さないこと"
        );
    }
}

/// 音声の出力時計に結び付いた観測 (実出力の先行量、出力位置との照合、観測の破棄)
mod audio_output {
    use super::*;

    /// 出力時計の観測が止まっても、時刻の進む入口で実出力の先行量の 1 秒窓を更新すること
    ///
    /// 出力時計を代用して新しい先行量が得られない間も、フレームは通常の周期で届く。音声と
    /// 映像の復号の出力と、到着基準の深さの観測のどれでも、古い先行量を失効させる。
    #[test]
    fn output_lead_expires_without_new_observations() {
        // `Some` は復号の出力、`None` は到着基準の深さの観測で時刻を進める
        for entry in [Some(Track::Audio), Some(Track::Video), None] {
            let mut timeline = create_timeline();
            timeline.observe(Track::Audio, EPOCH_US, timestamp_of(0));
            timeline.observe_audio_output_lead(80_000, EPOCH_US);
            let advance = |timeline: &mut PlayoutTimeline, elapsed_us: i64| match entry {
                Some(track) => {
                    timeline.observe(track, EPOCH_US + elapsed_us, timestamp_of(elapsed_us))
                }
                None => timeline.observe_audio_arrival_delay(None, EPOCH_US + elapsed_us),
            };
            for elapsed_us in (40_000..=1_000_000).step_by(40_000) {
                advance(&mut timeline, elapsed_us);
            }
            assert_eq!(
                timeline.audio_delay_stats().output_lead_us,
                Some(80_000),
                "{entry:?}: 窓の端の観測は保持すること"
            );
            advance(&mut timeline, 1_040_000);
            assert_eq!(
                timeline.audio_delay_stats().output_lead_us,
                None,
                "{entry:?}: 新しい観測が無くても古い値を失効させること"
            );
            assert_eq!(
                timeline.audio_delay_stats().target_us,
                TIMELINE_AUDIO_DELAY_FLOOR_US,
                "{entry:?}: 古い先行量のための待ちを残さないこと"
            );
            timeline.observe_audio_output_lead(30_000, EPOCH_US + 1_040_000);
            assert_eq!(
                timeline.audio_delay_stats().output_lead_us,
                Some(30_000),
                "{entry:?}: 戻ってきた後の窓へ古い値を混ぜないこと"
            );
        }
    }

    /// 最後に提示した映像の提示時刻で音声の出力位置を引き、同じ時刻での A/V の差を返すこと
    #[test]
    fn audio_output_skew_matches_the_audio_at_the_video_presentation() {
        let mut timeline = create_timeline();
        // 出力時計の位置ごとの音声の媒体位置。EPOCH から 40 ms は実音、次の 20 ms は補間、
        // その後の 20 ms は実音であり、媒体時刻は出力の時刻と一致する。それ以外は分からない
        let position_at = |at_us: i64| {
            let kind = match at_us - EPOCH_US {
                0..40_000 => AudioRenderedKind::Real,
                40_000..60_000 => AudioRenderedKind::Concealed,
                60_000..80_000 => AudioRenderedKind::Real,
                _ => return None,
            };
            Some(AudioOutputMediaPosition {
                kind,
                timestamp_us: at_us,
            })
        };
        assert_eq!(
            timeline.audio_output_skew(EPOCH_US + 70_000, position_at),
            None,
            "映像の実績が無ければ照合しないこと"
        );

        // TIMESTAMP が 43 ms の映像を 50 ms に提示した。その時刻の音声は媒体時刻 50 ms の補間
        // であり、音声が 7 ms 先行している
        timeline.record_presentation(Track::Video, timestamp_of(43_000), EPOCH_US + 50_000);
        let expected = Some(AudioOutputSkew {
            skew_us: 7_000,
            audio_kind: AudioRenderedKind::Concealed,
        });
        assert_eq!(
            timeline.audio_output_skew(EPOCH_US + 70_000, position_at),
            expected
        );
        assert_eq!(
            timeline.audio_output_skew(EPOCH_US + 49_999, position_at),
            None,
            "未来の映像を照合しないこと"
        );
        let window_end_us = EPOCH_US + 50_000 + TIMELINE_SKEW_WINDOW_US;
        assert_eq!(
            timeline.audio_output_skew(window_end_us, position_at),
            expected,
            "1 秒ちょうど前の提示は照合すること"
        );
        assert_eq!(
            timeline.audio_output_skew(window_end_us + 1, position_at),
            None,
            "1 秒より前の提示は照合しないこと"
        );
        assert_eq!(
            timeline.audio_output_skew(EPOCH_US + 70_000, |_| None),
            None,
            "音声の位置が分からなければ照合しないこと"
        );

        // 時刻なしの映像を提示した後は照合しない。別々の実績の差は、最後に時刻付きで提示した
        // 映像の値を残す
        timeline.record_presentation(Track::Audio, timestamp_of(40_000), EPOCH_US + 40_000);
        timeline.record_untimed_video_presentation();
        assert_eq!(
            timeline.audio_output_skew(EPOCH_US + 70_000, position_at),
            None,
            "時刻なしの映像を照合しないこと"
        );
        assert_eq!(timeline.skew_us(EPOCH_US + 70_000), Some(7_000));
        // 時刻付きの映像を提示し直したら照合を再開する
        timeline.record_presentation(Track::Video, timestamp_of(65_000), EPOCH_US + 65_000);
        assert_eq!(
            timeline.audio_output_skew(EPOCH_US + 66_000, position_at),
            Some(AudioOutputSkew {
                skew_us: 0,
                audio_kind: AudioRenderedKind::Real,
            })
        );
    }

    /// 出力時計に結び付いた観測だけを捨て、到着の学習と基準は残すこと
    #[test]
    fn discarding_output_observations_keeps_the_arrival_learning() {
        let mut timeline = create_timeline();
        // 20 ms ごとに届き、5 個に 1 個が 40 ms 遅れて届く (揺らぎの百分位が 40 ms)
        for index in 0..200i64 {
            let media_us = index * 20_000;
            let jitter_us = if index % 5 == 4 { 40_000 } else { 0 };
            timeline.observe(
                Track::Audio,
                EPOCH_US + media_us + jitter_us,
                timestamp_of(media_us),
            );
        }
        let now_us = EPOCH_US + 200 * 20_000;
        timeline.observe_audio_output_lead(43_000, now_us);
        timeline.observe_audio_arrival_delay(Some(10_000), now_us);
        let timestamp_us = timestamp_of(199 * 20_000);
        let target_us = timeline
            .present_us(Track::Audio, timestamp_us)
            .expect("音声の表示時刻が決まること");
        timeline.record_presentation_with_target(
            Track::Audio,
            timestamp_us,
            target_us + 20_000,
            Some(target_us),
        );
        assert_eq!(timeline.audio_delay_stats().target_us, 83_000);
        assert_eq!(timeline.audio_arrival_delay_us(), Some(10_000));
        assert_eq!(
            timeline.delay_breakdown().audio_playout_correction_us,
            20_000
        );
        let epoch = timeline.audio_presentation_epoch();

        timeline.discard_audio_output_observations();
        let stats = timeline.audio_delay_stats();
        assert_eq!(stats.output_lead_us, None, "実出力の先行量を捨てること");
        assert_eq!(
            stats.jitter_us,
            Some(40_000),
            "到着の揺らぎの学習は残すこと"
        );
        assert_eq!(
            stats.target_us, TIMELINE_AUDIO_DELAY_FLOOR_US,
            "先行量の分の待ちを残さないこと"
        );
        assert_eq!(
            timeline.delay_breakdown().audio_playout_correction_us,
            0,
            "出力の残差を捨てること"
        );
        assert_eq!(
            timeline.audio_arrival_delay_us(),
            Some(TIMELINE_AUDIO_DELAY_FLOOR_US),
            "到着基準の深さを捨て、予算へ戻ること"
        );
        assert!(
            timeline.present_us(Track::Audio, timestamp_us).is_some(),
            "基準は残すこと"
        );
        assert_eq!(
            timeline.audio_presentation_epoch(),
            epoch,
            "トラックを消さないため音声の表示の世代は進めないこと"
        );
    }
}
