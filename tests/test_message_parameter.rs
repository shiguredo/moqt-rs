use shiguredo_moqt::parameter::DEFAULT_MAX_CONTROL_MESSAGE_SIZE;
use shiguredo_moqt::{
    error::MessageError,
    message::common::Location,
    message_parameter::AuthorizationToken,
    message_parameter::LocationFilter,
    message_parameter::MessageParameter,
    message_parameter::MessageParameterValue,
    message_parameter::MessageParameters,
    message_parameter::PARAM_FILL_TIMEOUT,
    message_parameter::PARAM_OBJECT_PROPERTY_FILTER,
    message_parameter::PARAM_PRIORITY_FILTER,
    message_parameter::PARAM_SUBGROUP_FILTER,
    message_parameter::PARAM_TRACK_PROPERTY_FILTER,
    message_parameter::{
        PARAM_EXPIRES, PARAM_INCLUDE_PROPERTIES, PARAM_LOCATION_FILTER,
        PARAM_OBJECT_DELIVERY_TIMEOUT, PARAM_OBJECTID_FILTER, PARAM_PAUSED,
    },
};

mod delta_encoding {
    use super::*;

    #[test]
    fn delta_type_correctness() {
        // type=0x02 (delta=2), type=0x08 (delta=6) の順でエンコードされるはず
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(200),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");

        // count = 2 (パラメータ 2 個)
        assert_eq!(buf[0], 0x02);
        // delta = 2 (型 0x02 - 前回 0)
        assert_eq!(buf[1], 0x02);

        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, buf.len());
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded.object_delivery_timeout(), Some(100));
        assert_eq!(decoded.expires(), Some(200));
    }

    #[test]
    fn encode_sorts_by_type() {
        // 逆順に push してもソートされてエンコードされる
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES, // 0x08
            value: MessageParameterValue::VarInt(200),
        });
        params.push(MessageParameter {
            param_type: PARAM_OBJECT_DELIVERY_TIMEOUT, // 0x02
            value: MessageParameterValue::VarInt(100),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");

        let (decoded, _) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(decoded.object_delivery_timeout(), Some(100));
        assert_eq!(decoded.expires(), Some(200));
    }
}

mod error_cases {
    use super::*;

    #[test]
    fn unknown_parameter_type() {
        // 未知のパラメータ型 0x7F を含むバイト列を手動構築する
        // count=1, delta=0x7F (未知の型), 値=0x00
        let buf = vec![0x01, 0x7F, 0x00];

        assert!(matches!(
            MessageParameters::decode(&buf),
            Err(MessageError::InvalidParameter)
        ));
    }

    #[test]
    fn former_forward_type_is_unknown_on_decode() {
        // 0x10 は FORWARD を廃止した draft-ietf-moq-transport-23 では未定義である。
        // 旧 FORWARD のワイヤ値 (0x10) を新しい PAUSED の意味で受け入れてはならない。
        // count=1, delta=0x10 (旧 FORWARD), 値=0x01
        let buf = vec![0x01, 0x10, 0x01];

        assert!(
            matches!(
                MessageParameters::decode(&buf),
                Err(MessageError::InvalidParameter)
            ),
            "旧 FORWARD (0x10) は未知のパラメータ型として INVALID_PARAMETER になること"
        );
    }

    #[test]
    fn former_forward_type_is_unknown_on_encode() {
        // 送信側でも旧 FORWARD の Type を新しい意味で組み立てたパラメータを拒否する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: 0x10,
            value: MessageParameterValue::Uint8(1),
        });
        let mut buf = Vec::new();

        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "旧 FORWARD (0x10) の Type は encode でも未知として拒否されること"
        );
    }

    #[test]
    fn paused_out_of_range_rejected_on_encode() {
        // draft-ietf-moq-transport-23 §9.19.18 (PAUSED Parameter): 許容値は 0 / 1 のみ。
        // 2 は値域外であり、encode 側でも PROTOCOL_VIOLATION として拒否する
        for value in [2u8, u8::MAX] {
            let mut params = MessageParameters::new();
            params.push(MessageParameter {
                param_type: PARAM_PAUSED,
                value: MessageParameterValue::Uint8(value),
            });
            let mut buf = Vec::new();
            assert!(
                matches!(params.encode(&mut buf), Err(MessageError::InvalidParameter)),
                "PAUSED={value} は encode で拒否されること"
            );
        }
    }

    #[test]
    fn paused_out_of_range_rejected_on_decode() {
        // count=1, delta=0x11 (PAUSED), 値=0x02 (値域外)
        for value in [2u8, u8::MAX] {
            let buf = vec![0x01, PARAM_PAUSED as u8, value];
            assert!(
                matches!(
                    MessageParameters::decode(&buf),
                    Err(MessageError::InvalidParameter)
                ),
                "PAUSED={value} は decode で拒否されること"
            );
        }
    }

    #[test]
    fn unexpected_eof_in_value() {
        // count=1, type=PARAM_LARGEST_OBJECT (Location: 2 varint 必要) だが値がない
        // count=1, delta=0x09, group=0x05, object なし
        let buf = vec![0x01, 0x09, 0x05];

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::UnexpectedEof)
        );
    }

    #[test]
    fn length_prefix_exceeding_remaining_is_key_value_formatting_error() {
        // count=1, type=PARAM_AUTHORIZATION_TOKEN (length-prefixed) で宣言長 10 だが
        // 残りは 3 バイトしかない。Type を理解したうえで Length/Value が直列化と一致しないため、
        // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の MUST により
        // MALFORMED_KEY_VALUE になる。
        let mut buf = Vec::new();
        // count = 1 (パラメータ 1 個)
        buf.push(0x01);
        // delta = 0x03 (PARAM_AUTHORIZATION_TOKEN の型)
        buf.push(0x03);
        // length = 10 (10 バイト)
        buf.push(0x0A);
        // データが 3 バイトしかない
        buf.extend_from_slice(&[0x01, 0x02, 0x03]);

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::MalformedKeyValue(
                "message parameter value length exceeds remaining buffer"
            ))
        );
    }

    #[test]
    fn truncated_length_varint_is_unexpected_eof() {
        // count=1, type=PARAM_AUTHORIZATION_TOKEN, その直後で Length varint が途中で切れている。
        // Length を読めない段階の終端は UnexpectedEof のままである。
        let buf = vec![0x01, 0x03, 0x80];

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::UnexpectedEof)
        );
    }

    #[test]
    fn truncated_track_namespace_prefix_value_is_unexpected_eof() {
        use shiguredo_moqt::message_parameter::PARAM_TRACK_NAMESPACE_PREFIX;

        // count=1, delta=PARAM_TRACK_NAMESPACE_PREFIX、Track Namespace のフィールド数 1、
        // フィールド長 5 に対して値が 1 バイトしかない。フィールド長 varint は読めるが
        // 値が途中で切れているため UnexpectedEof になる。
        let mut buf = vec![0x01];
        shiguredo_moqt::varint::encode(PARAM_TRACK_NAMESPACE_PREFIX, &mut buf);
        buf.extend_from_slice(&[0x01, 0x05, b'x']);

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::UnexpectedEof),
            "Track Namespace 値の途中終端は UnexpectedEof であること"
        );
    }

    #[test]
    fn fill_parameters_inner_length_prefixed_exceeding_is_key_value_formatting_error() {
        use shiguredo_moqt::message_parameter::{PARAM_FILL_PARAMETERS, PARAM_SUBGROUP_FILTER};
        use shiguredo_moqt::varint;

        // FILL_PARAMETERS の内側にも長さプレフィックス付きの値 (Range Filter) は載る。
        // 内側: Number of Parameters=1, delta=PARAM_SUBGROUP_FILTER、宣言長 10、データ 3 バイト。
        // 宣言長が残りバッファ全体を超えるため、内側の個数とは独立に
        // MALFORMED_KEY_VALUE になる (draft-ietf-moq-transport-23 §8.3
        // (Key-Value-Pair Structure))。
        let mut buf = Vec::new();
        varint::encode(1, &mut buf); // 外側の Number of Parameters
        varint::encode(PARAM_FILL_PARAMETERS, &mut buf);
        varint::encode(1, &mut buf); // 内側の Number of Parameters
        varint::encode(PARAM_SUBGROUP_FILTER, &mut buf);
        varint::encode(10, &mut buf); // 宣言長
        buf.extend_from_slice(&[0x01, 0x02, 0x03]);

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::MalformedKeyValue(
                "message parameter value length exceeds remaining buffer"
            )),
            "FILL_PARAMETERS 内側の Length 超過も MALFORMED_KEY_VALUE であること"
        );
    }

    #[test]
    fn non_auth_token_duplicate_rejected() {
        // AUTHORIZATION_TOKEN 以外の重複は引き続き PROTOCOL_VIOLATION
        // 手動構築: count=2, delta=0x02 (OBJECT_DELIVERY_TIMEOUT), value=100,
        //           delta=0x00 (重複), value=200
        let buf = vec![
            0x02, // count = 2
            0x02, // delta = 0x02 (DELIVERY_TIMEOUT)
            0x64, // value = 100
            0x00, // delta = 0 (同一型の繰り返し)
            0x40, // value = 200 の上位
            0xC8, // value = 200 の下位
        ];

        assert!(matches!(
            MessageParameters::decode(&buf),
            Err(MessageError::InvalidParameter)
        ));
    }

    #[test]
    fn location_filter_end_group_delta_overflow_is_delta_encoding_overflow() {
        // StartGroup + EndGroupDelta が 2^64 - 1 を超えたら DELTA_ENCODING_OVERFLOW
        // (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
        // Type 0x03 (Absolute Start, Group End) で [group=1, object=0, delta=u64::MAX] を
        // 与えると 1 + (2^64 - 1) がオーバーフローする。vi64 の u64::MAX は 9 バイト (0xFF x 9)。
        let buf = vec![
            0x01, // count = 1
            0x21, // delta = PARAM_LOCATION_FILTER
            0x03, // Location Filter Type = 0x03 (Absolute Start, Group End)
            0x01, // StartGroup = 1
            0x00, // StartObject = 0
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // EndGroupDelta = u64::MAX
        ];

        assert!(matches!(
            MessageParameters::decode(&buf),
            Err(MessageError::DeltaEncodingOverflow(_))
        ));
    }

    #[test]
    fn unknown_location_filter_type_is_protocol_violation() {
        // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter):
        // "If an endpoint receives any other Location Filter Type, it MUST close the session with
        // INVALID_PARAMETER." (draft-ietf-moq-transport-23 §9.19.9)
        let buf = vec![
            0x01, // count = 1
            0x21, // delta = PARAM_LOCATION_FILTER
            0x06, // Location Filter Type = 0x06 (未定義)
        ];

        assert!(matches!(
            MessageParameters::decode(&buf),
            Err(MessageError::InvalidParameter)
        ));
    }

    #[test]
    fn location_filter_missing_field_is_unexpected_eof() {
        // Type 0x01 (Relative Start) は StartGroup を必須とするため、
        // Type の直後でバッファが終わると UnexpectedEof になる
        let buf = vec![
            0x01, // count = 1
            0x21, // delta = PARAM_LOCATION_FILTER
            0x01, // Location Filter Type = 0x01 (Relative Start) のみで StartGroup が無い
        ];

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::UnexpectedEof)
        );
    }

    #[test]
    fn truncated_location_filter_inside_fill_parameters_is_unexpected_eof() {
        use shiguredo_moqt::message_parameter::PARAM_FILL_PARAMETERS;
        use shiguredo_moqt::varint;

        // FILL_PARAMETERS の内側の Location Filter も、必須フィールドが欠けていれば
        // 外側と同じく途中終端になる。
        // 内側: count=1, delta=PARAM_LOCATION_FILTER, Location Filter Type=0x01 (Relative Start)
        // のみで StartGroup が無い。
        let mut buf = Vec::new();
        varint::encode(1, &mut buf); // 外側の Number of Parameters
        varint::encode(PARAM_FILL_PARAMETERS, &mut buf);
        varint::encode(1, &mut buf); // 内側の Number of Parameters
        varint::encode(PARAM_LOCATION_FILTER, &mut buf);
        buf.push(0x01); // Location Filter Type のみ

        assert_eq!(
            MessageParameters::decode(&buf),
            Err(MessageError::UnexpectedEof),
            "FILL_PARAMETERS 内側の Location Filter の欠落も UnexpectedEof であること"
        );
    }

    #[test]
    fn encode_rejects_location_filter_end_group_delta_overflow() {
        // in-memory 構築した filter のオーバーフローも encode 側で拒否する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRangeWithEnd {
                start: Location {
                    group_id: 1,
                    object_id: 0,
                },
                end_group_delta: u64::MAX,
                end_object: 0,
            }),
        });
        let mut buf = Vec::new();

        assert!(matches!(
            params.encode(&mut buf),
            Err(MessageError::DeltaEncodingOverflow(_))
        ));
    }
}

/// 型ごとに許可する variant の厳密性を検証する。
///
/// 型ごとに値の形式が固定されている型 (0x03 / 0x21 / 0x23) で variant を取り違えて encode すると、
/// decode 側が別 variant へ解釈したり拒否したりしてラウンドトリップが壊れるため、
/// encode 側で variant を厳密に拒否することを固定する。
mod param_encoding_strictness {
    use super::*;
    use shiguredo_moqt::message_parameter::{
        AuthorizationToken, PARAM_AUTHORIZATION_TOKEN, PARAM_FILL_PARAMETERS,
    };

    fn use_value_token() -> AuthorizationToken {
        AuthorizationToken::UseValue {
            token_type: 0,
            token_value: b"token".to_vec(),
        }
    }

