//! COSE (RFC 9052 / RFC 9053) と COSE Key Thumbprint (RFC 9679) のテスト

use shiguredo_moqt::c4m::cbor::{self, Value};
use shiguredo_moqt::c4m::cose::{
    Algorithm, AlgorithmClass, C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID, CoseEncodingOptions, CoseError,
    CoseMac0, CoseMessage, CoseSign1, Header, KeyId, MAX_CRITICAL_HEADERS, MAX_HEADER_PARAMETERS,
    TAG_COSE_MAC0, TAG_COSE_SIGN1, TAG_CWT,
};
use shiguredo_moqt::c4m::crypto::{
    COSE_KEY_ALG, COSE_KEY_BASE_IV, COSE_KEY_CURVE, COSE_KEY_KID, COSE_KEY_OPS, COSE_KEY_PRIVATE,
    COSE_KEY_TYPE, COSE_KEY_TYPE_EC2, COSE_KEY_TYPE_OKP, COSE_KEY_TYPE_SYMMETRIC, COSE_KEY_X,
    COSE_KEY_Y, CoseKey, EcCurve,
};

#[cfg(feature = "aws-lc-rs")]
use shiguredo_moqt::c4m::crypto::{CryptoError, aws_lc_rs::AwsLcRsCrypto};

use super::helpers::{decode_hex, encode_hex};

/// protected ヘッダ (`alg` のみ) の CBOR バイト列を作る
fn protected_header(algorithm_identifier: i64) -> Vec<u8> {
    cbor::encode(&Value::Map(vec![(
        Value::Unsigned(1),
        Value::integer(algorithm_identifier),
    )]))
    .expect("エンコードできる")
}

/// COSE 構造の配列を作る
fn cose_array(protected: &[u8], payload: Option<&[u8]>, signature: &[u8]) -> Value {
    Value::Array(vec![
        Value::ByteString(protected.to_vec()),
        Value::Map(Vec::new()),
        match payload {
            Some(payload) => Value::ByteString(payload.to_vec()),
            None => Value::Null,
        },
        Value::ByteString(signature.to_vec()),
    ])
}

#[test]
fn sign1_signing_input_matches_rfc9052() {
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: protected_header(-7),
        unprotected: Vec::new(),
        payload: Some(b"hello".to_vec()),
        signature: vec![0x01],
        cose_tagged: false,
        cwt_tagged: false,
    });
    assert_eq!(
        encode_hex(&message.signing_input().expect("署名対象を組み立てられる")),
        "846a5369676e61747572653143a10126404568656c6c6f"
    );
    assert_eq!(
        message.header().expect("ヘッダを読める").algorithm,
        Some(Algorithm::Es256)
    );
}

#[test]
fn mac0_signing_input_matches_rfc9052() {
    let message = CoseMessage::Mac0(CoseMac0 {
        protected: protected_header(5),
        unprotected: Vec::new(),
        payload: Some(b"hello".to_vec()),
        tag: vec![0x01],
        cose_tagged: false,
        cwt_tagged: false,
    });
    assert_eq!(
        encode_hex(&message.signing_input().expect("署名対象を組み立てられる")),
        "84644d41433043a10105404568656c6c6f"
    );
}

#[test]
fn cwt_and_cose_tags_are_preserved() {
    let protected = protected_header(-7);
    let array = cose_array(&protected, Some(b"payload"), b"signature");
    let tagged = Value::Tag(
        TAG_CWT,
        Box::new(Value::Tag(TAG_COSE_SIGN1, Box::new(array))),
    );
    let bytes = cbor::encode(&tagged).expect("エンコードできる");
    let message = CoseMessage::decode(&bytes).expect("デコードできる");
    match &message {
        CoseMessage::Sign1(sign1) => {
            assert!(sign1.cose_tagged);
            assert!(sign1.cwt_tagged);
            assert_eq!(sign1.protected, protected);
            assert_eq!(sign1.payload.as_deref(), Some(&b"payload"[..]));
            assert_eq!(sign1.signature, b"signature");
        }
        CoseMessage::Mac0(_) => panic!("COSE_Sign1 としてデコードされるべき"),
    }
    assert_eq!(
        message
            .encode(&CoseEncodingOptions::default())
            .expect("エンコードできる"),
        bytes
    );
}

#[test]
fn untagged_structures_are_classified_by_algorithm() {
    let sign1 = cbor::encode(&cose_array(&protected_header(-7), Some(b"p"), b"s"))
        .expect("エンコードできる");
    assert!(matches!(
        CoseMessage::decode(&sign1).expect("デコードできる"),
        CoseMessage::Sign1(_)
    ));

    let mac0 = cbor::encode(&cose_array(&protected_header(5), Some(b"p"), b"s"))
        .expect("エンコードできる");
    assert!(matches!(
        CoseMessage::decode(&mac0).expect("デコードできる"),
        CoseMessage::Mac0(_)
    ));

    // alg が無い場合は構造を判別できない
    let bytes = cbor::encode(&cose_array(&Vec::new(), Some(b"p"), b"s")).expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes),
        Err(CoseError::MissingAlgorithm)
    );
}

#[test]
fn tag_and_algorithm_class_must_match() {
    let sign1_array = cose_array(&protected_header(-7), Some(b"p"), b"s");
    let bytes =
        cbor::encode(&Value::Tag(TAG_COSE_MAC0, Box::new(sign1_array))).expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes),
        Err(CoseError::AlgorithmClassMismatch)
    );

    let mac0_array = cose_array(&protected_header(5), Some(b"p"), b"s");
    let bytes =
        cbor::encode(&Value::Tag(TAG_COSE_SIGN1, Box::new(mac0_array))).expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes),
        Err(CoseError::AlgorithmClassMismatch)
    );
}

/// メッセージ種別と alg の class が食い違うメッセージの encode を拒否すること
///
/// decode がタグ付きメッセージに [`CoseError::AlgorithmClassMismatch`] を返すのと
/// 同じ組み合わせを、encode もタグ付き / タグ無しのどちらでも拒否する。CWT タグは
/// COSE タグ付きオブジェクトにだけ付けられる (RFC 8392 §6) ため、CWT タグを付ける
/// 組み合わせでは COSE タグも付ける。
#[test]
fn encode_rejects_algorithm_class_mismatch() {
    let tag_cases = [(false, false), (true, false), (true, true)];
    let option_cases = [
        CoseEncodingOptions {
            cose_tag: false,
            cwt_tag: false,
        },
        CoseEncodingOptions {
            cose_tag: true,
            cwt_tag: false,
        },
        CoseEncodingOptions {
            cose_tag: true,
            cwt_tag: true,
        },
    ];
    for (cose_tagged, cwt_tagged) in tag_cases {
        for options in option_cases {
            // COSE_Sign1 に MAC alg を設定する
            let sign1 = CoseMessage::Sign1(CoseSign1 {
                protected: protected_header(Algorithm::HmacSha256.identifier()),
                unprotected: Vec::new(),
                payload: Some(b"payload".to_vec()),
                signature: vec![0x01],
                cose_tagged,
                cwt_tagged,
            });
            assert_eq!(
                sign1.encode(&options),
                Err(CoseError::AlgorithmClassMismatch),
                "COSE_Sign1 に MAC alg を設定した encode を受理した \
                 (cose_tagged={cose_tagged}, cwt_tagged={cwt_tagged}, options={options:?})"
            );

            // COSE_Mac0 に署名 alg を設定する
            let mac0 = CoseMessage::Mac0(CoseMac0 {
                protected: protected_header(Algorithm::Es256.identifier()),
                unprotected: Vec::new(),
                payload: Some(b"payload".to_vec()),
                tag: vec![0x01],
                cose_tagged,
                cwt_tagged,
            });
            assert_eq!(
                mac0.encode(&options),
                Err(CoseError::AlgorithmClassMismatch),
                "COSE_Mac0 に署名 alg を設定した encode を受理した \
                 (cose_tagged={cose_tagged}, cwt_tagged={cwt_tagged}, options={options:?})"
            );
        }
    }
}

