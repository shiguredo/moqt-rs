/// Object-scoped Properties の単体テスト
///
/// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) / draft-ietf-moq-transport-23 §10.8 (Prior Group ID Gap) / draft-ietf-moq-transport-23 §10.9 (Prior Object ID Gap) の境界条件・エラーパス
/// および IMMUTABLE_PROPERTIES の入れ子検出など PBT で書きにくいケースと、
/// `ObjectFieldMismatch` が `core::error::Error` を実装していることを検証する。
use shiguredo_moqt::error::MessageError;
use shiguredo_moqt::loc::PROP_AUDIO_LEVEL;
use shiguredo_moqt::object_properties::{
    DeliveryMode, ObjectFieldTracker, ObjectProperties, ObjectProperty, ObjectPropertyTracker,
    ObjectPropertyValue, PROP_PRIOR_GROUP_ID_GAP, PROP_PRIOR_OBJECT_ID_GAP,
};
use shiguredo_moqt::track_properties::{PROP_IMMUTABLE_PROPERTIES, PROP_MSF_COMPRESSION};
use shiguredo_moqt::varint;

#[test]
fn empty_encode_decode() {
    let props = ObjectProperties::new();
    let mut buf = Vec::new();
    props
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");
    assert_eq!(buf, vec![0x00]);

    let (decoded, consumed) =
        ObjectProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
    assert!(decoded.is_empty());
    assert_eq!(consumed, 1);
}

#[test]
fn prior_group_id_gap_roundtrip() {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(7),
    });
    let mut buf = Vec::new();
    props
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");

    let (decoded, consumed) =
        ObjectProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(consumed, buf.len());
    assert_eq!(decoded.prior_group_id_gap(), Some(7));
    assert_eq!(decoded.prior_object_id_gap(), None);
}

#[test]
fn prior_object_id_gap_roundtrip() {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(3),
    });
    let mut buf = Vec::new();
    props
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");

    let (decoded, _consumed) =
        ObjectProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(decoded.prior_object_id_gap(), Some(3));
}

#[test]
fn multiple_properties_sorted_delta_encoded() {
    let mut props = ObjectProperties::new();
    // 意図的に昇順で push しない
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(1),
    });

    let mut buf = Vec::new();
    props
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");

    let (decoded, _consumed) =
        ObjectProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(decoded.as_slice().len(), 2);
    // デコード結果は prop_type 昇順で並ぶ
    assert_eq!(decoded.as_slice()[0].prop_type, PROP_PRIOR_GROUP_ID_GAP);
    assert_eq!(decoded.as_slice()[1].prop_type, PROP_PRIOR_OBJECT_ID_GAP);
}

#[test]
fn immutable_properties_with_inner_pairs() {
    // IMMUTABLE_PROPERTIES の内側に PRIOR_GROUP_ID_GAP / PRIOR_OBJECT_ID_GAP を詰める
    let mut inner = ObjectProperties::new();
    inner.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(10),
    });
    inner.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(20),
    });
    let mut inner_buf = Vec::new();
    inner
        .encode(&mut inner_buf)
        .expect("正当なテスト入力の encode は成功する");
    // encode() は Properties Length varint を先頭に書くので、中身だけを取り出す
    // varint 1 バイトで len を表現できる場合の前提 (inner_buf 長 < 128)
    let len = inner_buf[0] as usize;
    assert_eq!(inner_buf.len(), 1 + len);
    let raw_inner = inner_buf[1..].to_vec();

    let mut outer = ObjectProperties::new();
    outer.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(raw_inner.clone()),
    });
    let mut buf = Vec::new();
    outer
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");

    let (decoded, _consumed) =
        ObjectProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
    let inner_bytes = decoded
        .immutable_properties()
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(inner_bytes, raw_inner.as_slice());
    assert_eq!(decoded.prior_group_id_gap(), Some(10));
}

#[test]
fn nested_immutable_properties_rejected_on_encode() {
    // IMMUTABLE_PROPERTIES の中に IMMUTABLE_PROPERTIES を入れる
    // 内側用の K-V を手動で組み立てる: delta=0x0B, len=0
    let nested_inner = vec![0x0B, 0x00];

    let mut outer = ObjectProperties::new();
    outer.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(nested_inner),
    });
    let mut buf = Vec::new();
    let err = outer.encode(&mut buf).unwrap_err();
    assert!(matches!(err, MessageError::ProtocolViolation(_)));
}

#[test]
fn nested_immutable_properties_rejected_on_decode() {
    // 外側: IMMUTABLE_PROPERTIES の中に IMMUTABLE_PROPERTIES
    //   Outer: Length=4, [delta=0x0B, inner_len=2, delta=0x0B, inner_len=0]
    let buf = vec![
        0x04, // Outer Properties Length
        0x0B, // delta to 0x0B (outer IMMUTABLE_PROPERTIES)
        0x02, // value length = 2
        0x0B, // inner delta to 0x0B (nested IMMUTABLE_PROPERTIES)
        0x00, // inner value length = 0
    ];
    let err = ObjectProperties::decode(&buf).unwrap_err();
    // 受信した Object の malformed 条件 (§10.7 / §12.1) なので MalformedTrack で返す
    assert!(
        matches!(err, MessageError::MalformedTrack(_)),
        "入れ子 IMMUTABLE_PROPERTIES は MalformedTrack であること: {err:?}"
    );
}

#[test]
fn value_length_over_65535_is_field_length_exceeded() {
    // 奇数型 (0x09 VIDEO_FRAME_MARKING) の宣言長 65,536 (2^16) は §8.3 の上限超過。
    // draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) / §12.2 の優先規則により
    // FIELD_LENGTH_EXCEEDED で閉じる。
    let mut inner = Vec::new();
    inner.push(0x09u8); // delta=9 → prop_type=9 (奇数)
    inner.extend_from_slice(&[0xE0, 0x01, 0x00, 0x00]); // 65,536 の vi64
    let mut buf = vec![inner.len() as u8];
    buf.extend_from_slice(&inner);
    assert_eq!(
        ObjectProperties::decode(&buf),
        Err(MessageError::FieldLengthExceeded(
            "object property value length exceeds 65535"
        ))
    );
}

#[test]
fn parity_mismatch_rejected() {
    // 偶数型に Bytes
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::Bytes(vec![1, 2, 3]),
    });
    let mut buf = Vec::new();
    assert!(props.encode(&mut buf).is_err());

    // 奇数型に VarInt
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: 0x0B,
        value: ObjectPropertyValue::VarInt(0),
    });
    buf.clear();
    assert!(props.encode(&mut buf).is_err());
}

#[test]
fn duplicate_prop_type_rejected_on_encode() {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(1),
    });
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut buf = Vec::new();
    let err = props.encode(&mut buf).unwrap_err();
    assert!(matches!(err, MessageError::ProtocolViolation(_)));
}

#[test]
fn duplicate_prop_type_rejected_on_decode() {
    // 2 個の PRIOR_GROUP_ID_GAP を delta=0x3C, delta=0 で手動エンコード
    //   Length=4, [delta=0x3C, value=1, delta=0, value=2]
    // 0x3C は 1 バイト varint = 0x3C。単一に限られる既知型の重複は malformed Track
    // (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) / §12.1
    // (Malformed Tracks) 条件 9)。
    let buf = vec![
        0x04, // Properties Length
        0x3C, // delta
        0x01, // value
        0x00, // delta (duplicate)
        0x02, // value
    ];
    assert_eq!(
        ObjectProperties::decode(&buf),
        Err(MessageError::MalformedTrack("duplicate object property"))
    );
}

