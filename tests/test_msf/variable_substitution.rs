use super::*;

#[test]
fn resolve_basic_substitution() {
    // `%id%` が fragment 値で置換されること
    let json = br#"{"version":"draft-02","tracks":[{"name":"cmcdv2-%id%","packaging":"loc","isLive":true}]}"#;
    let resolved =
        resolve_catalog_variables(json, "id=bob").expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("cmcdv2-bob"));
    assert!(!text.contains("%id%"));
    let doc =
        MsfCatalogDocument::decode(text.as_bytes(), shiguredo_moqt::msf::MsfCompression::None)
            .expect("テストフィクスチャの前提条件を満たす");
    assert!(matches!(doc, MsfCatalogDocument::Full(_)));
}

#[test]
fn resolve_with_reserved_params_ignored() {
    // §11.1 形の予約パラメータ混じり fragment でも変数は解決されること
    let json = br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"authInfo":{"cat":"%token%"}}]}"#;
    let resolved =
        resolve_catalog_variables(json, "msf:ns--catalog&token=abc&location-range=16.24")
            .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"cat\":\"abc\""));
}

#[test]
fn resolve_at_value() {
    // 値の `@` は受理され置換されること
    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%id%","packaging":"loc","isLive":true}]}"#;
    let resolved =
        resolve_catalog_variables(json, "id=a@b").expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"a@b\""));
}
#[test]
fn resolve_section_5_2_43_full_form() {
    // §5.2.43 例の fragment 形 (先頭の `=` なし要素付き) でも解決できること
    let json = br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"authInfo":{"cat":"%token%"}}]}"#;
    let resolved = resolve_catalog_variables(json, "namespace--name&token=XYZ789")
        .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"cat\":\"XYZ789\""));
}

#[test]
fn resolve_first_wins() {
    // 重複キーは先勝ちで解決されること
    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%id%","packaging":"loc","isLive":true}]}"#;
    let resolved =
        resolve_catalog_variables(json, "id=a&id=b").expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"a\""));
}

#[test]
fn resolve_name_case_sensitive() {
    // 変数名の大文字小文字は区別されること
    let json = br#"{"version":"draft-02","tracks":[{"name":"%id%-%ID%","packaging":"loc","isLive":true}]}"#;
    let resolved =
        resolve_catalog_variables(json, "id=a&ID=b").expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"a-b\""));
}

#[test]
fn resolve_msf_prefixed_fragment() {
    // `msf:` 付き fragment 全体でも変数は解決されること (先頭要素は無視される)
    let json = br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"authInfo":{"cat":"%token%"}}]}"#;
    let resolved = resolve_catalog_variables(json, "msf:ns--catalog&token=XYZ789")
        .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"cat\":\"XYZ789\""));
}

#[test]
fn resolve_msf_track_identifier_with_equals_is_not_a_variable_pair() {
    // track-identifier は `=` を含み得るが、先頭要素を変数ペアとして解釈しないこと
    let json = br#"{"version":"draft-02","tracks":[{"name":"%msf:ns%","packaging":"loc","isLive":true,"label":"%token%"}]}"#;
    let resolved = resolve_catalog_variables(json, "msf:ns=foo--track&token=real")
        .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(
        text.contains("\"name\":\"%msf:ns%\""),
        "track-identifier の `=` を変数ペアとして使わないこと: {text}"
    );
    assert!(
        text.contains("\"label\":\"real\""),
        "先頭要素の後ろの変数は解決すること: {text}"
    );
}

#[test]
fn resolve_error_kinds() {
    // 未閉じと不正参照でメッセージ種別が異なること
    let unclosed = br#"{"name":"%id"}"#;
    let Err(MessageError::InvalidCatalog(reason)) = resolve_catalog_variables(unclosed, "id=bob")
    else {
        panic!("未閉じで失敗すること");
    };
    assert!(reason.contains("unclosed"), "未閉じであること: {reason}");
    let invalid = br#"{"name":"%a b%"}"#;
    let Err(MessageError::InvalidCatalog(reason)) = resolve_catalog_variables(invalid, "id=bob")
    else {
        panic!("不正参照で失敗すること");
    };
    assert!(
        reason.contains("invalid variable reference"),
        "不正参照であること: {reason}"
    );
}

