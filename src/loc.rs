//! Low Overhead Media Container (LOC) プロパティ
//!
//! draft-ietf-moq-loc-05 に基づく実装。
//! 本仕様は draft 由来であり、将来の改訂で変更される可能性がある。
//!
//! LOC Properties は Public と Private に分類される (draft-ietf-moq-loc-05 §2.2):
//!   - LOC Public Properties: MOQ Object Properties に含まれ、リレーから参照可能
//!   - LOC Private Properties: MOQ Object Payload に含まれ、E2E 暗号化で保護可能
//!
//! エンコード形式は draft-ietf-moq-transport-23 §11.1.2 (Object Properties) および draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) に従う。
//!
//! 本モジュールは Public/Private の区別なくプロパティの encode/decode を提供する。
//! Public/Private の配置はアプリケーション層の責務である。
//!
//! # 多重可否
//!
//! draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) は、Property の定義が
//! 複数を許す場合を除いて Track / Object に 1 インスタンスだけ載せてよいと定め、許される数より
//! 多く受信したエンドポイントに Track を malformed とすることを MUST とする (§12.1
//! (Malformed Tracks) 条件 9)。LOC Properties の各定義 (draft-ietf-moq-loc-05 §2.3) にも
//! 複数を許す規則は無いため、この実装が意味を理解する既知 ID は単一に限られる。未知 ID は
//! §8.4 の "MUST allow multiple instances of the Property" と §16.8 (Properties) の
//! "Endpoints MUST ignore unknown Property types" に従って複数インスタンスを保持する。多重
//! 可否の表は `crate::property_scope` に集約する。
//!
//! # IMMUTABLE_PROPERTIES の内側探索
//!
//! draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) は、relay から見える不変の LOC
//! Properties を IMMUTABLE_PROPERTIES (0x0B) として符号化することを SHOULD とする。
//! draft-ietf-moq-transport-23 §10.7 (Immutable Properties) は、値の取得時に mutable
//! プロパティ列と IMMUTABLE_PROPERTIES の内側の両方を探索することを MUST とする。
//! [`LocProperties::video_object`] / [`LocProperties::audio_object`] は、TIMESCALE /
//! VIDEO_CONFIG / AUDIO_CONFIG をこの内側に置き、Object ごとに変わる TIMESTAMP /
//! VIDEO_FRAME_MARKING は最上位に置く。
//! # CODEC_STRING (0x11) の検証
//!
//! draft-ietf-moq-loc-05 §2.3.1.3 (Codec String) の CODEC_STRING は UTF-8 文字列であり、
//! draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、受信側が Type を理解する
//! 場合に Value が定義された serialization と一致しなければ MALFORMED_KEY_VALUE で
//! セッションを閉じることを MUST とする。[`LocProperties::encode`] は最上位と
//! IMMUTABLE_PROPERTIES の内側の 0x11 を検証し、内側が解析できない入力は拒否する。
//! [`LocProperties::decode`] は最上位と IMMUTABLE_PROPERTIES の内側の両方を検証する。
//! 内側の構造破損・既知プロパティの値域違反も decode で拒否する。
//! [`LocProperties::codec_string`] は欠落と不正 UTF-8 を区別して返す。
//!
//! [`LocProperties::find_varint`] / [`LocProperties::find_bytes`] と既知プロパティの
//! accessor は最上位リストを優先し、無ければ IMMUTABLE_PROPERTIES の内側を探索する。
//! [`LocProperties::iter`] は最上位リストだけを返す。

pub mod video_payload;

/// OpusHead の構築とパース (RFC 7845 §5.1)
pub mod audio_config;

use crate::object_properties::ObjectPropertyValue;
use crate::property::validate_codec_string_utf8;
use crate::track_properties::PROP_IMMUTABLE_PROPERTIES;
use crate::{error::MessageError, varint};
use alloc::vec::Vec;

/// 単一に限られる既知プロパティが複数現れたときの説明
///
/// 受信時の `MalformedTrack` とローカル入力検証時の `ProtocolViolation` が同じ理由を
/// 指すように 1 箇所に置く (どちらも `MessageError` の `&'static str` である)。
const DUPLICATE_LOC_PROPERTY: &str = "duplicate LOC property ID";

/// Audio Level の最大値 (下位 8 bit = 0-255)
///
/// draft-ietf-moq-loc-05 §2.3.3.2: `least significant 8 bits of a vi64`
/// draft の `Value: vi64 (1-2 bytes to encode values 0x00-0xFF)` と整合する。
const AUDIO_LEVEL_MAX: u64 = 255;

/// 既知プロパティの値域を検証する
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure):
/// 受信側が既知 Type の Value が定義された serialization と一致しない場合、
/// MALFORMED_KEY_VALUE でセッションを閉じなければならない (MUST)。
///
/// 送信側も不正な値を送出しないよう同じ検証を行う。
fn validate_known_property(prop_id: u64, value: u64) -> Result<(), MessageError> {
    match prop_id {
        PROP_AUDIO_LEVEL if value > AUDIO_LEVEL_MAX => Err(MessageError::MalformedKeyValue(
            "Audio Level value exceeds 8-bit range (draft-ietf-moq-loc-05 §2.3.3.2)",
        )),
        _ => Ok(()),
    }
}

/// 既知プロパティのバイト列長を検証する
///
/// draft-ietf-moq-loc-05 §2.3.2.2: Video Frame Marking の `Length: Varies (1-4 bytes)`。
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure):
/// 受信側が既知 Type の Length が定義された serialization と一致しない場合、
/// MALFORMED_KEY_VALUE でセッションを閉じなければならない (MUST)。
///
/// `len` は宣言長 (encode 時は `Bytes` の実長、decode 時は length フィールドの値) であり、
/// 汎用長さ検査 (65535 超過) の直後、decode では切り詰め検査より前に呼ぶ。
fn validate_known_property_len(prop_id: u64, len: u64) -> Result<(), MessageError> {
    match prop_id {
        PROP_VIDEO_FRAME_MARKING if !(1..=4).contains(&len) => {
            Err(MessageError::MalformedKeyValue(
                "Video Frame Marking length must be 1-4 bytes (draft-ietf-moq-loc-05 §2.3.2.2)",
            ))
        }
        _ => Ok(()),
    }
}

