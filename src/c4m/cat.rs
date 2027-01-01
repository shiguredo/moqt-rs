//! CAT (Common Access Token) のクレームとトークン
//!
//! CTA-5007-B の CAT を CWT (RFC 8392) のクレームとして扱い、draft-ietf-moq-c4m-02 の
//! `moqt` / `moqt-reval` クレームなどを加えたトークンの発行と検証を提供する。
//!
//! 直列化は 2 種類を扱う。
//!
//! - COSE: CWT タグ 61 + COSE_Sign1 (タグ 18) / COSE_Mac0 (タグ 17)。RFC 8392 /
//!   RFC 9052 の形式で、署名対象は `Sig_structure` / `MAC_structure` である。
//!   draft-ietf-moq-c4m-02 付録 A.3 のベクタは CWT タグを付けない COSE 構造である
//! - compact: `base64url(protected).base64url(claims).base64url(signature)`。
//!   旧 draft-ietf-moq-c4m-01 付録 A のテストベクタの形式で、署名対象は ASCII の
//!   `protected.claims` である。互換 API であり、新しい実装では COSE 形式を使う
//!
//! CTA-5007-B 本体は有償仕様のため、クレームキーは IANA の CWT Claims レジストリと
//! IANA の CWT Confirmation Methods レジストリ、および draft-ietf-moq-c4m-02 付録 A の
//! テストベクタに従う。旧 draft-01 のベクタは compact 形式と key 3 の互換テストにだけ
//! 使う。
//!
//! bearer トークンの接続束縛 (draft-ietf-moq-c4m-02 §3 / §7.2) は、受信者が所有する
//! [`BearerReplayCache`] と [`CatToken::verify_bearer`] で扱う。Sans I/O を保つため、
//! 接続識別子と時刻はすべて呼び出し側から渡す。

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use hashbrown::{HashMap, HashSet};

use super::cbor::{self, CborError, Value};
use super::cose::{
    Algorithm, CoseEncodingOptions, CoseError, CoseMac0, CoseMessage, CoseSign1, HEADER_ALGORITHM,
    HEADER_KEY_ID, HEADER_TYPE, Header, KeyId,
};
use super::crypto::{CoseCrypto, CoseKey, CryptoError};
use super::replay::{Deadline, evict_expired};
use super::{C4mError, CLAIM_MOQT, CLAIM_MOQT_REVAL, CatDpop, MoqtAction, MoqtClaim, number_value};

/// CWT の `iss` (RFC 8392 §3.1.1)
pub const CLAIM_ISSUER: i64 = 1;

/// CWT の `sub` (RFC 8392 §3.1.2)
pub const CLAIM_SUBJECT: i64 = 2;

/// CWT の `aud` (RFC 8392 §3.1.3)
pub const CLAIM_AUDIENCE: i64 = 3;

/// CWT の `exp` (RFC 8392 §3.1.4)
pub const CLAIM_EXPIRATION: i64 = 4;

/// CWT の `nbf` (RFC 8392 §3.1.5)
pub const CLAIM_NOT_BEFORE: i64 = 5;

/// CWT の `iat` (RFC 8392 §3.1.6)
pub const CLAIM_ISSUED_AT: i64 = 6;

/// CWT の `cti` (RFC 8392 §3.1.7)
pub const CLAIM_CWT_ID: i64 = 7;

/// CWT の `cnf` (RFC 8747)
pub const CLAIM_CONFIRMATION: i64 = 8;

/// CAT の `catreplay` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_REPLAY: i64 = 308;

/// CAT の `catpor` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_PROBABILITY_OF_REJECTION: i64 = 309;

/// CAT の `catv` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_VERSION: i64 = 310;

/// CAT の `catnip` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_NETWORK_IP: i64 = 311;

/// CAT の `catu` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_URI: i64 = 312;

/// CAT の `catm` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_METHOD: i64 = 313;

/// CAT の `catalpn` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_ALPN: i64 = 314;

/// CAT の `cath` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_HEADER: i64 = 315;

/// CAT の `catgeoiso3166` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_GEO_ISO3166: i64 = 316;

/// CAT の `catgeocoord` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_GEO_COORD: i64 = 317;

/// CAT の `catgeoalt` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_GEO_ALT: i64 = 318;

/// CAT の `cattpk` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_TLS_PUBLIC_KEY: i64 = 319;

/// CAT の `catifdata` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_IF_DATA: i64 = 320;

/// CAT の `catdpop` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_DPOP: i64 = 321;

/// CAT の `catif` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_IF: i64 = 322;

/// CAT の `catr` (IANA CWT Claims レジストリ、CTA-5007)
pub const CLAIM_CAT_RENEWAL: i64 = 323;

/// `cnf` の `jkt` (JWK サムプリント) の confirmation key
///
/// IANA の CWT Confirmation Methods レジストリに CTA が登録した値 (323)。
pub const CONFIRMATION_JWK_THUMBPRINT: i64 = 323;

/// `cnf` の `COSE_Key` (確認用の公開鍵) の confirmation key
///
/// RFC 8747 §3.1 Table 1 / §3.2 の値 (1)。draft-ietf-moq-c4m-02 §4.2 の DPoP proof は
/// `kccs` の `cnf` にこの confirmation method でクライアントの公開鍵を入れる。
pub const CONFIRMATION_COSE_KEY: i64 = 1;

/// `cnf` の `Encrypted_COSE_Key` (暗号化された確認用の鍵) の confirmation key
///
/// RFC 8747 §3.1 Table 1 の値 (2)。RFC 8747 §3.1 は `COSE_Key` と
/// `Encrypted_COSE_Key` を同時に 2 つ以上含めてはならないと定める。
pub const CONFIRMATION_ENCRYPTED_COSE_KEY: i64 = 2;

/// `cnf` の `ckt` (COSE Key Thumbprint) の confirmation key
///
/// RFC 8747 §7.2 が確立した IANA の CWT Confirmation Methods レジストリに RFC 9679
/// §8 が登録した値 (5)。RFC 9679 §5.6 は `ckt` の使い方を説明する。draft-ietf-moq-c4m-02
/// §4.1 は、DPoP proof が COSE_Key で鍵を運ぶため、`cnf` にこの confirmation method で
/// クライアントの公開鍵の COSE Key Thumbprint を入れることを推奨している。
pub const CONFIRMATION_COSE_KEY_THUMBPRINT: i64 = 5;

/// `ckt` の SHA-256 サムプリントの長さ (バイト)
///
/// RFC 9679 §8 の登録内容が COSE Key SHA-256 Thumbprint であり、RFC 9679 §3 は
/// SHA-256 のサポートを MUST とする。draft-ietf-moq-c4m-02 §4.2.1 の例も 32 バイトで
/// ある。
const COSE_KEY_THUMBPRINT_SHA256_LENGTH: usize = 32;

/// draft-ietf-moq-c4m-01 のベクタが `jkt` に使う confirmation key
///
/// 付録 A.4 のベクタは 3 を使うが、IANA の CWT Confirmation Methods レジストリでは
/// 3 は `kid` (RFC 8747 §3.4) である。値の解釈は
/// [`ConfirmationKey3Interpretation`] で決まり、既定
/// ([`ConfirmationKey3Interpretation::IanaKid`]) では `kid` として扱う。旧 JWT 形式の
/// DPoP proof の鍵束縛でこの値を `jkt` として使う場合は
/// [`ConfirmationKey3Interpretation::C4mDraftJkt`] を明示する。CWT 形式の鍵束縛は
/// 323 だけを扱い、3 は使わない。発行は [`CONFIRMATION_JWK_THUMBPRINT`] を既定とする。
pub const CONFIRMATION_C4M_DRAFT_JWK_THUMBPRINT: i64 = 3;

/// MOQT の Auth Token Type (CAT) (draft-ietf-moq-c4m-02 §8.2.1)
pub const MOQT_AUTH_TOKEN_TYPE_CAT: u64 = 0x01;

/// CAT の COSE ヘッダの `typ` の値
///
/// draft-ietf-moq-c4m-02 付録 A のテストベクタが protected ヘッダに置く値。
/// [`VerifyOptions::expected_type`] に渡して検証できる。
pub const CAT_CONTENT_TYPE: &str = "CAT";

/// CAT のトークン直列化
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenFormat {
    /// 旧 draft-ietf-moq-c4m-01 付録 A の compact 形式 (互換 API)
    Compact,
    /// COSE_Sign1 (タグ 18) の COSE 形式
    CoseSign1,
    /// COSE_Mac0 (タグ 17) の COSE 形式
    CoseMac0,
}

/// `cnf` の confirmation key 3 の解釈
///
/// RFC 8747 §3.4 / §7.2 は IANA の CWT Confirmation Methods レジストリの値 3 を
/// `kid` (Key Identifier) と定義する。一方、draft-ietf-moq-c4m-01 §3.1.1 と付録 A.4 は
/// key 3 を `jkt` (JWK サムプリント) として使う。wire 上はどちらもバイト文字列で
/// 区別できないため、どちらの解釈で検証するかを検証 API の呼び出し側が明示する。
///
/// 既定は IANA の登録に従う [`ConfirmationKey3Interpretation::IanaKid`] である。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConfirmationKey3Interpretation {
    /// RFC 8747 §3.4 に従い、confirmation key 3 を `kid` として扱う (既定)
    #[default]
    IanaKid,
    /// draft-ietf-moq-c4m-01 §3.1.1 / 付録 A.4 に従い、confirmation key 3 を `jkt`
    /// として扱う (旧 JWT 形式の proof との互換用)
    C4mDraftJkt,
}

/// `cnf` (confirmation) クレーム (RFC 8747 / RFC 9679 / CTA-5007-B)
///
/// `ckt` (RFC 9679 の COSE Key Thumbprint) と `jkt` (RFC 7638 の JWK サムプリント) を
/// 型付きで保持する。confirmation key 3 は IANA では `kid` であり、draft-ietf-moq-c4m-01
/// のベクタだけが `jkt` として使うため、生値を保持して解釈を
/// [`ConfirmationKey3Interpretation`] に委ねる。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Confirmation {
    /// IANA 登録の `jkt` (confirmation key 323) の値
    pub jwk_thumbprint: Option<Vec<u8>>,
    /// IANA 登録の `ckt` (confirmation key 5) の値
    ///
    /// RFC 9679 §3 の COSE Key Thumbprint を SHA-256 で計算した 32 バイトである。
    pub cose_key_thumbprint: Option<Vec<u8>>,
    /// confirmation key 3 の生値
    ///
    /// IANA の CWT Confirmation Methods レジストリでは 3 は `kid` (RFC 8747 §3.4) で
    /// ある。draft-ietf-moq-c4m-01 §3.1.1 と付録 A.4 のベクタは 3 を `jkt` として使う。
    /// wire 上はどちらもバイト文字列で区別できないため、生値を保持し、意味の解釈は
    /// [`Confirmation::jkt_with`] と [`Confirmation::kid`] に
    /// [`ConfirmationKey3Interpretation`] を渡して行う。
    pub confirmation_key_3: Option<Vec<u8>>,
    /// 解釈しなかった confirmation の値
    pub raw: Vec<(Value, Value)>,
}

