//! moqt_uri の単体テスト

use super::*;

use alloc::{format, string::ToString, vec};
use base64ct::{Base64, Base64Unpadded, Base64UrlUnpadded, Encoding};

use crate::name::serialize_namespace;

/// path 付き URL は authority と path に分離される
#[test]
fn split_authority_path_separates_authority_and_path() {
    assert_eq!(
        split_authority_path("127.0.0.1:4443/path"),
        ("127.0.0.1:4443".to_string(), "/path".to_string())
    );
}

/// path が無い場合は path を `/` にする
#[test]
fn split_authority_path_defaults_to_root() {
    assert_eq!(
        split_authority_path("127.0.0.1:4443"),
        ("127.0.0.1:4443".to_string(), "/".to_string())
    );
}

/// query は path に含める (draft-ietf-moq-transport-23 §9.1.2 PATH)
#[test]
fn split_authority_path_keeps_query_in_path() {
    assert_eq!(
        split_authority_path("127.0.0.1:4443/path?x=1&y=2"),
        ("127.0.0.1:4443".to_string(), "/path?x=1&y=2".to_string())
    );
}

/// path が空で query のみの場合も `/` を補って query を保持する
#[test]
fn split_authority_path_keeps_query_without_path() {
    assert_eq!(
        split_authority_path("127.0.0.1:4443?x=1"),
        ("127.0.0.1:4443".to_string(), "/?x=1".to_string())
    );
}

/// fragment (`#` 以降) は path に含めない (RFC 3986 §3.2)
#[test]
fn split_authority_path_stops_at_fragment() {
    assert_eq!(
        split_authority_path("example.com/path#type:value"),
        ("example.com".to_string(), "/path".to_string()),
        "path 付き URL でも fragment を path に含めないこと"
    );
    assert_eq!(
        split_authority_path("example.com#type:value"),
        ("example.com".to_string(), "/".to_string()),
        "authority 直後の fragment は path を `/` にすること"
    );
    assert_eq!(
        split_authority_path("example.com?x=1#type:value"),
        ("example.com".to_string(), "/?x=1".to_string()),
        "query の後の fragment も path に含めないこと"
    );
    assert_eq!(
        split_authority_path("#type:value"),
        (String::new(), "/".to_string()),
        "`#` のみの入力は authority を空文字列、path を `/` にすること"
    );
    assert_eq!(
        split_authority_path("example.com/path#type:value#extra"),
        ("example.com".to_string(), "/path".to_string()),
        "2 個目以降の `#` も fragment として path に含めないこと"
    );
}

/// moqt:// URL は query が path に残る
#[test]
fn parse_url_parses_moqt_scheme_with_query() {
    let url = parse_url("moqt://127.0.0.1:4443/path?x=1").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "127.0.0.1:4443");
    assert_eq!(url.path, "/path?x=1");
}

/// 空の query は拒否する
///
/// draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation): "If the query is
/// absent, the ? separator MUST be omitted." RFC 3986 §3.4 の `query` は空文字列も許すが、
/// MSF URI として `?` だけを残さない。`?` の後ろに値がある query は受理する。
#[test]
fn parse_url_rejects_empty_query() {
    for url in [
        "moqt://example.com/app?",
        "moqt://example.com/app?#type:value",
        "moqt://example.com/app?#msf:ns--catalog",
        "moqt://example.com?",
        "moqt://example.com?#type:value",
    ] {
        let error = parse_url(url).expect_err("空の query を含む URL を拒否すること");
        assert_eq!(
            error,
            MoqtUriError::InvalidPath,
            "空 query は InvalidPath であること: {url}"
        );
    }

    // `?` の後ろに値がある query は受理する
    let url = parse_url("moqt://example.com/app?x=1").expect("値のある query を受理すること");
    assert_eq!(url.path, "/app?x=1");
    // query 自体が `?` を含む場合も空でないため受理する
    let url = parse_url("moqt://example.com/app?x=a?b").expect("`?` を含む query を受理すること");
    assert_eq!(url.path, "/app?x=a?b");
}

/// authority と path に含まれる空白と制御文字は拒否する
///
/// RFC 3986 §2 (Characters) は `host` と `path` に空白を含めない。受理すると
/// 名前解決の失敗や SETUP の `PATH does not conform to RFC 3986` という
/// 原因の分かりにくいエラーになるため、URL の検証で拒否する。
#[test]
fn parse_url_rejects_whitespace_in_authority_and_path() {
    for url in [
        "moqt://exa mple.com/app",
        "moqt://127.0.0.1:4443/a b",
        "moqt://127.0.0.1:4443/a\tb",
        "moqt://example.com/a\nb",
        "moqt://example.com/a\u{0}b",
    ] {
        let err = parse_url(url)
            .expect_err("空白 / 制御文字はエラーになること")
            .to_string();
        assert!(
            err.contains("invalid URL"),
            "URL の検証エラーとして返ること: {err}"
        );
        assert!(
            !err.contains(url),
            "入力の URL 全体はエラーに含めないこと: {err}"
        );
    }
}

/// 空白のエラーは原因の成分を報告する
#[test]
fn parse_url_reports_whitespace_component() {
    let err = parse_url("moqt://exa mple.com/app")
        .expect_err("エラーになること")
        .to_string();
    assert!(
        err.contains("'authority' contains a whitespace or control character at byte 3"),
        "authority の位置を報告すること: {err}"
    );

    let err = parse_url("moqt://127.0.0.1:4443/a b")
        .expect_err("エラーになること")
        .to_string();
    assert!(
        err.contains("'path' contains a whitespace or control character at byte 2"),
        "path の位置を報告すること: {err}"
    );

    // userinfo を含む authority でも、userinfo の値を反射しない
    let err = parse_url("moqt://alice:s3cr3t@exa mple.com/app")
        .expect_err("エラーになること")
        .to_string();
    assert!(
        !err.contains("alice") && !err.contains("s3cr3t"),
        "userinfo を含めないこと: {err}"
    );

    // query を含む path のエラーでも、query の値を反射しない
    let err = parse_url("moqt://example.com/app?token=SECRETVALUE x")
        .expect_err("エラーになること")
        .to_string();
    assert!(!err.contains("SECRETVALUE"), "query を含めないこと: {err}");
}

/// percent-encoding された空白は path として受理する
///
/// RFC 3986 §2.1 の `pct-encoded` は正当な表現であり、空白そのものではない。
#[test]
fn parse_url_accepts_percent_encoded_space_in_path() {
    let url = parse_url("moqt://example.com/a%20b").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "example.com");
    assert_eq!(url.path, "/a%20b");
}