/// 借用走査した LOC プロパティ列に含まれる CODEC_STRING (0x11) を検証する
///
/// [`LocProperties::decode`] が最上位リストを走査した結果と、encode / decode が
/// IMMUTABLE_PROPERTIES (0x0B) の内側を走査した結果の両方に使う。最上位リストの encode は
/// 所有権を持つ [`LocProperty`] を直接見るため、この関数を経由しない。
fn validate_codec_strings(properties: &[LocPropertyRef<'_>]) -> Result<(), MessageError> {
    for property in properties {
        if property.prop_id == PROP_CODEC_STRING
            && let LocPropertyValueRef::Bytes(bytes) = property.value
        {
            validate_codec_string_utf8(bytes)?;
        }
    }
    Ok(())
}

/// Object Properties に含まれる LOC 既知プロパティの値域を検証する
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、受信側が Type を
/// 理解する場合に Value が定義された serialization と一致しなければ MALFORMED_KEY_VALUE で
/// セッションを閉じることを MUST とする。LOC の Audio Level / Video Frame Marking も
/// この規則の対象である (draft-ietf-moq-loc-05 §2.3.3.2 / §2.3.2.2)。
///
/// mutable リストと IMMUTABLE_PROPERTIES (0x0B) の内側の両方を調べる
/// (draft-ietf-moq-transport-23 §10.7 (Immutable Properties))。
pub(crate) fn validate_object_loc_properties(
    properties: &crate::object_properties::ObjectProperties,
) -> Result<(), MessageError> {
    for property in properties.as_slice().iter() {
        match property.prop_type {
            PROP_AUDIO_LEVEL => {
                let ObjectPropertyValue::VarInt(value) = &property.value else {
                    return Err(MessageError::MalformedKeyValue(
                        "Audio Level must be a varint",
                    ));
                };
                validate_known_property(PROP_AUDIO_LEVEL, *value)?;
            }
            PROP_VIDEO_FRAME_MARKING => {
                let ObjectPropertyValue::Bytes(bytes) = &property.value else {
                    return Err(MessageError::MalformedKeyValue(
                        "Video Frame Marking must be a byte string",
                    ));
                };
                // FIELD_LENGTH_EXCEEDED は他の分類より優先する (§12.2)
                if bytes.len() > 65535 {
                    return Err(MessageError::FieldLengthExceeded(
                        "object property value length exceeds 65535",
                    ));
                }
                validate_known_property_len(PROP_VIDEO_FRAME_MARKING, bytes.len() as u64)?;
            }
            PROP_CODEC_STRING => {
                if let ObjectPropertyValue::Bytes(bytes) = &property.value {
                    if bytes.len() > 65535 {
                        return Err(MessageError::FieldLengthExceeded(
                            "object property value length exceeds 65535",
                        ));
                    }
                    validate_codec_string_utf8(bytes)?;
                }
            }
            PROP_IMMUTABLE_PROPERTIES => {
                if let ObjectPropertyValue::Bytes(bytes) = &property.value {
                    let inner = walk_kv_pairs(bytes, false)?;
                    validate_codec_strings(&inner)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Timestamp プロパティ ID (偶数 → varint 値)
///
/// draft-ietf-moq-loc-05 §2.3.1.1 (ID=0x10, Value: vi64 1-9 bytes)
/// IANA 登録済み (§6.1: MOQ Properties Registry, Type=0x10, Scope=Object)
///
/// エンコードされたメディアフレームのタイムスタンプを vi64 で表現する。
/// Timescale プロパティ (§2.3.1.2) が存在しない場合は
/// Unix エポック以降のマイクロ秒単位の壁時計時刻として解釈される。
/// Timescale プロパティが存在する場合は、Timescale で定義された単位のメディア時刻として解釈される。
///
/// 値域は u64 全域 (vi64 1-9 bytes) のため上限検証は不要。
pub const PROP_TIMESTAMP: u64 = 0x10;

/// Timescale プロパティ ID (偶数 → varint 値)
///
/// draft-ietf-moq-loc-05 §2.3.1.2 (ID=0x08, Value: vi64 1-9 bytes)
/// IANA 登録済み (§6.1: MOQ Properties Registry, Type=0x08, Scope=Track, Object)
///
/// Timestamp プロパティの単位を「1 秒あたりの Timestamp ユニット数」で定義する。
/// 一般的な値:
///   - 1000000: マイクロ秒 (デフォルトと同等)
///   - 48000: 48kHz オーディオのサンプルレート
///   - 90000: ビデオの 90kHz クロックレート
///
/// このプロパティが存在する場合、Timestamp はメディア時刻を表す。
/// エポック (基準点) はアプリケーション定義である。
/// このプロパティが存在しない場合、Timestamp は Unix エポック以降のマイクロ秒にデフォルトする。
pub const PROP_TIMESCALE: u64 = 0x08;

/// Codec String プロパティ ID (奇数 → バイト列)
///
/// draft-ietf-moq-loc-05 §2.3.1.3 (ID=0x11, Length: Varies, Value: Varies)
/// IANA 登録済み (§6.1: MOQ Properties Registry Table 1, Type=0x11,
/// Name=CODEC_STRING, Scope=Track, Object)
///
/// WebCodecs Codec Registry が定義する codec 値の UTF-8 文字列であり、WebCodecs の
/// AudioDecoderConfig / VideoDecoderConfig の codec プロパティ (UTF-16) に対応する。
/// 映像専用ではなく、音声と映像のどちらの Track / Object にも載り得る。
/// 長さは共通 KVP の Length フィールドに UTF-8 のバイト数を入れ、独自の内側 length は
/// 追加しない (§8.3 (Key-Value-Pair Structure) の奇数 Type の表現)。
///
/// 値の検証と Property Type は Track 側と共有するため `crate::property` に置いている
/// (Scope が Track と Object の両方であり、transport 側でも同じ値を扱うため)。
///
/// この定義は draft 由来であり、将来の draft 改版で ID、名前、値の扱いが変わる可能性がある。
pub const PROP_CODEC_STRING: u64 = crate::property::CODEC_STRING_TYPE;

/// Video Frame Marking プロパティ ID (奇数 → バイト列)
///
/// draft-ietf-moq-loc-05 §2.3.2.2 (ID=0x09, Length: Varies (1-4 bytes))
/// IANA 登録済み (§6.1: MOQ Properties Registry, Type=0x09, Scope=Object)
///
/// RFC 9626 で定義されるビデオフレームのフラグ。
/// 独立フレーム、破棄可能フレーム、ベースレイヤ同期ポイント、
/// テンポラル/スペーシャルレイヤ識別子を長さプレフィックス付きバイト列としてエンコードする。
pub const PROP_VIDEO_FRAME_MARKING: u64 = 0x09;

/// Audio Level プロパティ ID (偶数 → varint 値)
///
/// draft-ietf-moq-loc-05 §2.3.3.2 (ID=0x0C, Value: vi64 1-2 bytes, 0x00-0xFF)
/// IANA 登録済み (§6.1: MOQ Properties Registry, Type=0x0C, Scope=Object)
///
/// RFC 6464 で定義される音声レベルと音声アクティビティ。
/// vi64 の下位 8 bit にエンコードする。
pub const PROP_AUDIO_LEVEL: u64 = 0x0C;

/// Video Config プロパティ ID (奇数 → バイト列)
///
/// draft-ietf-moq-loc-05 §2.3.2.1 (ID=0x0D, Length: Varies)
/// IANA 登録済み (§6.1: MOQ Properties Registry, Type=0x0D, Scope=Track, Object)
///
/// ビデオコーデック設定 ("extradata")。
/// 対応するコーデック仕様で定義され、WebCodecs の
/// VideoDecoderConfig description プロパティにマップされる。
pub const PROP_VIDEO_CONFIG: u64 = 0x0D;

/// Audio Config プロパティ ID (奇数 → バイト列)
///
/// draft-ietf-moq-loc-05 §2.3.3.1 (ID=0x0F, Length: Varies)
/// IANA 登録済み (§6.1: MOQ Properties Registry, Type=0x0F, Scope=Track, Object)
///
/// 音声コーデックの configuration bytes。
/// WebCodecs の AudioDecoderConfig description プロパティに対応する。
pub const PROP_AUDIO_CONFIG: u64 = 0x0F;

/// LOC プロパティの値
///
/// draft-ietf-moq-loc-05 §2.3
/// プロパティ ID の偶奇で値の型が決まる:
///   - 偶数 ID: varint 値 (VarInt)
///   - 奇数 ID: 長さプレフィックス付きバイト列 (Bytes)
#[derive(Debug, Clone, PartialEq)]
pub enum LocPropertyValue {
    /// 偶数 ID のプロパティ値 (varint)
    VarInt(u64),
    /// 奇数 ID のプロパティ値 (バイト列, 最大 65535 バイト)
    Bytes(Vec<u8>),
}

/// LOC プロパティエントリ
///
/// draft-ietf-moq-loc-05 §2.3
/// 1 つのプロパティは ID と値のペアで構成される。
#[derive(Debug, Clone, PartialEq)]
pub struct LocProperty {
    /// プロパティ ID (draft-ietf-moq-loc-05 §2.3)
    pub prop_id: u64,
    /// プロパティ値 (draft-ietf-moq-loc-05 §2.3)
    pub value: LocPropertyValue,
}

/// LOC プロパティのコレクション
///
/// draft-ietf-moq-loc-05 §2.3
/// `encode()` / `decode()` は Properties Length を含む完全なブロックを扱う。
///
/// ワイヤーフォーマット:
///   Properties Length (varint) | Key-Value-Pairs...
///
/// エンコード時は prop_id の昇順にソートし、delta encoding で ID を圧縮する。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LocProperties(Vec<LocProperty>);

impl LocProperties {
    /// 空のコレクションを作成する
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// プロパティを追加する
    pub fn push(&mut self, prop: LocProperty) {
        self.0.push(prop);
    }

    /// 最上位 (mutable) リストが空かどうかを返す
    ///
    /// IMMUTABLE_PROPERTIES (0x0B) の内側は対象にしない ([`LocProperties::len`] と同じ範囲)。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 最上位 (mutable) リストのプロパティ数を返す
    ///
    /// IMMUTABLE_PROPERTIES (0x0B) の内側のプロパティは数えない。IMMUTABLE_PROPERTIES 自体は
    /// 最上位の 1 エントリとして数えるため、[`LocProperties::video_object`] /
    /// [`LocProperties::audio_object`] が作る値は内側のプロパティを除いた件数になる。
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 最上位 (mutable) リストのプロパティエントリのイテレータを返す
    ///
    /// IMMUTABLE_PROPERTIES (0x0B) の内側は列挙しない。IMMUTABLE_PROPERTIES 自体は最上位の
    /// 1 エントリとして列挙する。内側の値が必要な場合は
    /// [`LocProperties::find_varint`] / [`LocProperties::find_bytes`] または既知プロパティの
    /// accessor を使う (draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の
    /// "MUST search both")。
    pub fn iter(&self) -> impl Iterator<Item = &LocProperty> {
        self.0.iter()
    }

    /// LOC プロパティブロック全体をエンコードする
    ///
    /// prop_id の昇順にソートして delta encoding でエンコードする。
    /// 空のコレクションは Properties Length = 0 としてエンコードする。
    /// 未知 ID は複数インスタンスを保持したまま書き出す (draft-ietf-moq-transport-23 §8.4
    /// (Track and Object Properties) の "MUST allow multiple instances of the Property")。
    /// 同一 ID の並び順はソートが安定であるため入力順を保つ。
    ///
    /// IMMUTABLE_PROPERTIES (0x0B) の値はバイト列としてそのまま書き出す (再エンコードは
    /// しない)。ただしローカル入力の検証として、内側の KVP 列の構造・値域・重複と、
    /// CODEC_STRING (0x11) の UTF-8 を検証し、失敗時はエラーを返す。内側が解析できない
    /// 場合 (構造破損・入れ子の 0x0B など) は malformed な直列化を生成しない。
    /// [`LocProperties::decode`] も同じ規則で内側を検証する。
    ///
    /// # Errors
    ///
    /// - 偶数 ID に `Bytes` 値: `ProtocolViolation`
    /// - 奇数 ID に `VarInt` 値: `ProtocolViolation`
    /// - 単一に限られる既知 ID の重複: `ProtocolViolation`
    ///   (ローカル入力の検証であり、受信 Track の malformed 判定とは別。最上位リスト内と
    ///   IMMUTABLE_PROPERTIES の内側をそれぞれ検査し、両リストをまたぐ重複は検出しない)
    /// - バイト列が 65535 バイトを超える: `FieldLengthExceeded`
    ///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の値長上限 2^16-1)
    /// - 既知プロパティの値域違反 (Audio Level が 255 超過): `MalformedKeyValue`
    /// - Video Frame Marking の長さが 1-4 バイトでない: `MalformedKeyValue`
    /// - CODEC_STRING (0x11) の値が不正な UTF-8: `MalformedKeyValue`
    ///   (最上位と IMMUTABLE_PROPERTIES の内側)
    /// - IMMUTABLE_PROPERTIES の内側 KVP が不正: `ProtocolViolation`
    ///   (内側の `MalformedKeyValue` / `MalformedTrack` をローカル入力の検証として写す。
    ///   内側の構造・値域の検証を通った後に CODEC_STRING の UTF-8 だけが不正な場合は
    ///   `MalformedKeyValue` のまま返す。他の検証で先に失敗した場合はそのエラーが優先する)
    /// - IMMUTABLE_PROPERTIES の内側の varint が途中終端、または宣言長が残りバイトを
    ///   超える: `UnexpectedEof` (渡された直列化の切り詰めであり、内側の走査エラーを
    ///   透過する)
    /// - IMMUTABLE_PROPERTIES の内側の宣言長が 65535 バイトを超える:
    ///   `FieldLengthExceeded` / delta-key のオーバーフロー: `DeltaEncodingOverflow`
    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        // draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header):
        // "Objects with no properties or non-Normal status set Properties Length to 0."
        if self.0.is_empty() {
            let mut buf = Vec::new();
            varint::encode(0, &mut buf);
            return Ok(buf);
        }

        // prop_id の昇順にソート (delta encoding のため差分が常に正)
        let mut sorted = self.0.clone();
        sorted.sort_by_key(|p| p.prop_id);

        // 単一に限られる既知プロパティの重複を検出する (draft-ietf-moq-transport-23 §8.4
        // (Track and Object Properties) / §12.1 (Malformed Tracks) 条件 9)。未知 ID は
        // 複数インスタンスを許す。encode はローカル入力の検証であるため ProtocolViolation で
        // 拒否する。
        if crate::property_scope::has_duplicate_single_property(sorted.iter().map(|p| p.prop_id)) {
            return Err(MessageError::ProtocolViolation(DUPLICATE_LOC_PROPERTY));
        }

        let mut inner = Vec::new();
        let mut prev_id: u64 = 0;

        for prop in &sorted {
            crate::kvp::encode_delta_key(prev_id, prop.prop_id, &mut inner);
            prev_id = prop.prop_id;

            match &prop.value {
                LocPropertyValue::VarInt(v) => {
                    if prop.prop_id % 2 != 0 {
                        return Err(MessageError::ProtocolViolation(
                            "odd property ID requires Bytes value",
                        ));
                    }
                    validate_known_property(prop.prop_id, *v)?;
                    varint::encode(*v, &mut inner);
                }
                LocPropertyValue::Bytes(b) => {
                    if prop.prop_id % 2 == 0 {
                        return Err(MessageError::ProtocolViolation(
                            "even property ID requires VarInt value",
                        ));
                    }
                    if b.len() > 65535 {
                        return Err(MessageError::FieldLengthExceeded(
                            "LOC property value length exceeds 65535",
                        ));
                    }
                    validate_known_property_len(prop.prop_id, b.len() as u64)?;
                    if prop.prop_id == PROP_CODEC_STRING {
                        // draft-ietf-moq-loc-05 §2.3.1.3 (Codec String) の値を UTF-8 として
                        // 検証する。不正な UTF-8 は §8.3 (Key-Value-Pair Structure) の
                        // MALFORMED_KEY_VALUE に対応する。
                        validate_codec_string_utf8(b)?;
                    }
                    if prop.prop_id == PROP_IMMUTABLE_PROPERTIES {
                        // draft-ietf-moq-transport-23 §10.7 (Immutable Properties): 0x0B の
                        // 内側は Key-Value-Pair 列であり、Property は mutable リストと内側の
                        // どちらに置いてもよい。ローカル入力の encode では、内側 KVP の構造と
                        // 値域を検証し、malformed な直列化を生成しない。
                        let inner_properties = match walk_kv_pairs(b, false) {
                            Ok(inner_properties) => inner_properties,
                            Err(err) => {
                                return Err(match err {
                                    MessageError::MalformedKeyValue(_) => {
                                        MessageError::ProtocolViolation(
                                            "immutable properties inner KVP is malformed",
                                        )
                                    }
                                    // 内側の重複は受信 Track の malformed 判定
                                    // (draft-ietf-moq-transport-23 §12.1 (Malformed Tracks)
                                    // 条件 9) の分類であり、ローカル入力の encode では
                                    // ProtocolViolation に写す。
                                    MessageError::MalformedTrack(_) => {
                                        MessageError::ProtocolViolation(
                                            "immutable properties inner KVP contains duplicate single-instance property",
                                        )
                                    }
                                    other => other,
                                });
                            }
                        };
                        // CODEC_STRING (0x11) の UTF-8 は値の書式違反であるため、
                        // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の
                        // MALFORMED_KEY_VALUE に対応する MalformedKeyValue のまま返す。
                        validate_codec_strings(&inner_properties)?;
                    }
                    varint::encode(b.len() as u64, &mut inner);
                    inner.extend_from_slice(b);
                }
            }
        }

        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        Ok(buf)
    }

    /// バッファ先頭から LOC プロパティブロックをデコードし `(properties, 消費バイト数)` を返す
    ///
    /// フォーマット: `Properties Length (varint) | Key-Value-Pairs...`
    ///
    /// 未知 ID の複数インスタンスは正当として保持する (draft-ietf-moq-transport-23 §8.4
    /// (Track and Object Properties) の "MUST allow multiple instances of the Property")。
    ///
    /// 最上位リストと IMMUTABLE_PROPERTIES (0x0B) の内側を、共通の KVP パーサーで検証する。
    /// 内側の構造破損、入れ子の 0x0B、単一 ID の重複、Audio Level の値域違反、Video Frame
    /// Marking の長さ違反は、この関数のエラーとして返す。CODEC_STRING (0x11) の UTF-8 も
    /// 最上位と内側の両方で検証する (draft-ietf-moq-loc-05 §2.3.1.3 (Codec String) /
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))。
    ///
    /// `ObjectProperties::decode` も `validate_object_loc_properties` で同じ値域規則を
    /// 適用するため、Session の受信経路でも MALFORMED_KEY_VALUE として通知される。
    ///
    /// # Errors
    ///
    /// - delta-key のオーバーフロー: `DeltaEncodingOverflow`
    ///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の
    ///   DELTA_ENCODING_OVERFLOW)
    /// - 単一に限られる既知 ID の重複: `MalformedTrack`
    ///   (draft-ietf-moq-transport-23 §8.4 / §12.1 (Malformed Tracks) 条件 9。呼び出し側は
    ///   セッション終了ではなく、同じ Track の購読 / fetch の取消へ渡す)。本関数は最上位
    ///   (mutable) リスト内と IMMUTABLE_PROPERTIES の内側リスト内をそれぞれ検出するが、
    ///   両リストをまたぐ同じ既知 ID の重複は検出しない (§10.7 は複数の値を許すプロパティに
    ///   限り両方への出現を許す。単一値プロパティが両方に現れると §8.4 / §12.1 条件 9 の
    ///   malformed になるが、その判定は本モジュールの範囲外)
    /// - 奇数 ID の宣言長が 65535 バイトを超える: `FieldLengthExceeded`
    /// - Audio Level が 255 を超える: `MalformedKeyValue`
    /// - Video Frame Marking の宣言長が 1-4 バイトでない: `MalformedKeyValue`
    ///   (宣言長の検証は切り詰め検査 `UnexpectedEof` より先に行う)
    /// - CODEC_STRING (0x11) の値が不正な UTF-8: `MalformedKeyValue`
    ///   (最上位と IMMUTABLE_PROPERTIES の内側)
    /// - バッファが不足する: `UnexpectedEof`
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let (prop_len, n) = varint::decode(&buf[pos..])?;
        pos += n;

        // draft-ietf-moq-transport-23 §11.3.1 (Subgroup Header):
        // "Objects with no properties or non-Normal status set Properties Length to 0."
        if prop_len == 0 {
            return Ok((Self(Vec::new()), pos));
        }

        let prop_len = varint::checked_len(prop_len, buf[pos..].len())?;

        let inner = &buf[pos..pos + prop_len];
        pos += prop_len;

        // 最上位リストの走査は IMMUTABLE_PROPERTIES の内側探索と共通の walk_kv_pairs に置く。
        // この経路では 0x0B を通常の奇数 ID プロパティとして保持するため、入れ子の 0x0B も
        // 従来どおり受理する (decode の戻り値とエラー分類を変えない)。
        let properties = walk_kv_pairs(inner, true)?;
        validate_codec_strings(&properties)?;

        // IMMUTABLE_PROPERTIES の内側も、最上位と同じ KVP 規則で検証する。
        // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) は、受信側が Type を
        // 理解する場合に Value が定義された serialization と一致しなければ
        // MALFORMED_KEY_VALUE でセッションを閉じることを MUST とする。内側の構造破損も
        // ここで検出し、Session の ObjectProperties だけに委ねない。
        if let Some(inner_bytes) = properties
            .iter()
            .find(|p| p.prop_id == PROP_IMMUTABLE_PROPERTIES)
            .and_then(|p| match p.value {
                LocPropertyValueRef::Bytes(bytes) => Some(bytes),
                LocPropertyValueRef::VarInt(_) => None,
            })
        {
            let inner_properties = walk_kv_pairs(inner_bytes, false)?;
            validate_codec_strings(&inner_properties)?;
        }

        let properties = properties
            .into_iter()
            .map(LocPropertyRef::to_owned_property)
            .collect();

        Ok((Self(properties), pos))
    }

    // ─── 既知プロパティアクセサ ──────────────────────────────────────
    //
    // 各 accessor は最上位リストを優先し、無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も
    // 探索する (draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の "MUST search
    // both")。探索規則の詳細は find_varint / find_bytes を参照。

    /// Timestamp (ID=0x10): エンコードされたメディアフレームのタイムスタンプ
    ///
    /// draft-ietf-moq-loc-05 §2.3.1.1
    /// Timescale プロパティが存在しない場合は Unix エポック以降のマイクロ秒。
    /// Timescale プロパティが存在する場合は Timescale で定義された単位のメディア時刻。
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    pub fn timestamp(&self) -> Option<u64> {
        self.find_varint(PROP_TIMESTAMP)
    }

    /// Timescale (ID=0x08): Timestamp の単位を定義する (1 秒あたりのユニット数)
    ///
    /// draft-ietf-moq-loc-05 §2.3.1.2 (Value: vi64 1-9 bytes = u64 全域)
    /// 値域は u64 全域のため、Timestamp と同様に上限検証は不要。
    /// 一般的な値: 1000000 (マイクロ秒), 48000 (48kHz オーディオ), 90000 (90kHz ビデオ)
    /// このプロパティが存在しない場合、Timestamp は Unix エポック以降のマイクロ秒にデフォルトする。
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    pub fn timescale(&self) -> Option<u64> {
        self.find_varint(PROP_TIMESCALE)
    }

    /// Codec String (ID=0x11): WebCodecs Codec Registry の codec 値 (UTF-8)
    ///
    /// draft-ietf-moq-loc-05 §2.3.1.3 (Codec String) / §6.1 (MOQ Properties Registry)
    /// Table 1 (Scope=Track, Object)。音声と映像のどちらの Track / Object にも載り得る。
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    ///
    /// 欠落は `Ok(None)`、値が不正な UTF-8 の場合は `MalformedKeyValue` を返す
    /// (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の
    /// MALFORMED_KEY_VALUE)。欠落と不正値を区別できるよう `Option` だけでは表現しない。
    ///
    /// wire から decode した場合、解析できる値の不正 UTF-8 は [`LocProperties::decode`] が
    /// 先に `MalformedKeyValue` で拒否するため、本メソッドの `Err` は主に in-memory で
    /// 構築した [`LocProperties`] を対象とする。IMMUTABLE_PROPERTIES (0x0B) の内側 KVP が
    /// 解析または検証に失敗した場合、その内側の値は検証できず `Ok(None)` になる
    /// (既知の制約)。
    ///
    /// この定義は draft 由来であり、将来の draft 改版で変わる可能性がある。
    pub fn codec_string(&self) -> Result<Option<&str>, MessageError> {
        match self.find_bytes(PROP_CODEC_STRING) {
            Some(bytes) => validate_codec_string_utf8(bytes).map(Some),
            None => Ok(None),
        }
    }

    /// Video Frame Marking (ID=0x09): RFC 9626 に基づくビデオフレームフラグ
    ///
    /// draft-ietf-moq-loc-05 §2.3.2.2 (奇数 ID のバイト列、長さ 1-4 bytes)
    /// フラグの内容は解釈せず、バイト列としてそのまま返す。
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    pub fn video_frame_marking(&self) -> Option<&[u8]> {
        self.find_bytes(PROP_VIDEO_FRAME_MARKING)
    }

    /// Audio Level (ID=0x0C): RFC 6464 に基づく音声レベルと音声アクティビティ (下位 8 bit)
    ///
    /// draft-ietf-moq-loc-05 §2.3.3.2 (偶数 ID の varint 値、0x00-0xFF)
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    pub fn audio_level(&self) -> Option<u64> {
        self.find_varint(PROP_AUDIO_LEVEL)
    }

    /// Video Config (ID=0x0D): ビデオコーデック設定 (extradata)
    ///
    /// draft-ietf-moq-loc-05 §2.3.2.1
    /// この節番号・規則は draft 由来であり将来の draft 改版で変わる可能性がある。
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    pub fn video_config(&self) -> Option<&[u8]> {
        self.find_bytes(PROP_VIDEO_CONFIG)
    }

    /// Audio Config (ID=0x0F): 音声コーデックの configuration bytes
    ///
    /// draft-ietf-moq-loc-05 §2.3.3.1
    /// WebCodecs の AudioDecoderConfig description プロパティに対応する。
    /// LOC 層はコーデックの内容を解釈せず、opaque bytes として返す。
    /// 最上位リストに無ければ IMMUTABLE_PROPERTIES (0x0B) の内側も探索する。
    pub fn audio_config(&self) -> Option<&[u8]> {
        self.find_bytes(PROP_AUDIO_CONFIG)
    }

    /// 指定 ID の varint 値を取得する
    ///
    /// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の "When looking for the
    /// value of a property, processors MUST search both the mutable properties and the
    /// contents of Immutable Properties." に従い、最上位リストを先に探索し、無ければ
    /// IMMUTABLE_PROPERTIES (0x0B) の内側を delta-key KVP 列として探索する。
    ///
    /// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) は、relay から見える不変の LOC
    /// Properties を IMMUTABLE_PROPERTIES として符号化することを SHOULD とする。どの
    /// プロパティを immutable にするかは publisher の判断であり、本実装は値の取得時に
    /// transport 側の MUST に従って内側も探索する。
    ///
    /// ID と値形式 (偶数 ID は varint) の両方が一致する最初のインスタンスを返す。最上位と
    /// 内側の両方に同じ ID がある場合は最上位を優先する (既存の `ObjectProperties` /
    /// `TrackProperties` の getter と同じ規則)。
    ///
    /// 最上位リストの多重検証は行わず、最初の一致を返す。IMMUTABLE_PROPERTIES の内側を探索
    /// する場合は内側の KVP 列の検証 (値域・長さ・既知 ID の重複を含む) を行い、内側が破損
    /// している場合・入れ子の IMMUTABLE_PROPERTIES (0x0B) を検出した場合・内側に単一に
    /// 限られる既知 ID の重複がある場合は `None` を返す。内側は 1 回の走査で全体を検証する
    /// ため、要求 ID の一致より後ろに構造エラーがある場合も `None` になる。
    ///
    /// 内側だけにある LOC 固有の値域・長さ違反 (Audio Level の 8 bit 超過や Video Frame
    /// Marking の長さ違反など) も探索時に検出して `None` に写す。この扱いは既存の
    /// `ObjectProperties` / `TrackProperties` の getter と同じであり、LOC 固有規則を知る
    /// 層 (本モジュールまたはその呼び出し側) で `MalformedKeyValue` を返すかは別課題である。
    ///
    /// この探索規則は draft 由来であり、将来の draft 改版で変わる可能性がある。
    pub fn find_varint(&self, prop_id: u64) -> Option<u64> {
        match self.find_property(prop_id, FindValue::VarInt)? {
            LocPropertyValueRef::VarInt(v) => Some(v),
            // find_property が FindValue::VarInt で濾過しているため実際には到達しない。
            // 値形式の取り違えを型で示すため、網羅性のために残す。
            LocPropertyValueRef::Bytes(_) => None,
        }
    }

    /// 指定 ID の生バイト列を取得する
    ///
    /// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の "MUST search both" に
    /// 従い、最上位リストを先に探索し、無ければ IMMUTABLE_PROPERTIES (0x0B) の内側を
    /// delta-key KVP 列として探索する。
    ///
    /// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) は、relay から見える不変の LOC
    /// Properties を IMMUTABLE_PROPERTIES として符号化することを SHOULD とする。
    /// draft-ietf-moq-loc-05 §6.1 (MOQ Properties Registry) の Table 1 は 0x0D
    /// (VIDEO_CONFIG) / 0x0F (AUDIO_CONFIG) / 0x11 (CODEC_STRING) の Scope を
    /// "Track, Object" と定める。どのプロパティを immutable にするかは publisher の判断で
    /// あり、本実装は値の取得時に transport 側の MUST に従って内側も探索する。
    ///
    /// CODEC_STRING (0x11) の値を文字列として取得する場合は、UTF-8 の検証を行う
    /// [`LocProperties::codec_string`] を使う。本メソッドは生バイト列を返すため、不正な
    /// UTF-8 もそのまま返す。
    ///
    /// 内側から取得する場合も外側の `Bytes` を借用したまま返し、値のバイト列を `Vec` に
    /// コピーしない。ID と値形式 (奇数 ID はバイト列) の両方が一致する最初のインスタンスを
    /// 返し、最上位と内側の両方に同じ ID がある場合は最上位を優先する。
    ///
    /// 内側のデコードと検証の失敗、入れ子の IMMUTABLE_PROPERTIES、既知 ID の重複に対する
    /// 扱いは [`LocProperties::find_varint`] と同じである。
    ///
    /// この探索規則と LOC の節番号は draft 由来であり、将来の draft 改版で変わる可能性がある。
    pub fn find_bytes(&self, prop_id: u64) -> Option<&[u8]> {
        match self.find_property(prop_id, FindValue::Bytes)? {
            // find_property が FindValue::Bytes で濾過しているため実際には到達しない。
            // 値形式の取り違えを型で示すため、網羅性のために残す。
            LocPropertyValueRef::VarInt(_) => None,
            LocPropertyValueRef::Bytes(b) => Some(b),
        }
    }

    /// 最上位リストと IMMUTABLE_PROPERTIES の内側から、ID と値形式が一致する最初の
    /// インスタンスを探す
    ///
    /// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の "MUST search both" の
    /// 共通探索であり、[`LocProperties::find_varint`] / [`LocProperties::find_bytes`] は
    /// `wanted` を変えて呼ぶだけである。最上位リストを優先し、ID が一致しても値形式が
    /// 一致しないインスタンスは読み飛ばす。最上位リストは多重検証しないが、内側は
    /// [`walk_kv_pairs`] が値域・長さ・重複を検証し、失敗を `None` に写す。詳細は公開
    /// メソッド側の doc を参照。
    fn find_property(&self, prop_id: u64, wanted: FindValue) -> Option<LocPropertyValueRef<'_>> {
        // 最上位リストを先に探索する (最上位優先)
        for p in &self.0 {
            if p.prop_id == prop_id {
                let value = match &p.value {
                    LocPropertyValue::VarInt(v) => LocPropertyValueRef::VarInt(*v),
                    LocPropertyValue::Bytes(b) => LocPropertyValueRef::Bytes(b.as_slice()),
                };
                if value.matches(wanted) {
                    return Some(value);
                }
            }
        }
        // IMMUTABLE_PROPERTIES の内側を探索する。内側の値は外側の Bytes への借用のまま返す。
        let inner = self.immutable_properties()?;
        let props = walk_kv_pairs(inner, false).ok()?;
        props
            .into_iter()
            .find(|p| p.prop_id == prop_id && p.value.matches(wanted))
            .map(|p| p.value)
    }

    /// IMMUTABLE_PROPERTIES (0x0B) の内側の生バイト列を返す
    ///
    /// 中身は入れ子の delta-key KVP 列であり、外側の Properties Length を伴わない
    /// (draft-ietf-moq-transport-23 §10.7 (Immutable Properties) / §8.3
    /// (Key-Value-Pair Structure))。[`LocProperties::find_bytes`] はこのバイト列を借用した
    /// まま内側の値のスライスを返す。
    ///
    /// 最初の IMMUTABLE_PROPERTIES (0x0B) のみを対象とする。0x0B は単一に限られるため、
    /// `decode` は複数インスタンスを `MalformedTrack` で、`encode` は `ProtocolViolation` で
    /// 拒否する。`push` だけで組み立てた入力は検証されないため、その前提が破れた場合の防御
    /// として、先頭の 0x0B がバイト列でない場合も後続の 0x0B を探索せず `None` を返す。
    ///
    /// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) は、relay から見える不変の LOC
    /// Properties をこの形で符号化することを SHOULD とする。
    fn immutable_properties(&self) -> Option<&[u8]> {
        for p in &self.0 {
            if p.prop_id == PROP_IMMUTABLE_PROPERTIES {
                // 0x0B は単一に限られる。先頭の 0x0B がバイト列でない場合は前提が破れた
                // 入力であるため、後続の 0x0B を探索せず打ち切る。
                return match &p.value {
                    LocPropertyValue::Bytes(b) => Some(b.as_slice()),
                    LocPropertyValue::VarInt(_) => None,
                };
            }
        }
        None
    }
}

/// 不変プロパティ (IMMUTABLE_PROPERTIES 0x0B) の内側の KVP 列を組み立てる
///
/// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties): "LOC Properties that should be
/// immutable but visible to relays SHOULD be encoded as Immutable Properties as defined in
/// [MoQTransport] to ensure they cannot be modified by relays and are included in the
/// authenticated associated data (AAD) during encryption."
/// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) の
/// `Immutable Properties { Type (0xB), Length (vi64), Key-Value-Pair (..) ... }` に従い、
/// 内側は外側の Properties Length を伴わない delta-key KVP 列にする。
/// [`LocProperties::encode`] と同じく prop_id の昇順に並べ、ID は差分で符号化する。
/// 値の構造・値域の検証は [`LocProperties::encode`] が 0x0B の内側を走査して行う。
fn encode_immutable_properties(properties: &[LocProperty]) -> Vec<u8> {
    let mut sorted: Vec<&LocProperty> = properties.iter().collect();
    sorted.sort_by_key(|property| property.prop_id);
    let mut bytes = Vec::new();
    let mut prev_id = 0u64;
    for property in sorted {
        crate::kvp::encode_delta_key(prev_id, property.prop_id, &mut bytes);
        prev_id = property.prop_id;
        match &property.value {
            LocPropertyValue::VarInt(value) => varint::encode(*value, &mut bytes),
            LocPropertyValue::Bytes(value) => {
                varint::encode(value.len() as u64, &mut bytes);
                bytes.extend_from_slice(value);
            }
        }
    }
    bytes
}

/// LOC の TIMESTAMP の種類
///
/// 表示時刻を時間軸から決められるかは、TIMESTAMP が壁時計の時刻かどうかで決まる。
/// TIMESTAMP が無い音と、TIMESCALE を持つ (メディア時刻の) 音は、受信側の壁時計と対応しない
/// ため時間軸へ観測しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampKind {
    /// TIMESTAMP が無い
    None,
    /// TIMESTAMP があり TIMESCALE が無いか 0 (Unix epoch からのマイクロ秒)
    WallClock,
    /// TIMESTAMP と 0 より大きい TIMESCALE がある (publisher のメディア時刻)
    MediaTime,
}

