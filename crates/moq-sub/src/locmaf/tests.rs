//! locmaf の単体テスト

use super::*;

/// decode time のマイクロ秒換算が桁あふれしないこと
///
/// live capture の tfdt は Unix epoch マイクロ秒であり、timescale 1,000,000 では
/// u64 の乗算が桁あふれする。
#[test]
fn decode_time_conversion_does_not_overflow() {
    assert_eq!(
        decode_time_us(1_800_000_000_000_000, 1_000_000),
        1_800_000_000_000_000
    );
    assert_eq!(decode_time_us(90_000, 90_000), 1_000_000);
    assert_eq!(decode_time_us(3_000, 90_000), 33_333);
    assert_eq!(decode_time_us(0, 90_000), 0);
    assert_eq!(decode_time_us(u64::MAX, 1), i64::MAX);
    assert_eq!(decode_time_us(1, 0), i64::MAX);
}
