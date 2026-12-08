//! 平文の sample entry を CENC の `encv` / `enca` に置き換える

use shiguredo_mp4::boxes::{
    EncaBox, EncvBox, FrmaBox, PsshBox, SampleEntry, SchiBox, SchmBox, SinfBox, TencBox, UnknownBox,
};
use shiguredo_mp4::{Decode, Encode};

use crate::cenc::{ProtectionScheme, TrackEncryption};
use crate::error::{Error, Result};

/// ClearKey の system ID
///
/// draft-ietf-moq-cmsf-01 §4.1.1.4.1 Table 4 / §4.3 の Common System ID である。
pub const CLEARKEY_SYSTEM_ID: [u8; 16] = [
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
pub fn tenc_box(track: &TrackEncryption) -> Result<TencBox> {
    if track.scheme != ProtectionScheme::Cenc {
        return Err(Error::UnsupportedScheme(track.scheme.as_str()));
    }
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
    let (codec_box, _) = UnknownBox::decode(&bytes)?;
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
    use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};
    use shiguredo_mp4::bitstream::opus::{OpusSampleEntryConfig, build_opus_box};
    use shiguredo_mp4::boxes::{DopsBox, SampleEntry};

    use super::*;

    const TEST_KID: [u8; 16] = [0x12; 16];

    const H264_SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00,
        0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
    ];

    const H264_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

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

    /// テスト用の track 暗号化を作る
    fn track() -> TrackEncryption {
        TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること")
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
            scheme: ProtectionScheme::Cenc,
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