/// 種別と alg の class が一致するメッセージの encode をタグの有無によらず受理すること
#[test]
fn encode_accepts_matching_algorithm_class() {
    let option_cases = [
        CoseEncodingOptions {
            cose_tag: false,
            cwt_tag: false,
        },
        CoseEncodingOptions {
            cose_tag: true,
            cwt_tag: false,
        },
        CoseEncodingOptions {
            cose_tag: true,
            cwt_tag: true,
        },
    ];
    for options in option_cases {
        // COSE_Sign1 には署名 alg (ES256) を設定する
        let bytes = CoseMessage::Sign1(CoseSign1 {
            protected: protected_header(Algorithm::Es256.identifier()),
            unprotected: Vec::new(),
            payload: Some(b"payload".to_vec()),
            signature: vec![0x01],
            cose_tagged: false,
            cwt_tagged: false,
        })
        .encode(&options)
        .expect("COSE_Sign1 をエンコードできる");
        assert!(
            matches!(
                CoseMessage::decode(&bytes).expect("デコードできる"),
                CoseMessage::Sign1(_)
            ),
            "COSE_Sign1 が別の種別に解釈された: {options:?}"
        );

        // COSE_Mac0 には MAC alg (HMAC 256/256) を設定する
        let bytes = CoseMessage::Mac0(CoseMac0 {
            protected: protected_header(Algorithm::HmacSha256.identifier()),
            unprotected: Vec::new(),
            payload: Some(b"payload".to_vec()),
            tag: vec![0x01],
            cose_tagged: false,
            cwt_tagged: false,
        })
        .encode(&options)
        .expect("COSE_Mac0 をエンコードできる");
        assert!(
            matches!(
                CoseMessage::decode(&bytes).expect("デコードできる"),
                CoseMessage::Mac0(_)
            ),
            "COSE_Mac0 が別の種別に解釈された: {options:?}"
        );
    }
}

/// alg が無く、COSE タグも CWT タグも付かないメッセージの encode を拒否すること
///
/// decode はタグ無しメッセージの種別を alg から決めるため、alg 無しでは
/// [`CoseError::MissingAlgorithm`] で拒否する。encode の受理範囲もこれに合わせる。
#[test]
fn encode_rejects_missing_algorithm_without_tags() {
    let untagged = CoseEncodingOptions {
        cose_tag: false,
        cwt_tag: false,
    };
    for message in [
        CoseMessage::Sign1(CoseSign1 {
            protected: Vec::new(),
            unprotected: Vec::new(),
            payload: Some(b"payload".to_vec()),
            signature: vec![0x01],
            cose_tagged: false,
            cwt_tagged: false,
        }),
        CoseMessage::Mac0(CoseMac0 {
            protected: Vec::new(),
            unprotected: Vec::new(),
            payload: Some(b"payload".to_vec()),
            tag: vec![0x01],
            cose_tagged: false,
            cwt_tagged: false,
        }),
    ] {
        assert_eq!(
            message.encode(&untagged),
            Err(CoseError::MissingAlgorithm),
            "alg が無くタグも無いメッセージの encode を受理した"
        );
    }

    // CWT タグの検証は alg の検証より先に行う (既存の InvalidStructure の挙動を保つ)
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: Vec::new(),
        unprotected: Vec::new(),
        payload: Some(b"payload".to_vec()),
        signature: vec![0x01],
        cose_tagged: false,
        cwt_tagged: false,
    });
    assert!(
        matches!(
            message.encode(&CoseEncodingOptions {
                cose_tag: false,
                cwt_tag: true,
            }),
            Err(CoseError::InvalidStructure(_))
        ),
        "CWT タグだけを付ける encode を alg の検証より先に拒否しなかった"
    );
}

/// unprotected ヘッダにしか alg が無いメッセージの encode を拒否すること
///
/// RFC 9052 §3.1 は alg を protected ヘッダに置くことを MUST とする。decode は
/// [`CoseError::UnprotectedAlgorithm`] を返すため、encode も同じ規則で拒否する。
#[test]
fn encode_rejects_algorithm_in_unprotected_header() {
    let unprotected = vec![(Value::Unsigned(1), Value::integer(-7))];
    for message in [
        CoseMessage::Sign1(CoseSign1 {
            protected: Vec::new(),
            unprotected: unprotected.clone(),
            payload: Some(b"payload".to_vec()),
            signature: vec![0x01],
            cose_tagged: true,
            cwt_tagged: true,
        }),
        CoseMessage::Mac0(CoseMac0 {
            protected: Vec::new(),
            unprotected: unprotected.clone(),
            payload: Some(b"payload".to_vec()),
            tag: vec![0x01],
            cose_tagged: true,
            cwt_tagged: true,
        }),
    ] {
        assert_eq!(
            message.encode(&CoseEncodingOptions::default()),
            Err(CoseError::UnprotectedAlgorithm),
            "unprotected ヘッダにしか alg が無いメッセージの encode を受理した"
        );
    }
}

/// alg が無いタグ付きメッセージの encode を受理し、decode で同じ種別に戻ること
///
/// decode はタグ付きメッセージの種別を COSE タグから決めるため、alg が無くても
/// COSE_Sign1 / COSE_Mac0 として受理する。encode も同じ受理範囲に合わせる。
#[test]
fn encode_accepts_tagged_messages_without_algorithm() {
    // メッセージ自身のタグでタグ付きになる場合と、オプションでタグを付ける場合の両方
    let cases = [
        (false, false, CoseEncodingOptions::default()),
        (
            true,
            true,
            CoseEncodingOptions {
                cose_tag: false,
                cwt_tag: false,
            },
        ),
    ];
    for (cose_tagged, cwt_tagged, options) in cases {
        let bytes = CoseMessage::Sign1(CoseSign1 {
            protected: Vec::new(),
            unprotected: Vec::new(),
            payload: Some(b"payload".to_vec()),
            signature: vec![0x01],
            cose_tagged,
            cwt_tagged,
        })
        .encode(&options)
        .expect("alg が無いタグ付き COSE_Sign1 をエンコードできる");
        assert_eq!(
            CoseMessage::decode(&bytes).expect("デコードできる"),
            CoseMessage::Sign1(CoseSign1 {
                protected: Vec::new(),
                unprotected: Vec::new(),
                payload: Some(b"payload".to_vec()),
                signature: vec![0x01],
                cose_tagged: true,
                cwt_tagged: true,
            }),
            "alg が無い COSE_Sign1 が decode で同じ種別に戻らない \
             (cose_tagged={cose_tagged}, cwt_tagged={cwt_tagged})"
        );

        let bytes = CoseMessage::Mac0(CoseMac0 {
            protected: Vec::new(),
            unprotected: Vec::new(),
            payload: Some(b"payload".to_vec()),
            tag: vec![0x01],
            cose_tagged,
            cwt_tagged,
        })
        .encode(&options)
        .expect("alg が無いタグ付き COSE_Mac0 をエンコードできる");
        assert_eq!(
            CoseMessage::decode(&bytes).expect("デコードできる"),
            CoseMessage::Mac0(CoseMac0 {
                protected: Vec::new(),
                unprotected: Vec::new(),
                payload: Some(b"payload".to_vec()),
                tag: vec![0x01],
                cose_tagged: true,
                cwt_tagged: true,
            }),
            "alg が無い COSE_Mac0 が decode で同じ種別に戻らない \
             (cose_tagged={cose_tagged}, cwt_tagged={cwt_tagged})"
        );
    }
}

