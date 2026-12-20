#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

use shiguredo_moqt::message_parameter::{
    MessageParameter, MessageParameterValue, MessageParameters, PARAM_TRACK_PROPERTY_FILTER,
};
use shiguredo_moqt::object_properties::{
    ObjectProperties, ObjectProperty, ObjectPropertyValue,
};
use shiguredo_moqt::track_properties::{
    PROP_IMMUTABLE_PROPERTIES, TrackProperties, TrackProperty, TrackPropertyValue,
};
use shiguredo_moqt::varint;

/// プロパティフィルタと IMMUTABLE_PROPERTIES の負荷を制御する入力
#[derive(Arbitrary, Debug)]
struct Input {
    filter_count: u8,
    range_count: u8,
    inner_count: u16,
    set_id: u8,
    property_type: u16,
    matched_value: u16,
    duplicate_set: bool,
}

// 多数の TRACK_PROPERTY_FILTER と多数の IMMUTABLE 内側プロパティを生成し、
// track_property_filter_passes / ObjectProperties::find_varint / validate が panic しないこと、
// および decode 時にキャッシュされた内側プロパティが検索できることを fuzz する。
fuzz_target!(|input: Input| {
    let filter_count = usize::from(input.filter_count % 32);
    let range_count = usize::from(input.range_count % 16);
    let inner_count = usize::from(input.inner_count % 512);
    let property_type = u64::from(input.property_type & !1) % 64;
    let matched_value = u64::from(input.matched_value % 1024);

    // IMMUTABLE の内側 KVP 列を TrackProperties で組み立ててエンコードする
    let mut inner = TrackProperties::new();
    for index in 0..inner_count {
        inner.push(TrackProperty {
            prop_type: property_type,
            value: TrackPropertyValue::VarInt(matched_value + index as u64),
        });
    }
    let mut inner_bytes = Vec::new();
    // property_type が Track scope で禁止される型 (Object 専用の既知型など) になる場合がある。
    // encode が拒否したら内側を空にして、検証エラーでも panic しないことを確認する。
    if inner.encode(&mut inner_bytes).is_err() {
        inner_bytes.clear();
    }

    // IMMUTABLE_PROPERTIES を持つ TrackProperties
    let mut track_properties = TrackProperties::new();
    track_properties.push(TrackProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: TrackPropertyValue::Bytes(inner_bytes.clone()),
    });
    let _ = track_properties.find_varint(property_type);
    let _ = track_properties.unknown_mandatory_types();

    // IMMUTABLE_PROPERTIES を持つ ObjectProperties を push 経由で作る
    let mut object = ObjectProperties::new();
    object.push(ObjectProperty {
        prop_type: PROP_IMMUTABLE_PROPERTIES,
        value: ObjectPropertyValue::Bytes(inner_bytes),
    });
    let _ = object.find_varint(property_type);
    let _ = object.validate();

    // 多数の TRACK_PROPERTY_FILTER を組み立てる
    let mut parameters = MessageParameters::new();
    for filter in 0..filter_count {
        let mut bytes = Vec::new();
        // SetID (8 ビット)
        let set_id = if input.duplicate_set {
            input.set_id
        } else {
            input.set_id.wrapping_add(filter as u8)
        };
        bytes.push(set_id);
        // Property Type (vi64)
        varint::encode(property_type, &mut bytes);
        // Range: 直前 End からの Start デルタ、Start からの End デルタ
        let mut previous_end = 0_u64;
        for range in 0..range_count {
            let start = previous_end + (range as u64 % 4);
            let end = start + (matched_value % 8);
            varint::encode(start - previous_end, &mut bytes);
            varint::encode(end - start, &mut bytes);
            previous_end = end;
        }
        parameters.push(MessageParameter {
            param_type: PARAM_TRACK_PROPERTY_FILTER,
            value: MessageParameterValue::LengthPrefixed(bytes),
        });
    }
    let _ = parameters.track_property_filter_passes(&track_properties);
    let _ = parameters.range_filter_sets(PARAM_TRACK_PROPERTY_FILTER);

    // encode / decode の往復も通す
    let mut encoded = Vec::new();
    if parameters.encode(&mut encoded).is_ok()
        && let Ok((decoded, _)) = MessageParameters::decode(&encoded)
    {
        let _ = decoded.track_property_filter_passes(&track_properties);
    }
});