    #[test]
    fn auth_token_type_rejects_length_prefixed() {
        // 0x03 に生の LengthPrefixed を encode することはできない
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::LengthPrefixed(vec![0x03, 0x00]),
        });
        let mut buf = Vec::new();

        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "AUTHORIZATION_TOKEN に LengthPrefixed は許可されないこと"
        );
    }

    #[test]
    fn auth_token_type_accepts_authorization_token() {
        // 0x03 は AuthorizationToken variant のみを受け付け、ラウンドトリップする
        let token = use_value_token();
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(token.clone()),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("AuthorizationToken variant の encode は成功する");

        let (decoded, consumed) = MessageParameters::decode(&buf)
            .expect("encode した AUTHORIZATION_TOKEN は decode できる");
        assert_eq!(consumed, buf.len());
        assert_eq!(decoded.authorization_tokens(), vec![&token]);
    }

    #[test]
    fn location_filter_type_rejects_authorization_token_variant() {
        // 0x21 に AuthorizationToken variant を encode することはできない
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::AuthorizationToken(use_value_token()),
        });
        let mut buf = Vec::new();

        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "LOCATION_FILTER に AuthorizationToken は許可されないこと"
        );
    }

    #[test]
    fn location_filter_type_rejects_length_prefixed() {
        // 0x21 に生の LengthPrefixed を encode することはできない
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00]),
        });
        let mut buf = Vec::new();

        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "LOCATION_FILTER に LengthPrefixed は許可されないこと"
        );
    }

    #[test]
    fn location_filter_type_accepts_location_filter() {
        // 0x21 は LocationFilter variant のみを受け付け、ラウンドトリップする
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("LOCATION_FILTER の LocationFilter encode は成功する");
        let (decoded, _) =
            MessageParameters::decode(&buf).expect("encode した LOCATION_FILTER は decode できる");
        assert_eq!(
            decoded.location_filter_typed(),
            Ok(Some(LocationFilter::NextObject))
        );
    }

    #[test]
    fn fill_parameters_type_rejects_length_prefixed() {
        // 0x23 に生の LengthPrefixed を encode することはできない
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::LengthPrefixed(Vec::new()),
        });
        let mut buf = Vec::new();

        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "FILL_PARAMETERS に LengthPrefixed は許可されないこと"
        );
    }

    #[test]
    fn fill_parameters_type_accepts_fill_parameters() {
        // 0x23 は FillParameters variant のみを受け付ける
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::FillParameters(MessageParameters::new()),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("FILL_PARAMETERS variant の encode は成功する");
        let (decoded, _) =
            MessageParameters::decode(&buf).expect("encode した FILL_PARAMETERS は decode できる");
        assert_eq!(decoded.fill_parameters(), Some(&MessageParameters::new()));
    }
}

/// AUTHORIZATION_TOKEN の (Token Type, Token Value) 一意性検証を検証する。
///
/// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression):
/// alias 解決後の (Token Type, Token Value) の組み合わせは一意でなければならない。
/// encode は自側で重複を組み立てた時点で拒否する。decode は重複を検出せず (メッセージ単位の
/// reject は Request ID を得たセッション層が行う)、
/// `MessageParameters::validate_auth_token_uniqueness` で検証する。
/// 重複の有無に対する主な被覆は `pbt/tests/prop_message_parameter.rs` の PBT が担う。
/// ここでは alias 解決を要する Token が検証対象外である境界と、encode → decode の
/// 往復 (PBT は手組みバイト列を decode するため往復は固定しない) を固定する。
mod auth_token_uniqueness {
    use super::*;
    use shiguredo_moqt::message_parameter::{AuthorizationToken, PARAM_AUTHORIZATION_TOKEN};

    fn use_value_token(token_value: &[u8]) -> AuthorizationToken {
        AuthorizationToken::UseValue {
            token_type: 0,
            token_value: token_value.to_vec(),
        }
    }

    #[test]
    fn encode_rejects_duplicate_token_type_value() {
        let token = use_value_token(b"x");
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(token.clone()),
        });
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(token),
        });
        let mut buf = Vec::new();

        assert!(
            matches!(
                params.encode(&mut buf),
                Err(MessageError::MalformedAuthToken(_))
            ),
            "同一 (Token Type, Token Value) の encode は MALFORMED_AUTH_TOKEN になること"
        );
    }

    #[test]
    fn encode_accepts_distinct_token_values() {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(use_value_token(b"x")),
        });
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(use_value_token(b"y")),
        });
        let mut buf = Vec::new();

        params
            .encode(&mut buf)
            .expect("(Token Type, Token Value) が異なれば encode できる");
        let (decoded, _) = MessageParameters::decode(&buf)
            .expect("(Token Type, Token Value) が異なれば decode できる");
        assert_eq!(decoded.authorization_tokens().len(), 2);
    }

    #[test]
    fn validate_auth_token_uniqueness_ignores_use_alias() {
        // codec 層の本検証は alias 解決を要する Token を検証対象外としている。§8.9 が定める
        // 「alias 解決後の一意性」のうち USE_ALIAS を含む重複 (同一 alias の繰り返しや、
        // 同一メッセージ内の REGISTER とそれを参照する USE_ALIAS の組み合わせ) は、peer の
        // token cache を持つセッション層の `Session::validate_peer_message_auth_token_uniqueness`
        // が検証する。本テストは codec 層の境界を固定する。
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(AuthorizationToken::UseAlias {
                alias: 1,
            }),
        });
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(AuthorizationToken::UseAlias {
                alias: 1,
            }),
        });

        params
            .validate_auth_token_uniqueness()
            .expect("USE_ALIAS は現状の一意性検証の対象外であること");
    }
}

mod accessors {
    use super::*;

    #[test]
    fn missing_returns_none() {
        let params = MessageParameters::new();
        assert_eq!(params.object_delivery_timeout(), None);
        assert_eq!(params.authorization_tokens().len(), 0);
        assert!(!params.has_expires());
        assert_eq!(params.expires(), None);
        assert_eq!(params.largest_object(), None);
        assert_eq!(params.paused(), None);
        assert_eq!(params.subscriber_priority(), None);
        assert_eq!(params.location_filter_typed(), Ok(None));
        assert_eq!(params.group_order(), None);
        assert_eq!(params.new_group_request(), None);
        assert_eq!(params.fill_timeout(), None);
        assert_eq!(params.subscribe_tracks_id(), None);
    }

    /// FILL_TIMEOUT (type 0x0A) のアクセサ
    ///
    /// draft-ietf-moq-transport-23 §9.19.5 (FILL TIMEOUT Parameter)
    #[test]
    fn fill_timeout_accessor() {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_FILL_TIMEOUT,
            value: MessageParameterValue::VarInt(1500),
        });
        assert_eq!(params.fill_timeout(), Some(1500));
    }

    /// FILL_TIMEOUT は SUBSCRIBE では拒否される (FETCH のみ許可)
    ///
    /// draft-ietf-moq-transport-23 §9.19.5 / §9.19.1 (Parameter Scope)
    /// FETCH 側の正常系は PBT の FETCH_PARAMS ラウンドトリップで担保する。
    #[test]
    fn fill_timeout_rejected_on_subscribe() {
        use shiguredo_moqt::{
            message::ControlMessage, message::Subscribe, message::common::TrackNamespace,
        };

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_FILL_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        let subscribe = ControlMessage::Subscribe(Subscribe {
            request_id: 1,
            track_namespace: TrackNamespace::new(vec![b"ns".to_vec()])
                .expect("正当な namespace である"),
            track_name: b"track".to_vec(),
            parameters: params,
        });
        assert!(
            matches!(
                subscribe.encode(DEFAULT_MAX_CONTROL_MESSAGE_SIZE),
                Err(MessageError::InvalidParameter)
            ),
            "FILL_TIMEOUT は SUBSCRIBE で拒否される"
        );
    }

    #[test]
    fn expires_zero_means_no_expiration() {
        // EXPIRES=0 は「期限なし」と扱い、expires() は None を返す。
        // draft-ietf-moq-transport-23 §9.19.16
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(0),
        });
        assert!(params.has_expires());
        assert_eq!(params.expires(), None);
    }

    #[test]
    fn expires_non_zero_returns_some() {
        // EXPIRES=n (n > 0) は有効な期限値として Some(n) を返す。
        // draft-ietf-moq-transport-23 §9.19.16
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(300),
        });
        assert!(params.has_expires());
        assert_eq!(params.expires(), Some(300));
    }

    #[test]
    fn typed_location_filter_accessor() {
        let filter = LocationFilter::AbsoluteStart {
            start: Location {
                group_id: 9,
                object_id: 4,
            },
        };
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(filter),
        });

        assert_eq!(params.location_filter_typed(), Ok(Some(filter)));
    }

    /// Location Filter Type 0x00 (None) は typed では None になる
    #[test]
    fn typed_location_filter_no_filter_is_none() {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
        });

        assert_eq!(params.location_filter_typed(), Ok(None));
    }

    /// INCLUDE_PROPERTIES (type 0x35) のアクセサと round-trip
    ///
    /// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
    /// 0 (送らない) / 1 (送る)。不在時は default 1 として扱う。
    #[test]
    fn include_properties_accessor_and_round_trip() {
        for value in [0u8, 1u8] {
            let mut params = MessageParameters::new();
            params.push(MessageParameter {
                param_type: PARAM_INCLUDE_PROPERTIES,
                value: MessageParameterValue::Uint8(value),
            });
            assert_eq!(params.include_properties(), Some(value));
            let mut buf = Vec::new();
            params
                .encode(&mut buf)
                .expect("正当なテスト入力の encode は成功する");
            let (decoded, _) =
                MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
            assert_eq!(decoded.include_properties(), Some(value));
        }
        assert_eq!(MessageParameters::new().include_properties(), None);
    }

    /// INCLUDE_PROPERTIES の範囲外値 (2+) は encode/decode 両経路で拒否される
    ///
    /// draft-ietf-moq-transport-23 §9.19.22 (INCLUDE_PROPERTIES Parameter):
    /// 範囲外受信時は MUST close the session with INVALID_PARAMETER。
    #[test]
    fn include_properties_out_of_range_rejected() {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_INCLUDE_PROPERTIES,
            value: MessageParameterValue::Uint8(2),
        });
        let mut buf = Vec::new();
        assert!(
            params.encode(&mut buf).is_err(),
            "範囲外値の encode は失敗する"
        );
        // decode 経路: count=1, delta=0x35, 値=0x02 を手動構築する
        let raw = vec![0x01, 0x35, 0x02];
        assert!(
            matches!(
                MessageParameters::decode(&raw),
                Err(MessageError::InvalidParameter)
            ),
            "範囲外値の decode は INVALID_PARAMETER になる"
        );
    }

    /// SUBSCRIBE_TRACKS_ID (type 0x36) のアクセサ、golden バイト列、round-trip
    ///
    /// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter):
    /// 値は varint であり、SUBSCRIBE_TRACKS の結果として送る PUBLISH にだけ出現する。
    /// 300 は 2 バイト varint (`0x81 0x2C`) になるため、uint8 との取り違えも検出できる。
    #[test]
    fn subscribe_tracks_id_accessor_and_golden_bytes() {
        use shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID;

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(300),
        });
        // count=1, delta=0x36, 値=300 (2 バイト varint)
        let golden = vec![0x01, 0x36, 0x81, 0x2C];
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        assert_eq!(buf, golden, "SUBSCRIBE_TRACKS_ID の golden バイト列");
        let (decoded, consumed) =
            MessageParameters::decode(&golden).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            consumed,
            golden.len(),
            "golden バイト列をすべて消費すること"
        );
        assert_eq!(
            decoded, params,
            "decode 結果が encode 前のパラメータと一致すること"
        );
        assert_eq!(
            decoded.subscribe_tracks_id(),
            Some(300),
            "varint の値がそのまま読めること"
        );
        // 値 0 でもパラメータの存在を保持し、不在 (None) と区別できること
        let mut zero = MessageParameters::new();
        zero.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(0),
        });
        assert_eq!(zero.subscribe_tracks_id(), Some(0));
        assert_eq!(MessageParameters::new().subscribe_tracks_id(), None);
    }

    /// SUBSCRIBE_TRACKS_ID は varint 専用であり、uint8 の値は encode で拒否される
    ///
    /// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter) は
    /// 値のエンコーディングを varint と定める。型と値の不一致を許すと、encode は通るのに
    /// decode が別の値として解釈するラウンドトリップ不整合が生じる。
    #[test]
    fn subscribe_tracks_id_rejects_uint8_value() {
        use shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID;

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::Uint8(1),
        });
        let mut buf = Vec::new();
        assert!(
            matches!(params.encode(&mut buf), Err(MessageError::InvalidParameter)),
            "uint8 の値は PUBLISH の型定義と一致しないため拒否されること"
        );
    }

    #[test]
    fn empty_authorization_token_is_error() {
        // 空の AUTHORIZATION_TOKEN は Token 構造としてデコードできないため
        // MALFORMED_AUTH_TOKEN になる (draft-ietf-moq-transport-23 §8.9)
        // 手動でバイト列を構築する: count=1, delta=0x03, length=0
        let buf = vec![0x01, 0x03, 0x00];
        assert!(matches!(
            MessageParameters::decode(&buf),
            Err(MessageError::MalformedAuthToken(_))
        ));
    }
}

/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters): `location_filter_update` の 3 状態。
mod location_filter_update {
    use super::*;
    use shiguredo_moqt::message_parameter::LocationFilterUpdate;

    #[test]
    fn absent_is_unchanged() {
        // パラメータ省略時は値 unchanged になる
        assert_eq!(
            MessageParameters::new().location_filter_update(),
            Ok(LocationFilterUpdate::Unchanged)
        );
    }