/// decode が拒否する protected ヘッダを encode でも拒否すること
///
/// encode は先頭で [`CoseMessage::header`] と同じ検証を行うため、公開フィールドに
/// 手組みした CBOR を渡しても decode 不能なメッセージは生成されない。
#[test]
fn encode_validates_protected_header_like_decode() {
    // 未知の alg
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: protected_header(42),
        unprotected: Vec::new(),
        payload: Some(b"payload".to_vec()),
        signature: vec![0x01],
        cose_tagged: true,
        cwt_tagged: true,
    });
    assert_eq!(
        message.encode(&CoseEncodingOptions::default()),
        Err(CoseError::UnsupportedAlgorithm(42)),
        "未知の alg を持つメッセージの encode を受理した"
    );

    // 同じヘッダラベルが protected と unprotected の両方にある
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: protected_header(-7),
        unprotected: vec![(Value::Unsigned(1), Value::integer(5))],
        payload: Some(b"payload".to_vec()),
        signature: vec![0x01],
        cose_tagged: true,
        cwt_tagged: true,
    });
    assert_eq!(
        message.encode(&CoseEncodingOptions::default()),
        Err(CoseError::DuplicateHeaderParameter(1)),
        "重複したヘッダラベルを持つメッセージの encode を受理した"
    );

    // 理解できない crit
    let protected = cbor::encode(&Value::Map(vec![
        (Value::Unsigned(1), Value::integer(-7)),
        (Value::Unsigned(2), Value::Array(vec![Value::Unsigned(99)])),
        (Value::Unsigned(99), Value::Unsigned(1)),
    ]))
    .expect("エンコードできる");
    let message = CoseMessage::Sign1(CoseSign1 {
        protected,
        unprotected: Vec::new(),
        payload: Some(b"payload".to_vec()),
        signature: vec![0x01],
        cose_tagged: true,
        cwt_tagged: true,
    });
    assert_eq!(
        message.encode(&CoseEncodingOptions::default()),
        Err(CoseError::UnsupportedCriticalHeader),
        "理解できない crit を持つメッセージの encode を受理した"
    );
}

#[test]
fn unsupported_algorithm_is_rejected() {
    let bytes = cbor::encode(&cose_array(&protected_header(42), Some(b"p"), b"s"))
        .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes),
        Err(CoseError::UnsupportedAlgorithm(42))
    );
}

#[test]
fn c4m_draft_hmac_alias_is_accepted() {
    assert_eq!(
        Algorithm::from_identifier_with_c4m_draft_alias(C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID),
        Some(Algorithm::HmacSha256)
    );
    assert_eq!(
        Algorithm::from_identifier(C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID),
        None
    );
    let bytes = cbor::encode(&cose_array(
        &protected_header(C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID),
        Some(b"p"),
        b"s",
    ))
    .expect("エンコードできる");
    let message = CoseMessage::decode(&bytes).expect("デコードできる");
    assert_eq!(
        message.header().expect("ヘッダを読める").algorithm,
        Some(Algorithm::HmacSha256)
    );
    // 生の識別子も保持する
    assert_eq!(
        message
            .header()
            .expect("ヘッダを読める")
            .algorithm_identifier,
        Some(C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID)
    );
}

#[test]
fn crit_must_only_list_understood_parameters() {
    // 存在して理解できるラベルだけを列挙する
    let header = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(16), Value::TextString(String::from("CAT"))),
        (
            Value::Unsigned(2),
            Value::Array(vec![Value::Unsigned(1), Value::Unsigned(16)]),
        ),
    ]);
    let header = Header::decode_protected(&header).expect("protected ヘッダとして妥当である");
    assert_eq!(header.critical.len(), 2);

    // 理解できないラベルは拒否する
    let header = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(2), Value::Array(vec![Value::Unsigned(99)])),
        (Value::Unsigned(99), Value::Unsigned(1)),
    ]);
    assert_eq!(
        Header::decode_protected(&header),
        Err(CoseError::UnsupportedCriticalHeader)
    );

    // crit が指すラベルが protected ヘッダに無い場合は致命的エラー (RFC 9052 §3.1)
    let header = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(2), Value::Array(vec![Value::Unsigned(16)])),
    ]);
    assert_eq!(
        Header::decode_protected(&header),
        Err(CoseError::CriticalHeaderNotPresent)
    );

    // crit の配列は 1 要素以上でなければならない (RFC 9052 §3.1)
    let header = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(2), Value::Array(Vec::new())),
    ]);
    assert_eq!(
        Header::decode_protected(&header),
        Err(CoseError::EmptyCriticalHeader)
    );

    // crit は protected ヘッダに置かなければならない (RFC 9052 §3.1)
    let header = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(2), Value::Array(vec![Value::Unsigned(1)])),
    ]);
    assert_eq!(
        Header::decode_unprotected(&header),
        Err(CoseError::UnprotectedCriticalHeader)
    );
}

/// `crit` の重複ラベルと件数上限を拒否すること
#[test]
fn crit_rejects_duplicate_labels_and_excess_entries() {
    // 理解できるラベルでも `crit` 内で重複させると拒否する
    let value = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (
            Value::Unsigned(2),
            Value::Array(vec![Value::Unsigned(1), Value::Unsigned(1)]),
        ),
    ]);
    assert_eq!(
        Header::decode_protected(&value),
        Err(CoseError::DuplicateCriticalHeader(1)),
        "crit の重複ラベルを受理した"
    );

    // 理解できないラベルが先に現れる場合は従来のエラーを返す
    let value = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (
            Value::Unsigned(2),
            Value::Array(vec![Value::Unsigned(99), Value::Unsigned(99)]),
        ),
    ]);
    assert_eq!(
        Header::decode_protected(&value),
        Err(CoseError::UnsupportedCriticalHeader),
        "未知の crit ラベルのエラーを重複判定で上書きした"
    );

    // 上限を超える crit のラベル数は拒否する
    let labels = vec![Value::Unsigned(1); MAX_CRITICAL_HEADERS + 1];
    let value = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(2), Value::Array(labels)),
    ]);
    assert_eq!(
        Header::decode_protected(&value),
        Err(CoseError::CriticalHeaderLimitExceeded),
        "上限を超える crit のラベル数を受理した"
    );

    // encode でも重複と件数上限を拒否する
    let header = Header {
        algorithm: Some(Algorithm::HmacSha256),
        algorithm_identifier: Some(5),
        critical: vec![Value::Unsigned(1), Value::Unsigned(1)],
        ..Header::default()
    };
    assert_eq!(
        header.encode(),
        Err(CoseError::DuplicateCriticalHeader(1)),
        "重複した crit をエンコードした"
    );
    let header = Header {
        algorithm: Some(Algorithm::HmacSha256),
        algorithm_identifier: Some(5),
        critical: vec![Value::Unsigned(1); MAX_CRITICAL_HEADERS + 1],
        ..Header::default()
    };
    assert_eq!(
        header.encode(),
        Err(CoseError::CriticalHeaderLimitExceeded),
        "上限を超える crit をエンコードした"
    );
}

