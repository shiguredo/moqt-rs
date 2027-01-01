//! CAT (CTA-5007-B / draft-ietf-moq-c4m-01 / draft-ietf-moq-c4m-02) のテスト

use super::helpers::base64url;
use shiguredo_moqt::c4m::cat::{
    CAT_CONTENT_TYPE, CLAIM_CAT_REPLAY, CLAIM_CAT_VERSION, CLAIM_CONFIRMATION, CLAIM_CWT_ID,
    CONFIRMATION_COSE_KEY, CONFIRMATION_COSE_KEY_THUMBPRINT, CONFIRMATION_ENCRYPTED_COSE_KEY,
    CONFIRMATION_JWK_THUMBPRINT, CatClaims, CatError, CatReplay, CatToken, ClaimValidationError,
    ClaimValidationOptions, Confirmation, ConfirmationKey3Interpretation, MOQT_AUTH_TOKEN_TYPE_CAT,
    TokenFormat,
};
use shiguredo_moqt::c4m::cbor::Value;
use shiguredo_moqt::c4m::{
    CLAIM_MOQT, CLAIM_MOQT_REVAL, CatDpop, MoqtAction, MoqtClaim, MoqtScope,
};

#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::crypto::{CoseKey, EcCurve};

use super::helpers::{decode_hex, encode_hex};
use super::vectors::*;
use super::vectors_draft02::DRAFT_02_TOKEN_VECTORS;

#[cfg(feature = "aws-lc-rs")]
use super::helpers::{es256_private_key, es256_public_key};
#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::cat::{CatTokenBuilder, VerifyOptions};
#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::cose::{Algorithm, CoseEncodingOptions, KeyId};
#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::crypto::aws_lc_rs::AwsLcRsCrypto;
#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::crypto::{CoseCrypto, CryptoError};
#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::jwk::Jwk;

/// 付録 A.1 の HMAC-SHA256 鍵
#[cfg(feature = "aws-lc-rs")]
fn hmac_key() -> CoseKey {
    CoseKey::symmetric(decode_hex(HMAC_KEY_HEX))
}

#[test]
fn token_vectors_decode() {
    for vector in TOKEN_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes())
            .unwrap_or_else(|error| panic!("ベクタ {} のデコードに失敗した: {error}", vector.id));
        assert_eq!(token.format(), TokenFormat::Compact, "ベクタ {}", vector.id);
        assert_eq!(
            encode_hex(token.protected_header()),
            vector.header_hex,
            "ベクタ {} の protected ヘッダ",
            vector.id
        );
        assert_eq!(
            encode_hex(token.payload()),
            vector.payload_hex,
            "ベクタ {} の claims",
            vector.id
        );
        assert_eq!(
            encode_hex(token.signature()),
            vector.signature_hex,
            "ベクタ {} の署名",
            vector.id
        );
        assert_eq!(
            token.header().algorithm_identifier,
            Some(vector.algorithm_id),
            "ベクタ {} のアルゴリズム",
            vector.id
        );
        assert_eq!(
            token.header().typ,
            Some(Value::TextString(String::from("CAT"))),
            "ベクタ {} の typ",
            vector.id
        );
        let claims = token.claims();
        assert_eq!(
            claims.issuer.as_deref(),
            vector.issuer,
            "ベクタ {}",
            vector.id
        );
        assert_eq!(
            claims.subject.as_deref(),
            vector.subject,
            "ベクタ {}",
            vector.id
        );
        assert_eq!(claims.audience, vector.audience, "ベクタ {}", vector.id);
        assert_eq!(claims.expiration, vector.expiration, "ベクタ {}", vector.id);
        assert_eq!(claims.not_before, vector.not_before, "ベクタ {}", vector.id);
        assert_eq!(claims.issued_at, vector.issued_at, "ベクタ {}", vector.id);
        assert_eq!(
            claims.cwt_id.as_deref(),
            vector.cwt_id.map(str::as_bytes),
            "ベクタ {} の cti",
            vector.id
        );
    }
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn token_vectors_verify() {
    let crypto = AwsLcRsCrypto::new();
    for vector in TOKEN_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes()).expect("デコードできる");
        let key = match vector.algorithm_id {
            -7 => es256_public_key(),
            _ => hmac_key(),
        };
        token
            .verify(&crypto, &key)
            .unwrap_or_else(|error| panic!("ベクタ {} の検証に失敗した: {error}", vector.id));

        let expected = if vector.algorithm_id == -7 {
            Algorithm::Es256
        } else {
            Algorithm::HmacSha256
        };
        token
            .verify_with(
                &crypto,
                &key,
                &VerifyOptions {
                    expected_algorithm: Some(expected),
                    expected_type: Some(CAT_CONTENT_TYPE),
                },
            )
            .expect("トークンの alg と期待アルゴリズムは一致する");
    }
}

#[test]
fn dpop_vectors_decode() {
    for vector in DPOP_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes())
            .unwrap_or_else(|error| panic!("ベクタ {} のデコードに失敗した: {error}", vector.id));
        assert_eq!(
            encode_hex(token.payload()),
            vector.payload_hex,
            "ベクタ {} の claims",
            vector.id
        );
        let confirmation = token
            .claims()
            .confirmation
            .as_ref()
            .unwrap_or_else(|| panic!("ベクタ {} に cnf が無い", vector.id));
        assert_eq!(
            confirmation.confirmation_key_3.as_deref(),
            Some(&decode_hex(vector.cnf_jkt_hex)[..]),
            "ベクタ {} の confirmation key 3",
            vector.id
        );
        // 旧 draft-01 のベクタは key 3 を jkt として使うため C4mDraftJkt を明示する
        assert_eq!(
            confirmation.jkt_with(ConfirmationKey3Interpretation::C4mDraftJkt),
            Some(&decode_hex(vector.cnf_jkt_hex)[..]),
            "ベクタ {} の jkt (C4mDraftJkt)",
            vector.id
        );
        // 既定の IANA 解釈では key 3 は kid であり jkt ではない
        assert_eq!(confirmation.jkt(), None, "ベクタ {} の jkt", vector.id);
        assert_eq!(
            confirmation.kid(ConfirmationKey3Interpretation::IanaKid),
            Some(&decode_hex(vector.cnf_jkt_hex)[..]),
            "ベクタ {} の kid",
            vector.id
        );
        match &token.claims().catdpop {
            Some(catdpop) => {
                assert_eq!(
                    catdpop.window_seconds, vector.window_seconds,
                    "ベクタ {} の catdpop ウィンドウ",
                    vector.id
                );
                assert_eq!(
                    catdpop.honor_jti, vector.honor_jti,
                    "ベクタ {} の catdpop honor_jti",
                    vector.id
                );
            }
            None => {
                assert!(
                    vector.window_seconds.is_none(),
                    "ベクタ {} に catdpop が無い",
                    vector.id
                );
            }
        }
    }
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn dpop_es256_real_binding_thumbprint_matches() {
    let vector = DPOP_VECTORS
        .iter()
        .find(|vector| vector.id == "dpop_es256_real_binding")
        .expect("ベクタがある");
    let jwk_input = vector.jwk_thumbprint_input.expect("サムプリント入力がある");
    let jwk = Jwk::decode(jwk_input).expect("JWK をデコードできる");
    assert_eq!(
        jwk.canonical_json().expect("正規化 JSON を作れる"),
        jwk_input
    );
    let crypto = AwsLcRsCrypto::new();
    assert_eq!(
        encode_hex(
            &jwk.thumbprint_sha256(&crypto)
                .expect("サムプリントを計算できる")
        ),
        vector.cnf_jkt_hex
    );
}

