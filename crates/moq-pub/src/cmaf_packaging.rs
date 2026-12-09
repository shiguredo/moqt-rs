//! CMAF packaging (draft-ietf-moq-cmsf-01) の init segment と chunk の組み立て
//!
//! cmaf の track は、CMAF Header (ftyp + moov) をカタログの inline の initDataList entry で
//! 運び (draft-ietf-moq-cmsf-01 §3.1)、media Object の payload に 1 sample 分の CMAF chunk
//! (moof + mdat) を載せる (§3.3)。この module は、その 2 つをバイト列として組み立てる。
//!
//! init segment だけは `shiguredo_mp4` の `Fmp4SegmentMuxer` に最初の sample を 1 度渡して
//! sample entry と timescale を学習させて作る。media segment は muxer の tfdt が track ごとに
//! 0 起点の duration 累積で固定され、live capture の時刻を渡せないため使わず、`moof` /
//! `mdat` を手で組む。
//!
//! Sans I/O である。エンコーダや demuxer には触れず、渡された値からバイト列を作るだけである。

use std::num::NonZeroU32;

// ISO/IEC 14496-12:2022 §8.16.5 の Producer Reference Time Box
use moq_codec::prft::ProducerReferenceTime;
use shiguredo_mp4::bitstream::aac::{
    Mp4aSampleEntryConfig, build_mp4a_box, parse_audio_specific_config,
};
use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};
use shiguredo_mp4::bitstream::h265::{
    H265ConstantFrameRate, H265SampleEntryConfig, build_hvc1_box,
};
use shiguredo_mp4::bitstream::opus::{ChannelCount, OpusSampleEntryConfig, build_opus_box};
use shiguredo_mp4::bitstream::vp8::parse_frame_header as parse_vp8_frame_header;
use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
use shiguredo_mp4::bitstream::vp9::{
    Vp9FrameSize, Vp9SampleEntryConfig, build_vp09_box,
    parse_frame_header as parse_vp9_frame_header,
};
use shiguredo_mp4::boxes::{
    AvccBox, HvccBox, MdatBox, MfhdBox, MoofBox, SampleEncryptionInfo, SampleEntry, TfdtBox,
    TfhdBox, TrafBox, TrunBox, TrunSample, TrunSamples,
};
use shiguredo_mp4::descriptors::EsDescriptor;
use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample, SegmentMuxerOptions};
use shiguredo_mp4::{Decode, Encode, SampleFlags, TrackKind};

use crate::cli::{AudioCodec, VideoCodec};
use crate::error::{Error, Result};

/// init segment の `trak` / `tfhd` に載せる Track ID
///
/// init segment は track ごとに 1 本作り、`Fmp4SegmentMuxer` が `tracks.len() + 1` で採番する
/// ため、どの track も 1 になる (draft-ietf-moq-cmsf-01 §3.3)。chunk の `tfhd` は init segment
/// の `trak` と同じ ID でなければならない。
pub(crate) const CMAF_TRACK_ID: u32 = 1;

/// init segment の `mdhd` に書き込むサンプル尺
///
/// `Fmp4SegmentMuxer` は sample の duration を init segment の `trex` の既定値には使わず、
/// mehd も 0 にする。値そのものは init segment に現れないため、0 でない任意の値でよい。
const INIT_SAMPLE_DURATION: u32 = 1;

/// 映像の 1 sample 分の尺 (timescale 単位) を求める
///
/// trun に書く名目値である。tfdt は sample ごとに書くため、この値の誤差は累積しない。
/// `fps` が 0 の場合は 1 以上を返す (0 の duration は sample の尺として意味を持たない)。
pub(crate) fn video_sample_duration(timescale: u32, fps: u32) -> u32 {
    if fps == 0 {
        return 1;
    }
    (timescale / fps).max(1)
}

/// 音声の 1 sample 分の尺 (timescale 単位) を求める
///
/// `samples_per_frame` は 1 チャンネルあたりのサンプル数である。Opus の 20 ms (48 kHz で
/// 960 sample) や AAC-LC の 1024 sample を timescale 単位へ換算する。
pub(crate) fn audio_sample_duration(
    timescale: u32,
    sample_rate: u32,
    samples_per_frame: usize,
) -> u32 {
    if sample_rate == 0 || samples_per_frame == 0 {
        return 1;
    }
    let samples_per_frame = u64::try_from(samples_per_frame).unwrap_or(u64::MAX);
    let duration = u64::from(timescale) * samples_per_frame / u64::from(sample_rate);
    u32::try_from(duration.max(1)).unwrap_or(u32::MAX)
}

/// sample entry と pssh から init segment (ftyp + moov) を組み立てる
///
/// `Fmp4SegmentMuxer` を作り、最初の sample を 1 度だけ
/// [`Fmp4SegmentMuxer::create_media_segment_metadata`] に渡して sample entry と timescale を
/// 学習させ、[`Fmp4SegmentMuxer::init_segment_bytes`] で init segment を得る。このとき返る
/// media segment は使わない。
///
/// `pssh_boxes` が空なら pssh を載せない。保護された LOCMAF の init segment は、`moov` に
/// ClearKey の pssh を持つ。
///
/// `SegmentMuxerOptions::cmaf` は指定しない。CMAF 本体 (ISO/IEC 23000-19) が一次資料に
/// 無く、CMAF Header の brand 要件を確認できないため、既定の ftyp (`iso5`) のまま送る。
///
/// # Errors
///
/// `timescale` が 0、`entry` が未知の sample entry である、または muxer が init segment を
/// 組み立てられない場合にエラーになる。
pub(crate) fn init_segment_with_pssh(
    entry: &SampleEntry,
    timescale: u32,
    pssh_boxes: Vec<shiguredo_mp4::boxes::PsshBox>,
) -> Result<Vec<u8>> {
    let timescale = NonZeroU32::new(timescale)
        .ok_or_else(|| Error::Other("CMAF timescale must not be zero".to_string()))?;
    let track_kind = track_kind_for_sample_entry(entry)?;
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes,
        ..Default::default()
    })
    .map_err(mp4_mux_error)?;
    let encryption_info = init_sample_encryption_info(entry);
    // sample entry と timescale を学習させるためだけに sample を 1 つ渡す
    muxer
        .create_media_segment_metadata(&[Sample {
            track_kind,
            timescale,
            sample_entry: Some(entry.clone()),
            duration: INIT_SAMPLE_DURATION,
            keyframe: true,
            composition_time_offset: None,
            data_offset: 0,
            data_size: 0,
            encryption_info,
        }])
        .map_err(mp4_mux_error)?;
    muxer.init_segment_bytes().map_err(mp4_mux_error)
}

