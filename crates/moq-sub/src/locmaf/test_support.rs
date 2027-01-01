//! locmaf のテストで共有するフィクスチャ

use super::*;
use std::num::NonZeroU32;

use shiguredo_moqt::locmaf::{LocmafCenc, LocmafChunk, LocmafGroupState, LocmafSubsampleMap};
use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
use shiguredo_mp4::boxes::{
    AudioSampleEntryFields, Avc1Box, DopsBox, EncaBox, EncvBox, FrmaBox, HvccBox, HvccNalUintArray,
    OpusBox, PsshBox, SampleEncryptionInfo, SchiBox, SchmBox, SinfBox, Subsample, TencBox,
    UnknownBox, VisualSampleEntryFields,
};
use shiguredo_mp4::demux::{DemuxError, Fmp4FileDemuxer, Input};
use shiguredo_mp4::mux::{EditList, Fmp4SegmentMuxer, Sample, SegmentMuxerOptions, TrackMetadata};
use shiguredo_mp4::{Encode, FixedPointNumber, TrackKind, Uint};

/// テストで使うタイムスケール (90 kHz)
pub(crate) const TIMESCALE: u32 = 90_000;
/// テストで使う 1 sample の尺 (90 kHz で 1/30 秒)
pub(crate) const SAMPLE_DURATION: u32 = 3_000;
/// テストで使う catalog の codec 文字列
pub(crate) const TEST_CODEC: &str = "vp8";

/// テストで使う VP8 の sample entry を作る
pub(crate) fn vp8_sample_entry() -> SampleEntry {
    SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
        video_full_range_flag: false,
        colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_BT709,
        transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_BT709,
        matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_BT709,
        width: 64,
        height: 48,
    }))
}

/// テストで使う映像 sample entry の共通フィールド
pub(crate) fn visual_fields(width: u16, height: u16) -> VisualSampleEntryFields {
    VisualSampleEntryFields {
        data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
        width,
        height,
        horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
        vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
        frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
        compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
        depth: VisualSampleEntryFields::DEFAULT_DEPTH,
    }
}

/// SPS / PPS を持つ avc1 の sample entry を作る
pub(crate) fn avc1_sample_entry() -> SampleEntry {
    let avcc_box = shiguredo_mp4::boxes::AvccBox {
        avc_profile_indication: 100,
        profile_compatibility: 0,
        avc_level_indication: 40,
        length_size_minus_one: Uint::new(3),
        sps_list: vec![vec![0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40]],
        pps_list: vec![vec![0x68, 0xEE, 0x3C, 0x80]],
        chroma_format: Some(Uint::new(1)),
        bit_depth_luma_minus8: Some(Uint::new(0)),
        bit_depth_chroma_minus8: Some(Uint::new(0)),
        sps_ext_list: Vec::new(),
    };
    SampleEntry::Avc1(Avc1Box {
        visual: visual_fields(64, 48),
        avcc_box,
        unknown_boxes: Vec::new(),
    })
}

/// VPS / SPS / PPS を持つ hvc1 の sample entry を作る
pub(crate) fn hvc1_sample_entry() -> SampleEntry {
    let hvcc_box = HvccBox {
        general_profile_space: Uint::new(0),
        general_tier_flag: Uint::new(0),
        general_profile_idc: Uint::new(1),
        general_profile_compatibility_flags: 0,
        general_constraint_indicator_flags: Uint::new(0),
        general_level_idc: 120,
        min_spatial_segmentation_idc: Uint::new(0),
        parallelism_type: Uint::new(0),
        chroma_format_idc: Uint::new(1),
        bit_depth_luma_minus8: Uint::new(0),
        bit_depth_chroma_minus8: Uint::new(0),
        avg_frame_rate: 0,
        constant_frame_rate: Uint::new(0),
        num_temporal_layers: Uint::new(1),
        temporal_id_nested: Uint::new(1),
        length_size_minus_one: Uint::new(3),
        nalu_arrays: vec![
            HvccNalUintArray {
                array_completeness: Uint::new(1),
                nal_unit_type: Uint::new(32),
                nalus: vec![vec![0x40, 0x01]],
            },
            HvccNalUintArray {
                array_completeness: Uint::new(1),
                nal_unit_type: Uint::new(33),
                nalus: vec![vec![0x42, 0x01]],
            },
            HvccNalUintArray {
                array_completeness: Uint::new(1),
                nal_unit_type: Uint::new(34),
                nalus: vec![vec![0x44, 0x01]],
            },
        ],
    };
    SampleEntry::Hvc1(shiguredo_mp4::boxes::Hvc1Box {
        visual: visual_fields(64, 48),
        hvcc_box,
        unknown_boxes: Vec::new(),
    })
}

