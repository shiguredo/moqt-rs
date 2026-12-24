//! ライブ入力から LOCMAF の chunk を組み立てる
//!
//! エンコード済みの 1 サンプルを 1 つの [`LocmafChunk`] にする。映像は 1 フレーム =
//! 1 Object、音声は 1 フレーム = 1 Object とし、Group の境界は呼び出し側が決める。
//! 暗号化は呼び出し側が `moq-cenc` で行い、このモジュールは `mdat_payload` と
//! [`LocmafCenc`] を chunk に載せるだけである。
//!
//! draft-einarsson-moq-locmaf-02 §7 / §15 を参照する。

use bytes::Bytes;
use shiguredo_moqt::locmaf::{LocmafCenc, LocmafChunk, LocmafSubsampleMap};
use shiguredo_mp4::boxes::Subsample;

use crate::cmaf_packaging;
use crate::error::{Error, Result};

/// 1 Object = 1 sample の LOCMAF chunk を組み立てる writer
///
/// `sequence_number` は track ごとに 1 から増やす。
pub(crate) struct LocmafWriter {
    /// 次に書く `mfhd.sequence_number`
    sequence_number: u32,
}

impl LocmafWriter {
    /// sequence_number を 0 から始める writer を作る
    pub(crate) fn new() -> Self {
        Self { sequence_number: 0 }
    }

    /// 1 sample 分の chunk を組み立てる
    ///
    /// 暗号化する場合は暗号化済みのサンプルを渡し、平文の場合はそのまま渡す。
    /// 受け取った `payload` はそのまま `mdat_payload` として所有権を受け取る。
    /// 呼び出し側は複製せずに渡せる。`cenc` は保護する場合だけ渡す。
    ///
    /// # Errors
    ///
    /// payload が `u32` に収まらない、または sequence_number が枯渇した場合にエラーになる。
    pub(crate) fn write(
        &mut self,
        payload: impl Into<Bytes>,
        duration: u32,
        keyframe: bool,
        timestamp: u64,
        cenc: Option<LocmafCenc>,
    ) -> Result<LocmafChunk> {
        let payload = payload.into();
        let size = u32::try_from(payload.len())
            .map_err(|_| Error::Other("the LOCMAF sample payload is too large".to_string()))?;
        self.sequence_number = self
            .sequence_number
            .checked_add(1)
            .ok_or_else(|| Error::Other("the LOCMAF sequence number is exhausted".to_string()))?;
        Ok(LocmafChunk {
            sample_count: 1,
            base_media_decode_time: timestamp,
            sequence_number: self.sequence_number,
            sample_description_index: 1,
            sample_durations: vec![duration],
            sample_sizes: vec![size],
            sample_flags: vec![cmaf_packaging::sample_flags(keyframe).get()],
            composition_time_offsets: vec![0],
            cenc,
            gen_boxes: Vec::new(),
            mdat_payload: payload,
        })
    }
}

