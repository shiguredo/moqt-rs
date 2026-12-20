//! Namespace / Track Name のシリアライズ表現とパース (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names))
//!
//! binary な namespace タプルと track name を、ファイル名・ URL セーフな文字列へ変換する
//! (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names)、RECOMMENDED) ユーティリティ。ログ・ファイル名・一部の認可検証で使う想定で、protocol
//! state machine の動作には影響しない。
//!
//! # シリアライズ (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names))
//!
//! - 各 namespace タプルをハイフン (`-`) 区切りで並べ、最後の namespace と track name の間は二重
//!   ハイフン (`--`) で区切る。
//! - `a-z` / `A-Z` / `0-9` / `_` (0x5f) はそのまま、それ以外のバイトはピリオド (`.`) + 小文字 hex 2 桁。
//!
//! # パース (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names)、MUST)
//!
//! - ピリオド後の hex は小文字必須 (大文字は invalid)。
//! - リテラル表現可能バイトの hex 化 (例 `.61`) は冗長として拒否。
//! - ピリオド直後は必ず hex 2 桁 (末尾ピリオド・ 1 桁・非 hex は invalid)。
//!
//! これにより encoding は bijective (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names))。なお `-` (0x2d) / `.` (0x2e) はリテラル範囲外
//! なので必ず `.2d` / `.2e` にエンコードされ、シリアライズ文字列中の裸の `-` は区切りとしてしか現れない。
//! 本ライブラリの `TrackNamespace` は空フィールドを表現できないため、bijective 性は `TrackNamespace::new`
//! を通せる binary 値に限定して成立する。
//!
//! [`parse_name_with_percent_encoding`] は MSF URI の track-identifier 用に、URI 層の
//! `%XX` (RFC 3986 §2.1 (Percent-Encoding)) もデータバイトとして受理する。`.` + hex と
//! `%XX` は別の層の表現であり、`%XX` の octet には `.` エスケープの規則
//! (`UppercaseHex` / `RedundantEncoding`) を適用しない。同じ値に複数の表現 (`a` と `%61`、
//! `a/b` と `a.2fb`) を受理するため単射ではなく、`serialize_name` の出力が正規形である。
//!
//! この節番号・規則は draft-ietf-moq-transport-23 由来であり、将来の draft 改版で変わる可能性がある。

use crate::message::{common::MAX_TRACK_NAME_LENGTH, common::TrackNamespace};
use alloc::string::String;
use alloc::vec::Vec;

/// Track Namespace のフィールド数の上限 (draft-ietf-moq-transport-23 §2.4.1 (Track Naming))
///
/// `TrackNamespace::new` と同じ上限である。全フィールドを Vec に確保する前にフィールド数を
/// 検証するため、ここでも同じ値を持つ。
const MAX_NAMESPACE_FIELDS: usize = 32;

/// `parse_name` のエラー (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names))
///
/// draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) のパース失敗は application-defined であり protocol violation ではない。呼び出し側が
/// セッションを閉じるかどうかを判断する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameParseError {
    /// ピリオド後の hex が大文字 (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names): 小文字必須)
    UppercaseHex,
    /// リテラル表現可能バイトの hex 化 (例 `.61`、draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names): 冗長エンコード禁止)
    RedundantEncoding,
    /// 末尾ピリオド / hex 1 桁 / 非 hex 文字、想定外のバイト (裸の `-` 等)、
    /// または `%` の後が hex 2 桁でない (`parse_name_with_percent_encoding` のみ。
    /// `parse_name` は `%` 自体を拒否するためこの理由では発生しない)
    InvalidEscape,
    /// 連続 / 先頭 / 末尾ハイフンによる空の namespace フィールド
    EmptyNamespaceField,
    /// namespace と track name の境界 `--` が見つからない
    MissingSeparator,
    /// 境界 `--` が 2 回以上、またはハイフンの連続ラン長が 3 以上
    MultipleSeparators,
    /// namespace + track name の合計が 4096 バイトを超える (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure))
    FullNameTooLong,
    /// namespace の合計バイト長が 4096 バイトを超える
    /// (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure) の FIELD_LENGTH_EXCEEDED)
    ///
    /// `parse_namespace` だけが返す。
    NamespaceTooLong,
    /// `TrackNamespace::new` のフィールド数 (32 超) 制約違反 (draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure))
    InvalidNamespace,
}

