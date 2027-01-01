//! MSF_COMPRESSION の Track / Object Property からの解決のテスト
//!
//! draft-ietf-moq-msf-02 §12.1 (Compression Signaling) の Track Property (§12.1.1) と
//! Object Property (§12.1.2) を Subscription と Fetch の両方で解決する契約を固定する。

use super::*;
use shiguredo_moqt::error::MessageError;
use shiguredo_moqt::msf::MsfCompression;
use shiguredo_moqt::object_properties::{ObjectProperties, ObjectProperty, ObjectPropertyValue};
use shiguredo_moqt::track_properties::{
    PROP_MSF_COMPRESSION, TrackProperties, TrackProperty, TrackPropertyValue,
};

/// MSF_COMPRESSION を 1 つ持つ Track Properties を作る
fn track_properties_with_compression(value: u64) -> TrackProperties {
    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(value),
    });
    properties
}

/// MSF_COMPRESSION を 1 つ持つ Object Properties を作る
fn object_properties_with_compression(value: u64) -> ObjectProperties {
    let mut properties = ObjectProperties::new();
    properties.push(ObjectProperty {
        prop_type: PROP_MSF_COMPRESSION,
        value: ObjectPropertyValue::VarInt(value),
    });
    properties
}

/// Subscription の msf_compression_for_object が Track と Object の signaling を解決する
#[test]
fn subscription_msf_compression_for_object_resolves_signaling() {
    let (client, _server, rid) =
        establish_subscribe_track_with_properties(731, TrackProperties::new());
    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription
            .msf_compression_for_object(&ObjectProperties::new())
            .expect("どちらにも MSF_COMPRESSION が無ければ非圧縮になること"),
        MsfCompression::None,
        "どちらにも無ければ非圧縮であること"
    );
    assert_eq!(
        subscription
            .msf_compression_for_object(&object_properties_with_compression(1))
            .expect("Object Property だけなら解決できること"),
        MsfCompression::Gzip,
        "Object Property だけの値を使うこと"
    );

    let (client, _server, rid) =
        establish_subscribe_track_with_properties(732, track_properties_with_compression(1));
    let subscription = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        subscription
            .msf_compression_for_object(&ObjectProperties::new())
            .expect("Track Property だけなら解決できること"),
        MsfCompression::Gzip,
        "Track Property だけの値を使うこと"
    );

    // 併用は §12.1 の MUST NOT に反するため MalformedTrack になる
    let err = subscription
        .msf_compression_for_object(&object_properties_with_compression(1))
        .expect_err("Track と Object の併用は拒否されること");
    assert!(
        matches!(err, MessageError::MalformedTrack(_)),
        "併用は MalformedTrack になること: {err:?}"
    );

    let (client, _server, rid) =
        establish_subscribe_track_with_properties(733, track_properties_with_compression(2));
    let err = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .msf_compression_for_object(&ObjectProperties::new())
        .expect_err("Track Property の未対応値は拒否されること");
    assert!(
        matches!(err, MessageError::UnsupportedCompression(_)),
        "Track Property の未対応値は UnsupportedCompression になること: {err:?}"
    );

    let (client, _server, rid) =
        establish_subscribe_track_with_properties(734, TrackProperties::new());
    let err = client
        .subscription(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .msf_compression_for_object(&object_properties_with_compression(2))
        .expect_err("Object Property の未対応値は拒否されること");
    assert!(
        matches!(err, MessageError::UnsupportedCompression(_)),
        "Object Property の未対応値は UnsupportedCompression になること: {err:?}"
    );
}

/// FETCH の初回応答で得た Track Properties から圧縮方式を解決できる
///
/// Fetch::msf_compression_for_object が Subscription::msf_compression_for_object と同じ
/// 規則で解決することを固定する。
fn establish_fetch_with_properties(track_properties: TrackProperties) -> (Session, u64) {
    let (mut client, mut server) = establish_pair();
    let rid = client
        .send_fetch(
            ns(&[b"live"]),
            b"cam".to_vec(),
            fetch_range_params(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                Location {
                    group_id: 1,
                    object_id: 0,
                },
            ),
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, fetch_msg) = take_send_request(&mut client);
    server
        .recv_request(fetch_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    server
        .send_fetch_ok(
            rid,
            fetch_ok_params(Some(Location {
                group_id: 1,
                object_id: 0,
            })),
            track_properties,
        )
        .expect("テストフィクスチャの前提条件を満たす");
    let (_, ok_msg) = take_send_on_stream(&mut server);
    client
        .recv_stream_message(rid, ok_msg)
        .expect("テストフィクスチャの前提条件を満たす");
    (client, rid)
}

/// Fetch の msf_compression_for_object が Track と Object の signaling を解決する
#[test]
fn fetch_msf_compression_for_object_resolves_signaling() {
    let (client, rid) = establish_fetch_with_properties(TrackProperties::new());
    let fetch = client
        .fetch(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        fetch
            .msf_compression_for_object(&ObjectProperties::new())
            .expect("どちらにも MSF_COMPRESSION が無ければ非圧縮になること"),
        MsfCompression::None,
        "どちらにも無ければ非圧縮であること"
    );
    assert_eq!(
        fetch
            .msf_compression_for_object(&object_properties_with_compression(1))
            .expect("Object Property だけなら解決できること"),
        MsfCompression::Gzip,
        "Object Property だけの値を使うこと"
    );

    let (client, rid) = establish_fetch_with_properties(track_properties_with_compression(1));
    let fetch = client
        .fetch(rid)
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        fetch
            .msf_compression_for_object(&ObjectProperties::new())
            .expect("Track Property だけなら解決できること"),
        MsfCompression::Gzip,
        "Track Property だけの値を使うこと"
    );
    let err = fetch
        .msf_compression_for_object(&object_properties_with_compression(1))
        .expect_err("Track と Object の併用は拒否されること");
    assert!(
        matches!(err, MessageError::MalformedTrack(_)),
        "併用は MalformedTrack になること: {err:?}"
    );

    let (client, rid) = establish_fetch_with_properties(track_properties_with_compression(2));
    let err = client
        .fetch(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .msf_compression_for_object(&ObjectProperties::new())
        .expect_err("Track Property の未対応値は拒否されること");
    assert!(
        matches!(err, MessageError::UnsupportedCompression(_)),
        "Track Property の未対応値は UnsupportedCompression になること: {err:?}"
    );

    let (client, rid) = establish_fetch_with_properties(TrackProperties::new());
    let err = client
        .fetch(rid)
        .expect("テストフィクスチャの前提条件を満たす")
        .msf_compression_for_object(&object_properties_with_compression(2))
        .expect_err("Object Property の未対応値は拒否されること");
    assert!(
        matches!(err, MessageError::UnsupportedCompression(_)),
        "Object Property の未対応値は UnsupportedCompression になること: {err:?}"
    );
}