#[test]
fn resolve_error_contains_position() {
    // 不正参照エラーは開始バイト位置を含むこと
    let json = br#"{"name":"%a b%"}"#;
    let Err(MessageError::InvalidCatalog(reason)) = resolve_catalog_variables(json, "id=bob")
    else {
        panic!("不正参照で失敗すること");
    };
    assert!(reason.contains("byte 9"), "位置付きであること: {reason}");
}
#[test]
fn resolve_section_5_2_43_example() {
    // §5.2.43 例: token=XYZ789 が "cat": "%token%" に代入されること
    let json = br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"authInfo":{"cat":"%token%"}}]}"#;
    let resolved = resolve_catalog_variables(json, "token=XYZ789")
        .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("\"cat\":\"XYZ789\""));
}

#[test]
fn resolve_undefined_kept() {
    // 未定義変数の参照は保持されること
    let json = br#"{"version":"draft-02","tracks":[{"name":"%missing%","packaging":"loc","isLive":true}]}"#;
    let resolved =
        resolve_catalog_variables(json, "id=bob").expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("%missing%"));
}

#[test]
fn resolve_name_charset_and_case() {
    // 変数名の `-`・`_` と大文字小文字の区別
    let json = br#"{"version":"draft-02","tracks":[{"name":"%my-id_X%-%MY-ID%","packaging":"loc","isLive":true}]}"#;
    let resolved = resolve_catalog_variables(json, "my-id_X=a&MY-ID=b")
        .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(text.contains("a-b"));
}

#[test]
fn resolve_multiple_variables() {
    // §5.6.14 形の複数変数同時置換 (token / id / event)。3 変数すべて置換されること
    // (§5.6.14 は authInfo の cat にトークン変数を置く例である)
    let json = br#"{"version":"draft-02","tracks":[{"name":"%event%","namespace":"%id%","packaging":"loc","isLive":true,"authInfo":{"cat":"%token%"}}]}"#;
    let resolved = resolve_catalog_variables(json, "token=1234&id=bob&event=xyz")
        .expect("テストフィクスチャの前提条件を満たす");
    let text = String::from_utf8(resolved).expect("テストフィクスチャの前提条件を満たす");
    assert!(!text.contains("%token%"));
    assert!(!text.contains("%id%"));
    assert!(!text.contains("%event%"));
    let doc =
        MsfCatalogDocument::decode(text.as_bytes(), shiguredo_moqt::msf::MsfCompression::None)
            .expect("テストフィクスチャの前提条件を満たす");
    assert!(matches!(doc, MsfCatalogDocument::Full(_)));
}

