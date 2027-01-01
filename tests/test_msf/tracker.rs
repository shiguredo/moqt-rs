use super::*;
use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::msf::MsfCatalogTracker;
use shiguredo_moqt::msf::receiver::{MsfCatalogObject, MsfCatalogReceiver};

fn full_catalog(json: &str) -> MsfCatalog {
    match MsfCatalogDocument::decode(json.as_bytes(), shiguredo_moqt::msf::MsfCompression::None)
        .expect("テストフィクスチャの前提条件を満たす")
    {
        MsfCatalogDocument::Full(catalog) => catalog,
        MsfCatalogDocument::Delta(_) => panic!("Full catalog がデコードされること"),
    }
}

#[test]
fn is_complete_must_not_be_removed() {
    let first = full_catalog(
        r#"{"version":"draft-02","isComplete":true,"tracks":[{"name":"v","packaging":"loc","isLive":false}]}"#,
    );
    let second = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":false}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    assert!(matches!(
        tracker.observe(&second, None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn new_track_after_complete_is_rejected() {
    let first = full_catalog(
        r#"{"version":"draft-02","isComplete":true,"tracks":[{"name":"v","packaging":"loc","isLive":false}]}"#,
    );
    let second = full_catalog(
        r#"{"version":"draft-02","isComplete":true,"tracks":[{"name":"v","packaging":"loc","isLive":false},{"name":"w","packaging":"loc","isLive":false}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    assert!(matches!(
        tracker.observe(&second, None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn is_live_true_must_not_follow_false() {
    let vod = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":false}]}"#,
    );
    let live = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&vod, None)
        .expect("VOD カタログは受理されること");
    assert!(matches!(
        tracker.observe(&live, None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn different_track_can_go_live() {
    let first = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"a","packaging":"loc","isLive":false}]}"#,
    );
    let second = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"b","packaging":"loc","isLive":true}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    tracker
        .observe(&second, None)
        .expect("別の track は isLive=true で登場できること");
}

#[test]
fn failed_observation_does_not_change_history() {
    let vod = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":false}]}"#,
    );
    let live = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&vod, None)
        .expect("VOD カタログは受理されること");
    assert!(tracker.observe(&live, None).is_err());
    // 失敗した観測で履歴が進んでいないため、同じ VOD カタログは再び受理される
    tracker
        .observe(&vod, None)
        .expect("失敗した観測は履歴を変更しないこと");
    assert!(tracker.observe(&live, None).is_err());
}

#[test]
fn publish_tracks_are_tracked() {
    let vod = full_catalog(
        r#"{"version":"draft-02","tracks":[],"publishTracks":[{"name":"v","packaging":"loc","isLive":false}]}"#,
    );
    let live = full_catalog(
        r#"{"version":"draft-02","tracks":[],"publishTracks":[{"name":"v","packaging":"loc","isLive":true}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&vod, None)
        .expect("VOD カタログは受理されること");
    assert!(matches!(
        tracker.observe(&live, None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// template を変える Full catalog の置き換えを拒否すること
///
/// draft-ietf-moq-msf-02 §7.4.2 (Template Immutability): "Publishers MUST NOT change
/// the template values for a track after the first Object has been published."
#[test]
fn template_change_in_full_catalog_is_rejected() {
    let first = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true,"template":[0,2002,[0,0],[1,0],1000,2002]}]}"#,
    );
    let changed = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true,"template":[0,3000,[0,0],[1,0],1000,3000]}]}"#,
    );
    let removed = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    for (label, catalog) in [
        ("template の値の変更", &changed),
        ("template 属性の削除", &removed),
    ] {
        let error = tracker
            .observe(catalog, None)
            .expect_err("template の変更は拒否されること");
        assert!(
            matches!(&error, MessageError::InvalidCatalog(message) if message.contains("template MUST NOT change")),
            "{label}: template の変更を示す InvalidCatalog であること: {error:?}"
        );
    }
    // 失敗した観測は履歴を変更しないため、同じ template のカタログは再び受理される
    tracker
        .observe(&first, None)
        .expect("失敗した観測は履歴を変更しないこと");
}

