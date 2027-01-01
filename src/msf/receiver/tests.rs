//! msf receiver の単体テスト

use super::*;
use alloc::string::ToString;
use alloc::{format, vec};

/// テストで使う catalog track の namespace (v02 の `/` 区切り表現)
const TEST_NAMESPACE: &str = "moq-example";

/// テストで使う catalog track の MOQT Track Namespace
fn test_namespace() -> TrackNamespace {
    test_namespace_from(TEST_NAMESPACE)
}

/// テストで使う Full カタログの JSON
///
/// 必須フィールド (version / tracks) だけを持つ最小のカタログである。
fn full_json(version_track: &str) -> Vec<u8> {
    format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"{version_track}","packaging":"loc","isLive":true}}]}}"#
    )
    .into_bytes()
}

/// テストで使う isLive / isComplete を指定できる Full カタログの JSON
fn full_json_live(name: &str, is_live: bool, is_complete: bool) -> Vec<u8> {
    let live = if is_live { "true" } else { "false" };
    let complete = if is_complete {
        r#""isComplete":true,"#
    } else {
        ""
    };
    format!(
        r#"{{"version":"draft-02",{complete}"tracks":[{{"name":"{name}","packaging":"loc","isLive":{live}}}]}}"#
    )
    .into_bytes()
}

/// テストで使う複数 track の Full カタログの JSON
fn full_json_named_tracks(names: &[&str], is_complete: bool) -> Vec<u8> {
    let complete = if is_complete {
        r#""isComplete":true,"#
    } else {
        ""
    };
    let tracks = names
        .iter()
        .map(|name| format!(r#"{{"name":"{name}","packaging":"loc","isLive":true}}"#))
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"version":"draft-02",{complete}"tracks":[{tracks}]}}"#).into_bytes()
}

/// テストで使う delta カタログの JSON (track を 1 つ追加する)
///
/// delta update は version を持ってはならない (draft-ietf-moq-msf-02 §5.3 (Delta updates))。
fn delta_json(add_track: &str) -> Vec<u8> {
    format!(
        r#"{{"generatedAt":1,"deltaUpdate":[{{"op":"add","tracks":[{{"name":"{add_track}","packaging":"loc","isLive":true}}]}}]}}"#
    )
    .into_bytes()
}

/// 独立したカタログが最新 Group になり、置き換えとして扱われること
///
/// draft-ietf-moq-msf-02 §5 (Catalog): 各 Group の最初の Object (Object ID 0) は
/// 独立した完全なカタログ。
#[test]
fn apply_full_replaces_the_catalog() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let object = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("video"),
    )
    .expect("カタログをデコードできること");
    assert_eq!(
        state.apply(object.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::Replaced,
        "Object ID 0 の Full はカタログを置き換えること"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video"
    );
}

/// 同じ Group の Object ID >= 1 が delta として適用されること
///
/// draft-ietf-moq-msf-02 §5 (Catalog): 同じ Group の以降の Object は delta update。
#[test]
fn apply_delta_updates_the_catalog() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("video"),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_json("audio"),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::DeltaApplied,
        "Object ID 1 の delta を適用すること"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video, audio",
        "delta の追加が反映されること"
    );
}

/// 新しい Group の Full が古い Group の delta を無効にすること
///
/// 適用済みの Group と異なる Group の delta は、その Group の独立したカタログが
/// 先に来ていないため適用しない。
#[test]
fn apply_delta_from_another_group_is_ignored() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("video"),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 1,
        },
        &delta_json("audio"),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::Ignored("delta from a group without its first object"),
        "独立したカタログを持たない Group の delta は適用しないこと"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video",
        "カタログが変わらないこと"
    );
}

/// 最新 Group より前の Group の Full が無視されること
///
/// draft-ietf-moq-msf-02 §5 (Catalog): 最新 Group の最初の Object より前の
/// catalog update は無視する (MUST)。
#[test]
fn apply_full_from_an_older_group_is_ignored() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("video"),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let older = MsfCatalogObject::decode(
        Location {
            group_id: 99,
            object_id: 0,
        },
        &full_json("legacy"),
    )
    .expect("カタログをデコードできること");
    assert_eq!(
        state.apply(older.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::Ignored("catalog object precedes the latest group"),
        "最新 Group より前の Full は無視すること"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video",
        "カタログが変わらないこと"
    );
}