impl Confirmation {
    /// `cnf` をデコードする
    ///
    /// `ckt` (5) は bstr で、SHA-256 のサムプリント長 (32 バイト) でなければ拒否する。
    /// それ以外の長さは [`CatError::InvalidCoseKeyThumbprintLength`] を返す。
    /// `cnf` が単一の proof-of-possession 鍵だけを表さない場合は
    /// [`CatError::MultipleConfirmationKeys`] を返す (RFC 8747 §3.1)。
    pub fn decode(value: &Value) -> Result<Self, CatError> {
        let entries = value.as_map().ok_or(CatError::UnexpectedType("cnf"))?;
        let mut confirmation = Self::default();
        for (key, entry) in entries {
            match key.as_int() {
                Some(CONFIRMATION_JWK_THUMBPRINT) => {
                    confirmation.jwk_thumbprint = Some(
                        entry
                            .as_bytes()
                            .ok_or(CatError::UnexpectedType("jkt"))?
                            .to_vec(),
                    );
                }
                Some(CONFIRMATION_COSE_KEY_THUMBPRINT) => {
                    let thumbprint = entry.as_bytes().ok_or(CatError::UnexpectedType("ckt"))?;
                    // ハッシュ関数は値から判別できないため、この実装が扱う SHA-256 の
                    // 長さだけを受理する。他のハッシュ長を解釈しないことで、長さの
                    // 取り違えを比較の失敗ではなく入力の拒否として扱う
                    if thumbprint.len() != COSE_KEY_THUMBPRINT_SHA256_LENGTH {
                        return Err(CatError::InvalidCoseKeyThumbprintLength(thumbprint.len()));
                    }
                    confirmation.cose_key_thumbprint = Some(thumbprint.to_vec());
                }
                Some(CONFIRMATION_C4M_DRAFT_JWK_THUMBPRINT) => {
                    confirmation.confirmation_key_3 = Some(
                        entry
                            .as_bytes()
                            .ok_or(CatError::UnexpectedType("confirmation key 3"))?
                            .to_vec(),
                    );
                }
                _ => confirmation.raw.push((key.clone(), entry.clone())),
            }
        }
        confirmation.validate_single_proof_of_possession_key()?;
        Ok(confirmation)
    }

    /// `cnf` をエンコードする
    ///
    /// `ckt` は RFC 9679 §3 の SHA-256 サムプリントとして 32 バイトでなければならない
    /// (§8 の登録は COSE Key SHA-256 Thumbprint)。不正な長さの値を持つ `Confirmation`
    /// はエラーを返す。
    /// `cnf` が単一の proof-of-possession 鍵だけを表さない場合は
    /// [`CatError::MultipleConfirmationKeys`] を返す (RFC 8747 §3.1)。
    pub fn encode(&self) -> Result<Value, CatError> {
        self.validate_single_proof_of_possession_key()?;
        if let Some(ckt) = &self.cose_key_thumbprint
            && ckt.len() != COSE_KEY_THUMBPRINT_SHA256_LENGTH
        {
            return Err(CatError::InvalidCoseKeyThumbprintLength(ckt.len()));
        }
        let mut entries = Vec::new();
        if let Some(jkt) = &self.jwk_thumbprint {
            entries.push((
                Value::integer(CONFIRMATION_JWK_THUMBPRINT),
                Value::ByteString(jkt.clone()),
            ));
        }
        if let Some(ckt) = &self.cose_key_thumbprint {
            entries.push((
                Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
                Value::ByteString(ckt.clone()),
            ));
        }
        if let Some(confirmation_key_3) = &self.confirmation_key_3 {
            entries.push((
                Value::integer(CONFIRMATION_C4M_DRAFT_JWK_THUMBPRINT),
                Value::ByteString(confirmation_key_3.clone()),
            ));
        }
        for (key, value) in &self.raw {
            if key.as_int() == Some(CONFIRMATION_COSE_KEY_THUMBPRINT) {
                let length = value
                    .as_bytes()
                    .ok_or(CatError::UnexpectedType("ckt"))?
                    .len();
                if length != COSE_KEY_THUMBPRINT_SHA256_LENGTH {
                    return Err(CatError::InvalidCoseKeyThumbprintLength(length));
                }
            }
        }
        entries.extend(self.raw.iter().cloned());
        Ok(Value::Map(entries))
    }

    /// IANA 登録の `jkt` (confirmation key 323) を返す
    ///
    /// confirmation key 3 は返さない。3 は IANA では `kid` であり (RFC 8747 §3.4)、
    /// draft-ietf-moq-c4m-01 のベクタだけが `jkt` として使う。3 を `jkt` として扱う
    /// 互換経路は [`Confirmation::jkt_with`] に
    /// [`ConfirmationKey3Interpretation::C4mDraftJkt`] を渡して使う。
    pub fn jkt(&self) -> Option<&[u8]> {
        self.jwk_thumbprint.as_deref()
    }

    /// `jkt` を confirmation key 3 の解釈付きで返す
    ///
    /// IANA 登録の 323 を優先し、323 が無い場合だけ
    /// [`ConfirmationKey3Interpretation::C4mDraftJkt`] のときに限り confirmation key 3 を
    /// 返す。[`ConfirmationKey3Interpretation::IanaKid`] では 3 は `kid` であり `jkt`
    /// ではないため、323 が無ければ `None` を返す。
    ///
    /// 323 と 3 が併存する場合は 323 を返す。3 は
    /// [`ConfirmationKey3Interpretation::IanaKid`] のとき
    /// [`Confirmation::kid`] で取り出せる。
    pub fn jkt_with(&self, interpretation: ConfirmationKey3Interpretation) -> Option<&[u8]> {
        if let Some(jkt) = self.jwk_thumbprint.as_deref() {
            return Some(jkt);
        }
        match interpretation {
            ConfirmationKey3Interpretation::IanaKid => None,
            ConfirmationKey3Interpretation::C4mDraftJkt => self.confirmation_key_3.as_deref(),
        }
    }

    /// `kid` を confirmation key 3 の解釈付きで返す
    ///
    /// IANA の CWT Confirmation Methods レジストリでは 3 は `kid` である
    /// (RFC 8747 §3.4)。[`ConfirmationKey3Interpretation::IanaKid`] のときだけ
    /// confirmation key 3 を返し、[`ConfirmationKey3Interpretation::C4mDraftJkt`] では
    /// 3 を `jkt` として扱うため `None` を返す。
    ///
    /// 323 (`jkt`) が併存していても `kid` は key 3 だけを指す。kid から検証鍵を解決
    /// して PoP を検証することはこのライブラリでは行わない。利用側が `kid` から鍵を
    /// 解決して検証すること。
    pub fn kid(&self, interpretation: ConfirmationKey3Interpretation) -> Option<&[u8]> {
        match interpretation {
            ConfirmationKey3Interpretation::IanaKid => self.confirmation_key_3.as_deref(),
            ConfirmationKey3Interpretation::C4mDraftJkt => None,
        }
    }

    /// COSE Key Thumbprint (`ckt`、confirmation key 5) を返す
    ///
    /// `jkt` は返さない。`ckt` と `jkt` が併存する場合に両方を照合するかどうかは
    /// 検証 API 側が定める。
    pub fn ckt(&self) -> Option<&[u8]> {
        self.cose_key_thumbprint.as_deref()
    }

    /// `cnf` が単一の proof-of-possession 鍵だけを表すことを検証する
    ///
    /// RFC 8747 §3.1: "The 'cnf' claim value MUST represent only a single
    /// proof-of-possession key. At most one of the 'COSE_Key' and
    /// 'Encrypted_COSE_Key' confirmation values defined in Table 1 may be present."
    ///
    /// 鍵表現として数えるのは `COSE_Key` (1)、`Encrypted_COSE_Key` (2)、`ckt` (5)、
    /// `jkt` (323) である。`ckt` と `jkt` は同じ proof 鍵のサムプリント表現であり、
    /// `verify_key_binding` が両方の一致を要求するため、両者の併存は単一鍵として扱う。
    /// `COSE_Key` / `Encrypted_COSE_Key` は他の鍵表現と併存させず、互いの併存も拒否する。
    /// 未知の confirmation method は RFC 8747 §3.1 の「理解しない confirmation member は
    /// 無視する」に従って数えない。confirmation key 3 は IANA では `kid` であり、
    /// 鍵表現として数えない。
    pub(crate) fn validate_single_proof_of_possession_key(&self) -> Result<(), CatError> {
        let mut cose_key_count = 0usize;
        let mut encrypted_cose_key_count = 0usize;
        let mut ckt_count = usize::from(self.cose_key_thumbprint.is_some());
        let mut jkt_count = usize::from(self.jwk_thumbprint.is_some());
        for (key, _) in &self.raw {
            match key.as_int() {
                Some(CONFIRMATION_COSE_KEY) => cose_key_count += 1,
                Some(CONFIRMATION_ENCRYPTED_COSE_KEY) => encrypted_cose_key_count += 1,
                Some(CONFIRMATION_COSE_KEY_THUMBPRINT) => ckt_count += 1,
                Some(CONFIRMATION_JWK_THUMBPRINT) => jkt_count += 1,
                _ => {}
            }
        }
        validate_key_representation_counts(
            cose_key_count,
            encrypted_cose_key_count,
            ckt_count,
            jkt_count,
        )
    }
}

/// `cnf` の鍵表現の数が単一の proof-of-possession 鍵の要件を満たすか検証する
///
/// RFC 8747 §3.1: "The 'cnf' claim value MUST represent only a single
/// proof-of-possession key. At most one of the 'COSE_Key' and
/// 'Encrypted_COSE_Key' confirmation values defined in Table 1 may be present."
///
/// `COSE_Key` / `Encrypted_COSE_Key` は他の鍵表現と併存させず、互いの併存も拒否する。
/// `ckt` と `jkt` は同じ proof 鍵のサムプリント表現であり、`verify_key_binding` が
/// 両方の一致を要求するため、両者の併存は単一鍵として許可する。
fn validate_key_representation_counts(
    cose_key_count: usize,
    encrypted_cose_key_count: usize,
    ckt_count: usize,
    jkt_count: usize,
) -> Result<(), CatError> {
    let total_key_representations =
        cose_key_count + encrypted_cose_key_count + ckt_count + jkt_count;
    if cose_key_count > 1
        || encrypted_cose_key_count > 1
        || (cose_key_count + encrypted_cose_key_count > 0 && total_key_representations > 1)
        || ckt_count > 1
        || jkt_count > 1
    {
        return Err(CatError::MultipleConfirmationKeys);
    }
    Ok(())
}

/// CBOR の `cnf` マップに含まれる鍵表現が単一の proof-of-possession 鍵の要件を満たすか検証する
///
/// `kccs` の `cnf` のように型付きの [`Confirmation`] を経由しない `cnf` を検証する。
/// 未知の confirmation method は RFC 8747 §3.1 の「理解しない confirmation member は
/// 無視する」に従って数えない。
pub(crate) fn validate_confirmation_key_representations(
    entries: &[(Value, Value)],
) -> Result<(), CatError> {
    let mut cose_key_count = 0usize;
    let mut encrypted_cose_key_count = 0usize;
    let mut ckt_count = 0usize;
    let mut jkt_count = 0usize;
    for (key, _) in entries {
        match key.as_int() {
            Some(CONFIRMATION_COSE_KEY) => cose_key_count += 1,
            Some(CONFIRMATION_ENCRYPTED_COSE_KEY) => encrypted_cose_key_count += 1,
            Some(CONFIRMATION_COSE_KEY_THUMBPRINT) => ckt_count += 1,
            Some(CONFIRMATION_JWK_THUMBPRINT) => jkt_count += 1,
            _ => {}
        }
    }
    validate_key_representation_counts(
        cose_key_count,
        encrypted_cose_key_count,
        ckt_count,
        jkt_count,
    )
}

/// CAT の `catreplay` クレームの値 (CTA-5007-B)
///
/// draft-ietf-moq-c4m-02 §3 は、MOQT では同じトークンを SETUP と後続のアクション
/// (SUBSCRIBE / PUBLISH / FETCH など) で同じ接続上に提示できるため、値 1 を
/// 「単一接続」と解釈する。そのため本ライブラリでも [`CatReplay::SingleConnection`]
/// を「1 つの接続での再利用だけを許す」値として扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CatReplay {
    /// 0: リプレイ保護を行わない (クレームが無い場合の既定)
    NotProtected,
    /// 1: 単一接続での再利用だけを許す (draft-ietf-moq-c4m-02 §3)
    SingleConnection,
    /// 2: リプレイの意味論は実装定義 (draft-ietf-moq-c4m-02 §3)
    ImplementationDefined,
}

