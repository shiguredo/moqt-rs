use super::*;

use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::msf::catalog_builder::{
    AudioTrackParams, CatalogEmsgParams, CatalogSyncParams, EventTimelineTrackParams,
    VideoTrackParams, build_catalog_json_with_event_timelines,
    build_catalog_json_with_event_timelines_and_emsg,
};
use shiguredo_moqt::msf::{
    CmsfSapTypeTimeline, CmsfSapTypeTimelineOutcome, validate_event_timeline_depends_for_track,
};

#[test]
fn empty() {
    let tl = MsfEventTimeline::new();
    let encoded = tl.encode().expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(encoded, b"[]");
    let decoded = MsfEventTimeline::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(decoded, tl);
}

#[test]
fn wallclock_index() {
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1_756_885_678_361),
        data_raw: br#"{"v":true}"#.to_vec(),
    }]);
    let encoded = tl.encode().expect("テストフィクスチャの前提条件を満たす");
    let decoded = MsfEventTimeline::decode(&encoded).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(decoded, tl);
}

#[test]
fn data_object_with_nested_values() {
    // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): data は任意の JSON 値である。
    // 入れ子の Object を data に持つ場合も、生 JSON のまま保持されることを確認する
    let json = br#"[{"L":[0,0],"data":{"lat":47.1812,"lon":8.4592}}]"#;
    let tl = MsfEventTimeline::decode(json).expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(tl.0[0].index, MsfEventIndex::Location(0, 0));
    let data_str =
        core::str::from_utf8(&tl.0[0].data_raw).expect("テストフィクスチャの前提条件を満たす");
    assert!(data_str.starts_with('{'));
}

#[test]
fn multiple_index_keys_rejected() {
    let json = br#"[{"T":1000,"L":[0,0],"data":{}}]"#;
    assert!(matches!(
        MsfEventTimeline::decode(json),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn location_wrong_length_rejected() {
    let json = br#"[{"L":[0],"data":{}}]"#;
    assert!(matches!(
        MsfEventTimeline::decode(json),
        Err(MessageError::InvalidCatalog(_))
    ));
    let json = br#"[{"L":[0,0,0],"data":{}}]"#;
    assert!(matches!(
        MsfEventTimeline::decode(json),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn invalid_utf8_rejected() {
    let bytes = vec![0x80, 0x81];
    assert!(matches!(
        MsfEventTimeline::decode(&bytes),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn data_any_json_value_accepted() {
    // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): data は任意の JSON 値
    for (json, expected) in [
        (
            br#"[{"T":1000,"data":[1,2,3]}]"#.as_slice(),
            &b"[1,2,3]"[..],
        ),
        (
            br#"[{"T":1000,"data":"hello"}]"#.as_slice(),
            &b"\"hello\""[..],
        ),
        (br#"[{"T":1000,"data":42}]"#.as_slice(), &b"42"[..]),
        (br#"[{"T":1000,"data":null}]"#.as_slice(), &b"null"[..]),
        (br#"[{"T":1000,"data":true}]"#.as_slice(), &b"true"[..]),
    ] {
        let timeline = MsfEventTimeline::decode(json).expect("任意の JSON 値を受理すること");
        assert_eq!(timeline.0[0].data_raw, expected);
    }
}

/// 小文字の index key だけを持つ record は index 欠如として拒否されること
#[test]
fn lowercase_index_keys_rejected() {
    for json in [
        br#"[{"t":1000,"data":{}}]"#.as_slice(),
        br#"[{"l":[0,0],"data":{}}]"#.as_slice(),
        br#"[{"m":1000,"data":{}}]"#.as_slice(),
    ] {
        assert!(matches!(
            MsfEventTimeline::decode(json),
            Err(MessageError::InvalidCatalog(_))
        ));
    }
}

#[test]
fn encode_rejects_non_utf8_data_raw() {
    // 非 UTF-8 の data_raw は panic せずエラーを返す
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: vec![0x80, 0x81],
    }]);
    assert!(matches!(tl.encode(), Err(MessageError::InvalidCatalog(_))));
}

#[test]
fn encode_rejects_invalid_json_data_raw() {
    // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): data は任意の JSON 値。
    // JSON として構文不正なバイト列だけを拒否する。
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: b"abc".to_vec(),
    }]);
    assert!(matches!(tl.encode(), Err(MessageError::InvalidCatalog(_))));
}

#[test]
fn encode_rejects_empty_data_raw() {
    // 空バイト列は JSON として成立しないためエラーを返す
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: Vec::new(),
    }]);
    assert!(matches!(tl.encode(), Err(MessageError::InvalidCatalog(_))));
}

#[test]
fn encode_rejects_trailing_garbage_after_object() {
    // data_raw 全体が単一の JSON 値でなければならない。末尾の余剰文字は拒否される
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: br#"{"v":1} extra"#.to_vec(),
    }]);
    assert!(matches!(tl.encode(), Err(MessageError::InvalidCatalog(_))));
}

#[test]
fn encode_rejects_invalid_entry_in_multiple_entries() {
    // 検証は全エントリを検査する。1 エントリ目が正しくても 2 エントリ目が不正ならエラーになる
    let tl = MsfEventTimeline(vec![
        MsfEventTimelineEntry {
            index: MsfEventIndex::WallclockMs(1000),
            data_raw: br#"{"v":1}"#.to_vec(),
        },
        MsfEventTimelineEntry {
            index: MsfEventIndex::WallclockMs(2000),
            data_raw: vec![0x80, 0x81],
        },
    ]);
    assert!(matches!(tl.encode(), Err(MessageError::InvalidCatalog(_))));
}

#[test]
fn encode_preserves_raw_data_bytes() {
    // 検証のみ行い出力は再正規化しない。内部空白を含む data_raw がバイト単位で維持されることを確認する
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: br#"{"v": 1}"#.to_vec(),
    }]);
    let encoded = tl.encode().expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(encoded, br#"[{"T":1000,"data":{"v": 1}}]"#);
}

#[test]
fn encode_preserves_non_ascii_raw_data_bytes() {
    // UTF-8 マルチバイトを含む data_raw もエスケープせずバイト単位で維持される
    // こんにちは は UTF-8 で \xe3\x81\x93\xe3\x82\x93\xe3\x81\xab\xe3\x81\xa1\xe3\x81\xaf
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::Location(1, 2),
        data_raw: b"{\"msg\":\"\xe3\x81\x93\xe3\x82\x93\xe3\x81\xab\xe3\x81\xa1\xe3\x81\xaf\"}"
            .to_vec(),
    }]);
    let encoded = tl.encode().expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        encoded,
        b"[{\"L\":[1,2],\"data\":{\"msg\":\"\xe3\x81\x93\xe3\x82\x93\xe3\x81\xab\xe3\x81\xa1\xe3\x81\xaf\"}}]"
    );
}

// ─── 深ネスト JSON の深さ制限 (nojson の MAX_NESTING_DEPTH) ─────────────────
//
// このテスト群は nojson 0.3.13 以降の深さ制限 (MAX_NESTING_DEPTH = 128) を前提とする。
// 0.3.12 以前には深さ制限が無く、深ネスト JSON でスタックオーバーフロー (SIGABRT) する。