#[test]
fn resolve_propagates_fragment_error() {
    // 参照される値の文字種外は resolve から伝播すること
    // (参照されない予約パラメータ等は不問とする)
    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%id%","packaging":"loc","isLive":true}]}"#;
    assert!(matches!(
        resolve_catalog_variables(json, "id=a,b"),
        Err(MessageError::InvalidCatalog(_))
    ));
    assert!(matches!(
        resolve_catalog_variables(json, "#id=bob"),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn fragment_pairs_edge_cases() {
    // 重複キーは両方保持され、空値は空文字列として受理されること
    let pairs =
        parse_fragment_pairs("id=a&id=b&empty=").expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        pairs,
        vec![
            ("id".to_string(), "a".to_string()),
            ("id".to_string(), "b".to_string()),
            ("empty".to_string(), String::new())
        ]
    );
    // 空の変数名は reject されること
    assert!(matches!(
        parse_fragment_pairs("=x"),
        Err(MessageError::InvalidCatalog(_))
    ));
}

#[test]
fn fragment_pairs_parse() {
    // `=` を含まない要素は無視されること
    let pairs = parse_fragment_pairs("id=bob&flag&event=xyz")
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        pairs,
        vec![
            ("id".to_string(), "bob".to_string()),
            ("event".to_string(), "xyz".to_string())
        ]
    );
    // 値文字種外は reject されること
    assert!(matches!(
        parse_fragment_pairs("id=a,b"),
        Err(MessageError::InvalidCatalog(_))
    ));
    // 空 fragment は空になること
    assert_eq!(
        parse_fragment_pairs("").expect("テストフィクスチャの前提条件を満たす"),
        Vec::new()
    );
}

#[test]
fn fragment_pairs_skip_msf_track_identifier() {
    // `msf:` で始まる fragment の先頭要素は `=` を含んでも変数ペアにならないこと
    let pairs = parse_fragment_pairs("msf:ns=foo--track&token=real")
        .expect("テストフィクスチャの前提条件を満たす");
    assert_eq!(
        pairs,
        vec![("token".to_string(), "real".to_string())],
        "track-identifier を変数ペアとして扱わないこと"
    );
}

#[test]
fn resolve_invalid_percent_rejected() {
    // 不正 % は種類ごとに reject されること
    for (name, json) in [
        (
            "閉じない %",
            br#"{"version":"draft-02","tracks":[{"name":"%id","packaging":"loc","isLive":true}]}"#
                .as_slice(),
        ),
        (
            "空名",
            br#"{"version":"draft-02","tracks":[{"name":"%%","packaging":"loc","isLive":true}]}"#
                .as_slice(),
        ),
        (
            "変数名不正文字",
            br#"{"version":"draft-02","tracks":[{"name":"%a b%","packaging":"loc","isLive":true}]}"#
                .as_slice(),
        ),
        (
            "リテラル %",
            br#"{"version":"draft-02","tracks":[{"name":"100%","packaging":"loc","isLive":true}]}"#
                .as_slice(),
        ),
    ] {
        assert!(
            matches!(
                resolve_catalog_variables(json, "id=bob"),
                Err(MessageError::InvalidCatalog(_))
            ),
            "{name} は reject されること"
        );
    }
}

/// Base64 の `+` `/` `=` を含む値が変数として解決されること
///
/// draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): 変数値に許される記号は
/// `-` `_` `+` `/` `=` `.` `@` である。Base64 のパディングと URL-safe でない文字も
/// そのまま置換できる。
#[test]
fn resolve_base64_value() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"authInfo":{"cat":"%token%"}}]}"#;
    let resolved = resolve_catalog_variables(json, "token=eyJhbGciOi+/=.abc")
        .expect("Base64 の値を解決できること");
    let text = String::from_utf8(resolved).expect("JSON は UTF-8 であること");
    assert!(
        text.contains(r#""cat":"eyJhbGciOi+/=.abc""#),
        "Base64 の値 (`+` `/` `=` `.`) がそのまま置換されること: {text}"
    );
    MsfCatalogDocument::decode(text.as_bytes(), shiguredo_moqt::msf::MsfCompression::None)
        .expect("置換後のカタログを decode できること");
}

/// 変数値に禁じられた記号を拒否すること
///
/// draft-ietf-moq-msf-02 §5.4.1: `,` `;` `"` `'` `~` などは注入対策のため変数値に
/// 含めてはならない。
#[test]
fn resolve_rejects_forbidden_value_chars() {
    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%id%","packaging":"loc","isLive":true}]}"#;
    for (label, value) in [
        ("comma", "a,b"),
        ("semicolon", "a;b"),
        ("double quote", "a\"b"),
        ("single quote", "a'b"),
        ("tilde", "a~b"),
        ("exclamation", "a!b"),
        ("dollar", "a$b"),
        ("left paren", "a(b"),
        ("right paren", "a)b"),
        ("asterisk", "a*b"),
        ("colon", "a:b"),
        ("question", "a?b"),
        ("space", "a b"),
        ("backslash", "a\\b"),
    ] {
        let fragment = format!("id={value}");
        assert!(
            matches!(
                resolve_catalog_variables(json, &fragment),
                Err(MessageError::InvalidCatalog(_))
            ),
            "{label} を含む変数値を拒否すること"
        );
    }
}

