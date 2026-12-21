//! Setup Options エンコーディング (draft-ietf-moq-transport-23 §9.1 (SETUP))
//!
//! Setup Options は Key-Value-Pair 形式で、カウントプレフィックスなし。
//! ペイロード末尾まで KVP を読む。
//! 型番号 (type) が偶数の場合は値が varint、奇数の場合は長さ付きバイト列
//! (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure))。
//! MAX_CONTROL_MESSAGE_SIZE (0x09) は奇数型のため Length 付きバイト列であり、
//! そのバイト列の中身が varint である
//! (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE))。
use crate::{
    error::MessageError,
    message_parameter::{AuthorizationToken, validate_auth_token_uniqueness},
    setup_uri::{SetupUriValidationError, validate_authority, validate_path},
    varint,
};
use alloc::vec::Vec;

/// MAX_CONTROL_MESSAGE_SIZE の既定値 (65535 バイト)
///
/// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE): "If not present, the default
/// value is 65535." peer の SETUP を受信するまでは、SETUP 自体を含めてこの値を使う。
/// 将来 draft 改定で値が変わる可能性がある。
pub const DEFAULT_MAX_CONTROL_MESSAGE_SIZE: u64 = 65_535;

/// MAX_CONTROL_MESSAGE_SIZE に設定できる最小値 (65535 バイト)
///
/// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE): "The value ... MUST be at
/// least 65535." 将来 draft 改定で値が変わる可能性がある。
pub const MIN_MAX_CONTROL_MESSAGE_SIZE: u64 = 65_535;

/// Setup Option Type 群 (draft-ietf-moq-transport-23 §16.4 (Setup Options))
///
/// `PARAM_*` (Message Parameter Type) と同水準の公開定数。利用者が draft の
/// 生数値をベタ書きしなくて済むようにする。値は §16.4 のレジストリ表と 1 対 1 に対応する。
/// 節番号・値は draft 由来であり将来 draft 改定で変わる可能性がある。
/// PATH (0x01)
pub const SETUP_OPTION_PATH: u64 = 0x01;
/// SETUP オプション: AUTHORIZATION_TOKEN (0x03)
pub const SETUP_OPTION_AUTHORIZATION_TOKEN: u64 = 0x03;
/// SETUP オプション: MAX_AUTH_TOKEN_CACHE_SIZE (0x04)
pub const SETUP_OPTION_MAX_AUTH_TOKEN_CACHE_SIZE: u64 = 0x04;
/// SETUP オプション: AUTHORITY (0x05)
pub const SETUP_OPTION_AUTHORITY: u64 = 0x05;
/// SETUP オプション: MAX_FILTER_RANGES (0x06)
pub const SETUP_OPTION_MAX_FILTER_RANGES: u64 = 0x06;
/// SETUP オプション: MOQT_IMPLEMENTATION (0x07)
pub const SETUP_OPTION_MOQT_IMPLEMENTATION: u64 = 0x07;
/// SETUP オプション: MAX_REQUEST_UPDATES (0x08)
pub const SETUP_OPTION_MAX_REQUEST_UPDATES: u64 = 0x08;
/// MAX_CONTROL_MESSAGE_SIZE (0x09)
///
/// draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE)。値は varint であり、
/// 型番号が奇数でも長さ付きバイト列ではない。
pub const SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE: u64 = 0x09;

/// Setup Option 値
///
/// - `VarInt`: 型番号が偶数の Setup Option、および MAX_CONTROL_MESSAGE_SIZE (0x09)
/// - `Bytes`: 型番号が奇数の Setup Option (最大 65535 バイト)
#[derive(Debug, Clone, PartialEq)]
pub enum SetupOptionValue {
    /// varint の Setup Option 値
    ///
    /// 偶数型番号の Setup Option と、奇数型番号でも値が varint と定義された
    /// MAX_CONTROL_MESSAGE_SIZE (0x09) が使う
    /// (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE))。
    VarInt(u64),
    /// 奇数型番号の Setup Option 値 (バイト列、最大 65535 バイト)
    Bytes(Vec<u8>),
    /// AUTHORIZATION_TOKEN (Option Type 0x03) の Token 構造
    /// (draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN))
    AuthorizationToken(AuthorizationToken),
}