/// 同じ Location の再受信が無視されること (FETCH 応答と購読の重複)
///
/// 購読前に配られた分は FETCH 応答でも購読でも届きうる。同じ delta を 2 度適用すると
/// カタログが壊れるため、適用済みの Location は弾く。
#[test]
fn apply_duplicate_location_is_ignored() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("video"),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");
    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_json("audio"),
    )
    .expect("delta をデコードできること");
    state.apply(delta.clone()).expect("delta を適用できること");

    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::Ignored("duplicate or out-of-order catalog object"),
        "同じ Location の再受信は適用しないこと"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video, audio",
        "delta が二重適用されないこと"
    );
}

/// 独立したカタログより先に delta が来たら適用しないこと
///
/// 購読を始めた時点で Group の途中から受信する場合、独立したカタログより先に delta が
/// 届きうる。適用先が無いため無視し、次の Full を待つ。
#[test]
fn apply_delta_without_full_is_ignored() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_json("audio"),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::Ignored("delta without an independent catalog"),
        "独立したカタログが無いときの delta は適用しないこと"
    );
    assert!(state.catalog().is_none(), "カタログが生まれないこと");
}

/// namespace を宣言した track を持つ Full カタログの JSON
///
/// 引数は (namespace, track 名) の並び。draft-ietf-moq-msf-02 §5.6.1 (Time-aligned
/// Audio/Video Tracks with single quality) が track に `namespace` を宣言する形の例である
/// (同節の値は §11.1.2 の符号化形ではないため、構造だけを参考にする)。
fn full_json_with_tracks(tracks: &[(&str, &str)]) -> Vec<u8> {
    let tracks_json = tracks
        .iter()
        .map(|(namespace, name)| {
            format!(
                r#"{{"name":"{name}","namespace":"{namespace}","packaging":"loc","isLive":true}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"version":"draft-02","tracks":[{tracks_json}]}}"#).into_bytes()
}

/// namespace を省略した remove の delta の JSON
///
/// draft-ietf-moq-msf-02 §5.6.5 (Delta update removing tracks) の例も track の namespace を
/// 省略する (同節の例が持つ `generatedAt` は省略する)。
fn delta_remove_json(tracks: &[&str]) -> Vec<u8> {
    let tracks_json = tracks
        .iter()
        .map(|name| format!(r#"{{"name":"{name}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"generatedAt":1,"deltaUpdate":[{{"op":"remove","tracks":[{tracks_json}]}}]}}"#)
        .into_bytes()
}

/// namespace を省略した clone の delta の JSON
///
/// `parentNamespace` を省略すると親の namespace は catalog の namespace と仮定される
/// (draft-ietf-moq-msf-02 §5.2.35 (Parent namespace))。
fn delta_clone_json(name: &str, parent_name: &str) -> Vec<u8> {
    format!(
        r#"{{"generatedAt":1,"deltaUpdate":[{{"op":"clone","tracks":[{{"name":"{name}","parentName":"{parent_name}"}}]}}]}}"#
    )
    .into_bytes()
}

/// namespace を省略した remove が catalog track の namespace を継承すること
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は、track が namespace を宣言しない場合は
/// catalog track の namespace を継承する MUST を定める。§5.6.5 の remove は track の
/// namespace を省略するため、継承先を解決できないと削除対象を引き当てられず失敗する。
#[test]
fn apply_delta_removes_a_track_that_inherits_the_catalog_namespace() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_with_tracks(&[(TEST_NAMESPACE, "video"), (TEST_NAMESPACE, "slides")]),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_remove_json(&["slides"]),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::DeltaApplied,
        "namespace を省略した remove を適用すること"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video",
        "namespace を継承した track が削除されること"
    );
}

/// namespace を省略した clone が catalog track の namespace を継承すること
///
/// clone track 自身の namespace (§5.2.2) と `parentNamespace` (§5.2.34 (Parent namespace))
/// の両方を省略している。`parentNamespace` の省略時は catalog の namespace を親の
/// namespace と仮定するため、継承先を解決できないと親トラックを引き当てられない。
#[test]
fn apply_delta_clones_a_track_that_inherits_the_catalog_namespace() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_with_tracks(&[(TEST_NAMESPACE, "video")]),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_clone_json("video-hd", "video"),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::DeltaApplied,
        "namespace を省略した clone を適用すること"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video, video-hd",
        "clone で追加された track が反映されること"
    );
}

/// namespace を省略した add が catalog track の namespace を継承して重複を検出すること
///
/// draft-ietf-moq-msf-02 §5.2.3 (Track name) は (namespace, name) が一意であることを MUST と
/// する。namespace を省略した add も catalog track の namespace を継承するため (§5.2.2)、
/// 同じ名前の track は重複として拒否する。
#[test]
fn apply_delta_rejects_an_add_that_duplicates_an_inherited_track() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_with_tracks(&[(TEST_NAMESPACE, "video")]),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_json("video"),
    )
    .expect("delta をデコードできること");
    let error = state
        .apply(delta.clone())
        .expect_err("namespace を省略した add でも同じ名前の track は重複になること");
    assert!(
        error.to_string().contains("already exists"),
        "重複として拒否されること: {error}"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video",
        "適用に失敗した delta でカタログが変わらないこと"
    );
}