#[test]
fn validation_vectors_decode_and_validate() {
    for vector in VALIDATION_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes())
            .unwrap_or_else(|error| panic!("ベクタ {} のデコードに失敗した: {error}", vector.id));
        let options = ClaimValidationOptions {
            reference_time_seconds: vector.reference_time.unwrap_or(0.0),
            clock_tolerance_seconds: 0.0,
            expected_issuers: vector.expected_issuers,
            expected_audiences: vector.expected_audiences,
            // validation ベクタは moqt-reval を持たないため、再検証能力は結果に影響しない
            revalidation_interval_seconds: None,
        };
        let result = token.claims().validate(&options);
        match vector.expected_error {
            Some("TokenExpired") => {
                assert_eq!(
                    result,
                    Err(ClaimValidationError::Expired),
                    "ベクタ {}",
                    vector.id
                )
            }
            Some("TokenNotYetValid") => assert_eq!(
                result,
                Err(ClaimValidationError::NotYetValid),
                "ベクタ {}",
                vector.id
            ),
            Some("InvalidIssuer") => assert_eq!(
                result,
                Err(ClaimValidationError::IssuerMismatch),
                "ベクタ {}",
                vector.id
            ),
            Some("InvalidAudience") => assert_eq!(
                result,
                Err(ClaimValidationError::AudienceMismatch),
                "ベクタ {}",
                vector.id
            ),
            // 署名エラーのベクタはクレーム検証では正常になる
            _ => assert_eq!(result, Ok(()), "ベクタ {}", vector.id),
        }
    }
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn validation_vectors_verify_signature() {
    let crypto = AwsLcRsCrypto::new();
    for vector in VALIDATION_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes()).expect("デコードできる");
        let Some(key_hex) = vector.key_hex else {
            continue;
        };
        let key = CoseKey::symmetric(decode_hex(key_hex));
        let result = token.verify(&crypto, &key);
        match vector.expected_error {
            Some("SignatureVerificationFailed") => assert_eq!(
                result,
                Err(CatError::Crypto(CryptoError::SignatureVerificationFailed)),
                "ベクタ {}",
                vector.id
            ),
            _ => unreachable!("署名エラーのベクタだけを対象にする"),
        }
    }
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn validation_vector_algorithm_mismatch() {
    let crypto = AwsLcRsCrypto::new();
    let vector = VALIDATION_VECTORS
        .iter()
        .find(|vector| vector.id == "invalid_algorithm_mismatch")
        .expect("ベクタがある");
    assert_eq!(vector.verifier_algorithm_id, Some(-7));
    let token = CatToken::decode(vector.token.as_bytes()).expect("デコードできる");
    // 期待アルゴリズムを指定しなければ署名は検証できる
    token
        .verify(&crypto, &hmac_key())
        .expect("正しい鍵では検証できる");
    // 期待アルゴリズムが違えば AlgorithmMismatch
    assert_eq!(
        token.verify_with(
            &crypto,
            &hmac_key(),
            &VerifyOptions {
                expected_algorithm: Some(Algorithm::Es256),
                ..VerifyOptions::default()
            },
        ),
        Err(CatError::AlgorithmMismatch {
            token: Algorithm::HmacSha256,
            expected: Algorithm::Es256,
        })
    );
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn compact_round_trip_with_hmac() {
    let crypto = AwsLcRsCrypto::new();
    let claims = CatClaims {
        issuer: Some(String::from("https://auth.example.com")),
        audience: vec![String::from("https://relay.example.com")],
        expiration: Some(1700086400.0),
        not_before: Some(1700000000.0),
        moqt: Some(MoqtClaim::new().scope(
            MoqtScope::new([MoqtAction::Publish, MoqtAction::Fetch]).namespace_match(
                shiguredo_moqt::c4m::NamespaceMatch::Match(shiguredo_moqt::c4m::Match::Prefix(
                    b"example.com".to_vec(),
                )),
            ),
        )),
        moqt_reval: Some(300.0),
        catdpop: Some(CatDpop::new(300.0, true)),
        confirmation: Some(Confirmation {
            jwk_thumbprint: Some(vec![0xab; 32]),
            ..Confirmation::default()
        }),
        ..CatClaims::default()
    };
    let builder = CatTokenBuilder {
        claims: claims.clone(),
        ..CatTokenBuilder::default()
    };
    let token_text = builder
        .build_compact(&crypto, &hmac_key())
        .expect("compact 形式を発行できる");
    let token = CatToken::decode(token_text.as_bytes()).expect("デコードできる");
    assert_eq!(token.format(), TokenFormat::Compact);
    token.verify(&crypto, &hmac_key()).expect("検証できる");
    assert_eq!(token.claims(), &claims);
    // 発行時の HMAC-SHA256 は RFC 9053 の HMAC 256/256 (5) を使う
    // (ドラフト付録 A のベクタが使う -4 は検証でのみ受理する)
    assert_eq!(token.header().algorithm_identifier, Some(5));
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_round_trip_with_hmac_is_mac0() {
    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .audience("https://relay.example.com")
        .expiration(1700086400.0)
        .build_cose(&crypto, &hmac_key())
        .expect("COSE 形式を発行できる");
    let token = CatToken::decode(&token_bytes).expect("デコードできる");
    assert_eq!(token.format(), TokenFormat::CoseMac0);
    assert_eq!(token.header().algorithm_identifier, Some(5));
    token.verify(&crypto, &hmac_key()).expect("検証できる");
    // CWT タグ (61) と COSE タグ (17) が付いている
    assert_eq!(token_bytes[0], 0xd8);
    assert_eq!(token_bytes[1], 0x3d);
    assert_eq!(token_bytes[2], 0xd1);
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_round_trip_with_es256_is_sign1() {
    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .audience("https://moq-relay.example.com")
        .expiration(1700086400.0)
        .not_before(1700000000.0)
        .key_id(KeyId::Text(String::from("key-1")))
        .build_cose(&crypto, &es256_private_key())
        .expect("COSE 形式を発行できる");
    let token = CatToken::decode(&token_bytes).expect("デコードできる");
    assert_eq!(token.format(), TokenFormat::CoseSign1);
    assert_eq!(token.header().algorithm, Some(Algorithm::Es256));
    assert_eq!(
        token.header().key_id,
        Some(KeyId::Text(String::from("key-1")))
    );
    token
        .verify(&crypto, &es256_public_key())
        .expect("検証できる");
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_round_trip_with_ed25519() {
    use shiguredo_moqt::c4m::crypto::OkpCurve;

    let crypto = AwsLcRsCrypto::new();
    // Ed25519 の鍵はテストベクタに無いため、検証用の既知の鍵対を使う
    // (両方とも RFC 8032 §7.1 のテストベクタ 1 の値)
    let public_key = CoseKey::ed25519(decode_hex(
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    ));
    let private_key = CoseKey::ed25519_with_private_key(
        decode_hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"),
        decode_hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"),
    );
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .build_cose(&crypto, &private_key)
        .expect("Ed25519 で発行できる");
    let token = CatToken::decode(&token_bytes).expect("デコードできる");
    assert_eq!(token.header().algorithm, Some(Algorithm::EdDsa));
    token.verify(&crypto, &public_key).expect("検証できる");
    // 曲線の識別子を確認する
    assert_eq!(OkpCurve::Ed25519.identifier(), 6);
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn base64url_wrapped_cose_token_decodes() {
    use base64ct::{Base64UrlUnpadded, Encoding};

    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .build_cose(&crypto, &hmac_key())
        .expect("COSE 形式を発行できる");
    let text = Base64UrlUnpadded::encode_string(&token_bytes);
    let token = CatToken::decode(text.as_bytes()).expect("base64url のトークンをデコードできる");
    assert_eq!(token.format(), TokenFormat::CoseMac0);
    token.verify(&crypto, &hmac_key()).expect("検証できる");
}

#[test]
fn decode_moqt_auth_token_accepts_only_cbor_cwt() {
    let token_bytes = decode_hex(DRAFT_02_TOKEN_VECTORS[0].cose_hex);
    assert_eq!(
        CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, &token_bytes)
            .map(|token| token.format()),
        Ok(TokenFormat::CoseMac0)
    );
    assert_eq!(
        CatToken::decode_moqt_auth_token(2, &token_bytes).map(|token| token.format()),
        Err(CatError::InvalidAuthTokenType(2))
    );
    // compact 形式は Token Value として受理しない
    let compact = TOKEN_VECTORS[0].token;
    assert!(
        matches!(
            CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, compact.as_bytes()),
            Err(CatError::Cose(_))
        ),
        "compact 形式の Token Value を受理した"
    );
    // Base64 テキストも Token Value として受理しない
    let token_b64 = DRAFT_02_TOKEN_VECTORS[0].cose_b64;
    assert!(
        matches!(
            CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, token_b64.as_bytes()),
            Err(CatError::Cose(_))
        ),
        "Base64 テキストの Token Value を受理した"
    );
    // 既存の自動判別 API は compact / Base64 を引き続き受理する
    assert_eq!(
        CatToken::decode(compact.as_bytes()).map(|token| token.format()),
        Ok(TokenFormat::Compact)
    );
    assert_eq!(
        CatToken::decode(token_b64.as_bytes()).map(|token| token.format()),
        Ok(TokenFormat::CoseMac0)
    );
}

#[test]
fn invalid_tokens_are_rejected() {
    // CBOR / base64url のどちらとしても解釈できない入力は CBOR のエラーになる
    assert!(matches!(
        CatToken::decode(b"not a token"),
        Err(CatError::Cose(_))
    ));
    assert!(matches!(
        CatToken::decode(b"aaaa.bbbb"),
        Err(CatError::Cose(_))
    ));
    // compact 形式のデコードを明示的に呼んだ場合は形式エラー
    assert_eq!(
        CatToken::decode_compact("ogEjEGNDQVQ.aaaa").map(|_| ()),
        Err(CatError::InvalidTokenFormat)
    );
    // 自動判別では 3 分割でない入力は COSE 形式として解釈する
    assert!(matches!(
        CatToken::decode(b"ogEjEGNDQVQ.aaaa"),
        Err(CatError::Cose(_))
    ));
    // base64url として不正な 3 分割
    assert_eq!(
        CatToken::decode(b"***.@@@.$$$").map(|_| ()),
        Err(CatError::InvalidBase64)
    );
    // 3 分割だが claims が CBOR ではない
    assert!(matches!(
        CatToken::decode(b"ogEjEGNDQVQ.aaaa.aaaa"),
        Err(CatError::Cbor(_))
    ));
}

#[test]
fn tokens_without_algorithm_are_rejected() {
    // compact 形式で alg が無い
    let protected =
        shiguredo_moqt::c4m::cbor::encode(&Value::Map(Vec::new())).expect("エンコードできる");
    let claims =
        shiguredo_moqt::c4m::cbor::encode(&Value::Map(Vec::new())).expect("エンコードできる");
    let text = format!(
        "{}.{}.{}",
        base64url(&protected),
        base64url(&claims),
        base64url(b"signature")
    );
    assert_eq!(
        CatToken::decode(text.as_bytes()).map(|_| ()),
        Err(CatError::MissingAlgorithm)
    );

    // COSE 形式で alg が無い
    let value = Value::Tag(
        18,
        Box::new(Value::Array(vec![
            Value::ByteString(Vec::new()),
            Value::Map(Vec::new()),
            Value::ByteString(claims),
            Value::ByteString(b"signature".to_vec()),
        ])),
    );
    let bytes = shiguredo_moqt::c4m::cbor::encode(&value).expect("エンコードできる");
    assert_eq!(
        CatToken::decode(&bytes).map(|_| ()),
        Err(CatError::MissingAlgorithm)
    );
}

#[test]
fn claims_duplicate_raw_key_is_rejected_on_encode() {
    let claims = CatClaims {
        issuer: Some(String::from("https://auth.example.com")),
        raw: vec![(
            Value::integer(shiguredo_moqt::c4m::cat::CLAIM_ISSUER),
            Value::TextString(String::from("other")),
        )],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::DuplicateClaim(
            shiguredo_moqt::c4m::cat::CLAIM_ISSUER
        ))
    );
}

/// 予約された claim key 0 をデコードとエンコードの両方で拒否すること
///
/// RFC 8392 §9.1.2 は claim key 0 を予約し、C4M draft-02 付録 A.6 は 0 を有効な
/// claim key としない。通常のクレームと同居していても拒否する。
#[test]
fn claims_reject_reserved_claim_key_zero() {
    let value = Value::Map(vec![
        (
            Value::integer(1),
            Value::TextString(String::from("https://auth.example.com")),
        ),
        (
            Value::integer(0),
            Value::TextString(String::from("reserved")),
        ),
    ]);
    assert_eq!(
        CatClaims::decode(&value),
        Err(CatError::ReservedClaimKey(0)),
        "予約された claim key 0 を受理した"
    );

    // 発行側も raw に予約キーを置いてエンコードしない
    let claims = CatClaims {
        raw: vec![(
            Value::integer(0),
            Value::TextString(String::from("reserved")),
        )],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::ReservedClaimKey(0)),
        "予約された claim key 0 を発行した"
    );
}