/// fragment の空白は URL の検証では拒否しない
///
/// fragment は解釈する仕様が意味を定めるため、authority / path と同じ規則を課さない。
#[test]
fn parse_url_keeps_whitespace_in_fragment() {
    let url = parse_url("moqt://example.com/app#type:a b")
        .expect("fragment の空白は URL の検証で拒否しないこと");
    assert_eq!(url.authority, "example.com");
    assert_eq!(url.path, "/app");
    assert_eq!(
        url.fragment.as_ref().map(|f| f.value.as_str()),
        Some("a b"),
        "fragment の値はそのまま保持すること"
    );
}

/// `moqt://` 以外の scheme はエラーになる (接続経路は --transport で選ぶ)
#[test]
fn parse_url_rejects_unknown_scheme() {
    for (url, scheme) in [
        ("ftp://127.0.0.1:4443", Some("ftp")),
        ("https://example.com:443/foo?bar=baz", Some("https")),
        // `:` より前が RFC 3986 §3.1 の scheme の文字種に一致しないため、値を示さない
        ("://host/path", None),
        ("cat=AQID#msf:ns--track", None),
    ] {
        let err = parse_url(url)
            .expect_err("未対応 scheme がエラーになること")
            .to_string();
        let expected = match scheme {
            Some(scheme) => format!("unsupported URL scheme '{scheme}' (use moqt://)"),
            None => "unsupported URL scheme (use moqt://)".to_string(),
        };
        assert_eq!(err, expected, "scheme だけを示すこと: {err}");
        assert!(!err.contains("bar=baz"), "query を含めないこと: {err}");
        assert!(!err.contains("AQID"), "token を反射しないこと: {err}");
    }
}

/// 上限ちょうどの URL は受理し、上限を超える URL は実値を出さずに拒否する
///
/// GOAWAY の New Session URI の上限 (draft-ietf-moq-transport-23 §9.2、8,192 バイト) と
/// 揃え、公開の `parse_url` へ長大な入力を渡しても分解やパーセントデコードをさせない。
#[test]
fn parse_url_rejects_url_longer_than_the_limit() {
    let prefix = "moqt://example.com/";
    let max_url = format!("{prefix}{}", "a".repeat(MAX_MOQT_URL_LENGTH - prefix.len()));
    assert_eq!(max_url.len(), MAX_MOQT_URL_LENGTH);
    assert!(
        parse_url(&max_url).is_ok(),
        "上限ちょうどの URL は受理すること"
    );

    let too_long = format!("{max_url}a");
    let err = parse_url(&too_long).expect_err("上限を超える URL はエラーになること");
    assert_eq!(err, MoqtUriError::UrlTooLong);
    let message = err.to_string();
    assert!(
        message.contains("URL is too long"),
        "長さ超過として分かること: {message}"
    );
    assert!(
        !message.contains("aaaa"),
        "入力の URL 全体はエラーに含めないこと: {message}"
    );

    // 長さの検証を最初に行うため、未対応 scheme でも長すぎる入力は長さ超過として拒否する
    let long_https = format!("https://example.com/{}", "a".repeat(MAX_MOQT_URL_LENGTH));
    assert_eq!(
        parse_url(&long_https).expect_err("上限を超える URL はエラーになること"),
        MoqtUriError::UrlTooLong,
        "上限を超える URL は scheme の解釈より先に拒否すること"
    );
}

/// `//` が無い、または `//` の直後の authority が空の URL は authority の欠落として報告する
///
/// RFC 3986 §3 は `//` の有無で authority の有無が決まり、draft-ietf-moq-transport-23 §6.1 も
/// `moqt-URI = "moqt" "://" authority path-abempty [ "?" query ]` と `//` を必須にする。
/// scheme の比較は大文字小文字を区別しない (RFC 3986 §3.1)。
#[test]
fn parse_url_rejects_url_without_authority_prefix() {
    for url in [
        "moqt:/app",
        "moqt:example.com/app",
        "MOQT:/app",
        "MOQT:foo",
        "moqt:///app",
    ] {
        let err = parse_url(url)
            .expect_err("`//` が無い URL がエラーになること")
            .to_string();
        assert_eq!(
            err,
            "moqt:// URL requires authority (e.g. moqt://localhost:4443)"
        );
        assert!(!err.contains(url), "入力の URL を含めないこと: {err}");
    }
}

/// `:` を含まない URL は scheme を取り出せないため未対応 scheme としてエラーになる
///
/// `moqt:` のように scheme が取れて `//` が無い場合は authority の欠落として報告する
/// (テスト `parse_url_rejects_url_without_authority_prefix` を参照)。
#[test]
fn parse_url_rejects_url_without_scheme_delimiter() {
    assert_eq!(
        parse_url("example.com/app")
            .expect_err("scheme が無い URL がエラーになること")
            .to_string(),
        "unsupported URL scheme (use moqt://)"
    );
}

/// fragment は path に含めない (draft-ietf-moq-transport-23 §6.1.1)
#[test]
fn parse_url_excludes_fragment_from_path() {
    let url = parse_url("moqt://example.com/app#type:value").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "example.com");
    assert_eq!(url.path, "/app");
}

/// query の後ろの fragment も path に含めない (draft-ietf-moq-transport-23 §9.1.2 PATH)
#[test]
fn parse_url_excludes_fragment_from_path_with_query() {
    let url =
        parse_url("moqt://example.com/app?x=1#type:value").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "example.com");
    assert_eq!(url.path, "/app?x=1");
}

/// fragment が付いても authority から SNI 用の host を取り出せる
#[test]
fn parse_url_keeps_fragment_free_authority_for_sni() {
    let url =
        parse_url("moqt://example.com:4443/app#type:value").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "example.com:4443");
    assert_eq!(host_from_authority(&url.authority), "example.com");
}

/// IPv6 リテラルの authority と fragment を同時に扱える
#[test]
fn parse_url_handles_ipv6_literal_with_fragment() {
    let url = parse_url("moqt://[::1]:4443/path#type:value").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "[::1]:4443");
    assert_eq!(url.path, "/path");
    assert_eq!(host_from_authority(&url.authority), "::1");
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.value, "value");
}

/// 大文字 scheme でも fragment を分離できる (RFC 3986 §3.1)
#[test]
fn parse_url_splits_fragment_with_uppercase_scheme() {
    let url = parse_url("MOQT://example.com/app#type:value").expect("URL のパースに成功すること");
    assert_eq!(url.path, "/app");
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.fragment_type, "type");
}

/// authority 直後の fragment は authority を汚染せず path は `/` になる
#[test]
fn parse_url_keeps_authority_without_fragment() {
    let url = parse_url("moqt://example.com#type:value").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "example.com");
    assert_eq!(url.path, "/");
}

/// fragment の type と value を分離して保持する
#[test]
fn parse_url_splits_fragment_type_and_value() {
    let url = parse_url("moqt://example.com/app#type:value").expect("URL のパースに成功すること");
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.fragment_type, "type");
    assert_eq!(fragment.value, "value");
}

