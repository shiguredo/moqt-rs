//! Producer Reference Time Box (`prft`) の組み立てと解析
//!
//! ISO/IEC 14496-12:2022 §8.16.5 (Producer reference time box) の `prft` を扱う。
//! moq-codec は `shiguredo_mp4` に依存しないため、box header (size と type) を含む完全な
//! バイト列を自前で組み立て・解析する。moq-pub は組み立てたバイト列を CMAF chunk の moof の
//! 前に置き、moq-sub は分割した prft の box のバイト列をそのまま解析に渡す。
//!
//! 本実装の cmaf は track の timescale が 1,000,000 の Unix epoch マイクロ秒を
//! media time に使うため、media_time が 32 bit に収まらない。組み立ては version 1
//! (media_time が 64 bit) だけを行い、解析は version 0 と 1 の両方を受け付ける
//! (§8.16.5.2)。
//!
//! `ntp_timestamp` は RFC 5905 §6 (Data Types) の NTP Timestamp Format である。
//! 32 bit の符号なし秒 (1900-01-01 を原点として 136 年を表す) と 32 bit の小数部からなる。
//! 本実装は閏秒を補正しない (MSF-02 §11.6 の Wallclock time と同じ扱いである)。
//!
//! 仕様は将来の改訂で変更される可能性がある。

use std::num::NonZeroU32;

use crate::error::{Error, Result};

/// live capture の時刻を表す `prft` の flags
///
/// ISO/IEC 14496-12:2022 §8.16.5.3: 8 (media_time と UTC の対応は任意だが一貫する) と
/// 16 (UTC 時刻が撮影体験の実時間と一貫した小さなずれに収まる) のビットである。
/// 同 §8.16.5.1 の "For live-captured media, flags may be set to 24" に従う。
pub const LIVE_CAPTURE_FLAGS: u32 = 24;

/// flags が live capture の時刻を表すか
///
/// ISO/IEC 14496-12:2022 §8.16.5.1 の "For live-captured media, flags may be set to 24" を
/// 満たす値だけを受理する。他の値も本文が意味を定めているが、`ntp_timestamp` が撮影体験の
/// 実時間に揃っているとは限らないため、壁時計の時刻として使わない。
pub fn is_live_capture_flags(flags: u32) -> bool {
    flags == LIVE_CAPTURE_FLAGS
}

/// 1900-01-01 から 1970-01-01 までの秒数
///
/// `(70 × 365 + 17) × 86,400` である。1900 年から 1970 年までの 70 年のうち閏年は 1904 年
/// から 1968 年までの 17 回である。
const NTP_UNIX_EPOCH_OFFSET_SECONDS: i64 = 2_208_988_800;

/// NTP の 1 era の秒数 (2^32)
const NTP_ERA_SECONDS: i128 = 1 << 32;

/// NTP 形式の小数部の分解能 (2^32)
const NTP_FRACTION_SCALE: i128 = 1 << 32;

/// 2 つ目の era (2036-02-07T06:28:16Z) の Unix epoch からの秒数
///
/// 1900-01-01 の 2^32 秒後であり、`2^32 - 2,208,988,800 = 2,085,978,496` である。
const NTP_SECOND_ERA_UNIX_SECONDS: i64 = 2_085_978_496;

/// Unix epoch マイクロ秒を NTP 形式 (RFC 5905 §6) へ変換する
///
/// 秒 = `(unix_us / 1,000,000 + 2,208,988,800) mod 2^32`、
/// 小数部 = `floor((unix_us mod 1,000,000) × 2^32 / 1,000,000)` である。どちらの剰余も
/// 床関数で求めるため、負の時刻 (1968〜1970 年) でも NTP の秒が 1 周する前の値になる。
pub fn unix_us_to_ntp_timestamp(unix_us: i64) -> u64 {
    let seconds = unix_us.div_euclid(1_000_000);
    let micros = unix_us.rem_euclid(1_000_000);
    let ntp_seconds = (i128::from(seconds) + i128::from(NTP_UNIX_EPOCH_OFFSET_SECONDS))
        .rem_euclid(NTP_ERA_SECONDS);
    let fraction = i128::from(micros) * NTP_FRACTION_SCALE / 1_000_000;
    // NTP の秒は 32 bit に収まり、小数部は 0 以上 2^32 未満である
    let ntp_seconds = u32::try_from(ntp_seconds).expect("the NTP seconds fit in 32 bits");
    let fraction = u32::try_from(fraction).expect("the NTP fraction fits in 32 bits");
    (u64::from(ntp_seconds) << 32) | u64::from(fraction)
}