/// 不正入力に対する decode エラーが型付けされていることを検証する
///
/// PBT の `decode_never_panics` が任意バイト列で確認していた「パニックせず
/// 型付きエラーを返す」性質を、代表フィクスチャ 5 入力で退避する。
/// 各入力で `MessageError::UnexpectedEof` / `ProtocolViolation`
/// のいずれかが返ることを `matches!` で検証する。
#[test]
fn decode_error_variants_are_typed() {
    // 代表フィクスチャ 5 入力
    let fixtures: &[(&str, &[u8])] = &[
        // 空入力: Properties Length varint が無い
        ("empty input", &[]),
        // 切断 varint: type (delta=0x3C, 偶数型) のみで value varint が欠落
        ("truncated varint after type", &[0x01, 0x3C]),
        // 不正 length: Properties Length=16 が残りバイト数 (1) を超過
        ("length exceeds remaining", &[0x10, 0x00]),
        // 奇数 type に非 varint バイト: 0x0B (IMMUTABLE_PROPERTIES, 奇数型) の
        // value length varint が 0x80 (2 バイト varint 開始) で切断
        ("odd type with truncated length varint", &[0x02, 0x0B, 0x80]),
        // truncate した immutable inner: IMMUTABLE_PROPERTIES の内側 KVP が
        // 偶数型 0x3C の value varint 0x80 で切断
        ("truncated immutable inner", &[0x04, 0x0B, 0x02, 0x3C, 0x80]),
    ];

    for (name, input) in fixtures {
        let result = ObjectProperties::decode(input);
        assert!(
            matches!(
                result,
                Err(MessageError::UnexpectedEof) | Err(MessageError::MalformedTrack(_))
            ),
            "フィクスチャ '{name}' は型付きデコードエラーを返すべき: {result:?}"
        );
    }
}

#[test]
fn decode_rejects_truncated_value_length() {
    // Properties Length = 3, inner = [delta=0x3C, value varint cut off]
    // delta varint で使う 0xC0..0xFF は multi-byte だが単純に 0x80 指定
    let buf = vec![0x03, 0x3C, 0x80];
    // 0x80 は 2 バイト varint の開始、次が欠けている
    let err = ObjectProperties::decode(&buf).unwrap_err();
    assert!(matches!(err, MessageError::UnexpectedEof));
}

// ─── ObjectPropertyTracker の状態追跡テスト ──────────────────

#[test]
fn tracker_rejects_prior_group_gap_covering_received_group() {
    let mut tracker = ObjectPropertyTracker::new();
    tracker
        .observe_object(8, 0, None)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props
        .encode(&mut encoded)
        .expect("正当なテスト入力の encode は成功する");

    assert!(matches!(
        tracker.observe_object(10, 0, Some(&encoded)),
        Err(MessageError::MalformedTrack(_))
    ));
}

#[test]
fn tracker_rejects_group_inside_previously_announced_gap() {
    let mut tracker = ObjectPropertyTracker::new();

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props
        .encode(&mut encoded)
        .expect("正当なテスト入力の encode は成功する");
    tracker
        .observe_object(10, 0, Some(&encoded))
        .expect("テストフィクスチャの前提条件を満たす");

    assert!(matches!(
        tracker.observe_object(9, 0, None),
        Err(MessageError::MalformedTrack(_))
    ));
}

#[test]
fn tracker_rejects_prior_object_gap_covering_received_object() {
    let mut tracker = ObjectPropertyTracker::new();
    tracker
        .observe_object(3, 8, None)
        .expect("テストフィクスチャの前提条件を満たす");

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props
        .encode(&mut encoded)
        .expect("正当なテスト入力の encode は成功する");

    assert!(matches!(
        tracker.observe_object(3, 10, Some(&encoded)),
        Err(MessageError::MalformedTrack(_))
    ));
}

#[test]
fn tracker_rejects_object_inside_previously_announced_gap() {
    let mut tracker = ObjectPropertyTracker::new();

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded = Vec::new();
    props
        .encode(&mut encoded)
        .expect("正当なテスト入力の encode は成功する");
    tracker
        .observe_object(3, 10, Some(&encoded))
        .expect("テストフィクスチャの前提条件を満たす");

    assert!(matches!(
        tracker.observe_object(3, 9, None),
        Err(MessageError::MalformedTrack(_))
    ));
}

#[test]
fn tracker_rejects_inconsistent_prior_group_gap_within_group() {
    let mut tracker = ObjectPropertyTracker::new();

    let mut props_a = ObjectProperties::new();
    props_a.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut encoded_a = Vec::new();
    props_a
        .encode(&mut encoded_a)
        .expect("正当なテスト入力の encode は成功する");
    tracker
        .observe_object(10, 0, Some(&encoded_a))
        .expect("テストフィクスチャの前提条件を満たす");

    let mut props_b = ObjectProperties::new();
    props_b.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut encoded_b = Vec::new();
    props_b
        .encode(&mut encoded_b)
        .expect("正当なテスト入力の encode は成功する");

    assert!(matches!(
        tracker.observe_object(10, 1, Some(&encoded_b)),
        Err(MessageError::MalformedTrack(_))
    ));
}

// ─── IMMUTABLE_PROPERTIES 内側探索テスト ─────────────────────

/// 内側 KVP 列のバイト列を構築するヘルパー
///
/// 指定した偶数型プロパティ 1 つを `ObjectProperties` としてエンコードし、
/// 先頭の Properties Length varint を除去して内側 KVP 列だけを取り出す。
/// IMMUTABLE_PROPERTIES (0x0B) の値 (入れ子 KVP 列) のテストフィクスチャを作るために使う。
fn encode_inner_varint(prop_type: u64, value: u64) -> Vec<u8> {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type,
        value: ObjectPropertyValue::VarInt(value),
    });
    let mut buf = Vec::new();
    props
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");
    // 先頭の Properties Length varint を除去する
    let (_, n) =
        shiguredo_moqt::varint::decode(&buf).expect("エンコードされたバッファは varint で始まる");
    buf[n..].to_vec()
}

#[test]
fn prior_group_id_gap_found_inside_immutable_properties() {
    // IMMUTABLE_PROPERTIES の内側に PRIOR_GROUP_ID_GAP を持つフィクスチャ
    let inner = encode_inner_varint(PROP_PRIOR_GROUP_ID_GAP, 7);
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });

    // mutable リストには無くても内側を探索して値を返す (MUST search both)
    assert_eq!(props.prior_group_id_gap(), Some(7));
}

#[test]
fn prior_object_id_gap_found_inside_immutable_properties() {
    // IMMUTABLE_PROPERTIES の内側に PRIOR_OBJECT_ID_GAP を持つフィクスチャ
    let inner = encode_inner_varint(PROP_PRIOR_OBJECT_ID_GAP, 3);
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });

    // mutable リストには無くても内側を探索して値を返す (MUST search both)
    assert_eq!(props.prior_object_id_gap(), Some(3));
}

#[test]
fn mutable_list_takes_precedence_over_immutable_inner() {
    // 内側にも同じプロパティがあるが、mutable 側の値が優先される
    let inner = encode_inner_varint(PROP_PRIOR_GROUP_ID_GAP, 99);
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(1),
    });
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });

    // mutable リスト優先
    assert_eq!(props.prior_group_id_gap(), Some(1));
}

#[test]
fn find_varint_returns_none_for_empty_immutable_inner() {
    // IMMUTABLE_PROPERTIES の内側が空バイト列のケース (非回帰)
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(Vec::new()),
    });

    assert_eq!(props.prior_group_id_gap(), None);
}

#[test]
fn find_varint_returns_none_for_corrupted_immutable_inner() {
    // IMMUTABLE_PROPERTIES の内側が破損しているケース (非回帰)
    // 0x3C (PRIOR_GROUP_ID_GAP, 偶数型) の後に varint 値が無く、デコードが失敗する
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(vec![0x3C]),
    });

    // 破損した内側は空 Vec として扱われ、探索は None を返す
    assert_eq!(props.prior_group_id_gap(), None);
}

// ─── ObjectFieldTracker の重複 Object フィールド検証テスト ───

/// `ObjectFieldMismatch` を `Box<dyn std::error::Error + Send + Sync>` へ `?` で変換できる
///
/// Object のフィールドを追跡する公開 API のエラーを、利用側が自身のエラー型に包んで
/// 伝播させるために `?` を使えることを確認する。
#[test]
fn object_field_mismatch_converts_into_boxed_error() {
    /// 不一致の検出を `?` で伝播させる
    fn observe_mismatch() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut tracker = ObjectFieldTracker::new(true);
        // 初回受信は記録される
        tracker.observe_object_fields(3, 7, DeliveryMode::Subgroup, Some(1), 0)?;
        // 同じ (group_id, object_id) を datagram 経由で再受信する
        // (datagram は Subgroup ID を持たないため None を渡す)
        tracker.observe_object_fields(3, 7, DeliveryMode::Datagram, None, 0)?;
        Ok(())
    }

    let err = observe_mismatch().expect_err("Delivery Mode が異なる重複 Object はエラーになること");
    assert_eq!(
        err.to_string(),
        "object field mismatch (group_id=3, object_id=7): malformed track: duplicate Object with different Delivery Mode",
        "Display が不一致の内容を表すこと"
    );
    assert!(err.source().is_none(), "内包するエラーは無いこと");
}