/// fragment の value は最初の `:` 以降をすべて含む
#[test]
fn parse_url_keeps_colons_in_fragment_value() {
    let url = parse_url("moqt://example.com/app#type:va:lue").expect("URL のパースに成功すること");
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.fragment_type, "type");
    assert_eq!(fragment.value, "va:lue");
}

/// fragment が無い URL は fragment を保持しない
#[test]
fn parse_url_has_no_fragment_without_hash() {
    let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
    assert_eq!(url.fragment, None);
}

/// authority が空の URL はエラーになり、入力 URL がメッセージに含まれる
#[test]
fn parse_url_rejects_empty_authority() {
    assert_eq!(
        parse_url("moqt://")
            .expect_err("authority が無い moqt URL がエラーになること")
            .to_string(),
        "moqt:// URL requires authority (e.g. moqt://localhost:4443)"
    );
    // fragment の検証より前に authority の有無を判定する。
    // fragment 自体が不正でも authority のエラーになることを固定する
    for url in ["moqt://?x=1#t:v", "moqt://?x=1#bad", "moqt://#bad"] {
        let err = parse_url(url)
            .expect_err("authority が無い moqt URL がエラーになること")
            .to_string();
        assert_eq!(
            err,
            "moqt:// URL requires authority (e.g. moqt://localhost:4443)"
        );
        assert!(!err.contains("x=1"), "query を含めないこと: {err}");
    }
}

/// `:` を含まない fragment はエラーになる (draft-ietf-moq-transport-23 §6.1.1)
#[test]
fn parse_url_rejects_fragment_without_colon() {
    assert_eq!(
        parse_url("moqt://example.com/app#typevalue")
            .expect_err("fragment に `:` が無い URL がエラーになること")
            .to_string(),
        "invalid moqt URI fragment (must be '<type>:<value>')"
    );
}

/// fragment のみ (`#` だけ) は type が無いためエラーになる (draft-ietf-moq-transport-23 §6.1.1)
#[test]
fn parse_url_rejects_empty_fragment() {
    assert_eq!(
        parse_url("moqt://example.com/app#")
            .expect_err("fragment のみの URL がエラーになること")
            .to_string(),
        "invalid moqt URI fragment (must be '<type>:<value>')"
    );
}

/// §6.1.1 の文字種の MUST に一致しない fragment type はエラーになる
#[test]
fn parse_url_rejects_fragment_type_outside_charset() {
    assert_eq!(
        parse_url("moqt://example.com/app#Type:value")
            .expect_err("大文字の fragment type がエラーになること")
            .to_string(),
        "invalid moqt URI fragment type (must be non-empty and consist of ASCII lowercase letters, digits, and hyphens)"
    );
    for url in [
        // 空の type は registered identifier にならない
        "moqt://example.com/app#:value",
        // アンダースコアは文字種 (a-z / 0-9 / -) に一致しない
        "moqt://example.com/app#ty_pe:value",
        // `.` は scheme には使えるが fragment type には使えない
        "moqt://example.com/app#ty.pe:value",
    ] {
        assert!(parse_url(url).is_err(), "{url} がエラーになること");
    }
}

/// §6.1.1 の文字種の MUST が許す数字とハイフンの type を受理する
#[test]
fn parse_url_accepts_digits_and_hyphens_in_fragment_type() {
    for (url, expected_type) in [
        ("moqt://example.com/app#a-b:value", "a-b"),
        ("moqt://example.com/app#1:value", "1"),
        ("moqt://example.com/app#a1-b2:value", "a1-b2"),
    ] {
        let parsed = parse_url(url).unwrap_or_else(|e| panic!("{url} のパースに失敗した: {e}"));
        let fragment = parsed.fragment.expect("fragment が保持されること");
        assert_eq!(fragment.fragment_type, expected_type, "{url} の type");
    }
}

/// fragment 内の 2 個目の `#` はエラーになる (RFC 3986 §3.5)
#[test]
fn parse_url_rejects_second_hash_in_fragment() {
    assert_eq!(
        parse_url("moqt://example.com/app#a:b#c:d")
            .expect_err("fragment 内の 2 個目の `#` がエラーになること")
            .to_string(),
        "invalid moqt URI fragment ('#' inside a fragment must be percent-encoded)"
    );
    assert!(parse_url("moqt://example.com/app#t:v#").is_err());
}

/// value が空でも type があれば fragment として受理する
#[test]
fn parse_url_accepts_empty_fragment_value() {
    let url = parse_url("moqt://example.com/app#type:").expect("URL のパースに成功すること");
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.fragment_type, "type");
    assert_eq!(fragment.value, "");
}

/// 大文字 scheme を小文字 scheme と同じに解釈する (RFC 3986 §3.1)
#[test]
fn parse_url_accepts_uppercase_scheme() {
    let url = parse_url("MOQT://127.0.0.1:4443/path").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "127.0.0.1:4443");
    assert_eq!(url.path, "/path");
}

/// scheme 以外の成分は大文字小文字を保持する (RFC 3986 §6.2.2.1 は host も非区別とするが入力を保持する)
#[test]
fn parse_url_keeps_case_of_non_scheme_components() {
    let url = parse_url("MOQT://EXAMPLE.com:4443/Path?X=Y#type:VALue")
        .expect("URL のパースに成功すること");
    assert_eq!(url.authority, "EXAMPLE.com:4443");
    assert_eq!(url.path, "/Path?X=Y");
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.value, "VALue");
}

/// scheme の区切りは最初の `://` で判定し、query 内の `://` は scheme とみなさない
#[test]
fn parse_url_keeps_scheme_delimiter_in_query() {
    let url = parse_url("moqt://example.com/app?x=a://b").expect("URL のパースに成功すること");
    assert_eq!(url.authority, "example.com");
    assert_eq!(url.path, "/app?x=a://b");
}

/// fragment の有無で authority と path が変わらない (fragment は経路に影響しない)
#[test]
fn parse_url_fragment_does_not_change_authority_and_path() {
    let with_fragment =
        parse_url("moqt://example.com/app?x=1#type:value").expect("URL のパースに成功すること");
    let without_fragment =
        parse_url("moqt://example.com/app?x=1").expect("URL のパースに成功すること");
    assert_eq!(with_fragment.authority, without_fragment.authority);
    assert_eq!(with_fragment.path, without_fragment.path);
}

