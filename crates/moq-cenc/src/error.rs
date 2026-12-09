//! CENC の暗号化と復号で使うエラー型

use std::fmt;

/// CENC の暗号化と復号で使うエラー
///
/// メッセージは英語で保持し、呼び出し側がそのままログや起動の失敗に使えるようにする。
/// ClearKey の値そのものはエラーメッセージに含めない。
#[derive(Debug)]
pub enum Error {
    /// ClearKey の文字列が不正である
    InvalidKey(&'static str),
    /// IV のサイズが 8 でも 16 でもない
    InvalidIvSize(usize),
    /// IV のサイズが tenc の既定値と一致しない
    IvSizeMismatch {
        /// tenc の `default_per_sample_iv_size`
        expected: usize,
        /// 実際の IV のサイズ
        actual: usize,
    },
    /// subsample の clear + protected の合計がサンプルサイズと一致しない
    InvalidSubsamples {
        /// サンプルサイズ
        expected: usize,
        /// subsample の合計
        actual: usize,
    },
    /// protected の範囲が `BytesOfProtectedData` の u32 に収まらない
    ProtectedSizeTooLarge(usize),
    /// subsample の範囲の合計が usize を超える
    SubsampleRangeOverflow,
    /// NAL の長さプレフィックスや NAL の並びが不正である
    InvalidNal(String),
    /// ビットストリームの解析に失敗した
    ///
    /// AV1 / VP9 の uncompressed header や superframe index の解析で、入力が途中で
    /// 終わっている、値が仕様の範囲を外れる、といった場合に返す。
    InvalidBitstream(String),
    /// 対応していない sample entry である
    UnsupportedSampleEntry(String),
    /// AES-CTR の処理に失敗した
    Crypto,
    /// MP4 のボックスの変換に失敗した
    Mp4(shiguredo_mp4::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey(reason) => write!(f, "invalid ClearKey: {reason}"),
            Self::InvalidIvSize(size) => {
                write!(f, "invalid CENC IV size: {size} (expected 8 or 16)")
            }
            Self::IvSizeMismatch { expected, actual } => write!(
                f,
                "CENC IV size {actual} does not match tenc default_per_sample_iv_size {expected}"
            ),
            Self::InvalidSubsamples { expected, actual } => write!(
                f,
                "CENC subsamples cover {actual} bytes but the sample size is {expected}"
            ),
            Self::ProtectedSizeTooLarge(size) => write!(
                f,
                "CENC protected range of {size} bytes exceeds the u32 subsample field"
            ),
            Self::SubsampleRangeOverflow => {
                write!(
                    f,
                    "CENC subsample ranges overflow the platform address space"
                )
            }
            Self::InvalidNal(reason) => write!(f, "invalid NAL unit: {reason}"),
            Self::InvalidBitstream(reason) => write!(f, "invalid bitstream: {reason}"),
            Self::UnsupportedSampleEntry(entry) => {
                write!(f, "unsupported sample entry for CENC: {entry}")
            }
            Self::Crypto => write!(f, "AES-CTR operation failed"),
            Self::Mp4(error) => write!(f, "MP4: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mp4(error) => Some(error),
            _ => None,
        }
    }
}

impl From<shiguredo_mp4::Error> for Error {
    fn from(error: shiguredo_mp4::Error) -> Self {
        Self::Mp4(error)
    }
}

/// このクレートの結果型
pub type Result<T> = std::result::Result<T, Error>;