/// テストで使う Opus の sample entry を作る
pub(crate) fn opus_sample_entry() -> SampleEntry {
    SampleEntry::Opus(OpusBox {
        audio: AudioSampleEntryFields {
            data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            channelcount: 1,
            samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
            samplerate: FixedPointNumber::new(48, 0),
        },
        dops_box: DopsBox {
            output_channel_count: 1,
            pre_skip: 312,
            input_sample_rate: 48_000,
            output_gain: 0,
        },
        unknown_boxes: Vec::new(),
    })
}

/// テストで使う KID
pub(crate) const TEST_KID: [u8; 16] = [0x11; 16];

/// テストで使う Widevine の system ID
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID) の Table 12 の値である。
pub(crate) const WIDEVINE_SYSTEM_ID: [u8; 16] = [
    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5, 0x1d, 0x21, 0xed,
];

/// テストで使う PlayReady の system ID
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.1 (System ID) の Table 12 の値である。
pub(crate) const PLAYREADY_SYSTEM_ID: [u8; 16] = [
    0x9a, 0x04, 0xf0, 0x79, 0x98, 0x40, 0x42, 0x86, 0xab, 0x92, 0xe6, 0x5b, 0xe0, 0x88, 0x5f, 0x95,
];

/// テストで使う pssh を作る
pub(crate) fn test_pssh(system_id: [u8; 16], data: &[u8]) -> PsshBox {
    PsshBox {
        version: 0,
        system_id,
        kids: Vec::new(),
        data: data.to_vec(),
    }
}

/// テストで使う tenc を作る
///
/// `pattern` は `(default_crypt_byte_block, default_skip_byte_block)` である。`cbcs` は
/// パターンを必須とし、`cenc` は持たない (draft-einarsson-moq-locmaf-02 §13.1)。
pub(crate) fn tenc_box(
    default_per_sample_iv_size: u8,
    default_constant_iv: Option<Vec<u8>>,
    pattern: Option<(u8, u8)>,
) -> TencBox {
    TencBox {
        default_is_protected: 1,
        default_per_sample_iv_size,
        default_kid: TEST_KID,
        default_constant_iv,
        default_crypt_byte_block: pattern.map(|(crypt, _)| Uint::new(crypt)),
        default_skip_byte_block: pattern.map(|(_, skip)| Uint::new(skip)),
    }
}

/// テストで使う `sinf` を作る
pub(crate) fn sinf_box(frma: [u8; 4], scheme_type: [u8; 4], tenc_box: TencBox) -> SinfBox {
    SinfBox {
        frma_box: FrmaBox { data_format: frma },
        schm_box: Some(SchmBox {
            scheme_type,
            scheme_version: 0x0001_0000,
            scheme_uri: None,
        }),
        schi_box: Some(SchiBox {
            tenc_box: Some(tenc_box),
            unknown_boxes: Vec::new(),
        }),
        unknown_boxes: Vec::new(),
    }
}

/// テストで使う保護された VP8 の sample entry を作る
pub(crate) fn protected_vp8_sample_entry(scheme_type: [u8; 4], tenc_box: TencBox) -> SampleEntry {
    SampleEntry::Encv(EncvBox {
        visual: visual_fields(64, 48),
        sinf_box: sinf_box(*b"vp08", scheme_type, tenc_box),
        unknown_boxes: Vec::new(),
    })
}

/// テストで使う保護された Opus の sample entry を作る
pub(crate) fn protected_opus_sample_entry(scheme_type: [u8; 4], tenc_box: TencBox) -> SampleEntry {
    SampleEntry::Enca(EncaBox {
        audio: AudioSampleEntryFields {
            data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            channelcount: 1,
            samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
            samplerate: FixedPointNumber::new(48, 0),
        },
        sinf_box: sinf_box(*b"Opus", scheme_type, tenc_box),
        unknown_boxes: Vec::new(),
    })
}

/// encode した box を `encv` の子ボックス (`unknown_boxes`) にする
pub(crate) fn unknown_box<T: Encode>(value: &T) -> UnknownBox {
    let bytes = value
        .encode_to_vec()
        .expect("子ボックスにする box を encode できること");
    let (unknown, used) =
        UnknownBox::decode(&bytes).expect("encode した box を UnknownBox として decode できること");
    assert_eq!(used, bytes.len(), "box 全体を消費すること");
    unknown
}