/// `msf` fragment の cat パラメータを Base64 デコードして保持する
#[test]
fn parse_url_extracts_cat_token_from_msf_fragment() {
    let token = Base64::encode_string(&[0x01, 0x02, 0x03]);
    let url = parse_url(&format!(
        "moqt://example.com/app#msf:moq-example--video&cat={token}"
    ))
    .expect("URL のパースに成功すること");
    assert_eq!(url.cat_tokens, vec![vec![0x01, 0x02, 0x03]]);
    // track-identifier の解釈結果も msf に保持される
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.fragment_type, "msf");
    assert_eq!(fragment.value, format!("moq-example--video&cat={token}"));
    let msf = url.msf.as_ref().expect("MSF fragment が保持されること");
    assert_eq!(
        serialize_namespace(&msf.namespace),
        "moq-example",
        "track-identifier の namespace が取り出されること"
    );
    assert_eq!(msf.track_name, b"video", "track name が取り出されること");
}

/// msf fragment の track-identifier から namespace と track name を取り出す
///
/// MSF URI の track-identifier は §11.1.2 の namespace-name 表現であり、`-` は
/// namespace フィールドの区切り、`--` が namespace と track name の境界になる。
/// URI 層の `%XX` はデータバイトとしてデコードする (`%2D` は区切りではない)。
#[test]
fn parse_url_extracts_msf_track_identifier() {
    let url = parse_url("moqt://example.com/app#msf:spam-egg--video")
        .expect("URL のパースに成功すること");
    let msf = url.msf.as_ref().expect("MSF fragment が保持されること");
    assert_eq!(serialize_namespace(&msf.namespace), "spam-egg");
    assert_eq!(msf.namespace.fields().len(), 2, "'-' が区切りになること");
    assert_eq!(msf.track_name, b"video");

    // `%XX` はデータバイトへデコードされるため、`%2D` は区切りではなく 1 フィールドの `-` になる
    let url = parse_url("moqt://example.com/app#msf:spam%2Degg--video")
        .expect("URL のパースに成功すること");
    let msf = url.msf.as_ref().expect("MSF fragment が保持されること");
    assert_eq!(
        msf.namespace.fields().to_vec(),
        vec![b"spam-egg".to_vec()],
        "'%2D' がリテラルの '-' として 1 フィールドになること"
    );
}

/// `msf_namespace` が fragment の有無と type に応じて namespace を返す
#[test]
fn msf_namespace_returns_namespace_only_for_msf_fragment() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video")
        .expect("URL のパースに成功すること");
    assert_eq!(
        url.msf_namespace().map(serialize_namespace),
        Some("moq-example".to_string())
    );

    // msf 以外の fragment type は track-identifier を解釈しない
    let url = parse_url("moqt://example.com/app#type:moq-example--video")
        .expect("URL のパースに成功すること");
    assert!(url.msf.is_none(), "msf 以外は MSF fragment を持たないこと");
    assert!(url.msf_namespace().is_none());

    // fragment が無い場合も持たない
    let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
    assert!(url.msf.is_none());
    assert!(url.msf_namespace().is_none());
}

/// パディング無しの標準 Base64 と base64url も cat として受理する
#[test]
fn parse_url_accepts_unpadded_and_url_safe_base64_for_cat() {
    let bytes = [0xfb, 0xff];
    for text in [
        Base64Unpadded::encode_string(&bytes),
        Base64UrlUnpadded::encode_string(&bytes),
    ] {
        let url = parse_url(&format!(
            "moqt://example.com/app#msf:moq-example--video&cat={text}"
        ))
        .unwrap_or_else(|e| panic!("{text} のパースに失敗した: {e}"));
        assert_eq!(url.cat_tokens, vec![bytes.to_vec()], "ケース {text}");
    }
}

/// percent-encoding された cat パラメータもデコードする (RFC 3986 §2.1)
#[test]
fn parse_url_decodes_percent_encoded_cat_parameter() {
    // `%2B%2F8` は標準 Base64 の `+/8` (パディング無し) の percent-encoding
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&cat=%2B%2F8")
        .expect("URL のパースに成功すること");
    assert_eq!(url.cat_tokens, vec![vec![0xfb, 0xff]]);
}

/// cat パラメータは出現順を保ち、同一トークンは 1 つに畳む
#[test]
fn parse_url_keeps_cat_tokens_in_order_and_deduplicates() {
    let first = Base64UrlUnpadded::encode_string(&[0x01]);
    let second = Base64UrlUnpadded::encode_string(&[0x02]);
    let url = parse_url(&format!(
        "moqt://example.com/app#msf:moq-example--video&cat={first}&cat={second}&cat={first}"
    ))
    .expect("URL のパースに成功すること");
    assert_eq!(url.cat_tokens, vec![vec![0x01], vec![0x02]]);
}

/// cat パラメータが無い msf fragment でもパースできる
#[test]
fn parse_url_accepts_msf_fragment_without_cat() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&connection=q")
        .expect("URL のパースに成功すること");
    assert!(
        url.cat_tokens.is_empty(),
        "cat 無しではトークンを保持しないこと"
    );
    let fragment = url.fragment.expect("fragment が保持されること");
    assert_eq!(fragment.fragment_type, "msf");
}

/// msf 以外の fragment type は cat らしき値があっても解釈しない
#[test]
fn parse_url_ignores_cat_outside_msf_fragment() {
    let url =
        parse_url("moqt://example.com/app#type:cat=AQID").expect("URL のパースに成功すること");
    assert!(url.cat_tokens.is_empty());
}

/// 旧予約パラメータ `c4m` は認可トークンとして取り出さないこと
///
/// draft-ietf-moq-msf-02 Appendix A.1.7 が `c4m` の `cat` への改名を記録した。予約でない
/// パラメータを認可トークンの供給元にしない fail-closed の方針を取る。
#[test]
fn parse_url_does_not_extract_legacy_c4m_parameter() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&c4m=AQID")
        .expect("URL のパースに成功すること");
    assert!(
        url.cat_tokens.is_empty(),
        "旧 c4m パラメータを認可トークンとして扱わないこと"
    );
}

/// msf fragment が MSF §11.1 の ABNF に一致しない場合はエラーになる
#[test]
fn parse_url_rejects_invalid_msf_fragment() {
    for value in [
        // track-identifier が無い
        "",
        // パラメータに `=` が無い
        "moq-example--video&cat",
        // `&` を含む値はパラメータ区切りとして解釈され、`=` の無いパラメータになる
        "moq-example--video&cat=AQ&ID",
    ] {
        let url = format!("moqt://example.com/app#msf:{value}");
        let err = parse_url(&url).expect_err("エラーになること").to_string();
        assert!(
            err.contains("invalid MSF fragment"),
            "URL {url} の検証に失敗した: {err}"
        );
    }
}

/// cat の値が Base64 でない、または空の場合はエラーになる
#[test]
fn parse_url_rejects_invalid_cat_token() {
    for text in ["!!!", ""] {
        let url = format!("moqt://example.com/app#msf:moq-example--video&cat={text}");
        let err = parse_url(&url).expect_err("エラーになること").to_string();
        assert!(
            err.contains("invalid cat parameter"),
            "URL {url} の検証に失敗した: {err}"
        );
    }
}