/// LOC の Timestamp と Timescale から表示時刻をマイクロ秒で求める
///
/// [`LocProperties::timestamp_us`] と同じ規則である。Properties をデコードせずに値だけを
/// 持っている呼び出し側のために、フリー関数としても提供する。
/// draft-ietf-moq-loc-05 §2.3.1.1 (Timestamp): "If no timescale property is present, the
/// timestamp is interpreted as wall-clock time in microseconds since the Unix epoch."
/// §2.3.1.2 (Timescale): "When this property is present, the Timestamp represents media time
/// rather than wall-clock time." Timescale が無いか 0 のとき Unix epoch からのマイクロ秒、
/// Timescale が 0 より大きいときは publisher のメディア時刻であり、
/// `Timestamp * 1_000_000 / Timescale` でマイクロ秒へ直す。桁あふれは `i64::MAX` で飽和させる。
pub fn timestamp_us(timestamp: Option<u64>, timescale: Option<u64>) -> Option<i64> {
    let timestamp = timestamp?;
    let micros = match timescale {
        Some(timescale) if timescale > 0 => {
            u128::from(timestamp) * 1_000_000 / u128::from(timescale)
        }
        _ => u128::from(timestamp),
    };
    Some(i64::try_from(micros).unwrap_or(i64::MAX))
}

