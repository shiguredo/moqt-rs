//! output_sync の単体テスト
//!
//! 任意の通知の列に対する性質 (補外しない、媒体位置を戻さない、補間は実音の続きだけ、通常の
//! 列ではすべての位置を引ける、選択目標の補正の範囲) は `pbt/tests/prop_playout/output_sync.rs`
//! で検証する。ここには PBT で表しにくい境界 (保持する長さと件数の上限、実音の前半だけを除く
//! 位置) と、映像の選択へつなぐ使い方を置く。moqt-js の `src/playout/audioOutputSync.test.ts`
//! に対応する。
//!
//! 出力の位置はサンプル番号、媒体時刻と表示時刻はマイクロ秒である。

use core::num::NonZeroU32;

use shiguredo_moqt::playout::buffer::{MAX_PRESENTATION_LAG_US, PlayoutBuffer};
use shiguredo_moqt::playout::output_sync::{
    AudioOutputMediaPosition, AudioOutputSync, video_selection_target_us,
};
use shiguredo_moqt::playout::render_position::{AudioRenderedKind, AudioRenderedPositionSpan};
use shiguredo_moqt::playout::timeline::{PlayoutTimeline, Track};

/// テストで使う媒体時刻の世代
const EPOCH: u64 = 7;

/// 出力のサンプルレートを作る
fn rate(sample_rate: u32) -> NonZeroU32 {
    NonZeroU32::new(sample_rate).expect("テストのサンプルレートは 0 ではない")
}

/// 通知の区間を作る
fn span(
    kind: AudioRenderedKind,
    first_frame: i64,
    end_frame: i64,
    timestamp_us: i64,
) -> AudioRenderedPositionSpan {
    AudioRenderedPositionSpan {
        epoch: EPOCH,
        first_frame,
        end_frame,
        timestamp_us,
        kind,
    }
}

/// 新しい観測が来るたびに、250 ms より古い区間と 256 件を超えた区間を捨てる
#[test]
fn record_discards_history_beyond_the_window_and_the_span_limit() {
    // 停止後に再開した遠い位置を取り込むと、以前の出力位置へは戻れない (48 kHz の 250 ms は
    // 12,000 サンプル)
    let mut sync = AudioOutputSync::new(rate(48_000));
    sync.record(&[span(AudioRenderedKind::Real, 480, 960, 100_000)], EPOCH);
    sync.record(
        &[span(AudioRenderedKind::Real, 48_000, 48_480, 1_090_000)],
        EPOCH,
    );
    assert_eq!(
        sync.position_at(480, EPOCH),
        None,
        "250 ms より古い区間は捨てること"
    );
    assert!(sync.position_at(48_000, EPOCH).is_some());

    // 境界: 終端が最新の終端 (13,000) から 12,000 サンプルちょうど前の区間は捨て、1 サンプル
    // でも新しい区間は残す
    let mut sync = AudioOutputSync::new(rate(48_000));
    sync.record(
        &[
            span(AudioRenderedKind::Real, 0, 1_000, 0),
            span(AudioRenderedKind::Real, 1_000, 1_001, 1_000_000),
            span(AudioRenderedKind::Real, 12_999, 13_000, 2_000_000),
        ],
        EPOCH,
    );
    assert_eq!(sync.position_at(999, EPOCH), None);
    assert!(sync.position_at(1_000, EPOCH).is_some());

    // 短い区間が続いても、保持するのは最新の 256 件まで (257 サンプルは 250 ms より十分短い)
    let mut sync = AudioOutputSync::new(rate(48_000));
    let spans: Vec<AudioRenderedPositionSpan> = (0..257)
        .map(|index| span(AudioRenderedKind::Real, index, index + 1, index * 1_000))
        .collect();
    sync.record(&spans, EPOCH);
    assert_eq!(
        sync.position_at(0, EPOCH),
        None,
        "257 件目を取り込んだら最も古い区間を捨てること"
    );
    assert_eq!(
        sync.position_at(1, EPOCH),
        Some(AudioOutputMediaPosition {
            kind: AudioRenderedKind::Real,
            timestamp_us: 1_000,
        })
    );
}