/// namespace が異なる同名 track を namespace 省略の remove が削除しないこと
///
/// 継承先は catalog track の namespace に限られるため (§5.2.2)、同じ名前でも別の
/// namespace を宣言した track は削除対象にならない。
#[test]
fn apply_delta_does_not_remove_a_track_from_another_namespace() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        // 同じ名前の track を catalog の namespace と別の namespace に 1 つずつ置く
        &full_json_with_tracks(&[(TEST_NAMESPACE, "video"), ("other_namespace", "video")]),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_remove_json(&["video"]),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(delta.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::DeltaApplied,
        "namespace を省略した remove を適用すること"
    );
    let catalog = state.catalog().expect("カタログがあること");
    assert_eq!(catalog.tracks.len(), 1, "削除されるのは 1 件だけであること");
    assert_eq!(
        catalog.tracks[0].namespace.as_deref(),
        Some("other_namespace"),
        "catalog track と namespace が異なる track は削除対象にならないこと"
    );
}

/// パースできない payload がエラーになること
#[test]
fn decode_rejects_invalid_payload() {
    let result = MsfCatalogObject::decode(
        Location {
            group_id: 1,
            object_id: 0,
        },
        b"not json",
    );
    assert!(result.is_err(), "カタログでない payload はエラーになること");
}

/// カタログの namespace を v02 の `/` 区切り表現から解決する
fn test_namespace_from(value: &str) -> TrackNamespace {
    crate::msf::parse_catalog_namespace(value)
        .expect("テスト用 namespace は v02 の制約を満たすこと")
}

/// 多フィールドのカタログ namespace を、Full カタログと省略 namespace の delta が共有すること
///
/// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) / §11.2.2 (Comparing names): delta の
/// add / remove / clone が namespace を省略したときは catalog track の namespace を継承し、
/// 比較は写像後のバイト値で行う。
#[test]
fn apply_delta_resolves_multi_field_catalog_namespace() {
    let namespace = "customer/livestream/123";
    let mut state = MsfCatalogReceiver::new(test_namespace_from(namespace));

    // Full カタログの track は namespace を省略して catalog track の namespace を継承する
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("video"),
    )
    .expect("カタログをデコードできること");
    assert_eq!(
        state.apply(full.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::Replaced
    );

    // namespace を省略した remove が継承先の Full Track Name を解決する
    let remove = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &delta_remove_json(&["video"]),
    )
    .expect("delta をデコードできること");
    assert_eq!(
        state.apply(remove.clone()).expect("適用結果が返ること"),
        MsfCatalogApplyOutcome::DeltaApplied,
        "継承した namespace で remove できること"
    );
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "",
        "track が削除されること"
    );

    // namespace を省略した add と clone も同じ namespace を継承する
    let add = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 2,
        },
        &delta_json("video"),
    )
    .expect("delta をデコードできること");
    state.apply(add.clone()).expect("add を適用できること");
    let clone = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 3,
        },
        &delta_clone_json("video-hd", "video"),
    )
    .expect("delta をデコードできること");
    state.apply(clone.clone()).expect("clone を適用できること");
    assert_eq!(
        track_names(state.catalog().expect("カタログがあること")),
        "video, video-hd",
        "add と clone が継承した namespace で解決されること"
    );
}