/// URL の解析エラーは query / fragment の実値を含まない
///
/// query と fragment は認可トークン (connection URI のパラメータは
/// draft-ietf-moq-msf-02 §11.5.2、fragment の `cat` は §11.1.1) を含み得て、解析エラーは
/// ログや CLI の標準エラーに出るため、実値をエラーメッセージに埋め込まない。
#[test]
fn parse_url_errors_do_not_leak_query_or_fragment_values() {
    for (url, secrets) in [
        (
            "moqt://exa mple.com/app?token=SECRETVALUE",
            &["SECRETVALUE"][..],
        ),
        (
            "moqt://example.com/app?token=SECRETVALUE#badvalue",
            &["SECRETVALUE", "badvalue"][..],
        ),
        (
            "moqt://example.com/app?token=SECRETVALUE#",
            &["SECRETVALUE"][..],
        ),
        (
            "moqt://example.com/app?token=SECRETVALUE#Type:value",
            &["SECRETVALUE"][..],
        ),
        (
            "moqt://example.com/app?token=SECRETVALUE#a:b#c:d",
            &["SECRETVALUE"][..],
        ),
        (
            "moqt://example.com/app?token=SECRETVALUE#msf:",
            &["SECRETVALUE"][..],
        ),
        (
            "moqt://example.com/app?token=SECRETVALUE#msf:ns--catalog&cat",
            &["SECRETVALUE"][..],
        ),
        (
            "moqt://example.com/app#msf:ns--catalog&cat=SECRETVALUE!",
            &["SECRETVALUE"][..],
        ),
    ] {
        let err = parse_url(url).expect_err("エラーになること").to_string();
        for secret in secrets {
            assert!(!err.contains(secret), "{url}: 実値を含まないこと: {err}");
        }
    }
}

/// Debug 出力に実値が文字列としても十進のバイト列としても含まれないことを確認する
///
/// 失敗時に Debug 出力をそのまま出すと、漏えいした実値を CI のログへ書いてしまうため、
/// どの値が漏れたかだけを示す。空または 1 バイトの `secret` は無関係な長さ表示などと
/// 衝突するため検査しない。呼び出し側は 2 バイト以上の値を渡すこと。
fn assert_hidden(debug: &str, what: &str, secret: &[u8]) {
    if secret.len() <= 1 {
        return;
    }
    // 認可トークンは UTF-8 でないバイト列でもよいため、文字列として扱える場合だけ比較する
    if let Ok(text) = core::str::from_utf8(secret) {
        assert!(
            !debug.contains(text),
            "{what} の文字列が Debug 出力に含まれている"
        );
    }
    let list = format!("{secret:?}");
    let inner = list
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .expect("バイト列の Debug 表現は [...] の形になること");
    assert!(
        !debug.contains(inner),
        "{what} の十進のバイト列が Debug 出力に含まれている"
    );
}

/// ServerUrl の Debug は authority の userinfo を表示しない
///
/// `parse_url` は userinfo を含む authority を拒否しないため、`Debug` から漏れないように
/// `@` より前を実値で表示せず、バイト長だけを表示する (RFC 3986 §3.2.1)。
#[test]
fn server_url_debug_hides_userinfo() {
    let url = parse_url("moqt://alice:s3cr3t@relay.example.com:443/live")
        .expect("URL のパースに成功すること");
    let debug = format!("{url:?}");

    // 実値は文字列でも十進のバイト列でも現れない。ユーザ名とパスワードも
    // 個別に検査し、片方だけが漏れる退行も検出する
    assert_hidden(&debug, "userinfo", b"alice:s3cr3t");
    assert_hidden(&debug, "userinfo のユーザ名", b"alice");
    assert_hidden(&debug, "userinfo のパスワード", b"s3cr3t");
    // host と port は機密値でないため表示する
    assert!(
        debug.contains("authority: \"relay.example.com:443\""),
        "userinfo より後ろの host と port は表示すること"
    );
    assert!(
        debug.contains("userinfo_bytes: 12"),
        "userinfo のバイト長を表示すること"
    );

    // バイト長は文字数ではなくバイト数であること
    let url = parse_url("moqt://利用者:秘密@relay.example.com:443/live")
        .expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert_hidden(&debug, "userinfo のユーザ名", "利用者".as_bytes());
    assert_hidden(&debug, "userinfo のパスワード", "秘密".as_bytes());
    // "利用者:秘密" は 9 + 1 + 6 = 16 バイト (文字数は 6)
    assert!(
        debug.contains("userinfo_bytes: 16"),
        "userinfo のバイト長を表示すること"
    );
    assert!(
        debug.contains("path: \"/live\""),
        "path は従来どおり表示すること"
    );
}

/// userinfo を含まない authority の表示は変わらないこと
#[test]
fn server_url_debug_keeps_authority_without_userinfo() {
    let url = parse_url("moqt://relay.example.com:443/live").expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert!(
        debug.contains("authority: \"relay.example.com:443\""),
        "userinfo が無ければ authority をそのまま表示すること"
    );
    assert!(
        !debug.contains("userinfo_bytes"),
        "userinfo が無い場合はフィールドを表示しないこと"
    );
}

/// authority に複数の `@` がある場合は最後の `@` より前を隠すこと
///
/// userinfo の区切りは最後の `@` とする。最初の `@` で区切るとパスワードの後半が
/// 表示されてしまう。
#[test]
fn server_url_debug_hides_userinfo_before_the_last_at_sign() {
    let url = parse_url("moqt://alice:p@ss@relay.example.com:443/live")
        .expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert_hidden(&debug, "userinfo", b"alice:p@ss");
    assert_hidden(&debug, "パスワードの一部", b"p@ss");
    assert!(
        debug.contains("authority: \"relay.example.com:443\""),
        "最後の `@` より後ろの host と port は表示すること"
    );
    assert!(
        debug.contains("userinfo_bytes: 10"),
        "userinfo 全体のバイト長を表示すること"
    );
}

/// `@` が先頭・末尾にある場合も実値を表示しないこと
#[test]
fn server_url_debug_hides_userinfo_at_edges() {
    // `@` が先頭: userinfo は空、host はそのまま
    let url = parse_url("moqt://@relay.example.com:443/live").expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert!(
        debug.contains("authority: \"relay.example.com:443\""),
        "先頭の `@` より後ろを host として表示すること"
    );
    assert!(
        debug.contains("userinfo_bytes: 0"),
        "空の userinfo のバイト長 (0) を表示すること"
    );
    // `@` が末尾: authority は userinfo だけになる
    let url = parse_url("moqt://relay.example.com@/live").expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert_hidden(&debug, "userinfo", b"relay.example.com");
    assert!(
        debug.contains("authority: \"\""),
        "`@` より後ろが空なら authority も空にすること"
    );
    assert!(
        debug.contains("userinfo_bytes: 17"),
        "userinfo のバイト長を表示すること"
    );
}

