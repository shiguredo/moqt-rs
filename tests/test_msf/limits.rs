//! MSF カタログの入力上限と検証コストの回帰テスト
//!
//! 監査で確認した二次時間の検証 (authInfo / Media Timeline / emsg) と、過大なカタログや
//! clone によるメモリ増幅に対する防御を固定する。件数やバイト数の上限値そのものではなく、
//! 上限を超える入力が拒否され、上限内の入力が受理されることを検証する。

use super::*;
use shiguredo_moqt::msf::MsfCatalogTracker;

/// 完全カタログの JSON をデコードする
fn decode_full(json: &str) -> MsfCatalog {
    match MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("テストフィクスチャの完全カタログをデコードできること")
    {
        MsfCatalogDocument::Full(catalog) => catalog,
        MsfCatalogDocument::Delta(_) => panic!("完全カタログとしてデコードされること"),
    }
}

/// デルタ更新の JSON をデコードする
fn decode_delta(json: &str) -> MsfDeltaUpdate {
    match MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None)
        .expect("テストフィクスチャの delta をデコードできること")
    {
        MsfCatalogDocument::Delta(delta) => delta,
        MsfCatalogDocument::Full(_) => panic!("delta としてデコードされること"),
    }
}

/// 最小の track を列挙した track 配列 JSON を作る
///
/// `prefix` ごとに一意な名前の track を `count` 件作る。isLive は true とし、追加の
/// 制約を持たない loc packaging にする。
fn minimal_tracks_json(prefix: &str, count: usize) -> String {
    let mut json = String::new();
    for index in 0..count {
        if index > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            r#"{{"name":"{prefix}{index}","packaging":"loc","isLive":true}}"#
        ));
    }
    json
}

/// authInfo の重複 scheme を拒否すること
///
/// 監査では重複検査が件数の二乗になっていた。集合化後も RFC 8259 §4 の一意性違反を
/// 検出できることを固定する。
#[test]
fn duplicate_auth_info_scheme_is_rejected() {
    let json = r#"{"version":"draft-02","tracks":[{"name":"v","packaging":"loc","isLive":true,"authInfo":{"urn:a":1,"urn:a":2}}]}"#;
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "重複した authInfo scheme は拒否されること"
    );
}

/// 多数の一意な authInfo scheme を受理すること
///
/// 件数の二乗の比較が残っていないことを大量入力の受理で確認する。重複検査の順序に
/// 依存しないよう、最後の要素だけを重複させた場合も拒否されることを併せて確認する。
#[test]
fn many_unique_auth_info_schemes_are_accepted() {
    let mut entries = String::new();
    for index in 0..4096 {
        if index > 0 {
            entries.push(',');
        }
        entries.push_str(&format!(r#""urn:example:{index}":{index}"#));
    }
    let json = format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"v","packaging":"loc","isLive":true,"authInfo":{{{entries}}}}}]}}"#
    );
    let catalog = decode_full(&json);
    assert_eq!(
        catalog.tracks[0].auth_info.as_ref().map(Vec::len),
        Some(4096),
        "一意な authInfo をすべて保持すること"
    );

    // 最後の scheme を先頭と重複させる。件数が多くても重複を検出すること
    let duplicate = format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"v","packaging":"loc","isLive":true,"authInfo":{{"urn:example:0":0,{entries}}}}}]}}"#
    );
    assert!(
        matches!(
            MsfCatalogDocument::decode(duplicate.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "大量の authInfo でも先頭と重複する scheme を拒否すること"
    );
}

/// Media Timeline の depends が個別名で全所属を列挙する場合を拒否すること
///
/// 監査では source ごとに全 group / 全 member を走査する二次時間になっていた。索引化後も
/// renderGroup 内の全 track を個別名で参照する違反を検出できることを固定する。
#[test]
fn media_timeline_all_members_by_name_is_rejected() {
    let json = r#"{
        "version": "draft-02",
        "tracks": [
            {"name": "v1", "packaging": "loc", "isLive": true, "renderGroup": 1},
            {"name": "v2", "packaging": "loc", "isLive": true, "renderGroup": 1},
            {"name": "tl", "packaging": "mediatimeline", "isLive": true, "depends": ["v1", "v2"]}
        ]
    }"#;
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "renderGroup の全所属を個別名で参照する media timeline は拒否されること"
    );
}