    #[test]
    fn no_filter_is_removed() {
        // Location Filter Type 0x00 (None) は no filter であり、
        // REQUEST_UPDATE ではフィルタ削除になる
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
        });

        assert_eq!(
            params.location_filter_update(),
            Ok(LocationFilterUpdate::Removed)
        );
    }

    #[test]
    fn present_is_set() {
        // 正当な filter 値は typed filter として返る
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
        });

        assert_eq!(
            params.location_filter_update(),
            Ok(LocationFilterUpdate::Set(LocationFilter::NextObject))
        );
    }

    #[test]
    fn non_location_filter_value_is_err() {
        // 公開 API による in-memory 構築でのみ起こりうる型不一致を拒否する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00]),
        });

        assert!(matches!(
            params.location_filter_update(),
            Err(MessageError::InvalidParameter)
        ));
    }

    #[test]
    fn overflow_is_err() {
        // StartGroup + EndGroupDelta が 2^64 - 1 を超える値は拒否する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteRange {
                start: Location {
                    group_id: 1,
                    object_id: 0,
                },
                end_group_delta: u64::MAX,
            }),
        });

        assert!(matches!(
            params.location_filter_update(),
            Err(MessageError::DeltaEncodingOverflow(_))
        ));
    }

    #[test]
    fn no_filter_survives_encode_decode_round_trip() {
        // Location Filter Type 0x00 の削除指示が wire 往復で保たれること
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NoFilter),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        let (decoded, _) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(
            decoded.location_filter_update(),
            Ok(LocationFilterUpdate::Removed)
        );
    }
}

/// draft-ietf-moq-transport-23 §3.3.1 (Location Filters) / §9.19.9 (LOCATION FILTER Parameter):
/// LocationFilter の符号化 (golden バイト列とエラー分類) と実効 Start / End Location の導出。
mod location_filter_derivation {
    use super::*;
    use shiguredo_moqt::message_parameter::LocationFilterContext;

    fn loc(group_id: u64, object_id: u64) -> Location {
        Location {
            group_id,
            object_id,
        }
    }

    // RelativeGroup / NextObject の通常導出 (group/object の関係) は
    // pbt/tests/prop_message_parameter.rs の property で網羅する。ここでは PBT が生成しない
    // 境界・特異値 (未配信 None、クランプ、オーバーフロー、open-ended / Fetch 終端、
    // Type 0x02 と Type 0x05 の区別) を検証する。

    #[test]
    fn undelivered_falls_back_to_zero() {
        // 未配信 (largest = None) の相対フィルタはどちらも {0, 0}
        assert_eq!(
            LocationFilter::RelativeGroup { start_group: 3 }.effective_start_location(None),
            Some(loc(0, 0))
        );
        assert_eq!(
            LocationFilter::NextObject.effective_start_location(None),
            Some(loc(0, 0))
        );
    }

    #[test]
    fn relative_group_examples() {
        // StartGroup = 0 で Next Group、1 で現 Group、2 で 1 つ前の Group から始める
        let largest = loc(10, 7);
        assert_eq!(
            LocationFilter::RelativeGroup { start_group: 0 }
                .effective_start_location(Some(&largest)),
            Some(loc(11, 0))
        );
        assert_eq!(
            LocationFilter::RelativeGroup { start_group: 1 }
                .effective_start_location(Some(&largest)),
            Some(loc(10, 0))
        );
        assert_eq!(
            LocationFilter::RelativeGroup { start_group: 2 }
                .effective_start_location(Some(&largest)),
            Some(loc(9, 0))
        );
    }

    #[test]
    fn relative_group_clamps_negative_to_zero() {
        // 相対計算が 0 未満になる場合は 0 にクランプする
        let largest = loc(1, 7);
        assert_eq!(
            LocationFilter::RelativeGroup { start_group: 5 }
                .effective_start_location(Some(&largest)),
            Some(loc(0, 0))
        );
    }

    #[test]
    fn relative_group_clamps_overflow_to_max() {
        // Largest Group が u64::MAX でも panic せず u64::MAX にクランプする
        let largest = loc(u64::MAX, 7);
        assert_eq!(
            LocationFilter::RelativeGroup { start_group: 0 }
                .effective_start_location(Some(&largest)),
            Some(loc(u64::MAX, 0))
        );
    }

    #[test]
    fn next_object_overflow_saturates_to_largest() {
        // object = u64::MAX は正当な vi64 値だが object + 1 がオーバーフローするため
        // Largest 自体に飽和する (下限なしの全通しにはしない)
        let filter = LocationFilter::NextObject;
        let largest = loc(5, u64::MAX);
        assert_eq!(
            filter.effective_start_location(Some(&largest)),
            Some(loc(5, u64::MAX))
        );
    }

    #[test]
    fn absolute_start_zero_is_distinct_from_next_object() {
        // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter) は
        // Type 0x02 (Absolute Start) と Type 0x05 (Next Object) を別の符号化として
        // 定義するため、AbsoluteStart {0, 0} は NextObject に正規化されない
        let filter = LocationFilter::AbsoluteStart { start: loc(0, 0) };
        let bytes = filter.encode_to_bytes();
        assert_eq!(
            LocationFilter::decode(&bytes),
            Ok(LocationFilter::AbsoluteStart { start: loc(0, 0) })
        );
        assert_eq!(
            LocationFilter::NextObject.encode_to_bytes(),
            vec![0x05],
            "Next Object は Type 0x05 単独で符号化される"
        );
        assert_eq!(
            filter.encode_to_bytes(),
            vec![0x02, 0x00, 0x00],
            "Absolute Start {{0, 0}} は Type 0x02 で符号化される"
        );
    }

    #[test]
    fn location_filter_type_bytes_are_fixed() {
        // Type 0x00 / 0x05 はフィールドを持たず、Type 0x01〜0x04 は Type が定める数の
        // vi64 フィールドを持つ (draft-ietf-moq-transport-23 §9.19.9)
        //
        // 6 形式すべてについて golden バイト列との encode / decode 双方向の一致を固定する。
        // encode 側だけでは Type 0x01 の decode が StartGroup を読むことや消費バイト数を
        // 検証できないため、decode 側も同じ表で突き合わせる。
        let cases: [(Vec<u8>, LocationFilter); 6] = [
            (vec![0x00], LocationFilter::NoFilter),
            (
                vec![0x01, 0x02],
                LocationFilter::RelativeGroup { start_group: 2 },
            ),
            (
                vec![0x02, 0x03, 0x04],
                LocationFilter::AbsoluteStart { start: loc(3, 4) },
            ),
            (
                vec![0x03, 0x03, 0x04, 0x05],
                LocationFilter::AbsoluteRange {
                    start: loc(3, 4),
                    end_group_delta: 5,
                },
            ),
            (
                vec![0x04, 0x03, 0x04, 0x05, 0x06],
                LocationFilter::AbsoluteRangeWithEnd {
                    start: loc(3, 4),
                    end_group_delta: 5,
                    end_object: 6,
                },
            ),
            (vec![0x05], LocationFilter::NextObject),
        ];
        for (bytes, filter) in cases {
            assert_eq!(
                filter.encode_to_bytes(),
                bytes,
                "golden バイト列 {bytes:?} への encode"
            );
            assert_eq!(
                LocationFilter::decode(&bytes),
                Ok(filter),
                "golden バイト列 {bytes:?} からの decode"
            );
        }
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        // 単体のバイト列を渡す decode は Location Filter 1 つ分の消費を要求する
        let bytes = vec![0x00, 0x01];
        assert!(matches!(
            LocationFilter::decode(&bytes),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn decode_rejects_unknown_location_filter_type() {
        // Type 0x06 以上は INVALID_PARAMETER
        // (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
        assert!(matches!(
            LocationFilter::decode(&[0x06]),
            Err(MessageError::InvalidParameter)
        ));
    }

    #[test]
    fn decode_missing_field_is_unexpected_eof() {
        // Type 0x04 は 4 フィールドを要求するため、途中で切れた入力は UnexpectedEof
        assert_eq!(
            LocationFilter::decode(&[0x04, 0x01, 0x02]),
            Err(MessageError::UnexpectedEof)
        );
    }

    #[test]
    fn no_filter_covers_whole_track() {
        // Location Filter Type 0x00 (None) はフィルタなしであり、track 全体を通す
        let largest = loc(5, 9);
        assert_eq!(
            LocationFilter::NoFilter.effective_start_location(Some(&largest)),
            Some(loc(0, 0))
        );
        assert_eq!(
            LocationFilter::NoFilter.effective_start_location(None),
            Some(loc(0, 0))
        );
        assert_eq!(
            LocationFilter::NoFilter
                .effective_end_location(Some(&largest), LocationFilterContext::Subscription),
            None
        );
        assert_eq!(
            LocationFilter::NoFilter
                .effective_end_location(Some(&largest), LocationFilterContext::Fetch),
            Some(largest)
        );
        assert_eq!(
            LocationFilter::NoFilter.effective_end_location(None, LocationFilterContext::Fetch),
            None
        );
    }

    #[test]
    fn end_group_delta_boundary_at_max_is_valid() {
        // StartGroup + EndGroupDelta == 2^64 - 1 は仕様上正当であり、拒否条件が
        // 「2^64 - 1 を超える」から「2^64 - 1 以上」へ退行していないことを固定する
        // (draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter))
        let filter = LocationFilter::AbsoluteRange {
            start: loc(1, 0),
            end_group_delta: u64::MAX - 1,
        };
        let bytes = filter.encode_to_bytes();
        assert_eq!(LocationFilter::decode(&bytes), Ok(filter));

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(filter),
        });
        let mut buf = Vec::new();
        params.encode(&mut buf).expect("境界値の encode は成功する");
        let (decoded, _) = MessageParameters::decode(&buf).expect("境界値の decode は成功する");
        assert_eq!(decoded.location_filter_typed(), Ok(Some(filter)));
    }

    #[test]
    fn open_ended_filters_have_no_end_in_subscription() {
        // End フィールド省略時は subscription open-ended のため End なし
        let largest = loc(5, 9);
        for filter in [
            LocationFilter::RelativeGroup { start_group: 1 },
            LocationFilter::NextObject,
            LocationFilter::AbsoluteStart { start: loc(2, 3) },
        ] {
            assert_eq!(
                filter.effective_end_location(Some(&largest), LocationFilterContext::Subscription),
                None
            );
        }
    }

    #[test]
    fn open_ended_filters_end_at_largest_in_fetch() {
        // End フィールド省略時は Fetch の End = Largest Object になる
        let largest = loc(5, 9);
        for filter in [
            LocationFilter::RelativeGroup { start_group: 1 },
            LocationFilter::NextObject,
            LocationFilter::AbsoluteStart { start: loc(2, 3) },
        ] {
            assert_eq!(
                filter.effective_end_location(Some(&largest), LocationFilterContext::Fetch),
                Some(largest)
            );
        }
        // 未配信の Fetch は終端未定のため None
        assert_eq!(
            LocationFilter::NextObject.effective_end_location(None, LocationFilterContext::Fetch),
            None
        );
    }

    #[test]
    fn absolute_range_end_covers_whole_end_group() {
        // EndObject 省略時は End Group の全 Object を含む
        let filter = LocationFilter::AbsoluteRange {
            start: loc(2, 8),
            end_group_delta: 1,
        };
        assert_eq!(
            filter.effective_end_location(None, LocationFilterContext::Subscription),
            Some(loc(3, u64::MAX))
        );
    }

    #[test]
    fn absolute_range_with_end_location() {
        // 4 フィールドは {StartGroup + EndGroupDelta, EndObject} が End になる
        let filter = LocationFilter::AbsoluteRangeWithEnd {
            start: loc(2, 8),
            end_group_delta: 1,
            end_object: 4,
        };
        assert_eq!(
            filter.effective_end_location(None, LocationFilterContext::Subscription),
            Some(loc(3, 4))
        );
    }

    #[test]
    fn end_location_saturates_on_overflow() {
        // decode を経ない in-memory 構築で start.group + delta がオーバーフローしても panic せず
        // u64::MAX に飽和する
        let filter = LocationFilter::AbsoluteRange {
            start: loc(u64::MAX, 0),
            end_group_delta: 1,
        };
        assert_eq!(
            filter.effective_end_location(None, LocationFilterContext::Subscription),
            Some(loc(u64::MAX, u64::MAX))
        );
    }

    #[test]
    fn is_relative_matches_the_relative_filter_forms() {
        // draft-ietf-moq-transport-23 §9.19.9 (LOCATION FILTER Parameter) Table 6:
        // Largest Object を基準に開始位置が定まるのは Type 0x01 (Relative Start) と
        // Type 0x05 (Next Object) だけであり、残りの形式は絶対値で範囲が定まる
        let largest = loc(7, 3);
        let cases: [(LocationFilter, bool); 6] = [
            (LocationFilter::NoFilter, false),
            (LocationFilter::RelativeGroup { start_group: 2 }, true),
            (LocationFilter::AbsoluteStart { start: loc(2, 3) }, false),
            (
                LocationFilter::AbsoluteRange {
                    start: loc(2, 3),
                    end_group_delta: 1,
                },
                false,
            ),
            (
                LocationFilter::AbsoluteRangeWithEnd {
                    start: loc(2, 3),
                    end_group_delta: 1,
                    end_object: 4,
                },
                false,
            ),
            (LocationFilter::NextObject, true),
        ];
        for (filter, relative) in cases {
            assert_eq!(
                filter.is_relative(),
                relative,
                "{filter:?} の相対判定が形式と一致すること"
            );
            // 絶対値で範囲が定まる形式は Largest Object を変えても開始位置が変わらない
            if !relative {
                assert_eq!(
                    filter.effective_start_location(None),
                    filter.effective_start_location(Some(&largest)),
                    "{filter:?} の開始位置は Largest Object に依存しないこと"
                );
            }
        }
    }
}

mod kvp_value_length_limit {
    use super::*;