/// GREASE の Property Type は 0x4000-0x7FFF に入っていても Object scope で malformed にならない
///
/// draft-ietf-moq-transport-23 §16.8 (Properties) の Table 15 は GREASE の Property Type
/// (`0x7f * N + 0x9D`) を Scope Any として予約しており、その一部 (N = 128 の 0x401D から
/// N = 256 の 0x7F9D まで) は §3.7 (Mandatory to Understand Track Properties) の 0x4000-0x7FFF に入る。
/// GREASE 値は IANA に登録された Property ではないため malformed としない (§13 (Grease) の
/// "Endpoints MUST NOT close the session solely because they received an unknown value.")。
#[test]
fn grease_property_in_mandatory_range_is_accepted() {
    // 奇数型 (長さ付きバイト列) の GREASE 値: N = 128 -> 0x401D
    // 偶数型 (varint) の GREASE 値: N = 129 -> 0x409C
    // 重なり範囲の上限: N = 256 -> 0x7F9D (奇数型)
    for (prop_type, value) in [
        (0x401Du64, ObjectPropertyValue::Bytes(vec![0xAB])),
        (0x409C, ObjectPropertyValue::VarInt(7)),
        (0x7F9D, ObjectPropertyValue::Bytes(vec![0xCD])),
    ] {
        assert!(
            shiguredo_moqt::grease::is_grease(prop_type),
            "テスト前提として GREASE 値であること: {prop_type:#x}"
        );
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type,
            value: value.clone(),
        });
        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .unwrap_or_else(|e| panic!("GREASE 値の encode は成功すること: {prop_type:#x}: {e:?}"));
        let (decoded, _) = ObjectProperties::decode(&buf)
            .unwrap_or_else(|e| panic!("GREASE 値の decode は成功すること: {prop_type:#x}: {e:?}"));
        assert_eq!(
            decoded.as_slice().len(),
            1,
            "GREASE 値が保持されること: {prop_type:#x}"
        );
        assert_eq!(decoded.as_slice()[0].prop_type, prop_type);
        assert_eq!(decoded.as_slice()[0].value, value);
    }
}

/// GREASE 値でない 0x4000-0x7FFF は Object scope で malformed のままである
///
/// draft-ietf-moq-transport-23 §3.7 (Mandatory to Understand Track Properties): "An Object received with a
/// Mandatory Track Property as an Object Property is malformed".
#[test]
fn non_grease_mandatory_property_in_object_scope_is_malformed() {
    for prop_type in [0x4000u64, 0x7FFF] {
        assert!(
            !shiguredo_moqt::grease::is_grease(prop_type),
            "テスト前提として GREASE 値でないこと: {prop_type:#x}"
        );
        // Object scope の wire 表現 (Properties Length + delta エンコードされた KVP) を
        // 手組みして decode させる。値は型の定義に沿った正当な直列化にする
        // (構造の破損と malformed Track の分類が混ざらないようにするため)。
        let mut inner = Vec::new();
        varint::encode(prop_type, &mut inner); // prev_type = 0 からの delta
        if prop_type.is_multiple_of(2) {
            varint::encode(1, &mut inner); // 偶数型は varint 値
        } else {
            varint::encode(0, &mut inner); // 奇数型は長さ 0
        }
        let mut buf = Vec::new();
        varint::encode(inner.len() as u64, &mut buf);
        buf.extend_from_slice(&inner);
        assert!(
            matches!(
                ObjectProperties::decode(&buf),
                Err(MessageError::MalformedTrack(_))
            ),
            "GREASE 値でない必須プロパティは decode で malformed になること: {prop_type:#x}"
        );
    }
}

/// IMMUTABLE_PROPERTIES の内側に 1 プロパティだけを持つ ObjectProperties を作る
///
/// `inner_prop` を内側に持つ。エンコードした内側の生バイト列 (Properties Length を除く) を
/// IMMUTABLE_PROPERTIES の値として載せる。
fn properties_with_single_inner(inner_prop: ObjectProperty) -> ObjectProperties {
    let mut inner = ObjectProperties::new();
    inner.push(inner_prop);
    let mut inner_buf = Vec::new();
    inner
        .encode(&mut inner_buf)
        .expect("正当なテスト入力の encode は成功する");
    let len = inner_buf[0] as usize;
    assert_eq!(inner_buf.len(), 1 + len);
    let raw_inner = inner_buf[1..].to_vec();

    let mut outer = ObjectProperties::new();
    outer.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(raw_inner),
    });
    outer
}

/// PRIOR_GROUP_ID_GAP / PRIOR_OBJECT_ID_GAP の二重インスタンスは malformed になる
///
/// draft-ietf-moq-transport-23 §10.8 (Prior Group ID Gap) / §10.9 (Prior Object ID Gap):
/// "An Object MUST NOT contain more than one instance of this property." 同じ型を mutable
/// リストと IMMUTABLE_PROPERTIES 内側の両方に置いた場合も 2 インスタンスと数える (§10.7)。
#[test]
fn tracker_rejects_duplicate_prior_gap_instances() {
    for prop_type in [PROP_PRIOR_GROUP_ID_GAP, PROP_PRIOR_OBJECT_ID_GAP] {
        let mut tracker = ObjectPropertyTracker::new();
        // mutable リスト側に 1 個 + IMMUTABLE_PROPERTIES 内側に同じ型を 1 個
        let mut mutable = properties_with_single_inner(ObjectProperty {
            prop_type,
            value: ObjectPropertyValue::VarInt(2),
        });
        mutable.push(ObjectProperty {
            prop_type,
            value: ObjectPropertyValue::VarInt(1),
        });

        let err = tracker
            .observe_decoded_object(10, 0, Some(&mutable))
            .unwrap_err();
        assert!(
            matches!(err, MessageError::MalformedTrack(_)),
            "二重インスタンスは malformed になること: {prop_type:#x}: {err:?}"
        );
    }
}

/// どちらか片方に 1 個だけ置いた場合は受理される (非退行)
#[test]
fn tracker_accepts_single_prior_gap_instance() {
    for prop_type in [PROP_PRIOR_GROUP_ID_GAP, PROP_PRIOR_OBJECT_ID_GAP] {
        // mutable リストのみ
        let mut tracker = ObjectPropertyTracker::new();
        let mut mutable = ObjectProperties::new();
        mutable.push(ObjectProperty {
            prop_type,
            value: ObjectPropertyValue::VarInt(1),
        });
        // PRIOR_OBJECT_ID_GAP は object_id 以下でなければ別条件で拒否されるため object_id=10 を使う
        tracker
            .observe_decoded_object(10, 10, Some(&mutable))
            .unwrap_or_else(|e| {
                panic!("mutable のみの 1 個は受理されること: {prop_type:#x}: {e:?}")
            });

        // IMMUTABLE_PROPERTIES 内側のみ
        let mut tracker = ObjectPropertyTracker::new();
        let only_inner = properties_with_single_inner(ObjectProperty {
            prop_type,
            value: ObjectPropertyValue::VarInt(1),
        });
        tracker
            .observe_decoded_object(10, 10, Some(&only_inner))
            .unwrap_or_else(|e| panic!("内側のみの 1 個は受理されること: {prop_type:#x}: {e:?}"));
    }
}

/// PRIOR_GROUP_ID_GAP / PRIOR_OBJECT_ID_GAP を持たない Object は従来どおり受理される
#[test]
fn tracker_accepts_object_without_prior_gap() {
    let mut tracker = ObjectPropertyTracker::new();
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_OBJECT_ID_GAP,
        value: ObjectPropertyValue::VarInt(0),
    });
    tracker
        .observe_decoded_object(10, 0, Some(&props))
        .expect("gap を持たない Object は受理されること");
}