/// ヘッダパラメータの数が上限を超える場合を拒否すること
#[test]
fn header_parameter_limit_is_enforced() {
    let entries: Vec<(Value, Value)> = (0..=MAX_HEADER_PARAMETERS)
        .map(|index| (Value::integer(10_000 + index as i64), Value::Unsigned(1)))
        .collect();
    assert_eq!(
        Header::decode_protected(&Value::Map(entries)),
        Err(CoseError::HeaderParameterLimitExceeded),
        "上限を超えるヘッダパラメータを受理した"
    );

    // encode でも同じ上限を適用する
    let header = Header {
        raw: (0..=MAX_HEADER_PARAMETERS)
            .map(|index| (Value::integer(10_000 + index as i64), Value::Unsigned(1)))
            .collect(),
        ..Header::default()
    };
    assert_eq!(
        header.encode(),
        Err(CoseError::HeaderParameterLimitExceeded),
        "上限を超えるヘッダパラメータをエンコードした"
    );
}

#[test]
fn unprotected_header_must_not_carry_alg_or_typ() {
    // alg は protected ヘッダで認証されなければならない (RFC 9052 §3.1)
    let protected = cbor::encode(&Value::Map(vec![(
        Value::Unsigned(16),
        Value::TextString(String::from("CAT")),
    )]))
    .expect("エンコードできる");
    let unprotected = vec![(Value::Unsigned(1), Value::integer(5))];
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected.clone()),
        Value::Map(unprotected.clone()),
        Value::ByteString(b"payload".to_vec()),
        Value::ByteString(b"signature".to_vec()),
    ]))
    .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes).map(|_| ()),
        Err(CoseError::UnprotectedAlgorithm)
    );

    // alg が両方にある場合はエラー
    let protected = protected_header(5);
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected),
        Value::Map(unprotected),
        Value::ByteString(b"payload".to_vec()),
        Value::ByteString(b"signature".to_vec()),
    ]))
    .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes).map(|_| ()),
        Err(CoseError::DuplicateHeaderParameter(1))
    );

    // typ は unprotected ヘッダに置けない (RFC 9596 §2)
    let protected = protected_header(5);
    let unprotected = vec![(Value::Unsigned(16), Value::TextString(String::from("CAT")))];
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected),
        Value::Map(unprotected),
        Value::ByteString(b"payload".to_vec()),
        Value::ByteString(b"signature".to_vec()),
    ]))
    .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes).map(|_| ()),
        Err(CoseError::UnprotectedTypeHeader)
    );
}

#[test]
fn cwt_tag_requires_a_cose_tag() {
    // RFC 8392 §6: CWT タグは COSE のタグ付きオブジェクトにだけ前置できる
    let array = cose_array(&protected_header(5), Some(b"p"), b"s");
    let bytes = cbor::encode(&Value::Tag(TAG_CWT, Box::new(array))).expect("エンコードできる");
    assert!(matches!(
        CoseMessage::decode(&bytes),
        Err(CoseError::InvalidStructure(_))
    ));

    // CWT タグだけを付けてエンコードすることもできない
    let message = CoseMessage::Mac0(CoseMac0 {
        protected: protected_header(5),
        unprotected: Vec::new(),
        payload: Some(b"p".to_vec()),
        tag: vec![0x01],
        cose_tagged: false,
        cwt_tagged: false,
    });
    assert!(matches!(
        message.encode(&CoseEncodingOptions {
            cose_tag: false,
            cwt_tag: true,
        }),
        Err(CoseError::InvalidStructure(_))
    ));
}

#[test]
fn header_round_trips_unknown_parameters() {
    let header = Header {
        algorithm: Some(Algorithm::HmacSha256),
        algorithm_identifier: Some(C4M_DRAFT_HMAC_SHA256_ALGORITHM_ID),
        key_id: Some(KeyId::Bytes(vec![1, 2, 3])),
        typ: Some(Value::TextString(String::from("CAT"))),
        content_type: Some(Value::Unsigned(0)),
        kccs: None,
        critical: Vec::new(),
        raw: vec![(Value::Unsigned(99), Value::TextString(String::from("x")))],
    };
    let encoded = header.encode().expect("エンコードできる");
    assert_eq!(
        Header::decode_protected(&encoded).expect("デコードできる"),
        header
    );
}

#[test]
fn key_id_accepts_bytes_and_text() {
    let header = Header::decode_protected(&Value::Map(vec![(
        Value::Unsigned(4),
        Value::TextString(String::from("key-1")),
    )]))
    .expect("デコードできる");
    assert_eq!(header.key_id, Some(KeyId::Text(String::from("key-1"))));
    assert_eq!(
        header.key_id.as_ref().expect("kid がある").as_bytes(),
        b"key-1"
    );

    let header = Header::decode_protected(&Value::Map(vec![(
        Value::Unsigned(4),
        Value::ByteString(vec![0xab]),
    )]))
    .expect("デコードできる");
    assert_eq!(header.key_id, Some(KeyId::Bytes(vec![0xab])));
}

/// COSE の `alg` は整数だけでなく COSE Algorithms レジストリ名でも受理すること
///
/// RFC 9052 §3.1: `alg` は `int / tstr`。tstr は RFC 9053 §2 / §3 のレジストリ名であり、
/// 整数と同じアルゴリズムへ解決する。再エンコード時は整数へ正規化する。
#[test]
fn header_accepts_cose_registry_algorithm_names() {
    for (name, algorithm) in [
        ("ES256", Algorithm::Es256),
        ("ES384", Algorithm::Es384),
        ("ES512", Algorithm::Es512),
        ("EdDSA", Algorithm::EdDsa),
        ("HMAC 256/256", Algorithm::HmacSha256),
        ("HMAC 384/384", Algorithm::HmacSha384),
        ("HMAC 512/512", Algorithm::HmacSha512),
    ] {
        let header = Header::decode_protected(&Value::Map(vec![(
            Value::Unsigned(1),
            Value::TextString(name.to_string()),
        )]))
        .unwrap_or_else(|e| panic!("レジストリ名 {name:?} を受理すること: {e:?}"));
        assert_eq!(header.algorithm, Some(algorithm), "名前 {name:?} の解決");
        assert_eq!(
            header.algorithm_identifier,
            Some(algorithm.identifier()),
            "名前 {name:?} を整数へ正規化すること"
        );
    }

    // レジストリに無い名前は拒否する
    assert_eq!(
        Header::decode_protected(&Value::Map(vec![(
            Value::Unsigned(1),
            Value::TextString(String::from("ES999"))
        )]))
        .map(|_| ()),
        Err(CoseError::UnexpectedType("alg"))
    );
}

#[test]
fn header_type_errors() {
    assert_eq!(
        Header::decode_protected(&Value::Unsigned(1)),
        Err(CoseError::UnexpectedType("header map"))
    );
    assert_eq!(
        Header::decode_protected(&Value::Map(vec![(Value::Unsigned(4), Value::Unsigned(1))]))
            .map(|_| ()),
        Err(CoseError::UnexpectedType("kid"))
    );
}