/// ServerUrl の Debug は query / fragment / cat トークンの実値を表示しない
///
/// ログ出力で `{:?}` を使っても認可トークンが漏れないよう、伏せたフィールドはバイト長を
/// 表示する。userinfo を含まない authority と query より前の path は非機密のため
/// 従来どおり表示する。
#[test]
fn server_url_debug_hides_token_values() {
    let token = [222u8, 173, 190, 239];
    let text = Base64::encode_string(&token);
    let fragment_value = format!("moq-example--video&cat={text}");
    // query は `?` 以降 (`token=SECRETQUERY` の 17 バイト)
    let url = parse_url(&format!(
        "moqt://example.com/app?token=SECRETQUERY#msf:{fragment_value}"
    ))
    .expect("URL のパースに成功すること");
    let debug = format!("{url:?}");

    // 実値は文字列でも十進のバイト列でも現れない。query と fragment は「その中の
    // 秘匿対象の値」と「全体の文字列」を別々に検査する
    assert_hidden(&debug, "query の値", b"SECRETQUERY");
    assert_hidden(&debug, "query 全体", b"token=SECRETQUERY");
    assert_hidden(&debug, "fragment", fragment_value.as_bytes());
    assert_hidden(&debug, "cat トークンの Base64 表現", text.as_bytes());
    assert_hidden(&debug, "cat トークン", &token);

    // 伏せたフィールドはバイト長を表示する
    assert!(
        debug.contains("query: Some(17)"),
        "query のバイト長を表示すること: {debug}"
    );
    assert!(
        debug.contains("fragment: Some("),
        "fragment を表示すること: {debug}"
    );
    assert!(debug.contains("msf: Some("), "msf を表示すること: {debug}");
    assert!(
        debug.contains("value_bytes: 31"),
        "fragment の value のバイト長を表示すること: {debug}"
    );
    assert!(
        debug.contains("cat_token_count: 1"),
        "cat の件数を表示すること: {debug}"
    );
    assert!(
        debug.contains("cat_token_bytes: [4]"),
        "cat の各バイト長を表示すること: {debug}"
    );
    // 非機密のフィールドは従来どおり表示する
    assert!(
        debug.contains("authority: \"example.com\""),
        "authority は表示すること: {debug}"
    );
    assert!(
        debug.contains("path: \"/app\""),
        "path は query より前だけを表示すること: {debug}"
    );
    // msf fragment の namespace と track name は非機密のため、十進のバイト列として表示する
    assert!(
        debug.contains("track_name: [118, 105, 100, 101, 111]"),
        "track name は非機密として表示すること: {debug}"
    );
}

/// query と fragment が無い URL の Debug は None と空の件数を表示する
#[test]
fn server_url_debug_reports_absent_query_and_fragment() {
    let url = parse_url("moqt://example.com/app").expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert!(
        debug.contains("query: None"),
        "query は None になること: {debug}"
    );
    assert!(
        debug.contains("fragment: None"),
        "fragment は None になること: {debug}"
    );
    assert!(
        debug.contains("msf: None"),
        "msf は None になること: {debug}"
    );
    assert!(
        debug.contains("cat_token_count: 0"),
        "cat の件数は 0 になること: {debug}"
    );
    assert!(
        debug.contains("cat_token_bytes: []"),
        "cat の各バイト長は空になること: {debug}"
    );
    assert!(
        debug.contains("path: \"/app\""),
        "path は表示すること: {debug}"
    );
}

/// query に複数の `?` がある URL は最初の `?` 以降をまとめて隠す
#[test]
fn server_url_debug_hides_query_after_the_first_question_mark() {
    let url = parse_url("moqt://example.com/app?token=SECRET1?token=SECRET2")
        .expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    // 漏えい検出を長さのアサートより先に行い、失敗時に secret を印字しない
    assert_hidden(&debug, "query", b"SECRET1");
    assert_hidden(&debug, "query", b"SECRET2");
    // `token=SECRET1?token=SECRET2` の 27 バイト
    assert!(
        debug.contains("query: Some(27)"),
        "query 全体のバイト長を表示すること: {debug}"
    );
    assert!(
        debug.contains("path: \"/app\""),
        "path は最初の `?` より前だけを表示すること: {debug}"
    );
}

/// cat が複数ある場合も件数と各トークンのバイト長を表示する
#[test]
fn server_url_debug_reports_each_cat_token_length() {
    let url = parse_url("moqt://example.com/app#msf:moq-example--video&cat=AQID&cat=BAUG")
        .expect("URL のパースに成功すること");
    assert_eq!(url.cat_tokens.len(), 2, "トークンは 2 個になること");
    let debug = format!("{url:?}");
    assert_hidden(&debug, "1 個目の cat トークンの Base64 表現", b"AQID");
    assert_hidden(&debug, "2 個目の cat トークンの Base64 表現", b"BAUG");
    assert_hidden(&debug, "1 個目の cat トークン", &[1u8, 2, 3]);
    assert_hidden(&debug, "2 個目の cat トークン", &[4u8, 5, 6]);
    assert!(
        debug.contains("cat_token_count: 2"),
        "cat の件数を表示すること: {debug}"
    );
    assert!(
        debug.contains("cat_token_bytes: [3, 3]"),
        "cat の各トークンのバイト長を表示すること: {debug}"
    );
}

/// msf 以外の fragment は type を表示し、value の実値を表示しない
#[test]
fn server_url_debug_hides_non_msf_fragment_value() {
    let url =
        parse_url("moqt://example.com/app#other:SECRETVALUE").expect("URL のパースに成功すること");
    let debug = format!("{url:?}");
    assert_hidden(&debug, "fragment の value", b"SECRETVALUE");
    assert!(
        debug.contains("fragment_type: \"other\""),
        "fragment type は表示すること: {debug}"
    );
    assert!(
        debug.contains("msf: None"),
        "msf は None になること: {debug}"
    );
}

/// MoqtFragment の Debug は value の実値を表示しない
#[test]
fn moqt_fragment_debug_hides_value() {
    let fragment = MoqtFragment {
        fragment_type: "msf".to_string(),
        value: "SECRETFRAGMENT".to_string(),
    };
    let debug = format!("{fragment:?}");
    // 漏えい検出を長さのアサートより先に行い、失敗時に secret を印字しない
    assert_hidden(&debug, "fragment の value", b"SECRETFRAGMENT");
    assert!(
        debug.contains("fragment_type: \"msf\""),
        "fragment type は表示すること: {debug}"
    );
    assert!(
        debug.contains("value_bytes: 14"),
        "value のバイト長を表示すること: {debug}"
    );
}