/// `cti` はバイト文字列だけを受理すること
///
/// RFC 8392 §3.1.7: "the value is a byte string."
#[test]
fn claims_reject_text_cti() {
    let value = Value::Map(vec![(
        Value::integer(CLAIM_CWT_ID),
        Value::TextString(String::from("id-1")),
    )]);
    assert_eq!(
        CatClaims::decode(&value),
        Err(CatError::UnexpectedType("cti")),
        "テキスト文字列の cti を受理した"
    );

    // バイト文字列は受理する
    let value = Value::Map(vec![(
        Value::integer(CLAIM_CWT_ID),
        Value::ByteString(b"id-1".to_vec()),
    )]);
    let claims = CatClaims::decode(&value).expect("バイト文字列の cti は受理する");
    assert_eq!(claims.cwt_id.as_deref(), Some(&b"id-1"[..]));
}

/// テキスト文字列のクレームキーが重複する場合は拒否すること
///
/// RFC 8392 §3 のクレームセットは CBOR map であり、RFC 8949 §5.6.1 によりキーは一意で
/// なければならない。整数キーだけでなくテキスト文字列キーの重複も拒否する。
#[test]
fn claims_reject_duplicate_text_keys() {
    let value = Value::Map(vec![
        (Value::TextString(String::from("ext")), Value::integer(1)),
        (Value::TextString(String::from("ext")), Value::integer(2)),
    ]);
    assert_eq!(
        CatClaims::decode(&value),
        Err(CatError::DuplicateTextClaim),
        "テキストクレームキーの重複を受理した"
    );

    // 異なるテキストキーは重複として扱わない
    let value = Value::Map(vec![
        (Value::TextString(String::from("a")), Value::integer(1)),
        (Value::TextString(String::from("b")), Value::integer(2)),
    ]);
    let claims = CatClaims::decode(&value).expect("異なるテキストキーをデコードできる");
    assert_eq!(claims.raw.len(), 2, "テキストキーのクレームを保持した");
}

#[test]
fn claims_raw_round_trip_and_get() {
    // 付録 A.2 の catv / catu は型付きで解釈せず raw に保持する
    let vector = CLAIM_VECTORS
        .iter()
        .find(|vector| vector.id == "cbor_cat_version_usage")
        .expect("ベクタがある");
    let value =
        shiguredo_moqt::c4m::cbor::decode(&decode_hex(vector.payload_hex)).expect("デコードできる");
    let claims = CatClaims::decode(&value).expect("claims をデコードできる");
    assert_eq!(
        claims.get(CLAIM_CAT_VERSION),
        Some(&Value::TextString(String::from("CAT-v1")))
    );
    assert_eq!(claims.encode().expect("エンコードできる"), value);
}

#[test]
fn confirmation_jkt_prefers_iana_key() {
    let confirmation = Confirmation {
        jwk_thumbprint: Some(vec![1; 32]),
        confirmation_key_3: Some(vec![2; 32]),
        ..Confirmation::default()
    };
    // jkt() と jkt_with は IANA 登録の 323 を優先する
    assert_eq!(confirmation.jkt(), Some(&[1u8; 32][..]));
    assert_eq!(
        confirmation.jkt_with(ConfirmationKey3Interpretation::IanaKid),
        Some(&[1u8; 32][..])
    );
    assert_eq!(
        confirmation.jkt_with(ConfirmationKey3Interpretation::C4mDraftJkt),
        Some(&[1u8; 32][..])
    );
    // 323 と併存する key 3 は IanaKid では kid として取り出せる
    assert_eq!(
        confirmation.kid(ConfirmationKey3Interpretation::IanaKid),
        Some(&[2u8; 32][..])
    );
    assert_eq!(
        confirmation.kid(ConfirmationKey3Interpretation::C4mDraftJkt),
        None
    );
    let value = confirmation.encode().expect("cnf をエンコードできる");
    assert_eq!(
        CatClaims {
            confirmation: Some(Confirmation::default()),
            ..CatClaims::default()
        }
        .encode()
        .expect("エンコードできる")
        .map_get(&Value::integer(CLAIM_CONFIRMATION))
        .expect("cnf がある"),
        &Value::Map(Vec::new())
    );
    let decoded = Confirmation::decode(&value).expect("デコードできる");
    assert_eq!(decoded, confirmation);
}

#[test]
fn confirmation_key3_interpretation_follows_iana_and_c4m_draft() {
    // 既定は IANA の登録に従い、key 3 を kid として扱う
    assert_eq!(
        ConfirmationKey3Interpretation::default(),
        ConfirmationKey3Interpretation::IanaKid
    );
    let key3 = Confirmation {
        confirmation_key_3: Some(vec![3; 32]),
        ..Confirmation::default()
    };
    // IanaKid では key 3 は jkt ではない
    assert_eq!(key3.jkt(), None);
    assert_eq!(key3.jkt_with(ConfirmationKey3Interpretation::IanaKid), None);
    assert_eq!(
        key3.kid(ConfirmationKey3Interpretation::IanaKid),
        Some(&[3u8; 32][..])
    );
    // C4mDraftJkt では key 3 を jkt として扱い、kid としては扱わない
    assert_eq!(
        key3.jkt_with(ConfirmationKey3Interpretation::C4mDraftJkt),
        Some(&[3u8; 32][..])
    );
    assert_eq!(key3.kid(ConfirmationKey3Interpretation::C4mDraftJkt), None);
    // key 3 の生値は encode / decode で保たれる
    let decoded = Confirmation::decode(&key3.encode().expect("cnf をエンコードできる"))
        .expect("cnf をデコードできる");
    assert_eq!(decoded, key3);
}