impl CatReplay {
    /// `catreplay` の整数値を返す
    pub const fn key(self) -> i64 {
        match self {
            Self::NotProtected => 0,
            Self::SingleConnection => 1,
            Self::ImplementationDefined => 2,
        }
    }

    /// 整数値から [`CatReplay`] を返す
    ///
    /// 0 / 1 / 2 以外の整数は解釈できないため `None` を返す。
    pub const fn from_key(key: i64) -> Option<Self> {
        match key {
            0 => Some(Self::NotProtected),
            1 => Some(Self::SingleConnection),
            2 => Some(Self::ImplementationDefined),
            _ => None,
        }
    }
}

/// CAT のクレームセット (CWT のクレーム + CAT / C4M のクレーム)
///
/// 型付きで解釈しないクレームは [`CatClaims::raw`] にそのまま保持する。CAT の
/// クレームは意味論をこのモジュールで定めないため、CWT / C4M が意味論を定める
/// クレーム (`iss` / `aud` / `moqt` / `catreplay` など) だけを型付きにする。
///
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CatClaims {
    /// `iss` (発行者)
    pub issuer: Option<String>,
    /// `sub` (主体)
    pub subject: Option<String>,
    /// `aud`。単一のテキストと配列の両方を受ける
    pub audience: Vec<String>,
    /// `exp` (UNIX 秒)
    pub expiration: Option<f64>,
    /// `nbf` (UNIX 秒)
    pub not_before: Option<f64>,
    /// `iat` (UNIX 秒)
    pub issued_at: Option<f64>,
    /// `cti`。バイト文字列 (RFC 8392 §3.1.7)
    pub cwt_id: Option<Vec<u8>>,
    /// `cnf` (確認用の公開鍵)
    pub confirmation: Option<Confirmation>,
    /// `moqt` (draft-ietf-moq-c4m-02 §2.1)
    ///
    /// キー 0 以外のキーを含む claim は [`MoqtClaim::decode`] が拒否する (§2.1.1)。
    pub moqt: Option<MoqtClaim>,
    /// `moqt-reval` (draft-ietf-moq-c4m-02 §2.2) の再検証間隔 (秒)
    ///
    /// §2.2 は「再検証できない受信者は `moqt-reval` 付きトークンをすべて拒否する MUST」
    /// 「再検証間隔が自身の能力を下回る場合も拒否する MUST」を定める。
    /// [`CatClaims::validate`] は [`ClaimValidationOptions::revalidation_interval_seconds`]
    /// で宣言された再検証能力に照らしてこのクレームの受理可否を判定し、既定 (再検証
    /// できない) では値が 0 でも拒否する。本ライブラリは Sans-I/O のため再検証そのもの
    /// (定期的に検証し直すこと) は実行しない。非ゼロの値を持つトークンを受理した利用側が
    /// この間隔以内で再検証すること。0 は再検証してはならない指示である。
    pub moqt_reval: Option<f64>,
    /// `catdpop` (CAT の DPoP proof クレーム, CTA-5007-B §4.8 / draft-ietf-moq-c4m-02 §4.1)
    pub catdpop: Option<CatDpop>,
    /// `catreplay` (draft-ietf-moq-c4m-02 §3)
    ///
    /// 0 / 1 / 2 だけを型付きで解釈し、それ以外の値や整数でない値は
    /// [`CatClaims::decode`] が拒否する。値 1 の接続束縛の検証は
    /// [`CatToken::verify_bearer`] が行う。
    pub cat_replay: Option<CatReplay>,
    /// 型付きで解釈しなかったクレーム
    ///
    /// 旧 draft-01 のベクタが使う `moqt` / `moqt-reval` の label (327 / 328) は
    /// 暫定 label の alias にせず、ここに保持する。
    pub raw: Vec<(Value, Value)>,
}

/// 型付きフィールドを持つ claim key かどうかを返す
///
/// `moqt` / `moqt-reval` は暫定 label ([`CLAIM_MOQT`] / [`CLAIM_MOQT_REVAL`]) を
/// 使い、旧 draft-01 のベクタの 327 / 328 は alias にしない。`catreplay` は
/// 0 / 1 / 2 を型付きで解釈する。
fn is_typed_claim_key(key: i64) -> bool {
    matches!(
        key,
        CLAIM_ISSUER
            | CLAIM_SUBJECT
            | CLAIM_AUDIENCE
            | CLAIM_EXPIRATION
            | CLAIM_NOT_BEFORE
            | CLAIM_ISSUED_AT
            | CLAIM_CWT_ID
            | CLAIM_CONFIRMATION
            | CLAIM_MOQT
            | CLAIM_MOQT_REVAL
            | CLAIM_CAT_DPOP
            | CLAIM_CAT_REPLAY
    )
}

/// 数値クレームを有限値として CBOR のデータ項目へエンコードする
fn finite_number_value(number: f64, name: &'static str) -> Result<Value, CatError> {
    if !number.is_finite() {
        return Err(CatError::NonFiniteNumber(name));
    }
    Ok(number_value(number))
}

/// 数値クレームを有限の `f64` として取り出す
///
/// NaN / 無限大は期限判定を素通りさせるため、デコードの時点で拒否する。
fn finite_claim_number(entry: &Value, name: &'static str) -> Result<f64, CatError> {
    let number = entry.as_number().ok_or(CatError::UnexpectedType(name))?;
    if !number.is_finite() {
        return Err(CatError::NonFiniteNumber(name));
    }
    Ok(number)
}

impl CatClaims {
    /// クレームセットをデコードする
    ///
    /// `moqt` / `moqt-reval` は draft-ietf-moq-c4m-02 付録 A 冒頭の暫定 label
    /// (-65537 / -65538) だけを型付きで解釈する。旧 draft-01 のベクタの 327 / 328 は
    /// 未知のクレームとして raw に保持し、型付きフィールドへは写さない。
    /// `catreplay` は整数の 0 / 1 / 2 だけを型付きで解釈し、整数でない値とそれ以外の
    /// 整数はエラーにする。
    /// claim key 0 は RFC 8392 §9.1.2 で予約されており、C4M draft-02 付録 A.6 も
    /// 「0 is not a valid claim key, so a verifier fails to parse these claims.」と
    /// 定めるため、[`CatError::ReservedClaimKey`] で拒否する。
    /// 整数キーとテキスト文字列キーの重複は、どちらを採用するかで意味が変わるため拒否する。
    pub fn decode(value: &Value) -> Result<Self, CatError> {
        let entries = value.as_map().ok_or(CatError::UnexpectedType("claims"))?;
        // RFC 8392 §3 / RFC 8949 §5.6.1: map のキーは一意でなければならない。
        // 型付きで解釈する整数キーとテキスト文字列キーの重複は、どちらを採用するかで
        // 意味が変わるため拒否する
        // (ワイヤ経由では cbor::decode が先に拒否するが、公開 API の防御として残す)。
        let mut seen_int_keys: HashSet<i64> = HashSet::new();
        let mut seen_text_keys: HashSet<&str> = HashSet::new();
        for (key, _) in entries {
            match key {
                Value::TextString(text) => {
                    if !seen_text_keys.insert(text.as_str()) {
                        return Err(CatError::DuplicateTextClaim);
                    }
                }
                _ => {
                    if let Some(key) = key.as_int()
                        && !seen_int_keys.insert(key)
                    {
                        return Err(CatError::DuplicateClaim(key));
                    }
                }
            }
        }
        let mut claims = Self::default();
        for (key, entry) in entries {
            // CWT の claim key は整数またはテキスト文字列 (RFC 8392 §3)。
            // それ以外の型は意味を解釈できないため拒否する
            let Some(key_int) = key.as_int() else {
                if matches!(key, Value::TextString(_)) {
                    claims.raw.push((key.clone(), entry.clone()));
                    continue;
                }
                return Err(CatError::UnexpectedType("claim key"));
            };
            match key_int {
                // RFC 8392 §9.1.2: "Claim Name: (RESERVED) ... This registration reserves
                // the key value 0." C4M draft-02 付録 A.6 も 0 は有効な claim key では
                // なく検証側は解析に失敗すると定める
                0 => return Err(CatError::ReservedClaimKey(0)),
                CLAIM_ISSUER => {
                    claims.issuer = Some(
                        entry
                            .as_text()
                            .ok_or(CatError::UnexpectedType("iss"))?
                            .into(),
                    );
                }
                CLAIM_SUBJECT => {
                    claims.subject = Some(
                        entry
                            .as_text()
                            .ok_or(CatError::UnexpectedType("sub"))?
                            .into(),
                    );
                }
                CLAIM_AUDIENCE => match entry {
                    Value::TextString(audience) => claims.audience.push(audience.clone()),
                    Value::Array(audiences) => {
                        for audience in audiences {
                            claims.audience.push(
                                audience
                                    .as_text()
                                    .ok_or(CatError::UnexpectedType("aud"))?
                                    .into(),
                            );
                        }
                    }
                    _ => return Err(CatError::UnexpectedType("aud")),
                },
                CLAIM_EXPIRATION => {
                    claims.expiration = Some(finite_claim_number(entry, "exp")?);
                }
                CLAIM_NOT_BEFORE => {
                    claims.not_before = Some(finite_claim_number(entry, "nbf")?);
                }
                CLAIM_ISSUED_AT => {
                    claims.issued_at = Some(finite_claim_number(entry, "iat")?);
                }
                CLAIM_CWT_ID => {
                    claims.cwt_id = Some(match entry {
                        Value::ByteString(id) => id.clone(),
                        // RFC 8392 §3.1.7: "the value is a byte string."
                        _ => return Err(CatError::UnexpectedType("cti")),
                    });
                }
                CLAIM_CONFIRMATION => {
                    claims.confirmation = Some(Confirmation::decode(entry)?);
                }
                CLAIM_MOQT => {
                    claims.moqt = Some(MoqtClaim::decode(entry)?);
                }
                CLAIM_MOQT_REVAL => {
                    claims.moqt_reval = Some(finite_claim_number(entry, "moqt-reval")?);
                }
                CLAIM_CAT_DPOP => {
                    claims.catdpop = Some(CatDpop::decode(entry)?);
                }
                CLAIM_CAT_REPLAY => {
                    // IANA の CWT Claims レジストリと CTA-5007-B では catreplay の値型は
                    // unsigned integer である。負値・浮動小数点数・テキストは意味を
                    // 解釈できないため拒否する
                    let value = entry
                        .as_unsigned()
                        .ok_or(CatError::UnexpectedType("catreplay"))?;
                    claims.cat_replay = Some(
                        u8::try_from(value)
                            .ok()
                            .and_then(|value| CatReplay::from_key(i64::from(value)))
                            .ok_or(CatError::InvalidCatReplayValue(value))?,
                    );
                }
                _ => claims.raw.push((key.clone(), entry.clone())),
            }
        }
        Ok(claims)
    }