/// Full カタログ内の明示 namespace と省略 namespace の重複を拒否すること
///
/// draft-ietf-moq-msf-02 §5.2.3 (Track name): Full Track Name の一意性は継承を解決した
/// 後の値で判定する。カタログトラックの namespace は受信側だけが知るため、
/// `MsfCatalogObject::decode` ではなく `MsfCatalogReceiver::apply` が検証する。
#[test]
fn apply_full_rejects_duplicate_full_track_name_across_inheritance() {
    let namespace = "customer/livestream/123";
    let mut state = MsfCatalogReceiver::new(test_namespace_from(namespace));
    let json = format!(
        r#"{{"version":"draft-02","tracks":[
            {{"name":"video","namespace":"{namespace}","packaging":"loc","isLive":true}},
            {{"name":"video","packaging":"loc","isLive":true}}
        ]}}"#
    );
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        json.as_bytes(),
    )
    .expect("decode 単体では継承先が不明なため受理されること");
    let error = state
        .apply(full.clone())
        .expect_err("継承を解決すると重複するためエラーになること");
    assert!(
        error.to_string().contains("duplicate track name"),
        "Full Track Name の重複として拒否されること: {error}"
    );
    assert!(state.catalog().is_none(), "カタログを置き換えないこと");
}

/// v02 の不正な namespace を持つカタログを decode で拒否すること
#[test]
fn decode_rejects_invalid_v02_namespace() {
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_with_tracks(&[("a//b", "video")]),
    );
    assert!(
        full.is_err(),
        "空の field を含む namespace はカタログ不正として拒否すること"
    );
}

/// 継承する catalog namespace と track name の合計が 4,096 バイトを超える Full カタログを拒否すること
///
/// draft-ietf-moq-transport-23 §8.7 (Track Namespace Structure): Full Track Name の上限は
/// 4,096 バイト。namespace を省略した track は catalog namespace を継承するため、継承を
/// 解決した後の長さで検証する。
#[test]
fn apply_full_rejects_overlong_inherited_catalog_namespace() {
    let namespace = TrackNamespace::new(vec!["a".repeat(4096).into_bytes()])
        .expect("テスト用 namespace を作れること");
    let mut state = MsfCatalogReceiver::new(namespace);
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json("b"),
    )
    .expect("decode 単体では継承先が不明なため受理されること");
    let error = state
        .apply(full.clone())
        .expect_err("継承を解決すると Full Track Name が 4,097 バイトになること");
    assert!(
        error
            .to_string()
            .contains("full track name exceeds 4096 bytes"),
        "Full Track Name の長さ違反として拒否されること: {error}"
    );
    assert!(state.catalog().is_none(), "カタログを置き換えないこと");
}
/// 独立した Full catalog をまたいで isLive=false の後に true が来たら拒否すること
///
/// draft-ietf-moq-msf-02 §5.2.8 (Is Live): "A True value MUST never follow a False value."
#[test]
fn full_catalog_is_live_cannot_follow_false() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let vod = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_live("video", false, false),
    )
    .expect("カタログをデコードできること");
    state
        .apply(vod.clone())
        .expect("VOD カタログを適用できること");

    let live = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 0,
        },
        &full_json_live("video", true, false),
    )
    .expect("カタログをデコードできること");
    assert!(
        state.apply(live.clone()).is_err(),
        "isLive=false の後の isLive=true は拒否すること"
    );
}

/// delta で isLive=false になった track は、後続の Full catalog で true にできないこと
#[test]
fn delta_is_live_false_blocks_later_true() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let full = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_live("video", true, false),
    )
    .expect("カタログをデコードできること");
    state.apply(full.clone()).expect("Full を適用できること");

    let delta = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 1,
        },
        br#"{"generatedAt":1,"deltaUpdate":[{"op":"update","tracks":[{"name":"video","parentName":"video","isLive":false}]}]}"#,
    )
    .expect("delta をデコードできること");
    state.apply(delta.clone()).expect("delta を適用できること");

    let live = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 0,
        },
        &full_json_live("video", true, false),
    )
    .expect("カタログをデコードできること");
    assert!(
        state.apply(live.clone()).is_err(),
        "delta で false になった track を true に戻す Full catalog は拒否すること"
    );
}

