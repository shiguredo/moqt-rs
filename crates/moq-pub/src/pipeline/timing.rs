//! キャプチャ時刻の換算・残差の記録・時間軸

use super::*;

/// フレームを読んだ時刻を Unix epoch マイクロ秒で返す
///
/// メディア時刻を壁時計へ換算する対応を取るために使う。システムの時計が Unix epoch
/// より前を指している場合だけエラーになる。
pub(super) fn wall_clock_now_us() -> Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Error::Other(format!("system clock is before the Unix epoch: {e}")))?;
    i64::try_from(elapsed.as_micros())
        .map_err(|_| Error::Other("system clock is out of the supported range".to_string()))
}

/// 残差の要約を出す間隔 (マイクロ秒)
pub(super) const CAPTURE_RESIDUAL_REPORT_US: i64 = 5_000_000;

/// 要約に使う残差の件数 (直近のこの件数だけを見る)
pub(super) const CAPTURE_RESIDUAL_SAMPLES: usize = 1_024;

/// 残差を溜めるトラック
#[derive(Debug, Clone, Copy)]
pub(super) enum CaptureTrack {
    /// 映像トラック
    Video,
    /// 音声トラック
    Audio,
}

impl CaptureTrack {
    /// トラックごとの標本の添字
    pub(super) fn index(self) -> usize {
        match self {
            CaptureTrack::Video => 0,
            CaptureTrack::Audio => 1,
        }
    }

    /// ログに出すトラック名
    pub(super) fn name(self) -> &'static str {
        match self {
            CaptureTrack::Video => "video",
            CaptureTrack::Audio => "audio",
        }
    }
}

/// capture のメディア時刻と壁時計の差 (残差) を溜めて、定期的に要約を出す
///
/// 残差は「撮影から読むまでの遅れ」であり、[`WallClockMapper`] はその最小値を対応に使う
/// ため 0 にはならない。音声と映像の残差の中央値の差は毎フレームの debug ログでは
/// 確認できないため、トラックごとに溜めて定期的に info で出す。
pub(super) struct CaptureClockResiduals {
    /// トラックごとの直近の残差 (マイクロ秒)。添字は [`CaptureTrack::index`] が決める
    pub(super) samples_us: [VecDeque<i64>; 2],
    /// 直近に要約を出した時刻 (マイクロ秒)
    pub(super) last_report_us: i64,
    /// 直近の音声の補正の統計。音声トラックの換算のたびに更新する
    pub(super) audio_stats: Option<AudioTimestampOffsetStats>,
}

/// 残差の要約 (最小値と中央値と件数)
pub(super) struct ResidualSummary {
    pub(super) min_us: i64,
    pub(super) median_us: i64,
    pub(super) samples: usize,
}

impl CaptureClockResiduals {
    /// まだ 1 件も記録していない状態で作る
    pub(super) fn new() -> Self {
        Self {
            samples_us: [VecDeque::new(), VecDeque::new()],
            last_report_us: 0,
            audio_stats: None,
        }
    }

    /// 音声の補正の統計を記録する (次の要約と合わせて出す)
    pub(super) fn observe_audio_stats(&mut self, stats: Option<AudioTimestampOffsetStats>) {
        self.audio_stats = stats;
    }

    /// 残差を記録し、要約を出す間隔が空いていればトラックごとの要約を返す
    ///
    /// `now_us` は換算に使った壁時計である。両方のトラックに 1 件以上あるときだけ要約を
    /// 返す。
    pub(super) fn record(
        &mut self,
        track: CaptureTrack,
        difference_us: i64,
        now_us: i64,
    ) -> Option<[ResidualSummary; 2]> {
        let samples = &mut self.samples_us[track.index()];
        if samples.len() >= CAPTURE_RESIDUAL_SAMPLES {
            samples.pop_front();
        }
        samples.push_back(difference_us);
        if now_us.saturating_sub(self.last_report_us) < CAPTURE_RESIDUAL_REPORT_US {
            return None;
        }
        self.last_report_us = now_us;
        Some([self.summary(0)?, self.summary(1)?])
    }