    /// クレームセットをエンコードする
    ///
    /// 型付きフィールドを持つ claim key を [`CatClaims::raw`] に置いた場合は、型付き
    /// フィールドが未設定でもエラーを返す。非有限値の数値クレームもエラーを返す。
    /// claim key 0 は RFC 8392 §9.1.2 で予約されているため、`raw` に置いた場合も
    /// [`CatError::ReservedClaimKey`] で拒否する。
    ///
    /// デコードしたクレームを再エンコードすると表現が正規化される (`aud` の単一
    /// テキストは配列になり、整数値の浮動小数点数は整数になる)。
    pub fn encode(&self) -> Result<Value, CatError> {
        let mut entries = Vec::new();
        if let Some(issuer) = &self.issuer {
            entries.push((
                Value::integer(CLAIM_ISSUER),
                Value::TextString(issuer.clone()),
            ));
        }
        if let Some(subject) = &self.subject {
            entries.push((
                Value::integer(CLAIM_SUBJECT),
                Value::TextString(subject.clone()),
            ));
        }
        if !self.audience.is_empty() {
            entries.push((
                Value::integer(CLAIM_AUDIENCE),
                Value::Array(
                    self.audience
                        .iter()
                        .map(|audience| Value::TextString(audience.clone()))
                        .collect(),
                ),
            ));
        }
        if let Some(expiration) = self.expiration {
            entries.push((
                Value::integer(CLAIM_EXPIRATION),
                finite_number_value(expiration, "exp")?,
            ));
        }
        if let Some(not_before) = self.not_before {
            entries.push((
                Value::integer(CLAIM_NOT_BEFORE),
                finite_number_value(not_before, "nbf")?,
            ));
        }
        if let Some(issued_at) = self.issued_at {
            entries.push((
                Value::integer(CLAIM_ISSUED_AT),
                finite_number_value(issued_at, "iat")?,
            ));
        }
        if let Some(cwt_id) = &self.cwt_id {
            entries.push((
                Value::integer(CLAIM_CWT_ID),
                Value::ByteString(cwt_id.clone()),
            ));
        }
        if let Some(confirmation) = &self.confirmation {
            entries.push((Value::integer(CLAIM_CONFIRMATION), confirmation.encode()?));
        }
        if let Some(moqt) = &self.moqt {
            entries.push((Value::integer(CLAIM_MOQT), moqt.encode()?));
        }
        if let Some(moqt_reval) = self.moqt_reval {
            entries.push((
                Value::integer(CLAIM_MOQT_REVAL),
                finite_number_value(moqt_reval, "moqt-reval")?,
            ));
        }
        if let Some(catdpop) = &self.catdpop {
            entries.push((Value::integer(CLAIM_CAT_DPOP), catdpop.encode()?));
        }
        if let Some(cat_replay) = self.cat_replay {
            entries.push((
                Value::integer(CLAIM_CAT_REPLAY),
                Value::integer(cat_replay.key()),
            ));
        }
        for (key, value) in &self.raw {
            // RFC 8392 §9.1.2: 0 は予約された claim key であり、発行してはならない
            if key.as_int() == Some(0) {
                return Err(CatError::ReservedClaimKey(0));
            }
            // 型付きフィールドを持つ claim key を raw に置くと、デコード時に型付き
            // フィールドと raw のどちらが使われるかが曖昧になる。値の型も検証できない
            // ため、設定の有無にかかわらず拒否する
            if let Some(key) = key.as_int()
                && is_typed_claim_key(key)
            {
                return Err(CatError::DuplicateClaim(key));
            }
            entries.push((key.clone(), value.clone()));
        }
        Ok(Value::Map(entries))
    }

    /// 整数キーのクレームを取り出す
    ///
    /// 型付きフィールドとして解釈しなかったクレーム、および整数キーの未知のクレーム
    /// を対象とする。
    pub fn get(&self, key: i64) -> Option<&Value> {
        self.raw.iter().find_map(|(entry_key, value)| {
            if entry_key.as_int() == Some(key) {
                Some(value)
            } else {
                None
            }
        })
    }

    /// `moqt` クレームによりアクションが認可されるかどうかを返す
    ///
    /// `moqt` クレームが無い場合は常に `false` を返す (§2 の「明示的に許可された
    /// アクション以外はブロックする」)。
    ///
    /// 評価するのは `moqt` クレームだけである。`catu` / `catnip` / `cath` などの
    /// CAT 固有クレームは保持するだけで評価しないため、必要に応じて [`CatClaims::get`]
    /// で取り出して呼び出し側が検証すること。
    pub fn authorize(&self, action: MoqtAction, namespace: &[&[u8]], track_name: &[u8]) -> bool {
        self.moqt
            .as_ref()
            .is_some_and(|moqt| moqt.authorize(action, namespace, track_name))
    }

    /// 時刻と期待値に対するクレームの検証を行う
    ///
    /// 署名の検証は [`CatToken::verify`] が行う。ここでは `exp` / `nbf` / `iss` /
    /// `aud` と `moqt-reval` の受理可否を検証し、加えて現在時刻 / 許容ずれの有限性と、
    /// 手組みで入り得る非有限の数値クレームを拒否する。
    ///
    /// `moqt-reval` は [`ClaimValidationOptions::revalidation_interval_seconds`] で
    /// 宣言された再検証能力に照らして判定する (draft-ietf-moq-c4m-02 §2.2)。既定の
    /// `None` (再検証できない) では、値が 0 でも `moqt-reval` を持つトークンを
    /// [`ClaimValidationError::RevalidationUnsupported`] で拒否する。再検証そのものは
    /// 実行しないため、非ゼロの `moqt-reval` を持つトークンを受理した利用側がその間隔
    /// 以内で再検証すること (0 は再検証してはならない)。
    ///
    /// この関数はクレームだけを見る stateless な検証であり、`catreplay` が要求する
    /// 接続への束縛も、`catreplay` 1 の cti / exp 必須条件も検証しない。つまり単独では、
    /// `catreplay` 1 のトークンが別の接続で使われても検出できず、cti / exp を欠いた
    /// トークンも受理され得る。接続束縛まで含めて bearer トークンを検証する場合は
    /// [`CatToken::verify_bearer`] を使うこと。
    pub fn validate(
        &self,
        options: &ClaimValidationOptions<'_>,
    ) -> Result<(), ClaimValidationError> {
        if !options.reference_time_seconds.is_finite()
            || !options.clock_tolerance_seconds.is_finite()
            || options.clock_tolerance_seconds < 0.0
        {
            return Err(ClaimValidationError::InvalidReferenceTime);
        }
        // フィールドは公開のため、デコード以外の経路で非有限値が入り得る
        for (number, name) in [
            (self.expiration, "exp"),
            (self.not_before, "nbf"),
            (self.issued_at, "iat"),
            (self.moqt_reval, "moqt-reval"),
        ] {
            if number.is_some_and(|number| !number.is_finite()) {
                return Err(ClaimValidationError::NonFiniteClaim(name));
            }
        }
        if let Some(catdpop) = &self.catdpop
            && let Some(window) = catdpop.window_seconds
        {
            if !window.is_finite() {
                return Err(ClaimValidationError::NonFiniteClaim("catdpop window"));
            }
            if window < 0.0 {
                return Err(ClaimValidationError::NegativeClaim("catdpop window"));
            }
        }
        // 非有限の moqt-reval は直前の検査で拒否済みのため、ここに届くのは無いか有限値
        validate_moqt_reval(self.moqt_reval, options.revalidation_interval_seconds)?;
        if let Some(expiration) = self.expiration
            && options.reference_time_seconds > expiration + options.clock_tolerance_seconds
        {
            return Err(ClaimValidationError::Expired);
        }
        if let Some(not_before) = self.not_before
            && options.reference_time_seconds + options.clock_tolerance_seconds < not_before
        {
            return Err(ClaimValidationError::NotYetValid);
        }
        if !options.expected_issuers.is_empty() {
            let matches = self
                .issuer
                .as_deref()
                .is_some_and(|issuer| options.expected_issuers.contains(&issuer));
            if !matches {
                return Err(ClaimValidationError::IssuerMismatch);
            }
        }
        if !options.expected_audiences.is_empty() {
            let matches = self
                .audience
                .iter()
                .any(|audience| options.expected_audiences.contains(&audience.as_str()));
            if !matches {
                return Err(ClaimValidationError::AudienceMismatch);
            }
        }
        Ok(())
    }
}

/// クレームの検証オプション
#[derive(Debug, Clone, Copy)]
pub struct ClaimValidationOptions<'a> {
    /// 検証に使う現在時刻 (UNIX 秒)
    pub reference_time_seconds: f64,
    /// `exp` / `nbf` に許容するずれ (秒)
    pub clock_tolerance_seconds: f64,
    /// 期待する `iss` の一覧。空の場合は検証しない
    pub expected_issuers: &'a [&'a str],
    /// 期待する `aud` の一覧。空の場合は検証しない
    pub expected_audiences: &'a [&'a str],
    /// 受信者が再検証できる最小間隔 (秒)。`None` は再検証できないことを表す
    ///
    /// `moqt-reval` (draft-ietf-moq-c4m-02 §2.2) の受理可否の判定に使う。
    ///
    /// - `None` (既定): `moqt-reval` を持つトークンを値が 0 でも拒否する (fail-closed)
    /// - `Some(x)`: `moqt-reval` が 0 なら受理し、非ゼロなら `x` 以上のときだけ受理する
    ///
    /// `Some(x)` の `x` は有限かつ 0 以上でなければならず、そうでなければ
    /// [`ClaimValidationError::InvalidRevalidationInterval`] で拒否する。`Some` を渡す
    /// 利用側は、非ゼロの `moqt-reval` を持つトークンを受理したら、その間隔以内で
    /// 再検証する責務を負う (0 は再検証してはならない)。
    pub revalidation_interval_seconds: Option<f64>,
}

impl Default for ClaimValidationOptions<'_> {
    fn default() -> Self {
        Self {
            reference_time_seconds: 0.0,
            clock_tolerance_seconds: 0.0,
            expected_issuers: &[],
            expected_audiences: &[],
            // 再検証できない受信者として扱い、moqt-reval 付きトークンを拒否する
            revalidation_interval_seconds: None,
        }
    }
}

/// `moqt-reval` の受理可否を判定する (draft-ietf-moq-c4m-02 §2.2)
///
/// `moqt_reval` は無いか有限値であることを呼び出し側が保証する。ドラフトの規定のため
/// 将来変更される可能性がある。
fn validate_moqt_reval(
    moqt_reval: Option<f64>,
    revalidation_interval_seconds: Option<f64>,
) -> Result<(), ClaimValidationError> {
    // 不正な最小間隔のまま比較すると `moqt_reval < x` が偽になり fail-open になるため、
    // クレームの有無にかかわらず先に拒否する
    if let Some(interval) = revalidation_interval_seconds
        && (!interval.is_finite() || interval < 0.0)
    {
        return Err(ClaimValidationError::InvalidRevalidationInterval);
    }
    let Some(moqt_reval) = moqt_reval else {
        return Ok(());
    };
    let Some(interval) = revalidation_interval_seconds else {
        // §2.2 "If a recipient is unable to revalidate tokens, it MUST reject all tokens
        // with a "moqt-reval" claim." は値で限定していないため、0 も拒否する
        return Err(ClaimValidationError::RevalidationUnsupported);
    };
    // §2.2 "When the value of this claim is zero, the token MUST NOT be revalidated."
    // 0 は再検証間隔ではなく再検証しない指示であり、再検証できる受信者はそれに従えばよい
    if moqt_reval == 0.0 {
        return Ok(());
    }
    // §2.2 "If the revalidation interval is smaller than the recipient is prepared or
    // able to revalidate, the recipient MUST reject the token."
    // 負の間隔も 0 以上の最小間隔を下回るため、ここで拒否する
    if moqt_reval < interval {
        return Err(ClaimValidationError::RevalidationIntervalTooShort);
    }
    Ok(())
}