/// fragment と cat の解析エラーは入力を含まない
///
/// これらは公開 API のエラーとして伝播するため、実値を含めないことを直接固定する。
#[test]
fn fragment_parser_errors_do_not_include_input() {
    let err = parse_moqt_fragment("badvalue")
        .expect_err("`:` の無い fragment はエラーになること")
        .to_string();
    assert!(!err.contains("badvalue"), "fragment を含めないこと: {err}");

    let err = parse_moqt_fragment("bad#value:x")
        .expect_err("`#` を含む fragment はエラーになること")
        .to_string();
    assert!(!err.contains("bad#value"), "fragment を含めないこと: {err}");

    let err = parse_msf_value("ns--catalog&catSECRET")
        .expect_err("`=` の無いパラメータはエラーになること")
        .to_string();
    assert!(!err.contains("catSECRET"), "要素を含めないこと: {err}");

    let err = parse_url("moqt://relay.example/live#msf:ns--catalog&cat=SECRET!")
        .expect_err("Base64 でない cat はエラーになること")
        .to_string();
    assert!(!err.contains("SECRET"), "トークンを含めないこと: {err}");
}

/// IPv4 の authority からポートを除いた host を取り出せる
#[test]
fn host_from_authority_extracts_ipv4_host() {
    assert_eq!(host_from_authority("127.0.0.1:4443"), "127.0.0.1");
}

/// IPv6 リテラルの authority からブラケットを除いた host を取り出せる
#[test]
fn host_from_authority_extracts_ipv6_host() {
    assert_eq!(host_from_authority("[::1]:4443"), "::1");
}

/// ポートが無い IPv6 リテラルでも host を取り出せる
#[test]
fn host_from_authority_extracts_ipv6_host_without_port() {
    assert_eq!(host_from_authority("[2001:db8::1]"), "2001:db8::1");
}

/// ポートが無いホスト名は authority 全体を host として返す
#[test]
fn host_from_authority_keeps_host_without_port() {
    assert_eq!(host_from_authority("example.com"), "example.com");
}

/// ポート省略の authority は既定ポート 443 を使う (draft-ietf-moq-transport-23 §6.1.2)
#[test]
fn authority_parts_defaults_to_443_for_ipv4() {
    // `moqt://127.0.0.1/app` の authority
    let parts = authority_parts("127.0.0.1").expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "127.0.0.1");
    assert_eq!(parts.port, 443);
    assert_eq!(parts.socket_addr_string(), "127.0.0.1:443");
}

/// ポート省略の IPv6 リテラルは既定ポート 443 を使い、接続先文字列はブラケットで囲む
#[test]
fn authority_parts_defaults_to_443_for_ipv6() {
    // `moqt://[2001:db8::1]/app` の authority
    let parts = authority_parts("[2001:db8::1]").expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "2001:db8::1");
    assert_eq!(parts.port, 443);
    assert_eq!(parts.socket_addr_string(), "[2001:db8::1]:443");
}

/// ポート付きの IPv6 リテラルは指定したポートを使う
#[test]
fn authority_parts_keeps_explicit_port_for_ipv6() {
    let parts = authority_parts("[::1]:4443").expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "::1");
    assert_eq!(parts.port, 4443);
    assert_eq!(parts.socket_addr_string(), "[::1]:4443");
}

/// ポート付きの authority は指定したポートを使う
#[test]
fn authority_parts_keeps_explicit_port() {
    let parts = authority_parts("127.0.0.1:4443").expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "127.0.0.1");
    assert_eq!(parts.port, 4443);
    assert_eq!(parts.socket_addr_string(), "127.0.0.1:4443");
}

/// ポート省略のホスト名は既定ポート 443 を使う
#[test]
fn authority_parts_defaults_to_443_for_hostname() {
    let parts = authority_parts("relay.example.com").expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "relay.example.com");
    assert_eq!(parts.port, 443);
    assert_eq!(parts.socket_addr_string(), "relay.example.com:443");
}

/// 数字でないポートはエラーになる
#[test]
fn authority_parts_rejects_non_numeric_port() {
    assert!(authority_parts("127.0.0.1:abc").is_err());
    assert!(authority_parts("[::1]:abc").is_err());
}

/// 範囲外のポートはエラーになる
#[test]
fn authority_parts_rejects_out_of_range_port() {
    assert!(authority_parts("127.0.0.1:65536").is_err());
}

/// ポートの区切りだけがある authority はエラーになる
#[test]
fn authority_parts_rejects_empty_port() {
    assert!(authority_parts("127.0.0.1:").is_err());
    assert!(authority_parts("[::1]:").is_err());
}

/// 閉じ括弧の後ろにポート以外が続く authority はエラーになる
#[test]
fn authority_parts_rejects_text_after_ipv6_literal() {
    assert!(authority_parts("[::1]x").is_err());
}

/// `[` `]` の中身が IPv6 アドレスでない authority はエラーになる
///
/// RFC 3986 §3.2.2 の IP-literal は IPv6address または IPvFuture に限られる。
/// `[example.com]` を reg-name として受理すると、無関係な外部ホストへの接続になる。
/// IPvFuture は受け付けない (既知の version flag を持たないアドレス機構は非対応)。
/// エラーメッセージに理由が含まれることも固定する。
#[test]
fn authority_parts_rejects_non_ipv6_ip_literal() {
    for authority in [
        "[example.com]",
        "[example.com]:4443",
        "[v1.fe80::]",
        "[::1x]",
    ] {
        let err = authority_parts(authority).expect_err("エラーになること");
        assert!(
            matches!(err, MoqtUriError::InvalidAuthority(_)),
            "authority の解釈失敗として返ること: {err}"
        );
        assert!(
            err.to_string().contains("must be an IPv6 address"),
            "理由が含まれること: {err}"
        );
    }
}

/// ポート 0 の authority はエラーになる
///
/// RFC 3986 §3.2.3 の `port = *DIGIT` は 0 も許すが、接続先として使えない。
#[test]
fn authority_parts_rejects_port_zero() {
    for authority in ["127.0.0.1:0", "[::1]:0", "relay.example.com:0"] {
        let err = authority_parts(authority).expect_err("エラーになること");
        assert!(
            err.to_string().contains("port 0 cannot be used"),
            "理由が含まれること: {err}"
        );
    }
}