// ─── Property のスコープ違反 (draft-ietf-moq-transport-23 §8.4 / §12.1 条件 8) ───

/// Object scope のスコープ違反の検証
///
/// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties): "An endpoint that supports
/// a Property and receives it outside its scope (e.g. a Track-only Property as an Object
/// Property) MUST treat the Track as malformed" / §12.1 (Malformed Tracks) 条件 8。
/// Object 側の decode は受信時の意味検証として `MalformedTrack` を返し、
/// `ObjectProperties::encode` はローカル入力の検証として `ProtocolViolation` を返す。
mod property_scope {
    use super::*;
    use shiguredo_moqt::track_properties::{
        PROP_DEFAULT_PUBLISHER_GROUP_ORDER, PROP_DEFAULT_PUBLISHER_PRIORITY, PROP_DYNAMIC_GROUPS,
        PROP_MAX_CACHE_DURATION,
    };

    /// Object 専用の既知 Property を Object scope で検出したときの理由
    const TRACK_ONLY: &str = "Track-only property in Object scope";

    /// 型で昇順に並べた Property 列を delta encoding の KVP 列にする
    ///
    /// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): Type は直前の Type との
    /// 差分で符号化する。スコープ違反のフィクスチャは `ObjectProperties::encode` が拒否する
    /// ため、wire 表現を手組みする。
    fn kvp_sequence(entries: &[(u64, ObjectPropertyValue)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut prev_type = 0u64;
        for (prop_type, value) in entries {
            varint::encode(prop_type - prev_type, &mut out);
            match value {
                ObjectPropertyValue::VarInt(v) => varint::encode(*v, &mut out),
                ObjectPropertyValue::Bytes(bytes) => {
                    varint::encode(bytes.len() as u64, &mut out);
                    out.extend_from_slice(bytes);
                }
            }
            prev_type = *prop_type;
        }
        out
    }

    /// KVP 列を Properties Length 付きのブロックにする
    fn wrap(kvps: &[u8]) -> Vec<u8> {
        let mut block = Vec::new();
        varint::encode(kvps.len() as u64, &mut block);
        block.extend_from_slice(kvps);
        block
    }

    /// 偶数型 Property の KVP 生バイト列 (先頭の delta は型そのもの)
    fn even_kvp(prop_type: u64, value: u64) -> Vec<u8> {
        let mut kvps = Vec::new();
        varint::encode(prop_type, &mut kvps);
        varint::encode(value, &mut kvps);
        kvps
    }

    /// IMMUTABLE_PROPERTIES の内側の両スコープ型と未知型は受理される
    ///
    /// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties) は未知 Property の
    /// 転送を MUST とし、§16.8 (Properties) は "Endpoints MUST ignore unknown Property types"
    /// と定める。内側のスコープ規則は mutable リストと同じである
    /// (§10.7 (Immutable Properties))。
    #[test]
    fn immutable_inner_both_scope_and_unknown_accepted() {
        let inner = kvp_sequence(&[
            (0x02, ObjectPropertyValue::VarInt(100)), // OBJECT_DELIVERY_TIMEOUT (Track,Object)
            (0x06, ObjectPropertyValue::VarInt(200)), // SUBGROUP_DELIVERY_TIMEOUT (Track,Object)
            (0x08, ObjectPropertyValue::VarInt(90_000)), // TIMESCALE (Track,Object)
            (0x1000, ObjectPropertyValue::VarInt(1)), // 未知 (偶数型)
            (0x1001, ObjectPropertyValue::Bytes(vec![0xAB])), // 未知 (奇数型)
        ]);
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_IMMUTABLE_PROPERTIES,
            value: ObjectPropertyValue::Bytes(inner),
        });
        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("内側が正当な IMMUTABLE_PROPERTIES は encode できる");
        let (decoded, consumed) =
            ObjectProperties::decode(&buf).expect("内側の未知型と両スコープ型は受理すること");
        assert_eq!(consumed, buf.len());
        assert_eq!(decoded.as_slice().len(), 1);
    }

    /// Track 専用の既知 Property を Object scope で受信したら `MalformedTrack` になる
    ///
    /// draft-ietf-moq-transport-23 §16.8 (Properties) Table 15 の Track 専用型
    /// (MAX_CACHE_DURATION / DEFAULT_PUBLISHER_PRIORITY /
    /// DEFAULT_PUBLISHER_GROUP_ORDER / DYNAMIC_GROUPS) を網羅する。
    #[test]
    fn track_only_property_is_malformed() {
        for prop_type in [
            PROP_MAX_CACHE_DURATION,
            PROP_DEFAULT_PUBLISHER_PRIORITY,
            PROP_DEFAULT_PUBLISHER_GROUP_ORDER,
            PROP_DYNAMIC_GROUPS,
        ] {
            let buf = wrap(&even_kvp(prop_type, 1));
            assert_eq!(
                ObjectProperties::decode(&buf),
                Err(MessageError::MalformedTrack(TRACK_ONLY)),
                "{prop_type:#x} を Object scope の違反として拒否すること"
            );
        }
    }

    /// Object 専用の型 (Track 専用ではない) は引き続き受理される (非回帰)
    #[test]
    fn object_only_and_both_scope_properties_are_accepted() {
        let buf = wrap(&kvp_sequence(&[
            (0x02, ObjectPropertyValue::VarInt(100)), // OBJECT_DELIVERY_TIMEOUT
            (0x08, ObjectPropertyValue::VarInt(90_000)), // TIMESCALE
            (0x09, ObjectPropertyValue::Bytes(vec![0xAB])), // VIDEO_FRAME_MARKING
            (0x0C, ObjectPropertyValue::VarInt(1)),   // AUDIO_LEVEL
            (0x10, ObjectPropertyValue::VarInt(1)),   // TIMESTAMP
            (0x3C, ObjectPropertyValue::VarInt(1)),   // PRIOR_GROUP_ID_GAP
        ]));
        let (decoded, consumed) =
            ObjectProperties::decode(&buf).expect("Object scope の正当な型は受理すること");
        assert_eq!(consumed, buf.len());
        assert_eq!(decoded.as_slice().len(), 6);
    }

    /// 未知 Property と GREASE はスコープを推測して拒否しない
    ///
    /// draft-ietf-moq-transport-23 §16.8 (Properties): "Endpoints MUST ignore unknown
    /// Property types"。0x1000 と GREASE の 0x401D を Object scope で受理する。
    #[test]
    fn unknown_and_grease_properties_are_accepted() {
        let buf = wrap(&kvp_sequence(&[
            (0x1000, ObjectPropertyValue::VarInt(1)),
            (0x401D, ObjectPropertyValue::Bytes(vec![0xAB])),
        ]));
        assert!(
            ObjectProperties::decode(&buf).is_ok(),
            "未知 Property と GREASE 値は受理すること"
        );
    }

    /// IMMUTABLE_PROPERTIES の内側の Track 専用 Property も `MalformedTrack` になる
    ///
    /// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) は内側も Track or Object
    /// Property と対称に定義するため、同じスコープ規則を適用する。
    #[test]
    fn track_only_property_inside_immutable_is_malformed() {
        let inner = even_kvp(PROP_MAX_CACHE_DURATION, 1_000);
        let mut kvps = Vec::new();
        varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvps);
        varint::encode(inner.len() as u64, &mut kvps);
        kvps.extend_from_slice(&inner);
        let buf = wrap(&kvps);
        assert_eq!(
            ObjectProperties::decode(&buf),
            Err(MessageError::MalformedTrack(TRACK_ONLY))
        );
    }

    /// ローカル encode の Track 専用 Property は入力検証エラーになる
    #[test]
    fn encode_rejects_track_only_property() {
        for prop_type in [
            PROP_MAX_CACHE_DURATION,
            PROP_DEFAULT_PUBLISHER_PRIORITY,
            PROP_DEFAULT_PUBLISHER_GROUP_ORDER,
            PROP_DYNAMIC_GROUPS,
        ] {
            let mut props = ObjectProperties::new();
            props.push(ObjectProperty {
                prop_type,
                value: ObjectPropertyValue::VarInt(1),
            });
            let mut buf = Vec::new();
            assert_eq!(
                props.encode(&mut buf),
                Err(MessageError::ProtocolViolation(TRACK_ONLY)),
                "{prop_type:#x} の encode を入力検証エラーにすること"
            );
        }
    }

    /// IMMUTABLE_PROPERTIES の内側の Track 専用 Property も encode で拒否する
    ///
    /// decode 層は受信時の意味検証として `MalformedTrack` を返すが、encode はローカル入力の
    /// 検証であるため `ProtocolViolation` に写す (受信 Track の取消と混同しない)。
    #[test]
    fn encode_rejects_track_only_property_inside_immutable() {
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_IMMUTABLE_PROPERTIES,
            value: ObjectPropertyValue::Bytes(even_kvp(PROP_MAX_CACHE_DURATION, 1_000)),
        });
        let mut buf = Vec::new();
        assert_eq!(
            props.encode(&mut buf),
            Err(MessageError::ProtocolViolation(TRACK_ONLY))
        );
    }

    /// `ObjectProperties::decode_exact` 経由でも `MalformedTrack` が失われない
    ///
    /// data plane の取消経路は `ObjectPropertyTracker::observe_object` が使う
    /// `decode_exact` の戻り値の variant でセッション終了と cancel を分岐する。
    /// `ProtocolViolation` へ畳まないことを固定する。
    #[test]
    fn decode_exact_keeps_malformed_track() {
        let buf = wrap(&even_kvp(PROP_MAX_CACHE_DURATION, 1_000));
        let mut tracker = ObjectPropertyTracker::new();
        assert_eq!(
            tracker.observe_object(0, 0, Some(&buf)),
            Err(MessageError::MalformedTrack(TRACK_ONLY))
        );
    }
}