/// テストで使う保護された avc1 の sample entry を作る
///
/// 保護された sample entry は内側の codec の設定を子ボックスに持つ
/// (ISO/IEC 14496-12 8.12.1 / draft-ietf-moq-cmsf-02 §5.3)。
pub(crate) fn protected_avc1_sample_entry(scheme_type: [u8; 4], tenc_box: TencBox) -> SampleEntry {
    let SampleEntry::Avc1(plain) = avc1_sample_entry() else {
        unreachable!("avc1_sample_entry は avc1 を返す");
    };
    SampleEntry::Encv(EncvBox {
        visual: plain.visual,
        sinf_box: sinf_box(*b"avc1", scheme_type, tenc_box),
        unknown_boxes: vec![unknown_box(&plain.avcc_box)],
    })
}

/// テストで使う保護された hvc1 の sample entry を作る
pub(crate) fn protected_hvc1_sample_entry(scheme_type: [u8; 4], tenc_box: TencBox) -> SampleEntry {
    let SampleEntry::Hvc1(plain) = hvc1_sample_entry() else {
        unreachable!("hvc1_sample_entry は hvc1 を返す");
    };
    SampleEntry::Encv(EncvBox {
        visual: plain.visual,
        sinf_box: sinf_box(*b"hvc1", scheme_type, tenc_box),
        unknown_boxes: vec![unknown_box(&plain.hvcc_box)],
    })
}

/// 指定の暗号化情報で保護された fMP4 を組み立てる
///
/// 戻り値は (init segment, chunk ごとの bytes) である。`chunks` と `encryption_infos`
/// の長さは一致していなければならない。
pub(crate) fn build_init_and_chunks_with_encryption(
    kind: TrackKind,
    entry: &SampleEntry,
    pssh_boxes: Vec<PsshBox>,
    chunks: &[(bool, &[u8])],
    encryption_infos: &[SampleEncryptionInfo],
) -> (Vec<u8>, Vec<Vec<u8>>) {
    assert_eq!(
        chunks.len(),
        encryption_infos.len(),
        "chunk と暗号化情報の数が一致すること"
    );
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes,
        ..Default::default()
    })
    .expect("保護された fMP4 の muxer を作成できること");
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut media = Vec::new();
    let mut chunk_bytes = Vec::new();
    for (index, (keyframe, data)) in chunks.iter().enumerate() {
        let sample = Sample {
            track_kind: kind,
            sample_entry: (index == 0).then(|| entry.clone()),
            keyframe: *keyframe,
            timescale,
            duration: SAMPLE_DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: Some(encryption_infos[index].clone()),
        };
        let moof = muxer
            .create_media_segment_metadata(&[sample])
            .expect("保護されたメディアセグメントを組み立てられること");
        let start = media.len();
        media.extend_from_slice(&moof);
        media.extend_from_slice(data);
        chunk_bytes.push(media[start..].to_vec());
    }
    let init = muxer
        .init_segment_bytes()
        .expect("保護された初期化セグメントを組み立てられること");
    (init, chunk_bytes)
}

/// テストで使う保護された LOCMAF の track を作る
///
/// 戻り値は (track, chunk ごとの再構成 bytes, 入力の暗号化情報) である。
pub(crate) fn build_protected_track(
    role: TrackRole,
    kind: TrackKind,
    codec: &str,
    entry: &SampleEntry,
    pssh_boxes: Vec<PsshBox>,
    chunks: &[(bool, &[u8])],
    encryption_infos: &[SampleEncryptionInfo],
) -> (CmafTrack, Vec<Vec<u8>>, Vec<SampleEncryptionInfo>) {
    let (init, chunk_bytes) =
        build_init_and_chunks_with_encryption(kind, entry, pssh_boxes, chunks, encryption_infos);
    let track = decode_cmaf_init_segment(&init, role, codec)
        .expect("保護された CMAF Header を解析できること");
    (track, chunk_bytes, encryption_infos.to_vec())
}