/// `&` が variable pair の区切りとして扱われること
///
/// draft-ietf-moq-msf-02 §5.4.2 (Variable Resolution): fragment は `&` 区切りの
/// key-value 対である。値に `&` は現れない。
#[test]
fn ampersand_is_pair_delimiter() {
    assert_eq!(
        parse_fragment_pairs("id=a&b").expect("fragment をパースできること"),
        vec![("id".to_string(), "a".to_string())],
        "`&` の後ろは次の pair であり、値の一部にならないこと"
    );

    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%id%","packaging":"loc","isLive":true}]}"#;
    let resolved = resolve_catalog_variables(json, "id=a&b").expect("fragment を解決できること");
    let text = String::from_utf8(resolved).expect("JSON は UTF-8 であること");
    assert!(
        text.contains(r#""a""#),
        "`id` の値が `a` になること: {text}"
    );
}

/// `-` と `.` を含む変数名が解決されること
///
/// v02 は変数名の文字種を列挙しない。fragment の param-name として表現できる文字を
/// 受理するため、`-` と `.` を含む名前も解決できる。
#[test]
fn resolve_hyphen_and_dot_in_name() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"%cat-token%-%a.b%","packaging":"loc","isLive":true}]}"#;
    let resolved = resolve_catalog_variables(json, "cat-token=X&a.b=Y")
        .expect("`-` と `.` を含む名前を解決できること");
    let text = String::from_utf8(resolved).expect("JSON は UTF-8 であること");
    assert!(
        text.contains(r#""X-Y""#),
        "両方の名前が置換されること: {text}"
    );
}

/// `%` を含む変数名と fragment の param-name として表現できない名前を拒否すること
#[test]
fn fragment_pairs_reject_invalid_names() {
    for fragment in ["a%b=x", "a b=x"] {
        assert!(
            matches!(
                parse_fragment_pairs(fragment),
                Err(MessageError::InvalidCatalog(_))
            ),
            "不正な変数名を含む fragment {fragment:?} を拒否すること"
        );
    }
}