// ─── Property の多重可否 (draft-ietf-moq-transport-23 §8.4 / §12.1 条件 9) ───

/// Object scope の多重可否の検証
///
/// draft-ietf-moq-transport-23 §8.4 (Track and Object Properties): "A Track or Object MUST
/// NOT contain more than one instance of the Property." (Property の定義が複数を許す場合を
/// 除く) / §12.1 (Malformed Tracks) 条件 9。未知の Type は同節の "MUST allow multiple
/// instances of the Property" により複数インスタンスを保持して往復できる。単一に限られる
/// 既知 Type の重複は decode が `MalformedTrack`、ローカル入力の encode が
/// `ProtocolViolation` を返す。
mod property_multiplicity {
    use super::*;
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    /// 単一に限られる既知 Property が重複したときの理由
    const DUPLICATE: &str = "duplicate object property";

    /// 同じ型を delta=0 で繰り返す偶数型 Property の KVP 生バイト列
    fn repeated_even_kvp(prop_type: u64, values: &[u64]) -> Vec<u8> {
        let mut bytes = Vec::new();
        varint::encode(prop_type, &mut bytes);
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                // delta=0 で直前と同じ型を表す
                varint::encode(0, &mut bytes);
            }
            varint::encode(*value, &mut bytes);
        }
        bytes
    }

    /// 型で昇順に並べた Property 列を delta encoding の KVP 列にする
    fn kvp_sequence(entries: &[(u64, ObjectPropertyValue)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut prev_type = 0u64;
        for (prop_type, value) in entries {
            varint::encode(prop_type - prev_type, &mut out);
            match value {
                ObjectPropertyValue::VarInt(v) => varint::encode(*v, &mut out),
                ObjectPropertyValue::Bytes(bytes) => {
                    varint::encode(bytes.len() as u64, &mut out);
                    out.extend_from_slice(bytes);
                }
            }
            prev_type = *prop_type;
        }
        out
    }

    /// KVP 列を Properties Length 付きのブロックにする
    fn wrap(kvps: &[u8]) -> Vec<u8> {
        let mut block = Vec::new();
        varint::encode(kvps.len() as u64, &mut block);
        block.extend_from_slice(kvps);
        block
    }

    /// 未知の Type の同値・異値の複数インスタンスが lossless に往復すること
    #[test]
    fn unknown_duplicate_types_roundtrip_losslessly() {
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: 0x1000,
            value: ObjectPropertyValue::VarInt(7),
        });
        props.push(ObjectProperty {
            prop_type: 0x1000,
            value: ObjectPropertyValue::VarInt(8),
        });
        props.push(ObjectProperty {
            prop_type: 0x1001,
            value: ObjectPropertyValue::Bytes(vec![0xAA]),
        });
        props.push(ObjectProperty {
            prop_type: 0x1001,
            value: ObjectPropertyValue::Bytes(vec![0xBB]),
        });
        props.push(ObjectProperty {
            prop_type: 0x1001,
            value: ObjectPropertyValue::Bytes(vec![0xBB]),
        });

        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("未知 Type の重複は encode できること");
        let (decoded, consumed) =
            ObjectProperties::decode(&buf).expect("未知 Type の重複は decode できること");
        assert_eq!(consumed, buf.len());
        assert_eq!(
            decoded, props,
            "未知 Type の同値・異値の複数インスタンスが入力順のまま往復すること"
        );
        assert_eq!(decoded.validate(), Ok(()), "多重違反にならないこと");
        assert_eq!(
            decoded.find_varint(0x1000),
            Some(7),
            "重複した未知 Type は最初のインスタンスを返すこと"
        );

        // 受信した直列化を再 encode しても同じインスタンス列に戻ること
        let mut reencoded = Vec::new();
        decoded
            .encode(&mut reencoded)
            .expect("decode した未知 Type の重複を再 encode できること");
        let (twice, consumed) =
            ObjectProperties::decode(&reencoded).expect("再 encode した直列化を decode できること");
        assert_eq!(consumed, reencoded.len());
        assert_eq!(twice, props, "再 encode しても lossless であること");
    }

    /// 単一に限られる既知 Type の重複は MalformedTrack として報告される
    #[test]
    fn decode_reports_duplicate_known_type_as_malformed_track() {
        let buf = wrap(&repeated_even_kvp(PROP_PRIOR_GROUP_ID_GAP, &[1, 2]));
        assert_eq!(
            ObjectProperties::decode(&buf),
            Err(MessageError::MalformedTrack(DUPLICATE))
        );
    }

    /// `ObjectProperties::decode_exact` 経由でも多重違反の `MalformedTrack` が失われない
    #[test]
    fn decode_exact_keeps_malformed_track_for_duplicate() {
        let buf = wrap(&repeated_even_kvp(PROP_PRIOR_GROUP_ID_GAP, &[1, 2]));
        let mut tracker = ObjectPropertyTracker::new();
        assert_eq!(
            tracker.observe_object(0, 0, Some(&buf)),
            Err(MessageError::MalformedTrack(DUPLICATE))
        );
    }

    /// mutable リストと IMMUTABLE_PROPERTIES の内側にまたがる重複も検出する
    ///
    /// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) は、複数の値を許す Property に
    /// 限り同じ型を両方に置けると定める。単一の型を両方に置くと 2 インスタンスである。
    #[test]
    fn duplicate_across_mutable_and_immutable_is_malformed() {
        // 0x02 (OBJECT_DELIVERY_TIMEOUT, Track and Object) を mutable と内側の両方に置く
        let kvps = kvp_sequence(&[
            (0x02, ObjectPropertyValue::VarInt(1)),
            (
                PROP_IMMUTABLE_PROPERTIES,
                ObjectPropertyValue::Bytes(repeated_even_kvp(0x02, &[2])),
            ),
        ]);
        let buf = wrap(&kvps);
        assert_eq!(
            ObjectProperties::decode(&buf),
            Err(MessageError::MalformedTrack(DUPLICATE))
        );
    }

    /// IMMUTABLE_PROPERTIES が複数あると MalformedTrack になる
    #[test]
    fn duplicate_immutable_properties_are_malformed() {
        let kvps = kvp_sequence(&[
            (
                PROP_IMMUTABLE_PROPERTIES,
                ObjectPropertyValue::Bytes(Vec::new()),
            ),
            (
                PROP_IMMUTABLE_PROPERTIES,
                ObjectPropertyValue::Bytes(Vec::new()),
            ),
        ]);
        let buf = wrap(&kvps);
        assert_eq!(
            ObjectProperties::decode(&buf),
            Err(MessageError::MalformedTrack(DUPLICATE))
        );
    }

    /// IMMUTABLE_PROPERTIES の内側の未知 Type の重複を受理し、生バイト列を書き換えないこと
    #[test]
    fn unknown_duplicates_inside_immutable_are_accepted_and_bytes_are_kept() {
        let inner = repeated_even_kvp(0x1000, &[3, 3]);
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: 0x06,
            value: ObjectPropertyValue::VarInt(1),
        });
        props.push(ObjectProperty {
            prop_type: PROP_IMMUTABLE_PROPERTIES,
            value: ObjectPropertyValue::Bytes(inner.clone()),
        });
        assert_eq!(
            props.validate(),
            Ok(()),
            "既知 Type は mutable に 1 つ、未知 Type は内側に複数あり、多重違反にならないこと"
        );

        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("未知 Type の重複を含む IMMUTABLE は encode できること");
        let (decoded, consumed) = ObjectProperties::decode(&buf)
            .expect("未知 Type の重複を含む IMMUTABLE は decode できること");
        assert_eq!(consumed, buf.len());
        assert_eq!(
            decoded.immutable_properties(),
            Some(inner.as_slice()),
            "受信した IMMUTABLE の生バイト列を書き換えないこと"
        );
        assert_eq!(decoded.validate(), Ok(()));
    }

    /// ローカル encode は IMMUTABLE をまたぐ既知 Type の重複を入力検証エラーにする
    #[test]
    fn encode_rejects_duplicate_known_type_across_immutable() {
        let mut props = ObjectProperties::new();
        // 0x02 (OBJECT_DELIVERY_TIMEOUT) は Track と Object の両スコープなので、
        // スコープ違反ではなく多重違反だけを検出させる
        props.push(ObjectProperty {
            prop_type: 0x02,
            value: ObjectPropertyValue::VarInt(128),
        });
        props.push(ObjectProperty {
            prop_type: PROP_IMMUTABLE_PROPERTIES,
            value: ObjectPropertyValue::Bytes(repeated_even_kvp(0x02, &[1])),
        });
        let mut buf = Vec::new();
        assert_eq!(
            props.encode(&mut buf),
            Err(MessageError::ProtocolViolation(DUPLICATE))
        );
    }

    /// ローカル encode は既知 Type の重複を入力検証エラーにする
    #[test]
    fn encode_rejects_duplicate_known_type() {
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_PRIOR_OBJECT_ID_GAP,
            value: ObjectPropertyValue::VarInt(1),
        });
        props.push(ObjectProperty {
            prop_type: PROP_PRIOR_OBJECT_ID_GAP,
            value: ObjectPropertyValue::VarInt(2),
        });
        let mut buf = Vec::new();
        assert_eq!(
            props.encode(&mut buf),
            Err(MessageError::ProtocolViolation(DUPLICATE))
        );
    }
}

