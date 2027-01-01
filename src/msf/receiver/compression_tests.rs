//! msf receiver の compression の単体テスト

use super::*;

/// Gzip signal の catalog Object をデコードできること
#[test]
fn decode_with_compression_reads_gzip_catalog() {
    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::Gzip)
        .expect("catalog を gzip 圧縮できること");
    let object = MsfCatalogObject::decode_with_compression(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
        MsfCompression::Gzip,
        "",
    )
    .expect("Gzip signal の catalog をデコードできること");
    assert_eq!(object.document, document);
}

/// Object Properties の Gzip signal で catalog をデコードできること
#[test]
fn decode_with_object_properties_reads_gzip_catalog() {
    use crate::object_properties::{ObjectProperty, ObjectPropertyValue};
    use crate::track_properties::PROP_MSF_COMPRESSION;

    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::Gzip)
        .expect("catalog を gzip 圧縮できること");
    let mut properties = ObjectProperties::new();
    properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(1),
    });
    let mut property_bytes = Vec::new();
    properties
        .encode(&mut property_bytes)
        .expect("Object Properties をエンコードできること");
    let object = MsfCatalogObject::decode_with_object_properties(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
        Some(&property_bytes),
        None,
        "",
    )
    .expect("Object Property の Gzip signal でデコードできること");
    assert_eq!(object.document, document);
}

/// Object Properties が無い gzip catalog は signal なしとして拒否すること
#[test]
fn decode_with_object_properties_rejects_gzip_without_signal() {
    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::Gzip)
        .expect("catalog を gzip 圧縮できること");
    MsfCatalogObject::decode_with_object_properties(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
        None,
        None,
        "",
    )
    .expect_err("signal なしの gzip は catalog として受理しないこと");
}

/// Object Properties の未サポート値は拒否すること
#[test]
fn decode_with_object_properties_rejects_unsupported_value() {
    use crate::object_properties::{ObjectProperty, ObjectPropertyValue};
    use crate::track_properties::PROP_MSF_COMPRESSION;

    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::None)
        .expect("非圧縮でエンコードできること");
    let mut properties = ObjectProperties::new();
    properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(2),
    });
    let mut property_bytes = Vec::new();
    properties
        .encode(&mut property_bytes)
        .expect("Object Properties をエンコードできること");
    MsfCatalogObject::decode_with_object_properties(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
        Some(&property_bytes),
        None,
        "",
    )
    .expect_err("未サポートの値は拒否すること");
}

/// Track Property の Gzip signal で catalog をデコードできること
#[test]
fn decode_with_object_properties_reads_track_gzip() {
    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::Gzip)
        .expect("catalog を gzip 圧縮できること");
    let object = MsfCatalogObject::decode_with_object_properties(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
        None,
        Some(MsfCompression::Gzip),
        "",
    )
    .expect("Track Property の Gzip signal でデコードできること");
    assert_eq!(object.document, document);
}

/// Track Property と Object Property の併用は §12.1 の MUST NOT として拒否すること
#[test]
fn object_property_and_track_property_together_are_rejected() {
    use crate::object_properties::{ObjectProperty, ObjectPropertyValue};
    use crate::track_properties::PROP_MSF_COMPRESSION;

    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::None)
        .expect("非圧縮でエンコードできること");
    let mut properties = ObjectProperties::new();
    properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(0),
    });
    let mut property_bytes = Vec::new();
    properties
        .encode(&mut property_bytes)
        .expect("Object Properties をエンコードできること");
    assert_eq!(
        MsfCatalogObject::decode_with_object_properties(
            Location {
                group_id: 1,
                object_id: 0,
            },
            &encoded,
            Some(&property_bytes),
            Some(MsfCompression::Gzip),
            "",
        ),
        Err(MessageError::MalformedTrack(
            "track and object MSF_COMPRESSION are both set"
        ))
    );
}

/// 非圧縮の catalog Object を decode できること
#[test]
fn decode_reads_uncompressed_catalog() {
    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::None)
        .expect("非圧縮でエンコードできること");
    let object = MsfCatalogObject::decode(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
    )
    .expect("非圧縮の catalog をデコードできること");
    assert_eq!(object.document, document);
}