/// 入力の暗号化情報から LOCMAF の CENC 情報を組み立てる
///
/// per-sample の補助情報が無い (constant IV による full-sample 暗号化) 場合は `None` を
/// 返す。これは `LocmafChunk::reconstruct` が senc / saiz / saio を出さない状態に対応する。
pub(crate) fn locmaf_cenc_from_encryption_infos(
    encryption_infos: &[SampleEncryptionInfo],
) -> Option<LocmafCenc> {
    let per_sample_iv_size = encryption_infos.first().map_or(0, |info| info.iv.len());
    if per_sample_iv_size == 0
        && encryption_infos
            .iter()
            .all(|info| info.subsamples.is_empty())
    {
        return None;
    }
    let mut initialization_vectors = Vec::new();
    let mut counts = Vec::new();
    let mut bytes_of_clear_data = Vec::new();
    let mut bytes_of_protected_data = Vec::new();
    for info in encryption_infos {
        initialization_vectors.extend_from_slice(&info.iv);
        counts.push(u16::try_from(info.subsamples.len()).expect("subsample 数が u16 に収まること"));
        for subsample in &info.subsamples {
            bytes_of_clear_data.push(subsample.bytes_of_clear_data);
            bytes_of_protected_data.push(subsample.bytes_of_protected_data);
        }
    }
    let subsample_map = counts
        .iter()
        .any(|count| *count > 0)
        .then_some(LocmafSubsampleMap {
            counts,
            bytes_of_clear_data,
            bytes_of_protected_data,
        });
    Some(LocmafCenc {
        per_sample_iv_size: u8::try_from(per_sample_iv_size).expect("IV サイズが u8 に収まること"),
        initialization_vectors,
        subsample_map,
    })
}

/// テストで使う sub-sample を作る
pub(crate) fn subsample(clear: u16, protected: u32) -> Subsample {
    Subsample {
        bytes_of_clear_data: clear,
        bytes_of_protected_data: protected,
    }
}

/// CENC 情報を持つ LOCMAF Object の payload 列を作る
///
/// `locmaf_payloads` と同じく先頭を full header、以降を delta header にする。`cencs`
/// は chunk ごとの CENC 情報であり、長さは `chunks` と一致していなければならない。
pub(crate) fn protected_locmaf_payloads(
    track: &CmafTrack,
    chunks: &[(bool, &[u8])],
    cencs: &[Option<LocmafCenc>],
) -> Vec<Vec<u8>> {
    assert_eq!(
        chunks.len(),
        cencs.len(),
        "chunk と CENC 情報の数が一致すること"
    );
    let mut state = LocmafGroupState::new(track.track_defaults.clone());
    let mut payloads = Vec::new();
    for (index, (keyframe, data)) in chunks.iter().enumerate() {
        let chunk = LocmafChunk {
            sample_count: 1,
            base_media_decode_time: u64::from(SAMPLE_DURATION) * index as u64,
            sequence_number: index as u32,
            sample_description_index: track.track_defaults.trex.default_sample_description_index,
            sample_durations: vec![SAMPLE_DURATION],
            sample_sizes: vec![u32::try_from(data.len()).expect("sample size が u32 に収まること")],
            sample_flags: vec![if *keyframe { 0 } else { 0x0001_0000 }],
            composition_time_offsets: vec![0],
            cenc: cencs[index].clone(),
            gen_boxes: Vec::new(),
            mdat_payload: data.to_vec().into(),
        };
        let object = if index == 0 {
            state
                .encode_full(&chunk)
                .expect("full header を組み立てられること")
        } else {
            match state.encode_delta(&chunk) {
                Ok(object) => object,
                Err(_) => state
                    .encode_full(&chunk)
                    .expect("full header を組み立てられること"),
            }
        };
        payloads.push(object.encode().expect("LOCMAF Object を encode できること"));
    }
    payloads
}

/// 録画した fMP4 を読み戻した 1 sample
pub(crate) struct ReadFmp4Sample {
    /// トラック種別
    pub(crate) kind: TrackKind,
    /// decode time (トラックの timescale 単位)
    pub(crate) timestamp: u64,
    /// 尺 (トラックの timescale 単位)
    pub(crate) duration: u32,
    /// エンコード済みペイロード
    pub(crate) data: Vec<u8>,
    /// CENC の per-sample 情報
    pub(crate) encryption_info: Option<SampleEncryptionInfo>,
    /// その sample の sample entry
    pub(crate) sample_entry: Option<SampleEntry>,
}

/// 録画した fMP4 を読み戻した結果
pub(crate) struct ReadFmp4File {
    /// init segment の pssh
    pub(crate) pssh_boxes: Vec<PsshBox>,
    /// トラック種別 (init segment の順)
    pub(crate) tracks: Vec<TrackKind>,
    /// サンプル列
    pub(crate) samples: Vec<ReadFmp4Sample>,
}

/// fMP4 のファイルを要求された範囲ごとに demuxer へ渡す
fn feed_fmp4(demuxer: &mut Fmp4FileDemuxer, bytes: &[u8]) {
    while let Some(required) = demuxer.required_input() {
        let start = required.position as usize;
        let end = required
            .size
            .map(|size| start.saturating_add(size))
            .unwrap_or(bytes.len())
            .min(bytes.len());
        demuxer.handle_input(Input {
            position: required.position,
            data: bytes.get(start..end).unwrap_or(&[]),
        });
    }
}