mod codec_string {
    use super::*;
    use shiguredo_moqt::loc::PROP_CODEC_STRING;

    /// Object Properties から CODEC_STRING (0x11) の値を取得する
    fn codec_string_bytes(props: &ObjectProperties) -> Option<&[u8]> {
        props.as_slice().iter().find_map(|p| {
            if p.prop_type != PROP_CODEC_STRING {
                return None;
            }
            match &p.value {
                ObjectPropertyValue::Bytes(b) => Some(b.as_slice()),
                ObjectPropertyValue::VarInt(_) => None,
            }
        })
    }

    /// 最上位の CODEC_STRING (0x11) を任意のバイト列で持つ Object Properties wire を組み立てる
    ///
    /// encode は不正な UTF-8 を拒否するため、decode の検証用に入力を直接組み立てる。
    fn wire_with_top_level_codec_string(value: &[u8]) -> Vec<u8> {
        let mut kvp = Vec::new();
        varint::encode(PROP_CODEC_STRING, &mut kvp);
        varint::encode(value.len() as u64, &mut kvp);
        kvp.extend_from_slice(value);

        let mut wire = Vec::new();
        varint::encode(kvp.len() as u64, &mut wire);
        wire.extend_from_slice(&kvp);
        wire
    }

    /// IMMUTABLE_PROPERTIES (0x0B) の内側に CODEC_STRING を任意のバイト列で持つ wire
    fn wire_with_inner_codec_string(value: &[u8]) -> Vec<u8> {
        let mut inner = Vec::new();
        varint::encode(PROP_CODEC_STRING, &mut inner);
        varint::encode(value.len() as u64, &mut inner);
        inner.extend_from_slice(value);

        let mut kvp = Vec::new();
        varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvp);
        varint::encode(inner.len() as u64, &mut kvp);
        kvp.extend_from_slice(&inner);