    /// 65536 バイトの LengthPrefixed 値はエンコード時に拒否される
    #[test]
    fn length_prefixed_65536_bytes_encode_error() {
        use shiguredo_moqt::message_parameter::PARAM_SUBGROUP_FILTER;
        // 0x21 は Length を持たない Location Filter 符号化であり値長検証の対象外のため、
        // 値長検証だけを固定できる型を使う
        let param = MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x01; 65536]),
        };
        let mut params = MessageParameters::new();
        params.push(param);
        let mut buf = Vec::new();
        assert!(
            matches!(
                params.encode(&mut buf),
                Err(MessageError::FieldLengthExceeded(_))
            ),
            "65536 バイトの LengthPrefixed 値は ProtocolViolation で拒否される"
        );
    }

    /// デコード側で 65536 バイト長の LengthPrefixed 値は ProtocolViolation
    #[test]
    fn decode_length_prefixed_65536_bytes_error() {
        use shiguredo_moqt::message_parameter::PARAM_SUBGROUP_FILTER;
        use shiguredo_moqt::varint;
        // カウント=1, delta_key=PARAM_SUBGROUP_FILTER, length=65536
        let mut buf = Vec::new();
        varint::encode(1, &mut buf); // count=1
        varint::encode(PARAM_SUBGROUP_FILTER, &mut buf); // delta_key
        varint::encode(65536, &mut buf); // length=65536 (over limit)
        buf.push(0); // dummy data byte
        let err = MessageParameters::decode(&buf).unwrap_err();
        assert!(
            matches!(err, MessageError::FieldLengthExceeded(_)),
            "ProtocolViolation を期待したが {err:?} が返った"
        );
    }

    /// 65535 バイトの AuthorizationToken 値はエンコードでき、65536 バイトは拒否される
    #[test]
    fn authorization_token_length_boundary() {
        use shiguredo_moqt::message_parameter::{AuthorizationToken, PARAM_AUTHORIZATION_TOKEN};
        // REGISTER の値は alias type (1 バイト) + alias (値 0 の 1 バイト varint)
        // + token_type (値 0 の 1 バイト varint) + Token Value。
        // KVP 値長 = 3 + token_value_len となり、65532 + 3 = 65535 (上限) /
        // 65533 + 3 = 65536 (超過) が境界になる。
        for (token_value_len, expected_ok) in [(65532usize, true), (65533usize, false)] {
            let token = AuthorizationToken::Register {
                alias: 0,
                token_type: 0,
                token_value: vec![0x01; token_value_len],
            };
            let param = MessageParameter {
                param_type: PARAM_AUTHORIZATION_TOKEN,
                value: MessageParameterValue::AuthorizationToken(token.clone()),
            };
            let mut params = MessageParameters::new();
            params.push(param);
            let mut buf = Vec::new();
            let result = params.encode(&mut buf);
            if expected_ok {
                result.expect("65535 バイトの AuthorizationToken 値はエンコードできる");
                let (decoded, consumed) =
                    MessageParameters::decode(&buf).expect("エンコード結果を decode できる");
                assert_eq!(consumed, buf.len());
                assert_eq!(decoded.authorization_tokens(), vec![&token]);
            } else {
                assert!(
                    matches!(result, Err(MessageError::FieldLengthExceeded(_))),
                    "65536 バイトの AuthorizationToken 値は ProtocolViolation で拒否される"
                );
            }
        }
    }
}

/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): REQUEST_UPDATE での Range Filter マージ
///
/// "In REQUEST_UPDATE, Length of 0 removes the filter; non-zero replaces it entirely."
/// "If a filter parameter is omitted from REQUEST_UPDATE, it is unchanged."
///
/// 「filter parameter 全体の置換」なので、型単位で全インスタンスを削除してから追加する。
mod merge_from_range_filter {
    use super::*;

    /// SUBGROUP_FILTER パラメータを構築する (空バイト列を渡せば Length=0 の削除指示になる)
    fn subgroup_filter(bytes: Vec<u8>) -> MessageParameter {
        MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        }
    }

    /// 指定した型のパラメータが 1 つも残っていないことを確認する
    ///
    /// `range_filters()` は `LengthPrefixed` 以外の値を読み飛ばすため、
    /// 削除の確認には param_type の残存を直接見る。
    fn assert_no_param_of_type(params: &MessageParameters, param_type: u64) {
        assert!(
            params.as_slice().iter().all(|p| p.param_type != param_type),
            "型 {param_type:#x} のパラメータが残存していてはいけない"
        );
    }

    /// Length=0 が既存の全インスタンスを削除すること
    #[test]
    fn length_zero_removes_all_instances() {
        let mut base = MessageParameters::new();
        base.push(subgroup_filter(vec![0x00, 0x01]));
        base.push(subgroup_filter(vec![0x01, 0x02]));

        let mut update = MessageParameters::new();
        update.push(subgroup_filter(Vec::new()));
        base.merge_from(&update);

        assert_no_param_of_type(&base, PARAM_SUBGROUP_FILTER);
        assert_eq!(
            base.count_range_filters(),
            0,
            "削除後は Range が 1 つも残らないこと"
        );
    }

    /// Range Filter が省略された場合は既存値が維持されること
    ///
    /// `other` に Range Filter 型が 1 つも無いため削除パスが no-op になる唯一の経路。
    #[test]
    fn omitted_filter_preserves_existing_value() {
        let mut base = MessageParameters::new();
        base.push(subgroup_filter(vec![0x00, 0x05, 0x0A]));

        let mut update = MessageParameters::new();
        update.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(300),
        });

        base.merge_from(&update);

        let expected: Vec<&[u8]> = vec![&[0x00, 0x05, 0x0A]];
        assert_eq!(
            base.range_filters(PARAM_SUBGROUP_FILTER),
            expected,
            "省略時に SUBGROUP_FILTER が維持されなければならない"
        );
    }

    /// 削除後に再度 non-zero で設定し直せること (REQUEST_UPDATE を 2 回に分けた場合)
    #[test]
    fn re_set_after_deletion() {
        let mut base = MessageParameters::new();
        base.push(subgroup_filter(vec![0x00, 0x01]));

        let mut delete_update = MessageParameters::new();
        delete_update.push(subgroup_filter(Vec::new()));
        base.merge_from(&delete_update);
        assert_no_param_of_type(&base, PARAM_SUBGROUP_FILTER);

        let mut set_update = MessageParameters::new();
        set_update.push(subgroup_filter(vec![0x01, 0x03, 0x07]));
        base.merge_from(&set_update);

        let expected: Vec<&[u8]> = vec![&[0x01, 0x03, 0x07]];
        assert_eq!(
            base.range_filters(PARAM_SUBGROUP_FILTER),
            expected,
            "削除後に再設定した値が反映されなければならない"
        );
    }

    /// 非ゼロ置換が既存の全インスタンスを削除してから update の全インスタンスを追加すること
    ///
    /// 削除パスと追加パスの分離が壊れた場合の回帰を検出する
    /// (分離の根拠は `MessageParameters::merge_from` のコメント参照)。
    #[test]
    fn non_zero_replaces_all_instances() {
        let mut base = MessageParameters::new();
        base.push(subgroup_filter(vec![0x00, 0x01]));
        base.push(subgroup_filter(vec![0x01, 0x02]));

        let mut update = MessageParameters::new();
        update.push(subgroup_filter(vec![0x05, 0x03]));
        update.push(subgroup_filter(vec![0x06, 0x04]));
        base.merge_from(&update);

        let expected: Vec<&[u8]> = vec![&[0x05, 0x03], &[0x06, 0x04]];
        assert_eq!(
            base.range_filters(PARAM_SUBGROUP_FILTER),
            expected,
            "既存 2 件が削除され update の 2 件がそのまま残らなければならない"
        );
    }

    /// 同一 REQUEST_UPDATE 内に Length=0 と非ゼロが混在したら順序によらず非ゼロが優先されること
    ///
    /// 削除を先にまとめて済ませるため `other` 内の並び順に依存しない。単一パス実装では
    /// 非ゼロが先に来た場合に後続の Length=0 がそれを消してしまう。
    #[test]
    fn non_zero_takes_precedence_over_length_zero() {
        for zero_first in [true, false] {
            let mut base = MessageParameters::new();
            base.push(subgroup_filter(vec![0x00, 0x01]));

            let mut update = MessageParameters::new();
            if zero_first {
                update.push(subgroup_filter(Vec::new()));
                update.push(subgroup_filter(vec![0x09, 0x02]));
            } else {
                update.push(subgroup_filter(vec![0x09, 0x02]));
                update.push(subgroup_filter(Vec::new()));
            }
            base.merge_from(&update);

            let expected: Vec<&[u8]> = vec![&[0x09, 0x02]];
            assert_eq!(
                base.range_filters(PARAM_SUBGROUP_FILTER),
                expected,
                "Length=0 が先か後か (zero_first={zero_first}) によらず非ゼロが残らなければならない"
            );
        }
    }

    /// Range Filter 型の値が `LengthPrefixed` 以外でも型単位の置換対象になること
    ///
    /// この状態は公開 API による in-memory 構築でのみ作れる (decode は 0x25-0x29 を必ず
    /// `LengthPrefixed` にする)。`merge_from` の doc が規定した挙動を固定する。
    #[test]
    fn non_length_prefixed_range_filter_still_replaces_type() {
        let mut base = MessageParameters::new();
        base.push(subgroup_filter(vec![0x00, 0x01]));

        let mut update = MessageParameters::new();
        update.push(MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::VarInt(5),
        });
        base.merge_from(&update);

        // 既存インスタンスは型単位で消え、不正な値だけが残る
        assert!(
            base.range_filters(PARAM_SUBGROUP_FILTER).is_empty(),
            "LengthPrefixed 以外は range_filters() から読み飛ばされる"
        );
        assert_eq!(
            base.as_slice()
                .iter()
                .filter(|p| p.param_type == PARAM_SUBGROUP_FILTER)
                .count(),
            1,
            "型単位の置換で update の値だけが残らなければならない"
        );

        // 残った不正な値は encode と validate の双方で検出される
        let mut buf = Vec::new();
        assert_eq!(
            base.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "型と値形式の不一致は encode で検出されなければならない"
        );
        assert!(
            matches!(
                base.validate_range_filters(),
                Err(MessageError::InvalidParameter)
            ),
            "型と値形式の不一致は validate_range_filters でも検出されなければならない"
        );
    }

    /// update に含まれない Range Filter 型は変更されないこと
    #[test]
    fn other_range_filter_types_are_untouched() {
        let mut base = MessageParameters::new();
        base.push(subgroup_filter(vec![0x00, 0x01]));
        base.push(MessageParameter {
            param_type: PARAM_OBJECTID_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x05]),
        });

        let mut update = MessageParameters::new();
        update.push(subgroup_filter(Vec::new()));
        base.merge_from(&update);

        assert_no_param_of_type(&base, PARAM_SUBGROUP_FILTER);
        let expected: Vec<&[u8]> = vec![&[0x00, 0x05]];
        assert_eq!(
            base.range_filters(PARAM_OBJECTID_FILTER),
            expected,
            "update に含まれない型は変更されてはいけない"
        );
    }
}

/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): `validate_range_filters()` の単体テスト
///
/// 正常系の受理は `pbt/tests/prop_message_parameter.rs` の
/// `validate_range_filters_errs_exactly_on_duplicate_keys` に任せ、
/// ここでは PBT が生成しにくいエラーパス・境界値のみを検証する。
///
/// 同一 Parameter Type の複数出現そのものは §3.3.2 で許可されており encode/decode 層を通る。
/// (Parameter Type, SetID, Property Type) 単位の重複拒否は
/// `range_filter_multiple_appearance` モジュールで検証する。
mod validate_range_filters {
    use super::*;
    use shiguredo_moqt::varint;