/// 録画した fMP4 を `Fmp4FileDemuxer` で読み戻す
pub(crate) fn read_fmp4_file(path: &std::path::Path) -> ReadFmp4File {
    let bytes = std::fs::read(path).expect("録画した fMP4 を読めること");
    let mut demuxer = Fmp4FileDemuxer::new();
    feed_fmp4(&mut demuxer, &bytes);
    let tracks = demuxer
        .tracks()
        .expect("fMP4 のトラックを読めること")
        .iter()
        .map(|track| track.kind)
        .collect::<Vec<_>>();
    let pssh_boxes = demuxer.pssh_boxes().to_vec();
    let mut samples = Vec::new();
    loop {
        match demuxer.next_sample() {
            Ok(Some(sample)) => {
                let start = sample.data_offset as usize;
                let end = start
                    .checked_add(sample.data_size)
                    .expect("sample の範囲が usize に収まること");
                samples.push(ReadFmp4Sample {
                    kind: sample.track.kind,
                    timestamp: sample.timestamp,
                    duration: sample.duration,
                    data: bytes
                        .get(start..end)
                        .expect("sample の範囲がファイル内にあること")
                        .to_vec(),
                    encryption_info: sample.encryption_info.clone(),
                    sample_entry: sample.sample_entry.cloned(),
                });
            }
            Ok(None) => break,
            Err(DemuxError::InputRequired(_)) => feed_fmp4(&mut demuxer, &bytes),
            Err(e) => panic!("録画した fMP4 を demux できること: {e}"),
        }
    }
    ReadFmp4File {
        pssh_boxes,
        tracks,
        samples,
    }
}

/// 1 chunk = 1 sample の fMP4 を組み立て、(init segment, chunk ごとの bytes) を返す
///
/// `chunks` の各要素は (キーフレームか, sample のデータ) である。init segment は
/// `Fmp4SegmentMuxer` が sample entry から組み立てた本物である。
pub(crate) fn build_init_and_chunks(chunks: &[(bool, &[u8])]) -> (Vec<u8>, Vec<Vec<u8>>) {
    build_init_and_chunks_with_entry(&vp8_sample_entry(), chunks)
}

/// 指定の sample entry で fMP4 を組み立てる
pub(crate) fn build_init_and_chunks_with_entry(
    entry: &SampleEntry,
    chunks: &[(bool, &[u8])],
) -> (Vec<u8>, Vec<Vec<u8>>) {
    build_init_and_chunks_with_kind(TrackKind::Video, entry, chunks)
}

/// 指定の track 種別と sample entry で fMP4 を組み立てる
pub(crate) fn build_init_and_chunks_with_kind(
    kind: TrackKind,
    entry: &SampleEntry,
    chunks: &[(bool, &[u8])],
) -> (Vec<u8>, Vec<Vec<u8>>) {
    build_init_and_chunks_with_muxer(
        Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること"),
        kind,
        entry,
        chunks,
    )
}

/// 指定の muxer と sample entry で fMP4 を組み立てる
pub(crate) fn build_init_and_chunks_with_muxer(
    mut muxer: Fmp4SegmentMuxer,
    kind: TrackKind,
    entry: &SampleEntry,
    chunks: &[(bool, &[u8])],
) -> (Vec<u8>, Vec<Vec<u8>>) {
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut media = Vec::new();
    let mut chunk_bytes = Vec::new();
    for (index, (keyframe, data)) in chunks.iter().enumerate() {
        let sample = Sample {
            track_kind: kind,
            sample_entry: (index == 0).then(|| entry.clone()),
            keyframe: *keyframe,
            timescale,
            duration: SAMPLE_DURATION,
            composition_time_offset: None,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: None,
        };
        let moof = muxer
            .create_media_segment_metadata(&[sample])
            .expect("メディアセグメントを組み立てられること");
        let start = media.len();
        media.extend_from_slice(&moof);
        media.extend_from_slice(data);
        chunk_bytes.push(media[start..].to_vec());
    }
    let init = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    (init, chunk_bytes)
}

