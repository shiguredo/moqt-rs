//! aws-lc-rs バックエンドの CoseCrypto 実装のテスト
//!
//! 署名 / 検証の往復と、既知のハッシュ・HMAC のテストベクタでバックエンドの
//! 正しさを固定する。CAT / COSE / DPoP の公開 API 経由のテストは同じ
//! `tests/test_c4m/` の各モジュールが担当する。

use shiguredo_moqt::c4m::cose::Algorithm;
use shiguredo_moqt::c4m::crypto::aws_lc_rs::AwsLcRsCrypto;
use shiguredo_moqt::c4m::crypto::{CoseCrypto, CoseKey, CryptoError, DigestAlgorithm, EcCurve};

/// hex 文字列をバイト列に変換する
fn decode_hex(text: &str) -> Vec<u8> {
    assert!(
        text.len().is_multiple_of(2),
        "hex 文字列の長さが偶数ではない: {text}"
    );
    (0..text.len() / 2)
        .map(|index| {
            u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
                .expect("hex 文字列として不正なバイトがある")
        })
        .collect()
}

/// 付録 A.1 の ES256 鍵 (秘密鍵付き)
fn es256_private_key() -> CoseKey {
    CoseKey::ec2_with_private_key(
        EcCurve::P256,
        decode_hex("60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6"),
        decode_hex("7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299"),
        decode_hex("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721"),
    )
}

/// テスト専用に生成した固定の ES384 鍵 (秘密鍵付き)
fn es384_private_key() -> CoseKey {
    CoseKey::ec2_with_private_key(
        EcCurve::P384,
        decode_hex(
            "ce7de2ef769603fc91f4682efeedc9e415b221a79067153a31d8f2f62d14044e18be87058146596041b2148233ed4073",
        ),
        decode_hex(
            "8a69f5b6b5bdb0200d39bf760420a3da5bf091b8e81557f5cb4d37f7ce36f7a07fb1119a736e2385d75e4c3f5ca604e7",
        ),
        decode_hex(
            "e3129db6c869a183e6ed6abc233723f7339b94e38c38bdde7c19d4674c5c2730eca7680ac6afa8d660810a8adead31e2",
        ),
    )
}

/// テスト専用に生成した固定の ES512 鍵 (秘密鍵付き)
fn es512_private_key() -> CoseKey {
    CoseKey::ec2_with_private_key(
        EcCurve::P521,
        decode_hex(
            "00518dbde5592773706f05f885b3c70b5b55c8d5fb00ed301714176827b36464b3fa5547e2e5b39abb7addb9648f556ef5319d866a927de7cf9d127f0040a98601b9",
        ),
        decode_hex(
            "010ddbdde03abcbad3ea82185af075133e30babc436411af7cdb4503127df46d82f828d4e91692a821886e7ddc614e476dd467d907691e0c2e7910660725f9999876",
        ),
        decode_hex(
            "01d1498cdca88097c4f581b05475494b5676aeb926a07dbd26093f99f8136cc572fe9fc8d03238d42b2af0a5b9dce17e615534029fd358a848873aff02bb9a470f76",
        ),
    )
}

/// RFC 8032 §7.1 のテストベクタ 1 の Ed25519 鍵 (秘密鍵付き)
fn ed25519_private_key() -> CoseKey {
    CoseKey::ed25519_with_private_key(
        decode_hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"),
        decode_hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"),
    )
}

/// 秘密鍵付きの鍵から、対応する公開鍵だけの鍵を作る
fn public_key_from_private_key(key: &CoseKey) -> CoseKey {
    match key {
        CoseKey::Ec2 { curve, x, y, .. } => CoseKey::ec2(*curve, x.clone(), y.clone()),
        CoseKey::Okp { public_key, .. } => CoseKey::ed25519(public_key.clone()),
        CoseKey::Symmetric { .. } => {
            unreachable!("公開鍵へ変換するのは EC2 / OKP の鍵だけである")
        }
    }
}

#[test]
fn digest_matches_known_vectors() {
    let crypto = AwsLcRsCrypto::new();
    // RFC 6234 の "abc" に対するハッシュ値
    let vectors = [
        (
            DigestAlgorithm::Sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            DigestAlgorithm::Sha384,
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
        ),
        (
            DigestAlgorithm::Sha512,
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        ),
    ];
    for (algorithm, expected) in vectors {
        let digest = crypto
            .digest(algorithm, b"abc")
            .expect("ハッシュを計算できる");
        assert_eq!(
            digest,
            decode_hex(expected),
            "{algorithm:?} のハッシュ値が既知のベクタと一致しない"
        );
    }
}

