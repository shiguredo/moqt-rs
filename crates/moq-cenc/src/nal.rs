//! H.264 / H.265 の NAL から subsample map を組み立てる

use shiguredo_mp4::boxes::Subsample;

use crate::error::{Error, Result};
use crate::subsample::SubsampleBuilder;

/// NAL 構造の映像コーデック
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalCodec {
    /// H.264 / AVC
    H264,
    /// H.265 / HEVC
    H265,
}

impl NalCodec {
    /// NAL ヘッダのバイト数を返す
    fn header_len(self) -> usize {
        match self {
            Self::H264 => 1,
            Self::H265 => 2,
        }
    }

    /// NAL ヘッダが VCL (スライス) かどうかを返す
    fn is_vcl(self, header: &[u8]) -> bool {
        match self {
            Self::H264 => {
                // ITU-T H.264 Table 7-1: 1 が非 IDR スライス、2..=4 がデータパーティション、
                // 5 が IDR スライス
                matches!(header[0] & 0x1f, 1..=5)
            }
            Self::H265 => {
                // ITU-T H.265 Table 7-1: 0..=31 が VCL NAL
                ((header[0] >> 1) & 0x3f) <= 31
            }
        }
    }
}

/// スライス NAL の先頭で clear にするバイト数
///
/// NAL ヘッダとスライスヘッダを clear に収めるための固定値である。Apple の SAMPLE-AES と
/// 同じ考え方で、スライスヘッダの終端を厳密には解析しない。
const VCL_CLEAR_PREFIX: usize = 32;