/// NTP 形式 (RFC 5905 §6) の時刻を Unix epoch マイクロ秒へ変換する
///
/// 32 bit の秒の最上位ビットが 1 なら 1900-01-01 起点、0 なら 2036-02-07T06:28:16Z 起点と
/// して読む。32 bit の秒はこの時刻で 1 周するため、これで 1968 年から 2104 年までを表せる。
/// 秒未満は `(小数部 × 1,000,000 + 2^31) >> 32` でマイクロ秒へ四捨五入する。組み立てが
/// 切り捨てであるため、四捨五入にすると秒未満のすべての値で往復が一致する。
pub fn ntp_timestamp_to_unix_us(ntp_timestamp: u64) -> i64 {
    let ntp_seconds = u32::try_from(ntp_timestamp >> 32).expect("the NTP seconds fit in 32 bits");
    let fraction =
        u32::try_from(ntp_timestamp & 0xFFFF_FFFF).expect("the fraction fits in 32 bits");
    let unix_seconds = if ntp_seconds & 0x8000_0000 != 0 {
        // 最上位ビットが 1 なら 1900-01-01 起点である
        i64::from(ntp_seconds) - NTP_UNIX_EPOCH_OFFSET_SECONDS
    } else {
        // 最上位ビットが 0 なら 2036-02-07T06:28:16Z 起点である
        i64::from(ntp_seconds) + NTP_SECOND_ERA_UNIX_SECONDS
    };
    // 四捨五入の結果は 1,000,000 になり得るため、桁を連結せずに秒のマイクロ秒へ加算する
    let micros = (u64::from(fraction) * 1_000_000 + (1u64 << 31)) >> 32;
    let total = i128::from(unix_seconds) * 1_000_000 + i128::from(micros);
    if total > i128::from(i64::MAX) {
        i64::MAX
    } else if total < i128::from(i64::MIN) {
        i64::MIN
    } else {
        i64::try_from(total).expect("the value is within the i64 range")
    }
}

/// Producer Reference Time Box (`prft`) の内容
///
/// ISO/IEC 14496-12:2022 §8.16.5.2 の構文を保持する。完全な box のバイト列は
/// [`Self::encode`] で組み立て、[`Self::decode`] で解析する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProducerReferenceTime {
    /// box の flags
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5.3 の意味を持つ。live capture では
    /// [`LIVE_CAPTURE_FLAGS`] を使う。
    pub flags: u32,
    /// 参照する track の track_ID
    pub reference_track_id: u32,
    /// RFC 5905 §6 の NTP 形式の時刻
    pub ntp_timestamp: u64,
    /// reference track の timescale 単位の media time
    pub media_time: u64,
}

impl ProducerReferenceTime {
    /// live capture の chunk 用の `prft` を組み立てる
    ///
    /// `media_time_us` は reference track の timescale 単位の media time であり、live
    /// capture の track では Unix epoch マイクロ秒である。`ntp_timestamp` は同じ時刻を
    /// NTP 形式にした値であり、送信時の現在時刻ではなく media time から決める。このため、
    /// 同じ chunk をどの経路で送っても prft は同じ値になる。
    ///
    /// # Errors
    ///
    /// `media_time_us` が `i64` に収まらない場合にエラーになる。
    pub fn for_live_capture(reference_track_id: u32, media_time_us: u64) -> Result<Self> {
        let unix_us = i64::try_from(media_time_us).map_err(|_| {
            Error::Other(format!(
                "the prft media_time does not fit in the NTP timestamp range: {media_time_us}"
            ))
        })?;
        Ok(Self {
            flags: LIVE_CAPTURE_FLAGS,
            reference_track_id,
            ntp_timestamp: unix_us_to_ntp_timestamp(unix_us),
            media_time: media_time_us,
        })
    }