/// 単一の Setup Option
#[derive(Debug, Clone, PartialEq)]
pub struct SetupOption {
    /// Setup Option の型番号 (draft-ietf-moq-transport-23 §16.4 (Setup Options))
    pub option_type: u64,
    /// Setup Option の値 (型番号が偶数なら varint、奇数ならバイト列)
    pub value: SetupOptionValue,
}

/// Setup Options リスト (draft-ietf-moq-transport-23 §9.1 (SETUP))
///
/// カウントプレフィックスなしで、エンコード時に `option_type` の昇順にソートして
/// デルタエンコードを適用する。デコード時はバッファ末尾まで KVP を読む。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SetupOptions(Vec<SetupOption>);

impl SetupOptions {
    /// 空の SetupOptions を作成する
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// 末尾に Setup Option を追加する
    pub fn push(&mut self, p: SetupOption) {
        self.0.push(p);
    }

    /// Setup Option 数を返す
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Setup Option が 1 件も含まれない場合に true を返す
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 含まれる Setup Option を挿入順に返す
    ///
    /// ワイヤ上の順序は `encode` が型番号でソートするため、この順序と一致しない。
    pub fn iter(&self) -> impl Iterator<Item = &SetupOption> {
        self.0.iter()
    }

    /// Setup Options をバッファにエンコードする (draft-ietf-moq-transport-23 §9.1 (SETUP))
    ///
    /// カウントプレフィックスなし。デルタエンコードされた KVP を直接書き出す。
    ///
    /// draft-ietf-moq-transport-23 §9.1 (SETUP): AUTHORIZATION_TOKEN 以外の同一 Option Type の
    /// 重複送信は禁止されている。重複がある場合は `InvalidParameter` を返す。
    ///
    /// 注意: この関数はワイヤフォーマットのエンコードのみを行う。
    /// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY) / §9.1.2 (PATH) が要求する以下の検証は上位層で行うこと:
    /// - PATH / AUTHORITY は client のみが送信可能 (server からの送信は MUST NOT)
    /// - WebTransport 使用時は PATH / AUTHORITY を送信してはならない (MUST NOT)
    ///
    /// # Errors
    ///
    /// - 同一 Option Type の重複、型と値形式の不整合: `InvalidParameter`
    /// - MAX_CONTROL_MESSAGE_SIZE が 65535 未満
    ///   (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE)): `InvalidField`
    /// - AUTHORIZATION_TOKEN の (Token Type, Token Value) 重複: `MalformedAuthToken`
    /// - SETUP で許可されない AUTHORIZATION_TOKEN (DELETE / USE_ALIAS): `RoleViolation`
    /// - 値長が 2^16-1 バイトを超える Setup Option 値
    ///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure)): `FieldLengthExceeded`
    pub fn encode(&self, buf: &mut Vec<u8>) -> Result<(), MessageError> {
        let mut sorted = self.0.clone();
        sorted.sort_by_key(|p| p.option_type);

        // draft-ietf-moq-transport-23 §9.1 (SETUP): 同一 Option Type の重複送信禁止
        // AUTHORIZATION_TOKEN (0x03) は複数回出現が許可されている
        for window in sorted.windows(2) {
            if window[0].option_type == window[1].option_type
                && window[0].option_type != SETUP_OPTION_AUTHORIZATION_TOKEN
            {
                return Err(MessageError::InvalidParameter);
            }
        }

        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): AUTHORIZATION_TOKEN の
        // (Token Type, Token Value) は alias 解決後に一意でなければならない
        validate_auth_token_uniqueness(sorted.iter().filter_map(|p| {
            if p.option_type == SETUP_OPTION_AUTHORIZATION_TOKEN
                && let SetupOptionValue::AuthorizationToken(ref token) = p.value
            {
                Some(token)
            } else {
                None
            }
        }))?;

        // MAX_CONTROL_MESSAGE_SIZE の値は書き込み前に検証する。書き込み途中でエラーを返すと
        // 呼び出し側が受け取る buf に中途半端なバイト列が残るため
        // (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE): "MUST be at least
        // 65535")。
        for option in &sorted {
            if option.option_type == SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE
                && let SetupOptionValue::VarInt(v) = &option.value
                && *v < MIN_MAX_CONTROL_MESSAGE_SIZE
            {
                return Err(MessageError::InvalidField(
                    "MAX_CONTROL_MESSAGE_SIZE is less than 65535",
                ));
            }
        }

