//! ClearKey の KID と鍵

use std::fmt;

use crate::error::{Error, Result};

/// ClearKey の KID とコンテンツ鍵
///
/// どちらも 16 バイトである。鍵は `Debug` で伏せる。
#[derive(Clone, PartialEq, Eq)]
pub struct ClearKey {
    kid: [u8; 16],
    key: [u8; 16],
}

impl ClearKey {
    /// KID と鍵から ClearKey を作る
    pub fn new(kid: [u8; 16], key: [u8; 16]) -> Self {
        Self { kid, key }
    }

    /// `KID:KEY` の形式の文字列をパースする
    ///
    /// KID は 32 桁の 16 進数、または `8-4-4-4-12` の UUID 形式である。
    /// KEY は 32 桁の 16 進数である。大文字と小文字は区別しない。
    ///
    /// # Errors
    ///
    /// 区切りのコロンが無い、コロンが複数ある、KID または KEY が 16 バイトでない、
    /// 16 進数でない場合にエラーになる。エラーメッセージに入力値は含めない。
    pub fn parse(value: &str) -> Result<Self> {
        let Some((kid, key)) = value.split_once(':') else {
            return Err(Error::InvalidKey(
                "expected KID:KEY with a single ':' separator",
            ));
        };
        if key.contains(':') {
            return Err(Error::InvalidKey(
                "expected KID:KEY with a single ':' separator",
            ));
        }
        let kid = parse_kid(kid)?;
        let key = parse_hex_16(key, HexField::Key)?;
        Ok(Self { kid, key })
    }

    /// KID を返す
    pub fn kid(&self) -> [u8; 16] {
        self.kid
    }

    /// コンテンツ鍵を返す
    ///
    /// 鍵はログやエラーメッセージに出さないこと。
    pub fn content_key(&self) -> &[u8; 16] {
        &self.key
    }

    /// KID を `8-4-4-4-12` の UUID 表記で返す
    pub fn kid_uuid(&self) -> String {
        let mut text = String::new();
        for (index, byte) in self.kid.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                text.push('-');
            }
            text.push_str(&format!("{byte:02x}"));
        }
        text
    }
}

impl fmt::Debug for ClearKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClearKey")
            .field("kid", &self.kid_uuid())
            .field("key", &"[REDACTED]")
            .finish()
    }
}

/// KID をパースする
fn parse_kid(value: &str) -> Result<[u8; 16]> {
    let bytes = value.as_bytes();
    if bytes.len() == 36 {
        // 8-4-4-4-12 のハイフン位置を確かめてから取り除く
        let hyphens = [8, 13, 18, 23];
        if hyphens.iter().any(|index| bytes[*index] != b'-') {
            return Err(Error::InvalidKey(
                "KID must be 32 hexadecimal digits or a hyphenated UUID",
            ));
        }
        let mut hex = String::new();
        for (index, byte) in bytes.iter().enumerate() {
            if !hyphens.contains(&index) {
                hex.push(char::from(*byte));
            }
        }
        return parse_hex_16(&hex, HexField::Kid);
    }
    parse_hex_16(value, HexField::Kid)
}

/// 16 進数として解釈するフィールド
///
/// KID と KEY で長さと 16 進数のエラーメッセージが異なるため、文字列ではなく型で区別する。
#[derive(Debug, Clone, Copy)]
enum HexField {
    /// KID
    Kid,
    /// コンテンツ鍵
    Key,
}

impl HexField {
    /// 桁数が不正なときのメッセージを返す
    fn length_error(self) -> &'static str {
        match self {
            Self::Kid => "KID must be 32 hexadecimal digits (a hyphenated KID is also accepted)",
            Self::Key => "KEY must be 32 hexadecimal digits",
        }
    }

    /// 16 進数でない文字が含まれるときのメッセージを返す
    fn hex_error(self) -> &'static str {
        match self {
            Self::Kid => "KID must be hexadecimal",
            Self::Key => "KEY must be hexadecimal",
        }
    }
}

/// 32 桁の 16 進数を 16 バイトに変換する
fn parse_hex_16(value: &str, field: HexField) -> Result<[u8; 16]> {
    if value.len() != 32 {
        return Err(Error::InvalidKey(field.length_error()));
    }
    let mut bytes = [0u8; 16];
    for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
        let high = hex_value(pair[0]).ok_or(Error::InvalidKey(field.hex_error()))?;
        let low = hex_value(pair[1]).ok_or(Error::InvalidKey(field.hex_error()))?;
        bytes[index] = (high << 4) | low;
    }
    Ok(bytes)
}