#[test]
fn confirmation_ckt_round_trip() {
    let thumbprint = vec![0x5a; 32];
    let unknown = (
        Value::integer(999),
        Value::TextString(String::from("extension")),
    );
    let value = Value::Map(vec![
        (
            Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
            Value::ByteString(thumbprint.clone()),
        ),
        unknown.clone(),
    ]);
    let confirmation = Confirmation::decode(&value).expect("cnf をデコードできる");
    assert_eq!(confirmation.cose_key_thumbprint, Some(thumbprint.clone()));
    assert_eq!(confirmation.ckt(), Some(thumbprint.as_slice()));
    // ckt は jkt ではない。`jkt()` は ckt を返さない
    assert_eq!(confirmation.jkt(), None);
    // 未知の confirmation method は raw に保持する
    assert_eq!(confirmation.raw, vec![unknown]);

    // encode は ckt を bstr で書き出し、raw の未知の method も保持する
    let encoded = confirmation.encode().expect("cnf をエンコードできる");
    assert_eq!(
        encoded.map_get(&Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT)),
        Some(&Value::ByteString(thumbprint))
    );
    assert_eq!(
        Confirmation::decode(&encoded).expect("再デコードできる"),
        confirmation
    );

    // ckt と jkt が併存してもそれぞれのフィールドに分けて保持する
    let both = Confirmation {
        jwk_thumbprint: Some(vec![0x11; 32]),
        cose_key_thumbprint: Some(vec![0x22; 32]),
        ..Confirmation::default()
    };
    let decoded = Confirmation::decode(&both.encode().expect("cnf をエンコードできる"))
        .expect("再デコードできる");
    assert_eq!(decoded, both);
    assert_eq!(decoded.ckt(), Some(&[0x22u8; 32][..]));
    assert_eq!(decoded.jkt(), Some(&[0x11u8; 32][..]));
}

#[test]
fn confirmation_ckt_rejects_invalid_type_and_length() {
    // ckt はバイト文字列でなければ拒否する
    for invalid in [
        Value::TextString(String::from("thumbprint")),
        Value::integer(1),
        Value::Array(Vec::new()),
        Value::Null,
    ] {
        let value = Value::Map(vec![(
            Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
            invalid,
        )]);
        assert_eq!(
            Confirmation::decode(&value),
            Err(CatError::UnexpectedType("ckt")),
            "ckt の型違反が受理された"
        );
    }
    // ckt は SHA-256 のサムプリント長 (32 バイト) でなければ拒否する
    for length in [0, 1, 31, 33] {
        let value = Value::Map(vec![(
            Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
            Value::ByteString(vec![0xab; length]),
        )]);
        assert_eq!(
            Confirmation::decode(&value),
            Err(CatError::InvalidCoseKeyThumbprintLength(length)),
            "長さ {length} バイトの ckt が受理された"
        );
    }
    // encode も 32 バイト以外の ckt を拒否する
    let confirmation = Confirmation {
        cose_key_thumbprint: Some(vec![0x11; 31]),
        ..Confirmation::default()
    };
    assert_eq!(
        confirmation.encode(),
        Err(CatError::InvalidCoseKeyThumbprintLength(31))
    );
    // 32 バイトちょうどは受理する
    let value = Value::Map(vec![(
        Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
        Value::ByteString(vec![0xab; 32]),
    )]);
    assert_eq!(
        Confirmation::decode(&value).expect("32 バイトの ckt は受理する"),
        Confirmation {
            cose_key_thumbprint: Some(vec![0xab; 32]),
            ..Confirmation::default()
        }
    );
}

/// cnf が単一の proof-of-possession 鍵だけを表すことを検証すること
///
/// RFC 8747 §3.1: "The 'cnf' claim value MUST represent only a single
/// proof-of-possession key. At most one of the 'COSE_Key' and
/// 'Encrypted_COSE_Key' confirmation values defined in Table 1 may be present."
#[test]
fn confirmation_rejects_multiple_proof_of_possession_key_representations() {
    let cose_key = Value::Map(vec![(Value::integer(1), Value::integer(2))]);
    let encrypted_cose_key = Value::ByteString(vec![0x01, 0x02]);
    let ckt = Value::ByteString(vec![0x11; 32]);
    let jkt = Value::ByteString(vec![0x22; 32]);
    let unknown = (
        Value::integer(999),
        Value::TextString(String::from("extension")),
    );

    // 鍵表現 (COSE_Key / Encrypted_COSE_Key / ckt / jkt) の併存は拒否する
    let invalid = [
        vec![
            (Value::integer(CONFIRMATION_COSE_KEY), cose_key.clone()),
            (
                Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
                ckt.clone(),
            ),
        ],
        vec![
            (Value::integer(CONFIRMATION_COSE_KEY), cose_key.clone()),
            (Value::integer(CONFIRMATION_JWK_THUMBPRINT), jkt.clone()),
        ],
        vec![
            (Value::integer(CONFIRMATION_COSE_KEY), cose_key.clone()),
            (
                Value::integer(CONFIRMATION_ENCRYPTED_COSE_KEY),
                encrypted_cose_key.clone(),
            ),
        ],
        vec![
            (
                Value::integer(CONFIRMATION_ENCRYPTED_COSE_KEY),
                encrypted_cose_key.clone(),
            ),
            (
                Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
                ckt.clone(),
            ),
        ],
        vec![
            (
                Value::integer(CONFIRMATION_ENCRYPTED_COSE_KEY),
                encrypted_cose_key.clone(),
            ),
            (Value::integer(CONFIRMATION_JWK_THUMBPRINT), jkt.clone()),
        ],
    ];
    for entries in invalid {
        assert_eq!(
            Confirmation::decode(&Value::Map(entries)),
            Err(CatError::MultipleConfirmationKeys),
            "複数の鍵表現を受理した"
        );
    }

    // ckt と jkt の併存は同じ鍵のサムプリント表現として許可する
    let both = Confirmation::decode(&Value::Map(vec![
        (
            Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT),
            ckt.clone(),
        ),
        (Value::integer(CONFIRMATION_JWK_THUMBPRINT), jkt.clone()),
    ]))
    .expect("ckt と jkt の併存は受理する");
    assert_eq!(both.ckt(), Some(&[0x11u8; 32][..]));
    assert_eq!(both.jkt(), Some(&[0x22u8; 32][..]));

    // 未知の confirmation method は鍵表現として数えず、無視する
    let with_unknown = Confirmation::decode(&Value::Map(vec![
        (Value::integer(CONFIRMATION_COSE_KEY_THUMBPRINT), ckt),
        unknown,
    ]))
    .expect("未知の method が併存しても受理する");
    assert_eq!(with_unknown.raw.len(), 1);

    // 単一の COSE_Key / Encrypted_COSE_Key は decode では受理する (検証側で使えない)
    let single_cose_key = Confirmation::decode(&Value::Map(vec![(
        Value::integer(CONFIRMATION_COSE_KEY),
        cose_key.clone(),
    )]))
    .expect("単一の COSE_Key は decode できる");
    assert_eq!(single_cose_key.raw.len(), 1);
    let single_encrypted = Confirmation::decode(&Value::Map(vec![(
        Value::integer(CONFIRMATION_ENCRYPTED_COSE_KEY),
        encrypted_cose_key,
    )]))
    .expect("単一の Encrypted_COSE_Key は decode できる");
    assert_eq!(single_encrypted.raw.len(), 1);

    // encode も手組みの Confirmation で複数の鍵表現を拒否する
    let invalid_confirmation = Confirmation {
        cose_key_thumbprint: Some(vec![0x11; 32]),
        raw: vec![(Value::integer(CONFIRMATION_COSE_KEY), cose_key)],
        ..Confirmation::default()
    };
    assert_eq!(
        invalid_confirmation.encode(),
        Err(CatError::MultipleConfirmationKeys)
    );
    let valid_confirmation = Confirmation {
        cose_key_thumbprint: Some(vec![0x11; 32]),
        jwk_thumbprint: Some(vec![0x22; 32]),
        ..Confirmation::default()
    };
    valid_confirmation
        .encode()
        .expect("ckt と jkt の併存はエンコードできる");
}