    /// 1 つのトラックの要約。まだ 1 件も無ければ `None`
    pub(super) fn summary(&self, index: usize) -> Option<ResidualSummary> {
        let samples = self.samples_us.get(index)?;
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.clone();
        let sorted = sorted.make_contiguous();
        sorted.sort_unstable();
        Some(ResidualSummary {
            min_us: sorted[0],
            median_us: sorted[sorted.len() / 2],
            samples: sorted.len(),
        })
    }
}

/// 残差の要約と音声の補正の統計をログに出す
///
/// 残差の要約は 5 秒間隔で出す。音声の補正の統計も同じ間隔に合わせて出し、既存のログに
/// 合わせてミリ秒へ換算する。
pub(super) fn log_capture_clock_summary(
    residuals: &CaptureClockResiduals,
    video: ResidualSummary,
    audio: ResidualSummary,
) {
    tracing::info!(
        "Capture clock residuals: video min={}us median={}us samples={}, audio min={}us median={}us samples={}, median_difference_us={}, audio_offset {}",
        video.min_us,
        video.median_us,
        video.samples,
        audio.min_us,
        audio.median_us,
        audio.samples,
        video.median_us.saturating_sub(audio.median_us),
        format_audio_offset_stats(residuals.audio_stats),
    );
}

/// 音声の補正の統計をログ用の文字列にする (ミリ秒へ換算する)
///
/// [`AudioTimestampOffsetStats`] はマイクロ秒で返るため、残差の要約に合わせて小数第 1 位
/// までのミリ秒で出す。まだ観測が無ければ `none`。
pub(super) fn format_audio_offset_stats(stats: Option<AudioTimestampOffsetStats>) -> String {
    let Some(stats) = stats else {
        return "none".to_string();
    };
    format!(
        "current={:.1}ms min={:.1}ms max={:.1}ms applied={} slope_10s={} slope_60s={} samples={}",
        millis(stats.current_us),
        millis(stats.min_us),
        millis(stats.max_us),
        stats.applied_us.map_or_else(
            || "none".to_string(),
            |applied_us| format!("{:.1}ms", millis(applied_us))
        ),
        slope_millis_per_second(stats.slope_10s_us_per_second),
        slope_millis_per_second(stats.slope_60s_us_per_second),
        stats.samples,
    )
}

/// マイクロ秒をミリ秒へ換算する (ログ用)
pub(super) fn millis(value_us: i64) -> f64 {
    value_us as f64 / 1_000.0
}

/// 傾き (マイクロ秒 / 秒) をログ用の文字列にする (ミリ秒 / 秒)
///
/// 傾きを出せるだけの幅が無ければ `none`。
pub(super) fn slope_millis_per_second(slope_us_per_second: Option<i64>) -> String {
    match slope_us_per_second {
        Some(slope_us_per_second) => format!("{:.1}", millis(slope_us_per_second)),
        None => "none".to_string(),
    }
}

/// capture の映像のメディア時刻を Unix epoch マイクロ秒へ換算する
///
/// `capture_timestamp_us` は capture フレームのメディア時刻、`wall_clock_us` はその
/// フレームを読んだ壁時計 (epoch マイクロ秒)。対応は mapper が持つため、呼び出し側は
/// トラックごとに 1 つの [`WallClockMapper`] を保持する。
///
/// 換算結果と読んだ壁時計の差を debug ログに出す。LOC は Timescale を載せないとき
/// Timestamp を Unix epoch マイクロ秒として扱うため (draft-ietf-moq-loc-05 §2.3.1.1)、
/// 実機でこの差が許容範囲に収まっていることを確認できるようにする。
pub(super) fn map_capture_timestamp_us(
    mapper: &mut WallClockMapper,
    residuals: &mut CaptureClockResiduals,
    capture_timestamp_us: i64,
    wall_clock_us: i64,
) -> Result<u64> {
    // 読んだフレームを記録してから換算する。対応は遅れが最も小さいフレームで決まる
    mapper.observe(capture_timestamp_us, wall_clock_us);
    let converted_us = mapper
        .to_wall_clock_us(capture_timestamp_us, Some(wall_clock_us))
        .ok_or_else(|| {
            Error::Other("failed to convert the capture timestamp to a wall clock".to_string())
        })?;
    let difference_us = converted_us.saturating_sub(wall_clock_us);
    tracing::debug!(
        "Capture timestamp mapped to wall clock: track={}, capture_us={}, wall_clock_us={}, difference_us={}",
        CaptureTrack::Video.name(),
        capture_timestamp_us,
        wall_clock_us,
        difference_us,
    );
    // 音声と映像の残差の中央値の差は、毎フレームの debug ログでは確認できないため、
    // 定期的に要約を出す
    if let Some([video, audio]) =
        residuals.record(CaptureTrack::Video, difference_us, wall_clock_us)
    {
        log_capture_clock_summary(residuals, video, audio);
    }
    // `WallClockMapper::to_wall_clock_us` は Unix epoch より前を 0 に丸めるため、
    // 負の値は返らない
    Ok(u64::try_from(converted_us).expect("converted timestamp is not negative"))
}