/// `typ` と `content type` は tstr または uint だけを受理すること
///
/// RFC 9596 §2 は `typ` の構文を `content type` と同じにし、RFC 9052 §3.1 Table 3 は
/// `content type` の値型を `tstr / uint` と定める。protected / unprotected の decode と
/// encode の両方で不正型を拒否する。
#[test]
fn header_typ_and_content_type_accept_only_text_or_unsigned() {
    // tstr と uint は受理し、ラウンドトリップでも値を保つ
    for value in [Value::TextString(String::from("CAT")), Value::Unsigned(0)] {
        let header =
            Header::decode_protected(&Value::Map(vec![(Value::Unsigned(16), value.clone())]))
                .expect("typ をデコードできる");
        assert_eq!(header.typ, Some(value.clone()));
        let encoded = header.encode().expect("typ をエンコードできる");
        assert_eq!(
            Header::decode_protected(&encoded).expect("再デコードできる"),
            header
        );

        let header =
            Header::decode_protected(&Value::Map(vec![(Value::Unsigned(3), value.clone())]))
                .expect("content type をデコードできる");
        assert_eq!(header.content_type, Some(value.clone()));
        let encoded = header.encode().expect("content type をエンコードできる");
        assert_eq!(
            Header::decode_protected(&encoded).expect("再デコードできる"),
            header
        );
    }

    // tstr / uint 以外の型は protected / unprotected の decode と encode で拒否する
    let invalid_values = [
        Value::ByteString(vec![0x01]),
        Value::integer(-1),
        Value::Float(1.0),
        Value::Bool(true),
        Value::Null,
        Value::Array(Vec::new()),
        Value::Map(Vec::new()),
        Value::Tag(1, Box::new(Value::Unsigned(0))),
    ];
    for value in invalid_values {
        assert_eq!(
            Header::decode_protected(&Value::Map(vec![(Value::Unsigned(16), value.clone(),)])),
            Err(CoseError::UnexpectedType("typ")),
            "typ の不正型を受理した: {value:?}"
        );
        assert_eq!(
            Header::decode_unprotected(&Value::Map(vec![(Value::Unsigned(3), value.clone(),)])),
            Err(CoseError::UnexpectedType("content type")),
            "content type の不正型を受理した: {value:?}"
        );
        let header = Header {
            typ: Some(value.clone()),
            ..Header::default()
        };
        assert_eq!(
            header.encode(),
            Err(CoseError::UnexpectedType("typ")),
            "typ の不正型をエンコードした: {value:?}"
        );
        let header = Header {
            content_type: Some(value.clone()),
            ..Header::default()
        };
        assert_eq!(
            header.encode(),
            Err(CoseError::UnexpectedType("content type")),
            "content type の不正型をエンコードした: {value:?}"
        );
        // raw にラベルを置いた場合も同じ規則で拒否する
        let header = Header {
            raw: vec![(Value::Unsigned(16), value.clone())],
            ..Header::default()
        };
        assert_eq!(
            header.encode(),
            Err(CoseError::UnexpectedType("typ")),
            "raw の typ 不正型をエンコードした: {value:?}"
        );
        let header = Header {
            raw: vec![(Value::Unsigned(3), value.clone())],
            ..Header::default()
        };
        assert_eq!(
            header.encode(),
            Err(CoseError::UnexpectedType("content type")),
            "raw の content type 不正型をエンコードした: {value:?}"
        );
    }
}

#[test]
fn detached_payload_is_rejected() {
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: protected_header(-7),
        unprotected: Vec::new(),
        payload: None,
        signature: vec![0x01],
        cose_tagged: false,
        cwt_tagged: false,
    });
    assert_eq!(
        message.signing_input(),
        Err(CoseError::DetachedPayloadUnsupported)
    );
    let bytes = message
        .encode(&CoseEncodingOptions::default())
        .expect("エンコードできる");
    match CoseMessage::decode(&bytes).expect("デコードできる") {
        CoseMessage::Sign1(sign1) => assert_eq!(sign1.payload, None),
        CoseMessage::Mac0(_) => panic!("COSE_Sign1 としてデコードされるべき"),
    }
}

#[test]
fn encoding_options_control_tags() {
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: protected_header(-7),
        unprotected: Vec::new(),
        payload: Some(b"p".to_vec()),
        signature: vec![0x01],
        cose_tagged: false,
        cwt_tagged: false,
    });
    let untagged = message
        .encode(&CoseEncodingOptions {
            cose_tag: false,
            cwt_tag: false,
        })
        .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&untagged)
            .expect("デコードできる")
            .header()
            .expect("ヘッダを読める")
            .algorithm,
        Some(Algorithm::Es256)
    );
    let tagged = message
        .encode(&CoseEncodingOptions {
            cose_tag: true,
            cwt_tag: true,
        })
        .expect("エンコードできる");
    let (value, _) = cbor::decode_partial(&tagged).expect("デコードできる");
    match value {
        Value::Tag(TAG_CWT, inner) => match *inner {
            Value::Tag(TAG_COSE_SIGN1, _) => {}
            other => panic!("COSE_Sign1 タグではない: {other:?}"),
        },
        other => panic!("CWT タグではない: {other:?}"),
    }
}

#[test]
fn algorithm_properties() {
    assert_eq!(Algorithm::Es256.identifier(), -7);
    assert_eq!(Algorithm::Es384.identifier(), -35);
    assert_eq!(Algorithm::Es512.identifier(), -36);
    assert_eq!(Algorithm::EdDsa.identifier(), -8);
    assert_eq!(Algorithm::HmacSha256.identifier(), 5);
    assert_eq!(Algorithm::HmacSha384.identifier(), 6);
    assert_eq!(Algorithm::HmacSha512.identifier(), 7);
    assert!(Algorithm::HmacSha384.is_mac());
    assert!(!Algorithm::Es256.is_mac());
    assert_eq!(AlgorithmClass::Mac.context(), "MAC0");
    assert_eq!(AlgorithmClass::Signature.context(), "Signature1");
    assert_eq!(AlgorithmClass::Mac.tag(), TAG_COSE_MAC0);
    assert_eq!(AlgorithmClass::Signature.tag(), TAG_COSE_SIGN1);
    assert_eq!(Algorithm::from_jose_name("ES256"), Some(Algorithm::Es256));
    assert_eq!(Algorithm::from_jose_name("EdDSA"), Some(Algorithm::EdDsa));
    assert_eq!(
        Algorithm::from_jose_name("HS256"),
        Some(Algorithm::HmacSha256)
    );
    assert_eq!(Algorithm::from_jose_name("PS256"), None);
    assert_eq!(Algorithm::Es256.jose_name(), "ES256");
}

#[test]
fn invalid_cose_arrays_are_rejected() {
    let bytes = cbor::encode(&Value::Array(vec![Value::Unsigned(1)])).expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes),
        Err(CoseError::InvalidStructure(
            "COSE array must have 4 elements"
        ))
    );
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(Vec::new()),
        Value::Map(Vec::new()),
        Value::ByteString(Vec::new()),
    ]))
    .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes),
        Err(CoseError::InvalidStructure(
            "COSE array must have 4 elements"
        ))
    );
    // タグ付きの構造は alg が無くても構造としてはデコードできる
    // (CAT として使う場合は CatToken が alg の存在を要求する)
    let bytes = cbor::encode(&Value::Tag(
        TAG_COSE_SIGN1,
        Box::new(Value::Array(vec![
            Value::ByteString(Vec::new()),
            Value::Map(Vec::new()),
            Value::ByteString(Vec::new()),
            Value::ByteString(Vec::new()),
        ])),
    ))
    .expect("エンコードできる");
    let message = CoseMessage::decode(&bytes).expect("デコードできる");
    assert_eq!(message.header().expect("ヘッダを読める").algorithm, None);
}

