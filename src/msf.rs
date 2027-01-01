//! MOQT Streaming Format (MSF) 実装
//!
//! draft-ietf-moq-msf-02 と draft-ietf-moq-cmsf-02 に基づく。
//! カタログ、メディアタイムライン、イベントタイムラインの JSON エンコード/デコードを提供する。
//!
//! # カタログの種類
//! - Full catalog: `{"version":"draft-02","tracks":[...]}` 形式
//! - Delta update: `{"deltaUpdate":[...]}` 形式
//!
//! # 注意
//! カタログトラックのトラック名は "catalog" でなければならない (draft-ietf-moq-msf-02 §5 (Catalog))。

use base64ct::{Base64, Encoding};

use crate::error::MessageError;
use crate::loc::{PROP_AUDIO_CONFIG, PROP_VIDEO_CONFIG};
use crate::message::common::{
    Location, MAX_TRACK_NAME_LENGTH, TrackNamespace, validate_full_track_name,
};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use nojson::{DisplayJson, JsonFormatter};

/// MSF URI / fragment のパース (draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation))
pub mod uri;

/// MOQLOG の Log track payload (draft-jennings-moq-log-04)
pub mod log;

/// MOQMETRICS の Metrics track payload (draft-jennings-moq-metrics-03)
pub mod metrics;

/// MSF_COMPRESSION property の解決 (draft-ietf-moq-msf-02 §12.1)
pub mod compression;

/// publisher 側のカタログ組み立て (draft-ietf-moq-msf-02 §5)
pub mod catalog_builder;

/// 映像 Group の境界と Group ID の採番
/// (draft-ietf-moq-transport-23 §9.19.19 / draft-ietf-moq-msf-02 §6.1)
pub mod group;

/// 受信したカタログ Object の適用状態 (draft-ietf-moq-msf-02 §5)
pub mod receiver;

/// 受信した音声 / 映像 Object の配送順と購読境界の判定
pub mod delivery_order;

/// カタログから購読する track を選ぶ規則 (draft-ietf-moq-msf-02 §4.1 / §5.2)
pub mod selection;

/// multi-variant track switching の packaging 検証と切替判定
/// (draft-ietf-moq-msf-02 §4.3 / §6.3)
pub mod variant;

/// 対応 MSF バージョン (draft-ietf-moq-msf-02 §5.1.1 (MSF version))
///
/// draft-ietf-moq-msf-02 §5.1.1 (MSF version): version は JSON Type: String である。
/// IETF Internet-Draft 利用時は "draft-XX" 形式を使う。
/// この仕様は将来変更される可能性がある。
pub const MSF_VERSION: &str = "draft-02";

/// FairPlay Streaming の DRM システム ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): このシステム ID の entry は
/// `certURL` を必須とする。
pub const CMSF_FAIRPLAY_SYSTEM_ID: &str = "94ce86fb-07ff-4f43-adb8-93d2fa968ca2";

/// Widevine の DRM システム ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH) はライセンス取得に PSSH データを要する DRM
/// システムの例として Widevine と PlayReady を名指しし、`pssh` を SHOULD とする。
const CMSF_WIDEVINE_SYSTEM_ID: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";

/// PlayReady の DRM システム ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH) は Widevine と並べて PlayReady を名指しする。
const CMSF_PLAYREADY_SYSTEM_ID: &str = "9a04f079-9840-4286-ab92-e65be0885f95";

/// DASH-IF Clear Key の DRM システム ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12 / §5.4)
///
/// draft-ietf-moq-cmsf-02 §5.4 (ClearKey content protection) は、カタログの
/// `drmSystem.systemID` にこの値を MUST で設定する。PSSH box に載せる
/// [`CMSF_COMMON_SYSTEM_ID`] とは別の値である。
pub const CMSF_CLEARKEY_SYSTEM_ID: &str = "e2719d58-a985-b3c9-781a-b030af78d30e";

/// ClearKey の PSSH box に載せる W3C Common SystemID
/// (draft-ietf-moq-cmsf-02 §5.4 (ClearKey content protection))
///
/// draft-ietf-moq-cmsf-02 §5.4 は ClearKey の `pssh` に version 1、この Common SystemID、
/// `defaultKID` の KID リストを持つ PSSH box を置くことを SHOULD とする。この値は PSSH
/// 形式を識別するものであり、ClearKey という DRM システムの ID ではない
/// (§5.2.1.4.1 Table 12)。
pub const CMSF_COMMON_SYSTEM_ID: &str = "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b";

/// moq-secure-objects が定義する cipher suite (draft-ietf-moq-msf-02 §5.2.39 (Cipher suite))
const SUPPORTED_CIPHER_SUITES: [&str; 3] = [
    "aes-128-gcm-sha256",
    "aes-256-gcm-sha512",
    "aes-128-ctr-hmac-sha256-80",
];

/// カタログトラックの Track Name (draft-ietf-moq-msf-02 §5 (Catalog))
///
/// "The catalog track MUST have a case-sensitive Track Name of 'catalog'."
/// この仕様は将来変更される可能性がある。
pub const MSF_CATALOG_TRACK_NAME: &[u8] = b"catalog";

/// カタログの namespace 文字列を MOQT の Track Namespace に変換する
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace): カタログの `namespace` は JSON 文字列で、
/// `/` (U+002F) が Track Namespace Field の区切りである。JSON デコード後の文字列を `/` で
/// 分割した各 substring が、順に Track Namespace Field の UTF-8 バイト列になる
/// (§11.2.1 (Producing bytes from a JSON string))。
///
/// 1 〜 32 fields、各 field は非空、全体で 4,096 バイト以下でなければならない (§5.2.2 /
/// draft-ietf-moq-transport-23 §8.7)。空文字列、先頭・末尾・連続する `/`、33 fields 以上、
/// NUL を含む文字列は `InvalidCatalog` にする。この仕様は将来変更される可能性がある。
///
/// # Errors
///
/// - 空文字列 / 空の field / 33 fields 以上 / NUL を含む: `InvalidCatalog`
/// - 4,096 バイトを超える: `InvalidCatalog`
pub fn parse_catalog_namespace(value: &str) -> Result<TrackNamespace, MessageError> {
    if value.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "namespace MUST NOT be empty".to_string(),
        ));
    }
    // §11.2.1: NUL はカタログの名前に含めてはならない (MUST NOT)
    if value.contains('\0') {
        return Err(MessageError::InvalidCatalog(
            "namespace MUST NOT contain U+0000".to_string(),
        ));
    }
    // `/` で分割した各 substring が Track Namespace Field になる。境界の空 substring や
    // 33 fields 以上は §5.2.2 の MUST 違反であり、`TrackNamespace::new` に渡す前に明示的に
    // 拒否して、MOQT の INVALID_TRACK_NAMESPACE ではなくカタログ不正として扱う
    let fields = value
        .split('/')
        .map(|field| field.as_bytes().to_vec())
        .collect::<Vec<_>>();
    if fields.len() > 32 {
        return Err(MessageError::InvalidCatalog(
            "namespace MUST contain at most 32 fields".to_string(),
        ));
    }
    if fields.iter().any(Vec::is_empty) {
        return Err(MessageError::InvalidCatalog(
            "namespace field MUST NOT be empty".to_string(),
        ));
    }
    TrackNamespace::new(fields)
        .map_err(|_| MessageError::InvalidCatalog("namespace exceeds 4096 bytes".to_string()))
}

/// MOQT の Track Namespace をカタログの namespace 文字列に変換する
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace): 各 Track Namespace Field を UTF-8 として
/// `/` で連結する。カタログは名前を JSON 文字列でしか表現できないため、UTF-8 でない field
/// (§11.2.3 (Consuming names received from MOQT) の写像は部分関数)、NUL を含む field
/// (§11.2.1)、`/` を含む field (§5.2.2 の区切り規則) は表現できず `InvalidCatalog` になる。
/// この仕様は将来変更される可能性がある。
///
/// # Errors
///
/// - field が 0 個: `InvalidCatalog`
/// - UTF-8 でない field / NUL を含む field / `/` を含む field: `InvalidCatalog`
pub fn serialize_catalog_namespace(namespace: &TrackNamespace) -> Result<String, MessageError> {
    if namespace.fields().is_empty() {
        return Err(MessageError::InvalidCatalog(
            "namespace MUST contain at least one field".to_string(),
        ));
    }
    let mut out = String::new();
    for (index, field) in namespace.fields().iter().enumerate() {
        let text = core::str::from_utf8(field).map_err(|_| {
            MessageError::InvalidCatalog("namespace field is not valid UTF-8".to_string())
        })?;
        if text.contains('\0') {
            return Err(MessageError::InvalidCatalog(
                "namespace field MUST NOT contain U+0000".to_string(),
            ));
        }
        if text.contains('/') {
            return Err(MessageError::InvalidCatalog(
                "namespace field MUST NOT contain '/'".to_string(),
            ));
        }
        if index > 0 {
            out.push('/');
        }
        out.push_str(text);
    }
    Ok(out)
}

/// カタログの track name 文字列を MOQT の Track Name バイト列に変換する
///
/// draft-ietf-moq-msf-02 §5.2.3 (Track name) / §11.2.1 (Producing bytes from a JSON string):
/// JSON デコード済みの文字列を UTF-8 のバイト列にする。空文字列と NUL は禁止される
/// (§5.2.3 MUST NOT / §11.2.1 MUST NOT)。JSON パーサが未対サロゲートを拒否するため、
/// ここに到達する `String` は常に Unicode scalar value の列である。この仕様は将来変更される
/// 可能性がある。
///
/// # Errors
///
/// - 空文字列: `InvalidCatalog`
/// - NUL を含む: `InvalidCatalog`
pub fn catalog_track_name_bytes(name: &str) -> Result<Vec<u8>, MessageError> {
    if name.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "track name MUST NOT be empty".to_string(),
        ));
    }
    if name.contains('\0') {
        return Err(MessageError::InvalidCatalog(
            "track name MUST NOT contain U+0000".to_string(),
        ));
    }
    Ok(name.as_bytes().to_vec())
}

/// カタログの Full Track Name が MOQT の長さ制約を満たすことを検証する
///
/// draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の長さは
/// Track Namespace の全 field の長さと Track Name の長さの合計で、上限は 4,096 バイトである。
/// 超過はカタログ不正 (`InvalidCatalog`) として扱い、購読要求の構築時に初めて
/// `FieldLengthExceeded` になる状態を避ける。
///
/// `namespace` が `None` の場合は継承先が不明なため、Track Name 単体の長さだけを検証する。
/// 長さの計算と上限定数は [`crate::message::common::validate_full_track_name`] と共有する。
fn validate_catalog_full_track_name(
    namespace: Option<&TrackNamespace>,
    name: &[u8],
) -> Result<(), MessageError> {
    match namespace {
        Some(namespace) => validate_full_track_name(namespace, name).map_err(|error| {
            MessageError::InvalidCatalog(format!("full track name exceeds 4096 bytes: {error}"))
        }),
        None if name.len() > MAX_TRACK_NAME_LENGTH => Err(MessageError::InvalidCatalog(
            "full track name exceeds 4096 bytes".to_string(),
        )),
        None => Ok(()),
    }
}

/// nojson のパースエラーを MessageError に変換する
impl From<nojson::JsonParseError> for MessageError {
    fn from(e: nojson::JsonParseError) -> Self {
        MessageError::InvalidCatalog(format!("JSON parse error at position {}", e.position()))
    }
}

/// JSON 整数値を u64 としてパースする
fn parse_u64(v: nojson::RawJsonValue<'_, '_>) -> Result<u64, nojson::JsonParseError> {
    v.as_integer_str()?.parse::<u64>().map_err(|e| v.invalid(e))
}

/// JSON の数値表現を数学的な整数としてパースする
///
/// `2002`, `2002.0`, `2.002e3`, `2002e0`, `100e-2` のように値が整数なら字句形式に
/// 関わらず受理し、`2002.5`, `1e-1` のような非整数は拒否する。f64 を経由しないため、
/// 2^53 を超える整数でも精度落ちしない。i128 の範囲を超える値は `None` を返す。
fn parse_integer_string(s: &str) -> Option<i128> {
    let (negative, rest) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (rest, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (mantissa, ""),
    };
    let mut digits = String::new();
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some(0);
    }
    let exponent = exponent.checked_sub(frac_part.len() as i64)?;
    let (digits, zeros) = if exponent >= 0 {
        (trimmed.to_string(), exponent)
    } else {
        let drop = usize::try_from(-exponent).ok()?;
        if drop > trimmed.len() {
            return None;
        }
        let (keep, removed) = trimmed.split_at(trimmed.len() - drop);
        if !removed.bytes().all(|b| b == b'0') {
            return None;
        }
        if keep.is_empty() {
            return Some(0);
        }
        (keep.to_string(), 0)
    };
    let mut value: i128 = 0;
    for b in digits.bytes() {
        value = value.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
    }
    for _ in 0..zeros {
        value = value.checked_mul(10)?;
    }
    Some(if negative { -value } else { value })
}

/// 時刻フィールド用に、数学的な整数として JSON 数値をパースする
fn parse_integer_value(v: nojson::RawJsonValue<'_, '_>) -> Result<i128, nojson::JsonParseError> {
    let s = v.as_number_str()?;
    parse_integer_string(s).ok_or_else(|| v.invalid("number must be an integer"))
}

/// 時刻フィールド用に、非負の整数 (u64 範囲) として JSON 数値をパースする
fn parse_timestamp_u64(v: nojson::RawJsonValue<'_, '_>) -> Result<u64, nojson::JsonParseError> {
    let value = parse_integer_value(v)?;
    u64::try_from(value).map_err(|_| v.invalid("timestamp must be in u64 range"))
}

/// メディア PTS 用に、符号付きの整数 (i64 範囲) として JSON 数値をパースする
fn parse_media_pts_i64(v: nojson::RawJsonValue<'_, '_>) -> Result<i64, nojson::JsonParseError> {
    let value = parse_integer_value(v)?;
    i64::try_from(value).map_err(|_| v.invalid("media PTS must be in i64 range"))
}

/// JSON 数値を有限の f64 としてパースする
///
/// 非有限値 (infinity / NaN) は JSON の数値として不正なため拒否する (RFC 8259 §6 (Numbers))。
fn parse_finite_f64(v: nojson::RawJsonValue<'_, '_>) -> Result<f64, nojson::JsonParseError> {
    let f = v
        .as_number_str()?
        .parse::<f64>()
        .map_err(|e| v.invalid(e))?;
    if !f.is_finite() {
        return Err(v.invalid("f64 field must be finite"));
    }
    Ok(f)
}

/// RFC 5646 §2.1 (Syntax) の `irregular` (grandfathered) タグの固定リスト
///
/// 同節が "These tags were registered under \[RFC3066\] and are a fixed list that can never
/// change." と述べる固定リストの一部であり、IANA Language Subtag Registry の更新では増えない
/// (この文は `regular` と `irregular` を合わせた grandfathered タグ全体について述べており、
/// `irregular` はその一部である)。
/// 値は同節の ABNF の表記のまま (正規表記) とし、一次資料と目視で照合できるようにする。
/// ABNF は大文字小文字を区別しないため、比較は ASCII 大文字小文字を無視する
/// (RFC 5646 §2.1.1 (Formatting of Language Tags))。
const LANG_IRREGULAR_TAGS: [&str; 17] = [
    "en-GB-oed",
    "i-ami",
    "i-bnn",
    "i-default",
    "i-enochian",
    "i-hak",
    "i-klingon",
    "i-lux",
    "i-mingo",
    "i-navajo",
    "i-pwn",
    "i-tao",
    "i-tay",
    "i-tsu",
    "sgn-BE-FR",
    "sgn-BE-NL",
    "sgn-CH-DE",
];

/// RFC 5646 §2.1 (Syntax) の `regular` (grandfathered) タグの固定リスト
const LANG_REGULAR_TAGS: [&str; 9] = [
    "art-lojban",
    "cel-gaulish",
    "no-bok",
    "no-nyn",
    "zh-guoyu",
    "zh-hakka",
    "zh-min",
    "zh-min-nan",
    "zh-xiang",
];

/// lang フィールドが RFC 5646 §2.1 (Syntax) の Language-Tag ABNF に一致するかを検証する
///
/// draft-ietf-moq-msf-02 §5.2.33 (Language): lang は BCP 47 言語タグでなければならない (MUST)。
/// IANA Language Subtag Registry との照合は行わない (構文のみを検証する)。
fn validate_lang_tag(lang: &str) -> Result<(), MessageError> {
    fn is_alpha(subtag: &str) -> bool {
        !subtag.is_empty() && subtag.bytes().all(|byte| byte.is_ascii_alphabetic())
    }
    fn is_alphanum(subtag: &str) -> bool {
        !subtag.is_empty() && subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }
    fn invalid(lang: &str) -> MessageError {
        MessageError::InvalidCatalog(format!("invalid language tag '{lang}'"))
    }

    if LANG_IRREGULAR_TAGS
        .iter()
        .chain(LANG_REGULAR_TAGS.iter())
        .any(|tag| tag.eq_ignore_ascii_case(lang))
    {
        return Ok(());
    }

    let parts: Vec<&str> = lang.split('-').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(invalid(lang));
    }
    let primary = parts[0];

    // RFC 5646 の privateuse の ABNF: privateuse = "x" 1*("-" (1*8alphanum))
    if primary.eq_ignore_ascii_case("x") {
        if parts.len() < 2
            || parts[1..]
                .iter()
                .any(|part| part.len() > 8 || !is_alphanum(part))
        {
            return Err(invalid(lang));
        }
        return Ok(());
    }

    // RFC 5646 の language の ABNF: language = 2*3ALPHA ["-" extlang] / 4ALPHA / 5*8ALPHA
    if !is_alpha(primary) || !(2..=8).contains(&primary.len()) {
        return Err(invalid(lang));
    }
    let mut index = 1;
    if primary.len() <= 3 {
        // RFC 5646 の extlang の ABNF: extlang = 3ALPHA *2("-" 3ALPHA)
        for _ in 0..3 {
            if index < parts.len() && parts[index].len() == 3 && is_alpha(parts[index]) {
                index += 1;
            } else {
                break;
            }
        }
    }
    // RFC 5646 の script の ABNF: script = 4ALPHA
    if index < parts.len() && parts[index].len() == 4 && is_alpha(parts[index]) {
        index += 1;
    }
    // RFC 5646 の region の ABNF: region = 2ALPHA / 3DIGIT
    if index < parts.len()
        && ((parts[index].len() == 2 && is_alpha(parts[index]))
            || (parts[index].len() == 3 && parts[index].bytes().all(|byte| byte.is_ascii_digit())))
    {
        index += 1;
    }
    // RFC 5646 の variant の ABNF: variant = 5*8alphanum / (DIGIT 3alphanum)
    while index < parts.len()
        && ((5..=8).contains(&parts[index].len()) && is_alphanum(parts[index])
            || (parts[index].len() == 4
                && parts[index].as_bytes()[0].is_ascii_digit()
                && parts[index]
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric())))
    {
        index += 1;
    }
    // RFC 5646 の extension の ABNF: extension = singleton 1*("-" (2*8alphanum))
    while index < parts.len()
        && parts[index].len() == 1
        && is_alphanum(parts[index])
        && !parts[index].eq_ignore_ascii_case("x")
    {
        index += 1;
        let start = index;
        while index < parts.len()
            && (2..=8).contains(&parts[index].len())
            && is_alphanum(parts[index])
        {
            index += 1;
        }
        if index == start {
            return Err(invalid(lang));
        }
    }
    // RFC 5646 の privateuse の ABNF: privateuse = "x" 1*("-" (1*8alphanum))
    if index < parts.len() && parts[index].eq_ignore_ascii_case("x") {
        index += 1;
        let start = index;
        while index < parts.len() && parts[index].len() <= 8 && is_alphanum(parts[index]) {
            index += 1;
        }
        if index == start {
            return Err(invalid(lang));
        }
    }
    if index != parts.len() {
        return Err(invalid(lang));
    }
    Ok(())
}

/// 生 JSON バイト列をそのまま出力するラッパー
struct RawJsonBytes<'a>(&'a [u8]);

impl DisplayJson for RawJsonBytes<'_> {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        let s = core::str::from_utf8(self.0).map_err(|_| core::fmt::Error)?;
        write!(f.inner_mut(), "{s}")
    }
}

// ─── パブリック型定義 ─────────────────────────────────────────────────────────

/// MSF パッケージングタイプ (draft-ietf-moq-msf-02 §5.2.4 (Packaging))
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MsfPackaging {
    /// LOC パッケージング ("loc")
    Loc,
    /// メディアタイムライン ("mediatimeline")
    MediaTimeline,
    /// イベントタイムライン ("eventtimeline")
    EventTimeline,
    /// moqlog のカタログトラック ("moqlog")
    MoqLog,
    /// moqmetrics のカタログトラック ("moqmetrics")
    MoqMetrics,
    /// 別のカタログトラックを参照するカタログ ("catalog")
    ///
    /// draft-ietf-moq-msf-02 §5.2.4 (Packaging) の Table 5 が追加した値。トップレベルの
    /// カタログトラックだけが Track Name "catalog" を持つ必要がある (Appendix A.1.3)。
    Catalog,
    /// CMAF パッケージング ("cmaf")
    ///
    /// draft-ietf-moq-cmsf-02 §3.7.1 (CMAF packaging type) の Table 2 が MSF の許容値に
    /// 追加した値。CMAF でパッケージしたメディアを MSF のカタログ・タイムライン・ABR の
    /// 枠組みで運ぶ。cmaf の track は initRef を必須とし、参照先の initDataList entry が
    /// inline または track-property でなければならない (§3.1)。object-property は
    /// 使用できない (§3.1)。packagingMetadata の streamMapping キーで Object から
    /// Subgroup への割り当てを通知する (§3.5 / §3.7.3)。
    /// この仕様は将来変更される可能性がある。
    Cmaf,
    /// Low Overhead CMAF パッケージング ("locmaf")
    ///
    /// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) の Table 1 が MSF の許容値に
    /// 追加した値。CMAF chunk を MOQT Object の payload として運ぶ低遅延向けの packaging で
    /// ある。cmaf と同じく CMSF カタログ専用であり、素の MSF カタログでは使わない (§5)。
    /// カタログの version から CMSF カタログかどうかは判定できないため、その組み合わせは
    /// 検証しない。
    /// locmaf の track は initRef を必須とし、参照先の initDataList entry の type は問わない
    /// (§5, §6)。packagingMetadata の version キーは encode 時に必須である (§5)。
    /// decode は version の有無や値でカタログを拒否しない (未対応 version を購読しない判定は
    /// 購読側の責務である)。
    /// この仕様は将来変更される可能性がある。
    Locmaf,
}

impl MsfPackaging {
    fn as_str(&self) -> &str {
        match self {
            Self::Loc => "loc",
            Self::MediaTimeline => "mediatimeline",
            Self::EventTimeline => "eventtimeline",
            Self::MoqLog => "moqlog",
            Self::MoqMetrics => "moqmetrics",
            Self::Catalog => "catalog",
            Self::Cmaf => "cmaf",
            Self::Locmaf => "locmaf",
        }
    }

    /// draft-ietf-moq-msf-02 §5.2.4 (Packaging): 許容値は loc / mediatimeline /
    /// eventtimeline / moqlog / moqmetrics / catalog
    /// draft-ietf-moq-cmsf-02 §3.7.1 (CMAF packaging type): cmaf を追加する
    /// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf を追加する
    /// この仕様は将来変更される可能性がある。
    fn from_packaging_str(s: &str) -> Result<Self, MessageError> {
        match s {
            "loc" => Ok(Self::Loc),
            "mediatimeline" => Ok(Self::MediaTimeline),
            "eventtimeline" => Ok(Self::EventTimeline),
            "moqlog" => Ok(Self::MoqLog),
            "moqmetrics" => Ok(Self::MoqMetrics),
            "catalog" => Ok(Self::Catalog),
            "cmaf" => Ok(Self::Cmaf),
            // Shaka Player は CMSF の旧称 `chunk-per-object` を cmaf として扱う。仕様上の
            // 値は `cmaf` だけだが、旧称で公開されたカタログも同じ packaging として
            // decode し、encode は `cmaf` に正規化する
            "chunk-per-object" => Ok(Self::Cmaf),
            "locmaf" => Ok(Self::Locmaf),
            other => Err(MessageError::InvalidCatalog(format!(
                "unknown packaging value '{other}'"
            ))),
        }
    }
}

/// packaging の Object から MOQT Stream への割り当てモード
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging metadata):
/// publisher は `packagingMetadata` の `streamMapping` キーで `group` または `object` を通知する。
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging metadata) は、
/// cmaf packaging の track にも同じキーと値を定義する。キーがない場合は `group` と仮定する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMapping {
    /// 1 Group を 1 Subgroup に載せる ("group")
    Group,
    /// 1 Object を 1 Subgroup に載せる ("object")
    Object,
}

impl StreamMapping {
    /// `packagingMetadata` の `streamMapping` 値として書き出す文字列を返す
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) と
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) の許容値は `group` / `object` である。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Object => "object",
        }
    }

    /// `packagingMetadata` の `streamMapping` 値を解釈する
    ///
    /// 値がない場合は `Group`、`group` / `object` 以外は `InvalidCatalog`。
    fn from_value(value: Option<&str>) -> Result<Self, MessageError> {
        match value {
            None | Some("group") => Ok(Self::Group),
            Some("object") => Ok(Self::Object),
            Some(other) => Err(MessageError::InvalidCatalog(format!(
                "unknown streamMapping value '{other}'"
            ))),
        }
    }
}

/// 初期化データの種別 (draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List))
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MsfInitDataKind {
    /// インライン Base64 ("inline")
    Inline,
    /// Track property の type ("track-property")
    TrackProperty,
    /// Object property の type ("object-property")
    ObjectProperty,
}

impl DisplayJson for MsfInitDataKind {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        match self {
            Self::Inline => f.value("inline"),
            Self::TrackProperty => f.value("track-property"),
            Self::ObjectProperty => f.value("object-property"),
        }
    }
}

impl MsfInitDataKind {
    fn from_init_data_kind_str(s: &str) -> Result<Self, MessageError> {
        match s {
            "inline" => Ok(Self::Inline),
            "track-property" => Ok(Self::TrackProperty),
            "object-property" => Ok(Self::ObjectProperty),
            other => Err(MessageError::InvalidCatalog(format!(
                "unknown initData type '{other}'"
            ))),
        }
    }
}

/// 初期化データエントリ (draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List))
#[derive(Debug, Clone, PartialEq)]
pub struct MsfInitData {
    /// エントリを識別する ID (draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List))
    pub id: String,
    /// 初期化データの種別 (JSON key "type")
    pub kind: MsfInitDataKind,
    /// 初期化データ (draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List))
    pub data: String,
}

impl DisplayJson for MsfInitData {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("id", self.id.as_str())?;
            // JSON key は "type" だが Rust 予約語のためフィールド名は kind としている
            f.member("type", self.kind)?;
            f.member("data", self.data.as_str())
        })
    }
}

/// ターゲットバッファ情報 (draft-ietf-moq-msf-02 §5.2.10 (Buffers))
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MsfBuffers {
    /// ターゲットバッファ ms
    pub target: Option<u64>,
    /// 最小バッファ ms
    pub min: Option<u64>,
    /// 最大バッファ ms
    pub max: Option<u64>,
}

impl DisplayJson for MsfBuffers {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            if let Some(v) = self.target {
                f.member("target", v)?;
            }
            if let Some(v) = self.min {
                f.member("min", v)?;
            }
            if let Some(v) = self.max {
                f.member("max", v)?;
            }
            Ok(())
        })
    }
}

/// メディアタイムラインテンプレート (draft-ietf-moq-msf-02 §5.2.16 (Template) / §7.4.1 (Template Format))
///
/// 6 要素は必須であり指定順に現れる。計算式は §7.4.1 に従う。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MsfTemplate {
    /// 先頭エントリのメディア PTS ms (i64 の整数。負値を許す)
    pub start_media_time: i64,
    /// メディア PTS の間隔 ms (i64。負値を許す)
    pub delta_media_time: i64,
    /// 先頭エントリの Group ID
    pub start_group_id: u64,
    /// 先頭エントリの Object ID
    pub start_object_id: u64,
    /// Group ID の間隔
    pub delta_group_id: u64,
    /// Object ID の間隔
    pub delta_object_id: u64,
    /// 先頭エントリのウォールクロック ms (不明な場合は 0)
    pub start_wallclock: u64,
    /// ウォールクロックの間隔 ms (不明な場合は 0)
    pub delta_wallclock: u64,
}

impl DisplayJson for MsfTemplate {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.array(|f| {
            f.element(self.start_media_time)?;
            f.element(self.delta_media_time)?;
            f.element(nojson::array(|f| {
                f.element(self.start_group_id)?;
                f.element(self.start_object_id)
            }))?;
            f.element(nojson::array(|f| {
                f.element(self.delta_group_id)?;
                f.element(self.delta_object_id)
            }))?;
            f.element(self.start_wallclock)?;
            f.element(self.delta_wallclock)
        })
    }
}

impl MsfTemplate {
    /// n 番目 (0 始まり) のエントリを求める
    ///
    /// draft-ietf-moq-msf-02 §7.4.1 の計算式に従う。4 系列のいずれかが overflow した場合は
    /// 全体を `None` とする (仕様式に overflow 定義がないための防御的扱い)。
    pub fn resolve_entry(&self, n: u64) -> Option<MsfMediaTimelineEntry> {
        let n = i128::from(n);
        let media_time = i128::from(self.delta_media_time)
            .checked_mul(n)?
            .checked_add(i128::from(self.start_media_time))?;
        let media_time = i64::try_from(media_time).ok()?;
        let n = n as u128;
        let group_id = u128::from(self.delta_group_id)
            .checked_mul(n)?
            .checked_add(u128::from(self.start_group_id))?;
        let group_id = u64::try_from(group_id).ok()?;
        let object_id = u128::from(self.delta_object_id)
            .checked_mul(n)?
            .checked_add(u128::from(self.start_object_id))?;
        let object_id = u64::try_from(object_id).ok()?;
        let wallclock_ms = u128::from(self.delta_wallclock)
            .checked_mul(n)?
            .checked_add(u128::from(self.start_wallclock))?;
        let wallclock_ms = u64::try_from(wallclock_ms).ok()?;
        Some(MsfMediaTimelineEntry {
            pts_ms: media_time,
            group_id,
            object_id,
            wallclock_ms,
        })
    }
}

/// 認可情報エントリ (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))
///
/// 値は scheme 固有であり、任意の JSON 値を生保持する (string / object を含む)。
/// §5.2.42 本文は configuration object と述べるが、§5.2.43 と §5.6.15 の例は
/// 文字列値 (`"%token%"` 等) を使うため、両方を受理する。
/// scheme 名の検証 (RDNN 等) は行わない。
///
/// `value_raw` は単独の JSON 値でなければならず、`MsfCatalogDocument::encode` で検証する。
/// 不正値を手構築すると `encode` が `InvalidCatalog` で失敗するため、単一 JSON 値にすること。
/// 空 object は `Some` の空 `Vec` として保持する。同一 scheme の重複は RFC 8259 §4 の
/// 一意性に反するため decode / encode の両方で拒否する。
///
/// `value_raw` は §5.2.43 のとおり変数置換 (§5.4) を行った後の token の実値を含み得るため、`Debug` では値を伏せて
/// `value_raw_bytes` として長さだけを表示する。
#[derive(Clone, PartialEq)]
pub struct MsfAuthInfo {
    /// 認可 scheme 名
    pub scheme: String,
    /// scheme 固有値の生 JSON
    pub value_raw: Vec<u8>,
}

impl MsfAuthInfo {
    /// `cat` scheme の値を URI の `cat` パラメータと同じ規則で認可トークンのバイト列へ
    /// デコードする
    ///
    /// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) の `authInfo` と §5.2.43
    /// (Token Delivery via URI) の変数置換で配送された `cat` の値を扱う。Base64 の規則は
    /// §11.1.1 (Reserved fragment parameters) と draft-ietf-moq-c4m-02 §8.2.1 (CAT Token
    /// Type) に従う。draft 由来であり将来の改版で変わる可能性がある。
    ///
    /// `value_raw` は変数置換後の生 JSON 値である。`value_raw` が JSON 文字列でない場合、
    /// scheme が `cat` でない場合、Base64 としてデコードできない場合、デコード結果が空の
    /// 場合、percent-encoding が不正な場合は `None` を返す。認可トークンの実値はエラーや
    /// ログに含めない。
    pub fn cat_token_value(&self) -> Option<Vec<u8>> {
        if self.scheme != "cat" {
            return None;
        }
        let text = core::str::from_utf8(&self.value_raw).ok()?;
        let raw = nojson::RawJson::parse(text).ok()?;
        let value: String = raw.value().try_into().ok()?;
        crate::msf::uri::decode_cat_token(&value)
    }
}

impl core::fmt::Debug for MsfAuthInfo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self { scheme, value_raw } = self;
        f.debug_struct("MsfAuthInfo")
            .field("scheme", scheme)
            .field("value_raw_bytes", &value_raw.len())
            .finish()
    }
}

/// authInfo object の encode 用ラッパー
struct AuthInfoEntries<'a>(&'a [MsfAuthInfo]);

impl DisplayJson for AuthInfoEntries<'_> {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            for info in self.0 {
                f.member(info.scheme.as_str(), RawJsonBytes(&info.value_raw))?;
            }
            Ok(())
        })
    }
}

/// accessibility 記述子 (draft-ietf-moq-msf-02 §5.2.44 (Accessibility))
#[derive(Debug, Clone, PartialEq)]
pub struct MsfAccessibility {
    /// 記述子 scheme
    pub scheme: String,
    /// 記述子値
    pub value: String,
}

impl DisplayJson for MsfAccessibility {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("scheme", self.scheme.as_str())?;
            f.member("value", self.value.as_str())
        })
    }
}

/// MSF の depends 要素 (draft-ietf-moq-msf-02 §5.2.15 (Dependencies))
///
/// track name (JSON String) と renderGroup (JSON Number) のいずれかを表す。
/// この型への変更は公開 API の破壊的変更である。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsfDependency {
    /// 依存先の Track Name
    TrackName(String),
    /// 依存先の renderGroup 識別子
    RenderGroup(u64),
}

impl DisplayJson for MsfDependency {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        match self {
            Self::TrackName(value) => f.value(value.as_str()),
            Self::RenderGroup(value) => f.value(*value),
        }
    }
}

/// MSF トラックオブジェクト (draft-ietf-moq-msf-02 §5.2 (Track Object Fields))
///
/// `Debug` は機密値を伏せる。`track_base_key` (§5.2.41 の鍵材料) と `connection_uri`
/// (§11.4.2 のとおり token パラメータを含み得る endpoint URI) は、値の代わりにバイト長を
/// `Option<usize>` で表示する。`auth_info` は [`MsfAuthInfo`] の `Debug` で値を伏せる。
#[derive(Clone, PartialEq)]
pub struct MsfTrack {
    /// トラック名 (draft-ietf-moq-msf-02 §5.2.3 (Track name)) - 必須
    ///
    /// 空文字列は禁止され (§5.2.3 (Track name))、NUL は禁止される
    /// (§11.2.1 (Producing bytes from a JSON string))。
    pub name: String,
    /// トラックネームスペース (draft-ietf-moq-msf-02 §5.2.2 (Track namespace))
    ///
    /// `/` 区切りの JSON 文字列で、1 〜 32 個の非空 field を持ち、NUL を含まない。
    /// `None` のときはカタログトラックの MOQT Track Namespace を継承する。
    pub namespace: Option<String>,
    /// パッケージングタイプ (draft-ietf-moq-msf-02 §5.2.4 (Packaging)) - 必須
    pub packaging: MsfPackaging,
    /// パッケージング固有メタデータ (draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata))
    ///
    /// `;` 区切りの `key=value`。key / value に whitespace、`=`、`;` は含められない。
    /// `streamMapping` の値の解釈と既定値は [`MsfTrack::stream_mapping`] が扱う。
    pub packaging_metadata: Option<String>,
    /// イベントタイムラインタイプ (draft-ietf-moq-msf-02 §5.2.6 (Event timeline type)) - packaging=eventtimeline の場合必須
    pub event_type: Option<String>,
    /// トラックロール (draft-ietf-moq-msf-02 §5.2.7 (Track role))
    pub role: Option<String>,
    /// ライブフラグ (draft-ietf-moq-msf-02 §5.2.8 (Is Live)) - 必須
    pub is_live: bool,
    /// ターゲットレイテンシ ms (draft-ietf-moq-msf-02 §5.2.9 (Target latency))
    ///
    /// isLive=false の場合は無視され encode されない。
    pub target_latency: Option<u64>,
    /// ターゲットバッファ情報 (draft-ietf-moq-msf-02 §5.2.10 (Buffers))
    ///
    /// isLive=false の場合は無視され encode されない。
    pub buffers: Option<MsfBuffers>,
    /// トラックラベル (draft-ietf-moq-msf-02 §5.2.11 (Track label))
    pub label: Option<String>,
    /// レンダーグループ (draft-ietf-moq-msf-02 §5.2.12 (Render group))
    pub render_group: Option<u64>,
    /// オルタネートグループ (draft-ietf-moq-msf-02 §5.2.13 (Alternate group))
    pub alt_group: Option<u64>,
    /// アクセス可能ウィンドウ (draft-ietf-moq-msf-02 §5.2.45 (Accessible Window Time)) ミリ秒
    ///
    /// 同じ altGroup の track は、すべて値を持たないか、すべて同じ値を持たなければならない。
    pub accessible_window_time: Option<u64>,
    /// キーフレーム間隔 (draft-ietf-moq-msf-02 §5.2.46 (Keyframe Spacing))
    pub keyframe_spacing: Option<u64>,
    /// 初期化データ参照 (draft-ietf-moq-msf-02 §5.2.14 (Initialization reference))
    pub init_ref: Option<String>,
    /// 依存トラック / renderGroup 配列 (draft-ietf-moq-msf-02 §5.2.15 (Dependencies))
    pub depends: Vec<MsfDependency>,
    /// メディアタイムラインテンプレート (draft-ietf-moq-msf-02 §5.2.16 (Template))
    pub template: Option<MsfTemplate>,
    /// テンポラル ID (draft-ietf-moq-msf-02 §5.2.17 (Temporal ID))
    pub temporal_id: Option<u64>,
    /// スペーシャル ID (draft-ietf-moq-msf-02 §5.2.18 (Spatial ID))
    pub spatial_id: Option<u64>,
    /// コーデック (draft-ietf-moq-msf-02 §5.2.19 (Codec))
    pub codec: Option<String>,
    /// MIME タイプ (draft-ietf-moq-msf-02 §5.2.20 (Mimetype))
    pub mime_type: Option<String>,
    /// フレームレート fps (draft-ietf-moq-msf-02 §5.2.21 (Framerate))
    pub framerate: Option<f64>,
    /// タイムスケール (draft-ietf-moq-msf-02 §5.2.22 (Timescale))
    pub timescale: Option<u64>,
    /// 最大ビットレート bps (draft-ietf-moq-msf-02 §5.2.23 (Maximum Bitrate))
    pub bitrate: Option<u64>,
    /// 平均ビットレート bps (draft-ietf-moq-msf-02 §5.2.24 (Average Bitrate))
    pub avg_bitrate: Option<u64>,
    /// 最大 GOP 長 ms (draft-ietf-moq-msf-02 §5.2.25 (Maximum GOP Duration))
    pub max_gop_duration: Option<u64>,
    /// 最大 Group 長 ms (draft-ietf-moq-msf-02 §5.2.26 (Maximum Group Duration))
    pub max_group_duration: Option<u64>,
    /// エンコード幅 px (draft-ietf-moq-msf-02 §5.2.27 (Width))
    pub width: Option<u64>,
    /// エンコード高さ px (draft-ietf-moq-msf-02 §5.2.28 (Height))
    pub height: Option<u64>,
    /// オーディオサンプルレート Hz (draft-ietf-moq-msf-02 §5.2.29 (Audio sample rate))
    pub samplerate: Option<u64>,
    /// チャンネル設定 (draft-ietf-moq-msf-02 §5.2.30 (Channel configuration))
    pub channel_config: Option<String>,
    /// 表示幅 px (draft-ietf-moq-msf-02 §5.2.31 (Display width))
    pub display_width: Option<u64>,
    /// 表示高さ px (draft-ietf-moq-msf-02 §5.2.32 (Display height))
    pub display_height: Option<u64>,
    /// 言語タグ (draft-ietf-moq-msf-02 §5.2.33 (Language))
    pub lang: Option<String>,
    /// 親トラック名 (draft-ietf-moq-msf-02 §5.2.34 (Parent name)) - cloneTracks 内のみ
    pub parent_name: Option<String>,
    /// トラック長 ms (draft-ietf-moq-msf-02 §5.2.36 (Track duration))
    pub track_duration: Option<u64>,
    /// 接続先 URI (draft-ietf-moq-msf-02 §5.2.37 (Connection URI))
    pub connection_uri: Option<String>,
    /// 暗号化方式 (draft-ietf-moq-msf-02 §5.2.38 (Encryption Scheme))
    ///
    /// draft-ietf-moq-cmsf-02 §5.1 (Relationship to MSF encryption fields): cmaf の
    /// track では Common Encryption をこのフィールドで通知してはならない。この
    /// フィールドは MoQ Secure Objects のような object-level encryption だけを表し、
    /// [`Self::content_protection_ref_ids`] の CENC と併用できる。cmaf で平文と判定する
    /// には、このフィールドと `contentProtectionRefIDs` の両方が無いことを確認する。
    pub encryption_scheme: Option<String>,
    /// 暗号スイート (draft-ietf-moq-msf-02 §5.2.39 (Cipher Suite))
    pub cipher_suite: Option<String>,
    /// 鍵識別子 (draft-ietf-moq-msf-02 §5.2.40 (Key ID))
    pub key_id: Option<String>,
    /// track 基本鍵 (draft-ietf-moq-msf-02 §5.2.41 (Track Base Key))
    pub track_base_key: Option<String>,
    /// 認可情報 (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))
    pub auth_info: Option<Vec<MsfAuthInfo>>,
    /// accessibility 記述子列 (draft-ietf-moq-msf-02 §5.2.44 (Accessibility))
    pub accessibility: Vec<MsfAccessibility>,
    /// Group が始まる最大 SAP type (draft-ietf-moq-cmsf-02 §3.7.4.1)
    ///
    /// CMSF の track-level フィールド。cmaf / locmaf の track で意味を持つ
    /// (draft-ietf-moq-msf-02 §5.2.4.1 の SHOULD NOT)。CMSF は値域を定めていないが、
    /// §3.4 の MUST (Group は SAP type 1 か 2 で始まる) から 1〜2 に限る。
    /// cmaf / locmaf 以外の track では decode で捨て、encode で拒否する。
    pub max_grp_sap_starting_type: Option<u64>,
    /// Object が始まる最大 SAP type (draft-ietf-moq-cmsf-02 §3.7.4.2)
    ///
    /// CMSF の track-level フィールド。packaging による扱いは
    /// [`Self::max_grp_sap_starting_type`] と同じ。track の Object には必ず Group
    /// 先頭の Object (SAP type 1 か 2) が含まれるため 1 以上に限る。上限は課さない
    /// (SAP type の値域を定める ISO/IEC 14496-12 を根拠資料にしていないため)。
    pub max_obj_sap_starting_type: Option<u64>,
    /// Content Protection の参照 ID 一覧
    /// (draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs))
    ///
    /// CMSF の track-level フィールド。値がある track は Common Encryption \[CENC\] で
    /// 暗号化されている。キーがない状態と空配列は別であり、cmaf / locmaf の track の
    /// 空配列は拒否する。cmaf の track は、このフィールドが無くても `encryptionScheme` が
    /// あれば object-level encryption で保護されている。
    /// cmaf / locmaf 以外の track では decode で捨て、encode で拒否する。
    pub content_protection_ref_ids: Option<Vec<String>>,
    /// Inband event message の宣言 (draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages))
    ///
    /// cmaf の track だけで意味を持つ track-level フィールド。値がある場合は空配列を
    /// 禁止し、同じ `schemeIdUri` と `value` の重複および値なし宣言と値あり宣言の
    /// 組み合わせを拒否する (§3.7.5.1)。cmaf 以外の track では decode で捨て、
    /// encode で拒否する。
    pub emsg: Option<Vec<CmsfEmsg>>,
}

impl core::fmt::Debug for MsfTrack {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self {
            name,
            namespace,
            packaging,
            packaging_metadata,
            event_type,
            role,
            is_live,
            target_latency,
            buffers,
            label,
            render_group,
            alt_group,
            accessible_window_time,
            keyframe_spacing,
            init_ref,
            depends,
            template,
            temporal_id,
            spatial_id,
            codec,
            mime_type,
            framerate,
            timescale,
            bitrate,
            avg_bitrate,
            max_gop_duration,
            max_group_duration,
            width,
            height,
            samplerate,
            channel_config,
            display_width,
            display_height,
            lang,
            parent_name,
            track_duration,
            connection_uri,
            encryption_scheme,
            cipher_suite,
            key_id,
            track_base_key,
            auth_info,
            accessibility,
            max_grp_sap_starting_type,
            max_obj_sap_starting_type,
            content_protection_ref_ids,
            emsg,
        } = self;
        f.debug_struct("MsfTrack")
            .field("name", name)
            .field("namespace", namespace)
            .field("packaging", packaging)
            .field("packaging_metadata", packaging_metadata)
            .field("event_type", event_type)
            .field("role", role)
            .field("is_live", is_live)
            .field("target_latency", target_latency)
            .field("buffers", buffers)
            .field("label", label)
            .field("render_group", render_group)
            .field("alt_group", alt_group)
            .field("accessible_window_time", accessible_window_time)
            .field("keyframe_spacing", keyframe_spacing)
            .field("init_ref", init_ref)
            .field("depends", depends)
            .field("template", template)
            .field("temporal_id", temporal_id)
            .field("spatial_id", spatial_id)
            .field("codec", codec)
            .field("mime_type", mime_type)
            .field("framerate", framerate)
            .field("timescale", timescale)
            .field("bitrate", bitrate)
            .field("avg_bitrate", avg_bitrate)
            .field("max_gop_duration", max_gop_duration)
            .field("max_group_duration", max_group_duration)
            .field("width", width)
            .field("height", height)
            .field("samplerate", samplerate)
            .field("channel_config", channel_config)
            .field("display_width", display_width)
            .field("display_height", display_height)
            .field("lang", lang)
            .field("parent_name", parent_name)
            .field("track_duration", track_duration)
            .field("connection_uri", &connection_uri.as_ref().map(String::len))
            .field("encryption_scheme", encryption_scheme)
            .field("cipher_suite", cipher_suite)
            .field("key_id", key_id)
            .field("track_base_key", &track_base_key.as_ref().map(String::len))
            .field("auth_info", auth_info)
            .field("accessibility", accessibility)
            .field("max_grp_sap_starting_type", max_grp_sap_starting_type)
            .field("max_obj_sap_starting_type", max_obj_sap_starting_type)
            .field("content_protection_ref_ids", content_protection_ref_ids)
            .field("emsg", emsg)
            .finish()
    }
}

impl MsfTrack {
    /// 必須フィールドのみで MsfTrack を作成する
    pub fn new(name: String, packaging: MsfPackaging, is_live: bool) -> Self {
        Self {
            name,
            packaging,
            packaging_metadata: None,
            namespace: None,
            event_type: None,
            role: None,
            is_live,
            target_latency: None,
            buffers: None,
            label: None,
            render_group: None,
            alt_group: None,
            accessible_window_time: None,
            keyframe_spacing: None,
            init_ref: None,
            depends: Vec::new(),
            template: None,
            temporal_id: None,
            spatial_id: None,
            codec: None,
            mime_type: None,
            framerate: None,
            timescale: None,
            bitrate: None,
            avg_bitrate: None,
            max_gop_duration: None,
            max_group_duration: None,
            width: None,
            height: None,
            samplerate: None,
            channel_config: None,
            display_width: None,
            display_height: None,
            lang: None,
            parent_name: None,
            track_duration: None,
            connection_uri: None,
            encryption_scheme: None,
            cipher_suite: None,
            key_id: None,
            track_base_key: None,
            auth_info: None,
            accessibility: Vec::new(),
            max_grp_sap_starting_type: None,
            max_obj_sap_starting_type: None,
            content_protection_ref_ids: None,
            emsg: None,
        }
    }

    /// packagingMetadata の指定 key の値を返す
    ///
    /// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata): `;` 区切りの `key=value` を
    /// 先頭から探し、最初に現れた key の値を返す。未知の key は `None` になる。
    /// 本 accessor は手組みの track からも呼べるため、構文検証は行わず任意の文字列を
    /// そのまま走査する。decode / encode の入口では `validate_packaging_metadata` が
    /// 構文を検証する。
    /// `streamMapping` の値の解釈と、キーがない場合の既定 `group` は
    /// [`MsfTrack::stream_mapping`] が扱う。
    pub fn packaging_metadata_value(&self, key: &str) -> Option<&str> {
        self.packaging_metadata
            .as_deref()
            .and_then(|metadata| packaging_metadata_value(metadata, key))
    }

    /// LOCMAF packaging の version を返す
    ///
    /// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf の track は
    /// `packagingMetadata` の `version` キーで LOCMAF Object の符号化の版を通知する。
    /// packaging が locmaf のときだけ値を返し、それ以外の packaging では `None` を返す。
    /// キーがない場合も `None` になる。
    ///
    /// この accessor は値を解釈するだけで、未対応の版や `version` の欠如を拒否しない。
    /// §5 の「未対応の版の track を購読してはならない」は購読側の判断であり、カタログ自体の
    /// malformed ではないため、decode は `version` の有無と値を受け入れる。
    pub fn locmaf_version(&self) -> Option<&str> {
        if !matches!(self.packaging, MsfPackaging::Locmaf) {
            return None;
        }
        self.packaging_metadata_value("version")
    }

    /// packaging が定義する stream mapping を返す
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) と
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): `packagingMetadata` の
    /// `streamMapping` を解釈する。キーがない場合は `Some(Group)`、`group` / `object` 以外は
    /// `InvalidCatalog` にする。
    ///
    /// `streamMapping` は `loc` と `cmaf` packaging 向けのキーである。
    /// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata) は「Subscribers MUST ignore any key
    /// that is not defined for the current packaging value.」と定めるため、`loc` / `cmaf`
    /// 以外の packaging では値を解釈せず `Ok(None)` を返す。
    pub fn stream_mapping(&self) -> Result<Option<StreamMapping>, MessageError> {
        if !matches!(self.packaging, MsfPackaging::Loc | MsfPackaging::Cmaf) {
            return Ok(None);
        }
        StreamMapping::from_value(self.packaging_metadata_value("streamMapping")).map(Some)
    }
}

/// MsfTrack / MsfCloneTrack の JSON メンバー書き出しを共通化するための参照束
///
/// 両型は公開フィールドの必須 / 省略の意味が異なるため型は分けたまま、JSON キーと値の
/// 書き出し順を 1 関数 (`write_track_json`) に集約する。`is_clone` で clone 固有の
/// `parentName` / `parentNamespace` の位置と、`depends` / `accessibility` の空出力規則を
/// 切り替える。
///
/// decode 用の `CommonTrackFields` と統合していないのは、前者が所有権を持つ decode 専用の
/// 蓄積型であるのに対し、本型は `&self` を借用して書き出す encode 専用のビューであり、
/// 単一型にすると encode のたびに clone が発生するためである。共通フィールドの一覧は
/// 両型で重複するが、フィールド追加時は `decode_common_track_fields` と `write_track_json` の
/// 両方に追加が必要になる (roundtrip テストと drift テストで検出する)。
struct TrackJsonParts<'a> {
    name: &'a str,
    packaging: Option<&'a str>,
    packaging_metadata: Option<&'a str>,
    parent_name: Option<&'a str>,
    parent_namespace: Option<&'a str>,
    namespace: Option<&'a str>,
    event_type: Option<&'a str>,
    role: Option<&'a str>,
    is_live: Option<bool>,
    target_latency: Option<u64>,
    buffers: Option<&'a MsfBuffers>,
    label: Option<&'a str>,
    render_group: Option<u64>,
    alt_group: Option<u64>,
    accessible_window_time: Option<u64>,
    keyframe_spacing: Option<u64>,
    init_ref: Option<&'a str>,
    depends: Option<&'a [MsfDependency]>,
    template: Option<&'a MsfTemplate>,
    temporal_id: Option<u64>,
    spatial_id: Option<u64>,
    codec: Option<&'a str>,
    mime_type: Option<&'a str>,
    framerate: Option<f64>,
    timescale: Option<u64>,
    bitrate: Option<u64>,
    avg_bitrate: Option<u64>,
    max_gop_duration: Option<u64>,
    max_group_duration: Option<u64>,
    width: Option<u64>,
    height: Option<u64>,
    samplerate: Option<u64>,
    channel_config: Option<&'a str>,
    display_width: Option<u64>,
    display_height: Option<u64>,
    lang: Option<&'a str>,
    track_duration: Option<u64>,
    connection_uri: Option<&'a str>,
    encryption_scheme: Option<&'a str>,
    cipher_suite: Option<&'a str>,
    key_id: Option<&'a str>,
    track_base_key: Option<&'a str>,
    auth_info: Option<&'a [MsfAuthInfo]>,
    accessibility: Option<&'a [MsfAccessibility]>,
    max_grp_sap_starting_type: Option<u64>,
    max_obj_sap_starting_type: Option<u64>,
    content_protection_ref_ids: Option<&'a [String]>,
    emsg: Option<&'a [CmsfEmsg]>,
    is_clone: bool,
}

/// track / cloneTrack の JSON メンバーを 1 箇所で書き出す
fn write_track_json(
    f: &mut nojson::JsonObjectFormatter<'_, '_, '_>,
    p: &TrackJsonParts<'_>,
) -> core::fmt::Result {
    f.member("name", p.name)?;
    if p.is_clone {
        if let Some(v) = p.parent_name {
            f.member("parentName", v)?;
        }
        if let Some(v) = p.parent_namespace {
            f.member("parentNamespace", v)?;
        }
    }
    if let Some(v) = p.packaging {
        f.member("packaging", v)?;
    }
    if let Some(v) = p.packaging_metadata {
        f.member("packagingMetadata", v)?;
    }
    if let Some(v) = p.namespace {
        f.member("namespace", v)?;
    }
    if let Some(v) = p.event_type {
        f.member("eventType", v)?;
    }
    if let Some(v) = p.role {
        f.member("role", v)?;
    }
    if let Some(v) = p.is_live {
        f.member("isLive", v)?;
    }
    // decode 側が isLive=false で targetLatency / buffers を None に正規化するため、
    // encode も省略して対称にする。draft-ietf-moq-msf-02 §5.2.9 / §5.2.10 は
    // 受信側の無視規則であり、エンコーダの出力禁止ではない。
    if p.is_live != Some(false) {
        if let Some(v) = p.target_latency {
            f.member("targetLatency", v)?;
        }
        if let Some(v) = p.buffers {
            f.member("buffers", v)?;
        }
    }
    if let Some(v) = p.label {
        f.member("label", v)?;
    }
    if let Some(v) = p.render_group {
        f.member("renderGroup", v)?;
    }
    if let Some(v) = p.alt_group {
        f.member("altGroup", v)?;
    }
    if let Some(v) = p.accessible_window_time {
        f.member("accessibleWindowTime", v)?;
    }
    if let Some(v) = p.keyframe_spacing {
        f.member("keyframeSpacing", v)?;
    }
    if let Some(v) = p.init_ref {
        f.member("initRef", v)?;
    }
    if let Some(deps) = p.depends
        && (p.is_clone || !deps.is_empty())
    {
        f.member("depends", nojson::array(|f| f.elements(deps.iter())))?;
    }
    if let Some(v) = p.template {
        f.member("template", v)?;
    }
    if let Some(v) = p.temporal_id {
        f.member("temporalId", v)?;
    }
    if let Some(v) = p.spatial_id {
        f.member("spatialId", v)?;
    }
    if let Some(v) = p.codec {
        f.member("codec", v)?;
    }
    if let Some(v) = p.mime_type {
        f.member("mimeType", v)?;
    }
    if let Some(v) = p.framerate {
        f.member("framerate", v)?;
    }
    if let Some(v) = p.timescale {
        f.member("timescale", v)?;
    }
    if let Some(v) = p.bitrate {
        f.member("bitrate", v)?;
    }
    if let Some(v) = p.avg_bitrate {
        f.member("avgBitrate", v)?;
    }
    if let Some(v) = p.max_gop_duration {
        f.member("maxGopDuration", v)?;
    }
    if let Some(v) = p.max_group_duration {
        f.member("maxGroupDuration", v)?;
    }
    if let Some(v) = p.width {
        f.member("width", v)?;
    }
    if let Some(v) = p.height {
        f.member("height", v)?;
    }
    if let Some(v) = p.samplerate {
        f.member("samplerate", v)?;
    }
    if let Some(v) = p.channel_config {
        f.member("channelConfig", v)?;
    }
    if let Some(v) = p.display_width {
        f.member("displayWidth", v)?;
    }
    if let Some(v) = p.display_height {
        f.member("displayHeight", v)?;
    }
    if let Some(v) = p.lang {
        f.member("lang", v)?;
    }
    if !p.is_clone
        && let Some(v) = p.parent_name
    {
        // full (MsfTrack) は旧来の出力順を維持するため parentName を lang の後に出す
        f.member("parentName", v)?;
    }
    if let Some(v) = p.track_duration {
        f.member("trackDuration", v)?;
    }
    if let Some(v) = p.connection_uri {
        f.member("connectionURI", v)?;
    }
    if let Some(v) = p.encryption_scheme {
        f.member("encryptionScheme", v)?;
    }
    if let Some(v) = p.cipher_suite {
        f.member("cipherSuite", v)?;
    }
    if let Some(v) = p.key_id {
        f.member("keyId", v)?;
    }
    if let Some(v) = p.track_base_key {
        f.member("trackBaseKey", v)?;
    }
    if let Some(infos) = p.auth_info {
        f.member("authInfo", AuthInfoEntries(infos))?;
    }
    if let Some(descs) = p.accessibility
        && (p.is_clone || !descs.is_empty())
    {
        f.member("accessibility", nojson::array(|f| f.elements(descs.iter())))?;
    }
    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): cmaf / locmaf の
    // track-level フィールド。それ以外の track に値があれば encode 前の検証
    // (validate_full_track / validate_clone_track_fragment) が拒否するため、
    // ここでは値がある場合だけ書き出す。
    if let Some(v) = p.max_grp_sap_starting_type {
        f.member("maxGrpSapStartingType", v)?;
    }
    if let Some(v) = p.max_obj_sap_starting_type {
        f.member("maxObjSapStartingType", v)?;
    }
    // draft-ietf-moq-cmsf-02 §5.2.2: key の有無が暗号化の有無を表すため、
    // 空配列でも値があれば書き出す。
    if let Some(ids) = p.content_protection_ref_ids {
        f.member(
            "contentProtectionRefIDs",
            nojson::array(|f| f.elements(ids.iter())),
        )?;
    }
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): cmaf の track だけが持つ
    // track-level フィールド。空配列は検証で拒否されるため、値があるときだけ書き出す。
    if let Some(entries) = p.emsg {
        f.member("emsg", nojson::array(|f| f.elements(entries.iter())))?;
    }
    Ok(())
}

impl DisplayJson for MsfTrack {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            write_track_json(
                f,
                &TrackJsonParts {
                    name: &self.name,
                    packaging: Some(self.packaging.as_str()),
                    packaging_metadata: self.packaging_metadata.as_deref(),
                    parent_name: self.parent_name.as_deref(),
                    parent_namespace: None,
                    namespace: self.namespace.as_deref(),
                    event_type: self.event_type.as_deref(),
                    role: self.role.as_deref(),
                    is_live: Some(self.is_live),
                    target_latency: self.target_latency,
                    buffers: self.buffers.as_ref(),
                    label: self.label.as_deref(),
                    render_group: self.render_group,
                    alt_group: self.alt_group,
                    accessible_window_time: self.accessible_window_time,
                    keyframe_spacing: self.keyframe_spacing,
                    init_ref: self.init_ref.as_deref(),
                    depends: Some(self.depends.as_slice()),
                    template: self.template.as_ref(),
                    temporal_id: self.temporal_id,
                    spatial_id: self.spatial_id,
                    codec: self.codec.as_deref(),
                    mime_type: self.mime_type.as_deref(),
                    framerate: self.framerate,
                    timescale: self.timescale,
                    bitrate: self.bitrate,
                    avg_bitrate: self.avg_bitrate,
                    max_gop_duration: self.max_gop_duration,
                    max_group_duration: self.max_group_duration,
                    width: self.width,
                    height: self.height,
                    samplerate: self.samplerate,
                    channel_config: self.channel_config.as_deref(),
                    display_width: self.display_width,
                    display_height: self.display_height,
                    lang: self.lang.as_deref(),
                    track_duration: self.track_duration,
                    connection_uri: self.connection_uri.as_deref(),
                    encryption_scheme: self.encryption_scheme.as_deref(),
                    cipher_suite: self.cipher_suite.as_deref(),
                    key_id: self.key_id.as_deref(),
                    track_base_key: self.track_base_key.as_deref(),
                    auth_info: self.auth_info.as_deref(),
                    accessibility: Some(self.accessibility.as_slice()),
                    max_grp_sap_starting_type: self.max_grp_sap_starting_type,
                    max_obj_sap_starting_type: self.max_obj_sap_starting_type,
                    content_protection_ref_ids: self.content_protection_ref_ids.as_deref(),
                    emsg: self.emsg.as_deref(),
                    is_clone: false,
                },
            )
        })
    }
}

/// cloneTracks 内のトラック定義 (draft-ietf-moq-msf-02 §5.1.6 (Delta update))
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): cloned track は親の全属性を継承し、
/// 再定義された属性のみ上書きする。
/// Track Name は新規でなければならない。
/// この仕様は将来変更される可能性がある。
///
/// `Debug` は機密値を伏せる。`track_base_key` (§5.2.41 の鍵材料) と `connection_uri`
/// (§11.4.2 のとおり token パラメータを含み得る endpoint URI) は、値の代わりにバイト長を
/// `Option<usize>` で表示する。`auth_info` は [`MsfAuthInfo`] の `Debug` で値を伏せる。
#[derive(Clone, PartialEq)]
pub struct MsfCloneTrack {
    /// トラック名 (draft-ietf-moq-msf-02 §5.2.3 (Track name)) - 必須、新規でなければならない
    ///
    /// 空文字列は禁止され (§5.2.3 (Track name))、NUL は禁止される
    /// (§11.2.1 (Producing bytes from a JSON string))。
    pub name: String,
    /// 親トラック名 (draft-ietf-moq-msf-02 §5.2.34 (Parent name)) - 必須
    ///
    /// 空文字列は禁止され (§5.2.3 (Track name))、NUL は禁止される
    /// (§11.2.1 (Producing bytes from a JSON string))。
    pub parent_name: String,
    /// 親トラックネームスペース (draft-ietf-moq-msf-02 §5.2.35 (Parent namespace))
    ///
    /// `/` 区切りの JSON 文字列で、1 〜 32 個の非空 field を持ち、NUL を含まない。
    /// `None` のときはカタログのネームスペースが親のネームスペースと仮定される。
    /// この仕様は将来変更される可能性がある。
    pub parent_namespace: Option<String>,
    /// パッケージングタイプ (draft-ietf-moq-msf-02 §5.2.4 (Packaging)) - 省略時は親から継承
    pub packaging: Option<MsfPackaging>,
    /// パッケージング固有メタデータ (draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata))
    ///
    /// `;` 区切りの `key=value`。`None` のときは親トラックから継承する。
    pub packaging_metadata: Option<String>,
    /// トラックネームスペース (draft-ietf-moq-msf-02 §5.2.2 (Track namespace))
    ///
    /// `/` 区切りの JSON 文字列で、1 〜 32 個の非空 field を持ち、NUL を含まない。
    /// `None` のときは clone の親トラックの namespace を継承する (§5.1.6 (Delta update))。
    pub namespace: Option<String>,
    /// イベントタイムラインタイプ (draft-ietf-moq-msf-02 §5.2.6 (Event timeline type))
    pub event_type: Option<String>,
    /// トラックロール (draft-ietf-moq-msf-02 §5.2.7 (Track role))
    pub role: Option<String>,
    /// ライブフラグ (draft-ietf-moq-msf-02 §5.2.8 (Is Live)) - 省略時は親から継承
    pub is_live: Option<bool>,
    /// ターゲットレイテンシ ms (draft-ietf-moq-msf-02 §5.2.9 (Target latency))
    ///
    /// isLive が Some(false) の場合は無視され encode されない。None (親から継承) と Some(true) では出力する。
    pub target_latency: Option<u64>,
    /// ターゲットバッファ情報 (draft-ietf-moq-msf-02 §5.2.10 (Buffers))
    ///
    /// isLive が Some(false) の場合は無視され encode されない。None (親から継承) と Some(true) では出力する。
    pub buffers: Option<MsfBuffers>,
    /// トラックラベル (draft-ietf-moq-msf-02 §5.2.11 (Track label))
    pub label: Option<String>,
    /// レンダーグループ (draft-ietf-moq-msf-02 §5.2.12 (Render group))
    pub render_group: Option<u64>,
    /// オルタネートグループ (draft-ietf-moq-msf-02 §5.2.13 (Alternate group))
    pub alt_group: Option<u64>,
    /// アクセス可能ウィンドウ (draft-ietf-moq-msf-02 §5.2.45 (Accessible Window Time)) ミリ秒
    ///
    /// 同じ altGroup の track は、すべて値を持たないか、すべて同じ値を持たなければならない。
    pub accessible_window_time: Option<u64>,
    /// キーフレーム間隔 (draft-ietf-moq-msf-02 §5.2.46 (Keyframe Spacing))
    pub keyframe_spacing: Option<u64>,
    /// 初期化データ参照 (draft-ietf-moq-msf-02 §5.2.14 (Initialization reference))
    pub init_ref: Option<String>,
    /// 依存トラック / renderGroup 配列 (draft-ietf-moq-msf-02 §5.2.15 (Dependencies)) - None は親から継承
    pub depends: Option<Vec<MsfDependency>>,
    /// メディアタイムラインテンプレート (draft-ietf-moq-msf-02 §5.2.16 (Template)) - None は親から継承
    pub template: Option<MsfTemplate>,
    /// テンポラル ID (draft-ietf-moq-msf-02 §5.2.17 (Temporal ID))
    pub temporal_id: Option<u64>,
    /// スペーシャル ID (draft-ietf-moq-msf-02 §5.2.18 (Spatial ID))
    pub spatial_id: Option<u64>,
    /// コーデック (draft-ietf-moq-msf-02 §5.2.19 (Codec))
    pub codec: Option<String>,
    /// MIME タイプ (draft-ietf-moq-msf-02 §5.2.20 (Mimetype))
    pub mime_type: Option<String>,
    /// フレームレート fps (draft-ietf-moq-msf-02 §5.2.21 (Framerate))
    pub framerate: Option<f64>,
    /// タイムスケール (draft-ietf-moq-msf-02 §5.2.22 (Timescale))
    pub timescale: Option<u64>,
    /// 最大ビットレート bps (draft-ietf-moq-msf-02 §5.2.23 (Maximum Bitrate))
    pub bitrate: Option<u64>,
    /// 平均ビットレート bps (draft-ietf-moq-msf-02 §5.2.24 (Average Bitrate))
    pub avg_bitrate: Option<u64>,
    /// 最大 GOP 長 ms (draft-ietf-moq-msf-02 §5.2.25 (Maximum GOP Duration))
    pub max_gop_duration: Option<u64>,
    /// 最大 Group 長 ms (draft-ietf-moq-msf-02 §5.2.26 (Maximum Group Duration))
    pub max_group_duration: Option<u64>,
    /// エンコード幅 px (draft-ietf-moq-msf-02 §5.2.27 (Width))
    pub width: Option<u64>,
    /// エンコード高さ px (draft-ietf-moq-msf-02 §5.2.28 (Height))
    pub height: Option<u64>,
    /// オーディオサンプルレート Hz (draft-ietf-moq-msf-02 §5.2.29 (Audio sample rate))
    pub samplerate: Option<u64>,
    /// チャンネル設定 (draft-ietf-moq-msf-02 §5.2.30 (Channel configuration))
    pub channel_config: Option<String>,
    /// 表示幅 px (draft-ietf-moq-msf-02 §5.2.31 (Display width))
    pub display_width: Option<u64>,
    /// 表示高さ px (draft-ietf-moq-msf-02 §5.2.32 (Display height))
    pub display_height: Option<u64>,
    /// 言語タグ (draft-ietf-moq-msf-02 §5.2.33 (Language))
    pub lang: Option<String>,
    /// トラック長 ms (draft-ietf-moq-msf-02 §5.2.36 (Track duration))
    pub track_duration: Option<u64>,
    /// 接続先 URI (draft-ietf-moq-msf-02 §5.2.37 (Connection URI))
    pub connection_uri: Option<String>,
    /// 暗号化方式 (draft-ietf-moq-msf-02 §5.2.38 (Encryption Scheme))
    pub encryption_scheme: Option<String>,
    /// 暗号スイート (draft-ietf-moq-msf-02 §5.2.39 (Cipher Suite))
    pub cipher_suite: Option<String>,
    /// 鍵識別子 (draft-ietf-moq-msf-02 §5.2.40 (Key ID))
    pub key_id: Option<String>,
    /// track 基本鍵 (draft-ietf-moq-msf-02 §5.2.41 (Track Base Key))
    pub track_base_key: Option<String>,
    /// 認可情報 (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info)) - None は親から継承
    pub auth_info: Option<Vec<MsfAuthInfo>>,
    /// accessibility 記述子列 (draft-ietf-moq-msf-02 §5.2.44 (Accessibility)) - None は親から継承
    pub accessibility: Option<Vec<MsfAccessibility>>,
    /// Group が始まる最大 SAP type (draft-ietf-moq-cmsf-02 §3.7.4.1) - None は親から継承
    ///
    /// cmaf / locmaf の track で意味を持つ (draft-ietf-moq-msf-02 §5.2.4.1 の SHOULD NOT)。
    /// packaging を省略した断片では親が cmaf / locmaf かどうか分からないため値を保持し、
    /// 継承の解決後にどちらでもなければ捨てる。packaging を cmaf / locmaf 以外と明示した
    /// 断片では decode で捨て、encode で拒否する。
    pub max_grp_sap_starting_type: Option<u64>,
    /// Object が始まる最大 SAP type (draft-ietf-moq-cmsf-02 §3.7.4.2) - None は親から継承
    ///
    /// cmaf / locmaf の track で意味を持つ (draft-ietf-moq-msf-02 §5.2.4.1 の SHOULD NOT)。
    /// 扱いは [`Self::max_grp_sap_starting_type`] と同じ。大小関係は片方の値を親から継承
    /// し得るため断片では検証せず、継承の解決後だけ判定する。
    pub max_obj_sap_starting_type: Option<u64>,
    /// Content Protection の参照 ID 一覧 (draft-ietf-moq-cmsf-02 §5.2.2) - None は親から継承
    ///
    /// 扱いは [`Self::max_grp_sap_starting_type`] と同じ。packaging を省略した断片では
    /// 継承の解決後まで判断を保留し、cmaf / locmaf 以外と明示した断片では decode で捨て、
    /// encode で拒否する。
    pub content_protection_ref_ids: Option<Vec<String>>,
    /// Inband event message の宣言 (draft-ietf-moq-cmsf-02 §3.7.5.1) - None は親から継承
    ///
    /// cmaf の track だけで意味を持つ。packaging を省略した断片では親が cmaf かどうか
    /// 分からないため値を保持し、継承の解決後に cmaf 以外なら捨てる。packaging を cmaf 以外と
    /// 明示した断片では decode で捨て、encode で拒否する。
    pub emsg: Option<Vec<CmsfEmsg>>,
}

impl core::fmt::Debug for MsfCloneTrack {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self {
            name,
            parent_name,
            parent_namespace,
            packaging,
            packaging_metadata,
            namespace,
            event_type,
            role,
            is_live,
            target_latency,
            buffers,
            label,
            render_group,
            alt_group,
            accessible_window_time,
            keyframe_spacing,
            init_ref,
            depends,
            template,
            temporal_id,
            spatial_id,
            codec,
            mime_type,
            framerate,
            timescale,
            bitrate,
            avg_bitrate,
            max_gop_duration,
            max_group_duration,
            width,
            height,
            samplerate,
            channel_config,
            display_width,
            display_height,
            lang,
            track_duration,
            connection_uri,
            encryption_scheme,
            cipher_suite,
            key_id,
            track_base_key,
            auth_info,
            accessibility,
            max_grp_sap_starting_type,
            max_obj_sap_starting_type,
            content_protection_ref_ids,
            emsg,
        } = self;
        f.debug_struct("MsfCloneTrack")
            .field("name", name)
            .field("parent_name", parent_name)
            .field("parent_namespace", parent_namespace)
            .field("packaging", packaging)
            .field("packaging_metadata", packaging_metadata)
            .field("namespace", namespace)
            .field("event_type", event_type)
            .field("role", role)
            .field("is_live", is_live)
            .field("target_latency", target_latency)
            .field("buffers", buffers)
            .field("label", label)
            .field("render_group", render_group)
            .field("alt_group", alt_group)
            .field("accessible_window_time", accessible_window_time)
            .field("keyframe_spacing", keyframe_spacing)
            .field("init_ref", init_ref)
            .field("depends", depends)
            .field("template", template)
            .field("temporal_id", temporal_id)
            .field("spatial_id", spatial_id)
            .field("codec", codec)
            .field("mime_type", mime_type)
            .field("framerate", framerate)
            .field("timescale", timescale)
            .field("bitrate", bitrate)
            .field("avg_bitrate", avg_bitrate)
            .field("max_gop_duration", max_gop_duration)
            .field("max_group_duration", max_group_duration)
            .field("width", width)
            .field("height", height)
            .field("samplerate", samplerate)
            .field("channel_config", channel_config)
            .field("display_width", display_width)
            .field("display_height", display_height)
            .field("lang", lang)
            .field("track_duration", track_duration)
            .field("connection_uri", &connection_uri.as_ref().map(String::len))
            .field("encryption_scheme", encryption_scheme)
            .field("cipher_suite", cipher_suite)
            .field("key_id", key_id)
            .field("track_base_key", &track_base_key.as_ref().map(String::len))
            .field("auth_info", auth_info)
            .field("accessibility", accessibility)
            .field("max_grp_sap_starting_type", max_grp_sap_starting_type)
            .field("max_obj_sap_starting_type", max_obj_sap_starting_type)
            .field("content_protection_ref_ids", content_protection_ref_ids)
            .field("emsg", emsg)
            .finish()
    }
}

impl MsfCloneTrack {
    /// name / parentName のみを指定して clone トラック定義を作成する
    ///
    /// 他の属性はすべて未指定 (`None`) とし、親トラックから継承する
    /// (draft-ietf-moq-msf-02 §5.1.6 (Delta update))。
    pub fn new(name: String, parent_name: String) -> Self {
        Self {
            name,
            parent_name,
            parent_namespace: None,
            packaging: None,
            packaging_metadata: None,
            namespace: None,
            event_type: None,
            role: None,
            is_live: None,
            target_latency: None,
            buffers: None,
            label: None,
            render_group: None,
            alt_group: None,
            accessible_window_time: None,
            keyframe_spacing: None,
            init_ref: None,
            depends: None,
            template: None,
            temporal_id: None,
            spatial_id: None,
            codec: None,
            mime_type: None,
            framerate: None,
            timescale: None,
            bitrate: None,
            avg_bitrate: None,
            max_gop_duration: None,
            max_group_duration: None,
            width: None,
            height: None,
            samplerate: None,
            channel_config: None,
            display_width: None,
            display_height: None,
            lang: None,
            track_duration: None,
            connection_uri: None,
            encryption_scheme: None,
            cipher_suite: None,
            key_id: None,
            track_base_key: None,
            auth_info: None,
            accessibility: None,
            max_grp_sap_starting_type: None,
            max_obj_sap_starting_type: None,
            content_protection_ref_ids: None,
            emsg: None,
        }
    }
}

impl DisplayJson for MsfCloneTrack {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            write_track_json(
                f,
                &TrackJsonParts {
                    name: &self.name,
                    packaging: self.packaging.as_ref().map(|p| p.as_str()),
                    packaging_metadata: self.packaging_metadata.as_deref(),
                    parent_name: Some(self.parent_name.as_str()),
                    parent_namespace: self.parent_namespace.as_deref(),
                    namespace: self.namespace.as_deref(),
                    event_type: self.event_type.as_deref(),
                    role: self.role.as_deref(),
                    is_live: self.is_live,
                    target_latency: self.target_latency,
                    buffers: self.buffers.as_ref(),
                    label: self.label.as_deref(),
                    render_group: self.render_group,
                    alt_group: self.alt_group,
                    accessible_window_time: self.accessible_window_time,
                    keyframe_spacing: self.keyframe_spacing,
                    init_ref: self.init_ref.as_deref(),
                    depends: self.depends.as_deref(),
                    template: self.template.as_ref(),
                    temporal_id: self.temporal_id,
                    spatial_id: self.spatial_id,
                    codec: self.codec.as_deref(),
                    mime_type: self.mime_type.as_deref(),
                    framerate: self.framerate,
                    timescale: self.timescale,
                    bitrate: self.bitrate,
                    avg_bitrate: self.avg_bitrate,
                    max_gop_duration: self.max_gop_duration,
                    max_group_duration: self.max_group_duration,
                    width: self.width,
                    height: self.height,
                    samplerate: self.samplerate,
                    channel_config: self.channel_config.as_deref(),
                    display_width: self.display_width,
                    display_height: self.display_height,
                    lang: self.lang.as_deref(),
                    track_duration: self.track_duration,
                    connection_uri: self.connection_uri.as_deref(),
                    encryption_scheme: self.encryption_scheme.as_deref(),
                    cipher_suite: self.cipher_suite.as_deref(),
                    key_id: self.key_id.as_deref(),
                    track_base_key: self.track_base_key.as_deref(),
                    auth_info: self.auth_info.as_deref(),
                    accessibility: self.accessibility.as_deref(),
                    max_grp_sap_starting_type: self.max_grp_sap_starting_type,
                    max_obj_sap_starting_type: self.max_obj_sap_starting_type,
                    content_protection_ref_ids: self.content_protection_ref_ids.as_deref(),
                    emsg: self.emsg.as_deref(),
                    is_clone: true,
                },
            )
        })
    }
}

impl MsfCloneTrack {
    /// 親トラックの属性を継承し、clone で再定義された属性で上書きしたトラックを生成する
    ///
    /// draft-ietf-moq-msf-02 §5.1.6 (Delta update): "The cloned track inherits all
    /// attributes from the parent except the Track Name which MUST be new.
    /// Attributes redefined in the track object override inherited values."
    /// この仕様は将来変更される可能性がある。
    ///
    /// # Errors
    ///
    /// 継承後のトラックが §5.2.6 (Event timeline type) / §5.2.8 (Is Live) /
    /// §5.2.33 (Language) / §5.2.36 (Track duration) / §5.2.39 (Cipher suite) /
    /// §4.4.3 (Recommended encryption scheme) / §7.2 (Media Timeline Catalog requirements) /
    /// §8.2 (Event Timeline Catalog requirements) の制約に違反する場合、
    /// `InvalidCatalog` を返す。検証は `validate_full_track` に一本化しており、
    /// add 経路と同じ範囲を検査する。
    ///
    /// 継承先が cmaf / locmaf のトラックなら、継承した maxGrpSapStartingType /
    /// maxObjSapStartingType が値域または大小関係に違反する場合も `InvalidCatalog` を
    /// 返す (draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types))。
    pub fn into_track(self, parent: &MsfTrack) -> Result<MsfTrack, MessageError> {
        // draft-ietf-moq-msf-02 §5.1.6 (Delta update): 再定義が無い属性は親から継承する
        let packaging = self.packaging.unwrap_or(parent.packaging);
        let packaging_metadata = self
            .packaging_metadata
            .or_else(|| parent.packaging_metadata.clone());
        let event_type = self.event_type.or_else(|| parent.event_type.clone());
        let role = self.role.or_else(|| parent.role.clone());
        let is_live = self.is_live.unwrap_or(parent.is_live);
        let label = self.label.or_else(|| parent.label.clone());
        let render_group = self.render_group.or(parent.render_group);
        let alt_group = self.alt_group.or(parent.alt_group);
        let accessible_window_time = self
            .accessible_window_time
            .or(parent.accessible_window_time);
        let keyframe_spacing = self.keyframe_spacing.or(parent.keyframe_spacing);
        let init_ref = self.init_ref.or_else(|| parent.init_ref.clone());
        let depends = self.depends.unwrap_or_else(|| parent.depends.clone());
        let template = self.template.or(parent.template);
        let temporal_id = self.temporal_id.or(parent.temporal_id);
        let spatial_id = self.spatial_id.or(parent.spatial_id);
        let codec = self.codec.or_else(|| parent.codec.clone());
        let mime_type = self.mime_type.or_else(|| parent.mime_type.clone());
        let framerate = self.framerate.or(parent.framerate);
        let timescale = self.timescale.or(parent.timescale);
        let bitrate = self.bitrate.or(parent.bitrate);
        let avg_bitrate = self.avg_bitrate.or(parent.avg_bitrate);
        let max_gop_duration = self.max_gop_duration.or(parent.max_gop_duration);
        let max_group_duration = self.max_group_duration.or(parent.max_group_duration);
        let width = self.width.or(parent.width);
        let height = self.height.or(parent.height);
        let samplerate = self.samplerate.or(parent.samplerate);
        let channel_config = self
            .channel_config
            .or_else(|| parent.channel_config.clone());
        let display_width = self.display_width.or(parent.display_width);
        let display_height = self.display_height.or(parent.display_height);
        let lang = self.lang.or_else(|| parent.lang.clone());
        let track_duration = self.track_duration.or(parent.track_duration);
        let connection_uri = self
            .connection_uri
            .or_else(|| parent.connection_uri.clone());
        let encryption_scheme = self
            .encryption_scheme
            .or_else(|| parent.encryption_scheme.clone());
        let cipher_suite = self.cipher_suite.or_else(|| parent.cipher_suite.clone());
        let key_id = self.key_id.or_else(|| parent.key_id.clone());
        let track_base_key = self
            .track_base_key
            .or_else(|| parent.track_base_key.clone());
        let auth_info = self.auth_info.or_else(|| parent.auth_info.clone());
        let accessibility = self
            .accessibility
            .unwrap_or_else(|| parent.accessibility.clone());
        // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): CMSF の track-level
        // フィールド。clone 側で未指定なら親から継承する (§5.1.6)。
        // 継承を解決した後の packaging が cmaf / locmaf でなければ、継承した値も明示した値も
        // 捨てる。cmaf の親を packaging: "loc" で clone する delta を、継承した CMSF
        // フィールドを理由に拒否しないためである (draft-ietf-moq-msf-02 §5.2.4.1 の SHOULD NOT)。
        // draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf の track も cmaf と
        // 同じ packaging に従うため、locmaf を継承した場合も値を扱う。
        let (max_grp_sap_starting_type, max_obj_sap_starting_type) =
            if matches!(packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
                (
                    self.max_grp_sap_starting_type
                        .or(parent.max_grp_sap_starting_type),
                    self.max_obj_sap_starting_type
                        .or(parent.max_obj_sap_starting_type),
                )
            } else {
                (None, None)
            };
        // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 扱いは
        // maxGrpSapStartingType / maxObjSapStartingType と同じ。継承を解決した後の
        // packaging が cmaf / locmaf のときだけ値を残し、それ以外では捨てる。
        // 空配列は validate_full_track が継承解決後に拒否する。
        let content_protection_ref_ids =
            if matches!(packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
                self.content_protection_ref_ids
                    .or_else(|| parent.content_protection_ref_ids.clone())
            } else {
                None
            };
        // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): emsg は cmaf の
        // track だけが持つ。継承を解決した後の packaging が cmaf のときだけ値を残し、
        // cmaf 以外なら継承した値も明示した値も捨てる。
        let emsg = if matches!(packaging, MsfPackaging::Cmaf) {
            self.emsg.or_else(|| parent.emsg.clone())
        } else {
            None
        };
        // clone 自身の namespace 指定が無ければ親の namespace を継承する
        let namespace = self.namespace.or_else(|| parent.namespace.clone());

        // draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers):
        // isLive=false なら targetLatency / buffers は無視されるため継承分も含めて落とす
        let (target_latency, buffers) = if is_live {
            (
                self.target_latency.or(parent.target_latency),
                self.buffers.or(parent.buffers),
            )
        } else {
            (None, None)
        };

        // 個別の検証はこの直後に構築する track へ validate_full_track を適用して行う。
        // clone の継承結果に対して同じ規則を二重に持つと、片側だけ更新されて食い違うため、
        // ここでは検証せず validate_full_track に一本化する。
        let track = MsfTrack {
            name: self.name,
            namespace,
            packaging,
            packaging_metadata,
            event_type,
            role,
            is_live,
            target_latency,
            buffers,
            label,
            render_group,
            alt_group,
            accessible_window_time,
            keyframe_spacing,
            init_ref,
            depends,
            template,
            temporal_id,
            spatial_id,
            codec,
            mime_type,
            framerate,
            timescale,
            bitrate,
            avg_bitrate,
            max_gop_duration,
            max_group_duration,
            width,
            height,
            samplerate,
            channel_config,
            display_width,
            display_height,
            lang,
            // 解決済みトラックは clone 元の parentName を保持しない
            parent_name: None,
            track_duration,
            connection_uri,
            encryption_scheme,
            cipher_suite,
            key_id,
            track_base_key,
            auth_info,
            accessibility,
            max_grp_sap_starting_type,
            max_obj_sap_starting_type,
            content_protection_ref_ids,
            emsg,
        };
        // add 経路 (validate_full_track) と揃える。clone の継承結果にも
        // §5.2.33 (Language) などの検証を適用し、encode 時まで不正に気付けない
        // 非対称をなくす
        validate_full_track(&track)?;
        Ok(track)
    }
}

/// トラックの部分更新 (delta update の update 操作用)
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): update の track object は `parentName` を
/// MUST、`parentNamespace` を MAY で持ち、宣言した属性が既存値を上書きする。`name` は
/// §5.2.3 の Required のため必須で、`parentName` と一致しなければならない。名前と namespace を
/// 変更する経路は作らない。`parentNamespace` 省略時は catalog namespace を使う。
///
/// 内部表現は clone の track object と同じ `MsfCloneTrack` を使う。名前の一致と namespace の
/// 一致は decode / encode / 適用時に別途検証する。
#[derive(Debug, Clone, PartialEq)]
pub struct MsfUpdateTrack {
    /// update する属性を持つ track object
    pub track: MsfCloneTrack,
}

impl DisplayJson for MsfUpdateTrack {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        self.track.fmt(f)
    }
}

/// removeTracks 内のトラック参照 (draft-ietf-moq-msf-02 §5.1.6 (Delta update))
///
/// name と namespace のみ保持する。
#[derive(Debug, Clone, PartialEq)]
pub struct MsfRemoveTrack {
    /// トラック名 (必須)
    ///
    /// 空文字列と NUL は禁止される (draft-ietf-moq-msf-02 §5.2.3 / §11.2.1)。
    pub name: String,
    /// トラックネームスペース
    ///
    /// `/` 区切りの JSON 文字列で、1 〜 32 個の非空 field を持ち、NUL を含まない。
    /// `None` のときはカタログトラックの MOQT Track Namespace を継承する
    /// (draft-ietf-moq-msf-02 §5.2.2)。
    pub namespace: Option<String>,
}

impl MsfRemoveTrack {
    /// name のみを指定して削除対象トラック参照を作成する
    ///
    /// namespace は未指定 (`None`) とし、カタログの namespace を継承したものとして扱う
    /// (draft-ietf-moq-msf-02 §5.1.6 (Delta update))。
    pub fn new(name: String) -> Self {
        Self {
            name,
            namespace: None,
        }
    }
}

impl DisplayJson for MsfRemoveTrack {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("name", self.name.as_str())?;
            if let Some(ref ns) = self.namespace {
                f.member("namespace", ns.as_str())?;
            }
            Ok(())
        })
    }
}

/// Inband event message の宣言 (draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages))
///
/// cmaf の track-level フィールド `emsg` の 1 要素であり、track が運び得る Event
/// Message box (`emsg`) の `scheme_id_uri` と `value` を示す。このフィールドは
/// subscriber への hint であり、列挙されない Event Message box も track に現れ得る
/// (§3.7.5.1)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmsfEmsg {
    /// Event Message box の `scheme_id_uri` と照合する `schemeIdUri` (必須)
    pub scheme_id_uri: String,
    /// Event Message box の `value` と照合する値 (任意)
    ///
    /// `None` は値を持たない宣言であり、同じ `schemeIdUri` の任意の値に一致する。
    /// `Some("")` は空の `value` だけに一致する (§3.7.5.1)。
    pub value: Option<String>,
}

impl CmsfEmsg {
    /// Event Message box の `scheme_id_uri` と `value` がこの宣言に一致するか判定する
    ///
    /// draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages):
    /// - `scheme_id_uri` は完全一致で比較する
    /// - `value` が無い宣言 (`None`) は、同じ `scheme_id_uri` を持つ任意の `value` に一致する
    /// - `value` が `Some("")` の宣言は、Event Message box の `value` が空のときだけ一致する
    /// - それ以外の `value` は完全一致で比較する
    ///
    /// この宣言は subscriber への hint であり、一致しない Event Message box も track に
    /// 現れ得る (§3.7.5.1)。
    pub fn matches(&self, scheme_id_uri: &str, value: &str) -> bool {
        if self.scheme_id_uri != scheme_id_uri {
            return false;
        }
        match self.value.as_deref() {
            None => true,
            Some(declared) => declared == value,
        }
    }
}

impl DisplayJson for CmsfEmsg {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("schemeIdUri", self.scheme_id_uri.as_str())?;
            if let Some(ref value) = self.value {
                f.member("value", value.as_str())?;
            }
            Ok(())
        })
    }
}

/// CENC の保護スキーム (draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme))
///
/// CMSF が許容するのは `cenc` と `cbcs` だけである。`cbc1` / `cens` は
/// Table 10 にないため扱わない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmsfScheme {
    /// AES-CTR の full sample / subsample 暗号化 ("cenc")
    Cenc,
    /// AES-CBC のパターン暗号化 ("cbcs")
    Cbcs,
}

impl CmsfScheme {
    /// JSON に書く値を返す
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cenc => "cenc",
            Self::Cbcs => "cbcs",
        }
    }

    /// JSON の値から解釈する
    fn from_scheme_str(s: &str) -> Result<Self, MessageError> {
        match s {
            "cenc" => Ok(Self::Cenc),
            "cbcs" => Ok(Self::Cbcs),
            other => Err(MessageError::InvalidCatalog(format!(
                "unknown content protection scheme '{other}'"
            ))),
        }
    }
}

impl DisplayJson for CmsfScheme {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.value(self.as_str())
    }
}

/// DRM システムの URL (draft-ietf-moq-cmsf-02 §5.2.1.4.2〜§5.2.1.4.4)
///
/// `url` は必須で、JSON key `type` は任意である。Rust の予約語のためフィールド名は
/// `kind` にしている ([`MsfInitData`] と同じ流儀)。
///
/// `Debug` は `url` の値を伏せ、バイト長だけを表示する。URL は認証トークンを含み得る
/// ためで、[`MsfAuthInfo`] や [`MsfTrack::connection_uri`] と同じ扱いである。
#[derive(Clone, PartialEq, Eq)]
pub struct CmsfDrmUrl {
    /// URL
    pub url: String,
    /// JSON key `type`
    pub kind: Option<String>,
}

impl core::fmt::Debug for CmsfDrmUrl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self { url, kind } = self;
        f.debug_struct("CmsfDrmUrl")
            .field("url", &url.len())
            .field("kind", kind)
            .finish()
    }
}

impl DisplayJson for CmsfDrmUrl {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("url", self.url.as_str())?;
            if let Some(ref kind) = self.kind {
                f.member("type", kind.as_str())?;
            }
            Ok(())
        })
    }
}

/// Content Protection の DRM システム記述 (draft-ietf-moq-cmsf-02 §5.2.1.4 (DRM System))
///
/// `Debug` は `CmsfDrmUrl` が持つ URL の値を伏せ、`pssh` もバイト長だけを表示する。URL は
/// 認証トークンを含み得るためで、PSSH は DRM 固有の初期化データであり、値をログに残す
/// 必要がないためである。
#[derive(Clone, PartialEq, Eq)]
pub struct CmsfDrmSystem {
    /// DRM システム ID (UUID 文字列)
    pub system_id: String,
    /// ライセンスサーバーの URL
    pub la_url: Option<CmsfDrmUrl>,
    /// 証明書サーバーの URL
    pub cert_url: Option<CmsfDrmUrl>,
    /// 認可サーバーの URL
    pub authz_url: Option<CmsfDrmUrl>,
    /// Base64 の PSSH box
    pub pssh: Option<String>,
    /// DRM システムが要求する最小の robustness level
    ///
    /// 値の解釈は DRM システムごとに異なり、CMSF は文字列であること以外の制約を定めない
    /// (draft-ietf-moq-cmsf-02 §5.2.1.4.6 (Robustness))。
    pub robustness: Option<String>,
}

impl core::fmt::Debug for CmsfDrmSystem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // フィールドを追加したときに表示漏れをコンパイラが検出できるよう、`..` を使わずに分解する
        let Self {
            system_id,
            la_url,
            cert_url,
            authz_url,
            pssh,
            robustness,
        } = self;
        f.debug_struct("CmsfDrmSystem")
            .field("system_id", system_id)
            .field("la_url", la_url)
            .field("cert_url", cert_url)
            .field("authz_url", authz_url)
            .field("pssh", &pssh.as_ref().map(String::len))
            .field("robustness", robustness)
            .finish()
    }
}

impl DisplayJson for CmsfDrmSystem {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("systemID", self.system_id.as_str())?;
            if let Some(ref v) = self.la_url {
                f.member("laURL", v)?;
            }
            if let Some(ref v) = self.cert_url {
                f.member("certURL", v)?;
            }
            if let Some(ref v) = self.authz_url {
                f.member("authzURL", v)?;
            }
            if let Some(ref v) = self.pssh {
                f.member("pssh", v.as_str())?;
            }
            if let Some(ref v) = self.robustness {
                f.member("robustness", v.as_str())?;
            }
            Ok(())
        })
    }
}

/// カタログ root の Content Protection エントリ (draft-ietf-moq-cmsf-02 §5.2.1)
///
/// track は `contentProtectionRefIDs` でこのエントリの `refID` を参照する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmsfContentProtection {
    /// エントリを識別する一意な ID
    pub ref_id: String,
    /// 既定の KID (UUID 文字列) の一覧
    pub default_kids: Vec<String>,
    /// 保護スキーム
    pub scheme: CmsfScheme,
    /// DRM システム
    pub drm_system: CmsfDrmSystem,
}

impl DisplayJson for CmsfContentProtection {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("refID", self.ref_id.as_str())?;
            f.member(
                "defaultKID",
                nojson::array(|f| f.elements(self.default_kids.iter())),
            )?;
            f.member("scheme", self.scheme)?;
            f.member("drmSystem", &self.drm_system)?;
            Ok(())
        })
    }
}

/// Full カタログ (draft-ietf-moq-msf-02 §5.1 (Root Catalog Fields))
///
/// `removed_tracks` は delta update の検証のための内部状態であり、JSON には含まれない。
/// ただし `PartialEq` / `Debug` には含まれるため、JSON が同一でも削除履歴が異なれば
/// 等価にはならず、`Debug` には削除済みトラックも現れる。
#[derive(Debug, Clone, PartialEq)]
pub struct MsfCatalog {
    /// MSF バージョン (draft-ietf-moq-msf-02 §5.1.1 (MSF version))
    pub version: String,
    /// カタログ生成時刻 ms (draft-ietf-moq-msf-02 §5.1.2 (Generated at))
    pub generated_at: Option<u64>,
    /// ブロードキャスト完了フラグ (draft-ietf-moq-msf-02 §5.1.3 (Is Complete))
    pub is_complete: bool,
    /// トラック一覧 (draft-ietf-moq-msf-02 §5.1.4 (Tracks))
    pub tracks: Vec<MsfTrack>,
    /// publish track 一覧 (draft-ietf-moq-msf-02 §5.1.5 (Publish tracks))
    ///
    /// 未知フィールドは無視される (§5 前文の MUST ignore)。
    pub publish_tracks: Vec<MsfTrack>,
    /// 初期化データ一覧 (draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List))
    pub init_data_list: Vec<MsfInitData>,
    /// Content Protection の一覧 (draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections))
    ///
    /// root のフィールドであり、track は `contentProtectionRefIDs` で参照する。
    /// delta update の root には置けない (§5.3)。cmaf / locmaf 以外の track では
    /// 解釈しない。
    pub content_protections: Vec<CmsfContentProtection>,
    /// 削除済みトラックの履歴 (キーは解決済みの (Track Namespace, Track Name バイト列))
    ///
    /// draft-ietf-moq-msf-02 §5.2.8 (Is Live): "A True value MUST never follow a False value."
    /// を delta update の適用時に検査するための内部状態である。JSON には出力せず、
    /// デコード直後は空になる。削除のたびに削除時点の track で上書きし、最新の `isLive` を
    /// 保持する。v02 は v01 の属性不変 MUST を削除したため、属性の比較には使わない。
    ///
    /// キーは draft-ietf-moq-msf-02 §11.2 (Mapping catalog strings to MOQT byte values) に従い、
    /// カタログ文字列ではなく MOQT のバイト値へ変換した後の値で比較する。基準 namespace が
    /// 不明な場合は Track Namespace を `None` のまま保持する。
    pub removed_tracks: hashbrown::HashMap<(Option<TrackNamespace>, Vec<u8>), MsfTrack>,
}

/// delta 適用で比較する解決済みの Full Track Name
///
/// Track Namespace を省略したトラックはカタログの namespace を継承した値に解決する
/// (draft-ietf-moq-msf-02 §5.2.2 (Track namespace))。比較は §11.2 の写像後のバイト値で
/// 行うため、JSON 文字列ではなくこの型で保持する。
type TrackKey = (Option<TrackNamespace>, Vec<u8>);

/// delta 適用中の Full Track Name 索引
///
/// `positions` は解決済みキーからスロット番号を引く。スロット番号はトラックの追加順に
/// 単調増加し、削除しても再利用しない。生存スロットを昇順に並べたものが `tracks` の
/// 並びと一致するため、スロット番号より小さい生存スロットの数が現在の添字になる。
/// これにより、削除のたびに全トラックの添字を計算し直さなくて済む。
struct TrackIndex {
    /// 解決済みキー → スロット番号 (重複キーは最初の出現だけ)
    positions: hashbrown::HashMap<TrackKey, usize>,
    /// `tracks` と並行なスロット番号
    ///
    /// カタログに重複キーがあった場合だけ保持する。重複キーの削除時に、残った同じキーの
    /// スロット番号を引き直すために使う。重複の無い通常のカタログでは確保しない。
    slots: Option<Vec<usize>>,
    /// 生存スロットの順序統計
    ranks: SlotRanks,
    /// 次に割り当てるスロット番号
    next_slot: usize,
}

/// 生存スロットの順序統計 (Fenwick 木)
///
/// スロット `slot` より小さい生存スロットの数を O(log N) で求める。値は 1 (生存) と
/// 0 (削除済み) だけであり、削除のたびに添字を振り直さない。
struct SlotRanks {
    /// 1-indexed の Fenwick 木
    tree: Vec<isize>,
}

impl SlotRanks {
    /// 先頭 `initial_slots` 個が生存している状態で、最大 `capacity` スロット分を作る
    ///
    /// Fenwick 木の各節点は、担当する区間と初期生存区間 `[0, initial_slots)` の共通部分の
    /// 長さで初期化する。追加で割り当てるスロットは [`Self::add`] で 1 を加える。
    /// 初期構築は O(capacity) である。
    fn new(initial_slots: usize, capacity: usize) -> Self {
        let mut tree = alloc::vec![0; capacity + 1];
        for (index, node) in tree.iter_mut().enumerate().skip(1) {
            // 節点 `index` は区間 `[index - lowbit(index), index)` の生存数を保持する。
            // 初期状態では `[0, initial_slots)` だけが生存しているため、その区間との
            // 共通部分の長さを設定する。初期スロット数を超える節点にも、初期スロットを
            // 含む区間があるため、`capacity` まで全て設定する必要がある。
            let lowbit = index & index.wrapping_neg();
            let start = index - lowbit;
            *node = (core::cmp::min(index, initial_slots) - core::cmp::min(start, initial_slots))
                as isize;
        }
        Self { tree }
    }

    /// スロット `slot` の生存状態を `delta` だけ変える
    fn add(&mut self, slot: usize, delta: isize) {
        let mut i = slot + 1;
        while i < self.tree.len() {
            self.tree[i] += delta;
            i += i & i.wrapping_neg();
        }
    }

    /// スロット `slot` より小さい生存スロットの数を返す
    fn count_before(&self, slot: usize) -> usize {
        let mut i = slot;
        let mut count = 0;
        while i > 0 {
            count += self.tree[i];
            i -= i & i.wrapping_neg();
        }
        debug_assert!(count >= 0);
        count as usize
    }
}

impl TrackIndex {
    /// カタログ全体のキーを解決して索引を作る
    ///
    /// `added_tracks` は今回の delta で追加され得るトラック数であり、スロット番号の
    /// 上限として使う。重複キーは最初の出現だけを索引に残す。カタログに含まれるキーを
    /// 解決できない場合はその時点でエラーを返し、カタログは変更しない。
    fn build(
        tracks: &[MsfTrack],
        catalog_namespace: Option<&TrackNamespace>,
        added_tracks: usize,
    ) -> Result<Self, MessageError> {
        let mut positions = hashbrown::HashMap::new();
        let mut has_duplicates = false;
        for (slot, track) in tracks.iter().enumerate() {
            let key = MsfCatalog::track_key(track, catalog_namespace)?;
            match positions.entry(key) {
                hashbrown::hash_map::Entry::Occupied(_) => has_duplicates = true,
                hashbrown::hash_map::Entry::Vacant(entry) => {
                    entry.insert(slot);
                }
            }
        }
        Ok(Self {
            positions,
            // 重複キーが無ければ、削除後の重複引き直しは不要なので確保しない
            slots: has_duplicates.then(|| (0..tracks.len()).collect()),
            ranks: SlotRanks::new(tracks.len(), tracks.len() + added_tracks),
            next_slot: tracks.len(),
        })
    }

    /// キーに対応する最初のトラックの現在の添字を返す
    fn index_of(&self, key: &TrackKey) -> Option<usize> {
        let slot = self.positions.get(key)?;
        debug_assert_ne!(*slot, usize::MAX);
        Some(self.ranks.count_before(*slot))
    }

    /// 追加予定のキーを重複検査のために仮登録する
    ///
    /// 既に登録済み (既存トラックまたは同一操作内の先行トラック) の場合は `false` を
    /// 返して何もしない。仮登録のスロット番号は `usize::MAX` とし、実際に追加するときに
    /// [`Self::append`] で上書きする。仮登録したままエラーになった場合は索引ごと破棄する
    /// ため、不整合は残らない。
    fn reserve_if_absent(&mut self, key: &TrackKey) -> bool {
        match self.positions.entry(key.clone()) {
            hashbrown::hash_map::Entry::Occupied(_) => false,
            hashbrown::hash_map::Entry::Vacant(entry) => {
                entry.insert(usize::MAX);
                true
            }
        }
    }

    /// 末尾へ追加するトラックのキーを索引へ登録する
    ///
    /// 呼び出し側はこの直後に `tracks` の末尾へトラックを追加する。
    fn append(&mut self, key: TrackKey, track_index: usize) {
        debug_assert!(self.next_slot + 1 < self.ranks.tree.len());
        let slot = self.next_slot;
        self.next_slot += 1;
        // `reserve_if_absent` で仮登録したキー、または未登録のキーを実スロット番号で上書きする
        self.positions.insert(key, slot);
        if let Some(slots) = &mut self.slots {
            slots.push(slot);
            debug_assert_eq!(slots.len(), track_index + 1);
        }
        self.ranks.add(slot, 1);
    }

    /// キーの最初の出現を索引から削除し、削除したトラックの現在の添字を返す
    ///
    /// `tracks` 側の削除は呼び出し側が返り値の添字で行う。
    fn remove(&mut self, key: &TrackKey) -> Option<usize> {
        let slot = self.positions.remove(key)?;
        let index = self.ranks.count_before(slot);
        self.ranks.add(slot, -1);
        if let Some(slots) = &mut self.slots {
            debug_assert_eq!(slots[index], slot);
            slots.remove(index);
        }
        Some(index)
    }

    /// 重複キーを持つカタログで、削除したキーの次の出現を索引へ入れ直す
    ///
    /// `tracks` は削除後の列であり、`start` は削除した位置である。重複キーを持つ
    /// カタログは仕様違反だが、削除を続けたときに線形探索と同じ対象を選ぶために、
    /// 残った同じキーの最初の出現を first-wins の索引へ戻す。重複が無いカタログでは
    /// `slots` を保持していないため、走査しない。
    fn repair_duplicate(
        &mut self,
        key: &TrackKey,
        tracks: &[MsfTrack],
        start: usize,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(), MessageError> {
        let Some(slots) = self.slots.as_ref() else {
            return Ok(());
        };
        for (offset, track) in tracks[start..].iter().enumerate() {
            if MsfCatalog::track_key(track, catalog_namespace)? == *key {
                let index = start + offset;
                self.positions.insert(key.clone(), slots[index]);
                return Ok(());
            }
        }
        Ok(())
    }
}

/// delta 適用の巻き戻しログ
///
/// カタログへの変更のたびに記録し、エラー時は [`MsfCatalog::rollback_delta`] が逆順に
/// 再生して呼び出し前の状態へ戻す。
enum DeltaUndo {
    /// Add / Clone で末尾に追加したトラック (追加前の長さまで切り詰める)
    Appended {
        /// 追加前の `tracks` の長さ
        previous_len: usize,
    },
    /// Remove で削除したトラック (元の添字へ戻す)
    Removed {
        /// 削除した添字
        index: usize,
        /// 削除したトラック
        track: MsfTrack,
    },
    /// Remove で `removed_tracks` に上書きしたキーの旧値
    RemovedHistory {
        /// 上書きしたキー
        key: TrackKey,
        /// 上書き前の値
        previous: Option<MsfTrack>,
    },
    /// Update で置き換えたトラックの旧値
    Updated {
        /// 置き換えた添字
        index: usize,
        /// 置き換え前のトラック
        previous: MsfTrack,
    },
    /// `generated_at` の旧値
    GeneratedAt {
        /// 変更前の値
        previous: Option<u64>,
    },
}

impl MsfCatalog {
    /// 空のカタログを作成する
    ///
    /// version は対応バージョン ([`MSF_VERSION`]) とし、tracks / publishTracks /
    /// initDataList / contentProtections / removedTracks は空とする。
    pub fn new() -> Self {
        Self {
            version: MSF_VERSION.to_string(),
            generated_at: None,
            is_complete: false,
            tracks: Vec::new(),
            publish_tracks: Vec::new(),
            init_data_list: Vec::new(),
            content_protections: Vec::new(),
            removed_tracks: hashbrown::HashMap::new(),
        }
    }
}

impl Default for MsfCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayJson for MsfCatalog {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            f.member("version", self.version.as_str())?;
            if let Some(generated_at) = self.generated_at {
                f.member("generatedAt", generated_at)?;
            }
            if self.is_complete {
                f.member("isComplete", true)?;
            }
            // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): root の配列。
            // 空のときは出力しない (Optional)。
            if !self.content_protections.is_empty() {
                f.member(
                    "contentProtections",
                    nojson::array(|f| f.elements(self.content_protections.iter())),
                )?;
            }
            f.member("tracks", nojson::array(|f| f.elements(self.tracks.iter())))?;
            // draft-ietf-moq-msf-02 §5.1.5 (Publish tracks): 空配列のときは出力しない
            // (§5.1.5 は Optional とするのみで、省略はエンコーダの約束である)
            if !self.publish_tracks.is_empty() {
                f.member(
                    "publishTracks",
                    nojson::array(|f| f.elements(self.publish_tracks.iter())),
                )?;
            }
            // エンコーダの慣例として tracks → publishTracks → initDataList の順で出力する
            // (initDataList が tracks より後という §5.1.7 の SHOULD を満たし、間は Table 1 の記載順に従う。
            // JSON としての意味は変わらない)
            // draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List): initDataList は tracks 配列より
            // 後に置くべきである (SHOULD)
            // 空配列のときは出力しない
            if !self.init_data_list.is_empty() {
                f.member(
                    "initDataList",
                    nojson::array(|f| f.elements(self.init_data_list.iter())),
                )?;
            }
            Ok(())
        })
    }
}

/// カタログ更新をまたいだ `isComplete` / `isLive` / `template` の履歴を検証するトラッカー
///
/// draft-ietf-moq-msf-02 §5.1.3 (Is Complete) は、`isComplete` を一度 TRUE にしたら
/// 削除してはならないと定める。§5.2.8 (Is Live) は、FALSE の後に TRUE を続けてはならないと
/// 定める。§7.4.2 (Template Immutability) は、最初の Object を publish した後に template の
/// 値を変更してはならないと定める。`MsfCatalog::apply_delta` は同じカタログ内の delta 更新を
/// 検証するが、独立した Full catalog を順に受信する経路では履歴が失われるため、この
/// トラッカーにカタログを順に渡して検証する。
#[derive(Debug, Clone, Default)]
pub struct MsfCatalogTracker {
    /// 一度でも isComplete=true を受信したか
    is_complete: bool,
    /// これまでに観測した Full Track Name と、その終了状態と template
    ///
    /// 観測済み (Seen) と、isLive=false または削除で終了した (Ended) を 1 つの写像で持つ。
    /// 終了状態は一度付いたら解除しない。template は最初に観測した値を保持し、変更を検出する。
    /// 2 つの集合に同じキーを重複保持しないことで、履歴のメモリを減らす。
    history: hashbrown::HashMap<(Option<TrackNamespace>, Vec<u8>), TrackHistoryEntry>,
    /// `history` のキーと template が保持するバイト数の概算
    history_bytes: usize,
}

/// トラッカーが保持する履歴の最大件数
///
/// 防御的上限であり、仕様で規定された値ではない。上限を超えた場合は履歴を破棄して
/// 検証を続けるのではなく、カタログを拒否する。破棄すると isComplete / isLive の MUST を
/// 検証できなくなるためである。
const MAX_TRACK_HISTORY_ENTRIES: usize = 65_536;

/// トラッカーが保持する履歴の最大バイト数 (16 MiB)
///
/// Full Track Name は 4,096 バイト以下だが、件数上限だけではキー長の合計を抑えられない
/// ため、キーと template の概算バイト数でも制限する。防御的上限であり、仕様で規定された
/// 値ではない。
const MAX_TRACK_HISTORY_BYTES: usize = 16 * 1024 * 1024;

/// 履歴に記録した Full Track Name の状態
#[derive(Debug, Clone, Copy, PartialEq)]
struct TrackHistoryEntry {
    /// track の終了状態
    lifecycle: TrackLifecycle,
    /// 最初に観測した template (None は template 属性なし)
    template: Option<MsfTemplate>,
}

/// 履歴に記録した Full Track Name の終了状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackLifecycle {
    /// 観測済みだが終了していない
    Seen,
    /// isLive=false または削除で終了した
    Ended,
}

/// 履歴キーの保持バイト数の概算
fn track_key_retained_bytes(key: &(Option<TrackNamespace>, Vec<u8>)) -> usize {
    key.0.as_ref().map_or(0, |namespace| {
        namespace.fields().iter().map(Vec::len).sum::<usize>()
    }) + key.1.len()
}

/// 履歴に保持する template の概算バイト数
///
/// template 属性を持たない track は template を保持しないため 0 とする。
fn track_template_retained_bytes(template: Option<MsfTemplate>) -> usize {
    template.map_or(0, |_| core::mem::size_of::<MsfTemplate>())
}

/// 履歴 1 件のキーと template の保持バイト数の概算
fn track_history_entry_retained_bytes(
    key: &(Option<TrackNamespace>, Vec<u8>),
    template: Option<MsfTemplate>,
) -> usize {
    track_key_retained_bytes(key) + track_template_retained_bytes(template)
}

impl MsfCatalogTracker {
    /// 空の履歴を作る
    pub fn new() -> Self {
        Self::default()
    }

    /// 次の Full catalog を観測し、履歴に違反しないか検証する
    ///
    /// `catalog_namespace` はカタログトラック自身の Track Namespace であり、track が
    /// namespace を省略した場合の継承先として使う。成功時は履歴を更新する。失敗時は履歴を
    /// 変更しない。
    ///
    /// # Errors
    ///
    /// - 一度 TRUE になった `isComplete` が次のカタログで欠落 / FALSE: `InvalidCatalog`
    /// - `isComplete=true` の後に新しい track が現れた: `InvalidCatalog`
    /// - `isLive=false` だった Full Track Name が `isLive=true` で再登場した: `InvalidCatalog`
    /// - 以前観測した Full Track Name の template が変わった: `InvalidCatalog`
    /// - track の namespace / name が §5.2.2 / §5.2.3 の制約に違反する: `InvalidCatalog`
    /// - 履歴の件数またはバイト数が実装上限を超えた: `InvalidCatalog`
    pub fn observe(
        &mut self,
        catalog: &MsfCatalog,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(), MessageError> {
        // 失敗時に履歴を変更しないよう、検証をすべて済ませてから更新する。
        // 履歴全体を複製すると観測回数に対して二乗のコストになるため複製はしない。
        if self.is_complete && !catalog.is_complete {
            return Err(MessageError::InvalidCatalog(
                "isComplete MUST NOT be removed once it has been added".to_string(),
            ));
        }

        // track のキー解決は失敗し得るため、履歴を変更する前にすべて解決する
        let mut current = Vec::new();
        for track in catalog.tracks.iter().chain(catalog.publish_tracks.iter()) {
            current.push((
                MsfCatalog::track_key(track, catalog_namespace)?,
                track.is_live,
                track.template,
            ));
        }

        if self.is_complete {
            for (key, _, _) in &current {
                // delta で削除済みの track も「観測済み」として扱う (§5.2.8)
                if !self.history.contains_key(key) && !catalog.removed_tracks.contains_key(key) {
                    return Err(MessageError::InvalidCatalog(
                        "new track MUST NOT be added after isComplete is true".to_string(),
                    ));
                }
            }
        }

        // isLive=false だった Full Track Name は isLive=true で再登場してはならない (§5.2.8)。
        // 削除履歴の track も「削除時点で isLive=false なら終了済み」として扱う。
        for (key, is_live, _) in &current {
            if *is_live
                && (self.history.get(key).map(|entry| entry.lifecycle)
                    == Some(TrackLifecycle::Ended)
                    || catalog
                        .removed_tracks
                        .get(key)
                        .is_some_and(|track| !track.is_live))
            {
                return Err(MessageError::InvalidCatalog(
                    "isLive=true MUST NOT follow isLive=false for the same track".to_string(),
                ));
            }
        }

        // draft-ietf-moq-msf-02 §7.4.2 (Template Immutability): "Publishers MUST NOT change
        // the template values for a track after the first Object has been published."
        // 同じ Full Track Name の track で、以前観測した template と異なる template が
        // 現れたら拒否する。template 属性の有無 (None) も比較対象に含める。
        for (key, _, template) in &current {
            if let Some(entry) = self.history.get(key)
                && entry.template != *template
            {
                return Err(MessageError::InvalidCatalog(format!(
                    "template MUST NOT change for track '{}' after it has been published",
                    String::from_utf8_lossy(&key.1)
                )));
            }
        }
        // delta で削除された track の template も履歴と照合する。
        for (key, track) in &catalog.removed_tracks {
            if let Some(entry) = self.history.get(key)
                && entry.template != track.template
            {
                return Err(MessageError::InvalidCatalog(format!(
                    "template MUST NOT change for track '{}' after it has been published",
                    String::from_utf8_lossy(&key.1)
                )));
            }
        }

        // 新規に履歴へ追加するキーを集め、件数とバイト数の上限を先に検査する。
        // 上限超過時は履歴を変更せずエラーにする。
        // template の保持分もバイト数に含める。
        let mut new_entries: hashbrown::HashMap<
            &(Option<TrackNamespace>, Vec<u8>),
            Option<MsfTemplate>,
        > = hashbrown::HashMap::new();
        for (key, track) in &catalog.removed_tracks {
            if !self.history.contains_key(key) {
                new_entries.insert(key, track.template);
            }
        }
        for (key, _, template) in &current {
            if !self.history.contains_key(key) {
                new_entries.insert(key, *template);
            }
        }
        let new_bytes: usize = new_entries
            .iter()
            .map(|(key, template)| track_history_entry_retained_bytes(key, *template))
            .sum();
        if self.history.len() + new_entries.len() > MAX_TRACK_HISTORY_ENTRIES
            || self.history_bytes + new_bytes > MAX_TRACK_HISTORY_BYTES
        {
            return Err(MessageError::InvalidCatalog(
                "track history exceeds implementation limit".to_string(),
            ));
        }
        // `new_entries` は `current` を借用しているため、`current` を move する前に破棄する
        drop(new_entries);

        // delta で削除済みの track も履歴に含める。削除時点で isLive=false だった track は
        // 以後 isLive=true で再登場してはならない (§5.2.8)。
        for (key, track) in &catalog.removed_tracks {
            let lifecycle = if track.is_live {
                TrackLifecycle::Seen
            } else {
                TrackLifecycle::Ended
            };
            self.record_history(key, lifecycle, track.template);
        }
        for (key, is_live, template) in current {
            let lifecycle = if is_live {
                TrackLifecycle::Seen
            } else {
                TrackLifecycle::Ended
            };
            self.record_history(&key, lifecycle, template);
        }

        if catalog.is_complete {
            self.is_complete = true;
        }
        Ok(())
    }

    /// 履歴へ 1 件記録する
    ///
    /// Ended は一度付いたら Seen へ戻さない。既存キーでは終了状態と template を維持し、
    /// 新規キーのときだけキーと template のバイト数の概算を加算する。
    fn record_history(
        &mut self,
        key: &(Option<TrackNamespace>, Vec<u8>),
        lifecycle: TrackLifecycle,
        template: Option<MsfTemplate>,
    ) {
        match self.history.entry(key.clone()) {
            hashbrown::hash_map::Entry::Occupied(mut entry) => {
                if lifecycle == TrackLifecycle::Ended {
                    entry.get_mut().lifecycle = TrackLifecycle::Ended;
                }
            }
            hashbrown::hash_map::Entry::Vacant(entry) => {
                self.history_bytes += track_history_entry_retained_bytes(key, template);
                entry.insert(TrackHistoryEntry {
                    lifecycle,
                    template,
                });
            }
        }
    }
}

impl MsfCatalog {
    /// このカタログが保持するバイト数の概算
    ///
    /// live な track・削除履歴・initDataList・contentProtections を含む。上限判定のための
    /// 安全側の見積もりであり、厳密なアロケータの使用量ではない。
    fn retained_bytes(&self) -> usize {
        let mut bytes = core::mem::size_of::<MsfCatalog>() + self.version.len();
        bytes += self
            .tracks
            .iter()
            .map(msf_track_retained_bytes)
            .sum::<usize>();
        bytes += self
            .publish_tracks
            .iter()
            .map(msf_track_retained_bytes)
            .sum::<usize>();
        bytes += self
            .removed_tracks
            .iter()
            .map(|(key, track)| track_key_retained_bytes(key) + msf_track_retained_bytes(track))
            .sum::<usize>();
        bytes += self
            .init_data_list
            .iter()
            .map(init_data_retained_bytes)
            .sum::<usize>();
        bytes += self
            .content_protections
            .iter()
            .map(content_protection_retained_bytes)
            .sum::<usize>();
        bytes
    }

    /// デルタ更新をこのカタログへ適用する
    ///
    /// draft-ietf-moq-msf-02 §5.1.6 (Delta update) / §5.3 (Delta updates): 操作は配列順に
    /// 適用される。clone は親トラックの属性を継承し、再定義された属性で上書きする。
    /// この仕様は将来変更される可能性がある。
    ///
    /// `catalog_namespace` はカタログトラック自身の MOQT Track Namespace である。clone 以外の
    /// track が namespace を省略した場合の継承先 (§5.2.2 (Track namespace)) と、clone の
    /// `parentNamespace` を省略した場合の親の探索に使う (§5.2.35 (Parent namespace))。
    /// clone 自身の namespace を省略した場合は §5.1.6 (Delta update) により親トラックの
    /// namespace を継承する。JSON の namespace 文字列は v02 の `/` 区切り表現であり、比較は
    /// §11.2 の写像後のバイト値で行う。
    ///
    /// # Errors
    ///
    /// - `isComplete` が true のカタログへの add / clone: `InvalidCatalog`
    ///   (draft-ietf-moq-msf-02 §5.1.3 (Is Complete))
    /// - add / clone のトラック名が既存と重複する: `InvalidCatalog`
    /// - add するトラックが §5.2 の各フィールド / §4.4.3 / §7.2 / §8.2 / §5.2.33 の MUST に違反する: `InvalidCatalog`
    /// - namespace / track name が §5.2.2 / §5.2.3 / §11.2 の制約に違反する: `InvalidCatalog`
    /// - Full Track Name が 4,096 バイトを超える (draft-ietf-moq-transport-23 §8.7): `InvalidCatalog`
    /// - remove / clone の対象トラックが見つからない: `InvalidCatalog`
    /// - clone の継承結果がトラックの制約に違反する: `InvalidCatalog`
    /// - 適用後のカタログがグループ内で宣言された targetLatency / buffers の一致
    ///   (§5.2.9 (Target latency) / §5.2.10 (Buffers)) に違反する: `InvalidCatalog`
    ///   (省略されたトラックは player の裁量 (MAY) のため比較対象外、`isLive=false` は無視)
    /// - 適用後の initRef が initDataList の id を指さない: `InvalidCatalog`
    ///   (§5.2.14 (Initialization reference))
    /// - 適用後の cmaf / locmaf のトラックが initRef を持たない: `InvalidCatalog`
    ///   (draft-ietf-moq-cmsf-02 §3.1 (Initialization headers) /
    ///   draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling))
    /// - 適用後の cmaf のトラックの initRef の参照先が `inline` でない: `InvalidCatalog`
    /// - 適用後の cmaf / locmaf のトラックの maxGrpSapStartingType /
    ///   maxObjSapStartingType が値域または大小関係に違反する: `InvalidCatalog`
    ///   (draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types))
    /// - 削除済みの同じ Full Track Name を `isLive=false` から `true` で再追加する: `InvalidCatalog`
    ///   (§5.2.8 (Is Live))
    ///
    /// 失敗時はカタログを変更しない。変更のたびに巻き戻しログを記録し、途中で失敗した
    /// 場合は変更を逆順に戻してからエラーを返す。全操作と適用後検証が成功したときだけ
    /// 変更を確定する。
    pub fn apply_delta(
        &mut self,
        delta: &MsfDeltaUpdate,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(), MessageError> {
        // 失敗時の巻き戻しは apply_delta_in_place が担うため、ここでは複製を作らない
        self.apply_delta_in_place(delta, catalog_namespace, None)
    }

    /// デルタ更新を適用し、成功時にだけトラッカーの履歴も更新する
    ///
    /// カタログの変更とトラッカーの履歴更新を 1 つのトランザクションとして扱う。
    /// 履歴の検証に失敗した場合はデルタ適用を巻き戻し、カタログを変更前の状態へ戻す。
    /// 呼び出し側がカタログ全体を複製して失敗時に差し戻す処理を不要にするための内部 API である。
    pub(crate) fn apply_delta_with_tracker(
        &mut self,
        delta: &MsfDeltaUpdate,
        catalog_namespace: Option<&TrackNamespace>,
        tracker: &mut MsfCatalogTracker,
    ) -> Result<(), MessageError> {
        self.apply_delta_in_place(delta, catalog_namespace, Some(tracker))
    }

    /// `apply_delta` の本体。`self` を直接書き換え、失敗時は巻き戻しログで戻す。
    fn apply_delta_in_place(
        &mut self,
        delta: &MsfDeltaUpdate,
        catalog_namespace: Option<&TrackNamespace>,
        tracker: Option<&mut MsfCatalogTracker>,
    ) -> Result<(), MessageError> {
        // 操作が無い場合は索引を作らず、generatedAt の更新と適用後検証だけを行う
        if delta.operations.is_empty() {
            let previous_generated_at = self.generated_at;
            self.generated_at = Some(delta.generated_at);
            if let Err(error) = self.validate_after_delta(catalog_namespace) {
                self.generated_at = previous_generated_at;
                return Err(error);
            }
            if let Some(tracker) = tracker
                && let Err(error) = tracker.observe(self, catalog_namespace)
            {
                self.generated_at = previous_generated_at;
                return Err(error);
            }
            return Ok(());
        }
        // 追加され得るトラック数をスロット番号の上限として渡す
        let added_tracks: usize = delta
            .operations
            .iter()
            .map(|op| match op {
                MsfDeltaOperation::Add { tracks } => tracks.len(),
                MsfDeltaOperation::Clone { tracks } => tracks.len(),
                MsfDeltaOperation::Remove { .. } | MsfDeltaOperation::Update { .. } => 0,
            })
            .sum();
        // 索引の構築は全操作より前に行う。ここで失敗した場合はまだカタログを変更していない
        let mut index = TrackIndex::build(&self.tracks, catalog_namespace, added_tracks)?;
        let mut undo = Vec::new();
        // 保持バイト数の上限を判定するため、適用前のカタログの概算バイト数を数える。
        // track 数には実装上限があるため、適用ごとの O(track 数) の走査は有界である。
        let mut retained_bytes = self.retained_bytes();
        let result = self.apply_delta_operations(
            delta,
            catalog_namespace,
            &mut index,
            &mut undo,
            &mut retained_bytes,
        );
        if let Err(error) = result {
            // 追加、削除、置換、履歴、generatedAt を変更の逆順に戻す
            self.rollback_delta(undo);
            return Err(error);
        }
        if let Some(tracker) = tracker
            && let Err(error) = tracker.observe(self, catalog_namespace)
        {
            // トラッカーの履歴は失敗時に変更されないため、カタログだけを巻き戻す
            self.rollback_delta(undo);
            return Err(error);
        }
        Ok(())
    }

    /// 操作列を配列順に適用し、最後に適用後検証を行う
    ///
    /// 途中で失敗した場合は `undo` に記録済みの変更を呼び出し側が逆順に巻き戻す。
    fn apply_delta_operations(
        &mut self,
        delta: &MsfDeltaUpdate,
        catalog_namespace: Option<&TrackNamespace>,
        index: &mut TrackIndex,
        undo: &mut Vec<DeltaUndo>,
        retained_bytes: &mut usize,
    ) -> Result<(), MessageError> {
        for op in &delta.operations {
            match op {
                MsfDeltaOperation::Add { tracks } => {
                    // draft-ietf-moq-msf-02 §5.1.3 (Is Complete): "no new tracks will be
                    // added to the catalog" のため、isComplete=true への add は拒否する。
                    // remove は同節が禁じていないため許可する。
                    if self.is_complete {
                        return Err(MessageError::InvalidCatalog(
                            "delta add: catalog is complete; no new tracks may be added"
                                .to_string(),
                        ));
                    }
                    // add 操作内の全トラックを先に検証し、操作内での部分適用を避ける。
                    // 1) §5.2 各フィールドの MUST を検証する (draft-ietf-moq-msf-02 §5.2)
                    for track in tracks {
                        validate_full_track(track)?;
                    }
                    // 2) 既存トラックおよびバッチ内の重複を全件検出してから追加する。
                    // バッチ内のキーは索引へ仮登録するため、バッチ内の重複も O(1) で検出できる
                    let mut batch_keys: Vec<TrackKey> = Vec::new();
                    for track in tracks {
                        let key = Self::track_key(track, catalog_namespace)?;
                        if !index.reserve_if_absent(&key) {
                            return Err(MessageError::InvalidCatalog(format!(
                                "delta add: track '{}' already exists",
                                track.name
                            )));
                        }
                        batch_keys.push(key);
                    }
                    // 3) 削除済みの同じ Full Track Name があれば isLive の逆行を検査する
                    for (track, key) in tracks.iter().zip(&batch_keys) {
                        self.validate_readded_key(key, track, ReaddOperation::Add)?;
                    }
                    // 4) 保持バイト数の上限を超える追加は、複製を作る前に拒否する
                    let batch_bytes: usize = tracks.iter().map(msf_track_retained_bytes).sum();
                    if *retained_bytes + batch_bytes > MAX_CATALOG_RETAINED_BYTES {
                        return Err(MessageError::InvalidCatalog(
                            "delta add: catalog retained data exceeds limit".to_string(),
                        ));
                    }
                    // 5) 全件を投入順に追加する。検証は完了しているため、ここでは失敗しない
                    undo.push(DeltaUndo::Appended {
                        previous_len: self.tracks.len(),
                    });
                    for (track, key) in tracks.iter().zip(batch_keys) {
                        index.append(key, self.tracks.len());
                        self.tracks.push(track.clone());
                        *retained_bytes += msf_track_retained_bytes(track);
                    }
                }
                MsfDeltaOperation::Remove { tracks } => {
                    for r in tracks {
                        // remove の namespace も省略時はカタログトラックの namespace を継承する
                        let ns = match r.namespace.as_deref() {
                            Some(value) => Some(parse_catalog_namespace(value)?),
                            None => catalog_namespace.cloned(),
                        };
                        let name = catalog_track_name_bytes(&r.name)?;
                        // 解決済みのキーは削除対象の探索と履歴のキーにそのまま使える
                        let key = (ns, name);
                        let idx = index.remove(&key).ok_or_else(|| {
                            MessageError::InvalidCatalog(format!(
                                "delta remove: track '{}' not found",
                                r.name
                            ))
                        })?;
                        let removed = self.tracks.remove(idx);
                        // この後の処理で失敗しても削除を戻せるよう、直後に記録する
                        undo.push(DeltaUndo::Removed {
                            index: idx,
                            track: removed.clone(),
                        });
                        // 重複キーを持つカタログでは、残った同じキーの出現を索引へ戻す
                        index.repair_duplicate(&key, &self.tracks, idx, catalog_namespace)?;
                        // draft-ietf-moq-msf-02 §5.3 (Delta updates): 削除した Track の属性を
                        // 履歴として残し、同じ Full Track Name の再追加で isLive の逆行を
                        // 検出できるようにする。同じキーが既に履歴にある場合は、後から削除した
                        // Track の属性で上書きする (履歴は公開フィールドとして観測できるため、
                        // `or_insert` ではなく `insert` の挙動を保つ)。
                        let previous = self.removed_tracks.insert(key.clone(), removed);
                        // 削除した track は履歴へ移るため合計は変わらない。同じキーの履歴が
                        // 既にあった場合だけ、置き換えられた旧履歴の分だけ減る。
                        *retained_bytes = retained_bytes
                            .saturating_sub(previous.as_ref().map_or(0, msf_track_retained_bytes));
                        undo.push(DeltaUndo::RemovedHistory { key, previous });
                    }
                }
                MsfDeltaOperation::Clone { tracks } => {
                    // draft-ietf-moq-msf-02 §5.1.3 (Is Complete): add と同様、clone による
                    // 新規トラック追加も拒否する。
                    if self.is_complete {
                        return Err(MessageError::InvalidCatalog(
                            "delta clone: catalog is complete; no new tracks may be added"
                                .to_string(),
                        ));
                    }
                    for clone in tracks {
                        let parent_ns = match clone.parent_namespace.as_deref() {
                            Some(value) => Some(parse_catalog_namespace(value)?),
                            None => catalog_namespace.cloned(),
                        };
                        let parent_name = catalog_track_name_bytes(&clone.parent_name)?;
                        let idx = index.index_of(&(parent_ns, parent_name)).ok_or_else(|| {
                            MessageError::InvalidCatalog(format!(
                                "delta clone: parent track '{}' not found",
                                clone.parent_name
                            ))
                        })?;
                        // 親の全体複製と、親を複製してさらに継承する二重複製を避ける。
                        // 保持バイト数の上限は、親と断片の大きさの和で事前に判定する。
                        let parent_bytes = msf_track_retained_bytes(&self.tracks[idx]);
                        let fragment_bytes = msf_clone_track_retained_bytes(clone);
                        if *retained_bytes + parent_bytes + fragment_bytes
                            > MAX_CATALOG_RETAINED_BYTES
                        {
                            return Err(MessageError::InvalidCatalog(
                                "delta clone: catalog retained data exceeds limit".to_string(),
                            ));
                        }
                        let new_track = {
                            let parent = &self.tracks[idx];
                            clone.clone().into_track(parent)?
                        };
                        let key = Self::track_key(&new_track, catalog_namespace)?;
                        if !index.reserve_if_absent(&key) {
                            return Err(MessageError::InvalidCatalog(format!(
                                "delta clone: track '{}' already exists",
                                new_track.name
                            )));
                        }
                        self.validate_readded_key(&key, &new_track, ReaddOperation::Clone)?;
                        let new_track_bytes = msf_track_retained_bytes(&new_track);
                        if *retained_bytes + new_track_bytes > MAX_CATALOG_RETAINED_BYTES {
                            return Err(MessageError::InvalidCatalog(
                                "delta clone: catalog retained data exceeds limit".to_string(),
                            ));
                        }
                        // 検証が完了したので追加する。この後で失敗する処理は無い
                        undo.push(DeltaUndo::Appended {
                            previous_len: self.tracks.len(),
                        });
                        index.append(key, self.tracks.len());
                        self.tracks.push(new_track);
                        *retained_bytes += new_track_bytes;
                    }
                }
                MsfDeltaOperation::Update { tracks } => {
                    for update in tracks {
                        validate_update_track(&update.track)?;
                        let parent_ns = match update.track.parent_namespace.as_deref() {
                            Some(value) => Some(parse_catalog_namespace(value)?),
                            None => catalog_namespace.cloned(),
                        };
                        let parent_name = catalog_track_name_bytes(&update.track.parent_name)?;
                        let idx = index
                            .index_of(&(parent_ns.clone(), parent_name))
                            .ok_or_else(|| {
                                MessageError::InvalidCatalog(format!(
                                    "delta update: parent track '{}' not found",
                                    update.track.parent_name
                                ))
                            })?;
                        // namespace を明示する場合は、解決後の対象 namespace と一致すること
                        let update_ns = match update.track.namespace.as_deref() {
                            Some(value) => Some(parse_catalog_namespace(value)?),
                            None => parent_ns.clone(),
                        };
                        if update_ns != parent_ns {
                            return Err(MessageError::InvalidCatalog(format!(
                                "delta update: track '{}' namespace MUST NOT change",
                                update.track.name
                            )));
                        }
                        // §5.2.8 (Is Live): False から True への変更は禁止
                        if update.track.is_live == Some(true) && !self.tracks[idx].is_live {
                            return Err(MessageError::InvalidCatalog(format!(
                                "delta update: track '{}' isLive MUST NOT change from false to true",
                                update.track.name
                            )));
                        }
                        // 更新後の track は親の複製と断片の複製で作られるため、保持バイト数の
                        // 上限を親と断片の大きさの和で事前に判定する。
                        let parent_bytes = msf_track_retained_bytes(&self.tracks[idx]);
                        let fragment_bytes = core::mem::size_of::<MsfUpdateTrack>()
                            + msf_clone_track_retained_bytes(&update.track);
                        if *retained_bytes + fragment_bytes > MAX_CATALOG_RETAINED_BYTES {
                            return Err(MessageError::InvalidCatalog(
                                "delta update: catalog retained data exceeds limit".to_string(),
                            ));
                        }
                        let merged = {
                            let parent = &self.tracks[idx];
                            update.track.clone().into_track(parent)?
                        };
                        // マージ後の track が通常の track と同じ MUST を満たすこと
                        validate_full_track(&merged)?;
                        let merged_bytes = msf_track_retained_bytes(&merged);
                        if *retained_bytes - parent_bytes + merged_bytes
                            > MAX_CATALOG_RETAINED_BYTES
                        {
                            return Err(MessageError::InvalidCatalog(
                                "delta update: catalog retained data exceeds limit".to_string(),
                            ));
                        }
                        // 名前と namespace は変更できないため、索引のキーと添字はそのまま使える
                        let previous = core::mem::replace(&mut self.tracks[idx], merged);
                        *retained_bytes = *retained_bytes - parent_bytes + merged_bytes;
                        undo.push(DeltaUndo::Updated {
                            index: idx,
                            previous,
                        });
                    }
                }
            }
        }
        // デルタ更新の generatedAt は適用後のカタログの生成時刻として引き継ぐ
        undo.push(DeltaUndo::GeneratedAt {
            previous: self.generated_at,
        });
        self.generated_at = Some(delta.generated_at);
        self.validate_after_delta(catalog_namespace)
    }

    /// 巻き戻しログを逆順に再生して、`apply_delta` 前の状態へ戻す
    ///
    /// ログは変更の発生順に積まれているため、逆順に再生するとトラックの添字と
    /// `removed_tracks` の上書き関係が元の状態に戻る。
    fn rollback_delta(&mut self, undo: Vec<DeltaUndo>) {
        for entry in undo.into_iter().rev() {
            match entry {
                DeltaUndo::Appended { previous_len } => self.tracks.truncate(previous_len),
                DeltaUndo::Removed { index, track } => {
                    // 逆順再生により、この位置は削除前の状態に戻っている
                    self.tracks.insert(index, track);
                }
                DeltaUndo::RemovedHistory { key, previous } => match previous {
                    Some(track) => {
                        self.removed_tracks.insert(key, track);
                    }
                    None => {
                        self.removed_tracks.remove(&key);
                    }
                },
                DeltaUndo::Updated { index, previous } => self.tracks[index] = previous,
                DeltaUndo::GeneratedAt { previous } => self.generated_at = previous,
            }
        }
    }

    /// トラックの (解決済み Track Namespace, Track Name バイト列) キーを作る
    ///
    /// namespace 省略時はカタログの namespace を継承したものとして解決する
    /// (draft-ietf-moq-msf-02 §5.2.2 (Track namespace))。比較は §11.2 の写像後のバイト値で
    /// 行い、JSON 文字列表現の違い (エスケープの有無など) に依存しない。
    fn track_key(
        track: &MsfTrack,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(Option<TrackNamespace>, Vec<u8>), MessageError> {
        let namespace = match track.namespace.as_deref() {
            Some(value) => Some(parse_catalog_namespace(value)?),
            None => catalog_namespace.cloned(),
        };
        Ok((namespace, catalog_track_name_bytes(&track.name)?))
    }

    /// 削除済みの同じ Full Track Name に再追加されるトラックの isLive を検証する
    ///
    /// draft-ietf-moq-msf-02 §5.2.8 (Is Live): "A True value MUST never follow a False value."
    /// のみを検査する。v02 は v01 の属性不変 MUST を削除したため、属性の変更は許可する。
    /// `key` は `track` の解決済みキーでなければならない。呼び出し側が索引の構築や重複検査で
    /// キーを解決済みの場合は、再解決を避けてこれを渡す。
    fn validate_readded_key(
        &self,
        key: &TrackKey,
        track: &MsfTrack,
        operation: ReaddOperation,
    ) -> Result<(), MessageError> {
        let Some(previous) = self.removed_tracks.get(key) else {
            return Ok(());
        };
        if !previous.is_live && track.is_live {
            return Err(MessageError::InvalidCatalog(format!(
                "delta {}: track '{}' isLive MUST NOT change from false to true \
                 (draft-ietf-moq-msf-02 §5.2.8)",
                operation.as_str(),
                track.name
            )));
        }
        Ok(())
    }

    /// カタログ内の Full Track Name の一意性を検証する
    ///
    /// draft-ietf-moq-msf-02 §5.2.3 (Track name): "Within a catalog, the combination of Track
    /// Namespace and Track Name (the Full Track Name) MUST be unique." 比較は §11.2 の写像後の
    /// バイト値で行う。`catalog_namespace` を渡すと、namespace を省略したトラックが継承する
    /// カタログトラックの namespace を解決したうえで比較する。`None` の場合は継承先が不明な
    /// ため、省略したトラック同士だけを同じ namespace として比較する。
    /// この仕様は将来変更される可能性がある。
    ///
    /// # Errors
    ///
    /// - Full Track Name が重複する: `InvalidCatalog`
    /// - namespace / track name が §5.2.2 / §5.2.3 / §11.2 の制約に違反する: `InvalidCatalog`
    /// - Full Track Name が 4,096 バイトを超える (draft-ietf-moq-transport-23 §8.7): `InvalidCatalog`
    pub fn validate_track_names(
        &self,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(), MessageError> {
        let mut seen: hashbrown::HashSet<(Option<TrackNamespace>, Vec<u8>)> =
            hashbrown::HashSet::new();
        for track in self.tracks.iter().chain(self.publish_tracks.iter()) {
            let key = Self::track_key(track, catalog_namespace)?;
            validate_catalog_full_track_name(key.0.as_ref(), &key.1)?;
            if !seen.insert(key) {
                return Err(MessageError::InvalidCatalog(format!(
                    "duplicate track name '{}' in namespace '{}'",
                    track.name,
                    track.namespace.as_deref().unwrap_or("(inherited)")
                )));
            }
        }
        Ok(())
    }

    /// デルタ適用後のカタログが満たすべき制約を再検証する
    fn validate_after_delta(
        &self,
        catalog_namespace: Option<&TrackNamespace>,
    ) -> Result<(), MessageError> {
        // draft-ietf-moq-msf-02 §5.2.3 (Track name): Full Track Name は catalog 全体で一意。
        // "Within the catalog" のため tracks と publishTracks をまたいで検査する。
        self.validate_track_names(catalog_namespace)?;
        // draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List): id は catalog 内で一意。
        // validate_init_refs は id を索引化するため、重複した id があると参照先の kind を
        // 並び順で選んでしまい、cmaf の inline 判定が入力順に依存する。
        validate_init_data_list_unique(&self.init_data_list)?;
        // draft-ietf-moq-msf-02 §5.2.14 (Initialization reference): 適用後の tracks /
        // publishTracks の initRef が initDataList の id を指すこと。
        validate_init_refs(&self.tracks, &self.publish_tracks, &self.init_data_list)?;
        // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): delta は root の
        // contentProtections を持てないため、基底カタログの entry を適用後に再検証する。
        validate_content_protections(&self.content_protections)?;
        // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs):
        // delta で追加した track の参照も、基底カタログの entry に対して解決できること。
        validate_content_protection_refs(
            &self.tracks,
            &self.publish_tracks,
            &self.content_protections,
        )?;
        // draft-ietf-moq-msf-02 §5.2.15 (Dependencies): 適用後の catalog 全体で解決できること
        validate_catalog_dependencies(&self.tracks, &self.publish_tracks)?;
        validate_media_timeline_dependencies(&self.tracks, &self.publish_tracks)?;
        validate_alt_group_accessible_window_time(&self.tracks, &self.publish_tracks)?;
        validate_alt_group_stream_mapping(&self.tracks, &self.publish_tracks)?;
        validate_alt_group_content_protection_scheme(
            &self.tracks,
            &self.publish_tracks,
            &self.content_protections,
        )?;
        // draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers):
        // 同一 renderGroup / altGroup 内の isLive=true トラックが宣言した値は一致しなければならない (MUST)。
        // 省略は player の裁量 (MAY) のため比較しない。この仕様は将来変更される可能性がある。
        // delta の操作は self.tracks のみを変更するため publishTracks のグループ一致は再検証しない
        validate_group_target_latency(&self.tracks, "renderGroup", |t| t.render_group)?;
        validate_group_target_latency(&self.tracks, "altGroup", |t| t.alt_group)?;
        validate_group_buffers(&self.tracks, "renderGroup", |t| t.render_group)?;
        validate_group_buffers(&self.tracks, "altGroup", |t| t.alt_group)?;
        Ok(())
    }
}

/// 削除済みトラックの再追加を検査する操作 (エラー文言に使う)
#[derive(Clone, Copy)]
enum ReaddOperation {
    /// delta update の add 操作
    Add,
    /// delta update の clone 操作
    Clone,
}

impl ReaddOperation {
    /// エラー文言に埋め込む操作名
    fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Clone => "clone",
        }
    }
}

/// デルタ更新の個別操作 (draft-ietf-moq-msf-02 §5.1.6 (Delta update))
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): 各 operation object は "op" フィールドと
/// "tracks" フィールドを持つ。
/// この仕様は将来変更される可能性がある。
#[derive(Debug, Clone, PartialEq)]
pub enum MsfDeltaOperation {
    /// トラック追加 ("add")
    Add {
        /// 追加するトラック一覧
        tracks: Vec<MsfTrack>,
    },
    /// トラック削除 ("remove")
    Remove {
        /// 削除するトラック参照一覧
        tracks: Vec<MsfRemoveTrack>,
    },
    /// トラッククローン ("clone")
    Clone {
        /// クローンするトラック定義一覧
        tracks: Vec<MsfCloneTrack>,
    },
    /// トラックの部分更新 ("update")
    Update {
        /// 更新するトラック定義一覧
        tracks: Vec<MsfUpdateTrack>,
    },
}

/// デルタ更新 (draft-ietf-moq-msf-02 §5.1.6 (Delta update))
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): 操作は配列順に適用される。
/// この仕様は将来変更される可能性がある。
#[derive(Debug, Clone, PartialEq)]
pub struct MsfDeltaUpdate {
    /// カタログ生成時刻 ms (draft-ietf-moq-msf-02 §5.3 (Delta updates) で必須)
    ///
    /// v01 の `Option<u64>` から `u64` への破壊的変更である。
    pub generated_at: u64,
    /// 操作リスト (配列順)
    pub operations: Vec<MsfDeltaOperation>,
}

impl DisplayJson for MsfDeltaUpdate {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        // draft-ietf-moq-msf-02 §5.1.6 (Delta update): deltaUpdate は operation object の配列。
        // 操作は operations 配列順に 1 つの operation object ずつ出力する。
        // この仕様は将来変更される可能性がある。
        f.object(|f| {
            f.member(
                "deltaUpdate",
                nojson::array(|f| {
                    for op in &self.operations {
                        f.element(op)?;
                    }
                    Ok(())
                }),
            )?;
            f.member("generatedAt", self.generated_at)?;
            Ok(())
        })
    }
}

impl DisplayJson for MsfDeltaOperation {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            match self {
                Self::Add { tracks } => {
                    f.member("op", "add")?;
                    f.member(
                        "tracks",
                        nojson::array(|f| {
                            for t in tracks {
                                f.element(t)?;
                            }
                            Ok(())
                        }),
                    )?;
                }
                Self::Remove { tracks } => {
                    f.member("op", "remove")?;
                    f.member(
                        "tracks",
                        nojson::array(|f| {
                            for t in tracks {
                                f.element(t)?;
                            }
                            Ok(())
                        }),
                    )?;
                }
                Self::Clone { tracks } => {
                    f.member("op", "clone")?;
                    f.member(
                        "tracks",
                        nojson::array(|f| {
                            for t in tracks {
                                f.element(t)?;
                            }
                            Ok(())
                        }),
                    )?;
                }
                Self::Update { tracks } => {
                    f.member("op", "update")?;
                    f.member(
                        "tracks",
                        nojson::array(|f| {
                            for t in tracks {
                                f.element(t)?;
                            }
                            Ok(())
                        }),
                    )?;
                }
            }
            Ok(())
        })
    }
}

/// MSF カタログドキュメント
#[derive(Debug, Clone, PartialEq)]
pub enum MsfCatalogDocument {
    /// Full カタログ
    Full(MsfCatalog),
    /// デルタ更新
    Delta(MsfDeltaUpdate),
}

impl DisplayJson for MsfCatalogDocument {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        match self {
            Self::Full(c) => c.fmt(f),
            Self::Delta(d) => d.fmt(f),
        }
    }
}

impl MsfCatalogDocument {
    /// 全 authInfo エントリを列挙する (encode 前検証用)
    fn auth_infos(&self) -> Vec<&MsfAuthInfo> {
        let mut infos = Vec::new();
        match self {
            Self::Full(catalog) => {
                // publishTracks も tracks と同じ MsfTrack を出力するため検証対象に含める
                for track in catalog.tracks.iter().chain(catalog.publish_tracks.iter()) {
                    if let Some(auth_info) = track.auth_info.as_ref() {
                        infos.extend(auth_info.iter());
                    }
                }
            }
            Self::Delta(delta) => {
                for op in &delta.operations {
                    match op {
                        MsfDeltaOperation::Add { tracks } => {
                            for track in tracks {
                                if let Some(auth_info) = track.auth_info.as_ref() {
                                    infos.extend(auth_info.iter());
                                }
                            }
                        }
                        MsfDeltaOperation::Clone { tracks } => {
                            for track in tracks {
                                if let Some(auth_info) = track.auth_info.as_ref() {
                                    infos.extend(auth_info.iter());
                                }
                            }
                        }
                        MsfDeltaOperation::Update { tracks } => {
                            for update in tracks {
                                if let Some(auth_info) = update.track.auth_info.as_ref() {
                                    infos.extend(auth_info.iter());
                                }
                            }
                        }
                        MsfDeltaOperation::Remove { .. } => {}
                    }
                }
            }
        }
        infos
    }

    /// カタログドキュメントを JSON バイト列にエンコードする
    ///
    /// `authInfo` の `value_raw` を事前検証するため `Result` を返す
    /// (`MsfEventTimeline::encode` と対称)。手組みの不正値 (非 UTF-8、
    /// 単独の JSON 値でない) は `InvalidCatalog` で拒否し、panic と
    /// 不正 JSON の出力を防ぐ。
    ///
    /// さらに `decode_full_catalog` / `decode_delta` と同等の MUST 検証を encode 前に行い、
    /// 自身が decode できないカタログを出力しないことを保証する。
    ///
    /// # Errors
    ///
    /// - `authInfo` の値が UTF-8 でない / 単独の JSON 値でない: `InvalidCatalog`
    /// - 完全カタログが MUST に違反する (一意性、initRef 参照、フィールド整合など): `InvalidCatalog`
    /// - デルタ更新が空の operations を持つなど MUST に違反する: `InvalidCatalog`
    ///
    /// 完全カタログ / delta はカタログトラックの namespace を受け取らないため、namespace を
    /// 省略した track が継承する catalog namespace を含む Full Track Name の長さは、継承先が
    /// 不明な範囲 (Track Name 単体) でしか検証できない。継承を解決した完全な検証は受信側の
    /// [`MsfCatalog::validate_track_names`] が担う。
    /// カタログドキュメントを signal に従ってエンコードする
    ///
    /// `compression` は MSF_COMPRESSION property の値である。`Gzip` の場合は JSON を
    /// gzip 圧縮する (draft-ietf-moq-msf-02 §5.5 (Catalog Compression) / §12.1.1)。
    /// 非圧縮として扱う場合は `MsfCompression::None` を渡す。
    ///
    /// delta の clone / update 断片は packaging と packagingMetadata の片方を省略でき、
    /// その場合は親から継承する。encode 時の locmaf version 検査は両方を明示した断片だけを
    /// 対象にするため、片方だけ明示した断片を含む delta を base catalog に適用した結果が
    /// §5 を満たすかは、適用後の完全カタログを encode する呼び出し側の責務である。
    ///
    /// # Errors
    ///
    /// - `authInfo` の値が UTF-8 でない / 単独の JSON 値でない: `InvalidCatalog`
    /// - 完全カタログが MUST に違反する (一意性、initRef 参照、フィールド整合など): `InvalidCatalog`
    /// - デルタ更新が空の operations を持つなど MUST に違反する: `InvalidCatalog`
    /// - catalog field value に変数参照でない `%` を含む: `InvalidCatalog`
    /// - gzip 圧縮に失敗した: [`MessageError::GzipEncode`]
    pub fn encode(&self, compression: MsfCompression) -> Result<Vec<u8>, MessageError> {
        for info in self.auth_infos() {
            validate_auth_info_value_raw(&info.value_raw)?;
        }
        match self {
            Self::Full(catalog) => validate_full_catalog_for_encode(catalog)?,
            Self::Delta(delta) => validate_delta_for_encode(delta)?,
        }
        let json = nojson::Json(self).to_string();
        // draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): "The percent character (%) MUST
        // NOT appear in catalog field values except as part of a variable reference."
        validate_catalog_field_values(&json)?;
        compress_json(json.into_bytes(), compression)
    }

    /// JSON バイト列を signal に従ってカタログドキュメントへデコードする
    ///
    /// `compression` は MSF_COMPRESSION property の値である。`Gzip` のときだけ展開し、
    /// `None` のときは gzip の magic byte があっても自動展開しない
    /// (draft-ietf-moq-msf-02 §5.5 (Catalog Compression) / §12.1.1)。
    /// 変数置換は行わない。必要なら [`Self::decode_with_variables`] を使う。
    ///
    /// # Errors
    ///
    /// - UTF-8 でない: `InvalidCatalog`
    /// - JSON パースエラー: `InvalidCatalog`
    /// - 必須フィールドの欠如: `InvalidCatalog`
    /// - catalog field value に変数参照でない `%` を含む: `InvalidCatalog`
    /// - 未対応バージョン: `InvalidCatalogVersion`
    /// - `Gzip` で展開に失敗した: [`MessageError::GzipDecode`]
    pub fn decode(buf: &[u8], compression: MsfCompression) -> Result<Self, MessageError> {
        let buf = decompress_payload(buf, compression)?;
        Self::decode_json(&buf)
    }

    /// 展開済みの JSON バイト列をカタログドキュメントへデコードする
    ///
    /// `decode` と `decode_with_variables` の共通部分であり、展開と変数置換の順序を
    /// 呼び出し側で分けたうえで JSON の解釈だけを行う。
    fn decode_json(buf: &[u8]) -> Result<Self, MessageError> {
        let text = core::str::from_utf8(buf)
            .map_err(|_| MessageError::InvalidCatalog("catalog is not valid UTF-8".to_string()))?;
        // draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): catalog field value の `%` は
        // 変数参照の一部でなければならない (MUST NOT)。変数置換を行わない decode でも検証する。
        validate_catalog_field_values(text)?;
        let raw = nojson::RawJson::parse(text)?;
        let val = raw.value();

        // deltaUpdate が存在しない場合のみ Full、存在して配列以外なら InvalidCatalog とする
        let delta_member = val.to_member("deltaUpdate")?.optional();
        if let Some(delta_v) = delta_member {
            // draft-ietf-moq-msf-02 §5.1.6 (Delta update): deltaUpdate は operation object の配列
            // 配列以外の型は InvalidCatalog とする
            let _ = delta_v.to_array().map_err(|_| {
                MessageError::InvalidCatalog("deltaUpdate MUST be an array".to_string())
            })?;
            return Ok(Self::Delta(decode_delta(val)?));
        }

        let version_v = val.to_member("version")?.required()?;
        let version: String = version_v
            .try_into()
            .map_err(|_| MessageError::InvalidCatalog("version MUST be a string".to_string()))?;
        if version != MSF_VERSION {
            return Err(MessageError::InvalidCatalogVersion(version));
        }
        Ok(Self::Full(decode_full_catalog(val, version)?))
    }

    /// JSON バイト列を展開し、変数置換してからカタログドキュメントへデコードする
    ///
    /// `compression` は MSF_COMPRESSION property の値である。`Gzip` のときだけ展開し、
    /// 展開後の JSON に `fragment` の変数置換を適用してから decode する
    /// (draft-ietf-moq-msf-02 §5.4 (Variable Substitution) / §5.5 (Catalog Compression))。
    /// `fragment` は catalog を取得した URI の `#` 以降全体 (`msf:` を含む) を渡す。
    /// fragment が無い場合は空文字列を渡す。fragment の値は percent-decode せず、
    /// 未定義の変数参照は保持する。
    ///
    /// # Errors
    ///
    /// - `Gzip` で展開に失敗した: [`MessageError::GzipDecode`]
    /// - 変数置換に失敗した: [`MessageError::InvalidCatalog`]
    /// - JSON の decode に失敗した: [`MessageError::InvalidCatalog`] /
    ///   [`MessageError::InvalidCatalogVersion`]
    pub fn decode_with_variables(
        buf: &[u8],
        compression: MsfCompression,
        fragment: &str,
    ) -> Result<Self, MessageError> {
        let json = decompress_payload(buf, compression)?;
        let json = resolve_catalog_variables(&json, fragment)?;
        Self::decode_json(&json)
    }
}

// ─── タイムライン型定義 ───────────────────────────────────────────────────────

/// メディアタイムラインエントリ (draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload))
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MsfMediaTimelineEntry {
    /// メディア PTS ms (i64 の整数。負値を許す)
    ///
    /// `2002.0` / `2.002e3` のような整数値を持つ小数・指数表記も decode で受理し、
    /// encode では整数リテラルに正規化する。`2002.5` のような非整数は拒否する。
    pub pts_ms: i64,
    /// MOQT の Group ID
    pub group_id: u64,
    /// MOQT の Object ID
    pub object_id: u64,
    /// ウォールクロック ms (不明な場合は 0)
    pub wallclock_ms: u64,
}

/// メディアタイムライントラックペイロード (draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload))
///
/// フォーマット: `[[pts_ms, [group_id, object_id], wallclock_ms], ...]`
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MsfMediaTimeline(
    /// タイムラインのエントリ列 (JSON 配列順)
    pub Vec<MsfMediaTimelineEntry>,
);

impl DisplayJson for MsfMediaTimeline {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.array(|f| {
            for e in &self.0 {
                let g = e.group_id;
                let o = e.object_id;
                f.element(nojson::array(|f| {
                    f.element(e.pts_ms)?;
                    f.element(nojson::array(|f| {
                        f.element(g)?;
                        f.element(o)
                    }))?;
                    f.element(e.wallclock_ms)
                }))?;
            }
            Ok(())
        })
    }
}

impl MsfMediaTimeline {
    /// 空のメディアタイムラインを作成する
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// JSON バイト列にエンコードする
    ///
    /// 全フィールドが型付きで失敗する入力が存在しないため Result を返さない
    /// (`MsfEventTimeline::encode` は生バイト列 `data_raw` を持つため Result を返す)。
    /// media time の非降順検証は呼び出し側の [`encode_media_timeline`] が行う。
    pub fn encode(&self) -> Vec<u8> {
        nojson::Json(self).to_string().into_bytes()
    }

    /// JSON バイト列からデコードする
    ///
    /// # Errors
    ///
    /// - JSON パースエラー: `InvalidCatalog`
    /// - フォーマット不正: `InvalidCatalog`
    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        let text = core::str::from_utf8(buf).map_err(|_| {
            MessageError::InvalidCatalog("media timeline is not valid UTF-8".to_string())
        })?;
        let raw = nojson::RawJson::parse(text)?;
        let val = raw.value();
        let entries: Vec<MsfMediaTimelineEntry> = val
            .to_array()?
            .map(decode_media_entry)
            .collect::<Result<_, _>>()?;
        validate_media_time_order(&entries)?;
        Ok(Self(entries))
    }
}

/// media timeline の pts_ms が非降順であることを検証する
///
/// draft-ietf-moq-msf-02 §7.1.1 (Media Timeline ordering): media timeline track は media time の
/// 順に並ばなければならない。同値は許容する。
fn validate_media_time_order(entries: &[MsfMediaTimelineEntry]) -> Result<(), MessageError> {
    for pair in entries.windows(2) {
        if pair[0].pts_ms > pair[1].pts_ms {
            return Err(MessageError::InvalidCatalog(
                "media timeline entries MUST be in non-decreasing media time order".to_string(),
            ));
        }
    }
    Ok(())
}

/// media timeline の payload 形式を検証する
///
/// draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload): template 属性を使う形式と
/// explicit な媒体タイムライン payload を 1 つの document で併用してはならない (MUST NOT)。
/// `track.template` が設定されている track に explicit payload を紐付けた場合はエラーにする。
/// media time の非降順も併せて検証する。§5.2.16 の cross-track の SHOULD NOT は、1 つの
/// track と payload の組からは判定できないため対象外とする。
pub fn validate_media_timeline_format(
    track: &MsfTrack,
    timeline: &MsfMediaTimeline,
) -> Result<(), MessageError> {
    if track.template.is_some() {
        return Err(MessageError::InvalidCatalog(
            "a track with a template attribute MUST NOT carry an explicit media timeline"
                .to_string(),
        ));
    }
    validate_media_time_order(&timeline.0)
}

/// イベントタイムラインのインデックス参照 (draft-ietf-moq-msf-02 §8.2 (Event Timeline data format))
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MsfEventIndex {
    /// 'L': MOQT の Location [group_id, object_id]
    Location(u64, u64),
    /// 'T': ウォールクロック ms
    WallclockMs(u64),
    /// 'M': メディア PTS ms (i64 の整数。負値を許す)
    MediaPtsMs(i64),
}

/// イベントタイムラインエントリ (draft-ietf-moq-msf-02 §8.2 (Event Timeline data format))
#[derive(Debug, Clone, PartialEq)]
pub struct MsfEventTimelineEntry {
    /// インデックス参照
    pub index: MsfEventIndex,
    /// データフィールドの JSON バイト列 (アプリケーション定義)
    pub data_raw: Vec<u8>,
}

impl DisplayJson for MsfEventTimelineEntry {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.object(|f| {
            match &self.index {
                MsfEventIndex::Location(g, o) => {
                    let g = *g;
                    let o = *o;
                    f.member(
                        "L",
                        nojson::array(|f| {
                            f.element(g)?;
                            f.element(o)
                        }),
                    )?;
                }
                MsfEventIndex::WallclockMs(t) => {
                    f.member("T", *t)?;
                }
                MsfEventIndex::MediaPtsMs(m) => {
                    f.member("M", *m)?;
                }
            }
            f.member("data", RawJsonBytes(&self.data_raw))
        })
    }
}

/// イベントタイムライントラックペイロード (draft-ietf-moq-msf-02 §8.2 (Event Timeline data format))
///
/// フォーマット: `[{"T"/"L"/"M": ..., "data": ...}, ...]`。index key は大文字だけを受理し、
/// `data` は任意の JSON 値を生バイト列のまま保持する。record 間で index reference type が
/// 混在する場合は decode / encode を拒否する (§8.2 の SHOULD)。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MsfEventTimeline(
    /// タイムラインのエントリ列 (JSON 配列順)
    pub Vec<MsfEventTimelineEntry>,
);

impl DisplayJson for MsfEventTimeline {
    fn fmt(&self, f: &mut JsonFormatter<'_, '_>) -> core::fmt::Result {
        f.array(|f| f.elements(self.0.iter()))
    }
}

impl MsfEventTimeline {
    /// 空のイベントタイムラインを作成する
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// JSON バイト列にエンコードする
    ///
    /// # Errors
    ///
    /// - `data_raw` が UTF-8 でない: `InvalidCatalog`
    /// - `data_raw` 全体が単一の JSON 値としてパース可能でない (trailing 文字を含む): `InvalidCatalog`
    /// - record 間で index reference type (`T` / `L` / `M`) が混在する: `InvalidCatalog`
    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "An event timeline track is a JSON [JSON] document."
        // この仕様は将来変更される可能性がある。
        // data_raw は利用者が任意に構築できる pub フィールドのため、encode 前に検証して
        // panic 経路と不正な JSON の生成を防ぐ (検証の詳細は validate_event_data_raw を参照)。
        for entry in &self.0 {
            validate_event_data_raw(&entry.data_raw)?;
        }
        // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "Event timelines SHOULD use
        // the same index reference type for each record."
        validate_event_index_consistency(&self.0)?;
        Ok(nojson::Json(self).to_string().into_bytes())
    }

    /// header data 付きで JSON バイト列からデコードする
    ///
    /// draft-ietf-moq-msf-02 §8.1 (Event Timeline header data): header data は
    /// MSF_EVENT_TIMELINE_HEADER Track property (0x7B) で運ばれ、その解釈は eventType が
    /// 定義する。library は eventType を知らないため header を解釈せず、entry 列の decode
    /// だけを行う。header の有無と必須性の判定は呼び出し側が行う。property が無い場合は
    /// 「header data なし」であり、この関数は失敗しない。
    pub fn decode_with_header(buf: &[u8], header: &[u8]) -> Result<Self, MessageError> {
        let _ = header;
        Self::decode(buf)
    }

    /// JSON バイト列からデコードする
    ///
    /// # Errors
    ///
    /// - JSON パースエラー: `InvalidCatalog`
    /// - 必須フィールドの欠如: `InvalidCatalog`
    /// - record 間で index reference type (`T` / `L` / `M`) が混在する: `InvalidCatalog`
    pub fn decode(buf: &[u8]) -> Result<Self, MessageError> {
        let text = core::str::from_utf8(buf).map_err(|_| {
            MessageError::InvalidCatalog("event timeline is not valid UTF-8".to_string())
        })?;
        let raw = nojson::RawJson::parse(text)?;
        let val = raw.value();
        let entries: Vec<MsfEventTimelineEntry> = val
            .to_array()?
            .map(decode_event_entry)
            .collect::<Result<_, _>>()?;
        // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "Event timelines SHOULD use
        // the same index reference type for each record."
        validate_event_index_consistency(&entries)?;
        Ok(Self(entries))
    }
}

/// event timeline の record の index reference type を表す番号を返す
fn event_index_kind(index: &MsfEventIndex) -> u8 {
    match index {
        MsfEventIndex::Location(..) => 0,
        MsfEventIndex::WallclockMs(..) => 1,
        MsfEventIndex::MediaPtsMs(..) => 2,
    }
}

/// event timeline の全 record が同じ index reference type を使うことを検証する
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "Event timelines SHOULD use the
/// same index reference type for each record." index reference type は `T` (wallclock time) /
/// `L` (Location) / `M` (Media PTS) の 3 種である。record が空または 1 件の場合は常に成立する。
fn validate_event_index_consistency(entries: &[MsfEventTimelineEntry]) -> Result<(), MessageError> {
    let mut expected: Option<u8> = None;
    for entry in entries {
        let kind = event_index_kind(&entry.index);
        if let Some(previous) = expected {
            if previous != kind {
                return Err(MessageError::InvalidCatalog(
                    "event timeline records SHOULD use the same index reference type".to_string(),
                ));
            }
        } else {
            expected = Some(kind);
        }
    }
    Ok(())
}

/// CMSF の SAP Type timeline の eventType (draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline))
///
/// SAP Type timeline の track は `packaging` を `eventtimeline` にし、`eventType` にこの値を
/// 持たなければならない (MUST)。値域は CMSF が定めるため、MSF-02 §14.2 の registry の初期値
/// とは独立に定数として持つ。catalog の要件は §3.8.2 (SAP Type timeline catalog
/// requirements) が定め、`depends` にこの timeline が記述する media track の名前を
/// ちょうど 1 要素で持つ。
pub const CMSF_SAP_TYPE_EVENT_TYPE: &str = "org.ietf.moq.cmsf.sap";

/// CMSF の SAP Type timeline の 1 record
///
/// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline): 各 record は Object の Location
/// (`L` index) と、`data` の 2 要素 (SAP type と media presentation time) を持つ。
/// `MsfEventTimeline` の `data_raw` は任意の JSON を保持するため、SAP Type timeline として
/// 解釈するときだけ、この型で値域を検証する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmsfSapTypeRecord {
    /// Object の Group ID
    pub group_id: u64,
    /// Object の Object ID
    pub object_id: u64,
    /// Object が始まる SAP type (0〜3)
    pub sap_type: u8,
    /// media presentation time (ms 単位の floor)
    ///
    /// SAP type が 1〜3 のときは T_SAP (\[ISOBMFF\] Annex I)、SAP type が 0 のときは
    /// Object 内のすべての media sample の最も早い presentation time である
    /// (draft-ietf-moq-cmsf-02 §3.8.1)。
    pub time_ms: i64,
}

impl CmsfSapTypeRecord {
    /// record の値域を検証する
    ///
    /// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline):
    /// - SAP type は 0, 1, 2, 3 のいずれか
    /// - Group の最初の Object (Object ID 0、draft-ietf-moq-msf-02 §6.2 (Object Numbering))
    ///   では SAP type は 1 か 2
    fn validate(&self) -> Result<(), MessageError> {
        if self.sap_type > 3 {
            return Err(MessageError::InvalidCatalog(format!(
                "SAP type timeline record has an invalid SAP type: {}",
                self.sap_type
            )));
        }
        if self.object_id == 0 && !matches!(self.sap_type, 1 | 2) {
            return Err(MessageError::InvalidCatalog(format!(
                "SAP type timeline record starts a Group with SAP type {} but CMSF requires 1 or 2",
                self.sap_type
            )));
        }
        Ok(())
    }

    /// record を `data` の 2 要素の JSON バイト列にする
    fn data_json(&self) -> Vec<u8> {
        nojson::Json(nojson::array(|f| {
            f.element(self.sap_type)?;
            f.element(self.time_ms)
        }))
        .to_string()
        .into_bytes()
    }
}

impl TryFrom<&MsfEventTimeline> for Vec<CmsfSapTypeRecord> {
    type Error = MessageError;

    /// SAP Type timeline を record の列に変換する
    ///
    /// # Errors
    ///
    /// - index が `L` でない entry がある: `InvalidCatalog`
    /// - `data` が 2 要素の整数配列でない: `InvalidCatalog`
    /// - SAP type が 0〜3 でない、または Object ID 0 で SAP type が 1 / 2 でない: `InvalidCatalog`
    fn try_from(timeline: &MsfEventTimeline) -> Result<Self, Self::Error> {
        timeline
            .0
            .iter()
            .map(|entry| {
                let MsfEventIndex::Location(group_id, object_id) = entry.index else {
                    // draft-ietf-moq-cmsf-02 §3.8.1: SAP Type timeline の index は
                    // `L` (Location) だけを許す
                    return Err(MessageError::InvalidCatalog(
                        "SAP type timeline entry does not use the Location index".to_string(),
                    ));
                };
                let text = core::str::from_utf8(&entry.data_raw).map_err(|_| {
                    MessageError::InvalidCatalog(
                        "SAP type timeline data is not valid UTF-8".to_string(),
                    )
                })?;
                let raw = nojson::RawJson::parse(text)?;
                let mut elements = raw.value().to_array()?;
                let Some(sap_type_value) = elements.next() else {
                    return Err(MessageError::InvalidCatalog(
                        "SAP type timeline data must be a two-element array".to_string(),
                    ));
                };
                let Some(time_value) = elements.next() else {
                    return Err(MessageError::InvalidCatalog(
                        "SAP type timeline data must be a two-element array".to_string(),
                    ));
                };
                if elements.next().is_some() {
                    return Err(MessageError::InvalidCatalog(
                        "SAP type timeline data must be a two-element array".to_string(),
                    ));
                }
                let sap_type =
                    u8::try_from(parse_integer_value(sap_type_value)?).map_err(|_| {
                        MessageError::InvalidCatalog(
                            "SAP type timeline SAP type is out of range".to_string(),
                        )
                    })?;
                let time_ms = i64::try_from(parse_integer_value(time_value)?).map_err(|_| {
                    MessageError::InvalidCatalog(
                        "SAP type timeline media presentation time is out of range".to_string(),
                    )
                })?;
                let record = CmsfSapTypeRecord {
                    group_id,
                    object_id,
                    sap_type,
                    time_ms,
                };
                record.validate()?;
                Ok(record)
            })
            .collect()
    }
}

impl TryFrom<&[CmsfSapTypeRecord]> for MsfEventTimeline {
    type Error = MessageError;

    /// record の列を SAP Type timeline に変換する
    ///
    /// # Errors
    ///
    /// - SAP type が 0〜3 でない、または Object ID 0 で SAP type が 1 / 2 でない: `InvalidCatalog`
    fn try_from(records: &[CmsfSapTypeRecord]) -> Result<Self, Self::Error> {
        let mut entries = Vec::with_capacity(records.len());
        for record in records {
            record.validate()?;
            entries.push(MsfEventTimelineEntry {
                index: MsfEventIndex::Location(record.group_id, record.object_id),
                data_raw: record.data_json(),
            });
        }
        Ok(Self(entries))
    }
}

/// SAP Type timeline の Object を逐次適用した結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmsfSapTypeTimelineOutcome {
    /// Object ID 0 の independent timeline を適用して record 列を置き換えた
    Replaced,
    /// Object ID 1 以降の incremental update を適用して record を追加した
    IncrementalApplied,
    /// 適用済みの Object または古い timeline Group の Object のため適用しなかった
    ///
    /// 文字列は英語のログ用の理由である。
    Ignored(&'static str),
}

/// SAP Type timeline の逐次適用状態
///
/// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating) は、publisher が
/// timeline track の各 Group の先頭 Object に independent timeline を置く SHOULD と、
/// 2 番目以降の Object に incremental update を置いてもよい MAY を定める。independent は
/// その時点でアクセス可能なすべての record を含み、incremental は直前の Object から追加された
/// record だけを含む。本状態はこの 2 種類の payload を順に適用し、購読者が利用できる現在の
/// record 列を保持する。
///
/// record 列は `(group_id, object_id)` の昇順に並べて保持する。MSF-02 §8.2 (Event Timeline
/// data format) も CMSF-02 §3.8.1 (SAP Type timeline) も JSON 配列の record 順を MUST に
/// していないため、payload の並び順は検証せず、状態の順序を Location 順に正規化する。
///
/// 1 つの payload 内に同じ Location の record が複数ある場合は `InvalidCatalog` にする。
/// 1 media Object について SAP type と media presentation time は 1 つに定まるべきであり、
/// 同じ Location に複数の record があるとどちらを使うかが一意に決まらないためである。
/// incremental update の record は、既存のどの record よりも後の Location でなければならない。
/// §3.8.3 の「直前の Object から追加された record」を、既存の record を更新せず末尾に追加する
/// ものとして扱う。既存と同じ Location もこの規則で拒否される。
///
/// independent timeline は状態を置き換える。空配列はアクセス可能な record がまだ無い
/// スナップショットとして受理し、状態を空にする (§3.8.3 は空配列を禁止しない)。
/// incremental update の空配列は追加する record が無い更新として受理し、状態を変えない。
///
/// `apply_independent` / `apply_incremental` は payload だけを適用する。timeline track
/// 自身の Object の重複・逆順を判定するには Object の Location が要るため、受信した Object を
/// 順に適用するときは [`CmsfSapTypeTimeline::apply_object`] を使う。
///
/// accessibleWindowTime による record の除外 (CMSF-02 §3.8.3) は、media track のカタログと
/// timeline track のカタログを突き合わせる呼び出し側の責務である。この状態は受け取った record
/// を窓で絞らず保持する。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CmsfSapTypeTimeline {
    /// 現在の record 列 (Location の昇順)
    records: Vec<CmsfSapTypeRecord>,
    /// 適用済みの最新 timeline Group ID
    latest_group: Option<u64>,
    /// 最後に適用した timeline track 自身の Location
    last_applied: Option<Location>,
}

impl CmsfSapTypeTimeline {
    /// 空の状態を作る
    pub fn new() -> Self {
        Self::default()
    }

    /// 現在の record 列を Location の昇順で返す
    pub fn records(&self) -> &[CmsfSapTypeRecord] {
        &self.records
    }

    /// 指定の Location の record を返す
    pub fn get(&self, group_id: u64, object_id: u64) -> Option<&CmsfSapTypeRecord> {
        self.records
            .binary_search_by_key(&(group_id, object_id), |record| {
                (record.group_id, record.object_id)
            })
            .ok()
            .map(|index| &self.records[index])
    }

    /// 保持している record の数を返す
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// record を 1 つも保持していないか
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// independent timeline を適用し、record 列を置き換える
    ///
    /// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): independent timeline は
    /// その時点でアクセス可能なすべての record を含むスナップショットである。既存の状態は
    /// payload の内容で完全に置き換え、空配列なら状態を空にする。
    ///
    /// # Errors
    ///
    /// - timeline が SAP Type timeline の record として不正: `InvalidCatalog`
    /// - payload 内に同じ Location の record がある: `InvalidCatalog`
    ///
    /// 失敗時は状態を変更しない。
    pub fn apply_independent(&mut self, timeline: &MsfEventTimeline) -> Result<(), MessageError> {
        let mut records = Vec::<CmsfSapTypeRecord>::try_from(timeline)?;
        records.sort_by_key(|record| (record.group_id, record.object_id));
        validate_unique_sap_type_locations(&records)?;
        self.records = records;
        Ok(())
    }

    /// incremental update を適用し、record を追加する
    ///
    /// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): incremental update は
    /// 直前の Object から追加された record だけを含む。payload の record は既存のどの record
    /// よりも後の Location でなければならず、既存と同じ Location や既存の最大 Location 以下は
    /// `InvalidCatalog` にする。空配列は追加する record が無い更新として受理し、状態を
    /// 変えない。
    ///
    /// # Errors
    ///
    /// - timeline が SAP Type timeline の record として不正: `InvalidCatalog`
    /// - payload 内に同じ Location の record がある: `InvalidCatalog`
    /// - payload の record が既存の最大 Location 以下: `InvalidCatalog`
    ///
    /// 失敗時は状態を変更しない。
    pub fn apply_incremental(&mut self, timeline: &MsfEventTimeline) -> Result<(), MessageError> {
        let mut records = Vec::<CmsfSapTypeRecord>::try_from(timeline)?;
        records.sort_by_key(|record| (record.group_id, record.object_id));
        validate_unique_sap_type_locations(&records)?;
        for record in &records {
            if self.get(record.group_id, record.object_id).is_some() {
                return Err(MessageError::InvalidCatalog(format!(
                    "SAP type timeline has duplicate Location [{}, {}]",
                    record.group_id, record.object_id
                )));
            }
        }
        if let Some(first) = records.first()
            && let Some(last) = self.records.last()
        {
            let first_location = (first.group_id, first.object_id);
            let last_location = (last.group_id, last.object_id);
            if first_location <= last_location {
                return Err(MessageError::InvalidCatalog(format!(
                    "SAP type timeline incremental update has Location [{}, {}] which is not after the existing maximum Location [{}, {}]",
                    first.group_id, first.object_id, last.group_id, last.object_id
                )));
            }
        }
        self.records.extend(records);
        Ok(())
    }

    /// timeline track の 1 Object を受信したときの Location から適用する
    ///
    /// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): timeline track の Group の
    /// 先頭 Object (Object ID 0) は independent timeline であり、2 番目以降の Object (Object ID
    /// 1 以上) は incremental update である。`MsfCatalogReceiver` と同じく、適用済みの最新
    /// Group より前の timeline Group と、最後に適用した Object と同じかそれより前の Location は
    /// payload を読む前に `Ignored` にする。FETCH 応答と購読の両方で同じ timeline Object が
    /// 届いても二重に適用しないためである。
    ///
    /// # Errors
    ///
    /// payload が SAP Type timeline として不正で [`CmsfSapTypeTimeline::apply_independent`] または
    /// [`CmsfSapTypeTimeline::apply_incremental`] が失敗した場合。失敗時は record 列と適用済み
    /// Location のどちらも変更しない。
    pub fn apply_object(
        &mut self,
        timeline_location: Location,
        timeline: &MsfEventTimeline,
    ) -> Result<CmsfSapTypeTimelineOutcome, MessageError> {
        if let Some(latest) = self.latest_group
            && timeline_location.group_id < latest
        {
            return Ok(CmsfSapTypeTimelineOutcome::Ignored(
                "SAP timeline object precedes the latest group",
            ));
        }
        if let Some(last) = self.last_applied
            && timeline_location <= last
        {
            return Ok(CmsfSapTypeTimelineOutcome::Ignored(
                "duplicate or out-of-order SAP timeline object",
            ));
        }
        let outcome = if timeline_location.object_id == 0 {
            self.apply_independent(timeline)?;
            CmsfSapTypeTimelineOutcome::Replaced
        } else {
            self.apply_incremental(timeline)?;
            CmsfSapTypeTimelineOutcome::IncrementalApplied
        };
        self.latest_group = Some(timeline_location.group_id);
        self.last_applied = Some(timeline_location);
        Ok(outcome)
    }

    /// 保持している record を Location の昇順の timeline に戻す
    ///
    /// # Errors
    ///
    /// record は適用時に検証済みであるため、この状態から作られる限り失敗しない。
    /// `MsfEventTimeline::try_from` の検証をそのまま通すため `Result` を返す。
    pub fn to_timeline(&self) -> Result<MsfEventTimeline, MessageError> {
        MsfEventTimeline::try_from(self.records.as_slice())
    }
}

/// Location 順に並べた SAP Type timeline の record に重複がないことを検証する
fn validate_unique_sap_type_locations(records: &[CmsfSapTypeRecord]) -> Result<(), MessageError> {
    for pair in records.windows(2) {
        if (pair[0].group_id, pair[0].object_id) == (pair[1].group_id, pair[1].object_id) {
            return Err(MessageError::InvalidCatalog(format!(
                "SAP type timeline has duplicate Location [{}, {}]",
                pair[0].group_id, pair[0].object_id
            )));
        }
    }
    Ok(())
}

// ─── 内部デコード・検証ヘルパー ────────────────────────────────────────────────────

/// 同一グループ内で宣言された targetLatency が一致することを検証する
///
/// draft-ietf-moq-msf-02 §5.2.9 (Target latency): isLive=false のトラックでは targetLatency は無視されるため、
/// 同一 group 内の isLive=true かつ targetLatency を宣言したトラック間で一致することのみを検証する。
/// また同節は「フィールドが無い場合、isLive が TRUE なら player が遅延を選んでよい (MAY)」と定めるため、
/// 省略されたトラックは比較対象に加えない。
///
/// "All tracks belonging to the same render group MUST have identical target latencies." の主語は
/// 宣言の有無を限定せず逐語からは一意に決まらないため、本実装は MUST を「targetLatency を宣言した
/// トラック同士の同一性」と解釈する。省略時は player が値を選ぶ (MAY) ため player が宣言値と同じ値を
/// 選べば MUST は満たせ、省略を不一致として扱うと同一 group 内でフィールドを使い分ける構成まで
/// 拒否してしまうためである。この仕様は将来変更される可能性がある。
fn validate_group_target_latency(
    tracks: &[MsfTrack],
    group_name: &str,
    get_group: impl Fn(&MsfTrack) -> Option<u64>,
) -> Result<(), MessageError> {
    let mut seen: hashbrown::HashMap<u64, u64> = hashbrown::HashMap::new();
    for t in tracks {
        // isLive=false のトラックでは targetLatency は無視されるため比較対象外とする
        if !t.is_live {
            continue;
        }
        // 省略された targetLatency は player の裁量 (MAY) に委ねられるため比較対象外とする
        let Some(latency) = t.target_latency else {
            continue;
        };
        if let Some(gid) = get_group(t) {
            match seen.entry(gid) {
                hashbrown::hash_map::Entry::Vacant(e) => {
                    e.insert(latency);
                }
                hashbrown::hash_map::Entry::Occupied(e) => {
                    if *e.get() != latency {
                        return Err(MessageError::InvalidCatalog(format!(
                            "tracks in {group_name} {gid} have different targetLatency values"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// 同一グループ内で宣言された buffers が一致することを検証する
///
/// draft-ietf-moq-msf-02 §5.2.10 (Buffers): isLive=false のトラックでは buffers は無視されるため、
/// 同一 group 内の isLive=true かつ buffers を宣言したトラック間で一致することのみを検証する。
/// また同節は「フィールドが無い場合、isLive が TRUE なら player がバッファを選んでよい (MAY)」と定めるため、
/// 省略されたトラックは比較対象に加えない。
///
/// "All tracks belonging to the same render group MUST have identical target buffers." の解釈は
/// `validate_group_target_latency` と同じく「buffers を宣言したトラック同士の同一性」とし、
/// 省略されたトラックは比較対象外とする。この仕様は将来変更される可能性がある。
/// `MsfBuffers` 内部の `target` / `min` / `max` の省略規則はここでは扱わない。
fn validate_group_buffers(
    tracks: &[MsfTrack],
    group_name: &str,
    get_group: impl Fn(&MsfTrack) -> Option<u64>,
) -> Result<(), MessageError> {
    let mut seen: hashbrown::HashMap<u64, MsfBuffers> = hashbrown::HashMap::new();
    for t in tracks {
        // isLive=false のトラックでは buffers は無視されるため比較対象外とする
        if !t.is_live {
            continue;
        }
        // 省略された buffers は player の裁量 (MAY) に委ねられるため比較対象外とする
        let Some(buffers) = t.buffers else {
            continue;
        };
        if let Some(gid) = get_group(t) {
            match seen.entry(gid) {
                hashbrown::hash_map::Entry::Vacant(e) => {
                    e.insert(buffers);
                }
                hashbrown::hash_map::Entry::Occupied(e) => {
                    if *e.get() != buffers {
                        return Err(MessageError::InvalidCatalog(format!(
                            "tracks in {group_name} {gid} have different buffers values"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// codec 文字列がレジストリの登録名に一致するかを判定する
///
/// draft-ietf-moq-msf-02 §5.2.19 (Codec) が参照する登録表記に一致するかで判定する。
/// 登録名との完全一致、または `登録名 + separator` で始まる文字列を一致とみなす。
/// 登録表記の `*` は可変サフィックスを表し、`*` に隣接する区切り文字も可変部分に含めるため、
/// 登録名単独 (`av01`) と区切り文字だけの `名前.` / `名前-` も一致とする。
fn codec_matches_registry_name(codec: &str, name: &str, separator: u8) -> bool {
    codec == name
        || (codec.starts_with(name) && codec.as_bytes().get(name.len()) == Some(&separator))
}

/// codec 文字列が audio codec の登録表記に一致するかを判定する
///
/// WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §3 (Audio Codec Registry) の
/// 登録名 (`flac` / `mp3` / `opus` / `vorbis` / `ulaw` / `alaw` / `mp4a.*` / `pcm-*`) に
/// 一致する場合に true を返す。登録内容は WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §3 (Audio Codec Registry)
/// に基づく。本文は `refs/webcodecs/webcodecs-codec-registry-20260212.txt` に保存している。
/// 既存エントリは削除・非推奨にできないため、新規登録があれば同じ定数表に追記する。
pub fn is_audio_codec(codec: &str) -> bool {
    // 登録表記が名前だけの codec (`flac` / `mp3` / `opus` / `vorbis` / `ulaw` / `alaw`) は完全一致のみ
    const EXACT_NAMES: [&str; 6] = ["flac", "mp3", "opus", "vorbis", "ulaw", "alaw"];
    if EXACT_NAMES.contains(&codec) {
        return true;
    }
    // `mp4a.*` は `mp4a` 単独と `mp4a.` 始まり、`pcm-*` は `pcm` 単独と `pcm-` 始まり
    codec_matches_registry_name(codec, "mp4a", b'.')
        || codec_matches_registry_name(codec, "pcm", b'-')
}

/// codec 文字列が video codec の登録表記に一致するかを判定する
///
/// WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §4 (Video Codec Registry) の
/// 登録名 (`vp8` / `av01.*` / `avc1.*` / `avc3.*` / `hev1.*` / `hvc1.*` / `vp09.*`) に
/// 一致する場合に true を返す。ISO BMFF の sample entry から導いた `vp08.*` も VP8 を
/// 表すため受理する。登録内容は WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §4 (Video Codec Registry)
/// に基づく。本文は `refs/webcodecs/webcodecs-codec-registry-20260212.txt` に保存している。
/// 既存エントリは削除・非推奨にできないため、新規登録があれば同じ定数表に追記する。
pub fn is_video_codec(codec: &str) -> bool {
    // 登録表記が名前だけの codec (`vp8`) は完全一致のみ。ISO BMFF の sample entry から
    // 導いた `vp08.*` も VP8 を表すため受理する (CMAF / LOCMAF の publisher が
    // sample entry から codec 文字列を導くと `vp08.00.00.08` になる)
    if codec == "vp8" || codec == "vp08" || codec.starts_with("vp08.") {
        return true;
    }
    // `av01.*` / `avc1.*` / `avc3.*` / `hev1.*` / `hvc1.*` / `vp09.*` は登録名単独と `登録名.` 始まり
    const VARIABLE_NAMES: [&str; 6] = ["av01", "avc1", "avc3", "hev1", "hvc1", "vp09"];
    VARIABLE_NAMES
        .iter()
        .any(|name| codec_matches_registry_name(codec, name, b'.'))
}

/// 適用外の track に含めてはならない SHOULD NOT のフィールドを検証する
///
/// draft-ietf-moq-msf-02 §5.2.4.1 (Required fields per packaging and track type):
/// "Fields with no meaning for a given pair SHOULD NOT be included; parsers ignore fields
/// they do not understand."
/// 同 draft §5.2.21 (Framerate): "This property SHOULD only accompany video or other
/// frame-based content." / §5.2.25 (Maximum GOP Duration): "This property SHOULD only
/// accompany video tracks." / §5.2.27 / §5.2.28 (Width / Height): "This property SHOULD
/// accompany tracks which have a visual representation." / §5.2.31 / §5.2.32 (Display width /
/// Display height): "This property SHOULD only accompany tracks which have a visual
/// representation." / §5.2.29 (Audio sample rate): "This property MUST accompany tracks for
/// which audio codecs are specified." / §5.2.30 (Channel configuration): "This property MUST
/// accompany tracks for which audio codecs are specified."
///
/// audio-only の track と media 以外の packaging の track では、映像向けのフィールドを
/// 適用外と判定できるため拒否する。video-only の track と media 以外の packaging の track では
/// 音声向けのフィールド (samplerate / channelConfig) を拒否する。
/// ただし §5.2.29 / §5.2.30 の MUST は §5.2.4.1 の SHOULD NOT より強い制約であり
/// ("Where an individual field definition sets a stricter constraint (e.g. Conditional), that
/// constraint wins.")、音声 codec / role / mimeType を持つ track では音声向けのフィールドを
/// 拒否しない。種別を判定できない media track では適用外と断定できないため、映像向け /
/// 音声向けのいずれも拒否しない。
fn validate_inapplicable_media_fields(
    track: &MsfTrack,
    audio_only: bool,
    video_only: bool,
    non_media_packaging: bool,
    require_audio: bool,
) -> Result<(), MessageError> {
    if audio_only || non_media_packaging {
        let present_field = [
            ("framerate", track.framerate.is_some()),
            ("maxGopDuration", track.max_gop_duration.is_some()),
            ("width", track.width.is_some()),
            ("height", track.height.is_some()),
            ("displayWidth", track.display_width.is_some()),
            ("displayHeight", track.display_height.is_some()),
        ]
        .into_iter()
        .find_map(|(field, present)| present.then_some(field));
        if let Some(field) = present_field {
            let reason = if audio_only {
                String::from("an audio-only track")
            } else {
                format!("packaging '{}'", track.packaging.as_str())
            };
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' SHOULD NOT specify {field} for {reason}",
                track.name
            )));
        }
    }
    if !require_audio && (video_only || non_media_packaging) {
        let present_field = [
            ("samplerate", track.samplerate.is_some()),
            ("channelConfig", track.channel_config.is_some()),
        ]
        .into_iter()
        .find_map(|(field, present)| present.then_some(field));
        if let Some(field) = present_field {
            let reason = if video_only {
                String::from("a video-only track")
            } else {
                format!("packaging '{}'", track.packaging.as_str())
            };
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' SHOULD NOT specify {field} for {reason}",
                track.name
            )));
        }
    }
    Ok(())
}

/// codec / bitrate / samplerate / channelConfig の必須フィールドを検証する
///
/// draft-ietf-moq-msf-02 §5.2.19 (Codec) / §5.2.23 (Maximum Bitrate) /
/// §5.2.29 (Audio sample rate) / §5.2.30 (Channel configuration)。
/// 必須条件は codec が定まるトラック (audio / video) に課され、role の有無には依存しない。
/// そのため codec 文字列から audio / video を判定して要求する。role が `video` / `audio` /
/// `audiodescription` (§5.2.7 Table 7 の予約 role のうち audio / video に対応するもの) の
/// トラックには、従来どおり role に基づく要求も重ねて適用する。`signlanguage` は Table 7 で
/// "A visual track for hearing impaired users." と定められる visual track のため video として
/// 扱う。
/// codec からも role からも種別を判定できないトラック (codec なし、または登録外の codec で
/// role からも audio / video と判定できない場合) は codec に基づく要求を行わない。
/// この仕様は将来変更される可能性がある。
fn validate_media_track_fields(track: &MsfTrack) -> Result<(), MessageError> {
    let role = track.role.as_deref();
    let role_audio = matches!(role, Some("audio") | Some("audiodescription"));
    // §5.2.7 Table 7 の `signlanguage` は "A visual track for hearing impaired users." のため video
    let role_video = matches!(role, Some("video") | Some("signlanguage"));

    let codec_audio = track.codec.as_deref().is_some_and(is_audio_codec);
    let codec_video = track.codec.as_deref().is_some_and(is_video_codec);
    // mimeType は RFC 6838 §4.2 により大文字小文字を区別しない。登録外 codec でも
    // audio/ / video/ を示す場合は media track として MUST を課す
    let mime_audio = track
        .mime_type
        .as_deref()
        .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("audio/"));
    let mime_video = track
        .mime_type
        .as_deref()
        .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("video/"));

    // draft-ietf-moq-msf-02 §5.2.4.1 (Required fields per packaging and track type) の
    // Table 6 と draft-ietf-moq-cmsf-02 §3.7.2 (Required fields per packaging and role) の
    // Table 3: (packaging, role) ごとの追加必須フィールド。個別フィールドの Conditional MUST
    // (bitrate / samplerate / channelConfig など) はこの後の codec 由来検証でも適用する。
    // cmaf の Table 3 は initRef も要求するが、initRef の存在と参照先は validate_init_refs が
    // 全 role について検査する。
    if matches!(track.packaging, MsfPackaging::Loc | MsfPackaging::Cmaf) {
        if matches!(role, Some("video") | Some("signlanguage")) && track.framerate.is_none() {
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' with role '{}' MUST specify framerate",
                track.name,
                role.unwrap_or("")
            )));
        }
        if role == Some("audiodescription") && track.lang.is_none() {
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' with role 'audiodescription' MUST specify lang",
                track.name
            )));
        }
    }

    // role / codec / mimeType の判定が食い違う場合は、両方の要求を重ねて適用する
    let require_audio = role_audio || codec_audio || mime_audio;
    let require_video = role_video || codec_video || mime_video;
    // draft-ietf-moq-msf-02 §5.2.21 / §5.2.25 / §5.2.27 / §5.2.28 / §5.2.31 / §5.2.32 の
    // SHOULD NOT: audio-only の track と media 以外の packaging の track に、映像向けの
    // フィールドが含まれていないことを検証する。同 §5.2.4.1 の SHOULD NOT に従い、
    // video-only の track と media 以外の packaging の track では音声向けのフィールド
    // (samplerate / channelConfig) も含まれていないことを検証する (§5.2.29 / §5.2.30 の
    // MUST が適用される音声の track は除く)。
    let audio_only = require_audio && !require_video;
    let video_only = require_video && !require_audio;
    let non_media_packaging = matches!(
        track.packaging,
        MsfPackaging::MediaTimeline
            | MsfPackaging::EventTimeline
            | MsfPackaging::MoqLog
            | MsfPackaging::MoqMetrics
            | MsfPackaging::Catalog
    );
    if audio_only || video_only || non_media_packaging {
        validate_inapplicable_media_fields(
            track,
            audio_only,
            video_only,
            non_media_packaging,
            require_audio,
        )?;
    }
    if !require_audio && !require_video {
        return Ok(());
    }

    // 要求の根拠 (role / codec / mimeType) をすべてエラーメッセージに含める。
    // 成功経路で String を確保しないよう、エラー分岐の中でだけ組み立てる。
    let requirement_source = || {
        let mut sources = Vec::new();
        if role_audio || role_video {
            sources.push(format!("role '{}'", role.unwrap_or("")));
        }
        if codec_audio || codec_video {
            sources.push(format!("codec '{}'", track.codec.as_deref().unwrap_or("")));
        }
        if mime_audio || mime_video {
            sources.push(format!(
                "mimeType '{}'",
                track.mime_type.as_deref().unwrap_or("")
            ));
        }
        sources.join(" / ")
    };

    if track.codec.is_none() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{}' with {} MUST specify codec",
            track.name,
            requirement_source()
        )));
    }

    if track.bitrate.is_none() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{}' with {} MUST specify bitrate",
            track.name,
            requirement_source()
        )));
    }

    if require_audio {
        if track.samplerate.is_none() {
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' with {} MUST specify samplerate",
                track.name,
                requirement_source()
            )));
        }
        if track.channel_config.is_none() {
            return Err(MessageError::InvalidCatalog(format!(
                "track '{}' with {} MUST specify channelConfig",
                track.name,
                requirement_source()
            )));
        }
    }
    Ok(())
}

/// initDataList の id が catalog 内で一意であることを検証する
///
/// draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List): id は catalog 内で一意。
fn validate_init_data_list_unique(init_data_list: &[MsfInitData]) -> Result<(), MessageError> {
    let mut seen_ids = hashbrown::HashSet::new();
    for entry in init_data_list {
        if !seen_ids.insert(entry.id.as_str()) {
            return Err(MessageError::InvalidCatalog(format!(
                "duplicate initDataList id '{}'",
                entry.id
            )));
        }
    }
    Ok(())
}

/// tracks / publishTracks の initRef が initDataList の id を指すことを検証する
///
/// draft-ietf-moq-msf-02 §5.2.14 (Initialization reference): initRef は initDataList の
/// id を指す。完全カタログ単体で参照整合性を検証する。
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization headers): cmaf の track は initRef を
/// 必須とし、参照先の initDataList entry の type は inline または track-property で
/// なければならない。object-property は使用できない。track-property は data に
/// VIDEO_CONFIG (0x0D) または AUDIO_CONFIG (0x0F) を持ち、role が video なら
/// VIDEO_CONFIG、audio なら AUDIO_CONFIG に対応する。それ以外の role は inline を
/// 使わなければならない。
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) / §6 (CMAF Header Delivery):
/// locmaf の track も全 role で initRef を必須とするが、参照先の initDataList entry の
/// type は問わない (inline は一般的な例にすぎない)。
/// init segment の中身 (ftyp / moov) はコアが ISO BMFF に依存しないため検証しない。
fn validate_init_refs(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
    init_data_list: &[MsfInitData],
) -> Result<(), MessageError> {
    // initRef の解決は、initDataList の id を 1 回だけ索引化して O(1) で行う。
    // catalog のトラック数 M と initDataList の件数 D に対して O(M * D) だった
    // 線形探索を O(M + D) にする。
    // CMSF は参照先の type も見るため、id から entry への索引にする。
    let entries: hashbrown::HashMap<&str, &MsfInitData> = init_data_list
        .iter()
        .map(|data| (data.id.as_str(), data))
        .collect();
    for t in tracks.iter().chain(publish_tracks.iter()) {
        if matches!(t.packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
            // draft-ietf-moq-cmsf-02 §3.1: cmaf の track は initRef 必須
            // draft-einarsson-moq-locmaf-02 §5: locmaf の track も全 role で initRef 必須
            let Some(ref init_ref) = t.init_ref else {
                return Err(MessageError::InvalidCatalog(format!(
                    "track '{}' with packaging '{}' MUST specify initRef",
                    t.name,
                    t.packaging.as_str()
                )));
            };
            let Some(entry) = entries.get(init_ref.as_str()) else {
                return Err(MessageError::InvalidCatalog(format!(
                    "initRef '{init_ref}' does not match any initDataList id"
                )));
            };
            // draft-ietf-moq-cmsf-02 §3.1: cmaf は inline と track-property だけを許し、
            // object-property を禁止する。track-property は role と property type が
            // 対応していなければならない。
            // draft-einarsson-moq-locmaf-02 §5 / §6: locmaf は参照先の type を問わない
            if matches!(t.packaging, MsfPackaging::Cmaf) {
                match entry.kind {
                    MsfInitDataKind::Inline => {}
                    MsfInitDataKind::TrackProperty => {
                        let role = t.role.as_deref();
                        let expected = match role {
                            Some("video") => Some(PROP_VIDEO_CONFIG),
                            Some("audio") => Some(PROP_AUDIO_CONFIG),
                            _ => None,
                        };
                        let Some(expected) = expected else {
                            return Err(MessageError::InvalidCatalog(format!(
                                "track '{}' with packaging 'cmaf' and role {:?} MUST use an inline initDataList entry, but '{init_ref}' is a track-property entry",
                                t.name, t.role
                            )));
                        };
                        let Some(property_type) = init_data_property_type(entry) else {
                            return Err(MessageError::InvalidCatalog(format!(
                                "track '{}' with packaging 'cmaf' references '{init_ref}' whose track-property data is not a valid property type",
                                t.name
                            )));
                        };
                        if property_type != expected {
                            return Err(MessageError::InvalidCatalog(format!(
                                "track '{}' with packaging 'cmaf' and role {:?} MUST reference the Track property type 0x{expected:02X}, but '{init_ref}' uses 0x{property_type:02X}",
                                t.name, t.role
                            )));
                        }
                    }
                    MsfInitDataKind::ObjectProperty => {
                        return Err(MessageError::InvalidCatalog(format!(
                            "track '{}' with packaging 'cmaf' MUST NOT reference object-property initDataList entry '{init_ref}'",
                            t.name
                        )));
                    }
                }
            }
            continue;
        }
        if let Some(ref init_ref) = t.init_ref
            && !entries.contains_key(init_ref.as_str())
        {
            return Err(MessageError::InvalidCatalog(format!(
                "initRef '{init_ref}' does not match any initDataList id"
            )));
        }
    }
    Ok(())
}

/// targetLatency / buffers の共存禁止を検証する
///
/// draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers)。MsfTrack と
/// MsfCloneTrack で同一の規則。
fn validate_target_latency_buffers_exclusive(
    target_latency: Option<u64>,
    buffers: Option<&MsfBuffers>,
) -> Result<(), MessageError> {
    if target_latency.is_some() && buffers.is_some() {
        return Err(MessageError::InvalidCatalog(
            "targetLatency and buffers MUST NOT be present together".to_string(),
        ));
    }
    Ok(())
}

/// CMSF の track-level フィールドを扱うかの判定
///
/// draft-ietf-moq-msf-02 §5.2.4.1 (Required fields per packaging and track type) は、
/// ある (packaging, role) の組で意味を持たないフィールドを SHOULD NOT で除外し、
/// パーサは理解できないフィールドを無視するよう定める。
/// draft-ietf-moq-cmsf-02 §3.7.4 が追加した maxGrpSapStartingType /
/// maxObjSapStartingType は cmaf の track で意味を持つ。draft-einarsson-moq-locmaf-02
/// §5 (Catalog Signaling) は、Object payload の符号化を除いて locmaf の track が cmaf の
/// track と同じ packaging に従うと定めるため、locmaf の track でも同じフィールドが
/// 意味を持つ。
///
/// clone / update の断片は packaging を省略でき、その場合は親の packaging を継承する
/// (§5.1.6)。そのため packaging だけでは「cmaf でも locmaf でもない」と確定できない場合がある。
/// packaging が必須の完全カタログの track では `PackagingUnknown` は現れない。
#[derive(Debug, Clone, Copy)]
enum CmsfFieldScope {
    /// この packaging ではフィールドが意味を持つので値を読んで検証する
    Read,
    /// この packaging ではフィールドが未知なので捨てる (encode では拒否する)
    Ignore,
    /// packaging が未確定 (断片で省略された) ので、親の継承解決まで判断を保留する
    Defer,
}

/// packaging から CMSF の track-level フィールドの扱いを決める
fn cmsf_field_scope(packaging: Option<&MsfPackaging>) -> CmsfFieldScope {
    match packaging {
        Some(MsfPackaging::Cmaf | MsfPackaging::Locmaf) => CmsfFieldScope::Read,
        Some(_) => CmsfFieldScope::Ignore,
        None => CmsfFieldScope::Defer,
    }
}

/// packaging から `emsg` の扱いを決める
///
/// draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): `emsg` は packaging が
/// `cmaf` の track にだけ置ける (MUST NOT on a track whose packaging value is not
/// "cmaf")。そのため他の CMSF track-level フィールドを locmaf にも広げている扱いとは
/// 分け、cmaf だけで読む。
fn cmsf_emsg_scope(packaging: Option<&MsfPackaging>) -> CmsfFieldScope {
    match packaging {
        Some(MsfPackaging::Cmaf) => CmsfFieldScope::Read,
        Some(_) => CmsfFieldScope::Ignore,
        None => CmsfFieldScope::Defer,
    }
}

/// CMSF の SAP starting type の値域を検証する
///
/// draft-ietf-moq-cmsf-02 §3.7.4.1 / §3.7.4.2 は値域を定めていない。本実装は
/// §3.4 の MUST (Group は SAP type 1 か 2 で始まる) から maxGrpSapStartingType を
/// 1〜2 に限る。maxObjSapStartingType は、track の Object には必ず Group 先頭の
/// Object (SAP type 1 か 2) が含まれることから 1 以上に限る。
///
/// 上限は課さない。SAP type の値域を定める ISO/IEC 14496-12 は根拠資料に置いておらず、
/// 根拠のない上限を設けると他の publisher のカタログを丸ごと拒否してしまう。
/// §3.8.1 の「0,1,2 or 3」は SAP Type timeline の data の値域であり、このフィールドの
/// 値域ではない。
fn validate_cmsf_sap_starting_type_ranges(
    max_grp: Option<u64>,
    max_obj: Option<u64>,
) -> Result<(), MessageError> {
    if let Some(value) = max_grp
        && !(1..=2).contains(&value)
    {
        return Err(MessageError::InvalidCatalog(format!(
            "maxGrpSapStartingType MUST be 1 or 2, got {value}"
        )));
    }
    if let Some(value) = max_obj
        && value == 0
    {
        return Err(MessageError::InvalidCatalog(format!(
            "maxObjSapStartingType MUST be 1 or greater, got {value}"
        )));
    }
    Ok(())
}

/// CMSF の SAP starting type の大小関係を検証する
///
/// draft-ietf-moq-cmsf-02 §3.7.4.1 / §3.7.4.2。Group 先頭の Object は track の Object の
/// 一部なので、Object 全体の最大値は Group 先頭の最大値を下回らない。
///
/// 片方の値を親から継承し得る clone / update の断片では判定できないため、
/// 継承を解決した後の track にだけ適用する。
fn validate_cmsf_sap_starting_type_order(
    max_grp: Option<u64>,
    max_obj: Option<u64>,
) -> Result<(), MessageError> {
    if let (Some(obj), Some(grp)) = (max_obj, max_grp)
        && obj < grp
    {
        return Err(MessageError::InvalidCatalog(format!(
            "maxObjSapStartingType ({obj}) MUST NOT be less than maxGrpSapStartingType ({grp})"
        )));
    }
    Ok(())
}

/// cmaf / locmaf 以外の track / 断片が SAP starting type を持つのを拒否する
///
/// draft-ietf-moq-msf-02 §5.2.4.1 (Required fields per packaging and track type) の
/// SHOULD NOT により、CMSF の SAP starting type は cmaf / locmaf 以外の track では
/// 意味を持たない。
/// decode では捨てるため、encode 側の手組みの値はここで拒否して往復を崩さないようにする。
fn reject_cmsf_sap_starting_types_when_not_cmaf_or_locmaf(
    name: &str,
    max_grp: Option<u64>,
    max_obj: Option<u64>,
) -> Result<(), MessageError> {
    if max_grp.is_some() || max_obj.is_some() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{name}' MUST NOT specify maxGrpSapStartingType or maxObjSapStartingType unless packaging is 'cmaf' or 'locmaf'"
        )));
    }
    Ok(())
}

/// packaging が明示的に eventtimeline 以外のとき eventType を禁止する
///
/// draft-ietf-moq-msf-02 §5.2.6 (Event timeline type)。MsfTrack と MsfCloneTrack で
/// 同一の規則 (clone は packaging 省略時に親から継承し得るため None は対象外)。
fn validate_event_type_not_set_when_not_event_timeline(
    packaging: Option<&MsfPackaging>,
    event_type: Option<&str>,
) -> Result<(), MessageError> {
    if let Some(pkg) = packaging
        && !matches!(pkg, MsfPackaging::EventTimeline)
        && event_type.is_some()
    {
        return Err(MessageError::InvalidCatalog(
            "eventType MUST NOT be used when packaging is not 'eventtimeline'".to_string(),
        ));
    }
    Ok(())
}

/// depends 要素の形を検証する
///
/// Track Name は §5.2.3 / §11.2 の写像規則、renderGroup は Number であることを確認する。
/// 参照先がカタログ内に解決できるかは [`validate_catalog_dependencies`] が検査する。
fn validate_dependency_shape(dependency: &MsfDependency) -> Result<(), MessageError> {
    if let MsfDependency::TrackName(name) = dependency {
        catalog_track_name_bytes(name)?;
    }
    Ok(())
}

/// カタログ全体の depends 解決を検証する
///
/// draft-ietf-moq-msf-02 §5.2.15 (Dependencies): String 要素は依存元以外の track object の
/// Track Name にちょうど 1 つ一致し、Number 要素はカタログ内の renderGroup に一致しなければ
/// ならない。tracks と publishTracks の双方を対象とし、相互参照も許可する。
fn validate_catalog_dependencies(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
) -> Result<(), MessageError> {
    // 依存の解決は「track 数 × 依存数」の線形探索だと catalog の二乗の比較になる。
    // Track Name の出現数と renderGroup の存在を 1 回だけ索引化し、各依存を O(1) で
    // 解決する。§5.2.15 (Dependencies) は String 要素が依存元以外の track object の
    // Track Name にちょうど 1 つ一致し、Number 要素が catalog 内の renderGroup に一致する
    // ことを要求する。依存元自身の除外は、名前が一致するときだけ出現数から 1 を引く。
    let all_tracks = tracks.iter().chain(publish_tracks.iter());
    let mut name_counts: hashbrown::HashMap<&str, usize> = hashbrown::HashMap::new();
    let mut render_groups: hashbrown::HashSet<u64> = hashbrown::HashSet::new();
    for track in all_tracks {
        *name_counts.entry(track.name.as_str()).or_default() += 1;
        if let Some(render_group) = track.render_group {
            render_groups.insert(render_group);
        }
    }

    for source in tracks.iter().chain(publish_tracks.iter()) {
        for dependency in &source.depends {
            match dependency {
                MsfDependency::TrackName(name) => {
                    let total = name_counts.get(name.as_str()).copied().unwrap_or_default();
                    // 依存元自身は「other track object」に含めない
                    let matches = total - usize::from(source.name == name.as_str());
                    if matches != 1 {
                        return Err(MessageError::InvalidCatalog(format!(
                            "track '{}' depends on track name '{}' which MUST match exactly one other track (matched {matches})",
                            source.name, name
                        )));
                    }
                }
                MsfDependency::RenderGroup(render_group) => {
                    if !render_groups.contains(render_group) {
                        return Err(MessageError::InvalidCatalog(format!(
                            "track '{}' depends on renderGroup {render_group} which does not exist in the catalog",
                            source.name
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// 同じ altGroup の track が accessibleWindowTime を一致させることを検証する
///
/// draft-ietf-moq-msf-02 §5.2.45 (Accessible Window Time): 同じ alternate group の track は
/// 同じ accessibleWindowTime を持たなければならない (MUST)。全 track が持たない場合と、
/// 全 track が同じ値を持つ場合のどちらかだけを受理し、一部だけの保持と値の不一致を拒否する。
/// isLive の値による例外はない。
fn validate_alt_group_accessible_window_time(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
) -> Result<(), MessageError> {
    // §5.2.45 は「同じ alternate group に割り当てられた track」に例外を設けていないため、
    // tracks と publishTracks を合わせて 1 つの altGroup として扱う。
    let mut groups: hashbrown::HashMap<u64, AltGroupWindow> = hashbrown::HashMap::new();
    for track in tracks.iter().chain(publish_tracks.iter()) {
        let Some(group) = track.alt_group else {
            continue;
        };
        let entry = groups.entry(group).or_default();
        entry.members += 1;
        if let Some(value) = track.accessible_window_time {
            entry.with_value += 1;
            match entry.first_value {
                None => entry.first_value = Some(value),
                Some(first) if first != value => entry.mismatch = true,
                Some(_) => {}
            }
        }
    }
    for (group, entry) in groups {
        if entry.with_value == 0 {
            // 全 track が accessibleWindowTime を持たない場合は規則の対象外
            continue;
        }
        if entry.with_value != entry.members {
            return Err(MessageError::InvalidCatalog(format!(
                "tracks in altGroup {group} MUST all specify accessibleWindowTime or all omit it"
            )));
        }
        if entry.mismatch {
            return Err(MessageError::InvalidCatalog(format!(
                "tracks in altGroup {group} MUST have the same accessibleWindowTime"
            )));
        }
    }
    Ok(())
}

/// 同じ altGroup の cmaf track が streamMapping を一致させることを検証する
///
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): 同じ altGroup の値を持つ track は同じ
/// streamMapping を使わなければならない (MUST)。streamMapping は cmaf の
/// packagingMetadata に定義されたキーであり、キーが無い場合は group と仮定する。
/// loc の track は対象外とし、cmaf 以外の packaging の track は streamMapping を
/// 解釈しない。tracks と publishTracks は §5.2.45 の accessibleWindowTime と同じく
/// 合わせて 1 つの altGroup として扱う。
///
/// cmaf の multi-variant switching (§3.6) の制約はここでは検証しない。仕様が
/// `keyframeSpacing` を必須とするのは、altGroup 内で keyframe 間隔の異なる複数 track を
/// 配信する publisher であり、カタログだけでは multi-variant switching を使うかどうかを
/// 判定できない。そのため altGroup の存在だけで `keyframeSpacing` を必須にしない。
/// `keyframeSpacing` が Group 内の Object 数と一致すること、altGroup 内の全 Object の
/// media duration が同じであることは、カタログに Group 内の Object 数や Object の media
/// duration が現れないため検証できない。publisher 側の入力メタデータから検証できるものは
/// [`crate::msf::variant::validate_multi_variant_packaging`] が扱う。
fn validate_alt_group_stream_mapping(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
) -> Result<(), MessageError> {
    let mut groups: hashbrown::HashMap<u64, StreamMapping> = hashbrown::HashMap::new();
    for track in tracks.iter().chain(publish_tracks.iter()) {
        if !matches!(track.packaging, MsfPackaging::Cmaf) {
            continue;
        }
        let Some(group) = track.alt_group else {
            continue;
        };
        let mapping = track.stream_mapping()?.unwrap_or(StreamMapping::Group);
        if let Some(previous) = groups.get(&group) {
            if *previous != mapping {
                return Err(MessageError::InvalidCatalog(format!(
                    "tracks in altGroup {group} MUST use the same streamMapping"
                )));
            }
        } else {
            groups.insert(group, mapping);
        }
    }
    Ok(())
}

/// 同じ altGroup の track が参照する contentProtection の scheme を一致させる
///
/// draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme): "All tracks of a switching set MUST use
/// the same scheme." switching set は同じ altGroup を持つ track 群である (§3.2)。
/// track の contentProtectionRefIDs が参照する contentProtections entry の scheme を
/// altGroup ごとに比較し、異なる scheme が現れたら拒否する。
/// contentProtectionRefIDs を持たない track は scheme を持たないため比較対象にしない。
/// tracks と publishTracks は validate_alt_group_stream_mapping と同じく合わせて
/// 1 つの altGroup として扱う。
///
/// altGroup に属する 1 つの track が異なる scheme の entry を複数参照する場合も、
/// その track は単一の scheme を持たないため同じ規則で拒否する。
fn validate_alt_group_content_protection_scheme(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
    entries: &[CmsfContentProtection],
) -> Result<(), MessageError> {
    let schemes_by_ref: hashbrown::HashMap<&str, CmsfScheme> = entries
        .iter()
        .map(|entry| (entry.ref_id.as_str(), entry.scheme))
        .collect();
    let mut group_scheme: hashbrown::HashMap<u64, CmsfScheme> = hashbrown::HashMap::new();
    for track in tracks.iter().chain(publish_tracks.iter()) {
        let Some(group) = track.alt_group else {
            continue;
        };
        let Some(ref ids) = track.content_protection_ref_ids else {
            continue;
        };
        for id in ids {
            // 解決できない refID は validate_content_protection_refs が拒否する。
            let Some(&scheme) = schemes_by_ref.get(id.as_str()) else {
                continue;
            };
            match group_scheme.get(&group) {
                Some(&previous) if previous != scheme => {
                    return Err(MessageError::InvalidCatalog(format!(
                        "tracks in altGroup {group} MUST use the same content protection scheme"
                    )));
                }
                Some(_) => {}
                None => {
                    group_scheme.insert(group, scheme);
                }
            }
        }
    }
    Ok(())
}

/// altGroup ごとの accessibleWindowTime 集計
#[derive(Debug, Default)]
struct AltGroupWindow {
    /// 集計対象の track 数
    members: usize,
    /// accessibleWindowTime を持つ track 数
    with_value: usize,
    /// 最初に観測した値
    first_value: Option<u64>,
    /// 最初の値と異なる値を持つ track があったか
    mismatch: bool,
}

/// Media Timeline の depends が renderGroup の参照規則を満たすか検証する
///
/// draft-ietf-moq-msf-02 §7.2 (Media Timeline Catalog requirements): renderGroup 内の全 track が
/// 対象なら renderGroup を参照し個別名を参照してはならず、一部だけが対象なら renderGroup を
/// 参照せず個別名を参照しなければならない。catalog だけからは「一部だけ」を判定できないため、
/// 全 track が個別名で列挙されている場合と、renderGroup 参照と所属 track の個別名参照が併存する
/// 場合だけを拒否する。一部だけの判定は publisher の責務である。
fn validate_media_timeline_dependencies(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
) -> Result<(), MessageError> {
    let all_tracks = tracks
        .iter()
        .chain(publish_tracks.iter())
        .collect::<Vec<_>>();
    // renderGroup ごとの所属トラック数と名前別の所属数を 1 回だけ作る。source ごとに
    // 全 group / 全 member を走査すると source 数 × track 数の二乗になるため、
    // depends に現れた名前と renderGroup だけを引いて判定する。
    let mut group_index: hashbrown::HashMap<u64, usize> = hashbrown::HashMap::new();
    let mut groups: Vec<u64> = Vec::new();
    let mut member_counts: Vec<usize> = Vec::new();
    let mut name_counts_in_group: Vec<hashbrown::HashMap<&str, usize>> = Vec::new();
    for track in &all_tracks {
        let Some(group) = track.render_group else {
            continue;
        };
        let index = match group_index.get(&group) {
            Some(&index) => index,
            None => {
                let index = groups.len();
                group_index.insert(group, index);
                groups.push(group);
                member_counts.push(0);
                name_counts_in_group.push(hashbrown::HashMap::new());
                index
            }
        };
        member_counts[index] += 1;
        *name_counts_in_group[index]
            .entry(track.name.as_str())
            .or_default() += 1;
    }
    // 名前から所属 group と、その group 内での同名トラック数を引く索引
    let mut name_to_groups: hashbrown::HashMap<&str, Vec<(usize, usize)>> =
        hashbrown::HashMap::new();
    for (group_index, counts) in name_counts_in_group.iter().enumerate() {
        for (name, count) in counts {
            name_to_groups
                .entry(*name)
                .or_default()
                .push((group_index, *count));
        }
    }

    for source in &all_tracks {
        if source.packaging != MsfPackaging::MediaTimeline {
            continue;
        }
        // depends の名前 / renderGroup は集合として 1 回だけ作り、所属トラックごとの
        // 線形探索 (Vec::contains) を O(1) の照合にする。
        let referenced_names: hashbrown::HashSet<&str> = source
            .depends
            .iter()
            .filter_map(|dependency| match dependency {
                MsfDependency::TrackName(name) => Some(name.as_str()),
                MsfDependency::RenderGroup(_) => None,
            })
            .collect();
        let referenced_groups: hashbrown::HashSet<u64> = source
            .depends
            .iter()
            .filter_map(|dependency| match dependency {
                MsfDependency::RenderGroup(group) => Some(*group),
                MsfDependency::TrackName(_) => None,
            })
            .collect();

        // group ごとに、source 以外で名前参照されたトラック数を数える。
        // source 自身の名前が depends に含まれていても、source は所属から除外する。
        let mut referenced_member_counts: hashbrown::HashMap<usize, usize> =
            hashbrown::HashMap::new();
        for name in &referenced_names {
            let Some(entries) = name_to_groups.get(name) else {
                continue;
            };
            for &(group_index, count) in entries {
                let mut count = count;
                if source.render_group == Some(groups[group_index]) && source.name.as_str() == *name
                {
                    count -= 1;
                }
                if count > 0 {
                    *referenced_member_counts.entry(group_index).or_default() += count;
                }
            }
        }
        // renderGroup 参照を group の添字へ解決する
        let mut group_referenced: hashbrown::HashSet<usize> = hashbrown::HashSet::new();
        for group in &referenced_groups {
            if let Some(&group_index) = group_index.get(group) {
                group_referenced.insert(group_index);
            }
        }
        // 判定対象は、名前参照された group と renderGroup 参照された group だけである。
        // どちらにも現れない group は all_members_referenced も any_member_referenced も
        // 偽になるため、走査する必要がない。エラー順を初出順に保つため添字で昇順に並べる。
        let mut candidates: Vec<usize> = Vec::new();
        candidates.extend(referenced_member_counts.keys().copied());
        candidates.extend(group_referenced.iter().copied());
        candidates.sort_unstable();
        candidates.dedup();
        for group_index in candidates {
            let group = groups[group_index];
            // source 自身は所属トラックから除外する
            let member_count =
                member_counts[group_index] - usize::from(source.render_group == Some(group));
            if member_count == 0 {
                continue;
            }
            let referenced = referenced_member_counts
                .get(&group_index)
                .copied()
                .unwrap_or(0);
            let group_is_referenced = group_referenced.contains(&group_index);
            if referenced >= member_count && !group_is_referenced {
                return Err(MessageError::InvalidCatalog(format!(
                    "media timeline '{}' MUST reference renderGroup {group} instead of all of its tracks",
                    source.name
                )));
            }
            if group_is_referenced && referenced > 0 {
                return Err(MessageError::InvalidCatalog(format!(
                    "media timeline '{}' MUST NOT reference individual tracks in the referenced renderGroup {group}",
                    source.name
                )));
            }
        }
    }
    Ok(())
}

/// Event Timeline の index が MediaPtsMs (M) を使うか返す
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): index reference type は
/// T (wallclock) / L (Location) / M (media presentation time) の 3 種である。このうち
/// Media Timeline track を参照するのは M だけであり (§8.3)、T と L は Media Timeline track を
/// 参照しない。
fn event_timeline_uses_media_pts(timeline: &MsfEventTimeline) -> bool {
    timeline
        .0
        .iter()
        .any(|entry| matches!(entry.index, MsfEventIndex::MediaPtsMs(_)))
}

/// catalog 内の media timeline track を列挙する
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements) の depends が参照する
/// Media Timeline track は tracks と publishTracks の両方を対象にする。
fn media_timeline_tracks(catalog: &MsfCatalog) -> Vec<&MsfTrack> {
    catalog
        .tracks
        .iter()
        .chain(catalog.publish_tracks.iter())
        .filter(|track| track.packaging == MsfPackaging::MediaTimeline)
        .collect()
}

/// `depends` が catalog 内の media timeline track を 1 つ以上参照するか返す
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements): "If an Event Timeline
/// track has an index reference which refers to one or more Media Timeline tracks, then those
/// Media Timeline tracks MUST be listed in a 'depends' Section 5.2.15 field within the Event
/// Timeline track definition." track name と renderGroup のどちらの参照も、参照先が
/// packaging `mediatimeline` の track である場合だけ満たす。
fn depends_reference_media_timeline(media_tracks: &[&MsfTrack], depends: &[MsfDependency]) -> bool {
    depends.iter().any(|dependency| match dependency {
        MsfDependency::TrackName(name) => media_tracks.iter().any(|track| track.name == *name),
        MsfDependency::RenderGroup(group) => media_tracks
            .iter()
            .any(|track| track.render_group == Some(*group)),
    })
}

/// Event Timeline の index が参照する Media Timeline の depends を、指定した track に対して
/// 検証する
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements): "If an Event Timeline
/// track has an index reference which refers to one or more Media Timeline tracks, then those
/// Media Timeline tracks MUST be listed in a 'depends' Section 5.2.15 field within the Event
/// Timeline track definition."
///
/// `timeline` が MediaPtsMs (M) index を使う場合、`track` が packaging `eventtimeline` であり、
/// `track.depends` が catalog 内の media timeline track (track name または renderGroup) を
/// 1 つ以上参照することを検証する。T (wallclock) / L (Location) index は Media Timeline track を
/// 参照しないため、M を使わない payload では depends を要求しない。
///
/// catalog 全体で 1 つでも依存があれば通す [`validate_event_timeline_depends`] と違い、複数の
/// event timeline track がある場合に track ごとの depends を検証できる。
///
/// # Errors
///
/// - `timeline` が MediaPtsMs index を使い、`track` が packaging `eventtimeline` でない:
///   [`MessageError::InvalidCatalog`]
/// - `timeline` が MediaPtsMs index を使い、catalog に media timeline track が無い、または
///   `track.depends` が media timeline track を参照しない: [`MessageError::InvalidCatalog`]
pub fn validate_event_timeline_depends_for_track(
    catalog: &MsfCatalog,
    track: &MsfTrack,
    timeline: &MsfEventTimeline,
) -> Result<(), MessageError> {
    if !event_timeline_uses_media_pts(timeline) {
        return Ok(());
    }
    // draft-ietf-moq-msf-02 §8.3 は event timeline track の定義に depends を列挙する MUST を
    // 課す。eventtimeline 以外の track は event timeline の payload を持たないため拒否する。
    if track.packaging != MsfPackaging::EventTimeline {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{}' with MediaPtsMs index MUST have packaging 'eventtimeline'",
            track.name
        )));
    }
    let media_tracks = media_timeline_tracks(catalog);
    if media_tracks.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "event timeline with MediaPtsMs index requires a media timeline track".to_string(),
        ));
    }
    if !depends_reference_media_timeline(&media_tracks, &track.depends) {
        return Err(MessageError::InvalidCatalog(format!(
            "event timeline track '{}' with MediaPtsMs index MUST depend on a media timeline track",
            track.name
        )));
    }
    Ok(())
}

/// Event Timeline の index が参照する Media Timeline の depends を catalog 全体で検証する
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements): index が MediaPtsMs を
/// 参照する場合、対応する Media Timeline track を event timeline の `depends` に列挙しなければ
/// ならない。catalog だけでは event timeline payload の index と track の対応を判定できないため、
/// 本関数は catalog 内の eventtimeline track のうち少なくとも 1 つが media timeline を参照して
/// いることを確認する。複数の event timeline track がある場合は、track ごとに
/// [`validate_event_timeline_depends_for_track`] で検証する。
pub fn validate_event_timeline_depends(
    catalog: &MsfCatalog,
    timeline: &MsfEventTimeline,
) -> Result<(), MessageError> {
    if !event_timeline_uses_media_pts(timeline) {
        return Ok(());
    }

    let media_tracks = media_timeline_tracks(catalog);
    if media_tracks.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "event timeline with MediaPtsMs index requires a media timeline track".to_string(),
        ));
    }

    let referenced = catalog
        .tracks
        .iter()
        .chain(catalog.publish_tracks.iter())
        .filter(|track| track.packaging == MsfPackaging::EventTimeline)
        .any(|track| depends_reference_media_timeline(&media_tracks, &track.depends));
    if referenced {
        Ok(())
    } else {
        Err(MessageError::InvalidCatalog(
            "event timeline with MediaPtsMs index MUST depend on a media timeline track"
                .to_string(),
        ))
    }
}

/// packagingMetadata の構文を検証する
///
/// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata): `;` 区切りの `key=value` で、key と
/// value は case-sensitive、whitespace、`=`、`;` を含んではならない (MUST NOT)。空要素、
/// `=` を含まない要素、空の key / value も不正とする。未知の key は呼び出し側で無視する。
fn validate_packaging_metadata(value: &str) -> Result<(), MessageError> {
    if value.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "packagingMetadata MUST NOT be empty".to_string(),
        ));
    }
    for element in value.split(';') {
        if element.is_empty() {
            return Err(MessageError::InvalidCatalog(
                "packagingMetadata MUST NOT contain an empty element".to_string(),
            ));
        }
        let Some((key, value)) = element.split_once('=') else {
            return Err(MessageError::InvalidCatalog(
                "packagingMetadata element MUST be 'key=value'".to_string(),
            ));
        };
        if key.is_empty() {
            return Err(MessageError::InvalidCatalog(
                "packagingMetadata key MUST NOT be empty".to_string(),
            ));
        }
        if value.is_empty() {
            return Err(MessageError::InvalidCatalog(
                "packagingMetadata value MUST NOT be empty".to_string(),
            ));
        }
        if key
            .chars()
            .any(|c| c.is_whitespace() || c == '=' || c == ';')
        {
            return Err(MessageError::InvalidCatalog(
                "packagingMetadata key MUST NOT contain whitespace, '=' or ';'".to_string(),
            ));
        }
        if value
            .chars()
            .any(|c| c.is_whitespace() || c == '=' || c == ';')
        {
            return Err(MessageError::InvalidCatalog(
                "packagingMetadata value MUST NOT contain whitespace, '=' or ';'".to_string(),
            ));
        }
    }
    Ok(())
}

/// packagingMetadata の指定 key の値を返す
///
/// draft-ietf-moq-msf-02 §5.2.5 (Packaging metadata): `;` 区切りの `key=value` を
/// 先頭から探し、最初に現れた key の値を返す。未知の key は `None` になる。
/// 本関数は構文検証を行わない。decode / encode の入口では
/// [`validate_packaging_metadata`] が構文を検証する。
fn packaging_metadata_value<'a>(metadata: &'a str, key: &str) -> Option<&'a str> {
    metadata
        .split(';')
        .filter_map(|element| element.split_once('='))
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value)
}

/// `loc` / `cmaf` packaging の `streamMapping` の値域を検証する
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping): LOC publisher は
/// Table 1 の mapping mode (`group` / `object`) のいずれかを MUST 選択し、
/// §5.2.5 (Packaging metadata) の `streamMapping` で通知する。キーが無い場合は
/// `group` を既定とする。draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) は cmaf にも
/// 同じキーと値を定める。§5.2.5 は packaging ごとに定義されたキーだけを解釈し、
/// 他の packaging では未知キーとして無視することを MUST とするため、本関数は
/// packaging が `loc` または `cmaf` のときだけ呼ぶ。
fn validate_stream_mapping(metadata: Option<&str>) -> Result<(), MessageError> {
    let value = metadata.and_then(|metadata| {
        metadata
            .split(';')
            .filter_map(|element| element.split_once('='))
            .find(|(key, _)| *key == "streamMapping")
            .map(|(_, value)| value)
    });
    StreamMapping::from_value(value).map(|_| ())
}

/// 完全カタログのトラック 1 件が満たすべき MUST を検証する (encode 前 / delta add 適用前の検証用)
///
/// `decode_track` の構造体ベース検証と同等の規則を、手組みの `MsfTrack` に対しても
/// 適用する。JSON キーの存在で判定する `targetLatency` / `buffers` の共存は、
/// 構造体では両フィールドが `Some` であることで判定する。
///
/// - draft-ietf-moq-msf-02 §5.2.6 (Event timeline type)
/// - §5.2.9 (Target latency) / §5.2.10 (Buffers)
/// - §5.2.14 (Initialization reference) は呼び出し側で catalog 全体を検査する
/// - §5.2.33 (Language) / §5.2.34 (Parent name) / §5.2.36 (Track duration)
/// - §5.2.39 (Cipher suite) / §4.4.3 (Recommended encryption scheme)
/// - §7.2 (Media Timeline Catalog requirements) / §8.2 (Event Timeline Catalog requirements)
/// - §5.2.19 (Codec) / §5.2.23 (Maximum Bitrate) / §5.2.29 (Audio sample rate) /
///   §5.2.30 (Channel configuration)
/// - draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): cmaf / locmaf のトラックの
///   値域と大小関係、およびそれ以外のトラックでの値の禁止
fn validate_full_track(track: &MsfTrack) -> Result<(), MessageError> {
    // draft-ietf-moq-msf-02 §5.2.37 (Connection URI): connectionURI は
    // draft-ietf-moq-transport-23 §6.1 (MOQT URI Scheme) の endpoint URI でなければならない。
    if let Some(ref uri) = track.connection_uri {
        crate::msf::uri::validate_moqt_endpoint_uri(uri)?;
    }
    validate_auth_info_unique(track.auth_info.as_deref())?;
    if let Some(ref key) = track.track_base_key {
        base64_decode(key).map_err(|_| {
            MessageError::InvalidCatalog("trackBaseKey MUST be Base64 encoded".to_string())
        })?;
    }
    // draft-ietf-moq-msf-02 §5.2.2 (Track namespace) / §5.2.3 (Track name) / §11.2:
    // 手組みの値も decode と同じ写像規則で検証する。
    if let Some(ref metadata) = track.packaging_metadata {
        validate_packaging_metadata(metadata)?;
    }
    // draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) /
    // draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging metadata):
    // loc と cmaf の streamMapping は group / object のみ。他の packaging では未知キーと
    // して無視する。
    if matches!(track.packaging, MsfPackaging::Loc | MsfPackaging::Cmaf) {
        validate_stream_mapping(track.packaging_metadata.as_deref())?;
    }
    let name = catalog_track_name_bytes(&track.name)?;
    let namespace = match track.namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    // draft-ietf-moq-transport-23 §8.7: Full Track Name は 4,096 バイト以下
    validate_catalog_full_track_name(namespace.as_ref(), &name)?;
    for dependency in &track.depends {
        validate_dependency_shape(dependency)?;
    }

    // draft-ietf-moq-msf-02 §5.2.34 (Parent name): clone 操作内でのみ許可される
    if track.parent_name.is_some() {
        return Err(MessageError::InvalidCatalog(
            "parentName MUST only be included inside a clone operation in a delta update"
                .to_string(),
        ));
    }

    // draft-ietf-moq-msf-02 §5.2.6 (Event timeline type): eventtimeline なら eventType 必須
    let is_event_timeline = matches!(track.packaging, MsfPackaging::EventTimeline);
    if is_event_timeline && track.event_type.is_none() {
        return Err(MessageError::InvalidCatalog(
            "eventType is required when packaging is 'eventtimeline'".to_string(),
        ));
    }
    validate_event_type_not_set_when_not_event_timeline(
        Some(&track.packaging),
        track.event_type.as_deref(),
    )?;
    validate_cmsf_sap_timeline_track(track)?;

    // draft-ietf-moq-msf-02 §5.2.39 (Cipher suite) / §4.4.3 (Recommended encryption scheme):
    // cipherSuite は encryptionScheme が moq-secure-objects のときだけ必須。
    if track.encryption_scheme.as_deref() == Some("moq-secure-objects")
        && track.cipher_suite.is_none()
    {
        return Err(MessageError::InvalidCatalog(
            "cipherSuite MUST be present with moq-secure-objects".to_string(),
        ));
    }
    if track.encryption_scheme.as_deref() == Some("moq-secure-objects")
        && let Some(ref suite) = track.cipher_suite
        && !SUPPORTED_CIPHER_SUITES.contains(&suite.as_str())
    {
        return Err(MessageError::InvalidCatalog(format!(
            "unsupported cipherSuite '{suite}' with moq-secure-objects"
        )));
    }
    // framerate は有限値でなければならない (JSON の数値として inf / NaN を書けない)
    if let Some(rate) = track.framerate
        && !rate.is_finite()
    {
        return Err(MessageError::InvalidCatalog(
            "framerate MUST be finite".to_string(),
        ));
    }
    if track.encryption_scheme.as_deref() == Some("moq-secure-objects")
        && (track.key_id.is_none() || track.track_base_key.is_none())
    {
        return Err(MessageError::InvalidCatalog(
            "keyId and trackBaseKey MUST be present with moq-secure-objects".to_string(),
        ));
    }

    // draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers): 共存禁止
    validate_target_latency_buffers_exclusive(track.target_latency, track.buffers.as_ref())?;

    // draft-ietf-moq-msf-02 §5.2.36 (Track duration): isLive=true なら禁止
    if track.is_live && track.track_duration.is_some() {
        return Err(MessageError::InvalidCatalog(
            "trackDuration MUST NOT be included when isLive is true".to_string(),
        ));
    }

    // draft-ietf-moq-msf-02 §7.2 (Media Timeline Catalog requirements):
    // mediatimeline は depends 必須。mimeType の値は要求しない。
    let is_media_timeline = matches!(track.packaging, MsfPackaging::MediaTimeline);
    if is_media_timeline && track.depends.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "mediatimeline track MUST have a 'depends' attribute".to_string(),
        ));
    }

    // draft-ietf-moq-msf-02 §5.2.33 (Language): BCP 47 言語タグ
    if let Some(ref lang) = track.lang {
        validate_lang_tag(lang)?;
    }

    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): CMSF の track-level
    // フィールドは cmaf / locmaf の track で意味を持つ (draft-ietf-moq-msf-02 §5.2.4.1 の
    // SHOULD NOT)。draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling) により locmaf の
    // track も cmaf と同じ packaging に従うため、同じ規則で扱う。
    // cmaf / locmaf 以外の track に値があれば拒否し、そうでなければ値域と大小関係を検証する。
    // この関数は decode 済みの track、delta の add、clone / update の継承解決結果、
    // 完全カタログの encode のすべてに適用されるため、継承後の track もここで検証される。
    if matches!(track.packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
        validate_cmsf_sap_starting_type_ranges(
            track.max_grp_sap_starting_type,
            track.max_obj_sap_starting_type,
        )?;
        validate_cmsf_sap_starting_type_order(
            track.max_grp_sap_starting_type,
            track.max_obj_sap_starting_type,
        )?;
    } else {
        reject_cmsf_sap_starting_types_when_not_cmaf_or_locmaf(
            &track.name,
            track.max_grp_sap_starting_type,
            track.max_obj_sap_starting_type,
        )?;
    }

    // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): cmaf / locmaf の
    // track では空配列を拒否し、それ以外の track に値があれば拒否する。参照の解決は
    // カタログ全体を見る validate_content_protection_refs が行う。
    if matches!(track.packaging, MsfPackaging::Cmaf | MsfPackaging::Locmaf) {
        validate_content_protection_ref_ids_not_empty(
            &track.name,
            track.content_protection_ref_ids.as_deref(),
        )?;
    } else {
        reject_content_protection_ref_ids_when_not_cmaf_or_locmaf(
            &track.name,
            track.content_protection_ref_ids.as_deref(),
        )?;
    }

    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): emsg は cmaf の track だけが
    // 持つ。値がある場合は空配列と重複・重なりを拒否する。
    if matches!(track.packaging, MsfPackaging::Cmaf) {
        validate_cmsf_emsg(&track.name, track.emsg.as_deref())?;
    } else {
        reject_emsg_when_not_cmaf(&track.name, track.emsg.as_deref())?;
    }

    validate_media_track_fields(track)
}

/// Delta の clone トラック断片が満たすべき MUST を検証する (encode 前検証用)
///
/// `decode_clone_track` の検証と同等の規則を、手組みの `MsfCloneTrack` に適用する。
/// clone は親から属性を継承し得るため、欠如側の必須検査は行わない。
///
/// - draft-ietf-moq-msf-02 §5.2.6 (Event timeline type)
/// - §5.2.9 (Target latency) / §5.2.10 (Buffers)
/// - §5.2.33 (Language) / §5.2.36 (Track duration)
/// - draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): packaging を cmaf / locmaf と
///   明示した断片の値域、およびそれ以外と明示した断片での値の禁止
fn validate_clone_track_fragment(track: &MsfCloneTrack) -> Result<(), MessageError> {
    // draft-ietf-moq-msf-02 §5.2.37 (Connection URI): clone で上書きする場合も
    // MOQT endpoint URI の構文を満たさなければならない。
    if let Some(ref uri) = track.connection_uri {
        crate::msf::uri::validate_moqt_endpoint_uri(uri)?;
    }
    // draft-ietf-moq-msf-02 §5.2.2 (Track namespace) / §5.2.3 (Track name) /
    // §5.2.34 (Parent name) / §5.2.35 (Parent namespace) / §11.2: decode と同じ写像規則。
    if let Some(ref metadata) = track.packaging_metadata {
        validate_packaging_metadata(metadata)?;
    }
    let name = catalog_track_name_bytes(&track.name)?;
    let parent_name = catalog_track_name_bytes(&track.parent_name)?;
    let namespace = match track.namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    let parent_namespace = match track.parent_namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    // draft-ietf-moq-transport-23 §8.7: clone 自身と親の Full Track Name の長さ制限。
    // clone が namespace を宣言しない場合は親の namespace を継承する (§5.1.6) ため、
    // parentNamespace を clone 自身の実効 namespace としても使う。
    let effective_namespace = namespace.as_ref().or(parent_namespace.as_ref());
    validate_catalog_full_track_name(effective_namespace, &name)?;
    validate_catalog_full_track_name(parent_namespace.as_ref(), &parent_name)?;
    if let Some(ref depends) = track.depends {
        for dependency in depends {
            validate_dependency_shape(dependency)?;
        }
    }

    // packaging を明示して非 eventtimeline とした場合は eventType を禁止する
    // (packaging 省略 + eventType ありは親からの継承で正当化され得るため受理する)
    validate_event_type_not_set_when_not_event_timeline(
        track.packaging.as_ref(),
        track.event_type.as_deref(),
    )?;
    // draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements):
    // depends を明示した断片では、対象 media track 名 1 要素の形を検査する。depends を
    // 省略した断片は親から継承され得るため、継承解決後の validate_full_track が検査する。
    if track.event_type.as_deref() == Some(CMSF_SAP_TYPE_EVENT_TYPE)
        && let Some(ref depends) = track.depends
        && !matches!(depends.as_slice(), [MsfDependency::TrackName(_)])
    {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{}' with eventType '{}' MUST have depends containing exactly one media track name",
            track.name, CMSF_SAP_TYPE_EVENT_TYPE
        )));
    }

    // draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers): 共存禁止
    validate_target_latency_buffers_exclusive(track.target_latency, track.buffers.as_ref())?;

    // draft-ietf-moq-msf-02 §5.2.36 (Track duration): isLive=true なら禁止
    if track.is_live == Some(true) && track.track_duration.is_some() {
        return Err(MessageError::InvalidCatalog(
            "trackDuration MUST NOT be included when isLive is true".to_string(),
        ));
    }

    // draft-ietf-moq-msf-02 §5.2.33 (Language): BCP 47 言語タグ
    if let Some(ref lang) = track.lang {
        validate_lang_tag(lang)?;
    }

    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): packaging を明示して
    // cmaf / locmaf 以外とした断片に値があれば拒否する。packaging を省略した断片は親が
    // cmaf / locmaf かどうか分からないため、継承の解決後
    // (MsfCloneTrack::into_track) に判定する。
    // 値域は cmaf / locmaf と明示された断片でだけ検証する。大小関係は片方の値を親から
    // 継承し得るため断片では検証しない。
    match cmsf_field_scope(track.packaging.as_ref()) {
        CmsfFieldScope::Read => {
            validate_cmsf_sap_starting_type_ranges(
                track.max_grp_sap_starting_type,
                track.max_obj_sap_starting_type,
            )?;
        }
        CmsfFieldScope::Ignore => {
            reject_cmsf_sap_starting_types_when_not_cmaf_or_locmaf(
                &track.name,
                track.max_grp_sap_starting_type,
                track.max_obj_sap_starting_type,
            )?;
        }
        // packaging 省略時は親の継承解決まで判断を保留する
        CmsfFieldScope::Defer => {}
    }
    // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): packaging を
    // cmaf / locmaf と明示した断片の空配列はここで拒否する。それ以外と明示した断片は
    // 値を捨てる (decode_clone_track と同じ)。省略した断片は継承の解決後に判定する。
    match cmsf_field_scope(track.packaging.as_ref()) {
        CmsfFieldScope::Read => {
            validate_content_protection_ref_ids_not_empty(
                &track.name,
                track.content_protection_ref_ids.as_deref(),
            )?;
        }
        CmsfFieldScope::Ignore => {
            reject_content_protection_ref_ids_when_not_cmaf_or_locmaf(
                &track.name,
                track.content_protection_ref_ids.as_deref(),
            )?;
        }
        CmsfFieldScope::Defer => {}
    }
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): packaging を cmaf と
    // 明示した断片の emsg を検証し、cmaf 以外と明示した断片の値は拒否する。省略した断片は
    // 継承解決後 (MsfCloneTrack::into_track) に判定する。
    match cmsf_emsg_scope(track.packaging.as_ref()) {
        CmsfFieldScope::Read => {
            validate_cmsf_emsg(&track.name, track.emsg.as_deref())?;
        }
        CmsfFieldScope::Ignore => {
            reject_emsg_when_not_cmaf(&track.name, track.emsg.as_deref())?;
        }
        CmsfFieldScope::Defer => {}
    }
    Ok(())
}

/// locmaf の track が packagingMetadata の version キーを持つことを検証する (encode 専用)
///
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf の track は
/// packagingMetadata に version キーを持つ MUST がある。値は検査しない。将来の version を
/// そのまま転送できるようにするためである。
///
/// decode では検証しない。未対応の version や version なしの track は「購読しない」規則
/// (§5) の対象であり、カタログ自体の malformed ではないためである。`validate_full_track`
/// は delta の add / clone / update の適用 (decode) とも共有しているので、この検査は
/// encode 専用の経路にだけ置く。
fn validate_locmaf_version_for_encode(track: &MsfTrack) -> Result<(), MessageError> {
    if matches!(track.packaging, MsfPackaging::Locmaf) && track.locmaf_version().is_none() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{}' with packaging 'locmaf' MUST specify packagingMetadata with a version key",
            track.name
        )));
    }
    Ok(())
}

/// clone / update の断片が locmaf の version キーを持つことを検証する (encode 専用)
///
/// draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): packaging と packagingMetadata の
/// 両方を明示した断片だけを対象にする。片方を省略した断片は親から継承し得るため、継承を
/// 解決した完全カタログの encode のときに [`validate_locmaf_version_for_encode`] が検査する。
/// 両方を明示した断片は継承に依存せず、version キーがなければ不正である。
///
/// この検査を通っても、片方だけ明示した断片は適用後の track が §5 を満たすことを保証
/// しない。base catalog に適用して得た完全カタログを encode するときに
/// [`validate_locmaf_version_for_encode`] が検査する。
fn validate_clone_track_locmaf_version_for_encode(
    track: &MsfCloneTrack,
) -> Result<(), MessageError> {
    let (Some(packaging), Some(metadata)) = (
        track.packaging.as_ref(),
        track.packaging_metadata.as_deref(),
    ) else {
        return Ok(());
    };
    if matches!(packaging, MsfPackaging::Locmaf)
        && packaging_metadata_value(metadata, "version").is_none()
    {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{}' with packaging 'locmaf' MUST specify packagingMetadata with a version key",
            track.name
        )));
    }
    Ok(())
}

/// 完全カタログを encode する前の MUST 検証
///
/// `decode_full_catalog` が行う検証と同等の規則を、手組みの `MsfCatalog` にも適用する。
fn validate_full_catalog_for_encode(catalog: &MsfCatalog) -> Result<(), MessageError> {
    if catalog.version != MSF_VERSION {
        return Err(MessageError::InvalidCatalogVersion(catalog.version.clone()));
    }
    for entry in &catalog.init_data_list {
        validate_init_data(entry)?;
    }
    validate_init_data_list_unique(&catalog.init_data_list)?;
    // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): 手組みのカタログでも
    // decode できない entry を出力しないよう、decode と同じ検証を行う。
    validate_content_protections(&catalog.content_protections)?;
    validate_init_refs(
        &catalog.tracks,
        &catalog.publish_tracks,
        &catalog.init_data_list,
    )?;
    // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 参照の解決
    validate_content_protection_refs(
        &catalog.tracks,
        &catalog.publish_tracks,
        &catalog.content_protections,
    )?;
    // 完全カタログの encode はカタログトラックの namespace を受け取らないため、継承先を
    // 解決しない検証になる (decode と同じ範囲)。
    catalog.validate_track_names(None)?;
    for track in catalog.tracks.iter().chain(catalog.publish_tracks.iter()) {
        validate_full_track(track)?;
        // draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): locmaf の track は
        // packagingMetadata の version キーを必須とする。decode と共有する
        // validate_full_track ではなく encode 専用の経路で検査する。
        validate_locmaf_version_for_encode(track)?;
    }
    validate_catalog_dependencies(&catalog.tracks, &catalog.publish_tracks)?;
    validate_media_timeline_dependencies(&catalog.tracks, &catalog.publish_tracks)?;
    validate_alt_group_accessible_window_time(&catalog.tracks, &catalog.publish_tracks)?;
    validate_alt_group_stream_mapping(&catalog.tracks, &catalog.publish_tracks)?;
    validate_alt_group_content_protection_scheme(
        &catalog.tracks,
        &catalog.publish_tracks,
        &catalog.content_protections,
    )?;
    // tracks と publishTracks は方向が異なるため group 検証は分離する
    // (draft-ietf-moq-msf-02 §5.1.5 の reverse direction による本実装の解釈)
    validate_group_target_latency(&catalog.tracks, "renderGroup", |t| t.render_group)?;
    validate_group_target_latency(&catalog.tracks, "altGroup", |t| t.alt_group)?;
    validate_group_target_latency(&catalog.publish_tracks, "renderGroup", |t| t.render_group)?;
    validate_group_target_latency(&catalog.publish_tracks, "altGroup", |t| t.alt_group)?;
    validate_group_buffers(&catalog.tracks, "renderGroup", |t| t.render_group)?;
    validate_group_buffers(&catalog.tracks, "altGroup", |t| t.alt_group)?;
    validate_group_buffers(&catalog.publish_tracks, "renderGroup", |t| t.render_group)?;
    validate_group_buffers(&catalog.publish_tracks, "altGroup", |t| t.alt_group)?;
    Ok(())
}

/// デルタ更新を encode する前の MUST 検証
///
/// `decode_delta` / `decode_delta_operation` が行う検証と同等の規則を、手組みの
/// `MsfDeltaUpdate` にも適用する。
fn validate_delta_for_encode(delta: &MsfDeltaUpdate) -> Result<(), MessageError> {
    // draft-ietf-moq-msf-02 §5.3 (Delta updates): 少なくとも 1 つの操作が必要
    if delta.operations.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "delta update MUST contain at least one operation".to_string(),
        ));
    }
    for op in &delta.operations {
        match op {
            MsfDeltaOperation::Add { tracks } => {
                for track in tracks {
                    validate_full_track(track)?;
                    // draft-einarsson-moq-locmaf-02 §5 (Catalog Signaling): add する
                    // locmaf の track も version キーを必要とする (encode 専用の検査)。
                    validate_locmaf_version_for_encode(track)?;
                }
            }
            MsfDeltaOperation::Clone { tracks } => {
                for track in tracks {
                    validate_clone_track_fragment(track)?;
                    validate_clone_track_locmaf_version_for_encode(track)?;
                }
            }
            MsfDeltaOperation::Update { tracks } => {
                for update in tracks {
                    validate_update_track(&update.track)?;
                    validate_clone_track_fragment(&update.track)?;
                    validate_clone_track_locmaf_version_for_encode(&update.track)?;
                }
            }
            MsfDeltaOperation::Remove { tracks } => {
                // remove の track 参照も name / namespace の写像規則と Full Track Name の
                // 長さ制限を満たす必要がある
                for track in tracks {
                    let name = catalog_track_name_bytes(&track.name)?;
                    let namespace = match track.namespace.as_deref() {
                        Some(value) => Some(parse_catalog_namespace(value)?),
                        None => None,
                    };
                    validate_catalog_full_track_name(namespace.as_ref(), &name)?;
                }
            }
        }
    }
    Ok(())
}

/// カタログ 1 文書に含めてよい track 数の上限 (tracks / publishTracks の各配列)
///
/// MSF カタログは映像・音声などの少数 track を記述するためのものであり、数千 track を
/// 超える正当なカタログは想定しにくい。一方で、`MsfTrack` は約 1 KiB の大きさを持つため、
/// 数百万 track を含む JSON を受け入れると保持メモリが入力サイズの数十倍になる。
/// この上限は実装が定める防御的上限であり、仕様で規定された値ではない。
const MAX_CATALOG_TRACKS: usize = 4096;

/// カタログ 1 文書に含めてよい initDataList / contentProtections の件数上限
///
/// track 数と同様、防御的上限である。仕様は件数上限を定めていない。
const MAX_CATALOG_AUX_ENTRIES: usize = 4096;

/// カタログ 1 文書が保持してよい文字列・配列要素の概算バイト数の上限 (16 MiB)
///
/// gzip 展開後の JSON サイズ上限 (16 MiB) だけでは、JSON の 1 文字列を多数の track へ
/// clone 継承させる delta update で保持メモリが増幅する。カタログのトラックと削除履歴が
/// 保持する文字列・配列の概算量をこの値で制限する。防御的上限であり、仕様で規定された
/// 値ではない。
const MAX_CATALOG_RETAINED_BYTES: usize = 16 * 1024 * 1024;

/// delta update 1 文書に含めてよい操作数の上限
///
/// 操作ごとに track を保持するため、防御的上限を設ける。仕様は件数上限を定めていない。
const MAX_DELTA_OPERATIONS: usize = 4096;

/// 文字列の保持バイト数 (`None` は 0)
fn string_retained_bytes(value: &Option<String>) -> usize {
    value.as_deref().map_or(0, str::len)
}

/// authInfo の保持バイト数の概算
fn auth_info_retained_bytes(value: Option<&[MsfAuthInfo]>) -> usize {
    value.map_or(0, |entries| {
        core::mem::size_of_val(entries)
            + entries
                .iter()
                .map(|entry| entry.scheme.len() + entry.value_raw.len())
                .sum::<usize>()
    })
}

/// accessibility の保持バイト数の概算
fn accessibility_retained_bytes(value: Option<&[MsfAccessibility]>) -> usize {
    value.map_or(0, |entries| {
        core::mem::size_of_val(entries)
            + entries
                .iter()
                .map(|entry| entry.scheme.len() + entry.value.len())
                .sum::<usize>()
    })
}

/// depends の保持バイト数の概算
fn depends_retained_bytes(value: Option<&[MsfDependency]>) -> usize {
    value.map_or(0, |entries| {
        core::mem::size_of_val(entries)
            + entries
                .iter()
                .map(|dependency| match dependency {
                    MsfDependency::TrackName(name) => name.len(),
                    MsfDependency::RenderGroup(_) => 0,
                })
                .sum::<usize>()
    })
}

/// contentProtectionRefIDs の保持バイト数の概算
fn content_protection_ref_ids_retained_bytes(value: Option<&[String]>) -> usize {
    value.map_or(0, |ids| {
        core::mem::size_of_val(ids) + ids.iter().map(String::len).sum::<usize>()
    })
}

/// emsg の保持バイト数の概算
fn emsg_retained_bytes(value: Option<&[CmsfEmsg]>) -> usize {
    value.map_or(0, |entries| {
        core::mem::size_of_val(entries)
            + entries
                .iter()
                .map(|entry| entry.scheme_id_uri.len() + string_retained_bytes(&entry.value))
                .sum::<usize>()
    })
}

/// `MsfTrack` 1 件が保持するバイト数の概算
///
/// 構造体そのものと、ヒープに保持する文字列・配列の長さを数える。厳密なアロケータの
/// 使用量ではなく、上限判定のための安全側の見積もりである。
fn msf_track_retained_bytes(track: &MsfTrack) -> usize {
    let mut bytes = core::mem::size_of::<MsfTrack>();
    bytes += track.name.len();
    for value in [
        &track.namespace,
        &track.packaging_metadata,
        &track.event_type,
        &track.role,
        &track.label,
        &track.init_ref,
        &track.codec,
        &track.mime_type,
        &track.channel_config,
        &track.lang,
        &track.parent_name,
        &track.connection_uri,
        &track.encryption_scheme,
        &track.cipher_suite,
        &track.key_id,
        &track.track_base_key,
    ] {
        bytes += string_retained_bytes(value);
    }
    bytes += auth_info_retained_bytes(track.auth_info.as_deref());
    bytes += accessibility_retained_bytes(Some(track.accessibility.as_slice()));
    bytes += depends_retained_bytes(Some(track.depends.as_slice()));
    bytes += content_protection_ref_ids_retained_bytes(track.content_protection_ref_ids.as_deref());
    bytes += emsg_retained_bytes(track.emsg.as_deref());
    bytes
}

/// `MsfCloneTrack` 1 件が保持するバイト数の概算
fn msf_clone_track_retained_bytes(track: &MsfCloneTrack) -> usize {
    let mut bytes = core::mem::size_of::<MsfCloneTrack>();
    bytes += track.name.len();
    bytes += track.parent_name.len();
    for value in [
        &track.parent_namespace,
        &track.packaging_metadata,
        &track.namespace,
        &track.event_type,
        &track.role,
        &track.label,
        &track.init_ref,
        &track.codec,
        &track.mime_type,
        &track.channel_config,
        &track.lang,
        &track.connection_uri,
        &track.encryption_scheme,
        &track.cipher_suite,
        &track.key_id,
        &track.track_base_key,
    ] {
        bytes += string_retained_bytes(value);
    }
    bytes += auth_info_retained_bytes(track.auth_info.as_deref());
    bytes += accessibility_retained_bytes(track.accessibility.as_deref());
    bytes += depends_retained_bytes(track.depends.as_deref());
    bytes += content_protection_ref_ids_retained_bytes(track.content_protection_ref_ids.as_deref());
    bytes += emsg_retained_bytes(track.emsg.as_deref());
    bytes
}

/// `MsfInitData` 1 件が保持するバイト数の概算
fn init_data_retained_bytes(entry: &MsfInitData) -> usize {
    core::mem::size_of::<MsfInitData>() + entry.id.len() + entry.data.len()
}

/// DRM URL 1 件が保持するバイト数の概算
fn drm_url_retained_bytes(value: &Option<CmsfDrmUrl>) -> usize {
    value.as_ref().map_or(0, |url| {
        core::mem::size_of::<CmsfDrmUrl>() + url.url.len() + string_retained_bytes(&url.kind)
    })
}

/// DRM システム 1 件が保持するバイト数の概算
fn drm_system_retained_bytes(value: &CmsfDrmSystem) -> usize {
    core::mem::size_of::<CmsfDrmSystem>()
        + value.system_id.len()
        + drm_url_retained_bytes(&value.la_url)
        + drm_url_retained_bytes(&value.cert_url)
        + drm_url_retained_bytes(&value.authz_url)
        + string_retained_bytes(&value.pssh)
        + string_retained_bytes(&value.robustness)
}

/// Content Protection 1 件が保持するバイト数の概算
fn content_protection_retained_bytes(entry: &CmsfContentProtection) -> usize {
    core::mem::size_of::<CmsfContentProtection>()
        + entry.ref_id.len()
        + entry
            .default_kids
            .iter()
            .map(|kid| core::mem::size_of::<String>() + kid.len())
            .sum::<usize>()
        + drm_system_retained_bytes(&entry.drm_system)
}

/// track 配列を上限つきでデコードする
///
/// 件数上限を超えた時点でデコードを打ち切り、残りの要素を割り当てない。保持バイト数の
/// 上限も要素ごとに判定し、上限超過を早期に返す。
fn decode_full_tracks(
    arr: nojson::RawJsonValue<'_, '_>,
    retained_bytes: &mut usize,
) -> Result<Vec<MsfTrack>, MessageError> {
    let mut tracks = Vec::new();
    for (index, v) in arr.to_array()?.enumerate() {
        if index >= MAX_CATALOG_TRACKS {
            return Err(MessageError::InvalidCatalog(format!(
                "catalog contains more than {MAX_CATALOG_TRACKS} tracks"
            )));
        }
        let track = decode_track(v)?;
        *retained_bytes += msf_track_retained_bytes(&track);
        if *retained_bytes > MAX_CATALOG_RETAINED_BYTES {
            return Err(MessageError::InvalidCatalog(
                "catalog retained data exceeds limit".to_string(),
            ));
        }
        tracks.push(track);
    }
    Ok(tracks)
}

fn decode_full_catalog(
    val: nojson::RawJsonValue<'_, '_>,
    version: String,
) -> Result<MsfCatalog, MessageError> {
    let generated_at = val.to_member("generatedAt")?.map(parse_u64)?;
    // draft-ietf-moq-msf-02 §5.1.3 (Is Complete): isComplete が FALSE ならフィールド自体を含めてはならない
    // この仕様は将来変更される可能性がある。
    let is_complete = match val.to_member("isComplete")?.optional() {
        Some(v) => {
            let b: bool = v.try_into()?;
            if !b {
                return Err(MessageError::InvalidCatalog(
                    "isComplete MUST NOT be included if it is FALSE".to_string(),
                ));
            }
            true
        }
        None => false,
    };
    let tracks_v = val.to_member("tracks")?.required()?;
    // 保持メモリの上限を判定するため、デコードした track の概算バイト数を数える
    let mut retained_bytes = 0usize;
    let tracks = decode_full_tracks(tracks_v, &mut retained_bytes)?;

    // draft-ietf-moq-msf-02 §5.1.5 (Publish tracks): 欠如時は空とする
    // (JSON キーの出現順には依存しない。順序検証は行わない)
    let publish_tracks = match val.to_member("publishTracks")?.optional() {
        None => Vec::new(),
        Some(arr_v) => decode_full_tracks(arr_v, &mut retained_bytes)?,
    };

    // draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List): "The Initialization Data List,
    // if present, SHOULD be located after the tracks array in the root of the JSON catalog."
    // 配置は読みやすさのための SHOULD であり、満たさないカタログも正しい MSF のカタログである。
    // そのため decode は JSON キーの出現順を問わずに受理する。encode は tracks より後に出力する
    let mut init_data_list = Vec::new();
    if let Some(v) = val.to_member("initDataList")?.optional() {
        for (index, element) in v.to_array()?.enumerate() {
            if index >= MAX_CATALOG_AUX_ENTRIES {
                return Err(MessageError::InvalidCatalog(format!(
                    "initDataList contains more than {MAX_CATALOG_AUX_ENTRIES} entries"
                )));
            }
            let entry = decode_init_data(element)?;
            retained_bytes += init_data_retained_bytes(&entry);
            if retained_bytes > MAX_CATALOG_RETAINED_BYTES {
                return Err(MessageError::InvalidCatalog(
                    "catalog retained data exceeds limit".to_string(),
                ));
            }
            init_data_list.push(entry);
        }
    }
    validate_init_data_list_unique(&init_data_list)?;

    // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): root の配列。省略時は空とする。
    // delta update は root field を持てないため decode_delta が拒否する。
    let mut content_protections = Vec::new();
    if let Some(v) = val.to_member("contentProtections")?.optional() {
        for (index, element) in v.to_array()?.enumerate() {
            if index >= MAX_CATALOG_AUX_ENTRIES {
                return Err(MessageError::InvalidCatalog(format!(
                    "contentProtections contains more than {MAX_CATALOG_AUX_ENTRIES} entries"
                )));
            }
            let entry = decode_content_protection(element)?;
            retained_bytes += content_protection_retained_bytes(&entry);
            if retained_bytes > MAX_CATALOG_RETAINED_BYTES {
                return Err(MessageError::InvalidCatalog(
                    "catalog retained data exceeds limit".to_string(),
                ));
            }
            content_protections.push(entry);
        }
    }
    validate_content_protections(&content_protections)?;
    // draft-ietf-moq-cmsf-02 §5.2.2: 参照は完全カタログ単体で解決できること
    // (delta は root を持てないため、適用後に検証する)。
    validate_content_protection_refs(&tracks, &publish_tracks, &content_protections)?;

    // draft-ietf-moq-msf-02 §5.2.14 (Initialization reference): initRef は initDataList の
    // id を指す。完全カタログ単体で参照整合性を検証する (delta は initDataList を持たず、
    // 基底カタログの id を継承し得るためここでは検証しない)。
    validate_init_refs(&tracks, &publish_tracks, &init_data_list)?;

    // draft-ietf-moq-msf-02 §5.2.9 (Target latency): 同一 renderGroup / altGroup 内で
    // isLive=true かつ targetLatency を宣言したトラック同士の値は一致しなければならない (MUST)
    // この仕様は将来変更される可能性がある。
    validate_group_target_latency(&tracks, "renderGroup", |t| t.render_group)?;
    validate_group_target_latency(&tracks, "altGroup", |t| t.alt_group)?;
    // tracks と publishTracks は方向が異なるため group 検証は分離する
    // (draft-ietf-moq-msf-02 §5.1.5 の reverse direction による本実装の解釈。
    // §5.2.8 / §5.2.9 の All tracks の範囲は曖昧であり、この仕様は将来変更される可能性がある。
    // 重複検査のみ §5.2.3 の Within the catalog に従い catalog 通し)
    validate_group_target_latency(&publish_tracks, "renderGroup", |t| t.render_group)?;
    validate_group_target_latency(&publish_tracks, "altGroup", |t| t.alt_group)?;

    // draft-ietf-moq-msf-02 §5.2.10 (Buffers): 同一 renderGroup / altGroup 内で
    // isLive=true かつ buffers を宣言したトラック同士の値は一致しなければならない (MUST)
    // この仕様は将来変更される可能性がある。
    validate_group_buffers(&tracks, "renderGroup", |t| t.render_group)?;
    validate_group_buffers(&tracks, "altGroup", |t| t.alt_group)?;
    validate_group_buffers(&publish_tracks, "renderGroup", |t| t.render_group)?;
    validate_group_buffers(&publish_tracks, "altGroup", |t| t.alt_group)?;

    // draft-ietf-moq-msf-02 §5.2.15 (Dependencies): 参照先が解決できること
    validate_catalog_dependencies(&tracks, &publish_tracks)?;
    validate_media_timeline_dependencies(&tracks, &publish_tracks)?;
    validate_alt_group_accessible_window_time(&tracks, &publish_tracks)?;
    validate_alt_group_stream_mapping(&tracks, &publish_tracks)?;
    validate_alt_group_content_protection_scheme(&tracks, &publish_tracks, &content_protections)?;

    let catalog = MsfCatalog {
        version,
        generated_at,
        is_complete,
        tracks,
        publish_tracks,
        init_data_list,
        content_protections,
        removed_tracks: hashbrown::HashMap::new(),
    };
    // draft-ietf-moq-msf-02 §5.2.3 (Track name): Full Track Name は catalog 内で一意でなければ
    // ならない。カタログトラックの namespace はデコード単体では不明なため、ここでは継承先を
    // 渡さずに検証する (継承を解決した完全な検証は受信側が
    // [`MsfCatalog::validate_track_names`] に基準 namespace を渡して行う)。
    // tracks と publishTracks を通して検査する。
    catalog.validate_track_names(None)?;
    Ok(catalog)
}

fn decode_delta(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfDeltaUpdate, MessageError> {
    // draft-ietf-moq-msf-02 §5.3 (Delta updates): delta update は deltaUpdate と
    // generatedAt だけを持ち、他の Root Catalog フィールドを含んではならない。
    for forbidden in [
        "version",
        "isComplete",
        "tracks",
        "publishTracks",
        "initDataList",
        // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): root のフィールドであり、
        // delta update は他の Root Catalog fields を含んではならない (MSF-02 §5.3)。
        "contentProtections",
    ] {
        if val.to_member(forbidden)?.optional().is_some() {
            return Err(MessageError::InvalidCatalog(format!(
                "delta update MUST NOT contain '{forbidden}'"
            )));
        }
    }

    let generated_at_value = val.to_member("generatedAt")?.required().map_err(|_| {
        MessageError::InvalidCatalog("delta update MUST contain 'generatedAt'".to_string())
    })?;
    let generated_at = parse_u64(generated_at_value)?;

    // draft-ietf-moq-msf-02 §5.1.6 (Delta update): deltaUpdate は operation object の配列。
    // 操作は配列順に適用される。
    // この仕様は将来変更される可能性がある。
    let operations_v = val.to_member("deltaUpdate")?.required()?;
    let mut operations = Vec::new();
    let mut decoded_tracks = 0usize;
    let mut retained_bytes = 0usize;
    for (index, op_v) in operations_v.to_array()?.enumerate() {
        if index >= MAX_DELTA_OPERATIONS {
            return Err(MessageError::InvalidCatalog(format!(
                "delta update contains more than {MAX_DELTA_OPERATIONS} operations"
            )));
        }
        operations.push(decode_delta_operation(
            op_v,
            &mut decoded_tracks,
            &mut retained_bytes,
        )?);
    }

    // draft-ietf-moq-msf-02 §5.3 (Delta updates): 少なくとも 1 つの操作が必要
    if operations.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "delta update MUST contain at least one operation".to_string(),
        ));
    }

    Ok(MsfDeltaUpdate {
        generated_at,
        operations,
    })
}

fn decode_delta_operation(
    val: nojson::RawJsonValue<'_, '_>,
    decoded_tracks: &mut usize,
    retained_bytes: &mut usize,
) -> Result<MsfDeltaOperation, MessageError> {
    let op: String = val.to_member("op")?.required()?.try_into()?;
    let tracks_v = val.to_member("tracks")?.required()?;
    match op.as_str() {
        "add" => {
            let mut tracks = Vec::new();
            for element in tracks_v.to_array()? {
                if *decoded_tracks >= MAX_CATALOG_TRACKS {
                    return Err(MessageError::InvalidCatalog(format!(
                        "delta update contains more than {MAX_CATALOG_TRACKS} tracks"
                    )));
                }
                let track = decode_track(element)?;
                *decoded_tracks += 1;
                *retained_bytes += msf_track_retained_bytes(&track);
                if *retained_bytes > MAX_CATALOG_RETAINED_BYTES {
                    return Err(MessageError::InvalidCatalog(
                        "delta update retained data exceeds limit".to_string(),
                    ));
                }
                tracks.push(track);
            }
            Ok(MsfDeltaOperation::Add { tracks })
        }
        "remove" => {
            let mut tracks = Vec::new();
            for element in tracks_v.to_array()? {
                if *decoded_tracks >= MAX_CATALOG_TRACKS {
                    return Err(MessageError::InvalidCatalog(format!(
                        "delta update contains more than {MAX_CATALOG_TRACKS} tracks"
                    )));
                }
                let track = decode_remove_track(element)?;
                *decoded_tracks += 1;
                *retained_bytes += core::mem::size_of::<MsfRemoveTrack>()
                    + track.name.len()
                    + string_retained_bytes(&track.namespace);
                if *retained_bytes > MAX_CATALOG_RETAINED_BYTES {
                    return Err(MessageError::InvalidCatalog(
                        "delta update retained data exceeds limit".to_string(),
                    ));
                }
                tracks.push(track);
            }
            Ok(MsfDeltaOperation::Remove { tracks })
        }
        "clone" => {
            let mut tracks = Vec::new();
            for element in tracks_v.to_array()? {
                if *decoded_tracks >= MAX_CATALOG_TRACKS {
                    return Err(MessageError::InvalidCatalog(format!(
                        "delta update contains more than {MAX_CATALOG_TRACKS} tracks"
                    )));
                }
                let track = decode_clone_track(element)?;
                *decoded_tracks += 1;
                *retained_bytes += msf_clone_track_retained_bytes(&track);
                if *retained_bytes > MAX_CATALOG_RETAINED_BYTES {
                    return Err(MessageError::InvalidCatalog(
                        "delta update retained data exceeds limit".to_string(),
                    ));
                }
                tracks.push(track);
            }
            Ok(MsfDeltaOperation::Clone { tracks })
        }
        "update" => {
            let mut tracks = Vec::new();
            for element in tracks_v.to_array()? {
                if *decoded_tracks >= MAX_CATALOG_TRACKS {
                    return Err(MessageError::InvalidCatalog(format!(
                        "delta update contains more than {MAX_CATALOG_TRACKS} tracks"
                    )));
                }
                let track = decode_update_track(element)?;
                *decoded_tracks += 1;
                *retained_bytes += core::mem::size_of::<MsfUpdateTrack>()
                    + msf_clone_track_retained_bytes(&track.track);
                if *retained_bytes > MAX_CATALOG_RETAINED_BYTES {
                    return Err(MessageError::InvalidCatalog(
                        "delta update retained data exceeds limit".to_string(),
                    ));
                }
                tracks.push(track);
            }
            Ok(MsfDeltaOperation::Update { tracks })
        }
        other => Err(MessageError::InvalidCatalog(format!(
            "unknown delta operation '{other}'"
        ))),
    }
}

/// track / cloneTracks 共通フィールドの抽出結果 (decode 専用の内部型)
///
/// `MsfTrack` と `MsfCloneTrack` は公開型としては別 (必須/省略の意味が異なる) だが、
/// ワイヤ上のフィールド一覧、JSON キー、値の読み方は同一のため、抽出は 1 関数
/// (`decode_common_track_fields`) に集約する。片方への修正漏れを防ぐための集約であり、
/// 必須可否・継承可否などの妥当性規則は呼び出し側 (decode_track / decode_clone_track)
/// が担う。encode 側は機械的な member 書き出しであり、roundtrip テストで drift を検出する。
#[derive(Default)]
struct CommonTrackFields {
    namespace: Option<String>,
    event_type: Option<String>,
    role: Option<String>,
    target_latency: Option<u64>,
    buffers: Option<MsfBuffers>,
    label: Option<String>,
    render_group: Option<u64>,
    alt_group: Option<u64>,
    accessible_window_time: Option<u64>,
    keyframe_spacing: Option<u64>,
    init_ref: Option<String>,
    template: Option<MsfTemplate>,
    temporal_id: Option<u64>,
    spatial_id: Option<u64>,
    codec: Option<String>,
    mime_type: Option<String>,
    framerate: Option<f64>,
    timescale: Option<u64>,
    bitrate: Option<u64>,
    avg_bitrate: Option<u64>,
    max_gop_duration: Option<u64>,
    max_group_duration: Option<u64>,
    width: Option<u64>,
    height: Option<u64>,
    samplerate: Option<u64>,
    channel_config: Option<String>,
    display_width: Option<u64>,
    display_height: Option<u64>,
    lang: Option<String>,
    track_duration: Option<u64>,
    connection_uri: Option<String>,
    encryption_scheme: Option<String>,
    cipher_suite: Option<String>,
    key_id: Option<String>,
    track_base_key: Option<String>,
    auth_info: Option<Vec<MsfAuthInfo>>,
    depends: Option<Vec<MsfDependency>>,
    accessibility: Option<Vec<MsfAccessibility>>,
    parent_name: Option<String>,
    parent_namespace: Option<String>,
    packaging_metadata: Option<String>,
    max_grp_sap_starting_type: Option<u64>,
    max_obj_sap_starting_type: Option<u64>,
    content_protection_ref_ids: Option<Vec<String>>,
    emsg: Option<Vec<CmsfEmsg>>,
}

/// track / cloneTracks 共通フィールドを抽出する
///
/// lang タグ検証まで含む (両者で同一)。必須可否は呼び出し側で判定する。
///
/// `cmsf_scope` は draft-ietf-moq-cmsf-02 の track-level フィールド
/// (§3.7.4 の Max SAP starting types と §5.2.2 の Content Protection Reference IDs) を
/// 読むかどうかを決める。`CmsfFieldScope::Ignore` の
/// ときは値を読み取らない。packaging が cmaf / locmaf 以外と確定している track にとって
/// このフィールドは未知フィールドであり、draft-ietf-moq-msf-02 §5 の MUST ignore に
/// 従って型を問わず捨てなければならないためである。数値以外の値でパースを失敗させると、
/// 他の publisher のカタログを丸ごと拒否してしまう。
fn decode_common_track_fields(
    val: nojson::RawJsonValue<'_, '_>,
    cmsf_scope: CmsfFieldScope,
    emsg_scope: CmsfFieldScope,
) -> Result<CommonTrackFields, MessageError> {
    let fields = CommonTrackFields {
        namespace: val.to_member("namespace")?.map(|v| v.try_into())?,
        packaging_metadata: val.to_member("packagingMetadata")?.map(|v| v.try_into())?,
        event_type: val.to_member("eventType")?.map(|v| v.try_into())?,
        role: val.to_member("role")?.map(|v| v.try_into())?,
        target_latency: val.to_member("targetLatency")?.map(parse_u64)?,
        buffers: match val.to_member("buffers")?.optional() {
            Some(v) => Some(decode_buffers(v)?),
            None => None,
        },
        label: val.to_member("label")?.map(|v| v.try_into())?,
        render_group: val.to_member("renderGroup")?.map(parse_u64)?,
        alt_group: val.to_member("altGroup")?.map(parse_u64)?,
        accessible_window_time: val.to_member("accessibleWindowTime")?.map(parse_u64)?,
        keyframe_spacing: val.to_member("keyframeSpacing")?.map(parse_u64)?,
        init_ref: val.to_member("initRef")?.map(|v| v.try_into())?,
        template: match val.to_member("template")?.optional() {
            Some(v) => Some(decode_template(v)?),
            None => None,
        },
        temporal_id: val.to_member("temporalId")?.map(parse_u64)?,
        spatial_id: val.to_member("spatialId")?.map(parse_u64)?,
        codec: val.to_member("codec")?.map(|v| v.try_into())?,
        mime_type: val.to_member("mimeType")?.map(|v| v.try_into())?,
        framerate: val.to_member("framerate")?.map(parse_finite_f64)?,
        timescale: val.to_member("timescale")?.map(parse_u64)?,
        bitrate: val.to_member("bitrate")?.map(parse_u64)?,
        avg_bitrate: val.to_member("avgBitrate")?.map(parse_u64)?,
        max_gop_duration: val.to_member("maxGopDuration")?.map(parse_u64)?,
        max_group_duration: val.to_member("maxGroupDuration")?.map(parse_u64)?,
        width: val.to_member("width")?.map(parse_u64)?,
        height: val.to_member("height")?.map(parse_u64)?,
        samplerate: val.to_member("samplerate")?.map(parse_u64)?,
        channel_config: val.to_member("channelConfig")?.map(|v| v.try_into())?,
        display_width: val.to_member("displayWidth")?.map(parse_u64)?,
        display_height: val.to_member("displayHeight")?.map(parse_u64)?,
        lang: val.to_member("lang")?.map(|v| v.try_into())?,
        track_duration: val.to_member("trackDuration")?.map(parse_u64)?,
        // キー綴りは §5.2.37 に定義がなく §5.6.17 の例に準拠する。
        // URI の形式検証は `decode_track` / `decode_clone_track` と encode 前の
        // `validate_full_track` / `validate_clone_track_fragment` が行い、
        // 接続確立そのものは transport 層の責務とする。
        connection_uri: val.to_member("connectionURI")?.map(|v| v.try_into())?,
        encryption_scheme: val.to_member("encryptionScheme")?.map(|v| v.try_into())?,
        cipher_suite: val.to_member("cipherSuite")?.map(|v| v.try_into())?,
        key_id: val.to_member("keyId")?.map(|v| v.try_into())?,
        track_base_key: val.to_member("trackBaseKey")?.map(|v| v.try_into())?,
        auth_info: match val.to_member("authInfo")?.optional() {
            None => None,
            Some(obj_v) => Some(decode_auth_info(obj_v)?),
        },
        depends: match val.to_member("depends")?.optional() {
            None => None,
            Some(arr_v) => Some(
                arr_v
                    .to_array()?
                    .map(|v| -> Result<MsfDependency, MessageError> {
                        match v.kind() {
                            nojson::JsonValueKind::String => {
                                Ok(MsfDependency::TrackName(v.try_into()?))
                            }
                            nojson::JsonValueKind::Integer => {
                                Ok(MsfDependency::RenderGroup(parse_u64(v)?))
                            }
                            _ => Err(MessageError::InvalidCatalog(
                                "depends element MUST be a string or an integer".to_string(),
                            )),
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        },
        accessibility: match val.to_member("accessibility")?.optional() {
            None => None,
            Some(arr_v) => Some(decode_accessibility(arr_v)?),
        },
        parent_name: val.to_member("parentName")?.map(|v| v.try_into())?,
        parent_namespace: val.to_member("parentNamespace")?.map(|v| v.try_into())?,
        // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): cmaf / locmaf の
        // track-level フィールド。cmaf / locmaf 以外と確定している track では未知フィールド
        // として捨てるため、値の読み取り自体を行わない (型の不一致でカタログを拒否しない)。
        max_grp_sap_starting_type: match cmsf_scope {
            CmsfFieldScope::Ignore => None,
            CmsfFieldScope::Read | CmsfFieldScope::Defer => {
                val.to_member("maxGrpSapStartingType")?.map(parse_u64)?
            }
        },
        max_obj_sap_starting_type: match cmsf_scope {
            CmsfFieldScope::Ignore => None,
            CmsfFieldScope::Read | CmsfFieldScope::Defer => {
                val.to_member("maxObjSapStartingType")?.map(parse_u64)?
            }
        },
        // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): cmaf / locmaf の
        // track-level フィールド。packaging が cmaf / locmaf 以外と確定している track では
        // 未知フィールドとして型を問わず捨てる (MSF-02 §5 の MUST ignore)。
        content_protection_ref_ids: match cmsf_scope {
            CmsfFieldScope::Ignore => None,
            CmsfFieldScope::Read | CmsfFieldScope::Defer => decode_content_protection_ref_ids(val)?,
        },
        // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): cmaf だけで読む
        // track-level フィールド。cmaf 以外と確定している track では未知フィールドとして
        // 型を問わず捨てる。
        emsg: match emsg_scope {
            CmsfFieldScope::Ignore => None,
            CmsfFieldScope::Read | CmsfFieldScope::Defer => decode_emsg(val)?,
        },
    };
    if let Some(ref lang) = fields.lang {
        validate_lang_tag(lang)?;
    }
    if let Some(ref key) = fields.track_base_key {
        base64_decode(key).map_err(|_| {
            MessageError::InvalidCatalog("trackBaseKey MUST be Base64 encoded".to_string())
        })?;
    }
    if let Some(ref metadata) = fields.packaging_metadata {
        validate_packaging_metadata(metadata)?;
    }
    // draft-ietf-moq-msf-02 §5.2.2 (Track namespace) / §5.2.35 (Parent namespace) /
    // §5.2.15 (Dependencies) / §11.2: 共通フィールドの写像規則をここでまとめて検証する。
    // clone の parentNamespace は本関数を通るため、MsfTrack 側の配置制約より先に
    // 構文不正として拒否される。
    if let Some(ref namespace) = fields.namespace {
        parse_catalog_namespace(namespace)?;
    }
    if let Some(ref parent_namespace) = fields.parent_namespace {
        parse_catalog_namespace(parent_namespace)?;
    }
    if let Some(ref depends) = fields.depends {
        for dependency in depends {
            validate_dependency_shape(dependency)?;
        }
    }
    Ok(fields)
}

/// targetLatency と buffers の共存を拒否する (両者共通の presence 検査)
///
/// draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers)。
/// None 化より前に key 存在で判定する (パース済み値では None 化で情報が落ちるため)。
fn reject_coexisting_target_latency_buffers(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<(), MessageError> {
    if val.to_member("targetLatency")?.optional().is_some()
        && val.to_member("buffers")?.optional().is_some()
    {
        return Err(MessageError::InvalidCatalog(
            "targetLatency and buffers MUST NOT be present together".to_string(),
        ));
    }
    Ok(())
}

fn decode_track(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfTrack, MessageError> {
    let name: String = val.to_member("name")?.required()?.try_into()?;
    // draft-ietf-moq-msf-02 §5.2.3 (Track name): 空文字と NUL は禁止
    let name_bytes = catalog_track_name_bytes(&name)?;
    let packaging_str: String = val.to_member("packaging")?.required()?.try_into()?;
    let packaging = MsfPackaging::from_packaging_str(&packaging_str)?;

    // 完全カタログの track は packaging が必須なので、CMSF フィールドの扱いも確定する
    let cmsf_scope = cmsf_field_scope(Some(&packaging));
    let emsg_scope = cmsf_emsg_scope(Some(&packaging));
    let f = decode_common_track_fields(val, cmsf_scope, emsg_scope)?;
    let CommonTrackFields {
        namespace,
        packaging_metadata,
        event_type,
        role,
        target_latency,
        buffers,
        label,
        render_group,
        alt_group,
        accessible_window_time,
        keyframe_spacing,
        init_ref,
        depends,
        template,
        temporal_id,
        spatial_id,
        codec,
        mime_type,
        framerate,
        timescale,
        bitrate,
        avg_bitrate,
        max_gop_duration,
        max_group_duration,
        width,
        height,
        samplerate,
        channel_config,
        display_width,
        display_height,
        lang,
        parent_name,
        parent_namespace,
        track_duration,
        connection_uri,
        encryption_scheme,
        cipher_suite,
        key_id,
        track_base_key,
        auth_info,
        accessibility,
        max_grp_sap_starting_type,
        max_obj_sap_starting_type,
        content_protection_ref_ids,
        emsg,
    } = f;
    let depends = depends.unwrap_or_default();
    let accessibility = accessibility.unwrap_or_default();
    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): 完全カタログの track は
    // packaging が必須なので、値域と大小関係の両方をここで検証できる。cmaf / locmaf 以外の
    // track は decode_common_track_fields が値を読んでいないため None のままとなる。
    let (max_grp_sap_starting_type, max_obj_sap_starting_type) =
        if matches!(cmsf_scope, CmsfFieldScope::Read) {
            validate_cmsf_sap_starting_type_ranges(
                max_grp_sap_starting_type,
                max_obj_sap_starting_type,
            )?;
            validate_cmsf_sap_starting_type_order(
                max_grp_sap_starting_type,
                max_obj_sap_starting_type,
            )?;
            (max_grp_sap_starting_type, max_obj_sap_starting_type)
        } else {
            (None, None)
        };
    // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): 完全カタログの
    // track は packaging が必須なので、ここで空配列を拒否できる。cmaf / locmaf 以外の
    // track は decode_common_track_fields が値を読んでいないため None のままとなる。
    let content_protection_ref_ids = if matches!(cmsf_scope, CmsfFieldScope::Read) {
        validate_content_protection_ref_ids_not_empty(
            &name,
            content_protection_ref_ids.as_deref(),
        )?;
        content_protection_ref_ids
    } else {
        None
    };
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): cmaf の track だけで読む
    // emsg の空配列と重複を検証する。cmaf 以外は decode_common_track_fields が値を
    // 読んでいないため None のままとなる。
    let emsg = if matches!(emsg_scope, CmsfFieldScope::Read) {
        validate_cmsf_emsg(&name, emsg.as_deref())?;
        emsg
    } else {
        None
    };
    // draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) /
    // draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging metadata):
    // loc と cmaf の streamMapping は group / object のみ。他の packaging では未知キーと
    // して無視する。
    // clone / update の継承後は validate_full_track が同じ検査を行う。
    if matches!(packaging, MsfPackaging::Loc | MsfPackaging::Cmaf) {
        validate_stream_mapping(packaging_metadata.as_deref())?;
    }
    // draft-ietf-moq-transport-23 §8.7: Full Track Name の長さ制限
    let parsed_namespace = match namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    validate_catalog_full_track_name(parsed_namespace.as_ref(), &name_bytes)?;

    // draft-ietf-moq-msf-02 §5.2.6 (Event timeline type): eventtimeline なら eventType 必須、それ以外では禁止
    let is_event_timeline = matches!(packaging, MsfPackaging::EventTimeline);
    if is_event_timeline && event_type.is_none() {
        return Err(MessageError::InvalidCatalog(
            "eventType is required when packaging is 'eventtimeline'".to_string(),
        ));
    }
    validate_event_type_not_set_when_not_event_timeline(Some(&packaging), event_type.as_deref())?;

    // draft-ietf-moq-msf-02 §5.2.8 (Is Live): isLive は必須フィールド
    // §5.6 の例は非規範例であり isLive を省略しているものがある。本実装は §5.2.7 に従い
    // required とするため、仕様例をそのままデコードすると reject される。テストで利用する際は isLive を補完すること
    // この仕様は将来変更される可能性がある。
    let is_live: bool = val.to_member("isLive")?.required()?.try_into()?;

    // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): "Content protection
    // information MUST NOT be duplicated at the track level"。cmaf / locmaf 以外の
    // track では CMSF のフィールドを解釈しないため、未知フィールドとして無視する。
    if matches!(cmsf_scope, CmsfFieldScope::Read) {
        reject_track_level_content_protections(val)?;
    }

    // ─── parentName / parentNamespace の配置制約 ─────────────
    // draft-ietf-moq-msf-02 §5.2.34 (Parent name) / §5.2.35 (Parent namespace):
    // 両者とも clone 操作 (delta update §5.1.6) 内でのみ許可される。
    // cloneTracks は decode_clone_track で処理されるため、ここでは常に禁止
    // (parentNamespace は本実装が decode_clone_track で理解するフィールドであり、
    // ここでの拒否は §5 の MUST ignore と衝突しない)。
    if parent_name.is_some() {
        return Err(MessageError::InvalidCatalog(
            "parentName MUST only be included inside a clone operation in a delta update"
                .to_string(),
        ));
    }
    if parent_namespace.is_some() {
        return Err(MessageError::InvalidCatalog(
            "parentNamespace MUST only be included inside a clone operation in a delta update"
                .to_string(),
        ));
    }

    // ─── 暗号化 signaling の必須組 ───
    // draft-ietf-moq-msf-02 §5.2.39: cipherSuite は moq-secure-objects のときだけ必須。
    // draft-ietf-moq-msf-02 §4.4.3: moq-secure-objects 時は keyId ・ trackBaseKey も必須。
    // clone (decode_clone_track) では親未知のため欠如 reject を行わない (継承で補完され得る)。
    if encryption_scheme.as_deref() == Some("moq-secure-objects") && cipher_suite.is_none() {
        return Err(MessageError::InvalidCatalog(
            "cipherSuite MUST be present with moq-secure-objects".to_string(),
        ));
    }
    if encryption_scheme.as_deref() == Some("moq-secure-objects")
        && let Some(ref suite) = cipher_suite
        && !SUPPORTED_CIPHER_SUITES.contains(&suite.as_str())
    {
        return Err(MessageError::InvalidCatalog(format!(
            "unsupported cipherSuite '{suite}' with moq-secure-objects"
        )));
    }
    if encryption_scheme.as_deref() == Some("moq-secure-objects")
        && (key_id.is_none() || track_base_key.is_none())
    {
        return Err(MessageError::InvalidCatalog(
            "keyId and trackBaseKey MUST be present with moq-secure-objects".to_string(),
        ));
    }

    // ─── isLive と targetLatency / buffers / trackDuration の相互制約 ───
    // draft-ietf-moq-msf-02 §5.2.9 (Target latency): "This property MUST NOT be present if the
    // buffers Section 5.2.9 property is present within a track definition."
    // draft-ietf-moq-msf-02 §5.2.10 (Buffers): "This property MUST NOT be present if the target
    // latency Section 5.2.8 property is present within a track definition."
    // 共存は isLive の値によらず reject する (本実装では presence 違反を優先する選択とする)。
    // None 化より前に key 存在で判定する。
    reject_coexisting_target_latency_buffers(val)?;
    // draft-ietf-moq-msf-02 §5.2.9 (Target latency): isLive=false なら targetLatency は無視される
    // draft-ietf-moq-msf-02 §5.2.10 (Buffers): isLive=false なら buffers は無視される
    let (target_latency, buffers) = if is_live {
        (target_latency, buffers)
    } else {
        (None, None)
    };
    // draft-ietf-moq-msf-02 §5.2.36 (Track duration): isLive=true なら trackDuration 禁止
    if is_live && track_duration.is_some() {
        return Err(MessageError::InvalidCatalog(
            "trackDuration MUST NOT be included when isLive is true".to_string(),
        ));
    }

    // ─── timeline track の必須属性 ────────────────
    // draft-ietf-moq-msf-02 §7.2 (Media Timeline Catalog requirements):
    // mediatimeline は depends 必須。mimeType の値は要求しない。
    let is_media_timeline = matches!(packaging, MsfPackaging::MediaTimeline);
    if is_media_timeline && depends.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "mediatimeline track MUST have a 'depends' attribute".to_string(),
        ));
    }

    // draft-ietf-moq-msf-02 §5.2.37 (Connection URI): MOQT endpoint URI の構文を検証する
    if let Some(ref uri) = connection_uri {
        crate::msf::uri::validate_moqt_endpoint_uri(uri)?;
    }

    let track = MsfTrack {
        name,
        packaging,
        packaging_metadata,
        namespace,
        event_type,
        role,
        is_live,
        target_latency,
        buffers,
        label,
        render_group,
        alt_group,
        accessible_window_time,
        keyframe_spacing,
        init_ref,
        depends,
        template,
        temporal_id,
        spatial_id,
        codec,
        mime_type,
        framerate,
        timescale,
        bitrate,
        avg_bitrate,
        max_gop_duration,
        max_group_duration,
        width,
        height,
        samplerate,
        channel_config,
        display_width,
        display_height,
        lang,
        parent_name,
        track_duration,
        connection_uri,
        encryption_scheme,
        cipher_suite,
        key_id,
        track_base_key,
        auth_info,
        accessibility,
        max_grp_sap_starting_type,
        max_obj_sap_starting_type,
        content_protection_ref_ids,
        emsg,
    };
    validate_cmsf_sap_timeline_track(&track)?;
    validate_media_track_fields(&track)?;
    Ok(track)
}

/// initData の data を kind に応じて検証する
///
/// draft-ietf-moq-msf-02 §5.1.7 (Initialization Data List): `track-property` /
/// `object-property` の data は property type の hex notation を持つ。仕様は文法を定めないため、
/// 本実装は `0x` に続く 1〜16 桁の hex digit (大文字小文字を問わない) で、MOQT の property type が
/// 表現できる 2^62 - 1 以下と定める。`inline` の Base64 検証は `base64_decode` が行う。
/// Base64 (RFC 4648 §4) としてデコードできるかを検証する
fn base64_decode(value: &str) -> Result<Vec<u8>, base64ct::Error> {
    Base64::decode_vec(value)
}

/// initData の `track-property` / `object-property` が持つ property type を数値で返す
///
/// [`validate_init_data`] と同じ構文 (`0x` に続く 1〜16 桁の hex digit、2^62 - 1 以下) を
/// 前提にする。inline の entry や構文違反の data では `None` を返す。
fn init_data_property_type(entry: &MsfInitData) -> Option<u64> {
    if matches!(entry.kind, MsfInitDataKind::Inline) {
        return None;
    }
    let hex = entry.data.strip_prefix("0x")?;
    if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u64::from_str_radix(hex, 16).ok()?;
    (value < (1_u64 << 62)).then_some(value)
}

fn validate_init_data(entry: &MsfInitData) -> Result<(), MessageError> {
    if matches!(entry.kind, MsfInitDataKind::Inline) {
        base64_decode(&entry.data).map_err(|_| {
            MessageError::InvalidCatalog(format!(
                "initData '{}' with inline type MUST be Base64 encoded",
                entry.id
            ))
        })?;
        return Ok(());
    }
    let Some(hex) = entry.data.strip_prefix("0x") else {
        return Err(MessageError::InvalidCatalog(format!(
            "initData '{}' with property type MUST use 0x-prefixed hex notation",
            entry.id
        )));
    };
    if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(MessageError::InvalidCatalog(format!(
            "initData '{}' has invalid property type hex notation",
            entry.id
        )));
    }
    let value = u64::from_str_radix(hex, 16).map_err(|_| {
        MessageError::InvalidCatalog(format!(
            "initData '{}' has invalid property type hex notation",
            entry.id
        ))
    })?;
    if value > (1_u64 << 62) - 1 {
        return Err(MessageError::InvalidCatalog(format!(
            "initData '{}' property type is out of range",
            entry.id
        )));
    }
    Ok(())
}

fn decode_init_data(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfInitData, MessageError> {
    let id: String = val.to_member("id")?.required()?.try_into()?;
    let kind_str: String = val.to_member("type")?.required()?.try_into()?;
    let kind = MsfInitDataKind::from_init_data_kind_str(&kind_str)?;
    let data: String = val.to_member("data")?.required()?.try_into()?;
    let entry = MsfInitData { id, kind, data };
    validate_init_data(&entry)?;
    // 未知キーは無視する
    Ok(entry)
}

fn decode_buffers(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfBuffers, MessageError> {
    let mut target = None;
    let mut min = None;
    let mut max = None;
    for (key, value) in val.to_object()? {
        let key_str: &str = key.try_into()?;
        match key_str {
            "target" => target = Some(parse_u64(value)?),
            "min" => min = Some(parse_u64(value)?),
            "max" => max = Some(parse_u64(value)?),
            _ => {
                // draft-ietf-moq-msf-02 §5.2.10 (Buffers): 未知 key は無視する
            }
        }
    }
    Ok(MsfBuffers { target, min, max })
}

/// authInfo object をデコードする (draft-ietf-moq-msf-02 §5.2.42 (Authorization Info))
///
/// scheme 名と値の生 JSON を順序どおりに保持する。非 object は reject する。
/// 空 object は空 `Vec` として受理する。`null` は非 object として reject する。
fn decode_auth_info(val: nojson::RawJsonValue<'_, '_>) -> Result<Vec<MsfAuthInfo>, MessageError> {
    let mut entries: Vec<MsfAuthInfo> = Vec::new();
    // scheme の重複検査を線形探索で行うと件数の二乗になるため、既出 scheme を集合で持つ。
    let mut seen: hashbrown::HashSet<&str> = hashbrown::HashSet::new();
    for (key, value) in val.to_object()? {
        let key_str: &str = key.try_into()?;
        if !seen.insert(key_str) {
            return Err(MessageError::InvalidCatalog(format!(
                "authInfo scheme '{key_str}' MUST NOT be duplicated"
            )));
        }
        entries.push(MsfAuthInfo {
            scheme: key_str.to_string(),
            value_raw: value.as_raw_str().as_bytes().to_vec(),
        });
    }
    Ok(entries)
}

/// Content Protection エントリをデコードする (draft-ietf-moq-cmsf-02 §5.2.1)
fn decode_content_protection(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<CmsfContentProtection, MessageError> {
    let ref_id: String = val.to_member("refID")?.required()?.try_into()?;
    let kids_v = val.to_member("defaultKID")?.required()?;
    let mut default_kids = Vec::new();
    for element in kids_v.to_array()? {
        let kid: String = element.try_into()?;
        default_kids.push(kid);
    }
    let scheme_str: String = val.to_member("scheme")?.required()?.try_into()?;
    let scheme = CmsfScheme::from_scheme_str(&scheme_str)?;
    let drm_system = decode_cmsf_drm_system(val.to_member("drmSystem")?.required()?)?;
    Ok(CmsfContentProtection {
        ref_id,
        default_kids,
        scheme,
        drm_system,
    })
}

/// DRM システム記述をデコードする (draft-ietf-moq-cmsf-02 §5.2.1.4)
fn decode_cmsf_drm_system(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<CmsfDrmSystem, MessageError> {
    let system_id: String = val.to_member("systemID")?.required()?.try_into()?;
    let la_url = match val.to_member("laURL")?.optional() {
        Some(v) => Some(decode_cmsf_drm_url(v)?),
        None => None,
    };
    let cert_url = match val.to_member("certURL")?.optional() {
        Some(v) => Some(decode_cmsf_drm_url(v)?),
        None => None,
    };
    let authz_url = match val.to_member("authzURL")?.optional() {
        Some(v) => Some(decode_cmsf_drm_url(v)?),
        None => None,
    };
    let pssh: Option<String> = val.to_member("pssh")?.map(|v| v.try_into())?;
    let robustness: Option<String> = val.to_member("robustness")?.map(|v| v.try_into())?;
    Ok(CmsfDrmSystem {
        system_id,
        la_url,
        cert_url,
        authz_url,
        pssh,
        robustness,
    })
}

/// DRM システムの URL object をデコードする
fn decode_cmsf_drm_url(val: nojson::RawJsonValue<'_, '_>) -> Result<CmsfDrmUrl, MessageError> {
    let url: String = val.to_member("url")?.required()?.try_into()?;
    let kind: Option<String> = val.to_member("type")?.map(|v| v.try_into())?;
    Ok(CmsfDrmUrl { url, kind })
}

/// UUID の `8-4-4-4-12` 表記かを検証する (draft-ietf-moq-cmsf-02 §5.2.1.2 / §5.2.1.4.1)
///
/// 大文字小文字は問わない。CMSF は表記の大小を定めていないためである。
fn validate_uuid(value: &str) -> Result<(), MessageError> {
    let invalid =
        || MessageError::InvalidCatalog(format!("'{value}' MUST be a UUID in 8-4-4-4-12 form"));
    let groups: Vec<&str> = value.split('-').collect();
    if groups.len() != 5 {
        return Err(invalid());
    }
    for (group, expected) in groups.iter().zip([8usize, 4, 4, 4, 12]) {
        if group.len() != expected || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
    }
    Ok(())
}

/// track-level の `contentProtections` を拒否する (draft-ietf-moq-cmsf-02 §5.2.1)
///
/// "Content protection information MUST NOT be duplicated at the track level" による。
/// cmaf / locmaf 以外の track では呼ばない (未知フィールドとして無視する)。
fn reject_track_level_content_protections(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<(), MessageError> {
    if val.to_member("contentProtections")?.optional().is_some() {
        return Err(MessageError::InvalidCatalog(
            "contentProtections MUST NOT be present at the track level".to_string(),
        ));
    }
    Ok(())
}

/// cmaf / locmaf 以外の track に `contentProtectionRefIDs` があることを拒否する
///
/// draft-ietf-moq-msf-02 §5.2.4.1 の SHOULD NOT。decode では値を捨てるが、
/// encode では手組みの値をそのまま出力しないよう拒否する。
fn reject_content_protection_ref_ids_when_not_cmaf_or_locmaf(
    track_name: &str,
    ids: Option<&[String]>,
) -> Result<(), MessageError> {
    if ids.is_some() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{track_name}' MUST NOT have contentProtectionRefIDs unless packaging is 'cmaf' or 'locmaf'"
        )));
    }
    Ok(())
}

/// `contentProtectionRefIDs` が空配列でないことを検証する (draft-ietf-moq-cmsf-02 §5.2.2)
///
/// 空配列は「暗号化されているが、どの Content Protection entry も参照しない」状態に
/// なる。ライセンスを取得する手がかりがないため拒否する。
fn validate_content_protection_ref_ids_not_empty(
    track_name: &str,
    ids: Option<&[String]>,
) -> Result<(), MessageError> {
    if ids.is_some_and(<[String]>::is_empty) {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{track_name}' MUST NOT have an empty contentProtectionRefIDs array"
        )));
    }
    Ok(())
}

/// `emsg` の内容を検証する (draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages))
///
/// - 値がある場合は空配列でないこと
/// - 同じ `schemeIdUri` と `value` の entry が重複しないこと
/// - 値を持たない entry と、同じ `schemeIdUri` を持つ別の entry を組み合わせないこと
///
/// 値を持たない entry は同じ scheme の任意の値に一致するため、値あり entry と並べると
/// 宣言が重複する。
fn validate_cmsf_emsg(track_name: &str, entries: Option<&[CmsfEmsg]>) -> Result<(), MessageError> {
    let Some(entries) = entries else {
        return Ok(());
    };
    if entries.is_empty() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{track_name}' emsg MUST NOT be an empty array"
        )));
    }
    // 重複検査を総当たりにすると件数の二乗になるため、値なし宣言の scheme と
    // (schemeIdUri, value) の組を集合で保持して線形に検査する。
    let mut schemes_without_value: hashbrown::HashSet<&str> = hashbrown::HashSet::new();
    let mut schemes_with_value: hashbrown::HashSet<&str> = hashbrown::HashSet::new();
    let mut value_entries: hashbrown::HashSet<(&str, &str)> = hashbrown::HashSet::new();
    for entry in entries {
        match entry.value.as_deref() {
            Some(value) => {
                // 値なし宣言と同じ scheme を並べると、値なし宣言が任意の値に一致してしまう
                if schemes_without_value.contains(entry.scheme_id_uri.as_str()) {
                    return Err(MessageError::InvalidCatalog(format!(
                        "track '{track_name}' emsg MUST NOT contain overlapping entries for schemeIdUri '{}'",
                        entry.scheme_id_uri
                    )));
                }
                schemes_with_value.insert(entry.scheme_id_uri.as_str());
                if !value_entries.insert((entry.scheme_id_uri.as_str(), value)) {
                    return Err(MessageError::InvalidCatalog(format!(
                        "track '{track_name}' emsg MUST NOT contain overlapping entries for schemeIdUri '{}'",
                        entry.scheme_id_uri
                    )));
                }
            }
            None => {
                // 同じ scheme に値あり宣言が既にあれば重複。値なし宣言の重複も拒否する。
                if schemes_with_value.contains(entry.scheme_id_uri.as_str())
                    || !schemes_without_value.insert(entry.scheme_id_uri.as_str())
                {
                    return Err(MessageError::InvalidCatalog(format!(
                        "track '{track_name}' emsg MUST NOT contain overlapping entries for schemeIdUri '{}'",
                        entry.scheme_id_uri
                    )));
                }
            }
        }
    }
    Ok(())
}

/// cmaf 以外の track に `emsg` があることを拒否する
fn reject_emsg_when_not_cmaf(
    track_name: &str,
    entries: Option<&[CmsfEmsg]>,
) -> Result<(), MessageError> {
    if entries.is_some() {
        return Err(MessageError::InvalidCatalog(format!(
            "track '{track_name}' MUST NOT have emsg unless packaging is 'cmaf'"
        )));
    }
    Ok(())
}

/// CMSF の SAP Type timeline track の catalog 要件を検証する
///
/// draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements):
/// `eventType` が [`CMSF_SAP_TYPE_EVENT_TYPE`] の track は、`depends` に対象の media track 名を
/// ちょうど 1 つの String 要素で持たなければならない。renderGroup の参照は許さない。
fn validate_cmsf_sap_timeline_track(track: &MsfTrack) -> Result<(), MessageError> {
    if track.event_type.as_deref() != Some(CMSF_SAP_TYPE_EVENT_TYPE) {
        return Ok(());
    }
    if matches!(track.depends.as_slice(), [MsfDependency::TrackName(_)]) {
        return Ok(());
    }
    Err(MessageError::InvalidCatalog(format!(
        "track '{}' with eventType '{}' MUST have depends containing exactly one media track name",
        track.name, CMSF_SAP_TYPE_EVENT_TYPE
    )))
}

/// Content Protection エントリ列を検証する (draft-ietf-moq-cmsf-02 §5.2.1)
///
/// draft-ietf-moq-cmsf-02 §5.2.1.3 (Scheme) の許容値、§5.2.1.2 (Default KIDs) の必須と
/// UUID 表記、§5.2.1.4.1 (System ID) の UUID 表記、§5.2.1.4.2〜§5.2.1.4.4 の URL の
/// 空文字列禁止、§5.2.1.4.5 (PSSH) の Base64 と Widevine / PlayReady での必須、
/// §5.2.1.4.3 (Certificate URL) の FairPlay での必須を検証する。§5.2.1.4.6 (Robustness) は
/// DRM 固有の文字列であり、値の制約がないため検証しない。
fn validate_content_protections(entries: &[CmsfContentProtection]) -> Result<(), MessageError> {
    let mut seen: hashbrown::HashSet<&str> = hashbrown::HashSet::new();
    for entry in entries {
        if entry.ref_id.is_empty() {
            return Err(MessageError::InvalidCatalog(
                "contentProtections refID MUST NOT be empty".to_string(),
            ));
        }
        if !seen.insert(entry.ref_id.as_str()) {
            return Err(MessageError::InvalidCatalog(format!(
                "contentProtections refID '{}' MUST NOT be duplicated",
                entry.ref_id
            )));
        }
        if entry.default_kids.is_empty() {
            return Err(MessageError::InvalidCatalog(format!(
                "contentProtections entry '{}' MUST have at least one defaultKID",
                entry.ref_id
            )));
        }
        for kid in &entry.default_kids {
            validate_uuid(kid)?;
        }
        validate_uuid(&entry.drm_system.system_id)?;
        if let Some(ref v) = entry.drm_system.la_url {
            validate_drm_url(v)?;
        }
        if let Some(ref v) = entry.drm_system.cert_url {
            validate_drm_url(v)?;
        }
        if let Some(ref v) = entry.drm_system.authz_url {
            validate_drm_url(v)?;
        }
        if let Some(ref pssh) = entry.drm_system.pssh {
            base64_decode(pssh).map_err(|_| {
                MessageError::InvalidCatalog(format!(
                    "contentProtections entry '{}' pssh MUST be Base64 encoded",
                    entry.ref_id
                ))
            })?;
        }
        // draft-ietf-moq-cmsf-02 §5.2.1.4.5 (PSSH): "This field SHOULD be present for DRM
        // systems that require PSSH data (e.g., Widevine, PlayReady)." 仕様が名指しする
        // Widevine と PlayReady の entry では pssh を必須とし、欠落と空文字列を拒否する。
        // 空文字列は Base64 としては有効 (空バイト列) なので、ここで明示的に拒否する。
        // 仕様は "e.g." で例示しているだけなので、名前付きの 2 種だけを検査し、FairPlay など
        // 他の DRM システムの pssh 欠落は受理する。
        let pssh_required = entry
            .drm_system
            .system_id
            .eq_ignore_ascii_case(CMSF_WIDEVINE_SYSTEM_ID)
            || entry
                .drm_system
                .system_id
                .eq_ignore_ascii_case(CMSF_PLAYREADY_SYSTEM_ID);
        if pssh_required {
            match entry.drm_system.pssh.as_deref() {
                None => {
                    return Err(MessageError::InvalidCatalog(format!(
                        "contentProtections entry '{}' with the Widevine or PlayReady systemID MUST have pssh",
                        entry.ref_id
                    )));
                }
                Some("") => {
                    return Err(MessageError::InvalidCatalog(format!(
                        "contentProtections entry '{}' with the Widevine or PlayReady systemID MUST NOT have an empty pssh",
                        entry.ref_id
                    )));
                }
                Some(_) => {}
            }
        }
        // draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): サーバー証明書を要求する
        // DRM システムでは certURL が REQUIRED。CMSF は対象を "e.g." で示すだけなので、
        // 仕様が名指しする FairPlay だけを検査する。
        if entry
            .drm_system
            .system_id
            .eq_ignore_ascii_case(CMSF_FAIRPLAY_SYSTEM_ID)
            && entry.drm_system.cert_url.is_none()
        {
            return Err(MessageError::InvalidCatalog(format!(
                "contentProtections entry '{}' with the FairPlay systemID MUST have certURL",
                entry.ref_id
            )));
        }
    }
    Ok(())
}

/// DRM システムの URL を検証する
///
/// `url` の形式は検証しない (CMSF は URL の形式を定めておらず、RFC 3986 の完全な検証は
/// 本ライブラリの責務ではない)。空文字列だけを拒否する。
fn validate_drm_url(url: &CmsfDrmUrl) -> Result<(), MessageError> {
    if url.url.is_empty() {
        return Err(MessageError::InvalidCatalog(
            "drmSystem URL MUST NOT be empty".to_string(),
        ));
    }
    Ok(())
}

/// `contentProtectionRefIDs` の各要素が root の `refID` に解決できることを検証する
fn validate_content_protection_refs(
    tracks: &[MsfTrack],
    publish_tracks: &[MsfTrack],
    entries: &[CmsfContentProtection],
) -> Result<(), MessageError> {
    let known: hashbrown::HashSet<&str> =
        entries.iter().map(|entry| entry.ref_id.as_str()).collect();
    for track in tracks.iter().chain(publish_tracks.iter()) {
        let Some(ref ids) = track.content_protection_ref_ids else {
            continue;
        };
        for id in ids {
            if !known.contains(id.as_str()) {
                return Err(MessageError::InvalidCatalog(format!(
                    "track '{}' references contentProtectionRefIDs '{id}' which is not declared in contentProtections",
                    track.name
                )));
            }
        }
    }
    Ok(())
}

/// `emsg` をデコードする (draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages))
///
/// 配列でない値、object でない要素、`schemeIdUri` の欠如や文字列以外の値は reject する。
/// 空配列や重複の禁止は呼び出し側が [`validate_cmsf_emsg`] で検証する。
fn decode_emsg(val: nojson::RawJsonValue<'_, '_>) -> Result<Option<Vec<CmsfEmsg>>, MessageError> {
    let Some(arr) = val.to_member("emsg")?.optional() else {
        return Ok(None);
    };
    let mut entries = Vec::new();
    for element in arr.to_array()? {
        let scheme_id_uri: String = element.to_member("schemeIdUri")?.required()?.try_into()?;
        let value: Option<String> = element.to_member("value")?.map(|v| v.try_into())?;
        entries.push(CmsfEmsg {
            scheme_id_uri,
            value,
        });
    }
    Ok(Some(entries))
}

/// `contentProtectionRefIDs` をデコードする (draft-ietf-moq-cmsf-02 §5.2.2)
///
/// 配列でない値、文字列でない要素は reject する。空配列の扱いは呼び出し側が決める
/// (完全カタログの cmaf / locmaf の track では拒否し、clone / update の断片では
/// packaging の継承解決後まで保留する)。
fn decode_content_protection_ref_ids(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<Option<Vec<String>>, MessageError> {
    let Some(arr) = val.to_member("contentProtectionRefIDs")?.optional() else {
        return Ok(None);
    };
    let mut ids = Vec::new();
    for element in arr.to_array()? {
        let id: String = element.try_into()?;
        ids.push(id);
    }
    Ok(Some(ids))
}

/// authInfo の scheme が重複していないことを検証する
fn validate_auth_info_unique(auth_info: Option<&[MsfAuthInfo]>) -> Result<(), MessageError> {
    let Some(entries) = auth_info else {
        return Ok(());
    };
    // scheme の重複検査は件数に対して線形でなければならないため、既出 scheme を集合で持つ。
    let mut seen: hashbrown::HashSet<&str> = hashbrown::HashSet::new();
    for entry in entries {
        if !seen.insert(entry.scheme.as_str()) {
            return Err(MessageError::InvalidCatalog(format!(
                "authInfo scheme '{}' MUST NOT be duplicated",
                entry.scheme
            )));
        }
    }
    Ok(())
}

/// accessibility 配列をデコードする (draft-ietf-moq-msf-02 §5.2.44 (Accessibility))
///
/// 記述子内の `scheme` / `value` の欠如・型不正は reject する。
/// 配列自体の欠如時の扱いは呼び出し側が決める (Full は空、clone は `None` = 継承)。
fn decode_accessibility(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<Vec<MsfAccessibility>, MessageError> {
    let mut descs = Vec::new();
    for entry_v in val.to_array()? {
        let scheme: String = entry_v.to_member("scheme")?.required()?.try_into()?;
        let value: String = entry_v.to_member("value")?.required()?.try_into()?;
        descs.push(MsfAccessibility { scheme, value });
    }
    Ok(descs)
}

/// template 配列をデコードする (draft-ietf-moq-msf-02 §7.4.1 (Template Format))
///
/// 6 要素は必須であり指定順に現れる。入れ子の location 配列は要素数 2 とする。
/// 要素数・順序・型のいずれかに違反した場合は `InvalidCatalog` を返す。
fn decode_template(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfTemplate, MessageError> {
    fn missing(what: &str) -> MessageError {
        MessageError::InvalidCatalog(format!("template is missing {what}"))
    }
    fn extra() -> MessageError {
        MessageError::InvalidCatalog("template must have exactly 6 elements".to_string())
    }
    // location 2 要素配列を (Group ID, Object ID) にデコードする
    fn decode_location_pair(
        val: nojson::RawJsonValue<'_, '_>,
        what: &str,
    ) -> Result<(u64, u64), MessageError> {
        let mut iter = val.to_array().map_err(|_| {
            MessageError::InvalidCatalog(format!("template {what} must be an array"))
        })?;
        let group_id = parse_u64(iter.next().ok_or_else(|| {
            MessageError::InvalidCatalog(format!("template {what} is missing group ID"))
        })?)?;
        let object_id = parse_u64(iter.next().ok_or_else(|| {
            MessageError::InvalidCatalog(format!("template {what} is missing object ID"))
        })?)?;
        if iter.next().is_some() {
            return Err(MessageError::InvalidCatalog(format!(
                "template {what} must have exactly 2 elements"
            )));
        }
        Ok((group_id, object_id))
    }
    let mut iter = val
        .to_array()
        .map_err(|_| MessageError::InvalidCatalog("template must be an array".to_string()))?;
    let start_media_time =
        parse_media_pts_i64(iter.next().ok_or_else(|| missing("startMediaTime"))?)?;
    let delta_media_time =
        parse_media_pts_i64(iter.next().ok_or_else(|| missing("deltaMediaTime"))?)?;
    let start_location = iter.next().ok_or_else(|| missing("startLocation"))?;
    let delta_location = iter.next().ok_or_else(|| missing("deltaLocation"))?;
    let start_wallclock =
        parse_timestamp_u64(iter.next().ok_or_else(|| missing("startWallclock"))?)?;
    let delta_wallclock =
        parse_timestamp_u64(iter.next().ok_or_else(|| missing("deltaWallclock"))?)?;
    if iter.next().is_some() {
        return Err(extra());
    }
    let (start_group_id, start_object_id) = decode_location_pair(start_location, "startLocation")?;
    let (delta_group_id, delta_object_id) = decode_location_pair(delta_location, "deltaLocation")?;
    Ok(MsfTemplate {
        start_media_time,
        delta_media_time,
        start_group_id,
        start_object_id,
        delta_group_id,
        delta_object_id,
        start_wallclock,
        delta_wallclock,
    })
}

/// update の track object が name / parentName / namespace の制約を満たすか検証する
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): update は `parentName` を MUST とし、
/// `name` は §5.2.3 の Required のため必須である。本実装は update で Full Track Name を
/// 変更しないため、`name` は `parentName` と一致し、明示 namespace は `parentNamespace` と
/// 一致しなければならない。`parentNamespace` 省略時の catalog namespace との比較は適用時に
/// 行う。
fn validate_update_track(track: &MsfCloneTrack) -> Result<(), MessageError> {
    if track.name != track.parent_name {
        return Err(MessageError::InvalidCatalog(format!(
            "delta update: name '{}' MUST equal parentName '{}'",
            track.name, track.parent_name
        )));
    }
    if let (Some(namespace), Some(parent_namespace)) = (
        track.namespace.as_deref(),
        track.parent_namespace.as_deref(),
    ) && parse_catalog_namespace(namespace)? != parse_catalog_namespace(parent_namespace)?
    {
        return Err(MessageError::InvalidCatalog(format!(
            "delta update: track '{}' namespace MUST equal parentNamespace",
            track.name
        )));
    }
    Ok(())
}

fn decode_update_track(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfUpdateTrack, MessageError> {
    let track = decode_clone_track(val)?;
    validate_update_track(&track)?;
    Ok(MsfUpdateTrack { track })
}

fn decode_remove_track(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfRemoveTrack, MessageError> {
    // draft-ietf-moq-msf-02 §5.1.6 (Delta update): remove operation の track object は
    // name 必須、namespace 任意、それ以外は禁止
    // この仕様は将来変更される可能性がある。
    for (key, _) in val.to_object()? {
        let key_str: &str = key.try_into()?;
        if key_str != "name" && key_str != "namespace" {
            return Err(MessageError::InvalidCatalog(format!(
                "removeTracks entry contains forbidden field '{key_str}'"
            )));
        }
    }
    let name: String = val.to_member("name")?.required()?.try_into()?;
    // draft-ietf-moq-msf-02 §5.2.3 (Track name): 空文字と NUL は禁止
    let name_bytes = catalog_track_name_bytes(&name)?;
    let namespace: Option<String> = val.to_member("namespace")?.map(|v| v.try_into())?;
    let parsed_namespace = match namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    validate_catalog_full_track_name(parsed_namespace.as_ref(), &name_bytes)?;
    Ok(MsfRemoveTrack { name, namespace })
}

/// cloneTracks 内のトラックオブジェクトをデコードする
///
/// draft-ietf-moq-msf-02 §5.1.6 (Delta update): cloned track は親の全属性を継承し、
/// 再定義された属性のみ上書きする。packaging や isLive は省略可。
/// この仕様は将来変更される可能性がある。
fn decode_clone_track(val: nojson::RawJsonValue<'_, '_>) -> Result<MsfCloneTrack, MessageError> {
    let name: String = val.to_member("name")?.required()?.try_into()?;
    // draft-ietf-moq-msf-02 §5.2.3 (Track name): 空文字と NUL は禁止
    let name_bytes = catalog_track_name_bytes(&name)?;

    // draft-ietf-moq-msf-02 §5.1.6 (Delta update): cloneTracks 内では parentName 必須
    let parent_name: String = val
        .to_member("parentName")?
        .required()?
        .try_into()
        .map_err(|e: nojson::JsonParseError| MessageError::InvalidCatalog(e.to_string()))?;
    // draft-ietf-moq-msf-02 §5.2.34 (Parent name): track name と同じ写像規則
    let parent_name_bytes = catalog_track_name_bytes(&parent_name)?;

    // draft-ietf-moq-msf-02 §5.2.35 (Parent namespace): 省略時はカタログのネームスペースが
    // 親のネームスペースと仮定される。この仕様は将来変更される可能性がある。
    let parent_namespace: Option<String> =
        val.to_member("parentNamespace")?.map(|v| v.try_into())?;

    let packaging: Option<MsfPackaging> = match val.to_member("packaging")?.optional() {
        Some(v) => {
            let s: String = v.try_into()?;
            Some(MsfPackaging::from_packaging_str(&s)?)
        }
        None => None,
    };

    // clone / update の断片は packaging を省略でき、その場合は親が cmaf / locmaf か
    // どうか分からないため値を保持する (CmsfFieldScope::Defer)。
    let cmsf_scope = cmsf_field_scope(packaging.as_ref());
    let emsg_scope = cmsf_emsg_scope(packaging.as_ref());
    let f = decode_common_track_fields(val, cmsf_scope, emsg_scope)?;
    let CommonTrackFields {
        namespace,
        packaging_metadata,
        event_type,
        role,
        target_latency,
        buffers,
        label,
        render_group,
        alt_group,
        accessible_window_time,
        keyframe_spacing,
        init_ref,
        depends,
        template,
        temporal_id,
        spatial_id,
        codec,
        mime_type,
        framerate,
        timescale,
        bitrate,
        avg_bitrate,
        max_gop_duration,
        max_group_duration,
        width,
        height,
        samplerate,
        channel_config,
        display_width,
        display_height,
        lang,
        track_duration,
        connection_uri,
        encryption_scheme,
        cipher_suite,
        key_id,
        track_base_key,
        auth_info,
        accessibility,
        max_grp_sap_starting_type,
        max_obj_sap_starting_type,
        content_protection_ref_ids,
        emsg,
        parent_name: _,
        parent_namespace: _,
    } = f;
    let is_live: Option<bool> = val.to_member("isLive")?.map(bool::try_from)?;

    // draft-ietf-moq-cmsf-02 §3.7.4 (Max SAP starting types): 値域は cmaf / locmaf と
    // 明示された断片でだけ検証する (継承後の値は validate_full_track が見る)。
    let (max_grp_sap_starting_type, max_obj_sap_starting_type) = match cmsf_scope {
        CmsfFieldScope::Read => {
            validate_cmsf_sap_starting_type_ranges(
                max_grp_sap_starting_type,
                max_obj_sap_starting_type,
            )?;
            (max_grp_sap_starting_type, max_obj_sap_starting_type)
        }
        CmsfFieldScope::Ignore => (None, None),
        CmsfFieldScope::Defer => (max_grp_sap_starting_type, max_obj_sap_starting_type),
    };

    // draft-ietf-moq-cmsf-02 §5.2.2 (Content Protection Reference IDs): packaging を
    // 省略した断片は親の packaging を知らないため、継承の解決後まで判断を保留する。
    // cmaf / locmaf と明示した断片の空配列はここで拒否し、それ以外と明示した断片では捨てる。
    let content_protection_ref_ids = match cmsf_scope {
        CmsfFieldScope::Read => {
            validate_content_protection_ref_ids_not_empty(
                &name,
                content_protection_ref_ids.as_deref(),
            )?;
            content_protection_ref_ids
        }
        CmsfFieldScope::Ignore => None,
        CmsfFieldScope::Defer => content_protection_ref_ids,
    };
    // draft-ietf-moq-cmsf-02 §3.7.5.1 (Inband event messages): packaging を cmaf と
    // 明示した断片は内容を検証し、cmaf 以外と明示した断片は値を捨てる。packaging を
    // 省略した断片は継承の解決後まで判断を保留する。
    let emsg = match emsg_scope {
        CmsfFieldScope::Read => {
            validate_cmsf_emsg(&name, emsg.as_deref())?;
            emsg
        }
        CmsfFieldScope::Ignore => None,
        CmsfFieldScope::Defer => emsg,
    };
    // draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections): track-level の複製を拒否する。
    // packaging を省略した断片 (PackagingUnknown) も断片の時点で拒否する。この key は
    // 本実装が理解する root field であり、MSF-02 §5 の MUST ignore とは衝突しない。
    // 継承解決後まで存在を保持するには公開型にフィールドを足す必要があり、その用途が
    // ないためである。packaging を明示して cmaf / locmaf 以外とした断片では、他の CMSF
    // フィールドと同じく未知フィールドとして無視する。
    if !matches!(cmsf_scope, CmsfFieldScope::Ignore) {
        reject_track_level_content_protections(val)?;
    }

    // 暗号化 signaling の欠如検証は行わない。clone は親の属性を継承するため、
    // 断片単体では MUST 違反と断定できない (decode_track のみで検証する)。

    // packaging が明示されている場合も eventType の欠如は検証しない:
    // clone は親の属性を継承する (draft-ietf-moq-msf-02 §5.1.6 (Delta update):
    // "The cloned track inherits all attributes from the parent except the Track Name") ため、
    // packaging を eventtimeline と明示して eventType を省略した clone は、親が
    // eventtimeline (親は §5.2.5 の必須により eventType を持つ) ならば正当な継承表現であり、
    // decode 時点では親の属性を知らないため必須違反と断定できない。
    // 検証するのは「packaging 明示 + 非 eventtimeline なのに eventType が存在する」方向のみ
    // (packaging 省略 + eventType ありも親からの継承で正当化されるため受理する)。
    validate_event_type_not_set_when_not_event_timeline(packaging.as_ref(), event_type.as_deref())?;

    // 共存検査は isLive の値・有無によらず行い、trackDuration は isLive=true の場合のみ検証する
    // (本実装では presence 違反を優先して reject する選択とする。省略時は親から継承され得るが、
    // 断片単体では判定できないため fragment 内の両 key 存在で reject する)
    // draft-ietf-moq-msf-02 §5.2.9 (Target latency) / §5.2.10 (Buffers):
    // isLive=false なら targetLatency / buffers は無視されるため None に統一する。
    // None 化より前に key 存在で判定する (パース済み値では None 化で情報が落ちるため)。
    reject_coexisting_target_latency_buffers(val)?;
    let (target_latency, buffers) = if is_live == Some(false) {
        (None, None)
    } else {
        (target_latency, buffers)
    };
    if is_live == Some(true) && track_duration.is_some() {
        return Err(MessageError::InvalidCatalog(
            "trackDuration MUST NOT be included when isLive is true".to_string(),
        ));
    }

    // draft-ietf-moq-transport-23 §8.7: clone 自身と親の Full Track Name の長さ制限。
    // clone が namespace を宣言しない場合は親の namespace を継承する (§5.1.6) ため、
    // parentNamespace を clone 自身の実効 namespace としても使う。
    let parsed_namespace = match namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    let parsed_parent_namespace = match parent_namespace.as_deref() {
        Some(value) => Some(parse_catalog_namespace(value)?),
        None => None,
    };
    let effective_namespace = parsed_namespace
        .as_ref()
        .or(parsed_parent_namespace.as_ref());
    validate_catalog_full_track_name(effective_namespace, &name_bytes)?;
    validate_catalog_full_track_name(parsed_parent_namespace.as_ref(), &parent_name_bytes)?;

    // draft-ietf-moq-msf-02 §5.2.37 (Connection URI): clone の断片でも URI の構文を検証する
    if let Some(ref uri) = connection_uri {
        crate::msf::uri::validate_moqt_endpoint_uri(uri)?;
    }

    Ok(MsfCloneTrack {
        name,
        parent_name,
        parent_namespace,
        packaging,
        packaging_metadata,
        namespace,
        event_type,
        role,
        is_live,
        target_latency,
        buffers,
        label,
        render_group,
        alt_group,
        accessible_window_time,
        keyframe_spacing,
        init_ref,
        depends,
        template,
        temporal_id,
        spatial_id,
        codec,
        mime_type,
        framerate,
        timescale,
        bitrate,
        avg_bitrate,
        max_gop_duration,
        max_group_duration,
        width,
        height,
        samplerate,
        channel_config,
        display_width,
        display_height,
        lang,
        track_duration,
        connection_uri,
        encryption_scheme,
        cipher_suite,
        key_id,
        track_base_key,
        auth_info,
        accessibility,
        max_grp_sap_starting_type,
        max_obj_sap_starting_type,
        content_protection_ref_ids,
        emsg,
    })
}

fn decode_media_entry(
    record_v: nojson::RawJsonValue<'_, '_>,
) -> Result<MsfMediaTimelineEntry, MessageError> {
    let mut iter = record_v.to_array()?;
    let pts_v = iter.next().ok_or_else(|| {
        MessageError::InvalidCatalog("media timeline record: missing pts_ms".to_string())
    })?;
    let loc_v = iter.next().ok_or_else(|| {
        MessageError::InvalidCatalog("media timeline record: missing location".to_string())
    })?;
    let wall_v = iter.next().ok_or_else(|| {
        MessageError::InvalidCatalog(
            "media timeline record must have exactly 3 elements".to_string(),
        )
    })?;
    if iter.next().is_some() {
        return Err(MessageError::InvalidCatalog(
            "media timeline record has more than 3 elements".to_string(),
        ));
    }

    let pts_ms = parse_media_pts_i64(pts_v)?;

    let mut loc_iter = loc_v.to_array()?;
    let g_v = loc_iter.next().ok_or_else(|| {
        MessageError::InvalidCatalog("media timeline location: missing group_id".to_string())
    })?;
    let o_v = loc_iter.next().ok_or_else(|| {
        MessageError::InvalidCatalog(
            "media timeline location must have exactly 2 elements".to_string(),
        )
    })?;
    if loc_iter.next().is_some() {
        return Err(MessageError::InvalidCatalog(
            "media timeline location has more than 2 elements".to_string(),
        ));
    }

    let group_id = parse_u64(g_v)?;
    let object_id = parse_u64(o_v)?;
    let wallclock_ms = parse_timestamp_u64(wall_v)?;

    Ok(MsfMediaTimelineEntry {
        pts_ms,
        group_id,
        object_id,
        wallclock_ms,
    })
}

fn decode_event_entry(
    val: nojson::RawJsonValue<'_, '_>,
) -> Result<MsfEventTimelineEntry, MessageError> {
    // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): index は T/L/M のうち 1 つだけ
    let has_l = val.to_member("L")?.optional().is_some();
    let has_t = val.to_member("T")?.optional().is_some();
    let has_m = val.to_member("M")?.optional().is_some();
    let index_count = has_l as u8 + has_t as u8 + has_m as u8;
    if index_count == 0 {
        return Err(MessageError::InvalidCatalog(
            "event record missing index field ('T', 'L', or 'M')".to_string(),
        ));
    }
    if index_count > 1 {
        return Err(MessageError::InvalidCatalog(
            "event record MUST have only one of 'T', 'L', or 'M'".to_string(),
        ));
    }

    let index = if let Some(l_v) = val.to_member("L")?.optional() {
        let mut iter = l_v.to_array()?;
        let g_v = iter.next().ok_or_else(|| {
            MessageError::InvalidCatalog("event 'L': missing group_id".to_string())
        })?;
        let o_v = iter.next().ok_or_else(|| {
            MessageError::InvalidCatalog("event 'L' must have exactly 2 elements".to_string())
        })?;
        if iter.next().is_some() {
            return Err(MessageError::InvalidCatalog(
                "event 'L' has more than 2 elements".to_string(),
            ));
        }
        MsfEventIndex::Location(parse_u64(g_v)?, parse_u64(o_v)?)
    } else if let Some(t_v) = val.to_member("T")?.optional() {
        MsfEventIndex::WallclockMs(parse_timestamp_u64(t_v)?)
    } else {
        // has_m は true (上で index_count == 1 を保証済み)
        let m_v = val.to_member("M")?.required()?;
        MsfEventIndex::MediaPtsMs(parse_media_pts_i64(m_v)?)
    };

    let data_v = val.to_member("data")?.required()?;
    // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): data は任意の JSON 値。
    // 生 JSON のまま保持し、encode 時に再正規化しない。
    let data_raw = data_v.as_raw_str().as_bytes().to_vec();

    Ok(MsfEventTimelineEntry { index, data_raw })
}

/// 認可情報の生 JSON 値を検証する
///
/// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info): 値は scheme 固有の
/// 単独の JSON 値でなければならない。encode 側の検証欠落による panic
/// (`RawJsonBytes` の fmt エラー時の `to_string` の仕様) と不正な JSON の
/// 静的な生成を防ぐため、`value_raw` が「UTF-8 かつ単独の JSON 値として
/// パース可能」であることを検証する。エラー種別・文言は decode 側と対称にする。
/// この仕様は将来変更される可能性がある。
fn validate_auth_info_value_raw(value_raw: &[u8]) -> Result<(), MessageError> {
    let text = core::str::from_utf8(value_raw).map_err(|_| {
        MessageError::InvalidCatalog("authInfo value is not valid UTF-8".to_string())
    })?;
    let raw = nojson::RawJson::parse(text)?;
    let _ = raw.value();
    Ok(())
}

/// イベントデータの生 JSON バイト列を検証する
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "An event timeline track is a JSON `[JSON]` document."
/// この仕様は将来変更される可能性がある。
/// encode 側の検証欠落による panic (fmt エラー時の to_string の仕様) と
/// 不正な JSON の静的な生成を防ぐため、`data_raw` が「UTF-8 かつ単独の JSON 値
/// としてパース可能」であることを検証する。`data` は任意の JSON 値であり、型は問わない。
/// エラー種別・文言は decode 側と対称にする。
fn validate_event_data_raw(data_raw: &[u8]) -> Result<(), MessageError> {
    let text = core::str::from_utf8(data_raw).map_err(|_| {
        MessageError::InvalidCatalog("event timeline is not valid UTF-8".to_string())
    })?;
    let _ = nojson::RawJson::parse(text)?;
    Ok(())
}

// ─── Timeline の gzip 圧縮・自動復号 ────────────────────────────────────────
//
// §7.1 (Media Timeline track payload) および §8.2 (Event Timeline data format) は
// payload の compression を許容する。codec は [`MsfCompression`] を signal として受け取り、
// `Gzip` のときだけ gzip (RFC 1952) 圧縮・復号する。property が無い場合は圧縮されて
// いないものとして扱う (draft-ietf-moq-msf-02 §12.1.1)。magic byte による自動判定は
// 行わない。

/// MSF_COMPRESSION property の値 (draft-ietf-moq-msf-02 §12.1.1 / §12.1.2)
///
/// Table 14 (MSF Compression Values) の 0 / 1 を表す。§12.1 は 0 (uncompressed) と
/// 1 (GZIP) を全実装が MUST support すると定める。0x78 は draft-ietf-moq-transport-23
/// §8.4 の application-specific range であり、IANA への登録は要求されない
/// (draft-ietf-moq-msf-02 §14.3)。この値と節番号は draft 由来であり、将来の改版で
/// 変わる可能性がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MsfCompression {
    /// 非圧縮 (value 0)。property が無い場合と同じ扱いである
    #[default]
    None,
    /// GZIP 圧縮 (value 1、RFC 1952)
    Gzip,
}

impl MsfCompression {
    /// property の値 (0 / 1)
    pub const fn value(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Gzip => 1,
        }
    }
}

impl TryFrom<u64> for MsfCompression {
    type Error = MessageError;

    /// property の値から圧縮方式を決める
    ///
    /// 0 と 1 は §12.1 の MUST support の範囲である。2 以上は未サポートであり、
    /// [`MessageError::UnsupportedCompression`] を返して payload を処理しない。
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Gzip),
            other => Err(MessageError::UnsupportedCompression(other)),
        }
    }
}

/// gzip 展開後の累計出力サイズと、catalog の変数置換後の出力サイズの上限 (16 MiB)
///
/// この上限は実装が定める防御的上限であり、仕様で規定された値ではない。
/// draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload) / §8.2 (Event Timeline data format) は MSF_COMPRESSION property (Section 12.1) による圧縮のみ規定し、
/// 展開後サイズや圧縮比の上限を定めていない。draft-ietf-moq-msf-02 §13 (Security Considerations)
/// も上限値を規定していないため、本実装は OOM 防止の防御として独自上限を置く。
/// GZIP 自体 (RFC 1952) も展開後サイズを規定しない。
/// catalog の変数置換は fragment の値を繰り返し展開して出力を増幅できるため、
/// 展開後サイズと同じ上限を置換後の出力にも適用する
/// (draft-ietf-moq-msf-02 §5.4 (Variable Substitution))。
///
/// 16 MiB の根拠:
/// 現実的な Media / Event Timeline は記録あたり数十バイトのメタデータ JSON であり、
/// 数十万記録でも単桁 MB に収まる。16 MiB は正当なコンテンツを誤って弾かない余裕を持ちつつ、
/// OOM (GB 級) には遠く及ばない値。実測で現実的サイズがこれを超える場合は調整してよい。
const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// 1 回の `feed` に渡す圧縮入力チャンクサイズ
///
/// DEFLATE の理論上、1 feed あたりの展開出力は最大で
/// `FEED_CHUNK × 約 1032` バイトに有界化される
/// (約 1032:1 = 最大マッチ長 258 バイト ÷ 最小符号長 2 ビット × 8。DEFLATE の理論上界の概算)。
/// 各 feed 後に累計出力を上限と照合して即座に打ち切ることで、
/// 全体の展開後サイズを `MAX_DECOMPRESSED_BYTES` 内に抑える。
///
/// ピークメモリの目安:
/// `MAX_DECOMPRESSED_BYTES + 2 × (FEED_CHUNK × 約 1032)`。
/// FEED_CHUNK = 4096 で 1 feed あたりの transient は約 4 MiB。
const FEED_CHUNK: usize = 4096;

/// gzip を展開して生 JSON バイト列を返す
///
/// `MsfCompression::Gzip` の signal を受けた場合だけ呼ぶ。magic byte の再検出は行わず、
/// 入力が gzip として復号できなければ `MessageError::GzipDecode` を返す。
/// ストリーミング展開により、展開後サイズを `MAX_DECOMPRESSED_BYTES` 以内に
/// 制限する。上限を超えた場合も `MessageError::GzipDecode` を返す。
fn decompress_gzip(data: &[u8]) -> Result<Vec<u8>, MessageError> {
    let mut decoder = noflate::gzip::Decoder::new();
    let mut out = Vec::new();

    for chunk in data.chunks(FEED_CHUNK) {
        decoder
            .feed(chunk)
            .map_err(|e| MessageError::GzipDecode(format!("{e}")))?;
        let produced = decoder.output();
        if out.len() + produced.len() > MAX_DECOMPRESSED_BYTES {
            return Err(MessageError::GzipDecode(
                "decompressed payload exceeds limit".into(),
            ));
        }
        out.extend_from_slice(produced);
        let n = produced.len();
        decoder.advance(n);
    }

    // trailer まで到達せず入力が尽きた (truncated) ケースを捕捉する
    if !decoder.is_finished() {
        return Err(MessageError::GzipDecode(
            "gzip stream ended before trailer".into(),
        ));
    }
    Ok(out)
}

/// JSON バイト列を signal に従って gzip 圧縮する
fn compress_json(json: Vec<u8>, compression: MsfCompression) -> Result<Vec<u8>, MessageError> {
    match compression {
        MsfCompression::None => Ok(json),
        MsfCompression::Gzip => {
            noflate::gzip::compress(&json).map_err(|e| MessageError::GzipEncode(format!("{e}")))
        }
    }
}

/// signal に従って payload を展開する
///
/// `None` は非圧縮として扱い、gzip の magic byte があっても展開しない
/// (draft-ietf-moq-msf-02 §12.1.1 の "the subscriber MUST treat the payload as
/// uncompressed")。この場合、gzip 入力は後段の JSON / UTF-8 検証で失敗する。
fn decompress_payload(data: &[u8], compression: MsfCompression) -> Result<Vec<u8>, MessageError> {
    match compression {
        MsfCompression::None => {
            // 非圧縮でも gzip 展開後と同じ上限を適用する。非圧縮入力にはサイズ上限が
            // 無いと、巨大な payload をそのまま複製して JSON パースへ渡してしまう。
            if data.len() > MAX_DECOMPRESSED_BYTES {
                return Err(MessageError::InvalidCatalog(format!(
                    "payload exceeds {MAX_DECOMPRESSED_BYTES} byte limit"
                )));
            }
            Ok(data.to_vec())
        }
        MsfCompression::Gzip => decompress_gzip(data),
    }
}

/// Media Timeline を JSON にシリアライズし、signal に従って gzip 圧縮する
///
/// `compression` は MSF_COMPRESSION property の値であり、caller が property から
/// 解決して渡す。`Gzip` の場合は JSON バイト列を gzip 圧縮する。
///
/// draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload) に準拠。
pub fn encode_media_timeline(
    timeline: &MsfMediaTimeline,
    compression: MsfCompression,
) -> Result<Vec<u8>, MessageError> {
    validate_media_time_order(&timeline.0)?;
    compress_json(timeline.encode(), compression)
}

/// Media Timeline バイト列を signal に従ってデコードする
///
/// `compression` は MSF_COMPRESSION property の値であり、caller が property から
/// 解決して渡す。`Gzip` のときだけ展開し、magic byte による自動判定は行わない。
/// `None` のときに gzip バイトを渡すと、展開せずに JSON パースで `InvalidCatalog` になる。
///
/// draft-ietf-moq-msf-02 §7.1 (Media Timeline track payload) / §12.1.1
/// (Compression Signaling) に準拠。
pub fn decode_media_timeline(
    data: &[u8],
    compression: MsfCompression,
) -> Result<MsfMediaTimeline, MessageError> {
    let json = decompress_payload(data, compression)?;
    MsfMediaTimeline::decode(&json)
}

/// Event Timeline を JSON にシリアライズし、signal に従って gzip 圧縮する
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format) に準拠。
pub fn encode_event_timeline(
    timeline: &MsfEventTimeline,
    compression: MsfCompression,
) -> Result<Vec<u8>, MessageError> {
    compress_json(timeline.encode()?, compression)
}

/// Event Timeline バイト列を signal に従ってデコードする
///
/// `Gzip` のときだけ展開し、magic byte による自動判定は行わない。
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format) / §12.1.1
/// (Compression Signaling) に準拠。
pub fn decode_event_timeline(
    data: &[u8],
    compression: MsfCompression,
) -> Result<MsfEventTimeline, MessageError> {
    let json = decompress_payload(data, compression)?;
    MsfEventTimeline::decode(&json)
}

// ─── 変数置換 (draft-ietf-moq-msf-02 §5.4 (Variable Substitution)) ─────────────
//
// カタログ decode の前処理と、encode / decode 単体での `%` 検証に使う。

/// 変数名として有効な文字か (draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax))
///
/// v02 は変数名の文字種を列挙していないため、fragment の `param-name` として表現できる
/// 文字 (draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の
/// `pchar-no-amp / "/"`) に従う。`pct-encoded` は本実装では percent-decode しないため
/// 受理せず、`%` は変数参照の区切りと衝突するため含めない。`=` は `pchar` に含まれるが、
/// fragment の key は最初の `=` で分割されるため key としては到達不能であり、そのような
/// 参照は未定義参照として保持される。この仕様は将来変更される可能性がある。
fn is_variable_name_char(b: u8) -> bool {
    // `pchar-no-amp` の定義は `src/msf/uri.rs` と共有する (片方だけ変更すると
    // fragment パーサと変数パーサで受理範囲が食い違うため)。
    crate::msf::uri::is_pchar_no_amp_byte(b) || b == b'/'
}

/// 変数値として有効な文字か (draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax))
///
/// 英数字・`-`・`_`・`+`・`/`・`=`・`.`・`@` だけを許可する。`,` `;` `"` `'` `~` `&`
/// などの記号は注入対策のため拒否する。この仕様は将来変更される可能性がある。
fn is_variable_value_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'=' | b'.' | b'@')
}

/// fragment 文字列を key-value 対にパースする
///
/// draft-ietf-moq-msf-02 §5.4.2 (Variable Resolution) に準拠し、`&` 区切り・
/// 最初の `=` での分離として解釈する。`=` を含まない要素は無視する。空の変数名・
/// fragment の param-name として表現できない変数名 (`pct-encoded` を除く)・値文字種外は
/// reject する。
/// 重複キーは両方保持する。空値は空文字列として受理する。
/// query (`?` 以降) は呼出層で除外し、`#` を含まない `#` 以降の fragment 全体
/// (`msf:` 含む) を渡すこと。percent-decode は行わず、値をそのまま使う。
/// `msf:` で始まる fragment の先頭要素は track-identifier として `=` の有無にかかわらず
/// 読み飛ばす。単独利用時は変数 fragment の検査用であり、予約パラメータも値文字種を
/// 満たせば受理する (変数参照と一致しないキーは置換対象にならない)。実 URI 由来の
/// fragment 解決には `resolve_catalog_variables` を使うこと。
///
/// # Errors
///
/// - 空の変数名、fragment の param-name として表現できない変数名 (`pct-encoded` を除く)、
///   値文字種外、`#` 含有: `InvalidCatalog`
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub fn parse_fragment_pairs(fragment: &str) -> Result<Vec<(String, String)>, MessageError> {
    if fragment.contains('#') {
        return Err(MessageError::InvalidCatalog(
            "invalid fragment: '#' is not allowed (pass only the part after '#')".to_string(),
        ));
    }
    let mut pairs = Vec::new();
    if fragment.is_empty() {
        return Ok(pairs);
    }
    let mut elements = fragment.split('&');
    // track-identifier は `=` を含み得るため、先頭要素を変数ペアとして解釈しない
    if fragment.starts_with("msf:") {
        let _ = elements.next();
    }
    for element in elements {
        let Some((key, value)) = element.split_once('=') else {
            continue;
        };
        // v02 は変数名の文字種を列挙しないが、fragment の param-name として表現できる
        // 文字だけを受理する。`%` は変数参照の区切りと衝突するため拒否する。
        if key.is_empty() || !key.bytes().all(is_variable_name_char) {
            return Err(MessageError::InvalidCatalog(format!(
                "invalid variable name '{key}'"
            )));
        }
        if !value.bytes().all(is_variable_value_char) {
            return Err(MessageError::InvalidCatalog(format!(
                "invalid variable value for '{key}'"
            )));
        }
        pairs.push((key.to_string(), value.to_string()));
    }
    Ok(pairs)
}

/// fragment を検証なしで key-value に分割する (resolve 内部用)
///
/// §11.1 の予約パラメータ等、変数以外の対を含み得るため文字種検証は行わない。
/// `msf:` で始まる fragment の先頭要素は track-identifier として `=` の有無にかかわらず
/// 読み飛ばす。それ以外の `=` を含まない要素は無視する。変数参照と一致しない key は
/// 置換対象にならない。
/// 値文字種は置換時に検証する。
fn split_fragment_pairs_unchecked(fragment: &str) -> Vec<(String, String)> {
    let mut elements = fragment.split('&');
    // track-identifier は `=` を含み得るため、先頭要素を変数ペアとして解釈しない
    if fragment.starts_with("msf:") {
        let _ = elements.next();
    }
    elements
        .filter_map(|element| element.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// catalog JSON の変数参照 (`%name%`) を解決する
///
/// draft-ietf-moq-msf-02 §5.4 (Variable Substitution) に準拠する。
/// 置換は decode 前の生 JSON に対して行う。未定義変数の参照は保持する (§5.4.2 に
/// 未定義時の規定がないため)。`MsfCatalogDocument::encode` / `decode` 単体でも
/// 同じ規則で `%` を検証する (`validate_catalog_field_values`)。閉じない `%`・空名・
/// fragment の param-name として表現できない名前 (`pct-encoded` を除く)・リテラル `%` は
/// reject する。名前は `pchar` に `=` を含むが、fragment の key は最初の `=` で分割される
/// ため key に `=` を含む参照は一致せず、未定義参照として保持される。呼出層が URI から `#` 以降全体
/// (`msf:` 含む) を渡すこと。`msf:` で始まる fragment の先頭要素は track-identifier と
/// して `=` の有無にかかわらず無視する。それ以外の fragment では `=` を含まない要素を
/// 無視する。
/// fragment 内の予約パラメータ等 (変数以外) は無視し、参照された値のみ文字種検証する。
/// 重複キーは先勝ちで解決する。
///
/// 置換は JSON の文字列リテラルの内側だけで行う。オブジェクトのキー (member name) や
/// 文字列の外に現れた `%` は catalog field value ではないため拒否し、JSON エスケープの
/// `\u0025` もリテラル `%` として拒否する (§5.4.1 の MUST)。`%` は ASCII のため subslice が
/// 文字境界を割ることはない。percent-decode は行わず、値をそのまま使う。
///
/// # Errors
///
/// - JSON 非 UTF-8 ・`#` 含有・不正な変数参照・不正な置換値: `InvalidCatalog`
///   (変数参照エラーは位置付き。不正参照の開始バイト位置を含む)
/// - 置換後の出力が上限 (16 MiB) を超えた: `InvalidCatalog`
///
/// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
pub fn resolve_catalog_variables(json: &[u8], fragment: &str) -> Result<Vec<u8>, MessageError> {
    let text = core::str::from_utf8(json)
        .map_err(|_| MessageError::InvalidCatalog("catalog is not valid UTF-8".to_string()))?;
    if fragment.contains('#') {
        return Err(MessageError::InvalidCatalog(
            "invalid fragment: '#' is not allowed (pass only the part after '#')".to_string(),
        ));
    }
    let pairs = split_fragment_pairs_unchecked(fragment);
    scan_catalog_field_values(text, &pairs)
}

/// catalog JSON の field value に現れる `%` を検証する
///
/// draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): "The percent character (%) MUST NOT
/// appear in catalog field values except as part of a variable reference. Literal percent
/// characters are not permitted." `encode` / `decode` 単体でもこの MUST を適用する。
fn validate_catalog_field_values(text: &str) -> Result<(), MessageError> {
    scan_catalog_field_values(text, &[])?;
    Ok(())
}

/// catalog JSON の field value を走査し、必要なら変数参照 (`%name%`) を置換する
///
/// draft-ietf-moq-msf-02 §5.4 (Variable Substitution) に準拠する。`pairs` が空のときは
/// 検証だけを行う (置換は起きず、入力と同じ JSON を返す)。
/// 置換は JSON の文字列リテラルの内側だけで行う。オブジェクトのキー (member name) や
/// 文字列の外に現れた `%` は catalog field value ではないため拒否し、JSON エスケープの
/// `\u0025` もリテラル `%` として拒否する (§5.4.1 の MUST)。`%` は ASCII のため subslice が
/// 文字境界を割ることはない。percent-decode は行わず、値をそのまま使う。
fn scan_catalog_field_values(
    text: &str,
    pairs: &[(String, String)],
) -> Result<Vec<u8>, MessageError> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0;
    // JSON 文字列の内側だけを置換するための状態
    let mut in_string = false;
    // 現在の文字列が変数参照を含むか (オブジェクトのキーに現れた参照を拒否するため)
    let mut string_has_reference = false;

    while pos < bytes.len() {
        let byte = bytes[pos];

        if !in_string {
            if byte == b'"' {
                in_string = true;
                string_has_reference = false;
                append_resolved_catalog(&mut out, &[byte])?;
                pos += 1;
                continue;
            }
            // §5.4.1: 変数は catalog field value の中にだけ現れる。文字列の外の `%` は
            // フィールド値ではないため拒否する (置換すると JSON の構造を作り変えられる)。
            if byte == b'%' {
                return Err(MessageError::InvalidCatalog(format!(
                    "percent character outside a catalog field value at byte {pos}"
                )));
            }
            append_resolved_catalog(&mut out, &[byte])?;
            pos += 1;
            continue;
        }

        match byte {
            b'"' => {
                // 文字列の終端。直後の非空白文字が ':' ならオブジェクトのキーである。
                // キーは catalog field value ではないため、変数参照を含むキーを拒否する。
                let mut look = pos + 1;
                while look < bytes.len() && matches!(bytes[look], b' ' | b'\t' | b'\r' | b'\n') {
                    look += 1;
                }
                if look < bytes.len() && bytes[look] == b':' && string_has_reference {
                    return Err(MessageError::InvalidCatalog(
                        "variable reference MUST NOT appear in an object member name".to_string(),
                    ));
                }
                in_string = false;
                append_resolved_catalog(&mut out, &[byte])?;
                pos += 1;
            }
            b'\\' => {
                // JSON のエスケープを 1 つ読み飛ばす。`\u0025` は JSON 上の `%` であり、
                // 生の `%` を走査する本実装では変数参照として扱えない。リテラル `%` は
                // §5.4.1 で禁止されているため、この形は受理しない。
                if pos + 5 < bytes.len()
                    && bytes[pos + 1] == b'u'
                    && bytes[pos + 2] == b'0'
                    && bytes[pos + 3] == b'0'
                    && bytes[pos + 4] == b'2'
                    && bytes[pos + 5] == b'5'
                {
                    return Err(MessageError::InvalidCatalog(format!(
                        "escaped percent ('\\u0025') is not a variable reference at byte {pos}"
                    )));
                }
                append_resolved_catalog(&mut out, &[byte])?;
                pos += 1;
                if pos < bytes.len() {
                    // `\uXXXX` の残りはそのままコピーしてよい (引用符や `%` を含まない)。
                    append_resolved_catalog(&mut out, &[bytes[pos]])?;
                    pos += 1;
                }
            }
            b'%' => {
                // 同じ JSON 文字列の内側で閉じる `%` を探す。文字列をまたぐ参照は不正。
                let mut search = pos + 1;
                while search < bytes.len() {
                    match bytes[search] {
                        b'%' => break,
                        b'"' => {
                            return Err(MessageError::InvalidCatalog(format!(
                                "unclosed variable reference at byte {pos}"
                            )));
                        }
                        // エスケープされた文字は `%` や `"` ではない
                        b'\\' => search += 1,
                        _ => {}
                    }
                    search += 1;
                }
                if search >= bytes.len() {
                    return Err(MessageError::InvalidCatalog(format!(
                        "unclosed variable reference at byte {pos}"
                    )));
                }
                let name = &bytes[pos + 1..search];
                if name.is_empty() || !name.iter().all(|&b| is_variable_name_char(b)) {
                    return Err(MessageError::InvalidCatalog(format!(
                        "invalid variable reference at byte {pos}"
                    )));
                }
                let name_str = core::str::from_utf8(name).map_err(|_| {
                    // `%` 区切りのため到達不能のはずだが防御的に残す
                    MessageError::InvalidCatalog(format!(
                        "invalid variable reference at byte {pos}"
                    ))
                })?;
                string_has_reference = true;
                match pairs.iter().find(|(key, _)| key == name_str) {
                    Some((_, value)) => {
                        // 置換時に値文字種を検証する (予約パラメータ等は参照されなければ不問)
                        if !value.bytes().all(is_variable_value_char) {
                            return Err(MessageError::InvalidCatalog(format!(
                                "invalid variable value for '{name_str}'"
                            )));
                        }
                        append_resolved_catalog(&mut out, value.as_bytes())?;
                    }
                    // 未定義変数は保持する (§5.4.2 に未定義時の規定がないため)
                    None => {
                        append_resolved_catalog(&mut out, b"%")?;
                        append_resolved_catalog(&mut out, name)?;
                        append_resolved_catalog(&mut out, b"%")?;
                    }
                }
                pos = search + 1;
            }
            _ => {
                append_resolved_catalog(&mut out, &[byte])?;
                pos += 1;
            }
        }
    }

    if in_string {
        return Err(MessageError::InvalidCatalog(
            "catalog JSON has an unterminated string".to_string(),
        ));
    }
    Ok(out)
}

/// 変数置換後の catalog に 1 断片を追加し、展開後サイズの上限を超えたら拒否する
///
/// fragment の値は URL 長の制約内でも、同じ変数を多数参照する catalog で出力を大きく
/// 増幅できる。展開後サイズと同じ上限を置換後の出力にも適用し、ネットワーク由来の
/// catalog でメモリを消費し続けないようにする。
fn append_resolved_catalog(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), MessageError> {
    if out.len().saturating_add(bytes.len()) > MAX_DECOMPRESSED_BYTES {
        return Err(MessageError::InvalidCatalog(format!(
            "resolved catalog exceeds {MAX_DECOMPRESSED_BYTES} byte limit"
        )));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

// ─── MOQLOG / MOQMETRICS payload の共通バイナリヘルパ ─────────────────────────
//
// draft-jennings-moq-log-04 §5.3 (Log Record) / draft-jennings-moq-metrics-03 §5.3
// (Catalog Track) / §5.4 (Groups and Objects) は vi64 と length-prefixed バイト列で
// payload を構成する。両モジュールで同じ読み書きを行うため、ここに集約する。

/// バイナリ payload の `pos` から vi64 フィールドを 1 つ読み進める
///
/// 途中で終わる入力は [`MessageError::InvalidMsfPayload`] にする。MSF payload の
/// 復号失敗はアプリケーション層のエラーであり、MOQT のデータプレーンエラー
/// ([`MessageError::UnexpectedEof`]) と混同しないよう写像する。
pub(crate) fn decode_payload_varint(buf: &[u8], pos: &mut usize) -> Result<u64, MessageError> {
    let Some(rest) = buf.get(*pos..) else {
        return Err(MessageError::InvalidMsfPayload(
            "payload is truncated at a varint field".to_string(),
        ));
    };
    let (value, consumed) = crate::varint::decode(rest).map_err(|_| {
        MessageError::InvalidMsfPayload("payload is truncated at a varint field".to_string())
    })?;
    *pos += consumed;
    Ok(value)
}

/// `pos` から vi64 の長さフィールドと、その長さ分のバイト列を読み進める
///
/// 長さが残りバイトを超える入力と、読み出し位置がバッファ外になる入力は
/// [`MessageError::InvalidMsfPayload`] にする。
pub(crate) fn decode_length_prefixed_bytes<'a>(
    buf: &'a [u8],
    pos: &mut usize,
) -> Result<&'a [u8], MessageError> {
    let len = decode_payload_varint(buf, pos)?;
    let Some(rest) = buf.get(*pos..) else {
        return Err(MessageError::InvalidMsfPayload(
            "payload is truncated at a length-prefixed field".to_string(),
        ));
    };
    let len = crate::varint::checked_len(len, rest.len()).map_err(|_| {
        MessageError::InvalidMsfPayload("length exceeds the remaining payload".to_string())
    })?;
    let bytes = &rest[..len];
    *pos += len;
    Ok(bytes)
}

/// バイト列を vi64 の長さフィールド付きで `buf` に追記する
pub(crate) fn encode_length_prefixed_bytes(bytes: &[u8], buf: &mut Vec<u8>) {
    crate::varint::encode(bytes.len() as u64, buf);
    buf.extend_from_slice(bytes);
}

/// length-prefixed の ASCII 文字列フィールドを読み出す
///
/// MOQLOG / MOQMETRICS の Log Record と Metrics payload で共有する。
pub(crate) fn decode_ascii_field(
    buf: &[u8],
    pos: &mut usize,
    field: &'static str,
) -> Result<String, MessageError> {
    let bytes = decode_length_prefixed_bytes(buf, pos)?;
    if !bytes.is_ascii() {
        return Err(MessageError::InvalidMsfPayload(format!(
            "{field} MUST be an ASCII string"
        )));
    }
    core::str::from_utf8(bytes)
        .map(|text| text.to_string())
        .map_err(|_| MessageError::InvalidMsfPayload(format!("{field} MUST be an ASCII string")))
}

/// length-prefixed の UTF-8 文字列フィールドを読み出す
///
/// MOQLOG / MOQMETRICS の Log Record と Metrics payload で共有する。
pub(crate) fn decode_utf8_field(
    buf: &[u8],
    pos: &mut usize,
    field: &'static str,
) -> Result<String, MessageError> {
    let bytes = decode_length_prefixed_bytes(buf, pos)?;
    core::str::from_utf8(bytes)
        .map(|text| text.to_string())
        .map_err(|_| MessageError::InvalidMsfPayload(format!("{field} MUST be valid UTF-8")))
}

/// 長さの上限を設けて length-prefixed の UTF-8 文字列フィールドを読み出す
///
/// `String` へ複製する前に長さを判定し、上限を超える入力で管理領域を含む保持量が
/// 増えないようにする。UTF-8 の検証は上限判定の後で行う (長すぎる入力は複製せずに拒否する)。
pub(crate) fn decode_utf8_field_limited(
    buf: &[u8],
    pos: &mut usize,
    field: &'static str,
    max_bytes: usize,
) -> Result<String, MessageError> {
    let bytes = decode_length_prefixed_bytes(buf, pos)?;
    if bytes.len() > max_bytes {
        return Err(MessageError::InvalidMsfPayload(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    core::str::from_utf8(bytes)
        .map(|text| text.to_string())
        .map_err(|_| MessageError::InvalidMsfPayload(format!("{field} MUST be valid UTF-8")))
}