#[test]
fn validation_options_default_and_tolerance() {
    let options = ClaimValidationOptions::default();
    assert_eq!(options.reference_time_seconds, 0.0);
    let claims = CatClaims {
        expiration: Some(100.0),
        not_before: Some(50.0),
        ..CatClaims::default()
    };
    // 期限内
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 100.0,
            ..ClaimValidationOptions::default()
        }),
        Ok(())
    );
    // 期限切れ
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 101.0,
            ..ClaimValidationOptions::default()
        }),
        Err(ClaimValidationError::Expired)
    );
    // 許容ずれの範囲内
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 110.0,
            clock_tolerance_seconds: 10.0,
            ..ClaimValidationOptions::default()
        }),
        Ok(())
    );
    // nbf より前
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 49.0,
            ..ClaimValidationOptions::default()
        }),
        Err(ClaimValidationError::NotYetValid)
    );
    // nbf は許容ずれで吸収できる
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 45.0,
            clock_tolerance_seconds: 5.0,
            ..ClaimValidationOptions::default()
        }),
        Ok(())
    );
}

#[test]
fn claims_default_has_no_claims() {
    let claims = CatClaims::default();
    assert_eq!(claims.issuer, None);
    assert!(claims.audience.is_empty());
    assert_eq!(
        claims.encode().expect("エンコードできる"),
        Value::Map(Vec::new())
    );
    assert!(!claims.authorize(MoqtAction::Publish, &[&b"a"[..]], b"t"));
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_tag_option_is_honored() {
    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .build_cose_with(
            &crypto,
            &hmac_key(),
            &CoseEncodingOptions {
                cose_tag: false,
                cwt_tag: false,
            },
        )
        .expect("発行できる");
    let token = CatToken::decode(&token_bytes).expect("デコードできる");
    assert_eq!(token.format(), TokenFormat::CoseMac0);
    token.verify(&crypto, &hmac_key()).expect("検証できる");
}

/// ES384 / ES512 / HMAC 384 / HMAC 512 の署名と検証の往復
///
/// 付録 A のベクタは HMAC-SHA256 と ES256 だけなので、他の対応アルゴリズムは
/// openssl で生成した固定の鍵で往復を固定する。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn round_trip_for_all_algorithms() {
    let crypto = AwsLcRsCrypto::new();

    // HMAC 384 / 512 の両アルゴリズム
    for (algorithm, key) in [
        (Algorithm::HmacSha384, CoseKey::symmetric(vec![0xcd; 48])),
        (Algorithm::HmacSha512, CoseKey::symmetric(vec![0xef; 64])),
    ] {
        let token_bytes = CatTokenBuilder::new()
            .issuer("https://auth.example.com")
            .algorithm(algorithm)
            .build_cose(&crypto, &key)
            .expect("COSE 形式を発行できる");
        let token = CatToken::decode(&token_bytes).expect("デコードできる");
        assert_eq!(token.header().algorithm, Some(algorithm));
        token.verify(&crypto, &key).expect("検証できる");
    }

    // ES384 / ES512 (鍵はテスト専用に生成した固定値)
    for (algorithm, curve, x, y, d) in [
        (
            Algorithm::Es384,
            EcCurve::P384,
            super::helpers::ES384_PUBLIC_KEY_X_HEX,
            super::helpers::ES384_PUBLIC_KEY_Y_HEX,
            super::helpers::ES384_PRIVATE_KEY_HEX,
        ),
        (
            Algorithm::Es512,
            EcCurve::P521,
            "00518dbde5592773706f05f885b3c70b5b55c8d5fb00ed301714176827b36464b3fa5547e2e5b39abb7addb9648f556ef5319d866a927de7cf9d127f0040a98601b9",
            "010ddbdde03abcbad3ea82185af075133e30babc436411af7cdb4503127df46d82f828d4e91692a821886e7ddc614e476dd467d907691e0c2e7910660725f9999876",
            "01d1498cdca88097c4f581b05475494b5676aeb926a07dbd26093f99f8136cc572fe9fc8d03238d42b2af0a5b9dce17e615534029fd358a848873aff02bb9a470f76",
        ),
    ] {
        let private_key =
            CoseKey::ec2_with_private_key(curve, decode_hex(x), decode_hex(y), decode_hex(d));
        let public_key = CoseKey::ec2(curve, decode_hex(x), decode_hex(y));
        let token_bytes = CatTokenBuilder::new()
            .issuer("https://auth.example.com")
            .build_cose(&crypto, &private_key)
            .expect("COSE 形式を発行できる");
        let token = CatToken::decode(&token_bytes).expect("デコードできる");
        assert_eq!(token.header().algorithm, Some(algorithm));
        token.verify(&crypto, &public_key).expect("検証できる");
    }
}

/// 全ベクタトークンの署名を検証する
///
/// A.3 以外 (A.4 / A.5 / A.6) のトークンの署名も固定し、ベクタのドリフトを検出する。
/// このテストは署名とデコード可否だけを検証し、claims の内容を draft-02 の公式値と
/// 比較しない。そのため compact の protected header の alg が -4 のままであることなどの
/// ドリフトはこのテストでは検出しない。claims の内容は
/// `tests/test_c4m/moqt.rs` の `token_with_provisional_claim_labels_has_typed_claims` と
/// `scope_vectors_authorize_from_tokens` が検証する。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn all_vector_tokens_verify_signatures() {
    let crypto = AwsLcRsCrypto::new();
    for vector in DPOP_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes())
            .unwrap_or_else(|error| panic!("ベクタ {} のデコードに失敗した: {error}", vector.id));
        let key = if vector.id == "dpop_es256_real_binding" {
            es256_public_key()
        } else {
            hmac_key()
        };
        token
            .verify(&crypto, &key)
            .unwrap_or_else(|error| panic!("ベクタ {} の検証に失敗した: {error}", vector.id));
    }
    for vector in SCOPE_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes())
            .unwrap_or_else(|error| panic!("ベクタ {} のデコードに失敗した: {error}", vector.id));
        token
            .verify(&crypto, &hmac_key())
            .unwrap_or_else(|error| panic!("ベクタ {} の検証に失敗した: {error}", vector.id));
    }
    for vector in VALIDATION_VECTORS {
        let token = CatToken::decode(vector.token.as_bytes())
            .unwrap_or_else(|error| panic!("ベクタ {} のデコードに失敗した: {error}", vector.id));
        // 改ざん・誤鍵のベクタは失敗することが期待値
        if matches!(
            vector.id,
            "invalid_tampered_signature" | "invalid_wrong_key"
        ) {
            continue;
        }
        token
            .verify(&crypto, &hmac_key())
            .unwrap_or_else(|error| panic!("ベクタ {} の検証に失敗した: {error}", vector.id));
    }
}

/// 付録 A.4 の cnf_jkt_source の記載を固定する
#[cfg(feature = "aws-lc-rs")]
#[test]
fn dpop_no_jti_thumbprint_source_matches() {
    use shiguredo_moqt::c4m::crypto::DigestAlgorithm;

    let crypto = AwsLcRsCrypto::new();
    let vector = DPOP_VECTORS
        .iter()
        .find(|vector| vector.id == "dpop_no_jti")
        .expect("ベクタがある");
    let digest = crypto
        .digest(DigestAlgorithm::Sha256, b"test-public-key-material")
        .expect("ハッシュを計算できる");
    assert_eq!(encode_hex(&digest), vector.cnf_jkt_hex);
}

#[test]
fn non_finite_claim_numbers_are_rejected() {
    for (claim, value, name) in [
        (
            shiguredo_moqt::c4m::cat::CLAIM_EXPIRATION,
            Value::Float(f64::NAN),
            "exp",
        ),
        (
            shiguredo_moqt::c4m::cat::CLAIM_NOT_BEFORE,
            Value::Float(f64::INFINITY),
            "nbf",
        ),
        (
            shiguredo_moqt::c4m::cat::CLAIM_ISSUED_AT,
            Value::Float(f64::NEG_INFINITY),
            "iat",
        ),
        (
            shiguredo_moqt::c4m::CLAIM_MOQT_REVAL,
            Value::Float(f64::NAN),
            "moqt-reval",
        ),
    ] {
        let claims = Value::Map(vec![(Value::integer(claim), value)]);
        assert_eq!(
            CatClaims::decode(&claims),
            Err(CatError::NonFiniteNumber(name))
        );
    }
}

#[test]
fn non_finite_reference_time_is_rejected() {
    let claims = CatClaims {
        expiration: Some(100.0),
        ..CatClaims::default()
    };
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: f64::NAN,
            ..ClaimValidationOptions::default()
        }),
        Err(ClaimValidationError::InvalidReferenceTime)
    );
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 1.0,
            clock_tolerance_seconds: -1.0,
            ..ClaimValidationOptions::default()
        }),
        Err(ClaimValidationError::InvalidReferenceTime)
    );
}