/// init segment の組み立てに渡す暗号化情報を作る
///
/// `Fmp4SegmentMuxer` は保護された track の sample すべてに暗号化情報を要求する。init
/// segment には sample が載らないため、`tenc` の既定値に合わせた長さの値で足りる。
/// per-sample IV を持たない `cbcs` の track では `tenc` の constant IV をそのまま使う。
fn init_sample_encryption_info(entry: &SampleEntry) -> Option<SampleEncryptionInfo> {
    let sinf_box = match entry {
        SampleEntry::Encv(entry) => &entry.sinf_box,
        SampleEntry::Enca(entry) => &entry.sinf_box,
        _ => return None,
    };
    let tenc_box = sinf_box.schi_box.as_ref()?.tenc_box.as_ref()?;
    if tenc_box.default_is_protected != 1 {
        return None;
    }
    Some(SampleEncryptionInfo {
        iv: vec![0; usize::from(tenc_box.default_per_sample_iv_size)],
        subsamples: Vec::new(),
        kid: None,
        constant_iv: if tenc_box.default_per_sample_iv_size == 0 {
            tenc_box.default_constant_iv.clone()
        } else {
            None
        },
    })
}

/// sample entry が映像か音声かを返す
///
/// `Fmp4SegmentMuxer` は 1 つの `TrackKind` を要求する。cmaf の track は 1 つの sample entry
/// から作るため、entry の variant から種別を決めればよい。
fn track_kind_for_sample_entry(entry: &SampleEntry) -> Result<TrackKind> {
    match entry {
        SampleEntry::Avc1(_)
        | SampleEntry::Hev1(_)
        | SampleEntry::Hvc1(_)
        | SampleEntry::Vp08(_)
        | SampleEntry::Vp09(_)
        | SampleEntry::Av01(_)
        | SampleEntry::Encv(_) => Ok(TrackKind::Video),
        SampleEntry::Opus(_)
        | SampleEntry::Mp4a(_)
        | SampleEntry::Flac(_)
        | SampleEntry::Enca(_) => Ok(TrackKind::Audio),
        SampleEntry::Stpp(_)
        | SampleEntry::Wvtt(_)
        | SampleEntry::Tx3g(_)
        | SampleEntry::Unknown(_) => Err(Error::Other(
            "unsupported sample entry for CMAF packaging".to_string(),
        )),
    }
}

/// shiguredo_mp4 の mux エラーを publisher のエラーへ写す
fn mp4_mux_error(error: shiguredo_mp4::mux::MuxError) -> Error {
    Error::Other(format!("failed to build a CMAF init segment: {error}"))
}

/// エンコーダの出力から映像の sample entry を組み立てる
///
/// - AV1: キーフレームの Video Config (Sequence Header OBU) から作る
/// - H.264 / H.265: キーフレームの Video Config (avcC / hvcC のレコード本体) に box header を
///   付けて decode し、パラメータセットを取り出して作る
/// - VP8 / VP9: キーフレームの frame header から幅・高さと色情報を取って作る
///
/// VP8 / VP9 の色特性はビットストリームから得られないため Unspecified (ISO/IEC 23001-8 の
/// 値 2) とし、video_full_range_flag は false にする (実装判断)。
///
/// # Errors
///
/// `codec` が VP8 / VP9 以外で `video_config` が無い、Video Config の decode に失敗する、
/// キーフレームの frame header を解析できない、または寸法が sample entry に収まらない場合に
/// エラーになる。
pub(crate) fn video_sample_entry(
    codec: VideoCodec,
    video_config: Option<&[u8]>,
    keyframe_payload: &[u8],
) -> Result<SampleEntry> {
    match codec {
        VideoCodec::Av1 => {
            let config = require_video_config("AV1", video_config)?;
            let entry = build_av01_box_from_config_obus(
                config,
                &Av1SampleEntryConfig {
                    // Binding の initial_presentation_delay は配信では使わないため指定しない
                    initial_presentation_delay_minus_one: None,
                },
            )
            .map_err(|e| Error::Other(format!("failed to build the AV1 sample entry: {e}")))?;
            Ok(SampleEntry::Av01(entry))
        }
        VideoCodec::H264 => {
            let config = require_video_config("H.264", video_config)?;
            let avcc = decode_avcc_record(config)?;
            let length_size = LengthSize::from_length_size_minus_one(
                avcc.length_size_minus_one.get(),
            )
            .map_err(|e| {
                Error::Other(format!(
                    "invalid lengthSizeMinusOne in the AVCDecoderConfigurationRecord: {e}"
                ))
            })?;
            let entry = build_avc1_box(
                &avcc.sps_list,
                &avcc.pps_list,
                &H264SampleEntryConfig { length_size },
            )
            .map_err(|e| Error::Other(format!("failed to build the avc1 sample entry: {e}")))?;
            Ok(SampleEntry::Avc1(entry))
        }
        VideoCodec::H265 => {
            let config = require_video_config("H.265", video_config)?;
            let hvcc = decode_hvcc_record(config)?;
            let length_size = LengthSize::from_length_size_minus_one(
                hvcc.length_size_minus_one.get(),
            )
            .map_err(|e| {
                Error::Other(format!(
                    "invalid lengthSizeMinusOne in the HEVCDecoderConfigurationRecord: {e}"
                ))
            })?;
            let mut vps_list = Vec::new();
            let mut sps_list = Vec::new();
            let mut pps_list = Vec::new();
            for array in &hvcc.nalu_arrays {
                match array.nal_unit_type.get() {
                    // ITU-T H.265 Table 7-1 の VPS / SPS / PPS
                    32 => vps_list.extend(array.nalus.iter().cloned()),
                    33 => sps_list.extend(array.nalus.iter().cloned()),
                    34 => pps_list.extend(array.nalus.iter().cloned()),
                    _ => {}
                }
            }
            let entry = build_hvc1_box(
                &vps_list,
                &sps_list,
                &pps_list,
                &H265SampleEntryConfig {
                    length_size,
                    // moq-sub の録画と同じく、平均フレームレートと定フレームレートは未指定にする
                    avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
                    constant_frame_rate: H265ConstantFrameRate::Unknown,
                },
            )
            .map_err(|e| Error::Other(format!("failed to build the hvc1 sample entry: {e}")))?;
            Ok(SampleEntry::Hvc1(entry))
        }
        VideoCodec::Vp8 => {
            let header = parse_vp8_frame_header(keyframe_payload).map_err(|e| {
                Error::Other(format!("failed to parse the VP8 keyframe header: {e}"))
            })?;
            let info = header.keyframe.ok_or_else(|| {
                Error::Other(
                    "the VP8 sample entry requires a keyframe (the frame header has no dimensions)"
                        .to_string(),
                )
            })?;
            Ok(SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
                video_full_range_flag: false,
                colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
                transfer_characteristics:
                    Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
                matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
                width: info.width,
                height: info.height,
            })))
        }
        VideoCodec::Vp9 => {
            let header = parse_vp9_frame_header(keyframe_payload).map_err(|e| {
                Error::Other(format!("failed to parse the VP9 keyframe header: {e}"))
            })?;
            let Vp9FrameSize::Resolved { width, height } = header.frame_size else {
                return Err(Error::Other(
                    "the VP9 sample entry requires a keyframe whose frame size is in the header"
                        .to_string(),
                ));
            };
            let width = u16::try_from(width).map_err(|_| {
                Error::Other(format!(
                    "the VP9 keyframe width does not fit in the sample entry: {width}"
                ))
            })?;
            let height = u16::try_from(height).map_err(|_| {
                Error::Other(format!(
                    "the VP9 keyframe height does not fit in the sample entry: {height}"
                ))
            })?;
            let entry = build_vp09_box(
                &header,
                &Vp9SampleEntryConfig {
                    level: Vp9SampleEntryConfig::LEVEL_UNDEFINED,
                    colour_primaries: Vp9SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
                    transfer_characteristics:
                        Vp9SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
                    matrix_coefficients: Vp9SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
                    width,
                    height,
                },
            )
            .map_err(|e| Error::Other(format!("failed to build the vp09 sample entry: {e}")))?;
            Ok(SampleEntry::Vp09(entry))
        }
    }
}