    /// Start デルタが u64 を溢出する場合は拒否される
    #[test]
    fn start_delta_overflow_is_rejected() {
        // Range1: Start=0, End=u64::MAX → prev_end = MAX
        // Range2: Start_delta=1 → MAX + 1 で overflow
        let mut bytes = Vec::new();
        bytes.push(0x00); // SetID
        varint::encode(0, &mut bytes); // Start1
        varint::encode(u64::MAX, &mut bytes); // End1
        varint::encode(1, &mut bytes); // Start2_delta → overflow

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(matches!(
            params.validate_range_filters(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    /// End デルタが u64 を溢出する場合は拒否される
    #[test]
    fn end_delta_overflow_is_rejected() {
        // SetID=0, Start=1, End_delta = u64::MAX → 1 + MAX でオーバーフロー
        let mut bytes = Vec::new();
        bytes.push(0x00);
        varint::encode(1, &mut bytes); // Start
        varint::encode(u64::MAX, &mut bytes); // End_delta → overflow

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(matches!(
            params.validate_range_filters(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    /// PRIORITY_FILTER の Start 値が 255 を超える場合は拒否される
    ///
    /// draft-ietf-moq-transport-23 §9.19.12
    #[test]
    fn priority_filter_value_over_255_is_rejected() {
        // SetID=0, Start=256 (> 255 で範囲外)
        let mut bytes = Vec::new();
        bytes.push(0x00);
        varint::encode(256, &mut bytes);

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_PRIORITY_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(matches!(
            params.validate_range_filters(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    /// PRIORITY_FILTER の End 値が 255 を超える場合は拒否される
    ///
    /// draft-ietf-moq-transport-23 §9.19.12
    #[test]
    fn priority_filter_end_over_255_is_rejected() {
        // SetID=0, Start=200, End_delta=100 → 絶対 End=300 (> 255 で範囲外)
        let mut bytes = Vec::new();
        bytes.push(0x00);
        varint::encode(200, &mut bytes);
        varint::encode(100, &mut bytes);

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_PRIORITY_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(matches!(
            params.validate_range_filters(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    /// PRIORITY_FILTER の値 255 は受理される (境界)
    #[test]
    fn priority_filter_value_255_passes() {
        let mut bytes = Vec::new();
        bytes.push(0x00);
        varint::encode(255, &mut bytes);

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_PRIORITY_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(params.validate_range_filters().is_ok());
    }

    /// OBJECT_PROPERTY_FILTER の奇数 Property Type は拒否される
    ///
    /// draft-ietf-moq-transport-23 §9.19.13: Property Type MUST be even
    #[test]
    fn object_property_filter_odd_property_type_is_rejected() {
        // SetID=0, Property Type=0x03 (奇数), Start=1
        let mut bytes = Vec::new();
        bytes.push(0x00);
        varint::encode(0x03, &mut bytes);
        varint::encode(1, &mut bytes);

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_OBJECT_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(matches!(
            params.validate_range_filters(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    /// TRACK_PROPERTY_FILTER の奇数 Property Type は拒否される
    #[test]
    fn track_property_filter_odd_property_type_is_rejected() {
        let mut bytes = Vec::new();
        bytes.push(0x00);
        varint::encode(0x01, &mut bytes); // 奇数
        varint::encode(1, &mut bytes);

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
        assert!(matches!(
            params.validate_range_filters(),
            Err(MessageError::ProtocolViolation(_))
        ));
    }
}

/// draft-ietf-moq-transport-23 §3.3.2 (Range Filters): 同一 Parameter Type の複数出現
///
/// §3.3.2 は TRACK_PROPERTY_FILTER (0x29) を SUBSCRIBE_TRACKS / REQUEST_UPDATE で、
/// その他 4 種 (0x25-0x28) を FETCH / SUBSCRIBE / SUBSCRIBE_TRACKS / PUBLISH_OK /
/// REQUEST_UPDATE (subscription 上、subscriber からのみ) で "MAY appear multiple times" と
/// 規定する。1 インスタンスは 1 SetID しか持てず SetID ごとの結果は OR 結合されるため、
/// 複数 SetID を表現するには複数出現が必須になる。
///
/// 重複拒否の粒度は (Parameter Type, SetID, Property Type) であり、これは codec 層 (§9.19) では
/// なく `validate_range_filters()` (§3.3.2) の管轄になる。この 2 層の棲み分けを検証する。
///
/// 複数出現の round-trip そのものは `pbt/tests/prop_message_parameter.rs` の
/// `range_filter_instances_survive_roundtrip` が任意個数・任意型で担保する。ここでは
/// PBT で表現できないワイヤバイト列の断定と、重複判定キーの境界だけを扱う。
mod range_filter_multiple_appearance {
    use super::*;
    use shiguredo_moqt::message_parameter::PARAM_AUTHORIZATION_TOKEN;
    use shiguredo_moqt::varint;

    /// Property Type を持たない Range Filter (0x25-0x27) の 1 Range 分のバイト列を作る
    ///
    /// ワイヤフォーマット: SetID (1 byte) | Start (vi64)。End を省略した open-ended な 1 Range。
    fn filter_bytes(set_id: u8, start: u64) -> Vec<u8> {
        let mut bytes = vec![set_id];
        varint::encode(start, &mut bytes);
        bytes
    }

    /// Property Type を持つ Range Filter (0x28 / 0x29) の 1 Range 分のバイト列を作る
    ///
    /// ワイヤフォーマット: SetID (1 byte) | Property Type (vi64) | Start (vi64)。
    /// Property Type は §9.19.13 / §9.19.14 により偶数でなければならない。
    fn property_filter_bytes(set_id: u8, property_type: u64, start: u64) -> Vec<u8> {
        let mut bytes = vec![set_id];
        varint::encode(property_type, &mut bytes);
        varint::encode(start, &mut bytes);
        bytes
    }

    fn filter_param(param_type: u64, bytes: Vec<u8>) -> MessageParameter {
        MessageParameter {
            param_type,
            value: MessageParameterValue::LengthPrefixed(bytes),
        }
    }

    /// 同一 Parameter Type ・異なる SetID の 2 件が round-trip すること
    ///
    /// 2 件目は Type Delta = 0 でエンコードされる。修正前はこの delta=0 を
    /// decode 側が INVALID_PARAMETER として拒否していた。
    #[test]
    fn same_type_different_set_id_roundtrips() {
        let mut params = MessageParameters::new();
        params.push(filter_param(PARAM_SUBGROUP_FILTER, filter_bytes(0, 3)));
        params.push(filter_param(PARAM_SUBGROUP_FILTER, filter_bytes(1, 7)));

        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("複数出現が許可された Range Filter の encode は成功しなければならない");

        assert_eq!(
            buf,
            vec![
                0x02, // パラメータ数 = 2
                0x25, // 1 件目: Type Delta = 0x25 (SUBGROUP_FILTER)
                0x02, // Length = 2
                0x00, // SetID = 0
                0x03, // Start = 3
                0x00, // 2 件目: Type Delta = 0 (同一型の繰り返し)
                0x02, // Length = 2
                0x01, // SetID = 1
                0x07, // Start = 7
            ],
            "2 件目は Type Delta = 0 でエンコードされなければならない"
        );

        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("同一型 2 件の decode は成功しなければならない");
        assert_eq!(consumed, buf.len());
        assert_eq!(
            decoded, params,
            "round-trip で出現順と値の両方が保たれなければならない"
        );
        assert!(
            decoded.validate_range_filters().is_ok(),
            "SetID が異なるので (Type, SetID) 重複検証を通らなければならない"
        );
    }

    /// 0x28 / 0x29 は (Type, SetID, Property Type) が完全一致したときだけ重複として拒否されること
    #[test]
    fn duplicate_type_set_id_property_type_is_rejected() {
        for param_type in [PARAM_OBJECT_PROPERTY_FILTER, PARAM_TRACK_PROPERTY_FILTER] {
            let mut params = MessageParameters::new();
            params.push(filter_param(param_type, property_filter_bytes(1, 0x02, 3)));
            params.push(filter_param(param_type, property_filter_bytes(1, 0x02, 9)));

            // codec 層 (§9.19) は複数出現を通す
            let mut buf = Vec::new();
            assert!(
                params.encode(&mut buf).is_ok(),
                "型 {param_type:#x} の重複は codec 層では拒否してはいけない"
            );
            let Ok((decoded, _)) = MessageParameters::decode(&buf) else {
                panic!("型 {param_type:#x} の重複は codec 層では拒否してはいけない");
            };

            // §3.3.2 層で重複として拒否される
            assert!(
                matches!(
                    decoded.validate_range_filters(),
                    Err(MessageError::ProtocolViolation(_))
                ),
                "型 {param_type:#x} は (Type, SetID, Property Type) 同一なら拒否されなければならない"
            );
        }
    }

    /// 0x28 / 0x29 は SetID が同じでも Property Type が異なれば受理されること (AND 結合の正常系)
    #[test]
    fn same_set_id_different_property_type_passes() {
        let mut params = MessageParameters::new();
        params.push(filter_param(
            PARAM_OBJECT_PROPERTY_FILTER,
            property_filter_bytes(1, 0x02, 3),
        ));
        params.push(filter_param(
            PARAM_OBJECT_PROPERTY_FILTER,
            property_filter_bytes(1, 0x04, 3),
        ));

        assert!(
            params.validate_range_filters().is_ok(),
            "同一 SetID でも Property Type が異なれば AND 結合の別条件として受理されなければならない"
        );
    }

    /// 0x25-0x27 は Property Type を持たないので (Type, SetID) 同一で拒否されること
    ///
    /// あわせて SetID が異なれば codec 層を往復できることも確認する。0x26 / 0x27 は
    /// ワイヤバイト列を断定するテスト (0x25) にも Property Type のテスト (0x28 / 0x29) にも
    /// 含まれないため、ここが唯一の決定的な codec 往復になる。
    #[test]
    fn duplicate_type_set_id_is_rejected_for_filters_without_property_type() {
        for param_type in [
            PARAM_SUBGROUP_FILTER,
            PARAM_OBJECTID_FILTER,
            PARAM_PRIORITY_FILTER,
        ] {
            let mut duplicated = MessageParameters::new();
            duplicated.push(filter_param(param_type, filter_bytes(2, 3)));
            duplicated.push(filter_param(param_type, filter_bytes(2, 9)));

            assert!(
                matches!(
                    duplicated.validate_range_filters(),
                    Err(MessageError::ProtocolViolation(_))
                ),
                "型 {param_type:#x} は (Type, SetID) が同一なら拒否されなければならない"
            );

            // SetID が異なれば別キーなので受理され、codec 層も往復できる
            let mut distinct = MessageParameters::new();
            distinct.push(filter_param(param_type, filter_bytes(2, 3)));
            distinct.push(filter_param(param_type, filter_bytes(3, 9)));

            let mut buf = Vec::new();
            assert!(
                distinct.encode(&mut buf).is_ok(),
                "型 {param_type:#x} の複数出現は encode できなければならない"
            );
            let Ok((decoded, consumed)) = MessageParameters::decode(&buf) else {
                panic!("型 {param_type:#x} の複数出現は decode できなければならない");
            };
            assert_eq!(consumed, buf.len());
            assert_eq!(
                decoded, distinct,
                "型 {param_type:#x} の round-trip で出現順と値が保たれなければならない"
            );
            assert!(
                decoded.validate_range_filters().is_ok(),
                "型 {param_type:#x} は SetID が異なるので重複検証を通らなければならない"
            );
        }
    }

    /// Length=0 のインスタンスは重複検証の対象外であること
    ///
    /// Length=0 は REQUEST_UPDATE でのフィルタ削除を表し、ワイヤ上に SetID フィールドを持たない。
    /// 合成キー SetID=0 として扱うと SetID=0 の非ゼロインスタンスと誤って衝突するため除外する。
    ///
    /// なお §3.3.2 は SetID を持たない Length=0 同士の重複について何も規定していないため、
    /// 「Length=0 同士を受理する」のは仕様の要求ではなく本実装の選択である。
    #[test]
    fn length_zero_is_excluded_from_duplicate_check() {
        // Length=0 と SetID=0 の非ゼロが同一メッセージに混在しても誤拒否されない
        for param_type in [PARAM_SUBGROUP_FILTER, PARAM_OBJECT_PROPERTY_FILTER] {
            // Length=0 のペイロードはどの型でも空バイト列で同じだが、衝突相手となる非ゼロ側の
            // 判定キーは 0x25 が (型, SetID, None)、0x28 が (型, SetID, Some(Property Type)) と
            // 形が違う。どちらの形でも Length=0 が衝突しないことを見る。
            let non_empty = if param_type == PARAM_OBJECT_PROPERTY_FILTER {
                property_filter_bytes(0, 0x02, 3)
            } else {
                filter_bytes(0, 3)
            };
            let mut mixed = MessageParameters::new();
            mixed.push(filter_param(param_type, Vec::new()));
            mixed.push(filter_param(param_type, non_empty));
            assert!(
                mixed.validate_range_filters().is_ok(),
                "型 {param_type:#x} の Length=0 は SetID を持たないので SetID=0 の非ゼロと衝突してはいけない"
            );
        }

        // Length=0 同士が並んでも重複にはならない
        let mut both_empty = MessageParameters::new();
        both_empty.push(filter_param(PARAM_SUBGROUP_FILTER, Vec::new()));
        both_empty.push(filter_param(PARAM_SUBGROUP_FILTER, Vec::new()));
        assert!(
            both_empty.validate_range_filters().is_ok(),
            "Length=0 同士は重複検証の対象外として受理する (本実装の選択)"
        );
    }

    /// `range_filters()` が同一型の全インスタンスを出現順に返すこと
    ///
    /// 非 Range Filter 型に対するガードは、LengthPrefixed 値を持ちながら Range Filter ではない
    /// AUTHORIZATION_TOKEN (0x03) を実際に積んで検証する。値の型でも弾かれる型 (EXPIRES 等や
    /// LocationFilter 値を持つ 0x21) ではガードを外しても素通りしてしまい、検証にならない。
    #[test]
    fn range_filters_returns_all_instances_in_order() {
        let mut params = MessageParameters::new();
        params.push(filter_param(PARAM_SUBGROUP_FILTER, filter_bytes(0, 3)));
        params.push(filter_param(PARAM_OBJECTID_FILTER, filter_bytes(0, 1)));
        params.push(filter_param(PARAM_SUBGROUP_FILTER, filter_bytes(2, 7)));
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x01]),
        });

        let expected: Vec<&[u8]> = vec![&[0x00, 0x03], &[0x02, 0x07]];
        assert_eq!(
            params.range_filters(PARAM_SUBGROUP_FILTER),
            expected,
            "SUBGROUP_FILTER の全インスタンスが push 順で返されなければならない"
        );

        assert!(
            params.range_filters(PARAM_AUTHORIZATION_TOKEN).is_empty(),
            "Range Filter 型でなければ空の Vec を返さなければならない"
        );
        assert!(
            params.range_filters(PARAM_PRIORITY_FILTER).is_empty(),
            "Range Filter 型でもインスタンスが無ければ空の Vec を返さなければならない"
        );
    }

    /// `has_range_filters()` が Range Filter 型以外を数えないこと
    ///
    /// LOCATION_FILTER (0x21) は Range Filter 型ではない。
    /// 判定が「パラメータが空でないか」に退化すると true を返してしまい、
    /// Range Filter を含まないメッセージにまで §3.3.2 の検証が走る。
    #[test]
    fn has_range_filters_ignores_non_range_filter_types() {
        let mut params = MessageParameters::new();
        assert!(
            !params.has_range_filters(),
            "空の MessageParameters は Range Filter を持たない"
        );

        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
        });
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(300),
        });
        assert!(
            !params.has_range_filters(),
            "Range Filter 型以外だけなら false を返さなければならない"
        );

        params.push(filter_param(PARAM_SUBGROUP_FILTER, filter_bytes(0, 3)));
        assert!(
            params.has_range_filters(),
            "Range Filter が 1 件でもあれば true を返さなければならない"
        );
    }

    /// Range Filter 以外の同一型重複は encode で引き続き拒否されること
    #[test]
    fn non_range_filter_duplicate_still_rejected_on_encode() {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(100),
        });
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(200),
        });

        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "Range Filter 以外の重複は従来どおり拒否されなければならない"
        );
    }
}

/// FILL_PARAMETERS の値を「Number of Parameters (vi64) + その個数の Parameters」で符号化する
/// ことを検証する (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter))。
///
/// 外側の byte length を持たないため、内側の個数が内側スコープの終端を定める。内側は外側とは
/// 別のパラメータスコープ (Table 7) であり、delta の基準も 0 から取り直す。
/// ここでは golden バイト列で符号化の境界を、手組みバイト列で異常系の分類を固定する。
/// 任意の内側パラメータ数に対する往復と、外側の後続パラメータを巻き込まないことは
/// `pbt/tests/prop_message_parameter.rs` の PBT が担う。
mod fill_parameters {
    use super::*;
    use shiguredo_moqt::message_parameter::{
        PARAM_AUTHORIZATION_TOKEN, PARAM_FILL_PARAMETERS, PARAM_FILL_TIMEOUT, PARAM_GROUP_ORDER,
        PARAM_SUBSCRIBER_PRIORITY,
    };

    /// FILL 内側パラメータ群を作る (Table 7 の正当な組み合わせ)
    fn sample_inner() -> MessageParameters {
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_FILL_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        inner.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(5),
        });
        inner.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::AbsoluteStart {
                start: Location {
                    group_id: 1,
                    object_id: 2,
                },
            }),
        });
        inner.push(MessageParameter {
            param_type: PARAM_GROUP_ORDER,
            value: MessageParameterValue::Uint8(1),
        });
        inner.push(MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x00, 0x01]),
        });
        inner
    }

    fn fill_param(inner: MessageParameters) -> MessageParameter {
        MessageParameter {
            param_type: PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::FillParameters(inner),
        }
    }

    #[test]
    fn round_trip_nested_parameters() {
        // 内側パラメータ群の encode/decode 往復と、外側との同型共存を確認する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
        });
        params.push(fill_param(sample_inner()));

        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, buf.len());
        // 外側 LOCATION_FILTER と内側は別スコープで両方保持される
        assert_eq!(
            decoded.location_filter_typed(),
            Ok(Some(LocationFilter::NextObject))
        );
        let inner = decoded
            .fill_parameters()
            .expect("FILL_PARAMETERS が保持されること");
        assert_eq!(inner.fill_timeout(), Some(100));
        assert_eq!(inner.subscriber_priority(), Some(5));
        assert_eq!(inner.group_order(), Some(1));
        assert_eq!(inner.range_filters(PARAM_SUBGROUP_FILTER).len(), 1);
        // 再エンコードは一致する
        let mut buf2 = Vec::new();
        decoded
            .encode(&mut buf2)
            .expect("デコード結果の再 encode は成功する");
        assert_eq!(buf, buf2);
    }

    #[test]
    fn empty_inner_parameters_are_encoded_with_count_zero() {
        // 内側 0 個の FILL_PARAMETERS の値は Number of Parameters = 0 の 1 バイト (`0x00`) だけに
        // なる。draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter) の値は
        // `Number of Parameters (vi64)` とその個数の Parameters であり、外側の byte length は
        // 持たないため、値の前後に長さの varint は現れない。
        let mut params = MessageParameters::new();
        params.push(fill_param(MessageParameters::new()));

        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        assert_eq!(
            buf,
            vec![0x01, 0x23, 0x00],
            "外側 count=1 / delta=0x23 / 内側 count=0 (Length を持たない) であること"
        );

        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, buf.len());
        let inner = decoded
            .fill_parameters()
            .expect("FILL_PARAMETERS が保持されること");
        assert!(inner.is_empty());
    }

    #[test]
    fn inner_parameter_count_precedes_inner_parameters() {
        // 内側 1 個 (FILL_TIMEOUT = 100) の値は count 1 + delta=0x0A + 値 0x64 の 3 バイトになる。
        // 値の先頭が byte 長ではなく個数であり、内側のパラメータ列がそのまま続くことを固定する。
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_FILL_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        let mut params = MessageParameters::new();
        params.push(fill_param(inner));

        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        assert_eq!(
            buf,
            vec![0x01, 0x23, 0x01, 0x0A, 0x64],
            "外側 count=1 / delta=0x23 / 内側 count=1 / FILL_TIMEOUT=100 であること"
        );

        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, buf.len());
        assert_eq!(
            decoded
                .fill_parameters()
                .expect("FILL_PARAMETERS が保持されること")
                .fill_timeout(),
            Some(100)
        );
    }

    #[test]
    fn multiple_inner_parameters_are_encoded_as_count_and_parameters() {
        // 内側 2 個 (FILL_TIMEOUT = 100, SUBSCRIBER_PRIORITY = 5) の golden バイト列。
        // 2 個目の delta は内側の直前パラメータ型 (0x0A) からの差分 0x16 になる。
        // 外側の直前に LOCATION_FILTER (0x21, Type 0x05 = NextObject) を置いても、内側の delta の
        // 基準は 0 のままであることを同時に固定する。
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_FILL_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        inner.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(5),
        });
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
        });
        params.push(fill_param(inner));

        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        assert_eq!(
            buf,
            vec![0x02, 0x21, 0x05, 0x02, 0x02, 0x0A, 0x64, 0x16, 0x05],
            "外側 count=2 / 0x21 NextObject / delta=0x02 で 0x23 / 内側 count=2 / \
             FILL_TIMEOUT=100 / SUBSCRIBER_PRIORITY=5 であること"
        );

        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
        assert_eq!(consumed, buf.len());
        let inner = decoded
            .fill_parameters()
            .expect("FILL_PARAMETERS が保持されること");
        assert_eq!(inner.len(), 2);
        assert_eq!(inner.fill_timeout(), Some(100));
        assert_eq!(inner.subscriber_priority(), Some(5));
    }

    #[test]
    fn following_outer_parameter_is_not_swallowed() {
        // 外側に FILL_PARAMETERS の後続パラメータ (SUBGROUP_FILTER 0x25) を置いても、内側は
        // 個数ぶんだけを読み、外側の次のエントリを内側へ巻き込まないことを固定する。
        // 旧形式の Length による境界が無くなったため、この性質は個数の読み進め方だけに依存する。
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_FILL_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        let mut params = MessageParameters::new();
        params.push(fill_param(inner));
        params.push(MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x01]),
        });

        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("正当なテスト入力の encode は成功する");
        assert_eq!(
            buf,
            vec![0x02, 0x23, 0x01, 0x0A, 0x64, 0x02, 0x02, 0x00, 0x01],
            "外側 count=2 / FILL (内側 count=1, FILL_TIMEOUT=100) / \
             delta=0x02 で 0x25 / Length=2 / Range Filter であること"
        );

        let (decoded, consumed) =
            MessageParameters::decode(&buf).expect("後続する外側パラメータも decode できる");
        assert_eq!(consumed, buf.len());
        let types: Vec<u64> = decoded.as_slice().iter().map(|p| p.param_type).collect();
        assert_eq!(
            types,
            vec![PARAM_FILL_PARAMETERS, PARAM_SUBGROUP_FILTER],
            "外側の 2 件目が FILL の内側に巻き込まれず、外側のパラメータとして残ること"
        );
        assert_eq!(
            decoded
                .fill_parameters()
                .expect("FILL_PARAMETERS が保持されること")
                .fill_timeout(),
            Some(100)
        );
        assert_eq!(
            decoded.range_filters(PARAM_SUBGROUP_FILTER),
            vec![&[0x00, 0x01][..]],
            "後続の Range Filter の値が内側に吸われず、そのまま保持されること"
        );
    }

    #[test]
    fn inner_delta_base_is_zero_regardless_of_outer_previous_type() {
        // 内側の delta の基準は 0 であり、外側の直前パラメータ型ではない。
        // 外側: count=2, GROUP_ORDER (0x22) = 1, delta=0x01 で 0x23、
        // 内側: count=1, delta=0x0A (FILL_TIMEOUT) = 100。
        // 内側の基準が外側の 0x22 だった場合は 0x22 + 0x0A = 0x2C (未知の型) になり、
        // この入力は decode できなくなる。
        let wire = vec![0x02, 0x22, 0x01, 0x01, 0x01, 0x0A, 0x64];
        let (decoded, consumed) =
            MessageParameters::decode(&wire).expect("内側の delta は 0 を基準に解決される");
        assert_eq!(consumed, wire.len());
        assert_eq!(decoded.group_order(), Some(1));
        assert_eq!(
            decoded
                .fill_parameters()
                .expect("FILL_PARAMETERS が保持されること")
                .fill_timeout(),
            Some(100),
            "内側の先頭パラメータ型が delta 0x0A のまま解決されること"
        );
    }

    #[test]
    fn missing_inner_parameter_count_is_unexpected_eof() {
        // FILL_PARAMETERS の値が空 (Number of Parameters を欠く) 場合は、外側のパラメータ列と
        // 同じく varint の途中終端として UnexpectedEof になる。旧形式の Length = 0 は
        // この形では表せない。
        // 外側: count=2, FILL_TIMEOUT=0 (2 バイト varint), delta=0x19 (0x0A + 0x19 = 0x23) で
        //       値が 1 バイトも続かない FILL_PARAMETERS。
        // 単独の FILL では外側の個数が容量ガードに先に掛かるため、外側に別のパラメータを
        // 1 件置いて値が空のまま末尾へ到達させる。
        let wire = vec![0x02, 0x0A, 0x80, 0x00, 0x19];
        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::UnexpectedEof),
            "Number of Parameters を欠く FILL_PARAMETERS は UnexpectedEof であること"
        );
    }

    #[test]
    fn table7_violation_on_decode_is_protocol_violation() {
        // 内側に Table 7 外 (AUTHORIZATION_TOKEN) を含むと PROTOCOL_VIOLATION。
        // 内側: count=1, delta=0x03, Length=2, DELETE(alias=1) の正当な Token 構造。
        // 値としてはデコードできるため、スコープ違反として拒否されることを固定する。
        let wire = vec![0x01, 0x23, 0x01, 0x03, 0x02, 0x00, 0x01];

        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::InvalidParameter),
            "Table 7 外の内側パラメータは INVALID_PARAMETER であること"
        );
    }

    #[test]
    fn unknown_inner_type_is_invalid_parameter() {
        // 内側でも未知のパラメータ型は INVALID_PARAMETER になる。§9.19 (Control Message
        // Parameters) は未知のパラメータをスキップする手段を設けていない (MUST close)。
        // 内側: count=1, delta=0x01 (未定義), 値=0x00
        let wire = vec![0x01, 0x23, 0x01, 0x01, 0x00];

        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::InvalidParameter),
            "内側の未知の型は INVALID_PARAMETER であること"
        );
    }

    #[test]
    fn duplicate_inner_param_type_rejected() {
        // 内側スコープでも、パラメータ定義が明示的に複数出現を許可していない型の繰り返しは
        // §9.19 (Control Message Parameters) の送信側 MUST NOT であり、INVALID_PARAMETER で
        // 拒否する。delta == 0 が同一型の繰り返しにあたる。
        // 内側: count=2, FILL_TIMEOUT=1000 (2 バイト varint), delta=0x00 (FILL_TIMEOUT の繰り返し)
        let wire = vec![0x01, 0x23, 0x02, 0x0A, 0x83, 0xE8, 0x00];

        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::InvalidParameter),
            "内側の同一型の繰り返しは INVALID_PARAMETER であること"
        );
    }

    #[test]
    fn nested_fill_rejected_before_value_validation() {
        // FILL の内側に FILL (0x23) を含むと PROTOCOL_VIOLATION。
        // 内側の FILL の値は意図的に途中終端した varint (`0x80`) にしてある。
        // 入れ子の拒否が内側の値の解釈より先に行われる実装であれば PROTOCOL_VIOLATION になり、
        // 値の解釈が先なら UnexpectedEof になるため、両者の順序を固定できる。
        // 内側: count=1, delta=0x23, 値=0x80
        let wire = vec![0x01, 0x23, 0x01, 0x23, 0x80];

        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::InvalidParameter),
            "FILL の入れ子は内側の値の検証より先に INVALID_PARAMETER で拒否されること"
        );
    }

    #[test]
    fn nested_fill_is_rejected_by_nesting_check() {
        // 内側の FILL の値が正しい形 (Number of Parameters = 0) でも入れ子は拒否される。
        // 内側スコープの検証 (validate_scope) のエラーではなく入れ子判定そのもののエラーで
        // あることを固定する。深さ 1 では再帰の有無は観測できないため、再帰前に拒否される
        // ことは deeply_nested_fill_is_rejected_before_recursion が固定する。
        // 内側: count=1, delta=0x23, 値=0x00 (内側 0 個の FILL)
        let wire = vec![0x01, 0x23, 0x01, 0x23, 0x00];

        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::InvalidParameter),
            "FILL の入れ子は再帰前に拒否されること"
        );
    }

    #[test]
    fn truncated_inner_value_is_unexpected_eof() {
        // 内側の値が途中で切れている場合は、外側のパラメータ列と同じ UnexpectedEof になる。
        // 内側: count=1 + delta=0x0A (FILL_TIMEOUT の値の varint が 0x80 で継続ビットだけ立ち、
        // 途中で切れている)
        let wire = vec![0x01, 0x23, 0x01, 0x0A, 0x80];
        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::UnexpectedEof),
            "内側の varint が途中で切れた場合は UnexpectedEof であること"
        );

        // 外側ブロック単体でも同じ入力は UnexpectedEof になる (分類が一致することの確認)
        assert_eq!(
            MessageParameters::decode(&[0x01, 0x0A, 0x80]),
            Err(MessageError::UnexpectedEof),
            "外側の varint が途中で切れた場合も UnexpectedEof であること"
        );
    }

    #[test]
    fn deeply_nested_fill_is_rejected_before_recursion() {
        // 1000 段の入れ子でも 2 段目 (最初の入れ子) で拒否され、深部を再帰的に解釈しないこと。
        // 深さ 1 のテストと同じエラーになることが「深部を解釈していない」ことの裏付けであり、
        // 再帰してから拒否する実装では 1000 段の再帰でテストスレッドのスタックを消費して
        // debug ビルド (CI の cargo test) ではスタックオーバーフローで落ちる (変異実験で確認済み)。
        // encode は入れ子の FILL_PARAMETERS を拒否するため、ワイヤを内側から組み立てる。
        // 最内側の値は Number of Parameters = 0 であり、各段は
        // count=1 / delta=0x23 / 値 (1 段内側の数 + パラメータ列) の並びになる。
        let mut wire = vec![0x00]; // 最内側の FILL の値: Number of Parameters = 0
        for _ in 0..1000 {
            let mut outer = vec![0x01, 0x23];
            outer.extend_from_slice(&wire);
            wire = outer;
        }

        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::InvalidParameter),
            "1000 段の入れ子の FILL_PARAMETERS でも同じ入れ子エラーで拒否されること"
        );
    }

    #[test]
    fn inner_count_exceeding_capacity_is_protocol_violation() {
        // 内側の個数がバッファ容量を超える場合は、外側と同じく PROTOCOL_VIOLATION になる。
        // 外側: count=1, delta=0x23, 内側: count=0x3F (63) だがパラメータが 1 バイトも無い。
        let wire = vec![0x01, 0x23, 0x3F];
        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::MalformedMessage(
                "message parameter count exceeds buffer capacity"
            )),
            "内側の count がバッファ容量を超える場合は MALFORMED_MESSAGE であること"
        );

        // 外側ブロック単体でも同じ分類になることの確認 (count=2 に対して残り 1 バイト)
        assert_eq!(
            MessageParameters::decode(&[0x02, 0x0A]),
            Err(MessageError::MalformedMessage(
                "message parameter count exceeds buffer capacity"
            )),
            "外側の count がバッファ容量を超える場合も MALFORMED_MESSAGE であること"
        );
    }

    #[test]
    fn inner_count_overflowing_into_outer_entry_is_framing_error() {
        // 内側の個数が実際の内側パラメータ数より大きいワイヤは送信側の違反である
        // (draft-ietf-moq-transport-23 §9.19.15 (FILL PARAMETERS Parameter) の値は
        // 「その個数の Parameters」であり、個数と実際のパラメータ数は一致しなければならない)。
        // 受信側には内側の byte 境界が無いため、外側の続きを内側として読み進め、外側の個数が
        // 足りなくなって UnexpectedEof になる。
        // 外側: count=2, 0x23 (内側 count=2: FILL_TIMEOUT=100 と、外側の 2 件目
        //       SUBSCRIBER_PRIORITY=5 のバイト列を内側の 2 件目として読む)
        let wire = vec![0x02, 0x23, 0x02, 0x0A, 0x64, 0x16, 0x05];
        assert_eq!(
            MessageParameters::decode(&wire),
            Err(MessageError::UnexpectedEof),
            "内側の個数超過は外側の個数不足として UnexpectedEof になること"
        );
    }

    #[test]
    fn outer_count_bounds_decode_and_leaves_trailing_bytes() {
        // 内側の個数で読み終えた時点で停止し、外側の個数を読み切ったらそれ以上消費しない。
        // 外側: count=1, delta=0x23, 内側 count=0, そのあとに余剰バイト 0xFF。
        // 余剰バイトは次のフレームやメッセージ本文の長さ不一致として、呼び出し側が検出する
        // (MessageParameters::decode は count の境界までしか消費しない契約)。
        let wire = vec![0x01, 0x23, 0x00, 0xFF];
        let (decoded, consumed) =
            MessageParameters::decode(&wire).expect("外側の個数ぶんのデコードは成功する");

        assert_eq!(consumed, 3, "外側の個数の境界で止まること");
        assert_eq!(
            decoded.fill_parameters(),
            Some(&MessageParameters::new()),
            "内側 0 個の FILL_PARAMETERS が保持されること"
        );
    }

    #[test]
    fn duplicate_fill_rejected() {
        // FILL_PARAMETERS の重複は encode/decode の両方で拒否する (単一出現のみ)
        let mut params = MessageParameters::new();
        params.push(fill_param(MessageParameters::new()));
        params.push(fill_param(MessageParameters::new()));
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "FILL の重複 encode は拒否されること"
        );

        // 外側: count=2, FILL(内側 count=0), delta=0 の FILL(内側 count=0)
        let wire = vec![0x02, 0x23, 0x00, 0x00, 0x00];
        assert!(
            matches!(
                MessageParameters::decode(&wire),
                Err(MessageError::InvalidParameter)
            ),
            "FILL の重複 decode は拒否されること"
        );
    }

    #[test]
    fn fill_variant_under_wrong_type_rejected_on_encode() {
        // typed variant は型 0x23 専用であり、他の型では拒否する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::FillParameters(MessageParameters::new()),
        });
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "他型での FillParameters variant は拒否されること"
        );
    }

    #[test]
    fn raw_bytes_under_fill_type_rejected_on_encode() {
        // 型 0x23 は typed variant のみ受け付け、生バイト列での構築は認めない
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::LengthPrefixed(Vec::new()),
        });
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "型 0x23 の生バイト列は拒否されること"
        );
    }

    #[test]
    fn fill_inner_disallowed_type_rejected_on_encode() {
        // encode 側でも内側スコープ (Table 7) を検証する。内側に Table 7 外の
        // AUTHORIZATION_TOKEN を手で積んだ場合は decode 側と同じく PROTOCOL_VIOLATION になる。
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(AuthorizationToken::UseValue {
                token_type: 1,
                token_value: vec![9],
            }),
        });
        let mut params = MessageParameters::new();
        params.push(fill_param(inner));
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "内側の Table 7 外の型は encode で拒否されること"
        );
    }

    #[test]
    fn nested_fill_rejected_on_encode() {
        // 入れ子の FILL_PARAMETERS も内側スコープ (Table 7) 外として encode で拒否する。
        // この性質により encode が再帰しない (deeply_nested_fill_is_rejected_before_recursion は
        // encode が入れ子を生成できないことを前提にワイヤを手組みしている)。
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::FillParameters(MessageParameters::new()),
        });
        let mut params = MessageParameters::new();
        params.push(fill_param(inner));
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::InvalidParameter),
            "入れ子の FILL_PARAMETERS は encode で拒否されること"
        );
    }

    #[test]
    fn fill_inner_group_order_out_of_range_rejected() {
        // 内側の値域検証も encode で行う (GROUP_ORDER=3 は Ascending/Descending 以外で不正)
        let mut inner = MessageParameters::new();
        inner.push(MessageParameter {
            param_type: PARAM_GROUP_ORDER,
            value: MessageParameterValue::Uint8(3),
        });
        let mut params = MessageParameters::new();
        params.push(fill_param(inner));
        let mut buf = Vec::new();
        assert!(
            params.encode(&mut buf).is_err(),
            "内側の不正値は encode で拒否されること"
        );
    }

    #[test]
    fn fill_inner_track_property_filter_rejected_on_decode() {
        // TRACK_PROPERTY_FILTER (0x29) は Table 7 外のため decode で PROTOCOL_VIOLATION
        // 内側: count=1, delta=0x29, Length=0
        let wire = vec![0x01, 0x23, 0x01, 0x29, 0x00];

        assert!(
            matches!(
                MessageParameters::decode(&wire),
                Err(MessageError::InvalidParameter)
            ),
            "Table 7 外の 0x29 は INVALID_PARAMETER であること"
        );
    }
}