/// クレームの検証エラー
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimValidationError {
    /// `exp` を過ぎている
    Expired,
    /// `nbf` より前である
    NotYetValid,
    /// `iss` が期待する発行者と一致しない
    IssuerMismatch,
    /// `aud` が期待する宛先と一致しない
    AudienceMismatch,
    /// 検証に渡された現在時刻または許容ずれが有限でない / 負である
    InvalidReferenceTime,
    /// クレームの数値が有限でない (NaN / 無限大)
    NonFiniteClaim(&'static str),
    /// クレームの数値が負であってはならない
    NegativeClaim(&'static str),
    /// `moqt-reval` を持つトークンだが、受信者が再検証できない
    /// ([`ClaimValidationOptions::revalidation_interval_seconds`] が `None`)
    RevalidationUnsupported,
    /// `moqt-reval` の再検証間隔が、受信者が再検証できる最小間隔を下回る
    RevalidationIntervalTooShort,
    /// [`ClaimValidationOptions::revalidation_interval_seconds`] が有限でない / 負である
    InvalidRevalidationInterval,
}

impl fmt::Display for ClaimValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired => write!(f, "token is expired"),
            Self::NotYetValid => write!(f, "token is not yet valid"),
            Self::IssuerMismatch => write!(f, "token issuer does not match"),
            Self::AudienceMismatch => write!(f, "token audience does not match"),
            Self::InvalidReferenceTime => write!(
                f,
                "reference time must be finite and clock tolerance must be finite and non-negative"
            ),
            Self::NonFiniteClaim(name) => write!(f, "{name} must be finite"),
            Self::NegativeClaim(name) => write!(f, "{name} must be non-negative"),
            Self::RevalidationUnsupported => write!(
                f,
                "token has moqt-reval but the recipient cannot revalidate tokens"
            ),
            Self::RevalidationIntervalTooShort => write!(
                f,
                "moqt-reval interval is shorter than the recipient can revalidate"
            ),
            Self::InvalidRevalidationInterval => {
                write!(
                    f,
                    "minimum revalidation interval must be finite and non-negative"
                )
            }
        }
    }
}

impl core::error::Error for ClaimValidationError {}

/// bearer リプレイキャッシュに同時に保持できる束縛の最大数
///
/// 1 つの受信者が保持期間 (通常 300 秒程度) 内に受理する bearer トークンの束縛数と
/// して 100,000 件は十分な余裕がある。上限を超えた場合は未失効の束縛を追い出さず、
/// 新しい束縛を [`BearerReplayError::CacheFull`] で拒否する。
pub const MAX_BEARER_REPLAY_BINDINGS: usize = 100_000;

/// bearer リプレイキャッシュのキー (`cti`) の最大長 (バイト)
///
/// CWT の `cti` は通常 16〜32 バイトの識別子であり、UUID や base64url 表記を含めても
/// 256 バイトは正当な値を十分に許容する。上限を超える `cti` は記録せずに拒否する。
pub const MAX_BEARER_REPLAY_CTI_LENGTH: usize = 256;

/// bearer トークンの cti と接続の束縛のエラー
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BearerReplayError {
    /// 許容 leeway が有限でない、または負である
    InvalidLeeway,
    /// 保持期限が有限でない (NaN / 無限大)
    NonFiniteRetention,
    /// 参照時刻が有限でない (NaN / 無限大)
    NonFiniteReferenceTime,
    /// 同じ cti が別の接続に束縛されている
    ConnectionMismatch,
    /// cti が空である
    EmptyCti,
    /// 接続識別子が空である
    EmptyConnectionId,
    /// `cti` の長さが上限 ([`MAX_BEARER_REPLAY_CTI_LENGTH`]) を超えている
    CtiTooLong,
    /// 未失効の束縛が上限 ([`MAX_BEARER_REPLAY_BINDINGS`]) に達している
    CacheFull,
}

impl fmt::Display for BearerReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLeeway => write!(f, "leeway must be finite and non-negative"),
            Self::NonFiniteRetention => write!(f, "retention deadline must be finite"),
            Self::NonFiniteReferenceTime => write!(f, "reference time must be finite"),
            Self::ConnectionMismatch => {
                write!(f, "bearer token is already bound to another connection")
            }
            Self::EmptyCti => write!(f, "cti must not be empty"),
            Self::EmptyConnectionId => write!(f, "connection identifier must not be empty"),
            Self::CtiTooLong => {
                write!(
                    f,
                    "cti must not be longer than {MAX_BEARER_REPLAY_CTI_LENGTH} bytes"
                )
            }
            Self::CacheFull => {
                write!(
                    f,
                    "bearer replay cache already holds {MAX_BEARER_REPLAY_BINDINGS} unexpired bindings"
                )
            }
        }
    }
}

impl core::error::Error for BearerReplayError {}

/// cti に束縛した接続と保持期限
#[derive(Debug, Clone, PartialEq)]
struct BearerReplayBinding {
    /// アプリケーションが発行した opaque な接続識別子
    connection_id: Vec<u8>,
    /// この時刻を超えるまで記録を保持する (`exp` + leeway)
    retain_until: f64,
}

/// bearer トークンの cti を接続に束縛するリプレイキャッシュ
///
/// draft-ietf-moq-c4m-02 §3 の `catreplay` 1 を「単一接続」の意味で扱うための、
/// 受信者側の状態である。§7.2 のとおり、この束縛はトークンを受け付けたリレーが
/// 所有する。
///
/// - 1 つのキャッシュは受信者が所有し、その受信者が受理するトークン群と全接続で
///   共有する。接続ごとに作り直してはならない。作り直すと、記録が接続とともに
///   消えて別の接続での再利用を検出できなくなる
/// - 状態は `cti` から (接続識別子, 保持期限) への写像である。同じ cti が同じ接続で
///   提示された場合は再利用として受理し、別の接続で提示された場合は拒否する
/// - 接続識別子はアプリケーションが発行する opaque な値である。記録が残っている間は
///   同じ値を使い回さないこと。接続が終了しても記録を削除しないため、終了した接続の
///   識別子を新しい接続に再利用すると、その新しい接続が拒否される
/// - 接続が終了しても記録を削除しない。参照時刻が保持期限 (`exp` + leeway) を
///   超えたときにだけ記録を解放する。§3 は「接続が終了した後も、トークンが受理され
///   得る間 (許容される期限の leeway を含む) はリプレイ状態を保持する MUST」を
///   定めている
/// - 未失効の記録を追い出して別接続での再利用を許すことはしない。束縛数が
///   [`MAX_BEARER_REPLAY_BINDINGS`] に達している場合は新しい束縛を
///   [`BearerReplayError::CacheFull`] で拒否する。`cti` の長さが
///   [`MAX_BEARER_REPLAY_CTI_LENGTH`] を超える場合は
///   [`BearerReplayError::CtiTooLong`] で拒否する
/// - 許容 leeway は構築時に固定し、[`CatToken::verify_bearer`] の `exp` 検証と保持期限の
///   両方に同じ値を使う
///
/// ネットワーク越しの共有やリレー・クラスタ間の状態共有は行わない。§7.2 が推奨する
/// 複数リレー間での束縛の共有はアプリケーションの責務であり、この型は Sans I/O の
/// まま 1 つの受信者が持つ状態だけを扱う。プロセスをまたぐ永続化も行わないため、
/// 再起動すると保持期限前の束縛も失われる。
///
/// 期限切れの記録の解放は保持期限をキーにした順序木で行うため、更新のたびに全記録を
/// 走査しない。記録の追加・更新・解放は記録数に対して対数時間で行う。保持期限は
/// トークンの `exp` に依存し、到着順に単調とは限らないため、挿入順キューではなく
/// 保持期限の昇順索引で管理する。
///
/// 参照時刻は単調増加を前提とする。期限切れの記録は参照時刻が保持期限を超えた時点で
/// 解放されるため、時計が巻き戻ると解放済みの `cti` が再び受理され得る。
///
/// 束縛は `cti` だけをキーにし、発行者 (`iss`) を含めない。複数の発行者のトークンを
/// 同時に受理する場合、`cti` が発行者をまたいで一意であることを前提とする。
#[derive(Debug)]
pub struct BearerReplayCache {
    /// 通常の期限検証と保持期限に使う許容 leeway (秒)
    leeway_seconds: f64,
    /// cti → (接続識別子, 保持期限)
    bindings: HashMap<Vec<u8>, BearerReplayBinding>,
    /// (保持期限, cti) の昇順索引。期限切れの解放を先頭からのみ行うために使う
    deadlines: BTreeMap<(Deadline, Vec<u8>), ()>,
}

impl BearerReplayCache {
    /// 許容 leeway (秒) を固定してキャッシュを作る
    ///
    /// leeway は有限で 0 以上でなければならない。不正な場合は
    /// [`BearerReplayError::InvalidLeeway`] を返す。
    pub fn new(leeway_seconds: f64) -> Result<Self, BearerReplayError> {
        if !leeway_seconds.is_finite() || leeway_seconds < 0.0 {
            return Err(BearerReplayError::InvalidLeeway);
        }
        Ok(Self {
            leeway_seconds,
            bindings: HashMap::new(),
            deadlines: BTreeMap::new(),
        })
    }

    /// 構築時に固定した許容 leeway (秒) を返す
    pub fn leeway_seconds(&self) -> f64 {
        self.leeway_seconds
    }

    /// cti を接続に束縛できるか確認し、束縛できれば記録する
    ///
    /// `retain_until` はこの cti の記録を保持する期限 (`exp` + leeway)、
    /// `reference_time_seconds` は検証に使う現在時刻 (UNIX 秒) である。
    ///
    /// この呼び出しが成功する経路でだけ、参照時刻が保持期限を超えた記録を解放する。
    /// 参照時刻が保持期限と等しい間は記録を保持するため、期限の境界では別接続からの
    /// 利用を拒否し続ける。未失効の記録は参照されなくても解放しない。
    ///
    /// `retain_until` は `reference_time_seconds` 以降であることを前提とする。期限を
    /// 既に過ぎた値を渡した場合は、その束縛をそのまま登録して `Ok` を返す
    /// (`verify_bearer` は期限検証を先に行うため、この状態にはならない)。
    ///
    /// 同じ cti が同じ接続に束縛済みの場合は再利用として `Ok` を返す。このとき
    /// `retain_until` が既存の保持期限より後なら、トークンが受理され得る期間に合わせて
    /// 保持期限を延ばす。同じ cti が別の接続に束縛済みの場合は
    /// [`BearerReplayError::ConnectionMismatch`] を返し、記録を変更しない。記録が無い
    /// 場合は新しい束縛を登録する。
    ///
    /// `retain_until` と `reference_time_seconds` が有限でない場合はエラーを返し、
    /// 記録を変更しない。
    ///
    /// `cti` の長さが [`MAX_BEARER_REPLAY_CTI_LENGTH`] を超える場合は
    /// [`BearerReplayError::CtiTooLong`] を返す。未失効の束縛が
    /// [`MAX_BEARER_REPLAY_BINDINGS`] に達している場合は、新しい `cti` の束縛を
    /// [`BearerReplayError::CacheFull`] で拒否する。同じ `cti` を同じ接続で再利用する
    /// 場合は、上限に達していても保持期限を更新できる。
    pub fn check_and_bind(
        &mut self,
        cti: &[u8],
        connection_id: &[u8],
        retain_until: f64,
        reference_time_seconds: f64,
    ) -> Result<(), BearerReplayError> {
        // 空の cti や接続識別子を受け入れると、全接続が同じ束縛に一致して
        // リプレイ保護が無効になるため、契約違反として拒否する
        if cti.is_empty() {
            return Err(BearerReplayError::EmptyCti);
        }
        if connection_id.is_empty() {
            return Err(BearerReplayError::EmptyConnectionId);
        }
        if !reference_time_seconds.is_finite() {
            return Err(BearerReplayError::NonFiniteReferenceTime);
        }
        if !retain_until.is_finite() {
            return Err(BearerReplayError::NonFiniteRetention);
        }
        if cti.len() > MAX_BEARER_REPLAY_CTI_LENGTH {
            return Err(BearerReplayError::CtiTooLong);
        }
        // 未失効の束縛が別の接続にある場合は、他の記録も含めて何も変更せずに拒否する
        if let Some(binding) = self.bindings.get(cti)
            && binding.connection_id != connection_id
            && reference_time_seconds <= binding.retain_until
        {
            return Err(BearerReplayError::ConnectionMismatch);
        }
        // ここから先は束縛が成功する経路である。参照時刻が保持期限を超えた記録だけを
        // 解放する (等しい間は保持する)。期限の昇順索引の先頭から、保持期限を過ぎた
        // 記録だけを pop する。
        evict_expired(&mut self.deadlines, reference_time_seconds, |expired_cti| {
            self.bindings.remove(&expired_cti);
        });
        match self.bindings.get_mut(cti) {
            // 期限切れの記録は上の解放処理で消えているため、残っているのは同じ接続の
            // 記録だけである
            Some(binding) => {
                if retain_until > binding.retain_until {
                    let previous = binding.retain_until;
                    binding.retain_until = retain_until;
                    // 保持期限が延びたら索引のキーも差し替える。古いキーを残すと
                    // 期限切れの判定で別の記録として扱われるため削除する
                    self.deadlines.remove(&(Deadline(previous), cti.to_vec()));
                    self.deadlines
                        .insert((Deadline(retain_until), cti.to_vec()), ());
                }
                Ok(())
            }
            None => {
                if self.bindings.len() >= MAX_BEARER_REPLAY_BINDINGS {
                    return Err(BearerReplayError::CacheFull);
                }
                let key = cti.to_vec();
                self.bindings.insert(
                    key.clone(),
                    BearerReplayBinding {
                        connection_id: connection_id.to_vec(),
                        retain_until,
                    },
                );
                self.deadlines.insert((Deadline(retain_until), key), ());
                Ok(())
            }
        }
    }