/// Video Config が必須の codec で、キーフレームが Video Config を持たない場合のエラー
fn require_video_config<'a>(codec: &str, video_config: Option<&'a [u8]>) -> Result<&'a [u8]> {
    video_config.ok_or_else(|| {
        Error::Other(format!(
            "the {codec} keyframe does not carry a Video Config for the CMAF sample entry"
        ))
    })
}

/// box header のない AVCDecoderConfigurationRecord を decode する
///
/// Video Config は avcC のレコード本体であり、`AvccBox::decode` は box header を要求する
/// ため、先頭に size と `avcC` の 8 バイトを付けてから decode する。
fn decode_avcc_record(record: &[u8]) -> Result<AvccBox> {
    let bytes = with_box_header(record, b"avcC")?;
    let (avcc, _) = AvccBox::decode(&bytes).map_err(|e| {
        Error::Other(format!(
            "failed to decode the AVCDecoderConfigurationRecord: {e}"
        ))
    })?;
    Ok(avcc)
}

/// box header のない HEVCDecoderConfigurationRecord を decode する
fn decode_hvcc_record(record: &[u8]) -> Result<HvccBox> {
    let bytes = with_box_header(record, b"hvcC")?;
    let (hvcc, _) = HvccBox::decode(&bytes).map_err(|e| {
        Error::Other(format!(
            "failed to decode the HEVCDecoderConfigurationRecord: {e}"
        ))
    })?;
    Ok(hvcc)
}

/// レコード本体の先頭に box header を付ける
fn with_box_header(record: &[u8], box_type: &[u8; 4]) -> Result<Vec<u8>> {
    let payload_len = u32::try_from(record.len())
        .map_err(|_| Error::Other("the codec configuration record is too large".to_string()))?;
    let size = payload_len
        .checked_add(8)
        .ok_or_else(|| Error::Other("the codec configuration record is too large".to_string()))?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&size.to_be_bytes());
    bytes.extend_from_slice(box_type);
    bytes.extend_from_slice(record);
    Ok(bytes)
}

/// エンコーダの設定から音声の sample entry を組み立てる
///
/// - Opus: `dOps` に入れる値は OpusHead を組むときと同じにする。pre_skip と output_gain は
///   0、チャンネル数と入力サンプルレートはエンコーダ設定の値である
/// - AAC: AudioSpecificConfig を解析して `mp4a` を組み立てる。`es_id` は最小値、
///   `buffer_size_db` は 0、ビットレートは CLI の値 (kbps) を 1000 倍した bps とする
///
/// # Errors
///
/// Opus でチャンネル数が 1 / 2 以外、AAC で AudioSpecificConfig を解析できない、または
/// ビットレートが表現できない場合にエラーになる。
pub(crate) fn audio_sample_entry(
    codec: AudioCodec,
    audio_config: &[u8],
    sample_rate: u32,
    channels: u8,
    bitrate_kbps: u32,
) -> Result<SampleEntry> {
    match codec {
        AudioCodec::Opus => {
            let channel_count = match channels {
                1 => ChannelCount::Mono,
                2 => ChannelCount::Stereo,
                other => {
                    return Err(Error::Other(format!(
                        "unsupported Opus channel count for the CMAF sample entry: {other}"
                    )));
                }
            };
            Ok(SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
                channel_count,
                pre_skip: 0,
                input_sample_rate: sample_rate,
                output_gain: 0,
            })))
        }
        AudioCodec::Aac => {
            let asc = parse_audio_specific_config(audio_config).map_err(|e| {
                Error::Other(format!(
                    "failed to parse the AAC AudioSpecificConfig for the CMAF sample entry: {e}"
                ))
            })?;
            let bitrate = bitrate_kbps
                .checked_mul(1_000)
                .ok_or_else(|| Error::Other("the AAC bitrate is out of range".to_string()))?;
            let entry = build_mp4a_box(
                &asc,
                &Mp4aSampleEntryConfig {
                    es_id: EsDescriptor::MIN_ES_ID,
                    buffer_size_db: 0,
                    max_bitrate: bitrate,
                    avg_bitrate: bitrate,
                },
            )
            .map_err(|e| Error::Other(format!("failed to build the mp4a sample entry: {e}")))?;
            Ok(SampleEntry::Mp4a(entry))
        }
    }
}