        let mut wire = Vec::new();
        varint::encode(kvp.len() as u64, &mut wire);
        wire.extend_from_slice(&kvp);
        wire
    }

    #[test]
    fn codec_string_top_level_roundtrip() {
        // Object scope の CODEC_STRING (0x11) を最上位に構築・取得できること。
        let codec = "av01.0.04M.08";
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_CODEC_STRING,
            value: ObjectPropertyValue::Bytes(codec.as_bytes().to_vec()),
        });
        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("正当な CODEC_STRING の encode は成功する");
        let (decoded, consumed) =
            ObjectProperties::decode(&buf).expect("正当な CODEC_STRING の decode は成功する");
        assert_eq!(consumed, buf.len());
        assert_eq!(
            codec_string_bytes(&decoded),
            Some(codec.as_bytes()),
            "最上位の CODEC_STRING を取得できること"
        );
    }

    #[test]
    fn codec_string_inside_immutable_properties_roundtrip() {
        // IMMUTABLE_PROPERTIES の内側だけに CODEC_STRING を置いても構築 / decode でき、
        // 内側の KVP 列と、Track スコープの codec_string で文字列として取得できること。
        let codec = "vp09.00.10.08";
        let mut inner = ObjectProperties::new();
        inner.push(ObjectProperty {
            prop_type: PROP_CODEC_STRING,
            value: ObjectPropertyValue::Bytes(codec.as_bytes().to_vec()),
        });
        let mut inner_buf = Vec::new();
        inner
            .encode(&mut inner_buf)
            .expect("内側の CODEC_STRING の encode は成功する");
        let (_, length_field_len) =
            varint::decode(&inner_buf).expect("Properties Length を読めること");
        let inner_kvp = inner_buf[length_field_len..].to_vec();

        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_IMMUTABLE_PROPERTIES,
            value: ObjectPropertyValue::Bytes(inner_kvp.clone()),
        });
        let mut buf = Vec::new();
        props
            .encode(&mut buf)
            .expect("IMMUTABLE_PROPERTIES を含む encode は成功する");
        let (decoded, _) =
            ObjectProperties::decode(&buf).expect("IMMUTABLE_PROPERTIES を含む decode は成功する");
        // ObjectProperties は IMMUTABLE_PROPERTIES の内側を Bytes として保持するため、
        // 内側の KVP 列が往復で変わらないことを固定する。
        assert_eq!(
            decoded.as_slice().first().and_then(|p| match &p.value {
                ObjectPropertyValue::Bytes(b) => Some(b.as_slice()),
                ObjectPropertyValue::VarInt(_) => None,
            }),
            Some(inner_kvp.as_slice()),
            "IMMUTABLE_PROPERTIES の内側のバイト列を保持すること"
        );
        assert_eq!(
            codec_string_bytes(&decoded),
            None,
            "外側には 0x11 が無いこと"
        );
        // ObjectProperties は bytes 型の型付き accessor を持たないため、同じ wire を
        // LocProperties で decode して文字列として取得できることを固定する (KVP 形式は共通)。
        let loc_wire = wire_with_inner_codec_string(codec.as_bytes());
        let (loc_props, _) = shiguredo_moqt::loc::LocProperties::decode(&loc_wire)
            .expect("同じ wire は LocProperties として decode できること");
        assert_eq!(
            loc_props.codec_string(),
            Ok(Some(codec)),
            "IMMUTABLE_PROPERTIES の内側の CODEC_STRING を文字列として取得できること"
        );
    }

    #[test]
    fn codec_string_invalid_utf8_rejected_on_decode() {
        // 最上位の CODEC_STRING が不正な UTF-8 なら、Object Properties の decode も
        // MALFORMED_KEY_VALUE (MalformedKeyValue) で拒否すること。
        let wire = wire_with_top_level_codec_string(&[0xFF, 0xFE]);
        assert!(matches!(
            ObjectProperties::decode(&wire),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn codec_string_invalid_utf8_inside_immutable_rejected_on_decode() {
        // IMMUTABLE_PROPERTIES の内側の CODEC_STRING の不正 UTF-8 も decode で拒否すること。
        let wire = wire_with_inner_codec_string(&[0x80]);
        assert!(matches!(
            ObjectProperties::decode(&wire),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn codec_string_invalid_utf8_rejected_on_encode() {
        // ローカル入力の encode でも、最上位と IMMUTABLE_PROPERTIES 内側の不正 UTF-8 を
        // 拒否すること。
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_CODEC_STRING,
            value: ObjectPropertyValue::Bytes(vec![0xFF]),
        });
        let mut buf = Vec::new();
        assert!(matches!(
            props.encode(&mut buf),
            Err(MessageError::MalformedKeyValue(_))
        ));

        let mut inner = Vec::new();
        varint::encode(PROP_CODEC_STRING, &mut inner);
        varint::encode(1, &mut inner);
        inner.push(0xFF);
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_IMMUTABLE_PROPERTIES,
            value: ObjectPropertyValue::Bytes(inner),
        });
        let mut buf = Vec::new();
        assert!(matches!(
            props.encode(&mut buf),
            Err(MessageError::MalformedKeyValue(_))
        ));
    }

    #[test]
    fn codec_string_varint_value_rejected_on_encode() {
        // CODEC_STRING は奇数型 (長さ付きバイト列) であるため、VarInt 値での encode は
        // 型と値形式の不一致として ProtocolViolation で拒否されること。
        let mut props = ObjectProperties::new();
        props.push(ObjectProperty {
            prop_type: PROP_CODEC_STRING,
            value: ObjectPropertyValue::VarInt(1),
        });
        let mut buf = Vec::new();
        assert!(matches!(
            props.encode(&mut buf),
            Err(MessageError::ProtocolViolation(_))
        ));
    }

    #[test]
    fn duplicate_codec_string_is_malformed_track() {
        // CODEC_STRING を既知の単一インスタンス型として扱うため、重複は受信経路で
        // MalformedTrack (decode の validate) / ローカル encode で ProtocolViolation。
        let mut wire = Vec::new();
        let mut kvp = Vec::new();
        for (index, codec) in [b"av01".as_slice(), b"vp09".as_slice()]
            .into_iter()
            .enumerate()
        {
            // 1 個目は 0x11 の delta、2 個目は delta=0 で同じ型を表す
            if index == 0 {
                varint::encode(PROP_CODEC_STRING, &mut kvp);
            } else {
                varint::encode(0, &mut kvp);
            }
            varint::encode(codec.len() as u64, &mut kvp);
            kvp.extend_from_slice(codec);
        }
        varint::encode(kvp.len() as u64, &mut wire);
        wire.extend_from_slice(&kvp);
        assert!(matches!(
            ObjectProperties::decode(&wire),
            Err(MessageError::MalformedTrack(_))
        ));

        let mut props = ObjectProperties::new();
        for codec in [b"av01".as_slice(), b"vp09".as_slice()] {
            props.push(ObjectProperty {
                prop_type: PROP_CODEC_STRING,
                value: ObjectPropertyValue::Bytes(codec.to_vec()),
            });
        }
        let mut buf = Vec::new();
        assert!(matches!(
            props.encode(&mut buf),
            Err(MessageError::ProtocolViolation(_))
        ));
    }
}

/// `ObjectPropertyTracker::observe_object` の入れ子 IMMUTABLE_PROPERTIES は MalformedTrack
///
/// draft-ietf-moq-transport-23 §10.7 (Immutable Properties) は IMMUTABLE_PROPERTIES の内側に
/// 別の IMMUTABLE_PROPERTIES を含む Track を malformed (§12.1 (Malformed Tracks)) と定める。
/// `decode_exact` は `MalformedTrack` を `ProtocolViolation` へ畳まず透過するため、
/// Tracker 経由でも分類が保たれる。
#[test]
fn tracker_observe_object_nested_immutable_is_malformed_track() {
    // 外側 IMMUTABLE_PROPERTIES の中に IMMUTABLE_PROPERTIES を置く (Length=4)
    let bytes = [0x04u8, 0x0B, 0x02, 0x0B, 0x00];
    let mut tracker = ObjectPropertyTracker::new();
    let err = tracker
        .observe_object(0, 0, Some(&bytes))
        .expect_err("入れ子 IMMUTABLE_PROPERTIES は拒否されること");
    assert!(
        matches!(err, MessageError::MalformedTrack(_)),
        "observe_object は MalformedTrack を返すこと: {err:?}"
    );
}

/// encode の KVP 値長 65535 バイト超は FieldLengthExceeded
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure): 値長が 2^16-1 バイトを
/// 超える場合は FIELD_LENGTH_EXCEEDED で閉じる。decode と同じ variant に揃える。
#[test]
fn encode_rejects_value_over_65535_as_field_length_exceeded() {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: 0x09, // 奇数型 (VIDEO_FRAME_MARKING) は Length 付きバイト列
        value: ObjectPropertyValue::Bytes(vec![0x01; 65536]),
    });
    let mut buf = Vec::new();
    assert!(
        matches!(
            props.encode(&mut buf),
            Err(MessageError::FieldLengthExceeded(_))
        ),
        "65535 バイトを超える値は FieldLengthExceeded になること"
    );
}

/// IMMUTABLE_PROPERTIES の内側の Audio Level 値域違反は encode でも拒否する
///
/// draft-ietf-moq-transport-23 §8.3 (Key-Value-Pair Structure) の MALFORMED_KEY_VALUE と
/// draft-ietf-moq-loc-05 §2.3.3.2 (Audio Level) の 8 bit 制約を、ローカル入力の encode でも
/// 適用する。malformed な直列化を生成しないことを固定する。
#[test]
fn encode_rejects_invalid_inner_audio_level() {
    let mut inner = Vec::new();
    varint::encode(PROP_AUDIO_LEVEL, &mut inner);
    varint::encode(256, &mut inner);

    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });
    let mut buf = Vec::new();
    assert!(
        matches!(
            props.encode(&mut buf),
            Err(MessageError::MalformedKeyValue(_))
        ),
        "内側の Audio Level 値域違反は MalformedKeyValue になること"
    );
}

/// MSF_COMPRESSION (0x78) の Object Property を往復できること
#[test]
fn msf_compression_object_property_roundtrip() {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut buf = Vec::new();
    props
        .encode(&mut buf)
        .expect("正当なテスト入力の encode は成功する");
    let (decoded, consumed) =
        ObjectProperties::decode(&buf).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(consumed, buf.len());
    assert_eq!(decoded.msf_compression(), Some(1));
    assert_eq!(ObjectProperties::new().msf_compression(), None);
}

/// Object Properties の KVP 宣言 Length 超過は MALFORMED_KEY_VALUE として扱う
///
/// Properties Length で内側ブロックの境界が確定しているため、公開 decode でも
/// decode_exact (ObjectPropertyTracker::observe_object) でも同じ分類になることを固定する。
#[test]
fn object_properties_inner_kvp_length_overflow_is_malformed_key_value() {
    // Properties Length=2, inner=[delta=3 (未知の奇数 Type), Length=5 (残り 0 バイト)]
    let mut kvps = Vec::new();
    varint::encode(3, &mut kvps);
    varint::encode(5, &mut kvps);
    let block = object_properties_block(&kvps);

    assert!(
        matches!(
            ObjectProperties::decode(&block),
            Err(MessageError::MalformedKeyValue(_))
        ),
        "ObjectProperties::decode も宣言 Length 超過を MalformedKeyValue にすること"
    );
    let mut tracker = ObjectPropertyTracker::new();
    assert!(
        matches!(
            tracker.observe_object(0, 0, Some(&block)),
            Err(MessageError::MalformedKeyValue(_))
        ),
        "decode_exact を使う observe_object も MalformedKeyValue にすること"
    );

    // 既知の奇数 Type (IMMUTABLE_PROPERTIES) でも同じ
    let mut kvps = Vec::new();
    varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvps);
    varint::encode(5, &mut kvps);
    let block = object_properties_block(&kvps);
    assert!(matches!(
        ObjectProperties::decode(&block),
        Err(MessageError::MalformedKeyValue(_))
    ));

    // 同じ KVP バイト列を Track Properties として decode した場合と分類が一致する
    let mut kvps = Vec::new();
    varint::encode(3, &mut kvps);
    varint::encode(5, &mut kvps);
    assert!(matches!(
        shiguredo_moqt::track_properties::TrackProperties::decode(&kvps),
        Err(MessageError::MalformedKeyValue(_))
    ));
}