impl core::fmt::Display for NameParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UppercaseHex => write!(f, "hex escape must use lowercase hex digits"),
            Self::RedundantEncoding => write!(f, "hex escape for a literal byte is redundant"),
            Self::InvalidEscape => write!(f, "invalid escape sequence or unexpected byte"),
            Self::EmptyNamespaceField => write!(f, "namespace field must not be empty"),
            Self::MissingSeparator => write!(f, "missing namespace and track name separator"),
            Self::MultipleSeparators => {
                write!(f, "too many separators or a hyphen run of three or more")
            }
            Self::FullNameTooLong => {
                write!(
                    f,
                    "full track name is too long (max {MAX_TRACK_NAME_LENGTH} bytes)"
                )
            }
            Self::NamespaceTooLong => {
                write!(
                    f,
                    "namespace is too long (max {MAX_TRACK_NAME_LENGTH} bytes)"
                )
            }
            Self::InvalidNamespace => write!(f, "namespace is invalid (max 32 fields)"),
        }
    }
}

impl core::error::Error for NameParseError {}

/// バイトがリテラル出力可能か (`a-z` / `A-Z` / `0-9` / `_`)
fn is_literal(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// 0..=15 の nibble を小文字 hex 文字へ変換する
fn hex_digit(nibble: u8) -> char {
    char::from(b"0123456789abcdef"[nibble as usize])
}

/// hex 1 桁を 0..=15 へ変換する (大文字小文字は問わない)。非 hex は `None`。
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 小文字 hex 文字を 0..=15 へ変換する (§8.8 の `.` エスケープ用)。大文字は `UppercaseHex`、非 hex は `InvalidEscape`。
fn decode_hex(b: u8) -> Result<u8, NameParseError> {
    match b {
        b'A'..=b'F' => Err(NameParseError::UppercaseHex),
        _ => hex_nibble(b).ok_or(NameParseError::InvalidEscape),
    }
}

/// 単一フィールド (namespace フィールド 1 つ、または track name) を draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) 表現で `out` に追記する
fn serialize_field(bytes: &[u8], out: &mut String) {
    for &b in bytes {
        if is_literal(b) {
            out.push(char::from(b));
        } else {
            out.push('.');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0x0f));
        }
    }
}

/// namespace タプルを draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) の表現へ変換する
///
/// 各フィールドをハイフン (`-`) で連結する。`serialize_name` の namespace 部分と
/// 同じ表現であり、DPoP の Authorization Context の `tns` (§5.1.3) に使う。
/// 0 フィールドの namespace は空文字列になる。
pub fn serialize_namespace(namespace: &TrackNamespace) -> String {
    let mut out = String::new();
    for (i, field) in namespace.fields().iter().enumerate() {
        if i > 0 {
            out.push('-');
        }
        serialize_field(field, &mut out);
    }
    out
}

/// track name を draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) の表現へ変換する
///
/// DPoP の Authorization Context の `tn` (§5.1.3) に使う。単体の track name を
/// 表すための関数であり、Full Track Name の長さ制約 (§8.7) は適用しない。
pub fn serialize_track_name(track_name: &[u8]) -> String {
    let mut out = String::new();
    serialize_field(track_name, &mut out);
    out
}

/// draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) の track name 表現をバイト列へパースする
///
/// `serialize_track_name` の逆変換であり、§8.8 (Representing Namespace and Track Names) の MUST を
/// 適用する。単体の track name を表すための関数であり、Full Track Name の長さ制約
/// (§8.7) は適用しない。
pub fn parse_track_name(s: &str) -> Result<Vec<u8>, NameParseError> {
    decode_field(s.as_bytes(), PercentEncoding::Forbidden)
}

/// namespace タプル + track name を draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) のシリアライズ文字列へ変換する
///
/// 0 フィールドの namespace は先頭が `--` の文字列になる。任意のバイト列を表現できるため infallible。
/// `TrackNamespace` は構築時に `new` で検証済みのため、ここでは再検証しない。
pub fn serialize_name(namespace: &TrackNamespace, track_name: &[u8]) -> String {
    let mut out = serialize_namespace(namespace);
    // namespace と track name の境界 (0 フィールドでも `--` を出力する)
    out.push('-');
    out.push('-');
    serialize_field(track_name, &mut out);
    out
}

/// draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) の namespace 表現をタプルへパースする
///
/// `serialize_namespace` の逆変換であり、§8.8 (Representing Namespace and Track Names) の MUST を
/// 適用する。空文字列は 0 フィールドの namespace になる。
pub fn parse_namespace(s: &str) -> Result<TrackNamespace, NameParseError> {
    let bytes = s.as_bytes();
    // フィールドを Vec に確保する前に、デコードせずにフィールド数と合計長を検証する。
    // 長大な入力で全フィールドを Vec 化してから拒否するのを避けるためである。
    // エラーの優先順位は従来どおり (空フィールド・デコードエラー → 合計長 → フィールド数)
    let mut total_len = 0usize;
    let mut field_count = 0usize;
    if !bytes.is_empty() {
        for field_bytes in bytes.split(|&b| b == b'-') {
            if field_bytes.is_empty() {
                return Err(NameParseError::EmptyNamespaceField);
            }
            total_len += decoded_field_len(field_bytes, PercentEncoding::Forbidden)?;
            field_count += 1;
        }
    }
    // 合計長を先に検査する。長さ超過とフィールド数超過が同時に起きた場合は
    // 長さ超過を優先し、利用者が原因を判別できるようにする。
    if total_len > MAX_TRACK_NAME_LENGTH {
        return Err(NameParseError::NamespaceTooLong);
    }
    // TrackNamespace::new のフィールド数の上限を、確保の前に検証する
    if field_count > MAX_NAMESPACE_FIELDS {
        return Err(NameParseError::InvalidNamespace);
    }
    let mut fields = Vec::new();
    if !bytes.is_empty() {
        for field_bytes in bytes.split(|&b| b == b'-') {
            fields.push(decode_field(field_bytes, PercentEncoding::Forbidden)?);
        }
    }
    TrackNamespace::new(fields).map_err(|_| NameParseError::InvalidNamespace)
}

/// フィールドのデコードで URI 層の `pct-encoded` を許容するか
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PercentEncoding {
    /// §8.8 の表現のみ (`%` は `InvalidEscape`)
    Forbidden,
    /// RFC 3986 §2.1 (Percent-Encoding) の `pct-encoded` (`%` HEXDIG HEXDIG) も
    /// データバイトとして許容する (MSF URI の track-identifier 用)
    Allowed,
}

/// RFC 3986 §2.1 の `pct-encoded` 以外で、URI 層が生のままデータとして許す ASCII バイト
///
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の `pchar-no-amp / "/"`
/// から、リテラル (`a-z` / `A-Z` / `0-9` / `_`) と、本層で意味を持つ `.` (エスケープ開始) /
/// `-` (フィールド区切り) / `%` (pct-encoded 開始) を除いたものである。`unreserved` の
/// `~`、`sub-delims-no-amp`、`:`、`@`、`/` が該当する。
///
/// §11.1.2 (MSF Namespace-Name String Encoding) はリテラル以外を `.` + 小文字 hex 2 桁で
/// 書くことを MUST とするため、これらは正規形ではない。ABNF が許す表現として受信側で
/// 受理し、`serialize_name` が出力する正規形は `.` + hex のままとする。
/// ABNF が除外する `&` (パラメータ区切り) と `?` (ABNF 外) はここにも含めない。
///
/// 同じ ABNF の文字クラスを `src/msf/uri.rs` の `is_pchar_no_amp_byte` が検証用に持つ。
/// 両者は対で保守すること (この 14 文字の範囲で、検証が通ってデコードで拒否される文字を
/// 作らない。リテラルと構造文字の `-` / `.` / `%` は別の分岐で扱う)。
fn is_uri_data_byte(b: u8) -> bool {
    matches!(
        b,
        b'~' | b'!'
            | b'$'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b':'
            | b'@'
            | b'/'
    )
}