/// signal なしでは gzip 圧縮された catalog を受理しないこと
#[test]
fn decode_without_signal_rejects_gzip_catalog() {
    let document = MsfCatalogDocument::Full(MsfCatalog::new());
    let encoded = document
        .encode(MsfCompression::Gzip)
        .expect("catalog を gzip 圧縮できること");
    MsfCatalogObject::decode_with_compression(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &encoded,
        MsfCompression::None,
        "",
    )
    .expect_err("signal なしの gzip は catalog として受理しないこと");
}

/// gzip の catalog は展開してから変数置換すること
#[test]
fn decode_with_compression_resolves_variables_after_gzip_decompression() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"label":"%label%","authInfo":{"cat":"%cat%"}}]}"#;
    let compressed = crate::msf::compress_json(json.to_vec(), MsfCompression::Gzip)
        .expect("テスト用の catalog を gzip 圧縮できること");
    let object = MsfCatalogObject::decode_with_compression(
        Location {
            group_id: 1,
            object_id: 0,
        },
        &compressed,
        MsfCompression::Gzip,
        "msf:moq-example--catalog&label=hello&cat=token",
    )
    .expect("gzip の catalog を変数置換してデコードできること");
    let MsfCatalogDocument::Full(catalog) = object.document else {
        panic!("独立した catalog が Full としてデコードされること");
    };
    let track = &catalog.tracks[0];
    assert_eq!(
        track.label.as_deref(),
        Some("hello"),
        "label の変数が fragment の値に置換されること"
    );
    assert_eq!(
        track.auth_info.as_ref().expect("authInfo があること")[0]
            .value_raw
            .as_slice(),
        b"\"token\"".as_slice(),
        "authInfo.cat の変数が fragment の値に置換されること"
    );
}

/// Object Properties 経路でも非圧縮の catalog の変数置換を適用すること
#[test]
fn decode_with_object_properties_resolves_variables() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"label":"%label%"}]}"#;
    let object = MsfCatalogObject::decode_with_object_properties(
        Location {
            group_id: 1,
            object_id: 0,
        },
        json,
        None,
        None,
        "msf:moq-example--catalog&label=hello",
    )
    .expect("Object Properties 経路でも変数置換してデコードできること");
    let MsfCatalogDocument::Full(catalog) = object.document else {
        panic!("独立した catalog が Full としてデコードされること");
    };
    assert_eq!(
        catalog.tracks[0].label.as_deref(),
        Some("hello"),
        "label の変数が fragment の値に置換されること"
    );
}

/// 未定義の変数参照は fragment の有無によらず保持すること
#[test]
fn decode_with_compression_keeps_undefined_variables() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"label":"%missing%"}]}"#;
    for fragment in ["", "msf:moq-example--catalog&other=x"] {
        let object = MsfCatalogObject::decode_with_compression(
            Location {
                group_id: 1,
                object_id: 0,
            },
            json,
            MsfCompression::None,
            fragment,
        )
        .expect("未定義の変数参照は保持してデコードできること");
        let MsfCatalogDocument::Full(catalog) = object.document else {
            panic!("独立した catalog が Full としてデコードされること");
        };
        assert_eq!(
            catalog.tracks[0].label.as_deref(),
            Some("%missing%"),
            "未定義の変数参照を保持すること: fragment={fragment:?}"
        );
    }
}

/// 不正な変数参照は InvalidCatalog として拒否すること
#[test]
fn decode_with_compression_rejects_invalid_variable_reference() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"label":"%unclosed"}]}"#;
    let error = MsfCatalogObject::decode_with_compression(
        Location {
            group_id: 1,
            object_id: 0,
        },
        json,
        MsfCompression::None,
        "msf:moq-example--catalog",
    )
    .expect_err("不正な変数参照はデコードエラーになること");
    assert!(
        matches!(&error, MessageError::InvalidCatalog(reason) if reason.contains("unclosed variable reference")),
        "変数参照の誤りが InvalidCatalog になること: {error:?}"
    );
}