/// Media Timeline の depends が renderGroup と個別名を併存させる場合を拒否すること
#[test]
fn media_timeline_group_and_individual_reference_is_rejected() {
    let json = r#"{
        "version": "draft-02",
        "tracks": [
            {"name": "v1", "packaging": "loc", "isLive": true, "renderGroup": 1},
            {"name": "v2", "packaging": "loc", "isLive": true, "renderGroup": 1},
            {"name": "tl", "packaging": "mediatimeline", "isLive": true, "depends": [1, "v1"]}
        ]
    }"#;
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "renderGroup 参照と個別名参照の併存は拒否されること"
    );
}

/// 多数の renderGroup がある catalog で Media Timeline の検証が正しく動くこと
///
/// 索引化後も、各 group の一部だけを個別名で参照する media timeline を受理することを
/// 多数の group で確認する。
#[test]
fn media_timeline_partial_members_are_accepted_with_many_groups() {
    let mut tracks = String::new();
    let mut depends = String::new();
    for index in 0..512 {
        if index > 0 {
            tracks.push(',');
            depends.push(',');
        }
        // 各 renderGroup に 2 track を置き、そのうち 1 track だけを depends に列挙する
        tracks.push_str(&format!(
            r#"{{"name":"v{index}a","packaging":"loc","isLive":true,"renderGroup":{index}}}"#
        ));
        tracks.push(',');
        tracks.push_str(&format!(
            r#"{{"name":"v{index}b","packaging":"loc","isLive":true,"renderGroup":{index}}}"#
        ));
        depends.push_str(&format!(r#""v{index}a""#));
    }
    let json = format!(
        r#"{{"version":"draft-02","tracks":[{tracks},{{"name":"tl","packaging":"mediatimeline","isLive":true,"depends":[{depends}]}}]}}"#
    );
    let catalog = decode_full(&json);
    assert_eq!(
        catalog.tracks.len(),
        1025,
        "512 group の 2 track と timeline 1 track が保持されること"
    );
}

/// emsg の重複検査が件数に依らず正しく動くこと
///
/// 同じ schemeIdUri で値が異なる entry は重複しない。値なし宣言は同じ scheme の任意の値に
/// 一致するため、値あり宣言と並ぶと重複になる。大量の値を並べた後でもこの規則を守ること。
#[test]
fn emsg_overlap_detection_works_for_many_entries() {
    let mut entries = String::new();
    for index in 0..4096 {
        if index > 0 {
            entries.push(',');
        }
        entries.push_str(&format!(
            r#"{{"schemeIdUri":"urn:example:{index}","value":"v{index}"}}"#
        ));
    }
    let json = format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1","emsg":[{entries}]}}],"initDataList":[{{"id":"i1","type":"inline","data":"AAEC"}}]}}"#
    );
    decode_full(&json);

    // 大量の値あり宣言の後ろに、同じ scheme の値なし宣言を置くと重複になる
    let overlapping = format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"v","packaging":"cmaf","isLive":true,"initRef":"i1","emsg":[{entries},{{"schemeIdUri":"urn:example:0"}}]}}],"initDataList":[{{"id":"i1","type":"inline","data":"AAEC"}}]}}"#
    );
    assert!(
        matches!(
            MsfCatalogDocument::decode(overlapping.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "大量の emsg でも値なし宣言の重複を検出すること"
    );
}

/// 非圧縮の payload にも展開後サイズの上限が適用されること
///
/// 監査では非圧縮 catalog にサイズ上限がなく、巨大な payload をそのまま複製していた。
#[test]
fn uncompressed_catalog_payload_has_a_size_limit() {
    // 16 MiB + 1 バイトの空白を渡す。JSON として解釈する前に上限で拒否されること
    let data = vec![b' '; 16 * 1024 * 1024 + 1];
    let error = MsfCatalogDocument::decode(&data, MsfCompression::None)
        .expect_err("上限を超える非圧縮 payload は拒否されること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "上限超過は InvalidCatalog になること: got {error:?}"
    );
}

/// track 数が実装上限を超える完全カタログを拒否すること
#[test]
fn too_many_tracks_are_rejected() {
    let tracks = minimal_tracks_json("t", 4097);
    let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "上限を超える track 数は拒否されること"
    );

    // 上限ちょうどは受理される
    let tracks = minimal_tracks_json("t", 4096);
    let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
    decode_full(&json);
}