/// 深さ `depth` のネストした JSON object を構築する (最内は `{}`、深さ 1。depth は 1 以上)
fn nested_object_json(depth: usize) -> String {
    let mut s = String::new();
    for _ in 1..depth {
        s.push_str("{\"a\":");
    }
    s.push_str("{}");
    for _ in 1..depth {
        s.push('}');
    }
    s
}

/// 深さ `depth` のネストした JSON array を構築する (最内は `0`、深さ 1。depth は 1 以上)
fn nested_array_json(depth: usize) -> String {
    let mut s = String::new();
    for _ in 1..depth {
        s.push('[');
    }
    s.push('0');
    for _ in 1..depth {
        s.push(']');
    }
    s
}

/// 深ネスト JSON の decode が panic / abort せず `Err(MessageError::InvalidCatalog)` を返すこと
///
/// nojson パーサは深さ制限 (`MAX_NESTING_DEPTH`) を持ち、超過時はエラーを返す
/// (制限が無いと深さ約 200,000 の入力でスタックオーバーフローによりプロセスが abort する)。
/// data 単体の深さが制限を超える JSON を `MsfEventTimeline::decode` に渡しても abort しない
/// ことを検証する。同一の `RawJson::parse` を経由するため、このテストで decode 系 3 関数
/// (`MsfEventTimeline::decode` / `MsfMediaTimeline::decode` / `MsfCatalogDocument::decode`)
/// を代表できる。
///
/// index key は大文字の `T` にする。小文字だと index 欠如で先に `InvalidCatalog` になり、
/// 深さ制限が無くなってもこのテストが通ってしまうためである。
#[test]
fn decode_rejects_deeply_nested_document() {
    let data = nested_object_json(nojson::MAX_NESTING_DEPTH + 1);
    let json = format!("[{{\"T\":1000,\"data\":{data}}}]");
    assert!(matches!(
        MsfEventTimeline::decode(json.as_bytes()),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// 深ネスト配列を含む JSON の decode が panic / abort せず `Err(MessageError::InvalidCatalog)` を
/// 返すこと
///
/// nojson の深さ制限は `parse_object` と `parse_array` の両方に適用される。
/// ここでは「配列も累積深さ制限に参加する」ことを検証する (制限値そのものは
/// `parse_object` と同じ実装定数 `MAX_NESTING_DEPTH` に依存する)。
/// 深さ制限を検証するには、制限なし実装ではパース成功 → decode 成功となる入力を使わなければ
/// ならない。そのため index key は大文字の `T` にし、data には任意の JSON 値を受理する仕様
/// (draft-ietf-moq-msf-02 §8.2) に沿って深い配列をそのまま入れる。
#[test]
fn decode_rejects_deeply_nested_array_document() {
    let data = nested_array_json(nojson::MAX_NESTING_DEPTH + 1);
    let json = format!("[{{\"T\":1000,\"data\":{data}}}]");
    assert!(matches!(
        MsfEventTimeline::decode(json.as_bytes()),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// 深ネスト `data_raw` の encode が panic / abort せず `Err(MessageError::InvalidCatalog)` を
/// 返すこと
///
/// `validate_event_data_raw` も同一の `RawJson::parse` を経由するため、
/// 制限超過の `data_raw` は encode 時にエラーになる。
#[test]
fn encode_rejects_deeply_nested_data_raw() {
    let data = nested_object_json(nojson::MAX_NESTING_DEPTH + 1);
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: data.into_bytes(),
    }]);
    assert!(matches!(tl.encode(), Err(MessageError::InvalidCatalog(_))));
}

/// data_raw 深さ `MAX_NESTING_DEPTH - 1` は encode が成功するが decode はエラーになる
/// (既知の非対称) こと
///
/// `validate_event_data_raw` は data 単独の深さしか検証しないため、`MAX_NESTING_DEPTH - 1`
/// の `data_raw` は encode できる。一方 decode 時の文書全体の深さはトップレベル配列 +
/// エントリ object で +2 され、制限を超えるため `Err(MessageError::InvalidCatalog)` になる。
/// encode/decode の文書構造差による既知の非対称をテストで固定する (送信側は成功するため、
/// 受信側で初めてエラーになる障害パターン)。
#[test]
fn encode_succeeds_but_decode_rejects_at_document_boundary() {
    let data = nested_object_json(nojson::MAX_NESTING_DEPTH - 1);
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: data.into_bytes(),
    }]);
    let encoded = tl
        .encode()
        .expect("data 単独では制限内のため encode は成功すること");
    assert!(matches!(
        MsfEventTimeline::decode(&encoded),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// data_raw 深さ `MAX_NESTING_DEPTH` は encode が成功するが decode はエラーになること
///
/// encode 側の成功境界 (data 単独でちょうど制限内) を固定する。
/// decode は文書全体で +2 されるためエラーになる (`encode_succeeds_but_decode_rejects_at_document_boundary`
/// と同型の非対称)。
#[test]
fn encode_succeeds_but_decode_rejects_at_data_max_depth() {
    let data = nested_object_json(nojson::MAX_NESTING_DEPTH);
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: data.into_bytes(),
    }]);
    let encoded = tl
        .encode()
        .expect("data 単独で制限ちょうどのため encode は成功すること");
    assert!(matches!(
        MsfEventTimeline::decode(&encoded),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// `data_raw` 深さ `MAX_NESTING_DEPTH - 2` の roundtrip が成功すること
///
/// decode 時の文書全体の深さはトップレベル配列 + エントリ object で +2 されるため、
/// `data_raw` 深さ `MAX_NESTING_DEPTH - 2` がラウンドトリップ保証の境界になる
/// (`encode_succeeds_but_decode_rejects_at_document_boundary` の非対称との境界)。
/// なお +2 は event timeline の文書構造に依存する値であり、media timeline は
/// トップレベル + tracks 配列 + エントリで +3、catalog はトップレベル object で +1 になる。
/// 境界値は `nojson::MAX_NESTING_DEPTH` から導出し、ハードコードしない
/// (nojson のドキュメントは制限値の将来変更を明示している)。
#[test]
fn deep_data_raw_roundtrip_at_boundary() {
    let data = nested_object_json(nojson::MAX_NESTING_DEPTH - 2);
    let tl = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1000),
        data_raw: data.into_bytes(),
    }]);
    let encoded = tl.encode().expect("境界内の data_raw は encode できること");
    let decoded =
        MsfEventTimeline::decode(&encoded).expect("境界内の data_raw は decode できること");
    assert_eq!(decoded, tl);
}

