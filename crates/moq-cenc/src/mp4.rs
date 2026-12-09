//! 平文の sample entry を CENC の `encv` / `enca` に置き換える

use shiguredo_mp4::boxes::{
    EncaBox, EncvBox, FrmaBox, PsshBox, SampleEntry, SchiBox, SchmBox, SinfBox, TencBox, UnknownBox,
};
use shiguredo_mp4::{Decode, Encode};

use crate::cenc::TrackEncryption;
use crate::error::{Error, Result};

/// ClearKey の system ID
///
/// draft-ietf-moq-cmsf-01 §4.1.1.4.1 Table 4 / §4.3 の Common System ID である。
const CLEARKEY_SYSTEM_ID: [u8; 16] = [
    0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb, 0x4b,
];

/// ClearKey の `pssh` を組み立てる
///
/// draft-ietf-moq-cmsf-01 §4.3: version 1、Common System ID、KID リストを持つ。`data` は
/// 空にする。
pub fn clear_key_pssh(kid: [u8; 16]) -> PsshBox {
    PsshBox {
        version: 1,
        system_id: CLEARKEY_SYSTEM_ID,
        kids: vec![kid],
        data: Vec::new(),
    }
}

/// `tenc` を組み立てる
fn tenc_box(track: &TrackEncryption) -> Result<TencBox> {
    if !matches!(track.per_sample_iv_size, 8 | 16) {
        return Err(Error::InvalidIvSize(usize::from(track.per_sample_iv_size)));
    }
    Ok(TencBox {
        default_is_protected: 1,
        default_per_sample_iv_size: track.per_sample_iv_size,
        default_kid: track.kid,
        default_constant_iv: None,
        default_crypt_byte_block: None,
        default_skip_byte_block: None,
    })
}