#[test]
fn hmac_signatures_verify_and_match_rfc4231() {
    let crypto = AwsLcRsCrypto::new();
    // RFC 4231 Test Case 2
    let key = CoseKey::symmetric(b"Jefe".to_vec());
    let signature = crypto
        .sign(Algorithm::HmacSha256, &key, b"what do ya want for nothing?")
        .expect("HMAC-SHA256 を計算できる");
    assert_eq!(
        signature,
        decode_hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"),
        "HMAC-SHA256 が RFC 4231 のベクタと一致しない"
    );
    crypto
        .verify(
            Algorithm::HmacSha256,
            &key,
            b"what do ya want for nothing?",
            &signature,
        )
        .expect("生成した HMAC を検証できる");

    // 384 / 512 は署名と検証の往復を確認する
    for (algorithm, key_bytes) in [
        (Algorithm::HmacSha384, vec![0xcd; 48]),
        (Algorithm::HmacSha512, vec![0xef; 64]),
    ] {
        let key = CoseKey::symmetric(key_bytes);
        let signature = crypto
            .sign(algorithm, &key, b"message")
            .expect("HMAC を計算できる");
        crypto
            .verify(algorithm, &key, b"message", &signature)
            .expect("生成した HMAC を検証できる");
        let mut tampered = signature.clone();
        tampered[0] ^= 0xff;
        assert_eq!(
            crypto.verify(algorithm, &key, b"message", &tampered),
            Err(CryptoError::SignatureVerificationFailed),
            "改ざんした HMAC を受理した"
        );
    }
}

#[test]
fn ecdsa_and_ed25519_signatures_verify_for_all_algorithms() {
    let crypto = AwsLcRsCrypto::new();
    let cases = [
        (Algorithm::Es256, es256_private_key()),
        (Algorithm::Es384, es384_private_key()),
        (Algorithm::Es512, es512_private_key()),
        (Algorithm::EdDsa, ed25519_private_key()),
    ];
    for (algorithm, private_key) in cases {
        let public_key = public_key_from_private_key(&private_key);
        let signature = crypto
            .sign(algorithm, &private_key, b"message")
            .expect("署名を生成できる");
        crypto
            .verify(algorithm, &public_key, b"message", &signature)
            .expect("生成した署名を検証できる");

        // 署名の末尾を変えると検証に失敗する
        let mut tampered = signature.clone();
        let last = tampered.last_mut().expect("署名は空ではない");
        *last ^= 0xff;
        assert_eq!(
            crypto.verify(algorithm, &public_key, b"message", &tampered),
            Err(CryptoError::SignatureVerificationFailed),
            "{algorithm:?} の改ざんした署名を受理した"
        );
    }
}

#[test]
fn crypto_errors_are_reported_for_invalid_inputs() {
    let crypto = AwsLcRsCrypto::new();

    // 秘密鍵の無い鍵では署名できない
    let public_key = public_key_from_private_key(&es256_private_key());
    assert_eq!(
        crypto.sign(Algorithm::Es256, &public_key, b"message"),
        Err(CryptoError::MissingPrivateKey),
        "秘密鍵の無い鍵で署名できた"
    );

    // 鍵の種別とアルゴリズムが一致しない
    let symmetric_key = CoseKey::symmetric(vec![0x01; 32]);
    assert_eq!(
        crypto.sign(Algorithm::Es256, &symmetric_key, b"message"),
        Err(CryptoError::UnsupportedKey),
        "対称鍵を ECDSA の鍵として受理した"
    );
    assert_eq!(
        crypto.sign(Algorithm::HmacSha256, &public_key, b"message"),
        Err(CryptoError::UnsupportedKey),
        "EC2 鍵を HMAC の鍵として受理した"
    );

    // 曲線の座標長と鍵の長さが一致しない
    let invalid_key = CoseKey::ec2_with_private_key(
        EcCurve::P256,
        vec![0x01; 31],
        vec![0x02; 32],
        vec![0x03; 32],
    );
    assert_eq!(
        crypto.sign(Algorithm::Es256, &invalid_key, b"message"),
        Err(CryptoError::InvalidKey),
        "座標長の不正な鍵を受理した"
    );

    // 署名長がアルゴリズムと一致しない
    let signature = crypto
        .sign(Algorithm::Es256, &es256_private_key(), b"message")
        .expect("署名を生成できる");
    let mut short_signature = signature.clone();
    short_signature.pop();
    assert_eq!(
        crypto.verify(Algorithm::Es256, &public_key, b"message", &short_signature),
        Err(CryptoError::InvalidSignatureLength),
        "長さの不正な署名を受理した"
    );
}