#[test]
fn decode_from_known_bytes() {
    // 付録 A.3 の protected ヘッダ (alg = -4、typ = "CAT")
    let protected = decode_hex("a201231063434154");
    let header = Header::decode_protected(&cbor::decode(&protected).expect("デコードできる"))
        .expect("ヘッダを読める");
    assert_eq!(header.algorithm, Some(Algorithm::HmacSha256));
    assert_eq!(header.typ, Some(Value::TextString(String::from("CAT"))));
}

#[test]
fn duplicate_parameters_across_buckets_are_rejected() {
    let protected = Value::Map(vec![
        (Value::Unsigned(1), Value::integer(5)),
        (Value::Unsigned(4), Value::ByteString(vec![1])),
        (Value::Unsigned(3), Value::TextString(String::from("cat"))),
    ]);
    let protected_bytes = cbor::encode(&protected).expect("エンコードできる");

    // kid の重複
    let unprotected = vec![(Value::Unsigned(4), Value::ByteString(vec![2]))];
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected_bytes.clone()),
        Value::Map(unprotected),
        Value::ByteString(b"p".to_vec()),
        Value::ByteString(b"s".to_vec()),
    ]))
    .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes).map(|_| ()),
        Err(CoseError::DuplicateHeaderParameter(4))
    );

    // content type の重複
    let unprotected = vec![(Value::Unsigned(3), Value::TextString(String::from("cat")))];
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected_bytes),
        Value::Map(unprotected),
        Value::ByteString(b"p".to_vec()),
        Value::ByteString(b"s".to_vec()),
    ]))
    .expect("エンコードできる");
    assert_eq!(
        CoseMessage::decode(&bytes).map(|_| ()),
        Err(CoseError::DuplicateHeaderParameter(3))
    );
}

/// 整数でないヘッダラベルが protected と unprotected の両方にある場合も拒否すること
#[test]
fn duplicate_text_parameters_across_buckets_are_rejected() {
    let protected = cbor::encode(&Value::Map(vec![(
        Value::TextString(String::from("x")),
        Value::integer(1),
    )]))
    .expect("エンコードできる");
    let unprotected = vec![(Value::TextString(String::from("x")), Value::integer(2))];
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected),
        Value::Map(unprotected),
        Value::ByteString(b"p".to_vec()),
        Value::ByteString(b"s".to_vec()),
    ]))
    .expect("エンコードできる");
    assert!(
        matches!(
            CoseMessage::decode(&bytes),
            Err(CoseError::InvalidStructure(
                "the same header parameter label is present in both buckets"
            ))
        ),
        "protected と unprotected に同じテキストラベルを持つメッセージを受理した"
    );
}

#[test]
fn kid_and_content_type_can_come_from_the_unprotected_bucket() {
    let unprotected = vec![
        (Value::Unsigned(4), Value::TextString(String::from("key-1"))),
        (Value::Unsigned(3), Value::TextString(String::from("cat"))),
    ];
    let bytes = cbor::encode(&Value::Array(vec![
        Value::ByteString(protected_header(5)),
        Value::Map(unprotected),
        Value::ByteString(b"p".to_vec()),
        Value::ByteString(b"s".to_vec()),
    ]))
    .expect("エンコードできる");
    let message = CoseMessage::decode(&bytes).expect("デコードできる");
    let header = message.header().expect("ヘッダを読める");
    assert_eq!(header.key_id, Some(KeyId::Text(String::from("key-1"))));
    assert_eq!(
        header.content_type,
        Some(Value::TextString(String::from("cat")))
    );
}

#[test]
fn header_encode_checks_critical_labels() {
    let header = Header {
        algorithm: Some(Algorithm::HmacSha256),
        algorithm_identifier: Some(5),
        key_id: None,
        typ: None,
        content_type: None,
        kccs: None,
        critical: vec![Value::Unsigned(16)],
        raw: Vec::new(),
    };
    assert_eq!(header.encode(), Err(CoseError::CriticalHeaderNotPresent));
}

#[test]
fn header_encode_accepts_present_and_understood_critical_labels() {
    let header = Header {
        algorithm: Some(Algorithm::HmacSha256),
        algorithm_identifier: Some(5),
        key_id: None,
        typ: Some(Value::TextString(String::from("CAT"))),
        content_type: None,
        kccs: None,
        critical: vec![Value::Unsigned(1), Value::Unsigned(16)],
        raw: Vec::new(),
    };
    let encoded = header.encode().expect("エンコードできる");
    assert_eq!(
        Header::decode_protected(&encoded).expect("デコードできる"),
        header
    );
    // crit 自身の列挙は許す
    let header = Header {
        critical: vec![Value::Unsigned(2)],
        ..header
    };
    assert!(header.encode().is_ok());
    // 理解できないラベルは encode でも拒否する
    let header = Header {
        critical: vec![Value::Unsigned(99)],
        raw: vec![(Value::Unsigned(99), Value::Unsigned(1))],
        ..header
    };
    assert_eq!(header.encode(), Err(CoseError::UnsupportedCriticalHeader));
}

#[test]
fn message_accessors_are_exposed() {
    let message = CoseMessage::Sign1(CoseSign1 {
        protected: protected_header(-7),
        unprotected: Vec::new(),
        payload: Some(b"p".to_vec()),
        signature: vec![0x01, 0x02],
        cose_tagged: false,
        cwt_tagged: false,
    });
    assert_eq!(message.signature(), &[0x01, 0x02]);
    assert_eq!(message.payload(), Some(&b"p"[..]));
    assert!(message.signing_input().is_ok());
}

/// COSE_Key の CBOR マップを組み立てる
fn cose_key_map(entries: Vec<(i64, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(label, value)| (Value::integer(label), value))
            .collect(),
    )
}

/// 公開鍵の COSE_Key が EC2 / OKP でラウンドトリップする
#[test]
fn cose_key_round_trips_ec2_and_okp() {
    // EC2 の秘密鍵付きの鍵は、公開鍵だけの COSE_Key へ変換する
    let key = CoseKey::ec2_with_private_key(
        EcCurve::P256,
        vec![0x01; 32],
        vec![0x02; 32],
        vec![0x03; 32],
    );
    let value = key.to_cose_key_map().expect("COSE_Key へ変換できる");
    let Value::Map(entries) = &value else {
        panic!("COSE_Key はマップ");
    };
    assert!(
        !entries
            .iter()
            .any(|(label, _)| label.as_int() == Some(COSE_KEY_PRIVATE)),
        "秘密鍵パラメータを出力した"
    );
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None).expect("COSE_Key から復元できる"),
        CoseKey::ec2(EcCurve::P256, vec![0x01; 32], vec![0x02; 32])
    );

    // OKP (Ed25519) もラウンドトリップする
    let key = CoseKey::ed25519_with_private_key(vec![0x04; 32], vec![0x05; 32]);
    let value = key.to_cose_key_map().expect("COSE_Key へ変換できる");
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None).expect("COSE_Key から復元できる"),
        CoseKey::ed25519(vec![0x04; 32])
    );

    // P-384 / P-521 は曲線識別子を保ってラウンドトリップする
    for curve in [EcCurve::P384, EcCurve::P521] {
        let length = curve.coordinate_length();
        let key = CoseKey::ec2(curve, vec![0x11; length], vec![0x22; length]);
        let value = key.to_cose_key_map().expect("COSE_Key へ変換できる");
        assert_eq!(
            CoseKey::from_cose_key_map(&value, None).expect("COSE_Key から復元できる"),
            key
        );
    }
}