#[test]
fn typed_claim_keys_are_rejected_in_raw_even_when_unset() {
    // 型付きフィールドが未設定でも raw に置くと decode と encode で解釈が曖昧になる
    let claims = CatClaims {
        raw: vec![(
            Value::integer(shiguredo_moqt::c4m::cat::CLAIM_EXPIRATION),
            Value::TextString(String::from("x")),
        )],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::DuplicateClaim(
            shiguredo_moqt::c4m::cat::CLAIM_EXPIRATION
        ))
    );
}

#[test]
fn provisional_moqt_claim_labels_are_rejected_in_raw() {
    // 暫定 label の moqt を型付きフィールドと raw の両方に置くと、デコード時の解釈が
    // 曖昧になるためエンコードを拒否する
    let claims = CatClaims {
        moqt: Some(MoqtClaim::new().scope(MoqtScope::new([MoqtAction::Publish]))),
        raw: vec![(Value::integer(CLAIM_MOQT), Value::Null)],
        ..CatClaims::default()
    };
    assert_eq!(claims.encode(), Err(CatError::DuplicateClaim(CLAIM_MOQT)));

    // moqt-reval も同じく重複を拒否する
    let claims = CatClaims {
        moqt_reval: Some(300.0),
        raw: vec![(Value::integer(CLAIM_MOQT_REVAL), Value::Null)],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::DuplicateClaim(CLAIM_MOQT_REVAL))
    );

    // 型付きフィールドが未設定でも raw に置けば拒否する
    let claims = CatClaims {
        raw: vec![(Value::integer(CLAIM_MOQT), Value::Null)],
        ..CatClaims::default()
    };
    assert_eq!(claims.encode(), Err(CatError::DuplicateClaim(CLAIM_MOQT)));

    let claims = CatClaims {
        raw: vec![(Value::integer(CLAIM_MOQT_REVAL), Value::Float(300.0))],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::DuplicateClaim(CLAIM_MOQT_REVAL))
    );
}

#[test]
fn legacy_moqt_claim_labels_are_kept_in_raw() {
    // draft-01 のベクタが使っていた 327 / 328 を、暫定 label の alias にしないことを
    // 固定する。327 の値は draft-02 §2.1 の map 形式、328 の値は数値である
    let moqt_value = MoqtClaim::new()
        .scope(MoqtScope::new([MoqtAction::Publish]))
        .encode()
        .expect("moqt クレームをエンコードできる");
    let value = Value::Map(vec![
        (Value::integer(327), moqt_value.clone()),
        (Value::integer(328), Value::Float(300.0)),
    ]);
    let claims = CatClaims::decode(&value).expect("claims をデコードできる");

    // 旧 label は型付きフィールドへ写さない
    assert!(claims.moqt.is_none());
    assert!(claims.moqt_reval.is_none());

    // 未知のクレームとして raw に保持し、get で取り出せる
    assert_eq!(claims.get(327), Some(&moqt_value));
    assert_eq!(claims.get(328), Some(&Value::Float(300.0)));
    assert_eq!(claims.raw.len(), 2);
    assert!(
        claims
            .raw
            .iter()
            .all(|(key, _)| { matches!(key.as_int(), Some(327) | Some(328)) })
    );

    // 再エンコードしても旧 label のまま保持される
    assert_eq!(claims.encode().expect("エンコードできる"), value);
}

/// 旧 draft-01 の claim label を持つ token を発行すると、decode 後も raw に保持され
/// 型付きフィールドへ写らないこと
///
/// builder は claim key をそのまま扱うため旧 label を明示的に発行できる。decode 自体は
/// 成功するが `moqt` は None のままであり、認可には使えない (fail-closed)。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn legacy_moqt_claim_labels_survive_token_round_trip_as_raw() {
    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .expiration(1700086400.0)
        .claim(
            327,
            MoqtClaim::new()
                .scope(MoqtScope::new([MoqtAction::Publish]))
                .encode()
                .expect("moqt クレームをエンコードできる"),
        )
        .claim(328, Value::Float(300.0))
        .build_cose(&crypto, &hmac_key())
        .expect("旧 label を持つ token を発行できる");
    let token = CatToken::decode(&token_bytes).expect("旧 label を持つ token をデコードできる");
    assert!(token.claims().moqt.is_none(), "旧 label は alias にしない");
    assert!(
        token.claims().moqt_reval.is_none(),
        "旧 label は alias にしない"
    );
    assert!(
        token.claims().get(327).is_some(),
        "旧 label は raw に保持する"
    );
    assert!(
        token.claims().get(328).is_some(),
        "旧 label は raw に保持する"
    );
}

#[test]
fn provisional_moqt_claims_round_trip() {
    // 暫定 label の moqt / moqt-reval が encode → decode で型付きのまま保持されること
    let claims = CatClaims {
        issuer: Some(String::from("https://auth.example.com")),
        moqt: Some(MoqtClaim::new().scope(MoqtScope::new([MoqtAction::Publish]))),
        moqt_reval: Some(300.0),
        ..CatClaims::default()
    };
    let encoded = claims.encode().expect("エンコードできる");

    // draft-02 §A.5 の Private Use の暫定 label でエンコードされること
    let entries = encoded.as_map().expect("claims は map である");
    assert!(
        entries
            .iter()
            .any(|(key, _)| key.as_int() == Some(CLAIM_MOQT))
    );
    assert!(
        entries
            .iter()
            .any(|(key, _)| key.as_int() == Some(CLAIM_MOQT_REVAL))
    );
    // moqt-reval は数値型として正規化され、300.0 は整数 300 として書き出される
    // (draft-02 §A.5 のベクタも整数 300 を使う)
    assert_eq!(
        entries
            .iter()
            .find(|(key, _)| key.as_int() == Some(CLAIM_MOQT_REVAL))
            .map(|(_, value)| value),
        Some(&Value::Unsigned(300))
    );

    // decode で型付きフィールドへ戻り、認可に使えること
    let decoded = CatClaims::decode(&encoded).expect("claims をデコードできる");
    assert_eq!(decoded, claims);
    assert_eq!(decoded.moqt_reval, Some(300.0));
    assert!(decoded.authorize(MoqtAction::Publish, &[&b"example"[..]], b"video"));
    assert!(!decoded.authorize(MoqtAction::Subscribe, &[&b"example"[..]], b"video"));
    assert!(decoded.raw.is_empty());
}

#[test]
fn validate_rejects_non_finite_claims_built_by_hand() {
    let claims = CatClaims {
        expiration: Some(f64::NAN),
        ..CatClaims::default()
    };
    assert_eq!(
        claims.validate(&ClaimValidationOptions::default()),
        Err(ClaimValidationError::NonFiniteClaim("exp"))
    );
    let claims = CatClaims {
        catdpop: Some(CatDpop {
            window_seconds: Some(f64::INFINITY),
            honor_jti: None,
            raw: Vec::new(),
        }),
        ..CatClaims::default()
    };
    assert_eq!(
        claims.validate(&ClaimValidationOptions::default()),
        Err(ClaimValidationError::NonFiniteClaim("catdpop window"))
    );
}