/// LOC の TIMESTAMP の種類を返す
///
/// [`LocProperties::timestamp_kind`] と同じ規則である。
/// TIMESTAMP が無ければ [`TimestampKind::None`]、TIMESCALE が無いか 0 のとき TIMESTAMP は
/// Unix epoch からのマイクロ秒 ([`TimestampKind::WallClock`])、TIMESCALE が 0 より大きいとき
/// publisher のメディア時刻 ([`TimestampKind::MediaTime`]) である。
/// draft-ietf-moq-loc-05 §2.3.1.1 (Timestamp) は "If no timescale property is present, the
/// timestamp is interpreted as wall-clock time in microseconds since the Unix epoch." と定め、
/// §2.3.1.2 (Timescale) は "When this property is present, the Timestamp represents media time
/// rather than wall-clock time." と定める。TIMESCALE 0 は 1 秒あたりの Timestamp 単位数が 0 で
/// 単位を定義できないため、指定が無いものとして壁時計として扱う。
pub fn timestamp_kind(timestamp: Option<u64>, timescale: Option<u64>) -> TimestampKind {
    match timestamp {
        None => TimestampKind::None,
        Some(_) if timescale.is_none_or(|timescale| timescale == 0) => TimestampKind::WallClock,
        Some(_) => TimestampKind::MediaTime,
    }
}