mod resulting_publish_parameters {
    use super::*;
    use shiguredo_moqt::message_parameter::{
        PARAM_AUTHORIZATION_TOKEN, PARAM_FILL_PARAMETERS, PARAM_GROUP_ORDER, PARAM_LARGEST_OBJECT,
        PARAM_PAUSED, PARAM_SUBGROUP_DELIVERY_TIMEOUT, PARAM_SUBSCRIBER_PRIORITY,
    };

    /// 各エンコーディング種別の代表値を積んだパラメータ群を作る
    ///
    /// SUBSCRIBE_TRACKS の wire には載らない型 (SUBSCRIBER_PRIORITY 等) も含む
    /// 合成入力である。純粋濾過関数の振る舞いを固定するためのものであり、
    /// wire 到達可能性を主張しない。
    fn sample_params_for_filter() -> MessageParameters {
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(
                shiguredo_moqt::message_parameter::AuthorizationToken::UseValue {
                    token_type: 1,
                    token_value: vec![9],
                },
            ),
        });
        params.push(MessageParameter {
            param_type: PARAM_PAUSED,
            value: MessageParameterValue::Uint8(1),
        });
        params.push(MessageParameter {
            param_type: PARAM_GROUP_ORDER,
            value: MessageParameterValue::Uint8(1),
        });
        params.push(MessageParameter {
            param_type: PARAM_SUBSCRIBER_PRIORITY,
            value: MessageParameterValue::Uint8(64),
        });
        params.push(MessageParameter {
            param_type: PARAM_LOCATION_FILTER,
            value: MessageParameterValue::LocationFilter(LocationFilter::NextObject),
        });
        params.push(MessageParameter {
            param_type: PARAM_OBJECT_DELIVERY_TIMEOUT,
            value: MessageParameterValue::VarInt(100),
        });
        params.push(MessageParameter {
            param_type: PARAM_SUBGROUP_DELIVERY_TIMEOUT,
            value: MessageParameterValue::VarInt(200),
        });
        params.push(MessageParameter {
            param_type: PARAM_EXPIRES,
            value: MessageParameterValue::VarInt(300),
        });
        params.push(MessageParameter {
            param_type: PARAM_LARGEST_OBJECT,
            value: MessageParameterValue::Location {
                group: 1,
                object: 2,
            },
        });
        // PUBLISH に出現できる型 (draft-ietf-moq-transport-23 §9.8 (PUBLISH) の列挙)。
        // SUBSCRIBE_TRACKS の FILL_PARAMETERS は initial subscription parameters として
        // 導出 PUBLISH に載る (§3.6.2 (Parameters on SUBSCRIBE_TRACKS))
        params.push(MessageParameter {
            param_type: PARAM_FILL_PARAMETERS,
            value: MessageParameterValue::FillParameters(MessageParameters::new()),
        });
        // PUBLISH に出現できない型 (Range Filter / TRACK_PROPERTY_FILTER)
        params.push(MessageParameter {
            param_type: PARAM_SUBGROUP_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x00, 0x01]),
        });
        params.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0x00, 0x02, 0x00, 0x01]),
        });
        params
    }

    #[test]
    fn keeps_publish_subset_and_drops_auth_token() {
        // SUBSCRIBE_TRACKS 由来の PUBLISH には subset のみ載り、auth token は載らない
        // (draft-ietf-moq-transport-23 §3.6.2 / §9.19.2)。
        // 集合一致で検証する (順序は実装の入力順保持であり仕様要求ではない)。
        let derived = sample_params_for_filter().resulting_publish_parameters();
        let mut types: Vec<u64> = derived.as_slice().iter().map(|p| p.param_type).collect();
        types.sort_unstable();
        assert_eq!(
            types,
            vec![
                PARAM_OBJECT_DELIVERY_TIMEOUT,
                PARAM_SUBGROUP_DELIVERY_TIMEOUT,
                PARAM_EXPIRES,
                PARAM_LARGEST_OBJECT,
                PARAM_PAUSED,
                PARAM_SUBSCRIBER_PRIORITY,
                PARAM_LOCATION_FILTER,
                PARAM_GROUP_ORDER,
                PARAM_FILL_PARAMETERS,
            ],
            "PUBLISH 出現可能な 9 種だけが残ること"
        );
        // 値は複写される
        assert_eq!(derived.paused(), Some(1));
        assert_eq!(derived.group_order(), Some(1));
        assert_eq!(derived.subscriber_priority(), Some(64));
        assert_eq!(derived.object_delivery_timeout(), Some(100));
        assert_eq!(derived.subgroup_delivery_timeout(), Some(200));
        assert_eq!(derived.expires(), Some(300));
        assert_eq!(derived.largest_object(), Some((1, 2)));
        // 導出結果はエンコード可能であること
        let mut buf = Vec::new();
        derived
            .encode(&mut buf)
            .expect("導出パラメータの encode は成功する");
    }

    #[test]
    fn empty_stays_empty() {
        // 空入力は空出力になる
        assert!(
            MessageParameters::new()
                .resulting_publish_parameters()
                .is_empty()
        );
    }

    /// SUBSCRIBE_TRACKS_ID は要求のパラメータから resulting PUBLISH へ引き継がない
    ///
    /// draft-ietf-moq-transport-23 §9.19.21 (SUBSCRIBE_TRACKS_ID Parameter): この
    /// パラメータは SUBSCRIBE_TRACKS の結果として送る PUBLISH にだけ出現し、値は元の
    /// SUBSCRIBE_TRACKS の Request ID である。SUBSCRIBE_TRACKS 自身のパラメータではないため
    /// initial subscription parameters としてコピーしてはならず、PUBLISH を送る側が改めて
    /// 設定する。
    #[test]
    fn does_not_inherit_subscribe_tracks_id() {
        use shiguredo_moqt::message_parameter::PARAM_SUBSCRIBE_TRACKS_ID;

        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_SUBSCRIBE_TRACKS_ID,
            value: MessageParameterValue::VarInt(7),
        });
        let derived = params.resulting_publish_parameters();
        assert!(
            derived.is_empty(),
            "SUBSCRIBE_TRACKS_ID は derived PUBLISH に引き継がないこと"
        );
        assert_eq!(derived.subscribe_tracks_id(), None);
    }
}

