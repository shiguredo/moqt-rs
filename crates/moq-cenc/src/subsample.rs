//! subsample map の組み立て
//!
//! `senc` / `saiz` に載せる subsample の列は、`BytesOfClearData` が u16、
//! `BytesOfProtectedData` が u32 である (ISO/IEC 23001-7:2023 8.1.2)。codec ごとの
//! 解析結果をこの型に積むことで、フィールド幅の扱いと clear のマージを 1 箇所に閉じ込める。

use shiguredo_mp4::boxes::Subsample;

use crate::error::{Error, Result};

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
        self.accumulated_clear += clear;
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
        let protected = u32::try_from(protected).map_err(|_| Error::InvalidSubsamples {
            expected: protected,
            actual: usize::try_from(u32::MAX).unwrap_or(usize::MAX),
        })?;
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
        let total: usize = self
            .subsamples
            .iter()
            .map(|subsample| {
                usize::from(subsample.bytes_of_clear_data)
                    + usize::try_from(subsample.bytes_of_protected_data).unwrap_or(usize::MAX)
            })
            .sum();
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
}