/// 1 sample 分の CMAF chunk (prft + moof + mdat) を組み立てる
///
/// moof は mfhd + 1 traf (tfhd / tfdt / trun) で構成する。tfhd は track_ID と
/// `default_base_is_moof` を立て、tfdt は毎 chunk に version 1 (64 bit) で書く
/// (Unix epoch マイクロ秒は u32 に収まらないため)。trun は 1 sample 分の duration / size /
/// flags と、moof 先頭から mdat payload までの `data_offset` を書く。
///
/// live capture の chunk では、moof の直前に prft を 1 つ置く
/// (ISO/IEC 14496-12:2022 §8.16.5.1)。prft の media_time はこの chunk の tfdt であり、
/// ntp_timestamp は tfdt を NTP 形式にした値である。tfdt から決めるため、同じ chunk を
/// どの経路で送っても prft は同じ値になる。
///
/// tfdt は track ごとに逆行させない。`timestamp` が直前の chunk の tfdt 以下になる場合だけ
/// 直前の tfdt + 1 に揃える。`timestamp` は LOC 経路で送る Timestamp (live capture は Unix
/// epoch マイクロ秒、MP4 の経路は入力トラックの timescale 単位) である。
pub(crate) struct ChunkWriter {
    /// tfhd / init segment の trak に載せる Track ID
    track_id: u32,
    /// 次に書く mfhd の sequence_number
    sequence_number: u32,
    /// 直前に書いた chunk の tfdt
    last_tfdt: Option<u64>,
    /// live capture の chunk か
    ///
    /// true なら moof の前に prft を置く。prft を付けるのは live capture の cmaf の
    /// chunk だけであり、`--input-mp4` / `--input-mp4-reencode` の cmaf には付けない
    /// (入力の時刻は壁時計ではないため)。
    live_capture: bool,
}

impl ChunkWriter {
    /// sequence_number を 1 から始める writer を作る
    ///
    /// `live_capture` が true なら、各 chunk の moof の前に prft を置く。
    pub(crate) fn new(track_id: u32, live_capture: bool) -> Self {
        Self {
            track_id,
            sequence_number: 0,
            last_tfdt: None,
            live_capture,
        }
    }

    /// 1 sample 分の chunk を組み立て、`timestamp` から決まる実際の tfdt とともに返す
    ///
    /// # Errors
    ///
    /// payload が `u32` に収まらない、moof の `data_offset` が `i32` に収まらない、
    /// sequence_number が枯渇した、または box の encode に失敗した場合にエラーになる。
    pub(crate) fn write(
        &mut self,
        payload: &[u8],
        duration: u32,
        keyframe: bool,
        timestamp: u64,
    ) -> Result<(Vec<u8>, u64)> {
        let tfdt = match self.last_tfdt {
            Some(last) if timestamp <= last => {
                let aligned = last
                    .checked_add(1)
                    .ok_or_else(|| Error::Other("the CMAF tfdt is exhausted".to_string()))?;
                // tfdt は sample の decode time であり、chunk の並びで減ってはならない。
                // 直前の値以下になった chunk だけを 1 つ進める
                tracing::debug!(
                    "Adjusted a non-monotonic CMAF tfdt: timestamp={timestamp}, last_tfdt={last}, tfdt={aligned}"
                );
                aligned
            }
            _ => timestamp,
        };
        let sequence_number = self
            .sequence_number
            .checked_add(1)
            .ok_or_else(|| Error::Other("the CMAF sequence number is exhausted".to_string()))?;
        // live capture の chunk は、moof の直前に prft を 1 つ置く。media_time はこの
        // chunk の tfdt そのものであり、ntp_timestamp は tfdt を NTP 形式にした値である
        // (ISO/IEC 14496-12:2022 §8.16.5.1 / §8.16.5.2)。tfdt から決めるため、同じ chunk を
        // どの経路で送っても prft は同じ値になる
        let prft = if self.live_capture {
            Some(ProducerReferenceTime::for_live_capture(
                self.track_id,
                tfdt,
            )?)
        } else {
            None
        };
        let size = u32::try_from(payload.len())
            .map_err(|_| Error::Other("the CMAF sample payload is too large".to_string()))?;
        let flags = sample_flags(keyframe);
        let sample = TrunSample {
            duration: Some(duration),
            size: Some(size),
            flags: Some(flags),
            // LOC 経路と同じく、エンコーダ出力の timestamp を表示順 = 復号順として扱う
            // (B フレームを扱わない) ため、composition offset は書かない
            composition_time_offset: None,
        };
        // moof のサイズは data_offset の値に依存しない (固定長フィールド) ため、
        // 仮の data_offset (0) で 1 度 encode してから実際の値を入れる
        let placeholder = build_moof(self.track_id, sequence_number, tfdt, 0, sample.clone())?;
        let moof_size = placeholder
            .encode_to_vec()
            .map_err(|e| Error::Other(format!("failed to encode the CMAF moof: {e}")))?
            .len();
        let mdat_header_size = mdat_header(payload.len())?.len();
        let data_offset = moof_size
            .checked_add(mdat_header_size)
            .ok_or_else(|| Error::Other("the CMAF data_offset is out of range".to_string()))?;
        let data_offset = i32::try_from(data_offset).map_err(|_| {
            Error::Other("the CMAF data_offset does not fit in the trun field".to_string())
        })?;
        let moof = build_moof(self.track_id, sequence_number, tfdt, data_offset, sample)?;
        let moof = moof
            .encode_to_vec()
            .map_err(|e| Error::Other(format!("failed to encode the CMAF moof: {e}")))?;
        let mut chunk = Vec::new();
        if let Some(prft) = prft {
            chunk.extend_from_slice(&prft.encode());
        }
        chunk.extend_from_slice(&moof);
        // mdat は header と payload を連結する。header の直後に payload を置く
        chunk.extend_from_slice(&mdat_header(payload.len())?);
        chunk.extend_from_slice(payload);

        self.sequence_number = sequence_number;
        self.last_tfdt = Some(tfdt);
        Ok((chunk, tfdt))
    }
}

/// sample の keyframe 判定を SampleFlags へ写す
///
/// keyframe は sync sample (`sample_is_non_sync_sample = false`)、それ以外は non-sync sample
/// にする。`sample_depends_on` は keyframe が 2 (他の sample に依存しない)、それ以外が 1 である。
pub(crate) fn sample_flags(keyframe: bool) -> SampleFlags {
    SampleFlags::from_fields(0, if keyframe { 2 } else { 1 }, 0, 0, 0, !keyframe, 0)
}

