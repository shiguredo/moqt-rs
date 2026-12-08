//! CENC の保護方式と AES-128-CTR によるサンプルの暗号化・復号

use std::ops::Range;

use aws_lc_rs::cipher::{
    AES_128, DecryptingKey, DecryptionContext, EncryptingKey, EncryptionContext, UnboundCipherKey,
};
use aws_lc_rs::iv::FixedLength;
use shiguredo_mp4::boxes::Subsample;

use crate::error::{Error, Result};
use crate::key::ClearKey;

/// CENC の保護方式
///
/// 今回は `cenc` だけを実装する。`cbcs` は将来の FairPlay 向けに値を定義だけしておき、
/// 暗号化と復号では明示的に拒否する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionScheme {
    /// AES-128-CTR の `cenc`
    Cenc,
    /// AES-128-CBC のパターン暗号を使う `cbcs`
    Cbcs,
}

impl ProtectionScheme {
    /// `schm` の 4CC から保護方式を作る
    pub fn from_fourcc(value: [u8; 4]) -> Result<Self> {
        match &value {
            b"cenc" => Ok(Self::Cenc),
            b"cbcs" => Ok(Self::Cbcs),
            other => Err(Error::UnsupportedScheme(match other {
                b"cbc1" => "cbc1",
                b"cens" => "cens",
                _ => "unknown",
            })),
        }
    }

    /// `schm` に書く 4CC を返す
    pub fn as_fourcc(self) -> [u8; 4] {
        match self {
            Self::Cenc => *b"cenc",
            Self::Cbcs => *b"cbcs",
        }
    }

    /// ログとエラーメッセージに使う名前を返す
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cenc => "cenc",
            Self::Cbcs => "cbcs",
        }
    }
}

/// track の暗号化の既定値
///
/// `tenc` に写す値と、per-sample の IV のサイズを保持する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackEncryption {
    /// 保護方式
    pub scheme: ProtectionScheme,
    /// `tenc.default_kid`
    pub kid: [u8; 16],
    /// `tenc.default_per_sample_iv_size`
    pub per_sample_iv_size: u8,
}

impl TrackEncryption {
    /// `cenc` の既定値を作る
    ///
    /// `per_sample_iv_size` は 8 または 16 だけを受け付ける。
    pub fn cenc(kid: [u8; 16], per_sample_iv_size: u8) -> Result<Self> {
        if !matches!(per_sample_iv_size, 8 | 16) {
            return Err(Error::InvalidIvSize(usize::from(per_sample_iv_size)));
        }
        Ok(Self {
            scheme: ProtectionScheme::Cenc,
            kid,
            per_sample_iv_size,
        })
    }
}

/// 1 サンプル分の暗号化情報
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleEncryption {
    /// per-sample IV
    pub iv: Vec<u8>,
    /// subsample の並び
    ///
    /// 空ならサンプル全体を 1 つの protected range として扱う。
    pub subsamples: Vec<Subsample>,
}

/// サンプルを暗号化して返す
///
/// 入力のサンプルは変更しない。
pub fn encrypt_sample(
    key: &ClearKey,
    track: &TrackEncryption,
    sample: &SampleEncryption,
    data: &[u8],
) -> Result<Vec<u8>> {
    let mut data = data.to_vec();
    encrypt_sample_in_place(key, track, sample, &mut data)?;
    Ok(data)
}

/// サンプルを復号して返す
///
/// 入力のサンプルは変更しない。
pub fn decrypt_sample(
    key: &ClearKey,
    track: &TrackEncryption,
    sample: &SampleEncryption,
    data: &[u8],
) -> Result<Vec<u8>> {
    let mut data = data.to_vec();
    decrypt_sample_in_place(key, track, sample, &mut data)?;
    Ok(data)
}

/// サンプルをその場で暗号化する
///
/// clear の範囲は変更せず、protected の範囲だけを AES-128-CTR で暗号化する。
/// subsample をまたぐ protected の範囲は、1 本の連続した CTR ストリームとして扱う。
pub fn encrypt_sample_in_place(
    key: &ClearKey,
    track: &TrackEncryption,
    sample: &SampleEncryption,
    data: &mut [u8],
) -> Result<()> {
    crypt_sample_in_place(key, track, sample, data, true)
}

/// サンプルをその場で復号する
///
/// clear の範囲は変更せず、protected の範囲だけを AES-128-CTR で復号する。
pub fn decrypt_sample_in_place(
    key: &ClearKey,
    track: &TrackEncryption,
    sample: &SampleEncryption,
    data: &mut [u8],
) -> Result<()> {
    crypt_sample_in_place(key, track, sample, data, false)
}