    /// box header を含む完全な `prft` のバイト列を組み立てる
    ///
    /// version 1 (media_time が 64 bit) で書く。live capture の media_time は Unix epoch
    /// マイクロ秒 (約 1.8e15) であり 32 bit に収まらないためである
    /// (ISO/IEC 14496-12:2022 §8.16.5.2)。size はヘッダーを含む 32 バイトである。
    pub fn encode(&self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        // ISO/IEC 14496-12:2022 4.2: box header は size (32 bit) と type (4CC)
        bytes[0..4].copy_from_slice(&32u32.to_be_bytes());
        bytes[4..8].copy_from_slice(b"prft");
        // FullBox の version と flags (flags は 24 bit)
        bytes[8] = 1;
        let flags = self.flags & 0x00FF_FFFF;
        bytes[9..12].copy_from_slice(&flags.to_be_bytes()[1..4]);
        bytes[12..16].copy_from_slice(&self.reference_track_id.to_be_bytes());
        bytes[16..24].copy_from_slice(&self.ntp_timestamp.to_be_bytes());
        bytes[24..32].copy_from_slice(&self.media_time.to_be_bytes());
        bytes
    }

    /// box header を含む `prft` のバイト列を解析する
    ///
    /// 戻り値は解析した内容と、消費したバイト数 (box の size) である。version 0 と 1 を
    /// 受け付け、version 0 の 32 bit の media_time は 64 bit へ広げる。
    ///
    /// # Errors
    ///
    /// box type が `prft` でない、size が box header より小さい、入力が size より短い、
    /// version が 0 と 1 以外である、または size がその version の構造と一致しない場合に
    /// エラーになる。flags の値はここでは検証しない ([`is_live_capture_flags`] を使う)。
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < 8 {
            return Err(Error::Other(
                "the prft box is shorter than its box header".to_string(),
            ));
        }
        if &bytes[4..8] != b"prft" {
            return Err(Error::Other(format!(
                "the box type is not prft: {:?}",
                &bytes[4..8]
            )));
        }
        let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let size = usize::try_from(size)
            .map_err(|_| Error::Other("the prft box size exceeds usize::MAX".to_string()))?;
        if size < 12 {
            return Err(Error::Other(
                "the prft box is shorter than its full box header".to_string(),
            ));
        }
        if bytes.len() < size {
            return Err(Error::Other(format!(
                "the prft box is shorter than its size: size={size}, len={}",
                bytes.len()
            )));
        }
        let version = bytes[8];
        let flags = u32::from_be_bytes([0, bytes[9], bytes[10], bytes[11]]);
        let reference_track_id = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let ntp_timestamp = u64::from_be_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]);
        let media_time = match version {
            // ISO/IEC 14496-12:2022 §8.16.5.2: version 0 は media_time が 32 bit であり、
            // box の大きさはヘッダーを含む 28 バイトになる
            0 => {
                if size != 28 {
                    return Err(Error::Other(format!(
                        "a version 0 prft box must be 28 bytes, but its size is {size}"
                    )));
                }
                u64::from(u32::from_be_bytes([
                    bytes[24], bytes[25], bytes[26], bytes[27],
                ]))
            }
            // 同 §8.16.5.2: version 1 は media_time が 64 bit であり、box の大きさは
            // ヘッダーを含む 32 バイトになる
            1 => {
                if size != 32 {
                    return Err(Error::Other(format!(
                        "a version 1 prft box must be 32 bytes, but its size is {size}"
                    )));
                }
                u64::from_be_bytes([
                    bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
                    bytes[31],
                ])
            }
            other => {
                return Err(Error::Other(format!(
                    "unsupported prft box version: {other}"
                )));
            }
        };
        Ok((
            Self {
                flags,
                reference_track_id,
                ntp_timestamp,
                media_time,
            },
            size,
        ))
    }

    /// `prft` の対応を使って sample の表示時刻を壁時計の時刻へ換算する
    ///
    /// `pts` と `media_time` は `timescale` の単位である。式は
    /// `wall_us = ntp_us + (pts - media_time) × 1,000,000 / timescale` である。差は
    /// 符号付きで求め、中間計算は 128 bit で行い、結果は `i64` に飽和させる。除算は床関数
    /// (`div_euclid`) であり、負の差でも 0 方向への切り捨てと丸めの向きが変わらない
    /// (例: 48 kHz の −1 tick は −20.83 µs であり、床関数なら −21 µs になる)。
    pub fn wall_clock_us(&self, pts: u64, timescale: NonZeroU32) -> i64 {
        let ntp_us = ntp_timestamp_to_unix_us(self.ntp_timestamp);
        let delta_us = (i128::from(pts) - i128::from(self.media_time))
            .saturating_mul(1_000_000)
            .div_euclid(i128::from(timescale.get()));
        let wall_us = i128::from(ntp_us).saturating_add(delta_us);
        if wall_us > i128::from(i64::MAX) {
            i64::MAX
        } else if wall_us < i128::from(i64::MIN) {
            i64::MIN
        } else {
            i64::try_from(wall_us).expect("the value is within the i64 range")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手で書いた `prft` の固定バイト列
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5.2 の構文 (box header + version 1 の FullBox + 32 bit の
    /// reference_track_ID + 64 bit の ntp_timestamp + 64 bit の media_time) から手で書いた
    /// 32 バイトである。media_time は 1_700_000_000_000_000 (2023-11-14T22:13:20Z の Unix
    /// epoch マイクロ秒) であり、ntp_timestamp は同じ時刻の NTP 形式
    /// (秒 = 2,208,988,800 + 1,700,000,000 = 3,908,988,800 = 0xE8FE6F80、小数部 = 0) である。
    const FIXED_PRFT: [u8; 32] = [
        0x00, 0x00, 0x00, 0x20, // size = 32
        0x70, 0x72, 0x66, 0x74, // 'prft'
        0x01, 0x00, 0x00, 0x18, // version = 1, flags = 24
        0x00, 0x00, 0x00, 0x01, // reference_track_ID = 1
        0xE8, 0xFE, 0x6F, 0x80, 0x00, 0x00, 0x00, 0x00, // ntp_timestamp
        0x00, 0x06, 0x0A, 0x24, 0x18, 0x1E, 0x40, 0x00, // media_time
    ];

    /// 組み立てたバイト列が手書きの固定バイト列に一致し、その固定バイト列を解析すると
    /// 組み立てに使った値へ戻ること
    #[test]
    fn fixed_bytes_match_encode_and_decode() {
        let prft = ProducerReferenceTime::for_live_capture(1, 1_700_000_000_000_000)
            .expect("live capture の prft を組み立てられること");
        assert_eq!(
            prft.encode(),
            FIXED_PRFT,
            "ISO/IEC 14496-12:2022 §8.16.5.2 の構造どおりに組み立てること"
        );

        let (decoded, size) =
            ProducerReferenceTime::decode(&FIXED_PRFT).expect("固定バイト列を解析できること");
        assert_eq!(size, 32, "version 1 の prft は 32 バイトであること");
        assert_eq!(decoded, prft, "解析結果が組み立てに使った値と一致すること");
        assert_eq!(decoded.flags, LIVE_CAPTURE_FLAGS, "flags が 24 であること");
        assert_eq!(
            decoded.reference_track_id, 1,
            "reference_track_ID が 1 であること"
        );
        assert_eq!(
            decoded.media_time, 1_700_000_000_000_000,
            "media_time が 64 bit で入ること"
        );
        assert_eq!(
            ntp_timestamp_to_unix_us(decoded.ntp_timestamp),
            decoded.media_time as i64,
            "ntp_timestamp をマイクロ秒へ戻すと media_time と一致すること"
        );
    }

    /// version 0 の prft も解析できること
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5.2: version 0 は media_time が 32 bit であり、box の
    /// 大きさはヘッダーを含む 28 バイトである。
    #[test]
    fn version_0_box_is_decoded_with_a_32_bit_media_time() {
        let bytes = [
            0x00, 0x00, 0x00, 0x1C, // size = 28
            0x70, 0x72, 0x66, 0x74, // 'prft'
            0x00, 0x00, 0x00, 0x18, // version = 0, flags = 24
            0x00, 0x00, 0x00, 0x02, // reference_track_ID = 2
            0x83, 0xAA, 0x7E, 0x80, 0x00, 0x00, 0x00, 0x00, // ntp_timestamp
            0x00, 0x00, 0x27, 0x10, // media_time = 10_000
        ];
        let (prft, size) =
            ProducerReferenceTime::decode(&bytes).expect("version 0 の prft を解析できること");
        assert_eq!(size, 28, "version 0 の prft は 28 バイトであること");
        assert_eq!(prft.reference_track_id, 2, "reference_track_ID を読むこと");
        assert_eq!(prft.media_time, 10_000, "32 bit の media_time を読むこと");
        assert_eq!(
            ntp_timestamp_to_unix_us(prft.ntp_timestamp),
            0,
            "1970-01-01T00:00:00Z の NTP 形式を読むこと"
        );
    }

    /// 構造に合わない prft を拒否すること
    #[test]
    fn malformed_boxes_are_rejected() {
        // box type が prft でない
        let mut wrong_type = FIXED_PRFT;
        wrong_type[4..8].copy_from_slice(b"free");
        assert!(
            ProducerReferenceTime::decode(&wrong_type).is_err(),
            "box type が prft でない入力を拒否すること"
        );

        // FullBox のヘッダーより短い size
        let mut short_size = FIXED_PRFT;
        short_size[0..4].copy_from_slice(&8u32.to_be_bytes());
        assert!(
            ProducerReferenceTime::decode(&short_size).is_err(),
            "box header より短い size を拒否すること"
        );

        // 入力が size より短い
        assert!(
            ProducerReferenceTime::decode(&FIXED_PRFT[..24]).is_err(),
            "入力が size より短い場合に拒否すること"
        );

        // version 2 は構造が定まっていない
        let mut unknown_version = FIXED_PRFT;
        unknown_version[8] = 2;
        assert!(
            ProducerReferenceTime::decode(&unknown_version).is_err(),
            "version 2 を拒否すること"
        );

        // version 1 は 32 バイトでなければならない (28 バイトに切り詰める)
        let mut short_version_1 = FIXED_PRFT;
        short_version_1[0..4].copy_from_slice(&28u32.to_be_bytes());
        assert!(
            ProducerReferenceTime::decode(&short_version_1[..28]).is_err(),
            "version 1 で 28 バイトの入力を拒否すること"
        );

        // version 0 は 28 バイトでなければならない (32 バイトのまま version だけ変える)
        let mut long_version_0 = FIXED_PRFT;
        long_version_0[8] = 0;
        assert!(
            ProducerReferenceTime::decode(&long_version_0).is_err(),
            "version 0 で 32 バイトの入力を拒否すること"
        );
    }

    /// live capture の flags の値だけを受け入れること
    ///
    /// ISO/IEC 14496-12:2022 §8.16.5.1 の "For live-captured media, flags may be set to 24"
    /// を満たす値だけが、ntp_timestamp を撮影体験の実時間として使える印になる。
    #[test]
    fn only_live_capture_flags_are_accepted() {
        assert!(
            is_live_capture_flags(LIVE_CAPTURE_FLAGS),
            "live capture の flags (24) を受け入れること"
        );
        for flags in [0u32, 1, 2, 4, 8, 16, 23, 25, 0x00FF_FFFF] {
            assert!(
                !is_live_capture_flags(flags),
                "live capture の時刻を表すと確かめていない flags ({flags}) を拒否すること"
            );
        }
    }

    /// 秒未満のすべての値 (0〜999,999 マイクロ秒) でマイクロ秒と NTP 形式の往復が一致すること
    ///
    /// 組み立ては切り捨て、解析は四捨五入であるため、両方の向きをこの範囲で確かめる。
    /// 負の時刻 (1968〜1970 年) は床関数で秒と秒未満を分けるため、別の起点でも確かめる。
    #[test]
    fn ntp_round_trip_covers_every_sub_second_value() {
        for base_us in [1_700_000_000_000_000i64, -1_000_000] {
            for micros in 0..1_000_000i64 {
                let unix_us = base_us + micros;
                let ntp = unix_us_to_ntp_timestamp(unix_us);
                assert_eq!(
                    ntp_timestamp_to_unix_us(ntp),
                    unix_us,
                    "マイクロ秒と NTP 形式の往復が一致すること: unix_us={unix_us}"
                );
            }
        }
    }

    /// NTP の秒が 1 周する境界 (2036-02-07T06:28:16Z) の前後を正しい起点で読むこと
    #[test]
    fn ntp_era_boundary_uses_the_2036_origin() {
        // 2036-02-07T06:28:16Z は NTP の秒が 0 になり、最上位ビットが 0 なので
        // 2036 年起点として読む
        assert_eq!(
            ntp_timestamp_to_unix_us(0),
            2_085_978_496_000_000,
            "NTP の秒 0 は 2036-02-07T06:28:16Z であること"
        );
        assert_eq!(
            unix_us_to_ntp_timestamp(2_085_978_496_000_000),
            0,
            "2036-02-07T06:28:16Z の NTP の秒は 0 になること"
        );
        // 1 マイクロ秒前は NTP の秒が 2^32 - 1 で最上位ビットが 1 であり、
        // 1900 年起点として読む
        assert_eq!(
            unix_us_to_ntp_timestamp(2_085_978_495_999_999),
            0xFFFF_FFFF_FFFF_EF39,
            "2036 年の直前の NTP 形式が 1900 年起点の値になること"
        );
        assert_eq!(
            ntp_timestamp_to_unix_us(0xFFFF_FFFF_FFFF_EF39),
            2_085_978_495_999_999,
            "2036 年の直前の時刻を 1900 年起点で読むこと"
        );
        // 表せる下限は 1900-01-01 の 2^31 秒後 (1968-01-20T03:14:08Z) である
        assert_eq!(
            ntp_timestamp_to_unix_us(0x8000_0000_0000_0000),
            -61_505_152_000_000,
            "NTP の秒 2^31 は 1968-01-20T03:14:08Z であること"
        );
        // 表せる上限は 2104-02-26T09:42:23Z である。小数部の四捨五入で 1,000,000 マイクロ秒
        // になる場合も、秒のマイクロ秒へ加算すること
        assert_eq!(
            ntp_timestamp_to_unix_us(0x7FFF_FFFF_FFFF_FFFF),
            4_233_462_144_000_000,
            "小数部の四捨五入で秒が進むこと"
        );
    }

    /// prft の対応による換算が、負の差を床関数で丸め、飽和すること
    #[test]
    fn wall_clock_conversion_uses_the_floor_and_saturates() {
        let timescale_90k = NonZeroU32::new(90_000).expect("timescale は非ゼロであること");
        let timescale_48k = NonZeroU32::new(48_000).expect("timescale は非ゼロであること");
        let ntp_us = 1_700_000_000_000_000i64;
        let prft = ProducerReferenceTime {
            flags: LIVE_CAPTURE_FLAGS,
            reference_track_id: 1,
            ntp_timestamp: unix_us_to_ntp_timestamp(ntp_us),
            media_time: 90_000,
        };
        // media_time と同じ pts は ntp_timestamp の時刻になる
        assert_eq!(
            prft.wall_clock_us(90_000, timescale_90k),
            ntp_us,
            "media_time と同じ pts は NTP の時刻になること"
        );
        // 90 kHz の −1 tick は −11.11 µs であり、床関数で −12 µs になる
        assert_eq!(
            prft.wall_clock_us(89_999, timescale_90k),
            ntp_us - 12,
            "負の差を床関数で丸めること (−1 tick = −11.11 µs → −12 µs)"
        );
        let prft_48k = ProducerReferenceTime {
            media_time: 48_000,
            ..prft
        };
        // 48 kHz の −1 tick は −20.83 µs であり、床関数で −21 µs になる
        assert_eq!(
            prft_48k.wall_clock_us(47_999, timescale_48k),
            ntp_us - 21,
            "48 kHz の −1 tick を床関数で丸めること (−20.83 µs → −21 µs)"
        );
        // 差が正で割り切れない場合も床関数で丸める
        assert_eq!(
            prft_48k.wall_clock_us(48_001, timescale_48k),
            ntp_us + 20,
            "正の差は床関数で切り捨てること (20.83 µs → 20 µs)"
        );

        // i64 に収まらない結果は飽和させる
        let huge_pts = ProducerReferenceTime {
            media_time: 0,
            ..prft
        };
        assert_eq!(
            huge_pts.wall_clock_us(u64::MAX, timescale_90k),
            i64::MAX,
            "正の側へ飽和すること"
        );
        let huge_media_time = ProducerReferenceTime {
            media_time: u64::MAX,
            ..prft
        };
        assert_eq!(
            huge_media_time.wall_clock_us(0, timescale_90k),
            i64::MIN,
            "負の側へ飽和すること"
        );
    }
}