/// moof (mfhd + 1 traf (tfhd / tfdt / trun)) を組み立てる
fn build_moof(
    track_id: u32,
    sequence_number: u32,
    tfdt: u64,
    data_offset: i32,
    sample: TrunSample,
) -> Result<MoofBox> {
    Ok(MoofBox {
        mfhd_box: MfhdBox { sequence_number },
        traf_boxes: vec![TrafBox {
            tfhd_box: TfhdBox {
                track_id,
                base_data_offset: None,
                // stsd の entry は track ごとに 1 つだけである
                sample_description_index: None,
                default_sample_duration: None,
                default_sample_size: None,
                default_sample_flags: None,
                duration_is_empty: false,
                // ftyp の brand は iso5 系であり、moof 先頭を基準にできる
                default_base_is_moof: true,
            },
            tfdt_box: Some(TfdtBox {
                // Unix epoch マイクロ秒は u32 に収まらないため、常に 64 bit で書く
                version: 1,
                base_media_decode_time: tfdt,
            }),
            trun_boxes: vec![TrunBox {
                data_offset: Some(data_offset),
                first_sample_flags: None,
                samples: TrunSamples::PerSample(vec![sample]),
            }],
            unknown_boxes: Vec::new(),
        }],
        unknown_boxes: Vec::new(),
    })
}