/// 1 sample 分の [`LocmafCenc`] を組み立てる
///
/// `subsamples` が空なら full-sample 暗号化として `subsample_map` を `None` にする。
///
/// 呼び出し元は次の制約を満たすこと。
///
/// - `iv` を空にせず、長さ (`per_sample_iv_size`) を `tenc.default_per_sample_iv_size` と
///   一致させる。ライブ LOCMAF は [`crate::pipeline`] の
///   `LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE` (8 バイト) で固定する
/// - subsample の clear と protected の合計をサンプルサイズと一致させる。この検査は暗号化を
///   行う `moq-cenc` の `encrypt_sample` が行うため、ここでは行わない
///
/// # Errors
///
/// subsample の数が `saiz` の上限を超える場合にエラーになる。
pub(crate) fn build_cenc(iv: &[u8], subsamples: &[Subsample]) -> Result<LocmafCenc> {
    let per_sample_iv_size = u8::try_from(iv.len())
        .map_err(|_| Error::Other("the LOCMAF per-sample IV is too large".to_string()))?;
    let subsample_map = if subsamples.is_empty() {
        None
    } else {
        let count = u16::try_from(subsamples.len())
            .map_err(|_| Error::Other("the LOCMAF sample has too many subsamples".to_string()))?;
        // saiz v0 の aux_size は 8 bit である。IV と subsample 数 (2 バイト) と
        // subsample 1 件あたり 6 バイトが 255 バイトを超えないことを確かめる
        let aux_size = usize::from(per_sample_iv_size) + 2 + usize::from(count) * 6;
        if aux_size > 255 {
            return Err(Error::Other(format!(
                "the LOCMAF saiz auxiliary information is {aux_size} bytes; the limit is 255"
            )));
        }
        let mut bytes_of_clear_data = Vec::new();
        let mut bytes_of_protected_data = Vec::new();
        for subsample in subsamples {
            bytes_of_clear_data.push(subsample.bytes_of_clear_data);
            bytes_of_protected_data.push(subsample.bytes_of_protected_data);
        }
        Some(LocmafSubsampleMap {
            counts: vec![count],
            bytes_of_clear_data,
            bytes_of_protected_data,
        })
    };
    Ok(LocmafCenc {
        per_sample_iv_size,
        initialization_vectors: iv.to_vec(),
        subsample_map,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 sample の chunk を組み立てられること
    #[test]
    fn writes_one_sample_chunk() {
        let mut writer = LocmafWriter::new();
        let chunk = writer
            .write(b"payload".to_vec(), 3_000, true, 90_000, None)
            .expect("LOCMAF chunk を組み立てられること");
        assert_eq!(chunk.sample_count, 1, "sample 数が 1 であること");
        assert_eq!(
            chunk.base_media_decode_time, 90_000,
            "BMDT が timestamp であること"
        );
        assert_eq!(chunk.sequence_number, 1, "sequence_number が 1 であること");
        assert_eq!(
            chunk.sample_description_index, 1,
            "sample entry が 1 であること"
        );
        assert_eq!(chunk.sample_durations, vec![3_000], "duration が入ること");
        assert_eq!(chunk.sample_sizes, vec![7], "sample size が入ること");
        assert_eq!(
            chunk.sample_flags,
            vec![cmaf_packaging::sample_flags(true).get()],
            "sample flag が keyframe の値であること"
        );
        assert_eq!(
            chunk.composition_time_offsets,
            vec![0],
            "cts が 0 であること"
        );
        assert_eq!(
            &chunk.mdat_payload[..],
            b"payload".as_slice(),
            "payload が入ること"
        );
    }

    /// sequence_number が増えること
    #[test]
    fn increments_sequence_number() {
        let mut writer = LocmafWriter::new();
        let first = writer
            .write(b"a".to_vec(), 1, false, 0, None)
            .expect("1 つ目の chunk を組み立てられること");
        let second = writer
            .write(b"b".to_vec(), 1, false, 1, None)
            .expect("2 つ目の chunk を組み立てられること");
        assert_eq!(first.sequence_number, 1);
        assert_eq!(second.sequence_number, 2);
    }

    /// 受け取った `Bytes` をコピーせずに `mdat_payload` へ移すこと
    #[test]
    fn write_moves_bytes_payload() {
        let mut writer = LocmafWriter::new();
        let payload = Bytes::from_static(b"payload");
        let ptr = payload.as_ptr();
        let chunk = writer
            .write(payload, 3_000, true, 90_000, None)
            .expect("LOCMAF chunk を組み立てられること");
        assert_eq!(
            chunk.mdat_payload.as_ptr(),
            ptr,
            "Bytes の割り当てをコピーせずに mdat_payload へ移すこと"
        );
    }

    /// full-sample の cenc を組み立てられること
    #[test]
    fn builds_full_sample_cenc() {
        let cenc = build_cenc(&[0x11; 8], &[]).expect("full-sample の cenc を組み立てられること");
        assert_eq!(cenc.per_sample_iv_size, 8, "IV が 8 バイトであること");
        assert_eq!(cenc.initialization_vectors, vec![0x11; 8], "IV が入ること");
        assert!(cenc.subsample_map.is_none(), "subsample map を持たないこと");
    }

    /// subsample の cenc を組み立てられること
    #[test]
    fn builds_subsample_cenc() {
        let subsamples = [
            Subsample {
                bytes_of_clear_data: 4,
                bytes_of_protected_data: 8,
            },
            Subsample {
                bytes_of_clear_data: 2,
                bytes_of_protected_data: 6,
            },
        ];
        let cenc =
            build_cenc(&[0x22; 8], &subsamples).expect("subsample の cenc を組み立てられること");
        let map = cenc.subsample_map.expect("subsample map を持つこと");
        assert_eq!(map.counts, vec![2], "subsample 数が 2 であること");
        assert_eq!(
            map.bytes_of_clear_data,
            vec![4, 2],
            "clear の並びが入ること"
        );
        assert_eq!(
            map.bytes_of_protected_data,
            vec![8, 6],
            "protected の並びが入ること"
        );
    }

    /// subsample が多すぎる場合にエラーになること
    #[test]
    fn rejects_too_many_subsamples() {
        let subsamples = vec![
            Subsample {
                bytes_of_clear_data: 1,
                bytes_of_protected_data: 1,
            };
            42
        ];
        let error = build_cenc(&[0x33; 8], &subsamples)
            .expect_err("saiz の上限を超える subsample を拒否すること");
        assert!(
            format!("{error}").contains("saiz"),
            "saiz の上限のエラーであること: {error}"
        );
    }
}