/// 暗号化と復号の共通処理
fn crypt_sample_in_place(
    key: &ClearKey,
    track: &TrackEncryption,
    sample: &SampleEncryption,
    data: &mut [u8],
    encrypt: bool,
) -> Result<()> {
    if track.scheme != ProtectionScheme::Cenc {
        return Err(Error::UnsupportedScheme(track.scheme.as_str()));
    }
    if key.kid() != track.kid {
        return Err(Error::InvalidKey(
            "the ClearKey KID does not match tenc.default_kid",
        ));
    }
    if sample.iv.len() != usize::from(track.per_sample_iv_size) {
        return Err(Error::IvSizeMismatch {
            expected: usize::from(track.per_sample_iv_size),
            actual: sample.iv.len(),
        });
    }
    let ranges = protected_ranges(data.len(), &sample.subsamples)?;
    if ranges.is_empty() {
        return Ok(());
    }
    // subsample の protected の範囲を連結し、1 本の CTR ストリームとして処理する。
    // clear を挟んでもカウンタを戻さないため、この連結が必要である。
    let mut buffer = Vec::new();
    for range in &ranges {
        buffer.extend_from_slice(&data[range.clone()]);
    }
    apply_ctr(key, &sample.iv, &mut buffer, encrypt)?;
    let mut offset = 0usize;
    for range in ranges {
        let len = range.end - range.start;
        data[range].copy_from_slice(&buffer[offset..offset + len]);
        offset += len;
    }
    Ok(())
}

/// protected の範囲を返す
fn protected_ranges(data_len: usize, subsamples: &[Subsample]) -> Result<Vec<Range<usize>>> {
    if subsamples.is_empty() {
        let mut ranges = Vec::new();
        if data_len > 0 {
            ranges.push(0..data_len);
        }
        return Ok(ranges);
    }
    let mut ranges = Vec::new();
    let mut offset = 0usize;
    for subsample in subsamples {
        let clear = usize::from(subsample.bytes_of_clear_data);
        let protected = usize::try_from(subsample.bytes_of_protected_data).map_err(|_| {
            Error::InvalidSubsamples {
                expected: data_len,
                actual: usize::MAX,
            }
        })?;
        let clear_end = offset.checked_add(clear).ok_or(Error::InvalidSubsamples {
            expected: data_len,
            actual: usize::MAX,
        })?;
        let protected_end = clear_end
            .checked_add(protected)
            .ok_or(Error::InvalidSubsamples {
                expected: data_len,
                actual: usize::MAX,
            })?;
        if protected_end > data_len {
            return Err(Error::InvalidSubsamples {
                expected: data_len,
                actual: protected_end,
            });
        }
        if protected > 0 {
            ranges.push(clear_end..protected_end);
        }
        offset = protected_end;
    }
    if offset != data_len {
        return Err(Error::InvalidSubsamples {
            expected: data_len,
            actual: offset,
        });
    }
    Ok(ranges)
}

/// AES-128-CTR を適用する
fn apply_ctr(key: &ClearKey, iv: &[u8], data: &mut [u8], encrypt: bool) -> Result<()> {
    let counter = expand_iv(iv)?;
    let unbound = UnboundCipherKey::new(&AES_128, key.content_key()).map_err(|_| Error::Crypto)?;
    if encrypt {
        let cipher = EncryptingKey::ctr(unbound).map_err(|_| Error::Crypto)?;
        let context = EncryptionContext::Iv128(FixedLength::from(counter));
        cipher
            .less_safe_encrypt(data, context)
            .map_err(|_| Error::Crypto)?;
    } else {
        let cipher = DecryptingKey::ctr(unbound).map_err(|_| Error::Crypto)?;
        let context = DecryptionContext::Iv128(FixedLength::from(counter));
        cipher.decrypt(data, context).map_err(|_| Error::Crypto)?;
    }
    Ok(())
}

/// 8 バイトまたは 16 バイトの IV を 16 バイトの counter block に展開する
///
/// ISO/IEC 23001-7:2023 §9.1: 8 バイトの IV は bytes 0..7 にコピーし、bytes 8..15 を 0 に
/// する。16 バイトの IV はそのまま使う。
pub fn expand_iv(iv: &[u8]) -> Result<[u8; 16]> {
    let mut counter = [0u8; 16];
    match iv.len() {
        8 => counter[..8].copy_from_slice(iv),
        16 => counter.copy_from_slice(iv),
        size => return Err(Error::InvalidIvSize(size)),
    }
    Ok(counter)
}