/// 16 進数の 1 文字を値にする
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KID: &str = "0123456789abcdef0123456789abcdef";
    const KEY: &str = "00112233445566778899aabbccddeeff";

    /// 32 桁の 16 進数の KID と KEY をパースできること
    #[test]
    fn parses_hex_kid_and_key() {
        let value = format!("{KID}:{KEY}");
        let key = ClearKey::parse(&value).expect("16 進数の KID:KEY をパースできること");
        assert_eq!(
            key.kid(),
            [
                0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
                0xcd, 0xef,
            ],
            "KID が 16 バイトに変換されること"
        );
        assert_eq!(
            key.content_key(),
            &[
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ],
            "KEY が 16 バイトに変換されること"
        );
    }

    /// ハイフン付きの UUID 形式の KID をパースできること
    #[test]
    fn parses_uuid_kid() {
        let value = format!("01234567-89ab-cdef-0123-456789abcdef:{KEY}");
        let key = ClearKey::parse(&value).expect("UUID 形式の KID をパースできること");
        assert_eq!(key.kid_uuid(), "01234567-89ab-cdef-0123-456789abcdef");
    }

    /// 大文字の 16 進数を受け付けること
    #[test]
    fn accepts_uppercase_hex() {
        let value = format!("{}:{}", KID.to_uppercase(), KEY.to_uppercase());
        ClearKey::parse(&value).expect("大文字の 16 進数を受け付けること");
    }

    /// コロンが無い、または複数ある値を拒否すること
    #[test]
    fn rejects_missing_or_extra_separator() {
        let value = format!("{KID}{KEY}");
        assert!(
            ClearKey::parse(&value).is_err(),
            "コロンが無い値を拒否すること"
        );
        let value = format!("{KID}:{KEY}:00");
        assert!(
            ClearKey::parse(&value).is_err(),
            "コロンが複数ある値を拒否すること"
        );
    }

    /// 長さが違う KID / KEY を拒否すること
    #[test]
    fn rejects_invalid_lengths() {
        let value = format!("{KID}00:{KEY}");
        assert!(
            ClearKey::parse(&value).is_err(),
            "33 桁の KID を拒否すること"
        );
        let value = format!("{KID}:{KEY}00");
        assert!(
            ClearKey::parse(&value).is_err(),
            "33 桁の KEY を拒否すること"
        );
        let value = format!("0123:{KEY}");
        assert!(ClearKey::parse(&value).is_err(), "短い KID を拒否すること");
    }

    /// 16 進数でない値を拒否すること
    #[test]
    fn rejects_non_hex_digits() {
        let value = format!("{KID}:00112233445566778899aabbccddeefg");
        assert!(
            ClearKey::parse(&value).is_err(),
            "16 進数でない KEY を拒否すること"
        );
        let value = format!("0123456789abcdef0123456789abcdeg:{KEY}");
        assert!(
            ClearKey::parse(&value).is_err(),
            "16 進数でない KID を拒否すること"
        );
    }

    /// `Debug` が鍵を伏せること
    #[test]
    fn debug_redacts_the_key() {
        let value = format!("{KID}:{KEY}");
        let key = ClearKey::parse(&value).expect("KID:KEY をパースできること");
        let text = format!("{key:?}");
        assert!(
            text.contains("[REDACTED]"),
            "Debug が鍵を伏せること: {text}"
        );
        assert!(
            !text.contains(KEY),
            "Debug に鍵の値が含まれないこと: {text}"
        );
        assert!(
            text.contains("01234567-89ab-cdef-0123-456789abcdef"),
            "Debug に KID が含まれること: {text}"
        );
    }

    /// エラーメッセージに鍵の値が含まれないこと
    #[test]
    fn error_message_does_not_contain_the_key() {
        let error = ClearKey::parse("invalid:value").expect_err("不正な値を拒否すること");
        let text = format!("{error}");
        assert!(
            !text.contains("invalid:value"),
            "エラーメッセージに入力値が含まれないこと: {text}"
        );
    }
}