/// 平文の sample entry を `encv` / `enca` に置き換える
///
/// codec 設定ボックス (`avcC` / `hvcC` / `vpcC` / `av1C` / `dOps` / `esds`) は、保護される
/// 前の sample entry の 4CC を `frma` に残したうえで、`unknown_boxes` に移す。
///
/// # Errors
///
/// 既に保護された sample entry、対応していない sample entry、またはボックスの encode に
/// 失敗した場合にエラーになる。
pub fn protect_sample_entry(entry: &SampleEntry, track: &TrackEncryption) -> Result<SampleEntry> {
    let tenc = tenc_box(track)?;
    match entry {
        SampleEntry::Avc1(entry) => Ok(SampleEntry::Encv(EncvBox {
            visual: entry.visual.clone(),
            sinf_box: sinf_box(*b"avc1", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.avcc_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Hev1(entry) => Ok(SampleEntry::Encv(EncvBox {
            visual: entry.visual.clone(),
            sinf_box: sinf_box(*b"hev1", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.hvcc_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Hvc1(entry) => Ok(SampleEntry::Encv(EncvBox {
            visual: entry.visual.clone(),
            sinf_box: sinf_box(*b"hvc1", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.hvcc_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Vp08(entry) => Ok(SampleEntry::Encv(EncvBox {
            visual: entry.visual.clone(),
            sinf_box: sinf_box(*b"vp08", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.vpcc_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Vp09(entry) => Ok(SampleEntry::Encv(EncvBox {
            visual: entry.visual.clone(),
            sinf_box: sinf_box(*b"vp09", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.vpcc_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Av01(entry) => Ok(SampleEntry::Encv(EncvBox {
            visual: entry.visual.clone(),
            sinf_box: sinf_box(*b"av01", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.av1c_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Opus(entry) => Ok(SampleEntry::Enca(EncaBox {
            audio: entry.audio.clone(),
            sinf_box: sinf_box(*b"Opus", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.dops_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Mp4a(entry) => Ok(SampleEntry::Enca(EncaBox {
            audio: entry.audio.clone(),
            sinf_box: sinf_box(*b"mp4a", &tenc),
            unknown_boxes: codec_unknown_boxes(&entry.esds_box, &entry.unknown_boxes)?,
        })),
        SampleEntry::Encv(_) => Err(Error::UnsupportedSampleEntry(
            "encv is already protected".to_string(),
        )),
        SampleEntry::Enca(_) => Err(Error::UnsupportedSampleEntry(
            "enca is already protected".to_string(),
        )),
        other => Err(Error::UnsupportedSampleEntry(
            sample_entry_name(other).to_string(),
        )),
    }
}

/// `sinf` を組み立てる
fn sinf_box(frma: [u8; 4], tenc: &TencBox) -> SinfBox {
    SinfBox {
        frma_box: FrmaBox { data_format: frma },
        schm_box: Some(SchmBox {
            scheme_type: *b"cenc",
            scheme_version: 0x0001_0000,
            scheme_uri: None,
        }),
        schi_box: Some(SchiBox {
            tenc_box: Some(tenc.clone()),
            unknown_boxes: Vec::new(),
        }),
        unknown_boxes: Vec::new(),
    }
}

/// codec 設定ボックスと元の未知 box をまとめる
fn codec_unknown_boxes<T: Encode>(
    codec_config: &T,
    original: &[UnknownBox],
) -> Result<Vec<UnknownBox>> {
    let bytes = codec_config.encode_to_vec()?;
    // encode_to_vec は 1 ボックス分のバイト列を返すため、decode は全バイトを消費する。
    // 消費バイト数が入力長と一致しない場合は、encode と decode の不整合としてエラーにする。
    let (codec_box, consumed) = UnknownBox::decode(&bytes)?;
    if consumed != bytes.len() {
        return Err(shiguredo_mp4::Error::with_reason(
            shiguredo_mp4::ErrorKind::InvalidData,
            format!(
                "the codec configuration box consumed {consumed} of {} bytes",
                bytes.len()
            ),
        )
        .into());
    }
    let mut boxes = Vec::new();
    boxes.push(codec_box);
    boxes.extend(original.iter().cloned());
    Ok(boxes)
}

/// sample entry の種類名を返す
fn sample_entry_name(entry: &SampleEntry) -> &'static str {
    match entry {
        SampleEntry::Avc1(_) => "avc1",
        SampleEntry::Hev1(_) => "hev1",
        SampleEntry::Hvc1(_) => "hvc1",
        SampleEntry::Vp08(_) => "vp08",
        SampleEntry::Vp09(_) => "vp09",
        SampleEntry::Av01(_) => "av01",
        SampleEntry::Opus(_) => "Opus",
        SampleEntry::Mp4a(_) => "mp4a",
        SampleEntry::Flac(_) => "fLaC",
        SampleEntry::Stpp(_) => "stpp",
        SampleEntry::Wvtt(_) => "wvtt",
        SampleEntry::Tx3g(_) => "tx3g",
        SampleEntry::Encv(_) => "encv",
        SampleEntry::Enca(_) => "enca",
        SampleEntry::Unknown(_) => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use shiguredo_mp4::BoxType;
    use shiguredo_mp4::bitstream::aac::{
        Mp4aSampleEntryConfig, build_mp4a_box, parse_audio_specific_config,
    };
    use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};
    use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};
    use shiguredo_mp4::bitstream::h265::{
        H265ConstantFrameRate, H265SampleEntryConfig, build_hev1_box, build_hvc1_box,
    };
    use shiguredo_mp4::bitstream::opus::{OpusSampleEntryConfig, build_opus_box};
    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};
    use shiguredo_mp4::bitstream::vp9::{Vp9SampleEntryConfig, build_vp09_box, parse_frame_header};
    use shiguredo_mp4::boxes::{Av1cBox, DopsBox, EsdsBox, HvccBox, SampleEntry, VpccBox};
    use shiguredo_mp4::descriptors::EsDescriptor;

    use super::*;

    const TEST_KID: [u8; 16] = [0x12; 16];

    const H264_SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00,
        0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];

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

    /// 320x240 の VP9 キーフレーム
    const VP9_KEYFRAME: &[u8] = &[
        0x82, 0x49, 0x83, 0x42, 0x00, 0x13, 0xF0, 0x0E, 0xF6, 0x00, 0x38, 0x24, 0x1C, 0x18, 0x8A,
        0x00, 0x00, 0x50, 0x61, 0xF6, 0x30, 0x00, 0x00, 0x67, 0x08, 0xBA, 0x12, 0x77, 0x71, 0x6A,
        0x6E, 0xBB, 0x7D, 0x35, 0xCA, 0x73, 0x80,
    ];

    /// shiguredo_mp4 のテストデータの AV1 config OBUs (Sequence Header OBU)
    const AV1_CONFIG_OBUS: &[u8] = &[
        0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
    ];

    /// 48 kHz モノラルの AAC-LC の AudioSpecificConfig
    const AAC_LC_48K_MONO_ASC: &[u8] = &[0x11, 0x88];

    /// テスト用の H.264 の sample entry を作る
    fn avc1_entry() -> SampleEntry {
        SampleEntry::Avc1(
            build_avc1_box(
                &[H264_SPS.to_vec()],
                &[H264_PPS.to_vec()],
                &H264SampleEntryConfig {
                    length_size: LengthSize::from_length_size_minus_one(3)
                        .expect("4 バイトの長さプレフィックスであること"),
                },
            )
            .expect("H.264 の sample entry を作れること"),
        )
    }

    /// テスト用の Opus の sample entry を作る
    fn opus_entry() -> SampleEntry {
        SampleEntry::Opus(build_opus_box(&OpusSampleEntryConfig {
            channel_count: shiguredo_mp4::bitstream::opus::ChannelCount::Mono,
            pre_skip: 312,
            input_sample_rate: 48_000,
            output_gain: 0,
        }))
    }

    /// テスト用の H.265 の sample entry 設定を作る
    fn h265_config() -> H265SampleEntryConfig {
        H265SampleEntryConfig {
            length_size: LengthSize::from_length_size_minus_one(3)
                .expect("4 バイトの長さプレフィックスであること"),
            avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
            constant_frame_rate: H265ConstantFrameRate::Unknown,
        }
    }

    /// テスト用の hev1 の sample entry を作る
    fn hev1_entry() -> SampleEntry {
        SampleEntry::Hev1(
            build_hev1_box(
                &[H265_VPS.to_vec()],
                &[H265_SPS.to_vec()],
                &[H265_PPS.to_vec()],
                &h265_config(),
            )
            .expect("hev1 の sample entry を作れること"),
        )
    }

    /// テスト用の hvc1 の sample entry を作る
    fn hvc1_entry() -> SampleEntry {
        SampleEntry::Hvc1(
            build_hvc1_box(
                &[H265_VPS.to_vec()],
                &[H265_SPS.to_vec()],
                &[H265_PPS.to_vec()],
                &h265_config(),
            )
            .expect("hvc1 の sample entry を作れること"),
        )
    }

    /// テスト用の vp08 の sample entry を作る
    fn vp08_entry() -> SampleEntry {
        SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
            video_full_range_flag: false,
            colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
            transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
            matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
            width: 320,
            height: 240,
        }))
    }

    /// テスト用の vp09 の sample entry を作る
    fn vp09_entry() -> SampleEntry {
        let header = parse_frame_header(VP9_KEYFRAME).expect("VP9 のキーフレームを解析できること");
        SampleEntry::Vp09(
            build_vp09_box(
                &header,
                &Vp9SampleEntryConfig {
                    level: Vp9SampleEntryConfig::LEVEL_UNDEFINED,
                    colour_primaries: Vp9SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
                    transfer_characteristics:
                        Vp9SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
                    matrix_coefficients: Vp9SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
                    width: 320,
                    height: 240,
                },
            )
            .expect("vp09 の sample entry を作れること"),
        )
    }

    /// テスト用の av01 の sample entry を作る
    fn av01_entry() -> SampleEntry {
        SampleEntry::Av01(
            build_av01_box_from_config_obus(
                AV1_CONFIG_OBUS,
                &Av1SampleEntryConfig {
                    initial_presentation_delay_minus_one: None,
                },
            )
            .expect("av01 の sample entry を作れること"),
        )
    }

    /// テスト用の mp4a の sample entry を作る
    fn mp4a_entry() -> SampleEntry {
        let asc = parse_audio_specific_config(AAC_LC_48K_MONO_ASC)
            .expect("AAC-LC の AudioSpecificConfig を解析できること");
        SampleEntry::Mp4a(
            build_mp4a_box(
                &asc,
                &Mp4aSampleEntryConfig {
                    es_id: EsDescriptor::MIN_ES_ID,
                    buffer_size_db: 0,
                    max_bitrate: 128_000,
                    avg_bitrate: 128_000,
                },
            )
            .expect("mp4a の sample entry を作れること"),
        )
    }

    /// テスト用の track 暗号化を作る
    fn track() -> TrackEncryption {
        TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること")
    }

    /// 保護後の sample entry が指定の `frma` と codec 設定 box を持つことを確かめる
    fn assert_protected_sample_entry(entry: &SampleEntry, frma: [u8; 4], codec_box: BoxType) {
        let protected =
            protect_sample_entry(entry, &track()).expect("sample entry を保護できること");
        let (sinf_box, unknown_boxes) = match &protected {
            SampleEntry::Encv(entry) => (&entry.sinf_box, &entry.unknown_boxes),
            SampleEntry::Enca(entry) => (&entry.sinf_box, &entry.unknown_boxes),
            _ => panic!("encv または enca になること"),
        };
        assert_eq!(
            sinf_box.frma_box.data_format, frma,
            "frma が保護前の 4CC であること"
        );
        assert!(
            unknown_boxes
                .iter()
                .any(|unknown| unknown.box_type == codec_box),
            "codec 設定 box が unknown_boxes に移ること"
        );
    }

    /// H.264 の sample entry を encv に変換できること
    #[test]
    fn protects_avc1_sample_entry() {
        let protected =
            protect_sample_entry(&avc1_entry(), &track()).expect("avc1 を保護できること");
        let SampleEntry::Encv(ref entry) = protected else {
            panic!("encv になること");
        };
        assert_eq!(
            entry.sinf_box.frma_box.data_format, *b"avc1",
            "frma が avc1 であること"
        );
        let schm = entry.sinf_box.schm_box.as_ref().expect("schm を持つこと");
        assert_eq!(schm.scheme_type, *b"cenc", "scheme が cenc であること");
        let tenc = entry
            .sinf_box
            .schi_box
            .as_ref()
            .and_then(|schi| schi.tenc_box.as_ref())
            .expect("tenc を持つこと");
        assert_eq!(tenc.default_kid, TEST_KID, "KID が一致すること");
        assert_eq!(
            tenc.default_per_sample_iv_size, 8,
            "IV が 8 バイトであること"
        );
        assert!(
            entry
                .unknown_boxes
                .iter()
                .any(|unknown| unknown.box_type == shiguredo_mp4::BoxType::Normal(*b"avcC")),
            "avcC が unknown_boxes に移ること"
        );

        // 保護した sample entry を encode / decode できること
        let bytes = protected
            .encode_to_vec()
            .expect("encv を encode できること");
        let (decoded, _) = SampleEntry::decode(&bytes).expect("encv を decode できること");
        assert!(
            matches!(decoded, SampleEntry::Encv(_)),
            "decode 後も encv であること"
        );
    }

    /// Opus の sample entry を enca に変換できること
    #[test]
    fn protects_opus_sample_entry() {
        let protected =
            protect_sample_entry(&opus_entry(), &track()).expect("Opus を保護できること");
        let SampleEntry::Enca(entry) = protected else {
            panic!("enca になること");
        };
        assert_eq!(
            entry.sinf_box.frma_box.data_format, *b"Opus",
            "frma が Opus であること"
        );
        assert!(
            entry
                .unknown_boxes
                .iter()
                .any(|unknown| unknown.box_type == DopsBox::TYPE),
            "dOps が unknown_boxes に移ること"
        );
    }

    /// H.265 の hev1 の sample entry を encv に変換できること
    #[test]
    fn protects_hev1_sample_entry() {
        assert_protected_sample_entry(&hev1_entry(), *b"hev1", HvccBox::TYPE);
    }

    /// H.265 の hvc1 の sample entry を encv に変換できること
    #[test]
    fn protects_hvc1_sample_entry() {
        assert_protected_sample_entry(&hvc1_entry(), *b"hvc1", HvccBox::TYPE);
    }

    /// VP8 の vp08 の sample entry を encv に変換できること
    #[test]
    fn protects_vp08_sample_entry() {
        assert_protected_sample_entry(&vp08_entry(), *b"vp08", VpccBox::TYPE);
    }

    /// VP9 の vp09 の sample entry を encv に変換できること
    #[test]
    fn protects_vp09_sample_entry() {
        assert_protected_sample_entry(&vp09_entry(), *b"vp09", VpccBox::TYPE);
    }

    /// AV1 の av01 の sample entry を encv に変換できること
    #[test]
    fn protects_av01_sample_entry() {
        assert_protected_sample_entry(&av01_entry(), *b"av01", Av1cBox::TYPE);
    }

    /// AAC の mp4a の sample entry を enca に変換できること
    #[test]
    fn protects_mp4a_sample_entry() {
        assert_protected_sample_entry(&mp4a_entry(), *b"mp4a", EsdsBox::TYPE);
    }

    /// 既に保護された sample entry を再度保護しようとするとエラーになること
    #[test]
    fn rejects_already_protected_sample_entry() {
        let protected =
            protect_sample_entry(&avc1_entry(), &track()).expect("avc1 を保護できること");
        let error = protect_sample_entry(&protected, &track())
            .expect_err("既に保護された sample entry を拒否すること");
        assert!(
            format!("{error}").contains("already protected"),
            "既に保護されている旨のエラーであること: {error}"
        );
    }

    /// ClearKey の pssh が version 1 で KID を持つこと
    #[test]
    fn builds_clear_key_pssh() {
        let pssh = clear_key_pssh(TEST_KID);
        assert_eq!(pssh.version, 1, "version 1 であること");
        assert_eq!(
            pssh.system_id, CLEARKEY_SYSTEM_ID,
            "system ID が一致すること"
        );
        assert_eq!(pssh.kids, vec![TEST_KID], "KID リストを持つこと");
        assert!(pssh.data.is_empty(), "data が空であること");
    }

    /// tenc の IV サイズが不正な場合にエラーになること
    #[test]
    fn rejects_invalid_tenc_iv_size() {
        let track = TrackEncryption {
            kid: TEST_KID,
            per_sample_iv_size: 4,
        };
        let error = tenc_box(&track).expect_err("4 バイトの IV を拒否すること");
        assert!(
            format!("{error}").contains("IV size"),
            "IV サイズのエラーであること: {error}"
        );
    }
}