/// draft-ietf-moq-transport-23 §8.9 (Authorization Token Compression) / §9.1.4 (AUTHORIZATION
/// TOKEN) のエラー経路。
///
/// §8.9: "If the Token structure cannot be decoded, including an unknown Alias Type, the
/// receiver MUST close the Session with MALFORMED_AUTH_TOKEN."
mod authorization_token_errors {
    use super::*;
    use shiguredo_moqt::message_parameter::PARAM_AUTHORIZATION_TOKEN;

    /// AUTHORIZATION_TOKEN (0x03) の 1 パラメータだけを持つ Parameters を手で組み立てる
    ///
    /// ワイヤは count=1, delta=0x03, value length, value の順である。
    fn parameters_with_token_value(value: &[u8]) -> Vec<u8> {
        let mut buf = vec![0x01, PARAM_AUTHORIZATION_TOKEN as u8, value.len() as u8];
        buf.extend_from_slice(value);
        buf
    }

    #[test]
    fn delete_with_trailing_bytes_is_malformed_auth_token() {
        // DELETE (0x0) は Token Alias だけを運ぶ。余剰バイトがあれば Token 構造として
        // デコードできないため MALFORMED_AUTH_TOKEN (§8.9 MUST)
        let buf = parameters_with_token_value(&[0x00, 0x01, 0xFF]);
        assert!(
            matches!(
                MessageParameters::decode(&buf),
                Err(MessageError::MalformedAuthToken(_))
            ),
            "DELETE の余剰バイトは MALFORMED_AUTH_TOKEN であること"
        );
    }