/// COSE_Key の秘密鍵・未知パラメータ・対称鍵を拒否する
#[test]
fn cose_key_rejects_private_unknown_and_symmetric_parameters() {
    // 秘密鍵パラメータ (d = -4) を含む COSE_Key
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (COSE_KEY_PRIVATE, Value::ByteString(vec![0x03; 32])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::PrivateKeyParameter(COSE_KEY_PRIVATE))
    );

    // kid (2) / Base IV (5) / 未知ラベルは公開鍵の復元に不要なため無視する
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (COSE_KEY_KID, Value::ByteString(b"key-1".to_vec())),
        (COSE_KEY_BASE_IV, Value::ByteString(vec![0x03; 16])),
        (99, Value::TextString(String::from("ignored"))),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None).expect("任意属性を無視して復元できる"),
        CoseKey::ec2(EcCurve::P256, vec![0x01; 32], vec![0x02; 32])
    );

    // alg (3) が期待と一致しない COSE_Key は拒否する
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (COSE_KEY_ALG, Value::integer(-35)),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, Some(Algorithm::Es256)),
        Err(CoseError::KeyAlgorithmMismatch {
            key: Algorithm::Es384,
            expected: Algorithm::Es256,
        })
    );

    // key_ops (4) に verify が無い COSE_Key は拒否する
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (
            COSE_KEY_OPS,
            Value::Array(vec![Value::TextString(String::from("sign"))]),
        ),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::KeyOperationNotAllowed("verify"))
    );

    // 対称鍵 (kty = 4)
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_SYMMETRIC)),
        (-1, Value::ByteString(vec![0x11; 32])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::SymmetricKeyNotAllowed)
    );

    // 対応していない kty
    let value = cose_key_map(vec![(COSE_KEY_TYPE, Value::integer(3))]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::UnsupportedKeyType(3))
    );

    // 対応していない crv
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_OKP)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::UnsupportedCurve(1))
    );

    // 必須パラメータの欠落
    let value = cose_key_map(vec![(COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2))]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::MissingKeyParameter("crv"))
    );

    // 座標の長さ違反
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 3])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::InvalidKeyLength("x"))
    );

    // 重複したパラメータ
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::DuplicateKeyParameter(COSE_KEY_TYPE))
    );

    // 対称鍵は COSE_Key へ変換しない
    assert_eq!(
        CoseKey::symmetric(vec![0x11; 32]).to_cose_key_map(),
        Err(CoseError::SymmetricKeyNotAllowed)
    );
}

/// COSE_Key の tstr / int の両方の値表現を受理すること
#[test]
fn cose_key_accepts_registry_names_and_integer_operations() {
    // kty / crv / alg をレジストリ名で書いても受理する (RFC 9052 §7)
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::TextString(String::from("EC2"))),
        (COSE_KEY_CURVE, Value::TextString(String::from("P-256"))),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (COSE_KEY_ALG, Value::TextString(String::from("ES256"))),
        (COSE_KEY_OPS, Value::Array(vec![Value::integer(2)])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, Some(Algorithm::Es256))
            .expect("レジストリ名の COSE_Key を復元できる"),
        CoseKey::ec2(EcCurve::P256, vec![0x01; 32], vec![0x02; 32])
    );

    // OKP もレジストリ名で受理する
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::TextString(String::from("OKP"))),
        (COSE_KEY_CURVE, Value::TextString(String::from("Ed25519"))),
        (COSE_KEY_X, Value::ByteString(vec![0x04; 32])),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None).expect("OKP を復元できる"),
        CoseKey::ed25519(vec![0x04; 32])
    );

    // key_ops の整数 2 (verify) は署名検証を許可する
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (COSE_KEY_OPS, Value::Array(vec![Value::integer(2)])),
    ]);
    assert!(
        CoseKey::from_cose_key_map(&value, None).is_ok(),
        "key_ops の整数 2 を拒否した"
    );

    // 未知の kty / crv / alg 名は拒否する。既定エントリと label が重複しないよう、
    // 対象の label だけを名前で置き換える
    let ec2_key = |key_type: Value, curve: Value| {
        cose_key_map(vec![
            (COSE_KEY_TYPE, key_type),
            (COSE_KEY_CURVE, curve),
            (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
            (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        ])
    };
    assert_eq!(
        CoseKey::from_cose_key_map(
            &ec2_key(Value::TextString(String::from("RSA")), Value::integer(1),),
            None,
        ),
        Err(CoseError::UnexpectedType("kty"))
    );
    assert_eq!(
        CoseKey::from_cose_key_map(
            &ec2_key(
                Value::integer(COSE_KEY_TYPE_EC2),
                Value::TextString(String::from("P-999")),
            ),
            None,
        ),
        Err(CoseError::UnexpectedType("crv"))
    );
    let entries = vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::ByteString(vec![0x02; 32])),
        (COSE_KEY_ALG, Value::TextString(String::from("unknown"))),
    ];
    assert_eq!(
        CoseKey::from_cose_key_map(&cose_key_map(entries), None),
        Err(CoseError::UnexpectedType("alg"))
    );
}

/// 圧縮点表現 (`y` が bool) の COSE_Key を拒否すること
#[test]
fn cose_key_rejects_compressed_point_representation() {
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(vec![0x01; 32])),
        (COSE_KEY_Y, Value::Bool(true)),
    ]);
    assert_eq!(
        CoseKey::from_cose_key_map(&value, None),
        Err(CoseError::UnexpectedType("y"))
    );
}

// ---------------------------------------------------------------------------
// COSE Key Thumbprint (RFC 9679: COSE 鍵のサムプリント)
// ---------------------------------------------------------------------------

/// RFC 9679 §6 の例の EC2 公開鍵の x 座標
#[cfg(feature = "aws-lc-rs")]
const RFC9679_X_HEX: &str = "65eda5a12577c2bae829437fe338701a10aaa375e1bb5b5de108de439c08551d";

/// RFC 9679 §6 の例の EC2 公開鍵の y 座標
#[cfg(feature = "aws-lc-rs")]
const RFC9679_Y_HEX: &str = "1e52ed75701163f7f9e40ddf9f341b3dc9ba860af7e0ca7ca7e9eecd0084d19c";