/// pair を最初の `=` で分割すること
///
/// draft-ietf-moq-msf-02 §5.4.2: "Each pair is split at its first = character into a
/// key and a value." 値に `=` を含められる。
#[test]
fn pair_is_split_at_the_first_equals() {
    assert_eq!(
        parse_fragment_pairs("k=a=b").expect("fragment をパースできること"),
        vec![("k".to_string(), "a=b".to_string())],
        "最初の `=` だけで分割すること"
    );

    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%k%","packaging":"loc","isLive":true}]}"#;
    let resolved = resolve_catalog_variables(json, "k=a=b").expect("fragment を解決できること");
    let text = String::from_utf8(resolved).expect("JSON は UTF-8 であること");
    assert!(text.contains(r#""a=b""#), "値に `=` が残ること: {text}");
}

/// fragment の param-name として表現できる文字を `parse_fragment_pairs` が受理すること
///
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation) の `param-name` は
/// `pchar-no-amp / "/"` である。`.` `+` `/` を含む key を受理する。
#[test]
fn fragment_pairs_accept_pchar_names() {
    assert_eq!(
        parse_fragment_pairs("a.b=x&c+d=y&e/f=z").expect("param-name として受理できること"),
        vec![
            ("a.b".to_string(), "x".to_string()),
            ("c+d".to_string(), "y".to_string()),
            ("e/f".to_string(), "z".to_string()),
        ]
    );
}

/// pct-encoded を含む変数名は percent-decode しないため拒否すること
///
/// `param-name` の ABNF は `pct-encoded` を許すが、本実装は fragment を percent-decode
/// しないため、`%` を含む key は変数参照の区切りと衝突し受理できない。
#[test]
fn fragment_pairs_reject_pct_encoded_name() {
    assert!(
        matches!(
            parse_fragment_pairs("a%20b=x"),
            Err(MessageError::InvalidCatalog(_))
        ),
        "pct-encoded を含む変数名を拒否すること"
    );
}

/// `=` を含む参照名は未定義参照として保持すること
///
/// `pchar-no-amp` は `=` を含むが、fragment の key は最初の `=` で分割されるため key に
/// `=` を含められない。そのような参照は未定義として元の `%name%` のまま保持する。
#[test]
fn resolve_name_with_equals_is_kept_undefined() {
    let json =
        br#"{"version":"draft-02","tracks":[{"name":"%a=b%","packaging":"loc","isLive":true}]}"#;
    let resolved = resolve_catalog_variables(json, "a=b").expect("未定義参照として保持できること");
    let text = String::from_utf8(resolved).expect("JSON は UTF-8 であること");
    assert!(
        text.contains("%a=b%"),
        "一致する key がない参照は元のまま保持されること: {text}"
    );
}

/// JSON の文字列の外やキーに現れた `%` を拒否すること
///
/// draft-ietf-moq-msf-02 §5.4 (Variable Substitution) は変数を catalog field value の
/// 中にだけ置く。生 JSON のバイト列を無条件に走査すると、文字列の外やオブジェクトの
/// キーを置換して JSON の構造を作り変えられるため、文字列の内側だけを置換する。
#[test]
fn resolve_rejects_reference_outside_field_values() {
    // 文字列の外 (JSON の構造位置) の参照
    let outside = br#"{"version":"draft-02","generatedAt":%x%,"tracks":[]}"#;
    assert!(
        matches!(
            resolve_catalog_variables(outside, "x=123"),
            Err(MessageError::InvalidCatalog(_))
        ),
        "文字列の外の変数参照を拒否すること"
    );

    // オブジェクトのキー (member name) の参照
    let key = br#"{"version":"draft-02","%x%":"value","tracks":[]}"#;
    assert!(
        matches!(
            resolve_catalog_variables(key, "x=name"),
            Err(MessageError::InvalidCatalog(_))
        ),
        "オブジェクトのキーの変数参照を拒否すること"
    );
}

/// JSON エスケープされた `%` をリテラルとして受理しないこと
///
/// `\u0025` は JSON 上は `%` だが、生バイトを走査する実装では変数参照として扱えない。
/// §5.4.1 は変数参照の一部以外の `%` を MUST NOT とするため、どちらの解釈でも
/// この入力をそのまま通してはならない。
#[test]
fn resolve_rejects_escaped_percent() {
    let escaped = br#"{"version":"draft-02","label":"100\u0025","tracks":[]}"#;
    let Err(MessageError::InvalidCatalog(reason)) = resolve_catalog_variables(escaped, "id=bob")
    else {
        panic!("エスケープされたリテラル % を拒否すること");
    };
    assert!(
        reason.contains("escaped percent"),
        "エスケープされた % であることが分かる理由であること: {reason}"
    );

    // リテラル `%` も変数参照の形でなければ拒否する
    let literal = br#"{"version":"draft-02","label":"100%","tracks":[]}"#;
    assert!(
        matches!(
            resolve_catalog_variables(literal, "id=bob"),
            Err(MessageError::InvalidCatalog(_))
        ),
        "変数参照でないリテラル % を拒否すること"
    );
}

/// 置換後の出力が展開後サイズの上限を超える場合は拒否すること
#[test]
fn resolve_rejects_output_over_the_limit() {
    let value = "a".repeat(1_000_000);
    let fragment = format!("id={value}");
    let json = br#"{"version":"draft-02","tracks":[{"name":"%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%%id%","packaging":"loc","isLive":true}]}"#;
    let Err(MessageError::InvalidCatalog(reason)) = resolve_catalog_variables(json, &fragment)
    else {
        panic!("置換後の出力が上限を超える場合は拒否すること");
    };
    assert!(
        reason.contains("resolved catalog exceeds"),
        "出力サイズの上限超過が分かる理由であること: {reason}"
    );
}

/// gzip の catalog を展開してから変数置換して decode できること
#[test]
fn decode_with_variables_resolves_after_gzip_decompression() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"label":"%label%"}]}"#;
    let document = MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("変数を含む catalog を decode できること");
    let compressed = document
        .encode(MsfCompression::Gzip)
        .expect("テスト用の catalog を gzip 圧縮できること");
    let resolved = MsfCatalogDocument::decode_with_variables(
        &compressed,
        MsfCompression::Gzip,
        "msf:moq-example--catalog&label=hello",
    )
    .expect("gzip の catalog を展開して変数置換できること");
    let MsfCatalogDocument::Full(catalog) = resolved else {
        panic!("独立した catalog が Full としてデコードされること");
    };
    assert_eq!(
        catalog.tracks[0].label.as_deref(),
        Some("hello"),
        "label の変数が fragment の値に置換されること"
    );
}