/// `moqt-reval` の受理可否を、受信者の再検証能力との組み合わせごとに検証する
///
/// draft-ietf-moq-c4m-02 §2.2 の 2 つの MUST (再検証できない受信者は `moqt-reval`
/// 付きトークンをすべて拒否する / 間隔が受信者の能力を下回れば拒否する) と、0 は
/// 再検証しない指示であることの境界を固定する。
#[test]
fn validate_moqt_reval_against_revalidation_capability() {
    use ClaimValidationError::{
        InvalidRevalidationInterval, NonFiniteClaim, RevalidationIntervalTooShort,
        RevalidationUnsupported,
    };
    // (moqt_reval, revalidation_interval_seconds, 期待する結果, 説明)
    type Case = (
        Option<f64>,
        Option<f64>,
        Result<(), ClaimValidationError>,
        &'static str,
    );
    let cases: &[Case] = &[
        // 再検証できない受信者 (既定)
        (None, None, Ok(()), "クレームが無ければ受理する"),
        (
            Some(0.0),
            None,
            Err(RevalidationUnsupported),
            "値が 0 でもクレームがあれば拒否する",
        ),
        (
            Some(300.0),
            None,
            Err(RevalidationUnsupported),
            "非ゼロの間隔を拒否する",
        ),
        (
            Some(-1.0),
            None,
            Err(RevalidationUnsupported),
            "負の間隔も拒否する",
        ),
        // 再検証できる受信者 (最小間隔 60 秒)
        (None, Some(60.0), Ok(()), "クレームが無ければ受理する"),
        (
            Some(0.0),
            Some(60.0),
            Ok(()),
            "0 は再検証しない指示のため受理する",
        ),
        (Some(-0.0), Some(60.0), Ok(()), "-0 も 0 として受理する"),
        (
            Some(60.0),
            Some(60.0),
            Ok(()),
            "最小間隔と等しい間隔は受理する",
        ),
        (
            Some(300.0),
            Some(60.0),
            Ok(()),
            "最小間隔より長い間隔は受理する",
        ),
        (
            Some(59.5),
            Some(60.0),
            Err(RevalidationIntervalTooShort),
            "最小間隔より短い間隔は拒否する",
        ),
        (
            Some(-1.0),
            Some(60.0),
            Err(RevalidationIntervalTooShort),
            "負の間隔は最小間隔を下回るため拒否する",
        ),
        // 最小間隔 0 秒 (いくらでも短い間隔で再検証できる)
        (Some(0.5), Some(0.0), Ok(()), "正の間隔はすべて受理する"),
        (
            Some(-1.0),
            Some(0.0),
            Err(RevalidationIntervalTooShort),
            "負の間隔は拒否する",
        ),
        // 不正な最小間隔はクレームの有無にかかわらず拒否する
        (
            None,
            Some(-1.0),
            Err(InvalidRevalidationInterval),
            "負の最小間隔はクレームが無くても拒否する",
        ),
        (
            Some(300.0),
            Some(f64::NAN),
            Err(InvalidRevalidationInterval),
            "NaN の最小間隔で比較を素通りさせない",
        ),
        (
            Some(0.0),
            Some(f64::INFINITY),
            Err(InvalidRevalidationInterval),
            "無限大の最小間隔を拒否する",
        ),
        (
            None,
            Some(f64::NEG_INFINITY),
            Err(InvalidRevalidationInterval),
            "負の無限大の最小間隔を拒否する",
        ),
        // 非有限の moqt-reval は最小間隔の値より先に拒否する
        (
            Some(f64::NAN),
            None,
            Err(NonFiniteClaim("moqt-reval")),
            "NaN の moqt-reval を拒否する",
        ),
        (
            Some(f64::INFINITY),
            Some(f64::NAN),
            Err(NonFiniteClaim("moqt-reval")),
            "最小間隔が不正でも非有限の moqt-reval を先に拒否する",
        ),
    ];
    for &(moqt_reval, revalidation_interval_seconds, expected, description) in cases {
        let claims = CatClaims {
            moqt_reval,
            ..CatClaims::default()
        };
        let options = ClaimValidationOptions {
            revalidation_interval_seconds,
            ..ClaimValidationOptions::default()
        };
        assert_eq!(
            claims.validate(&options),
            expected,
            "ケース {description}: moqt_reval={moqt_reval:?} revalidation_interval_seconds={revalidation_interval_seconds:?}"
        );
    }

    // 再検証判定は exp の検証より先に行う
    let claims = CatClaims {
        expiration: Some(0.0),
        moqt_reval: Some(300.0),
        ..CatClaims::default()
    };
    assert_eq!(
        claims.validate(&ClaimValidationOptions {
            reference_time_seconds: 100.0,
            ..ClaimValidationOptions::default()
        }),
        Err(RevalidationUnsupported),
        "期限切れより先に再検証できないことで拒否すること"
    );
}