/// 1 chunk に複数 sample を持つ fMP4 を組み立てる
///
/// 戻り値は (init segment, chunk ごとの bytes) である。`chunks` の 1 要素が 1 chunk
/// (moof + mdat) であり、その中の (キーフレームか, sample のデータ) が 1 つの moof の
/// trun に並ぶ。cmaf の 1 Object に複数の sample が載る場合を再現するために使う。
pub(crate) fn build_init_and_multi_sample_chunks(
    kind: TrackKind,
    entry: &SampleEntry,
    chunks: &[&[(bool, &[u8])]],
) -> (Vec<u8>, Vec<Vec<u8>>) {
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
    let mut media = Vec::new();
    let mut chunk_bytes = Vec::new();
    let mut first_sample = true;
    for chunk in chunks {
        let mut samples = Vec::new();
        // `Fmp4SegmentMuxer` は同じ呼び出しの sample が mdat payload の中で連続することを
        // 要求するため、data_offset を累積で渡す
        let mut data_offset = 0u64;
        for (keyframe, data) in *chunk {
            samples.push(Sample {
                track_kind: kind,
                sample_entry: first_sample.then(|| entry.clone()),
                keyframe: *keyframe,
                timescale,
                duration: SAMPLE_DURATION,
                composition_time_offset: None,
                data_offset,
                data_size: data.len(),
                encryption_info: None,
            });
            data_offset += data.len() as u64;
            first_sample = false;
        }
        let moof = muxer
            .create_media_segment_metadata(&samples)
            .expect("複数 sample のメディアセグメントを組み立てられること");
        let start = media.len();
        media.extend_from_slice(&moof);
        for (_, data) in *chunk {
            media.extend_from_slice(data);
        }
        chunk_bytes.push(media[start..].to_vec());
    }
    let init = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    (init, chunk_bytes)
}

/// 指定の composition time offset を持つ sample で 1 chunk を組み立てる
///
/// 戻り値は (init segment, chunk の bytes) である。B フレーム (0 でない composition
/// time offset) を cmaf の Object に載せる場合を再現するために使う。
pub(crate) fn build_init_and_chunk_with_composition_offset(
    kind: TrackKind,
    entry: &SampleEntry,
    keyframe: bool,
    data: &[u8],
    composition_time_offset: Option<i64>,
) -> (Vec<u8>, Vec<u8>) {
    let timescale = NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること");
    let mut muxer = Fmp4SegmentMuxer::new().expect("fMP4 muxer を作成できること");
    let moof = muxer
        .create_media_segment_metadata(&[Sample {
            track_kind: kind,
            sample_entry: Some(entry.clone()),
            keyframe,
            timescale,
            duration: SAMPLE_DURATION,
            composition_time_offset,
            data_offset: 0,
            data_size: data.len(),
            encryption_info: None,
        }])
        .expect("composition time offset 付きのメディアセグメントを組み立てられること");
    let init = muxer
        .init_segment_bytes()
        .expect("初期化セグメントを組み立てられること");
    let mut chunk = moof;
    chunk.extend_from_slice(data);
    (init, chunk)
}

/// トップレベルの box を走査し、先頭の moof の範囲を返す
pub(crate) fn moof_range(chunk: &[u8]) -> std::ops::Range<usize> {
    let offset = find_moof_offset(chunk).expect("chunk に moof があること");
    let (header, _) = BoxHeader::decode(&chunk[offset..]).expect("moof の box header を読めること");
    let size = usize::try_from(header.box_size.get()).expect("moof のサイズが usize に収まること");
    offset..offset + size
}

/// chunk の moof を書き換える
///
/// `edit` は decode した moof を変更する。cmaf の検証 (traf の track_ID) に反する入力を
/// 組み立てるために使う。
pub(crate) fn rewrite_chunk_moof(chunk: &[u8], edit: impl FnOnce(&mut MoofBox)) -> Vec<u8> {
    let range = moof_range(chunk);
    let (mut moof, _) = MoofBox::decode(&chunk[range.clone()]).expect("moof をデコードできること");
    edit(&mut moof);
    let mut rewritten = chunk[..range.start].to_vec();
    rewritten.extend(moof.encode_to_vec().expect("moof をエンコードできること"));
    rewritten.extend_from_slice(&chunk[range.end..]);
    rewritten
}

/// テストで使う `free` box を作る
///
/// demuxer が moof の前に読み飛ばす box の代表として使う。
pub(crate) fn free_box() -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&8u32.to_be_bytes());
    bytes.extend_from_slice(b"free");
    bytes
}