/// event timeline の index が MediaPtsMs を参照する場合の depends 検証
#[test]
fn event_timeline_depends_validation_requires_media_timeline_dependency() {
    let mut catalog = MsfCatalog::new();
    let media = MsfTrack::new("media".to_string(), MsfPackaging::MediaTimeline, true);
    let mut event = MsfTrack::new("event".to_string(), MsfPackaging::EventTimeline, true);
    event.event_type = Some("com.example.cue".to_string());
    catalog.tracks.push(media);
    catalog.tracks.push(event);

    // MediaPtsMs を持たない timeline は depends なしでよい
    let no_media_pts = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::WallclockMs(1),
        data_raw: b"{}".to_vec(),
    }]);
    assert!(
        validate_event_timeline_depends(&catalog, &no_media_pts).is_ok(),
        "MediaPtsMs が無ければ depends を要求しないこと"
    );

    // MediaPtsMs を持つのに media timeline への依存が無ければ拒否する
    let media_pts = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::MediaPtsMs(1),
        data_raw: b"{}".to_vec(),
    }]);
    assert!(
        matches!(
            validate_event_timeline_depends(&catalog, &media_pts),
            Err(MessageError::InvalidCatalog(_))
        ),
        "MediaPtsMs を持つ場合は media timeline への依存を要求すること"
    );

    // media timeline track を depends に列挙すれば受理する
    catalog.tracks[1].depends = vec![MsfDependency::TrackName("media".to_string())];
    assert!(
        validate_event_timeline_depends(&catalog, &media_pts).is_ok(),
        "media timeline を depends に持つ場合は受理すること"
    );
}

/// Event Timeline の depends を track 単位で検証すること
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements): "If an Event Timeline
/// track has an index reference which refers to one or more Media Timeline tracks, then those
/// Media Timeline tracks MUST be listed in a 'depends' Section 5.2.15 field within the Event
/// Timeline track definition." catalog 全体の検証では depends を持たない track の payload が
/// 通ってしまうため、指定した track の depends を検証する。
#[test]
fn event_timeline_depends_for_track_checks_the_given_track() {
    let mut catalog = MsfCatalog::new();
    let media = MsfTrack::new("media".to_string(), MsfPackaging::MediaTimeline, true);
    let mut with_depends = MsfTrack::new("event-a".to_string(), MsfPackaging::EventTimeline, true);
    with_depends.event_type = Some("com.example.cue".to_string());
    with_depends.depends = vec![MsfDependency::TrackName("media".to_string())];
    let mut without_depends =
        MsfTrack::new("event-b".to_string(), MsfPackaging::EventTimeline, true);
    without_depends.event_type = Some("com.example.cue".to_string());
    catalog.tracks.push(media);
    catalog.tracks.push(with_depends);
    catalog.tracks.push(without_depends);

    let media_pts = MsfEventTimeline(vec![MsfEventTimelineEntry {
        index: MsfEventIndex::MediaPtsMs(1),
        data_raw: b"{}".to_vec(),
    }]);

    // depends に media timeline track を列挙した track は受理する
    assert!(
        validate_event_timeline_depends_for_track(&catalog, &catalog.tracks[1], &media_pts).is_ok(),
        "media timeline を depends に持つ track は M index の payload を受理すること"
    );
    // もう一方の track は depends を持たないため、同じ payload でも拒否する
    let error = validate_event_timeline_depends_for_track(&catalog, &catalog.tracks[2], &media_pts)
        .expect_err("depends を持たない track は M index の payload を拒否すること");
    assert!(
        matches!(&error, MessageError::InvalidCatalog(message) if message.contains("MUST depend on a media timeline track")),
        "depends 不足の InvalidCatalog であること: {error:?}"
    );

    // T (wallclock) と L (Location) index は Media Timeline track を参照しないため、depends が
    // 無い track でも受理する
    for index in [MsfEventIndex::WallclockMs(1), MsfEventIndex::Location(0, 0)] {
        let timeline = MsfEventTimeline(vec![MsfEventTimelineEntry {
            index,
            data_raw: b"{}".to_vec(),
        }]);
        assert!(
            validate_event_timeline_depends_for_track(&catalog, &catalog.tracks[2], &timeline)
                .is_ok(),
            "T / L index の payload は depends を要求しないこと"
        );
    }

    // eventtimeline でない track は M index の payload を扱えないため拒否する
    let error = validate_event_timeline_depends_for_track(&catalog, &catalog.tracks[0], &media_pts)
        .expect_err("eventtimeline でない track は M index で拒否されること");
    assert!(
        matches!(&error, MessageError::InvalidCatalog(message) if message.contains("MUST have packaging 'eventtimeline'")),
        "eventtimeline 以外を示す InvalidCatalog であること: {error:?}"
    );

    // renderGroup 参照でも media timeline track を depends にできる
    let mut media_with_group =
        MsfTrack::new("media-g".to_string(), MsfPackaging::MediaTimeline, true);
    media_with_group.render_group = Some(7);
    let mut by_group = MsfTrack::new("event-c".to_string(), MsfPackaging::EventTimeline, true);
    by_group.event_type = Some("com.example.cue".to_string());
    by_group.depends = vec![MsfDependency::RenderGroup(7)];
    catalog.tracks.push(media_with_group);
    catalog.tracks.push(by_group);
    assert!(
        validate_event_timeline_depends_for_track(&catalog, &catalog.tracks[4], &media_pts).is_ok(),
        "renderGroup で media timeline track を参照する track は受理すること"
    );

    // media timeline 以外の track 名を depends にしても満たさない
    let mut by_other_name = MsfTrack::new("event-d".to_string(), MsfPackaging::EventTimeline, true);
    by_other_name.event_type = Some("com.example.cue".to_string());
    by_other_name.depends = vec![MsfDependency::TrackName("event-a".to_string())];
    catalog.tracks.push(by_other_name);
    assert!(
        matches!(
            validate_event_timeline_depends_for_track(&catalog, &catalog.tracks[5], &media_pts),
            Err(MessageError::InvalidCatalog(_))
        ),
        "media timeline 以外の track 名への depends は満たさないこと"
    );
}

/// v02 の大文字 index key と任意 JSON 値の data が往復すること
#[test]
fn v02_index_keys_and_any_data_roundtrip() {
    // draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): index reference type は
    // T / L / M の 3 種で、1 つの timeline の全 record が同じ種別を使う (SHOULD)。
    for (json, expected_index, expected_key) in [
        (
            br#"[{"T":1000,"data":{"status":"ok"}}]"#.as_slice(),
            MsfEventIndex::WallclockMs(1000),
            "\"T\":1000",
        ),
        (
            br#"[{"L":[0,0],"data":"text"}]"#.as_slice(),
            MsfEventIndex::Location(0, 0),
            "\"L\":[0,0]",
        ),
        (
            br#"[{"M":2000,"data":[1,2,3]}]"#.as_slice(),
            MsfEventIndex::MediaPtsMs(2000),
            "\"M\":2000",
        ),
    ] {
        let timeline = MsfEventTimeline::decode(json).expect("v02 の index key を受理すること");
        assert_eq!(timeline.0[0].index, expected_index);
        let encoded = timeline.encode().expect("encode に成功すること");
        let decoded = MsfEventTimeline::decode(&encoded).expect("roundtrip できること");
        assert_eq!(decoded, timeline);
        let text = String::from_utf8(encoded).expect("JSON は UTF-8 であること");
        assert!(text.contains(expected_key));
        assert!(!text.contains("\"t\":"));
        assert!(!text.contains("\"l\":"));
        assert!(!text.contains("\"m\":"));
    }
}