/// フィールドの先頭にある 1 単位をデコードする
///
/// draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) 表現の
/// 1 単位 (リテラル 1 バイト、`.` + 小文字 hex 2 桁、`%XX`、または URI 層が許す生の
/// 1 バイト) を読み、デコードしたバイトと消費した入力バイト数を返す。
///
/// `percent` が [`PercentEncoding::Allowed`] のときは、URI 層の `%XX` を 1 パスで
/// データバイトとして取り出す。`.` + hex と `%XX` は別の層の表現であり、`%XX` の octet は
/// リテラルであっても `RedundantEncoding` にしない (`%61` は 0x61 のデータバイト)。
/// 検証だけを行う [`decoded_field_len`] と、実際にバイト列を作る [`decode_field`] で
/// 規則が食い違わないよう、1 単位の処理をここに集約する。
fn decode_field_unit(
    bytes: &[u8],
    percent: PercentEncoding,
) -> Result<(u8, usize), NameParseError> {
    let b = *bytes.first().ok_or(NameParseError::InvalidEscape)?;
    if is_literal(b) {
        return Ok((b, 1));
    }
    if b == b'.' {
        // ピリオドの直後は必ず小文字 hex 2 桁
        if bytes.len() < 3 {
            return Err(NameParseError::InvalidEscape);
        }
        let decoded = (decode_hex(bytes[1])? << 4) | decode_hex(bytes[2])?;
        // リテラル表現可能バイトの hex 化は冗長 (例 `.61`)
        if is_literal(decoded) {
            return Err(NameParseError::RedundantEncoding);
        }
        return Ok((decoded, 3));
    }
    if percent == PercentEncoding::Allowed && b == b'%' {
        // pct-encoded = "%" HEXDIG HEXDIG (大文字小文字は等価)
        if bytes.len() < 3 {
            return Err(NameParseError::InvalidEscape);
        }
        // RFC 3986 §2.1 (Percent-Encoding) は `pct-encoded` の hex について
        // 大文字小文字を等価とするため、`UppercaseHex` は適用しない。
        let (Some(high), Some(low)) = (hex_nibble(bytes[1]), hex_nibble(bytes[2])) else {
            return Err(NameParseError::InvalidEscape);
        };
        return Ok(((high << 4) | low, 3));
    }
    if percent == PercentEncoding::Allowed && is_uri_data_byte(b) {
        // ABNF が生のまま許す非リテラル文字 (`.` エスケープの対象外)
        return Ok((b, 1));
    }
    // リテラル / `.` + 小文字 hex / (Allowed なら) `%XX` と ABNF の生文字の
    // いずれでもないバイト (裸の `-`、`?`、`&`、非 ASCII、制御文字など)
    Err(NameParseError::InvalidEscape)
}

/// draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) 表現の
/// 単一フィールドを binary バイト列へデコードする (同節の MUST を厳格に適用)
fn decode_field(bytes: &[u8], percent: PercentEncoding) -> Result<Vec<u8>, NameParseError> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (decoded, consumed) = decode_field_unit(rest, percent)?;
        out.push(decoded);
        rest = &rest[consumed..];
    }
    Ok(out)
}

/// 単一フィールドをデコードした結果のバイト長を、バイト列を確保せずに求める
///
/// 合計長の事前検証に使う。デコードの規則とエラーは [`decode_field`] と同じである。
fn decoded_field_len(bytes: &[u8], percent: PercentEncoding) -> Result<usize, NameParseError> {
    let mut len = 0usize;
    let mut rest = bytes;
    while !rest.is_empty() {
        let (_, consumed) = decode_field_unit(rest, percent)?;
        len += 1;
        rest = &rest[consumed..];
    }
    Ok(len)
}

/// draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) の MUST を厳格に適用してシリアライズ文字列を namespace タプル + track name へパースする
pub fn parse_name(s: &str) -> Result<(TrackNamespace, Vec<u8>), NameParseError> {
    parse_name_inner(s, PercentEncoding::Forbidden)
}

/// MSF URI の track-identifier 用に、URI 層の `%XX` もデータバイトとして受理してパースする
///
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の `track-identifier`
/// は `pchar-no-amp / "/"` であり、RFC 3986 §2.1 (Percent-Encoding) の `pct-encoded` を
/// 含む。`?` は同節が `%3F` として percent-encode することを求めるため、`%3F` は
/// 0x3F (`?`) のデータバイトになる。構造 (フィールド区切りの `-` のラン) は生の文字列で
/// 確定するため、`%2D` は区切りではなくデータバイト 0x2D になる
/// (RFC 3986 §2.4 (When to Encode or Decode) の「コンポーネントを分離してから decode する」
/// と「同じ文字列を 2 回 decode しない」を満たす)。
///
/// `%XX` の octet には [`NameParseError::RedundantEncoding`] / [`NameParseError::UppercaseHex`]
/// を適用しない (どちらも §8.8 の `.` + hex 表現に対する規則)。
pub fn parse_name_with_percent_encoding(
    s: &str,
) -> Result<(TrackNamespace, Vec<u8>), NameParseError> {
    parse_name_inner(s, PercentEncoding::Allowed)
}