/// mdat の box header を組み立てる
///
/// `MdatBox` に payload を詰めると payload の二重保持になるため、header だけを作って
/// payload と連結する。payload が u32 に収まらない場合は 64 bit の largesize を使う。
fn mdat_header(payload_len: usize) -> Result<Vec<u8>> {
    // ISO/IEC 14496-12:2022 4.2: size はヘッダーを含むボックスのバイト数、size が 1 のときは
    // 実際のサイズを largesize に置く。mdat の payload は sample 1 つ分であり 4 GiB を超える
    // ことは現実的でないが、値の大きさで分岐しておく
    let compact_size = payload_len
        .checked_add(8)
        .and_then(|size| u64::try_from(size).ok())
        .ok_or_else(|| Error::Other("the CMAF mdat size is out of range".to_string()))?;
    let mut header = Vec::new();
    if let Ok(size) = u32::try_from(compact_size) {
        header.extend_from_slice(&size.to_be_bytes());
        header.extend_from_slice(MdatBox::TYPE.as_bytes());
    } else {
        let large_size = compact_size
            .checked_add(8)
            .ok_or_else(|| Error::Other("the CMAF mdat size is out of range".to_string()))?;
        header.extend_from_slice(&1u32.to_be_bytes());
        header.extend_from_slice(MdatBox::TYPE.as_bytes());
        header.extend_from_slice(&large_size.to_be_bytes());
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    use moq_codec::prft::{is_live_capture_flags, ntp_timestamp_to_unix_us};
    use shiguredo_mp4::demux::Fmp4SegmentDemuxer;

    /// shiguredo_mp4 のテストデータの AV1 config OBUs (Sequence Header OBU)
    const AV1_CONFIG_OBUS: &[u8] = &[
        0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
    ];

    /// shiguredo_mp4 のテストデータの H.264 SPS
    const H264_SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00,
        0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];

    /// shiguredo_mp4 のテストデータの H.264 PPS
    const H264_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

    /// shiguredo_mp4 のテストデータの H.265 VPS
    const H265_VPS: &[u8] = &[
        0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x5A, 0x95, 0x98, 0x09,
    ];

    /// shiguredo_mp4 のテストデータの H.265 SPS
    const H265_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x5A, 0xA0, 0x05, 0x02, 0x01, 0xE1, 0x65, 0x95, 0x9A, 0x49, 0x32, 0xBC, 0x05,
        0xA0, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
    ];

    /// shiguredo_mp4 のテストデータの H.265 PPS
    const H265_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40];

    /// 320x240 の VP8 キーフレーム
    const VP8_KEYFRAME: &[u8] = &[
        0x30, 0x12, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85,
        0x88, 0x85, 0x84, 0x88, 0x02, 0x02, 0x00, 0x06, 0x16, 0x04, 0xF7, 0x06, 0x81, 0x64, 0x9F,
        0x6B, 0xDB, 0x9B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
        0x27, 0x38, 0x7A, 0xF4, 0x00, 0xFE, 0xFF, 0xAB, 0x50, 0x80,
    ];

    /// 320x240 の VP9 キーフレーム
    const VP9_KEYFRAME: &[u8] = &[
        0x82, 0x49, 0x83, 0x42, 0x00, 0x13, 0xF0, 0x0E, 0xF6, 0x00, 0x38, 0x24, 0x1C, 0x18, 0x8A,
        0x00, 0x00, 0x50, 0x61, 0xF6, 0x30, 0x00, 0x00, 0x67, 0x08, 0xBA, 0x12, 0x77, 0x71, 0x6A,
        0x6E, 0xBB, 0x7D, 0x35, 0xCA, 0x73, 0x80,
    ];

    /// 48 kHz モノラルの AAC-LC の AudioSpecificConfig
    const AAC_LC_48K_MONO_ASC: &[u8] = &[0x11, 0x88];

    /// H.264 の avcC レコード本体を sample entry から作る
    fn avcc_record() -> Vec<u8> {
        let entry = build_avc1_box(
            &[H264_SPS.to_vec()],
            &[H264_PPS.to_vec()],
            &H264SampleEntryConfig {
                length_size: LengthSize::from_length_size_minus_one(3)
                    .expect("length size は有効であること"),
            },
        )
        .expect("avc1 sample entry を構築できること");
        let bytes = entry
            .avcc_box
            .encode_to_vec()
            .expect("avcC を encode できること");
        bytes[8..].to_vec()
    }

    /// H.265 の hvcC レコード本体を sample entry から作る
    fn hvcc_record() -> Vec<u8> {
        let entry = build_hvc1_box(
            &[H265_VPS.to_vec()],
            &[H265_SPS.to_vec()],
            &[H265_PPS.to_vec()],
            &H265SampleEntryConfig {
                length_size: LengthSize::from_length_size_minus_one(3)
                    .expect("length size は有効であること"),
                avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
                constant_frame_rate: H265ConstantFrameRate::Unknown,
            },
        )
        .expect("hvc1 sample entry を構築できること");
        let bytes = entry
            .hvcc_box
            .encode_to_vec()
            .expect("hvcC を encode できること");
        bytes[8..].to_vec()
    }

    /// 映像の sample entry を codec ごとに構築する
    fn video_entry(codec: VideoCodec) -> SampleEntry {
        match codec {
            VideoCodec::Av1 => {
                video_sample_entry(codec, Some(AV1_CONFIG_OBUS), &[]).expect("AV1 entry")
            }
            VideoCodec::H264 => {
                let record = avcc_record();
                video_sample_entry(codec, Some(&record), &[]).expect("H.264 entry")
            }
            VideoCodec::H265 => {
                let record = hvcc_record();
                video_sample_entry(codec, Some(&record), &[]).expect("H.265 entry")
            }
            VideoCodec::Vp8 => video_sample_entry(codec, None, VP8_KEYFRAME).expect("VP8 entry"),
            VideoCodec::Vp9 => video_sample_entry(codec, None, VP9_KEYFRAME).expect("VP9 entry"),
        }
    }

    /// 音声の sample entry を codec ごとに構築する
    fn audio_entry(codec: AudioCodec) -> SampleEntry {
        match codec {
            AudioCodec::Opus => audio_sample_entry(codec, &[], 48_000, 1, 64).expect("Opus entry"),
            AudioCodec::Aac => {
                audio_sample_entry(codec, AAC_LC_48K_MONO_ASC, 48_000, 1, 64).expect("AAC entry")
            }
        }
    }

    /// chunk の先頭が prft なら解析し、prft を除いた残りの box 列とともに返す
    fn split_leading_prft(chunk: &[u8]) -> (&[u8], Option<ProducerReferenceTime>) {
        if chunk.get(4..8) != Some(b"prft".as_slice()) {
            return (chunk, None);
        }
        let (prft, size) = ProducerReferenceTime::decode(chunk).expect("prft を解析できること");
        (&chunk[size..], Some(prft))
    }

    /// init segment と 1 sample の chunk を組み立て、demuxer で往復できること
    ///
    /// 送信側が決めた tfdt / duration / keyframe / payload が、demux した sample と一致する
    /// ことを固定する。demuxer は trun → tfhd → trex の順に size / flags を探し、
    /// `!sample_is_non_sync_sample` を keyframe とする。live capture の chunk は moof の前に
    /// prft を持ち、prft の media_time と ntp_timestamp が tfdt から決まることを確かめる。
    #[test]
    fn cmaf_init_segment_and_chunk_round_trip_for_every_codec() {
        for entry in [
            video_entry(VideoCodec::Vp8),
            video_entry(VideoCodec::Vp9),
            video_entry(VideoCodec::Av1),
            video_entry(VideoCodec::H264),
            video_entry(VideoCodec::H265),
            audio_entry(AudioCodec::Opus),
            audio_entry(AudioCodec::Aac),
        ] {
            let entry_name = format!("{entry:?}");
            let init = init_segment_with_pssh(&entry, 1_000_000, Vec::new())
                .expect("init segment を構築できること");
            let mut demuxer = Fmp4SegmentDemuxer::new();
            demuxer
                .handle_init_segment(&init)
                .expect("init segment を demux できること");
            let tracks = demuxer.tracks().expect("トラック情報を取れること");
            assert_eq!(tracks.len(), 1, "init segment は 1 トラックであること");
            assert_eq!(
                tracks[0].timescale.get(),
                1_000_000,
                "mdhd の timescale が指定値であること"
            );

            let payload = [0xAA, 0xBB, 0xCC, 0xDD];
            let mut writer = ChunkWriter::new(CMAF_TRACK_ID, true);
            let (chunk, tfdt) = writer
                .write(&payload, 33_333, true, 1_700_000_000_000_000)
                .expect("chunk を構築できること");
            let (chunk_body, prft) = split_leading_prft(&chunk);
            let prft = prft.expect("live capture の chunk は prft を持つこと");
            assert_eq!(
                prft.reference_track_id, CMAF_TRACK_ID,
                "prft の reference_track_ID が track_ID と一致すること: {entry_name}"
            );
            assert!(
                is_live_capture_flags(prft.flags),
                "prft の flags が live capture の値であること: {entry_name}"
            );
            assert_eq!(
                prft.media_time, tfdt,
                "prft の media_time が tfdt と一致すること: {entry_name}"
            );
            assert_eq!(
                ntp_timestamp_to_unix_us(prft.ntp_timestamp),
                i64::try_from(tfdt).expect("tfdt は i64 に収まること"),
                "prft の ntp_timestamp をマイクロ秒へ戻すと tfdt と一致すること: {entry_name}"
            );
            assert_eq!(
                chunk_body.get(4..8),
                Some(b"moof".as_slice()),
                "prft の直後に moof が続くこと: {entry_name}"
            );
            let samples = demuxer
                .handle_media_segment(&chunk)
                .expect("chunk を demux できること");
            assert_eq!(
                samples.len(),
                1,
                "1 sample の chunk であること: {entry_name}"
            );
            let sample = &samples[0];
            assert_eq!(
                sample.timestamp, tfdt,
                "demux した時刻が tfdt と一致すること"
            );
            assert_eq!(sample.timestamp, 1_700_000_000_000_000);
            assert_eq!(sample.duration, 33_333, "duration が一致すること");
            assert!(sample.keyframe, "keyframe と判定されること");
            let start = usize::try_from(sample.data_offset).expect("data_offset が usize");
            assert_eq!(
                &chunk[start..start + sample.data_size],
                &payload,
                "payload が一致すること"
            );
        }
    }

    /// live capture でない chunk には prft を付けないこと
    ///
    /// `--input-mp4` / `--input-mp4-reencode` の cmaf の chunk は壁時計ではない入力の時刻を
    /// tfdt に使うため、prft を付けない。Object の payload は moof から始まる。
    #[test]
    fn cmaf_chunk_without_live_capture_has_no_prft() {
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
        let (chunk, tfdt) = writer
            .write(&[0x01, 0x02], 3_000, true, 90_000)
            .expect("chunk を構築できること");
        let (chunk_body, prft) = split_leading_prft(&chunk);
        assert!(prft.is_none(), "prft を付けないこと");
        assert_eq!(
            chunk_body.get(4..8),
            Some(b"moof".as_slice()),
            "Object の payload は moof から始まること"
        );
        let (moof, _) = MoofBox::decode(chunk_body).expect("moof を decode できること");
        let traf = &moof.traf_boxes[0];
        let tfdt_box = traf.tfdt_box.as_ref().expect("tfdt を持つこと");
        assert_eq!(
            tfdt_box.base_media_decode_time, tfdt,
            "tfdt が timestamp であること"
        );
    }

    /// 保護された sample entry から init segment を構築できること
    ///
    /// `Fmp4SegmentMuxer` は保護された track の sample すべてに暗号化情報を要求する。
    /// init segment の組み立てでも同じ検査が走るため、`encv` / `enca` を渡すときは
    /// `tenc` の既定値に合わせた暗号化情報を添える必要がある。これが欠けると
    /// `encrypted track requires sample encryption info for every sample` で失敗する。
    #[test]
    fn cmaf_init_segment_builds_for_a_protected_entry() {
        const KID: [u8; 16] = [0x42; 16];
        let track = moq_cenc::cenc::TrackEncryption::cenc(KID, 8)
            .expect("8 バイト IV の tenc を作れること");
        for (codec, encryption) in [
            (VideoCodec::H264, true),
            (VideoCodec::Av1, true),
            (VideoCodec::Vp9, true),
            (VideoCodec::H264, false),
        ] {
            let clear = video_entry(codec);
            let entry = if encryption {
                moq_cenc::mp4::protect_sample_entry(&clear, &track)
                    .expect("sample entry を保護できること")
            } else {
                clear
            };
            let init = init_segment_with_pssh(&entry, 90_000, Vec::new())
                .expect("保護された entry でも init segment を構築できること");
            let mut demuxer = Fmp4SegmentDemuxer::new();
            demuxer
                .handle_init_segment(&init)
                .expect("init segment を demux できること");
        }
    }

    /// 暗号化情報が `tenc` の既定値に一致すること
    #[test]
    fn cmaf_init_sample_encryption_info_follows_the_tenc_defaults() {
        const KID: [u8; 16] = [0x42; 16];
        let track = moq_cenc::cenc::TrackEncryption::cenc(KID, 16)
            .expect("16 バイト IV の tenc を作れること");
        let clear = video_entry(VideoCodec::H264);
        let protected =
            moq_cenc::mp4::protect_sample_entry(&clear, &track).expect("保護できること");
        let info = init_sample_encryption_info(&protected).expect("暗号化情報を作れること");
        assert_eq!(info.iv.len(), 16, "IV の長さが tenc と一致すること");
        assert!(info.subsamples.is_empty(), "subsample を持たないこと");
        assert!(info.constant_iv.is_none(), "constant IV を持たないこと");
        assert!(
            init_sample_encryption_info(&clear).is_none(),
            "保護されていない entry は暗号化情報を持たないこと"
        );
    }

    /// 非キーフレームの chunk が non-sync sample として demux されること
    #[test]
    fn cmaf_chunk_marks_non_keyframes_as_non_sync_samples() {
        let entry = video_entry(VideoCodec::Vp8);
        let init = init_segment_with_pssh(&entry, 90_000, Vec::new())
            .expect("init segment を構築できること");
        let mut demuxer = Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init)
            .expect("init segment を demux できること");
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
        let (chunk, _) = writer
            .write(&[0x01, 0x02, 0x03], 3_000, false, 90_000)
            .expect("chunk を構築できること");
        let samples = demuxer
            .handle_media_segment(&chunk)
            .expect("chunk を demux できること");
        assert_eq!(samples.len(), 1);
        assert!(!samples[0].keyframe, "非キーフレームとして判定されること");
    }

    /// trun に duration / size / flags / data_offset が書かれ、tfdt が version 1 であること
    ///
    /// trex の既定値はすべて 0 のため、trun に書かないと demux 側で size 0 になり、すべての
    /// sample が keyframe と判定される。送信側の値を trun に明示することを固定する。
    #[test]
    fn cmaf_chunk_writes_every_trun_field() {
        let payload = [0x10, 0x20, 0x30];
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
        let (chunk, _) = writer
            .write(&payload, 512, true, 42)
            .expect("chunk を構築できること");

        let (moof, moof_size) = MoofBox::decode(&chunk).expect("moof を decode できること");
        assert_eq!(
            moof.mfhd_box.sequence_number, 1,
            "sequence_number は 1 から"
        );
        assert_eq!(moof.traf_boxes.len(), 1, "traf は 1 つであること");
        let traf = &moof.traf_boxes[0];
        assert_eq!(
            traf.tfhd_box.track_id, CMAF_TRACK_ID,
            "track_ID が一致すること"
        );
        assert!(
            traf.tfhd_box.default_base_is_moof,
            "moof 基準で data_offset を解釈すること"
        );
        let tfdt = traf.tfdt_box.as_ref().expect("tfdt を持つこと");
        assert_eq!(tfdt.version, 1, "tfdt は version 1 であること");
        assert_eq!(
            tfdt.base_media_decode_time, 42,
            "tfdt が timestamp であること"
        );
        assert_eq!(traf.trun_boxes.len(), 1, "trun は 1 つであること");
        let trun = &traf.trun_boxes[0];
        let TrunSamples::PerSample(samples) = &trun.samples else {
            panic!("PerSample の trun が期待される");
        };
        assert_eq!(samples.len(), 1, "1 sample の trun であること");
        assert_eq!(samples[0].duration, Some(512), "duration が書かれること");
        assert_eq!(
            samples[0].size,
            Some(u32::try_from(payload.len()).expect("payload 長は u32")),
            "size が書かれること"
        );
        let flags = samples[0].flags.expect("flags が書かれること");
        assert!(
            !flags.sample_is_non_sync_sample(),
            "keyframe は sync sample"
        );
        let mdat_start: usize = moof_size;
        let data_offset = trun.data_offset.expect("data_offset が書かれること");
        assert_eq!(
            usize::try_from(data_offset).expect("data_offset は正"),
            mdat_start + mdat_header(payload.len()).expect("mdat header").len(),
            "data_offset が moof 先頭から mdat payload までを指すこと"
        );
    }

    /// tfdt が逆行する場合だけ直前の tfdt + 1 に揃えること
    ///
    /// 直前より大きい Timestamp (間隔が名目の duration より短い場合を含む) はそのまま使う。
    /// prft は補正後の tfdt を使うため、逆行を防いだ chunk でも media_time と ntp_timestamp が
    /// tfdt と一致する。
    #[test]
    fn cmaf_chunk_keeps_tfdt_monotonic() {
        let entry = video_entry(VideoCodec::Vp8);
        let init = init_segment_with_pssh(&entry, 1_000_000, Vec::new())
            .expect("init segment を構築できること");
        let mut demuxer = Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init)
            .expect("init segment を demux できること");
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, true);
        let mut timestamps = Vec::new();
        for timestamp in [1_000u64, 2_000, 1_500, 1_900, 1_900] {
            let (chunk, tfdt) = writer
                .write(&[0x01], 33_333, true, timestamp)
                .expect("chunk を構築できること");
            let samples = demuxer
                .handle_media_segment(&chunk)
                .expect("chunk を demux できること");
            assert_eq!(samples.len(), 1);
            assert_eq!(
                samples[0].timestamp, tfdt,
                "demux した時刻が tfdt と一致すること"
            );
            let (_, prft) = split_leading_prft(&chunk);
            let prft = prft.expect("live capture の chunk は prft を持つこと");
            assert_eq!(
                prft.media_time, tfdt,
                "逆行を防いだ chunk でも prft の media_time が tfdt と一致すること"
            );
            assert_eq!(
                ntp_timestamp_to_unix_us(prft.ntp_timestamp),
                i64::try_from(tfdt).expect("tfdt は i64 に収まること"),
                "逆行を防いだ chunk でも prft の ntp_timestamp が tfdt と一致すること"
            );
            timestamps.push(tfdt);
        }
        assert_eq!(
            timestamps,
            vec![1_000, 2_000, 2_001, 2_002, 2_003],
            "逆行する場合だけ直前の tfdt + 1 に揃えること"
        );
    }

    /// chunk を並べると mfhd の sequence_number が 1 から増え、tfdt も連続すること
    ///
    /// cmaf の音声は 1 フレームを 1 Object にし、Object ごとに新しい subgroup stream を
    /// 開く。終了時のフェードの chunk も同じ track の組み立て状態の続きから組むため、
    /// sequence_number が戻らないことを固定する。
    #[test]
    fn cmaf_chunks_continue_the_sequence_number() {
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
        let mut sequence_numbers = Vec::new();
        let mut tfdt_values = Vec::new();
        for timestamp in [0u64, 20_000, 40_000] {
            let (chunk, tfdt) = writer
                .write(&[0x01], 20_000, true, timestamp)
                .expect("chunk を組み立てられること");
            let (moof, _) = MoofBox::decode(&chunk).expect("moof を decode できること");
            sequence_numbers.push(moof.mfhd_box.sequence_number);
            tfdt_values.push(tfdt);
        }
        assert_eq!(
            sequence_numbers,
            vec![1, 2, 3],
            "sequence_number が 1 から増えること"
        );
        assert_eq!(
            tfdt_values,
            vec![0, 20_000, 40_000],
            "tfdt が timestamp の続きになること"
        );
    }

    /// fps / サンプル数から名目の duration を求めること
    #[test]
    fn cmaf_sample_duration_is_the_nominal_value() {
        assert_eq!(
            video_sample_duration(1_000_000, 30),
            33_333,
            "30 fps の 1 sample は 33333 マイクロ秒であること"
        );
        assert_eq!(
            video_sample_duration(90_000, 30),
            3_000,
            "90 kHz の 30 fps は 3000 であること"
        );
        assert_eq!(
            video_sample_duration(1_000_000, 0),
            1,
            "fps が 0 でも 0 にしないこと"
        );
        assert_eq!(
            audio_sample_duration(1_000_000, 48_000, 960),
            20_000,
            "Opus の 20 ms は 20000 マイクロ秒であること"
        );
        assert_eq!(
            audio_sample_duration(48_000, 48_000, 1024),
            1_024,
            "AAC-LC の 1024 sample は 1024 であること"
        );
    }

    /// codec ごとの sample entry が期待する型と寸法になること
    #[test]
    fn cmaf_sample_entries_have_expected_codec_details() {
        let SampleEntry::Vp08(vp08) = video_entry(VideoCodec::Vp8) else {
            panic!("vp08 が期待される");
        };
        assert_eq!(vp08.visual.width, 320, "VP8 の幅はキーフレームから取ること");
        assert_eq!(
            vp08.visual.height, 240,
            "VP8 の高さはキーフレームから取ること"
        );

        let SampleEntry::Vp09(vp09) = video_entry(VideoCodec::Vp9) else {
            panic!("vp09 が期待される");
        };
        assert_eq!(vp09.visual.width, 320, "VP9 の幅はキーフレームから取ること");
        assert_eq!(
            vp09.visual.height, 240,
            "VP9 の高さはキーフレームから取ること"
        );

        let SampleEntry::Av01(av01) = video_entry(VideoCodec::Av1) else {
            panic!("av01 が期待される");
        };
        assert_eq!(av01.av1c_box.config_obus, AV1_CONFIG_OBUS);

        let SampleEntry::Avc1(avc1) = video_entry(VideoCodec::H264) else {
            panic!("avc1 が期待される");
        };
        assert_eq!(avc1.avcc_box.sps_list, vec![H264_SPS.to_vec()]);
        assert_eq!(avc1.avcc_box.pps_list, vec![H264_PPS.to_vec()]);

        let SampleEntry::Hvc1(hvc1) = video_entry(VideoCodec::H265) else {
            panic!("hvc1 が期待される");
        };
        assert_eq!(hvc1.hvcc_box.nalu_arrays.len(), 3, "VPS / SPS / PPS");

        let SampleEntry::Opus(opus) = audio_entry(AudioCodec::Opus) else {
            panic!("Opus が期待される");
        };
        assert_eq!(opus.dops_box.output_channel_count, 1);
        assert_eq!(opus.dops_box.input_sample_rate, 48_000);
        assert_eq!(opus.dops_box.pre_skip, 0);

        let SampleEntry::Mp4a(mp4a) = audio_entry(AudioCodec::Aac) else {
            panic!("mp4a が期待される");
        };
        assert_eq!(mp4a.audio.channelcount, 1);
    }

    /// VP8 のキーフレームでない payload では sample entry を構築しないこと
    #[test]
    fn cmaf_sample_entry_requires_a_video_config_for_av1() {
        assert!(
            video_sample_entry(VideoCodec::Av1, None, &[]).is_err(),
            "AV1 は Video Config が無いとエラーになること"
        );
    }

    /// Opus のチャンネル数が 1 / 2 以外ならエラーになること
    #[test]
    fn cmaf_opus_sample_entry_rejects_unsupported_channels() {
        assert!(
            audio_sample_entry(AudioCodec::Opus, &[], 48_000, 3, 64).is_err(),
            "3 チャンネルの Opus は sample entry にできないこと"
        );
    }
}