/// テストで使う live capture の `prft` box を作る
///
/// ISO/IEC 14496-12:2022 §8.16.5: size + 'prft' + version/flags + reference_track_ID +
/// ntp_timestamp + media_time の 32 バイトである。media_time は track の timescale 単位で
/// あり、live capture では Unix epoch マイクロ秒である。moq-codec の組み立てを使い、
/// 送信側と受信側で同じ構造の box を確かめる。
pub(crate) fn capture_prft_box(track_id: u32, media_time_us: u64) -> Vec<u8> {
    moq_codec::prft::ProducerReferenceTime::for_live_capture(track_id, media_time_us)
        .expect("live capture の prft を組み立てられること")
        .encode()
        .to_vec()
}

/// テストで使う live capture の `prft` box を、NTP の時刻と media_time を別々に指定して作る
///
/// live capture の track では media_time と ntp_timestamp が同じ時刻になるが、テストでは
/// 任意の track で media_time と NTP の時刻の対応を確かめるために別々に指定する。
pub(crate) fn capture_prft_box_with(track_id: u32, ntp_us: i64, media_time: u64) -> Vec<u8> {
    ProducerReferenceTime {
        flags: prft::LIVE_CAPTURE_FLAGS,
        reference_track_id: track_id,
        ntp_timestamp: prft::unix_us_to_ntp_timestamp(ntp_us),
        media_time,
    }
    .encode()
    .to_vec()
}

/// テストで使う `prft` box を作る (media_time は 0)
///
/// demuxer が moof の前の prft を読み飛ばすことと、分割が prft を次の組に含めることを
/// 確かめるために使う。
pub(crate) fn prft_box(track_id: u32) -> Vec<u8> {
    capture_prft_box(track_id, 0)
}

/// テスト用: cmaf の Object の分割結果から sample 列を平らに取り出す
pub(crate) fn cmaf_samples(outcome: CmafObjectOutcome) -> Vec<LocmafSample> {
    match outcome {
        CmafObjectOutcome::Segments(segments) => segments
            .into_iter()
            .flat_map(|segment| segment.samples)
            .collect(),
        other => panic!("cmaf の Object から sample を取り出せること: {other:?}"),
    }
}

/// テストで使う LOCMAF の track を作る
pub(crate) fn build_track(chunks: &[(bool, &[u8])]) -> (CmafTrack, Vec<Vec<u8>>) {
    let (init, chunk_bytes) = build_init_and_chunks(chunks);
    let track = decode_cmaf_init_segment(&init, TrackRole::Video, TEST_CODEC)
        .expect("テスト用の LOCMAF track を組み立てられること");
    (track, chunk_bytes)
}

/// 壊れた Object を破棄して状態を捨て、次の full header から再開すること
///
/// draft-einarsson-moq-locmaf-02 §3: Object を復号できなかった場合は、その group の
/// 参照状態を捨てる。捨てた後の delta header は適用してはならない。
#[test]
fn a_broken_object_drops_the_reference_state() {
    let chunks: [(bool, &[u8]); 3] = [(true, b"keyframe"), (false, b"delta"), (false, b"delta2")];
    let (track, _) = build_track(&chunks);
    let payloads = locmaf_payloads(&track, &chunks, &[]);
    let mut receiver = LocmafGroupReceiver::new(std::sync::Arc::new(track));

    let first = receiver.accept_object(0, &payloads[0]);
    assert!(
        matches!(first, LocmafObjectOutcome::Samples(_)),
        "full header の Object から sample を取り出せること"
    );
    let second = receiver.accept_object(1, &payloads[1]);
    assert!(
        matches!(second, LocmafObjectOutcome::Samples(_)),
        "delta header の Object から sample を取り出せること"
    );

    // 壊れた Object は破棄され、参照状態が捨てられる
    let broken = receiver.accept_object(2, b"not a locmaf object");
    assert!(
        matches!(broken, LocmafObjectOutcome::Dropped),
        "復号できない Object は破棄すること: {broken:?}"
    );
    // 参照状態を捨てた後の delta header は適用しない
    let delta_after_reset = receiver.accept_object(3, &payloads[2]);
    assert!(
        matches!(delta_after_reset, LocmafObjectOutcome::Dropped),
        "参照状態を捨てた後の delta header は破棄すること: {delta_after_reset:?}"
    );
}

/// 対応外の記録が 1 回だけ成功すること
///
/// 対応外になった track の警告は 1 回だけ出し、以降の Object は読み捨てる。
#[test]
fn unsupported_track_is_marked_once() {
    let unsupported = LocmafUnsupportedTrack::new();
    assert!(!unsupported.is_marked(), "最初は記録されていないこと");
    assert!(unsupported.mark(), "最初の記録は成功すること");
    assert!(!unsupported.mark(), "2 回目以降の記録は失敗すること");
    assert!(unsupported.is_marked(), "記録済みであること");
}