    #[test]
    fn use_alias_with_trailing_bytes_is_malformed_auth_token() {
        // USE_ALIAS (0x2) も Token Alias だけを運ぶ
        let buf = parameters_with_token_value(&[0x02, 0x01, 0xFF]);
        assert!(
            matches!(
                MessageParameters::decode(&buf),
                Err(MessageError::MalformedAuthToken(_))
            ),
            "USE_ALIAS の余剰バイトは MALFORMED_AUTH_TOKEN であること"
        );
    }

    #[test]
    fn unknown_alias_type_is_malformed_auth_token() {
        // Alias Type は 0x0 (DELETE) / 0x1 (REGISTER) / 0x2 (USE_ALIAS) /
        // 0x3 (USE_VALUE) のみ定義されている。0x04 は未知である
        let buf = parameters_with_token_value(&[0x04, 0x01]);
        assert!(
            matches!(
                MessageParameters::decode(&buf),
                Err(MessageError::MalformedAuthToken(_))
            ),
            "未知の Alias Type は MALFORMED_AUTH_TOKEN であること"
        );
    }

    #[test]
    fn delete_without_alias_is_malformed_auth_token() {
        // DELETE の Token Alias が欠けている場合も MALFORMED_AUTH_TOKEN
        let buf = parameters_with_token_value(&[0x00]);
        assert!(
            matches!(
                MessageParameters::decode(&buf),
                Err(MessageError::MalformedAuthToken(_))
            ),
            "Token Alias 欠落は MALFORMED_AUTH_TOKEN であること"
        );
    }

    #[test]
    fn encode_rejects_token_value_over_65535_bytes() {
        // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure):
        // 値長上限は 2^16-1 バイト。REGISTER の Token Value で上限を超えると拒否する
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(AuthorizationToken::Register {
                alias: 1,
                token_type: 0,
                token_value: vec![0xAB; 65536],
            }),
        });
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::FieldLengthExceeded(
                "message parameter value length exceeds 65535"
            )),
            "65536 バイトの Token Value は encode できないこと"
        );
    }

    #[test]
    fn encode_accepts_token_value_at_65535_bytes() {
        // 上限ちょうどは受理される (境界)
        // Token Alias Type (1) + Token Alias (1) + Token Type (1) を引く
        let token_value_len = 65535 - 3;
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_AUTHORIZATION_TOKEN,
            value: MessageParameterValue::AuthorizationToken(AuthorizationToken::Register {
                alias: 1,
                token_type: 0,
                token_value: vec![0xAB; token_value_len],
            }),
        });
        let mut buf = Vec::new();
        params
            .encode(&mut buf)
            .expect("上限ちょうどの Token Value は encode できる");
        let (decoded, _consumed) =
            MessageParameters::decode(&buf).expect("encode した Parameters は decode できる");
        assert_eq!(decoded.authorization_tokens().len(), 1);
    }

    #[test]
    fn encode_rejects_length_prefixed_value_over_65535_bytes() {
        // LengthPrefixed でも同じ上限が適用される
        let mut params = MessageParameters::new();
        params.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(vec![0xAB; 65536]),
        });
        let mut buf = Vec::new();
        assert_eq!(
            params.encode(&mut buf),
            Err(MessageError::FieldLengthExceeded(
                "message parameter value length exceeds 65535"
            )),
            "65536 バイトの LengthPrefixed は encode できないこと"
        );
    }
}

/// TRACK_PROPERTY_FILTER (0x29) の Track 単位の評価
///
/// draft-ietf-moq-transport-23 §3.6.1 (Filtering SUBSCRIBE_TRACKS): "Range Filters Section
/// 3.3.2 can be used in SUBSCRIBE_TRACKS to filter Tracks in a namespace using the Track
/// Property Filter."
mod track_property_filter_evaluation {
    use super::*;
    use shiguredo_moqt::message_parameter::PARAM_TRACK_PROPERTY_FILTER;
    use shiguredo_moqt::track_properties::{TrackProperties, TrackProperty, TrackPropertyValue};
    use shiguredo_moqt::varint;

    /// SetID | Property Type | Start の 1 Range (open-ended) を組み立てる
    fn filter_bytes(set_id: u8, property_type: u64, start: u64) -> Vec<u8> {
        let mut bytes = vec![set_id];
        varint::encode(property_type, &mut bytes);
        varint::encode(start, &mut bytes);
        bytes
    }

    fn parameters_with_filter(set_id: u8, property_type: u64, start: u64) -> MessageParameters {
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(filter_bytes(
                set_id,
                property_type,
                start,
            )),
        });
        parameters
    }

    fn track_with(property_type: u64, value: u64) -> TrackProperties {
        let mut properties = TrackProperties::new();
        properties.push(TrackProperty {
            prop_type: property_type,
            value: TrackPropertyValue::VarInt(value),
        });
        properties
    }

    /// フィルタが無ければすべての Track を通す
    #[test]
    fn no_filter_passes_every_track() {
        let parameters = MessageParameters::new();
        assert!(
            parameters.track_property_filter_passes(&TrackProperties::new()),
            "フィルタが無い場合は通すこと"
        );
    }

    /// Property の値が範囲内なら通り、範囲外なら落ちる
    #[test]
    fn range_is_inclusive() {
        // Property Type 0x02 (OBJECT_DELIVERY_TIMEOUT) を 5 以上に制限する
        let parameters = parameters_with_filter(0, 0x02, 5);
        assert!(parameters.track_property_filter_passes(&track_with(0x02, 5)));
        assert!(parameters.track_property_filter_passes(&track_with(0x02, 9)));
        assert!(!parameters.track_property_filter_passes(&track_with(0x02, 4)));
    }

    /// Property を持たない Track は条件を満たせない (AND が落ちる)
    #[test]
    fn missing_property_fails() {
        let parameters = parameters_with_filter(0, 0x02, 5);
        assert!(
            !parameters.track_property_filter_passes(&track_with(0x04, 9)),
            "Property が無ければ落とすこと"
        );
        assert!(
            !parameters.track_property_filter_passes(&TrackProperties::new()),
            "Track Properties が空なら落とすこと"
        );
    }

    /// Range を持たないフィルタ (Length=0) はフィルタとして機能しない
    #[test]
    fn empty_filter_passes() {
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(Vec::new()),
        });
        assert!(
            parameters.track_property_filter_passes(&TrackProperties::new()),
            "空のフィルタは通すこと"
        );
    }

    /// merge_from で TRACK_PROPERTY_FILTER を置き換えた後、コンパイル済みキャッシュが
    /// 新しいフィルタで評価されること
    #[test]
    fn merge_from_rebuilds_compiled_filter_cache() {
        let mut parameters = parameters_with_filter(0, 0x02, 5);
        assert!(parameters.track_property_filter_passes(&track_with(0x02, 9)));

        // フィルタを 10 以上へ置き換える
        let replacement = parameters_with_filter(0, 0x02, 10);
        parameters.merge_from(&replacement);
        assert!(
            !parameters.track_property_filter_passes(&track_with(0x02, 9)),
            "merge_from 後のフィルタ (10 以上) では 9 が落ちること"
        );
        assert!(
            parameters.track_property_filter_passes(&track_with(0x02, 10)),
            "merge_from 後のフィルタでは 10 が通ること"
        );
    }

    /// 同じ SetID のフィルタは AND、異なる SetID は OR で評価されること
    ///
    /// SetID の昇順に並べ替えて評価するキャッシュの境界条件を固定する。
    #[test]
    fn set_ids_are_and_within_or_across() {
        // SetID=0: 0x02 >= 5 かつ 0x04 >= 10
        let mut parameters = parameters_with_filter(0, 0x02, 5);
        parameters.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(filter_bytes(0, 0x04, 10)),
        });
        // SetID=1: 0x06 >= 20 (入力順は SetID=0 の後だが、SetID=1 を先に積む場合も検査する)
        parameters.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(filter_bytes(1, 0x06, 20)),
        });
        assert!(
            !parameters.track_property_filter_passes(&track_with(0x02, 5)),
            "SetID=0 は AND なので 0x02 だけでは通らないこと"
        );
        assert!(
            parameters.track_property_filter_passes(&track_with(0x06, 20)),
            "SetID=1 の条件を満たす Track は通ること"
        );
        // 同じ SetID の両条件を満たす Track は通る
        let mut both = TrackProperties::new();
        both.push(TrackProperty {
            prop_type: 0x02,
            value: TrackPropertyValue::VarInt(5),
        });
        both.push(TrackProperty {
            prop_type: 0x04,
            value: TrackPropertyValue::VarInt(10),
        });
        assert!(
            parameters.track_property_filter_passes(&both),
            "同じ SetID の全条件を満たす Track は通ること"
        );

        // SetID=1 を先に、SetID=0 を後に積んだ場合も評価結果が同じこと
        let mut reversed = parameters_with_filter(1, 0x06, 20);
        reversed.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(filter_bytes(0, 0x02, 5)),
        });
        assert!(
            reversed.track_property_filter_passes(&track_with(0x02, 5)),
            "SetID の入力順に関係なく SetID=0 の条件で通ること"
        );
        assert!(
            !reversed.track_property_filter_passes(&track_with(0x02, 4)),
            "SetID の入力順に関係なく条件外の Track は落ちること"
        );
    }
}

/// AuthorizationToken の Debug が認可トークンの実値を表示しないこと
///
/// Token Value は認可情報そのものであり、`{:?}` から漏れると利用者のログに残る。
/// 実値の代わりにバイト長 (`token_value_bytes`) を表示する。
mod authorization_token_debug {
    use super::*;

    /// 実値が表示されないことを検査する
    ///
    /// 失敗時に Debug 出力をそのまま出すと、漏えいした実値を CI のログへ書いてしまうため、
    /// どの値が漏れたかだけを示す (`crates/tokio-moq/src/lib.rs` の `assert_hidden` と同じ方針)。
    fn assert_hidden(debug: &str, value: &str, what: &str) {
        assert!(
            !debug.contains(value),
            "{what} を Debug に含めないこと (実値は表示しない)"
        );
    }

    /// REGISTER と USE_VALUE が token_value の実値を表示しないこと
    #[test]
    fn token_value_is_hidden() {
        // 十進のバイト列と文字列の両方で検査するため、ASCII のダミーも使う
        let token = AuthorizationToken::UseValue {
            token_type: 1,
            token_value: b"dummy-auth-token".to_vec(),
        };
        let debug = format!("{token:?}");
        // 漏えいの検査を先に行う。`assert_eq!` は失敗時に実際の値を表示するため、
        // 実値の不在を確かめてから表示形式を固定する
        assert_hidden(&debug, "dummy-auth-token", "token_value の文字列");
        assert_hidden(&debug, "100", "token_value の先頭バイトの十進表記");
        assert!(
            debug == "UseValue { token_type: 1, token_value_bytes: 16 }",
            "実値ではなくバイト長を表示すること"
        );

        // 非 ASCII のバイト列は十進のバイト列として現れないこと
        let token = AuthorizationToken::UseValue {
            token_type: 1,
            token_value: vec![222, 173, 190, 239],
        };
        let debug = format!("{token:?}");
        assert_hidden(&debug, "222", "1 バイト目の十進表記");
        assert_hidden(&debug, "173", "2 バイト目の十進表記");
        assert_hidden(&debug, "190", "3 バイト目の十進表記");
        assert_hidden(&debug, "239", "4 バイト目の十進表記");
        assert!(
            debug == "UseValue { token_type: 1, token_value_bytes: 4 }",
            "非 ASCII でもバイト長だけを表示すること"
        );

        let token = AuthorizationToken::Register {
            alias: 7,
            token_type: 1,
            token_value: b"dummy-auth-token".to_vec(),
        };
        let debug = format!("{token:?}");
        assert_hidden(
            &debug,
            "dummy-auth-token",
            "REGISTER の token_value の文字列",
        );
        assert_hidden(
            &debug,
            "100",
            "REGISTER の token_value の先頭バイトの十進表記",
        );
        assert!(
            debug == "Register { alias: 7, token_type: 1, token_value_bytes: 16 }",
            "REGISTER も alias と token_type とバイト長だけを表示すること"
        );
    }

    /// DELETE と USE_ALIAS は alias を表示すること
    #[test]
    fn alias_is_visible() {
        let delete = AuthorizationToken::Delete { alias: 3 };
        assert!(
            format!("{delete:?}") == "Delete { alias: 3 }",
            "DELETE は alias を表示すること"
        );
        let use_alias = AuthorizationToken::UseAlias { alias: 5 };
        assert!(
            format!("{use_alias:?}") == "UseAlias { alias: 5 }",
            "USE_ALIAS は alias を表示すること"
        );
    }
}