/// record 間で index reference type が混在する event timeline を拒否すること
///
/// draft-ietf-moq-msf-02 §8.2 (Event Timeline data format): "Event timelines SHOULD use the
/// same index reference type for each record."
#[test]
fn mixed_index_reference_types_are_rejected() {
    for json in [
        br#"[{"T":1000,"data":{}},{"L":[0,0],"data":{}}]"#.as_slice(),
        br#"[{"L":[0,0],"data":{}},{"M":2000,"data":{}}]"#.as_slice(),
        br#"[{"T":1000,"data":{}},{"M":2000,"data":{}}]"#.as_slice(),
        br#"[{"T":1000,"data":{}},{"T":2000,"data":{}},{"L":[0,0],"data":{}}]"#.as_slice(),
    ] {
        let error = MsfEventTimeline::decode(json).expect_err("混在した index 種は拒否されること");
        assert!(
            matches!(&error, MessageError::InvalidCatalog(message) if message.contains("same index reference type")),
            "index 種の混在を示す InvalidCatalog であること: {error:?}"
        );
    }
    // 同じ index 種が複数あれば受理される
    MsfEventTimeline::decode(br#"[{"T":1000,"data":{}},{"T":2000,"data":{}}]"#)
        .expect("同じ index 種の record は受理されること");
    // 空配列と 1 件は受理される
    MsfEventTimeline::decode(br#"[]"#).expect("空の timeline は受理されること");
    MsfEventTimeline::decode(br#"[{"L":[0,0],"data":{}}]"#)
        .expect("1 件の timeline は受理されること");

    // encode でも混在した index 種を拒否する
    let mixed = MsfEventTimeline(vec![
        MsfEventTimelineEntry {
            index: MsfEventIndex::WallclockMs(1000),
            data_raw: b"{}".to_vec(),
        },
        MsfEventTimelineEntry {
            index: MsfEventIndex::Location(0, 0),
            data_raw: b"{}".to_vec(),
        },
    ]);
    let error = mixed
        .encode()
        .expect_err("encode でも混在した index 種は拒否されること");
    assert!(
        matches!(&error, MessageError::InvalidCatalog(message) if message.contains("same index reference type")),
        "encode の index 種の混在を示す InvalidCatalog であること: {error:?}"
    );
}

/// header data 付き decode が entry 列を返し、header の有無で失敗しないこと
#[test]
fn decode_with_header_does_not_interpret_header() {
    let json = br#"[{"T":1000,"data":{}}]"#;
    let with_header = MsfEventTimeline::decode_with_header(json, b"header")
        .expect("header data 付きでも decode できること");
    let without_header =
        MsfEventTimeline::decode_with_header(json, b"").expect("header なしでも decode できること");
    assert_eq!(with_header, without_header);
}

#[test]
fn media_pts_index_accepts_integer_valued_json_numbers() {
    let tl = MsfEventTimeline::decode(br#"[{"M":2002.0,"data":{}}]"#)
        .expect("2002.0 は整数として受理される");
    assert_eq!(tl.0[0].index, MsfEventIndex::MediaPtsMs(2002));
    let tl = MsfEventTimeline::decode(br#"[{"M":-1.0,"data":{}}]"#).expect("-1.0 は受理される");
    assert_eq!(tl.0[0].index, MsfEventIndex::MediaPtsMs(-1));
    assert!(matches!(
        MsfEventTimeline::decode(br#"[{"M":2002.5,"data":{}}]"#),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn wallclock_index_accepts_integer_valued_json_numbers() {
    let tl = MsfEventTimeline::decode(br#"[{"T":0.0,"data":{}}]"#).expect("0.0 は受理される");
    assert_eq!(tl.0[0].index, MsfEventIndex::WallclockMs(0));
    let tl = MsfEventTimeline::decode(br#"[{"T":18446744073709551615.0,"data":{}}]"#)
        .expect("u64::MAX の小数表記は受理される");
    assert_eq!(tl.0[0].index, MsfEventIndex::WallclockMs(u64::MAX));
    assert!(matches!(
        MsfEventTimeline::decode(br#"[{"T":-1,"data":{}}]"#),
        Err(MessageError::InvalidCatalog(_))
    ));
    assert!(matches!(
        MsfEventTimeline::decode(br#"[{"T":18446744073709551616,"data":{}}]"#),
        Err(MessageError::InvalidCatalog(_))
    ));
}

/// CMSF-02 §3.8.4 の例を record に変換できること
///
/// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline): index は `L`、data は 2 要素の整数
/// 配列で、1 要素目が SAP type (0〜3)、2 要素目が media presentation time (ms 単位の
/// floor) である。SAP type 1〜3 では T_SAP、SAP type 0 では Object 内 sample の最も早い
/// presentation time である。
#[test]
fn cmsf_sap_type_timeline_example_roundtrip() {
    let json = br#"[{"L":[0,0],"data":[2,0]},{"L":[0,60],"data":[2,2000]},{"L":[1,0],"data":[2,4000]},{"L":[1,60],"data":[2,6000]}]"#;
    let timeline = MsfEventTimeline::decode(json).expect("例を decode できること");
    let records =
        Vec::<CmsfSapTypeRecord>::try_from(&timeline).expect("例を record に変換できること");
    assert_eq!(
        records,
        vec![
            CmsfSapTypeRecord {
                group_id: 0,
                object_id: 0,
                sap_type: 2,
                time_ms: 0,
            },
            CmsfSapTypeRecord {
                group_id: 0,
                object_id: 60,
                sap_type: 2,
                time_ms: 2000,
            },
            CmsfSapTypeRecord {
                group_id: 1,
                object_id: 0,
                sap_type: 2,
                time_ms: 4000,
            },
            CmsfSapTypeRecord {
                group_id: 1,
                object_id: 60,
                sap_type: 2,
                time_ms: 6000,
            },
        ],
        "例の 4 record を読み出せること"
    );
    let rebuilt =
        MsfEventTimeline::try_from(records.as_slice()).expect("record を timeline に戻せること");
    assert_eq!(
        rebuilt, timeline,
        "record と timeline の相互変換が一致すること"
    );
}

/// SAP type 3 は Group の先頭以外の Object で使えること
///
/// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline): Group の最初の Object でだけ
/// SAP type 1 か 2 を要求し、それ以外の Object では SAP type 3 も許す。
#[test]
fn cmsf_sap_type_timeline_allows_sap_type_3_after_first_object() {
    let timeline =
        MsfEventTimeline::decode(br#"[{"L":[0,0],"data":[2,0]},{"L":[0,60],"data":[3,6000]}]"#)
            .expect("SAP type 3 を含む timeline を decode できること");
    let records =
        Vec::<CmsfSapTypeRecord>::try_from(&timeline).expect("例を record に変換できること");
    assert_eq!(
        records,
        vec![
            CmsfSapTypeRecord {
                group_id: 0,
                object_id: 0,
                sap_type: 2,
                time_ms: 0,
            },
            CmsfSapTypeRecord {
                group_id: 0,
                object_id: 60,
                sap_type: 3,
                time_ms: 6000,
            },
        ],
        "Group の先頭以外の Object で SAP type 3 を受理すること"
    );
}

/// CMSF の SAP Type timeline track の catalog 要件
///
/// draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements): track は
/// packaging eventtimeline、eventType org.ietf.moq.cmsf.sap、depends に対象 media track 名
/// 1 要素を持たなければならない。
#[test]
fn cmsf_sap_type_timeline_catalog_requires_single_track_name_depends() {
    let make = |depends: &str| {
        format!(
            r#"{{
                "version": "draft-02",
                "tracks": [
                    {{"name": "sap", "packaging": "eventtimeline", "isLive": true,
                      "eventType": "org.ietf.moq.cmsf.sap", "depends": {depends},
                      "mimeType": "application/json"}},
                    {{"name": "media", "packaging": "loc", "isLive": true}}
                ]
            }}"#
        )
    };
    MsfCatalogDocument::decode(
        make(r#"["media"]"#).as_bytes(),
        shiguredo_moqt::msf::MsfCompression::None,
    )
    .expect("対象 media track 名 1 要素の depends を持つ SAP Type timeline を受理すること");

    for depends in ["[]", r#"["media","media"]"#, "[1]"] {
        let json = make(depends);
        assert!(
            matches!(
                MsfCatalogDocument::decode(
                    json.as_bytes(),
                    shiguredo_moqt::msf::MsfCompression::None
                ),
                Err(MessageError::InvalidCatalog(_))
            ),
            "depends={depends} の SAP Type timeline を拒否すること"
        );
    }
}

/// SAP Type timeline として不正な entry を拒否すること
#[test]
fn cmsf_sap_type_timeline_rejects_invalid_entries() {
    // index が T / M の entry は拒否すること
    for json in [
        br#"[{"T":1000,"data":[2,0]}]"#.as_slice(),
        br#"[{"M":1000,"data":[2,0]}]"#.as_slice(),
    ] {
        let timeline = MsfEventTimeline::decode(json).expect("decode 自体は成功すること");
        assert!(
            matches!(
                Vec::<CmsfSapTypeRecord>::try_from(&timeline),
                Err(MessageError::InvalidCatalog(_))
            ),
            "index が L 以外の entry を拒否すること: {}",
            String::from_utf8_lossy(json)
        );
    }

    // data が 2 要素の整数配列でない entry は拒否すること
    for data in [
        "[]",
        "[2]",
        "[2,0,0]",
        r#"["2",0]"#,
        "[null,0]",
        "[true,0]",
        "[2.5,0]",
        "{}",
    ] {
        let json = format!(r#"[{{"L":[0,0],"data":{data}}}]"#);
        let timeline =
            MsfEventTimeline::decode(json.as_bytes()).expect("decode 自体は成功すること");
        assert!(
            matches!(
                Vec::<CmsfSapTypeRecord>::try_from(&timeline),
                Err(MessageError::InvalidCatalog(_))
            ),
            "data={data} を拒否すること"
        );
    }

    // SAP type が 0〜3 の範囲外の entry は拒否すること
    for json in [
        br#"[{"L":[0,0],"data":[4,0]}]"#.as_slice(),
        br#"[{"L":[0,1],"data":[255,0]}]"#.as_slice(),
    ] {
        let timeline = MsfEventTimeline::decode(json).expect("decode 自体は成功すること");
        assert!(
            matches!(
                Vec::<CmsfSapTypeRecord>::try_from(&timeline),
                Err(MessageError::InvalidCatalog(_))
            ),
            "範囲外の SAP type を拒否すること"
        );
    }

    // Object ID 0 (Group の先頭 Object) で SAP type が 3 の entry は拒否すること
    let timeline = MsfEventTimeline::decode(br#"[{"L":[0,0],"data":[3,0]}]"#)
        .expect("decode 自体は成功すること");
    assert!(
        matches!(
            Vec::<CmsfSapTypeRecord>::try_from(&timeline),
            Err(MessageError::InvalidCatalog(_))
        ),
        "Group の先頭 Object で SAP type 3 を拒否すること"
    );
}

/// 整数値の JSON number を整数として受理すること
#[test]
fn cmsf_sap_type_timeline_accepts_integer_valued_json_numbers() {
    let timeline = MsfEventTimeline::decode(br#"[{"L":[0,1],"data":[2.0,1000.0]}]"#)
        .expect("decode 自体は成功すること");
    let records = Vec::<CmsfSapTypeRecord>::try_from(&timeline)
        .expect("2.0 / 1000.0 を整数として受理すること");
    assert_eq!(
        records,
        vec![CmsfSapTypeRecord {
            group_id: 0,
            object_id: 1,
            sap_type: 2,
            time_ms: 1000,
        }],
        "整数値の JSON number を整数として読むこと"
    );
}

/// 不正な record を timeline に変換しないこと
#[test]
fn cmsf_sap_type_records_reject_invalid_values() {
    // SAP type が範囲外の record は拒否すること
    for sap_type in [4, 255] {
        let records = [CmsfSapTypeRecord {
            group_id: 0,
            object_id: 1,
            sap_type,
            time_ms: 0,
        }];
        assert!(
            matches!(
                MsfEventTimeline::try_from(records.as_slice()),
                Err(MessageError::InvalidCatalog(_))
            ),
            "範囲外の SAP type {sap_type} を拒否すること"
        );
    }

    // Group の先頭 Object で SAP type が 3 の record は拒否すること
    let records = [CmsfSapTypeRecord {
        group_id: 0,
        object_id: 0,
        sap_type: 3,
        time_ms: 0,
    }];
    assert!(
        matches!(
            MsfEventTimeline::try_from(records.as_slice()),
            Err(MessageError::InvalidCatalog(_))
        ),
        "Group の先頭 Object の SAP type 3 を拒否すること"
    );
}

/// SAP Type timeline の eventType が CMSF-02 §3.8.1 の値であること
///
/// draft-ietf-moq-cmsf-02 §3.8.1 (SAP Type timeline): track の `eventType` は
/// `org.ietf.moq.cmsf.sap` でなければならない。
#[test]
fn cmsf_sap_type_event_type_matches_the_specification() {
    assert_eq!(
        CMSF_SAP_TYPE_EVENT_TYPE, "org.ietf.moq.cmsf.sap",
        "eventType の定数が仕様の値と一致すること"
    );
}

/// テスト用の SAP Type timeline を record の組から組み立てる
fn sap_type_timeline(records: &[(u64, u64, u8, i64)]) -> MsfEventTimeline {
    let records: Vec<CmsfSapTypeRecord> = records
        .iter()
        .map(
            |&(group_id, object_id, sap_type, time_ms)| CmsfSapTypeRecord {
                group_id,
                object_id,
                sap_type,
                time_ms,
            },
        )
        .collect();
    MsfEventTimeline::try_from(records.as_slice())
        .expect("テスト用の SAP Type timeline を組み立てられること")
}

/// SAP Type timeline の independent timeline が置き換え、incremental update が追加すること
///
/// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): independent timeline は
/// その時点でアクセス可能な record のスナップショットであり、incremental update は直前の
/// Object から追加された record だけを含む。MSF-02 §8.2 (Event Timeline data format) と
/// CMSF-02 §3.8.1 (SAP Type timeline) は record の並び順を MUST にしていないため、状態は
/// Location の昇順に正規化する。
#[test]
fn cmsf_sap_type_timeline_state_replaces_and_appends_records() {
    let mut state = CmsfSapTypeTimeline::new();
    assert!(state.is_empty(), "初期状態は空であること");
    assert_eq!(state.len(), 0, "初期状態の record 数は 0 であること");

    state
        .apply_independent(&sap_type_timeline(&[
            (1, 0, 2, 4000),
            (0, 0, 2, 0),
            (0, 60, 3, 2000),
        ]))
        .expect("independent timeline を適用できること");
    let expected = [
        CmsfSapTypeRecord {
            group_id: 0,
            object_id: 0,
            sap_type: 2,
            time_ms: 0,
        },
        CmsfSapTypeRecord {
            group_id: 0,
            object_id: 60,
            sap_type: 3,
            time_ms: 2000,
        },
        CmsfSapTypeRecord {
            group_id: 1,
            object_id: 0,
            sap_type: 2,
            time_ms: 4000,
        },
    ];
    assert_eq!(
        state.records(),
        expected.as_slice(),
        "independent timeline の record を Location 昇順に保持すること"
    );
    assert_eq!(
        state.get(0, 60).map(|record| record.time_ms),
        Some(2000),
        "Location から record を引けること"
    );
    assert!(
        state.get(0, 1).is_none(),
        "存在しない Location の record は返さないこと"
    );

    state
        .apply_incremental(&sap_type_timeline(&[(2, 0, 2, 6000), (1, 60, 1, 5000)]))
        .expect("incremental update を適用できること");
    assert_eq!(
        state.len(),
        5,
        "incremental update の record を追加すること"
    );
    assert_eq!(
        state
            .records()
            .iter()
            .map(|record| (record.group_id, record.object_id))
            .collect::<Vec<_>>(),
        vec![(0, 0), (0, 60), (1, 0), (1, 60), (2, 0)],
        "既存の record を保ったまま Location 昇順に追加すること"
    );
    assert_eq!(
        state
            .to_timeline()
            .expect("保持している record を timeline に戻せること"),
        sap_type_timeline(&[
            (0, 0, 2, 0),
            (0, 60, 3, 2000),
            (1, 0, 2, 4000),
            (1, 60, 1, 5000),
            (2, 0, 2, 6000),
        ]),
        "保持している record 列と timeline が一致すること"
    );

    // §3.8.3 は空配列を禁止しない。incremental の空配列は追加する record がない更新であり、
    // independent の空配列はアクセス可能な record がまだ無いスナップショットである
    state
        .apply_incremental(&sap_type_timeline(&[]))
        .expect("空の incremental update は受理されること");
    assert_eq!(
        state.len(),
        5,
        "空の incremental update で state が変わらないこと"
    );
    state
        .apply_independent(&sap_type_timeline(&[]))
        .expect("空の independent timeline は受理されること");
    assert!(
        state.is_empty(),
        "空の independent timeline で state が空になること"
    );
}

/// 重複・逆順・不正な record を拒否し、失敗時に状態を変えないこと
///
/// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): incremental update は既存の
/// record に追加する record だけを含む。1 media Object について record は 1 つだけなので、
/// payload 内の重複 Location と既存の最大 Location 以下の record を拒否する。record の
/// 検証には既存の `Vec<CmsfSapTypeRecord>::try_from(&MsfEventTimeline)` を使う。
#[test]
fn cmsf_sap_type_timeline_state_rejects_duplicate_and_older_records_atomically() {
    let mut state = CmsfSapTypeTimeline::new();
    state
        .apply_independent(&sap_type_timeline(&[(0, 0, 2, 0), (0, 10, 2, 100)]))
        .expect("initial independent timeline を適用できること");
    let before = state.records().to_vec();

    // 1 つの payload 内の重複 Location は拒否し、状態を変えない
    let error = state
        .apply_incremental(&sap_type_timeline(&[(0, 20, 2, 200), (0, 20, 2, 200)]))
        .expect_err("incremental update 内の重複 Location を拒否すること");
    assert!(
        error.to_string().contains("duplicate Location"),
        "重複 Location として分かること: {error}"
    );
    assert_eq!(
        state.records(),
        before.as_slice(),
        "失敗時に状態を変えないこと"
    );

    // independent timeline 内の重複 Location も拒否し、既存の状態を残す
    let error = state
        .apply_independent(&sap_type_timeline(&[(0, 0, 2, 0), (0, 0, 2, 0)]))
        .expect_err("independent timeline 内の重複 Location を拒否すること");
    assert!(
        error.to_string().contains("duplicate Location"),
        "重複 Location として分かること: {error}"
    );
    assert_eq!(
        state.records(),
        before.as_slice(),
        "失敗時に状態を変えないこと"
    );

    // 既存と同じ Location は重複として拒否する
    let error = state
        .apply_incremental(&sap_type_timeline(&[(0, 10, 2, 100)]))
        .expect_err("既存と同じ Location を拒否すること");
    assert!(
        error.to_string().contains("duplicate Location"),
        "重複 Location として分かること: {error}"
    );
    assert_eq!(
        state.records(),
        before.as_slice(),
        "失敗時に状態を変えないこと"
    );

    // 既存の最大 Location より前の Location は追加できない
    let error = state
        .apply_incremental(&sap_type_timeline(&[(0, 5, 2, 50)]))
        .expect_err("既存の最大 Location より前の Location を拒否すること");
    assert!(
        error.to_string().contains("not after"),
        "既存の最大 Location より後でないとして分かること: {error}"
    );
    assert_eq!(
        state.records(),
        before.as_slice(),
        "失敗時に状態を変えないこと"
    );

    // index が L でない entry は既存の record 検証で拒否し、状態を変えない
    let invalid_index = MsfEventTimeline::decode(br#"[{"T":1000,"data":[2,0]}]"#)
        .expect("JSON を decode できること");
    let error = state
        .apply_incremental(&invalid_index)
        .expect_err("index が L でない entry を拒否すること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "InvalidCatalog であること"
    );
    assert_eq!(
        state.records(),
        before.as_slice(),
        "失敗時に状態を変えないこと"
    );

    // Object ID 0 で SAP type 3 の record は既存の record 検証で拒否し、状態を変えない
    let invalid_sap_type = MsfEventTimeline::decode(br#"[{"L":[1,0],"data":[3,0]}]"#)
        .expect("JSON を decode できること");
    let error = state
        .apply_independent(&invalid_sap_type)
        .expect_err("Group の先頭 Object の SAP type 3 を拒否すること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "InvalidCatalog であること"
    );
    assert_eq!(
        state.records(),
        before.as_slice(),
        "失敗時に状態を変えないこと"
    );
}

/// timeline track の Object Location から independent / incremental を切り替えること
///
/// draft-ietf-moq-cmsf-02 §3.8.3 (SAP Type timeline updating): Group の先頭 Object (Object ID 0)
/// は independent timeline、2 番目以降の Object (Object ID 1 以上) は incremental update である。
/// 適用済みの timeline Group より前の Object と、適用済みの Object と同じかそれより前の
/// Location は `MsfCatalogReceiver` と同じく二重適用・逆戻りとして無視する。
#[test]
fn cmsf_sap_type_timeline_state_tracks_timeline_object_locations() {
    let mut state = CmsfSapTypeTimeline::new();
    let independent = sap_type_timeline(&[(0, 0, 2, 0)]);
    let outcome = state
        .apply_object(
            Location {
                group_id: 0,
                object_id: 0,
            },
            &independent,
        )
        .expect("Object ID 0 の independent timeline を適用できること");
    assert_eq!(
        outcome,
        CmsfSapTypeTimelineOutcome::Replaced,
        "Object ID 0 は independent timeline として置き換えること"
    );
    assert_eq!(
        state.len(),
        1,
        "independent timeline の record を保持すること"
    );

    let outcome = state
        .apply_object(
            Location {
                group_id: 0,
                object_id: 1,
            },
            &sap_type_timeline(&[(0, 10, 2, 100)]),
        )
        .expect("Object ID 1 の incremental update を適用できること");
    assert_eq!(
        outcome,
        CmsfSapTypeTimelineOutcome::IncrementalApplied,
        "Object ID 1 以降は incremental update として追加すること"
    );
    assert_eq!(
        state.len(),
        2,
        "incremental update の record を追加すること"
    );

    // 重複・逆順の timeline Object は payload を検証する前に無視する。FETCH 応答と購読で
    // 同じ Object が届いても、payload の record エラーとして扱わない
    let invalid = MsfEventTimeline::decode(br#"[{"T":1000,"data":[2,0]}]"#)
        .expect("JSON を decode できること");
    let outcome = state
        .apply_object(
            Location {
                group_id: 0,
                object_id: 1,
            },
            &invalid,
        )
        .expect("重複した timeline Object は無視されること");
    assert!(
        matches!(outcome, CmsfSapTypeTimelineOutcome::Ignored(_)),
        "重複した timeline Object を Ignored にすること"
    );
    assert_eq!(state.len(), 2, "無視した Object で状態を変えないこと");

    let outcome = state
        .apply_object(
            Location {
                group_id: 0,
                object_id: 0,
            },
            &independent,
        )
        .expect("逆順の timeline Object は無視されること");
    assert!(
        matches!(outcome, CmsfSapTypeTimelineOutcome::Ignored(_)),
        "逆順の timeline Object を Ignored にすること"
    );

    // 新しい Group の先頭 Object は independent timeline として前の Group の record を置き換える
    let new_group = sap_type_timeline(&[(1, 0, 2, 4000)]);
    let outcome = state
        .apply_object(
            Location {
                group_id: 1,
                object_id: 0,
            },
            &new_group,
        )
        .expect("新しい Group の independent timeline を適用できること");
    assert_eq!(
        outcome,
        CmsfSapTypeTimelineOutcome::Replaced,
        "新しい Group の Object ID 0 で置き換えること"
    );
    assert!(
        state.get(0, 0).is_none(),
        "independent timeline で前の Group の record が置き換わること"
    );
    assert_eq!(
        state.get(1, 0).map(|record| record.time_ms),
        Some(4000),
        "新しい Group の record を保持すること"
    );

    // 古い timeline Group の Object は無視する
    let outcome = state
        .apply_object(
            Location {
                group_id: 0,
                object_id: 100,
            },
            &independent,
        )
        .expect("古い Group の timeline Object は無視されること");
    assert!(
        matches!(outcome, CmsfSapTypeTimelineOutcome::Ignored(_)),
        "古い Group の timeline Object を Ignored にすること"
    );

    // 空の incremental update は受理し、timeline Object の適用済み Location だけを進める
    let outcome = state
        .apply_object(
            Location {
                group_id: 1,
                object_id: 1,
            },
            &sap_type_timeline(&[]),
        )
        .expect("空の incremental update は受理されること");
    assert_eq!(
        outcome,
        CmsfSapTypeTimelineOutcome::IncrementalApplied,
        "空の incremental update を受理すること"
    );
    assert_eq!(
        state.len(),
        1,
        "空の incremental update で record が変わらないこと"
    );

    // 不正な payload の Object は Err にし、適用済み Location を進めない。同じ Location を
    // 正しい payload で再送したときは適用できる
    let error = state
        .apply_object(
            Location {
                group_id: 1,
                object_id: 2,
            },
            &invalid,
        )
        .expect_err("不正な timeline payload は Err になること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "InvalidCatalog であること"
    );
    let outcome = state
        .apply_object(
            Location {
                group_id: 1,
                object_id: 2,
            },
            &sap_type_timeline(&[(1, 10, 2, 5000)]),
        )
        .expect("同じ Location の正しい payload を適用できること");
    assert_eq!(
        outcome,
        CmsfSapTypeTimelineOutcome::IncrementalApplied,
        "失敗した Object の Location を進めないこと"
    );
    assert_eq!(state.len(), 2, "正しい payload の record を追加すること");

    // 途中参加で Group の先頭 Object を取り逃した場合は、空の状態への incremental update を
    // 受理してソートして保持する。後から同じ Group の Object 0 が届いても Location が
    // 戻るため無視する
    let mut mid_group_state = CmsfSapTypeTimeline::new();
    let outcome = mid_group_state
        .apply_object(
            Location {
                group_id: 5,
                object_id: 2,
            },
            &sap_type_timeline(&[(5, 0, 2, 0)]),
        )
        .expect("途中参加の incremental update を受理できること");
    assert_eq!(
        outcome,
        CmsfSapTypeTimelineOutcome::IncrementalApplied,
        "空の状態でも incremental update を適用すること"
    );
    assert_eq!(mid_group_state.len(), 1, "受理した record を保持すること");
    let outcome = mid_group_state
        .apply_object(
            Location {
                group_id: 5,
                object_id: 0,
            },
            &sap_type_timeline(&[(5, 0, 2, 0)]),
        )
        .expect("取り逃した Object 0 は逆順として無視されること");
    assert!(
        matches!(outcome, CmsfSapTypeTimelineOutcome::Ignored(_)),
        "取り逃した independent Object を後から適用しないこと"
    );
}

/// event timeline track をカタログへ追加し、encode / decode できること
///
/// draft-ietf-moq-msf-02 §8.3 (Event Timeline Catalog requirements): event timeline track は
/// `packaging` が `eventtimeline` で `eventType` を持つ。draft-ietf-moq-cmsf-02 §3.8.2
/// (SAP Type timeline catalog requirements): SAP Type timeline track は `eventType` が
/// `org.ietf.moq.cmsf.sap` で、`depends` に対象 media track 名 1 要素を持つ。
#[test]
fn catalog_builder_adds_a_sap_type_timeline_track() {
    let video = VideoTrackParams {
        track_name: "video",
        namespace: "ns",
        packaging: MsfPackaging::Loc,
        init_segment: None,
        codec: "avc1.640028",
        width: 1280,
        height: 720,
        fps: Some(30),
        bitrate: 2000,
        max_group_duration_ms: None,
        stream_mapping: StreamMapping::Group,
        video_config_in_objects: false,
        content_protection_ref_ids: None,
    };
    let audio = AudioTrackParams {
        track_name: "audio",
        namespace: "ns",
        packaging: MsfPackaging::Loc,
        init_segment: None,
        codec: "opus",
        samplerate: 48_000,
        channel_config: "2",
        bitrate: 128,
        audio_config_in_objects: false,
        content_protection_ref_ids: None,
    };
    let depends = [MsfDependency::TrackName("video".to_string())];
    let event = EventTimelineTrackParams {
        track_name: "sap",
        namespace: "ns",
        event_type: CMSF_SAP_TYPE_EVENT_TYPE,
        depends: &depends,
        is_live: true,
    };
    let sync = CatalogSyncParams {
        render_group: 1,
        target_latency_ms: 200,
    };
    let encoded = build_catalog_json_with_event_timelines(
        Some(&video),
        Some(&audio),
        &[event],
        sync,
        &[],
        &[],
    )
    .expect("SAP Type timeline を含むカタログを組み立てられること");
    let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
        .expect("組み立てたカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = decoded else {
        panic!("catalog builder は Full カタログを作ること");
    };
    assert_eq!(
        catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect::<Vec<_>>(),
        vec!["video", "audio", "sap"],
        "event timeline track は media track の後に追加されること"
    );
    let sap = &catalog.tracks[2];
    assert_eq!(
        sap.packaging,
        MsfPackaging::EventTimeline,
        "SAP Type timeline の packaging が eventtimeline であること"
    );
    assert_eq!(
        sap.event_type.as_deref(),
        Some(CMSF_SAP_TYPE_EVENT_TYPE),
        "SAP Type timeline の eventType が CMSF の値であること"
    );
    assert_eq!(
        sap.depends,
        vec![MsfDependency::TrackName("video".to_string())],
        "SAP Type timeline の depends が対象 media track 名 1 要素であること"
    );
    assert!(sap.is_live, "is_live を引き継ぐこと");
    assert_eq!(
        sap.namespace.as_deref(),
        Some("ns"),
        "namespace を引き継ぐこと"
    );
    assert!(
        sap.role.is_none(),
        "SAP Type timeline track に role を載せないこと"
    );
    assert!(
        sap.codec.is_none(),
        "SAP Type timeline track に codec を載せないこと"
    );
    assert!(
        sap.init_ref.is_none(),
        "SAP Type timeline track に initRef を載せないこと"
    );
    assert!(
        sap.content_protection_ref_ids.is_none(),
        "SAP Type timeline track に contentProtectionRefIDs を載せないこと"
    );

    // 生成したカタログを再 encode しても検証を通ること
    MsfCatalogDocument::Full(catalog)
        .encode(MsfCompression::None)
        .expect("組み立てたカタログを再 encode できること");
}

/// event timeline track と cmaf 映像の `emsg` を同時に組み立てられること
///
/// moq-pub の `--sap-timeline` と `--emsg-*` の併用が通る公開 API を固定する。
#[test]
fn catalog_builder_adds_a_sap_type_timeline_track_and_emsg_together() {
    let video = VideoTrackParams {
        track_name: "video",
        namespace: "ns",
        packaging: MsfPackaging::Cmaf,
        init_segment: Some(&[0x00]),
        codec: "av01.0.08M.08",
        width: 1280,
        height: 720,
        fps: Some(30),
        bitrate: 2000,
        max_group_duration_ms: None,
        stream_mapping: StreamMapping::Group,
        video_config_in_objects: false,
        content_protection_ref_ids: None,
    };
    let depends = [MsfDependency::TrackName("video".to_string())];
    let event = EventTimelineTrackParams {
        track_name: "sap",
        namespace: "ns",
        event_type: CMSF_SAP_TYPE_EVENT_TYPE,
        depends: &depends,
        is_live: true,
    };
    let sync = CatalogSyncParams {
        render_group: 1,
        target_latency_ms: 200,
    };
    let encoded = build_catalog_json_with_event_timelines_and_emsg(
        Some(&video),
        None,
        &[event],
        sync,
        &[],
        &[],
        Some(CatalogEmsgParams {
            scheme_id_uri: "urn:example:emsg",
            value: Some("event-1"),
        }),
    )
    .expect("event timeline と emsg を同時に含むカタログを組み立てられること");
    let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
        .expect("組み立てたカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = decoded else {
        panic!("catalog builder は Full カタログを作ること");
    };
    assert_eq!(
        catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect::<Vec<_>>(),
        vec!["video", "sap"],
        "event timeline track は映像 track の後に追加されること"
    );
    assert_eq!(
        catalog.tracks[0].emsg,
        Some(vec![CmsfEmsg {
            scheme_id_uri: "urn:example:emsg".to_string(),
            value: Some("event-1".to_string()),
        }]),
        "映像 track に emsg 宣言が載ること"
    );
    let sap = &catalog.tracks[1];
    assert_eq!(sap.packaging, MsfPackaging::EventTimeline);
    assert_eq!(sap.event_type.as_deref(), Some(CMSF_SAP_TYPE_EVENT_TYPE));
    assert_eq!(
        sap.depends,
        vec![MsfDependency::TrackName("video".to_string())]
    );
    assert!(sap.is_live);
}

/// SAP Type timeline track の depends 要件を満たさないカタログを組み立てられないこと
#[test]
fn catalog_builder_rejects_a_sap_type_timeline_without_one_media_track_dependency() {
    let video = VideoTrackParams {
        track_name: "video",
        namespace: "ns",
        packaging: MsfPackaging::Loc,
        init_segment: None,
        codec: "avc1.640028",
        width: 1280,
        height: 720,
        fps: Some(30),
        bitrate: 2000,
        max_group_duration_ms: None,
        stream_mapping: StreamMapping::Group,
        video_config_in_objects: false,
        content_protection_ref_ids: None,
    };
    let depends: [MsfDependency; 0] = [];
    let event = EventTimelineTrackParams {
        track_name: "sap",
        namespace: "ns",
        event_type: CMSF_SAP_TYPE_EVENT_TYPE,
        depends: &depends,
        is_live: true,
    };
    let sync = CatalogSyncParams {
        render_group: 1,
        target_latency_ms: 200,
    };
    let error =
        build_catalog_json_with_event_timelines(Some(&video), None, &[event], sync, &[], &[])
            .expect_err("depends が空の SAP Type timeline を拒否すること");
    assert!(
        matches!(error, MessageError::InvalidCatalog(_)),
        "InvalidCatalog であること"
    );
    assert!(
        error.to_string().contains("depends"),
        "depends の要件違反として分かること: {error}"
    );
}

/// event timeline track だけのカタログを組み立てられること
#[test]
fn catalog_builder_allows_an_event_timeline_only_catalog() {
    let depends: [MsfDependency; 0] = [];
    let event = EventTimelineTrackParams {
        track_name: "events",
        namespace: "ns",
        event_type: "com.example.events",
        depends: &depends,
        is_live: true,
    };
    let sync = CatalogSyncParams {
        render_group: 1,
        target_latency_ms: 200,
    };
    let encoded = build_catalog_json_with_event_timelines(None, None, &[event], sync, &[], &[])
        .expect("event timeline track だけのカタログを組み立てられること");
    let decoded = MsfCatalogDocument::decode(&encoded, MsfCompression::None)
        .expect("組み立てたカタログを decode できること");
    let MsfCatalogDocument::Full(catalog) = decoded else {
        panic!("catalog builder は Full カタログを作ること");
    };
    assert_eq!(
        catalog.tracks.len(),
        1,
        "event timeline track を 1 つ持つこと"
    );
    assert_eq!(
        catalog.tracks[0].packaging,
        MsfPackaging::EventTimeline,
        "packaging が eventtimeline であること"
    );
    assert_eq!(
        catalog.tracks[0].event_type.as_deref(),
        Some("com.example.events"),
        "eventType を保持すること"
    );
}