/// テストで使う LOCMAF Object の payload 列を作る
///
/// 先頭を full header、以降を delta header にする。`composition_time_offsets` を渡すと
/// 各 chunk の composition time offset を指定できる (長さが足りない分は 0)。
pub(crate) fn locmaf_payloads(
    track: &CmafTrack,
    chunks: &[(bool, &[u8])],
    composition_time_offsets: &[i32],
) -> Vec<Vec<u8>> {
    let mut state = LocmafGroupState::new(track.track_defaults.clone());
    let mut payloads = Vec::new();
    for (index, (keyframe, data)) in chunks.iter().enumerate() {
        let chunk = LocmafChunk {
            sample_count: 1,
            base_media_decode_time: u64::from(SAMPLE_DURATION) * index as u64,
            sequence_number: index as u32,
            sample_description_index: track.track_defaults.trex.default_sample_description_index,
            sample_durations: vec![SAMPLE_DURATION],
            sample_sizes: vec![u32::try_from(data.len()).expect("sample size が u32 に収まること")],
            // ISO/IEC 14496-12 の sample_is_non_sync_sample (bit 16) を立てる
            sample_flags: vec![if *keyframe { 0 } else { 0x0001_0000 }],
            composition_time_offsets: vec![
                composition_time_offsets.get(index).copied().unwrap_or(0),
            ],
            cenc: None,
            gen_boxes: Vec::new(),
            mdat_payload: data.to_vec().into(),
        };
        let object = if index == 0 {
            state
                .encode_full(&chunk)
                .expect("full header を組み立てられること")
        } else {
            match state.encode_delta(&chunk) {
                Ok(object) => object,
                Err(_) => state
                    .encode_full(&chunk)
                    .expect("full header を組み立てられること"),
            }
        };
        payloads.push(object.encode().expect("LOCMAF Object を encode できること"));
    }
    payloads
}

/// LOCMAF の rawBoxes Object の payload を作る
pub(crate) fn raw_boxes_payload(chunk: &[u8]) -> Vec<u8> {
    LocmafObject::new_raw_boxes(chunk.to_vec())
        .expect("rawBoxes Object を組み立てられること")
        .encode()
        .expect("rawBoxes Object を encode できること")
}

/// 任意の DTS を持つ full header の LOCMAF Object を作る
pub(crate) fn full_object_payload(
    track: &CmafTrack,
    data: &[u8],
    base_media_decode_time: u64,
    composition_time_offset: i32,
) -> Vec<u8> {
    let mut state = LocmafGroupState::new(track.track_defaults.clone());
    let chunk = LocmafChunk {
        sample_count: 1,
        base_media_decode_time,
        sequence_number: 0,
        sample_description_index: track.track_defaults.trex.default_sample_description_index,
        sample_durations: vec![SAMPLE_DURATION],
        sample_sizes: vec![u32::try_from(data.len()).expect("sample size が u32 に収まること")],
        sample_flags: vec![0],
        composition_time_offsets: vec![composition_time_offset],
        cenc: None,
        gen_boxes: Vec::new(),
        mdat_payload: data.to_vec().into(),
    };
    state
        .encode_full(&chunk)
        .expect("full header を組み立てられること")
        .encode()
        .expect("LOCMAF Object を encode できること")
}

/// init segment の moov を書き換えた init segment を作る
pub(crate) fn rewrite_moov(init: &[u8], edit: impl FnOnce(&mut MoovBox)) -> Vec<u8> {
    let range = find_moov_range(init).expect("init segment に moov があること");
    let (mut moov, _) = MoovBox::decode(&init[range.clone()]).expect("moov をデコードできること");
    edit(&mut moov);
    let mut rewritten = init[..range.start].to_vec();
    rewritten.extend(moov.encode_to_vec().expect("moov をエンコードできること"));
    rewritten
}

/// elst を持つ init segment を組み立てる muxer を作る
pub(crate) fn muxer_with_edit_list() -> Fmp4SegmentMuxer {
    Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        video_track: TrackMetadata {
            edit_list: Some(EditList {
                movie_timescale: NonZeroU32::new(1_000).expect("movie_timescale は非ゼロ"),
                media_timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロ"),
                elst_box: shiguredo_mp4::boxes::ElstBox {
                    entries: vec![shiguredo_mp4::boxes::ElstEntry {
                        edit_duration: 0,
                        media_time: 0,
                        media_rate: FixedPointNumber::new(1, 0),
                    }],
                },
            }),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("編集リスト付きの muxer を作成できること")
}