/// template 属性を後から追加する Full catalog の置き換えを拒否すること
///
/// draft-ietf-moq-msf-02 §7.4.2 (Template Immutability): template 属性の有無も template の
/// 値の一部として比較する。
#[test]
fn adding_template_in_full_catalog_is_rejected() {
    let first = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true}]}"#,
    );
    let with_template = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true,"template":[0,2002,[0,0],[1,0],1000,2002]}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    assert!(matches!(
        tracker.observe(&with_template, None),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// template が変わらない Full catalog の置き換えは受理されること
#[test]
fn unchanged_template_in_full_catalog_is_accepted() {
    let json = r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true,"template":[0,2002,[0,0],[1,0],1000,2002]}]}"#;
    let first = full_catalog(json);
    let second = full_catalog(json);
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    tracker
        .observe(&second, None)
        .expect("同じ template のカタログは受理されること");
}

/// 別の Full Track Name は別の template を持てること
#[test]
fn different_track_can_have_a_different_template() {
    let first = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"a","packaging":"loc","isLive":true,"template":[0,2002,[0,0],[1,0],1000,2002]}]}"#,
    );
    let second = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"b","packaging":"loc","isLive":true,"template":[0,3000,[0,0],[1,0],1000,3000]}]}"#,
    );
    let mut tracker = MsfCatalogTracker::new();
    tracker
        .observe(&first, None)
        .expect("最初のカタログは受理されること");
    tracker
        .observe(&second, None)
        .expect("別の track は別の template を持てること");
}

/// delta update で同じ Full Track Name の template を変える更新を拒否すること
///
/// draft-ietf-moq-msf-02 §7.4.2 (Template Immutability): "Publishers MUST NOT change
/// the template values for a track after the first Object has been published."
#[test]
fn template_change_in_delta_update_is_rejected() {
    let namespace = test_catalog_namespace("ns");
    let full = full_catalog(
        r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true,"template":[0,2002,[0,0],[1,0],1000,2002]}]}"#,
    );
    let mut receiver = MsfCatalogReceiver::new(namespace);
    receiver
        .apply(MsfCatalogObject {
            location: Location {
                group_id: 1,
                object_id: 0,
            },
            document: MsfCatalogDocument::Full(full),
        })
        .expect("最初の Full catalog は適用できること");

    let mut update = MsfCloneTrack::new("v".to_string(), "v".to_string());
    update.template = Some(MsfTemplate {
        start_media_time: 0,
        delta_media_time: 3000,
        start_group_id: 0,
        start_object_id: 0,
        delta_group_id: 1,
        delta_object_id: 0,
        start_wallclock: 1000,
        delta_wallclock: 3000,
    });
    let delta = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 2,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: update }],
        }],
    });
    let error = receiver
        .apply(MsfCatalogObject {
            location: Location {
                group_id: 1,
                object_id: 1,
            },
            document: delta,
        })
        .expect_err("delta による template の変更は拒否されること");
    assert!(
        matches!(&error, MessageError::InvalidCatalog(message) if message.contains("template MUST NOT change")),
        "delta の template 変更を示す InvalidCatalog であること: {error:?}"
    );
    let catalog = receiver.catalog().expect("適用済みの catalog が残ること");
    assert_eq!(
        catalog.tracks[0]
            .template
            .map(|template| template.delta_media_time),
        Some(2002),
        "失敗した delta で template が変わらないこと"
    );

    // 同じ template を指定する delta は受理される
    let mut update = MsfCloneTrack::new("v".to_string(), "v".to_string());
    update.template = Some(MsfTemplate {
        start_media_time: 0,
        delta_media_time: 2002,
        start_group_id: 0,
        start_object_id: 0,
        delta_group_id: 1,
        delta_object_id: 0,
        start_wallclock: 1000,
        delta_wallclock: 2002,
    });
    let delta = MsfCatalogDocument::Delta(MsfDeltaUpdate {
        generated_at: 3,
        operations: vec![MsfDeltaOperation::Update {
            tracks: vec![MsfUpdateTrack { track: update }],
        }],
    });
    receiver
        .apply(MsfCatalogObject {
            location: Location {
                group_id: 1,
                object_id: 2,
            },
            document: delta,
        })
        .expect("同じ template の delta は適用できること");
}