impl LocProperties {
    /// 映像 Object の LOC Properties を組み立てる
    ///
    /// RFC 9626 §3.2 (Short Extension for Non-Scalable Streams) の 1 octet 形式の
    /// Video Frame Marking を載せる。1 Object = 1 frame のため S と E は常に 1、I は
    /// `is_keyframe` のときだけ 1、D (Discardable) は 0 である。
    /// `TIMESTAMP` と `VIDEO_FRAME_MARKING` は Object ごとに変わるため最上位に置く。
    /// `TIMESCALE` (メディア時刻を送るときだけ載せる。draft-ietf-moq-loc-05 §2.3.1.1 /
    /// §2.3.1.2) と `VIDEO_CONFIG` (デコーダの構成情報であり、キーフレームにだけ載せる) は
    /// track の寿命で変わらない不変プロパティであり、IMMUTABLE_PROPERTIES (0x0B) の内側に
    /// 置く (draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties): "LOC Properties that should
    /// be immutable but visible to relays SHOULD be encoded as Immutable Properties as defined
    /// in [MoQTransport]")。
    pub fn video_object(
        timestamp: u64,
        timescale: Option<u64>,
        is_keyframe: bool,
        video_config: Option<&[u8]>,
    ) -> Self {
        let mut props = Self::new();
        let frame_marking: u8 = if is_keyframe { 0xE0 } else { 0xC0 };
        props.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(Vec::from([frame_marking])),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(timestamp),
        });
        let mut immutable = Vec::new();
        if let Some(timescale) = timescale {
            immutable.push(LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(timescale),
            });
        }
        if is_keyframe && let Some(video_config) = video_config {
            immutable.push(LocProperty {
                prop_id: PROP_VIDEO_CONFIG,
                value: LocPropertyValue::Bytes(video_config.to_vec()),
            });
        }
        if !immutable.is_empty() {
            props.push(LocProperty {
                prop_id: PROP_IMMUTABLE_PROPERTIES,
                value: LocPropertyValue::Bytes(encode_immutable_properties(&immutable)),
            });
        }
        props
    }

    /// 音声 Object の LOC Properties を組み立てる
    ///
    /// `TIMESTAMP` は Object ごとに変わるため最上位に置く。`TIMESCALE` (入力ファイル由来の
    /// メディア時刻を送るときだけ載せる。draft-ietf-moq-loc-05 §2.3.1.1 の既定) と
    /// `AUDIO_CONFIG` (codec 固有の configuration bytes。Opus は OpusHead、AAC-LC は
    /// AudioSpecificConfig であり、Opus は全フレームが独立してデコード可能なため最初の
    /// Object にだけ載せればよい。§2.3.3.1 (Audio Config)) は不変プロパティであり、
    /// IMMUTABLE_PROPERTIES (0x0B) の内側に置く (§3.1.2 (Immutable Properties))。
    pub fn audio_object(
        timestamp: u64,
        timescale: Option<u64>,
        audio_config: Option<&[u8]>,
    ) -> Self {
        let mut props = Self::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(timestamp),
        });
        let mut immutable = Vec::new();
        if let Some(timescale) = timescale {
            immutable.push(LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(timescale),
            });
        }
        if let Some(audio_config) = audio_config {
            immutable.push(LocProperty {
                prop_id: PROP_AUDIO_CONFIG,
                value: LocPropertyValue::Bytes(audio_config.to_vec()),
            });
        }
        if !immutable.is_empty() {
            props.push(LocProperty {
                prop_id: PROP_IMMUTABLE_PROPERTIES,
                value: LocPropertyValue::Bytes(encode_immutable_properties(&immutable)),
            });
        }
        props
    }

    /// LOC の Timestamp と Timescale から表示時刻をマイクロ秒で求める
    ///
    /// draft-ietf-moq-loc-05 §2.3.1.1 (Timestamp): Timestamp は Timescale が無いか 0 のとき
    /// Unix epoch からのマイクロ秒、Timescale があるときは publisher のメディア時刻であり、
    /// `Timestamp * 1_000_000 / Timescale` でマイクロ秒へ直す。桁あふれは `i64::MAX` で
    /// 飽和させる。Timestamp が無い場合は `None`。
    pub fn timestamp_us(&self) -> Option<i64> {
        timestamp_us(self.timestamp(), self.timescale())
    }

    /// LOC の TIMESTAMP の種類を返す
    ///
    /// TIMESTAMP が無ければ [`TimestampKind::None`]、TIMESCALE が無いか 0 のとき TIMESTAMP は
    /// Unix epoch からのマイクロ秒 ([`TimestampKind::WallClock`])、TIMESCALE が 0 より大きいとき
    /// publisher のメディア時刻 ([`TimestampKind::MediaTime`]) である
    /// (draft-ietf-moq-loc-05 §2.3.1.1 / §2.3.1.2)。
    ///
    /// TIMESCALE 0 は単位を定義できないため指定が無いものとして扱い、
    /// [`LocProperties::timestamp_us`] が 0 をマイクロ秒として扱うのと同じ前提にする。
    pub fn timestamp_kind(&self) -> TimestampKind {
        timestamp_kind(self.timestamp(), self.timescale())
    }

    /// Video Frame Marking (0x09) の I ビットからキーフレームかどうかを返す
    ///
    /// RFC 9626 §3.2 (Short Extension for Non-Scalable Streams) の 1 octet 形式は
    /// `|S|E|I|D|0 0 0 0|` であり、I ビット (0x20) が独立フレーム (キーフレーム) を表す。
    /// このビット割当は RFC 由来であり、将来変更される可能性がある。
    /// property が無い、または長さが 0 の場合は `None` を返す。
    pub fn video_frame_marking_is_keyframe(&self) -> Option<bool> {
        self.video_frame_marking()
            .and_then(|marking| marking.first())
            .map(|byte| byte & 0x20 != 0)
    }
}

