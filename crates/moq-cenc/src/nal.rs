//! H.264 / H.265 の NAL から subsample map を組み立てる

use shiguredo_mp4::boxes::Subsample;

use crate::error::{Error, Result};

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
                // ITU-T H.264 Table 7-1: 1 = non-IDR slice, 2..=4 = data partition,
                // 5 = IDR slice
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
/// 返す [`Subsample`] の clear + protected の合計は、必ず `sample.len()` と一致する。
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
    let mut result = Vec::new();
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
            if let Some(count) = nal_len.checked_sub(clear_in_nal) {
                push_subsample(&mut result, clear, count)?;
            }
        } else {
            // 非 VCL は NAL 全体 (長さプレフィックスを含む) を clear にする
            push_clear(&mut result, length_size + nal_len)?;
        }
        offset = nal_end;
    }
    Ok(result)
}

/// clear と protected の組を 1 つ追加する
fn push_subsample(subsamples: &mut Vec<Subsample>, clear: usize, protected: usize) -> Result<()> {
    if protected == 0 {
        return push_clear(subsamples, clear);
    }
    let clear = u16::try_from(clear).map_err(|_| {
        Error::InvalidNal("NAL clear range exceeds the u16 subsample field".to_string())
    })?;
    let protected = u32::try_from(protected).map_err(|_| {
        Error::InvalidNal("NAL protected range exceeds the u32 subsample field".to_string())
    })?;
    subsamples.push(Subsample {
        bytes_of_clear_data: clear,
        bytes_of_protected_data: protected,
    });
    Ok(())
}

/// clear だけの範囲を追加する
///
/// 直前の subsample が clear だけならマージする。u16 を超える範囲は分割し、
/// CENC の subsample 1 件の clear の上限に収める。
fn push_clear(subsamples: &mut Vec<Subsample>, mut remaining: usize) -> Result<()> {
    while remaining > 0 {
        let chunk = remaining.min(usize::from(u16::MAX));
        let chunk_u16 = u16::try_from(chunk).expect("chunk is at most u16::MAX");
        if let Some(last) = subsamples.last_mut()
            && last.bytes_of_protected_data == 0
        {
            let combined = u32::from(last.bytes_of_clear_data) + u32::from(chunk_u16);
            if combined <= u32::from(u16::MAX) {
                last.bytes_of_clear_data =
                    u16::try_from(combined).expect("combined is at most u16::MAX");
                remaining -= chunk;
                continue;
            }
        }
        subsamples.push(Subsample {
            bytes_of_clear_data: chunk_u16,
            bytes_of_protected_data: 0,
        });
        remaining -= chunk;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 バイト長の NAL を連結する
    fn h264_sample(nalus: &[&[u8]]) -> Vec<u8> {
        let mut sample = Vec::new();
        for nalu in nalus {
            let len = u32::try_from(nalu.len()).expect("NAL length fits in u32");
            sample.extend_from_slice(&len.to_be_bytes());
            sample.extend_from_slice(nalu);
        }
        sample
    }

    /// H.264 の非 VCL と VCL を正しく分けること
    ///
    /// SPS は全体 clear、IDR は長さプレフィックス + 32 バイト clear、SEI は全体 clear に
    /// なる。clear + protected の合計はサンプルサイズと一致する。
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
                    bytes_of_clear_data: 8,
                    bytes_of_protected_data: 0,
                },
                Subsample {
                    bytes_of_clear_data: 36,
                    bytes_of_protected_data: 18,
                },
                Subsample {
                    bytes_of_clear_data: 14,
                    bytes_of_protected_data: 0,
                },
            ],
            "SPS / IDR / SEI の clear と protected が期待どおりであること"
        );
        let total: usize = subsamples
            .iter()
            .map(|subsample| {
                usize::from(subsample.bytes_of_clear_data)
                    + usize::try_from(subsample.bytes_of_protected_data).expect("u32 fits usize")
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
            vec![
                Subsample {
                    bytes_of_clear_data: 8,
                    bytes_of_protected_data: 0,
                },
                Subsample {
                    bytes_of_clear_data: 36,
                    bytes_of_protected_data: 18,
                },
            ],
            "VPS と IDR の clear と protected が期待どおりであること"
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