/// 同じ世代で媒体位置が戻る実音は、前へ進んだ範囲だけを採る
///
/// 1 kHz の出力で、直前の実音は位置 20 で媒体時刻 110 ms まで進んでいる。次の実音のうち、
/// 媒体時刻が 110 ms に届かない前半は同期に使わない。
#[test]
fn record_keeps_only_the_part_of_a_real_span_that_has_moved_forward() {
    let mut sync = AudioOutputSync::new(rate(1_000));
    sync.record(&[span(AudioRenderedKind::Real, 10, 20, 100_000)], EPOCH);
    sync.record(
        &[
            span(AudioRenderedKind::Real, 20, 25, 90_000),
            span(AudioRenderedKind::Real, 25, 35, 108_000),
        ],
        EPOCH,
    );
    assert_eq!(
        sync.position_at(20, EPOCH),
        None,
        "前の実音より古い媒体位置は使わないこと"
    );
    assert_eq!(
        sync.position_at(26, EPOCH),
        None,
        "音が前進するまでは観測なしとすること"
    );
    assert_eq!(
        sync.position_at(27, EPOCH),
        Some(AudioOutputMediaPosition {
            kind: AudioRenderedKind::Real,
            timestamp_us: 110_000,
        }),
        "前進した後半は使うこと"
    );
}

/// 補間中に音声が先に進んだ範囲で、映像の候補を選ぶ
///
/// 音声の出力位置から引いた媒体時刻を映像の表示時刻へ換算し、選択目標だけを補正する。
/// 通常の選択では許容幅の外にある次の映像が、音声の位置がある場合だけ範囲内へ入る。
#[test]
fn concealed_audio_position_pulls_the_video_selection_forward() {
    // 1 kHz の出力 (1 サンプル = 1 ms)
    let sample_rate = rate(1_000);
    let origin_us = 1_790_000_000_000_000i64;
    let mut timeline = PlayoutTimeline::new();
    timeline.observe(Track::Audio, origin_us, origin_us);
    timeline.observe(Track::Video, origin_us, origin_us);
    let mut sync = AudioOutputSync::new(sample_rate);
    // 音声の媒体時刻 4〜16 ms は実音ではなく、実際に出力した補間の区間として扱う
    sync.record(
        &[
            span(AudioRenderedKind::Real, 42, 46, origin_us),
            span(AudioRenderedKind::Concealed, 46, 58, origin_us + 4_000),
        ],
        EPOCH,
    );
    let mut buffer = PlayoutBuffer::new(24, Track::Video);
    let video_timestamp_us = origin_us + 10_000;
    buffer.enqueue(10, Some(video_timestamp_us), &timeline);

    let position = sync
        .position_at(52, EPOCH)
        .expect("描画した補間の位置は引ける");
    assert_eq!(
        position,
        AudioOutputMediaPosition {
            kind: AudioRenderedKind::Concealed,
            timestamp_us: video_timestamp_us,
        }
    );
    let base_target_us = timeline
        .present_us(Track::Video, video_timestamp_us)
        .expect("観測済みの映像の表示時刻が決まる");
    // 通常の選択では次の映像は 8 ms の許容幅の外 (10 ms 先) にある
    let early_tick_us = base_target_us - 10_000;
    let refresh_us = 16_000;
    let plain = buffer.select_nearest(
        early_tick_us,
        refresh_us / 2,
        MAX_PRESENTATION_LAG_US,
        early_tick_us,
        &timeline,
    );
    assert_eq!(plain.draw, None, "補正しなければまだ描かないこと");

    // 音声の媒体時刻を映像の表示時刻へ換算し、選択目標だけを補正する (上限は 8 ms)
    let audio_presentation_us = timeline.present_us(Track::Video, position.timestamp_us);
    let selection_target_us =
        video_selection_target_us(early_tick_us, audio_presentation_us, refresh_us);
    assert_eq!(selection_target_us, early_tick_us + 8_000);
    let corrected = buffer.select_nearest(
        early_tick_us,
        refresh_us / 2,
        MAX_PRESENTATION_LAG_US,
        selection_target_us,
        &timeline,
    );
    assert_eq!(
        corrected.draw,
        Some(10),
        "音声の位置に合わせて次の映像を選ぶこと"
    );
    assert!(!corrected.draw_late);
}
