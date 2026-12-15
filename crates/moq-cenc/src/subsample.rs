//! subsample map の組み立て
//!
//! ISO/IEC 23001-7 の `senc` / `saiz` が持つ subsample 構造では、`BytesOfClearData` が
//! u16、`BytesOfProtectedData` が u32 である。codec ごとの解析結果をこの型に積むことで、
//! フィールド幅の扱いと clear のマージを 1 箇所に閉じ込める。

use shiguredo_mp4::boxes::Subsample;

use crate::error::{Error, Result};

/// AES のブロック長
///
/// CENC の subsample は AES のブロック境界に揃える。AV1 と VP9 の binding が要求する
/// 保護区間の整列にもこの値を使う。
pub(crate) const AES_BLOCK_SIZE: usize = 16;

/// subsample map を組み立てる
///
/// clear だけの範囲は直前の subsample に畳み、u16 を超える clear は複数の subsample へ
/// 分割する。
#[derive(Debug, Default)]
pub(crate) struct SubsampleBuilder {
    /// 確定した subsample
    subsamples: Vec<Subsample>,
    /// 次に確定する clear の累積。常に u16::MAX 以下である
    accumulated_clear: usize,
}

impl SubsampleBuilder {
    /// 状態を作る
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// clear の範囲を積む
    ///
    /// `BytesOfClearData` は u16 であるため、上限を超えた分は `BytesOfProtectedData` が
    /// 0 の subsample として確定する。
    pub(crate) fn add_clear(&mut self, clear: usize) {
        // 合計は `finish` でサンプル長と照合するため、溢れても検出はできる。ただし
        // 32 ビット環境で黙って wrap しないよう、飽和させておく
        self.accumulated_clear = self.accumulated_clear.saturating_add(clear);
        while self.accumulated_clear > usize::from(u16::MAX) {
            let chunk = u16::MAX;
            self.subsamples.push(Subsample {
                bytes_of_clear_data: chunk,
                bytes_of_protected_data: 0,
            });
            self.accumulated_clear -= usize::from(chunk);
        }
    }

    /// protected の範囲を積む
    ///
    /// 積んだ clear を手前に置いた 1 つの subsample として確定する。`protected` が 0 の
    /// 場合は何もせず、clear は次の subsample へ持ち越す。
    ///
    /// # Errors
    ///
    /// `protected` が u32 を超える場合にエラーになる。
    pub(crate) fn add_protected(&mut self, protected: usize) -> Result<()> {
        if protected == 0 {
            return Ok(());
        }
        let clear =
            u16::try_from(self.accumulated_clear).expect("accumulated_clear is at most u16::MAX");
        let protected =
            u32::try_from(protected).map_err(|_| Error::ProtectedSizeTooLarge(protected))?;
        self.subsamples.push(Subsample {
            bytes_of_clear_data: clear,
            bytes_of_protected_data: protected,
        });
        self.accumulated_clear = 0;
        Ok(())
    }

    /// 残りの clear を確定し、合計が `sample_len` と一致することを確かめる
    ///
    /// # Errors
    ///
    /// subsample の clear + protected の合計が `sample_len` と一致しない場合にエラーになる。
    /// codec の解析結果がサンプルの範囲を覆っていないことを意味する。
    pub(crate) fn finish(mut self, sample_len: usize) -> Result<Vec<Subsample>> {
        if self.accumulated_clear > 0 {
            let clear = u16::try_from(self.accumulated_clear)
                .expect("accumulated_clear is at most u16::MAX");
            self.subsamples.push(Subsample {
                bytes_of_clear_data: clear,
                bytes_of_protected_data: 0,
            });
            self.accumulated_clear = 0;
        }
        let mut total = 0usize;
        for subsample in &self.subsamples {
            let clear = usize::from(subsample.bytes_of_clear_data);
            let protected = usize::try_from(subsample.bytes_of_protected_data)
                .map_err(|_| Error::SubsampleRangeOverflow)?;
            total = total
                .checked_add(clear)
                .and_then(|value| value.checked_add(protected))
                .ok_or(Error::SubsampleRangeOverflow)?;
        }
        if total != sample_len {
            return Err(Error::InvalidSubsamples {
                expected: sample_len,
                actual: total,
            });
        }
        Ok(self.subsamples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// clear と protected を積んだ順に確定すること
    #[test]
    fn keeps_the_order_of_clear_and_protected() {
        let mut builder = SubsampleBuilder::new();
        builder.add_clear(4);
        builder.add_protected(16).expect("protected を積めること");
        builder.add_clear(8);
        let subsamples = builder.finish(28).expect("合計が一致すること");
        assert_eq!(
            subsamples,
            vec![
                Subsample {
                    bytes_of_clear_data: 4,
                    bytes_of_protected_data: 16,
                },
                Subsample {
                    bytes_of_clear_data: 8,
                    bytes_of_protected_data: 0,
                },
            ]
        );
    }

    /// 連続する clear を 1 つの subsample にまとめること
    #[test]
    fn merges_consecutive_clear_ranges() {
        let mut builder = SubsampleBuilder::new();
        builder.add_clear(3);
        builder.add_clear(5);
        builder.add_clear(0);
        let subsamples = builder.finish(8).expect("合計が一致すること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 8,
                bytes_of_protected_data: 0,
            }]
        );
    }

    /// protected が 0 のときは subsample を作らないこと
    #[test]
    fn ignores_zero_length_protected_ranges() {
        let mut builder = SubsampleBuilder::new();
        builder.add_clear(2);
        builder.add_protected(0).expect("0 は受け付けること");
        builder.add_clear(6);
        let subsamples = builder.finish(8).expect("合計が一致すること");
        assert_eq!(
            subsamples,
            vec![Subsample {
                bytes_of_clear_data: 8,
                bytes_of_protected_data: 0,
            }],
            "0 バイトの protected で clear を分断しないこと"
        );
    }

    /// u16 を超える clear を分割すること
    #[test]
    fn splits_clear_ranges_larger_than_u16() {
        let mut builder = SubsampleBuilder::new();
        builder.add_clear(usize::from(u16::MAX) + 3);
        let subsamples = builder
            .finish(usize::from(u16::MAX) + 3)
            .expect("合計が一致すること");
        assert_eq!(
            subsamples,
            vec![
                Subsample {
                    bytes_of_clear_data: u16::MAX,
                    bytes_of_protected_data: 0,
                },
                Subsample {
                    bytes_of_clear_data: 3,
                    bytes_of_protected_data: 0,
                },
            ]
        );
    }

    /// 合計がサンプル長と一致しなければエラーになること
    #[test]
    fn rejects_subsamples_that_do_not_cover_the_sample() {
        let mut builder = SubsampleBuilder::new();
        builder.add_clear(4);
        assert!(
            builder.finish(8).is_err(),
            "サンプルを覆い切らない subsample を拒否すること"
        );
    }

    /// u32 を超える protected の範囲を拒否すること
    ///
    /// `BytesOfProtectedData` は u32 であるため、1 つの subsample が u32 を超える
    /// protected を持つことはできない。
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn rejects_protected_ranges_larger_than_u32() {
        let mut builder = SubsampleBuilder::new();
        let too_large =
            usize::try_from(u32::MAX).expect("u32 は 64 ビットの usize に収まること") + 1;
        let error = builder
            .add_protected(too_large)
            .expect_err("u32 を超える protected を拒否すること");
        assert!(
            format!("{error}").contains("u32"),
            "protected の範囲のエラーであること: {error}"
        );
    }
}