/// [`LocProperties::find_property`] が探す値の形式
///
/// LOC プロパティは偶数 ID が varint 値、奇数 ID が長さ付きバイト列であるため、ID と値形式の
/// 両方が一致するインスタンスだけを探索結果として扱う。手で組み立てた in-memory 入力では
/// ID が一致しても値形式が異なる場合は読み飛ばす。
#[derive(Debug, Clone, Copy)]
enum FindValue {
    /// 偶数 ID の varint 値
    VarInt,
    /// 奇数 ID の長さ付きバイト列
    Bytes,
}

/// 借用した LOC プロパティ値
///
/// KVP 列の走査結果を保持する内部表現であり、奇数 ID の値は元のバッファへの借用のまま持つ。
/// [`LocProperties::find_bytes`] が IMMUTABLE_PROPERTIES (0x0B) の内側の値を `Vec` へ
/// コピーせず返せるようにするために使う。
#[derive(Debug, Clone, Copy)]
enum LocPropertyValueRef<'a> {
    /// 偶数 ID の値 (varint)
    VarInt(u64),
    /// 奇数 ID の値 (借用したバイト列)
    Bytes(&'a [u8]),
}

impl LocPropertyValueRef<'_> {
    /// 値の形式が `wanted` と一致するかを返す
    fn matches(self, wanted: FindValue) -> bool {
        matches!(
            (self, wanted),
            (Self::VarInt(_), FindValue::VarInt) | (Self::Bytes(_), FindValue::Bytes)
        )
    }
}

/// 借用した LOC プロパティ
///
/// [`walk_kv_pairs`] の走査結果を保持する内部表現であり、奇数 ID の値のバイト列をコピーせず
/// 元のバッファへの借用のまま持つ。
#[derive(Debug, Clone, Copy)]
struct LocPropertyRef<'a> {
    /// プロパティ ID
    prop_id: u64,
    /// プロパティ値
    value: LocPropertyValueRef<'a>,
}

impl LocPropertyRef<'_> {
    /// 所有権を持つ [`LocProperty`] へ変換する
    ///
    /// [`LocProperties::decode`] がワイヤ形式から所有権を持つコレクションを組み立てるために
    /// 使う。バイト列の複製が起きるのはこの変換の 1 回だけである。
    fn to_owned_property(self) -> LocProperty {
        LocProperty {
            prop_id: self.prop_id,
            value: match self.value {
                LocPropertyValueRef::VarInt(v) => LocPropertyValue::VarInt(v),
                LocPropertyValueRef::Bytes(b) => LocPropertyValue::Bytes(b.to_vec()),
            },
        }
    }
}