/// userinfo を含む authority は名前解決に回さずエラーになる
///
/// draft-ietf-moq-transport-23 §6.1 は userinfo に言及せず、RFC 3986 §3.2.1 は
/// reference 中の userinfo を reject する選択を許す。
#[test]
fn authority_parts_rejects_userinfo() {
    for (authority, user, password) in [
        ("alice:s3cr3t@127.0.0.1:4433", "alice", "s3cr3t"),
        ("alice:s3cr3t@relay.example.com", "alice", "s3cr3t"),
        ("alice:s3cr3t@[::1]:4433", "alice", "s3cr3t"),
    ] {
        let err = authority_parts(authority).expect_err("エラーになること");
        assert!(
            matches!(err, MoqtUriError::InvalidAuthority(_)),
            "authority の解釈失敗として返ること: {err}"
        );
        let message = err.to_string();
        assert!(
            message.contains("userinfo is not supported"),
            "理由が含まれること: {message}"
        );
        assert!(
            !message.contains(authority) && !message.contains(user) && !message.contains(password),
            "userinfo (ユーザー名・パスワード) を含めないこと: {message}"
        );
    }
}

/// zone id 付き IPv6 リテラルは非対応として拒否する
///
/// RFC 3986 §3.2.2 は "This syntax does not support IPv6 scoped addressing zone
/// identifiers." と定め、`SocketAddr` も zone id を解釈できない。
#[test]
fn authority_parts_rejects_ipv6_zone_id() {
    for authority in ["[fe80::1%25en0]:4433", "[fe80::1%en0]"] {
        let err = authority_parts(authority).expect_err("エラーになること");
        assert!(
            err.to_string().contains("must be an IPv6 address"),
            "理由が含まれること: {err}"
        );
    }
}

/// 正当な authority は従来どおり受理される
///
/// 拒否の追加で接続可能な入力が減っていないことを固定する。
#[test]
fn authority_parts_accepts_valid_authorities() {
    for (authority, host, port) in [
        ("127.0.0.1", "127.0.0.1", 443),
        ("127.0.0.1:4443", "127.0.0.1", 4443),
        ("[::1]", "::1", 443),
        ("[2001:db8::1]:4443", "2001:db8::1", 4443),
        ("relay.example.com", "relay.example.com", 443),
        ("relay.example.com:443", "relay.example.com", 443),
    ] {
        let parts = authority_parts(authority).expect("authority の解釈に成功すること");
        assert_eq!(parts.host, host, "ホスト: {authority}");
        assert_eq!(parts.port, port, "ポート: {authority}");
    }
}

/// 閉じ括弧が無い IPv6 リテラルはエラーになる
#[test]
fn authority_parts_rejects_missing_ipv6_bracket() {
    assert!(authority_parts("[::1").is_err());
}

/// ブラケット無しの IPv6 リテラルはエラーになる
///
/// 最終の `:` で host と port に分けると host `2001:db8:` / port `1` になり、
/// 不正な接続先を組み立ててしまう。RFC 3986 どおりブラケットを要求する。
#[test]
fn authority_parts_rejects_bare_ipv6_literal() {
    assert!(authority_parts("::1").is_err());
    assert!(authority_parts("2001:db8::1").is_err());
}

/// host が空の authority はエラーになる (draft-ietf-moq-transport-23 §6.1 は MUST NOT)
#[test]
fn authority_parts_rejects_empty_host() {
    assert!(authority_parts("").is_err());
    assert!(authority_parts(":4443").is_err());
    assert!(authority_parts("[]").is_err());
}

/// URL から取り出した authority でもポートが補完される
#[test]
fn authority_parts_supplements_port_from_parsed_url() {
    let url = parse_url("moqt://127.0.0.1/app").expect("URL のパースに成功すること");
    let parts = authority_parts(&url.authority).expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "127.0.0.1");
    assert_eq!(parts.port, 443);
    assert_eq!(parts.socket_addr_string(), "127.0.0.1:443");

    let url = parse_url("moqt://[2001:db8::1]/app").expect("URL のパースに成功すること");
    let parts = authority_parts(&url.authority).expect("authority の解釈に成功すること");
    assert_eq!(parts.host, "2001:db8::1");
    assert_eq!(parts.port, 443);
    assert_eq!(parts.socket_addr_string(), "[2001:db8::1]:443");
}

/// origin の比較は host の大文字小文字とポート省略を正規化すること
#[test]
fn same_origin_normalizes_host_case_and_default_port() {
    let a = parse_url("moqt://relay.example/live").expect("URL をパースできること");
    let b = parse_url("moqt://RELAY.example:443/other").expect("URL をパースできること");
    assert!(same_origin(&a, &b), "同じ origin と判定すること");

    let other_port = parse_url("moqt://relay.example:4443/live").expect("URL をパースできること");
    assert!(!same_origin(&a, &other_port), "ポートが違えば別 origin");

    let other_host = parse_url("moqt://other.example/live").expect("URL をパースできること");
    assert!(!same_origin(&a, &other_host), "host が違えば別 origin");
}

/// session の同一性は authority / path / fragment のすべてで判定すること
///
/// fragment に含まれる認可トークンも session の同一性の一部であり、トークンだけが
/// 異なる URL を同じ session とみなさないことを固定する。
#[test]
fn same_session_url_compares_authority_path_and_fragment() {
    let base = parse_url("moqt://relay.example/live#msf:ns--track&cat=AQID")
        .expect("URL をパースできること");
    let same = parse_url("moqt://relay.example/live#msf:ns--track&cat=AQID")
        .expect("URL をパースできること");
    assert!(
        same_session_url(&base, &same),
        "同じ URL は同じ session と判定すること"
    );
    assert!(same_session_url(&same, &base), "判定が対称であること");

    let other_authority = parse_url("moqt://other.example/live#msf:ns--track&cat=AQID")
        .expect("URL をパースできること");
    assert!(
        !same_session_url(&base, &other_authority),
        "authority が違えば別 session と判定すること"
    );

    let other_path = parse_url("moqt://relay.example/other#msf:ns--track&cat=AQID")
        .expect("URL をパースできること");
    assert!(
        !same_session_url(&base, &other_path),
        "path が違えば別 session と判定すること"
    );

    let other_fragment = parse_url("moqt://relay.example/live#msf:ns--other&cat=AQID")
        .expect("URL をパースできること");
    assert!(
        !same_session_url(&base, &other_fragment),
        "fragment の track identifier が違えば別 session と判定すること"
    );

    let other_token = parse_url("moqt://relay.example/live#msf:ns--track&cat=AQ")
        .expect("URL をパースできること");
    assert!(
        !same_session_url(&base, &other_token),
        "認可トークンだけが違う URL も別 session と判定すること"
    );

    let no_fragment = parse_url("moqt://relay.example/live").expect("URL をパースできること");
    assert!(
        !same_session_url(&base, &no_fragment),
        "fragment の有無が違えば別 session と判定すること"
    );
}
