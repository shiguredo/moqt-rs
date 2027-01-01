//! CMAF packaging (draft-ietf-moq-cmsf-02) の init segment と chunk の組み立て
//!
//! cmaf の track は、CMAF Header (ftyp + moov) をカタログの inline の initDataList entry で
//! 運び (draft-ietf-moq-cmsf-02 §3.1)、media Object の payload に 1 sample 分の CMAF chunk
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
    AvccBox, HvccBox, MdatBox, MfhdBox, MoofBox, SaioBox, SaizBox, SampleEncryptionInfo,
    SampleEntry, SencBox, SencSample, TfdtBox, TfhdBox, TrafBox, TrunBox, TrunSample, TrunSamples,
    UnknownBox,
};
use shiguredo_mp4::descriptors::EsDescriptor;
use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample, SegmentMuxerOptions};
use shiguredo_mp4::{BoxHeader, Decode, Encode, SampleFlags, TrackKind};

use crate::cli::{AudioCodec, VideoCodec};
use crate::error::{Error, Result};

/// init segment の `trak` / `tfhd` に載せる Track ID
///
/// init segment は track ごとに 1 本作り、`Fmp4SegmentMuxer` が `tracks.len() + 1` で採番する
/// ため、どの track も 1 になる (draft-ietf-moq-cmsf-02 §3.3)。chunk の `tfhd` は init segment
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
/// `pssh_boxes` が空なら pssh を載せない。保護された LOCMAF / cmaf の init segment は、`moov` に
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
    /// 暗号化しない chunk を組み立てるときに使う。暗号化する場合は
    /// [`ChunkWriter::write_with_encryption`] を使う。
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
        self.write_with_encryption(payload, duration, keyframe, timestamp, None)
    }

    /// 1 sample 分の chunk を暗号化情報付きで組み立て、実際の tfdt とともに返す
    ///
    /// `encryption` が `Some` のとき、ISO/IEC 23001-7:2023 7.2.1 の `senc` と、
    /// その SAI の長さを示す `saiz`、moof 先頭から SAI 先頭までの位置を示す `saio` を
    /// traf に書き込む。`tfhd.default_base_is_moof` を立てているため、`saio` の offset は
    /// moof 先頭からのバイト数になる。`saio` は version 0 の 32 bit で書く。
    ///
    /// `encryption` の `kid` と `constant_iv` は `senc` だけでは表現できないため、
    /// 指定された場合はエラーにする。ライブ LOCMAF / cmaf の暗号化はどちらも
    /// `tenc` の既定 KID と per-sample IV を使う。
    ///
    /// Event Message box も同時に載せる場合は
    /// [`ChunkWriter::write_with_encryption_and_emsg`] を使う。
    ///
    /// # Errors
    ///
    /// payload が `u32` に収まらない、moof の `data_offset` が `i32` に収まらない、
    /// sequence_number が枯渇した、SAI の長さが `saiz` の 1 バイトに収まらない、
    /// 暗号化情報が `senc` の範囲外、または box の encode に失敗した場合にエラーになる。
    pub(crate) fn write_with_encryption(
        &mut self,
        payload: &[u8],
        duration: u32,
        keyframe: bool,
        timestamp: u64,
        encryption: Option<&SampleEncryptionInfo>,
    ) -> Result<(Vec<u8>, u64)> {
        self.write_with_encryption_and_emsg(
            payload, duration, keyframe, timestamp, encryption, None,
        )
    }

    /// 1 sample 分の chunk を Event Message box と暗号化情報付きで組み立てる
    ///
    /// `emsg` が `Some` のとき、chunk の先頭に完全な Event Message box を置き、その後に
    /// `prft` (live capture のみ)、`moof`、`mdat` の順に並べる。`emsg` が `None` のときは
    /// 従来どおり `prft` (live capture のみ) を先頭にする。`emsg` は `moof` の外側に
    /// 置くため、`trun.data_offset` と暗号化時の `saio` の offset は `emsg` の有無で
    /// 変わらない。
    ///
    /// # Errors
    ///
    /// [`ChunkWriter::write_with_encryption`] と同じ条件でエラーになる。
    pub(crate) fn write_with_encryption_and_emsg(
        &mut self,
        payload: &[u8],
        duration: u32,
        keyframe: bool,
        timestamp: u64,
        encryption: Option<&SampleEncryptionInfo>,
        emsg: Option<&[u8]>,
    ) -> Result<(Vec<u8>, u64)> {
        if encryption.is_some_and(|info| info.kid.is_some() || info.constant_iv.is_some()) {
            return Err(Error::Other(
                "CMAF chunk encryption does not support per-sample KID or constant IV".to_string(),
            ));
        }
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
        let placeholder_encryption_boxes = match encryption {
            Some(info) => build_cmaf_encryption_boxes(info, 0)?,
            None => Vec::new(),
        };
        let placeholder = build_moof(
            self.track_id,
            sequence_number,
            tfdt,
            0,
            sample.clone(),
            placeholder_encryption_boxes,
        )?;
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
        let encryption_boxes = match encryption {
            Some(info) => {
                // saio の offset は、moof 先頭から senc 内の最初の SAI 先頭までの距離である。
                // saio の値は固定長フィールドなので、仮の moof から求めた値に置き換えても
                // moof のサイズは変わらない
                let saio_offset = senc_sai_offset(&placeholder)?;
                build_cmaf_encryption_boxes(info, saio_offset)?
            }
            None => Vec::new(),
        };
        let moof = build_moof(
            self.track_id,
            sequence_number,
            tfdt,
            data_offset,
            sample,
            encryption_boxes,
        )?;
        let moof = moof
            .encode_to_vec()
            .map_err(|e| Error::Other(format!("failed to encode the CMAF moof: {e}")))?;
        if moof.len() != moof_size {
            return Err(Error::Other(
                "the CMAF moof size changed between the placeholder and final encode".to_string(),
            ));
        }
        let mut chunk = Vec::new();
        if let Some(emsg) = emsg {
            chunk.extend_from_slice(emsg);
        }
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

/// 1 sample 分の CENC の SAI を `senc` / `saiz` / `saio` の box 列にする
///
/// `saio` の offset は moof 先頭から `senc` 内の最初の SAI 先頭までのバイト数である
/// (ISO/IEC 14496-12:2022 8.8.14 / ISO/IEC 23001-7:2023 7.2.1)。1 chunk に 1 sample を
/// 載せるため、`senc` は 1 sample 分だけを持つ。
fn build_cmaf_encryption_boxes(
    encryption: &SampleEncryptionInfo,
    saio_offset: u32,
) -> Result<Vec<UnknownBox>> {
    let senc_box = SencBox {
        samples: vec![SencSample::from(encryption)],
    };
    let subsample_encryption = senc_box
        .samples
        .iter()
        .any(|sample| !sample.subsamples.is_empty());
    let sample_count = u32::try_from(senc_box.samples.len())
        .map_err(|_| Error::Other("the CMAF senc sample count exceeds u32::MAX".to_string()))?;
    let mut sample_info_sizes = Vec::new();
    for sample in &senc_box.samples {
        let size = sample_aux_info_size(sample, subsample_encryption)?;
        sample_info_sizes.push(u8::try_from(size).map_err(|_| {
            Error::Other("the CMAF sample auxiliary information size exceeds u8::MAX".to_string())
        })?);
    }
    let saiz_box = SaizBox {
        // 省略時はトラックの保護スキームの 4CC が既定値になる
        aux_info_type: None,
        aux_info_type_parameter: 0,
        default_sample_info_size: 0,
        sample_count,
        sample_info_sizes,
    };
    let saio_box = SaioBox {
        version: 0,
        aux_info_type: None,
        aux_info_type_parameter: 0,
        offsets: vec![u64::from(saio_offset)],
    };
    Ok(vec![
        encode_cmaf_box(
            senc_box
                .encode_to_vec()
                .map_err(|e| Error::Other(format!("failed to encode the CMAF senc: {e}")))?,
        )?,
        encode_cmaf_box(
            saiz_box
                .encode_to_vec()
                .map_err(|e| Error::Other(format!("failed to encode the CMAF saiz: {e}")))?,
        )?,
        encode_cmaf_box(
            saio_box
                .encode_to_vec()
                .map_err(|e| Error::Other(format!("failed to encode the CMAF saio: {e}")))?,
        )?,
    ])
}

/// `senc` の 1 sample 分の SAI の長さを求める
///
/// `senc` の flags の subsample 暗号化が立つときは、subsample を持たない sample にも
/// `subsample_count` の 2 バイトが入り、subsample ごとに clear / protected の長さ 6 バイトが
/// 続く。`SencBox::aux_info_size` と同じ計算をこのクレート側で行う。
fn sample_aux_info_size(sample: &SencSample, subsample_encryption: bool) -> Result<usize> {
    let mut size = sample.iv.len();
    if subsample_encryption {
        size = size
            .checked_add(2)
            .ok_or_else(|| Error::Other("the CMAF saiz size overflowed".to_string()))?;
        size = 6usize
            .checked_mul(sample.subsamples.len())
            .and_then(|subsample_size| size.checked_add(subsample_size))
            .ok_or_else(|| Error::Other("the CMAF saiz size overflowed".to_string()))?;
    }
    Ok(size)
}

/// エンコードした box を `traf` の `unknown_boxes` に載せる形へ写す
fn encode_cmaf_box(box_bytes: Vec<u8>) -> Result<UnknownBox> {
    let (unknown_box, size) = UnknownBox::decode(&box_bytes)
        .map_err(|e| Error::Other(format!("failed to decode a CMAF encryption box: {e}")))?;
    if size != box_bytes.len() {
        return Err(Error::Other(
            "the CMAF encryption box bytes contain more than one box".to_string(),
        ));
    }
    Ok(unknown_box)
}

/// moof 先頭から `senc` の最初の SAI 先頭までのバイト数を求める
///
/// `senc` のヘッダーは box header 8 バイト + FullBox header 4 バイト + sample_count 4 バイト
/// であり、SAI はその直後から始まる。`tfhd.default_base_is_moof` を立てているため、`saio` の
/// offset は moof 先頭からのバイト数になる。
fn senc_sai_offset(moof: &MoofBox) -> Result<u32> {
    let mfhd_size = moof
        .mfhd_box
        .encode_to_vec()
        .map_err(|e| Error::Other(format!("failed to encode the CMAF mfhd: {e}")))?
        .len();
    let mut traf_start = BoxHeader::MIN_SIZE
        .checked_add(mfhd_size)
        .ok_or_else(|| Error::Other("the CMAF moof offset overflowed".to_string()))?;
    for traf in &moof.traf_boxes {
        let mut child_start = traf_start
            .checked_add(BoxHeader::MIN_SIZE)
            .ok_or_else(|| Error::Other("the CMAF moof offset overflowed".to_string()))?;
        child_start = add_box_size(
            child_start,
            traf.tfhd_box
                .encode_to_vec()
                .map_err(|e| Error::Other(format!("failed to encode the CMAF tfhd: {e}")))?
                .len(),
        )?;
        if let Some(tfdt) = &traf.tfdt_box {
            child_start = add_box_size(
                child_start,
                tfdt.encode_to_vec()
                    .map_err(|e| Error::Other(format!("failed to encode the CMAF tfdt: {e}")))?
                    .len(),
            )?;
        }
        for trun in &traf.trun_boxes {
            child_start = add_box_size(
                child_start,
                trun.encode_to_vec()
                    .map_err(|e| Error::Other(format!("failed to encode the CMAF trun: {e}")))?
                    .len(),
            )?;
        }
        for unknown_box in &traf.unknown_boxes {
            if unknown_box.box_type == SencBox::TYPE {
                let offset = child_start
                    .checked_add(16)
                    .ok_or_else(|| Error::Other("the CMAF saio offset overflowed".to_string()))?;
                return u32::try_from(offset).map_err(|_| {
                    Error::Other("the CMAF saio offset exceeds u32::MAX".to_string())
                });
            }
            child_start = add_box_size(
                child_start,
                unknown_box
                    .encode_to_vec()
                    .map_err(|e| {
                        Error::Other(format!("failed to encode a CMAF encryption box: {e}"))
                    })?
                    .len(),
            )?;
        }
        traf_start = child_start;
    }
    Err(Error::Other(
        "the CMAF moof has no senc box for the sample encryption information".to_string(),
    ))
}

/// moof 内のオフセットに box の長さを加える
fn add_box_size(offset: usize, box_size: usize) -> Result<usize> {
    offset
        .checked_add(box_size)
        .ok_or_else(|| Error::Other("the CMAF moof offset overflowed".to_string()))
}

/// moof (mfhd + 1 traf (tfhd / tfdt / trun / 暗号化 box)) を組み立てる
fn build_moof(
    track_id: u32,
    sequence_number: u32,
    tfdt: u64,
    data_offset: i32,
    sample: TrunSample,
    encryption_boxes: Vec<UnknownBox>,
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
            unknown_boxes: encryption_boxes,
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
mod tests;