/// 変数参照でない `%` を decode 単体が拒否すること
///
/// draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): "The percent character (%) MUST NOT
/// appear in catalog field values except as part of a variable reference. Literal percent
/// characters are not permitted."
#[test]
fn decode_rejects_literal_percent_in_catalog_field_values() {
    for (label, json) in [
        (
            "フィールド値の末尾のリテラル %",
            br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"label":"100%"}]}"#.as_slice(),
        ),
        (
            "閉じない変数参照",
            br#"{"version":"draft-02","tracks":[{"name":"%id","packaging":"loc","isLive":true}]}"#.as_slice(),
        ),
        (
            "空名の変数参照",
            br#"{"version":"draft-02","tracks":[{"name":"%%","packaging":"loc","isLive":true}]}"#.as_slice(),
        ),
        (
            "変数名に使えない文字",
            br#"{"version":"draft-02","tracks":[{"name":"%a b%","packaging":"loc","isLive":true}]}"#.as_slice(),
        ),
    ] {
        assert!(
            matches!(
                MsfCatalogDocument::decode(json, MsfCompression::None),
                Err(MessageError::InvalidCatalog(_))
            ),
            "{label} は decode で拒否されること"
        );
    }
}

/// 変数参照 (`%name%`) は decode 単体でも受理され、値が保持されること
///
/// draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): `%name%` は変数参照として許可される。
#[test]
fn decode_accepts_variable_reference_in_catalog_field_values() {
    let json = br#"{"version":"draft-02","tracks":[{"name":"t","packaging":"loc","isLive":true,"namespace":"%resourceId%","label":"%label%","authInfo":{"cat":"%cat%"}}]}"#;
    let doc = MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("変数参照を含む catalog を decode できること");
    let MsfCatalogDocument::Full(catalog) = doc else {
        panic!("Full カタログであること");
    };
    assert_eq!(catalog.tracks[0].namespace.as_deref(), Some("%resourceId%"));
    assert_eq!(catalog.tracks[0].label.as_deref(), Some("%label%"));
    assert_eq!(
        catalog.tracks[0]
            .auth_info
            .as_ref()
            .and_then(|infos| infos.first())
            .map(|info| info.value_raw.as_slice()),
        Some(b"\"%cat%\"".as_slice()),
        "authInfo の %cat% は変数参照として保持されること"
    );
}

/// 変数参照でない `%` を encode 単体が拒否すること
///
/// draft-ietf-moq-msf-02 §5.4.1 (Variable Syntax): "The percent character (%) MUST NOT
/// appear in catalog field values except as part of a variable reference. Literal percent
/// characters are not permitted."
#[test]
fn encode_rejects_literal_percent_in_catalog_field_values() {
    let mut track = MsfTrack::new("t".to_string(), MsfPackaging::Loc, true);
    track.label = Some("100%".to_string());
    let catalog = MsfCatalogDocument::Full(MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks: vec![track],
        publish_tracks: Vec::new(),
        removed_tracks: Default::default(),
        content_protections: Vec::new(),
        init_data_list: Vec::new(),
    });
    let result = catalog.encode(MsfCompression::None);
    assert!(
        matches!(result, Err(MessageError::InvalidCatalog(_))),
        "リテラル % を含む catalog は encode で拒否されること: {result:?}"
    );
}

/// 変数参照 (`%name%`) は encode 単体でも受理されること
#[test]
fn encode_accepts_variable_reference_in_catalog_field_values() {
    let mut track = MsfTrack::new("t".to_string(), MsfPackaging::Loc, true);
    track.label = Some("%label%".to_string());
    track.auth_info = Some(vec![MsfAuthInfo {
        scheme: "cat".to_string(),
        value_raw: b"\"%cat%\"".to_vec(),
    }]);
    let catalog = MsfCatalogDocument::Full(MsfCatalog {
        version: MSF_VERSION.to_string(),
        generated_at: None,
        is_complete: false,
        tracks: vec![track],
        publish_tracks: Vec::new(),
        removed_tracks: Default::default(),
        content_protections: Vec::new(),
        init_data_list: Vec::new(),
    });
    let encoded = catalog
        .encode(MsfCompression::None)
        .expect("変数参照を含む catalog は encode できること");
    let text = String::from_utf8(encoded).expect("JSON は UTF-8 であること");
    assert!(text.contains("\"%label%\""));
    assert!(text.contains("\"%cat%\""));
}