/// LOC プロパティの Key-Value-Pair 列をバッファ全体から借用して走査する
///
/// カウントプレフィックスなしで `inner` 末尾まで読む。`LocProperties::decode` の本体、
/// `LocProperties::encode` の IMMUTABLE_PROPERTIES (0x0B) 内側検証、内側探索
/// ([`LocProperties::find_varint`] / [`LocProperties::find_bytes`]) が共有する唯一の
/// パーサーである。奇数 ID の値は `Vec` へコピーせず `inner` への借用のまま返す。
///
/// 検証は `LocProperties::decode` と同一である。
///
/// - delta-key のオーバーフローを `DeltaEncodingOverflow` で拒否する
///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))
/// - 偶数 ID の値域 (Audio Level が 0-255) を `MalformedKeyValue` で拒否する
/// - 奇数 ID の宣言長が 65535 を超える場合を `FieldLengthExceeded` で拒否する
/// - 奇数 ID の既知プロパティの宣言長 (Video Frame Marking が 1-4 バイト) を
///   `MalformedKeyValue` で拒否する
/// - 単一に限られる既知 ID の重複を `MalformedTrack` で拒否する
///   (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1
///   (Malformed Tracks) 条件 9)。未知 ID の重複は §8.4 の "MUST allow multiple
///   instances of the Property" により正当である
///
/// `allow_immutable` が false の場合、IMMUTABLE_PROPERTIES (0x0B) の出現を拒否する。入れ子の
/// IMMUTABLE_PROPERTIES は draft-ietf-moq-transport-23 §10.7 (Immutable Properties) により
/// malformed Track である。`LocProperties::decode` はこの関数を true で呼ぶため、従来どおり
/// 入れ子の 0x0B も構造として保持する (decode の戻り値とエラー分類を変えない)。
fn walk_kv_pairs<'a>(
    inner: &'a [u8],
    allow_immutable: bool,
) -> Result<Vec<LocPropertyRef<'a>>, MessageError> {
    let mut properties = Vec::new();
    let mut inner_pos = 0;
    let mut prev_id: u64 = 0;

    while inner_pos < inner.len() {
        let (prop_id, _delta) = crate::kvp::decode_delta_key(prev_id, inner, &mut inner_pos)?;

        // draft-ietf-moq-transport-23 §10.7 (Immutable Properties): 入れ子の
        // IMMUTABLE_PROPERTIES を検出したら探索を打ち切る。find_varint / find_bytes は
        // このエラーを None に写す。
        if !allow_immutable && prop_id == PROP_IMMUTABLE_PROPERTIES {
            return Err(MessageError::ProtocolViolation(
                "nested IMMUTABLE_PROPERTIES is not allowed (draft-ietf-moq-transport-23 §10.7 (Immutable Properties))",
            ));
        }

        prev_id = prop_id;

        let value = if prop_id % 2 == 0 {
            // 偶数 ID: varint 値
            let (v, n) = varint::decode(&inner[inner_pos..])?;
            inner_pos += n;
            validate_known_property(prop_id, v)?;
            LocPropertyValueRef::VarInt(v)
        } else {
            // 奇数 ID: Length (varint) + bytes
            let (len, n) = varint::decode(&inner[inner_pos..])?;
            inner_pos += n;
            // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure):
            // "The maximum length of a value is 2^16-1 bytes.  If an endpoint receives a
            // length larger than the maximum, it MUST close the session with
            // FIELD_LENGTH_EXCEEDED."
            if len > 65535 {
                return Err(MessageError::FieldLengthExceeded(
                    "odd type key-value-pair length exceeds 65535",
                ));
            }
            // 既知プロパティ (Video Frame Marking) の宣言長を切り詰め検査より先に検証する
            validate_known_property_len(prop_id, len)?;
            let len = varint::checked_len(len, inner[inner_pos..].len())?;
            let bytes = &inner[inner_pos..inner_pos + len];
            inner_pos += len;
            LocPropertyValueRef::Bytes(bytes)
        };

        properties.push(LocPropertyRef { prop_id, value });
    }

    // 単一に限られる既知 ID の重複を malformed Track として報告する
    // (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1
    // (Malformed Tracks) 条件 9)。未知 ID の重複は §8.4 の "MUST allow multiple
    // instances of the Property" により正当である。
    if crate::property_scope::has_duplicate_single_property(
        properties.as_slice().iter().map(|p| p.prop_id),
    ) {
        return Err(MessageError::MalformedTrack(DUPLICATE_LOC_PROPERTY));
    }

    Ok(properties)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn audio_config_roundtrip() {
        // Audio Config (奇数 ID = 0x0F) のバイト列がラウンドトリップすること
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(vec![
                0x4F, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, // "OpusHead"
                0x01, // Version
                0x01, // Channel Count
                0x00, 0x00, // Pre-skip
                0x80, 0xBB, 0x00, 0x00, // Input Sample Rate (48000)
                0x00, 0x00, // Output Gain
                0x00, // Channel Mapping Family
            ]),
        });
        let encoded = props
            .encode()
            .expect("正当なテスト入力の encode は成功する");
        let (decoded, consumed) =
            LocProperties::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, encoded.len());
        // OpusHead バイト列がそのまま返ること
        assert_eq!(decoded.audio_config().map(|b| b.len()), Some(19));
        assert_eq!(
            &decoded
                .audio_config()
                .expect("テストフィクスチャの前提条件を満たす")[..8],
            b"OpusHead"
        );
    }

    #[test]
    fn all_known_properties_roundtrip() {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![0b0001_0001]),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(9999),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(90000),
        });
        props.push(LocProperty {
            prop_id: PROP_AUDIO_LEVEL,
            value: LocPropertyValue::VarInt(0x50),
        });
        props.push(LocProperty {
            prop_id: PROP_VIDEO_CONFIG,
            value: LocPropertyValue::Bytes(vec![0xAA, 0xBB]),
        });
        props.push(LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(vec![0xCC, 0xDD]),
        });
        props.push(LocProperty {
            prop_id: PROP_CODEC_STRING,
            value: LocPropertyValue::Bytes(b"av01.0.04M.08".to_vec()),
        });
        let encoded = props
            .encode()
            .expect("正当なテスト入力の encode は成功する");
        let (decoded, consumed) =
            LocProperties::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.video_frame_marking(), Some(&[0b0001_0001u8][..]));
        assert_eq!(decoded.timestamp(), Some(9999));
        assert_eq!(decoded.timescale(), Some(90000));
        assert_eq!(decoded.audio_level(), Some(0x50));
        assert_eq!(decoded.video_config(), Some(&[0xAAu8, 0xBB][..]));
        assert_eq!(decoded.audio_config(), Some(&[0xCCu8, 0xDD][..]));
        assert_eq!(decoded.codec_string(), Ok(Some("av01.0.04M.08")));
    }

    // ─── 既知プロパティ値域・長さバリデーション ─────────────────────

    #[test]
    fn timestamp_max_accepted_on_decode() {
        // u64::MAX (9 バイト varint) の Timestamp を直接ワイヤーフォーマットとして構築してデコード検証
        let mut inner = Vec::new();
        varint::encode(PROP_TIMESTAMP, &mut inner); // delta = prop_id
        varint::encode(u64::MAX, &mut inner); // 9 バイト値
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        let (decoded, _) =
            LocProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded.timestamp(), Some(u64::MAX));
    }

    #[test]
    fn audio_level_max_accepted() {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_AUDIO_LEVEL,
            value: LocPropertyValue::VarInt(255),
        });
        let encoded = props
            .encode()
            .expect("正当なテスト入力の encode は成功する");
        let (decoded, _) =
            LocProperties::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded.audio_level(), Some(255));
    }

    #[test]
    fn audio_level_over_8bit_rejected_on_decode() {
        let value = 256u64;
        let mut inner = Vec::new();
        varint::encode(PROP_AUDIO_LEVEL, &mut inner);
        varint::encode(value, &mut inner);
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert!(matches!(
            LocProperties::decode(&buf),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    // ─── Video Frame Marking 長さバリデーション ────────────────────

    #[test]
    fn video_frame_marking_roundtrip() {
        // 長さ 1-4 bytes の VFM がラウンドトリップする
        for bytes in [
            vec![0x01u8],
            vec![0x01, 0x02],
            vec![0x01, 0x02, 0x03],
            vec![0x01, 0x02, 0x03, 0x04],
        ] {
            let mut props = LocProperties::new();
            props.push(LocProperty {
                prop_id: PROP_VIDEO_FRAME_MARKING,
                value: LocPropertyValue::Bytes(bytes.clone()),
            });
            let encoded = props
                .encode()
                .expect("正当なテスト入力の encode は成功する");
            let (decoded, _) =
                LocProperties::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
            assert_eq!(decoded.video_frame_marking(), Some(bytes.as_slice()));
        }
    }

    #[test]
    fn video_frame_marking_empty_rejected_on_decode() {
        // 宣言長 0 の VFM を直接構築してデコード検証
        let mut inner = Vec::new();
        varint::encode(PROP_VIDEO_FRAME_MARKING, &mut inner); // delta = prop_id
        varint::encode(0, &mut inner); // length = 0
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert!(matches!(
            LocProperties::decode(&buf),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn video_frame_marking_5_bytes_rejected_on_decode() {
        // 宣言長 5 の VFM (実バイトは 5) を直接構築してデコード検証
        let mut inner = Vec::new();
        varint::encode(PROP_VIDEO_FRAME_MARKING, &mut inner); // delta = prop_id
        varint::encode(5, &mut inner); // length = 5
        inner.extend_from_slice(&[0x01, 0x02, 0x03, 0x04, 0x05]);
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert!(matches!(
            LocProperties::decode(&buf),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn video_frame_marking_declared_len_out_of_range_beats_truncation() {
        // 宣言長 5 (範囲外) で実バイト 2 の入力は UnexpectedEof ではなく
        // MALFORMED_KEY_VALUE になる (宣言長検証が切り詰め検査に優先する)
        let mut inner = Vec::new();
        varint::encode(PROP_VIDEO_FRAME_MARKING, &mut inner); // delta = prop_id
        varint::encode(5, &mut inner); // length = 5 (範囲外)
        inner.extend_from_slice(&[0x01, 0x02]); // 実バイトは 2 のみ
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert!(matches!(
            LocProperties::decode(&buf),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn video_frame_marking_truncated_within_valid_declared_len() {
        // 宣言長 4 (範囲内) で実バイト 2 の入力は UnexpectedEof になる
        let mut inner = Vec::new();
        varint::encode(PROP_VIDEO_FRAME_MARKING, &mut inner); // delta = prop_id
        varint::encode(4, &mut inner); // length = 4 (範囲内)
        inner.extend_from_slice(&[0x01, 0x02]); // 実バイトは 2 のみ
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert_eq!(
            LocProperties::decode(&buf),
            Err(MessageError::UnexpectedEof)
        );
    }

    // ─── 重複プロパティ ID 検出 ─────────────────────────────────

    #[test]
    fn duplicate_property_id_rejected_on_encode() {
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(1000),
        });
        props.push(LocProperty {
            prop_id: PROP_TIMESTAMP,
            value: LocPropertyValue::VarInt(2000),
        });
        assert!(matches!(
            props.encode(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    #[test]
    fn duplicate_property_id_is_malformed_on_decode() {
        // 単一に限られる既知 ID (Timestamp) の重複は malformed Track
        // (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1
        // (Malformed Tracks) 条件 9)。delta=0 を含むワイヤーフォーマットを手動構築する
        let mut inner = Vec::new();
        varint::encode(PROP_TIMESTAMP, &mut inner); // delta = 0x10
        varint::encode(1000, &mut inner); // value
        varint::encode(0, &mut inner); // delta = 0 (重複)
        varint::encode(2000, &mut inner); // value
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert!(matches!(
            LocProperties::decode(&buf),
            Err(MessageError::MalformedTrack(_))
        ));
    }

    #[test]
    fn unknown_duplicate_property_id_accepted_on_decode() {
        // 未知 ID の複数インスタンスは §8.4 の "MUST allow multiple instances of the
        // Property" により正当であり、同値・異値のどちらも保持する
        let mut inner = Vec::new();
        varint::encode(0x101, &mut inner); // 未知の奇数 ID (delta = 0x101)
        varint::encode(1, &mut inner); // length = 1
        inner.push(0xAA);
        varint::encode(0, &mut inner); // delta = 0 (同一 ID の 2 個目)
        varint::encode(1, &mut inner); // length = 1
        inner.push(0xBB);
        varint::encode(0, &mut inner); // delta = 0 (同一 ID の 3 個目、同値)
        varint::encode(1, &mut inner); // length = 1
        inner.push(0xBB);
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);

        let (decoded, consumed) =
            LocProperties::decode(&buf).expect("未知 ID の重複は受理されること");
        assert_eq!(consumed, buf.len());
        let values: Vec<&[u8]> = decoded
            .iter()
            .map(|p| match &p.value {
                LocPropertyValue::Bytes(b) => b.as_slice(),
                LocPropertyValue::VarInt(_) => panic!("奇数 ID は Bytes 値を持つこと"),
            })
            .collect();
        assert_eq!(values, vec![&[0xAAu8][..], &[0xBB][..], &[0xBB][..]]);
    }

    #[test]
    fn unknown_duplicate_property_id_roundtrips_on_encode() {
        // 未知 ID の複数インスタンスは encode → decode で順序も含めて往復する
        let mut props = LocProperties::new();
        for value in [0x11u8, 0x22, 0x33] {
            props.push(LocProperty {
                prop_id: 0x101,
                value: LocPropertyValue::Bytes(vec![value]),
            });
        }
        let encoded = props.encode().expect("未知 ID の重複は encode できること");
        let (decoded, consumed) =
            LocProperties::decode(&encoded).expect("未知 ID の重複は decode できること");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, props);
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;
    use alloc::vec;

    /// Timestamp だけを持つ Properties を作る
    fn properties(timestamp: Option<u64>, timescale: Option<u64>) -> LocProperties {
        let mut props = LocProperties::new();
        if let Some(timestamp) = timestamp {
            props.push(LocProperty {
                prop_id: PROP_TIMESTAMP,
                value: LocPropertyValue::VarInt(timestamp),
            });
        }
        if let Some(timescale) = timescale {
            props.push(LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(timescale),
            });
        }
        props
    }

    /// Timescale が無い Timestamp をマイクロ秒として返すこと
    #[test]
    fn timestamp_us_treats_a_missing_timescale_as_microseconds() {
        assert_eq!(properties(Some(1_234), None).timestamp_us(), Some(1_234));
    }

    /// Timescale がある Timestamp をメディア時刻からマイクロ秒へ直すこと
    #[test]
    fn timestamp_us_converts_a_media_time() {
        assert_eq!(
            properties(Some(96_000), Some(48_000)).timestamp_us(),
            Some(2_000_000)
        );
    }

    /// Timescale 0 はマイクロ秒として扱うこと
    #[test]
    fn timestamp_us_treats_a_zero_timescale_as_microseconds() {
        assert_eq!(properties(Some(1_234), Some(0)).timestamp_us(), Some(1_234));
    }

    /// Timestamp が無ければ `None` を返すこと
    #[test]
    fn timestamp_us_returns_none_without_a_timestamp() {
        assert_eq!(properties(None, Some(48_000)).timestamp_us(), None);
    }

    /// 巨大な Timestamp は `i64::MAX` で飽和させること
    #[test]
    fn timestamp_us_saturates_on_a_huge_timestamp() {
        assert_eq!(
            properties(Some(u64::MAX), Some(1)).timestamp_us(),
            Some(i64::MAX)
        );
    }

    /// 巨大な Timescale でも符号ラップせずに換算すること
    #[test]
    fn timestamp_us_does_not_wrap_on_a_huge_timescale() {
        assert_eq!(
            properties(Some(u64::MAX), Some(u64::MAX)).timestamp_us(),
            Some(1_000_000)
        );
    }

    /// i64 に収まる大きな Timestamp は飽和させずにそのまま返すこと
    #[test]
    fn timestamp_us_keeps_a_large_value_within_i64() {
        assert_eq!(
            properties(Some(9_000_000_000_000), Some(1)).timestamp_us(),
            Some(9_000_000_000_000_000_000)
        );
    }

    /// TIMESTAMP の種類を Timescale の有無で分けること
    #[test]
    fn timestamp_kind_uses_the_timescale_presence() {
        assert_eq!(properties(None, None).timestamp_kind(), TimestampKind::None);
        assert_eq!(
            properties(None, Some(48_000)).timestamp_kind(),
            TimestampKind::None
        );
        assert_eq!(
            properties(Some(1), None).timestamp_kind(),
            TimestampKind::WallClock
        );
        assert_eq!(
            properties(Some(1), Some(48_000)).timestamp_kind(),
            TimestampKind::MediaTime
        );
        // Timescale 0 は指定が無いものとして壁時計にする
        assert_eq!(
            properties(Some(1), Some(0)).timestamp_kind(),
            TimestampKind::WallClock
        );
    }

    /// TIMESCALE 0 でも timestamp_us と timestamp_kind が同じ前提になること
    ///
    /// draft-ietf-moq-loc-05 §2.3.1.1 / §2.3.1.2: TIMESCALE が無い TIMESTAMP は Unix epoch の
    /// マイクロ秒である。TIMESCALE 0 は単位を定義しないため指定が無いものとして扱い、
    /// マイクロ秒の壁時計として解釈する。
    #[test]
    fn timestamp_us_and_kind_agree_on_a_zero_timescale() {
        let zero = properties(Some(1_234), Some(0));
        assert_eq!(zero.timestamp_kind(), TimestampKind::WallClock);
        assert_eq!(zero.timestamp_us(), Some(1_234));

        let missing = properties(Some(1_234), None);
        assert_eq!(missing.timestamp_kind(), TimestampKind::WallClock);
        assert_eq!(missing.timestamp_us(), Some(1_234));

        let media = properties(Some(96_000), Some(48_000));
        assert_eq!(media.timestamp_kind(), TimestampKind::MediaTime);
        assert_eq!(media.timestamp_us(), Some(2_000_000));
    }

    /// 映像 Object の LOC Properties を組み立てること
    ///
    /// RFC 9626 §3.2 (Short Extension for Non-Scalable Streams) の I ビットと、
    /// Keyframe にだけ Video Config を載せる規則を固定する。
    /// draft-ietf-moq-loc-05 §3.1.2 (Immutable Properties) に従い、TIMESCALE と
    /// VIDEO_CONFIG は IMMUTABLE_PROPERTIES (0x0B) の内側に置き、TIMESTAMP と
    /// VIDEO_FRAME_MARKING は最上位に置く。
    #[test]
    fn video_object_builds_the_properties() {
        let props = LocProperties::video_object(3_000, Some(90_000), true, Some(&[0x01, 0x02]));
        // 最上位は Object ごとに変わるプロパティと IMMUTABLE_PROPERTIES だけ
        let mut top_level_ids: Vec<u64> = props.iter().map(|p| p.prop_id).collect();
        top_level_ids.sort_unstable();
        assert_eq!(
            top_level_ids,
            vec![
                PROP_VIDEO_FRAME_MARKING,
                PROP_IMMUTABLE_PROPERTIES,
                PROP_TIMESTAMP,
            ],
            "最上位には VIDEO_FRAME_MARKING / IMMUTABLE_PROPERTIES / TIMESTAMP だけを置くこと"
        );
        assert_eq!(props.len(), 3, "最上位のプロパティ数は 3 であること");
        // 内側は TIMESCALE と VIDEO_CONFIG を昇順に並べた KVP 列である
        let expected_immutable = vec![
            LocProperty {
                prop_id: PROP_TIMESCALE,
                value: LocPropertyValue::VarInt(90_000),
            },
            LocProperty {
                prop_id: PROP_VIDEO_CONFIG,
                value: LocPropertyValue::Bytes(vec![0x01, 0x02]),
            },
        ];
        assert_eq!(
            props.immutable_properties(),
            Some(encode_immutable_properties(&expected_immutable).as_slice()),
            "TIMESCALE と VIDEO_CONFIG を IMMUTABLE_PROPERTIES の内側に置くこと"
        );
        // accessor は最上位と内側の両方を探索する
        assert_eq!(props.video_frame_marking(), Some([0xE0u8].as_slice()));
        assert_eq!(props.timestamp(), Some(3_000));
        assert_eq!(props.timescale(), Some(90_000));
        assert_eq!(props.video_config(), Some([0x01u8, 0x02].as_slice()));
        assert!(
            props
                .video_frame_marking_is_keyframe()
                .expect("I ビットがあること")
        );

        // 非キーフレームには Video Config を載せず、I ビットも 0 になる。
        // TIMESCALE が無いときは IMMUTABLE_PROPERTIES 自体を載せない
        let props = LocProperties::video_object(3_001, None, false, Some(&[0x01, 0x02]));
        let mut top_level_ids: Vec<u64> = props.iter().map(|p| p.prop_id).collect();
        top_level_ids.sort_unstable();
        assert_eq!(
            top_level_ids,
            vec![PROP_VIDEO_FRAME_MARKING, PROP_TIMESTAMP],
            "不変プロパティが無いときは IMMUTABLE_PROPERTIES を載せないこと"
        );
        assert_eq!(props.immutable_properties(), None);
        assert_eq!(props.video_frame_marking(), Some([0xC0u8].as_slice()));
        assert_eq!(props.video_config(), None);
        assert_eq!(props.timescale(), None);
        assert!(
            !props
                .video_frame_marking_is_keyframe()
                .expect("I ビットがあること")
        );

        // encode → decode でも accessor が内側を読める
        let encoded = props
            .encode()
            .expect("映像 Object の LOC プロパティを encode できること");
        let (decoded, consumed) = LocProperties::decode(&encoded)
            .expect("encode した映像 Object の LOC プロパティを decode できること");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.timestamp(), Some(3_001));
        assert_eq!(decoded.video_frame_marking(), Some([0xC0u8].as_slice()));
    }

    /// 音声 Object の LOC Properties を組み立てること
    ///
    /// draft-ietf-moq-loc-05 §2.3.1.1 / §2.3.3.1。
    /// §3.1.2 (Immutable Properties) に従い、TIMESCALE と AUDIO_CONFIG は
    /// IMMUTABLE_PROPERTIES (0x0B) の内側に置き、TIMESTAMP は最上位に置く。
    #[test]
    fn audio_object_builds_the_properties() {
        let props = LocProperties::audio_object(1_234, None, Some(&[0x4F]));
        let mut top_level_ids: Vec<u64> = props.iter().map(|p| p.prop_id).collect();
        top_level_ids.sort_unstable();
        assert_eq!(
            top_level_ids,
            vec![PROP_IMMUTABLE_PROPERTIES, PROP_TIMESTAMP],
            "最上位には IMMUTABLE_PROPERTIES と TIMESTAMP だけを置くこと"
        );
        let expected_immutable = vec![LocProperty {
            prop_id: PROP_AUDIO_CONFIG,
            value: LocPropertyValue::Bytes(vec![0x4F]),
        }];
        assert_eq!(
            props.immutable_properties(),
            Some(encode_immutable_properties(&expected_immutable).as_slice()),
            "AUDIO_CONFIG を IMMUTABLE_PROPERTIES の内側に置くこと"
        );
        assert_eq!(props.timestamp(), Some(1_234));
        assert_eq!(props.timescale(), None);
        assert_eq!(props.audio_config(), Some([0x4Fu8].as_slice()));

        let props = LocProperties::audio_object(1_235, Some(48_000), None);
        let expected_immutable = vec![LocProperty {
            prop_id: PROP_TIMESCALE,
            value: LocPropertyValue::VarInt(48_000),
        }];
        assert_eq!(
            props.immutable_properties(),
            Some(encode_immutable_properties(&expected_immutable).as_slice()),
            "TIMESCALE を IMMUTABLE_PROPERTIES の内側に置くこと"
        );
        assert_eq!(props.timescale(), Some(48_000));
        assert_eq!(props.audio_config(), None);

        // TIMESCALE も AUDIO_CONFIG も無いときは IMMUTABLE_PROPERTIES を載せない
        let props = LocProperties::audio_object(1_236, None, None);
        assert_eq!(
            props.iter().map(|p| p.prop_id).collect::<Vec<_>>(),
            vec![PROP_TIMESTAMP],
            "不変プロパティが無いときは IMMUTABLE_PROPERTIES を載せないこと"
        );
        assert_eq!(props.immutable_properties(), None);
        assert_eq!(props.len(), 1);

        // encode → decode でも accessor が内側を読める
        let props = LocProperties::audio_object(1_235, Some(48_000), Some(&[0x4F]));
        let encoded = props
            .encode()
            .expect("音声 Object の LOC プロパティを encode できること");
        let (decoded, consumed) = LocProperties::decode(&encoded)
            .expect("encode した音声 Object の LOC プロパティを decode できること");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.timestamp(), Some(1_235));
        assert_eq!(decoded.timescale(), Some(48_000));
        assert_eq!(decoded.audio_config(), Some([0x4Fu8].as_slice()));
        let mut decoded_ids: Vec<u64> = decoded.iter().map(|p| p.prop_id).collect();
        decoded_ids.sort_unstable();
        assert_eq!(
            decoded_ids,
            vec![PROP_IMMUTABLE_PROPERTIES, PROP_TIMESTAMP],
            "decode 後も最上位のプロパティは 0x0B と TIMESTAMP だけであること"
        );
    }

    /// Video Frame Marking の I ビットでキーフレームを判定すること
    #[test]
    fn video_frame_marking_reads_the_i_bit() {
        let mut props = LocProperties::new();
        assert_eq!(props.video_frame_marking_is_keyframe(), None);
        props.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![0xE0]),
        });
        assert_eq!(props.video_frame_marking_is_keyframe(), Some(true));
        let mut props = LocProperties::new();
        props.push(LocProperty {
            prop_id: PROP_VIDEO_FRAME_MARKING,
            value: LocPropertyValue::Bytes(vec![0xC0]),
        });
        assert_eq!(props.video_frame_marking_is_keyframe(), Some(false));
    }
}