/// track 数が実装上限を超える delta update を拒否すること
#[test]
fn too_many_delta_tracks_are_rejected() {
    let tracks = minimal_tracks_json("t", 4097);
    let json = format!(r#"{{"generatedAt":1,"deltaUpdate":[{{"op":"add","tracks":[{tracks}]}}]}}"#);
    assert!(
        matches!(
            MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None),
            Err(MessageError::InvalidCatalog(_))
        ),
        "上限を超える delta の track 数は拒否されること"
    );
}

/// clone の繰り返しで保持バイト数が上限を超える場合は拒否し、カタログを変更しないこと
///
/// 監査では 1 MiB の label を 500 件 clone して約 524 MB を保持できた。親の大きさを
/// 見積もって上限を超える前に拒否し、失敗時にカタログが元の状態であることを固定する。
#[test]
fn clone_amplification_is_rejected_and_catalog_is_unchanged() {
    // 1 MiB の label を持つ親 track
    let label = "A".repeat(1024 * 1024);
    let full_json = format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"base","packaging":"loc","isLive":true,"label":"{label}"}}]}}"#
    );
    let mut catalog = decode_full(&full_json);
    assert_eq!(catalog.tracks.len(), 1);

    // 1 MiB の label を継承する clone を 64 件並べる。合計は 64 MiB を超える
    let mut clones = String::new();
    for index in 0..64 {
        if index > 0 {
            clones.push(',');
        }
        clones.push_str(&format!(r#"{{"name":"c{index}","parentName":"base"}}"#));
    }
    let delta_json =
        format!(r#"{{"generatedAt":2,"deltaUpdate":[{{"op":"clone","tracks":[{clones}]}}]}}"#);
    let delta = decode_delta(&delta_json);
    let error = catalog
        .apply_delta(&delta, None)
        .expect_err("保持バイト数の上限を超える clone は拒否されること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "上限超過は InvalidCatalog になること: got {error:?}"
    );
    assert_eq!(
        catalog.tracks.len(),
        1,
        "失敗した clone でカタログの track 数が変わらないこと"
    );
    assert_eq!(
        catalog.tracks[0].label.as_deref().map(str::len),
        Some(1024 * 1024),
        "失敗した clone で親 track の label が失われないこと"
    );
}

/// トラッカーの履歴が実装上限を超える場合は拒否し、履歴を変更しないこと
///
/// 監査ではトラッカーが履歴全体を毎回複製し、履歴に上限がなかった。履歴の件数上限を
/// 超える観測を拒否し、失敗した観測が履歴を進めないことを固定する。
#[test]
fn tracker_history_limit_is_enforced() {
    let mut tracker = MsfCatalogTracker::new();
    // 1 カタログあたり 4096 track。16 カタログで 65536 件 (上限ちょうど) になる
    for batch in 0..16 {
        let tracks = minimal_tracks_json(&format!("b{batch}_"), 4096);
        let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
        let catalog = decode_full(&json);
        tracker
            .observe(&catalog, None)
            .expect("履歴の上限内のカタログは受理されること");
    }
    // 17 カタログ目は新しい 4096 track を追加するため、履歴の上限を超える
    let tracks = minimal_tracks_json("b16_", 4096);
    let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
    let catalog = decode_full(&json);
    let error = tracker
        .observe(&catalog, None)
        .expect_err("履歴の件数上限を超える観測は拒否されること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "履歴上限超過は InvalidCatalog になること: got {error:?}"
    );

    // 失敗した観測は履歴を変更しない。既存 track だけのカタログは再び受理される
    let tracks = minimal_tracks_json("b0_", 4096);
    let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
    let catalog = decode_full(&json);
    tracker
        .observe(&catalog, None)
        .expect("失敗した観測の後も既存 track のカタログは受理されること");
}

/// 4096 バイトの track 名に template 属性を付けた track 配列 JSON を作る
fn long_named_tracks_with_template_json(prefix: &str, count: usize) -> String {
    let mut json = String::new();
    for index in 0..count {
        if index > 0 {
            json.push(',');
        }
        let unique = format!("{prefix}{index}");
        let padding_len = 4096 - unique.len();
        json.push_str(&format!(
            r#"{{"name":"{unique}{}","packaging":"loc","isLive":true,"template":[0,2002,[0,0],[1,0],1000,2002]}}"#,
            "x".repeat(padding_len)
        ));
    }
    json
}

/// トラッカーの履歴バイト数上限に template の保持分も含めること
///
/// draft-ietf-moq-msf-02 §7.4.2 (Template Immutability): 最初に観測した template を履歴に
/// 保持するため、その分も MAX_TRACK_HISTORY_BYTES の上限に含める。template 属性のない
/// track と同じ 4096 件 × 4096 バイトのキーでも、template 属性があれば上限を超える。
#[test]
fn tracker_history_byte_limit_counts_template_bytes() {
    let mut tracker = MsfCatalogTracker::new();
    // 1 カタログあたり 1024 件 × (4096 バイトのキー + template の保持分)
    for batch in 0..4 {
        let tracks = long_named_tracks_with_template_json(&format!("t{batch}_"), 1024);
        let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
        let catalog = decode_full(&json);
        if batch < 3 {
            tracker
                .observe(&catalog, None)
                .expect("template 込みでも上限内のカタログは受理されること");
        } else {
            let error = tracker
                .observe(&catalog, None)
                .expect_err("template の保持分を含めると上限を超える観測は拒否されること");
            assert!(
                matches!(error, MessageError::InvalidCatalog(_)),
                "template 込みのバイト数上限超過は InvalidCatalog になること: got {error:?}"
            );
        }
    }
}

/// track 名を 4096 バイト (Full Track Name の上限ちょうど) にした最小 track の JSON 配列を作る
///
/// `prefix` と index で一意な名前を作り、残りを `x` で埋めて 4096 バイトにする。
fn long_named_tracks_json(prefix: &str, count: usize) -> String {
    let mut json = String::new();
    for index in 0..count {
        if index > 0 {
            json.push(',');
        }
        let unique = format!("{prefix}{index}");
        let padding_len = 4096 - unique.len();
        json.push_str(&format!(
            r#"{{"name":"{unique}{}","packaging":"loc","isLive":true}}"#,
            "x".repeat(padding_len)
        ));
    }
    json
}

/// トラッカーの履歴がバイト数の実装上限を超える場合は拒否し、履歴を変更しないこと
///
/// 件数上限 (65,536) には届かなくても、キー長の合計が 16 MiB を超える観測を拒否する。
/// 1 カタログの payload 上限 (16 MiB) に収まるよう 4 MiB (1024 件 × 4096 バイト) ずつ
/// 4 回に分けて観測する。合計が上限ちょうどの 16 MiB なら受理し、1 件追加で拒否される
/// 境界の `>` 判定を固定する。
#[test]
fn tracker_history_byte_limit_is_enforced() {
    let mut tracker = MsfCatalogTracker::new();
    // 1 カタログあたり 1024 件 × 4096 バイト = 4 MiB
    for batch in 0..4 {
        let tracks = long_named_tracks_json(&format!("b{batch}_"), 1024);
        let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
        let catalog = decode_full(&json);
        tracker
            .observe(&catalog, None)
            .expect("履歴バイト数が上限内のカタログは受理されること");
    }

    // 4096 バイトの新しい track を 1 件追加すると上限を超える
    let new_tracks = long_named_tracks_json("c", 1);
    let json = format!(r#"{{"version":"draft-02","tracks":[{new_tracks}]}}"#);
    let catalog = decode_full(&json);
    let error = tracker
        .observe(&catalog, None)
        .expect_err("履歴バイト数の上限を超える観測は拒否されること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "バイト数上限超過は InvalidCatalog になること: got {error:?}"
    );

    // 失敗した観測の後も既存 track だけのカタログは受理される
    let tracks = long_named_tracks_json("b0_", 1024);
    let json = format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#);
    let catalog = decode_full(&json);
    tracker
        .observe(&catalog, None)
        .expect("失敗した観測の後も既存 track のカタログは受理されること");
}