/// capture の音声のメディア時刻を Unix epoch マイクロ秒へ換算する
///
/// 音声のメディア時刻は壁時計と同じ時計ではない。映像の [`WallClockMapper`] は対応を
/// 小さくする向きにだけ動かすのに対し、音声は [`AudioTimestampClock`] がドリフトへ窓を
/// 滑らせて追従し、音声の時計そのものが飛ぶ段差では直近の窓から取り直す。追従の規則が
/// 違うため、換算は [`map_capture_timestamp_us`] と分ける。
///
/// 換算結果と読んだ壁時計の差を debug ログに出す。音声の補正の統計は残差の要約と合わせて
/// 出す。
pub(super) fn map_audio_capture_timestamp_us(
    clock: &mut AudioTimestampClock,
    residuals: &mut CaptureClockResiduals,
    capture_timestamp_us: i64,
    wall_clock_us: i64,
) -> Result<u64> {
    // 読んだフレームを記録してから換算する。補正は「読んだ壁時計 - メディア時刻」の窓の
    // 最小値であり、音声の時計が飛んだ段差では直近の窓から取り直す
    clock.record(wall_clock_us, capture_timestamp_us);
    let converted_us = clock.apply(capture_timestamp_us).ok_or_else(|| {
        Error::Other("failed to convert the audio timestamp to a wall clock".to_string())
    })?;
    let difference_us = converted_us.saturating_sub(wall_clock_us);
    tracing::debug!(
        "Capture timestamp mapped to wall clock: track={}, capture_us={}, wall_clock_us={}, difference_us={}",
        CaptureTrack::Audio.name(),
        capture_timestamp_us,
        wall_clock_us,
        difference_us,
    );
    // 音声の補正の統計 (現在値・最小・最大・傾き・適用中の補正・サンプル数) を残差の
    // 要約と合わせて出す
    residuals.observe_audio_stats(clock.snapshot());
    if let Some([video, audio]) =
        residuals.record(CaptureTrack::Audio, difference_us, wall_clock_us)
    {
        log_capture_clock_summary(residuals, video, audio);
    }
    // `AudioTimestampClock::apply` は Unix epoch より前を 0 に丸めるため、負の値は返らない
    Ok(u64::try_from(converted_us).expect("converted timestamp is not negative"))
}

/// サンプル数をマイクロ秒へ換算する
///
/// 音声は 1 つの capture フレームから複数の Opus フレームを切り出すため、切り出し位置の
/// 時刻をサンプル数から求める。`sample_rate` は 0 にはならない (呼び出し元は 48 kHz 固定)。
pub(super) fn samples_to_micros(samples: u64, sample_rate: u32) -> u64 {
    samples.saturating_mul(1_000_000) / u64::from(sample_rate)
}

/// マイクロ秒を timescale 単位のメディア時刻へ戻す
///
/// 再エンコードで入力より出力が多かったとき、encoder が付けたマイクロ秒の値を入力トラック
/// の単位へ戻すために使う。`media_time_to_micros` の逆の換算であり、`timescale` は 0 には
/// ならない (MP4 の timescale は NonZeroU32 由来)。`u64` に収まらない値は飽和させる。
pub(super) fn media_time_from_micros(micros: u64, timescale: u64) -> u64 {
    let media_time = u128::from(micros) * u128::from(timescale) / 1_000_000;
    u64::try_from(media_time).unwrap_or(u64::MAX)
}