/// RFC 9679 §6 の例の COSE_Key からサムプリントを計算する
///
/// RFC に記載された決定論的 CBOR のバイト列と SHA-256 の値の両方を固定値として
/// 確認する。この例の COSE_Key は `kid` を含むが、サムプリントの入力には含まれない。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_key_thumbprint_matches_rfc9679_example() {
    let crypto = AwsLcRsCrypto::new();
    let value = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(decode_hex(RFC9679_X_HEX))),
        (COSE_KEY_Y, Value::ByteString(decode_hex(RFC9679_Y_HEX))),
        // RFC 9679 §6 の例は kid を持つが、サムプリントには使わない
        (
            COSE_KEY_KID,
            Value::ByteString(decode_hex(
                "496bd8afadf307e5b08c64b0421bf9dc01528a344a43bda88fadd1669da253ec",
            )),
        ),
    ]);
    let key = CoseKey::from_cose_key_map(&value, None).expect("COSE_Key から公開鍵を復元できる");
    let required = key.to_cose_key_map().expect("COSE_Key へ変換できる");
    assert_eq!(
        encode_hex(&cbor::encode(&required).expect("決定論的 CBOR をエンコードできる")),
        concat!(
            "a40102200121582065eda5a12577c2bae829437fe338701a10aaa375e1bb5b5de108de439c08551d",
            "2258201e52ed75701163f7f9e40ddf9f341b3dc9ba860af7e0ca7ca7e9eecd0084d19c"
        )
    );
    assert_eq!(
        encode_hex(
            &key.cose_key_thumbprint_sha256(&crypto)
                .expect("サムプリントを計算できる")
        ),
        "496bd8afadf307e5b08c64b0421bf9dc01528a344a43bda88fadd1669da253ec"
    );
}

/// 任意の COSE_Key パラメータの有無で COSE Key Thumbprint が変わらないこと
///
/// RFC 9679 §5.1 のとおり、`kid` / `alg` / `key_ops` などの任意パラメータはハッシュ
/// 対象に含めない。PBT でも同じ性質を検証するが、固定の RFC 9679 §6 の鍵で統合経路を
/// 確認する。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_key_thumbprint_ignores_optional_parameters() {
    let crypto = AwsLcRsCrypto::new();
    let required = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(decode_hex(RFC9679_X_HEX))),
        (COSE_KEY_Y, Value::ByteString(decode_hex(RFC9679_Y_HEX))),
    ]);
    let decorated = cose_key_map(vec![
        (COSE_KEY_TYPE, Value::integer(COSE_KEY_TYPE_EC2)),
        (COSE_KEY_CURVE, Value::integer(1)),
        (COSE_KEY_X, Value::ByteString(decode_hex(RFC9679_X_HEX))),
        (COSE_KEY_Y, Value::ByteString(decode_hex(RFC9679_Y_HEX))),
        (COSE_KEY_KID, Value::ByteString(b"key-1".to_vec())),
        (COSE_KEY_ALG, Value::integer(-7)),
        (
            COSE_KEY_OPS,
            Value::Array(vec![Value::TextString(String::from("verify"))]),
        ),
        (99, Value::TextString(String::from("application specific"))),
    ]);
    let plain = CoseKey::from_cose_key_map(&required, None).expect("COSE_Key から復元できる");
    let with_optional = CoseKey::from_cose_key_map(&decorated, Some(Algorithm::Es256))
        .expect("任意パラメータ付きの COSE_Key から復元できる");
    assert_eq!(plain, with_optional, "任意パラメータで公開鍵が変わった");
    assert_eq!(
        plain
            .cose_key_thumbprint_sha256(&crypto)
            .expect("サムプリントを計算できる"),
        with_optional
            .cose_key_thumbprint_sha256(&crypto)
            .expect("サムプリントを計算できる"),
        "任意パラメータの有無でサムプリントが変わった"
    );
}

/// RFC 9679 に OKP の例が無いため、独立に計算した固定値で確認する
///
/// RFC 8032 §7.1 のテストベクタ 1 の Ed25519 公開鍵について、RFC 9679 §3 / §4.1 の
/// 手順で計算した。CBOR は `{1: 1, -1: 6, -2: h'...'}` の決定論的エンコード
/// `a301012006215820d75a...` で、その SHA-256 が `866eefbd...` である。CBOR の
/// 固定値もテスト内で assert しているため、同じ手順で再計算できる。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_key_thumbprint_matches_independent_okp_vector() {
    let crypto = AwsLcRsCrypto::new();
    let key = CoseKey::ed25519(decode_hex(super::vectors::ED25519_PUBLIC_KEY_HEX));
    let required = key.to_cose_key_map().expect("COSE_Key へ変換できる");
    assert_eq!(
        encode_hex(&cbor::encode(&required).expect("決定論的 CBOR をエンコードできる")),
        "a301012006215820d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    );
    assert_eq!(
        encode_hex(
            &key.cose_key_thumbprint_sha256(&crypto)
                .expect("サムプリントを計算できる")
        ),
        "866eefbd6718c8846cd7ddfe43fc74ab1daac4538ff8514ea2ec2d410a415743"
    );
}

/// draft-ietf-moq-c4m-02 §4.2.1 の例の ckt と一致すること
///
/// ドラフトの ckt は付録 A の ES256 公開鍵の COSE Key Thumbprint である。
#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_key_thumbprint_matches_c4m_example() {
    let crypto = AwsLcRsCrypto::new();
    let key = CoseKey::ec2(
        EcCurve::P256,
        decode_hex(super::vectors::ES256_PUBLIC_KEY_X_HEX),
        decode_hex(super::vectors::ES256_PUBLIC_KEY_Y_HEX),
    );
    assert_eq!(
        encode_hex(
            &key.cose_key_thumbprint_sha256(&crypto)
                .expect("サムプリントを計算できる")
        ),
        super::vectors::CKT_DRAFT_C4M_DOPP_PROOF_HEX
    );
}

/// COSE Key Thumbprint を計算できない鍵を拒否すること
#[cfg(feature = "aws-lc-rs")]
#[test]
fn cose_key_thumbprint_rejects_unusable_keys() {
    let crypto = AwsLcRsCrypto::new();
    // 対称鍵は公開鍵の COSE_Key として表現しない
    assert_eq!(
        CoseKey::symmetric(vec![0x11; 32]).cose_key_thumbprint_sha256(&crypto),
        Err(CryptoError::UnsupportedThumbprintKey)
    );
    // 座標 / 公開鍵の長さが曲線と一致しない鍵はハッシュしない
    assert_eq!(
        CoseKey::ec2(EcCurve::P256, vec![0x01; 31], vec![0x02; 32])
            .cose_key_thumbprint_sha256(&crypto),
        Err(CryptoError::InvalidKey)
    );
    assert_eq!(
        CoseKey::ec2(EcCurve::P256, vec![0x01; 32], vec![0x02; 33])
            .cose_key_thumbprint_sha256(&crypto),
        Err(CryptoError::InvalidKey)
    );
    assert_eq!(
        CoseKey::ed25519(vec![0x01; 31]).cose_key_thumbprint_sha256(&crypto),
        Err(CryptoError::InvalidKey)
    );
}

/// 公開 API に手組みの `Value` を渡しても、protected ヘッダの重複ラベルを拒否すること
///
/// RFC 9052 §3.1: "Labels in each of the maps MUST be unique. When processing messages,
/// if a label appears multiple times, the message MUST be rejected as malformed."
/// ワイヤ経由では `cbor::decode` が拒否するが、API 経由の防御も固定する。
#[test]
fn header_rejects_duplicate_labels() {
    assert_eq!(
        Header::decode_protected(&Value::Map(vec![
            (Value::integer(1), Value::integer(-7)),
            (Value::integer(1), Value::integer(-8)),
        ]))
        .map(|_| ()),
        Err(CoseError::DuplicateHeaderParameter(1)),
        "alg の重複を拒否すること"
    );
    assert!(
        matches!(
            Header::decode_protected(&Value::Map(vec![
                (Value::TextString(String::from("x")), Value::integer(1)),
                (Value::TextString(String::from("x")), Value::integer(2)),
            ])),
            Err(CoseError::InvalidStructure("duplicate header label"))
        ),
        "整数でないラベルの重複も拒否すること"
    );
}