/// 8 バイトまたは 16 バイトの IV を乱数で生成する
pub fn random_iv(size: usize) -> Result<Vec<u8>> {
    if !matches!(size, 8 | 16) {
        return Err(Error::InvalidIvSize(size));
    }
    let mut iv = vec![0u8; size];
    aws_lc_rs::rand::fill(&mut iv).map_err(|_| Error::Crypto)?;
    Ok(iv)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KID: [u8; 16] = [0x11; 16];

    /// NIST SP 800-38A の F.5.1 (CTR-AES128.Encrypt) と一致すること
    ///
    /// counter block は 16 バイトの IV をそのまま使う。CENC の 16 バイト IV 経路の
    /// AES-CTR が NIST のベクトルと一致することを確かめる。
    #[test]
    fn matches_nist_sp_800_38a_f5_1() {
        let key_bytes: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = [
            0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd,
            0xfe, 0xff,
        ];
        let plaintext: [u8; 64] = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51, 0x30, 0xc8, 0x1c, 0x46, 0xa3, 0x5c, 0xe4, 0x11, 0xe5, 0xfb,
            0xc1, 0x19, 0x1a, 0x0a, 0x52, 0xef, 0xf6, 0x9f, 0x24, 0x45, 0xdf, 0x4f, 0x9b, 0x17,
            0xad, 0x2b, 0x41, 0x7b, 0xe6, 0x6c, 0x37, 0x10,
        ];
        let expected: [u8; 64] = [
            0x87, 0x4d, 0x61, 0x91, 0xb6, 0x20, 0xe3, 0x26, 0x1b, 0xef, 0x68, 0x64, 0x99, 0x0d,
            0xb6, 0xce, 0x98, 0x06, 0xf6, 0x6b, 0x79, 0x70, 0xfd, 0xff, 0x86, 0x17, 0x18, 0x7b,
            0xb9, 0xff, 0xfd, 0xff, 0x5a, 0xe4, 0xdf, 0x3e, 0xdb, 0xd5, 0xd3, 0x5e, 0x5b, 0x4f,
            0x09, 0x02, 0x0d, 0xb0, 0x3e, 0xab, 0x1e, 0x03, 0x1d, 0xda, 0x2f, 0xbe, 0x03, 0xd1,
            0x79, 0x21, 0x70, 0xa0, 0xf3, 0x00, 0x9c, 0xee,
        ];
        let key = ClearKey::new(TEST_KID, key_bytes);
        let track = TrackEncryption::cenc(TEST_KID, 16).expect("16 バイト IV の cenc を作れること");
        let sample = SampleEncryption {
            iv: iv.to_vec(),
            subsamples: Vec::new(),
        };
        let encrypted = encrypt_sample(&key, &track, &sample, &plaintext)
            .expect("NIST のベクトルを暗号化できること");
        assert_eq!(encrypted, expected, "NIST F.5.1 の暗号文と一致すること");
        let decrypted = decrypt_sample(&key, &track, &sample, &encrypted)
            .expect("NIST のベクトルを復号できること");
        assert_eq!(decrypted, plaintext, "復号すると平文に戻ること");
    }

    /// 8 バイトの IV を bytes 0..7 にコピーし、bytes 8..15 を 0 にすること
    #[test]
    fn expands_eight_byte_iv() {
        let iv = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let expanded = expand_iv(&iv).expect("8 バイトの IV を展開できること");
        assert_eq!(&expanded[..8], &iv, "先頭 8 バイトに IV が入ること");
        assert_eq!(&expanded[8..], &[0u8; 8], "末尾 8 バイトが 0 であること");
    }

    /// 8 バイトの IV で full-sample の往復ができること
    #[test]
    fn round_trips_a_full_sample_with_eight_byte_iv() {
        let key = ClearKey::new(TEST_KID, [0x22; 16]);
        let track = TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること");
        let sample = SampleEncryption {
            iv: vec![0x33; 8],
            subsamples: Vec::new(),
        };
        let data = b"the quick brown fox jumps over the lazy dog";
        let encrypted = encrypt_sample(&key, &track, &sample, data).expect("暗号化できること");
        assert_ne!(encrypted, data, "暗号文が平文と異なること");
        let decrypted = decrypt_sample(&key, &track, &sample, &encrypted).expect("復号できること");
        assert_eq!(decrypted, data, "復号すると平文に戻ること");
    }

    /// subsample の clear を変更せず、protected だけを往復できること
    #[test]
    fn round_trips_subsamples_and_keeps_clear_bytes() {
        let key = ClearKey::new(TEST_KID, [0x44; 16]);
        let track = TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること");
        let data = b"AAAABBBBBBBBCCCCDDDDDDDDDDDDDDDD";
        let sample = SampleEncryption {
            iv: vec![0x55; 8],
            subsamples: vec![
                Subsample {
                    bytes_of_clear_data: 4,
                    bytes_of_protected_data: 8,
                },
                Subsample {
                    bytes_of_clear_data: 4,
                    bytes_of_protected_data: 16,
                },
            ],
        };
        let encrypted = encrypt_sample(&key, &track, &sample, data).expect("暗号化できること");
        assert_eq!(&encrypted[..4], &data[..4], "最初の clear が残ること");
        assert_eq!(
            &encrypted[12..16],
            &data[12..16],
            "2 つ目の clear が残ること"
        );
        assert_ne!(
            &encrypted[4..12],
            &data[4..12],
            "protected が暗号化されること"
        );
        let decrypted = decrypt_sample(&key, &track, &sample, &encrypted).expect("復号できること");
        assert_eq!(decrypted, data, "復号すると平文に戻ること");
    }

    /// subsample の合計がサンプルサイズと一致しない場合にエラーになること
    #[test]
    fn rejects_subsample_total_mismatch() {
        let key = ClearKey::new(TEST_KID, [0x66; 16]);
        let track = TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること");
        let sample = SampleEncryption {
            iv: vec![0x77; 8],
            subsamples: vec![Subsample {
                bytes_of_clear_data: 4,
                bytes_of_protected_data: 4,
            }],
        };
        let error = encrypt_sample(&key, &track, &sample, b"0123456789")
            .expect_err("合計が合わない subsample を拒否すること");
        assert!(
            format!("{error}").contains("cover"),
            "subsample の合計のエラーであること: {error}"
        );
    }

    /// KID が一致しない鍵を拒否すること
    #[test]
    fn rejects_key_with_a_different_kid() {
        let key = ClearKey::new([0x99; 16], [0x88; 16]);
        let track = TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること");
        let sample = SampleEncryption {
            iv: vec![0x00; 8],
            subsamples: Vec::new(),
        };
        let error =
            encrypt_sample(&key, &track, &sample, b"data").expect_err("KID が違う鍵を拒否すること");
        assert!(
            format!("{error}").contains("KID"),
            "KID のエラーであること: {error}"
        );
    }

    /// IV のサイズが tenc と一致しない場合にエラーになること
    #[test]
    fn rejects_iv_size_mismatch() {
        let key = ClearKey::new(TEST_KID, [0x00; 16]);
        let track = TrackEncryption::cenc(TEST_KID, 8).expect("8 バイト IV の cenc を作れること");
        let sample = SampleEncryption {
            iv: vec![0x00; 16],
            subsamples: Vec::new(),
        };
        let error = encrypt_sample(&key, &track, &sample, b"data")
            .expect_err("IV のサイズが違う入力を拒否すること");
        assert!(
            format!("{error}").contains("IV size"),
            "IV のサイズのエラーであること: {error}"
        );
    }

    /// cbcs を明示的に拒否すること
    #[test]
    fn rejects_cbcs() {
        let key = ClearKey::new(TEST_KID, [0x00; 16]);
        let track = TrackEncryption {
            scheme: ProtectionScheme::Cbcs,
            kid: TEST_KID,
            per_sample_iv_size: 8,
        };
        let sample = SampleEncryption {
            iv: vec![0x00; 8],
            subsamples: Vec::new(),
        };
        let error =
            encrypt_sample(&key, &track, &sample, b"data").expect_err("cbcs を拒否すること");
        assert!(
            format!("{error}").contains("cbcs"),
            "cbcs のエラーであること: {error}"
        );
    }

    /// 乱数 IV が指定した長さになること
    #[test]
    fn random_iv_has_the_requested_length() {
        assert_eq!(
            random_iv(8).expect("8 バイトの IV を生成できること").len(),
            8
        );
        assert_eq!(
            random_iv(16)
                .expect("16 バイトの IV を生成できること")
                .len(),
            16
        );
        assert!(
            random_iv(12).is_err(),
            "8 でも 16 でもない IV を拒否すること"
        );
    }
}