/// 1 サンプル分の subsample map を組み立てる
///
/// `length_size` は `avcC` / `hvcC` の `lengthSizeMinusOne + 1` である。
/// 返す [`Subsample`] の clear + protected の合計は、必ず `sample.len()` と一致する。空の
/// サンプルは空の subsample map を返す。空の subsample map は
/// [`crate::cenc::encrypt_sample`] ではサンプル全体を 1 つの保護区間として扱う契約だが、
/// 空のサンプルには保護するバイトが無いため結果は同じになる。
///
/// # Errors
///
/// 長さプレフィックスのサイズが 1..=4 でない、NAL の長さが入力の残りを超える、
/// NAL ヘッダが短い場合にエラーになる。
pub fn subsamples(sample: &[u8], length_size: u8, codec: NalCodec) -> Result<Vec<Subsample>> {
    let length_size = usize::from(length_size);
    if !(1..=4).contains(&length_size) {
        return Err(Error::InvalidNal(format!(
            "NAL length size must be 1..=4, got {length_size}"
        )));
    }
    let header_len = codec.header_len();
    let mut builder = SubsampleBuilder::new();
    let mut offset = 0usize;
    while offset < sample.len() {
        let prefix = sample
            .get(offset..offset + length_size)
            .ok_or_else(|| Error::InvalidNal("truncated NAL length prefix".to_string()))?;
        let mut nal_len = 0usize;
        for byte in prefix {
            nal_len = (nal_len << 8) | usize::from(*byte);
        }
        if nal_len == 0 {
            return Err(Error::InvalidNal("NAL unit has zero length".to_string()));
        }
        if nal_len < header_len {
            return Err(Error::InvalidNal(format!(
                "NAL unit is shorter than its {header_len}-byte header"
            )));
        }
        let nal_start = offset + length_size;
        let nal_end = nal_start
            .checked_add(nal_len)
            .ok_or_else(|| Error::InvalidNal("NAL length overflows usize".to_string()))?;
        if nal_end > sample.len() {
            return Err(Error::InvalidNal(
                "NAL length exceeds the sample size".to_string(),
            ));
        }
        let header = &sample[nal_start..nal_start + header_len];
        if codec.is_vcl(header) {
            let clear_in_nal = VCL_CLEAR_PREFIX.min(nal_len);
            let clear = length_size + clear_in_nal;
            builder.add_clear(clear);
            // clear_in_nal は nal_len 以下であるため、引く値は常に 0 以上になる
            builder.add_protected(nal_len - clear_in_nal)?;
        } else {
            // 非 VCL は NAL 全体 (長さプレフィックスを含む) を clear にする
            builder.add_clear(length_size + nal_len);
        }
        offset = nal_end;
    }
    builder.finish(sample.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 バイト長の NAL を連結する
    fn h264_sample(nalus: &[&[u8]]) -> Vec<u8> {
        let mut sample = Vec::new();
        for nalu in nalus {
            let len = u32::try_from(nalu.len()).expect("NAL 長が u32 に収まること");
            sample.extend_from_slice(&len.to_be_bytes());
            sample.extend_from_slice(nalu);
        }
        sample
    }

    /// H.264 の非 VCL と VCL を正しく分けること
    ///
    /// SPS は全体 clear、IDR は長さプレフィックス + 32 バイト clear、SEI は全体 clear に
    /// なる。SPS と IDR の clear は連続するため 1 つの subsample にまとまる。
    /// clear + protected の合計はサンプルサイズと一致する。
    #[test]
    fn builds_h264_subsamples() {
        let sps = [0x67u8, 0x64, 0x00, 0x1e];
        let idr = {
            let mut nalu = vec![0x65];
            nalu.extend((0..49).map(|index| index as u8));
            nalu
        };
        let sei = [0x06u8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09];
        let sample = h264_sample(&[&sps, &idr, &sei]);
        let subsamples =
            subsamples(&sample, 4, NalCodec::H264).expect("H.264 の subsample を作れること");
        assert_eq!(
            subsamples,
            vec![
                Subsample {
                    bytes_of_clear_data: 44,
                    bytes_of_protected_data: 18,
                },
                Subsample {
                    bytes_of_clear_data: 14,
                    bytes_of_protected_data: 0,
                },
            ],
            "SPS と IDR の clear がまとまり、SEI の clear が末尾に残ること"
        );
        let total: usize = subsamples
            .iter()
            .map(|subsample| {
                usize::from(subsample.bytes_of_clear_data)
                    + usize::try_from(subsample.bytes_of_protected_data)
                        .expect("u32 が usize に収まること")
            })
            .sum();
        assert_eq!(total, sample.len(), "合計がサンプルサイズと一致すること");
    }

    /// H.265 の 2 バイトの NAL ヘッダを扱えること
    #[test]
    fn builds_h265_subsamples() {
        let vps = [0x40u8, 0x01, 0x02, 0x03];
        let idr = {
            let mut nalu = vec![0x26, 0x01];
            nalu.extend((0..48).map(|index| index as u8));
            nalu
        };
        let sample = h264_sample(&[&vps, &idr]);
        let subsamples =
            subsamples(&sample, 4, NalCodec::H265).expect("H.265 の subsample を作れること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 44,
                bytes_of_protected_data: 18,
            }],
            "VPS と IDR の clear がまとまり protected が続くこと"
        );
    }

    /// 短い VCL NAL では protected が 0 になり、clear だけになること
    #[test]
    fn short_vcl_nalu_is_clear_only() {
        let idr = [0x65u8, 0x01, 0x02];
        let sample = h264_sample(&[&idr]);
        let subsamples =
            subsamples(&sample, 4, NalCodec::H264).expect("短い NAL の subsample を作れること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 7,
                bytes_of_protected_data: 0,
            }],
            "長さプレフィックスと NAL 全体が clear になること"
        );
    }

    /// 連続する非 VCL NAL の clear を 1 つの subsample にまとめること
    ///
    /// SPS と PPS が連続するサンプルでは、どちらも NAL 全体が clear になるため、
    /// [SubsampleBuilder] が 2 つの clear を 1 つの subsample に畳む。
    #[test]
    fn merges_consecutive_non_vcl_nalus() {
        let sps = [0x67u8, 0x64, 0x00, 0x1e];
        let pps = [0x68u8, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
        let sample = h264_sample(&[&sps, &pps]);
        let subsamples =
            subsamples(&sample, 4, NalCodec::H264).expect("SPS と PPS の subsample を作れること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 18,
                bytes_of_protected_data: 0,
            }],
            "連続する SPS と PPS の clear が 1 つの subsample にまとまること"
        );
        assert_eq!(sample.len(), 18, "サンプル長が clear の合計と一致すること");
    }

    /// NAL の長さがサンプルを超える場合にエラーになること
    #[test]
    fn rejects_truncated_nalu() {
        let sample = [0x00u8, 0x00, 0x00, 0x10, 0x65, 0x01];
        let error =
            subsamples(&sample, 4, NalCodec::H264).expect_err("長さが足りない NAL を拒否すること");
        assert!(
            format!("{error}").contains("exceeds"),
            "NAL の長さのエラーであること: {error}"
        );
    }

    /// 長さプレフィックスのサイズが不正な場合にエラーになること
    #[test]
    fn rejects_invalid_length_size() {
        let error = subsamples(&[], 0, NalCodec::H264)
            .expect_err("長さプレフィックスのサイズ 0 を拒否すること");
        assert!(
            format!("{error}").contains("length size"),
            "長さプレフィックスのエラーであること: {error}"
        );
    }

    /// u16 を超える clear 範囲を分割すること
    #[test]
    fn splits_large_clear_ranges() {
        let sei_len = 70_000usize;
        let mut nalu = vec![0x06u8];
        nalu.extend(std::iter::repeat_n(0u8, sei_len - 1));
        let sample = h264_sample(&[&nalu]);
        let subsamples =
            subsamples(&sample, 4, NalCodec::H264).expect("大きな SEI の subsample を作れること");
        let total: usize = subsamples
            .iter()
            .map(|subsample| usize::from(subsample.bytes_of_clear_data))
            .sum();
        assert_eq!(total, sample.len(), "分割しても合計が一致すること");
        assert!(
            subsamples
                .iter()
                .all(|subsample| subsample.bytes_of_protected_data == 0),
            "非 VCL はすべて clear であること"
        );
    }
}
