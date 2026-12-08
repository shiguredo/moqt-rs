//! ビット単位の読み出し
//!
//! AV1 と VP9 の uncompressed header はビット単位の可変長フィールドを持つため、
//! バイト単位ではなくビット位置を保ったまま読む reader を使う。
//!
//! 位置はビット数で保持する。`bit_position()` を 8 で割った値が現在のバイト位置であり、
//! 8 の倍数でない場合はバイト境界の途中を指す。

use crate::error::{Error, Result};

/// ビット単位の読み出し
#[derive(Debug, Clone)]
pub(crate) struct BitReader<'a> {
    /// 読み出し対象
    input: &'a [u8],
    /// 先頭からのビット位置
    bit_position: usize,
}

impl<'a> BitReader<'a> {
    /// 入力の先頭から読む reader を作る
    pub(crate) fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            bit_position: 0,
        }
    }

    /// 残りのビット数を返す
    pub(crate) fn remaining_bits(&self) -> usize {
        self.input
            .len()
            .saturating_mul(8)
            .saturating_sub(self.bit_position)
    }

    /// 1 ビットを読む
    pub(crate) fn read_bit(&mut self) -> Result<u8> {
        self.read_bits(1).map(|value| value as u8)
    }

    /// `bits` ビットを読む
    ///
    /// `bits` は 32 以下であること。32 ビットを超える欄は [`Self::read_bits_u64`] を使う。
    pub(crate) fn read_bits(&mut self, bits: u32) -> Result<u32> {
        if bits > 32 {
            return Err(Error::InvalidBitstream(format!(
                "cannot read {bits} bits into a u32"
            )));
        }
        let value = self.read_bits_u64(bits)?;
        Ok(value as u32)
    }

    /// `bits` ビットを `u64` として読む
    pub(crate) fn read_bits_u64(&mut self, bits: u32) -> Result<u64> {
        if bits > 64 {
            return Err(Error::InvalidBitstream(format!(
                "cannot read {bits} bits into a u64"
            )));
        }
        let mut value = 0u64;
        let mut remaining = bits;
        while remaining > 0 {
            if self.bit_position >= self.input.len().saturating_mul(8) {
                return Err(Error::InvalidBitstream(
                    "the bitstream is truncated".to_string(),
                ));
            }
            let byte = self.input[self.bit_position / 8];
            let offset = self.bit_position % 8;
            let available = 8 - offset;
            let take = available.min(remaining as usize);
            let shifted = u32::from(byte) >> (available - take);
            let mask = if take >= 64 {
                u64::MAX
            } else {
                (1u64 << take) - 1
            };
            value = (value << take) | (u64::from(shifted) & mask);
            self.bit_position += take;
            remaining -= take as u32;
        }
        Ok(value)
    }

    /// `bits` ビットを読み飛ばす
    pub(crate) fn skip_bits(&mut self, bits: usize) -> Result<()> {
        if self.remaining_bits() < bits {
            return Err(Error::InvalidBitstream(
                "the bitstream is truncated".to_string(),
            ));
        }
        self.bit_position += bits;
        Ok(())
    }

    /// 現在のビット位置を返す
    pub(crate) fn position(&self) -> usize {
        self.bit_position
    }

    /// バイト境界まで 0 で埋まっていることを確かめて読み飛ばす
    ///
    /// AV1 §5.3.10 (byte_alignment) は 0 ビットによる詰めを要求する。
    pub(crate) fn check_byte_alignment(&mut self) -> Result<()> {
        let remainder = self.bit_position % 8;
        if remainder == 0 {
            return Ok(());
        }
        let bits = 8 - remainder;
        let value = self.read_bits(bits as u32)?;
        if value != 0 {
            return Err(Error::InvalidBitstream(
                "the byte alignment padding is not zero".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// バイト境界をまたぐ読み出しができること
    #[test]
    fn reads_bits_across_byte_boundaries() {
        let mut reader = BitReader::new(&[0b1010_1100, 0b0011_0101]);
        assert_eq!(reader.read_bits(3).expect("3 ビット読めること"), 0b101);
        assert_eq!(reader.read_bits(7).expect("7 ビット読めること"), 0b011_0000);
        assert_eq!(reader.read_bits(6).expect("6 ビット読めること"), 0b110_101);
        assert_eq!(reader.position(), 16, "末尾まで読むこと");
        assert_eq!(reader.remaining_bits(), 0, "残りが無いこと");
    }

    /// 入力の末尾を超えて読むとエラーになること
    #[test]
    fn rejects_reads_past_the_end() {
        let mut reader = BitReader::new(&[0xff]);
        assert_eq!(reader.read_bits(8).expect("8 ビット読めること"), 0xff);
        let error = reader
            .read_bits(1)
            .expect_err("末尾を超える読み出しを拒否すること");
        assert!(
            format!("{error}").contains("truncated"),
            "打ち切りのエラーであること: {error}"
        );
    }

    /// バイト境界への詰めが 0 であることを検査すること
    #[test]
    fn checks_byte_alignment_padding() {
        // 3 ビット読んだ後の 5 ビットが 0 なら通る
        let mut reader = BitReader::new(&[0b1010_0000]);
        assert_eq!(reader.read_bits(3).expect("3 ビット読めること"), 0b101);
        reader
            .check_byte_alignment()
            .expect("0 埋めの詰めを受け付けること");
        assert_eq!(reader.position(), 8, "バイト境界へ進むこと");

        // 詰めに 1 が立っていればエラー
        let mut reader = BitReader::new(&[0b1010_0001]);
        assert_eq!(reader.read_bits(3).expect("3 ビット読めること"), 0b101);
        assert!(
            reader.check_byte_alignment().is_err(),
            "0 でない詰めを拒否すること"
        );
    }

    /// 32 ビットを超える欄を u64 で読めること
    #[test]
    fn reads_wide_fields_into_u64() {
        let mut reader = BitReader::new(&[0x01, 0x02, 0x03, 0x04, 0x05]);
        assert_eq!(
            reader.read_bits_u64(40).expect("40 ビット読めること"),
            0x01_02_03_04_05,
            "40 ビットの値をそのまま返すこと"
        );
    }
}