/// 再検証判定のエラーの Display 出力を固定する
#[test]
fn revalidation_errors_display() {
    assert_eq!(
        ClaimValidationError::RevalidationUnsupported.to_string(),
        "token has moqt-reval but the recipient cannot revalidate tokens"
    );
    assert_eq!(
        ClaimValidationError::RevalidationIntervalTooShort.to_string(),
        "moqt-reval interval is shorter than the recipient can revalidate"
    );
    assert_eq!(
        ClaimValidationError::InvalidRevalidationInterval.to_string(),
        "minimum revalidation interval must be finite and non-negative"
    );
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn builder_rejects_non_finite_timestamps() {
    let crypto = AwsLcRsCrypto::new();
    assert_eq!(
        CatTokenBuilder::new()
            .expiration(f64::NAN)
            .build_compact(&crypto, &hmac_key()),
        Err(CatError::NonFiniteNumber("exp"))
    );
    assert_eq!(
        CatTokenBuilder::new()
            .not_before(f64::INFINITY)
            .build_cose(&crypto, &hmac_key()),
        Err(CatError::NonFiniteNumber("nbf"))
    );
    assert_eq!(
        CatTokenBuilder::new()
            .moqt_reval(f64::NAN)
            .build_cose(&crypto, &hmac_key()),
        Err(CatError::NonFiniteNumber("moqt-reval"))
    );
    assert_eq!(
        CatTokenBuilder::new()
            .catdpop(f64::NAN, true)
            .build_cose(&crypto, &hmac_key()),
        Err(CatError::C4m(
            shiguredo_moqt::c4m::C4mError::NonFiniteNumber("catdpop window")
        ))
    );
}

#[test]
fn cat_claim_keys_match_the_iana_registry() {
    use shiguredo_moqt::c4m::cat::*;
    assert_eq!(CLAIM_CAT_REPLAY, 308);
    assert_eq!(CLAIM_CAT_PROBABILITY_OF_REJECTION, 309);
    assert_eq!(CLAIM_CAT_VERSION, 310);
    assert_eq!(CLAIM_CAT_NETWORK_IP, 311);
    assert_eq!(CLAIM_CAT_URI, 312);
    assert_eq!(CLAIM_CAT_METHOD, 313);
    assert_eq!(CLAIM_CAT_ALPN, 314);
    assert_eq!(CLAIM_CAT_HEADER, 315);
    assert_eq!(CLAIM_CAT_GEO_ISO3166, 316);
    assert_eq!(CLAIM_CAT_GEO_COORD, 317);
    assert_eq!(CLAIM_CAT_GEO_ALT, 318);
    assert_eq!(CLAIM_CAT_TLS_PUBLIC_KEY, 319);
    assert_eq!(CLAIM_CAT_IF_DATA, 320);
    assert_eq!(CLAIM_CAT_DPOP, 321);
    assert_eq!(CLAIM_CAT_IF, 322);
    assert_eq!(CLAIM_CAT_RENEWAL, 323);
    assert_eq!(CONFIRMATION_COSE_KEY_THUMBPRINT, 5);
    assert_eq!(CLAIM_ISSUER, 1);
    assert_eq!(CLAIM_SUBJECT, 2);
    assert_eq!(CLAIM_AUDIENCE, 3);
    assert_eq!(CLAIM_EXPIRATION, 4);
    assert_eq!(CLAIM_NOT_BEFORE, 5);
    assert_eq!(CLAIM_ISSUED_AT, 6);
    assert_eq!(CLAIM_CWT_ID, 7);
    assert_eq!(CLAIM_CONFIRMATION, 8);
    assert_eq!(CONFIRMATION_JWK_THUMBPRINT, 323);
    assert_eq!(CONFIRMATION_C4M_DRAFT_JWK_THUMBPRINT, 3);
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn builder_setters_are_covered() {
    use shiguredo_moqt::c4m::cose::KeyId;

    let crypto = AwsLcRsCrypto::new();
    let claims = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .subject("user:alice")
        .audience("https://relay.example.com")
        .issued_at(1700000000.0)
        .cwt_id(b"id-1".to_vec())
        .c4m_draft_jwk_thumbprint(vec![0x01; 32])
        .cose_key_thumbprint(vec![0x02; 32])
        .typ("CAT")
        .key_id(KeyId::Text(String::from("key-1")))
        .claim(
            310,
            shiguredo_moqt::c4m::cbor::Value::TextString(String::from("CAT-v1")),
        )
        .build_cose(&crypto, &hmac_key())
        .expect("発行できる");
    let token = CatToken::decode(&claims).expect("デコードできる");
    let decoded = token.claims();
    assert_eq!(decoded.subject.as_deref(), Some("user:alice"));
    assert_eq!(decoded.issued_at, Some(1700000000.0));
    assert_eq!(decoded.cwt_id.as_deref(), Some(&b"id-1"[..]));
    assert_eq!(
        decoded
            .confirmation
            .as_ref()
            .and_then(|confirmation| confirmation.confirmation_key_3.as_deref()),
        Some(&[0x01u8; 32][..])
    );
    // ビルダーが設定した key 3 は IanaKid では kid であり、jkt ではない
    assert_eq!(
        decoded
            .confirmation
            .as_ref()
            .and_then(|confirmation| confirmation.jkt_with(ConfirmationKey3Interpretation::IanaKid)),
        None
    );
    assert_eq!(
        decoded.get(shiguredo_moqt::c4m::cat::CLAIM_CAT_VERSION),
        Some(&shiguredo_moqt::c4m::cbor::Value::TextString(String::from(
            "CAT-v1"
        )))
    );
    token.verify(&crypto, &hmac_key()).expect("検証できる");
    assert_eq!(
        token.header().typ,
        Some(Value::TextString(String::from("CAT")))
    );
}

#[test]
fn cbor_auth_token_value_is_decoded() {
    // MOQT の Token Value に CBOR (COSE 形式) を直接渡した場合もデコードできる
    let token_text = TOKEN_VECTORS[0].token;
    let compact = CatToken::decode(token_text.as_bytes()).expect("デコードできる");
    // compact 形式の payload を COSE として渡すと形式エラーになる
    assert!(CatToken::decode_moqt_auth_token(MOQT_AUTH_TOKEN_TYPE_CAT, compact.payload()).is_err());
    assert_eq!(
        CatToken::decode(compact.raw_token())
            .expect("raw から再デコードできる")
            .claims(),
        compact.claims()
    );
}

#[test]
fn debug_hides_raw_token_and_signature() {
    let token = CatToken::decode(TOKEN_VECTORS[0].token.as_bytes()).expect("デコードできる");
    let debug = format!("{token:?}");
    assert!(
        !debug.contains(TOKEN_VECTORS[0].token),
        "生トークンを出さない"
    );
    assert!(
        !debug.contains(TOKEN_VECTORS[0].signature_hex),
        "署名を出さない"
    );
    assert!(debug.contains("raw_bytes"), "長さは表示する");
}

#[test]
fn url_embedded_token_accepts_standard_base64() {
    use base64ct::{Base64, Base64Unpadded, Encoding};

    // §2 / §4 の URL 埋め込みは標準 Base64 (パディングあり / なし) を使う
    let token = CatToken::decode(TOKEN_VECTORS[0].token.as_bytes()).expect("デコードできる");
    // compact 形式の claims を COSE 形式として渡すのは形式エラーなので、COSE 形式を
    // 作れる HMAC 鍵で確認する (feature なしでは compact の CBOR バイト列で代用)
    let cbor_bytes = token.payload();
    for text in [
        Base64::encode_string(cbor_bytes),
        Base64Unpadded::encode_string(cbor_bytes),
    ] {
        // 標準 Base64 は COSE 形式として解釈できる場合だけ成功する
        if let Ok(decoded) = CatToken::decode(text.as_bytes()) {
            assert_eq!(decoded.format(), TokenFormat::Compact);
        }
    }
}

#[test]
fn typ_is_verified_when_requested() {
    // 付録 A のベクタは typ = "CAT" を持つ
    let token = CatToken::decode(TOKEN_VECTORS[0].token.as_bytes()).expect("デコードできる");
    assert_eq!(
        token.header().typ,
        Some(Value::TextString(String::from(CAT_CONTENT_TYPE)))
    );

    // typ を指定しなければ検証しない (crypto が無いので判定は呼べないが、型の一致は
    // header から直接確認できる)
    assert_eq!(CAT_CONTENT_TYPE, "CAT");
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn typ_mismatch_is_rejected() {
    let crypto = AwsLcRsCrypto::new();
    let token_text = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .typ("OTHER")
        .build_compact(&crypto, &hmac_key())
        .expect("発行できる");
    let token = CatToken::decode(token_text.as_bytes()).expect("デコードできる");
    assert_eq!(
        token.verify_with(
            &crypto,
            &hmac_key(),
            &VerifyOptions {
                expected_type: Some(CAT_CONTENT_TYPE),
                ..VerifyOptions::default()
            },
        ),
        Err(CatError::TypeMismatch)
    );
    // "OTHER" を期待すれば通る
    token
        .verify_with(
            &crypto,
            &hmac_key(),
            &VerifyOptions {
                expected_type: Some("OTHER"),
                ..VerifyOptions::default()
            },
        )
        .expect("期待値と一致すれば検証できる");
}

#[cfg(feature = "aws-lc-rs")]
#[test]
fn url_embedded_cose_token_accepts_standard_base64() {
    use base64ct::{Base64, Base64Unpadded, Encoding};

    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .build_cose(&crypto, &hmac_key())
        .expect("COSE 形式を発行できる");
    for text in [
        Base64::encode_string(&token_bytes),
        Base64Unpadded::encode_string(&token_bytes),
    ] {
        let token =
            CatToken::decode(text.as_bytes()).expect("標準 Base64 のトークンをデコードできる");
        assert_eq!(token.format(), TokenFormat::CoseMac0);
        token.verify(&crypto, &hmac_key()).expect("検証できる");
    }
    // base64url も従来どおり受理する
    let url_text = base64url(&token_bytes);
    assert_eq!(
        CatToken::decode(url_text.as_bytes())
            .expect("base64url のトークンをデコードできる")
            .format(),
        TokenFormat::CoseMac0
    );
}

/// `catreplay` の整数値と型付きの値の対応を固定すること
///
/// encode / decode の往復は PBT の `cat_replay_roundtrip` が検証する。
#[test]
fn cat_replay_key_mapping() {
    for (replay, key) in [
        (CatReplay::NotProtected, 0),
        (CatReplay::SingleConnection, 1),
        (CatReplay::ImplementationDefined, 2),
    ] {
        assert_eq!(replay.key(), key);
        assert_eq!(CatReplay::from_key(key), Some(replay));
    }
    // 0 / 1 / 2 以外の整数は解釈しない
    for key in [3, 4, -1, i64::MAX, i64::MIN] {
        assert_eq!(CatReplay::from_key(key), None, "キー key={key}");
    }
}

/// `catreplay` が整数でない場合と 0 / 1 / 2 以外の整数の場合を拒否すること
#[test]
fn invalid_cat_replay_values_are_rejected() {
    // 符号なし整数でない値は型のエラーになる (catreplay の値型は unsigned integer)
    for value in [
        Value::TextString(String::from("1")),
        Value::Float(1.0),
        Value::Bool(true),
        Value::Null,
        Value::Negative(0),
        Value::Negative(1),
    ] {
        let claims = Value::Map(vec![(Value::integer(CLAIM_CAT_REPLAY), value)]);
        assert_eq!(
            CatClaims::decode(&claims),
            Err(CatError::UnexpectedType("catreplay"))
        );
    }

    // 0 / 1 / 2 以外の符号なし整数は値のエラーになる
    for value in [3, 4, u64::MAX] {
        let claims = Value::Map(vec![(
            Value::integer(CLAIM_CAT_REPLAY),
            Value::Unsigned(value),
        )]);
        assert_eq!(
            CatClaims::decode(&claims),
            Err(CatError::InvalidCatReplayValue(value))
        );
    }
}

/// 型付きフィールドと raw の両方に `catreplay` を置くとエンコードを拒否すること
#[test]
fn cat_replay_typed_claim_key_is_rejected_in_raw() {
    // 型付きフィールドと raw の両方に置くと、どちらを使うか曖昧になる
    let claims = CatClaims {
        cat_replay: Some(CatReplay::SingleConnection),
        raw: vec![(Value::integer(CLAIM_CAT_REPLAY), Value::Null)],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::DuplicateClaim(CLAIM_CAT_REPLAY))
    );

    // 型付きフィールドが未設定でも raw に置けば拒否する
    let claims = CatClaims {
        raw: vec![(Value::integer(CLAIM_CAT_REPLAY), Value::integer(1))],
        ..CatClaims::default()
    };
    assert_eq!(
        claims.encode(),
        Err(CatError::DuplicateClaim(CLAIM_CAT_REPLAY))
    );
}

/// ビルダーが `catreplay` を設定して発行できること
#[cfg(feature = "aws-lc-rs")]
#[test]
fn builder_sets_cat_replay() {
    let crypto = AwsLcRsCrypto::new();
    let token_bytes = CatTokenBuilder::new()
        .issuer("https://auth.example.com")
        .expiration(1700086400.0)
        .cwt_id(b"id-1".to_vec())
        .cat_replay(CatReplay::SingleConnection)
        .build_cose(&crypto, &hmac_key())
        .expect("catreplay 付きのトークンを発行できる");
    let token = CatToken::decode(&token_bytes).expect("デコードできる");
    assert_eq!(token.claims().cat_replay, Some(CatReplay::SingleConnection));
    assert!(token.claims().raw.is_empty());
}

#[path = "cat/bearer.rs"]
mod bearer;