    /// 記録数を返す
    ///
    /// 期限切れの記録は次の [`BearerReplayCache::check_and_bind`] の成功経路で解放
    /// されるまで残るため、この数には期限切れの記録も含まれ得る。
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// 記録が空かどうかを返す
    ///
    /// 期限切れの記録は次の [`BearerReplayCache::check_and_bind`] の成功経路で解放
    /// されるまで残るため、期限切れの記録だけが残っている場合も `false` を返す。
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
}

/// 署名検証のオプション
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VerifyOptions<'a> {
    /// トークンの `alg` に期待するアルゴリズム
    pub expected_algorithm: Option<Algorithm>,
    /// トークンの `typ` に期待する値
    ///
    /// CAT では [`CAT_CONTENT_TYPE`] (`"CAT"`) を指定する。未指定の場合は `typ` を
    /// 検証しない。`typ` がテキスト文字列でない場合と一致しない場合は
    /// [`CatError::TypeMismatch`] を返す。
    pub expected_type: Option<&'a str>,
}

/// bearer トークンの検証オプション
///
/// [`CatToken::verify_bearer`] に渡す入力である。署名検証の設定と、要求された
/// アクション・名前空間・トラック、接続識別子をまとめる。
#[derive(Debug, Clone, Copy)]
pub struct BearerVerificationOptions<'a> {
    /// 検証に使う現在時刻 (UNIX 秒)
    ///
    /// `exp` / `nbf` の検証と、保持期限を過ぎた束縛の解放の両方に使う。
    pub reference_time_seconds: f64,
    /// 期待する `iss` の一覧。空の場合は検証しない
    pub expected_issuers: &'a [&'a str],
    /// 期待する `aud` の一覧。空の場合は検証しない
    pub expected_audiences: &'a [&'a str],
    /// 受信者が再検証できる最小間隔 (秒)。`None` は再検証できないことを表す
    ///
    /// [`CatClaims::validate`] に [`ClaimValidationOptions::revalidation_interval_seconds`]
    /// としてそのまま渡し、`moqt-reval` の受理可否を判定する。`None` では `moqt-reval`
    /// を持つトークンを値が 0 でも拒否する。
    pub revalidation_interval_seconds: Option<f64>,
    /// 署名検証のオプション
    pub verify_options: VerifyOptions<'a>,
    /// 要求されたアクション
    pub action: MoqtAction,
    /// 対象の Track Namespace のフィールド列
    pub namespace: &'a [&'a [u8]],
    /// 対象の Track Name
    pub track_name: &'a [u8],
    /// トークンを受け付けた接続の識別子
    ///
    /// アプリケーションが発行する opaque な値を使う。同じ接続の間は同じ値、別の
    /// 接続では別の値を渡すこと。詳細は [`BearerReplayCache`] を参照。
    pub connection_id: &'a [u8],
}

/// CAT のトークン
///
/// 生トークン (bearer クレデンシャル) と署名は [`Debug`] では長さだけを表示する。
#[derive(Clone, PartialEq)]
pub struct CatToken {
    format: TokenFormat,
    /// `decode` に渡された生バイト (DPoP の `ath` に使う)
    raw: Vec<u8>,
    protected: Vec<u8>,
    unprotected: Vec<(Value, Value)>,
    payload: Vec<u8>,
    signature: Vec<u8>,
    signing_input: Vec<u8>,
    header: Header,
    claims: CatClaims,
}

impl core::fmt::Debug for CatToken {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CatToken")
            .field("format", &self.format)
            .field("header", &self.header)
            .field("claims", &self.claims)
            .field("raw_bytes", &self.raw.len())
            .field("payload_bytes", &self.payload.len())
            .field("signature_bytes", &self.signature.len())
            .finish()
    }
}

impl CatToken {
    /// トークンをデコードする
    ///
    /// `.` で区切られた 3 分割の compact 形式、COSE 形式の CBOR、COSE 形式を
    /// base64url または標準 Base64 で包んだテキストの順に判別する。draft-02 §2 / §5 は
    /// Base64 (RFC 4648) とだけ定め、§4 と §5 のどちらを使うかは指定しないため、
    /// 両方の表現を受理する。
    pub fn decode(input: &[u8]) -> Result<Self, CatError> {
        let mut token = if let Ok(text) = core::str::from_utf8(input)
            && text.matches('.').count() == 2
        {
            Self::decode_compact(text)?
        } else {
            match Self::decode_cose(input) {
                Ok(token) => token,
                Err(error) => {
                    if let Ok(text) = core::str::from_utf8(input)
                        && let Ok(bytes) = super::base64url::decode_base64_or_url(text.trim())
                    {
                        Self::decode_cose(&bytes)?
                    } else {
                        return Err(error);
                    }
                }
            }
        };
        // `ath` は呼び出し側が decode に渡した表現をハッシュする
        token.raw = input.to_vec();
        Ok(token)
    }

    /// compact 形式 (`base64url(protected).base64url(claims).base64url(signature)`) をデコードする
    pub fn decode_compact(text: &str) -> Result<Self, CatError> {
        let parts: Vec<&str> = text.split('.').collect();
        if parts.len() != 3 {
            return Err(CatError::InvalidTokenFormat);
        }
        let protected = base64url_decode(parts[0])?;
        let payload = base64url_decode(parts[1])?;
        let signature = base64url_decode(parts[2])?;
        let header = Header::decode_protected(&cbor::decode(&protected)?)?;
        if header.algorithm.is_none() {
            return Err(CatError::MissingAlgorithm);
        }
        let claims = CatClaims::decode(&cbor::decode(&payload)?)?;
        // 署名対象は base64url のままの protected と claims (付録 A のベクタ)
        let signing_input = format!("{}.{}", parts[0], parts[1]).into_bytes();
        Ok(Self {
            format: TokenFormat::Compact,
            raw: text.as_bytes().to_vec(),
            protected,
            unprotected: Vec::new(),
            payload,
            signature,
            signing_input,
            header,
            claims,
        })
    }

    /// COSE 形式 (CBOR) をデコードする
    pub fn decode_cose(bytes: &[u8]) -> Result<Self, CatError> {
        // decode がヘッダを検証するときに解析した結果を受け取り、protected ヘッダの
        // 再デコードを避ける
        let (message, header) = CoseMessage::decode_with_header(bytes)?;
        if header.algorithm.is_none() {
            return Err(CatError::MissingAlgorithm);
        }
        let payload = message.payload().ok_or(CatError::DetachedPayload)?.to_vec();
        let claims = CatClaims::decode(&cbor::decode(&payload)?)?;
        let signing_input = message.signing_input()?;
        let (format, protected, unprotected, signature) = match message {
            CoseMessage::Sign1(message) => (
                TokenFormat::CoseSign1,
                message.protected,
                message.unprotected,
                message.signature,
            ),
            CoseMessage::Mac0(message) => (
                TokenFormat::CoseMac0,
                message.protected,
                message.unprotected,
                message.tag,
            ),
        };
        Ok(Self {
            format,
            raw: bytes.to_vec(),
            protected,
            unprotected,
            payload,
            signature,
            signing_input,
            header,
            claims,
        })
    }

    /// MOQT の Auth Token Type と Token Value からデコードする
    ///
    /// draft-ietf-moq-c4m-02 §8.2.1: "When the Auth Token Type is set to 0x01, the
    /// Token Payload field contains a Common Access Token (CAT) [CAT] serialized as a
    /// CBOR-encoded CWT (CBOR Web Token)."
    ///
    /// Token Type が 0x01 (CAT) 以外の場合はエラーを返す。Token Value は CBOR の
    /// COSE 構造 (CWT) だけを受理し、旧 draft-01 の compact 形式や Base64 テキストは
    /// 受理しない。URL 埋め込みや旧形式の自動判別が必要な場合は [`CatToken::decode`]
    /// を使う。
    pub fn decode_moqt_auth_token(token_type: u64, value: &[u8]) -> Result<Self, CatError> {
        if token_type != MOQT_AUTH_TOKEN_TYPE_CAT {
            return Err(CatError::InvalidAuthTokenType(token_type));
        }
        Self::decode_cose(value)
    }

    /// 直列化の形式を返す
    pub fn format(&self) -> TokenFormat {
        self.format
    }

    /// `decode` に渡された生バイトを返す
    ///
    /// compact 形式では ASCII のトークン文字列、COSE 形式では CBOR のバイト列、
    /// base64url で包んだ入力を渡した場合はそのテキストである。DPoP の `ath` は
    /// このバイト列をハッシュする (`DpopProof::verify_against_cat_token`)。
    pub fn raw_token(&self) -> &[u8] {
        &self.raw
    }

    /// protected / unprotected を統合したヘッダを返す
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// クレームを返す
    pub fn claims(&self) -> &CatClaims {
        &self.claims
    }

    /// 署名対象のバイト列を返す
    pub fn signing_input(&self) -> &[u8] {
        &self.signing_input
    }

    /// 署名または MAC を返す
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    /// protected ヘッダの CBOR バイト列を返す
    pub fn protected_header(&self) -> &[u8] {
        &self.protected
    }

    /// クレームセットの CBOR バイト列を返す
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// COSE 形式の場合の unprotected ヘッダを返す
    pub fn unprotected_header(&self) -> &[(Value, Value)] {
        &self.unprotected
    }

    /// トークンの署名 / MAC を検証する
    ///
    /// 検証するのは署名だけであり、`catreplay` の接続束縛も `cti` / `exp` の必須条件も
    /// 検証しない。bearer トークンの接続束縛まで含めた検証には
    /// [`CatToken::verify_bearer`] を使うこと。
    pub fn verify(&self, crypto: &dyn CoseCrypto, key: &CoseKey) -> Result<(), CatError> {
        self.verify_with(crypto, key, &VerifyOptions::default())
    }