/// 外側の Properties Length 不足・余分バイト・内側 varint 途中終端の既存分類を維持する
#[test]
fn object_properties_framing_errors_keep_existing_classification() {
    // 外側 Properties Length=5 がバッファ (2 バイト) を超える
    let outer_short = [0x05, 0x03, 0x01];
    assert!(matches!(
        ObjectProperties::decode(&outer_short),
        Err(MessageError::UnexpectedEof)
    ));
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&outer_short)),
        Err(MessageError::MalformedObject(_))
    ));

    // 有効な Properties Length=0 の後に余分な 1 バイト
    let trailing = [0x00, 0xAA];
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&trailing)),
        Err(MessageError::MalformedObject(_))
    ));

    // 内側 KVP の宣言 Length 超過と外側の余分バイトが同時に当てはまる場合は
    // 内側ブロックの KVP 検証を優先する
    let priority = [0x02, 0x03, 0x05, 0xAA];
    assert!(matches!(
        ObjectProperties::decode(&priority),
        Err(MessageError::MalformedKeyValue(_))
    ));
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&priority)),
        Err(MessageError::MalformedKeyValue(_))
    ));

    // 偶数 Type の Value varint 途中終端
    let even_truncated = [0x02, 0x3C, 0x80];
    assert!(matches!(
        ObjectProperties::decode(&even_truncated),
        Err(MessageError::UnexpectedEof)
    ));
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&even_truncated)),
        Err(MessageError::MalformedObject(_))
    ));

    // 奇数 Type の Length varint 途中終端
    let odd_length_truncated = [0x02, 0x0B, 0x80];
    assert!(matches!(
        ObjectProperties::decode(&odd_length_truncated),
        Err(MessageError::UnexpectedEof)
    ));
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&odd_length_truncated)),
        Err(MessageError::MalformedObject(_))
    ));

    // Delta Type varint の途中終端
    let delta_truncated = [0x01, 0x80];
    assert!(matches!(
        ObjectProperties::decode(&delta_truncated),
        Err(MessageError::UnexpectedEof)
    ));
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&delta_truncated)),
        Err(MessageError::MalformedObject(_))
    ));
}

/// IMMUTABLE_PROPERTIES の内側 KVP Length 超過と Value Length 上限の分類
#[test]
fn object_properties_immutable_inner_length_and_field_limit() {
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    // 内側 KVP: delta=3 (奇数 Type), Length=5, 実体なし
    let inner = vec![0x03, 0x05];
    let mut kvps = Vec::new();
    varint::encode(PROP_IMMUTABLE_PROPERTIES, &mut kvps);
    varint::encode(inner.len() as u64, &mut kvps);
    kvps.extend_from_slice(&inner);
    let block = object_properties_block(&kvps);
    assert!(
        matches!(
            ObjectProperties::decode(&block),
            Err(MessageError::MalformedKeyValue(_))
        ),
        "IMMUTABLE_PROPERTIES 内側の KVP Length 超過も MalformedKeyValue にすること"
    );
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&block)),
        Err(MessageError::MalformedKeyValue(_))
    ));

    // ローカル encode の内側検証も同じ分類になる
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });
    let mut buf = Vec::new();
    let encode_err = props
        .encode(&mut buf)
        .expect_err("内側の KVP Length 超過は encode でも拒否されること");
    assert!(
        matches!(encode_err, MessageError::MalformedKeyValue(_)),
        "内側の KVP Length 超過は MalformedKeyValue になること: {encode_err:?}"
    );

    // 値長 65,536 は FIELD_LENGTH_EXCEEDED のまま
    let mut kvps = Vec::new();
    varint::encode(3, &mut kvps);
    varint::encode(65536, &mut kvps);
    let block = object_properties_block(&kvps);
    assert!(matches!(
        ObjectProperties::decode(&block),
        Err(MessageError::FieldLengthExceeded(_))
    ));
    let mut tracker = ObjectPropertyTracker::new();
    assert!(matches!(
        tracker.observe_object(0, 0, Some(&block)),
        Err(MessageError::FieldLengthExceeded(_))
    ));
}

/// encode ではトップレベルの Value Length 超過が内側 KVP の書式エラーより優先される
#[test]
fn object_properties_encode_prefers_top_level_field_length_exceeded() {
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    // 内側先頭は KVP Length 超過 (宣言 Length 65535 > 残り) かつ Bytes 全体が 65,536 バイト
    let mut inner = vec![0x03];
    varint::encode(65535, &mut inner);
    inner.resize(65536, 0x00);
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });
    let mut buf = Vec::new();
    assert!(matches!(
        props.encode(&mut buf),
        Err(MessageError::FieldLengthExceeded(_))
    ));
}

/// 偶数 Type の Bytes 値は長さ超過ではなく型と値の不一致として拒否する
#[test]
fn object_properties_encode_even_type_bytes_is_protocol_violation() {
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: 0x3C,
        value: ObjectPropertyValue::Bytes(vec![0x00; 65536]),
    });
    let mut buf = Vec::new();
    assert!(matches!(
        props.encode(&mut buf),
        Err(MessageError::ProtocolViolation(_))
    ));
}

/// Object Properties ブロックの wire 表現を作る
fn object_properties_block(kvps: &[u8]) -> Vec<u8> {
    let mut block = Vec::new();
    varint::encode(kvps.len() as u64, &mut block);
    block.extend_from_slice(kvps);
    block
}

/// encode の IMMUTABLE_PROPERTIES 内側でも Value Length 65,536 は FieldLengthExceeded
#[test]
fn object_properties_encode_immutable_inner_length_limit() {
    use shiguredo_moqt::track_properties::PROP_IMMUTABLE_PROPERTIES;

    let mut inner = Vec::new();
    varint::encode(3, &mut inner);
    varint::encode(65536, &mut inner);
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });
    let mut buf = Vec::new();
    assert!(matches!(
        props.encode(&mut buf),
        Err(MessageError::FieldLengthExceeded(_))
    ));
}

/// IMMUTABLE_PROPERTIES の後に push した mutable の値が優先されること
///
/// 索引を push 順で上書きすると、後から積んだ mutable が内側の値に負ける退行が起きる。
/// mutable リスト優先の規則 (draft-ietf-moq-transport-23 §10.7) を固定する。
#[test]
fn mutable_property_pushed_after_immutable_takes_precedence() {
    // 内側 KVP: PROP_PRIOR_GROUP_ID_GAP (0x3C) = 7
    let inner = vec![0x3C, 0x07];
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner),
    });
    // 後から mutable 側へ同じ型の値を積む
    props.push(ObjectProperty {
        prop_type: PROP_PRIOR_GROUP_ID_GAP,
        value: ObjectPropertyValue::VarInt(9),
    });
    assert_eq!(
        props.prior_group_id_gap(),
        Some(9),
        "push 順に関係なく mutable リストの値を優先すること"
    );
}

/// IMMUTABLE_PROPERTIES が複数ある場合、最初の 0x0B の内側だけを探索すること
///
/// 0x0B は単一に限られるが、push で重複を積んだ防御的な入力でも最初の内側だけを使う
/// (decode は重複を MalformedTrack で拒否する)。
#[test]
fn find_varint_uses_only_first_immutable_properties() {
    let first_inner = vec![0x3C, 0x07];
    let second_inner = vec![0x3C, 0x09];
    let mut props = ObjectProperties::new();
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(first_inner),
    });
    props.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(second_inner),
    });
    assert_eq!(
        props.prior_group_id_gap(),
        Some(7),
        "最初の IMMUTABLE_PROPERTIES の内側だけを探索すること"
    );
}