/// `parse_name` / `parse_name_with_percent_encoding` の共通実装
fn parse_name_inner(
    s: &str,
    percent: PercentEncoding,
) -> Result<(TrackNamespace, Vec<u8>), NameParseError> {
    let bytes = s.as_bytes();

    // 境界 `--` (ハイフンの極大連続ラン長 2) を一意に特定する。
    // ラン長 1 = namespace 区切り、ラン長 2 = 境界、ラン長 3 以上 = 不正 (draft-ietf-moq-transport-23 §8.8 (Representing Namespace and Track Names) 不変条件)。
    let mut boundary: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'-' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'-' {
            i += 1;
        }
        match i - start {
            1 => {} // namespace 区切り。namespace 部の分割で処理する
            2 => {
                if boundary.is_some() {
                    return Err(NameParseError::MultipleSeparators);
                }
                boundary = Some(start);
            }
            _ => return Err(NameParseError::MultipleSeparators),
        }
    }
    let boundary = boundary.ok_or(NameParseError::MissingSeparator)?;

    let ns_part = &bytes[..boundary];
    let track_part = &bytes[boundary + 2..];

    // バイト列を確保する前に、デコードせずに track name と namespace の合計長と
    // フィールド数を検証する。長大な入力で全フィールドを Vec 化してから拒否するのを
    // 避けるためである。エラーの優先順位は従来どおり (構造 → track name のデコード →
    // namespace の空フィールド・デコード → 合計長 → フィールド数)
    // 裸の `-` を含む想定外バイトは decoded_field_len が InvalidEscape で弾く
    let track_len = decoded_field_len(track_part, percent)?;

    // namespace 部を `-` で分割して各フィールドの長さを数える。
    // ns_part が空文字列なら 0 フィールド (空フィールド 1 個と混同しない)。
    let mut ns_len = 0usize;
    let mut field_count = 0usize;
    if !ns_part.is_empty() {
        for field_bytes in ns_part.split(|&b| b == b'-') {
            if field_bytes.is_empty() {
                return Err(NameParseError::EmptyNamespaceField);
            }
            ns_len += decoded_field_len(field_bytes, percent)?;
            field_count += 1;
        }
    }

    // draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name (namespace + track name) の合計は
    // 4096 バイト以下。
    // parse_name は `TrackNamespace` を返すため (型不変条件で namespace 単独の 4096 / 32 フィールド制約は
    // 必ず満たす)、Full Track Name 制約の範囲内で動作する。合計長は `TrackNamespace::new` が見ない
    // (namespace 単独しか見ない) ため、ここで合計を検証する。`new` の namespace 単独 4096 検査は、この
    // 合計検査を通過した時点で namespace 単独も 4096 以下が保証されるため発火しない。
    if ns_len + track_len > MAX_TRACK_NAME_LENGTH {
        return Err(NameParseError::FullNameTooLong);
    }

    // フィールド数の上限を、確保の前に検証する
    if field_count > MAX_NAMESPACE_FIELDS {
        return Err(NameParseError::InvalidNamespace);
    }

    // 検証済みなので、ここからのデコードは必ず成功する
    let track_name = decode_field(track_part, percent)?;
    let mut fields = Vec::new();
    if !ns_part.is_empty() {
        for field_bytes in ns_part.split(|&b| b == b'-') {
            fields.push(decode_field(field_bytes, percent)?);
        }
    }

    // フィールド数 (<=32) を TrackNamespace::new で検証する。空フィールドと合計長は上で検証済みのため、
    // ここで返り得るエラーはフィールド数超過のみ。draft-ietf-moq-transport-23 §8.7 (Track
    // Namespace Structure) の wire 制約 (INVALID_TRACK_NAMESPACE) の意味は持ち込まず
    // NameParseError::InvalidNamespace へ写像する。
    let namespace = TrackNamespace::new(fields).map_err(|_| NameParseError::InvalidNamespace)?;

    Ok((namespace, track_name))
}