    /// トークンの署名 / MAC を検証する
    ///
    /// `options.expected_algorithm` が指定され、トークンの `alg` と一致しない場合は
    /// [`CatError::AlgorithmMismatch`] を返す。
    ///
    /// 検証するのは署名だけであり、`catreplay` の接続束縛も `cti` / `exp` の必須条件も
    /// 検証しない。bearer トークンの接続束縛まで含めた検証には
    /// [`CatToken::verify_bearer`] を使うこと。
    pub fn verify_with(
        &self,
        crypto: &dyn CoseCrypto,
        key: &CoseKey,
        options: &VerifyOptions<'_>,
    ) -> Result<(), CatError> {
        let algorithm = self.header.algorithm.ok_or(CatError::MissingAlgorithm)?;
        if let Some(expected) = options.expected_algorithm
            && expected != algorithm
        {
            return Err(CatError::AlgorithmMismatch {
                token: algorithm,
                expected,
            });
        }
        if let Some(expected) = options.expected_type {
            let actual = match &self.header.typ {
                Some(Value::TextString(text)) => Some(text.as_str()),
                _ => None,
            };
            if actual != Some(expected) {
                return Err(CatError::TypeMismatch);
            }
        }
        crypto.verify(algorithm, key, &self.signing_input, &self.signature)?;
        Ok(())
    }

    /// bearer トークンを検証し、catreplay の接続束縛を確認する
    ///
    /// draft-ietf-moq-c4m-02 §3 / §7.2 の bearer トークン用の入口である。次の順に
    /// 検証し、すべて成功したときだけ `cache` の束縛状態を変更する。途中で失敗した
    /// 場合は `cache` を変更しないため、失敗したトークンが束縛状態を汚染することは
    /// ない。
    ///
    /// 1. `cnf` 付きトークンを拒否する。§4.1 のとおり `cnf` 付きトークンは MOQT の
    ///    アクションに DPoP proof を伴わなければ受理できないため、bearer 用のこの
    ///    入口では扱わない
    /// 2. 署名 / MAC を [`CatToken::verify_with`] で検証する
    /// 3. [`CatClaims::validate`] で `exp` / `nbf` / `iss` / `aud` と `moqt-reval` の
    ///    受理可否を検証する。`clock_tolerance_seconds` には `cache` の leeway を、
    ///    `revalidation_interval_seconds` には
    ///    [`BearerVerificationOptions::revalidation_interval_seconds`] を使う
    /// 4. `moqt` クレームが要求されたアクションを認可するか
    ///    [`CatClaims::authorize`] で検証する
    /// 5. `catreplay` が 1 ([`CatReplay::SingleConnection`]) なら `cti` と `exp` を
    ///    必須とし、`exp` + leeway を保持期限として [`BearerReplayCache::check_and_bind`]
    ///    で接続照合・登録する
    ///
    /// `catreplay` が無い / 0 ([`CatReplay::NotProtected`]) の場合はリプレイ保護を
    /// 行わず、`cache` に記録しない。2 ([`CatReplay::ImplementationDefined`]) は
    /// 実装定義のため本実装では未対応として拒否する (0 と同じ扱いにはしない)。
    ///
    /// `catreplay` 1 の期限検証は `cache` の leeway を使うため、通常の `exp` 検証と
    /// 保持期限は同じ値で判定される。参照時刻が `exp` + leeway と等しい間は受理し、
    /// 超えた場合は期限切れとして拒否する。
    ///
    /// [`CatClaims::validate`] はクレームだけを見る stateless な検証であり、単独では
    /// 接続束縛を保証しない。bearer トークンの検証にはこの入口を使うこと。
    pub fn verify_bearer(
        &self,
        crypto: &dyn CoseCrypto,
        key: &CoseKey,
        options: &BearerVerificationOptions<'_>,
        cache: &mut BearerReplayCache,
    ) -> Result<(), CatError> {
        // cnf 付きトークンは DPoP proof を伴う検証 (別の入口) の対象である
        if self.claims.confirmation.is_some() {
            return Err(CatError::BearerConfirmationNotSupported);
        }
        self.verify_with(crypto, key, &options.verify_options)?;
        // 期限検証の leeway は保持期限と同じ値を使う
        self.claims.validate(&ClaimValidationOptions {
            reference_time_seconds: options.reference_time_seconds,
            clock_tolerance_seconds: cache.leeway_seconds(),
            expected_issuers: options.expected_issuers,
            expected_audiences: options.expected_audiences,
            revalidation_interval_seconds: options.revalidation_interval_seconds,
        })?;
        if !self
            .claims
            .authorize(options.action, options.namespace, options.track_name)
        {
            return Err(CatError::ActionNotAuthorized(options.action));
        }
        match self.claims.cat_replay {
            // replay 保護なしのトークンはキャッシュに記録しない
            None | Some(CatReplay::NotProtected) => Ok(()),
            Some(CatReplay::SingleConnection) => {
                let cti = self
                    .claims
                    .cwt_id
                    .as_deref()
                    .ok_or(CatError::CatReplayRequiresClaim("cti"))?;
                let expiration = self
                    .claims
                    .expiration
                    .ok_or(CatError::CatReplayRequiresClaim("exp"))?;
                let retain_until = expiration + cache.leeway_seconds();
                // exp が有限でも leeway との加算が無限大になる場合がある
                if !retain_until.is_finite() {
                    return Err(CatError::NonFiniteNumber("catreplay retention"));
                }
                // ここまで全て成功したときだけ束縛状態を変更する
                cache.check_and_bind(
                    cti,
                    options.connection_id,
                    retain_until,
                    options.reference_time_seconds,
                )?;
                Ok(())
            }
            Some(CatReplay::ImplementationDefined) => Err(CatError::UnsupportedCatReplay(
                CatReplay::ImplementationDefined,
            )),
        }
    }
}

/// CAT のトークンを作るビルダー
///
/// 発行 (署名) には [`CoseCrypto`] の実装と秘密鍵が必要である。
#[derive(Debug, Clone, Default)]
pub struct CatTokenBuilder {
    /// 発行するクレームセット
    pub claims: CatClaims,
    /// protected ヘッダに置く鍵識別子 (`kid`)
    pub key_id: Option<KeyId>,
    /// COSE ヘッダの `typ`。未指定の場合は `"CAT"` を使う
    pub typ: Option<String>,
    /// 署名アルゴリズム。未指定の場合は鍵の種別から決める
    pub algorithm: Option<Algorithm>,
}

impl CatTokenBuilder {
    /// 空のビルダーを作る
    pub fn new() -> Self {
        Self::default()
    }

    /// `iss` を設定する
    pub fn issuer(mut self, issuer: impl Into<String>) -> Self {
        self.claims.issuer = Some(issuer.into());
        self
    }

    /// `sub` を設定する
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.claims.subject = Some(subject.into());
        self
    }

    /// `aud` を追加する
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.claims.audience.push(audience.into());
        self
    }

    /// `exp` (UNIX 秒) を設定する
    pub fn expiration(mut self, expiration: f64) -> Self {
        self.claims.expiration = Some(expiration);
        self
    }

    /// `nbf` (UNIX 秒) を設定する
    pub fn not_before(mut self, not_before: f64) -> Self {
        self.claims.not_before = Some(not_before);
        self
    }

    /// `iat` (UNIX 秒) を設定する
    pub fn issued_at(mut self, issued_at: f64) -> Self {
        self.claims.issued_at = Some(issued_at);
        self
    }

    /// `cti` をバイト文字列として設定する
    pub fn cwt_id(mut self, cwt_id: impl Into<Vec<u8>>) -> Self {
        self.claims.cwt_id = Some(cwt_id.into());
        self
    }

    /// `moqt` クレームを設定する
    pub fn moqt(mut self, moqt: MoqtClaim) -> Self {
        self.claims.moqt = Some(moqt);
        self
    }

    /// `moqt-reval` (再検証間隔、秒) を設定する
    pub fn moqt_reval(mut self, seconds: f64) -> Self {
        self.claims.moqt_reval = Some(seconds);
        self
    }

    /// `cnf` の `jkt` を IANA 登録の confirmation key 323 で設定する
    pub fn jwk_thumbprint(mut self, thumbprint: impl Into<Vec<u8>>) -> Self {
        let confirmation = self
            .claims
            .confirmation
            .get_or_insert_with(Default::default);
        confirmation.jwk_thumbprint = Some(thumbprint.into());
        self
    }

    /// `cnf` の `ckt` を IANA 登録の confirmation key 5 で設定する
    ///
    /// 値は RFC 9679 §3 の COSE Key Thumbprint を SHA-256 で計算した 32 バイトである。
    pub fn cose_key_thumbprint(mut self, thumbprint: impl Into<Vec<u8>>) -> Self {
        let confirmation = self
            .claims
            .confirmation
            .get_or_insert_with(Default::default);
        confirmation.cose_key_thumbprint = Some(thumbprint.into());
        self
    }

    /// `cnf` の confirmation key 3 に値を設定する
    ///
    /// IANA の CWT Confirmation Methods レジストリでは key 3 は `kid` であり
    /// (RFC 8747 §3.4)、draft-ietf-moq-c4m-01 §3.1.1 / 付録 A.4 のベクタは key 3 を
    /// `jkt` として使う。どちらも wire 上はバイト文字列のため、設定した値の意味は
    /// 検証側の [`ConfirmationKey3Interpretation`] で決まる。IANA の `jkt` を設定する
    /// 場合は [`CatTokenBuilder::jwk_thumbprint`] (323) を使うこと。
    pub fn c4m_draft_jwk_thumbprint(mut self, thumbprint: impl Into<Vec<u8>>) -> Self {
        let confirmation = self
            .claims
            .confirmation
            .get_or_insert_with(Default::default);
        confirmation.confirmation_key_3 = Some(thumbprint.into());
        self
    }

    /// `catdpop` を設定する
    pub fn catdpop(mut self, window_seconds: f64, honor_jti: bool) -> Self {
        self.claims.catdpop = Some(CatDpop::new(window_seconds, honor_jti));
        self
    }

    /// `catreplay` を設定する
    ///
    /// 値 1 ([`CatReplay::SingleConnection`]) のトークンを発行する場合は、検証時に
    /// `cti` と `exp` が必須になるため [`CatTokenBuilder::cwt_id`] と
    /// [`CatTokenBuilder::expiration`] も設定すること。
    pub fn cat_replay(mut self, cat_replay: CatReplay) -> Self {
        self.claims.cat_replay = Some(cat_replay);
        self
    }

    /// 任意のクレームを追加する
    ///
    /// 型付きフィールドを持つ claim key (`iss` / `moqt` / `catdpop` など) には専用の
    /// 設定メソッドを使うこと。ここに型付きキーを渡した場合は、型付きフィールドの
    /// 設定有無にかかわらずエンコード時に [`CatError::DuplicateClaim`] を返す。
    pub fn claim(mut self, key: i64, value: Value) -> Self {
        self.claims.raw.push((Value::integer(key), value));
        self
    }

    /// `kid` を設定する
    pub fn key_id(mut self, key_id: KeyId) -> Self {
        self.key_id = Some(key_id);
        self
    }

    /// `typ` を設定する
    pub fn typ(mut self, typ: impl Into<String>) -> Self {
        self.typ = Some(typ.into());
        self
    }

    /// 署名アルゴリズムを設定する
    pub fn algorithm(mut self, algorithm: Algorithm) -> Self {
        self.algorithm = Some(algorithm);
        self
    }

    /// compact 形式 (旧 draft-ietf-moq-c4m-01 付録 A) のトークンを発行する
    ///
    /// 旧形式との相互運用が必要な場合だけ使う。draft-ietf-moq-c4m-02 の標準形式は
    /// [`CatTokenBuilder::build_cose`] である。
    /// HMAC-SHA256 のアルゴリズム識別子は RFC 9053 の HMAC 256/256 (5) を使う。
    /// 旧ドラフト付録 A のベクタは -4 を使うが、IANA の COSE Algorithms レジストリでは
    /// -4 は A192KW であり発行には使わない (検証は
    /// [`super::cose::C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID`] も HMAC-SHA256 として受理する)。
    pub fn build_compact(
        &self,
        crypto: &dyn CoseCrypto,
        key: &CoseKey,
    ) -> Result<String, CatError> {
        let algorithm = self.signing_algorithm(key)?;
        let protected = self.encode_protected_header(algorithm.identifier())?;
        let payload = cbor::encode(&self.claims.encode()?)?;
        let protected_text = base64url_encode(&protected);
        let payload_text = base64url_encode(&payload);
        let signing_input = format!("{protected_text}.{payload_text}");
        let signature = crypto.sign(algorithm, key, signing_input.as_bytes())?;
        Ok(format!("{signing_input}.{}", base64url_encode(&signature)))
    }

    /// COSE 形式 (COSE_Sign1 / COSE_Mac0) のトークンを発行する
    ///
    /// draft-ietf-moq-c4m-02 の標準の直列化である。CWT タグ (61) と COSE タグ
    /// (17 / 18) を付与する。
    pub fn build_cose(&self, crypto: &dyn CoseCrypto, key: &CoseKey) -> Result<Vec<u8>, CatError> {
        self.build_cose_with(crypto, key, &CoseEncodingOptions::default())
    }

    /// タグの付与を指定して COSE 形式のトークンを発行する
    pub fn build_cose_with(
        &self,
        crypto: &dyn CoseCrypto,
        key: &CoseKey,
        options: &CoseEncodingOptions,
    ) -> Result<Vec<u8>, CatError> {
        let algorithm = self.signing_algorithm(key)?;
        let protected = self.encode_protected_header(algorithm.identifier())?;
        let payload = cbor::encode(&self.claims.encode()?)?;
        let message = if algorithm.is_mac() {
            CoseMessage::Mac0(CoseMac0 {
                protected,
                unprotected: Vec::new(),
                payload: Some(payload),
                tag: Vec::new(),
                cose_tagged: options.cose_tag,
                cwt_tagged: options.cwt_tag,
            })
        } else {
            CoseMessage::Sign1(CoseSign1 {
                protected,
                unprotected: Vec::new(),
                payload: Some(payload),
                signature: Vec::new(),
                cose_tagged: options.cose_tag,
                cwt_tagged: options.cwt_tag,
            })
        };
        let signing_input = message.signing_input()?;
        let signature = crypto.sign(algorithm, key, &signing_input)?;
        let message = match message {
            CoseMessage::Sign1(mut message) => {
                message.signature = signature;
                CoseMessage::Sign1(message)
            }
            CoseMessage::Mac0(mut message) => {
                message.tag = signature;
                CoseMessage::Mac0(message)
            }
        };
        Ok(message.encode(options)?)
    }

    /// 鍵の種別から署名アルゴリズムを決める
    fn signing_algorithm(&self, key: &CoseKey) -> Result<Algorithm, CatError> {
        if let Some(algorithm) = self.algorithm {
            return Ok(algorithm);
        }
        Ok(super::crypto::default_signing_algorithm(key))
    }

    /// protected ヘッダをエンコードする
    fn encode_protected_header(&self, algorithm_identifier: i64) -> Result<Vec<u8>, CatError> {
        let mut entries = vec![
            (
                Value::integer(HEADER_ALGORITHM),
                Value::integer(algorithm_identifier),
            ),
            (
                Value::integer(HEADER_TYPE),
                Value::TextString(self.typ.clone().unwrap_or_else(|| String::from("CAT"))),
            ),
        ];
        if let Some(key_id) = &self.key_id {
            let value = match key_id {
                KeyId::Bytes(bytes) => Value::ByteString(bytes.clone()),
                KeyId::Text(text) => Value::TextString(text.clone()),
            };
            entries.push((Value::integer(HEADER_KEY_ID), value));
        }
        Ok(cbor::encode(&Value::Map(entries))?)
    }
}