/// 一度 TRUE になった isComplete を削除する Full catalog は拒否すること
///
/// draft-ietf-moq-msf-02 §5.1.3 (Is Complete): "This field MUST NOT be removed from a
/// catalog once it has been added."
#[test]
fn is_complete_must_not_be_removed() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let complete = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_live("video", false, true),
    )
    .expect("カタログをデコードできること");
    state
        .apply(complete.clone())
        .expect("isComplete=true のカタログを適用できること");

    let incomplete = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 0,
        },
        &full_json_live("video", false, false),
    )
    .expect("カタログをデコードできること");
    assert!(
        state.apply(incomplete.clone()).is_err(),
        "isComplete を削除するカタログは拒否すること"
    );
}
/// isComplete=true の後に新しい track を追加する Full カタログを拒否すること
#[test]
fn is_complete_rejects_new_tracks() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let first = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_named_tracks(&["a"], true),
    )
    .expect("最初の Full カタログをデコードできること");
    assert_eq!(
        state
            .apply(first.clone())
            .expect("最初のカタログを適用できること"),
        MsfCatalogApplyOutcome::Replaced
    );

    let second = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 0,
        },
        &full_json_named_tracks(&["a", "b"], true),
    )
    .expect("2 番目の Full カタログをデコードできること");
    let error = state
        .apply(second.clone())
        .expect_err("isComplete 後の track 追加は拒否すること");
    assert!(
        error.to_string().contains("new track"),
        "新しい track の追加として拒否すること: {error}"
    );
    assert_eq!(
        state
            .catalog()
            .expect("旧カタログを維持すること")
            .tracks
            .len(),
        1
    );
}

/// isComplete=true を維持し、track を追加しない Full カタログを受理すること
#[test]
fn is_complete_allows_unchanged_tracks() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    for group_id in [100, 101] {
        let full = MsfCatalogObject::decode(
            Location {
                group_id,
                object_id: 0,
            },
            &full_json_named_tracks(&["a"], true),
        )
        .expect("Full カタログをデコードできること");
        assert_eq!(
            state
                .apply(full.clone())
                .expect("同じ track なら適用できること"),
            MsfCatalogApplyOutcome::Replaced
        );
    }
}

/// isLive=true→false と isComplete=false→true の遷移を受理すること
#[test]
fn is_live_true_to_false_and_complete_false_to_true_are_accepted() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let first = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_live("a", true, false),
    )
    .expect("Full カタログをデコードできること");
    state
        .apply(first.clone())
        .expect("最初のカタログを適用できること");

    let second = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 0,
        },
        &full_json_live("a", false, true),
    )
    .expect("Full カタログをデコードできること");
    assert_eq!(
        state
            .apply(second.clone())
            .expect("true→false と false→true は受理すること"),
        MsfCatalogApplyOutcome::Replaced
    );
}

/// namespace を省略した track と catalog namespace を明示した track を同じキーにすること
#[test]
fn tracker_uses_the_catalog_namespace_for_omitted_tracks() {
    let mut state = MsfCatalogReceiver::new(test_namespace());
    let omitted = MsfCatalogObject::decode(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &full_json_live("a", false, false),
    )
    .expect("Full カタログをデコードできること");
    state
        .apply(omitted.clone())
        .expect("最初のカタログを適用できること");

    let explicit = br#"{"version":"draft-02","tracks":[{"name":"a","namespace":"moq-example","packaging":"loc","isLive":true}]}"#;
    let explicit = MsfCatalogObject::decode(
        Location {
            group_id: 101,
            object_id: 0,
        },
        explicit,
    )
    .expect("Full カタログをデコードできること");
    assert!(
        state.apply(explicit.clone()).is_err(),
        "同じキーとして isLive=false→true を拒否すること"
    );
}