        let mut prev_type: u64 = 0;
        for option in &sorted {
            // draft-ietf-moq-transport-23 §9.1 (SETUP): 偶数型は varint、奇数型は長さ付きバイト列
            // 型と値形式の整合性を検証する。
            // AUTHORIZATION_TOKEN (0x03) は Token 構造専用であり、生バイト列の Bytes
            // variant は受理しない (decode が常に AuthorizationToken を返すこととの対称のため)。
            match (&option.value, option.option_type) {
                (SetupOptionValue::VarInt(_), t) if t % 2 == 0 => {}
                // draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE):
                // 型番号 0x09 は奇数型のため KVP の Length を持つが、値の中身は varint である
                (SetupOptionValue::VarInt(_), SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE) => {}
                (SetupOptionValue::AuthorizationToken(_), SETUP_OPTION_AUTHORIZATION_TOKEN) => {}
                (SetupOptionValue::Bytes(_), t)
                    if t % 2 == 1
                        && t != SETUP_OPTION_AUTHORIZATION_TOKEN
                        && t != SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE => {}
                _ => return Err(MessageError::InvalidParameter),
            }
            crate::kvp::encode_delta_key(prev_type, option.option_type, buf);
            match &option.value {
                SetupOptionValue::VarInt(v) => {
                    if option.option_type == SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE {
                        // draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE):
                        // 型番号 0x09 は奇数型のため §8.3 (Key-Value-Pair Structure) の規則に
                        // 従って Length を付け、その中身を varint として書く
                        let mut value = Vec::new();
                        varint::encode(*v, &mut value);
                        varint::encode(value.len() as u64, buf);
                        buf.extend_from_slice(&value);
                    } else {
                        varint::encode(*v, buf);
                    }
                }
                SetupOptionValue::Bytes(bytes) => {
                    // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長上限は 2^16-1 バイト
                    if bytes.len() > 65535 {
                        return Err(MessageError::FieldLengthExceeded(
                            "setup option value too long",
                        ));
                    }
                    varint::encode(bytes.len() as u64, buf);
                    buf.extend_from_slice(bytes);
                }
                SetupOptionValue::AuthorizationToken(token) => {
                    // draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN):
                    // SETUP で DELETE / USE_ALIAS は ROLE_VIOLATION
                    token.validate_setup_scope()?;
                    // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長上限は 2^16-1 バイト
                    let bytes = token.encode_to_bytes();
                    if bytes.len() > 65535 {
                        return Err(MessageError::FieldLengthExceeded(
                            "setup option value too long",
                        ));
                    }
                    varint::encode(bytes.len() as u64, buf);
                    buf.extend_from_slice(&bytes);
                }
            }
            prev_type = option.option_type;
        }
        Ok(())
    }

    /// バッファの先頭から末尾まで Setup Options をデコードし `SetupOptions` を返す
    /// (draft-ietf-moq-transport-23 §9.1 (SETUP))
    ///
    /// カウントプレフィックスなし。バッファ末尾まで KVP を読む。完全な Setup Options ブロック
    /// (メッセージ payload の残り全体) を受け取る前提である。
    ///
    /// 注意: この関数はワイヤフォーマットのデコードのみを行う。
    /// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY) / §9.1.2 (PATH) が要求する以下の検証は上位層で行うこと:
    /// - server から PATH / AUTHORITY を受信した場合は INVALID_PATH / INVALID_AUTHORITY で閉じる
    /// - WebTransport 上で PATH / AUTHORITY を受信した場合は INVALID_PATH / INVALID_AUTHORITY で閉じる
    ///
    /// # Errors
    ///
    /// - SETUP で許可されない AUTHORIZATION_TOKEN (DELETE / USE_ALIAS): `RoleViolation`
    /// - 2^16-1 バイトを超える値長
    ///   (draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure)): `FieldLengthExceeded`
    /// - 既知の Setup Option 型の重複: `InvalidField`
    /// - KVP Type の delta オーバーフロー: `DeltaEncodingOverflow`
    /// - AUTHORIZATION_TOKEN の (Token Type, Token Value) 重複: `MalformedAuthToken`
    /// - MAX_CONTROL_MESSAGE_SIZE が 65535 未満
    ///   (draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE)): `InvalidField`
    /// - MAX_CONTROL_MESSAGE_SIZE の Length と varint のバイト数が一致しない、または
    ///   Length の中身が varint として復号できない (§8.3 の MUST): `MalformedKeyValue`
    /// - AUTHORIZATION_TOKEN の Token 構造が不正な場合 (未知の Alias Type など):
    ///   `MalformedAuthToken`
    /// - 奇数型の値で Length varint は読めるが宣言長が残りバッファを超える場合 (Type を理解した
    ///   うえで Length/Value が直列化と一致しないため §8.3 の MUST): `MalformedKeyValue`
    /// - delta key / Type / Length / 偶数型の値の varint が途中で切れている場合: `UnexpectedEof`
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), MessageError> {
        let mut pos = 0;
        let mut options = Vec::new();
        let mut prev_type: u64 = 0;

        while pos < buf.len() {
            // delta==0 の重複は parameter では検出しない (AUTHORIZATION_TOKEN の重複が許容され、
            // 重複検出は post-loop で行うため delta は使わない)
            let (option_type, _) = crate::kvp::decode_delta_key(prev_type, buf, &mut pos)?;

            let value = if option_type == SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE {
                // draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE):
                // 型番号 0x09 は奇数型のため §8.3 (Key-Value-Pair Structure) の規則に従って
                // Length 付きバイト列であり、そのバイト列の中身が varint である
                let (len, n) = varint::decode(&buf[pos..])?;
                pos += n;
                if len > 65535 {
                    return Err(MessageError::FieldLengthExceeded(
                        "setup option value too long",
                    ));
                }
                let len = varint::checked_len(len, buf[pos..].len()).map_err(|_| {
                    MessageError::MalformedKeyValue(
                        "setup option value length exceeds remaining buffer",
                    )
                })?;
                let value = &buf[pos..pos + len];
                pos += len;
                // Type を理解したうえで Length/Value が直列化と一致しない場合は
                // MALFORMED_KEY_VALUE (§8.3 の MUST)
                let (v, consumed) = varint::decode(value).map_err(|_| {
                    MessageError::MalformedKeyValue(
                        "MAX_CONTROL_MESSAGE_SIZE value is not a variable-length integer",
                    )
                })?;
                if consumed != len {
                    return Err(MessageError::MalformedKeyValue(
                        "MAX_CONTROL_MESSAGE_SIZE value length does not match the varint",
                    ));
                }
                if v < MIN_MAX_CONTROL_MESSAGE_SIZE {
                    return Err(MessageError::InvalidField(
                        "MAX_CONTROL_MESSAGE_SIZE is less than 65535",
                    ));
                }
                SetupOptionValue::VarInt(v)
            } else if option_type % 2 == 0 {
                // 偶数型: varint 値
                let (v, n) = varint::decode(&buf[pos..])?;
                pos += n;
                SetupOptionValue::VarInt(v)
            } else {
                // 奇数型: 長さ付きバイト列
                let (len, n) = varint::decode(&buf[pos..])?;
                pos += n;
                if len > 65535 {
                    return Err(MessageError::FieldLengthExceeded(
                        "setup option value too long",
                    ));
                }
                // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): Type を理解した
                // うえで Length/Value が直列化と一致しない場合は MALFORMED_KEY_VALUE。
                // `varint::checked_len` は他の用途と共有しているため、ここで文脈に応じた
                // variant へ写す。
                let len = varint::checked_len(len, buf[pos..].len()).map_err(|_| {
                    MessageError::MalformedKeyValue(
                        "setup option value length exceeds remaining buffer",
                    )
                })?;
                let bytes = buf[pos..pos + len].to_vec();
                pos += len;

                if option_type == SETUP_OPTION_AUTHORIZATION_TOKEN {
                    // draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN): Message Parameter の AUTHORIZATION_TOKEN と
                    // 機能的に等価。Token 構造としてデコードする。
                    // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
                    // デコード失敗時は MALFORMED_AUTH_TOKEN
                    let token = AuthorizationToken::decode(&bytes)?;
                    // draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN):
                    // SETUP で DELETE / USE_ALIAS を受信した場合は ROLE_VIOLATION
                    token.validate_setup_scope()?;
                    SetupOptionValue::AuthorizationToken(token)
                } else {
                    SetupOptionValue::Bytes(bytes)
                }
            };

            options.push(SetupOption { option_type, value });
            prev_type = option_type;
        }

        // draft-ietf-moq-transport-23 §9.1 (SETUP): 同一 Option Type の重複送信禁止
        // AUTHORIZATION_TOKEN (0x03) は複数回出現が許可されている
        // 未知オプションの重複は許容する
        // デルタエンコーディングにより options は type 昇順で並んでいる
        // PATH, MAX_AUTH_TOKEN_CACHE_SIZE, AUTHORITY, MAX_FILTER_RANGES, MOQT_IMPLEMENTATION,
        // MAX_REQUEST_UPDATES, MAX_CONTROL_MESSAGE_SIZE
        let known_types: &[u64] = &[
            SETUP_OPTION_PATH,
            SETUP_OPTION_MAX_AUTH_TOKEN_CACHE_SIZE,
            SETUP_OPTION_AUTHORITY,
            SETUP_OPTION_MAX_FILTER_RANGES,
            SETUP_OPTION_MOQT_IMPLEMENTATION,
            SETUP_OPTION_MAX_REQUEST_UPDATES,
            SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE,
        ];
        for window in options.windows(2) {
            if window[0].option_type == window[1].option_type
                && known_types.contains(&window[0].option_type)
            {
                return Err(MessageError::InvalidField(
                    "duplicate known setup option type",
                ));
            }
        }

        // draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression): AUTHORIZATION_TOKEN の
        // (Token Type, Token Value) は alias 解決後に一意でなければならない
        validate_auth_token_uniqueness(options.iter().filter_map(|p| {
            if p.option_type == SETUP_OPTION_AUTHORIZATION_TOKEN
                && let SetupOptionValue::AuthorizationToken(ref token) = p.value
            {
                Some(token)
            } else {
                None
            }
        }))?;

        Ok((Self(options), pos))
    }

    /// SETUP オプション: PATH を返す (type 0x01, draft-ietf-moq-transport-23 §9.1 (SETUP))
    pub fn path(&self) -> Option<&[u8]> {
        self.find_bytes(SETUP_OPTION_PATH)
    }

    /// すべての AUTHORIZATION_TOKEN (type 0x03) を返す
    ///
    /// draft-ietf-moq-transport-23 §9.1.4 (AUTHORIZATION TOKEN): SETUP で複数の Token を指定できる
    pub fn authorization_tokens(&self) -> Vec<&AuthorizationToken> {
        self.0
            .iter()
            .filter_map(|p| {
                if p.option_type == SETUP_OPTION_AUTHORIZATION_TOKEN
                    && let SetupOptionValue::AuthorizationToken(ref t) = p.value
                {
                    Some(t)
                } else {
                    None
                }
            })
            .collect()
    }

    /// SETUP オプション: MAX_AUTH_TOKEN_CACHE_SIZE を返す (type 0x04, draft-ietf-moq-transport-23 §9.1 (SETUP))
    pub fn max_auth_token_cache_size(&self) -> Option<u64> {
        self.find_varint(SETUP_OPTION_MAX_AUTH_TOKEN_CACHE_SIZE)
    }

    /// SETUP オプション: AUTHORITY を返す (type 0x05, draft-ietf-moq-transport-23 §9.1 (SETUP))
    pub fn authority(&self) -> Option<&[u8]> {
        self.find_bytes(SETUP_OPTION_AUTHORITY)
    }

    /// SETUP Option: MOQT_IMPLEMENTATION (type 0x07) の実装名を返す
    ///
    /// draft-ietf-moq-transport-23 §9.1.5 (MOQT IMPLEMENTATION): 実装名とメジャーバージョンを
    /// 表す文字列である。未指定なら `None`。
    pub fn moqt_implementation(&self) -> Option<&[u8]> {
        self.0.iter().find_map(|option| {
            if option.option_type == SETUP_OPTION_MOQT_IMPLEMENTATION
                && let SetupOptionValue::Bytes(bytes) = &option.value
            {
                Some(bytes.as_slice())
            } else {
                None
            }
        })
    }

    /// SETUP Option: MAX_REQUEST_UPDATES (type 0x08, draft-ietf-moq-transport-23 §9.1.7 (MAX_REQUEST_UPDATES))
    ///
    /// デフォルト値 0 は無制限を意味する。
    pub fn max_request_updates(&self) -> Option<u64> {
        self.find_varint(SETUP_OPTION_MAX_REQUEST_UPDATES)
    }

    /// SETUP Option: MAX_FILTER_RANGES (type 0x06, draft-ietf-moq-transport-23 §9.1.6 (MAX FILTER RANGES))
    ///
    /// デフォルト値 0 は Range Filter の送信を禁止する。
    pub fn max_filter_ranges(&self) -> Option<u64> {
        self.find_varint(SETUP_OPTION_MAX_FILTER_RANGES)
    }

    /// SETUP Option: MAX_CONTROL_MESSAGE_SIZE
    /// (type 0x09, draft-ietf-moq-transport-23 §9.1.8 (MAX_CONTROL_MESSAGE_SIZE))
    ///
    /// 自側が受信を許容する制御メッセージの最大長 (バイト)。省略時は
    /// [`DEFAULT_MAX_CONTROL_MESSAGE_SIZE`] (65535) を適用する。値は 65535 以上でなければ
    /// ならない (encode / decode が `InvalidField` で拒否する)。
    /// 大きな値を受信上限に設定する場合、transport のストリームごとのフロー制御窓を
    /// ヘッダ込みの 1 メッセージ以上に設定すること
    /// (draft-ietf-moq-transport-23 §15.5 (Resource Exhaustion))。
    pub fn max_control_message_size(&self) -> Option<u64> {
        self.find_varint(SETUP_OPTION_MAX_CONTROL_MESSAGE_SIZE)
    }

    /// 偶数型 Setup Option から varint 値を取得する
    fn find_varint(&self, option_type: u64) -> Option<u64> {
        for p in &self.0 {
            if p.option_type == option_type
                && let SetupOptionValue::VarInt(v) = p.value
            {
                return Some(v);
            }
        }
        None
    }

    /// 奇数型 Setup Option からバイト列を取得する
    fn find_bytes(&self, option_type: u64) -> Option<&[u8]> {
        for p in &self.0 {
            if p.option_type == option_type
                && let SetupOptionValue::Bytes(ref v) = p.value
            {
                return Some(v);
            }
        }
        None
    }

    pub(crate) fn validate_uri_format(&self) -> Result<(), SetupUriValidationError> {
        if let Some(path) = self.path() {
            validate_path(path)?;
        }
        if let Some(authority) = self.authority() {
            validate_authority(authority)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// IPv6 リテラルを含む AUTHORITY が `validate_uri_format` を通ること
    ///
    /// draft-ietf-moq-transport-23 §9.1.1 (AUTHORITY): 違反時は
    /// MALFORMED_AUTHORITY で閉じるため、正当な値はここで受理される必要がある。
    #[test]
    fn authority_with_ipv6_literal_is_accepted() {
        let mut options = SetupOptions::new();
        options.push(SetupOption {
            option_type: SETUP_OPTION_AUTHORITY,
            value: SetupOptionValue::Bytes(
                b"[0000:0000:0000:0000:0000:ffff:255.255.255.255]:4433".to_vec(),
            ),
        });
        options
            .validate_uri_format()
            .expect("45 文字の IPv4-mapped 表記は受理されること");

        let mut invalid = SetupOptions::new();
        invalid.push(SetupOption {
            option_type: SETUP_OPTION_AUTHORITY,
            value: SetupOptionValue::Bytes(b"[1:::2]:4433".to_vec()),
        });
        assert!(
            invalid.validate_uri_format().is_err(),
            "不正な IPv6 リテラルは拒否されること"
        );
    }
}

/// client が送る SETUP の基本 Setup Options を構築する
///
/// draft-ietf-moq-transport-23 §9.1 (SETUP) に基づき、MOQT IMPLEMENTATION (0x07) を常に含める。
/// PATH (0x01) と AUTHORITY (0x05) は QUIC 接続時にのみ含め、WebTransport 使用時は
/// §9.1.1 (AUTHORITY) / §9.1.2 (PATH) の MUST NOT により `None` を渡す。
///
/// `cat_tokens` は URL の MSF fragment から取り出した C4M 認可トークンであり、各要素を
/// AUTHORIZATION_TOKEN (0x03) として含める。空の場合は含めない。この関数はトークンの
/// バイト列を運ぶだけで、デコード・署名検証・認可は行わない。
///
/// `max_filter_ranges` は SETUP の MAX_FILTER_RANGES (0x06) に載せる上限である。
/// `Some(n)` のとき option を n で載せ、`None` のときは載せない。n は 1 つの
/// SUBSCRIBE / SUBSCRIBE_TRACKS / FETCH に対する全 Range Filter の Range 総数で、
/// FILL_PARAMETERS 内側の Range Filter も含む。
pub fn build_client_setup_options(
    path: Option<&str>,
    authority: Option<&str>,
    impl_name: &str,
    cat_tokens: &[Vec<u8>],
    max_filter_ranges: Option<u64>,
) -> SetupOptions {
    let mut options = SetupOptions::new();
    if let Some(path) = path {
        options.push(SetupOption {
            option_type: SETUP_OPTION_PATH,
            value: SetupOptionValue::Bytes(path.as_bytes().to_vec()),
        });
    }
    if let Some(authority) = authority {
        options.push(SetupOption {
            option_type: SETUP_OPTION_AUTHORITY,
            value: SetupOptionValue::Bytes(authority.as_bytes().to_vec()),
        });
    }
    options.push(SetupOption {
        option_type: SETUP_OPTION_MOQT_IMPLEMENTATION,
        value: SetupOptionValue::Bytes(impl_name.as_bytes().to_vec()),
    });
    if let Some(max_filter_ranges) = max_filter_ranges {
        options.push(SetupOption {
            option_type: SETUP_OPTION_MAX_FILTER_RANGES,
            value: SetupOptionValue::VarInt(max_filter_ranges),
        });
    }
    for token_value in cat_tokens {
        options.push(SetupOption {
            option_type: SETUP_OPTION_AUTHORIZATION_TOKEN,
            value: SetupOptionValue::AuthorizationToken(AuthorizationToken::cat_use_value(
                token_value,
            )),
        });
    }
    options
}

#[cfg(test)]
mod setup_builder_tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    /// SETUP に C4M トークンを AUTHORIZATION_TOKEN (Token Type CAT) として含める
    #[test]
    fn client_setup_options_include_c4m_authorization_tokens() {
        let url =
            crate::moqt_uri::parse_url("moqt://example.com/app#msf:moq-example--video&cat=AQID")
                .expect("URL のパースに成功すること");
        let options = build_client_setup_options(
            Some(&url.path),
            Some(&url.authority),
            "impl",
            &url.cat_tokens,
            None,
        );
        assert_eq!(
            options.authorization_tokens(),
            vec![&crate::message_parameter::AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])]
        );
        // PATH option の値そのものを確認する
        assert_eq!(options.path(), Some(b"/app".as_slice()));

        // ワイヤ形式でも USE_VALUE / CAT として往復することを確認する
        let mut encoded = Vec::new();
        options
            .encode(&mut encoded)
            .expect("SETUP option のエンコードに成功すること");
        let (decoded, _) =
            SetupOptions::decode(&encoded).expect("SETUP option のデコードに成功すること");
        assert_eq!(
            decoded.authorization_tokens(),
            vec![&crate::message_parameter::AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])]
        );
    }

    /// C4M トークン無しでは AUTHORIZATION_TOKEN を含めない
    #[test]
    fn client_setup_options_omit_authorization_token_without_tokens() {
        let options =
            build_client_setup_options(Some("/app"), Some("example.com"), "impl", &[], None);
        assert!(options.authorization_tokens().is_empty());
    }

    /// MAX_FILTER_RANGES を指定したときだけ SETUP に載せる
    #[test]
    fn client_setup_options_include_max_filter_ranges_when_specified() {
        let options =
            build_client_setup_options(Some("/app"), Some("example.com"), "impl", &[], Some(16));
        assert_eq!(
            options.max_filter_ranges(),
            Some(16),
            "指定した MAX_FILTER_RANGES が SETUP に載ること"
        );
    }

    /// MAX_FILTER_RANGES を指定しないときは SETUP に載せない
    #[test]
    fn client_setup_options_omit_max_filter_ranges_when_unspecified() {
        let options =
            build_client_setup_options(Some("/app"), Some("example.com"), "impl", &[], None);
        assert_eq!(
            options.max_filter_ranges(),
            None,
            "未指定の MAX_FILTER_RANGES は SETUP に載らないこと"
        );
    }
}