/// CAT のエラー
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatError {
    /// CBOR のエラー
    Cbor(CborError),
    /// COSE のエラー
    Cose(CoseError),
    /// C4M のクレームのエラー
    C4m(C4mError),
    /// 署名 / 検証のエラー
    Crypto(CryptoError),
    /// base64url のデコードに失敗した
    InvalidBase64,
    /// トークンの形式を判別できない
    InvalidTokenFormat,
    /// 期待した型と異なる
    UnexpectedType(&'static str),
    /// 同じ claim key が型付きフィールドと raw の両方にある
    DuplicateClaim(i64),
    /// RFC 8392 §9.1.2 で予約された claim key が使われている
    ReservedClaimKey(i64),
    /// `cnf` が複数の proof-of-possession 鍵表現を含む (RFC 8747 §3.1)
    MultipleConfirmationKeys,
    /// テキスト文字列の claim key が重複している
    DuplicateTextClaim,
    /// COSE ヘッダに `alg` が無い
    MissingAlgorithm,
    /// トークンの `typ` が期待する値と一致しない
    TypeMismatch,
    /// トークンの `alg` が期待するアルゴリズムと一致しない
    AlgorithmMismatch {
        /// トークンのアルゴリズム
        token: Algorithm,
        /// 期待したアルゴリズム
        expected: Algorithm,
    },
    /// MOQT の Auth Token Type が CAT (0x01) 以外である
    InvalidAuthTokenType(u64),
    /// detached payload は扱わない
    DetachedPayload,
    /// 数値クレームが有限でない (NaN / 無限大)
    NonFiniteNumber(&'static str),
    /// `catreplay` が 0 / 1 / 2 以外の符号なし整数である
    InvalidCatReplayValue(u64),
    /// `catreplay` が 1 なのに必須のクレームが無い
    CatReplayRequiresClaim(&'static str),
    /// `ckt` の長さが SHA-256 のサムプリント長 (32 バイト) と異なる
    InvalidCoseKeyThumbprintLength(usize),
    /// `catreplay` が実装定義 (2) のため本実装では未対応である
    UnsupportedCatReplay(CatReplay),
    /// bearer 検証で `cnf` 付きトークンを受けた
    BearerConfirmationNotSupported,
    /// 要求されたアクションが `moqt` クレームに認可されていない
    ActionNotAuthorized(MoqtAction),
    /// クレームの検証エラー
    Claims(ClaimValidationError),
    /// bearer トークンの接続束縛のエラー
    BearerReplay(BearerReplayError),
}

impl fmt::Display for CatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cbor(error) => write!(f, "CBOR error: {error}"),
            Self::Cose(error) => write!(f, "COSE error: {error}"),
            Self::C4m(error) => write!(f, "C4M claim error: {error}"),
            Self::Crypto(error) => write!(f, "crypto error: {error}"),
            Self::InvalidBase64 => write!(f, "invalid base64url encoding"),
            Self::InvalidTokenFormat => write!(f, "invalid CAT token format"),
            Self::UnexpectedType(expected) => write!(f, "expected {expected}"),
            Self::DuplicateClaim(key) => write!(f, "duplicate claim key: {key}"),
            Self::ReservedClaimKey(key) => write!(f, "claim key {key} is reserved"),
            Self::MultipleConfirmationKeys => {
                write!(
                    f,
                    "cnf must represent only a single proof-of-possession key"
                )
            }
            Self::DuplicateTextClaim => write!(f, "duplicate text claim key"),
            Self::MissingAlgorithm => write!(f, "COSE header has no alg parameter"),
            Self::TypeMismatch => write!(f, "token typ does not match the expected type"),
            Self::AlgorithmMismatch { token, expected } => write!(
                f,
                "token algorithm {:?} does not match expected {:?}",
                token, expected
            ),
            Self::InvalidAuthTokenType(token_type) => {
                write!(f, "unsupported MOQT auth token type: {token_type:#x}")
            }
            Self::DetachedPayload => write!(f, "detached payload is not supported"),
            Self::NonFiniteNumber(name) => write!(f, "{name} must be finite"),
            Self::InvalidCatReplayValue(value) => write!(f, "invalid catreplay value: {value}"),
            Self::CatReplayRequiresClaim(name) => {
                write!(f, "catreplay 1 requires the {name} claim")
            }
            Self::InvalidCoseKeyThumbprintLength(length) => write!(
                f,
                "ckt must be a {COSE_KEY_THUMBPRINT_SHA256_LENGTH}-byte SHA-256 thumbprint, got {length} bytes"
            ),
            Self::UnsupportedCatReplay(replay) => {
                write!(f, "catreplay value {} is not supported", replay.key())
            }
            Self::BearerConfirmationNotSupported => {
                write!(f, "bearer token must not have a cnf claim")
            }
            Self::ActionNotAuthorized(action) => {
                write!(f, "token does not authorize the {} action", action.name())
            }
            Self::Claims(error) => write!(f, "claim validation error: {error}"),
            Self::BearerReplay(error) => write!(f, "bearer replay error: {error}"),
        }
    }
}

impl core::error::Error for CatError {}

impl From<CborError> for CatError {
    fn from(error: CborError) -> Self {
        Self::Cbor(error)
    }
}

impl From<CoseError> for CatError {
    fn from(error: CoseError) -> Self {
        Self::Cose(error)
    }
}

impl From<C4mError> for CatError {
    fn from(error: C4mError) -> Self {
        Self::C4m(error)
    }
}

impl From<CryptoError> for CatError {
    fn from(error: CryptoError) -> Self {
        Self::Crypto(error)
    }
}

impl From<ClaimValidationError> for CatError {
    fn from(error: ClaimValidationError) -> Self {
        Self::Claims(error)
    }
}

impl From<BearerReplayError> for CatError {
    fn from(error: BearerReplayError) -> Self {
        Self::BearerReplay(error)
    }
}

/// パディング無しの base64url でエンコードする (RFC 4648 §5)
fn base64url_encode(bytes: &[u8]) -> String {
    super::base64url::encode(bytes)
}

/// パディング無しの base64url をデコードする (RFC 4648 §5)
fn base64url_decode(text: &str) -> Result<Vec<u8>, CatError> {
    super::base64url::decode(text).map_err(|_| CatError::InvalidBase64)
}

#[cfg(test)]
mod tests {
    use super::{CLAIM_CAT_REPLAY, is_typed_claim_key};
    use crate::c4m::{CLAIM_MOQT, CLAIM_MOQT_REVAL};

    #[test]
    fn typed_claim_keys_include_c4m_claim_labels() {
        // draft-ietf-moq-c4m-02 付録 A 冒頭の Private Use の暫定 label を採用する
        assert_eq!(CLAIM_MOQT, -65537);
        assert_eq!(CLAIM_MOQT_REVAL, -65538);
        // 暫定 label は型付きで解釈する
        assert!(is_typed_claim_key(CLAIM_MOQT));
        assert!(is_typed_claim_key(CLAIM_MOQT_REVAL));
        // catreplay は型付きで解釈するため raw との重複判定にも含める
        assert!(is_typed_claim_key(CLAIM_CAT_REPLAY));
        // 旧 draft-01 のベクタの 327 / 328 は暫定 label の alias にしない
        assert!(!is_typed_claim_key(327));
        assert!(!is_typed_claim_key(328));
        // 負の label でも暫定 label 以外は型付きにしない (-65536 は Specification Required、
        // -65536 未満が Private Use。RFC 8392 §9.1.1)
        assert!(!is_typed_claim_key(-65536));
        assert!(!is_typed_claim_key(-65539));
    }
}