/// timescale 単位のメディア時刻をマイクロ秒へ換算する
///
/// 再エンコードでは入力サンプルの PTS が入力トラックの timescale 単位で来るため、
/// encoder へ渡すメディア時刻 (マイクロ秒) に換算する。`timescale` は 0 にはならない
/// (MP4 の timescale は NonZeroU32 由来)。
pub(super) fn media_time_to_micros(timestamp: u64, timescale: u64) -> u64 {
    let micros = u128::from(timestamp) * 1_000_000 / u128::from(timescale);
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// live capture の音声へ載せる Timestamp を組み立てる状態
///
/// 音声は 1 つの capture フレームと 1 つの Object が 1:1 ではない。バッファに残った
/// サンプルと次のフレームのサンプルを繋いで 20 ms ずつ切り出すため、切り出し位置の
/// 時刻を「バッファ先頭の時刻 + 切り出し済みサンプル数」で求める。同じ capture
/// フレームから複数の Object を切り出しても同じ Timestamp にはならない。
pub(super) struct AudioCaptureTimeline {
    /// バッファ先頭のサンプルの時刻 (Unix epoch マイクロ秒)
    pub(super) head_epoch_us: u64,
    /// バッファ先頭から切り出し済みのサンプル数
    pub(super) consumed_samples: u64,
}

impl AudioCaptureTimeline {
    /// まだフレームを受け取っていない状態で作る
    pub(super) fn new() -> Self {
        Self {
            head_epoch_us: 0,
            consumed_samples: 0,
        }
    }

    /// capture フレームをバッファへ追加する時点で基準を取り直す
    ///
    /// `buffered_samples` はこのフレームを追加する前のバッファ長 (サンプル数)。
    /// バッファに残っているサンプルはこのフレームより前のサンプルであるため、
    /// バッファ先頭の時刻はこのフレームの時刻からそのサンプル数ぶん戻った位置になる。
    /// capture フレームを取りこぼしてもその差をここで吸収でき、蓄積したずれが残らない。
    pub(super) fn observe_frame(
        &mut self,
        frame_epoch_us: u64,
        buffered_samples: u64,
        sample_rate: u32,
    ) {
        self.head_epoch_us =
            frame_epoch_us.saturating_sub(samples_to_micros(buffered_samples, sample_rate));
        self.consumed_samples = 0;
    }

    /// バッファから `samples` サンプルを切り出したチャンクの Timestamp を返す
    ///
    /// 切り出したぶんだけ次のチャンクの時刻が進む。
    pub(super) fn next_chunk_timestamp_us(&mut self, samples: u64, sample_rate: u32) -> u64 {
        let timestamp_us = self
            .head_epoch_us
            .saturating_add(samples_to_micros(self.consumed_samples, sample_rate));
        self.consumed_samples = self.consumed_samples.saturating_add(samples);
        timestamp_us
    }
}

/// 再エンコードの音声へ載せる Timestamp を組み立てる状態
///
/// 再エンコードでは、復号した入力 1 つの PCM から複数のチャンクを切り出すことがある
/// (入力の 1 sample とエンコーダのフレーム長が一致しないため)。入力の時刻
/// (入力音声トラックの timescale の単位) を起点に、切り出したチャンクごとに
/// 1 チャンク分ずつ進める。同じ入力から複数の Object を切り出しても同じ Timestamp
/// にはならない。時刻を返すメソッドが同時に進めるので、呼び出し側が進め忘れることはない。
pub(super) struct ReencodeChunkTimeline {
    /// 次に切り出すチャンクの時刻 (入力音声トラックの timescale の単位)
    pub(super) next_timestamp: u64,
    /// 入力音声トラックの timescale
    pub(super) timescale: u64,
}

impl ReencodeChunkTimeline {
    /// 入力の時刻を起点にして作る
    pub(super) fn new(input_timestamp: u64, timescale: u64) -> Self {
        Self {
            next_timestamp: input_timestamp,
            timescale,
        }
    }

    /// `samples` サンプル (`sample_rate` Hz) を切り出したチャンクの Timestamp を返す
    ///
    /// 切り出したぶんだけ、入力の timescale で次のチャンクの時刻が進む。
    pub(super) fn next_chunk_timestamp(&mut self, samples: u64, sample_rate: u32) -> u64 {
        let timestamp = self.next_timestamp;
        let step = samples.saturating_mul(self.timescale) / u64::from(sample_rate);
        self.next_timestamp = timestamp.saturating_add(step);
        timestamp
    }
}
